//! The swaps of a tenant's workspace: the storage reset (`storage`) and the
//! metadata import (`metadata`). Each takes the workspace out of its cell,
//! closes its editors and installs the workspace that follows; `metadata`
//! also holds the steps both take, from the wait for the old workspace's
//! release to the reopen and the fill of the cell.

pub(crate) mod metadata;
pub(crate) mod storage;
