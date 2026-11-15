//! Gigamap core: disk usage analysis for atomic Linux systems.
//!
//! This crate has no GUI dependencies and avoids C libraries so the CLI can be
//! built as a static binary. Rule of thumb: *read* system state directly
//! (sysfs, procfs, on-disk formats), *change* it through each system's own tool.

pub mod btrfs;
pub mod categories;
pub mod host;
pub mod mounts;
pub mod ostree;
pub mod report;
pub mod scan;
pub mod volumes;
