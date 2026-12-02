//! Category drill-down pages: Apps (Flatpak runtimes & shared-by lists),
//! Containers & Docker, Operating System versions, Snapshots, Steam games,
//! Virtual Machines, Developer & Browser caches, Crash dumps, and folder trees.

use std::cmp::Reverse;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gigamap_core::appcaches::CacheKind;
use gigamap_core::containers::ContainerKind;
use gigamap_core::docker;
use gigamap_core::flatpak::{FlatpakRef, RefKind};
use gigamap_core::report::{CategoryUsage, Report, human};
use gigamap_core::scan::FolderUsage;
use gigamap_core::snapshots;
use gigamap_core::vms::ImageFormat;

use crate::help::{self, Term};
use crate::widgets;

#[derive(Clone)]
pub struct Context {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub open_folder: Rc<dyn Fn(PathBuf)>,
    pub open_cleanup: Rc<dyn Fn()>,
    pub unlock: Rc<dyn Fn()>,
    /// Show a page (e.g. one item's details) on top of this one, with the
    /// standard back button.
    #[allow(dead_code)]
    pub push: Rc<dyn Fn(&adw::NavigationPage)>,
}

/// Build an `AdwNavigationPage` for category `id` (e.g. `"flatpak"`, `"os"`,
/// `"containers"`, `"snapshots"`, `"games"`, `"vms"`, `"caches"`, `"home"`…).
pub fn build_page(report: &Report, id: &str, ctx: &Context) -> adw::NavigationPage {
    let usage = find_category(report, id);
    let title = usage
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or_else(|| fallback_title(id));

    let (page, header, body) = widgets::nav_page(title, &format!("cat-{id}"));

    if has_related_suggestions(report, id) {
        let btn = gtk::Button::builder()
            .label("Clean Up…")
            .tooltip_text("Review cleanup suggestions")
            .build();
        btn.add_css_class("suggested-action");
        let open_cleanup = ctx.open_cleanup.clone();
        btn.connect_clicked(move |_| open_cleanup());
        header.pack_end(&btn);
    }

    // Hero summary card for the category.
    body.append(&build_hero(id, title, usage.as_ref(), report));

    // Category-specific rich drill-down sections.
    match id {
        "flatpak" => build_flatpak(&body, report, ctx),
        "flatpak-data" => build_flatpak_data(&body, report, ctx),
        "containers" => build_containers(&body, report, ctx),
        "os" => build_os(&body, report, ctx),
        "snapshots" => build_snapshots(&body, report, ctx),
        "games" => build_games(&body, report, ctx),
        "vms" => build_vms(&body, report, ctx),
        "caches" => build_caches(&body, report, ctx),
        "homebrew" => build_homebrew(&body, report, ctx),
        "logs" => build_logs(&body, report, ctx),
        _ => {}
    }

    // Top folders in this category (clickable -> Folder Explorer).
    let folders = category_folders(report, id);
    if !folders.is_empty() {
        body.append(&build_folders_group(&folders, ctx));
    }

    // Power-user technical details expander.
    if let Some(cat) = &usage {
        body.append(&build_technical_details(cat));
    }

    page
}

fn fallback_title(id: &str) -> &'static str {
    match id {
        "os" => "Operating system",
        "flatpak" => "Apps",
        "flatpak-data" => "App data & settings",
        "containers" => "Containers & Distroboxes",
        "games" => "Games (Steam)",
        "vms" => "Virtual machines",
        "caches" => "Caches & temporary files",
        "homebrew" => "Homebrew",
        "logs" => "System logs & crash reports",
        "snapshots" => "Snapshots & hidden storage",
        "trash" => "Trash",
        "home" => "Your files",
        _ => "Category",
    }
}

fn find_category(report: &Report, id: &str) -> Option<CategoryUsage> {
    let mut matches: Vec<&CategoryUsage> = report
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| b.categories.iter())
        .filter(|c| c.id == id)
        .collect();
    if matches.is_empty() {
        return None;
    }
    let first = matches.remove(0);
    let mut combined = CategoryUsage {
        id: first.id.clone(),
        name: first.name.clone(),
        description: first.description.clone(),
        bytes: first.bytes,
        referenced_bytes: first.referenced_bytes,
        exclusive_bytes: first.exclusive_bytes,
        margin: first.margin,
        files: first.files,
        unreadable_dirs: first.unreadable_dirs,
    };
    for c in matches {
        combined.bytes = combined.bytes.saturating_add(c.bytes);
        combined.referenced_bytes = combined.referenced_bytes.saturating_add(c.referenced_bytes);
        combined.exclusive_bytes = match (combined.exclusive_bytes, c.exclusive_bytes) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
        combined.margin = match (combined.margin, c.margin) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        combined.files = combined.files.saturating_add(c.files);
        combined.unreadable_dirs = combined.unreadable_dirs.saturating_add(c.unreadable_dirs);
    }
    Some(combined)
}

fn category_folders(report: &Report, id: &str) -> Vec<FolderUsage> {
    let mut list: Vec<FolderUsage> = report
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| b.scan.folders.iter())
        .filter(|f| f.category == id && f.bytes >= 1 << 20)
        .cloned()
        .collect();
    list.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    list
}

fn has_related_suggestions(report: &Report, id: &str) -> bool {
    report.suggestions.iter().any(|s| match id {
        "flatpak" => s.kind.starts_with("flatpak-") && s.kind != "flatpak-leftover-data",
        "flatpak-data" => s.kind == "flatpak-leftover-data",
        "containers" => s.kind.starts_with("container-") || s.kind.starts_with("docker-"),
        "os" => s.kind.starts_with("os-"),
        "snapshots" => s.kind == "snapshots",
        "games" => s.kind.starts_with("steam-"),
        "vms" => s.kind.starts_with("vm-"),
        "caches" => {
            s.kind.ends_with("-caches") || (s.kind.starts_with("dev-") && s.kind != "dev-homebrew")
        }
        "homebrew" => s.kind == "dev-homebrew",
        "logs" => s.kind.contains("journal") || s.kind.contains("crash"),
        "trash" => s.kind == "empty-trash",
        _ => false,
    })
}

