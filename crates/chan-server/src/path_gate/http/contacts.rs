//! Contact import route:
//!
//!   POST /api/contacts/import : multipart import of a contact CSV.
//!
//! The import plans with `Workspace::plan_contacts_import` and writes
//! each note with `Workspace::apply_contact`, or through the document
//! session that holds its path, in chunks under the tenant's path gate
//! (see `op_import_contacts`). The frontend wizard sends:
//!
//!   file       multipart   the CSV bytes
//!   dest_dir   text        workspace-relative directory (created if absent;
//!                          empty string writes at the workspace root)
//!   provider   text        "google" today; flag is forward-compat
//!   overwrite  text        "true" / "false" (default false)
//!
//! and may name its window in `?w=`, which the self-write notes of the
//! notes the import writes carry.
//!
//! Response shape:
//!   {
//!     "wrote":     ["Contacts/Jane Doe.md", ...],
//!     "overwrote": [...],
//!     "skipped":   [{"path": "...", "reason": "exists"}, ...],
//!     "failed":    [{"name": "...", "reason": "..."}, ...],
//!     "warnings":  ["ignoring unknown multipart field `foo`", ...]
//!   }
//!
//! Per-note errors do not fail the request: a bad slug, a busy path
//! or a session that refuses the text lands as `failed` and the rest
//! of the batch goes through. Setup-level failures (parse error, a
//! dest_dir the path sandbox refuses) return 400; until the folders
//! are made, a folder that cannot be made answers its error, and a
//! first chunk not admitted in time or a close of the editors under
//! way answers 503 with `Retry-After`. `warnings` carries non-fatal
//! issues the route detected while parsing the request, e.g.,
//! unknown multipart parts the route doesn't consume; clients
//! (the wizard, the CLI) surface them so a typo in a field name
//! doesn't fail silently.

use std::ops::Range;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

use chan_workspace::contacts::{
    google::parse_google_csv, ContactsPlan, ImportOpts, ImportOutcome, PlannedContact, ProviderKind,
};
use chan_workspace::{ChanError, MissingFolders, Workspace};

use crate::error::{err, err_from, err_state, path_busy_response};
use crate::path_gate::doc_sessions::{Destination, DocWriter};
use crate::path_gate::http::files::{
    create_folder_keys, document_writer, editors_closing, editors_frozen_response, look_at_folders,
    make_folders, replace_held, HeldReplace, SessionWrite,
};
use crate::path_gate::op::{Admit, ImportContacts};
use crate::path_gate::{
    Lease, MutationPaths, Op, Refused, TenantWorkspace, ADMISSION_WAIT, ROOT_KEY,
};
use crate::routes::{run_blocking, run_to_end};
use crate::state::AppState;

/// What the import's task and its jobs are named where one does not
/// return, and what its frozen answer says was not applied.
const IMPORT: &str = "contacts import";

/// How many notes one admission of the path gate holds: an import writes
/// its notes in chunks of up to this many, each under an admission of its
/// own, so a large import never holds the keys of all its notes at once.
const CHUNK: usize = 64;

/// The reason of a note whose document's session took its text with its
/// file not known to hold it ([`SessionWrite::Unflushed`]). It asks for no
/// retry: a second import of the same contacts can name new notes past
/// those now on disk, and stamps a new `imported_at`.
const UNFLUSHED: &str = "the document's session applied the text; disk publication is unconfirmed";

/// The file routes' answer to a draft or filesystem identity on a workspace
/// mutation, which this route answers too.
const WORKSPACE_IDENTITY_ONLY: &str =
    "draft and filesystem identities cannot be used through this workspace mutation";

impl TenantWorkspace {
    /// Import a contact CSV as one note per contact, on the query and the
    /// multipart body the admit binds: the form is read here.
    ///
    /// An admit that is not this tenant's own for this operation is refused,
    /// 500, with nothing read or written. The import writes workspace notes
    /// only: a draft or filesystem identity in the query is refused, 400,
    /// before the body is read. `?w=` names the requesting window, which the
    /// self-write note of each note the import puts on the disk names. Once
    /// the body is whole the import runs to its end as a task of its own
    /// ([`import_contacts`]): a request dropped meanwhile drops only its
    /// wait, and every chunk still runs. A task that did not return answers
    /// 500.
    pub(crate) async fn op_import_contacts(
        &self,
        state: &Arc<AppState>,
        admit: Admit<ImportContacts>,
    ) -> Response {
        let ((query, mut multipart), expected) = match admit.verify_on(self, state) {
            Ok(admitted) => (admitted.input, admitted.expected),
            Err(refused) => return refused.into_response(),
        };
        // The import below outlives this call's borrow of the state.
        let state = Arc::clone(state);
        if query.refuses_workspace_identity() {
            return err(StatusCode::BAD_REQUEST, WORKSPACE_IDENTITY_ONLY.into());
        }
        let mut csv_bytes: Option<Vec<u8>> = None;
        let mut dest_dir: Option<String> = None;
        let mut provider: Option<String> = None;
        let mut overwrite = false;
        // Track parts the route doesn't consume so the caller (CLI, UI)
        // can flag them. Silently dropping unknown fields hides client
        // bugs (typos like `dest-dir` for `dest_dir`, future schema drift
        // a stale chan binary doesn't recognize). We don't fail the
        // request: the import still succeeds with what we did parse.
        let mut warnings: Vec<String> = Vec::new();

        loop {
            match multipart.next_field().await {
                Ok(Some(field)) => {
                    let name = field.name().unwrap_or("").to_owned();
                    match name.as_str() {
                        "file" => {
                            if csv_bytes.is_some() {
                                warnings.push(
                                    "multiple `file` parts in request; using the first".into(),
                                );
                                // Drain the duplicate so the next loop
                                // iteration sees the next field.
                                let _ = field.bytes().await;
                                continue;
                            }
                            match field.bytes().await {
                                Ok(b) => csv_bytes = Some(b.to_vec()),
                                Err(e) => {
                                    return err(
                                        StatusCode::BAD_REQUEST,
                                        format!("multipart read: {e}"),
                                    );
                                }
                            }
                        }
                        "dest_dir" => match field.text().await {
                            Ok(s) => dest_dir = Some(s),
                            Err(e) => {
                                return err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                );
                            }
                        },
                        "provider" => match field.text().await {
                            Ok(s) => provider = Some(s),
                            Err(e) => {
                                return err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                );
                            }
                        },
                        "overwrite" => match field.text().await {
                            Ok(s) => {
                                // Tolerant parse: anything that isn't a
                                // recognized truthy string is false. The
                                // wizard sends "true"/"false"; curl users
                                // sending "1" / "yes" should also work.
                                let s = s.trim().to_ascii_lowercase();
                                overwrite = matches!(s.as_str(), "true" | "1" | "yes" | "on");
                            }
                            Err(e) => {
                                return err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                );
                            }
                        },
                        other => {
                            // Unknown / unexpected part. Drain its body
                            // to keep the multipart parser advancing,
                            // record it, and move on.
                            let label = if other.is_empty() {
                                "<unnamed part>".to_string()
                            } else {
                                other.to_string()
                            };
                            let _ = field.bytes().await;
                            warnings.push(format!("ignoring unknown multipart field `{label}`"));
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}")),
            }
        }

        let Some(bytes) = csv_bytes else {
            return err(
                StatusCode::BAD_REQUEST,
                "missing `file` part in multipart body".into(),
            );
        };
        let Some(dest_dir) = dest_dir else {
            return err(
                StatusCode::BAD_REQUEST,
                "missing `dest_dir` part in multipart body".into(),
            );
        };

        let provider_str = provider.unwrap_or_else(|| "google".into());
        let prov = match ProviderKind::parse(&provider_str) {
            Some(p) => p,
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("unknown provider: {provider_str}"),
                );
            }
        };
        if prov != ProviderKind::Google {
            return err(
                StatusCode::BAD_REQUEST,
                "only provider=google is supported today".into(),
            );
        }

        let workspace = match self.snapshot().map(|(workspace, _)| workspace) {
            Ok(workspace) => workspace,
            Err(error) => return err_state(&error),
        };
        let window = query.window().map(str::to_owned);
        let import = import_contacts(
            Arc::clone(&state),
            workspace,
            bytes,
            dest_dir,
            overwrite,
            window,
            expected,
        );
        let outcomes = match run_to_end(IMPORT, import).await {
            Ok(Ok(outcomes)) => outcomes,
            Ok(Err(refused)) => return *refused,
            Err(unreturned) => return unreturned.into_response(),
        };

        let mut wrote = Vec::new();
        let mut overwrote = Vec::new();
        let mut skipped = Vec::new();
        let mut failed = Vec::new();
        for o in outcomes {
            match o {
                ImportOutcome::Wrote { path } => wrote.push(path),
                ImportOutcome::Overwrote { path } => overwrote.push(path),
                ImportOutcome::Skipped { path, reason } => {
                    skipped.push(serde_json::json!({ "path": path, "reason": reason }));
                }
                ImportOutcome::Failed { name, reason } => {
                    failed.push(serde_json::json!({ "name": name, "reason": reason }));
                }
            }
        }

        Json(serde_json::json!({
            "wrote": wrote,
            "overwrote": overwrote,
            "skipped": skipped,
            "failed": failed,
            // `warnings` is always present (never omitted) so the
            // frontend / CLI can render it without a presence check. It
            // stays empty when nothing unexpected showed up in the
            // request.
            "warnings": warnings,
        }))
        .into_response()
    }
}

/// The import of `csv` into `dest_dir`, on a task of the runtime: every look
/// at the disk, mkdir and write is a job of the blocking pool, holding a
/// share of its chunk's lease where it has one, and the gate and the
/// sessions are awaited from here.
///
/// The CSV is parsed and the import planned in one job, with nothing held
/// and nothing made ([`Workspace::plan_contacts_import`]): a parse error is
/// 400 and a folder name the sandbox refuses is its error. The notes are
/// then written in chunks of up to [`CHUNK`], in input order, each under an
/// admission of its own ([`Batch::chunk`]); an import of no contact runs one
/// first chunk with no note, which makes the folder. A refusal of the first
/// chunk is the request's; once its folders are made each note has its own
/// outcome. Last, one job indexes the notes written, so the contact pickers
/// list them at the answer; an index that failed is logged. The outcomes are
/// one per contact, in input order. Every lookup and every chunk's
/// admission is made in the generation `expected` the request was minted
/// in ([`Batch::expected`]).
async fn import_contacts(
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    csv: Vec<u8>,
    dest_dir: String,
    overwrite: bool,
    window: Option<String>,
    expected: u64,
) -> Result<Vec<ImportOutcome>, Box<Response>> {
    let planned = run_blocking(IMPORT, {
        let workspace = Arc::clone(&workspace);
        move || -> Result<ContactsPlan, Box<Response>> {
            let contacts = parse_google_csv(csv.as_slice())
                .map_err(|e| Box::new(err(StatusCode::BAD_REQUEST, format!("csv parse: {e}"))))?;
            workspace
                .plan_contacts_import(&dest_dir, contacts, ImportOpts { overwrite })
                .map_err(|e| Box::new(err_from(&e)))
        }
    })
    .await;
    let plan = match planned {
        Ok(Ok(plan)) => Arc::new(plan),
        Ok(Err(refused)) => return Err(refused),
        Err(unreturned) => return Err(Box::new(unreturned.into_response())),
    };
    let notes = plan.notes().len();
    let batch = Batch {
        state,
        workspace,
        plan,
        overwrite,
        window,
        expected,
    };
    let mut outcomes = Outcomes::new(notes);
    for (number, range) in (1..).zip(chunks(notes)) {
        batch.chunk(number, range, &mut outcomes).await?;
    }
    let outcomes = outcomes.into_input_order();
    batch.index(&outcomes).await;
    Ok(outcomes)
}

/// The chunks of an import of `notes` notes, in input order: ranges of up
/// to [`CHUNK`] note indexes, and one empty first chunk where there is no
/// note, which still makes the folder.
fn chunks(notes: usize) -> Vec<Range<usize>> {
    let mut chunks: Vec<Range<usize>> = (0..notes)
        .step_by(CHUNK)
        .map(|start| start..notes.min(start + CHUNK))
        .collect();
    if chunks.is_empty() {
        chunks.push(0..0);
    }
    chunks
}

/// One import's plan and what it is written with: the tenant's state, the
/// workspace it was planned in, the overwrite choice, the requesting
/// window, and the generation its request was minted in.
struct Batch {
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    plan: Arc<ContactsPlan>,
    overwrite: bool,
    window: Option<String>,
    /// The generation every lookup and every chunk's admission of the
    /// import is made in: a gate that left it, after a reset or an import,
    /// refuses each of them, so no chunk runs on a workspace swapped in
    /// since the request was minted.
    expected: u64,
}

