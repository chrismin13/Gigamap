//! `gigamap check` and `gigamap alerts`: background disk alerts, D-Bus
//! notifications, systemd user timer, and alert settings.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use gigamap_core::alerts::{self, Alert, CheckReport, Settings, State};
use gigamap_core::history;
use gigamap_core::host::Host;
use gigamap_core::report::{self, human};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::Value;

const APP_ID: &str = "com.chrismin13.Gigamap";
const SERVICE_NAME: &str = "gigamap-alerts.service";
const TIMER_NAME: &str = "gigamap-alerts.timer";

#[derive(Args)]
pub struct CheckArgs {
    /// Send desktop notifications for due alerts and remember them (once a day)
    #[arg(long)]
    pub notify: bool,
    /// Record usage history and mark due alerts shown without sending D-Bus notifications
    #[arg(long, hide = true)]
    pub record: bool,
    /// With --notify, wait up to this many seconds for a click to open Gigamap
    #[arg(long, default_value_t = 0)]
    pub wait: u64,
    /// Print machine-readable JSON
    #[arg(long)]
    pub json: bool,
    /// Watch these paths instead of /var and /home (repeatable)
    #[arg(long = "path")]
    pub paths: Vec<PathBuf>,
    /// Ignore once-a-day, halving, and desktop-warning suppression for this run
    #[arg(long)]
    pub force: bool,
    /// Use this alert settings file instead of ~/.config/gigamap/alerts.json
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Use this alert state file instead of ~/.local/state/gigamap/alerts.json
    #[arg(long)]
    pub state: Option<PathBuf>,
    /// Temporarily override the low-space threshold percentage
    #[arg(long)]
    pub low_space_percent: Option<f64>,
    /// Temporarily override the minimum low-space threshold (GiB)
    #[arg(long)]
    pub low_space_min_gib: Option<f64>,
    /// Temporarily override the maximum low-space threshold (GiB)
    #[arg(long)]
    pub low_space_max_gib: Option<f64>,
    /// Temporarily override the /boot fill threshold percentage
    #[arg(long)]
    pub boot_percent: Option<f64>,
    /// Temporarily override the daily growth threshold (GiB/day)
    #[arg(long)]
    pub growth_gib: Option<f64>,
}

#[derive(Args)]
pub struct AlertsArgs {
    #[command(subcommand)]
    pub action: Option<AlertsAction>,
}

