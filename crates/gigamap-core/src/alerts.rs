//! Background alerts (`gigamap check`): quick checks, no folder walk, meant
//! to run every 30 minutes.
//!
//! - Low space: free space (what normal users can write) below
//!   clamp(10% of the disk, 10 GiB, 50 GiB); again when free space halves.
//!   Watches the filesystems behind /var and /home. Quiet below 1 GiB free,
//!   where GNOME and KDE show their own warning.
//! - Things the desktops don't warn about: btrfs could report "full" with
//!   space left, /boot nearly full (updates fail), sudden growth.
//! - Each alert is shown at most once a day.
//!
//! Settings live in `~/.config/gigamap/alerts.json`, what was shown (and the
//! last day's disk usage) in `~/.local/state/gigamap/alerts.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::mounts::{self, Mount};
use crate::report::{Finding, Severity, human};
use crate::{btrfs, ostree, report, trash, users, volumes};

const GIB: u64 = 1 << 30;
const DAY: u64 = 24 * 3600;
/// "Once a day" with room for the timer's own jitter, so an alert shown at
/// 10:00 can show again at 10:00 the next day rather than 10:30.
const ALMOST_A_DAY: u64 = DAY - 10 * 60;
/// Below this GNOME and KDE warn by themselves.
pub const DESKTOP_WARNS_BELOW: u64 = GIB;
/// Paths whose filesystems are watched for low space and growth by default.
pub const DEFAULT_PATHS: [&str; 2] = ["/var", "/home"];

/// What can be turned on and off, with thresholds. Missing fields take the
/// defaults, so older files keep working.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Settings {
    pub low_space: bool,
    /// Warn when free space drops below this share of the disk…
    pub low_space_percent: f64,
    /// …but at least this many GiB…
    pub low_space_min_gib: f64,
    /// …and at most this many.
    pub low_space_max_gib: f64,
    /// The disk could report "full" while it still has free space (btrfs).
    pub full_risk: bool,
    /// /boot nearly full, so updates can't be installed.
    pub boot: bool,
    /// Warn when /boot is more than this percent full.
    pub boot_percent: f64,
    pub growth: bool,
    /// Warn when a disk fills up by this many GiB within a day.
    pub growth_gib_per_day: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            low_space: true,
            low_space_percent: 10.0,
            low_space_min_gib: 10.0,
            low_space_max_gib: 50.0,
            full_risk: true,
            boot: true,
            boot_percent: 80.0,
            growth: true,
            growth_gib_per_day: 10.0,
        }
    }
}

impl Settings {
    /// Free space below which the low-space alert shows, for a disk of `size`.
    pub fn low_space_threshold(&self, size: u64) -> u64 {
        let gib = |g: f64| (g.max(0.0) * GIB as f64) as u64;
        let t = (size as f64 * self.low_space_percent.max(0.0) / 100.0) as u64;
        let t = t
            .max(gib(self.low_space_min_gib))
            .min(gib(self.low_space_max_gib));
        // A small disk would otherwise always be "low" (10 GiB of 16).
        t.min(size / 2)
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_default())
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }
}

/// What was shown, and recent disk usage (for growth).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Last time each alert was shown, by [`Alert::key`].
    pub shown: BTreeMap<String, Shown>,
    /// Used bytes per filesystem over about the last day: (unix time, bytes).
    pub used: BTreeMap<String, Vec<(u64, u64)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Shown {
    /// Unix time.
    pub at: u64,
    /// Free bytes at the time (low space: show again once this halves).
    #[serde(default)]
    pub free: Option<u64>,
}

