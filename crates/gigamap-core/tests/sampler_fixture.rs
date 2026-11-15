//! Checks the btrfs sampler against a filesystem with known contents.
//! Needs root and the fixture from `tests/btrfs-fixture.sh`:
//!
//!   sudo tests/btrfs-fixture.sh up /tmp/gm-fixture
//!   cargo test -p gigamap-core --test sampler_fixture --no-run   # as your user
//!   sudo target/debug/deps/sampler_fixture-<hash> --ignored
//!   sudo tests/btrfs-fixture.sh down /tmp/gm-fixture

use std::path::Path;
use std::time::Duration;

use gigamap_core::btrfs;
use gigamap_core::categories::Rules;
use gigamap_core::host::Host;
use gigamap_core::mounts::read_mounts;
use gigamap_core::sample::{SampleOptions, sample};

const MIB: f64 = (1 << 20) as f64;

fn near(actual: u64, expected_mib: f64, tolerance: f64) -> bool {
    let a = actual as f64 / MIB;
    (a - expected_mib).abs() <= expected_mib * tolerance
}

#[test]
#[ignore = "needs root and tests/btrfs-fixture.sh"]
fn sampler_matches_fixture() {
    let mounts = read_mounts().unwrap();
    let fs = btrfs::discover(&mounts)
        .into_iter()
        .find(|f| f.label.as_deref() == Some("gigamap-fixture"))
        .expect("fixture not mounted; see tests/btrfs-fixture.sh");
    let r = sample(
        &Host::default(),
        &Rules::builtin(),
        &fs,
        &mounts,
        SampleOptions {
            duration: Duration::from_secs(3),
            max_samples: 500_000,
        },
    )
    .unwrap();

    let sub = |p: &str| {
        r.subvolumes
            .iter()
            .find(|s| s.path == Path::new(p))
            .unwrap_or_else(|| panic!("subvolume {p} missing"))
    };
    let snap = sub("/snapshots/home-1");
    assert!(snap.mounted_at.is_none());
    assert!(
        near(snap.exclusive_bytes, 300.0, 0.05),
        "snapshot frees {}",
        snap.exclusive_bytes
    );
    let home = sub("/home");
    assert!(home.mounted_at.is_some());
    assert!(
        near(home.exclusive_bytes, 100.0, 0.05),
        "home frees {}",
        home.exclusive_bytes
    );
    let logs = sub("/logs");
    assert!(logs.bytes < 30 << 20, "compressed logs take {}", logs.bytes);

    let snapshots = r.categories.iter().find(|c| c.id == "snapshots").unwrap();
    assert!(
        near(snapshots.bytes, 300.0, 0.05),
        "snapshot-only data {}",
        snapshots.bytes
    );
}
