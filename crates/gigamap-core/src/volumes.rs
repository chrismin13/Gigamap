//! Plain `df`-style numbers for non-btrfs block-device mounts (e.g. `/boot`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::mounts::Mount;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub mount_point: PathBuf,
    pub source: String,
    pub fs_type: String,
    pub size: u64,
    pub used: u64,
    pub available: u64,
}

pub fn other_volumes(host: &Host, mounts: &[Mount]) -> Vec<Volume> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for m in mounts {
        if !m.source.starts_with("/dev/") || m.fs_type == "btrfs" || seen.contains(&m.source) {
            continue;
        }
        seen.push(m.source.clone());
        let Ok(st) = rustix::fs::statvfs(host.path(&m.mount_point)) else {
            continue;
        };
        let bs = st.f_frsize;
        out.push(Volume {
            mount_point: m.mount_point.clone(),
            source: m.source.clone(),
            fs_type: m.fs_type.clone(),
            size: st.f_blocks * bs,
            used: (st.f_blocks - st.f_bfree) * bs,
            available: st.f_bavail * bs,
        });
    }
    out
}
