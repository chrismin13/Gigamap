//! Gigamap's GTK app. Layouts are Blueprint files (`*.blp`) next to this one.
//!
//! The disk is looked at by the `gigamap` command (shipped with the app) in
//! worker mode, on the host: unprivileged by default, or as administrator
//! through pkexec for exact sizes.

mod alerts;
mod category;
mod cleanup;
mod explorer;
mod help;
mod jobs;
mod overview;
mod treemap;
mod widgets;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adw::prelude::*;
use anyhow::{Context, Result};
use gigamap_core::report::Report;
use gigamap_core::sandbox::UnsafeToElevate;
use gigamap_core::volumes::ScanTarget;
use gtk::{gio, glib};

use crate::jobs::{Job, RootSlot, Who};

const APP_ID: &str = "com.chrismin13.Gigamap";

/// Seconds spent measuring exact sizes, same as the CLI's default.
const SAMPLE_SECS: f64 = 5.0;

/// Minimum time before returning to the window triggers a quiet refresh.
const AUTO_REFRESH_AGE: Duration = Duration::from_secs(10);

/// Pages `--screenshot` can capture.
const PAGES: &[&str] = &[
    "drives",
    "scanning",
    "overview",
    "unlock",
    "glossary",
    "explorer",
    "cleanup",
    "cleanup-preview",
    "cleanup-results",
    "category-flatpak",
    "category-containers",
    "category-os",
    "category-snapshots",
    "category-games",
    "category-caches",
    "category-vms",
    "category-home",
];

pub struct App {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub nav: adw::NavigationView,
    pub stack: gtk::Stack,
    pub scanning: adw::StatusPage,
    pub error: adw::StatusPage,
    pub overview: gtk::Box,
    pub unlock: gtk::Button,
    pub refresh_btn: gtk::Button,
    pub live_bar: gtk::Revealer,
    pub live_label: gtk::Label,
    pub scroller: gtk::ScrolledWindow,
    pub root: RootSlot,
    pub report: RefCell<Option<Rc<Report>>>,
    selection: RefCell<Option<Vec<ScanTarget>>>,
    active_scan: RefCell<Option<Arc<Job>>>,
    scan_gen: Cell<u64>,
    elevated: Cell<bool>,
    last_scan: RefCell<Option<Instant>>,
    was_inactive: Cell<bool>,
    /// A cleanup is running: don't rescan behind its back.
    cleaning: Rc<Cell<bool>>,
    /// Files were moved to the trash or deleted since the last scan.
    files_changed: Rc<Cell<bool>>,
    screenshot: Option<Screenshot>,
}

/// `--screenshot <page> <file> [WxH]`: capture that page to a PNG and quit.
#[derive(Clone)]
struct Screenshot {
    page: String,
    out: PathBuf,
    size: Option<(i32, i32)>,
    /// Capture the whole page, however long, instead of what fits.
    full: bool,
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let screenshot = match args.get(1).map(String::as_str) {
        Some("--screenshot") => {
            let size = args.get(4).map(|s| {
                s.split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
            });
            match (args.get(2), args.get(3), size) {
                (Some(page), Some(out), None | Some(Some(_))) if PAGES.contains(&page.as_str()) => {
                    Some(Screenshot {
                        page: page.clone(),
                        out: PathBuf::from(out),
                        size: size.flatten(),
                        full: std::env::var_os("GIGAMAP_SCREENSHOT_FULL").is_some(),
                    })
                }
                _ => {
                    eprintln!(
                        "usage: gigamap-gtk --screenshot <{}> <out.png> [WIDTHxHEIGHT]",
                        PAGES.join("|")
                    );
                    return glib::ExitCode::FAILURE;
                }
            }
        }
        _ => None,
    };
    let background = args.get(1).is_some_and(|a| a == "--background");
    let mut flags = gio::ApplicationFlags::default();
    if screenshot.is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(flags)
        .build();
    let open = gio::SimpleAction::new("open", None);
    let app_open = app.clone();
    open.connect_activate(move |_, _| build(&app_open, None));
    app.add_action(&open);
    if background {
        app.connect_startup(|app| match jobs::cli_path() {
            Ok(cli) => alerts::start_background(app, cli),
            Err(e) => eprintln!("gigamap: background alerts unavailable: {e:#}"),
        });
    }
    let skip_first = Cell::new(background);
    app.connect_activate(move |app| {
        if skip_first.replace(false) {
            return;
        }
        build(app, screenshot.clone());
    });
    app.run_with_args(&args[..1])
}