fn build_hero(id: &str, title: &str, usage: Option<&CategoryUsage>, report: &Report) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("card");
    card.add_css_class("disk-hero");

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    top.append(&widgets::color_dot(widgets::category_rgb(id)));
    top.append(&gtk::Image::from_icon_name(widgets::category_icon(id)));
    let heading = widgets::label(title, &["title-2"]);
    heading.set_hexpand(true);
    top.append(&heading);

    if let Some(term) = category_help_term(id) {
        top.append(&help::help_button(term));
    }
    card.append(&top);

    if let Some(c) = usage {
        if !c.description.is_empty() {
            card.append(&widgets::label(&c.description, &["dim-label"]));
        }
        let metrics = adw::WrapBox::builder()
            .child_spacing(12)
            .line_spacing(4)
            .build();
        let size_lbl = widgets::label(&human(c.bytes), &["title-3", "numeric"]);
        size_lbl.set_wrap(false);
        metrics.append(&size_lbl);

        if let Some(excl) = c.exclusive_bytes {
            let frees = widgets::label(
                &format!("frees {} if removed", human(excl)),
                &["numeric", "dim-label"],
            );
            frees.set_wrap(false);
            metrics.append(&frees);
        }
        if c.files > 0 {
            let files = widgets::label(
                &format!("{} files", widgets::fmt_count(c.files)),
                &["numeric", "dim-label"],
            );
            files.set_wrap(false);
            metrics.append(&files);
        }
        card.append(&metrics);

        if c.unreadable_dirs > 0 && !report.privileged {
            let note = widgets::label(
                &format!(
                    "{} protected folders couldn't be opened without administrator access.",
                    c.unreadable_dirs
                ),
                &["caption", "dim-label"],
            );
            card.append(&note);
        }
    } else if id == "snapshots" {
        card.append(&widgets::label(snapshots::EXPLAIN, &["dim-label"]));
    }

    card
}

