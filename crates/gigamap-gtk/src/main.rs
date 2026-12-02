//! Gigamap's GTK app. Layouts are Blueprint files (`*.blp`) next to this one.
//!
//! The disk is looked at by the `gigamap` command (shipped with the app) in
//! worker mode, on the host: unprivileged by default, or as administrator
//! through pkexec for exact sizes.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use adw::prelude::*;
use anyhow::{Context, Result};
use gigamap_core::report::{FsReport, Report, Severity, human};
use gigamap_core::sandbox::UnsafeToElevate;
use gigamap_core::suggest::Risk;
use gigamap_core::worker::{Launcher, Worker};
use gtk::{gio, glib};

mod alerts;

const APP_ID: &str = "com.chrismin13.Gigamap";

/// Seconds spent measuring exact sizes, same as the CLI's default.
const SAMPLE_SECS: f64 = 5.0;

/// Pages `--screenshot` can capture.
const PAGES: &[&str] = &["scanning", "overview", "unlock"];

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    stack: gtk::Stack,
    scanning: adw::StatusPage,
    error: adw::StatusPage,
    overview: gtk::Box,
    unlock: gtk::Button,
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
        app.connect_startup(|app| match cli_path() {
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

fn build(app: &adw::Application, screenshot: Option<Screenshot>) {
    if let Some(w) = app.active_window() {
        w.present();
        return;
    }
    let b = gtk::Builder::from_string(include_str!(concat!(env!("OUT_DIR"), "/window.ui")));
    let ui = Rc::new(Ui {
        window: b.object("window").expect("window"),
        toasts: b.object("toasts").expect("toasts"),
        stack: b.object("stack").expect("stack"),
        scanning: b.object("scanning").expect("scanning"),
        error: b.object("error").expect("error"),
        overview: b.object("overview").expect("overview"),
        unlock: b.object("unlock").expect("unlock"),
        screenshot,
    });
    ui.window.set_application(Some(app));
    if let Some(shot) = &ui.screenshot {
        // Capture the final state, not a transition halfway through.
        if let Some(s) = gtk::Settings::default() {
            s.set_gtk_enable_animations(false);
        }
        if let Some((w, h)) = shot.size {
            ui.window.set_default_size(w, h);
        }
        if shot.full {
            // Grow the window to fit the whole page instead of scrolling.
            let scroller: gtk::ScrolledWindow = b.object("scroller").expect("scroller");
            scroller.set_vscrollbar_policy(gtk::PolicyType::Never);
        }
    }

    let refresh = gio::SimpleAction::new("refresh", None);
    let u = ui.clone();
    refresh.connect_activate(move |_, _| scan(&u, Launcher::Direct));
    ui.window.add_action(&refresh);
    let unlock = gio::SimpleAction::new("unlock", None);
    let u = ui.clone();
    unlock.connect_activate(move |_, _| scan(&u, Launcher::Pkexec));
    ui.window.add_action(&unlock);

    ui.window.present();
    if ui.screenshot.is_none() {
        alerts::maybe_request_background_once();
    }
    scan(&ui, Launcher::Direct);
    if ui.shot_page() == Some("scanning") {
        capture_later(&ui);
    }
}

impl Ui {
    fn shot_page(&self) -> Option<&str> {
        self.screenshot.as_ref().map(|s| s.page.as_str())
    }
}

/// The `gigamap` command: `GIGAMAP_CLI` if set (for development), otherwise
/// the one installed next to this app.
fn cli_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("GIGAMAP_CLI") {
        return Ok(p.into());
    }
    let exe = std::env::current_exe().context("finding the app's own location")?;
    Ok(exe.with_file_name("gigamap"))
}

/// Build a report in the background, showing progress, then show it.
fn scan(ui: &Rc<Ui>, launcher: Launcher) {
    let elevated = launcher == Launcher::Pkexec;
    ui.unlock.set_sensitive(false);
    ui.scanning.set_title(if elevated {
        "Measuring Exact Sizes…"
    } else {
        "Looking at Your Disk…"
    });
    ui.scanning.set_description(None);
    let previous = ui.stack.visible_child_name();
    ui.stack.set_visible_child_name("scanning");

    let progress = Arc::new(AtomicU64::new(0));
    let p = progress.clone();
    let job = gio::spawn_blocking(move || -> Result<Report> {
        let mut w = Worker::spawn(&cli_path()?, launcher)?;
        w.report(true, elevated.then_some(SAMPLE_SECS), |n| {
            p.store(n, Relaxed)
        })
    });
    let u = ui.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        let n = progress.load(Relaxed);
        if n > 0 {
            u.scanning
                .set_description(Some(&format!("Checked {n} files so far")));
        }
        glib::ControlFlow::Continue
    });

    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let result = job
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the scan stopped unexpectedly")));
        tick.remove();
        match result {
            Ok(report) => {
                show_report(&ui, &report);
                ui.unlock.set_visible(!report.privileged);
                ui.stack.set_visible_child_name("overview");
            }
            Err(e) if elevated => {
                // Keep showing what we had; explain what went wrong.
                eprintln!("gigamap: {e:#}");
                ui.stack
                    .set_visible_child_name(previous.as_deref().unwrap_or("overview"));
                if let Some(refusal) = e.downcast_ref::<UnsafeToElevate>() {
                    let d = adw::AlertDialog::new(
                        Some("Can't Unlock Exact Sizes"),
                        Some(&refusal.to_string()),
                    );
                    d.add_response("close", "Close");
                    d.present(Some(&ui.window));
                } else {
                    ui.toasts.add_toast(adw::Toast::new(&format!("{e:#}")));
                }
            }
            Err(e) => {
                eprintln!("gigamap: {e:#}");
                ui.error.set_description(Some(&format!("{e:#}")));
                ui.stack.set_visible_child_name("error");
            }
        }
        ui.unlock.set_sensitive(true);
        match ui.shot_page() {
            Some("overview") => capture_later(&ui),
            Some("unlock") if !elevated => {
                WidgetExt::activate_action(&ui.window, "win.unlock", None).ok();
            }
            Some("unlock") => capture_later(&ui),
            _ => {}
        }
    });
}

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    for c in classes {
        l.add_css_class(c);
    }
    l
}

