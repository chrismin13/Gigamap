//! Overview page: disk usage bar, findings, cleanup summary, clickable
//! categories, storage areas, system versions and other partitions.

use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gigamap_core::report::{Finding, FsReport, Report, Severity, human};
use gigamap_core::suggest::Risk;

use crate::help::{self, Term};
use crate::widgets;

/// Callbacks from Overview interactions back to the window controller.
#[derive(Clone)]
pub struct Callbacks {
    pub open_category: Rc<dyn Fn(String)>,
    pub open_folder: Rc<dyn Fn(PathBuf)>,
    pub open_cleanup: Rc<dyn Fn()>,
    pub unlock: Rc<dyn Fn()>,
}

pub fn populate(container: &gtk::Box, report: &Report, cb: &Callbacks) {
    while let Some(c) = container.first_child() {
        container.remove(&c);
    }

    // Collect top-level + per-filesystem warnings to surface prominently.
    let mut warnings: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Warning))
        .collect();
    for fs in &report.filesystems {
        warnings.extend(
            fs.findings
                .iter()
                .filter(|f| matches!(f.severity, Severity::Warning)),
        );
    }

    // 1. Disk hero card(s)
    for fs in &report.filesystems {
        container.append(&build_disk_hero(fs));
    }

    // 2. High-priority warnings (if any) right under the disk bar.
    if !warnings.is_empty() {
        container.append(&build_findings_group("Needs Attention", &warnings, true));
    }

    // 3. "Could Be Freed" summary card linking into Cleanup.
    if !report.suggestions.is_empty() {
        container.append(&build_cleanup_summary(report, cb));
    }

    // 4. Categories ("What's Using It") for each filesystem.
    for fs in &report.filesystems {
        if let Some(g) = build_categories_group(fs, cb) {
            container.append(&g);
        }
        if let Some(note) = build_scan_caption(fs) {
            container.append(&note);
        }
    }

    // 5. "Worth Knowing" informational findings.
    let mut infos: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Info))
        .collect();
    for fs in &report.filesystems {
        infos.extend(
            fs.findings
                .iter()
                .filter(|f| matches!(f.severity, Severity::Info)),
        );
    }
    if !infos.is_empty() {
        container.append(&build_findings_group("Worth Knowing", &infos, false));
    }

    // 6. Storage Areas (btrfs subvolumes when exact sizes are unlocked).
    for fs in &report.filesystems {
        if let Some(g) = build_subvolumes_group(fs, cb) {
            container.append(&g);
        }
    }

    // 7. System Versions summary (clickable -> OS category page).
    if let Some(deps) = &report.deployments {
        container.append(&build_deployments_group(deps, cb));
    }

    // 8. Other Partitions (clickable -> Folder explorer).
    if !report.other_volumes.is_empty() {
        container.append(&build_other_volumes_group(report, cb));
    }

    // 9. Unlock callout when running unprivileged.
    if !report.privileged {
        container.append(&build_unlock_callout(cb));
    }
}