impl State {
    pub fn load() -> Result<Self> {
        Self::load_from(&state_path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        Ok(read_json(path)?.unwrap_or_default())
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&state_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    /// Remember that all due alerts were shown.
    pub fn mark_shown(&mut self, alerts: &[Alert], now: u64) {
        for a in alerts.iter().filter(|a| a.due) {
            self.shown.insert(
                a.key.clone(),
                Shown {
                    at: now,
                    free: a.free,
                },
            );
        }
    }

    /// Remember that the alerts with keys in `keys` were shown.
    pub fn mark_keys_shown(&mut self, alerts: &[Alert], keys: &[String], now: u64) {
        for a in alerts.iter().filter(|a| keys.contains(&a.key)) {
            self.shown.insert(
                a.key.clone(),
                Shown {
                    at: now,
                    free: a.free,
                },
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    LowSpace,
    FullRisk,
    Boot,
    Growth,
}

/// Something worth telling the user about now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Alert {
    pub kind: Kind,
    /// Identifies the alert for "once a day": kind and filesystem.
    pub key: String,
    pub title: String,
    /// What's going on and what to free, in a sentence or two.
    pub body: String,
    /// Free bytes on the filesystem concerned.
    pub free: Option<u64>,
    /// Whether to show it now. If not, `quiet_because` says why.
    pub due: bool,
    pub quiet_because: Option<String>,
}

/// One filesystem behind /var, /home, or a requested path, measured with statvfs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Watched {
    /// Mount source (e.g. `/dev/mapper/luks-…`): the same for every btrfs
    /// subvolume of one filesystem, and across restarts.
    pub key: String,
    /// Which watched paths it holds (e.g. `["/var", "/home"]`).
    pub holds: Vec<String>,
    pub size: u64,
    /// What normal users can still write.
    pub free: u64,
    pub used: u64,
}

impl Watched {
    pub fn name(&self) -> String {
        match self.holds.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["/home"] => "the disk with your home folder".into(),
            ["/var"] => "the disk with your apps and system data (/var)".into(),
            ["/var", "/home"] | ["/home", "/var"] => "your disk".into(),
            [one] => format!("the disk at {one}"),
            _ => "your disk".into(),
        }
    }
}

/// Result of a single check, suitable for `--json` output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub watched: Vec<Watched>,
    pub alerts: Vec<Alert>,
}

/// Everything the checks look at, gathered in well under a second.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub watched: Vec<Watched>,
    /// (filesystem uuid, warning) for btrfs filesystems that could report full.
    pub full_risk: Vec<(String, Finding)>,
    pub boot: Option<Finding>,
    /// Plain hints at what to free, e.g. "the Trash (3.1 GiB)".
    pub hints: Vec<String>,
    /// What removing the previous system version frees on /boot.
    pub boot_hint: Option<String>,
    /// System versions, for measuring hints.
    pub deps: Option<Vec<ostree::Deployment>>,
}

/// Gather inputs for the default watched paths (`/var`, `/home`) with default
/// `/boot` threshold (80%).
pub fn gather(host: &Host) -> Result<Inputs> {
    let paths: Vec<PathBuf> = DEFAULT_PATHS.iter().map(PathBuf::from).collect();
    gather_for(host, &paths, Settings::default().boot_percent)
}

/// Gather inputs for specific paths and `/boot` threshold.
pub fn gather_for(host: &Host, paths: &[PathBuf], boot_percent: f64) -> Result<Inputs> {
    let all = mounts::read_mounts()?;
    let mut watched: Vec<Watched> = Vec::new();
    for path in paths {
        let Some(m) = mount_of(host, &all, path) else {
            continue;
        };
        if m.options.split(',').any(|o| o == "ro") {
            continue;
        }
        let label = path.to_string_lossy().into_owned();
        if let Some(w) = watched.iter_mut().find(|w| w.key == m.source) {
            if !w.holds.contains(&label) {
                w.holds.push(label);
            }
            continue;
        }
        let Ok(st) = rustix::fs::statvfs(host.path(path)) else {
            continue;
        };
        let bs = st.f_frsize;
        watched.push(Watched {
            key: m.source.clone(),
            holds: vec![label],
            size: st.f_blocks * bs,
            free: st.f_bavail * bs,
            used: (st.f_blocks.saturating_sub(st.f_bfree)) * bs,
        });
    }

    let full_risk = btrfs::discover(&all)
        .iter()
        .filter(|fs| {
            fs.mounts
                .iter()
                .any(|m| !m.options.split(',').any(|o| o == "ro"))
        })
        .filter_map(|fs| {
            report::allocation_finding(fs)
                .filter(|f| matches!(f.severity, Severity::Warning))
                .map(|f| (fs.uuid.clone(), f))
        })
        .collect();

    let deps = ostree::deployments();
    let boot = volumes::other_volumes(host, &all, &[])
        .iter()
        .find_map(|v| ostree::boot_finding_above(v, deps.as_deref(), None, boot_percent));

    Ok(Inputs {
        watched,
        full_risk,
        boot,
        deps,
        ..Default::default()
    })
}

