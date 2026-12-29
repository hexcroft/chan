//! A tenant's live editor sessions on the wire: the document socket and its
//! HTTP twin (`doc`) and the drawing socket (`scene`), with the frame enums
//! each session registry fans out to its attachments.

pub(crate) mod doc;
pub(crate) mod scene;
