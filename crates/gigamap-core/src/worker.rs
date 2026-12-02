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

use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cleanup::{self, Action, Outcome, Plan, Runner};
use crate::files::{self, FilesOptions, FilesResult};
use crate::host::Host;
use crate::report::{self, Report, ReportOptions};
use crate::sample::SampleOptions;
use crate::sandbox;

/// Bump when requests or responses change incompatibly.
pub const PROTOCOL: u32 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Build a full report. `sample_secs` of `None` skips exact measurement.
    Report {
        scan: bool,
        sample_secs: Option<f64>,
    },
    /// Dry run: what the action would do right now.
    Plan { action: Action },
    /// Re-plan and carry out a system-wide (root) action. Actions on a
    /// user's files are refused here; the app runs those as the user.
    Apply { action: Action },
    /// Biggest and oldest files. Read-only: only names, sizes and dates
    /// come back.
    Files { options: FilesOptions },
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
    Error {
        message: String,
    },
}

/// Run the worker loop until `input` reaches end of file.
pub fn serve(input: impl BufRead, output: impl Write + Send) -> Result<()> {
    let out = Mutex::new(output);
    let send = |r: &Response| -> io::Result<()> {
        let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::to_writer(&mut *o, r)?;
        o.write_all(b"\n")?;
        o.flush()
    };
    send(&Response::Ready {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        root: report::running_as_root(),
    })?;

    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                send(&Response::Error {
                    message: format!("bad request: {e}"),
                })?;
                continue;
            }
        };
        match req {
            Request::Plan { action } => match cleanup::plan(&Host::default(), &action) {
                Ok(plan) => send(&Response::Plan { plan })?,
                Err(e) => send(&Response::Error {
                    message: format!("{e:#}"),
                })?,
            },
            Request::Apply { action } => {
                let result = if action.runner() == Runner::Root {
                    cleanup::apply(&Host::default(), &action)
                } else {
                    Err(anyhow::anyhow!(
                        "the worker only applies system-wide actions; run this one as the user"
                    ))
                };
                match result {
                    Ok(outcome) => send(&Response::Applied { outcome })?,
                    Err(e) => send(&Response::Error {
                        message: format!("{e:#}"),
                    })?,
                }
            }
            Request::Files { options } => {
                let result = with_progress(&send, |progress| {
                    files::find(
                        &Host::default(),
                        &options,
                        &crate::mounts::read_mounts()?,
                        progress,
                    )
                });
                match result {
                    Ok(result) => send(&Response::Files {
                        result: Box::new(result),
                    })?,
                    Err(e) => send(&Response::Error {
                        message: format!("{e:#}"),
                    })?,
                }
            }
            Request::Report { scan, sample_secs } => {
                let opts = ReportOptions {
                    scan,
                    sample: sample_secs.filter(|s| *s > 0.0).map(|s| SampleOptions {
                        duration: Duration::from_secs_f64(s.min(600.0)),
                        ..Default::default()
                    }),
                };
                let progress = AtomicU64::new(0);
                let done = AtomicBool::new(false);
                let result = std::thread::scope(|s| {
                    s.spawn(|| {
                        while !done.load(Relaxed) {
                            std::thread::sleep(Duration::from_millis(200));
                            let _ = send(&Response::Progress {
                                files: progress.load(Relaxed),
                            });
                        }
                    });
                    let r = report::build(&Host::default(), opts, &progress);
                    done.store(true, Relaxed);
                    r
                });
                match result {
                    Ok(report) => send(&Response::Report {
                        report: Box::new(report),
                    })?,
                    Err(e) => send(&Response::Error {
                        message: format!("{e:#}"),
                    })?,
                }
            }
        }
    }
    Ok(())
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
    stdin: Option<ChildStdin>,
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
        let stdin = child.stdin.take();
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
        let stdin = self.stdin.as_mut().context("worker closed")?;
        serde_json::to_writer(&mut *stdin, req)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn recv(&mut self) -> Result<Response> {
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            bail!("worker exited");
        }
        serde_json::from_str(&line).context("malformed message from worker")
    }

    /// Build a report in the worker, calling `on_progress` with the number of
    /// files scanned so far.
    pub fn report(
        &mut self,
        scan: bool,
        sample_secs: Option<f64>,
        mut on_progress: impl FnMut(u64),
    ) -> Result<Report> {
        self.send(&Request::Report { scan, sample_secs })?;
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
        self.send(&Request::Apply {
            action: action.clone(),
        })?;
        match self.recv()? {
            Response::Applied { outcome } => Ok(outcome),
            Response::Error { message } => bail!("worker: {message}"),
            other => bail!("unexpected reply from worker: {other:?}"),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing stdin makes the worker exit.
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_refuses_to_apply_user_actions() {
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
            Response::Error { message } => assert!(message.contains("run this one as the user")),
            other => panic!("expected refusal, got {other:?}"),
        }
    }
}