fn build_disk_hero(f: &FsReport) -> gtk::Box {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 10);

    let card = gtk::Box::new(gtk::Orientation::Vertical, 12);
    card.add_css_class("card");
    card.add_css_class("disk-hero");

    // Top row: Disk title + Exact/Estimated pill + What's this?
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name = f.name();
    let title = widgets::label(&format!("Disk “{name}”"), &["title-2"]);
    title.set_hexpand(true);
    top.append(&title);

    let exact = f.sampled.is_some();
    let badge = if exact {
        widgets::pill("Exact sizes", "pill-safe")
    } else if f.is_btrfs() {
        widgets::pill("Estimated", "pill-muted")
    } else {
        widgets::pill(&f.fs_type, "pill-muted")
    };
    top.append(&badge);
    if f.is_btrfs() {
        top.append(&help::help_button(Term::ExactSizes));
    }
    card.append(&top);

    // Big headline numbers (wraps cleanly on narrow 360px windows)
    let pct = if f.size > 0 {
        f.used as f64 * 100.0 / f.size as f64
    } else {
        0.0
    };
    let stats = adw::WrapBox::builder()
        .child_spacing(12)
        .line_spacing(4)
        .justify(adw::JustifyMode::None)
        .build();
    let used_lbl = widgets::label(
        &format!("{} used of {} ({:.0}%)", human(f.used), human(f.size), pct),
        &["heading", "numeric"],
    );
    used_lbl.set_wrap(false);
    stats.append(&used_lbl);

    let free_lbl = widgets::label(
        &format!("about {} free", human(f.free_estimate)),
        &["numeric", "dim-label"],
    );
    free_lbl.set_wrap(false);
    stats.append(&free_lbl);
    card.append(&stats);

    // Segmented stacked bar
    card.append(&widgets::segmented_disk_bar(f));

    // Compact legend for top categories
    if let Some(b) = &f.breakdown {
        let legend = adw::WrapBox::builder()
            .child_spacing(14)
            .line_spacing(6)
            .build();
        for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20).take(5) {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            item.append(&widgets::color_dot(widgets::category_rgb(&c.id)));
            let l = widgets::label(
                &format!("{} ({})", c.name, human(c.bytes)),
                &["caption", "numeric"],
            );
            l.set_wrap(false);
            item.append(&l);
            legend.append(&item);
        }
        card.append(&legend);
    }

    outer.append(&card);

    // Power-user Disk Details expander
    let details_list = gtk::ListBox::new();
    details_list.add_css_class("boxed-list");
    details_list.set_selection_mode(gtk::SelectionMode::None);

    let details_subtitle = if f.is_btrfs() {
        format!(
            "Btrfs · {} unallocated · metadata {:.0}% full",
            human(f.unallocated),
            f.fs.metadata.fill() * 100.0
        )
    } else {
        format!("{} · mounted at {}", f.fs_type, f.mount_point.display())
    };
    let exp = adw::ExpanderRow::builder()
        .title("Disk Details")
        .subtitle(details_subtitle)
        .use_markup(false)
        .build();
    if f.is_btrfs() {
        exp.add_suffix(&help::help_button(Term::Btrfs));
    }

    let add_kv = |title: &str, subtitle: &str, val: String, term: Option<Term>| {
        let row = adw::ActionRow::builder()
            .title(title)
            .use_markup(false)
            .build();
        if !subtitle.is_empty() {
            row.set_subtitle(subtitle);
        }
        let v = widgets::label(&val, &["numeric", "dim-label"]);
        v.set_wrap(false);
        v.set_valign(gtk::Align::Center);
        row.add_suffix(&v);
        if let Some(t) = term {
            row.add_suffix(&help::help_button(t));
        }
        exp.add_row(&row);
    };

    add_kv(
        "Disk size",
        &widgets::exact_bytes(f.size),
        human(f.size),
        None,
    );
    add_kv(
        "Used on disk",
        &widgets::exact_bytes(f.used),
        human(f.used),
        None,
    );
    if !f.mount_point.as_os_str().is_empty() {
        add_kv("Mount point", "", f.mount_point.display().to_string(), None);
    }
    if f.is_btrfs() {
        add_kv(
            "Data space",
            &format!(
                "{} used of {} allocated",
                human(f.fs.data.used),
                human(f.fs.data.total)
            ),
            human(f.fs.data.disk_used),
            None,
        );
        add_kv(
            "Metadata (records of your files)",
            &format!(
                "{} used of {} allocated ({:.0}% full, {:.1}× copies)",
                human(f.fs.metadata.used),
                human(f.fs.metadata.total),
                f.fs.metadata.fill() * 100.0,
                f.fs.metadata.ratio()
            ),
            human(f.metadata_on_disk),
            Some(Term::Metadata),
        );
        add_kv(
            "Unallocated space",
            "Free raw disk chunks available to either data or metadata",
            human(f.unallocated),
            Some(Term::Balance),
        );
        if f.fs.global_reserve > 0 {
            add_kv(
                "Global reserve",
                "Space held back by btrfs for emergency operations",
                human(f.fs.global_reserve),
                None,
            );
        }
    }
    if !f.fs.devices.is_empty() {
        add_kv("Devices", "", f.fs.devices.join(", "), None);
    }
    if !f.fs.uuid.is_empty() {
        add_kv("UUID", "", f.fs.uuid.clone(), None);
    }

    details_list.append(&exp);
    outer.append(&details_list);
    outer
}

