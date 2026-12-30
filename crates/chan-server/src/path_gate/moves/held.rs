//! One blocking step under the generation's recovery admission. The owner
//! supplies a freshly proved decision and keeps both keys until release.

use crate::path_gate::doc_sessions::DocRegistry;
use chan_workspace::{HeldMove, HeldPhase, Result, Workspace};
use std::sync::Arc;

pub(super) fn retire(
    ws: &Arc<Workspace>,
    held: HeldMove,
    docs: &DocRegistry,
    start: usize,
) -> Result<HeldMove> {
    if !held.debts().is_empty() {
        return held.clear_resolved_debt(ws);
    }
    // One blocked sibling must not prevent another from making progress.
    let rows = held.paths();
    let (first, rest) = rows.split_at(start % rows.len().max(1));
    let Some(row) = rest
        .iter()
        .chain(first)
        .find(|p| p.phase != HeldPhase::Released)
    else {
        return Ok(held);
    };
    let path = row.path.clone();
    let retiring = if row.phase == HeldPhase::Pending {
        docs.advance_held_path(ws, &held, &path)?
    } else {
        held
    };
    // A reproved retiring decision survives loss of any prefix of the
    // parts. Reconstructing a draft now could use a truncated authority.
    let store = ws.move_store()?;
    store.retire_parts(&retiring, &path)?;
    store.release_path(&retiring, &path).into_result()
}
