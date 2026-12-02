//! Running requests in the `gigamap` worker without freezing the window.
//!
//! Work that doesn't need root runs in a fresh unprivileged worker per job
//! (cheap, no password). Root work shares one worker started through pkexec,
//! so one password covers the whole session.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gigamap_core::worker::{Canceller, Launcher, Worker};
use gtk::gio;

/// Who runs a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// The user, without elevation.
    User,
    /// Administrator, through the shared pkexec worker.
    Root,
}

/// The job was stopped by the user.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Cancelled {}

/// A running job: its progress, and a way to stop it.
#[derive(Default)]
pub struct Job {
    cancelled: AtomicBool,
    canceller: Mutex<Option<Canceller>>,
    /// Files (or entries) looked at so far.
    pub progress: AtomicU64,
}

impl Job {
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        if let Some(c) = self
            .canceller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            c.cancel();
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
}

pub type RootSlot = Arc<Mutex<Option<Worker>>>;

/// The `gigamap` command: `GIGAMAP_CLI` if set (for development), otherwise
/// the one installed next to this app.
pub fn cli_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("GIGAMAP_CLI") {
        return Ok(p.into());
    }
    let exe = std::env::current_exe().context("finding the app's own location")?;
    Ok(exe.with_file_name("gigamap"))
}

/// Run `work` in a worker on a background thread. A cancelled job fails
/// with [`Cancelled`].
pub fn start<T: Send + 'static>(
    root: &RootSlot,
    who: Who,
    work: impl FnOnce(&mut Worker, &AtomicU64) -> Result<T> + Send + 'static,
) -> (Arc<Job>, impl Future<Output = Result<T>> + 'static) {
    let job = Arc::new(Job::default());
    let j = job.clone();
    let root = root.clone();
    let handle = gio::spawn_blocking(move || -> Result<T> {
        let ready = |w: &Worker| -> Result<()> {
            *j.canceller.lock().unwrap_or_else(|e| e.into_inner()) = Some(w.canceller());
            if j.cancelled() {
                return Err(Cancelled.into());
            }
            Ok(())
        };
        let result = match who {
            Who::User => {
                let mut w = Worker::spawn(&cli_path()?, Launcher::Direct)?;
                ready(&w)?;
                work(&mut w, &j.progress)
            }
            Who::Root => {
                let mut slot = root.lock().unwrap_or_else(|e| e.into_inner());
                if !slot.as_mut().is_some_and(Worker::is_alive) {
                    *slot = None;
                    if j.cancelled() {
                        return Err(Cancelled.into());
                    }
                    *slot = Some(Worker::spawn(&cli_path()?, Launcher::Pkexec)?);
                }
                let w = slot.as_mut().expect("just set");
                ready(w)?;
                let r = work(w, &j.progress);
                if r.is_err() && !w.is_alive() {
                    *slot = None;
                }
                r
            }
        };
        if j.cancelled() && result.is_err() {
            return Err(Cancelled.into());
        }
        result
    });
    let fut = async move {
        handle
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the work stopped unexpectedly")))
    };
    (job, fut)
}

pub fn is_cancelled(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Cancelled>().is_some()
}
