//! Flatpak background alerts for the GTK app.
//!
//! - Uses the XDG Background Portal (`org.freedesktop.portal.Background`) to
//!   ask once to run `gigamap-gtk --background` at login.
//! - In `--background` mode, stays alive as a small idle process with no
//!   window, runs `gigamap check --json --record` on the host every 30 minutes,
//!   and shows due alerts via `gio::Application::send_notification` (which uses
//!   the XDG Notification Portal inside Flatpak). Clicking an alert activates
//!   `app.open` and opens the Gigamap window.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use adw::prelude::*;
use anyhow::{Context, Result, bail};
use gigamap_core::alerts::{Alert, CheckReport};
use gigamap_core::sandbox;
use gtk::{gio, glib};

type DoneCallback = Rc<Cell<Option<Box<dyn FnOnce(Result<bool>)>>>>;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_BG_IFACE: &str = "org.freedesktop.portal.Background";
const PORTAL_REQ_IFACE: &str = "org.freedesktop.portal.Request";

/// Check every 30 minutes.
const CHECK_INTERVAL_SECS: u32 = 30 * 60;
/// Wait briefly after login before the first check.
const INITIAL_DELAY_SECS: u32 = 30;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Hold the application open with no window and run periodic disk checks.
pub fn start_background(app: &adw::Application, cli: PathBuf) {
    let hold = Rc::new(app.hold());
    set_background_status("Checking disk space every 30 minutes");

    let app_init = app.clone();
    let cli_init = cli.clone();
    glib::timeout_add_seconds_local_once(INITIAL_DELAY_SECS, move || {
        run_once(&app_init, &cli_init);
    });

    let app_loop = app.clone();
    glib::timeout_add_seconds_local(CHECK_INTERVAL_SECS, move || {
        let _keep_alive = &hold;
        run_once(&app_loop, &cli);
        glib::ControlFlow::Continue
    });
}

fn run_once(app: &adw::Application, cli: &Path) {
    let cli = cli.to_path_buf();
    let app = app.clone();
    let job = gio::spawn_blocking(move || -> Result<CheckReport> {
        let host_cli = sandbox::host_path(&cli)?;
        let out = sandbox::host_command(&host_cli)
            .args(["check", "--json", "--record"])
            .output()
            .context("running gigamap check on the host")?;
        if !out.status.success() {
            bail!(
                "gigamap check failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        serde_json::from_slice(&out.stdout).context("reading gigamap check output")
    });
    glib::spawn_future_local(async move {
        match job.await {
            Ok(Ok(report)) => {
                for a in report.alerts.iter().filter(|a| a.due) {
                    send_portal_notification(&app, a);
                }
            }
            Ok(Err(e)) => eprintln!("gigamap: background check failed: {e:#}"),
            Err(_) => eprintln!("gigamap: background check stopped unexpectedly"),
        }
    });
}

fn send_portal_notification(app: &adw::Application, alert: &Alert) {
    let n = gio::Notification::new(&alert.title);
    n.set_body(Some(&alert.body));
    n.set_priority(gio::NotificationPriority::Normal);
    n.set_default_action("app.open");
    n.add_button("Open Gigamap", "app.open");
    app.send_notification(Some(&alert.key), &n);
}

/// Inside Flatpak, ask the Background Portal once to run Gigamap at login so
/// disk-space alerts work in the background. Never asks twice.
pub fn maybe_request_background_once() {
    if !sandbox::in_flatpak() {
        return;
    }
    let marker = glib::user_state_dir().join("gigamap/background-asked");
    if marker.exists() {
        return;
    }
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&marker, b"1\n");
    request_background(true, |res| {
        if let Err(e) = res {
            eprintln!("gigamap: background portal request failed: {e:#}");
        }
    });
}

/// Ask `org.freedesktop.portal.Background` to enable or disable running
/// `gigamap-gtk --background` at login. Used both on first launch and by the
/// Settings page.
#[allow(dead_code)]
pub fn request_background(autostart: bool, on_done: impl FnOnce(Result<bool>) + 'static) {
    glib::spawn_future_local(async move {
        let conn = match gio::bus_get_future(gio::BusType::Session).await {
            Ok(c) => c,
            Err(e) => {
                on_done(Err(e).context("connecting to the session D-Bus"));
                return;
            }
        };
        let Some(unique) = conn.unique_name() else {
            on_done(Err(anyhow::anyhow!(
                "session bus connection has no unique name"
            )));
            return;
        };
        let sender = unique.trim_start_matches(':').replace('.', "_");
        let token = format!(
            "gigamap_bg_{}_{}",
            std::process::id(),
            TOKEN_SEQ.fetch_add(1, Relaxed)
        );
        let expected_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");

        let cb: DoneCallback = Rc::new(Cell::new(Some(Box::new(on_done))));
        let sub_slot: Rc<Cell<Option<gio::SignalSubscription>>> = Rc::new(Cell::new(None));
        let cb_sig = cb.clone();
        let sub_sig = sub_slot.clone();
        let sub = conn.subscribe_to_signal(
            Some(PORTAL_BUS),
            Some(PORTAL_REQ_IFACE),
            Some("Response"),
            Some(&expected_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                // Dropping the subscription unsubscribes automatically.
                let _ = sub_sig.take();
                let Some(done) = cb_sig.take() else { return };
                let params = signal.parameters;
                let response: u32 = params.child_value(0).get().unwrap_or(2);
                let granted = if response == 0 {
                    let dict = glib::VariantDict::new(Some(&params.child_value(1)));
                    dict.lookup::<bool>("background")
                        .ok()
                        .flatten()
                        .unwrap_or(true)
                } else {
                    false
                };
                done(Ok(granted));
            },
        );
        sub_slot.set(Some(sub));

        let opts = glib::VariantDict::new(None);
        opts.insert("handle_token", &token);
        opts.insert(
            "reason",
            "Check disk space every 30 minutes and warn before your disk fills up.",
        );
        opts.insert("autostart", autostart);
        opts.insert("commandline", vec!["gigamap-gtk", "--background"]);
        opts.insert("dbus-activatable", false);
        let params = ("", opts.end()).to_variant();

        if let Err(e) = conn
            .call_future(
                Some(PORTAL_BUS),
                PORTAL_PATH,
                PORTAL_BG_IFACE,
                "RequestBackground",
                Some(&params),
                None,
                gio::DBusCallFlags::NONE,
                -1,
            )
            .await
        {
            let _ = sub_slot.take();
            if let Some(done) = cb.take() {
                done(Err(e).context("calling org.freedesktop.portal.Background.RequestBackground"));
            }
        }
    });
}

fn set_background_status(message: &str) {
    let msg = message.to_string();
    glib::spawn_future_local(async move {
        let Ok(conn) = gio::bus_get_future(gio::BusType::Session).await else {
            return;
        };
        let opts = glib::VariantDict::new(None);
        opts.insert("message", &msg);
        let params = (opts.end(),).to_variant();
        let _ = conn
            .call_future(
                Some(PORTAL_BUS),
                PORTAL_PATH,
                PORTAL_BG_IFACE,
                "SetStatus",
                Some(&params),
                None,
                gio::DBusCallFlags::NONE,
                -1,
            )
            .await;
    });
}