/// A list row with a size (and optionally what deleting it frees) on the right.
fn size_row(title: &str, subtitle: &str, size: &str, frees: Option<String>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .use_markup(false)
        .build();
    if !subtitle.is_empty() {
        row.set_subtitle(subtitle);
    }
    let sizes = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sizes.set_valign(gtk::Align::Center);
    let s = label(size, &["numeric"]);
    s.set_xalign(1.0);
    s.set_wrap(false);
    sizes.append(&s);
    if let Some(f) = frees {
        let f = label(&format!("frees {f}"), &["numeric", "dim-label", "caption"]);
        f.set_xalign(1.0);
        f.set_wrap(false);
        sizes.append(&f);
    }
    row.add_suffix(&sizes);
    row
}

fn group(title: &str, description: Option<&str>) -> adw::PreferencesGroup {
    let g = adw::PreferencesGroup::builder().title(title).build();
    if let Some(d) = description {
        g.set_description(Some(d));
    }
    g
}

fn show_report(ui: &Ui, r: &Report) {
    while let Some(c) = ui.overview.first_child() {
        ui.overview.remove(&c);
    }
    for f in &r.filesystems {
        show_fs(ui, f);
    }

    if !r.suggestions.is_empty() {
        let total: u64 = r.suggestions.iter().map(|s| s.bytes).sum();
        let g = group(
            &format!("Could Be Freed: up to {}", human(total)),
            Some(
                "Nothing has been deleted. “Safe” means nothing you'd miss; “review” means \
                 check the list first, because it can't be undone.",
            ),
        );
        for s in &r.suggestions {
            let risk = match s.risk {
                Risk::Safe => "Safe",
                Risk::Caution => "Review first",
            };
            g.add(&size_row(&s.title, risk, &human(s.bytes), None));
        }
        ui.overview.append(&g);
    }

    if let Some(deps) = &r.deployments {
        let g = group(
            "System Versions",
            Some("Copies of the operating system kept on this computer."),
        );
        for d in deps {
            let mut tags = Vec::new();
            if d.booted {
                tags.push("running now");
            }
            if d.staged {
                tags.push("update ready, applies when you restart");
            }
            if d.pinned {
                tags.push("kept permanently (pinned)");
            }
            if !d.booted && !d.staged {
                tags.push("previous version, kept so you can go back");
            }
            let mut subtitle = tags.join(", ");
            if !d.layered_packages.is_empty() {
                subtitle.push_str(&format!(
                    "\nplus {} packages you added (layered)",
                    d.layered_packages.len()
                ));
            }
            let row = adw::ActionRow::builder()
                .title(d.version.as_deref().unwrap_or(&d.id))
                .subtitle(subtitle)
                .use_markup(false)
                .build();
            g.add(&row);
        }
        ui.overview.append(&g);
    }

    if !r.other_volumes.is_empty() {
        let g = group("Other Partitions", None);
        for v in &r.other_volumes {
            g.add(&size_row(
                &v.mount_point.display().to_string(),
                &v.fs_type,
                &format!("{} of {}", human(v.used), human(v.size)),
                None,
            ));
        }
        ui.overview.append(&g);
    }

    if !r.privileged {
        ui.overview.append(&label(
            "Unlock exact sizes (asks for your password) to see everything, including \
             snapshots, and how much deleting each thing would really free.",
            &["dim-label"],
        ));
    }
}