fn build(gtk_app: &adw::Application, screenshot: Option<Screenshot>) {
    if let Some(w) = gtk_app.active_window() {
        w.present();
        return;
    }
    widgets::load_css();

    let b = gtk::Builder::from_string(include_str!(concat!(env!("OUT_DIR"), "/window.ui")));
    let app = Rc::new(App {
        window: b.object("window").expect("window"),
        toasts: b.object("toasts").expect("toasts"),
        nav: b.object("nav").expect("nav"),
        stack: b.object("stack").expect("stack"),
        scanning: b.object("scanning").expect("scanning"),
        error: b.object("error").expect("error"),
        overview: b.object("overview").expect("overview"),
        unlock: b.object("unlock").expect("unlock"),
        refresh_btn: b.object("refresh_btn").expect("refresh_btn"),
        live_bar: b.object("live_bar").expect("live_bar"),
        live_label: b.object("live_label").expect("live_label"),
        scroller: b.object("scroller").expect("scroller"),
        root: Arc::new(Mutex::new(None)),
        report: RefCell::new(None),
        selection: RefCell::new(None),
        active_scan: RefCell::new(None),
        scan_gen: Cell::new(0),
        elevated: Cell::new(false),
        last_scan: RefCell::new(None),
        was_inactive: Cell::new(false),
        cleaning: Rc::new(Cell::new(false)),
        files_changed: Rc::new(Cell::new(false)),
        screenshot,
    });
    app.window.set_application(Some(gtk_app));

    if let Some(shot) = &app.screenshot {
        // Capture the final state, not a transition halfway through.
        if let Some(s) = gtk::Settings::default() {
            s.set_gtk_enable_animations(false);
        }
        if let Some((w, h)) = shot.size {
            app.window.set_default_size(w, h);
        }
    }

    register_actions(gtk_app, &app);
    setup_focus_refresh(&app);
    setup_changed_refresh(&app);

    app.window.present();
    if app.screenshot.is_none() {
        alerts::maybe_request_background_once();
    }

    if app.shot_page() == Some("drives") {
        choose_drives(&app, false);
        return;
    }
    if let Some(path) = std::env::var_os("GIGAMAP_REPORT_JSON") {
        if app.shot_page() == Some("scanning") {
            app.stack.set_visible_child_name("scanning");
            app.scanning.set_description(Some("142,850 files"));
            capture_later(&app);
            return;
        }
        match load_report_json(&PathBuf::from(&path)) {
            Ok(report) => {
                apply_report(&app, report);
                finish_screenshot_after_report(&app, false);
                return;
            }
            Err(e) => {
                eprintln!("gigamap: failed to load GIGAMAP_REPORT_JSON: {e:#}");
            }
        }
    }

    if app.screenshot.is_none() {
        choose_drives(&app, true);
        return;
    }
    scan(&app, Who::User);
    if app.shot_page() == Some("scanning") {
        capture_later(&app);
    }
}

fn choose_drives(app: &Rc<App>, startup: bool) {
    if app.active_scan.borrow().is_some() || app.cleaning.get() {
        return;
    }
    app.report.borrow_mut().take();
    app.selection.borrow_mut().take();
    app.elevated.set(false);
    app.unlock.set_visible(false);
    app.refresh_btn.set_sensitive(false);
    app.scanning.set_title("Finding Drives…");
    app.scanning.set_description(None);
    app.stack.set_visible_child_name("scanning");
    let (job, fut) = jobs::start(&app.root, Who::User, |w, _| w.drives());
    *app.active_scan.borrow_mut() = Some(job);
    let app = app.clone();
    glib::spawn_future_local(async move {
        let result = fut.await;
        app.active_scan.borrow_mut().take();
        app.refresh_btn.set_sensitive(true);
        match result {
            Ok(targets) if targets.len() == 1 && startup => {
                app.selection.replace(Some(targets));
                scan(&app, Who::User);
            }
            Ok(targets) if !targets.is_empty() => show_drives(&app, targets),
            result => {
                let message = result
                    .err()
                    .map_or_else(|| "No drives found".into(), |e| format!("{e:#}"));
                app.error.set_description(Some(&message));
                app.stack.set_visible_child_name("error");
            }
        }
        if app.shot_page() == Some("drives") {
            capture_later(&app);
        }
    });
}

