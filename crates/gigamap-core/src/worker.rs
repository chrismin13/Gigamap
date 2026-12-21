//! The privileged worker and its client.
//!
//! An unprivileged front end (CLI or GUI) starts `gigamap worker` as root,
//! normally through `pkexec`, and talks to it over stdin/stdout with one JSON
//! message per line. The worker lives until its stdin closes, so one
//! authentication covers a whole session and the worker can't outlive the
//! app that started it.
//!
//! Security: requests are a closed set of typed operations. The worker never
//! runs commands or touches paths chosen by the client; anything that changes
//! the system will be added here as its own request with its own checks.
//!
//! The app also runs an unprivileged worker (as the user, on the host, also
//! from inside a Flatpak) for everything that doesn't need root: the same
//! requests, cleanups of the user's own files, and moving a file the user
//! picked to the trash and back (refused as root).

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::balance;
use crate::cleanup::{self, Action, Outcome, Plan, Runner};
use crate::du::{self, Listing};
use crate::files::{self, FilesOptions, FilesResult};
use crate::host::Host;
use crate::report::{self, Report, ReportOptions};
use crate::sample::SampleOptions;
use crate::sandbox;
use crate::trash::{self, Trashed};
use crate::volumes::{self, ScanTarget};

/// Bump when requests or responses change incompatibly.
pub const PROTOCOL: u32 = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Drives,
    /// Build a full report. `sample_secs` of `None` skips exact measurement.
    Report {
        scan: bool,
        sample_secs: Option<f64>,
        selection: Option<Vec<ScanTarget>>,
    },
    /// Dry run: what the action would do right now.
    Plan {
        action: Action,
    },
    /// Re-plan and carry out a system-wide (root) action. Actions on a
    /// user's files are refused here; the app runs those as the user.
    Apply {
        action: Action,
    },
    /// Biggest and oldest files. Read-only: only names, sizes and dates
    /// come back.
    Files {
        options: FilesOptions,
    },
    /// One folder's contents with sizes (host path). Read-only: only
    /// names, sizes and dates come back.
    ListFolder {
        path: PathBuf,
    },
    /// Move one file or folder the user picked to their trash (see
    /// [`trash::put_item`]). Only as the user: a root worker refuses.
    Trash {
        path: PathBuf,
    },
    /// Put back what `Trash` moved. Only as the user.
    Restore {
        item: Trashed,
    },
    /// Delete one file or folder the user picked for good (see
    /// [`trash::delete_item`]). Only as the user.
    Delete {
        path: PathBuf,
    },
    /// Stop what's running: for a report, file search or folder listing, the
    /// worker exits at once; for a running balance, it cancels safely after
    /// the current chunk and replies with `Applied`. Ignored otherwise.
    Cancel,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// First message after start-up.
    Ready {
        protocol: u32,
        version: String,
        root: bool,
    },
    /// Sent periodically while a request runs.
    Progress {
        files: u64,
    },
    Drives {
        targets: Vec<ScanTarget>,
    },
    Report {
        report: Box<Report>,
    },
    Plan {
        plan: Plan,
    },
    Applied {
        outcome: Outcome,
    },
    Files {
        result: Box<FilesResult>,
    },
    Folder {
        listing: Box<Listing>,
    },
    Trashed {
        item: Trashed,
    },
    Restored,
    Deleted,
    /// Sent while a balance runs, before its `Applied` reply.
    Balance {
        progress: balance::Progress,
    },
    Error {
        message: String,
    },
}

/// What the worker is doing, for deciding whether a cancel applies.
const IDLE: u8 = 0;
const CANCELLABLE: u8 = 1;
const CHANGING: u8 = 2;
const BALANCING: u8 = 3;

/// Whether this worker may apply `action`. A root worker only applies
/// system-wide actions: users' files are changed as that user, never as
/// root. An unprivileged one may try anything; [`cleanup::apply`] then
/// checks it runs as the user who owns the files.
fn may_apply(action: &Action, as_root: bool) -> bool {
    !as_root || action.runner() == Runner::Root
}

