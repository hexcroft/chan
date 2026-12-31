//! A binary read's body: the bounded plan a file resolves to and the one
//! stream that answers it, shared by the workspace, a draft and the
//! standalone Files tenant, so the range and truncation rules are written
//! once. The plan's reader never leaves the path gate: code outside it
//! holds a [`BinaryBody`], which it can only stream.

use axum::body::{Body, Bytes};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use chan_workspace::{BoundedFileReader, DraftPin, FileStat, MiniWorkspace};

use crate::routes::files::{
    content_disposition_attachment, is_active_content_path, resolve_range, RangeOutcome,
};
use crate::static_assets::content_type_for;

pub(in crate::path_gate) enum BinaryPlan {
    Full(BoundedFileReader),
    Partial(BoundedFileReader),
    Unsatisfiable(FileStat),
}

/// A binary file's body, ready to stream: its bounded plan and, for a
/// draft's file, the pin that holds the draft's lifetime until the stream
/// ends.
pub(crate) struct BinaryBody {
    plan: BinaryPlan,
    pin: Option<DraftPin>,
}

impl From<BinaryPlan> for BinaryBody {
    fn from(plan: BinaryPlan) -> Self {
        Self { plan, pin: None }
    }
}

impl BinaryBody {
    /// A file of the standalone Files tenant, the whole of it or the range
    /// `range_header` asks for. It holds no draft pin.
    pub(crate) fn standalone(
        fs: &MiniWorkspace,
        path: &str,
        range_header: Option<&str>,
    ) -> chan_workspace::Result<BinaryBody> {
        let stat = fs.stat(path)?;
        // A directory reaches the whole-file open so it fails with the
        // canonical not-a-regular-file error instead of resolving a range
        // against a directory size.
        let outcome = if stat.is_dir {
            RangeOutcome::Full
        } else {
            resolve_range(range_header, stat.size)
        };
        let plan = match outcome {
            RangeOutcome::Full => fs.read_bytes_bounded(path).map(BinaryPlan::Full),
            RangeOutcome::Slice { start, len } => {
                fs.read_bytes_bounded_slice(path, start, len).map(|reader| {
                    // The handle's own window is authoritative; a file truncated
                    // between stat and open can empty it, and an empty 206 is a
                    // lie.
                    if reader.slice().1 == 0 {
                        BinaryPlan::Unsatisfiable(reader.stat().clone())
                    } else {
                        BinaryPlan::Partial(reader)
                    }
                })
            }
            RangeOutcome::Unsatisfiable => Ok(BinaryPlan::Unsatisfiable(stat)),
        }?;
        Ok(Self::from(plan))
    }

    /// A draft file's body, which holds `pin` until its stream ends.
    pub(super) fn pinned(plan: BinaryPlan, pin: DraftPin) -> Self {
        Self {
            plan,
            pin: Some(pin),
        }
    }

    /// The response to a read of `path`: the whole file, the range asked
    /// for or a 416 naming the file's size, typed by the path's extension,
    /// with the headers that keep an attachment or active content from
    /// rendering in place. The transfer lane bounds a stalled reader.
    pub(crate) fn into_response(
        self,
        lane: &crate::bulk_transfer::BulkTransferTenant,
        path: &str,
        attachment: bool,
    ) -> Response {
        stream_binary_plan_with_pin(lane, path, self.plan, attachment, None, self.pin)
    }

