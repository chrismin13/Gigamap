//! Balance: hand back space btrfs set aside for file contents but no longer
//! fills, so the records that track files (metadata) have room to grow.
//!
//! Btrfs reserves disk space in large pieces (chunks, usually 1 GiB), each
//! for one kind of data. Once every byte is reserved, a metadata chunk that
//! fills up can't get a new one, and saving fails with "No space left on
//! device" while plenty looks free. A filtered balance moves what's left in
//! mostly-empty data chunks into others and releases the emptied chunks.
//! It goes in steps (chunks that are empty, then under 5%, 10%, 20% full):
//! the cheap steps need no free space and make room for the later ones.
//! Files themselves don't change. Runs through `btrfs balance start`;
//! progress is read from the kernel, and `btrfs balance cancel` stops it
//! after the chunk being moved (everything moved so far stays moved).

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::btrfs::{self, BtrfsFs};
use crate::btrfs_ioctl;
use crate::cleanup::{self, Action, Outcome, PlanItem, Step, StepResult};
use crate::host::Host;
use crate::mounts;
use crate::report::human;

/// Each step moves data chunks less than this percent full.
pub const STEPS: [u8; 4] = [0, 5, 10, 20];

/// Sent while a balance runs (about four times a second, and as each step starts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Progress {
    /// Which step is running (from 0) out of `steps`.
    pub step: usize,
    pub steps: usize,
    /// This step moves data chunks less than this percent full.
    pub dusage: u8,
    /// Chunks this step will move, as far as btrfs knows yet.
    pub expected: u64,
    /// Chunks it has looked at so far.
    pub considered: u64,
    /// Chunks it has moved so far.
    pub completed: u64,
    /// Raw bytes not reserved for anything: what the balance makes grow.
    pub unallocated: u64,
}

/// The filesystem and a writable mount of it to run the balance through.
struct Target {
    fs: BtrfsFs,
    mount: PathBuf,
}

fn target(fs_uuid: &str) -> Result<Target> {
    let all = mounts::read_mounts()?;
    let fs = btrfs::discover(&all)
        .into_iter()
        .find(|f| f.uuid == fs_uuid)
        .with_context(|| format!("no mounted btrfs filesystem {fs_uuid}"))?;
    // Any mount of the filesystem works; prefer a plain subvolume mount
    // (shortest path inside the filesystem), e.g. /var over a bind mount.
    let mount = fs
        .mounts
        .iter()
        .filter(|m| m.options.split(',').any(|o| o == "rw"))
        .min_by_key(|m| (m.root.as_os_str().len(), m.mount_point.as_os_str().len()))
        .map(|m| m.mount_point.clone())
        .context("the filesystem isn't mounted writable anywhere")?;
    Ok(Target { fs, mount })
}

/// Whether a chunk this full is moved by a `-dusage=<dusage>` balance
/// (the kernel's `chunk_usage_filter`).
fn moved_by(length: u64, used: u64, dusage: u8) -> bool {
    let threshold = if dusage == 0 {
        1
    } else {
        (u128::from(length) * u128::from(dusage) / 100) as u64
    };
    used < threshold
}

/// (length, used) of each data chunk. Needs root.
fn data_chunks(host: &Host, t: &Target) -> std::io::Result<Vec<(u64, u64)>> {
    let dir = File::open(host.path(&t.mount))?;
    let tree = if btrfs::has_block_group_tree(&t.fs.uuid) {
        btrfs_ioctl::BLOCK_GROUP_TREE
    } else {
        btrfs_ioctl::EXTENT_TREE
    };
    let mut out = Vec::new();
    for c in btrfs_ioctl::chunks(dir.as_fd())? {
        if c.flags & btrfs_ioctl::BLOCK_GROUP_DATA == 0 {
            continue;
        }
        if let Some(used) = btrfs_ioctl::block_group_used(dir.as_fd(), tree, c.logical, c.length)? {
            out.push((c.length, used));
        }
    }
    Ok(out)
}