impl Batch {
    /// The notes at `range`, each beside its index in the plan.
    fn notes<'a>(
        &'a self,
        range: &Range<usize>,
    ) -> impl Iterator<Item = (usize, &'a PlannedContact)> + 'a {
        self.plan
            .notes()
            .iter()
            .enumerate()
            .skip(range.start)
            .take(range.len())
    }

    /// Whether `note` replaces its contact's own name: the overwrite choice
    /// decides that name, whatever has it. Any other note only creates.
    fn replacing(&self, note: &PlannedContact) -> bool {
        note.natural() && self.overwrite
    }

    /// Write chunk `number` (1 for the first), the notes at `range`, under
    /// one admission of the path gate: a claim on each of its notes and the
    /// exact key of the folder they go in.
    ///
    /// With nothing held, a close of the editors under way is looked at
    /// first: at the first chunk it refuses the request, and at a later
    /// one it fails each note in the words of a write the close refused.
    /// Then each note that replaces its contact's own name has its document
    /// looked up ([`document_writer`]), which loads a stored history and
    /// keeps the session pinned until the chunk ends: a claim would refuse
    /// that load, and the lookup admits its own path, so it comes before
    /// the chunk's admission. A lookup that refuses is its note's outcome,
    /// `Failed` with the refusal's words, and the note is left out of the
    /// chunk's claims and turns.
    ///
    /// The first chunk is admitted with the folders it makes, and makes
    /// them ([`Self::admit_first`]); a refusal there is the request's, with
    /// nothing made. A later chunk holds the folder's key alone and makes no
    /// folder; where it is not admitted in time, or its folder may yet be
    /// taken back or is gone ([`Self::settled`]), each of its notes still
    /// without an outcome is `Failed` with the refusal's words and the
    /// import goes on. Under the admission each note left has its turn, in
    /// input order ([`Self::turn`]). The lookups' pins are let go, then the
    /// admission.
    async fn chunk(
        &self,
        number: usize,
        range: Range<usize>,
        outcomes: &mut Outcomes,
    ) -> Result<(), Box<Response>> {
        let first = number == 1;
        #[cfg(test)]
        if !first {
            self.step(import_step::At::Gap(number)).await;
        }
        if editors_closing(&self.state) {
            if first {
                return Err(Box::new(editors_frozen_response(IMPORT)));
            }
            // Earlier chunks may have written their notes, so the answer is
            // the 200, where each note of this chunk fails on its own.
            outcomes.refuse(self.notes(&range), &write_frozen().await);
            return Ok(());
        }
        let mut docs = Vec::with_capacity(range.len());
        for (index, note) in self.notes(&range) {
            let mut doc = None;
            if self.replacing(note) {
                let looked = document_writer(
                    &self.state,
                    &self.workspace,
                    note.path(),
                    true,
                    self.expected,
                );
                match looked.await {
                    Ok(writer) => doc = writer,
                    Err(refused) => outcomes.set(index, failed(note, reason_of(refused).await)),
                }
            }
            docs.push(doc);
        }
        let claims = self.claims(&range, outcomes);
        let probe = self.probe(&range);
        let paths = if first {
            let paths = self.admit_first(&claims, &probe).await.map_err(Box::new)?;
            #[cfg(test)]
            self.step(import_step::At::Admitted(1)).await;
            paths
        } else {
            #[cfg(test)]
            self.step(import_step::At::Plan(number)).await;
            let paths = match self.admit(&claims, &[self.folder_key()], None).await {
                Ok(paths) => paths,
                Err(refused) => {
                    let reason = reason_of(refused).await;
                    outcomes.refuse(self.notes(&range), &reason);
                    return Ok(());
                }
            };
            #[cfg(test)]
            self.step(import_step::At::Admitted(number)).await;
            if let Err(reason) = self.settled(number, &probe, &paths.lease).await {
                outcomes.refuse(self.notes(&range), &reason);
                drop(docs);
                drop(paths);
                return Ok(());
            }
            paths
        };
        for ((index, note), doc) in self.notes(&range).zip(&mut docs) {
            if outcomes.is_open(index) {
                let outcome = self.turn(note, index, doc, &paths.lease).await;
                outcomes.set(index, outcome);
            }
        }
        drop(docs);
        drop(paths);
        Ok(())
    }

    /// The claims of a chunk: the paths of its notes at `range` that have
    /// no outcome yet, so a note whose lookup refused is left out.
    fn claims(&self, range: &Range<usize>, outcomes: &Outcomes) -> Vec<String> {
        self.notes(range)
            .filter(|(index, _)| outcomes.is_open(*index))
            .map(|(_, note)| note.path().to_owned())
            .collect()
    }

    /// A path in the import's folder whose folders a look reads: the first
    /// note at `range`, or a name in the folder where the chunk has none.
    fn probe(&self, range: &Range<usize>) -> String {
        match (self.notes(range).next(), self.plan.dir()) {
            (Some((_, note)), _) => note.path().to_owned(),
            (None, "") => "contact.md".to_owned(),
            (None, dir) => format!("{dir}/contact.md"),
        }
    }

    /// The key of the folder the notes go in, which a later chunk holds
    /// beside its claims: the root's ([`ROOT_KEY`]) where that is the root.
    fn folder_key(&self) -> String {
        match self.plan.dir() {
            "" => ROOT_KEY,
            dir => dir,
        }
        .to_owned()
    }

    /// Admit a chunk ([`TenantWorkspace::admit_mutation`], [`Op::Create`]) in
    /// the import's generation ([`Self::expected`]): a claim on each of
    /// `claims`, and `exact` held by their exact keys. Not admitted by its
    /// deadline, or refused because the gate left that generation, is 503
    /// `path_busy`; a plan that failed is its error.
    async fn admit(
        &self,
        claims: &[String],
        exact: &[String],
        cutoff: Option<tokio::time::Instant>,
    ) -> Result<MutationPaths, Response> {
        match self
            .state
            .workspace
            .admit_mutation(
                &self.workspace,
                Op::Create,
                self.expected,
                claims,
                exact,
                cutoff,
            )
            .await
        {
            Ok(paths) => Ok(paths),
            Err(Refused::Busy) => Err(path_busy_response()),
            Err(Refused::Held(intent)) => Err(crate::error::move_unverified(&intent)),
            Err(Refused::Failed(error)) => Err(err_from(&error)),
        }
    }

    /// Admit the first chunk with the folders it makes, and make them.
    ///
    /// A look at the folders above `probe`, off the runtime and with nothing
    /// held ([`look_at_folders`]), plans the admission: the chunk's claims,
    /// and as exact keys the deepest folder that is there (the root's key at
    /// the root) and each folder missing below it ([`create_folder_keys`]).
    /// Under it the folders are looked at again ([`Self::look_under`]): a
    /// different answer lets the admission go and plans again from it,
    /// once, the lookups' pins kept, and a second answers 503 `path_busy`;
    /// the admission after a changed plan ends at the first one's deadline.
    /// A look that matches is still refused, 503 `path_busy`, where a folder
    /// it found is one a streamed write made and may still take back, or
    /// where any such write let its folders go since just before the look
    /// ([`crate::path_gate::ProvisionalFolders`]).
    ///
    /// Then, unless a close of the editors is under way, one job makes the
    /// missing folders, shallowest first, each by one exclusive mkdir
    /// ([`make_folders`]), after a look at the close of its own. A folder
    /// made is never taken back, also where every note then fails: a second
    /// import fills it. Every refusal here is the request's, with nothing
    /// made but the folders a failed mkdir leaves before it.
    async fn admit_first(&self, claims: &[String], probe: &str) -> Result<MutationPaths, Response> {
        let mut folders = look_at_folders(IMPORT, &self.workspace, probe).await?;
        // Once the plan changed: the first admission's deadline, which the
        // next shares.
        let mut cutoff = None;
        let mut replanned = false;
        let (paths, missing) = loop {
            #[cfg(test)]
            self.step(import_step::At::Plan(1)).await;
            let start = tokio::time::Instant::now();
            let paths = self
                .admit(claims, &create_folder_keys(&folders), cutoff)
                .await?;
            // Taken before the look: a hold of a streamed write's folders
            // let go from here on may have taken back a folder it finds.
            let mark = self.state.workspace.provisional.mark();
            let again = self.look_under(1, probe, &paths.lease).await?;
            if again == folders {
                let built_on = built_on(&again.existing);
                if !self
                    .state
                    .workspace
                    .provisional
                    .settled_since(mark, &built_on)
                {
                    return Err(path_busy_response());
                }
                break (paths, again.missing);
            }
            drop(paths);
            if replanned {
                return Err(path_busy_response());
            }
            replanned = true;
            cutoff.get_or_insert(start + ADMISSION_WAIT);
            folders = again;
        };
        if editors_closing(&self.state) {
            return Err(editors_frozen_response(IMPORT));
        }
        let made = run_blocking(IMPORT, {
            let (state, workspace, cover) = (
                Arc::clone(&self.state),
                Arc::clone(&self.workspace),
                paths.lease.share(),
            );
            #[cfg(test)]
            let dir = self.plan.dir().to_owned();
            move || {
                let _cover = cover;
                #[cfg(test)]
                import_step::run_now(workspace.root(), &dir, import_step::At::Folders);
                if editors_closing(&state) {
                    return None;
                }
                // The tokens of the folders made go here: none is taken back.
                Some(make_folders(&workspace, &missing, &mut Vec::new()))
            }
        })
        .await;
        match made {
            Ok(Some(Ok(()))) => Ok(paths),
            Ok(Some(Err(error))) => Err(err_from(&error)),
            Ok(None) => Err(editors_frozen_response(IMPORT)),
            Err(unreturned) => Err(unreturned.into_response()),
        }
    }

    /// Whether a later chunk's notes may go into their folder, under its
    /// admission's `lease`, or the words each of them fails with. The first
    /// chunk's check of the folders it built on ends with its lease, and
    /// between chunks a move can vacate the folder and a streamed write make
    /// it again as one it may still take back. So the folders above `probe`
    /// are looked at again ([`Self::look_under`]), between a mark of the
    /// streamed writes' folder holds and the check that none was let go
    /// since and none names a folder the look found
    /// ([`crate::path_gate::ProvisionalFolders`]): `path busy` where the check
    /// fails, the look's error where it failed.
    ///
    /// A folder the look finds missing is not made again: the notes fail
    /// with its absence, in the words their creates would answer, before
    /// any of them is offered to its document's session, whose flush makes
    /// the folders above its file.
    async fn settled(&self, number: usize, probe: &str, lease: &Lease) -> Result<(), String> {
        let mark = self.state.workspace.provisional.mark();
        let looked = match self.look_under(number, probe, lease).await {
            Ok(looked) => looked,
            Err(refused) => return Err(reason_of(refused).await),
        };
        let built_on = built_on(&looked.existing);
        if !self
            .state
            .workspace
            .provisional
            .settled_since(mark, &built_on)
        {
            return Err(reason_of(path_busy_response()).await);
        }
        if !looked.missing.is_empty() {
            let gone = ChanError::NotFound(format!("not found: {}", self.plan.dir()));
            return Err(gone.to_string());
        }
        Ok(())
    }

    /// The folders above `probe` ([`Workspace::missing_folders`]), by a look
    /// that makes nothing, in a job of the blocking pool that holds a share
    /// of `lease`, the admission of chunk `number`. A look that failed is
    /// its error, and a job that did not return its 500.
    #[cfg_attr(
        not(test),
        expect(unused_variables, reason = "a test's step names the chunk")
    )]
    async fn look_under(
        &self,
        number: usize,
        probe: &str,
        lease: &Lease,
    ) -> Result<MissingFolders, Response> {
        let looked = run_blocking(IMPORT, {
            let (workspace, probe, cover) =
                (Arc::clone(&self.workspace), probe.to_owned(), lease.share());
            #[cfg(test)]
            let dir = self.plan.dir().to_owned();
            move || {
                let _cover = cover;
                let looked = workspace.missing_folders(&probe);
                #[cfg(test)]
                import_step::run_now(workspace.root(), &dir, import_step::At::Looked(number));
                looked
            }
        })
        .await;
        match looked {
            Ok(Ok(folders)) => Ok(folders),
            Ok(Err(error)) => Err(err_from(&error)),
            Err(unreturned) => Err(unreturned.into_response()),
        }
    }

    /// Note `index`'s turn under its chunk's `lease`, and its outcome. `doc`
    /// is the pin its lookup took, if any.
    ///
    /// A note that only creates (a suffixed name, or any without
    /// `overwrite`) is skipped where something has its name, as the plan
    /// and the apply look ([`Self::look`]), with no session asked and no
    /// self-write noted; a free name is proved free ([`Self::prepare`]) and
    /// the note written ([`Self::publish`]).
    ///
    /// A note that replaces its contact's own name asks its document's
    /// session first, whatever the look would see ([`replace_held`]): a
    /// session can hold unsaved text at a name with no file, and the apply
    /// decides by its own look. A live session takes the text and notes its
    /// own write: `Overwrote`. One that took it with its file not known to
    /// hold it fails the note with [`UNFLUSHED`], and every other end of it
    /// with its refusal's words ([`HeldReplace::refusal`]). Where nothing
    /// holds the name the note is written: over the file the look found, or
    /// after the proof where it found none. Where the name is unsettled (a
    /// stored history no lookup loaded, a removed session, a history whose
    /// file is gone), a name the look finds free is settled by that proof
    /// once the lookup's pin is let go, and one with a file, at the look or
    /// by the proof, fails the note `path busy`: a retry's lookup loads a
    /// stored history, and a removed session over a file is the reaper's.
    async fn turn(
        &self,
        note: &PlannedContact,
        index: usize,
        doc: &mut Option<DocWriter>,
        lease: &Lease,
    ) -> ImportOutcome {
        let path = note.path();
        if !self.replacing(note) {
            match self.look(path, lease).await {
                Ok(true) => return skipped(path),
                Ok(false) => {}
                Err(refused) => return failed(note, reason_of(refused).await),
            }
            return match self.prepare(path, lease).await {
                Ok(()) => self.publish(note, index, lease).await,
                Err(Unready::Taken) => skipped(path),
                Err(Unready::Refused(reason)) => failed(note, reason),
            };
        }
        let holder =
            match replace_held(&self.state, &self.workspace, lease, path, note.body()).await {
                HeldReplace::NoSession => Holder::Nothing,
                HeldReplace::Unsettled => Holder::Unsettled,
                HeldReplace::Session(SessionWrite::Unflushed { .. }) => {
                    return failed(note, UNFLUSHED.to_owned());
                }
                ended => {
                    return match ended.refusal() {
                        // The session took the text and its file holds it.
                        None => ImportOutcome::Overwrote {
                            path: path.to_owned(),
                        },
                        Some(refused) => failed(note, reason_of(refused).await),
                    };
                }
            };
        match self.look(path, lease).await {
            Ok(true) if holder == Holder::Unsettled => return busy(note).await,
            Ok(true) => return self.publish(note, index, lease).await,
            Ok(false) => {}
            Err(refused) => return failed(note, reason_of(refused).await),
        }
        if holder == Holder::Unsettled {
            drop(doc.take());
        }
        match self.prepare(path, lease).await {
            Ok(()) => self.publish(note, index, lease).await,
            Err(Unready::Taken) if holder == Holder::Nothing => {
                self.publish(note, index, lease).await
            }
            Err(Unready::Taken) => busy(note).await,
            Err(Unready::Refused(reason)) => failed(note, reason),
        }
    }

    /// Whether something has `path`'s name now, as the plan and the apply
    /// look ([`Workspace::stat`]), in a job of the blocking pool that holds
    /// a share of `lease`; a job that did not return is its 500.
    async fn look(&self, path: &str, lease: &Lease) -> Result<bool, Response> {
        let looked = run_blocking(IMPORT, {
            let (workspace, path, cover) =
                (Arc::clone(&self.workspace), path.to_owned(), lease.share());
            move || {
                let _cover = cover;
                workspace.stat(&path).is_ok()
            }
        })
        .await;
        looked.map_err(IntoResponse::into_response)
    }

    /// Prove `path` free for the note about to be created there, under
    /// `lease` ([`TenantWorkspace::prepare_destination`]).
    /// Settling a document or drawing cannot be undone, so a close of either
    /// registry's editors, or the tenant's stop, is looked at before it
    /// ([`editors_closing`]) and refuses with nothing touched. A close the
    /// proof itself finds refuses too, with what it did before standing. A
    /// file at the name is [`Unready::Taken`].
    async fn prepare(&self, path: &str, lease: &Lease) -> Result<(), Unready> {
        if editors_closing(&self.state) {
            return Err(Unready::Refused(write_frozen().await));
        }
        #[cfg(test)]
        self.step(import_step::At::Proof).await;
        match self
            .state
            .workspace
            .prepare_destination(path, &self.workspace, lease)
            .await
        {
            Ok(Destination::Ready) => Ok(()),
            Ok(Destination::Occupied) => Err(Unready::Refused(
                crate::path_gate::doc_sessions::DocRegistry::removal_unsettled().to_string(),
            )),
            Ok(Destination::Frozen) => Err(Unready::Refused(write_frozen().await)),
            Err(Refused::Failed(ChanError::PathAlreadyExists(_))) => Err(Unready::Taken),
            Err(Refused::Failed(error)) => Err(Unready::Refused(error.to_string())),
            Err(refused) => Err(Unready::Refused(
                reason_of(super::files::destination_refusal(refused)).await,
            )),
        }
    }

    /// Write note `index` on the disk ([`Workspace::apply_contact`], which
    /// looks at its name again and creates, replaces or skips it) in a job
    /// of the blocking pool that holds a share of `lease`. The requesting
    /// window's self-write note is taken before the job, so the watcher's
    /// echo finds it, and withdrawn unless the job answered the note
    /// written: left in place it would hide another program's change to the
    /// path. A close of the editors under way by the time the job runs
    /// fails the note with nothing written, and a job that did not return
    /// fails it with its 500's words.
    async fn publish(&self, note: &PlannedContact, index: usize, lease: &Lease) -> ImportOutcome {
        let reservation = self
            .state
            .self_writes
            .reserve_from(note.path(), self.window.as_deref());
        let job = {
            let (state, workspace, plan, cover) = (
                Arc::clone(&self.state),
                Arc::clone(&self.workspace),
                Arc::clone(&self.plan),
                lease.share(),
            );
            #[cfg(test)]
            let path = note.path().to_owned();
            move || {
                let _cover = cover;
                #[cfg(test)]
                {
                    crate::path_gate::collab_sessions::worked_on::note(&path);
                    import_step::run_now(workspace.root(), plan.dir(), import_step::At::Publish);
                }
                if editors_closing(&state) {
                    return None;
                }
                Some(workspace.apply_contact(&plan, index))
            }
        };
        let applied = run_blocking(IMPORT, job).await;
        if !matches!(
            applied,
            Ok(Some(
                ImportOutcome::Wrote { .. } | ImportOutcome::Overwrote { .. }
            ))
        ) {
            self.state.self_writes.cancel(reservation);
        }
        match applied {
            Ok(Some(outcome)) => outcome,
            Ok(None) => failed(note, write_frozen().await),
            Err(unreturned) => failed(note, reason_of(unreturned.into_response()).await),
        }
    }

    /// Index each note written, in one job, so the contact pickers list it
    /// at the answer rather than at the watcher's next pass; a note whose
    /// index failed, or a job that did not return, is logged.
    async fn index(&self, outcomes: &[ImportOutcome]) {
        let written: Vec<String> = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                ImportOutcome::Wrote { path } | ImportOutcome::Overwrote { path } => {
                    Some(path.clone())
                }
                ImportOutcome::Skipped { .. } | ImportOutcome::Failed { .. } => None,
            })
            .collect();
        if written.is_empty() {
            return;
        }
        let workspace = Arc::clone(&self.workspace);
        let indexed = run_blocking(IMPORT, move || {
            for path in &written {
                if let Err(e) = workspace.index_file(path) {
                    tracing::warn!(path = %path, error = %e, "contacts: post-import index_file failed");
                }
            }
        })
        .await;
        if indexed.is_err() {
            tracing::warn!("contacts: the post-import index job did not return");
        }
    }

    /// Run a test's step at `at` of this import ([`import_step`]).
    #[cfg(test)]
    async fn step(&self, at: import_step::At) {
        import_step::run(self.workspace.root(), self.plan.dir(), at).await;
    }
}