    /// [`BinaryBody::into_response`], with `completion` sent once the
    /// stream has let go of the file.
    #[cfg(test)]
    pub(in crate::path_gate) fn test_into_response(
        self,
        lane: &crate::bulk_transfer::BulkTransferTenant,
        path: &str,
        attachment: bool,
        completion: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Response {
        stream_binary_plan_with_pin(lane, path, self.plan, attachment, completion, self.pin)
    }
}

/// Resolve one file into a bounded whole/slice reader. A second stat from the
/// opened handle remains authoritative for response framing when the file
/// changes between range planning and open.
pub(in crate::path_gate) fn binary_plan_sync(
    workspace: &chan_workspace::Workspace,
    path: &str,
    range_header: Option<&str>,
) -> chan_workspace::Result<BinaryPlan> {
    let stat = workspace.stat(path)?;
    // A directory reaches the whole-file open so it fails with the canonical
    // not-a-regular-file error instead of resolving a range against a
    // directory size.
    let outcome = if stat.is_dir {
        RangeOutcome::Full
    } else {
        resolve_range(range_header, stat.size)
    };
    match outcome {
        RangeOutcome::Full => workspace.read_bytes_bounded(path).map(BinaryPlan::Full),
        RangeOutcome::Slice { start, len } => workspace
            .read_bytes_bounded_slice(path, start, len)
            .map(|reader| {
                // The handle's own window is authoritative; a file truncated
                // between stat and open can empty it, and an empty 206 is a lie.
                if reader.slice().1 == 0 {
                    BinaryPlan::Unsatisfiable(reader.stat().clone())
                } else {
                    BinaryPlan::Partial(reader)
                }
            }),
        RangeOutcome::Unsatisfiable => Ok(BinaryPlan::Unsatisfiable(stat)),
    }
}

fn stream_binary_plan_with_pin(
    lane: &crate::bulk_transfer::BulkTransferTenant,
    path: &str,
    plan: BinaryPlan,
    attachment: bool,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
    mut pin: Option<DraftPin>,
) -> Response {
    let mut response = match plan {
        BinaryPlan::Full(reader) => {
            let len = reader.slice().1;
            let etag = strong_file_etag(reader.stat());
            let mut response = match bounded_reader_body(lane, reader, completion, pin.take()) {
                Ok(body) => Response::new(body),
                Err(full) => return full.into_response(),
            };
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
        BinaryPlan::Partial(reader) => {
            let total = reader.stat().size;
            let etag = strong_file_etag(reader.stat());
            let (start, len) = reader.slice();
            let mut response = match bounded_reader_body(lane, reader, completion, pin.take()) {
                Ok(body) => Response::new(body),
                Err(full) => return full.into_response(),
            };
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{total}", start + len - 1)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
        BinaryPlan::Unsatisfiable(stat) => {
            let etag = strong_file_etag(&stat);
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{}", stat.size)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type_for(path)
            .parse()
            .expect("known content type is header-safe"),
    );
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    if attachment || is_active_content_path(path) {
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            content_disposition_attachment(path)
                .parse()
                .expect("download filename is header-safe"),
        );
    }
    if is_active_content_path(path) {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            "sandbox".parse().expect("static header value"),
        );
    }
    if attachment || is_active_content_path(path) {
        response.headers_mut().insert(
            "x-content-type-options",
            "nosniff".parse().expect("static header value"),
        );
    }
    response
}

pub(in crate::path_gate) fn strong_file_etag(stat: &FileStat) -> String {
    let modified = stat
        .mtime_ns
        .or_else(|| stat.mtime.map(|secs| secs.saturating_mul(1_000_000_000)));
    format!("\"{:x}-{}\"", stat.size, modified.unwrap_or_default())
}

/// Bridge a synchronous bounded reader onto a response body. The blocking
/// producer reads chunks on the transfer lane under the stall bound; dropping
/// the response closes the channel so the next send stops the bridge and
/// releases the reader's file handle.
fn bounded_reader_body(
    lane: &crate::bulk_transfer::BulkTransferTenant,
    mut reader: BoundedFileReader,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
    pin: Option<DraftPin>,
) -> Result<Body, crate::bulk_transfer::BulkFull> {
    crate::stream_bridge::StreamBridge::spawn(lane, move |chunks| {
        let _pin = pin;
        for next in reader.by_ref() {
            let message = next
                .map(Bytes::from)
                .map_err(|error| std::io::Error::other(error.to_string()));
            let terminal = message.is_err();
            if !chunks.send(message) || terminal {
                break;
            }
        }
        // Close the reader's file handle before signaling test completion.
        drop(reader);
        if let Some(completion) = completion {
            let _ = completion.send(());
        }
    })
    .map(crate::stream_bridge::StreamBridge::into_raw_body)
}