fn show_drives(app: &Rc<App>, targets: Vec<ScanTarget>) {
    if let Some(old) = app.stack.child_by_name("drives") {
        app.stack.remove(&old);
    }
    let page = adw::StatusPage::builder()
        .title("Choose Drives to Scan")
        .icon_name("drive-harddisk-symbolic")
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 24);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    content.append(&list);
    let start = gtk::Button::with_label("Scan");
    start.add_css_class("pill");
    start.add_css_class("suggested-action");
    start.set_halign(gtk::Align::Center);
    start.set_sensitive(false);
    content.append(&start);
    let chosen = Rc::new(RefCell::new(Vec::new()));
    for t in targets {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(t.mount_point.to_string_lossy())
            .subtitle(format!("{} · {}", t.source, t.fs_type))
            .build();
        let check = gtk::CheckButton::new();
        row.add_prefix(&check);
        row.set_activatable_widget(Some(&check));
        let chosen = chosen.clone();
        let start = start.clone();
        check.connect_toggled(move |check| {
            let mut selected = chosen.borrow_mut();
            if check.is_active() {
                selected.push(t.clone());
            } else {
                selected.retain(|other| other != &t);
            }
            start.set_sensitive(!selected.is_empty());
        });
        list.append(&row);
    }
    let weak = Rc::downgrade(app);
    start.connect_clicked(move |_| {
        if let Some(app) = weak.upgrade() {
            app.selection.replace(Some(chosen.borrow().clone()));
            scan(&app, Who::User);
        }
    });
    let clamp = adw::Clamp::builder()
        .maximum_size(480)
        .child(&content)
        .build();
    page.set_child(Some(&clamp));
    app.stack.add_named(&page, Some("drives"));
    app.stack.set_visible_child_name("drives");
}

fn load_report_json(path: &std::path::Path) -> Result<Report> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).context("parsing report JSON")
}

fn register_actions(gtk_app: &adw::Application, app: &Rc<App>) {
    let add = |name: &str, f: Box<dyn Fn()>| {
        let a = gio::SimpleAction::new(name, None);
        a.connect_activate(move |_, _| f());
        app.window.add_action(&a);
    };

    let a = app.clone();
    add("drives", Box::new(move || choose_drives(&a, false)));

    let a = app.clone();
    add(
        "refresh",
        Box::new(move || {
            let who = if a.elevated.get() {
                Who::Root
            } else {
                Who::User
            };
            scan(&a, who);
        }),
    );

    let a = app.clone();
    add("unlock", Box::new(move || scan(&a, Who::Root)));

    let a = app.clone();
    add("cancel", Box::new(move || cancel_scan(&a)));

    let a = app.clone();
    add(
        "explore",
        Box::new(move || {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| PathBuf::from("/"));
            open_folder(&a, home, None);
        }),
    );

    let a = app.clone();
    add("cleanup", Box::new(move || open_cleanup(&a)));

    let a = app.clone();
    add("glossary", Box::new(move || help::show_glossary(&a.window)));

    let a = app.clone();
    add("shortcuts", Box::new(move || show_shortcuts(&a.window)));

    let a = app.clone();
    add("about", Box::new(move || show_about(&a.window)));

    gtk_app.set_accels_for_action("win.refresh", &["<Primary>r", "F5"]);
    gtk_app.set_accels_for_action("win.unlock", &["<Primary>u"]);
    gtk_app.set_accels_for_action("win.cancel", &["<Primary>period"]);
    gtk_app.set_accels_for_action("win.explore", &["<Primary>e"]);
    gtk_app.set_accels_for_action("win.cleanup", &["<Primary>k"]);
    gtk_app.set_accels_for_action("win.glossary", &["F1"]);
    gtk_app.set_accels_for_action("win.shortcuts", &["<Primary>question"]);
}

