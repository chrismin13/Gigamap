//! Drives the real `gigamap worker` binary through the client API (without
//! elevation), so the CLI and the protocol can't drift apart.

use std::path::Path;

use gigamap_core::worker::{Launcher, Worker};

#[test]
fn worker_serves_reports_over_the_protocol() {
    let exe = Path::new(env!("CARGO_BIN_EXE_gigamap"));
    let mut w = Worker::spawn(exe, Launcher::Direct).expect("worker starts");
    // No scan keeps this fast; it still exercises the full round trip.
    let r = w.report(false, None, |_| {}).expect("report");
    assert_eq!(r.privileged, w.root);
    // A second request on the same worker works too (one auth per session).
    let r2 = w.report(false, None, |_| {}).expect("second report");
    assert_eq!(r.filesystems.len(), r2.filesystems.len());
}