#[derive(Subcommand)]
pub enum AlertsAction {
    /// Show current alert settings and background timer status
    Show {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Read settings from this file instead of ~/.config/gigamap/alerts.json
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Change alert settings (saved in ~/.config/gigamap/alerts.json)
    Set {
        /// Turn low-space alerts on or off
        #[arg(long)]
        low_space: Option<bool>,
        /// Warn when free space drops below this percentage of disk size
        #[arg(long)]
        low_space_percent: Option<f64>,
        /// Minimum low-space threshold in GiB
        #[arg(long)]
        low_space_min_gib: Option<f64>,
        /// Maximum low-space threshold in GiB
        #[arg(long)]
        low_space_max_gib: Option<f64>,
        /// Turn btrfs "could report full" alerts on or off
        #[arg(long)]
        full_risk: Option<bool>,
        /// Turn /boot nearly-full alerts on or off
        #[arg(long)]
        boot: Option<bool>,
        /// Warn when /boot is more than this percentage full
        #[arg(long)]
        boot_percent: Option<f64>,
        /// Turn sudden-growth alerts on or off
        #[arg(long)]
        growth: Option<bool>,
        /// Warn when a disk fills up by this many GiB within a day
        #[arg(long)]
        growth_gib: Option<f64>,
        /// Reset all alert settings back to defaults
        #[arg(long)]
        reset: bool,
        /// Write settings to this file instead of ~/.config/gigamap/alerts.json
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Install and start the 30-minute systemd user timer for background alerts
    Enable,
    /// Stop and remove the systemd user timer for background alerts
    Disable,
    /// Clear saved once-a-day alert history so alerts can show again right away
    ResetState {
        /// State file to clear instead of ~/.local/state/gigamap/alerts.json
        #[arg(long)]
        state: Option<PathBuf>,
    },
}

pub fn run_check(args: CheckArgs) -> Result<()> {
    // A one-off check (other paths or state file) stays out of the history.
    let keep_history = args.paths.is_empty() && args.state.is_none();
    let config_path = args.config.unwrap_or_else(alerts::config_path);
    let state_path = args.state.unwrap_or_else(alerts::state_path);

    let mut settings = Settings::load_from(&config_path)?;
    if let Some(v) = args.low_space_percent {
        settings.low_space_percent = v;
    }
    if let Some(v) = args.low_space_min_gib {
        settings.low_space_min_gib = v;
    }
    if let Some(v) = args.low_space_max_gib {
        settings.low_space_max_gib = v;
    }
    if let Some(v) = args.boot_percent {
        settings.boot_percent = v;
    }
    if let Some(v) = args.growth_gib {
        settings.growth_gib_per_day = v;
    }

    let now = alerts::now_secs()?;
    let mut state = State::load_from(&state_path).unwrap_or_default();
    let host = Host::default();
    let mut report = alerts::run_check(
        &host,
        &settings,
        &mut state,
        &args.paths,
        args.force || (!args.notify && !args.record),
        now,
    )?;

    if args.force {
        for a in &mut report.alerts {
            a.due = true;
            a.quiet_because = None;
        }
    }

    let mut pending_wait = None;
    if args.notify {
        let due: Vec<&Alert> = report.alerts.iter().filter(|a| a.due).collect();
        if !due.is_empty() {
            let sent = send_notifications(&due, args.wait)?;
            if !args.force {
                state.mark_keys_shown(&report.alerts, &sent.keys, now);
            }
            pending_wait = sent.waiter;
        }
        state.save_to(&state_path)?;
    } else if args.record {
        if !args.force {
            state.mark_shown(&report.alerts, now);
        }
        state.save_to(&state_path)?;
    }
    if (args.notify || args.record) && keep_history && !report::running_as_root() {
        // Disk totals for "what grew since last week" between reports.
        let snapshot = history::Snapshot::from_check(&report.watched, now);
        if let Err(e) = history::History::record(snapshot) {
            eprintln!("Couldn't save disk usage history: {e:#}");
        }
    }

    if args.json {
        crate::json::print(&report)?;
    } else if !args.notify && !args.record {
        print_check(&report, &settings);
    }

    if let Some(waiter) = pending_wait {
        waiter.wait();
    }
    Ok(())
}

pub fn run_alerts(args: AlertsArgs) -> Result<()> {
    let action = args.action.unwrap_or(AlertsAction::Show {
        json: false,
        config: None,
    });
    match action {
        AlertsAction::Show { json, config } => {
            let path = config.unwrap_or_else(alerts::config_path);
            let settings = Settings::load_from(&path)?;
            let timer = timer_status();
            if json {
                let info = serde_json::json!({
                    "settings": settings,
                    "timer": timer.as_str(),
                    "config_path": path,
                    "state_path": alerts::state_path(),
                });
                crate::json::print(&info)?;
            } else {
                print_settings(&settings, &timer, &path);
            }
        }
        AlertsAction::Set {
            low_space,
            low_space_percent,
            low_space_min_gib,
            low_space_max_gib,
            full_risk,
            boot,
            boot_percent,
            growth,
            growth_gib,
            reset,
            config,
        } => {
            let path = config.unwrap_or_else(alerts::config_path);
            let mut settings = if reset {
                Settings::default()
            } else {
                Settings::load_from(&path)?
            };
            if let Some(v) = low_space {
                settings.low_space = v;
            }
            if let Some(v) = low_space_percent {
                if !(0.0..=100.0).contains(&v) {
                    bail!("--low-space-percent must be between 0 and 100");
                }
                settings.low_space_percent = v;
            }
            if let Some(v) = low_space_min_gib {
                if v < 0.0 {
                    bail!("--low-space-min-gib must be 0 or greater");
                }
                settings.low_space_min_gib = v;
            }
            if let Some(v) = low_space_max_gib {
                if v < 0.0 {
                    bail!("--low-space-max-gib must be 0 or greater");
                }
                settings.low_space_max_gib = v;
            }
            if settings.low_space_min_gib > settings.low_space_max_gib {
                bail!("--low-space-min-gib cannot be greater than --low-space-max-gib");
            }
            if let Some(v) = full_risk {
                settings.full_risk = v;
            }
            if let Some(v) = boot {
                settings.boot = v;
            }
            if let Some(v) = boot_percent {
                if !(1.0..=100.0).contains(&v) {
                    bail!("--boot-percent must be between 1 and 100");
                }
                settings.boot_percent = v;
            }
            if let Some(v) = growth {
                settings.growth = v;
            }
            if let Some(v) = growth_gib {
                if v < 0.0 {
                    bail!("--growth-gib must be 0 or greater");
                }
                settings.growth_gib_per_day = v;
            }
            settings.save_to(&path)?;
            print_settings(&settings, &timer_status(), &path);
        }
        AlertsAction::Enable => enable_timer()?,
        AlertsAction::Disable => disable_timer()?,
        AlertsAction::ResetState { state } => {
            let path = state.unwrap_or_else(alerts::state_path);
            match std::fs::remove_file(&path) {
                Ok(()) => println!("Cleared alert history ({}).", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("No alert history to clear ({}).", path.display());
                }
                Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
            }
        }
    }
    Ok(())
}

fn print_check(report: &CheckReport, settings: &Settings) {
    for w in &report.watched {
        let threshold = settings.low_space_threshold(w.size);
        println!(
            "Watched {} ({}): {} free of {} (warns below {}, quiet below {})",
            w.holds.join(", "),
            w.key,
            human(w.free),
            human(w.size),
            human(threshold),
            human(alerts::DESKTOP_WARNS_BELOW),
        );
    }
    if report.alerts.is_empty() {
        println!("No alerts.");
        return;
    }
    println!();
    for a in &report.alerts {
        let tag = if a.due { "DUE  " } else { "QUIET" };
        println!("[{tag}] {}", a.title);
        println!("        {}", a.body);
        if let Some(reason) = &a.quiet_because {
            println!("        (quiet: {reason})");
        }
    }
}

fn print_settings(s: &Settings, timer: &TimerStatus, path: &Path) {
    let on = |b: bool| if b { "on" } else { "off" };
    println!("Background alerts");
    println!("  Timer:           {}", timer.describe());
    println!(
        "  Low space:       {}  (< {:.0}% of disk, between {:.0} GiB and {:.0} GiB; quiet below 1 GiB)",
        on(s.low_space),
        s.low_space_percent,
        s.low_space_min_gib,
        s.low_space_max_gib,
    );
    println!(
        "  Could-be-full:   {}  (btrfs metadata running out of room)",
        on(s.full_risk)
    );
    println!(
        "  /boot full:      {}  (above {:.0}% full; blocks system updates)",
        on(s.boot),
        s.boot_percent,
    );
    println!(
        "  Sudden growth:   {}  (+{:.0} GiB within a day)",
        on(s.growth),
        s.growth_gib_per_day,
    );
    println!("  Settings file:   {}", path.display());
}

// ---------------------------------------------------------------------------
// D-Bus desktop notifications (org.freedesktop.Notifications, pure Rust zbus)
// ---------------------------------------------------------------------------

struct Sent {
    keys: Vec<String>,
    waiter: Option<ClickWaiter>,
}

struct ClickWaiter {
    rx: mpsc::Receiver<NotifEvent>,
    pending: HashSet<u32>,
    timeout: Duration,
}

enum NotifEvent {
    Action(u32, String),
    Closed(u32),
}

impl ClickWaiter {
    fn wait(mut self) {
        let deadline = Instant::now() + self.timeout;
        while !self.pending.is_empty() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match self.rx.recv_timeout(rem) {
                Ok(NotifEvent::Action(id, _action)) if self.pending.remove(&id) => {
                    open_app();
                }
                Ok(NotifEvent::Closed(id)) => {
                    self.pending.remove(&id);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
}

fn send_notifications(due: &[&Alert], wait_secs: u64) -> Result<Sent> {
    let conn = Connection::session()
        .context("connecting to the desktop session D-Bus (is a desktop session running?)")?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .context("connecting to org.freedesktop.Notifications")?;

    let rx = if wait_secs > 0 {
        Some(watch_notification_signals(&conn)?)
    } else {
        None
    };

    let mut keys = Vec::new();
    let mut ids = HashSet::new();
    for a in due {
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("desktop-entry", Value::from(APP_ID));
        hints.insert("category", Value::from("device"));
        hints.insert("urgency", Value::U8(1));
        let actions = vec!["default", "Open Gigamap", "open", "Open Gigamap"];
        let id: u32 = proxy
            .call(
                "Notify",
                &(
                    "Gigamap",
                    0u32,
                    "drive-harddisk",
                    a.title.as_str(),
                    a.body.as_str(),
                    actions,
                    hints,
                    -1i32,
                ),
            )
            .with_context(|| format!("sending desktop notification for {}", a.key))?;
        keys.push(a.key.clone());
        ids.insert(id);
    }

    let waiter = rx.filter(|_| !ids.is_empty()).map(|rx| ClickWaiter {
        rx,
        pending: ids,
        timeout: Duration::from_secs(wait_secs),
    });
    Ok(Sent { keys, waiter })
}

fn watch_notification_signals(conn: &Connection) -> Result<mpsc::Receiver<NotifEvent>> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.Notifications")?
        .path("/org/freedesktop/Notifications")?
        .build();
    let iter = MessageIterator::for_match_rule(rule, conn, None)
        .context("subscribing to notification click signals")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for msg in iter {
            let Ok(msg) = msg else { break };
            let member = msg.header().member().map(|m| m.as_str().to_string());
            match member.as_deref() {
                Some("ActionInvoked") => {
                    if let Ok((id, action)) = msg.body().deserialize::<(u32, String)>()
                        && tx.send(NotifEvent::Action(id, action)).is_err()
                    {
                        break;
                    }
                }
                Some("NotificationClosed") => {
                    if let Ok((id, _reason)) = msg.body().deserialize::<(u32, u32)>()
                        && tx.send(NotifEvent::Closed(id)).is_err()
                    {
                        break;
                    }
                }
                _ => {}
            }
        }
    });
    Ok(rx)
}

/// Launch the Gigamap GUI app when a notification is clicked.
fn open_app() {
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("gigamap-gtk");
        if sibling.is_file() && spawn_detached(&sibling, &[]) {
            return;
        }
    }
    if spawn_detached(Path::new("gigamap-gtk"), &[]) {
        return;
    }
    if Command::new("flatpak")
        .args(["info", APP_ID])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && spawn_detached(Path::new("flatpak"), &["run", APP_ID])
    {
        return;
    }
    if spawn_detached(Path::new("gtk-launch"), &[APP_ID]) {
        return;
    }
    eprintln!("gigamap: couldn't find the Gigamap app to open; run `gigamap report` in a terminal");
}

fn spawn_detached(program: &Path, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

// ---------------------------------------------------------------------------
// Systemd user timer (CLI / RPM installs)
// ---------------------------------------------------------------------------

enum TimerStatus {
    Enabled,
    Disabled,
    NotInstalled,
    Unknown(String),
}

impl TimerStatus {
    fn as_str(&self) -> &str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::NotInstalled => "not-installed",
            Self::Unknown(_) => "unknown",
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Enabled => "on (checks every 30 minutes via systemd)".into(),
            Self::Disabled => "installed, currently off (`gigamap alerts enable` to start)".into(),
            Self::NotInstalled => "off (`gigamap alerts enable` to check every 30 minutes)".into(),
            Self::Unknown(e) => format!("unknown ({e})"),
        }
    }
}

