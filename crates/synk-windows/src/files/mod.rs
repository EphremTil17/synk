//! Files on this PC: receiving into the save root, recognising what was received, and walking
//! what is sent.

pub(crate) mod identity;
pub(crate) mod receiver;
pub(crate) mod scan;

pub(crate) use receiver::{
    current_root, image_extension, save_whole, sweep_partials, volume_of, DiskSink, FreeSpace,
    SaveRoot, PARTIAL_MAX_AGE,
};