fn show_fs(ui: &Ui, f: &FsReport) {
    let name = f.name();
    let header = gtk::Box::new(gtk::Orientation::Vertical, 6);
    header.append(&label(&format!("Disk “{name}”"), &["title-2"]));
    header.append(&label(
        &format!(
            "{} used of {} · about {} free",
            human(f.used),
            human(f.size),
            human(f.free_estimate)
        ),
        &["numeric"],
    ));
    let bar = gtk::LevelBar::builder()
        .min_value(0.0)
        .max_value(f.size.max(1) as f64)
        .value(f.used as f64)
        .build();
    // Show the bar in the accent color, not as a warning, until it's nearly full.
    bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_LOW, f.size as f64 * 0.9);
    bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_HIGH, f.size as f64 * 0.95);
    header.append(&bar);
    ui.overview.append(&header);

    if let Some(b) = &f.breakdown {
        let exact = f.sampled.is_some();
        let g = group(
            "What's Using It",
            exact.then_some(
                "“Frees” is smaller than the size when some of the data is shared with \
                 something else, such as a snapshot.",
            ),
        );
        for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20) {
            let mut subtitle = c.description.clone();
            if c.exclusive_bytes.is_none() && c.unreadable_dirs > 0 {
                subtitle.push_str(&format!(
                    "\n{} folders need exact sizes unlocked",
                    c.unreadable_dirs
                ));
            }
            g.add(&size_row(
                &c.name,
                &subtitle,
                &human(c.bytes),
                c.exclusive_bytes.map(human),
            ));
        }
        if f.is_btrfs() {
            g.add(&size_row(
                "Records of your files",
                "How btrfs keeps track of where everything is (stored twice for safety)",
                &human(f.metadata_on_disk),
                None,
            ));
        }
        if exact {
            if b.unaccounted.unsigned_abs() >= 1 << 20 {
                g.add(&size_row(
                    "Deleted, but still in use",
                    "Files that were deleted while a program still has them open",
                    &human(b.unaccounted.unsigned_abs()),
                    None,
                ));
            }
        } else if b.unaccounted > 0 {
            g.add(&size_row(
                "Couldn't look into",
                "Unlock exact sizes to see what this is",
                &human(b.unaccounted as u64),
                None,
            ));
        } else if b.unaccounted < 0 {
            g.add(&size_row(
                "Overcounted",
                "Stored once but counted twice above",
                &format!("−{}", human(b.unaccounted.unsigned_abs())),
                None,
            ));
        }
        ui.overview.append(&g);

        let mut checked = format!("Checked {} files", b.scan.files);
        match &f.sampled {
            Some(s) => {
                let worst = s.categories.iter().map(|c| c.margin).max().unwrap_or(0);
                checked.push_str(&format!(
                    "; sizes measured exactly (to within {}) in {:.1}s.",
                    human(worst),
                    b.scan.elapsed.as_secs_f64() + s.elapsed.as_secs_f64()
                ));
            }
            None => {
                checked.push_str(&format!(" in {:.1}s.", b.scan.elapsed.as_secs_f64()));
                if let Some(e) = f.sample_error.as_ref().filter(|e| *e != "needs root") {
                    checked.push_str(&format!(" Exact sizes unavailable: {e}"));
                }
            }
        }
        ui.overview
            .append(&label(&checked, &["dim-label", "caption", "numeric"]));
    }

    if let Some(s) = &f.sampled {
        let g = group(
            "Storage Areas",
            Some(
                "Btrfs splits the disk into areas (subvolumes) that share its space. \
                 Snapshots are areas too.",
            ),
        );
        for v in s.subvolumes.iter().filter(|v| v.bytes >= 1 << 20) {
            let title = match &v.mounted_at {
                Some(m) => m.display().to_string(),
                None => format!("hidden: {}", v.path.display()),
            };
            g.add(&size_row(
                &title,
                "",
                &human(v.bytes),
                Some(human(v.exclusive_bytes)),
            ));
        }
        ui.overview.append(&g);
    }

    if !f.findings.is_empty() {
        let g = group("Worth Knowing", None);
        for x in &f.findings {
            let row = adw::ActionRow::builder()
                .title(&x.title)
                .subtitle(&x.detail)
                .use_markup(false)
                .build();
            let icon = match x.severity {
                Severity::Warning => "dialog-warning-symbolic",
                Severity::Info => "dialog-information-symbolic",
            };
            row.add_prefix(&gtk::Image::from_icon_name(icon));
            g.add(&row);
        }
        ui.overview.append(&g);
    }
}

