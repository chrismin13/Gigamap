//! Shared widgets, formatting helpers, category palette and desktop actions.

use std::path::Path;

use adw::prelude::*;
use gigamap_core::report::{FsReport, human};
use gigamap_core::sandbox;
use gigamap_core::snapshots::format_time;
use gtk::{gdk, gio};

use crate::help::{self, Term};

/// Load Gigamap's supplemental CSS once on the default display.
pub fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("style.css"));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Consistent GNOME-palette RGB color (0.0..=1.0) per category id.
pub fn category_rgb(id: &str) -> (f64, f64, f64) {
    match id {
        "home" => (0.208, 0.518, 0.894),         // Blue 3 (#3584e4)
        "games" => (0.569, 0.255, 0.675),        // Purple 3 (#9141ac)
        "flatpak" => (0.180, 0.761, 0.494),      // Green 3 (#2ec27e)
        "flatpak-data" => (0.341, 0.890, 0.537), // Green 2 (#57e389)
        "containers" => (0.902, 0.380, 0.0),     // Orange 4 (#e66100)
        "vms" => (0.753, 0.110, 0.157),          // Red 4 (#c01c28)
        "os" => (0.102, 0.373, 0.706),           // Blue 5 (#1a5fb4)
        "snapshots" => (0.380, 0.208, 0.514),    // Purple 5 (#613583)
        "caches" => (0.898, 0.647, 0.039),       // Yellow 5 (#e5a50a)
        "homebrew" => (0.710, 0.514, 0.353),     // Brown 2 (#b5835a)
        "logs" => (0.525, 0.369, 0.235),         // Brown 3 (#865e3c)
        "trash" => (0.878, 0.106, 0.141),        // Red 3 (#e01b24)
        "android" => (0.149, 0.635, 0.412),      // Green 4 (#26a269)
        "system" => (0.467, 0.463, 0.482),       // Dark 1 (#77767b)
        "metadata" => (0.369, 0.361, 0.392),     // Dark 2 (#5e5c64)
        _ => (0.604, 0.600, 0.588),              // Light 5 (#9a9996)
    }
}

/// Symbolic Adwaita icon name for a category id.
pub fn category_icon(id: &str) -> &'static str {
    match id {
        "home" => "folder-symbolic",
        "games" => "input-gaming-symbolic",
        "flatpak" => "view-app-grid-symbolic",
        "flatpak-data" => "folder-documents-symbolic",
        "containers" => "application-x-appliance-symbolic",
        "vms" => "computer-symbolic",
        "os" => "drive-harddisk-system-symbolic",
        "snapshots" => "document-open-recent-symbolic",
        "caches" => "edit-clear-all-symbolic",
        "homebrew" => "applications-engineering-symbolic",
        "logs" => "accessories-text-editor-symbolic",
        "trash" => "user-trash-symbolic",
        "android" => "computer-apple-ipad-symbolic",
        "system" => "emblem-system-symbolic",
        _ => "drive-harddisk-symbolic",
    }
}

/// Rewrite CLI-oriented wording from `gigamap-core` findings for GUI users:
/// `--root` becomes "Unlock Exact Sizes", and `gigamap …` command hints
/// (sentences or parentheses) are dropped, since the app has buttons for them.
pub fn gui_text(s: &str) -> String {
    let s = s
        .replace("Add --root to ", "Unlock exact sizes to ")
        .replace("Add --root for ", "Unlock exact sizes for ")
        .replace("Without --root ", "Until exact sizes are unlocked, ")
        .replace("with --root", "once exact sizes are unlocked");
    let mut out = String::with_capacity(s.len());
    for sentence in s.split_inclusive(". ") {
        if sentence.contains("`gigamap ") {
            // "(`gigamap …`)" inside a useful sentence: drop just that part.
            if let (Some(a), Some(b)) = (sentence.find(" (`gigamap "), sentence.find("`)"))
                && b > a
            {
                out.push_str(&sentence[..a]);
                out.push_str(&sentence[b + 2..]);
            }
            continue;
        }
        out.push_str(sentence);
    }
    out.trim_end().to_string()
}

