//! Compile-fail probes of the path gate's boundary, one per value of the
//! `chan_gate_probe` cfg, each compiled alone by
//! `scripts/check-path-gate-probes.py`. No build of the server names the
//! cfg, so none compiles this module.
#![allow(dead_code)]

#[cfg(chan_gate_probe = "read")]
fn read(state: &crate::state::AppState) {
    let view = state.workspace.read_view(); // gate-probe: read
    let _ = view.map(|v| (v.read_text("a.md").is_ok(), v.list("").is_ok()));
}

#[cfg(chan_gate_probe = "mutator")]
fn mutator(view: &crate::path_gate::read::WorkspaceReadView) {
    let _ = view.write_text("a.md", "x"); // gate-probe: mutator
}

#[cfg(chan_gate_probe = "getter")]
fn getter(state: &crate::state::AppState) {
    let _ = state.workspace.try_workspace(); // gate-probe: getter
}

#[cfg(chan_gate_probe = "cell")]
fn cell(state: &crate::state::AppState) {
    let _ = &state.workspace.cell; // gate-probe: cell
}

#[cfg(chan_gate_probe = "pin")]
fn pin(view: &crate::path_gate::read::WorkspaceReadView) {
    let _ = &view.pinned; // gate-probe: pin
}

#[cfg(chan_gate_probe = "capability")]
fn capability(ticket: &crate::path_gate::GateTicket) {
    let _ = &ticket.binding; // gate-probe: capability
}

#[cfg(chan_gate_probe = "scope")]
fn scope(state: &crate::state::AppState) {
    let _ = &state.workspace.scope; // gate-probe: scope
}
