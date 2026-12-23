# chan editor design

The editor is the CodeMirror 6 surface behind every file tab of the workspace app: Markdown rendered live, source for any text file, a JSON tree, a CSV grid and an Excalidraw board. What a person sees and does is in [Editor UX](../../EDITOR.md), the rest of the frontend in the [web frontend design](../design.md), and the server's side of a live file in [Documents, drawings and files](../../../../../crates/chan-server/design.md#documents-drawings-and-files).

## Text, views and who saves

The document is the file's source text, and a save writes exactly that text. A rendered view decorates it in place, hiding markers and drawing widgets, while every character stays editable ([Model](#model)). The tab holds the text and its unsaved edits and each view draws them, so switching views never changes the text; the JSON tree only renders, and the CSV grid writes its cells back as text ([Modes](#modes)).

The editor never writes a file. A workspace's text file is edited through a live replica by default: the tab sends each edit to the server's session for the file, which orders every tab's edits, confirms them and writes the file. A tab that cannot sync live (a draft, a file with carriage returns or over the server's size cap, a standalone window, a page that opted out) saves by a debounced autosave that writes the text with the base it descends from, and a write whose base the file does not hold opens a conflict dialog. A change another program makes merges into a live session unless it touches text not yet written; then every window shows the conflict until someone chooses which version to keep. A drawing merges by element instead ([Drawings](#drawings)). [Save authority](#save-authority) holds the rules, and the system design's [Editing text](../../../../../design.md#editing-text) the promises they keep.

## One edit, start to finish

A keystroke reaches the tab at once. In a tab that syncs live, the tab's replica numbers the edit and queues it, the page keeps the queue in a recovery copy in the browser, and the tab's pump sends the edit to the server's session, which passes it to every other tab on the file. The server records the edit before it confirms it. Once the confirmation arrives the tab reads saved and drops its copy; the server writes the file a little later, and an explicit Save asks for that write and waits for it. If the connection drops first, the tab keeps its text and its unsaved mark, and nothing writes the text another way. The pump dials again, over the socket or by single HTTP exchanges, and the server's word on the tab's numbered edits settles each one: an edit the server took is not sent twice, one it never took is sent again, and where the server's text and the tab's cannot be merged the tab keeps its own and asks which to keep. A page reload meanwhile resumes the recovery copy into the tab's next load, or offers it in a banner ([Recovery records](#recovery-records)), and a server restart rebuilds the session from its recovery record.

## Where it sits

`components/FileEditorTab.svelte` hosts a tab and picks its mode. `Wysiwyg.svelte` and `Source.svelte` are two CodeMirror views over the same buffer, sharing theme, find and value-sync plumbing in `base.ts`. The buffer lives in `state/tabs.svelte.ts`, which owns saves. A text tab that syncs live keeps its text in a hub (`state/replica/mirror.ts`, registered in `state/tabDocs.svelte.ts`) over a replica (`state/replica/replica.ts`), and a pump (`state/replica/pump.ts`, bound to the page by `state/docSyncReplica.svelte.ts`) sends its edits to the server; a drawing's board has a scene session (`state/sceneSync.svelte.ts`). For both the server owns the document and the disk; any other tab saves by the classic debounced autosave through the file route. The editor reaches the server for link resolution, the pickers behind the bubbles, image upload and export, and never writes a file itself.

## Model

The document text is the Markdown source. `view.state.doc.toString()` is the text a save writes to the file; there is no rendered tree and no serialization layer. Whether that text has reached the server, a recovery record or the disk yet is a separate question, answered in [Save authority](#save-authority). The editor decorates the source in place, hiding markers and rendering widgets, so it reads like rendered Markdown while every character stays editable. This is the Live Preview model, the architecture Obsidian uses.

Because the source is the single truth, a class of structural bugs a rendered-tree model is prone to does not arise: one-character marks like `*a*`, flickering pending-mark heuristics, and round-trip escaping. `*a*` is three real characters whose emphasis token spans them all, and both `*` markers reveal whenever a selection touches that outer range, its ends included; a caret at any of the four offsets sees the same thing, Backspace deletes a real character, and round-trip is the identity. A tree model that represents `*a*` as one marked node has no integer caret position strictly inside a one-character range, which is why that model needs a per-pattern boundary patch and this one does not.

## The contract

1. **Doc invariant.** The document is the Markdown source, always. A save writes that text as it is.
2. **Token detection.** The lezer syntax tree from `@codemirror/lang-markdown` with GFM, extended by three custom parsers in `markdown/`: `[[wikilink]]`, YAML frontmatter at the document start (so headings inside it are not promoted), and a ref-aware link so `[label with [inner]](path)` still forms the outer link. Fenced code bodies parse with lazily loaded per-language packs, one chunk each. Tokens that are not lezer nodes (`#tag`, `@@mention`, dates) are matched by regex in their own view plugins, skipping code ranges.
3. **Decoration taxonomy.** Hide markers replace the syntax of marks, links, fences and heading prefixes with nothing; inline marks class the content between them; line decorations class heading, list, quote and fence rows so CSS paints size, indent and slab; atomic widgets replace a whole range (a wikilink pill, an image, a date pill, a table grid, a diagram, a page break) and register as atomic ranges so caret motion skips them in one keystroke. A list item's indent, marker and gap are one atomic prefix, and the item's first caret position is the start of its text, because a caret inside the prefix would type into a hidden span. Blockquote `>` and `---` rules are never hidden: `>` is the visual cue that a line is quoted, and a rendered rule in place of `---` makes the Markdown harder to edit.
4. **Visibility.** Marks reveal when a selection range touches the token's outer range, equality at the boundary included; the outer-range rule, rather than per marker, is what reveals both `*` of `*a*` together. A heading prefix reveals by line, because a selection test alone flickers as the caret crosses the prefix mid-line. Each atom runs its own test: the wikilink pill, the date pill, the table and a diagram show unless a range touches the range they replace, an image keeps its widget with a caret at either end and enters edit mode only from inside, and a fence reveals its markers while a range's lines overlap the block. List markers take no selection test and render the same with the caret on the item. While the pointer button is held, every test reads the selection from before the press, so nothing moves under a drag and a widget pressed shows its source only at the release.
5. **Atom strategy.** Wikilinks and internal `[label](path)` links are one pill whose kind (file, contact, image, broken) resolves through the server's link-resolution route, cached per target and dropped when this window or a watch frame reports a created, moved or deleted path. External links keep a mark on the label and hide the tail unless revealed. Tables are a read-only grid; a press on a cell places the caret at the end of that cell's source. A closed `mermaid` or `mermaid-to-excalidraw` fence renders as a diagram while the caret is outside, with the library loaded on first render and a fullscreen pan-and-zoom view on a light panel so a dark-theme diagram never vanishes on the backdrop. Tags and mentions are marks with one delegated click handler. A widget dispatches a document change only into a view the user can edit: read-only is spelled two ways, `EditorState.readOnly` for the prompt composer and `EditorView.editable` for documents, CodeMirror enforces neither against a programmatic dispatch, and `widgets/writable.ts` is the one predicate that answers both.
6. **Ranges.** A non-empty selection has no rule of its own; every test runs over every range as it runs over a caret.
7. **Bubbles.** `[[`, `![`, `@@`, `@` and `#` open a popover from `computeBubbleSpec`, which inspects the text around the caret on every document or selection change. Triggers also fire in raw mode when the caret sits inside an existing link URL, autolink or wikilink body, so a commit replaces the right range; they never fire inside code, and the reserved macro words suppress the contact bubble. A plain press on an external link, an autolink or a `chan://graph` link puts the caret at the end of its URL, which reveals the source and opens the link bubble; Cmd/Ctrl+press opens the target directly (`external_links.ts`). The bubble keymap intercepts before the defaults, and a bubble never calls `view.focus()`: the caret stays in the document and the popover runs beside it.
8. **Find.** One shared `scanMatches` pipeline and one find field serve both modes.
9. **Fold.** A custom heading gutter over `@codemirror/language`'s fold state. A line is a heading if and only if the tree resolves it to a non-empty ATX heading node, so a `#` inside a fence, a code span or frontmatter never folds, and a heading folds to the next heading of its level or higher. The gutter is custom because `foldGutter()` would chevron every foldable block, paragraphs and quotes included. Its visible markers refresh when the published syntax tree or fold state changes. A gutter click publishes the parse through the clicked line before detecting the heading, so a styled heading can fold before its chevron appears; an incomplete forward parse never implies a fold to document end. The same code-node guard keeps the block-formatting chords from rewriting a `#` comment inside a fence.
10. **Autosave.** A view never saves. A view over a hub hands each change to the hub, which writes the tab's buffer ([Save authority](#save-authority)); any other view writes its document to the tab's buffer on every change behind an echo guard, so a prop write-back never clobbers the caret. The tab's writer owns the server write.

## Decoration pipeline

Several providers each build a decoration set with their own recompute test, and CodeMirror merges them when it paints. The walker re-walks the viewport's syntax tree on a document, viewport, selection or geometry change, when the pointer hold changes the reveal selection, or when the parser hands it a longer tree; its registry yields the hide markers, inline marks, line decorations and list widgets. The atoms come from view plugins (wikilink, image, date) and state fields (table, diagram, page break, the image edit preview), each reading the same reveal selection, and the tag and mention plugins scan the viewport text.

```mermaid
flowchart TD
  subgraph TRIG["ViewUpdate triggers"]
    direction LR
    T1["docChanged"]
    T2["viewportChanged"]
    T3["selectionSet"]
    T4["geometryChanged"]
    T5["new syntax tree"]
    T6["pointer hold changes the reveal selection"]
  end
  TRIG --> Walker["walker ViewPlugin (decorationWalker)"]
  Walker --> Iter["iterate the viewport syntax tree, dispatch by node name"]
  Iter --> Reg["chanDecorations registry: marks, headings, blocks"]
  Reg --> K1["hide markers: Decoration.replace empty"]
  Reg --> K2["inline marks: Decoration.mark class"]
  Reg --> K3["line decorations: Decoration.line class"]
  Reg --> K5["list marker and checkbox widgets; the item prefix one atomic range"]
  TRIG --> Regex["regex ViewPlugins: tag, mention, date"]
  Regex --> Skip["scan the viewport text, skip code ranges"]
  Skip --> K2
  Skip --> K4["atomic widgets: Decoration.replace widget"]
  TRIG --> Atoms["ViewPlugins: wikilink, inline image"]
  Atoms --> K4
  TR["transaction: docChanged, selection, reveal selection, new tree"] --> Fields["StateFields: table, diagram, page break, image edit preview"]
  Fields --> K4
  K1 --> Merge["CM6 merges the providers' decoration sets"]
  K2 --> Merge
  K3 --> Merge
  K4 --> Merge
  K5 --> Merge
  Merge --> Render["CM6 paints the viewport"]
```

## Modes

The host owns a per-tab mode: `wysiwyg`, `source`, `pretty`, `table` or `canvas`. Markdown pairs WYSIWYG with source; an Excalidraw scene opens as the board; JSON opens as a collapsible tree and CSV or TSV as an editable grid, each with source as the toggle. Any other text file, `.txt` included, is source only, because source is the sensible surface for a `.py`, a `.toml` or a Makefile. Source mode highlights by extension through the same lazy language packs. A mode restored from a stale URL that no longer fits the path falls back to the path's default.

```mermaid
stateDiagram-v2
    [*] --> pick
    pick: open via defaultModeForPath(path, fileKind)
    pick --> Markdown: md
    pick --> Json: json
    pick --> Csv: csv / tsv
    pick --> Canvas: excalidraw
    pick --> Text: other text

    state "Markdown class" as Markdown {
        [*] --> wysiwyg
        wysiwyg: wysiwyg surface
        mdsrc: source surface
        wysiwyg --> mdsrc: Show Source
        mdsrc --> wysiwyg: Show Rendered
    }

    state "JSON class" as Json {
        [*] --> pretty
        pretty: pretty tree surface
        jsonsrc: source surface
        pretty --> jsonsrc: Show Source
        jsonsrc --> pretty: Show Pretty Tree
    }

    state "CSV / TSV class" as Csv {
        [*] --> table
        table: editable grid surface
        csvsrc: source surface
        table --> csvsrc: Show Source
        csvsrc --> table: Show Table
    }

    state "Excalidraw class" as Canvas {
        [*] --> canvas
        canvas: canvas board surface
        canvassrc: source surface
        canvas --> canvassrc: Show Source
        canvassrc --> canvas: Show Canvas
    }

    Text: source only - no rendered toggle
```

The JSON tree only renders; edits happen in source, and a buffer that does not parse is saved as typed, like any text file, with the tree view saying so. The CSV grid edits cells and re-emits the text through a small tolerant parser; broken files fall back to source.

The style toolbar carries the formatting buttons and the rendered/source switch for the WYSIWYG surface and its source counterpart. A tab keeps the user's show or hide choice once they make one, saved with the tab; until then the device decides, showing it on a phone or tablet and hiding it elsewhere, so a tab saved without a choice restores to the default of the device that restores it. On a desktop it floats over the editor's top-left corner. On a touch host it instead docks in the bar the editor draws over the soft keyboard (`MobileEditorBar`), standing in for the system's previous/next/Done bar, which the iOS app hides. The bar is up while the text has focus and a soft keyboard shows, however either came about, as the app's one soft-keyboard watcher reads it from the visual viewport (`watchSoftKeyboard`); focus the editor takes on its own, as when a file opens, raises no keyboard on a phone and so no bar. Where no soft keyboard shows (a tablet's hardware keyboard, an iPad's floating keyboard, a Pencil), a touch tap in the focused text raises the bar until focus leaves the text or a soft keyboard goes down, as Android's Back drops it. Focus in the bar keeps it; the floating status pill steps aside meanwhile. That bar always ends in a hide-keyboard key, even with the toolbar hidden, since Return in a multi-line editor adds a line and nothing else puts the keyboard away. Docked, the toolbar is always open and never fades, its controls are sized for a finger and keep focus in the text, and in source mode it shows only the mode switch.

## Drawings

The drawing island observes its surrounding layout as well as its own size. A capped, centred board can translate when Details closes or a dock moves without changing the board's dimensions, so the island remeasures its origin after ancestor size, style or structure changes, scrolling and completed pane animations. A changed origin calls Excalidraw's `refresh()`, which updates only the pointer offsets, preserving zoom, scroll, selection and the serialized scene. Observers exclude the React subtree and coalesce measurements into one animation frame; hidden boards wait for visible geometry, and teardown cancels pending work.

A drawing's board (`ExcalidrawCanvas.svelte`) writes the tab's buffer only from a seeded board: one that holds the whole buffer of a finished load as the library's own restore would put it, with the library's serialization of it as the baseline. The board seeds when the library first reports its init has settled and again whenever the tab's load finishes or its buffer changes without the board, as a reload, a conflict's resolution or a sibling pane's mirror does. It publishes a serialization only while seeded and only when it differs from the baseline or from what it last published, so a board nobody drew on writes nothing and never dirties its tab. The library's order of events this rests on is read from the pinned `@excalidraw/excalidraw` source and modelled by a test that fails when the installed version changes.

A stroke reaches the buffer after a short pause with no further change. Every way a tab or its window goes that runs page code commits the waiting stroke first, a forced close aside: a tab's close, a pane's close, a move to another window, a layout reconcile, and the `cs pane` close commands, which therefore see the stroke as an unsaved change. A window's close or hide through the desktop runs no save at all; it commits every waiting stroke into the recovery buffer and the next page load offers it. A drawing's save checks its text first: text that does not parse is not written, the tab keeps its editor with the text as typed and the toolbar says why, and such a tab takes no live session so its eventual write meets the conflict check.

With a live scene session the server is the authority. Local changes are element-level pushes the authority merges by Excalidraw's version rule and fans to the other attachments; remote changes arrive as updates the canvas reconciles. Each snapshot says whether the authority holds a disk conflict, and the tab's conflict mark follows it, set or cleared: an attach to a conflicted scene shows the conflict's question at once, and the snapshot the authority sends every attachment after an Overwrite of the disk, or after a Reload that leaves the scene as it was, ends the mark in every window. A Reload that changes the scene sends an update instead, and a conflict the authority meets while a tab is attached sends nothing, so another window's mark follows those only at its next snapshot. The board binds to its session after its first seed, and the bind replays what the session holds beyond the file, so an older copy in the file loses to the session's. What a board has noted as its session's authority's (each element's version, each file) is of that session alone. A rename gives the tab a session at its new path while the board stays mounted, and that session's authority is built from the file the move brought, which lacks what the first session took and had not written. So where another session binds, the notes are dropped and its snapshot notes what its authority holds: the board offers it everything else it holds, that stroke or file among it, and the authority merges it by version. The same session bound again, as at a remount inside the release linger, keeps them. Only the grid and the background of the appState reach the board, and an appState key has no version, so the keys this window picked are kept as a claim laid over the authority's value until a push carrying them is acknowledged; a reload, a resolve to the disk's scene, or a read-only flip ends the claim. A tab can hold a session with no seeded board (a restored tab never brought to the front), and a save of such a tab writes nothing: a classic write of its buffer would delete every element the text lacks, a peer's edit among them. An authority that says it is clean, with no conflict, and names no file time holds no file: its file went, the scene in its snapshot is the one it let go, which no file and no record holds, and `removed` follows. A drawing that meets it at a socket's first snapshot takes nothing of that snapshot, clean or holding changes of its own, for a 4 s bound, past which an authority that has said no `removed` let no file go and its snapshot is taken as the socket's first: the board keeps its scene and the tab its tokens, nothing is replayed, and nothing is pushed (a stroke made meanwhile stays the board's), since chan-server refuses a push into such a session, and a server of the previous release takes it and writes the file again. A stroke on the wire as the authority lets its file go is answered by the `removed` that follows, or by the refusal named `removed` where the server read the push before it had sent that frame: a scene's push cannot land twice, elements merging by version, so either word settles it, the stroke stays the tab's unsaved scene, the tab is missing its file, and no push is left in doubt to hold Save here; a push whose socket was lost before that is answered by neither and stays in doubt. The `removed` that follows marks the tab missing, and a later snapshot is taken as the socket's first.

A live board asks for `replace_retry=1`. When a whole-scene write intervenes, `retry-push` refuses the outstanding push. The board echoes the replace number in `replace-seen` and resends the same bytes before any queued successor. A released board sends neither frame and stamps no version or file time. A changed buffer stays unsaved for the files route, and an unchanged buffer keeps the save hold. A concurrent board can still win a tie by the lower nonce or add an unseen element. A page without opt-in reconnects on `scene-replaced` and can keep a lower-nonce local winner without offering it again because the board tracks versions. A server without retry support ignores the query and leaves a delayed push free to undo a Source edit.

A drawing's session answers a push the server refuses whole. chan-server refuses a push and applies none of it while a move holds the session (`moving`), while it holds its editors for a storage reset (`resetting`), for a push that is no scene (`bad-scene`) or that is past the size limit (`doc-too-large`), and into a session that let its file go (`removed`, above). Such a refusal on the socket of the push on the wire is that push's answer: the session lets the socket go, the push's elements and files go back to the board, which offers them to the session whose snapshot comes next, and the push is settled, so no push in doubt holds a save or Save here. A refusal the session outlives dials again. `doc-too-large` stops the session for good, and the files route's save writes the buffer a bound board mirrored. An error frame of another reason (a frame the server could not parse, a closed session's refusal) says nothing of the push, which stays in doubt as at a lost socket.

A Reload's answer is judged for a drawing by the person's edits of the board ([Save authority](#save-authority)), which its offers bring: an element at a version the board has not offered, an appState other than the last one it offered since it took the authority's, and a file it has not offered. Only a seed from a buffer puts an element on the board at a lower version than it held, and an answer that takes the disk's scene seeds the board, so the versions offered are forgotten then: an element the Reload put back at an older version and edited again is an edit, as is a background picked again after a snapshot, an update or a Reload handed the board another. A snapshot never lowers a version on the board, so what the board offers again after one (held for a request, or handed back at a drop) is no edit. Every Reload that takes the disk drops the push the session had queued, and takes that push's parts back out of the session's own copy of the authority's scene, which the authority never had: a board bound later in that session, as at a remount inside its linger, is replayed that copy, and never gets back what the person gave up. A Reload answered at a version older than one the session heard since, another writer's change past it, goes by the rule in [Save authority](#save-authority): not applied only where the person edited the board since the choice. With no such edit, a session that holds its socket's snapshot, under a bound board that adopted it, keeps the scene it heard: the queued push, its parts in the session's scene, and the claim go as at any Reload, the server's dirty state stays as the frames said it, the later change unwritten until its flush, the tab keeps the session's version and takes only the conflict's end from the answer, the changed-on-disk banner ends as at any Reload the tab takes, a clean tab of the path in this window takes the scene the tab ends on, as it takes an adopted answer's text, and nothing is said. A bound board takes the session's scene in place of its own, which drops what the person gave up and keeps the later change, and the tab mirrors it. The board is handed copies of the session's elements, in the order the library's reconcile puts a scene: the session holds them in the order its frames brought them, and the library re-indexes, in the element itself and at a new version, each element of the array it is handed that is out of fractional-index order, so the board would end with an order and versions the server lacks and the session's copies would claim them. With no board bound, as across a remount inside the session's linger, the session keeps nothing: the tab takes the answer whole, its version included, so a save of its buffer names the scene that buffer holds and the server meets it as the write conflict where the later change passed it, and the next board's bind replays the session's scene over that buffer, an older copy losing to the session's. A session that is not attached, or has no snapshot on its socket yet, leaves the tab to take the answer as at any Reload, and the snapshot still to come brings the later change.

A mounted drawing that stops being eligible for its session (Source mode, a load, a missing file) releases it at once: a session left to linger would read the tab as attached while no board shows it, and judge a Reload answered meanwhile by the board's edits, of which typing in Source makes none. A board that leaves for Source with its last stroke's push on the wire still lets the tab go at once: no session holds the tab and nothing mirrors a status on it. That push's socket stays, within 4 s, for the push's answer and, where it changed the scene, the flush that writes it, and nothing else of the socket reaches the tab. The tab's save waits meanwhile, with nothing on its save line, since a write while the push may still land after it would be undone by it. The answer ends the wait, and the ack and the flush stamp the tab with the version and the file time its write must name, over what the release left only and only where no other writer's frame came on that socket, since the buffer lacks that writer's change, and no change the board was handed before it left is unwritten (below); a refusal, or the word that the file went, answers the push too and stamps nothing. With no answer within the bound the push stays in doubt, as at a release with no wait, and the save is held with its line. A board that leaves for Source with its last push acked and the flush that writes it still to come keeps that socket the same way, within the same bound and under the same guards, for that flush alone, where the buffer holds what the flush writes: the board adopted its session's scene and made each change the server has not written. The flush stamps the tab's file time, so the first save from Source is not met as another program's change; with no flush within the bound the save goes naming the time the tab had, which the server meets as the write conflict, and the person is asked. A change the board was handed (another writer's update, a snapshot holding changes) reaches the buffer only at the library's next render, a task later, so a board that leaves with one the server has not written has nothing stamped: an acked push waits for nothing, the answer to a push on the wire and the flush after it stamp nothing, and the save names the time the tab had and is asked rather than written over that change. A board whose buffer already holds such a change is asked the same, as the safe side of not knowing which. A new socket's first snapshot gives a push left in doubt a known outcome, and from there the save line says, while the tab's unsaved mark stands, that the server has yet to write the scene, and no longer that the previous push has not been confirmed. Text typed in Source keeps every element's version, since a hand edit makes none, so a session's first snapshot would put each element it changed back at the same version, an equal version taking the authority's copy, and put back each it deleted, with the tab reading saved. On a drawing's return to its board with text past what the board left with and past its saved text, the tab takes no session until a write of that text through the files route lands, and the return asks for the write at once, or, where a release's wait still runs, when that wait ends. The write names the tab's version and file time whatever the state of the board's last push: a push that landed moved them, and the server meets the write as the conflict, which is asked, while no session is taken. The server's replace takes the text, each changed element one version past its own and each deleted one a tombstone, so the session's snapshot shows it. A load's end takes a new session, whose snapshot the reseeded board adopts. A remount of the board, as at a move to another pane, still lingers.

While a drawing's session holds a disk conflict, its snapshot names the disk side that conflict holds, by the file's time (`conflict_disk_mtime_ns`, null for a gone file) and the side's name (`conflict_disk_side`), and a `conflict` frame names the side the conflict moved to when another program changes the file again (`disk_mtime_ns`, absent for a gone file, and `disk_side`). Overwrite disk names the last of these, or a later read's, which the session takes as its word, as a text tab's pump does, as its `disk_mtime_ns` and `disk_side`. A snapshot that names no side, from a server of the previous release, leaves the Overwrite to read the path first and name what that read names, and a Reload that takes the disk ends the conflict the session named.

## Bubbles

A document or selection change recomputes the bubble spec; the host mounts or reuses one popover and commits a range replace through a high-precedence keymap, never stealing focus from the document. A bubble that closes itself is not reopened while the caret stays in the trigger that opened it, since the next keystroke there only changes the query; a new trigger clears that memory. Hiding the editor dismisses its bubble, calendars and previews, and showing it again does not reopen them. The wiki, tag, mention and image bubbles share one keyboard model (arrows, Enter, Escape, click) and each owns its results and preview.

```mermaid
sequenceDiagram
    actor User
    participant View as CM6 EditorView
    participant Listener as bubbleListener
    participant Triggers as computeBubbleSpec
    participant Host as Wysiwyg handleSpec
    participant Popover as bubble UI
    participant Keymap as bubbleKeymap

    User->>View: type or move caret
    View->>Listener: ViewUpdate per transaction
    Note over Listener: recompute only on docChanged, selectionSet, or recomputeOn
    Listener->>Triggers: computeBubbleSpec(state)
    Note over Triggers: caret-context scan, URL slot or wikilink body becomes raw mode, code ranges and reserved macros suppress
    Triggers-->>Listener: BubbleSpec or null
    Listener->>Host: onSpec(spec)
    alt same kind, anchor and mode
        Host->>Popover: setTriggerEnd then setQuery, reuse popover
    else different kind or null
        Host->>Popover: dismiss old, mount fresh at caret anchor
    end
    Note over Host,Popover: caret stays in the doc, never calls view.focus
    User->>Keymap: keydown Enter, Escape or arrows
    Keymap->>Popover: handleKey before CM6 defaults
    Popover->>View: dispatch replace triggerStart..triggerEnd
    Note over Popover,View: commit without view.focus
```

## Save authority

A file tab's text has one writer, and the tab's load decides which. A load that finds the text eligible gives the tab a live replica: a hub that holds the text and a pump that sends its edits to the server's session for the file. The code calls such a tab pumped, and so does this section. A drawing's board edits through a scene session of its own ([Drawings](#drawings)). Every other tab saves by the classic path, a debounced write of the whole text through the files route. No tab has two writers: a pump never hands a save to the classic path and never writes the text whole, and the classic autosave writes nothing for a pumped tab (`classicAutosaveDue` in `state/tabs.svelte.ts`).

The editor owns what a person sees of this and what they choose: the dirty mark, the save line, the tab's banner, the tab's local copy ([Recovery records](#recovery-records)) and the conflict choices. The server owns the order of the edits, their acknowledgement and the recovery record that reopens them ([Documents, drawings and files](../../../../../crates/chan-server/design.md#documents-drawings-and-files)), and chan-workspace owns the conditional replacement of the file ([Writes](../../../../../crates/chan-workspace/design.md#writes)). The server records a text edit before it confirms it, which its hello states as the `durable-ack` capability, so the edits of a pumped tab that reads saved and drops its local copy are in the server's recovery store. The server writes the file a little later; an explicit Save asks for that write and waits for it.

### Which tabs sync live

Eligibility is decided at each load's install (`installTabDoc` in `state/tabDocs.svelte.ts`, `isReplicaEligible` in `state/replica/replica.ts`). The text gets a hub and a pump when the window is a workspace's, the path is not a draft's, the file is editable text and not a drawing, the text holds no carriage return (the replica splits lines on `\n` alone) and it is within the server's cap on editable text (`max_editable_bytes` in the read's answer). Drafts, files with CR line ends, files over the cap and every tab of a standalone window stay classic.

A page opts out with the `chan.docsync` storage key, read once as a load starts (`liveSyncOptedOut`): `0`, `off` or `false`, or storage that cannot be read, makes that load classic. What a load decided stands until the tab's next successful load. A key stored later, a remount, a rename or a lost transport changes nothing, so a tab never changes writers under its text.

A load that would replace text the tab's writer has not settled installs nothing unless the person chose it: a pumped load starts from the file's text alone and takes no classic buffer into its queue, and a pump that holds unconfirmed edits is not replaced unasked. The text is stored as a recovery copy before the load is turned down.

### The replica, the hub and the pump

The replica (`state/replica/replica.ts`) is headless and immutable: the tab's text, the last text the server is known to have held at a position (a history id and a version), and between them the person's edits as a queue. Each edit takes a number under a client id, waits in the queue until the server confirms it, and is rebased over other writers' updates as they arrive, by `@codemirror/collab`, which the replica hands one entry at a time. An attach names the client id, the position and the hash of the synced text. The server answers with the updates since that position, where the echo of each of the tab's own edits confirms it, or with a snapshot, which carries a receipt: the highest number the server holds under that id. So an edit whose answer never arrived is neither sent twice nor dropped. Over a snapshot the replica adopts the server's text where it holds no edits or already equals it, sends its queue again where the server's text is still its base, and otherwise merges the two by line (`state/replica/merge3.ts`). Where it cannot stand behind a merge it keeps the tab's text, retires its queue and asks: the two texts share no base, the server has lost the base, an edit's outcome is unknown, the file's history changed, the snapshot keeps fewer than half of the base's lines, the changes overlap, or a peer changed lines the tab replaced as a whole.

The hub (`state/replica/mirror.ts`, one per tab id in the registry of `state/tabDocs.svelte.ts`) holds the tab's replica and every editor view open on the tab. A view's own edit goes to the replica and to the other views. A change from anywhere else (a server update, a whole-text write of the person's such as Restore or Remove trailing whitespace, a load's install) goes to every view, and each change of the text is written to the tab. A view that is composing, or holds input CodeMirror has not read, takes no dispatch, which would throw that input away: the hub holds the change for that view and releases it once the view has read everything. The registry keeps the hub beside the tab, by its id, so the copy of the tab object a move puts in the layout keeps it.

The pump (`state/replica/pump.ts`, bound to the page by `state/docSyncReplica.svelte.ts`) is the transport: a pump serves one load and never outlives it. It dials the document socket `/api/doc/ws`, checks every hello for the `durable-ack` and `lineage` capabilities, hands each answer and frame to the replica, and pushes the queue's leading run one batch at a time. It falls back to single exchanges over `POST /api/doc/sync` when the socket fails or goes quiet with work pending. It never numbers an edit itself, never holds two pushes in flight, sends nothing while a close's barrier or a resolution's request holds it, and sends nothing under a client id whose name the page does not hold. That id is the id of the tab's recovery copy, which the page holds by a Web Lock where the browser has them, so two pages never number under one id.

A pump stops for its load when nothing it could send can land: the server lacks a capability or the sync route (`older-server`), the document holds a carriage return (`crlf`), the file moved on the server or the tab left the path its pump is bound to (`moved`), or a version is past what the page can count (`version-overflow`). A stopped tab keeps its text, its hub and its unsaved mark, and only a load gives it a pump again.

Presence rides the pump's live socket and nothing else: the carets a snapshot answer names, each caret that moves and each that goes (`replicaPresence`, drawn by `editor/collab/remoteCursors.ts`). The tab's own caret goes out at most every 100 ms from the view that holds it, and not while the tab is read only, a close holds it, or a view holds unread input. The tab strip's peer count reads the same carets (`filePeers` in `components/Pane.svelte`). A caret confirms no edit and reaches neither the replica nor the reading.

### What a pumped tab reads

One reading per pumped tab says where its text stands (`PumpReading`, read through `replicaReadingOf`). Its status is `saved` when nothing is outstanding and nothing has failed, `unsaved` while a transport is usable or the wait is the page's own, and `offline` otherwise. Beside the status it names what stands in the way: a stop, a file that is gone, a file left unchecked (the server refused an attach and nothing has said whether the file is there), a push the server could not record, a file write the server failed, a disk conflict, a size block, a sync request the server refused, edits held unnumbered, a wait for a client id's name, and a first answer still to be verified.

Everything a person sees of a pumped tab derives from that reading and the replica's open question, and nothing from the tab's saved text or marks, which are the classic path's: the dirty mark (`holdsUnsavedText`), the save line, the tab's one banner (`replicaBanner` in `components/FileEditorTab.svelte`), what a close may lose (`pumpedTabRisks`, read by `state/closeState.svelte.ts`) and whether the recovery copy is kept. The watcher's word that the file changed raises no changed-on-disk banner on a pumped tab, since the server brings the change.

The banner shows one state at a time, taken in this order, with the ways out that keep the tab's text:

- What ends live editing for the load. A stop: Reload, Save a copy, Download. The file gone from the server: Save here, Find, Save a copy, Download, Close. A file left unchecked: Download, while the pump retries.
- A question: Keep my edits or Use the current text, with the other side's text shown read-only beside the choice.
- What holds the edits back from the server. A push the server could not record, a text over the size cap, a refused request or numbering held at its limit: Save a copy, Download. A wait on another window of the browser for a client id, or no client id to number under: Keep my text as a copy, which stores the text with its lineage as a recovery copy and reloads the tab from the file.
- What only delays the disk write. A file write the server failed: nothing to choose, since the server holds the edits. A disk conflict: its two resolutions (below).

Keep my edits publishes the tab's text over the other side as one update; Use the current text takes the other side. Either way the side not chosen is first kept on the device as a recovery copy, and an answer is taken only for the question and the texts as shown (`answerReplicaQuestion` in `state/tabs.svelte.ts`). Save a copy writes the text to another path by one exclusive create. Download saves the tab's own text, never the server's copy, which can lack edits the pump has not settled.

### Save, close and reopen

An explicit Save (`saveTab`, the Save file command `app.file.save`) of a pumped tab reaches its pump alone. The pump drains the views' input and runs one exchange over the sync route that attaches, carries at most one push and asks the server to flush. It answers saved only for a settled, error-free flush. A flush that finds the document dirty again with no error is a save whose write to disk is not proved, and the save line says other edits reached the server meanwhile. Every other answer holds the save with its reason on the save line (edits still waiting, a record or a write the server failed, a refused or lost request, no connection, a choice or the size cap in the way, a stop, a missing file), and nothing is written another way. Where the person's setting asks for it, their Save strips trailing whitespace as one edit in the turn the pump takes the Save, so that Save's own exchange carries and flushes it and no push goes ahead of it. The pump's own pushes and a close's steps never strip.

A close runs through the close controller (`state/closePreflight.svelte.ts`). Its drain reads the editors' input, stores each tab's recovery copy, kicks the pumps in scope and waits on them within a budget; it runs no save of a pumped tab and asks for no flush. It then reads what each tab may lose and asks where something is at risk. Just before its first step that cannot be undone it raises the close barrier, which freezes each pump in scope in the same call: the socket closes, and no frame, exchange, probe or timer issued before the freeze applies anything after it. A barrier lowered with the tab still open thaws the pump, which attaches afresh. The close of any tab that opened empty and is still clean and empty deletes its file instead, asking the route to delete only an empty file (`if_empty`).

A tab closed with its copy kept can be reopened: the reopen loads the file under another pump and resumes the copy, whose edits go out once, under the numbers the closed tab gave them. A close the person chose to make without the edits removes the tab's copies with it (`commitDiscard` in `state/recoveryCopies.svelte.ts`).

### Disk conflicts and resolutions

The server's session holds a disk conflict when another program changes the file over text the session has not written: it stops writing the file and tells every attachment. A pumped tab's conflict is its pump's word alone, with the disk side the conflict holds, named by the file's time and by a name the server derives. The pump starts from what the load's read said of the session, its conflict flag and its disk side (a side the read names no time for is a file that is gone), so the tab reads conflicted, and Reload from disk asks, before the socket has said anything: a socket that stays silent, a `hello` or a resume leaves that standing. From there a snapshot's flag and the `conflict` frames replace or end it. The banner offers Use disk text and Overwrite disk, each behind a confirmation (`forceReloadFromDisk`, `overwriteDiskConflict`). Both go through the server's resolve route by one function (`sendResolution` in `state/tabs.svelte.ts`) and name the position of the server text the tab shows, which is the replica's base; an Overwrite also names the disk side, so the server writes over no file the person has not been shown. The server refuses a resolution chosen over a position or a side it has moved past (`stale_resolution`); the page then reads the path once and asks again.

While a resolution's request is out, every pump at its path is frozen, so nothing typed after the choice reaches the server ahead of it. The answer's text is never written over a hub's: the pump attaches again, the replica takes what the server holds, and the held edits go out over that attach. A yes to Use disk text is carried out only where the person made no edit since the question, the editor holds no unread input, and the tab still shows the server text it showed as the question was asked. Reload from disk of a pumped tab takes the same route while its pump still sends, and asks first where the tab reads unsaved. A tab whose pump stopped or whose file is gone reloads by a load instead, which binds another pump where the text is eligible; its text is stored as a recovery copy before anything is asked.

A drawing's disk conflict, and one a classic tab meets, resolve through the same route. For them the answer applies only to the text or scene the choice was made over: where the person edited since, it replaces nothing and the status line says the reload was not applied. With no such edit, an answer older than another writer's change the tab's session heard since leaves the tab on that change, never on the answer's older text or scene ([Drawings](#drawings)). A classic tab meets a disk conflict that the server's session holds through its read or a refused write, as a banner with the same two choices or as the conflict dialog.

### A file that is gone

A pump learns that its file is gone from the server's `removed` frame, or, after a refused attach, from a read of the path that answers 404. After a refused attach the file stays unchecked, and the tab does not read saved, until an attach is answered or that read finds the file there or gone. A tab whose file is gone keeps its text, and its missing state offers:

- Save here: one exclusive create of the tab's text at its own path, never a write over a file (`saveMissingReplicaHere`). The tab's queued runs are proved spent and its copy stored first, so the same edits cannot arrive twice. The file is then read back by a load reserved to verify it, whose pump checks the first answer the server gives it against the tab's text, so a file that holds other text asks which to keep. A create refused because the name is taken, or whose answer never arrived, reads the path the same way.
- Find: a search of the workspace for the file's text. Opening a result leaves the tab as it is.
- Save a copy and Download, as in any banner.
- Close: closes the tab with its text kept as a recovery copy, which a reopen of the path in the window can recover. Where the copy cannot be proved stored the tab stays open (`closeMissingReplicaTab`).

No re-open is offered for a pumped tab, since a re-open loads another read over text only its pump holds. A rename the page follows takes the tab off the path its pump is bound to: that pump stops as `moved`, and a Reload binds one at the tab's path.

### Loads

A load (a first open, a reopen, a restored layout, a Reload, a missing file's re-open) reads the file into a buffer of its own and touches nothing of the tab until the read is whole. One step then installs the text and its tokens and, for eligible text, the hub and its pump. A read that fails, ends short or receives nothing for 30 s installs nothing, and a tab that held a buffer keeps its text, tokens, marks and recovery copy. A load installs nothing over text the tab took while it read, and nothing over text that may be the tab's only copy (unsaved text, a missing file's, a gone draft's) unless the person chose the file's text. A load whose tab followed a rename while it read ends with nothing installed. A pumped load takes its turn among the loads of its path as it starts, sweeps the recovery copies left at the path once its hub is installed, and only then starts its pump ([Recovery records](#recovery-records)).

A file tab is one object whichever tree shows it. Hybrid Nav's draft places tabs and copies none: the layout and the draft's panes hold the same object, so a tab's text and its base are in one place for the whole mode. Every writer (an editor, a hub, a drawing's session, a load's install, a resolution's answer, a save's answer, a rename) writes that object, and nothing is carried from one copy to another when the mode ends.

### The classic path

A tab that no pump holds and no drawing's session owns saves by the classic path: a draft, text with CR line ends or over the cap, a tab of a page that opted out, a standalone window's tab, and a drawing outside its session. A debounced autosave, or an explicit Save, writes the buffer whole through the files route, naming the base the text descends from: the file's time, the version and history id the tab read from a server session where it read one, and the hash of the tab's saved text (`base_sha256` with line ends as LF in a workspace window, `expected_sha256` in a standalone one). A tab that holds no token for the file writes create-only (`if_absent`), so a file another program put at the path is met as a conflict, never replaced. One save runs per tab life at a time, and its answer is the tab's only while the tab is at the path the save wrote and holds the buffer the write went out over.

A write whose base the file does not hold is refused, and the conflict dialog (`components/ConflictModal.svelte`) asks: Reload file, which reads the file by a load, Overwrite file, which sends the write again under what the refusal named, or Decide later. A write the server's session took and could not write to the file is answered 503 `write_unflushed`: the tab names the text and the version the session holds as its base and stays unsaved, with the failure on its save line. A watch event for a write that is not this window's raises the changed-on-disk banner and reloads nothing; its Reload asks first over unsaved text. A save refused because the file is gone marks the tab missing its file with its buffer kept, and the missing panel offers Save here, the re-opens where the tab holds nothing unsaved, Find and Close.

```mermaid
sequenceDiagram
    actor User
    participant CM as "Editor (CM6)"
    participant Sync as "createValueSync"
    participant Tab as "tab.content"
    participant Save as "scheduleAutosave"
    participant LS as "recovery record (localStorage)"
    participant Srv as "file write route"
    participant Res as "session-conflicts resolve route"
    participant WS as "/ws watcher"

    User->>CM: type (docChanged)
    CM->>Sync: onDocChanged(update)
    Note over Sync: the echo guard skips self-applied external writes
    Sync->>Tab: value = doc.toString()
    Tab->>Save: debounced autosave
    Tab->>LS: debounced mirror
    Save->>Srv: content, disk token, authority version, session id and base hash
    alt precondition met
        Srv-->>Save: saved, new token, version and session id
        Note over Save: saved text updated, mirrored to sibling tabs
    else the file is gone under a live root
        Srv-->>Save: write_conflict with no time on disk
        Save->>Srv: read the path
        Srv-->>Save: not found
        Save->>Tab: File moved or deleted, buffer kept, no dialog
        User->>Save: Save here: a create-only write, which recreates the file or meets one that took the name as the conflict
    else precondition missing, version mismatch, another session object or another base text
        Srv-->>Save: write_conflict with the current version and session id
        Save->>User: conflict dialog: Reload or Overwrite
        User->>Res: reload or overwrite
        Res-->>Tab: resolved read view
    end
    WS-->>Tab: a write that was not this window's
    Note over Tab: changed-on-disk banner, no reload
```

*The classic path, taken by a tab that no pump holds. A pumped tab sends numbered edits instead, and its Save is a flush the server confirms.*

## Recovery records

Text that may exist only in a tab is kept as a recovery copy in the browser's localStorage (`state/recoveryCopies.svelte.ts`, with the stored form in `state/recoveryCodec.ts`). One test decides whether a tab needs a copy. A pumped tab needs one while its pump has anything unsettled (`pumpedTabRisks`). Any other tab needs one while it holds text the file is not known to have, a missing file's or a gone draft's text, a save in flight or failed, or a drawing's change its session has not seen written. A change is stored after a short debounce, a close stores at once, and a tab that stops needing its copy removes it.

Each open life of a tab has one copy at a time, under a key of the workspace root, the path and a copy id. The root keeps two workspaces' same-named files apart. The page takes a Web Lock on the copy id and holds it while the life writes under it, which tells a copy whose writer is still open from one a closed page left. A pumped tab's copy holds its replica: the server text it builds on, the queue, and the ids its edits are numbered under. The replica numbers under the copy's own id, so a resumed copy sends its edits under the numbers they have. Every write is read back, and a tab counts as stored only while storage holds what it shows; a copy that storage refuses is said on the tab. A copy older than seven days is removed at app load.

Copies that other page loads left are resumed or offered (`state/recoveryOffers.svelte.ts`). A pumped load sweeps its path once its hub is installed and before its pump dials: a free copy that holds a whole replica resumes into the load with its queue, and those edits go out by the load's pump. Any other copy is offered in a banner in the path's tabs. The page claims a copy by its lock before it offers it, so a copy whose writer is open in another window is not offered while that window lives, and a copy written without a lock is offered in words that say its writer may still be open. A page's own copies are never offered while their tab lives. Restore puts an offer's text in the tab as the person's edit, into a pumped tab as one update through its hub. An entry in the format of earlier releases is offered after these and never resumed (`state/editorBuffer.ts`).

A draft's tab that is missing its file keeps its copy while it holds text that is not a new draft's seed, whether it reads saved or not: the draft is that text's file, so the tab holds the only copy. The tab of any other file that is missing it keeps its copy while it holds text, saved or not, since it may hold the only copy of that text. So does the tab of a file the watcher said is removed, or whose check of the path has had no answer, until something answers whether the file is there: a page reload in that wait would otherwise lose text whose file went. Once Save here has written the text and the tab holds the file again, the copy goes as a saved tab's does.

On a live drawing, Restore does not replace the board, which holds the authority's scene a peer may have changed since: it lays the copy's newer elements and missing files over the scene as a local change and pushes them, and takes nothing of the copy's appState, whose keys cannot be told from older values.

## Slide decks

A Markdown file whose frontmatter declares a slides spec (an aspect ratio of 16:9 or 4:3 and a zoom factor) is a deck. Pages split at page breaks, an `<hr>` whose only attribute is the class `chan-page-break`, which `@pagebreak` writes and which every surface recognizes through one module so a line is a page break everywhere or nowhere. The outline shows numbered thumbnails rendered from the buffer, Preview shows one slide at a time in a fullscreen viewer and Present plays the deck. The slide DOM, its diagram and image hydration and its page CSS come from `slide_dom.ts`, shared with the PDF export, so a slide looks the same in play, in a thumbnail and on paper.

## Wikilink labels

Wikilink labels reach the renderers through `api/markdown.ts` and its DOMPurify boundary: slides and printable documents, Copy as HTML, the link preview and table cells each pass `{ wikilinks: true }` at their render call (whole documents also pass `{ frontmatter: true }` so metadata keeps its brackets), while a call without the option keeps the authored syntax. A survey body passes `{ wikilinks: "strict" }`: it is an agent's prose about code, where double brackets are as likely a shell test as a link, so a `[[...]]` whose body opens with whitespace (a shell conditional always has a blank after `[[`), holds a bracket (a nested array; the link syntax has no escape for one) or is a POSIX class such as `[[:space:]]` reads as typed, and so does any `[[...]]` inside a shell test on its line, such as the pattern in `[[ $x == [[note]] ]]`, which the grammar reads alone because it refuses a `[[` whose body holds another; any other shows its label. The editor pills every `[[...]]` its grammar reads, so a padded link such as `[[ note ]]` is a pill in the editor and typed text in a survey body, and text shaped exactly like a link, such as a TOML `[[bin]]`, shows a label in both unless it sits in a code span. The editor's Markdown grammar identifies the links in the original source, and its label parser in `links.ts` trims an explicit alias or shows the last path component without its `.md` suffix, omitting heading and block anchors. Character references keep labels literal through the Markdown renderer, including markup and entities; inline code, fenced blocks and the rules of an inline `<style>` element keep their authored brackets.

## PDF export

`exportMarkdownToPdf` renders in the page itself: a deck gives one A4 landscape page per slide, a document is paginated A4 portrait, each page is composed as DOM, made self-contained and rasterized, and embedded as one PNG through pdf-lib, loaded on first use. A page is drawn from an SVG document holding the page in a `foreignObject`, which loads no external resource, so images, fonts and CSS URLs are inlined first and an audit refuses anything left external; a missed reference would rasterize as a blank, and a named failure beats a silently incomplete PDF. Images are the one thing that SVG document is not trusted to paint, because an engine may report it loaded before the images nested in it have decoded: each image is decoded in the app document, the page keeps an empty stand-in of its size, a marker raster says where the stand-in landed, and the bitmap is drawn there with its object-fit and clipping. An image the lift cannot place (a rotation, a clip path, a mask) stays in the page document.

Pagination measures block geometry only once every diagram and image in the composition has settled. A deck page is laid out in the box a slide gets on a reference screen and rasterized at the scale that maps that box onto the page, so one deck gives one PDF from any window and from `cs export`; a slide larger than its box comes out whole and smaller. A `cs export` job runs inside a workspace window's page, reports each finished page so the server's quiet bound restarts, uploads under the server's guard to the job's output path alone, and stops at the server's stop frame.

Document page windows partition the measured content without gaps or overlap. Automatic cuts before an oversized block or a pulled heading chain must leave non-break content in the preceding window when a full page from the same start can reach content. If such a candidate cut would leave only a gap, pagination keeps the start and cuts at page height instead, keeping a pulled heading above the first slice of its block. At a plain block boundary, fitting blocks move whole; a fitting block within one margin of a page height, just after an explicit break or under the document's top margin, can still leave a thin blank page for that margin. Explicit author breaks retain their cuts, including blank windows between consecutive breaks; a full page of authored whitespace and the empty-document fallback remain. A trailing break adds no empty final page.

## Implementation notes

- List continuation, indent and outdent match the current line with a regex rather than the tree, so the edit stays cheap and correct while the parser lags; Backspace at an item's text start reads the tree, since it acts only where the decorations hide a prefix.
- Heavy or optional modules load on first use: mermaid, mermaid-to-excalidraw with Excalidraw and React, turndown for HTML paste, HEIC conversion before an image upload, pdf-lib, and the per-language code packs.
- Rich copy carries workspace images across windows and workspaces: a selection with an image writes the exact Markdown as text and a wrapper with inlined images as HTML, so a chan-to-chan paste is lossless and an external app still renders it.

## Out of scope

- In-cell table editing: the grid is read-only and edits happen in the revealed source.
- YAML highlighting inside frontmatter: the block is isolated and dimmed, the body unstyled.