/// Rescan when back on the overview after the Explorer changed files.
fn setup_changed_refresh(app: &Rc<App>) {
    let a = app.clone();
    app.nav.connect_visible_page_notify(move |nav| {
        if nav.navigation_stack().n_items() > 1
            || !a.files_changed.get()
            || a.active_scan.borrow().is_some()
            || a.cleaning.get()
        {
            return;
        }
        let who = if a.elevated.get() {
            Who::Root
        } else {
            Who::User
        };
        scan(&a, who);
    });
}

/// Refresh results in place when the user returns to the window after being away.
fn setup_focus_refresh(app: &Rc<App>) {
    let a = app.clone();
    app.window.connect_is_active_notify(move |w| {
        if a.screenshot.is_some() {
            return;
        }
        if !w.is_active() {
            a.was_inactive.set(true);
            return;
        }
        if !a.was_inactive.replace(false) {
            return;
        }
        if a.active_scan.borrow().is_some() || a.report.borrow().is_none() || a.cleaning.get() {
            return;
        }
        let stale = a
            .last_scan
            .borrow()
            .is_some_and(|t| t.elapsed() >= AUTO_REFRESH_AGE);
        if stale {
            let who = if a.elevated.get() {
                Who::Root
            } else {
                Who::User
            };
            scan(&a, who);
        }
    });
}

impl App {
    fn shot_page(&self) -> Option<&str> {
        self.screenshot.as_ref().map(|s| s.page.as_str())
    }
}

fn cancel_scan(app: &Rc<App>) {
    if let Some(job) = app.active_scan.borrow().as_ref() {
        job.cancel();
    }
}

/// Build a report in the background, showing live progress (in place when
/// results already exist), and allow cancelling cleanly.
fn scan(app: &Rc<App>, who: Who) {
    if app.selection.borrow().is_none() && app.screenshot.is_none() {
        if who == Who::User {
            choose_drives(app, false);
        }
        return;
    }
    // Stop any previous scan first.
    cancel_scan(app);
    app.files_changed.set(false);

    let elevated = who == Who::Root;
    let scan_id = app.scan_gen.get().wrapping_add(1);
    app.scan_gen.set(scan_id);

    let has_report = app.report.borrow().is_some();
    app.unlock.set_sensitive(false);
    app.refresh_btn.set_sensitive(false);

    let heading = if elevated {
        "Measuring Exact Sizes…"
    } else if has_report {
        "Refreshing…"
    } else {
        "Scanning…"
    };

    if has_report {
        app.live_label.set_label(heading);
        app.live_bar.set_reveal_child(true);
    } else {
        app.scanning.set_title(heading);
        app.scanning.set_description(None);
        app.stack.set_visible_child_name("scanning");
    }

    let selection = app.selection.borrow().clone();
    let (job, fut) = jobs::start(&app.root, who, move |w, progress| {
        w.report_selected(true, elevated.then_some(SAMPLE_SECS), selection, |n| {
            progress.store(n, Relaxed)
        })
    });
    *app.active_scan.borrow_mut() = Some(job.clone());

    let a = app.clone();
    let j = job.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        if a.scan_gen.get() != scan_id {
            return glib::ControlFlow::Break;
        }
        let n = j.progress.load(Relaxed);
        if n > 0 {
            let msg = format!("{} files", widgets::fmt_count(n));
            if has_report {
                a.live_label.set_label(&format!("{heading}  ·  {msg}"));
            } else {
                a.scanning.set_description(Some(&msg));
            }
        }
        glib::ControlFlow::Continue
    });

    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        let result = fut.await;
        tick.remove();
        if app.scan_gen.get() != scan_id {
            return;
        }
        *app.active_scan.borrow_mut() = None;
        app.live_bar.set_reveal_child(false);
        app.unlock.set_sensitive(true);
        app.refresh_btn.set_sensitive(true);

        match result {
            Ok(report) => {
                if report.privileged {
                    app.elevated.set(true);
                }
                *app.last_scan.borrow_mut() = Some(Instant::now());
                apply_report(&app, report);
                if has_report && elevated {
                    let t = adw::Toast::new("Exact sizes unlocked");
                    t.set_timeout(3);
                    app.toasts.add_toast(t);
                }
            }
            Err(e) if jobs::is_cancelled(&e) => {
                if has_report {
                    let t = adw::Toast::new("Scan stopped");
                    t.set_timeout(2);
                    app.toasts.add_toast(t);
                } else {
                    app.stack.set_visible_child_name("cancelled");
                }
            }
            Err(e) if elevated => {
                // Keep showing what we already had; explain clearly what went wrong.
                eprintln!("gigamap: {e:#}");
                if !has_report {
                    app.stack.set_visible_child_name("error");
                }
                if let Some(refusal) = e.downcast_ref::<UnsafeToElevate>() {
                    let d = adw::AlertDialog::new(
                        Some("Can't Unlock Exact Sizes"),
                        Some(&refusal.to_string()),
                    );
                    d.add_response("close", "Close");
                    d.present(Some(&app.window));
                } else {
                    let t = adw::Toast::new(&format!("{e:#}"));
                    t.set_timeout(5);
                    app.toasts.add_toast(t);
                }
            }
            Err(e) => {
                eprintln!("gigamap: {e:#}");
                if has_report {
                    let t = adw::Toast::new(&format!("Refresh failed: {e:#}"));
                    t.set_timeout(5);
                    app.toasts.add_toast(t);
                } else {
                    app.error.set_description(Some(&format!("{e:#}")));
                    app.stack.set_visible_child_name("error");
                }
            }
        }

        finish_screenshot_after_report(&app, elevated);
    });
}