/// What holds the name of a replacing note that no session took the text
/// for ([`HeldReplace`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    /// No session and no history.
    Nothing,
    /// A stored history no lookup loaded, a removed session, or a history
    /// whose file is gone.
    Unsettled,
}

/// Why a note's name is not ready for its create ([`Batch::prepare`]).
enum Unready {
    /// A file has the name.
    Taken,
    /// The proof refused, in these words, or the editors are closing.
    Refused(String),
}

/// One outcome slot per note of the plan, in input order. A slot is filled
/// once: by its note's failed lookup ahead of its chunk's admission, by its
/// turn, or by its chunk's refusal, which fills only the slots still
/// empty. The answer's lists are read from the slots, so each contact is in
/// one of them, once.
struct Outcomes(Vec<Option<ImportOutcome>>);

impl Outcomes {
    fn new(notes: usize) -> Self {
        Self(vec![None; notes])
    }

    /// Whether note `index` has no outcome yet.
    fn is_open(&self, index: usize) -> bool {
        matches!(self.0.get(index), Some(None))
    }

    fn set(&mut self, index: usize, outcome: ImportOutcome) {
        if let Some(slot) = self.0.get_mut(index) {
            *slot = Some(outcome);
        }
    }

    /// Fail each of `notes` that has no outcome yet with `reason`, its
    /// chunk's refusal.
    fn refuse<'a>(
        &mut self,
        notes: impl Iterator<Item = (usize, &'a PlannedContact)>,
        reason: &str,
    ) {
        for (index, note) in notes {
            if self.is_open(index) {
                self.set(index, failed(note, reason.to_owned()));
            }
        }
    }

    /// The outcomes, in input order.
    fn into_input_order(self) -> Vec<ImportOutcome> {
        self.0.into_iter().flatten().collect()
    }
}

/// Every folder below the root that the notes are built on, from a look
/// that found `existing` the deepest folder there: each folder from the top
/// down to it, spelled as [`crate::path_gate::ProvisionalFolders`] holds them,
/// and none where that is the root.
fn built_on(existing: &str) -> Vec<String> {
    let mut folders: Vec<String> = Vec::new();
    for name in existing.split('/').filter(|name| !name.is_empty()) {
        let folder = match folders.last() {
            Some(above) => format!("{above}/{name}"),
            None => name.to_owned(),
        };
        folders.push(folder);
    }
    folders
}

fn failed(note: &PlannedContact, reason: String) -> ImportOutcome {
    ImportOutcome::Failed {
        name: note.display_name().to_owned(),
        reason,
    }
}

fn skipped(path: &str) -> ImportOutcome {
    ImportOutcome::Skipped {
        path: path.to_owned(),
        reason: "exists".into(),
    }
}

/// A note failed `path busy`, the gate's busy answer's words.
async fn busy(note: &PlannedContact) -> ImportOutcome {
    failed(note, reason_of(path_busy_response()).await)
}

/// The words of a classic write refused by a close of the editors, which a
/// note's write refused so fails with.
async fn write_frozen() -> String {
    reason_of(editors_frozen_response("write")).await
}

/// The words a note fails with where an answer refused it: the answer's
/// JSON `error`, or its status where its body has none.
async fn reason_of(response: Response) -> String {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|body| body.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| status.to_string())
}