fn category_help_term(id: &str) -> Option<Term> {
    match id {
        "flatpak" => Some(Term::Runtime),
        "containers" => Some(Term::Container),
        "os" => Some(Term::SystemVersion),
        "snapshots" => Some(Term::Snapshot),
        "games" => Some(Term::ShaderCache),
        "vms" => Some(Term::SparseDisk),
        "logs" => Some(Term::CrashDump),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Flatpak (Apps + Runtimes with shared-by drill-down)
// ---------------------------------------------------------------------------

fn build_flatpak(body: &gtk::Box, report: &Report, ctx: &Context) {
    let Some(fp) = &report.flatpak else {
        body.append(&empty_notice("No Flatpak installations found."));
        return;
    };

    let mut runtimes: Vec<(&str, &FlatpakRef)> = Vec::new();
    let mut apps: Vec<(&str, &FlatpakRef)> = Vec::new();
    for inst in &fp.installations {
        for r in &inst.refs {
            match r.kind {
                RefKind::Runtime => runtimes.push((&inst.name, r)),
                RefKind::App => apps.push((&inst.name, r)),
            }
        }
    }
    runtimes.sort_by_key(|a| Reverse(a.1.bytes));
    apps.sort_by_key(|a| Reverse(a.1.bytes));

    if !runtimes.is_empty() {
        let rt_bytes: u64 = runtimes.iter().map(|(_, r)| r.bytes).sum();
        let g = widgets::group_with_help(
            &format!(
                "Shared Runtimes & Developer Kits ({}, {})",
                runtimes.len(),
                human(rt_bytes)
            ),
            Some(
                "Shared building blocks that apps rely on. Expand any runtime to see which apps \
                 share it.",
            ),
            Term::Runtime,
        );

        for (inst_name, r) in runtimes.iter().take(40) {
            let app_word = |n: usize| {
                if n == 1 {
                    "1 app".to_string()
                } else {
                    format!("{n} apps")
                }
            };
            let status = if r.is_sdk_only() {
                "Developer kit (SDK) — not needed to run apps".to_string()
            } else if r.is_unused() && r.pinned {
                "Unused right now, but kept on purpose (pinned)".to_string()
            } else if r.is_unused() {
                "Unused — no installed app needs this anymore".to_string()
            } else if let Some(parent) = &r.extension_of {
                format!(
                    "Extension of {parent} · used by {}",
                    app_word(r.used_by.len())
                )
            } else {
                format!("Shared by {}", app_word(r.used_by.len()))
            };

            let exp = adw::ExpanderRow::builder()
                .title(format!("{} / {}", r.id, r.branch))
                .subtitle(format!("{inst_name} · {status}"))
                .use_markup(false)
                .build();

            if r.is_sdk_only() {
                exp.add_prefix(&widgets::pill("SDK", "pill-caution"));
            } else if r.is_unused() && !r.pinned {
                exp.add_prefix(&widgets::pill("Unused", "pill-safe"));
            } else if r.is_unused() && r.pinned {
                exp.add_prefix(&widgets::pill("Pinned", "pill-muted"));
            }

            let sizes = gtk::Box::new(gtk::Orientation::Vertical, 0);
            sizes.set_valign(gtk::Align::Center);
            let s = widgets::label(&human(r.bytes), &["numeric"]);
            s.set_xalign(1.0);
            s.set_wrap(false);
            sizes.append(&s);
            if r.exclusive_bytes > 0 && r.exclusive_bytes != r.bytes {
                let f = widgets::label(
                    &format!("frees {}", human(r.exclusive_bytes)),
                    &["numeric", "dim-label", "caption"],
                );
                f.set_xalign(1.0);
                f.set_wrap(false);
                sizes.append(&f);
            }
            exp.add_suffix(&sizes);

            // Expanded: which apps share this runtime!
            if !r.used_by.is_empty() {
                let apps_list: Vec<&str> = r.used_by.iter().map(String::as_str).collect();
                let row = adw::ActionRow::builder()
                    .title(format!("Used by {}", app_word(apps_list.len())))
                    .subtitle(apps_list.join(", "))
                    .use_markup(false)
                    .build();
                exp.add_row(&row);
            }
            if !r.sdk_for.is_empty() {
                let list: Vec<&str> = r.sdk_for.iter().map(String::as_str).collect();
                let row = adw::ActionRow::builder()
                    .title("Listed as developer kit by")
                    .subtitle(list.join(", "))
                    .use_markup(false)
                    .build();
                row.add_suffix(&help::help_button(Term::Sdk));
                exp.add_row(&row);
            }
            let meta = adw::ActionRow::builder()
                .title("Full reference")
                .subtitle(format!(
                    "{} · {} ({} exclusive)",
                    r.full_ref(),
                    widgets::exact_bytes(r.bytes),
                    human(r.exclusive_bytes)
                ))
                .use_markup(false)
                .build();
            if r.pinned {
                meta.add_suffix(&help::help_button(Term::Pinned));
            }
            exp.add_row(&meta);

            g.add(&exp);
        }
        body.append(&g);
    }

    if !apps.is_empty() {
        let app_bytes: u64 = apps.iter().map(|(_, a)| a.bytes).sum();
        let g = widgets::group(
            &format!("Installed Apps ({}, {})", apps.len(), human(app_bytes)),
            Some(
                "Largest first. Runtime sizes are counted separately above so they aren't double-counted.",
            ),
        );
        for (inst_name, a) in apps.iter().take(60) {
            let mut sub = format!("{inst_name} · {}", a.branch);
            if let Some(rt) = &a.runtime {
                sub.push_str(&format!(" · uses {rt}"));
            }
            let frees = (a.exclusive_bytes > 0 && a.exclusive_bytes != a.bytes)
                .then(|| human(a.exclusive_bytes));
            let row = widgets::size_row(&a.id, &sub, &human(a.bytes), frees);
            g.add(&row);
        }
        body.append(&g);
    }

    if !fp.leftover_data.is_empty() {
        build_leftover_app_data(body, &fp.leftover_data, ctx);
    }
}

fn build_flatpak_data(body: &gtk::Box, report: &Report, ctx: &Context) {
    if let Some(fp) = &report.flatpak
        && !fp.leftover_data.is_empty()
    {
        build_leftover_app_data(body, &fp.leftover_data, ctx);
    }
}

fn build_leftover_app_data(
    body: &gtk::Box,
    leftovers: &[gigamap_core::flatpak::LeftoverData],
    ctx: &Context,
) {
    let total: u64 = leftovers.iter().map(|l| l.bytes).sum();
    let g = widgets::group_with_help(
        &format!(
            "Leftover Data from Uninstalled Apps ({}, {})",
            leftovers.len(),
            human(total)
        ),
        Some(
            "Settings and files left in ~/.var/app after removing apps. Cleaning moves them to \
             the Trash so you can restore them.",
        ),
        Term::TrashVsDelete,
    );
    let mut sorted: Vec<_> = leftovers.iter().collect();
    sorted.sort_by_key(|a| Reverse(a.bytes));
    for l in sorted.into_iter().take(40) {
        let row = widgets::size_row(
            &l.app_id,
            &format!("{} · {}", l.user, l.path.display()),
            &human(l.bytes),
            None,
        );
        row.add_suffix(&widgets::open_files_button(
            &ctx.window,
            &ctx.toasts,
            &l.path,
        ));
        row.add_suffix(&widgets::copy_path_button(&ctx.toasts, &l.path));
        widgets::make_nav_row(&row);
        let p = l.path.clone();
        let open = ctx.open_folder.clone();
        row.connect_activated(move |_| open(p.clone()));
        g.add(&row);
    }
    body.append(&g);
}

// ---------------------------------------------------------------------------
// Containers (Podman / Distrobox / Toolbox + Docker)
// ---------------------------------------------------------------------------

fn build_containers(body: &gtk::Box, report: &Report, ctx: &Context) {
    let mut any = false;

    if let Some(c_rep) = &report.containers {
        for store in &c_rep.stores {
            if store.bytes == 0 && store.containers.is_empty() && store.images.is_empty() {
                continue;
            }
            any = true;
            let owner_label = if store.owner == "root" {
                "System Podman store"
            } else {
                store.owner.as_str()
            };
            let mut desc = format!("{} · {}", store.path.display(), human(store.bytes));
            if !store.complete {
                desc.push_str(" · some folders need exact sizes unlocked");
            }

            if !store.containers.is_empty() {
                let g = widgets::group_with_help(
                    &format!("Containers — {owner_label} ({})", store.containers.len()),
                    Some(&desc),
                    Term::Container,
                );
                let mut cs: Vec<_> = store.containers.iter().collect();
                cs.sort_by_key(|a| Reverse(a.bytes));
                for c in cs {
                    let kind_pill = match c.kind {
                        ContainerKind::Distrobox => widgets::pill("Distrobox", "pill-accent"),
                        ContainerKind::Toolbox => widgets::pill("Toolbox", "pill-accent"),
                        ContainerKind::Plain => widgets::pill("Podman", "pill-muted"),
                    };
                    let sub = match &c.image {
                        Some(img) => format!("Image: {img}"),
                        None => format!("ID: {}", &c.id[..c.id.len().min(12)]),
                    };
                    let row = widgets::size_row(&c.name, &sub, &human(c.bytes), None);
                    row.add_prefix(&kind_pill);
                    g.add(&row);
                }
                body.append(&g);
            }

            if !store.images.is_empty() {
                let g = widgets::group_with_help(
                    &format!("Container Images — {owner_label} ({})", store.images.len()),
                    Some(
                        "Base templates containers are built from. “Frees” is the space unique to each image.",
                    ),
                    Term::ContainerImage,
                );
                let mut imgs: Vec<_> = store.images.iter().collect();
                imgs.sort_by_key(|a| Reverse(a.bytes));
                for img in imgs.into_iter().take(40) {
                    let sub = if img.used_by.is_empty() {
                        "Unused — no container needs this image".to_string()
                    } else {
                        format!("Used by: {}", img.used_by.join(", "))
                    };
                    let frees = (img.unique_bytes > 0).then(|| human(img.unique_bytes));
                    let row =
                        widgets::size_row(&img.display_name(), &sub, &human(img.bytes), frees);
                    if img.used_by.is_empty() {
                        row.add_prefix(&widgets::pill("Unused", "pill-safe"));
                    }
                    g.add(&row);
                }
                body.append(&g);
            }
        }
    }

    if let Some(stores) = &report.docker {
        for store in stores {
            if store.bytes == 0
                && store.containers.is_empty()
                && store.images.is_empty()
                && store.volumes.is_empty()
            {
                continue;
            }
            any = true;
            let label = if store.owner == "root" {
                "Docker (system)".to_string()
            } else {
                format!("Docker ({})", store.owner)
            };
            let src = match store.source {
                docker::Source::Disk => "read from disk",
                docker::Source::Daemon => "read from Docker daemon",
                docker::Source::FolderOnly => "folder size only (unlock exact sizes for details)",
            };
            let g = widgets::group_with_help(
                &format!("{label} — {}", human(store.bytes)),
                Some(&format!("{} · {src}", store.path.display())),
                Term::Container,
            );
            for c in &store.containers {
                let sub = match &c.image {
                    Some(img) => format!("Container · image: {img}"),
                    None => "Container".to_string(),
                };
                let row = widgets::size_row(&c.name, &sub, &human(c.bytes), None);
                row.add_prefix(&widgets::pill("Docker", "pill-accent"));
                g.add(&row);
            }
            for img in &store.images {
                let sub = if img.used_by.is_empty() {
                    "Unused Docker image".to_string()
                } else {
                    format!("Image used by: {}", img.used_by.join(", "))
                };
                let frees = (img.unique_bytes > 0).then(|| human(img.unique_bytes));
                let row = widgets::size_row(&img.display_name(), &sub, &human(img.bytes), frees);
                if img.used_by.is_empty() {
                    row.add_prefix(&widgets::pill("Unused", "pill-safe"));
                }
                g.add(&row);
            }
            for vol in &store.volumes {
                let sub = if vol.used_by.is_empty() {
                    "Docker volume (not attached to any container)".to_string()
                } else {
                    format!("Docker volume used by: {}", vol.used_by.join(", "))
                };
                let row = widgets::size_row(&vol.name, &sub, &human(vol.bytes), None);
                row.add_suffix(&help::help_button(Term::DockerVolume));
                g.add(&row);
            }
            if store.build_cache_bytes >= 1 << 20 {
                let row = widgets::size_row(
                    "Docker build cache",
                    "Temporary layers kept to speed up future image builds",
                    &human(store.build_cache_bytes),
                    None,
                );
                row.add_suffix(&help::help_button(Term::BuildCache));
                g.add(&row);
            }
            if !store.complete && !report.privileged {
                let row = adw::ActionRow::builder()
                    .title("Unlock Exact Sizes for Full Docker Details")
                    .subtitle("System Docker storage needs administrator access to inspect")
                    .use_markup(false)
                    .activatable(true)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("system-lock-screen-symbolic"));
                widgets::make_nav_row(&row);
                let unlock = ctx.unlock.clone();
                row.connect_activated(move |_| unlock());
                g.add(&row);
            }
            body.append(&g);
        }
    }

    if !any {
        body.append(&empty_notice(
            "No Podman, Distrobox, Toolbox or Docker containers were found.",
        ));
    }
}

// ---------------------------------------------------------------------------
// Operating System (OSTree deployments, layered packages, holders, /boot)
// ---------------------------------------------------------------------------

fn build_os(body: &gtk::Box, report: &Report, ctx: &Context) {
    if let Some(deps) = &report.deployments {
        let g = widgets::group_with_help(
            &format!("System Versions ({})", deps.len()),
            Some(
                "Complete, read-only copies of the operating system. Identical files are stored \
                 once; “frees” is what removing only that version gives back.",
            ),
            Term::SystemVersion,
        );

        for d in deps {
            let mut tags = Vec::new();
            if d.booted {
                tags.push("running now".to_string());
            }
            if d.staged {
                tags.push("update ready for next restart".to_string());
            }
            if d.pinned {
                tags.push("pinned (kept permanently)".to_string());
            }
            if !d.booted && !d.staged {
                tags.push("previous version (rollback)".to_string());
            }
            if let Some(ts) = d.timestamp.and_then(widgets::format_date) {
                tags.push(ts);
            }

            let exp = adw::ExpanderRow::builder()
                .title(d.version.as_deref().unwrap_or(&d.id))
                .subtitle(tags.join(" · "))
                .use_markup(false)
                .build();

            if d.booted {
                exp.add_prefix(&widgets::pill("Active", "pill-accent"));
            } else if d.staged {
                exp.add_prefix(&widgets::pill("Staged", "pill-safe"));
            } else if d.pinned {
                exp.add_prefix(&widgets::pill("Pinned", "pill-muted"));
            }

            if let Some(sz) = &d.size {
                let sizes = gtk::Box::new(gtk::Orientation::Vertical, 0);
                sizes.set_valign(gtk::Align::Center);
                let s = widgets::label(&human(sz.bytes), &["numeric"]);
                s.set_xalign(1.0);
                s.set_wrap(false);
                sizes.append(&s);
                if sz.exclusive_bytes > 0 {
                    let f = widgets::label(
                        &format!("frees {}", human(sz.exclusive_bytes)),
                        &["numeric", "dim-label", "caption"],
                    );
                    f.set_xalign(1.0);
                    f.set_wrap(false);
                    sizes.append(&f);
                }
                exp.add_suffix(&sizes);
            }

            if let Some(img) = &d.image {
                let row = adw::ActionRow::builder()
                    .title("Image")
                    .subtitle(img)
                    .use_markup(false)
                    .build();
                exp.add_row(&row);
            }
            if !d.layered_packages.is_empty() {
                let row = adw::ActionRow::builder()
                    .title(format!(
                        "{} added packages (layered)",
                        d.layered_packages.len()
                    ))
                    .subtitle(d.layered_packages.join(", "))
                    .use_markup(false)
                    .build();
                row.add_suffix(&help::help_button(Term::LayeredPackages));
                exp.add_row(&row);
            }
            if let Some(sz) = &d.size {
                if sz.local_bytes > 0 {
                    exp.add_row(&widgets::size_row(
                        "Local config & files (/etc)",
                        "Changes specific to this version",
                        &human(sz.local_bytes),
                        None,
                    ));
                }
                if let Some(boot) = sz.boot_bytes {
                    let sub = if sz.boot_shared {
                        "Kernel and initramfs on /boot (shared with another version)"
                    } else {
                        "Kernel and initramfs on /boot (unique to this version)"
                    };
                    exp.add_row(&widgets::size_row("Boot files", sub, &human(boot), None));
                }
            }
            let id_row = adw::ActionRow::builder()
                .title("Commit checksum")
                .subtitle(&d.checksum)
                .use_markup(false)
                .build();
            exp.add_row(&id_row);

            g.add(&exp);
        }
        body.append(&g);
    }

    if let Some(os) = &report.os_storage {
        let g = widgets::group(
            "Operating System Repository",
            Some("Where ostree stores every version's files and update metadata."),
        );
        g.add(&widgets::size_row(
            "Shared OS repository",
            "/sysroot/ostree/repo",
            &human(os.repo_bytes),
            None,
        ));
        if os.update_cache_bytes >= 1 << 20 {
            g.add(&widgets::size_row(
                "Update package cache",
                "Downloaded package lists from rpm-ostree (safe to clear)",
                &human(os.update_cache_bytes),
                None,
            ));
        }
        if os.unused_bytes >= 1 << 20 {
            g.add(&widgets::size_row(
                "Unreferenced objects",
                "Leftover objects in the OS store not held by any version",
                &human(os.unused_bytes),
                None,
            ));
        }
        for h in &os.holders {
            let row = widgets::size_row(
                &h.reference,
                &h.what,
                &human(h.exclusive_bytes),
                Some(human(h.exclusive_bytes)),
            );
            if h.leftover {
                row.add_prefix(&widgets::pill("Leftover", "pill-caution"));
            }
            g.add(&row);
        }
        if let Some(err) = &os.error {
            let row = adw::ActionRow::builder()
                .title("Repository note")
                .subtitle(err)
                .use_markup(false)
                .build();
            g.add(&row);
        }
        body.append(&g);
    }

    if let Some(boot) = report
        .other_volumes
        .iter()
        .find(|v| v.mount_point.to_str() == Some("/boot"))
    {
        let pct = if boot.size > 0 {
            boot.used as f64 * 100.0 / boot.size as f64
        } else {
            0.0
        };
        let g = widgets::group(
            "Boot Partition (/boot)",
            Some("Holds Linux kernels for each system version. If it fills up, OS updates fail."),
        );
        let row = widgets::size_row(
            "/boot",
            &format!(
                "{} · {:.0}% full · {} free",
                boot.fs_type,
                pct,
                human(boot.available)
            ),
            &format!("{} of {}", human(boot.used), human(boot.size)),
            None,
        );
        widgets::make_nav_row(&row);
        let mp = boot.mount_point.clone();
        let open = ctx.open_folder.clone();
        row.connect_activated(move |_| open(mp.clone()));
        g.add(&row);
        body.append(&g);
    }
}

// ---------------------------------------------------------------------------
// Snapshots & Hidden Storage (Subvolumes)
// ---------------------------------------------------------------------------

fn build_snapshots(body: &gtk::Box, report: &Report, ctx: &Context) {
    let mut total_snaps = 0usize;

    for fs in &report.filesystems {
        if let Some(list) = &fs.snapshots {
            if let Some(note) = &list.note {
                let g = widgets::group("Snapshot Access", None);
                let row = adw::ActionRow::builder()
                    .title(widgets::gui_text(note))
                    .subtitle(if !report.privileged {
                        "Click to unlock exact sizes and list all btrfs snapshots"
                    } else {
                        ""
                    })
                    .use_markup(false)
                    .activatable(!report.privileged)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("system-lock-screen-symbolic"));
                if !report.privileged {
                    widgets::make_nav_row(&row);
                    let unlock = ctx.unlock.clone();
                    row.connect_activated(move |_| unlock());
                }
                g.add(&row);
                body.append(&g);
            }

            if !list.snapshots.is_empty() {
                total_snaps += list.snapshots.len();
                let g = widgets::group_with_help(
                    &format!("Snapshots on “{}” ({})", fs.name(), list.snapshots.len()),
                    Some("Expand a snapshot for its ID, UUID and path."),
                    Term::Snapshot,
                );
                for s in &list.snapshots {
                    let mut sub_parts = Vec::new();
                    if let Some(ts) = s.created.and_then(widgets::format_date) {
                        sub_parts.push(ts);
                    }
                    if !s.description.is_empty() {
                        sub_parts.push(s.description.clone());
                    }
                    if let Some(of) = &s.of {
                        sub_parts.push(format!("copy of {}", of.display()));
                    }
                    if let Some(reason) = &s.in_use {
                        sub_parts.push(format!("In use: {reason}"));
                    }

                    let exp = adw::ExpanderRow::builder()
                        .title(format!("{} (ID {})", s.tool.label(), s.id))
                        .subtitle(sub_parts.join(" · "))
                        .use_markup(false)
                        .build();

                    if s.in_use.is_some() {
                        exp.add_prefix(&widgets::pill("In use", "pill-caution"));
                    } else if s.read_only {
                        exp.add_prefix(&widgets::pill("Read-only", "pill-muted"));
                    }

                    if s.bytes.is_some() || s.exclusive_bytes.is_some() {
                        let sizes = gtk::Box::new(gtk::Orientation::Vertical, 0);
                        sizes.set_valign(gtk::Align::Center);
                        if let Some(b) = s.bytes {
                            let l = widgets::label(&human(b), &["numeric"]);
                            l.set_xalign(1.0);
                            l.set_wrap(false);
                            sizes.append(&l);
                        }
                        if let Some(ex) = s.exclusive_bytes {
                            let l = widgets::label(
                                &format!("frees {}", human(ex)),
                                &["numeric", "dim-label", "caption"],
                            );
                            l.set_xalign(1.0);
                            l.set_wrap(false);
                            sizes.append(&l);
                        }
                        exp.add_suffix(&sizes);
                    }

                    exp.add_row(
                        &adw::ActionRow::builder()
                            .title("Subvolume path")
                            .subtitle(s.path.display().to_string())
                            .use_markup(false)
                            .build(),
                    );
                    if !s.uuid.is_empty() {
                        exp.add_row(
                            &adw::ActionRow::builder()
                                .title("UUID")
                                .subtitle(&s.uuid)
                                .use_markup(false)
                                .build(),
                        );
                    }
                    if let Some(vis) = &s.visible_at {
                        let vrow = adw::ActionRow::builder()
                            .title("Visible folder")
                            .subtitle(vis.display().to_string())
                            .use_markup(false)
                            .activatable(true)
                            .build();
                        vrow.add_suffix(&widgets::open_files_button(&ctx.window, &ctx.toasts, vis));
                        widgets::make_nav_row(&vrow);
                        let p = vis.clone();
                        let open = ctx.open_folder.clone();
                        vrow.connect_activated(move |_| open(p.clone()));
                        exp.add_row(&vrow);
                    }
                    g.add(&exp);
                }
                body.append(&g);
            }
        }

        if let Some(sampled) = &fs.sampled {
            let subvols: Vec<_> = sampled
                .subvolumes
                .iter()
                .filter(|v| v.bytes >= 1 << 20)
                .collect();
            if !subvols.is_empty() {
                let g = widgets::group_with_help(
                    &format!("Storage Areas on “{}”", fs.name()),
                    Some("Every btrfs subvolume holding data on this disk."),
                    Term::Subvolume,
                );
                for v in subvols {
                    let title = match &v.mounted_at {
                        Some(m) => m.display().to_string(),
                        None => format!("hidden: {}", v.path.display()),
                    };
                    let row = widgets::size_row(
                        &title,
                        &format!("Subvolume ID {}", v.id),
                        &human(v.bytes),
                        Some(human(v.exclusive_bytes)),
                    );
                    if let Some(mp) = &v.mounted_at {
                        widgets::make_nav_row(&row);
                        let p = mp.clone();
                        let open = ctx.open_folder.clone();
                        row.connect_activated(move |_| open(p.clone()));
                    }
                    g.add(&row);
                }
                body.append(&g);
            }
        }
    }

    if total_snaps == 0 && report.privileged {
        body.append(&empty_notice("No btrfs snapshots found on your disks."));
    }
}

