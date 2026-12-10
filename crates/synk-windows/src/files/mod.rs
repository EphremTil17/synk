//! Incoming file storage.

pub(crate) mod receiver;

pub(crate) use receiver::{image_extension, remove_stale_partials, FileSink};