/// Capture the window once it has drawn the current page, then quit.
///
/// Startup time varies, so this waits until the window (and the contents of
/// any dialog on it) are on screen, lets the layout settle for half a second,
/// then retries until something was drawn. Gives up after 20 seconds.
fn capture_later(ui: &Rc<Ui>) {
    let ui = ui.clone();
    let (mut tries, mut ready_for) = (0, 0);
    glib::timeout_add_local(Duration::from_millis(100), move || {
        tries += 1;
        let w = &ui.window;
        let shown = |x: &gtk::Widget| x.is_mapped() && x.width() > 0;
        // A dialog is mapped about a second before what's in it is.
        let ready = shown(w.upcast_ref())
            && w.visible_dialog()
                .is_none_or(|d| shown(d.upcast_ref()) && d.child().is_none_or(|c| shown(&c)));
        ready_for = if ready { ready_for + 1 } else { 0 };
        let result = if ready_for >= 5 {
            capture(w, &ui.screenshot.as_ref().expect("screenshot mode").out)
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
        if let Some(app) = w.application() {
            app.quit();
        }
        glib::ControlFlow::Break
    });
}

/// Render `window` to a PNG with GTK's software renderer, so no screen or
/// graphics card is needed.
fn capture(window: &adw::ApplicationWindow, out: &std::path::Path) -> Result<()> {
    let (w, h) = (window.width(), window.height());
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let snapshot = gtk::Snapshot::new();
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