/// Fill in what to free. Slower (a fraction of a second: measures the previous
/// system version and the trash), so only done when an alert will show.
pub fn add_hints(host: &Host, inputs: &mut Inputs) {
    if let Some(mut deps) = inputs.deps.take() {
        let targets = ostree::rollback_targets(&deps, &[]);
        if !targets.is_empty() {
            let storage = ostree::analyze(host, &mut deps);
            let (main, boot) = storage.frees(&targets);
            if main >= 256 << 20 {
                inputs
                    .hints
                    .push(format!("the previous system version ({})", human(main)));
            }
            if boot > 0 {
                inputs.boot_hint = Some(format!(
                    "Removing the previous system version frees {} there.",
                    human(boot)
                ));
            }
        }
    }
    let uid = users::current_uid();
    if let Some(u) = users::users(host).into_iter().find(|u| u.uid == uid) {
        let t = crate::du::usage(&host.path(&trash::home_trash(&u.home)), 1);
        if t.bytes >= 256 << 20 {
            inputs.hints.push(format!("the Trash ({})", human(t.bytes)));
        }
    }
}

/// Decide what to show. Updates the usage history in `state`; call
/// [`State::mark_shown`] (or [`State::mark_keys_shown`]) once due alerts were
/// shown.
pub fn evaluate(settings: &Settings, inputs: &Inputs, state: &mut State, now: u64) -> Vec<Alert> {
    let mut out = Vec::new();
    let once_a_day = |state: &State, key: &str| -> Option<String> {
        let s = state.shown.get(key)?;
        (now.saturating_sub(s.at) < ALMOST_A_DAY).then(|| "already shown today".into())
    };
    let hints = if inputs.hints.is_empty() {
        " Open Gigamap to see what you can free.".to_string()
    } else {
        format!(" You could free {}.", join_or(&inputs.hints))
    };

    for w in &inputs.watched {
        let name = w.name();
        // Low space.
        let key = format!("low-space:{}", w.key);
        let threshold = settings.low_space_threshold(w.size);
        if w.free >= threshold {
            // Back to normal: reset the halving watermark so the next drop
            // starts a fresh episode, while keeping `at` to prevent flapping
            // within the same day.
            if let Some(s) = state.shown.get_mut(&key) {
                s.free = None;
            }
        } else if settings.low_space {
            let quiet = if w.free < DESKTOP_WARNS_BELOW {
                Some("your desktop already warns when this little is left".into())
            } else if let Some(prev) = state.shown.get(&key).and_then(|s| s.free)
                && w.free > prev / 2
            {
                Some(format!(
                    "already shown at {} free; shows again below {}",
                    human(prev),
                    human(prev / 2)
                ))
            } else {
                once_a_day(state, &key)
            };
            out.push(Alert {
                kind: Kind::LowSpace,
                key,
                title: format!("Only {} left on {name}", human(w.free)),
                body: format!(
                    "{:.0}% of {} is free.{hints}",
                    w.free as f64 * 100.0 / w.size.max(1) as f64,
                    human(w.size),
                ),
                free: Some(w.free),
                due: quiet.is_none(),
                quiet_because: quiet,
            });
        }

        // Sudden growth: used now against the lowest point in the last day.
        let history = state.used.entry(w.key.clone()).or_default();
        history.retain(|(t, _)| now.saturating_sub(*t) <= DAY && *t <= now);
        history.push((now, w.used));
        let low = history.iter().map(|(_, u)| *u).min().unwrap_or(w.used);
        let grew = w.used.saturating_sub(low);
        let limit = (settings.growth_gib_per_day.max(0.0) * GIB as f64) as u64;
        if settings.growth && limit > 0 && grew >= limit {
            let key = format!("growth:{}", w.key);
            let quiet = once_a_day(state, &key);
            let growth_hints = if inputs.hints.is_empty() {
                " Open Gigamap to see what grew.".to_string()
            } else {
                hints.clone()
            };
            out.push(Alert {
                kind: Kind::Growth,
                key,
                title: format!("{} filled up by {} today", capitalize(&name), human(grew)),
                body: format!(
                    "{} is left. If you didn't just install or download something big, \
                     something may be filling it up.{growth_hints}",
                    human(w.free)
                ),
                free: Some(w.free),
                due: quiet.is_none(),
                quiet_because: quiet,
            });
        }
    }
    // Forget filesystems no longer mounted (only when watching the default set,
    // so a one-off `--path` check doesn't wipe history for /var and /home).
    if inputs
        .watched
        .iter()
        .any(|w| w.holds.iter().any(|h| DEFAULT_PATHS.contains(&h.as_str())))
    {
        state
            .used
            .retain(|k, _| inputs.watched.iter().any(|w| &w.key == k));
    }

    if settings.full_risk {
        for (uuid, f) in &inputs.full_risk {
            let key = format!("full-risk:{uuid}");
            let quiet = once_a_day(state, &key);
            out.push(Alert {
                kind: Kind::FullRisk,
                key,
                title: f.title.clone(),
                body: "Saving files could fail with \"No space left\". A quick \"balance\" \
                       fixes it without touching your files. Open Gigamap for details."
                    .into(),
                free: None,
                due: quiet.is_none(),
                quiet_because: quiet,
            });
        }
    }

    if let Some(f) = inputs.boot.as_ref().filter(|_| settings.boot) {
        let key = "boot".to_string();
        let quiet = once_a_day(state, &key);
        let mut body = "It holds the files your computer starts from; when it's full, system \
                        updates fail to install."
            .to_string();
        if let Some(h) = &inputs.boot_hint {
            body.push(' ');
            body.push_str(h);
        } else {
            body.push_str(" Open Gigamap to make room.");
        }
        out.push(Alert {
            kind: Kind::Boot,
            key,
            title: f.title.clone(),
            body,
            free: None,
            due: quiet.is_none(),
            quiet_because: quiet,
        });
    }
    out
}