/// A test's step at one point of a contacts import: it acts as another
/// program there (moves a file or a folder, raises or lets go a freeze, a
/// key or a streamed write's hold of a folder), or holds the import there
/// until the test lets it go. Keyed by the workspace's root, the import's
/// folder as its plan spells it, and the point; a step runs once, in the
/// next import into that folder to reach its point.
#[cfg(test)]
mod import_step {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    /// A point of the import. `usize` is the chunk's number, 1 for the
    /// first.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) enum At {
        /// Right before the chunk's admission: after the first chunk's look
        /// at its folders, and after a later chunk's lookups.
        Plan(usize),
        /// In the job that looks at the chunk's folders under its
        /// admission, once it has looked.
        Looked(usize),
        /// In the first chunk's job that makes the folders, before its look
        /// at the editors' close.
        Folders,
        /// Before a later chunk's lookups.
        Gap(usize),
        /// The chunk admitted: the first once its folders job has returned,
        /// a later one right after its admission.
        Admitted(usize),
        /// After a note's look at the editors' close ahead of the proof that
        /// its name is free, before the proof.
        Proof,
        /// In the job that writes a note, before its look at the editors'
        /// close.
        Publish,
    }

    type Step = Box<dyn FnOnce() + Send>;
    type Steps = HashMap<(PathBuf, String, At), Step>;

    static STEPS: LazyLock<Mutex<Steps>> = LazyLock::new(Default::default);

    pub(super) fn set(root: &Path, dir: &str, at: At, step: impl FnOnce() + Send + 'static) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((root.to_owned(), dir.to_owned(), at), Box::new(step));
    }

    fn take(root: &Path, dir: &str, at: At) -> Option<Step> {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(root.to_owned(), dir.to_owned(), at))
    }

    /// Drop a step no import reached, and say whether there was one.
    pub(super) fn unset(root: &Path, dir: &str, at: At) -> bool {
        take(root, dir, at).is_some()
    }

    /// Run the step on the calling thread, a job of the blocking pool's.
    pub(super) fn run_now(root: &Path, dir: &str, at: At) {
        if let Some(step) = take(root, dir, at) {
            step();
        }
    }

    /// Run the step on the blocking pool: it may wait for its test, which
    /// the runtime runs.
    pub(super) async fn run(root: &Path, dir: &str, at: At) {
        if let Some(step) = take(root, dir, at) {
            tokio::task::spawn_blocking(step)
                .await
                .expect("a contacts import's step returns");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::FromRequest;
    use axum::http::{header, Request, StatusCode};
    use axum::response::Response;
    use chan_workspace::Workspace;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::super::test_support::{issued, minted_admit, request_admissions};
    use super::import_step::{self, At};
    use crate::extract::Multipart;
    use crate::path_gate::collab_sessions::FreezeHold;
    use crate::path_gate::doc_sessions::{DocAttachHandle, DocSession};
    use crate::path_gate::endpoint::PostContactsImport;
    use crate::path_gate::witness::AdmissionRecord;
    use crate::path_gate::{top_level, Op, ProvisionalHold};
    use crate::routes::files::MutationWindowQuery;
    use crate::self_writes::SelfWriteOrigin;
    use crate::state::AppState;

    /// How long a test waits for a step of an import before it fails.
    const BOUND: Duration = Duration::from_secs(10);

    /// A note's reason where its path is busy.
    const BUSY: &str = "path busy";

    /// A note's reason where a close of the editors refused its write.
    const WRITE_FROZEN: &str = "the workspace is closing or being reset, so the write was not \
                                applied; retry once it is open";

    /// The import's answer to a close of the editors before its folders
    /// are made.
    const IMPORT_FROZEN: &str = "the workspace is closing or being reset, so the contacts \
                                 import was not applied; retry once it is open";

    /// A note's reason where its session took the text and its file is not
    /// known to hold it.
    const UNFLUSHED: &str =
        "the document's session applied the text; disk publication is unconfirmed";

    /// A note's reason where its folder, `Contacts`, is gone.
    const CONTACTS_GONE: &str = "io error: not found: Contacts";

    const BOUNDARY: &str = "contacts-import";

    /// A served tenant over an empty workspace, with the bearer token the
    /// requests below carry. Its self-write notes outlive a slow run, so a
    /// test reads a note or its absence, never its expiry.
    fn app() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<AppState>,
        Arc<Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            self_writes: Arc::new(crate::self_writes::SelfWrites::with_window(
                Duration::from_secs(600),
            )),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        (cfg, root, state, workspace)
    }

    /// One request's status, `Retry-After` and JSON body.
    type Answer = (StatusCode, Option<String>, Value);

    async fn answer_of(response: Response) -> Answer {
        let status = response.status();
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            retry,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn respond(state: &Arc<AppState>, request: Request<Body>) -> Answer {
        let response = crate::router(Arc::clone(state))
            .oneshot(request)
            .await
            .unwrap();
        answer_of(response).await
    }

    /// One JSON or text request of the file routes through the router.
    async fn answered(state: &Arc<AppState>, method: &str, uri: &str, body: String) -> Answer {
        let content_type = if method == "POST" {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        respond(state, request).await
    }

    /// POST `/api/contacts/import` with `query` (`""` or `?w=..`) and a
    /// multipart body.
    async fn post_import(state: &Arc<AppState>, query: &str, body: Vec<u8>) -> Answer {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/contacts/import{query}"))
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        respond(state, request).await
    }

    /// A multipart body of `parts`, each a name and its bytes; `file` is
    /// sent as a CSV file.
    fn form(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in parts {
            body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
            if *name == "file" {
                body.extend_from_slice(
                    b"Content-Disposition: form-data; name=\"file\"; filename=\"contacts.csv\"\r\n\
                      Content-Type: text/csv\r\n\r\n",
                );
            } else {
                body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                );
            }
            body.extend_from_slice(value);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    /// A Google CSV of one contact per name.
    fn csv(names: &[String]) -> Vec<u8> {
        let mut csv = String::from("Name\n");
        for name in names {
            csv.push_str(name);
            csv.push('\n');
        }
        csv.into_bytes()
    }

    /// Import a contact per name into `dir`.
    async fn import(
        state: &Arc<AppState>,
        query: &str,
        dir: &str,
        names: &[String],
        overwrite: bool,
    ) -> Answer {
        let overwrite = if overwrite { "true" } else { "false" };
        let body = form(&[
            ("file", csv(names).as_slice()),
            ("dest_dir", dir.as_bytes()),
            ("overwrite", overwrite.as_bytes()),
        ]);
        post_import(state, query, body).await
    }

    /// [`import`] on a task of its own, with no window.
    fn spawn_import(
        state: &Arc<AppState>,
        dir: &str,
        names: Vec<String>,
        overwrite: bool,
    ) -> tokio::task::JoinHandle<Answer> {
        let (state, dir) = (Arc::clone(state), dir.to_owned());
        tokio::spawn(async move { import(&state, "", &dir, &names, overwrite).await })
    }

    /// The display name of contact `n`, which is its note's name.
    fn name(n: usize) -> String {
        format!("N{n:03}")
    }

    fn names(numbers: RangeInclusive<usize>) -> Vec<String> {
        numbers.map(name).collect()
    }

    /// The path of contact `n`'s note in `dir`.
    fn note(dir: &str, n: usize) -> String {
        format!("{dir}/{}.md", name(n))
    }

    fn notes(dir: &str, numbers: impl IntoIterator<Item = usize>) -> Vec<String> {
        numbers.into_iter().map(|n| note(dir, n)).collect()
    }

    /// The `failed` entries of contacts `numbers`, each with `reason`.
    fn failed(numbers: impl IntoIterator<Item = usize>, reason: &str) -> Vec<Value> {
        numbers
            .into_iter()
            .map(|n| json!({ "name": name(n), "reason": reason }))
            .collect()
    }

    /// An import's answer with these lists and no warning.
    fn listed(
        wrote: Vec<String>,
        overwrote: Vec<String>,
        skipped: Vec<Value>,
        failed: Vec<Value>,
    ) -> Answer {
        (
            StatusCode::OK,
            None,
            json!({
                "wrote": wrote,
                "overwrote": overwrote,
                "skipped": skipped,
                "failed": failed,
                "warnings": [],
            }),
        )
    }

    /// The answer of an import that wrote `paths` and nothing else.
    fn wrote(paths: Vec<String>) -> Answer {
        listed(paths, vec![], vec![], vec![])
    }

    /// The answer of an import refused as busy: 503 `path_busy` with
    /// `Retry-After`, in the gate's words.
    fn busy() -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({ "error": "path busy", "code": "path_busy" }),
        )
    }

    /// The answer of an import refused by a close of the editors.
    fn import_frozen() -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({ "error": IMPORT_FROZEN }),
        )
    }

    /// Whether `text` is the note an import renders for contact `n`.
    fn is_body(text: &str, n: usize) -> bool {
        text.starts_with("---\n") && text.contains(&format!("\n# {}\n", name(n)))
    }

    /// The names a directory holds, sorted, or `None` where it is missing.
    fn entries(dir: &Path) -> Option<Vec<String>> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .ok()?
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        Some(names)
    }

    /// A value a test's step puts or takes, shared with the test.
    type Kept<T> = Arc<Mutex<Option<T>>>;

    fn kept<T>(value: Option<T>) -> Kept<T> {
        Arc::new(Mutex::new(value))
    }

    /// A step that begins a close of the documents' editors and keeps its
    /// hold in `hold`.
    fn freeze_into(state: &Arc<AppState>, hold: &Kept<FreezeHold>) -> impl FnOnce() + Send {
        let (state, hold) = (Arc::clone(state), Arc::clone(hold));
        move || *hold.lock().unwrap() = Some(state.workspace.docs.freeze())
    }

    /// A step that lets go of what `kept` holds.
    fn let_go<T: Send + 'static>(kept: &Kept<T>) -> impl FnOnce() + Send {
        let kept = Arc::clone(kept);
        move || drop(kept.lock().unwrap().take())
    }

    /// A streamed write's hold of `folders` as provisional, which the test
    /// takes as that write would.
    fn provisional(state: &Arc<AppState>, folders: &[&str]) -> ProvisionalHold {
        let folders: Vec<String> = folders.iter().map(|folder| folder.to_string()).collect();
        state.workspace.provisional.hold(&folders)
    }

    type Frames = tokio::sync::mpsc::UnboundedReceiver<String>;

    /// The frames a page heard since the last look.
    fn drain(frames: &mut Frames) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Ok(raw) = frames.try_recv() {
            heard.push(serde_json::from_str(&raw).unwrap());
        }
        heard
    }

    /// How many `$http` updates a page heard since the last look.
    fn http_updates(frames: &mut Frames) -> usize {
        drain(frames)
            .iter()
            .filter(|frame| {
                frame["type"] == "updates" && frame["updates"][0]["clientID"] == "$http"
            })
            .count()
    }

    /// A page's first attach to `path`, its snapshot already read.
    async fn attach_page(state: &Arc<AppState>, path: &str) -> (DocAttachHandle, Frames) {
        let workspace = state.workspace.test_workspace().unwrap();
        let mut page = state
            .workspace
            .docs
            .attach(&workspace, path, "w-page", None)
            .await
            .expect("attach");
        let mut frames = page.take_frames();
        assert!(
            !drain(&mut frames).is_empty(),
            "fixture: the page's snapshot"
        );
        (page, frames)
    }

    /// A page's live session at `path` in conflict with its file, and the
    /// words a classic write of it is refused with, its 409.
    async fn conflicted(
        state: &Arc<AppState>,
        workspace: &Workspace,
        path: &str,
    ) -> (DocAttachHandle, Frames, String) {
        workspace.write_text(path, "base\n").unwrap();
        let (page, mut frames) = attach_page(state, path).await;
        let session = Arc::clone(page.session());
        session.apply_replace("c-1", "local\n").unwrap();
        workspace.write_text(path, "disk\n").unwrap();
        let stat = workspace.stat(path).unwrap();
        session.test_force_conflict("disk\n".into(), &stat);
        let (status, _, refusal) =
            answered(state, "PUT", &format!("/api/fs/{path}"), "local\n".into()).await;
        assert_eq!(
            (status, refusal["code"].clone()),
            (StatusCode::CONFLICT, json!("write_conflict")),
            "fixture: the classic write's refusal"
        );
        drain(&mut frames);
        let words = refusal["error"].as_str().unwrap().to_owned();
        (page, frames, words)
    }

    /// A file at `path` and a history stored for it with no live session,
    /// installed ahead of the tenant's first inventory; the reader answers
    /// the history and its version from the store alone, so it reads the
    /// same with the file gone.
    fn cold_history(workspace: &Arc<Workspace>, path: &str) -> impl Fn() -> Option<(String, u64)> {
        let workspace = Arc::clone(workspace);
        let path = path.to_owned();
        workspace.write_text(&path, "same").unwrap();
        let stat = workspace.stat(&path).unwrap();
        let id = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            &path,
            b"same",
            stat.mtime_ns,
            7,
        );
        let read = move || {
            crate::path_gate::doc_sessions::cold_authority(&workspace, &path, "same", &stat)
        };
        assert_eq!(read(), Some((id, 7)), "fixture: the history is stored");
        read
    }

    /// A session whose file is gone and that the watcher's look turned
    /// removed, with its page attached.
    async fn removed_session(
        state: &Arc<AppState>,
        root: &Path,
        path: &str,
    ) -> (DocAttachHandle, Arc<DocSession>) {
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};

        let workspace = state.workspace.test_workspace().unwrap();
        let (page, _frames) = attach_page(state, path).await;
        let session = Arc::clone(page.session());
        std::fs::remove_file(root.join(path)).unwrap();
        state
            .workspace
            .docs
            .reconcile_event(
                &workspace,
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default()),
            )
            .await;
        session.test_backdate_pending_removal();
        state.workspace.docs.reconcile_pending(&workspace).await;
        assert!(session.is_removed(), "fixture: the session is removed");
        (page, session)
    }

    /// Whether `session` is still the registry's session at `path`.
    fn registered(state: &Arc<AppState>, path: &str, session: &Arc<DocSession>) -> bool {
        state
            .workspace
            .docs
            .get(path)
            .is_some_and(|live| Arc::ptr_eq(&live, session))
    }

    /// Wait for `done`, failing where it does not come within [`BOUND`].
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + BOUND;
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// An import held at a step: the step says it is there, then waits to
    /// be let go.
    struct Held {
        entered: tokio::sync::oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn hold_at(workspace: &Workspace, dir: &str, at: At) -> Held {
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        import_step::set(workspace.root(), dir, at, move || {
            let _ = entered_tx.send(());
            let _ = released.recv_timeout(BOUND);
        });
        Held { entered, release }
    }

    /// Wait until the import `request` runs reaches its held step, failing
    /// where it answers first.
    async fn reach(
        request: &mut tokio::task::JoinHandle<Answer>,
        entered: tokio::sync::oneshot::Receiver<()>,
    ) {
        tokio::select! {
            answer = request => panic!("the import answered before its step: {answer:?}"),
            reached = tokio::time::timeout(BOUND, entered) => {
                reached.expect("the import reaches its step").unwrap()
            }
        }
    }

    async fn answer_within(request: tokio::task::JoinHandle<Answer>) -> Answer {
        tokio::time::timeout(BOUND, request)
            .await
            .expect("the import answers once let go")
            .unwrap()
    }

    // ---- the runtime and the requests a body could not start -------------

    /// The import's writes run on the blocking pool: with the pool held the
    /// request does not end, and the note's write runs off the runtime's
    /// thread.
    #[test]
    fn the_import_writes_each_note_on_the_blocking_pool() {
        use crate::path_gate::collab_sessions::worked_on;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_cfg, _root, state, _workspace) = app();
            let written = worked_on::watch(&note("pool-import", 1));
            let answer = crate::state::test_support::assert_uses_blocking_pool(import(
                &state,
                "",
                "pool-import",
                &names(1..=1),
                false,
            ))
            .await;
            let here = std::thread::current().id();
            let off_runtime: Vec<bool> = written.try_iter().map(|thread| thread != here).collect();
            assert_eq!(
                (answer, off_runtime),
                (wrote(notes("pool-import", [1])), vec![true]),
                "(the answer, whether each write of the note ran off the runtime's thread)"
            );
        });
    }

    /// The refusals of a request whose parts cannot start an import are as
    /// they were, with nothing written.
    #[tokio::test]
    async fn a_request_that_cannot_start_an_import_is_refused_with_nothing_written() {
        let (_cfg, root, state, _workspace) = app();
        let contacts = csv(&names(1..=1));
        let contacts = contacts.as_slice();
        let mut readings: Vec<(&str, Answer)> = Vec::new();
        let mut expected: Vec<(&str, Answer)> = Vec::new();
        for (arm, body, refusal) in [
            (
                "no file",
                form(&[("dest_dir", &b"Contacts"[..])]),
                "missing `file` part in multipart body",
            ),
            (
                "no folder",
                form(&[("file", contacts)]),
                "missing `dest_dir` part in multipart body",
            ),
            (
                "an unknown provider",
                form(&[
                    ("file", contacts),
                    ("dest_dir", &b"Contacts"[..]),
                    ("provider", &b"outlook"[..]),
                ]),
                "unknown provider: outlook",
            ),
        ] {
            readings.push((arm, post_import(&state, "", body).await));
            expected.push((
                arm,
                (StatusCode::BAD_REQUEST, None, json!({ "error": refusal })),
            ));
        }
        let (status, retry, body) = post_import(
            &state,
            "",
            form(&[
                ("file", &b"Name\n\xff\xfe\n"[..]),
                ("dest_dir", &b"Contacts"[..]),
            ]),
        )
        .await;
        readings.push((
            "a CSV that does not parse",
            (
                status,
                retry,
                json!(body["error"]
                    .as_str()
                    .is_some_and(|said| said.starts_with("csv parse: "))),
            ),
        ));
        expected.push((
            "a CSV that does not parse",
            (StatusCode::BAD_REQUEST, None, json!(true)),
        ));
        assert_eq!(
            (readings, entries(root.path())),
            (expected, Some(vec![])),
            "per request: (its answer), then what the workspace holds"
        );
    }

    // ---- what holds a note's name ------------------------------------------

    /// A live session at a note's name takes the note as a write of its
    /// own: one `$http` step of its history, flushed, so the file and the
    /// session agree.
    #[tokio::test]
    async fn a_live_session_takes_an_imported_note_as_its_own_write() {
        let (_cfg, _root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "old\n").unwrap();
        let (page, mut frames) = attach_page(&state, &path).await;
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        let text = workspace.read_text(&path).unwrap();
        let view = page.session().http_read_view();
        assert_eq!(
            (
                answer,
                is_body(&text, 1),
                view.content == text,
                http_updates(&mut frames),
            ),
            (listed(vec![], vec![path], vec![], vec![]), true, true, 1),
            "(the answer, the file holds the note, the session holds it too, the $http updates \
             the page heard)"
        );
    }

    /// A history stored for a note's name with no live session is loaded
    /// before the chunk is admitted, and its session takes the note at the
    /// history's next version.
    #[tokio::test]
    async fn a_stored_history_is_loaded_before_the_admission_and_takes_the_note() {
        let (_cfg, _root, state, workspace) = app();
        let path = note("Contacts", 1);
        let stored = cold_history(&workspace, &path);
        let (history, _) = stored().unwrap();
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        let text = workspace.read_text(&path).unwrap();
        let session = state.workspace.docs.get(&path).map(|session| {
            let view = session.http_read_view();
            (view.content == text, view.authority_version, view.epoch)
        });
        assert_eq!(
            (answer, is_body(&text, 1), session),
            (
                listed(vec![], vec![path], vec![], vec![]),
                true,
                Some((true, 8, Some(history)))
            ),
            "(the answer, the file holds the note, the loaded session: holds the file's text, \
             its version, its history)"
        );
    }

    /// A session in conflict at a note's name refuses the note as it
    /// refuses a classic write, the 409's words its reason, with the file
    /// and the session as they were; the other notes land.
    #[tokio::test]
    async fn a_session_in_conflict_fails_its_note_and_the_other_notes_land() {
        let (_cfg, _root, state, workspace) = app();
        let path = note("Contacts", 1);
        let (page, mut frames, refused) = conflicted(&state, &workspace, &path).await;
        let before = page.session().http_read_view();
        let answer = import(&state, "", "Contacts", &names(1..=2), true).await;
        let after = page.session().http_read_view();
        assert_eq!(
            (
                answer,
                workspace.read_text(&path).unwrap(),
                (after.content, after.authority_version),
                http_updates(&mut frames),
            ),
            (
                listed(
                    notes("Contacts", [2]),
                    vec![],
                    vec![],
                    failed([1], &refused)
                ),
                "disk\n".to_string(),
                (before.content, before.authority_version),
                0,
            ),
            "(the answer, the file, the session's text and version, the $http updates the page \
             heard)"
        );
    }

    /// A file and its page that arrive at a free name after the plan and
    /// before the chunk's admission take the note through the session: the
    /// name is the contact's own, so its session is asked whatever the plan
    /// saw.
    #[tokio::test]
    async fn a_file_and_page_that_arrive_before_the_admission_take_the_note_through_the_session() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let path = note("Contacts", 1);
        let held = hold_at(&workspace, "Contacts", At::Plan(1));
        let mut request = spawn_import(&state, "Contacts", names(1..=1), true);
        reach(&mut request, held.entered).await;
        std::fs::write(root.path().join(&path), "theirs\n").unwrap();
        let (page, mut frames) = attach_page(&state, &path).await;
        held.release.send(()).unwrap();
        let answer = answer_within(request).await;
        let text = workspace.read_text(&path).unwrap();
        let view = page.session().http_read_view();
        assert_eq!(
            (
                answer,
                is_body(&text, 1),
                view.content == text,
                http_updates(&mut frames),
            ),
            (listed(vec![], vec![path], vec![], vec![]), true, true, 1),
            "(the answer, the file holds the note, the session holds it too, the $http updates \
             the page heard)"
        );
    }

    /// A history stored for a free name whose file is gone is retired under
    /// the chunk's admission and the note created, whether or not the
    /// import overwrites.
    #[tokio::test]
    async fn a_gone_history_at_a_free_name_is_retired_and_the_note_created() {
        type Reading = (bool, Answer, bool, Option<(String, u64)>, bool);
        let mut readings: Vec<Reading> = Vec::new();
        let mut expected: Vec<Reading> = Vec::new();
        for overwrite in [false, true] {
            let (_cfg, root, state, workspace) = app();
            let path = note("Contacts", 1);
            let stored = cold_history(&workspace, &path);
            std::fs::remove_file(root.path().join(&path)).unwrap();
            let answer = import(&state, "", "Contacts", &names(1..=1), overwrite).await;
            readings.push((
                overwrite,
                answer,
                workspace
                    .read_text(&path)
                    .is_ok_and(|text| is_body(&text, 1)),
                stored(),
                state.workspace.docs.get(&path).is_none(),
            ));
            expected.push((overwrite, wrote(vec![path]), true, None, true));
        }
        assert_eq!(
            readings, expected,
            "per overwrite: (the answer, the file holds the note, the history stored, no session)"
        );
    }

    /// A removed session at a free name is evicted under the chunk's
    /// admission and the note created.
    #[tokio::test]
    async fn a_removed_session_with_no_file_is_evicted_and_the_note_created() {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "old\n").unwrap();
        let (_page, session) = removed_session(&state, root.path(), &path).await;
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        assert_eq!(
            (
                answer,
                workspace
                    .read_text(&path)
                    .is_ok_and(|text| is_body(&text, 1)),
                state.workspace.docs.get(&path).is_none(),
                session.is_removed(),
            ),
            (wrote(vec![path]), true, true, true),
            "(the answer, the file holds the note, no session at the path, the old session \
             still removed)"
        );
    }

    /// A removed session at a name whose file is back is the reaper's to
    /// settle: the note fails `path busy`, and neither the file nor the
    /// session is touched.
    #[tokio::test]
    async fn a_removed_session_over_a_file_that_is_back_fails_its_note_as_busy() {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "old\n").unwrap();
        let (_page, session) = removed_session(&state, root.path(), &path).await;
        std::fs::write(root.path().join(&path), "theirs\n").unwrap();
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        assert_eq!(
            (
                answer,
                workspace.read_text(&path).unwrap(),
                session.is_removed(),
                registered(&state, &path, &session),
            ),
            (
                listed(vec![], vec![], vec![], failed([1], BUSY)),
                "theirs\n".to_string(),
                true,
                true
            ),
            "(the answer, the file, the session removed, still the registry's)"
        );
    }

    /// A file put back at a removed session's name after the look, by the
    /// proof that the name is free, fails the note `path busy` the same
    /// way.
    #[tokio::test]
    async fn a_file_back_at_a_removed_sessions_name_by_the_proof_fails_its_note_as_busy() {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "old\n").unwrap();
        let (_page, session) = removed_session(&state, root.path(), &path).await;
        import_step::set(workspace.root(), "Contacts", At::Proof, {
            let file = root.path().join(&path);
            move || std::fs::write(file, "theirs\n").unwrap()
        });
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        assert_eq!(
            (
                import_step::unset(workspace.root(), "Contacts", At::Proof),
                answer,
                workspace.read_text(&path).ok(),
                session.is_removed(),
                registered(&state, &path, &session),
            ),
            (
                false,
                listed(vec![], vec![], vec![], failed([1], BUSY)),
                Some("theirs\n".to_string()),
                true,
                true
            ),
            "(the proof's step still set, the answer, the file, the session removed, still the \
             registry's)"
        );
    }

    /// A name the plan found taken is skipped without overwrite, with its
    /// session not asked and no self-write noted.
    #[tokio::test]
    async fn a_taken_name_without_overwrite_is_skipped_with_its_session_unasked() {
        let (_cfg, _root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "theirs\n").unwrap();
        let (page, mut frames) = attach_page(&state, &path).await;
        let version = page.session().http_read_view().authority_version;
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        assert_eq!(
            (
                answer,
                workspace.read_text(&path).unwrap(),
                state.self_writes.origin(&path),
                drain(&mut frames).len(),
                page.session().http_read_view().authority_version,
            ),
            (
                listed(
                    vec![],
                    vec![],
                    vec![json!({ "path": path, "reason": "exists" })],
                    vec![]
                ),
                "theirs\n".to_string(),
                SelfWriteOrigin::Unnoted,
                0,
                version,
            ),
            "(the answer, the file, its self-write note, the frames the page heard, the \
             session's version)"
        );
    }

    /// A note with a suffixed name only creates, also where the import
    /// overwrites: a file and its page that take that name after the plan
    /// keep it, the note skipped and the session unasked, while the
    /// contact's own name is written.
    #[tokio::test]
    async fn a_suffixed_note_never_replaces_a_file_and_page_that_take_its_name() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let suffixed = format!("Contacts/{} (2).md", name(1));
        let held = hold_at(&workspace, "Contacts", At::Plan(1));
        let mut request = spawn_import(&state, "Contacts", vec![name(1), name(1)], true);
        reach(&mut request, held.entered).await;
        std::fs::write(root.path().join(&suffixed), "theirs\n").unwrap();
        let (page, mut frames) = attach_page(&state, &suffixed).await;
        let version = page.session().http_read_view().authority_version;
        held.release.send(()).unwrap();
        let answer = answer_within(request).await;
        assert_eq!(
            (
                answer,
                workspace.read_text(&suffixed).unwrap(),
                state.self_writes.origin(&suffixed),
                drain(&mut frames).len(),
                page.session().http_read_view().authority_version,
            ),
            (
                listed(
                    notes("Contacts", [1]),
                    vec![],
                    vec![json!({ "path": suffixed, "reason": "exists" })],
                    vec![]
                ),
                "theirs\n".to_string(),
                SelfWriteOrigin::Unnoted,
                0,
                version,
            ),
            "(the answer, the suffixed name's file, its self-write note, the frames its page \
             heard, its session's version)"
        );
    }

    /// A file another program puts at a free name as the proof that the name
    /// is free runs: a note that replaces its contact's own name, with
    /// nothing else holding it, goes on and is written over the file, noted
    /// for the window; a note that only creates is skipped, their bytes kept
    /// and no self-write noted.
    #[tokio::test]
    async fn a_file_put_at_a_free_name_by_the_proof_is_replaced_only_with_overwrite() {
        type Reading = (bool, Answer, bool, bool, SelfWriteOrigin);
        let mut readings: Vec<Reading> = Vec::new();
        let mut expected: Vec<Reading> = Vec::new();
        for overwrite in [true, false] {
            let (_cfg, root, state, workspace) = app();
            let path = note("Contacts", 1);
            let file = root.path().join(&path);
            import_step::set(workspace.root(), "Contacts", At::Proof, {
                let file = file.clone();
                move || std::fs::write(file, "theirs\n").unwrap()
            });
            let answer = import(&state, "?w=w1", "Contacts", &names(1..=1), overwrite).await;
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            readings.push((
                overwrite,
                answer,
                is_body(&text, 1),
                text == "theirs\n",
                state.self_writes.origin(&path),
            ));
            expected.push(if overwrite {
                (
                    overwrite,
                    listed(vec![], vec![path], vec![], vec![]),
                    true,
                    false,
                    SelfWriteOrigin::Window("w1".to_string()),
                )
            } else {
                (
                    overwrite,
                    listed(
                        vec![],
                        vec![],
                        vec![json!({ "path": path, "reason": "exists" })],
                        vec![],
                    ),
                    false,
                    true,
                    SelfWriteOrigin::Unnoted,
                )
            });
        }
        assert_eq!(
            readings, expected,
            "per overwrite: (the answer, the file holds the note, the file holds their bytes, its \
             self-write note)"
        );
    }

    /// The ordinary re-import: plain files at two contacts' own names, with
    /// no session and no history, are replaced with overwrite and noted for
    /// the window, and the third note created; the same import without
    /// overwrite skips all three and keeps their bytes.
    #[tokio::test]
    async fn a_reimport_replaces_plain_files_with_overwrite_and_skips_them_without() {
        let (_cfg, root, state, workspace) = app();
        for n in [1, 2] {
            workspace.write_text(&note("Contacts", n), "old\n").unwrap();
        }
        let replaced = import(&state, "?w=w1", "Contacts", &names(1..=3), true).await;
        let read = |n: usize| {
            std::fs::read_to_string(root.path().join(note("Contacts", n))).unwrap_or_default()
        };
        let bodies: Vec<bool> = (1..=3).map(|n| is_body(&read(n), n)).collect();
        let origins: Vec<SelfWriteOrigin> = (1..=3)
            .map(|n| state.self_writes.origin(&note("Contacts", n)))
            .collect();
        let before: Vec<String> = (1..=3).map(read).collect();
        let skipped = import(&state, "", "Contacts", &names(1..=3), false).await;
        let after: Vec<String> = (1..=3).map(read).collect();
        assert_eq!(
            (replaced, bodies, origins, skipped, before == after),
            (
                listed(
                    notes("Contacts", [3]),
                    notes("Contacts", [1, 2]),
                    vec![],
                    vec![]
                ),
                vec![true; 3],
                vec![SelfWriteOrigin::Window("w1".to_string()); 3],
                listed(
                    vec![],
                    vec![],
                    (1..=3)
                        .map(|n| json!({ "path": note("Contacts", n), "reason": "exists" }))
                        .collect(),
                    vec![]
                ),
                true,
            ),
            "(the answer with overwrite, whether each file holds its note, each note's self-write \
             note, the answer without overwrite, the bytes kept)"
        );
    }

    #[tokio::test]
    async fn a_contact_refuses_a_dirty_drawing_at_a_free_name() {
        let (_cfg, root, state, _workspace) = app();
        let path = note("Contacts", 1);
        let canvas = crate::path_gate::http::files::dirty_drawing_at_free_name(&state, &path).await;
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let reason = "io error: document removal is unsettled";
        assert_eq!(answer, listed(vec![], vec![], vec![], failed([1], reason)));
        assert_eq!(
            canvas.session().http_write_view().conflict_mtime_ns,
            Some(None)
        );
        assert!(!root.path().join(&path).exists());
        assert_eq!(state.self_writes.origin(&path), SelfWriteOrigin::Unnoted);
    }

    // ---- a close of the editors ---------------------------------------------

    /// A close of the editors under way refuses the import, 503 with
    /// `Retry-After`, and nothing is made.
    #[tokio::test]
    async fn a_close_of_the_editors_refuses_the_import_with_nothing_made() {
        let (_cfg, root, state, _workspace) = app();
        let _frozen = state.workspace.docs.freeze();
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        assert_eq!(
            (answer, root.path().join("Contacts").exists()),
            (import_frozen(), false),
            "(the answer, the folder made)"
        );
    }

    /// A close that begins while the first chunk looks at its folders under
    /// its admission refuses the import before the folders' job starts:
    /// held until that job's step, it would be let go there.
    #[tokio::test]
    async fn a_close_begun_during_the_folder_look_refuses_the_import_before_the_folders_job() {
        let (_cfg, root, state, workspace) = app();
        let hold = kept(None);
        import_step::set(
            workspace.root(),
            "Contacts",
            At::Looked(1),
            freeze_into(&state, &hold),
        );
        import_step::set(workspace.root(), "Contacts", At::Folders, let_go(&hold));
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let held = hold.lock().unwrap().take().is_some();
        assert_eq!(
            (
                held,
                import_step::unset(workspace.root(), "Contacts", At::Folders),
                answer,
                root.path().join("Contacts").exists(),
            ),
            (true, true, import_frozen(), false),
            "(the close held to the answer, the folders' step left unrun, the answer, the folder \
             made)"
        );
    }

    /// A close that begins as the folders' job starts is seen by that job
    /// before its first mkdir.
    #[tokio::test]
    async fn a_close_begun_as_the_folders_job_starts_makes_no_folder() {
        let (_cfg, root, state, workspace) = app();
        let hold = kept(None);
        import_step::set(
            workspace.root(),
            "Contacts",
            At::Folders,
            freeze_into(&state, &hold),
        );
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let held = hold.lock().unwrap().take().is_some();
        assert_eq!(
            (held, answer, root.path().join("Contacts").exists()),
            (true, import_frozen(), false),
            "(the close began at the step, the answer, the folder made)"
        );
    }

    /// A close that begins as a note's write starts fails that note with
    /// nothing written and its self-write note withdrawn; the folder the
    /// import made stays.
    #[tokio::test]
    async fn a_close_begun_as_a_note_is_written_fails_it_and_keeps_the_folder() {
        let (_cfg, root, state, workspace) = app();
        let hold = kept(None);
        import_step::set(
            workspace.root(),
            "Contacts",
            At::Publish,
            freeze_into(&state, &hold),
        );
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let held = hold.lock().unwrap().take().is_some();
        let path = note("Contacts", 1);
        assert_eq!(
            (
                held,
                answer,
                root.path().join(&path).exists(),
                state.self_writes.origin(&path),
                entries(&root.path().join("Contacts")),
            ),
            (
                true,
                listed(vec![], vec![], vec![], failed([1], WRITE_FROZEN)),
                false,
                SelfWriteOrigin::Unnoted,
                Some(vec![]),
            ),
            "(the close began at the step, the answer, the note's file, its self-write note, \
             what the folder holds)"
        );
    }

    /// A close of the drawings' editors alone, which the proof that a name
    /// is free does not read, fails a note before its proof retires the
    /// history stored for its name.
    #[tokio::test]
    async fn a_drawings_close_fails_a_note_before_its_proof_retires_anything() {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 1);
        let stored = cold_history(&workspace, &path);
        std::fs::remove_file(root.path().join(&path)).unwrap();
        let hold = kept(None);
        import_step::set(workspace.root(), "Contacts", At::Admitted(1), {
            let (state, hold) = (Arc::clone(&state), Arc::clone(&hold));
            move || *hold.lock().unwrap() = Some(state.workspace.scenes.freeze())
        });
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let held = hold.lock().unwrap().take().is_some();
        assert_eq!(
            (
                held,
                answer,
                stored().is_some(),
                root.path().join(&path).exists()
            ),
            (
                true,
                listed(vec![], vec![], vec![], failed([1], WRITE_FROZEN)),
                true,
                false
            ),
            "(the close began at the step, the answer, the history still stored, the note's \
             file)"
        );
    }

    /// A close that the proof that a name is free finds fails the note,
    /// with nothing written: held until the note's write, it would be let
    /// go there.
    #[tokio::test]
    async fn a_close_the_proof_finds_fails_the_note_with_nothing_written() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let hold = kept(None);
        import_step::set(
            workspace.root(),
            "Contacts",
            At::Proof,
            freeze_into(&state, &hold),
        );
        import_step::set(workspace.root(), "Contacts", At::Publish, let_go(&hold));
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        let held = hold.lock().unwrap().take().is_some();
        assert_eq!(
            (
                held,
                import_step::unset(workspace.root(), "Contacts", At::Publish),
                answer,
                root.path().join(note("Contacts", 1)).exists(),
            ),
            (
                true,
                true,
                listed(vec![], vec![], vec![], failed([1], WRITE_FROZEN)),
                false
            ),
            "(the close held to the answer, the write's step left unrun, the answer, the note's \
             file)"
        );
    }

    /// A close met at a later chunk's head, once earlier chunks wrote their
    /// notes, fails each note of that chunk inside the 200 in the words of a
    /// write the close refused, not the import's own, and before the chunk
    /// asks for its admission; the import goes on with the next chunk.
    #[tokio::test]
    async fn a_close_at_a_later_chunks_head_fails_its_notes_as_refused_writes() {
        let (_cfg, root, state, workspace) = app();
        let hold = kept(None);
        import_step::set(
            workspace.root(),
            "Contacts",
            At::Gap(2),
            freeze_into(&state, &hold),
        );
        import_step::set(workspace.root(), "Contacts", At::Plan(2), || {});
        import_step::set(workspace.root(), "Contacts", At::Gap(3), let_go(&hold));
        let answer = import(&state, "", "Contacts", &names(1..=129), false).await;
        assert_eq!(
            (
                import_step::unset(workspace.root(), "Contacts", At::Plan(2)),
                hold.lock().unwrap().is_none(),
                answer,
                entries(&root.path().join("Contacts")).map(|names| names.len()),
            ),
            (
                true,
                true,
                listed(
                    notes("Contacts", (1..=64).chain([129])),
                    vec![],
                    vec![],
                    failed(65..=128, WRITE_FROZEN)
                ),
                Some(65),
            ),
            "(the second chunk's admission step still set, the close let go at the third chunk's \
             step, the answer, how many notes the folder holds)"
        );
    }

    // ---- the folders ---------------------------------------------------------

    /// A folder a streamed write still holds refuses the import, 503
    /// `path_busy`, with nothing written; once let go, the same import
    /// lands.
    #[tokio::test]
    async fn a_folder_a_streamed_write_holds_refuses_the_import_until_let_go() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let hold = provisional(&state, &["Contacts"]);
        let refused = import(&state, "", "Contacts", &names(1..=1), false).await;
        let at_refusal = entries(&root.path().join("Contacts"));
        drop(hold);
        let retried = import(&state, "", "Contacts", &names(1..=1), false).await;
        assert_eq!(
            (refused, at_refusal, retried),
            (busy(), Some(vec![]), wrote(notes("Contacts", [1]))),
            "(the answer while held, what the folder holds then, the retry's answer)"
        );
    }

    /// A held folder above a missing one refuses the import with nothing
    /// made.
    #[tokio::test]
    async fn a_held_folder_above_a_missing_one_refuses_the_import_with_nothing_made() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A").unwrap();
        let _hold = provisional(&state, &["A"]);
        let answer = import(&state, "", "A/Contacts", &names(1..=1), false).await;
        assert_eq!(
            (answer, entries(&root.path().join("A"))),
            (busy(), Some(vec![])),
            "(the answer, what A holds)"
        );
    }

    /// A streamed write that lets its hold of the folder go while the first
    /// chunk looks at its folders, after the mark taken before that look,
    /// refuses the import.
    #[tokio::test]
    async fn a_hold_let_go_during_the_folder_look_refuses_the_import() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let hold = kept(Some(provisional(&state, &["Contacts"])));
        import_step::set(workspace.root(), "Contacts", At::Looked(1), let_go(&hold));
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        assert_eq!(
            (
                hold.lock().unwrap().is_none(),
                answer,
                entries(&root.path().join("Contacts"))
            ),
            (true, busy(), Some(vec![])),
            "(the hold let go at the step, the answer, what the folder holds)"
        );
    }

    /// A folder removed between the first look and the admission is seen by
    /// the look under the lease, and the import plans again and makes it.
    #[tokio::test]
    async fn a_folder_removed_before_the_admission_is_planned_again_and_made() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A/B").unwrap();
        let removed = kept(None);
        import_step::set(workspace.root(), "A/B", At::Plan(1), {
            let (removed, folder) = (Arc::clone(&removed), root.path().join("A/B"));
            move || {
                std::fs::remove_dir(folder).unwrap();
                *removed.lock().unwrap() = Some(());
            }
        });
        let answer = import(&state, "", "A/B", &names(1..=1), false).await;
        assert_eq!(
            (
                removed.lock().unwrap().is_some(),
                answer,
                entries(&root.path().join("A/B")),
            ),
            (
                true,
                wrote(notes("A/B", [1])),
                Some(vec!["N001.md".to_string()])
            ),
            "(the step ran, the answer, what A/B holds)"
        );
    }

    /// A second change of the folders, under the second plan, refuses the
    /// import: 503 `path_busy`, nothing made, nothing held.
    #[tokio::test]
    async fn a_second_folder_change_answers_busy_with_nothing_made() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A/B").unwrap();
        import_step::set(workspace.root(), "A/B", At::Plan(1), {
            let (ws_root, folders) = (workspace.root().to_path_buf(), root.path().to_path_buf());
            move || {
                std::fs::remove_dir(folders.join("A/B")).unwrap();
                import_step::set(&ws_root, "A/B", At::Plan(1), move || {
                    std::fs::remove_dir(folders.join("A")).unwrap();
                });
            }
        });
        let answer = import(&state, "", "A/B", &names(1..=1), false).await;
        assert_eq!(
            (
                answer,
                root.path().join("A").exists(),
                state.workspace.gate.test_keys_in_use(),
                state.workspace.gate.fences().is_empty(),
            ),
            (busy(), false, 0, true),
            "(the answer, A there, the gate's keys in use, no fence raised)"
        );
    }

    /// A folder the import cannot make, here as another program puts a file
    /// at the second folder's name just before its mkdir, answers that
    /// error, and the folder made before it stays.
    #[tokio::test]
    async fn a_failed_mkdir_answers_its_error_and_keeps_the_folder_made_before_it() {
        let (_cfg, root, state, workspace) = app();
        let _hook = chan_workspace::judged_publish_hooks::set(&workspace.root().join("A/B"), {
            let file = root.path().join("A/B");
            move || std::fs::write(file, "theirs\n").unwrap()
        });
        let answer = import(&state, "", "A/B", &names(1..=1), false).await;
        let refused = answer_of(crate::error::err_from(
            &chan_workspace::ChanError::PathAlreadyExists("A/B".into()),
        ))
        .await;
        assert_eq!(
            (
                answer,
                root.path().join("A").is_dir(),
                std::fs::read_to_string(root.path().join("A/B")).ok(),
            ),
            (refused, true, Some("theirs\n".to_string())),
            "(the answer, A a folder, what A/B holds)"
        );
    }

    /// A folder removed between chunks is not made again: each note left
    /// fails with its absence, with no self-write note left.
    #[tokio::test]
    async fn a_folder_removed_between_chunks_fails_the_notes_left_and_is_not_made_again() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        import_step::set(workspace.root(), "Contacts", At::Gap(2), {
            let root = root.path().to_path_buf();
            move || std::fs::rename(root.join("Contacts"), root.join("Moved")).unwrap()
        });
        let answer = import(&state, "", "Contacts", &names(1..=65), false).await;
        assert_eq!(
            (
                answer,
                state.self_writes.origin(&note("Contacts", 65)),
                root.path().join("Contacts").exists(),
                entries(&root.path().join("Moved")).map(|names| names.len()),
            ),
            (
                listed(
                    notes("Contacts", 1..=64),
                    vec![],
                    vec![],
                    failed([65], CONTACTS_GONE)
                ),
                SelfWriteOrigin::Unnoted,
                false,
                Some(64),
            ),
            "(the answer, note 65's self-write note, the folder there again, how many notes the \
             moved folder holds)"
        );
    }

    /// What an import of 66 contacts with overwrite leaves where `Contacts`
    /// moves to `Moved` between its chunks, with a page's live session at
    /// note 65's name: (the answer, the moved note 65's file, what
    /// `Contacts` holds, how many entries `Moved` holds, the `$http` updates
    /// the page heard, the session's text).
    type MovedFolder = (
        Answer,
        String,
        Option<Vec<String>>,
        Option<usize>,
        usize,
        String,
    );

    /// [`MovedFolder`], over a note 65's file whose time is ordinary or,
    /// where `no_file_time`, set before the epoch, which a stat reads as no
    /// time.
    async fn import_while_the_folder_moves(no_file_time: bool) -> MovedFolder {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 65);
        workspace.write_text(&path, "before\n").unwrap();
        if no_file_time {
            std::fs::File::options()
                .write(true)
                .open(root.path().join(&path))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH - Duration::from_secs(86_400))
                .unwrap();
            assert_eq!(
                workspace.stat(&path).unwrap().mtime_ns,
                None,
                "fixture: no file time"
            );
        }
        let (page, mut frames) = attach_page(&state, &path).await;
        import_step::set(workspace.root(), "Contacts", At::Gap(2), {
            let root = root.path().to_path_buf();
            move || std::fs::rename(root.join("Contacts"), root.join("Moved")).unwrap()
        });
        let answer = import(&state, "", "Contacts", &names(1..=66), true).await;
        (
            answer,
            workspace.read_text("Moved/N065.md").unwrap_or_default(),
            entries(&root.path().join("Contacts")),
            entries(&root.path().join("Moved")).map(|names| names.len()),
            http_updates(&mut frames),
            page.session().http_read_view().content,
        )
    }

    /// What [`import_while_the_folder_moves`] should leave: the later
    /// chunk's notes failed with the folder's absence and none offered to
    /// the session, so nothing is made at the folder's name.
    fn the_moved_folder_left_alone() -> MovedFolder {
        (
            listed(
                notes("Contacts", 1..=64),
                vec![],
                vec![],
                failed([65, 66], CONTACTS_GONE),
            ),
            "before\n".to_string(),
            None,
            Some(65),
            0,
            "before\n".to_string(),
        )
    }

    /// A folder moved away between chunks is not made again by a live
    /// session's flush: the later chunk's notes fail with the folder's
    /// absence before any of them reaches its document's session.
    #[tokio::test]
    async fn a_folder_moved_between_chunks_is_not_made_again_through_a_live_session() {
        assert_eq!(
            import_while_the_folder_moves(false).await,
            the_moved_folder_left_alone(),
            "(the answer, the moved note 65's file, what Contacts holds, how many entries Moved \
             holds, the $http updates the page heard, the session's text)"
        );
    }

    /// The same where note 65's file has no time a stat can read.
    #[tokio::test]
    async fn a_folder_moved_between_chunks_is_not_made_again_through_a_session_with_no_file_time() {
        assert_eq!(
            import_while_the_folder_moves(true).await,
            the_moved_folder_left_alone(),
            "(the answer, the moved note 65's file, what Contacts holds, how many entries Moved \
             holds, the $http updates the page heard, the session's text)"
        );
    }

    /// In a later chunk whose folder is gone, a note whose lookup refused
    /// keeps the lookup's words, and only the note still open fails with
    /// the folder's absence. The folder is nested and its parent stands:
    /// nothing is made again there, and the looked-up note's history stays
    /// stored.
    #[tokio::test]
    async fn a_gone_folder_keeps_an_earlier_lookups_refusal_and_fails_the_open_notes() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A").unwrap();
        workspace.create_dir("A/Contacts").unwrap();
        let looked_up = note("A/Contacts", 65);
        let stored = cold_history(&workspace, &looked_up);
        let key = state.workspace.gate.test_hold_key(&looked_up).await;
        import_step::set(workspace.root(), "A/Contacts", At::Gap(2), {
            let root = root.path().to_path_buf();
            move || std::fs::rename(root.join("A/Contacts"), root.join("A/Gone")).unwrap()
        });
        let answer = import(&state, "", "A/Contacts", &names(1..=66), true).await;
        drop(key);
        let mut refused = failed([65], BUSY);
        refused.extend(failed([66], "io error: not found: A/Contacts"));
        assert_eq!(
            (
                answer,
                entries(&root.path().join("A")),
                entries(&root.path().join("A/Gone")).map(|names| names.len()),
                stored().is_some(),
            ),
            (
                listed(notes("A/Contacts", 1..=64), vec![], vec![], refused),
                Some(vec!["Gone".to_string()]),
                Some(65),
                true,
            ),
            "(the answer, what A holds, how many entries the moved folder holds, note 65's \
             history still stored)"
        );
    }

    /// An import of no contact answers empty lists and makes its folder.
    #[tokio::test]
    async fn an_import_of_no_contact_makes_its_folder() {
        let (_cfg, root, state, _workspace) = app();
        let answer = import(&state, "", "Contacts", &[], false).await;
        assert_eq!(
            (answer, entries(&root.path().join("Contacts"))),
            (listed(vec![], vec![], vec![], vec![]), Some(vec![])),
            "(the answer, what the folder holds)"
        );
    }

    // ---- chunks under the gate ------------------------------------------------

    /// Each chunk holds a claim on each of its notes and the exact key of
    /// its folder: the first, the keys of the folders it makes and of the
    /// one it makes them in; a later one, the folder's alone. Into a folder
    /// that is there and into two made at the root.
    #[tokio::test]
    async fn each_chunk_holds_its_own_notes_and_its_folders_keys() {
        type Reading = (
            usize,
            usize,
            Vec<usize>,
            (usize, usize),
            (usize, bool),
            bool,
        );
        let mut readings: Vec<(&str, Answer, Vec<Reading>)> = Vec::new();
        let mut expected: Vec<(&str, Answer, Vec<Reading>)> = Vec::new();
        for (dir, folders) in [
            ("Contacts", vec!["Contacts"]),
            ("A/B", vec!["", "A", "A/B"]),
        ] {
            let (_cfg, _root, state, workspace) = app();
            if dir == "Contacts" {
                workspace.create_dir(dir).unwrap();
            }
            let seen: Arc<Mutex<Vec<Reading>>> = Arc::default();
            for chunk in [1, 2] {
                let (state, seen, folder) = (Arc::clone(&state), Arc::clone(&seen), dir.to_owned());
                let folders: Vec<String> = folders.iter().map(|f| f.to_string()).collect();
                import_step::set(workspace.root(), dir, At::Admitted(chunk), move || {
                    let dir = folder;
                    let gate = &state.workspace.gate;
                    let covered = |n: usize| gate.fences().covers(&note(&dir, n));
                    seen.lock().unwrap().push((
                        chunk,
                        gate.test_keys_in_use(),
                        folders
                            .iter()
                            .map(|folder| gate.test_users(folder))
                            .collect(),
                        (
                            gate.test_users(&note(&dir, 1)),
                            gate.test_users(&note(&dir, 65)),
                        ),
                        ((1..=64).filter(|n| covered(*n)).count(), covered(65)),
                        folders.iter().any(|folder| gate.fences().covers(folder)),
                    ));
                });
            }
            let answer = import(&state, "", dir, &names(1..=65), false).await;
            let seen = seen.lock().unwrap().clone();
            readings.push((dir, answer, seen));
            let held = folders.len();
            let mut later = vec![0; held];
            later[held - 1] = 1;
            expected.push((
                dir,
                wrote(notes(dir, 1..=65)),
                vec![
                    (1, 64 + held, vec![1; held], (1, 0), (64, false), false),
                    (2, 2, later, (0, 1), (0, true), false),
                ],
            ));
        }
        assert_eq!(
            readings, expected,
            "per folder: the answer, then at each chunk's admitted step (the chunk, the keys in \
             use, the users of each folder's key, the users of notes 1 and 65, how many of notes \
             1 to 64 and whether note 65 a fence covers, whether a fence covers a folder)"
        );
    }

    /// While a chunk is held under its admission, its notes are claimed and
    /// its folder is held by its exact key alone: a create in another
    /// folder or in a subfolder of it is admitted, and a write of a held
    /// note or a create in the folder itself is busy. Let go, the import
    /// lands and the gate is empty.
    #[tokio::test]
    async fn a_held_chunk_leaves_other_folders_and_subfolders_free() {
        let (_cfg, _root, state, workspace) = app();
        workspace.create_dir("Contacts/sub").unwrap();
        let held = hold_at(&workspace, "Contacts", At::Admitted(1));
        let mut request = spawn_import(&state, "Contacts", names(1..=2), false);
        reach(&mut request, held.entered).await;
        let fences = state.workspace.gate.fences();
        let covered = (
            fences.covers(&note("Contacts", 1)),
            fences.covers(&note("Contacts", 2)),
            fences.covers("Contacts"),
            fences.covers("Contacts/sub"),
        );
        let create = |path: &str| json!({ "path": path, "is_dir": false, "content": "x" });
        let elsewhere = answered(&state, "POST", "/api/fs", create("Other/x.md").to_string()).await;
        let in_sub = answered(
            &state,
            "POST",
            "/api/fs",
            create("Contacts/sub/x.md").to_string(),
        )
        .await;
        let (put, put_retry, put_body) =
            answered(&state, "PUT", "/api/fs/Contacts/N001.md", "other".into()).await;
        let (made, made_retry, made_body) = answered(
            &state,
            "POST",
            "/api/fs",
            create("Contacts/x.md").to_string(),
        )
        .await;
        let still_held = held.release.send(()).is_ok();
        let answer = answer_within(request).await;
        let busy_code = (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!("path_busy"),
        );
        assert_eq!(
            (
                covered,
                (elsewhere.0, in_sub.0),
                (put, put_retry, put_body["code"].clone()),
                (made, made_retry, made_body["code"].clone()),
                still_held,
                answer,
                state.workspace.gate.test_keys_in_use(),
                state.workspace.gate.fences().is_empty(),
            ),
            (
                (true, true, false, false),
                (StatusCode::CREATED, StatusCode::CREATED),
                busy_code.clone(),
                busy_code,
                true,
                wrote(notes("Contacts", 1..=2)),
                0,
                true,
            ),
            "(fences over notes 1 and 2, the folder and its subfolder; the creates in another \
             folder and in the subfolder; a write of note 1; a create in the folder; the import \
             held throughout; its answer; the keys in use and no fence once it ended)"
        );
    }

    /// A later chunk not admitted in time fails its notes `path busy`, and
    /// the import goes on with the next chunk.
    #[tokio::test]
    async fn a_busy_later_chunk_fails_its_notes_and_the_import_goes_on() {
        let (_cfg, _root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let key = kept(Some(
            state
                .workspace
                .gate
                .test_hold_key(&note("Contacts", 70))
                .await,
        ));
        import_step::set(workspace.root(), "Contacts", At::Gap(3), let_go(&key));
        let answer = import(&state, "", "Contacts", &names(1..=129), false).await;
        assert_eq!(
            (key.lock().unwrap().is_none(), answer),
            (
                true,
                listed(
                    notes("Contacts", (1..=64).chain([129])),
                    vec![],
                    vec![],
                    failed(65..=128, BUSY)
                )
            ),
            "(the key let go at the third chunk's step, the answer)"
        );
    }

    /// A later chunk whose gate began a new generation before its
    /// admission, the gate open, fails its notes `path busy`, as a chunk not
    /// admitted in time does, and the import goes on: every chunk is
    /// admitted in the generation the request was minted in, so the next
    /// chunk is refused too and its note fails the same way, while the
    /// first chunk's notes stay imported. No admission is granted in the
    /// new generation.
    #[tokio::test]
    async fn a_contacts_chunk_after_a_new_generation_fails_its_notes_and_the_import_goes_on() {
        let (_cfg, _root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let generation = state.workspace.gate.test_generation();
        import_step::set(workspace.root(), "Contacts", At::Plan(2), {
            let gate = Arc::clone(&state.workspace.gate);
            move || gate.test_advance_generation()
        });
        let answer = import(&state, "", "Contacts", &names(1..=129), false).await;
        let admitted: Vec<u64> = state
            .workspace
            .gate
            .test_witness()
            .admissions()
            .iter()
            .map(|record| record.generation)
            .collect();
        assert_eq!(
            (
                answer,
                admitted.is_empty(),
                admitted.iter().any(|at| *at != generation),
            ),
            (
                listed(
                    notes("Contacts", 1..=64),
                    vec![],
                    vec![],
                    failed(65..=129, BUSY)
                ),
                false,
                false,
            ),
            "(the answer, no admission, an admission in another generation than the request's)"
        );
    }

    /// A first chunk not admitted in time refuses the import, 503
    /// `path_busy`, with nothing made.
    #[tokio::test]
    async fn a_busy_first_chunk_refuses_the_import_with_nothing_made() {
        let (_cfg, root, state, _workspace) = app();
        let _key = state
            .workspace
            .gate
            .test_hold_key(&note("Contacts", 1))
            .await;
        let answer = import(&state, "", "Contacts", &names(1..=2), false).await;
        assert_eq!(
            (answer, root.path().join("Contacts").exists()),
            (busy(), false),
            "(the answer, the folder made)"
        );
    }

    /// A request dropped while its import is under way drops only its wait:
    /// once let go, every note lands and nothing is held.
    #[tokio::test]
    async fn a_request_dropped_mid_import_still_writes_every_note() {
        let (_cfg, root, state, workspace) = app();
        let held = hold_at(&workspace, "Contacts", At::Admitted(1));
        let three = names(1..=3);
        let mut request = Box::pin(import(&state, "", "Contacts", &three, false));
        tokio::select! {
            answer = &mut request => panic!("the import answered before it was held: {answer:?}"),
            reached = tokio::time::timeout(BOUND, held.entered) => {
                reached.expect("the import reaches its admitted step").unwrap()
            }
        }
        drop(request);
        held.release.send(()).unwrap();
        until("every note lands with nothing held", || {
            (1..=3).all(|n| workspace.exists(&note("Contacts", n)))
                && state.workspace.gate.test_keys_in_use() == 0
        })
        .await;
        assert_eq!(
            (
                entries(&root.path().join("Contacts")),
                state.workspace.gate.fences().is_empty()
            ),
            (
                Some(vec![
                    "N001.md".to_string(),
                    "N002.md".to_string(),
                    "N003.md".to_string()
                ]),
                true
            ),
            "(what the folder holds, no fence raised)"
        );
    }

    // ---- self-write notes and the index ----------------------------------------

    /// Each note written is noted as the requesting window's write, `?w=`
    /// naming it, or as a windowless one; a draft identity in the query is
    /// refused with nothing written.
    #[tokio::test]
    async fn written_notes_are_noted_for_the_requesting_window() {
        let (_cfg, root, state, _workspace) = app();
        let named = import(&state, "?w=w1", "A", &names(1..=1), false).await;
        let plain = import(&state, "", "B", &names(1..=1), false).await;
        let refused = import(&state, "?root=draft", "C", &names(1..=1), false).await;
        assert_eq!(
            (
                (named, state.self_writes.origin(&note("A", 1))),
                (plain, state.self_writes.origin(&note("B", 1))),
                (refused, root.path().join("C").exists()),
            ),
            (
                (
                    wrote(notes("A", [1])),
                    SelfWriteOrigin::Window("w1".to_string())
                ),
                (wrote(notes("B", [1])), SelfWriteOrigin::Windowless),
                (
                    (
                        StatusCode::BAD_REQUEST,
                        None,
                        json!({
                            "error": "draft and filesystem identities cannot be used through \
                                      this workspace mutation"
                        })
                    ),
                    false
                ),
            ),
            "(the answer and the note's self-write note: with ?w=, with none), (the answer to a \
             draft identity, its folder made)"
        );
    }

    /// A note's self-write note is there before its write.
    #[tokio::test]
    async fn a_notes_self_write_is_noted_before_its_write() {
        let (_cfg, _root, state, workspace) = app();
        let seen = kept(None);
        import_step::set(workspace.root(), "A", At::Publish, {
            let (state, seen) = (Arc::clone(&state), Arc::clone(&seen));
            move || *seen.lock().unwrap() = Some(state.self_writes.origin(&note("A", 1)))
        });
        let answer = import(&state, "?w=w1", "A", &names(1..=1), false).await;
        let seen = seen.lock().unwrap().take();
        assert_eq!(
            (seen, answer),
            (
                Some(SelfWriteOrigin::Window("w1".to_string())),
                wrote(notes("A", [1]))
            ),
            "(the note's self-write note at its write's step, the answer)"
        );
    }

    /// A file another program puts at a free name as its note is written is
    /// kept: the note is skipped and its self-write note withdrawn.
    #[tokio::test]
    async fn a_file_put_at_a_free_name_as_it_is_written_skips_the_note_and_withdraws_its_note() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let path = note("Contacts", 1);
        let _hook = chan_workspace::judged_publish_hooks::set(&workspace.root().join(&path), {
            let file = root.path().join(&path);
            move || std::fs::write(file, "theirs\n").unwrap()
        });
        let answer = import(&state, "", "Contacts", &names(1..=1), false).await;
        assert_eq!(
            (
                answer,
                workspace.read_text(&path).ok(),
                state.self_writes.origin(&path),
            ),
            (
                listed(
                    vec![],
                    vec![],
                    vec![json!({ "path": path, "reason": "exists" })],
                    vec![]
                ),
                Some("theirs\n".to_string()),
                SelfWriteOrigin::Unnoted,
            ),
            "(the answer, the file, its self-write note)"
        );
    }

    /// A note whose write's job did not return fails with that job's 500
    /// words, nothing written and its self-write note withdrawn; the next
    /// note lands.
    #[tokio::test]
    async fn a_note_whose_write_did_not_return_fails_and_withdraws_its_note() {
        let (_cfg, root, state, workspace) = app();
        import_step::set(workspace.root(), "Contacts", At::Publish, || {
            panic!("the note's write panics")
        });
        let (status, retry, body) = import(&state, "", "Contacts", &names(1..=2), false).await;
        let reason = body["failed"][0]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let path = note("Contacts", 1);
        assert_eq!(
            (
                (status, retry),
                (body["wrote"].clone(), body["failed"][0]["name"].clone()),
                reason.starts_with("contacts import task panicked: "),
                reason.contains("the note's write panics"),
                root.path().join(&path).exists(),
                state.self_writes.origin(&path),
            ),
            (
                (StatusCode::OK, None),
                (json!(notes("Contacts", [2])), json!(name(1))),
                true,
                true,
                false,
                SelfWriteOrigin::Unnoted,
            ),
            "((status, Retry-After), (wrote, the failed note), the reason names the import's \
             failed task, and the panic, note 1's file, its self-write note); reason: {reason}"
        );
    }

    /// The notes written are indexed by the answer: the contact list holds
    /// them.
    #[tokio::test]
    async fn imported_notes_are_listed_as_contacts_at_the_answer() {
        let (_cfg, _root, state, workspace) = app();
        let answer = import(&state, "", "Contacts", &names(1..=2), false).await;
        let mut listed_contacts: Vec<String> = workspace
            .contacts_filtered(None, 100)
            .unwrap()
            .into_iter()
            .map(|contact| contact.rel_path)
            .collect();
        listed_contacts.sort();
        assert_eq!(
            (answer, listed_contacts),
            (wrote(notes("Contacts", 1..=2)), notes("Contacts", 1..=2)),
            "(the answer, the contacts listed)"
        );
    }

    // ---- outcomes --------------------------------------------------------------

    /// A session that took a note's text and could not confirm its file
    /// holds it fails the note with words that say so and ask no retry; the
    /// session holds the text.
    #[tokio::test]
    async fn an_unflushed_session_write_fails_its_note_with_words_that_ask_no_retry() {
        let (_cfg, _root, state, workspace) = app();
        let path = note("Contacts", 1);
        workspace.write_text(&path, "old\n").unwrap();
        let (page, _frames) = attach_page(&state, &path).await;
        page.session().test_fail_after_preflight();
        let answer = import(&state, "", "Contacts", &names(1..=1), true).await;
        let held = page.session().http_read_view().content;
        assert_eq!(
            (answer, is_body(&held, 1)),
            (listed(vec![], vec![], vec![], failed([1], UNFLUSHED)), true),
            "(the answer, the session holds the note)"
        );
    }

    /// A lookup that refuses fails its note alone with the lookup's words,
    /// and leaves it out of its chunk's claims and turns: the chunk's other
    /// note lands, and the note's file and history are as they were.
    #[tokio::test]
    async fn a_failed_lookup_fails_its_note_alone_and_leaves_it_out_of_its_chunk() {
        let (_cfg, _root, state, workspace) = app();
        let looked_up = note("Contacts", 65);
        let stored = cold_history(&workspace, &looked_up);
        let key = state.workspace.gate.test_hold_key(&looked_up).await;
        let seen = kept(None);
        import_step::set(workspace.root(), "Contacts", At::Admitted(2), {
            let (state, seen) = (Arc::clone(&state), Arc::clone(&seen));
            move || {
                let fences = state.workspace.gate.fences();
                *seen.lock().unwrap() = Some((
                    fences.covers(&note("Contacts", 66)),
                    fences.covers(&note("Contacts", 65)),
                    fences.covers("Contacts"),
                ));
            }
        });
        let answer = import(&state, "", "Contacts", &names(1..=66), true).await;
        drop(key);
        let seen = seen.lock().unwrap().take();
        assert_eq!(
            (
                answer,
                seen,
                workspace.read_text(&looked_up).unwrap(),
                stored().is_some(),
            ),
            (
                listed(
                    notes("Contacts", (1..=64).chain([66])),
                    vec![],
                    vec![],
                    failed([65], BUSY)
                ),
                Some((true, false, false)),
                "same".to_string(),
                true,
            ),
            "(the answer, at the second chunk's admitted step whether fences cover notes 66 and \
             65 and the folder, note 65's file, its history still stored)"
        );
    }

    /// Each note has one outcome slot, filled once, and the lists are read
    /// from the slots in input order: a refused session, failed lookups in
    /// both chunks and a busy second chunk each fail their notes once.
    #[tokio::test]
    async fn each_note_has_one_outcome_in_input_order() {
        let (_cfg, root, state, workspace) = app();
        let stored_two = cold_history(&workspace, &note("Contacts", 2));
        let stored_last = cold_history(&workspace, &note("Contacts", 66));
        let first = note("Contacts", 1);
        let (page, mut frames, refused) = conflicted(&state, &workspace, &first).await;
        let before = page.session().http_read_view();
        let mut keys = Vec::new();
        for n in [2, 65, 66] {
            keys.push(
                state
                    .workspace
                    .gate
                    .test_hold_key(&note("Contacts", n))
                    .await,
            );
        }
        let answer = import(&state, "", "Contacts", &names(1..=66), true).await;
        drop(keys);
        let after = page.session().http_read_view();
        let mut failures = failed([1], &refused);
        failures.extend(failed([2, 65, 66], BUSY));
        assert_eq!(
            (
                answer,
                (
                    workspace.read_text(&note("Contacts", 2)).unwrap(),
                    workspace.read_text(&note("Contacts", 66)).unwrap(),
                    stored_two().is_some(),
                    stored_last().is_some(),
                ),
                root.path().join(note("Contacts", 65)).exists(),
                (
                    workspace.read_text(&first).unwrap(),
                    (after.content, after.authority_version),
                    http_updates(&mut frames),
                ),
            ),
            (
                listed(notes("Contacts", 3..=64), vec![], vec![], failures),
                ("same".to_string(), "same".to_string(), true, true),
                false,
                (
                    "disk\n".to_string(),
                    (before.content, before.authority_version),
                    0
                ),
            ),
            "(the answer, (the files of notes 2 and 66, their histories still stored), note 65's \
             file, (note 1's file, its session's text and version, the $http updates its page \
             heard))"
        );
    }

    // ---- a later chunk's folder ---------------------------------------------------

    /// A folder replaced between chunks by one a streamed write made and
    /// still holds fails the later chunk's notes `path busy`, and the new
    /// folder stays empty.
    #[tokio::test]
    async fn a_folder_replaced_between_chunks_fails_the_later_chunk() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("Contacts").unwrap();
        let hold = kept(None);
        import_step::set(workspace.root(), "Contacts", At::Gap(2), {
            let (state, hold, root) = (
                Arc::clone(&state),
                Arc::clone(&hold),
                root.path().to_path_buf(),
            );
            move || {
                std::fs::rename(root.join("Contacts"), root.join("Old")).unwrap();
                std::fs::create_dir(root.join("Contacts")).unwrap();
                *hold.lock().unwrap() = Some(provisional(&state, &["Contacts"]));
            }
        });
        let answer = import(&state, "", "Contacts", &names(1..=65), false).await;
        let held = hold.lock().unwrap().take().is_some();
        assert_eq!(
            (
                held,
                answer,
                entries(&root.path().join("Old")).map(|names| names.len()),
                entries(&root.path().join("Contacts")),
            ),
            (
                true,
                listed(
                    notes("Contacts", 1..=64),
                    vec![],
                    vec![],
                    failed([65], BUSY)
                ),
                Some(64),
                Some(vec![]),
            ),
            "(the hold taken at the step, the answer, how many notes the old folder holds, what \
             the new folder holds)"
        );
    }

    /// A hold of an ancestor taken between chunks fails each chunk admitted
    /// while it is held, and only those: let go before the third chunk's
    /// mark, the third chunk lands.
    #[tokio::test]
    async fn a_held_ancestor_fails_only_the_chunks_admitted_while_it_is_held() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A/Contacts").unwrap();
        let hold = kept(None);
        import_step::set(workspace.root(), "A/Contacts", At::Gap(2), {
            let (state, hold) = (Arc::clone(&state), Arc::clone(&hold));
            move || *hold.lock().unwrap() = Some(provisional(&state, &["A"]))
        });
        import_step::set(workspace.root(), "A/Contacts", At::Gap(3), let_go(&hold));
        let answer = import(&state, "", "A/Contacts", &names(1..=129), false).await;
        assert_eq!(
            (
                import_step::unset(workspace.root(), "A/Contacts", At::Gap(3)),
                hold.lock().unwrap().is_none(),
                answer,
                (65..=128).any(|n| root.path().join(note("A/Contacts", n)).exists()),
            ),
            (
                false,
                true,
                listed(
                    notes("A/Contacts", (1..=64).chain([129])),
                    vec![],
                    vec![],
                    failed(65..=128, BUSY)
                ),
                false,
            ),
            "(the third chunk's step still set, the hold let go, the answer, a file of notes 65 \
             to 128)"
        );
    }

    /// A hold let go during a later chunk's look, after the mark taken
    /// before that look, fails that chunk.
    #[tokio::test]
    async fn a_hold_let_go_during_a_later_chunks_look_fails_that_chunk() {
        let (_cfg, root, state, workspace) = app();
        workspace.create_dir("A/Contacts").unwrap();
        let hold = kept(None);
        import_step::set(workspace.root(), "A/Contacts", At::Gap(2), {
            let (state, hold) = (Arc::clone(&state), Arc::clone(&hold));
            move || *hold.lock().unwrap() = Some(provisional(&state, &["A"]))
        });
        import_step::set(workspace.root(), "A/Contacts", At::Looked(2), let_go(&hold));
        let answer = import(&state, "", "A/Contacts", &names(1..=65), false).await;
        assert_eq!(
            (
                import_step::unset(workspace.root(), "A/Contacts", At::Looked(2)),
                answer,
                root.path().join(note("A/Contacts", 65)).exists(),
            ),
            (
                false,
                listed(
                    notes("A/Contacts", 1..=64),
                    vec![],
                    vec![],
                    failed([65], BUSY)
                ),
                false
            ),
            "(the look's step still set, the answer, note 65's file)"
        );
    }

    /// A history stored for a name the plan found free, its file moved away
    /// and back before the later chunk, is loaded by that chunk's lookup and
    /// takes the note: the name is the contact's own, so its lookup runs
    /// whatever the plan saw.
    #[tokio::test]
    async fn a_stored_history_at_a_name_the_plan_found_free_is_loaded_and_takes_the_note() {
        let (_cfg, root, state, workspace) = app();
        let path = note("Contacts", 65);
        let _stored = cold_history(&workspace, &path);
        let (file, kept_file) = (root.path().join(&path), root.path().join("kept.md"));
        std::fs::rename(&file, &kept_file).unwrap();
        import_step::set(workspace.root(), "Contacts", At::Gap(2), {
            let (file, kept_file) = (file.clone(), kept_file.clone());
            move || std::fs::rename(kept_file, file).unwrap()
        });
        let answer = import(&state, "", "Contacts", &names(1..=65), true).await;
        let text = workspace.read_text(&path).unwrap_or_default();
        let session = state
            .workspace
            .docs
            .get(&path)
            .map(|session| session.http_read_view().content == text);
        assert_eq!(
            (answer, is_body(&text, 65), session),
            (
                listed(notes("Contacts", 1..=64), vec![path], vec![], vec![]),
                true,
                Some(true)
            ),
            "(the answer, note 65's file holds the note, a live session at its path holds it \
             too)"
        );
    }

    // ---- the typed operation ---------------------------------------------------

    /// The content type of the multipart bodies [`form`] builds.
    fn form_type() -> String {
        format!("multipart/form-data; boundary={BOUNDARY}")
    }

    /// POST `/api/contacts/import` with `query` (`""` or `?w=..`) and `body`
    /// sent as `content_type`, through the tenant's router: the response as
    /// it comes, with what the row's mint issued the request.
    async fn import_response(
        state: &Arc<AppState>,
        query: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Response {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/contacts/import{query}"))
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        crate::router(Arc::clone(state))
            .oneshot(request)
            .await
            .unwrap()
    }

    /// One admission the gate granted: `op` over `keys`, in `generation`.
    fn admission(op: Op, keys: Vec<String>, generation: u64) -> AdmissionRecord {
        AdmissionRecord {
            op,
            keys,
            generation,
        }
    }

    /// The import's input as its row's handler binds it: a query that names
    /// no window, and `body` as the route's multipart extractor takes it.
    async fn import_input(body: Vec<u8>) -> (MutationWindowQuery, Multipart) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/contacts/import")
            .header(header::CONTENT_TYPE, form_type())
            .body(Body::from(body))
            .unwrap();
        let multipart = Multipart::from_request(request, &()).await.unwrap();
        (MutationWindowQuery::default(), multipart)
    }

    /// An import of two chunks that replaces a note with a stored history in
    /// each admits, in this order: the first chunk's lookup of its note, a
    /// write of that note's path alone, which loads its history; the first
    /// chunk, a create over the folder's key and its 64 notes; the second
    /// chunk's lookup of its note, alike; and the second chunk, a create
    /// over the folder's key and its one note. A note whose name holds no
    /// history is looked up with nothing admitted. Every note lands, the two
    /// with a history through their sessions, each is listed as a contact,
    /// a note written on the disk is noted for the window the query names,
    /// and the row held a ticket.
    #[tokio::test]
    async fn an_import_looks_up_each_replaced_note_then_admits_its_chunk() {
        let (_cfg, _root, state, workspace) = app();
        let _first = cold_history(&workspace, &note("Contacts", 1));
        let _last = cold_history(&workspace, &note("Contacts", 65));
        let generation = state.workspace.gate.test_generation();
        let body = form(&[
            ("file", csv(&names(1..=65)).as_slice()),
            ("dest_dir", &b"Contacts"[..]),
            ("overwrite", &b"true"[..]),
        ]);
        let response = import_response(&state, "?w=w1", &form_type(), body).await;
        let ticket = issued(&response).ticket;
        let answer = answer_of(response).await;
        let landed: Vec<bool> = (1..=65)
            .map(|n| {
                workspace
                    .read_text(&note("Contacts", n))
                    .is_ok_and(|text| is_body(&text, n))
            })
            .collect();
        let mut contacts: Vec<String> = workspace
            .contacts_filtered(None, 100)
            .unwrap()
            .into_iter()
            .map(|contact| contact.rel_path)
            .collect();
        contacts.sort();
        let chunk = |numbers: RangeInclusive<usize>| {
            let mut keys = vec!["Contacts".to_owned()];
            keys.extend(notes("Contacts", numbers));
            admission(Op::Create, keys, generation)
        };
        assert_eq!(
            (
                answer,
                ticket,
                landed,
                contacts,
                state.self_writes.origin(&note("Contacts", 2)),
                state.workspace.gate.test_witness().admissions(),
            ),
            (
                listed(
                    notes("Contacts", 2..=64),
                    notes("Contacts", [1, 65]),
                    vec![],
                    vec![]
                ),
                true,
                vec![true; 65],
                notes("Contacts", 1..=65),
                SelfWriteOrigin::Window("w1".to_string()),
                vec![
                    admission(Op::Write, notes("Contacts", [1]), generation),
                    chunk(1..=64),
                    admission(Op::Write, notes("Contacts", [65]), generation),
                    chunk(65..=65),
                ],
            ),
            "(the answer, the row held a ticket, each note's file holds its note, the contacts \
             listed, note 2's self-write note, the admissions in order)"
        );
    }

    /// A failed lookup excludes only its note from the chunk. A refused
    /// chunk leaves every earlier result in place.
    #[tokio::test]
    async fn an_imports_admissions_carry_its_request_and_a_refusal_follows_its_chunks() {
        use crate::route_authority::OpId;

        for k in 0..=4 {
            let (_cfg, root, state, workspace) = app();
            let first = cold_history(&workspace, &note("Contacts", 1));
            let last = cold_history(&workspace, &note("Contacts", 65));
            let histories = (first(), last());
            let gate = &state.workspace.gate;
            let generation = gate.test_generation();
            let log = gate.test_witness();
            let body = form(&[
                ("file", csv(&names(1..=65)).as_slice()),
                ("dest_dir", &b"Contacts"[..]),
                ("overwrite", &b"true"[..]),
            ]);
            if k != 0 {
                let lookup = matches!(k, 1 | 3);
                log.refuse_admissions(k, lookup.then_some(1));
            }
            let response = import_response(&state, "?w=w1", &form_type(), body).await;
            let records = request_admissions::<PostContactsImport>(
                log,
                0,
                &response,
                OpId::ImportContacts,
                None,
            );
            let lookup = |n| admission(Op::Write, notes("Contacts", [n]), generation);
            let chunk = |numbers: RangeInclusive<usize>| {
                let mut keys = vec!["Contacts".to_owned()];
                keys.extend(notes("Contacts", numbers));
                admission(Op::Create, keys, generation)
            };
            let expected = match k {
                0 => vec![lookup(1), chunk(1..=64), lookup(65), chunk(65..=65)],
                1 => vec![chunk(2..=64), lookup(65), chunk(65..=65)],
                2 => vec![lookup(1)],
                3 => vec![
                    lookup(1),
                    chunk(1..=64),
                    admission(Op::Create, vec!["Contacts".into()], generation),
                ],
                4 => vec![lookup(1), chunk(1..=64), lookup(65)],
                _ => unreachable!(),
            };
            assert_eq!(records, expected, "k={k}");
            let answer = answer_of(response).await;
            let dir = root.path().join("Contacts");
            assert_eq!(entries(root.path()), Some(vec!["Contacts".into()]));
            if k == 2 {
                assert_eq!(answer, busy());
                assert_eq!(
                    entries(&dir),
                    Some(vec!["N001.md".into(), "N065.md".into()])
                );
                assert_eq!((first(), last()), histories);
                for n in [1, 65] {
                    assert_eq!(workspace.read_text(&note("Contacts", n)).unwrap(), "same");
                }
                continue;
            }
            let (replaced, refused, imported) = match k {
                0 => (vec![1, 65], vec![], 1..=65),
                1 => (vec![65], failed([1], BUSY), 2..=65),
                3 | 4 => (vec![1], failed([65], BUSY), 1..=64),
                _ => unreachable!(),
            };
            assert_eq!(
                answer,
                listed(
                    notes("Contacts", 2..=64),
                    notes("Contacts", replaced),
                    vec![],
                    refused,
                ),
                "k={k}"
            );
            let mut indexed: Vec<_> = workspace
                .contacts_filtered(None, 100)
                .unwrap()
                .into_iter()
                .map(|contact| contact.rel_path)
                .collect();
            indexed.sort();
            assert_eq!(indexed, notes("Contacts", imported.clone()));
            assert_eq!(
                entries(&dir),
                Some((1..=65).map(|n| format!("{}.md", name(n))).collect())
            );
            for n in 1..=65 {
                let text = workspace.read_text(&note("Contacts", n)).unwrap();
                if imported.contains(&n) {
                    assert!(is_body(&text, n), "note {n}, k={k}");
                } else {
                    assert_eq!(text, "same");
                    if n == 1 {
                        assert_eq!(first(), histories.0);
                    } else {
                        assert_eq!(last(), histories.1);
                    }
                }
            }
        }
    }

    /// Two tenants in one generation: an import's admit one minted, handed
    /// to the other's operation, is refused as an invariant broken, with no
    /// folder made, no note written and nothing admitted on either tenant.
    /// The tenant's own admit, minted the same way, imports the contact into
    /// a missing folder and admits once: a create over the note, which it
    /// claims, and by their exact keys the folder the missing one is made
    /// in, here the root, whose key is the empty string, and the folder it
    /// makes.
    #[tokio::test]
    async fn an_import_refuses_an_admit_another_tenant_minted() {
        const IMPORT_PATH: &str = "/api/contacts/import";
        let (_cfg, root, ours, _workspace) = app();
        let (_their_cfg, their_root, theirs, _their_workspace) = app();
        let generation = ours.workspace.gate.test_generation();
        assert_eq!(generation, theirs.workspace.gate.test_generation());
        let body = || {
            form(&[
                ("file", csv(&names(1..=1)).as_slice()),
                ("dest_dir", &b"Contacts"[..]),
            ])
        };
        let foreign =
            minted_admit::<PostContactsImport>(&theirs, IMPORT_PATH, import_input(body()).await)
                .await;
        let refused = top_level(ours.workspace.op_import_contacts(&ours, foreign)).await;
        let refused = (
            answer_of(refused).await,
            entries(root.path()),
            entries(their_root.path()),
            ours.workspace.gate.test_witness().admissions(),
            theirs.workspace.gate.test_witness().admissions(),
        );
        let own =
            minted_admit::<PostContactsImport>(&ours, IMPORT_PATH, import_input(body()).await)
                .await;
        let imported = top_level(ours.workspace.op_import_contacts(&ours, own)).await;
        assert_eq!(
            (
                refused,
                answer_of(imported).await,
                ours.workspace.gate.test_witness().admissions()
            ),
            (
                (
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        None,
                        json!({ "error": "operation identity mismatch" })
                    ),
                    Some(vec![]),
                    Some(vec![]),
                    vec![],
                    vec![],
                ),
                wrote(notes("Contacts", [1])),
                vec![admission(
                    Op::Create,
                    vec!["".to_owned(), "Contacts".to_owned(), note("Contacts", 1)],
                    generation,
                )],
            ),
            "((the foreign admit's answer, what each workspace holds, what each gate admitted), \
             the own admit's answer, what our gate admitted in all)"
        );
    }

    /// An import whose multipart body cannot be read admits nothing and
    /// makes nothing, though its row was issued a ticket: a content type
    /// with no boundary is refused by the route's extractor, before the
    /// operation, and a body that never carries its boundary by the
    /// operation's read of the form, 400 in that read's words.
    #[tokio::test]
    async fn a_broken_multipart_import_admits_nothing() {
        let (_cfg, root, state, _workspace) = app();
        let mut readings: Vec<(&str, bool, Answer)> = Vec::new();
        for (leg, content_type) in [
            ("no boundary", "multipart/form-data".to_owned()),
            ("a body without its boundary", form_type()),
        ] {
            let body = b"not a form".to_vec();
            let response = import_response(&state, "", &content_type, body).await;
            readings.push((leg, issued(&response).ticket, answer_of(response).await));
        }
        let refused =
            |error: &str| -> Answer { (StatusCode::BAD_REQUEST, None, json!({ "error": error })) };
        assert_eq!(
            (
                readings,
                entries(root.path()),
                state.workspace.gate.test_witness().admissions()
            ),
            (
                vec![
                    (
                        "no boundary",
                        true,
                        refused("the multipart request has no valid boundary")
                    ),
                    (
                        "a body without its boundary",
                        true,
                        refused("multipart parse: Error parsing `multipart/form-data` request")
                    ),
                ],
                Some(vec![]),
                vec![],
            ),
            "(per request: whether its row held a ticket, its answer), what the workspace holds, \
             what the gate admitted"
        );
    }
}