fn finish_screenshot_after_report(app: &Rc<App>, elevated: bool) {
    match app.shot_page() {
        Some("overview") => capture_later(app),
        Some("unlock") if !elevated => {
            WidgetExt::activate_action(&app.window, "win.unlock", None).ok();
        }
        Some("unlock") => capture_later(app),
        Some("glossary") => {
            help::show_glossary(&app.window);
            capture_later(app);
        }
        Some("explorer") => {
            let target = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| PathBuf::from("/"));
            let a = app.clone();
            open_folder(app, target, Some(Box::new(move || capture_later(&a))));
        }
        Some("cleanup") => {
            open_cleanup(app);
            capture_later(app);
        }
        Some(p @ ("cleanup-preview" | "cleanup-results")) => {
            open_cleanup_shot(app, p == "cleanup-results");
        }
        Some(p) if p.starts_with("category-") => {
            let id = &p["category-".len()..];
            open_category(app, id);
            capture_later(app);
        }
        _ => {}
    }
}

fn apply_report(app: &Rc<App>, report: Report) {
    let report = Rc::new(report);
    app.unlock.set_visible(!report.privileged);
    *app.report.borrow_mut() = Some(report.clone());

    let a1 = app.clone();
    let a2 = app.clone();
    let a3 = app.clone();
    let a4 = app.clone();
    let cb = overview::Callbacks {
        open_category: Rc::new(move |id| open_category(&a1, &id)),
        open_folder: Rc::new(move |path| open_folder(&a2, path, None)),
        open_cleanup: Rc::new(move || open_cleanup(&a3)),
        unlock: Rc::new(move || scan(&a4, Who::Root)),
    };
    overview::populate(&app.overview, &report, &cb);
    app.stack.set_visible_child_name("overview");
}

fn open_category(app: &Rc<App>, id: &str) {
    let Some(report) = app.report.borrow().clone() else {
        return;
    };
    let a1 = app.clone();
    let a2 = app.clone();
    let a3 = app.clone();
    let nav = app.nav.clone();
    let ctx = category::Context {
        window: app.window.clone(),
        toasts: app.toasts.clone(),
        open_folder: Rc::new(move |path| open_folder(&a1, path, None)),
        open_cleanup: Rc::new(move || open_cleanup(&a2)),
        unlock: Rc::new(move || scan(&a3, Who::Root)),
        push: Rc::new(move |page| nav.push(page)),
    };
    let page = category::build_page(&report, id, &ctx);
    app.nav.push(&page);
}

fn open_folder(app: &Rc<App>, path: PathBuf, on_ready: Option<Box<dyn FnOnce()>>) {
    let ctx = explorer::Context {
        window: app.window.clone(),
        nav: app.nav.clone(),
        toasts: app.toasts.clone(),
        root: app.root.clone(),
        elevated: app.elevated.get(),
        files_changed: app.files_changed.clone(),
    };
    let page = explorer::build_page(path, ctx, on_ready);
    app.nav.push(&page);
}