/// Current Unix timestamp in seconds.
pub fn now_secs() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

/// Run a check against `paths` (or [`DEFAULT_PATHS`] when empty), filling in
/// hints whenever any alert is due (or when `always_hints` is true).
/// Updates `state`'s usage history; does NOT mark alerts shown yet (the caller
/// calls [`State::mark_shown`] / [`State::mark_keys_shown`] and [`State::save_to`]
/// once notifications are delivered).
pub fn run_check(
    host: &Host,
    settings: &Settings,
    state: &mut State,
    paths: &[PathBuf],
    always_hints: bool,
    now: u64,
) -> Result<CheckReport> {
    let default_paths: Vec<PathBuf>;
    let watch = if paths.is_empty() {
        default_paths = DEFAULT_PATHS.iter().map(PathBuf::from).collect();
        &default_paths[..]
    } else {
        paths
    };
    let mut inputs = gather_for(host, watch, settings.boot_percent)?;
    let mut probe = state.clone();
    let probed = evaluate(settings, &inputs, &mut probe, now);
    if probed.iter().any(|a| a.due || always_hints) {
        add_hints(host, &mut inputs);
    }
    let alerts = evaluate(settings, &inputs, state, now);
    Ok(CheckReport {
        watched: inputs.watched,
        alerts,
    })
}