fn build_findings_group(
    title: &str,
    findings: &[&Finding],
    is_warning: bool,
) -> adw::PreferencesGroup {
    let g = widgets::group(title, None);
    for x in findings {
        let detail = widgets::gui_text(&x.detail);
        let row = adw::ActionRow::builder()
            .title(&x.title)
            .subtitle(&detail)
            .use_markup(false)
            .build();
        let icon = gtk::Image::from_icon_name(if is_warning {
            "dialog-warning-symbolic"
        } else {
            "dialog-information-symbolic"
        });
        if is_warning {
            row.add_css_class("finding-warning-row");
            icon.add_css_class("finding-warning-icon");
        }
        row.add_prefix(&icon);

        // Attach contextual "What's this?" if the finding mentions an advanced term.
        let lower = format!("{} {}", x.title, x.detail).to_lowercase();
        if lower.contains("balance") {
            row.add_suffix(&help::help_button(Term::Balance));
        } else if lower.contains("metadata") {
            row.add_suffix(&help::help_button(Term::Metadata));
        } else if lower.contains("snapshot") || lower.contains("subvolume") {
            row.add_suffix(&help::help_button(Term::Snapshot));
        } else if lower.contains("/boot") || lower.contains("live-apply") {
            row.add_suffix(&help::help_button(Term::SystemVersion));
        }
        g.add(&row);
    }
    g
}

fn build_cleanup_summary(report: &Report, cb: &Callbacks) -> adw::PreferencesGroup {
    let total: u64 = report.suggestions.iter().map(|s| s.bytes).sum();
    let safe_bytes: u64 = report
        .suggestions
        .iter()
        .filter(|s| s.risk == Risk::Safe)
        .map(|s| s.bytes)
        .sum();
    let safe_count = report
        .suggestions
        .iter()
        .filter(|s| s.risk == Risk::Safe)
        .count();
    let caution_count = report.suggestions.len() - safe_count;

    let mut desc = format!(
        "Nothing has been deleted yet. {} safe to clear ({})",
        safe_count,
        human(safe_bytes)
    );
    if caution_count > 0 {
        desc.push_str(&format!(" · {} to review first", caution_count));
    }
    desc.push('.');

    let g = widgets::group_with_help(
        &format!("Could Be Freed: up to {}", human(total)),
        Some(&desc),
        Term::TrashVsDelete,
    );

    // Show top 3 suggestions as a quick preview, then a prominent Review & Clean Up row.
    for s in report.suggestions.iter().take(3) {
        let row = widgets::size_row(&s.title, "", &human(s.bytes), None);
        let badge = match s.risk {
            Risk::Safe => widgets::pill("Safe", "pill-safe"),
            Risk::Caution => widgets::pill("Review", "pill-caution"),
        };
        row.add_prefix(&badge);
        g.add(&row);
    }

    let more_label = if report.suggestions.len() > 3 {
        format!(
            "Review All {} Cleanup Suggestions…",
            report.suggestions.len()
        )
    } else {
        "Review & Clean Up…".to_string()
    };
    let action_row = adw::ActionRow::builder()
        .title(&more_label)
        .subtitle("Pick what to remove, preview every file or command, then apply")
        .use_markup(false)
        .activatable(true)
        .build();
    action_row.add_prefix(&gtk::Image::from_icon_name("edit-clear-all-symbolic"));
    widgets::make_nav_row(&action_row);
    let open_cleanup = cb.open_cleanup.clone();
    action_row.connect_activated(move |_| open_cleanup());
    g.add(&action_row);

    g
}