fn cleanup_context(app: &Rc<App>) -> cleanup::Context {
    let a = app.clone();
    cleanup::Context {
        window: app.window.clone(),
        nav: app.nav.clone(),
        toasts: app.toasts.clone(),
        root: app.root.clone(),
        elevated: app.elevated.get(),
        // Screenshots never change anything.
        dry_run: app.screenshot.is_some() || std::env::var_os("GIGAMAP_DRY_RUN").is_some(),
        busy: app.cleaning.clone(),
        on_finished: Rc::new(move || {
            let who = if a.elevated.get() {
                Who::Root
            } else {
                Who::User
            };
            scan(&a, who);
        }),
    }
}

fn open_cleanup(app: &Rc<App>) {
    let Some(report) = app.report.borrow().clone() else {
        return;
    };
    let page = cleanup::build_page(&report, cleanup_context(app));
    app.nav.push(&page);
}

/// Screenshots: preview (and, with `results`, a dry run) of the first few
/// safe suggestions. Never changes anything.
fn open_cleanup_shot(app: &Rc<App>, results: bool) {
    let Some(report) = app.report.borrow().clone() else {
        return;
    };
    let ctx = cleanup_context(app);
    assert!(ctx.dry_run, "screenshots only ever do dry runs");
    let chosen: Vec<cleanup::Chosen> = report
        .suggestions
        .iter()
        .filter(|s| s.risk == gigamap_core::suggest::Risk::Safe && s.kind != "balance")
        .take(3)
        .flat_map(|s| {
            s.actions.iter().map(|a| cleanup::Chosen {
                title: s.title.clone(),
                action: a.clone(),
            })
        })
        .collect();
    open_cleanup(app);
    if chosen.is_empty() {
        capture_later(app);
        return;
    }
    let a = app.clone();
    let done: Box<dyn FnOnce()> = Box::new(move || capture_later(&a));
    let shot = if results {
        cleanup::Shot::Results(done)
    } else {
        cleanup::Shot::Preview(done)
    };
    cleanup::push_preview(chosen, ctx, Some(shot));
}

fn show_shortcuts(parent: &adw::ApplicationWindow) {
    let dialog = adw::ShortcutsDialog::new();

    let nav_sec = adw::ShortcutsSection::new(Some("General"));
    nav_sec.add(adw::ShortcutsItem::new("Scan again", "<Primary>r F5"));
    nav_sec.add(adw::ShortcutsItem::new("Unlock exact sizes", "<Primary>u"));
    nav_sec.add(adw::ShortcutsItem::new(
        "Stop current scan",
        "<Primary>period",
    ));
    nav_sec.add(adw::ShortcutsItem::new("Explore folders", "<Primary>e"));
    nav_sec.add(adw::ShortcutsItem::new("Clean up", "<Primary>k"));
    dialog.add(nav_sec);

    let help_sec = adw::ShortcutsSection::new(Some("Help & Navigation"));
    help_sec.add(adw::ShortcutsItem::new("Go back", "<Alt>Left Escape"));
    help_sec.add(adw::ShortcutsItem::new("Parent folder", "<Alt>Up"));
    help_sec.add(adw::ShortcutsItem::new("Glossary", "F1"));
    help_sec.add(adw::ShortcutsItem::new(
        "Keyboard shortcuts",
        "<Primary>question",
    ));
    dialog.add(help_sec);

    let files_sec = adw::ShortcutsSection::new(Some("Folders"));
    files_sec.add(adw::ShortcutsItem::new("Move to Trash", "Delete"));
    files_sec.add(adw::ShortcutsItem::new(
        "Delete permanently",
        "<Shift>Delete",
    ));
    files_sec.add(adw::ShortcutsItem::new("Item menu", "Menu <Shift>F10"));
    dialog.add(files_sec);

    dialog.present(Some(parent));
}

fn show_about(parent: &adw::ApplicationWindow) {
    let about = adw::AboutDialog::builder()
        .application_name("Gigamap")
        .version(env!("CARGO_PKG_VERSION"))
        .comments("See where your disk space went and get it back, on atomic Linux.")
        .license_type(gtk::License::Gpl30)
        .website("https://github.com/chrismin13/Gigamap")
        .build();
    about.present(Some(parent));
}

