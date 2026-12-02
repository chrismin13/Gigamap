//! Gigamap core: disk usage analysis for atomic Linux systems.
//!
//! This crate has no GUI dependencies and avoids C libraries so the CLI can be
//! built as a static binary. Rule of thumb: *read* system state directly
//! (sysfs, procfs, on-disk formats), *change* it through each system's own tool.

pub mod alerts;
pub mod appcaches;
pub mod balance;
pub mod btrfs;
pub mod btrfs_ioctl;
pub mod categories;
pub mod cleanup;
pub mod containers;
pub mod coredumps;
pub mod devcaches;
pub mod docker;
pub mod du;
pub mod duplicates;
pub mod exact;
pub mod extents;
pub mod files;
pub mod flatpak;
pub mod gvariant;
pub mod health;
pub mod history;
pub mod host;
pub mod keyfile;
pub mod mounts;
pub mod ostree;
pub mod ostree_repo;
pub mod problem;
pub mod remove;
pub mod report;
pub mod sample;
pub mod sandbox;
pub mod scan;
pub mod snapshots;
pub mod steam;
pub mod suggest;
pub mod trash;
pub mod users;
pub mod vdf;
pub mod vms;
pub mod volumes;
pub mod worker;