fn build_categories_group(f: &FsReport, cb: &Callbacks) -> Option<adw::PreferencesGroup> {
    let b = f.breakdown.as_ref()?;
    let exact = f.sampled.is_some();
    let g = if exact {
        widgets::group_with_help(
            "What's Using It",
            Some(
                "Click any category to look inside. “Frees” is smaller than the size when data is \
                 shared with another app, container or snapshot.",
            ),
            Term::ExclusiveSize,
        )
    } else {
        widgets::group(
            "What's Using It",
            Some("Click any category to look inside its apps, folders and details."),
        )
    };

    for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20) {
        let mut subtitle = c.description.clone();
        if c.exclusive_bytes.is_none() && c.unreadable_dirs > 0 {
            subtitle.push_str(&format!(
                " · {} folders need exact sizes unlocked",
                c.unreadable_dirs
            ));
        }
        let row = widgets::size_row(
            &c.name,
            &subtitle,
            &human(c.bytes),
            c.exclusive_bytes.map(human),
        );

        let prefix = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        prefix.set_valign(gtk::Align::Center);
        prefix.append(&widgets::color_dot(widgets::category_rgb(&c.id)));
        prefix.append(&gtk::Image::from_icon_name(widgets::category_icon(&c.id)));
        row.add_prefix(&prefix);

        widgets::make_nav_row(&row);
        let id = c.id.clone();
        let open_cat = cb.open_category.clone();
        row.connect_activated(move |_| open_cat(id.clone()));
        g.add(&row);
    }

    // Metadata row (btrfs only)
    if f.is_btrfs() {
        let meta_row = widgets::size_row(
            "Records of your files",
            "How btrfs tracks where everything is (stored twice for safety)",
            &human(f.metadata_on_disk),
            None,
        );
        let prefix = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        prefix.set_valign(gtk::Align::Center);
        prefix.append(&widgets::color_dot(widgets::category_rgb("metadata")));
        prefix.append(&gtk::Image::from_icon_name("document-properties-symbolic"));
        meta_row.add_prefix(&prefix);
        meta_row.add_suffix(&help::help_button(Term::Metadata));
        g.add(&meta_row);
    }

    // Unaccounted / Overcounted / Deleted-in-use
    if exact {
        if b.unaccounted.unsigned_abs() >= 1 << 20 {
            let row = widgets::size_row(
                "Deleted, but still in use",
                "Files deleted while a program still holds them open (freed when it closes)",
                &human(b.unaccounted.unsigned_abs()),
                None,
            );
            row.add_prefix(&gtk::Image::from_icon_name("dialog-information-symbolic"));
            g.add(&row);
        }
    } else if b.unaccounted > 1 << 20 {
        let row = widgets::size_row(
            "Couldn't look into",
            "Unlock exact sizes to see protected folders, snapshots and hidden storage",
            &human(b.unaccounted as u64),
            None,
        );
        row.add_prefix(&gtk::Image::from_icon_name("system-lock-screen-symbolic"));
        row.set_activatable(true);
        let unlock = cb.unlock.clone();
        row.connect_activated(move |_| unlock());
        widgets::make_nav_row(&row);
        g.add(&row);
    } else if b.unaccounted < -(1 << 20) {
        let row = widgets::size_row(
            "Overcounted",
            "Shared or compressed data counted more than once above; unlock exact sizes to resolve",
            &format!("−{}", human(b.unaccounted.unsigned_abs())),
            None,
        );
        row.add_prefix(&gtk::Image::from_icon_name("dialog-information-symbolic"));
        row.add_suffix(&help::help_button(Term::ExactSizes));
        g.add(&row);
    }

    // Quick link to Folder Explorer
    let browse_row = adw::ActionRow::builder()
        .title("Explore Folders & Biggest Files")
        .subtitle("Visual treemap, sortable folder sizes and biggest/oldest files")
        .use_markup(false)
        .activatable(true)
        .build();
    browse_row.add_prefix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    widgets::make_nav_row(&browse_row);
    let open_folder = cb.open_folder.clone();
    let default_root = default_browse_root();
    browse_row.connect_activated(move |_| open_folder(default_root.clone()));
    g.add(&browse_row);

    Some(g)
}