// ---------------------------------------------------------------------------
// Games (Steam libraries, per-game sizes, shader caches, Proton prefixes)
// ---------------------------------------------------------------------------

fn build_games(body: &gtk::Box, report: &Report, ctx: &Context) {
    let Some(steam) = &report.steam else {
        return;
    };
    if steam.installs.is_empty() {
        return;
    }

    for install in &steam.installs {
        let mut subtitle = format!("User: {} · {}", install.user, install.root.display());
        if install.flatpak {
            subtitle.push_str(" · Flatpak");
        }
        if install.running {
            subtitle.push_str(" · Steam is running (close it before clearing shader caches)");
        }

        for lib in &install.libraries {
            let mut games: Vec<_> = lib.games.iter().collect();
            games.sort_by_key(|a| Reverse(a.bytes));

            let g = widgets::group(
                &format!("Steam Library — {}", lib.path.display()),
                Some(&subtitle),
            );
            if !lib.available {
                g.add(
                    &adw::ActionRow::builder()
                        .title("Library drive not currently connected")
                        .subtitle("Connect this drive to measure its games")
                        .use_markup(false)
                        .build(),
                );
                body.append(&g);
                continue;
            }

            for game in games {
                let mut sub = format!("App ID {}", game.appid);
                if game.workshop_bytes >= 1 << 20 {
                    sub.push_str(&format!(" · Workshop: {}", human(game.workshop_bytes)));
                }
                if let Some(lp) = game
                    .last_played
                    .and_then(|t| widgets::format_date(t as i64))
                {
                    sub.push_str(&format!(" · last played {lp}"));
                }
                let row = widgets::size_row(&game.name, &sub, &human(game.bytes), None);
                row.add_suffix(&widgets::open_files_button(
                    &ctx.window,
                    &ctx.toasts,
                    &game.install_dir,
                ));
                widgets::make_nav_row(&row);
                let p = game.install_dir.clone();
                let open = ctx.open_folder.clone();
                row.connect_activated(move |_| open(p.clone()));
                g.add(&row);
            }
            body.append(&g);

            if !lib.shader_caches.is_empty() {
                let sc_total: u64 = lib.shader_caches.iter().map(|s| s.bytes).sum();
                let sg = widgets::group_with_help(
                    &format!("Steam Shader Caches ({})", human(sc_total)),
                    Some(
                        "Pre-compiled graphics shaders. Safe to clear; Steam rebuilds them when needed.",
                    ),
                    Term::ShaderCache,
                );
                let mut scs: Vec<_> = lib.shader_caches.iter().collect();
                scs.sort_by_key(|a| Reverse(a.bytes));
                for sc in scs.into_iter().take(20) {
                    if sc.bytes < 1 << 20 {
                        continue;
                    }
                    let name = sc.game.as_deref().unwrap_or(&sc.appid);
                    let row = widgets::size_row(
                        name,
                        &format!("App ID {} · {}", sc.appid, sc.path.display()),
                        &human(sc.bytes),
                        None,
                    );
                    row.add_suffix(&widgets::open_files_button(
                        &ctx.window,
                        &ctx.toasts,
                        &sc.path,
                    ));
                    sg.add(&row);
                }
                body.append(&sg);
            }

            let big_prefixes: Vec<_> = lib
                .prefixes
                .iter()
                .filter(|p| p.bytes >= 10 << 20)
                .collect();
            if !big_prefixes.is_empty() {
                let pg = widgets::group(
                    "Proton Compatibility Prefixes",
                    Some(
                        "Windows environment folders (saves, configs, DirectX runtime) kept per game.",
                    ),
                );
                for pr in big_prefixes.into_iter().take(20) {
                    let name = pr.game.as_deref().unwrap_or(&pr.appid);
                    let row = widgets::size_row(
                        name,
                        &format!("App ID {} · {}", pr.appid, pr.path.display()),
                        &human(pr.bytes),
                        None,
                    );
                    row.add_suffix(&widgets::open_files_button(
                        &ctx.window,
                        &ctx.toasts,
                        &pr.path,
                    ));
                    pg.add(&row);
                }
                body.append(&pg);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Virtual Machines (VMs + Sparse Disk Images)
// ---------------------------------------------------------------------------

fn build_vms(body: &gtk::Box, report: &Report, ctx: &Context) {
    let Some(vm_rep) = &report.vms else {
        return;
    };

    if !vm_rep.vms.is_empty() {
        let g = widgets::group(
            &format!("Virtual Machines ({})", vm_rep.vms.len()),
            Some("Configured VMs found in Libvirt, GNOME Boxes, VirtualBox or Quickemu."),
        );
        for vm in &vm_rep.vms {
            let disks = if vm.disks.is_empty() {
                "No disk images attached".to_string()
            } else {
                format!("{} disk(s)", vm.disks.len())
            };
            let row = adw::ActionRow::builder()
                .title(&vm.name)
                .subtitle(format!("{} · {} · {disks}", vm.tool.name(), vm.owner))
                .use_markup(false)
                .build();
            row.add_prefix(&widgets::pill(vm.tool.name(), "pill-muted"));
            g.add(&row);
        }
        body.append(&g);
    }

    if !vm_rep.images.is_empty() {
        let g = widgets::group_with_help(
            &format!("Disk Images ({})", vm_rep.images.len()),
            Some(
                "Shows real space used on disk. Sparse virtual disks often have a much larger \
                 virtual capacity than what they actually occupy.",
            ),
            Term::SparseDisk,
        );
        let mut imgs: Vec<_> = vm_rep.images.iter().collect();
        imgs.sort_by_key(|a| Reverse(a.bytes));
        for img in imgs {
            let fname = img
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| img.path.display().to_string());
            let fmt_str = match img.format {
                ImageFormat::Qcow2 => "qcow2",
                ImageFormat::Raw => "raw",
                ImageFormat::Vdi => "VDI",
                ImageFormat::Vmdk => "VMDK",
                ImageFormat::Vhd => "VHD",
                ImageFormat::Vhdx => "VHDX",
                ImageFormat::Iso => "ISO",
            };
            let mut sub_parts = vec![format!("{fmt_str} · {}", img.path.display())];
            if img.apparent_bytes > img.bytes + (1 << 20) {
                sub_parts.push(format!("apparent {}", human(img.apparent_bytes)));
            }
            if let Some(virt) = img.virtual_bytes {
                sub_parts.push(format!("virtual size {}", human(virt)));
            }
            if !img.used_by.is_empty() {
                sub_parts.push(format!("used by {}", img.used_by.join(", ")));
            } else if img.unused() {
                sub_parts.push("unused by any known VM".to_string());
            }
            if let Some(bf) = &img.backing_file {
                sub_parts.push(format!("backing file: {}", bf.display()));
            }
            let row = widgets::size_row(&fname, &sub_parts.join(" · "), &human(img.bytes), None);
            if img.unused() {
                row.add_prefix(&widgets::pill("Unused", "pill-caution"));
            }
            if let Some(parent) = img.path.parent() {
                row.add_suffix(&widgets::open_files_button(
                    &ctx.window,
                    &ctx.toasts,
                    parent,
                ));
            }
            row.add_suffix(&widgets::copy_path_button(&ctx.toasts, &img.path));
            g.add(&row);
        }
        body.append(&g);
    }
}

// ---------------------------------------------------------------------------
// Developer & Browser Caches + Homebrew + Crash Dumps
// ---------------------------------------------------------------------------

fn build_caches(body: &gtk::Box, report: &Report, ctx: &Context) {
    if let Some(ac) = &report.app_caches
        && !ac.caches.is_empty()
    {
        let total: u64 = ac.caches.iter().map(|c| c.bytes).sum();
        let g = widgets::group(
            &format!("Browser Caches & Thumbnails ({})", human(total)),
            Some("Temporary cached web pages and image previews. Safe to clear."),
        );
        let mut list: Vec<_> = ac.caches.iter().collect();
        list.sort_by_key(|a| Reverse(a.bytes));
        for c in list {
            let kind = match c.kind {
                CacheKind::Browser => "Web browser",
                CacheKind::Thumbnails => "Thumbnails",
            };
            let mut sub = format!("{kind} · {} · {}", c.user, c.path.display());
            if c.running {
                sub.push_str(" · currently open (close before clearing)");
            }
            let row = widgets::size_row(&c.name, &sub, &human(c.bytes), None);
            if c.running {
                row.add_prefix(&widgets::pill("Running", "pill-caution"));
            }
            row.add_suffix(&widgets::open_files_button(
                &ctx.window,
                &ctx.toasts,
                &c.path,
            ));
            row.add_suffix(&widgets::copy_path_button(&ctx.toasts, &c.path));
            g.add(&row);
        }
        body.append(&g);
    }

    if let Some(dc) = &report.dev_caches {
        let non_brew: Vec<_> = dc
            .caches
            .iter()
            .filter(|c| c.tool.id() != "homebrew")
            .collect();
        if !non_brew.is_empty() {
            build_dev_cache_group(body, "Developer Tool Caches", &non_brew, ctx);
        }
    }
}

fn build_homebrew(body: &gtk::Box, report: &Report, ctx: &Context) {
    if let Some(dc) = &report.dev_caches {
        let brew: Vec<_> = dc
            .caches
            .iter()
            .filter(|c| c.tool.id() == "homebrew")
            .collect();
        if !brew.is_empty() {
            build_dev_cache_group(body, "Homebrew Caches", &brew, ctx);
        }
    }
}

fn build_dev_cache_group(
    body: &gtk::Box,
    title: &str,
    caches: &[&gigamap_core::devcaches::DevCache],
    ctx: &Context,
) {
    let total: u64 = caches.iter().map(|c| c.bytes).sum();
    let g = widgets::group(
        &format!("{title} ({})", human(total)),
        Some("Package downloads and build caches that developer tools recreate automatically."),
    );
    let mut sorted: Vec<_> = caches.to_vec();
    sorted.sort_by_key(|a| Reverse(a.bytes));
    for c in sorted {
        let exp = adw::ExpanderRow::builder()
            .title(c.tool.name())
            .subtitle(format!(
                "{} · {} files · {}",
                c.user,
                widgets::fmt_count(c.files),
                c.tool.detail()
            ))
            .use_markup(false)
            .build();
        let s = widgets::label(&human(c.bytes), &["numeric"]);
        s.set_valign(gtk::Align::Center);
        s.set_wrap(false);
        exp.add_suffix(&s);

        for p in &c.paths {
            let row = adw::ActionRow::builder()
                .title(p.display().to_string())
                .use_markup(false)
                .activatable(true)
                .build();
            row.add_suffix(&widgets::open_files_button(&ctx.window, &ctx.toasts, p));
            row.add_suffix(&widgets::copy_path_button(&ctx.toasts, p));
            widgets::make_nav_row(&row);
            let pb = p.clone();
            let open = ctx.open_folder.clone();
            row.connect_activated(move |_| open(pb.clone()));
            exp.add_row(&row);
        }
        g.add(&exp);
    }
    body.append(&g);
}

fn build_logs(body: &gtk::Box, report: &Report, _ctx: &Context) {
    if let Some(cd) = &report.crash_dumps
        && !cd.dumps.is_empty()
    {
        let total: u64 = cd.dumps.iter().map(|d| d.bytes).sum();
        let g = widgets::group_with_help(
            &format!("Crash Dumps ({}, {})", cd.dumps.len(), human(total)),
            Some("Saved memory snapshots from past program crashes in /var/lib/systemd/coredump."),
            Term::CrashDump,
        );
        let mut list: Vec<_> = cd.dumps.iter().collect();
        list.sort_by_key(|a| Reverse(a.bytes));
        for d in list.into_iter().take(40) {
            let mut sub = format!("User: {}", d.user);
            if let Some(ts) = widgets::format_date(d.time as i64) {
                sub.push_str(&format!(" · {ts}"));
            }
            sub.push_str(&format!(" · {}", d.file));
            g.add(&widgets::size_row(&d.program, &sub, &human(d.bytes), None));
        }
        body.append(&g);
    }
}

// ---------------------------------------------------------------------------
// Folder Tree & Technical Details (shared across all categories)
// ---------------------------------------------------------------------------

fn build_folders_group(folders: &[FolderUsage], ctx: &Context) -> adw::PreferencesGroup {
    let g = widgets::group(
        &format!("Top Folders ({})", folders.len()),
        Some("Click any folder to explore its contents with a treemap and sortable list."),
    );
    for f in folders.iter().take(30) {
        let mut sub = format!("{} files", widgets::fmt_count(f.files));
        if f.loose_files {
            sub.push_str(" · loose files directly in this folder");
        }
        let row = widgets::size_row(&f.path.display().to_string(), &sub, &human(f.bytes), None);
        row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
        row.add_suffix(&widgets::open_files_button(
            &ctx.window,
            &ctx.toasts,
            &f.path,
        ));
        row.add_suffix(&widgets::copy_path_button(&ctx.toasts, &f.path));
        widgets::make_nav_row(&row);
        let p = f.path.clone();
        let open = ctx.open_folder.clone();
        row.connect_activated(move |_| open(p.clone()));
        g.add(&row);
    }
    g
}

fn build_technical_details(c: &CategoryUsage) -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);

    let exp = adw::ExpanderRow::builder()
        .title("Technical Details")
        .subtitle("Exact byte counts and scan statistics for power users")
        .use_markup(false)
        .build();

    let add_kv = |title: &str, val: String, term: Option<Term>| {
        let row = adw::ActionRow::builder()
            .title(title)
            .use_markup(false)
            .build();
        let l = widgets::label(&val, &["numeric", "dim-label"]);
        l.set_valign(gtk::Align::Center);
        l.set_wrap(false);
        row.add_suffix(&l);
        if let Some(t) = term {
            row.add_suffix(&help::help_button(t));
        }
        exp.add_row(&row);
    };

    add_kv("Category ID", c.id.clone(), None);
    add_kv(
        "Reported on-disk size",
        format!("{} ({})", human(c.bytes), widgets::exact_bytes(c.bytes)),
        None,
    );
    add_kv(
        "Folder-walk referenced size",
        format!(
            "{} ({})",
            human(c.referenced_bytes),
            widgets::exact_bytes(c.referenced_bytes)
        ),
        None,
    );
    if let Some(ex) = c.exclusive_bytes {
        add_kv(
            "Exclusive size (frees)",
            format!("{} ({})", human(ex), widgets::exact_bytes(ex)),
            Some(Term::ExclusiveSize),
        );
    }
    if let Some(m) = c.margin {
        add_kv(
            "95% sampling margin",
            format!("±{}", human(m)),
            Some(Term::ExactSizes),
        );
    }
    add_kv("Files counted", widgets::fmt_count(c.files), None);
    add_kv(
        "Unreadable folders",
        widgets::fmt_count(c.unreadable_dirs),
        None,
    );

    list.append(&exp);
    list
}

fn empty_notice(text: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    b.add_css_class("card");
    b.add_css_class("disk-hero");
    b.append(&widgets::label(text, &["dim-label"]));
    b
}