/// Plan a balance of filesystem `fs_uuid`: one `btrfs balance start` per
/// step. With root, items say how many chunks each step moves and about how
/// much space comes back; otherwise only how much is reserved but empty.
pub(crate) fn plan(
    host: &Host,
    fs_uuid: &str,
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<String> {
    let t = target(fs_uuid)?;
    if let Some(op) = btrfs::exclusive_operation(&t.fs.uuid) {
        bail!("btrfs is busy with another operation ({op}); try again once it's done");
    }
    let ratio = t.fs.data.ratio();
    let raw = |logical: u64| (logical as f64 * ratio) as u64;
    match data_chunks(host, &t) {
        Ok(chunks) => {
            let mut done = vec![false; chunks.len()];
            for d in STEPS {
                let (mut n, mut size, mut used) = (0, 0, 0);
                for (i, &(len, u)) in chunks.iter().enumerate() {
                    if !done[i] && moved_by(len, u, d) {
                        done[i] = true;
                        n += 1;
                        size += len;
                        used += u;
                    }
                }
                let label = match d {
                    0 => format!("{n} empty data chunks"),
                    _ => format!(
                        "{n} data chunks under {d}% full ({} in use, moved to other chunks)",
                        human(raw(used))
                    ),
                };
                items.push(PlanItem {
                    label,
                    bytes: raw(size),
                });
            }
            // What's in the moved chunks has to fit into the rest's free
            // room; whatever doesn't needs new chunks.
            let (mut moved_len, mut moved_used, mut room) = (0, 0, 0);
            for (i, &(len, u)) in chunks.iter().enumerate() {
                if done[i] {
                    moved_len += len;
                    moved_used += u;
                } else {
                    room += len - u.min(len);
                }
            }
            let back = moved_len.saturating_sub(moved_used.saturating_sub(room));
            if back == 0 {
                return Ok("Nothing to hand back: no data chunk is under 20% full".into());
            }
            items.push(PlanItem {
                label: "about this much becomes free for any use (estimate)".into(),
                bytes: raw(back),
            });
        }
        Err(_) => items.push(PlanItem {
            label: format!(
                "reserved for file contents but empty (add --root to see how much each step \
                 hands back); {} not reserved yet",
                human(t.fs.unallocated())
            ),
            bytes: raw(t.fs.data.total.saturating_sub(t.fs.data.used)),
        }),
    }
    let mount = t.mount.display().to_string();
    for d in STEPS {
        steps.push(Step::Run(vec![
            "btrfs".into(),
            "balance".into(),
            "start".into(),
            format!("-dusage={d}"),
            mount.clone(),
        ]));
    }
    Ok(format!(
        "Hand back empty reserved space on {} (balance)",
        t.fs.label.as_deref().unwrap_or(&mount)
    ))
}

/// Re-plan and run a balance, calling `on_progress` as it goes. Setting
/// `cancel` stops it after the chunk being moved; the steps left are
/// reported as not run.
pub fn apply(
    host: &Host,
    action: &Action,
    mut on_progress: impl FnMut(&Progress),
    cancel: &AtomicBool,
) -> Result<Outcome> {
    let Action::Balance { fs } = action else {
        bail!("not a balance");
    };
    let plan = cleanup::plan(host, action)?;
    cleanup::check_runner(host, &plan.runner)?;
    let t = target(fs)?;
    let dir = File::open(host.path(&t.mount))
        .with_context(|| format!("opening {}", t.mount.display()))?;
    let unallocated = || btrfs::reread(&t.fs).map_or(0, |f| f.unallocated());
    let n = plan.steps.len();
    let mut results = Vec::new();
    // Why the remaining steps don't run.
    let mut stopped: Option<&str> = None;
    for (i, step) in plan.steps.iter().enumerate() {
        let Step::Run(argv) = step else {
            bail!("unexpected step in a balance plan");
        };
        let dusage = argv
            .iter()
            .find_map(|a| a.strip_prefix("-dusage=")?.parse().ok())
            .unwrap_or(0);
        if cancel.load(Ordering::Acquire) && stopped.is_none() {
            stopped = Some("cancelled");
        }
        if let Some(why) = stopped {
            results.push(StepResult {
                step: step.clone(),
                ok: false,
                message: Some(format!("step {} of {n} not run: {why}", i + 1)),
            });
            continue;
        }
        let mut progress = Progress {
            step: i,
            steps: n,
            dusage,
            expected: 0,
            considered: 0,
            completed: 0,
            unallocated: unallocated(),
        };
        on_progress(&progress);
        // Its output would mix with the worker's messages on stdout.
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", argv[0]))?;
        let mut cancel_sent = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if cancel.load(Ordering::Acquire) && !cancel_sent {
                // Returns once the chunk being moved is done. Fails if the
                // kernel hasn't started yet: then try again next round.
                cancel_sent = Command::new("btrfs")
                    .args(["balance", "cancel"])
                    .arg(&t.mount)
                    .current_dir("/")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
            }
            std::thread::sleep(Duration::from_millis(250));
            if let Ok(Some(s)) = btrfs_ioctl::balance_progress(dir.as_fd()) {
                (progress.expected, progress.considered, progress.completed) =
                    (s.expected, s.considered, s.completed);
            }
            progress.unallocated = unallocated();
            on_progress(&progress);
        };
        if status.success() && progress.expected > 0 {
            progress.completed = progress.expected;
        }
        progress.unallocated = unallocated();
        on_progress(&progress);
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        let message = if cancel_sent {
            stopped = Some("cancelled");
            Some(format!(
                "step {} of {n} cancelled; chunks moved so far stay moved, nothing is lost",
                i + 1
            ))
        } else if !status.success() {
            // E.g. out of space: later steps would need more room, not less.
            stopped = Some("an earlier step didn't finish");
            let err = err.trim();
            Some(format!(
                "{} exited with {status}{}{err}",
                argv.join(" "),
                if err.is_empty() { "" } else { ": " }
            ))
        } else {
            None
        };
        results.push(StepResult {
            step: step.clone(),
            ok: message.is_none(),
            message,
        });
    }
    Ok(Outcome { plan, results })
}