/// The mount `path` (resolved on the host) is on.
fn mount_of<'a>(host: &Host, all: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    let real = std::fs::canonicalize(host.path(path)).ok()?;
    let real = Path::new("/").join(host.host_path(&real));
    all.iter()
        .filter(|m| real.starts_with(&m.mount_point))
        .max_by_key(|m| (m.mount_point.components().count(), m.id))
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// `$XDG_<var>` if set and absolute, else `~/<fallback>`.
pub(crate) fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
        _ => home().join(fallback),
    }
}

pub fn config_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("gigamap/alerts.json")
}

pub fn state_path() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("gigamap/alerts.json")
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write via a temporary file and rename, so a crash never leaves half a file.
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().context("no parent folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

fn join_or(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(size_gib: u64, free_gib: f64) -> Inputs {
        let size = size_gib * GIB;
        let free = (free_gib * GIB as f64) as u64;
        Inputs {
            watched: vec![Watched {
                key: "/dev/x".into(),
                holds: vec!["/var".into(), "/home".into()],
                size,
                free,
                used: size - free,
            }],
            ..Default::default()
        }
    }

    fn low(alerts: &[Alert]) -> Option<&Alert> {
        alerts.iter().find(|a| a.kind == Kind::LowSpace)
    }

    #[test]
    fn low_space_threshold_follows_the_decision() {
        let s = Settings::default();
        assert_eq!(s.low_space_threshold(50 * GIB), 10 * GIB); // 10% = 5 → min 10
        assert_eq!(s.low_space_threshold(238 * GIB), 238 * GIB / 10);
        assert_eq!(s.low_space_threshold(2000 * GIB), 50 * GIB); // max
        assert_eq!(s.low_space_threshold(16 * GIB), 8 * GIB); // never over half
    }

    /// Once a day, again only when free space halves, quiet where the
    /// desktop warns, and a fresh start once space is back (without flapping
    /// twice in one day).
    #[test]
    fn low_space_shows_once_then_on_halving() {
        let s = Settings::default();
        let mut st = State::default();
        let t0 = 1_000_000;

        let a = evaluate(&s, &disk(238, 20.0), &mut st, t0);
        assert!(low(&a).unwrap().due);
        st.mark_shown(&a, t0);

        // Brief recovery then drop on the same day: still quiet (once a day).
        assert!(low(&evaluate(&s, &disk(238, 30.0), &mut st, t0 + 900)).is_none());
        assert!(
            !low(&evaluate(&s, &disk(238, 20.0), &mut st, t0 + 1800))
                .unwrap()
                .due
        );

        // Re-record at 20 GiB for halving check.
        st.shown.insert(
            "low-space:/dev/x".into(),
            Shown {
                at: t0,
                free: Some(20 * GIB),
            },
        );
        // Next day, not halved: still quiet.
        assert!(
            !low(&evaluate(&s, &disk(238, 15.0), &mut st, t0 + DAY))
                .unwrap()
                .due
        );
        // Halved, but within a day of the last one: wait.
        assert!(
            !low(&evaluate(&s, &disk(238, 9.0), &mut st, t0 + 3600))
                .unwrap()
                .due
        );
        // Halved and a day later: show.
        let a = evaluate(&s, &disk(238, 9.0), &mut st, t0 + DAY);
        assert!(low(&a).unwrap().due);
        st.mark_shown(&a, t0 + DAY);

        // Below 1 GiB the desktop warns: stay quiet even when halved.
        assert!(
            !low(&evaluate(&s, &disk(238, 0.5), &mut st, t0 + 3 * DAY))
                .unwrap()
                .due
        );

        // Space freed: no alert, and the next drop (on a new day) shows right away.
        assert!(low(&evaluate(&s, &disk(238, 100.0), &mut st, t0 + 3 * DAY)).is_none());
        let a = evaluate(&s, &disk(238, 20.0), &mut st, t0 + 3 * DAY + 60);
        assert!(low(&a).unwrap().due);

        // Turned off: nothing.
        let off = Settings {
            low_space: false,
            ..s
        };
        assert!(low(&evaluate(&off, &disk(238, 20.0), &mut State::default(), t0)).is_none());
    }

    #[test]
    fn growth_compares_with_the_lowest_point_of_the_last_day() {
        let s = Settings::default();
        let mut st = State::default();
        let t0 = 1_000_000;
        let growth = |a: &[Alert]| a.iter().any(|a| a.kind == Kind::Growth && a.due);
        assert!(!growth(&evaluate(&s, &disk(1000, 500.0), &mut st, t0)));
        assert!(!growth(&evaluate(
            &s,
            &disk(1000, 495.0),
            &mut st,
            t0 + 3600
        )));
        let a = evaluate(&s, &disk(1000, 489.0), &mut st, t0 + 7200);
        assert!(growth(&a));
        st.mark_shown(&a, t0 + 7200);
        assert!(!growth(&evaluate(
            &s,
            &disk(1000, 480.0),
            &mut st,
            t0 + 9000
        )));
        // Over a day later the old low point is forgotten: steady, no alert.
        assert!(!growth(&evaluate(
            &s,
            &disk(1000, 480.0),
            &mut st,
            t0 + DAY + 9000
        )));
    }

    #[test]
    fn full_risk_and_boot_alerts_respect_once_a_day_and_toggles() {
        let s = Settings::default();
        let mut st = State::default();
        let t0 = 1_000_000;
        let inputs = Inputs {
            full_risk: vec![(
                "uuid-1".into(),
                Finding {
                    severity: Severity::Warning,
                    title: "Your disk could report \"full\" while it still has free space".into(),
                    detail: String::new(),
                },
            )],
            boot: Some(Finding {
                severity: Severity::Warning,
                title: "/boot is 85% full (290.0 MiB free)".into(),
                detail: String::new(),
            }),
            boot_hint: Some("Removing the previous system version frees 120.0 MiB there.".into()),
            ..Default::default()
        };

        let a = evaluate(&s, &inputs, &mut st, t0);
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|x| x.due));
        assert!(
            a.iter()
                .find(|x| x.kind == Kind::Boot)
                .unwrap()
                .body
                .contains("120.0 MiB")
        );
        st.mark_shown(&a, t0);

        // Same day: both quiet.
        let a2 = evaluate(&s, &inputs, &mut st, t0 + 3600);
        assert_eq!(a2.len(), 2);
        assert!(a2.iter().all(|x| !x.due));

        // Next day: both due again.
        let a3 = evaluate(&s, &inputs, &mut st, t0 + DAY);
        assert!(a3.iter().all(|x| x.due));

        // Toggles off: neither produced.
        let off = Settings {
            full_risk: false,
            boot: false,
            ..s
        };
        assert!(evaluate(&off, &inputs, &mut State::default(), t0).is_empty());
    }

    #[test]
    fn settings_roundtrip_and_missing_fields_default() {
        let partial: Settings = serde_json::from_str(r#"{"low-space": false}"#).unwrap();
        assert!(!partial.low_space);
        assert_eq!(partial.low_space_percent, 10.0);
        assert_eq!(partial.boot_percent, 80.0);
        assert_eq!(partial.growth_gib_per_day, 10.0);

        let dir = std::env::temp_dir().join(format!("gigamap-alerts-cfg-{}", std::process::id()));
        let path = dir.join("alerts.json");
        partial.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded, partial);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