/// Run the worker loop until `input` reaches end of file.
pub fn serve(input: impl BufRead + Send, output: impl Write + Send) -> Result<()> {
    let out = Mutex::new(output);
    let send = |r: &Response| -> io::Result<()> {
        let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::to_writer(&mut *o, r)?;
        o.write_all(b"\n")?;
        o.flush()
    };
    let as_root = report::running_as_root();
    send(&Response::Ready {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        root: as_root,
    })?;

    // Requests are read on their own thread so a cancel can arrive while
    // one runs.
    let state = AtomicU8::new(IDLE);
    let balance_cancel = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<Result<Request, String>>();
    std::thread::scope(|s| -> Result<()> {
        let state = &state;
        let balance_cancel = &balance_cancel;
        s.spawn(move || {
            let mut input = input;
            while let Ok(Some(line)) = read_request(&mut input) {
                let req = match line {
                    Ok(l) if l.trim().is_empty() => continue,
                    Ok(l) => serde_json::from_str::<Request>(&l).map_err(|e| e.to_string()),
                    Err(e) => Err(e),
                };
                if let Ok(Request::Cancel) = req {
                    match state.load(Ordering::Acquire) {
                        CANCELLABLE => {
                            // Nothing is changed by these requests, so stopping
                            // mid-way is safe; the client sees the worker exit.
                            std::process::exit(0);
                        }
                        BALANCING => {
                            balance_cancel.store(true, Ordering::Release);
                        }
                        _ => {}
                    }
                    continue;
                }
                if tx.send(req).is_err() {
                    break;
                }
            }
            // Input closed (the app went away): stop a running balance cleanly.
            if state.load(Ordering::Acquire) == BALANCING {
                balance_cancel.store(true, Ordering::Release);
            }
        });
        for req in rx {
            let req = match req {
                Ok(r) => r,
                Err(e) => {
                    send(&Response::Error {
                        message: format!("bad request: {e}"),
                    })?;
                    continue;
                }
            };
            let next_state = match &req {
                Request::Apply {
                    action: Action::Balance { .. },
                } => {
                    balance_cancel.store(false, Ordering::Release);
                    BALANCING
                }
                Request::Apply { .. }
                | Request::Trash { .. }
                | Request::Restore { .. }
                | Request::Delete { .. } => CHANGING,
                _ => CANCELLABLE,
            };
            state.store(next_state, Ordering::Release);
            let r = handle(req, as_root, balance_cancel, &send);
            state.store(IDLE, Ordering::Release);
            r?;
        }
        Ok(())
    })
}

/// Longest request accepted. Requests are small (a few names, ids or
/// paths); a longer line is skipped without being kept in memory, so a
/// misbehaving client can't make the root worker fill it.
const MAX_REQUEST: u64 = 16 << 20;

/// Read one request line: `None` at end of input, an error message for a
/// line that is too long or not text.
fn read_request(input: &mut impl BufRead) -> io::Result<Option<Result<String, String>>> {
    let mut buf = Vec::new();
    if io::Read::take(&mut *input, MAX_REQUEST + 1).read_until(b'\n', &mut buf)? == 0 {
        return Ok(None);
    }
    if buf.len() as u64 > MAX_REQUEST && buf.last() != Some(&b'\n') {
        // Skip the rest of the line.
        loop {
            let chunk = input.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            match chunk.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    input.consume(i + 1);
                    break;
                }
                None => {
                    let n = chunk.len();
                    input.consume(n);
                }
            }
        }
        return Ok(Some(Err(format!(
            "request longer than {} MiB",
            MAX_REQUEST >> 20
        ))));
    }
    Ok(Some(
        String::from_utf8(buf).map_err(|_| "request isn't text (UTF-8)".to_string()),
    ))
}

