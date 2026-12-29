// The move facade of `Workspace`: a move of an entry of the user root that
// a crash at any point leaves recoverable, from the records it keeps in the
// workspace's editor store.

use std::sync::Arc;

use super::Workspace;
use crate::error::Result;
use crate::move_intent::MoveStore;

impl Workspace {
    /// The records of this workspace's moves, kept in its editor store
    /// ([`editor_sessions`](Self::editor_sessions)), which this opens on
    /// first use as that call does: its directory created, and every
    /// directory above it up to the chan home synced. Beyond that the call
    /// reads no file, writes none and makes no directory: a workspace that
    /// never moved anything keeps no move record and no directory for one.
    /// The value lives as long as the workspace, and every call answers the
    /// same one.
    pub fn move_store(&self) -> Result<&MoveStore> {
        if let Some(store) = self.move_store.get() {
            return Ok(store);
        }
        let records = Arc::clone(self.editor_store()?);
        Ok(self.move_store.get_or_init(|| MoveStore::open(records)))
    }
}