fn default_browse_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn build_scan_caption(f: &FsReport) -> Option<gtk::Label> {
    let b = f.breakdown.as_ref()?;
    let mut checked = format!("Checked {} files", widgets::fmt_count(b.scan.files));
    match &f.sampled {
        Some(s) => {
            let worst = s.categories.iter().map(|c| c.margin).max().unwrap_or(0);
            checked.push_str(&format!(
                "; exact sizes measured (to within {}) in {:.1}s.",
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
    Some(widgets::label(
        &checked,
        &["dim-label", "caption", "numeric"],
    ))
}

fn build_subvolumes_group(f: &FsReport, cb: &Callbacks) -> Option<adw::PreferencesGroup> {
    let s = f.sampled.as_ref()?;
    let items: Vec<_> = s.subvolumes.iter().filter(|v| v.bytes >= 1 << 20).collect();
    if items.is_empty() {
        return None;
    }
    let g = widgets::group_with_help(
        "Storage Areas (Subvolumes)",
        Some(
            "Btrfs splits the disk into independent areas that share its free space. Snapshots \
             are areas too.",
        ),
        Term::Subvolume,
    );
    for v in items {
        let title = match &v.mounted_at {
            Some(m) => m.display().to_string(),
            None => format!("hidden: {}", v.path.display()),
        };
        let subtitle = if v.mounted_at.is_some() {
            format!("Subvolume ID {}", v.id)
        } else {
            format!("Subvolume ID {} · not mounted as a visible folder", v.id)
        };
        let row = widgets::size_row(
            &title,
            &subtitle,
            &human(v.bytes),
            Some(human(v.exclusive_bytes)),
        );
        if let Some(mount) = &v.mounted_at {
            widgets::make_nav_row(&row);
            let m = mount.clone();
            let open_folder = cb.open_folder.clone();
            row.connect_activated(move |_| open_folder(m.clone()));
        }
        g.add(&row);
    }
    Some(g)
}

fn build_deployments_group(
    deps: &[gigamap_core::ostree::Deployment],
    cb: &Callbacks,
) -> adw::PreferencesGroup {
    let g = widgets::group_with_help(
        "System Versions",
        Some("Read-only copies of the operating system kept on this computer."),
        Term::SystemVersion,
    );
    for d in deps {
        let mut tags = Vec::new();
        if d.booted {
            tags.push("running now");
        }
        if d.staged {
            tags.push("update ready for next restart");
        }
        if d.pinned {
            tags.push("kept permanently (pinned)");
        }
        if !d.booted && !d.staged {
            tags.push("previous version, kept so you can roll back");
        }
        let mut subtitle = tags.join(" · ");
        if !d.layered_packages.is_empty() {
            subtitle.push_str(&format!(" · {} added packages", d.layered_packages.len()));
        }
        let size_str = d
            .size
            .as_ref()
            .map(|sz| human(sz.bytes))
            .unwrap_or_default();
        let frees = d
            .size
            .as_ref()
            .filter(|sz| sz.exclusive_bytes > 0)
            .map(|sz| human(sz.exclusive_bytes));
        let row = widgets::size_row(
            d.version.as_deref().unwrap_or(&d.id),
            &subtitle,
            &size_str,
            frees,
        );
        if d.booted {
            row.add_prefix(&widgets::pill("Active", "pill-accent"));
        } else if d.pinned {
            row.add_prefix(&widgets::pill("Pinned", "pill-muted"));
        }
        widgets::make_nav_row(&row);
        let open_cat = cb.open_category.clone();
        row.connect_activated(move |_| open_cat("os".into()));
        g.add(&row);
    }
    g
}

fn build_other_volumes_group(report: &Report, cb: &Callbacks) -> adw::PreferencesGroup {
    let g = widgets::group(
        "Other Partitions & Drives",
        Some("Separate filesystems on this computer. Click one to browse its folders."),
    );
    for v in &report.other_volumes {
        let pct = if v.size > 0 {
            v.used as f64 * 100.0 / v.size as f64
        } else {
            0.0
        };
        let row = widgets::size_row(
            &v.mount_point.display().to_string(),
            &format!(
                "{} · {:.0}% used · {} free",
                v.fs_type,
                pct,
                human(v.available)
            ),
            &format!("{} of {}", human(v.used), human(v.size)),
            None,
        );
        row.add_prefix(&gtk::Image::from_icon_name("drive-harddisk-symbolic"));
        widgets::make_nav_row(&row);
        let mp = v.mount_point.clone();
        let open_folder = cb.open_folder.clone();
        row.connect_activated(move |_| open_folder(mp.clone()));
        g.add(&row);
    }
    g
}

fn build_unlock_callout(cb: &Callbacks) -> adw::PreferencesGroup {
    let g = widgets::group_with_help(
        "Want Exact Sizes and Snapshots?",
        Some(
            "Unlocking asks for your password once for this session so Gigamap can inspect \
             protected folders, find all btrfs snapshots, and measure how much deleting each \
             item really frees.",
        ),
        Term::ExactSizes,
    );
    let row = adw::ActionRow::builder()
        .title("Unlock Exact Sizes")
        .subtitle("Read-only scan as administrator; nothing is changed")
        .use_markup(false)
        .activatable(true)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("system-lock-screen-symbolic"));
    widgets::make_nav_row(&row);
    let unlock = cb.unlock.clone();
    row.connect_activated(move |_| unlock());
    g.add(&row);
    g
}