fn handle(
    req: Request,
    as_root: bool,
    balance_cancel: &AtomicBool,
    send: &(impl Fn(&Response) -> io::Result<()> + Sync),
) -> io::Result<()> {
    let error = |e: anyhow::Error| Response::Error {
        message: format!("{e:#}"),
    };
    let response = match req {
        Request::Cancel => return Ok(()),
        Request::Plan { action } => match cleanup::plan(&Host::default(), &action) {
            Ok(plan) => Response::Plan { plan },
            Err(e) => error(e),
        },
        Request::Apply {
            action: action @ Action::Balance { .. },
        } => {
            let result = if may_apply(&action, as_root) {
                balance::apply(
                    &Host::default(),
                    &action,
                    |p| {
                        let _ = send(&Response::Balance {
                            progress: p.clone(),
                        });
                    },
                    balance_cancel,
                )
            } else {
                Err(anyhow::anyhow!(
                    "the worker only applies system-wide actions; run this one as the user"
                ))
            };
            match result {
                Ok(outcome) => Response::Applied { outcome },
                Err(e) => error(e),
            }
        }
        Request::Apply { action } => {
            let result = if may_apply(&action, as_root) {
                cleanup::apply(&Host::default(), &action)
            } else {
                Err(anyhow::anyhow!(
                    "the worker only applies system-wide actions; run this one as the user"
                ))
            };
            match result {
                Ok(outcome) => Response::Applied { outcome },
                Err(e) => error(e),
            }
        }
        Request::Files { options } => {
            let result = with_progress(send, |progress| {
                files::find(
                    &Host::default(),
                    &options,
                    &crate::mounts::read_mounts()?,
                    progress,
                )
            });
            match result {
                Ok(result) => Response::Files {
                    result: Box::new(result),
                },
                Err(e) => error(e),
            }
        }
        Request::ListFolder { path } => {
            if !path.is_absolute() {
                error(anyhow::anyhow!("not an absolute path: {}", path.display()))
            } else {
                let listing =
                    with_progress(send, |progress| du::list(&Host::default(), &path, progress));
                Response::Folder {
                    listing: Box::new(listing),
                }
            }
        }
        Request::Trash { .. } | Request::Restore { .. } | Request::Delete { .. } if as_root => {
            error(anyhow::anyhow!(
                "the worker only applies system-wide actions; run this one as the user"
            ))
        }
        Request::Trash { path } => match trash::put_item(&Host::default(), &path) {
            Ok(item) => Response::Trashed { item },
            Err(e) => error(e),
        },
        Request::Restore { item } => match trash::restore(&Host::default(), &item) {
            Ok(()) => Response::Restored,
            Err(e) => error(e),
        },
        Request::Delete { path } => match trash::delete_item(&Host::default(), &path) {
            Ok(()) => Response::Deleted,
            Err(e) => error(e),
        },
        Request::Drives => match crate::mounts::read_mounts() {
            Ok(mounts) => Response::Drives {
                targets: volumes::scan_targets(&mounts),
            },
            Err(e) => error(e),
        },
        Request::Report {
            scan,
            sample_secs,
            selection,
        } => {
            let opts = ReportOptions {
                scan,
                sample: sample_secs.filter(|s| *s > 0.0).map(|s| SampleOptions {
                    duration: Duration::from_secs_f64(s.min(600.0)),
                    ..Default::default()
                }),
            };
            match with_progress(send, |p| {
                report::build_selected(
                    &Host::default(),
                    opts,
                    p,
                    crate::mounts::read_mounts()?,
                    selection.as_deref(),
                )
            }) {
                Ok(report) => {
                    // The app's own reports, as the user, go into their
                    // history too (the CLI records the ones it gets).
                    if scan && !report.privileged && !report::running_as_root() {
                        record_history(&report);
                    }
                    Response::Report {
                        report: Box::new(report),
                    }
                }
                Err(e) => error(e),
            }
        }
    };
    send(&response)
}

/// Add a report's summary to the user's history; a failure only loses it.
fn record_history(report: &Report) {
    let Ok(now) = crate::alerts::now_secs() else {
        return;
    };
    let all_mounts = crate::mounts::read_mounts().unwrap_or_default();
    let snapshot =
        crate::history::Snapshot::from_report(report, &Host::default(), &all_mounts, now);
    let _ = crate::history::History::record(snapshot);
}

/// Run `work`, sending its progress every 200 ms meanwhile.
fn with_progress<T>(
    send: &(impl Fn(&Response) -> io::Result<()> + Sync),
    work: impl FnOnce(&AtomicU64) -> T,
) -> T {
    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                let _ = send(&Response::Progress {
                    files: progress.load(Relaxed),
                });
            }
        });
        let r = work(&progress);
        done.store(true, Relaxed);
        r
    })
}

/// How to start the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launcher {
    /// As root via `pkexec`; the desktop's polkit agent (or a terminal
    /// prompt) asks for an admin password.
    Pkexec,
    /// As the current user, no elevation. Used when already root and in tests.
    Direct,
}

/// A running worker.
pub struct Worker {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    stdout: BufReader<ChildStdout>,
    pub root: bool,
}

