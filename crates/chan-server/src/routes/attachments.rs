//! POST /api/attachments: multipart upload from the editor.
//!
//! The handler lives in [`crate::path_gate::attachments`], which describes the upload; this module re-exports it under the name the routes use.

pub use crate::path_gate::attachments::api_post_attachment;