static SIGINT_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    SIGINT_FLAG.store(true, Ordering::Release);
}

/// Catches Ctrl+C (`SIGINT`) into an [`AtomicBool`] while alive, restoring
/// the previous handler on drop. Uses `SA_RESTART` so blocking reads from
/// the worker keep going until the next progress check cancels cleanly.
pub struct SigintGuard {
    prev: libc::sigaction,
}

impl SigintGuard {
    pub fn install() -> std::io::Result<Self> {
        SIGINT_FLAG.store(false, Ordering::Release);
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = on_sigint as *const () as usize;
        act.sa_flags = libc::SA_RESTART;
        let mut prev: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(libc::SIGINT, &act, &mut prev) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { prev })
    }

    pub fn flag(&self) -> &'static AtomicBool {
        &SIGINT_FLAG
    }
}

impl Drop for SigintGuard {
    fn drop(&mut self) {
        unsafe {
            libc::sigaction(libc::SIGINT, &self.prev, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_by_matches_btrfs_usage_filter() {
        let gib = 1u64 << 30;
        // dusage=0: strictly empty chunks only.
        assert!(moved_by(gib, 0, 0));
        assert!(!moved_by(gib, 1, 0));
        // dusage=5: strictly below 5% of length.
        let five_pct = gib * 5 / 100;
        assert!(moved_by(gib, 0, 5));
        assert!(moved_by(gib, five_pct - 1, 5));
        assert!(!moved_by(gib, five_pct, 5));
        // dusage=20: handles very large lengths without overflow.
        let big = u64::MAX / 10;
        assert!(moved_by(big, big / 10, 20));
        assert!(!moved_by(big, big / 4, 20));
    }
}