pub fn label(text: &str, classes: &[&str]) -> gtk::Label {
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

pub fn pill(text: &str, style_class: &str) -> gtk::Label {
    let l = gtk::Label::builder()
        .label(text)
        .valign(gtk::Align::Center)
        .build();
    l.add_css_class("pill-badge");
    l.add_css_class(style_class);
    l
}

/// Small colored circle drawn with Cairo so no per-color CSS rules are needed.
pub fn color_dot(rgb: (f64, f64, f64)) -> gtk::DrawingArea {
    let da = gtk::DrawingArea::builder()
        .content_width(12)
        .content_height(12)
        .valign(gtk::Align::Center)
        .build();
    da.set_draw_func(move |_, cr, w, h| {
        let r = (w.min(h) as f64) * 0.44;
        cr.set_source_rgb(rgb.0, rgb.1, rgb.2);
        cr.arc(
            w as f64 / 2.0,
            h as f64 / 2.0,
            r,
            0.0,
            std::f64::consts::TAU,
        );
        let _ = cr.fill();
    });
    da
}

/// A list row with a size (and optionally what deleting it frees) on the right.
pub fn size_row(title: &str, subtitle: &str, size: &str, frees: Option<String>) -> adw::ActionRow {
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

/// Make a row clickable with a right-pointing navigation chevron.
pub fn make_nav_row(row: &adw::ActionRow) {
    row.set_activatable(true);
    let chevron = gtk::Image::from_icon_name("go-next-symbolic");
    chevron.add_css_class("dim-label");
    row.add_suffix(&chevron);
}

pub fn group(title: &str, description: Option<&str>) -> adw::PreferencesGroup {
    let g = adw::PreferencesGroup::builder()
        .title(gtk::glib::markup_escape_text(title))
        .build();
    if let Some(d) = description {
        g.set_description(Some(&gtk::glib::markup_escape_text(d)));
    }
    g
}

pub fn group_with_help(
    title: &str,
    description: Option<&str>,
    term: Term,
) -> adw::PreferencesGroup {
    let g = group(title, description);
    g.set_header_suffix(Some(&help::help_button(term)));
    g
}

/// One proportional segment in the overview disk bar.
#[derive(Clone)]
pub struct BarSegment {
    pub label: String,
    pub bytes: u64,
    pub rgb: (f64, f64, f64),
}

/// Horizontal rounded stacked bar showing how disk space is divided.
pub fn segmented_disk_bar(fs: &FsReport) -> gtk::DrawingArea {
    let mut segs: Vec<BarSegment> = Vec::new();
    let total = fs.size.max(1);
    if let Some(b) = &fs.breakdown {
        let mut accounted: u64 = 0;
        for c in &b.categories {
            if c.bytes < 1 << 20 {
                continue;
            }
            accounted = accounted.saturating_add(c.bytes);
            segs.push(BarSegment {
                label: c.name.clone(),
                bytes: c.bytes,
                rgb: category_rgb(&c.id),
            });
        }
        if fs.is_btrfs() && fs.metadata_on_disk >= 1 << 20 {
            segs.push(BarSegment {
                label: "Metadata".into(),
                bytes: fs.metadata_on_disk,
                rgb: category_rgb("metadata"),
            });
            accounted = accounted.saturating_add(fs.metadata_on_disk);
        }
        if b.unaccounted > (1 << 20) {
            let u = b.unaccounted as u64;
            segs.push(BarSegment {
                label: if fs.sampled.is_some() {
                    "Deleted files still open".into()
                } else {
                    "Not measured".into()
                },
                bytes: u,
                rgb: (0.60, 0.60, 0.59),
            });
            accounted = accounted.saturating_add(u);
        }
        // If overcounted (referenced > used), scale segments to fs.used so the
        // bar never visually overflows past the actual used fraction.
        if accounted > fs.used && accounted > 0 {
            let scale = fs.used as f64 / accounted as f64;
            for s in &mut segs {
                s.bytes = (s.bytes as f64 * scale) as u64;
            }
        }
    } else if fs.used > 0 {
        segs.push(BarSegment {
            label: "Used".into(),
            bytes: fs.used,
            rgb: category_rgb("home"),
        });
    }

    let da = gtk::DrawingArea::builder()
        .content_height(18)
        .hexpand(true)
        .has_tooltip(true)
        .build();
    da.add_css_class("segment-bar");

    let segs_draw = segs.clone();
    da.set_draw_func(move |widget, cr, w, h| {
        let wf = w as f64;
        let hf = h as f64;
        let radius = (hf / 2.0).min(7.0);

        // Clip to rounded pill rectangle.
        rounded_rect(cr, 0.0, 0.0, wf, hf, radius);
        cr.clip();

        // Track background adapted to current foreground color (works in light & dark).
        let fg = widget.color();
        cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.12);
        let _ = cr.paint();

        let mut x = 0.0;
        let gap = 1.5;
        for (idx, s) in segs_draw.iter().enumerate() {
            let frac = (s.bytes as f64 / total as f64).clamp(0.0, 1.0);
            let seg_w = (frac * wf).min(wf - x);
            if seg_w < 1.0 {
                continue;
            }
            let draw_w = if idx + 1 < segs_draw.len() && seg_w > gap + 2.0 {
                seg_w - gap
            } else {
                seg_w
            };
            cr.set_source_rgb(s.rgb.0, s.rgb.1, s.rgb.2);
            cr.rectangle(x, 0.0, draw_w, hf);
            let _ = cr.fill();
            x += seg_w;
        }
    });

    let free_bytes = fs.free_estimate;
    da.connect_query_tooltip(move |widget, x, _y, _kb, tooltip| {
        let wf = widget.width().max(1) as f64;
        let mut cur = 0.0;
        for s in &segs {
            let seg_w = (s.bytes as f64 / total as f64).clamp(0.0, 1.0) * wf;
            if (x as f64) >= cur && (x as f64) <= cur + seg_w && seg_w >= 1.0 {
                let pct = s.bytes as f64 * 100.0 / total as f64;
                tooltip.set_text(Some(&format!(
                    "{}: {} ({:.1}%)",
                    s.label,
                    human(s.bytes),
                    pct
                )));
                return true;
            }
            cur += seg_w;
        }
        let pct = free_bytes as f64 * 100.0 / total as f64;
        tooltip.set_text(Some(&format!("{} free ({:.1}%)", human(free_bytes), pct)));
        true
    });

    da
}

pub fn rounded_rect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
    cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
    cr.arc(x + r, y + r, r, pi, 3.0 * pi / 2.0);
    cr.close_path();
}