fn systemd_user_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p).join("systemd/user"),
        _ => {
            let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
            home.join(".config/systemd/user")
        }
    }
}

fn timer_status() -> TimerStatus {
    let dir = systemd_user_dir();
    let installed = dir.join(TIMER_NAME).exists();
    match Command::new("systemctl")
        .args(["--user", "is-enabled", TIMER_NAME])
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() && text == "enabled" {
                TimerStatus::Enabled
            } else if installed || text == "disabled" {
                TimerStatus::Disabled
            } else {
                TimerStatus::NotInstalled
            }
        }
        Err(_) if !installed => TimerStatus::NotInstalled,
        Err(e) => TimerStatus::Unknown(e.to_string()),
    }
}

fn systemd_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn render_service_unit(exe: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Check disk space for Gigamap alerts\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={} check --notify --wait 1500\n",
        systemd_quote(exe)
    )
}

fn render_timer_unit() -> &'static str {
    "[Unit]\n\
     Description=Check disk space every 30 minutes (Gigamap)\n\
     \n\
     [Timer]\n\
     OnCalendar=*:00/30\n\
     RandomizedDelaySec=2min\n\
     Persistent=true\n\
     \n\
     [Install]\n\
     WantedBy=timers.target\n"
}

fn enable_timer() -> Result<()> {
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .context("finding the gigamap binary")?;
    let dir = systemd_user_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let service = dir.join(SERVICE_NAME);
    let timer = dir.join(TIMER_NAME);
    std::fs::write(&service, render_service_unit(&exe))
        .with_context(|| format!("writing {}", service.display()))?;
    std::fs::write(&timer, render_timer_unit())
        .with_context(|| format!("writing {}", timer.display()))?;

    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&["--user", "enable", "--now", TIMER_NAME])?;
    println!("Background alerts enabled (checks every 30 minutes).");
    println!("  Unit:  {}", timer.display());
    println!("  Stop:  gigamap alerts disable");
    Ok(())
}

fn disable_timer() -> Result<()> {
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", TIMER_NAME])
        .output();
    let dir = systemd_user_dir();
    for name in [TIMER_NAME, SERVICE_NAME] {
        let p = dir.join(name);
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", p.display())),
        }
    }
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    println!("Background alerts disabled and timer removed.");
    Ok(())
}

fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .context("running systemctl")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("systemctl {} failed: {err}", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_unit_quotes_paths_with_spaces() {
        let unit = render_service_unit(Path::new("/home/user/my tools/gigamap"));
        assert!(
            unit.contains(r#"ExecStart="/home/user/my tools/gigamap" check --notify --wait 1500"#)
        );
        assert!(render_timer_unit().contains("OnCalendar=*:00/30"));
    }
}