/// Capture the window once it has drawn the current page, then quit.
fn capture_later(app: &Rc<App>) {
    let app = app.clone();
    let (mut tries, mut ready_for) = (0, 0);
    let expand = std::env::var_os("GIGAMAP_SCREENSHOT_EXPAND").is_some();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        tries += 1;
        let w = &app.window;
        // Open every expandable row, again until nothing changes.
        if expand && unfold(w.upcast_ref()) {
            ready_for = 0;
            return glib::ControlFlow::Continue;
        }

        let shown = |x: &gtk::Widget| x.is_mapped() && x.width() > 0;
        let ready = shown(w.upcast_ref())
            && w.visible_dialog()
                .is_none_or(|d| shown(d.upcast_ref()) && d.child().is_none_or(|c| shown(&c)));
        ready_for = if ready { ready_for + 1 } else { 0 };
        let result = if ready_for >= 5 {
            let shot = app.screenshot.as_ref().expect("screenshot mode");
            capture(w, &shot.out, shot.full)
        } else {
            Err(anyhow::anyhow!("the window never appeared"))
        };
        match result {
            Err(_) if tries < 200 => return glib::ControlFlow::Continue,
            Err(e) => {
                eprintln!("gigamap: screenshot failed: {e:#}");
                std::process::exit(1);
            }
            Ok(()) => {}
        }
        if let Some(gtk_app) = w.application() {
            gtk_app.quit();
        }
        glib::ControlFlow::Break
    });
}

/// For screenshots: open every visible expandable row. Returns whether
/// anything changed.
fn unfold(w: &gtk::Widget) -> bool {
    let mut changed = false;
    if let Some(er) = w.downcast_ref::<adw::ExpanderRow>()
        && w.is_mapped()
        && er.enables_expansion()
        && !er.is_expanded()
    {
        er.set_expanded(true);
        changed = true;
    }
    let mut c = w.first_child();
    while let Some(x) = c {
        changed |= unfold(&x);
        c = x.next_sibling();
    }
    changed
}

/// The content of the biggest visible scrolled area, if it's longer than
/// what's shown (it's laid out at full length, only drawn clipped).
fn long_content(w: &gtk::Widget) -> Option<gtk::Widget> {
    let mut best: Option<gtk::Widget> = None;
    let mut stack = vec![w.clone()];
    while let Some(x) = stack.pop() {
        if !x.is_mapped() {
            continue;
        }
        if let Some(sw) = x.downcast_ref::<gtk::ScrolledWindow>()
            && let Some(child) = sw.child().map(|c| match c.downcast_ref::<gtk::Viewport>() {
                Some(v) => v.child().unwrap_or(c),
                None => c,
            })
            && child.height() > sw.height()
            && best.as_ref().is_none_or(|b| child.height() > b.height())
        {
            best = Some(child);
        }
        let mut c = x.first_child();
        while let Some(y) = c {
            c = y.next_sibling();
            stack.push(y);
        }
    }
    best
}

/// Render `window` to a PNG with GTK's software renderer, so no screen or
/// graphics card is needed.
/// With `full`, a long scrolled page is captured whole (its content only,
/// without the header bar).
fn capture(window: &adw::ApplicationWindow, out: &std::path::Path, full: bool) -> Result<()> {
    let target: gtk::Widget = match full.then(|| long_content(window.upcast_ref())).flatten() {
        Some(content) => content,
        None => window.clone().upcast(),
    };
    let (w, h) = (target.width(), target.height());
    let snapshot = gtk::Snapshot::new();
    if target != *window.upcast_ref::<gtk::Widget>() {
        // The content has no background of its own.
        let bg = if adw::StyleManager::default().is_dark() {
            gtk::gdk::RGBA::new(0.133, 0.133, 0.149, 1.0)
        } else {
            gtk::gdk::RGBA::new(0.98, 0.98, 0.984, 1.0)
        };
        snapshot.append_color(&bg, &gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32));
    }
    let paintable = gtk::WidgetPaintable::new(Some(&target));
    paintable.snapshot(&snapshot, w as f64, h as f64);
    let node = snapshot.to_node().context("nothing was drawn")?;
    let renderer = gtk::gsk::CairoRenderer::new();
    renderer.realize_for_display(&gtk::prelude::WidgetExt::display(window))?;
    let texture = renderer.render_texture(
        &node,
        Some(&gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32)),
    );
    renderer.unrealize();
    texture.save_to_png(out)?;
    Ok(())
}