/// Format exact byte count with commas for power-user detail views.
pub fn exact_bytes(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    format!("{out} B")
}

/// Format a count with commas.
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Copy `text` to the clipboard and show a short toast.
pub fn copy_text(
    widget: &impl IsA<gtk::Widget>,
    toasts: &adw::ToastOverlay,
    text: &str,
    msg: &str,
) {
    widget.clipboard().set_text(text);
    let t = adw::Toast::new(msg);
    t.set_timeout(2);
    toasts.add_toast(t);
}

/// Open a folder or file in the user's file manager.
///
/// Inside the Flatpak the sandbox can't see the path, so the file launcher
/// portal can't be given it; it is opened on the host with `xdg-open` instead.
pub fn open_in_files(window: &adw::ApplicationWindow, toasts: &adw::ToastOverlay, path: &Path) {
    let toasts = toasts.clone();
    let display = path.display().to_string();
    let fail = move |e: &dyn std::fmt::Display| {
        let t = adw::Toast::new(&format!("Couldn't open {display}: {e}"));
        t.set_timeout(4);
        toasts.add_toast(t);
    };
    if sandbox::in_flatpak() {
        let argv = [
            std::ffi::OsStr::new("flatpak-spawn"),
            "--host".as_ref(),
            "xdg-open".as_ref(),
            path.as_os_str(),
        ];
        let proc = gio::Subprocess::newv(
            &argv,
            gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_PIPE,
        );
        match proc {
            Ok(proc) => proc.communicate_utf8_async(None, gio::Cancellable::NONE, {
                let proc = proc.clone();
                move |res| match res {
                    Ok((_, err)) if !proc.is_successful() => {
                        let msg = err.map(|e| e.trim().to_string()).unwrap_or_default();
                        if msg.is_empty() {
                            fail(&format!("xdg-open exited with {}", proc.exit_status()));
                        } else {
                            fail(&msg);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => fail(&e),
                }
            }),
            Err(e) => fail(&e),
        }
        return;
    }
    let file = gio::File::for_path(path);
    let launcher = gtk::FileLauncher::new(Some(&file));
    launcher.launch(Some(window), gio::Cancellable::NONE, move |res| {
        if let Err(e) = res {
            fail(&e);
        }
    });
}

/// Format a Unix timestamp cleanly, or return `None` for invalid/zero dates.
pub fn format_date(secs: i64) -> Option<String> {
    if secs <= 0 {
        None
    } else {
        Some(format_time(secs))
    }
}

/// Compact button to copy a path to clipboard.
pub fn copy_path_button(toasts: &adw::ToastOverlay, path: &Path) -> gtk::Button {
    let btn = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text(format!("Copy path: {}", path.display()))
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    let toasts = toasts.clone();
    let p = path.display().to_string();
    btn.connect_clicked(move |b| {
        copy_text(b, &toasts, &p, "Path copied");
    });
    btn
}

/// Compact button to open a path in Files.
pub fn open_files_button(
    window: &adw::ApplicationWindow,
    toasts: &adw::ToastOverlay,
    path: &Path,
) -> gtk::Button {
    let btn = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text(format!("Open in Files: {}", path.display()))
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    let w = window.clone();
    let toasts = toasts.clone();
    let p = path.to_path_buf();
    btn.connect_clicked(move |_| {
        open_in_files(&w, &toasts, &p);
    });
    btn
}

/// Standard pushed `AdwNavigationPage` with a header bar and clamped scrolling body.
pub fn nav_page(title: &str, tag: &str) -> (adw::NavigationPage, adw::HeaderBar, gtk::Box) {
    let header = adw::HeaderBar::new();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 24);
    content.set_margin_top(24);
    content.set_margin_bottom(32);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let clamp = adw::Clamp::builder()
        .maximum_size(860)
        .child(&content)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();

    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroller));

    let page = adw::NavigationPage::builder()
        .title(title)
        .tag(tag)
        .child(&tv)
        .build();

    (page, header, content)
}