impl Worker {
    /// Start `program worker` and wait for it to be ready. `program` is the
    /// `gigamap` binary as an absolute path. It runs on the host, also when
    /// the app is in a Flatpak sandbox.
    ///
    /// With [`Launcher::Pkexec`] this refuses (with
    /// [`sandbox::UnsafeToElevate`]) if a normal user could change the binary.
    pub fn spawn(program: &Path, launcher: Launcher) -> Result<Self> {
        let program = sandbox::host_path(program)?;
        let mut cmd = match launcher {
            Launcher::Pkexec => {
                let program = sandbox::check_safe_to_elevate(&program)?;
                let mut c = sandbox::host_command("pkexec");
                c.arg(program);
                c
            }
            Launcher::Direct => sandbox::host_command(&program),
        };
        let mut child = cmd
            .arg("worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting {}", program.display()))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let stdout = BufReader::new(child.stdout.take().context("no worker stdout")?);
        let mut w = Self {
            child,
            stdin,
            stdout,
            root: false,
        };
        match w.recv() {
            Ok(Response::Ready { protocol, root, .. }) if protocol == PROTOCOL => {
                w.root = root;
                Ok(w)
            }
            Ok(Response::Ready { protocol, .. }) => {
                bail!("worker speaks protocol {protocol}, expected {PROTOCOL}")
            }
            Ok(other) => bail!("unexpected first message from worker: {other:?}"),
            Err(_) if launcher == Launcher::Pkexec => {
                bail!("authentication was cancelled or failed")
            }
            Err(e) => Err(e),
        }
    }

    fn send(&mut self, req: &Request) -> Result<()> {
        send_to(&self.stdin, req)
    }

    /// Whether the worker process is still running (it exits when
    /// cancelled, or if it crashed).
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// A handle that stops this worker's current report, file search or
    /// folder listing from another thread. The worker then exits, and the
    /// call waiting for the answer fails.
    pub fn canceller(&self) -> Canceller {
        Canceller(self.stdin.clone())
    }

    fn recv(&mut self) -> Result<Response> {
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            bail!("worker exited");
        }
        serde_json::from_str(&line).context("malformed message from worker")
    }

    pub fn drives(&mut self) -> Result<Vec<ScanTarget>> {
        self.send(&Request::Drives)?;
        match self.recv()? {
            Response::Drives { targets } => Ok(targets),
            Response::Error { message } => bail!("worker: {message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }

    /// Build a report in the worker, calling `on_progress` with the number of
    /// files scanned so far.
    pub fn report(
        &mut self,
        scan: bool,
        sample_secs: Option<f64>,
        on_progress: impl FnMut(u64),
    ) -> Result<Report> {
        self.report_selected(scan, sample_secs, None, on_progress)
    }

    pub fn report_selected(
        &mut self,
        scan: bool,
        sample_secs: Option<f64>,
        selection: Option<Vec<ScanTarget>>,
        mut on_progress: impl FnMut(u64),
    ) -> Result<Report> {
        self.send(&Request::Report {
            scan,
            sample_secs,
            selection,
        })?;
        loop {
            match self.recv()? {
                Response::Progress { files } => on_progress(files),
                Response::Report { report } => return Ok(*report),
                Response::Error { message } => bail!("worker: {message}"),
                other => bail!("unexpected reply from worker: {other:?}"),
            }
        }
    }

    /// Find the biggest and oldest files as root (see [`files::find`]).
    pub fn files(
        &mut self,
        options: &FilesOptions,
        mut on_progress: impl FnMut(u64),
    ) -> Result<FilesResult> {
        self.send(&Request::Files {
            options: options.clone(),
        })?;
        loop {
            match self.recv()? {
                Response::Progress { files } => on_progress(files),
                Response::Files { result } => return Ok(*result),
                Response::Error { message } => bail!("worker: {message}"),
                other => bail!("unexpected reply from worker: {other:?}"),
            }
        }
    }

    /// List one folder with sizes (see [`du::list`]).
    pub fn list_folder(
        &mut self,
        path: &Path,
        mut on_progress: impl FnMut(u64),
    ) -> Result<Listing> {
        self.send(&Request::ListFolder {
            path: path.to_path_buf(),
        })?;
        loop {
            match self.recv()? {
                Response::Progress { files } => on_progress(files),
                Response::Folder { listing } => return Ok(*listing),
                Response::Error { message } => bail!("worker: {message}"),
                other => bail!("unexpected reply from worker: {other:?}"),
            }
        }
    }

    /// Move one file or folder to the trash, as the user (see
    /// [`trash::put_item`]).
    pub fn trash(&mut self, path: &Path) -> Result<Trashed> {
        self.send(&Request::Trash {
            path: path.to_path_buf(),
        })?;
        match self.recv()? {
            Response::Trashed { item } => Ok(item),
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }

    /// Put back what [`Worker::trash`] moved.
    pub fn restore(&mut self, item: &Trashed) -> Result<()> {
        self.send(&Request::Restore { item: item.clone() })?;
        match self.recv()? {
            Response::Restored => Ok(()),
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }

    /// Delete one file or folder for good, as the user (see
    /// [`trash::delete_item`]).
    pub fn delete(&mut self, path: &Path) -> Result<()> {
        self.send(&Request::Delete {
            path: path.to_path_buf(),
        })?;
        match self.recv()? {
            Response::Deleted => Ok(()),
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }

    pub fn plan(&mut self, action: &Action) -> Result<Plan> {
        self.send(&Request::Plan {
            action: action.clone(),
        })?;
        match self.recv()? {
            Response::Plan { plan } => Ok(plan),
            Response::Error { message } => bail!("worker: {message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }

    pub fn apply(&mut self, action: &Action) -> Result<Outcome> {
        self.apply_with_progress(action, |_| true)
    }

    /// Apply an action, calling `on_progress` while a balance runs. When it
    /// returns `false` the balance is cancelled (after the chunk being
    /// moved); the outcome says which steps didn't run.
    pub fn apply_with_progress(
        &mut self,
        action: &Action,
        mut on_progress: impl FnMut(&balance::Progress) -> bool,
    ) -> Result<Outcome> {
        self.send(&Request::Apply {
            action: action.clone(),
        })?;
        let mut cancelled = false;
        loop {
            match self.recv()? {
                Response::Balance { progress } => {
                    if !on_progress(&progress) && !cancelled {
                        cancelled = true;
                        self.send(&Request::Cancel)?;
                    }
                }
                Response::Applied { outcome } => return Ok(outcome),
                Response::Error { message } => bail!("worker: {message}"),
                other => bail!("unexpected reply from worker: {other:?}"),
            }
        }
    }
}

fn send_to(stdin: &Mutex<Option<ChildStdin>>, req: &Request) -> Result<()> {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    let stdin = guard.as_mut().context("worker closed")?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stdin.write_all(&line)?;
    stdin.flush()?;
    Ok(())
}

/// Stops a worker's current read-only request (see [`Worker::canceller`]).
#[derive(Clone)]
pub struct Canceller(Arc<Mutex<Option<ChildStdin>>>);

impl Canceller {
    pub fn cancel(&self) {
        let _ = send_to(&self.0, &Request::Cancel);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Stop whatever is still running, then close stdin, which makes the
        // worker exit.
        let _ = send_to(&self.stdin, &Request::Cancel);
        drop(self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unprivileged_worker_changes_users_files() {
        let user = Action::EmptyTrash {
            user: "someone".into(),
        };
        assert!(!may_apply(&user, true));
        assert!(may_apply(&user, false));
        assert!(may_apply(&Action::ClearUpdateCache, true));
    }

    #[test]
    fn worker_refuses_to_apply_other_users_actions() {
        let req = serde_json::to_string(&Request::Apply {
            action: Action::EmptyTrash {
                user: "someone".into(),
            },
        })
        .unwrap();
        let mut out = Vec::new();
        serve(format!("{req}\n").as_bytes(), &mut out).unwrap();
        let last: Response =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        match last {
            // As root: never a user's files. As a user: not someone else's.
            Response::Error { message } => assert!(
                !report::running_as_root() || message.contains("run this one as the user"),
                "{message}"
            ),
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn idle_cancel_is_ignored_and_balance_errors_cleanly() {
        let input = [
            serde_json::to_string(&Request::Cancel).unwrap(),
            serde_json::to_string(&Request::Apply {
                action: Action::Balance {
                    fs: "00000000-0000-0000-0000-000000000000".into(),
                },
            })
            .unwrap(),
        ]
        .join("\n")
            + "\n";
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out).unwrap();
        let responses: Vec<Response> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Ready + Error for the unknown filesystem; Cancel produces no reply.
        assert_eq!(responses.len(), 2);
        assert!(matches!(responses[0], Response::Ready { .. }));
        match &responses[1] {
            Response::Error { message } => assert!(message.contains("no mounted btrfs")),
            other => panic!("expected error, got {other:?}"),
        }
    }
}
