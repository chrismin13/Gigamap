//! Folder explorer: squarified treemap, breadcrumbs, sortable list, Open in
//! Files, Copy Path, and Biggest & Oldest single files view.

use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use adw::prelude::*;
use gigamap_core::du::{Entry, Listing};
use gigamap_core::files::{AccessTimes, FileEntry, FilesOptions, FilesResult};
use gigamap_core::report::human;
use gtk::glib;

use crate::help::{self, Term};
use crate::jobs::{self, Job, RootSlot, Who};
use crate::treemap;
use crate::widgets;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Size,
    Name,
    Files,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Folders,
    Files,
}

#[derive(Clone)]
pub struct Context {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub root: RootSlot,
    pub elevated: bool,
}

struct State {
    ctx: Context,
    page: adw::NavigationPage,
    up_btn: gtk::Button,
    crumbs: gtk::Box,
    live_bar: gtk::Revealer,
    live_label: gtk::Label,
    body: gtk::Box,
    current_path: RefCell<PathBuf>,
    mode: Cell<Mode>,
    sort_by: Cell<SortBy>,
    descending: Cell<bool>,
    listing: RefCell<Option<Listing>>,
    files_result: RefCell<Option<FilesResult>>,
    active_job: RefCell<Option<Arc<Job>>>,
    req_gen: Cell<u64>,
    on_ready: RefCell<Option<Box<dyn FnOnce()>>>,
}

/// Build an interactive Folder Explorer `AdwNavigationPage` starting at `path`.
/// `on_ready` (optional) fires once the initial listing finishes (used by screenshot mode).
pub fn build_page(
    initial_path: PathBuf,
    ctx: Context,
    on_ready: Option<Box<dyn FnOnce()>>,
) -> adw::NavigationPage {
    let header = adw::HeaderBar::new();

    let up_btn = gtk::Button::builder()
        .icon_name("go-up-symbolic")
        .tooltip_text("Parent Folder")
        .build();
    header.pack_start(&up_btn);

    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    mode_box.add_css_class("linked");
    let mode_folders = gtk::ToggleButton::builder()
        .label("Folders")
        .tooltip_text("Treemap and folder sizes")
        .active(true)
        .build();
    let mode_files = gtk::ToggleButton::builder()
        .label("Files")
        .tooltip_text("Biggest and oldest single files")
        .group(&mode_folders)
        .build();
    mode_box.append(&mode_folders);
    mode_box.append(&mode_files);
    header.set_title_widget(Some(&mode_box));

    let copy_btn = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy Current Path")
        .build();
    copy_btn.add_css_class("flat");
    let open_btn = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Open Current Folder in Files")
        .build();
    open_btn.add_css_class("flat");

    // Breadcrumb strip with quick Open / Copy buttons at the end
    let crumbs = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    crumbs.add_css_class("breadcrumb-bar");
    let crumbs_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .child(&crumbs)
        .build();
    let path_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    path_bar.set_margin_start(6);
    path_bar.set_margin_end(6);
    path_bar.append(&crumbs_scroll);
    path_bar.append(&open_btn);
    path_bar.append(&copy_btn);

    // Live progress bar with Cancel
    let live_bar = gtk::Revealer::builder()
        .reveal_child(false)
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .build();
    let live_inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    live_inner.add_css_class("live-progress-bar");
    let spinner = adw::Spinner::builder()
        .width_request(18)
        .height_request(18)
        .build();
    let live_label = widgets::label("Measuring folder…", &["numeric"]);
    live_label.set_hexpand(true);
    live_label.set_wrap(false);
    live_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let cancel_btn = gtk::Button::builder().label("Cancel").build();
    cancel_btn.add_css_class("flat");
    live_inner.append(&spinner);
    live_inner.append(&live_label);
    live_inner.append(&cancel_btn);
    live_bar.set_child(Some(&live_inner));

    // Main scrolling content
    let body = gtk::Box::new(gtk::Orientation::Vertical, 20);
    body.set_margin_top(16);
    body.set_margin_bottom(32);
    body.set_margin_start(12);
    body.set_margin_end(12);

    let clamp = adw::Clamp::builder().maximum_size(940).child(&body).build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();

    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.add_top_bar(&path_bar);
    tv.add_top_bar(&live_bar);
    tv.set_content(Some(&scroller));

    let page = adw::NavigationPage::builder()
        .title("Explore Folders")
        .tag("explorer")
        .child(&tv)
        .build();

    let state = Rc::new(State {
        ctx,
        page: page.clone(),
        up_btn: up_btn.clone(),
        crumbs,
        live_bar,
        live_label,
        body,
        current_path: RefCell::new(initial_path.clone()),
        mode: Cell::new(Mode::Folders),
        sort_by: Cell::new(SortBy::Size),
        descending: Cell::new(true),
        listing: RefCell::new(None),
        files_result: RefCell::new(None),
        active_job: RefCell::new(None),
        req_gen: Cell::new(0),
        on_ready: RefCell::new(on_ready),
    });

    // Wire header actions
    {
        let st = state.clone();
        up_btn.connect_clicked(move |_| {
            let parent = st.current_path.borrow().parent().map(Path::to_path_buf);
            if let Some(p) = parent {
                navigate_to(&st, p);
            }
        });
    }
    {
        let st = state.clone();
        copy_btn.connect_clicked(move |b| {
            let p = st.current_path.borrow().display().to_string();
            widgets::copy_text(b, &st.ctx.toasts, &p, "Folder path copied");
        });
    }
    {
        let st = state.clone();
        open_btn.connect_clicked(move |_| {
            let p = st.current_path.borrow().clone();
            widgets::open_in_files(&st.ctx.window, &st.ctx.toasts, &p);
        });
    }
    {
        let st = state.clone();
        cancel_btn.connect_clicked(move |_| cancel_active(&st));
    }
    {
        let st = state.clone();
        mode_folders.connect_toggled(move |b| {
            if b.is_active() && st.mode.get() != Mode::Folders {
                st.mode.set(Mode::Folders);
                if st.listing.borrow().is_some() {
                    render_folders(&st);
                } else {
                    let p = st.current_path.borrow().clone();
                    load_folder(&st, p);
                }
            }
        });
    }
    {
        let st = state.clone();
        mode_files.connect_toggled(move |b| {
            if b.is_active() && st.mode.get() != Mode::Files {
                st.mode.set(Mode::Files);
                if st.files_result.borrow().is_some() {
                    render_files(&st);
                } else {
                    let p = st.current_path.borrow().clone();
                    load_files(&st, p);
                }
            }
        });
    }

    // Stop any running worker job if the user pops this page.
    {
        let st = state.clone();
        page.connect_hidden(move |_| cancel_active(&st));
    }

    navigate_to(&state, initial_path);
    page
}

fn cancel_active(st: &Rc<State>) {
    if let Some(job) = st.active_job.borrow().as_ref() {
        job.cancel();
    }
}

fn navigate_to(st: &Rc<State>, path: PathBuf) {
    *st.current_path.borrow_mut() = path.clone();
    *st.listing.borrow_mut() = None;
    *st.files_result.borrow_mut() = None;
    st.up_btn.set_sensitive(path.parent().is_some());
    st.page.set_title(&folder_title(&path));
    rebuild_breadcrumbs(st, &path);

    match st.mode.get() {
        Mode::Folders => load_folder(st, path),
        Mode::Files => load_files(st, path),
    }
}

fn folder_title(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn rebuild_breadcrumbs(st: &Rc<State>, path: &Path) {
    while let Some(c) = st.crumbs.first_child() {
        st.crumbs.remove(&c);
    }
    let mut acc = PathBuf::new();
    let parts: Vec<(String, PathBuf)> = path
        .components()
        .filter_map(|comp| match comp {
            Component::RootDir => {
                acc.push("/");
                Some(("/".to_string(), acc.clone()))
            }
            Component::Normal(s) => {
                acc.push(s);
                Some((s.to_string_lossy().into_owned(), acc.clone()))
            }
            _ => None,
        })
        .collect();

    for (i, (label, target)) in parts.iter().enumerate() {
        if i > 0 {
            let sep = gtk::Label::new(Some("›"));
            sep.add_css_class("dim-label");
            st.crumbs.append(&sep);
        }
        let btn = gtk::Button::builder().label(label).build();
        btn.add_css_class("flat");
        if i + 1 == parts.len() {
            btn.add_css_class("heading");
            btn.set_sensitive(false);
        } else {
            let st_c = st.clone();
            let t = target.clone();
            btn.connect_clicked(move |_| navigate_to(&st_c, t.clone()));
        }
        st.crumbs.append(&btn);
    }
}

fn load_folder(st: &Rc<State>, path: PathBuf) {
    cancel_active(st);
    let gen_id = st.req_gen.get().wrapping_add(1);
    st.req_gen.set(gen_id);

    st.live_label
        .set_label(&format!("Measuring {}…", path.display()));
    st.live_bar.set_reveal_child(true);

    // Show clean loading state if body is empty.
    if st.body.first_child().is_none() {
        let sp = adw::StatusPage::builder()
            .title("Measuring Folder…")
            .description(path.display().to_string())
            .child(
                &adw::Spinner::builder()
                    .width_request(36)
                    .height_request(36)
                    .halign(gtk::Align::Center)
                    .build(),
            )
            .build();
        st.body.append(&sp);
    }

    let who = if st.ctx.elevated {
        Who::Root
    } else {
        Who::User
    };
    let p_clone = path.clone();
    let (job, fut) = jobs::start(&st.ctx.root, who, move |w, progress| {
        w.list_folder(&p_clone, |n| progress.store(n, Relaxed))
    });
    *st.active_job.borrow_mut() = Some(job.clone());

    let st_t = st.clone();
    let j = job.clone();
    let disp = path.display().to_string();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        if st_t.req_gen.get() != gen_id {
            return glib::ControlFlow::Break;
        }
        let n = j.progress.load(Relaxed);
        if n > 0 {
            st_t.live_label.set_label(&format!(
                "Measuring {disp} · checked {} items",
                widgets::fmt_count(n)
            ));
        }
        glib::ControlFlow::Continue
    });

    let st = Rc::clone(st);
    glib::spawn_future_local(async move {
        let res = fut.await;
        tick.remove();
        if st.req_gen.get() != gen_id {
            return;
        }
        *st.active_job.borrow_mut() = None;
        st.live_bar.set_reveal_child(false);

        match res {
            Ok(listing) => {
                *st.listing.borrow_mut() = Some(listing);
                if st.mode.get() == Mode::Folders {
                    render_folders(&st);
                }
            }
            Err(e) if jobs::is_cancelled(&e) => {
                let t = adw::Toast::new("Folder measurement stopped");
                t.set_timeout(2);
                st.ctx.toasts.add_toast(t);
            }
            Err(e) => {
                show_error(&st, &format!("Couldn't measure folder: {e:#}"));
            }
        }
        if let Some(cb) = st.on_ready.borrow_mut().take() {
            cb();
        }
    });
}

fn load_files(st: &Rc<State>, path: PathBuf) {
    cancel_active(st);
    let gen_id = st.req_gen.get().wrapping_add(1);
    st.req_gen.set(gen_id);

    st.live_label.set_label(&format!(
        "Finding biggest & oldest files in {}…",
        path.display()
    ));
    st.live_bar.set_reveal_child(true);

    clear_box(&st.body);
    let sp = adw::StatusPage::builder()
        .title("Finding Biggest & Oldest Files…")
        .description(path.display().to_string())
        .child(
            &adw::Spinner::builder()
                .width_request(36)
                .height_request(36)
                .halign(gtk::Align::Center)
                .build(),
        )
        .build();
    st.body.append(&sp);

    let who = if st.ctx.elevated {
        Who::Root
    } else {
        Who::User
    };
    let opts = FilesOptions {
        paths: vec![path.clone()],
        count: 25,
        min_bytes: 1 << 20,
        largest: true,
        oldest: true,
        unused: false,
        ..Default::default()
    };
    let (job, fut) = jobs::start(&st.ctx.root, who, move |w, progress| {
        w.files(&opts, |n| progress.store(n, Relaxed))
    });
    *st.active_job.borrow_mut() = Some(job.clone());

    let st_t = st.clone();
    let j = job.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        if st_t.req_gen.get() != gen_id {
            return glib::ControlFlow::Break;
        }
        let n = j.progress.load(Relaxed);
        if n > 0 {
            st_t.live_label
                .set_label(&format!("Checked {} files so far…", widgets::fmt_count(n)));
        }
        glib::ControlFlow::Continue
    });

    let st = Rc::clone(st);
    glib::spawn_future_local(async move {
        let res = fut.await;
        tick.remove();
        if st.req_gen.get() != gen_id {
            return;
        }
        *st.active_job.borrow_mut() = None;
        st.live_bar.set_reveal_child(false);

        match res {
            Ok(result) => {
                *st.files_result.borrow_mut() = Some(result);
                if st.mode.get() == Mode::Files {
                    render_files(&st);
                }
            }
            Err(e) if jobs::is_cancelled(&e) => {
                let t = adw::Toast::new("File search stopped");
                t.set_timeout(2);
                st.ctx.toasts.add_toast(t);
            }
            Err(e) => {
                show_error(&st, &format!("Couldn't search files: {e:#}"));
            }
        }
        if let Some(cb) = st.on_ready.borrow_mut().take() {
            cb();
        }
    });
}

fn render_folders(st: &Rc<State>) {
    clear_box(&st.body);
    let Some(listing) = st.listing.borrow().clone() else {
        return;
    };

    if !listing.readable {
        let sp = adw::StatusPage::builder()
            .icon_name("system-lock-screen-symbolic")
            .title("Can't Open This Folder")
            .description(
                "Administrator access (Unlock Exact Sizes) is needed to inspect this folder.",
            )
            .build();
        st.body.append(&sp);
        return;
    }

    if listing.entries.is_empty() {
        let sp = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("Empty Folder")
            .description(listing.path.display().to_string())
            .build();
        st.body.append(&sp);
        return;
    }

    let total_bytes: u64 = listing.entries.iter().map(|e| e.bytes).sum();

    // 1. Treemap (always uses largest-first order so tiles are optimally squarified)
    let tm_items: Vec<treemap::Item> = listing
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.bytes > 0)
        .take(40)
        .map(|(idx, e)| treemap::Item {
            index: idx,
            name: e.name.clone(),
            bytes: e.bytes,
            files: e.files,
            dir: e.dir,
            rgb: treemap::tile_color(idx, e.dir),
        })
        .collect();

    if !tm_items.is_empty() {
        let entries_click = listing.entries.clone();
        let base_path = listing.path.clone();
        let st_click = st.clone();
        let tm = treemap::build_widget(
            tm_items,
            total_bytes,
            Rc::new(move |idx| {
                if let Some(e) = entries_click.get(idx) {
                    let target = base_path.join(&e.name);
                    if e.dir {
                        navigate_to(&st_click, target);
                    } else {
                        widgets::open_in_files(
                            &st_click.ctx.window,
                            &st_click.ctx.toasts,
                            &base_path,
                        );
                    }
                }
            }),
        );
        st.body.append(&tm);
    }

    // 2. Summary & Sort controls bar
    let controls = adw::WrapBox::builder()
        .child_spacing(12)
        .line_spacing(8)
        .build();

    let summary = widgets::label(
        &format!(
            "{} · {} items · measured in {:.1}s",
            human(total_bytes),
            widgets::fmt_count(listing.entries.len() as u64),
            listing.elapsed.as_secs_f64()
        ),
        &["heading", "numeric"],
    );
    controls.append(&summary);

    let sort_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let sort_label = widgets::label("Sort by:", &["dim-label", "caption"]);
    sort_label.set_wrap(false);
    sort_label.set_valign(gtk::Align::Center);
    sort_box.append(&sort_label);

    let sort_model = gtk::StringList::new(&["Size", "Name", "Files", "Modified"]);
    let sort_dd = gtk::DropDown::builder()
        .model(&sort_model)
        .selected(match st.sort_by.get() {
            SortBy::Size => 0,
            SortBy::Name => 1,
            SortBy::Files => 2,
            SortBy::Modified => 3,
        })
        .build();
    {
        let st_s = st.clone();
        sort_dd.connect_selected_notify(move |dd| {
            let next = match dd.selected() {
                1 => SortBy::Name,
                2 => SortBy::Files,
                3 => SortBy::Modified,
                _ => SortBy::Size,
            };
            if st_s.sort_by.get() != next {
                st_s.sort_by.set(next);
                // Natural defaults: Name ascending, others descending.
                st_s.descending.set(next != SortBy::Name);
                render_folders(&st_s);
            }
        });
    }
    sort_box.append(&sort_dd);

    let dir_btn = gtk::Button::builder()
        .icon_name(if st.descending.get() {
            "view-sort-descending-symbolic"
        } else {
            "view-sort-ascending-symbolic"
        })
        .tooltip_text(if st.descending.get() {
            "Largest / newest first (click to reverse)"
        } else {
            "Smallest / oldest first (click to reverse)"
        })
        .build();
    {
        let st_d = st.clone();
        dir_btn.connect_clicked(move |_| {
            st_d.descending.set(!st_d.descending.get());
            render_folders(&st_d);
        });
    }
    sort_box.append(&dir_btn);
    controls.append(&sort_box);
    st.body.append(&controls);

    // 3. Sortable list of entries
    let mut indexed: Vec<(usize, &Entry)> = listing.entries.iter().enumerate().collect();
    let sort_by = st.sort_by.get();
    let desc = st.descending.get();
    indexed.sort_by(|a, b| {
        let ord = match sort_by {
            SortBy::Size => a.1.bytes.cmp(&b.1.bytes).then(b.1.name.cmp(&a.1.name)),
            SortBy::Name => a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()),
            SortBy::Files => a.1.files.cmp(&b.1.files).then(a.1.bytes.cmp(&b.1.bytes)),
            SortBy::Modified => {
                a.1.modified
                    .cmp(&b.1.modified)
                    .then(a.1.bytes.cmp(&b.1.bytes))
            }
        };
        if desc { ord.reverse() } else { ord }
    });

    let g = widgets::group("Contents", None);
    let total_f = total_bytes.max(1) as f64;

    for (orig_idx, e) in indexed.into_iter().take(200) {
        let full_path = listing.path.join(&e.name);
        let pct = e.bytes as f64 * 100.0 / total_f;

        let mut sub_parts = Vec::new();
        if e.mount {
            sub_parts.push("Separate disk or storage area (click to browse)".to_string());
        } else {
            if pct >= 0.1 {
                sub_parts.push(format!("{pct:.1}%"));
            }
            if e.dir {
                sub_parts.push(format!("{} files", widgets::fmt_count(e.files)));
            }
            if let Some(d) = widgets::format_date(e.modified) {
                sub_parts.push(d);
            }
            if e.unreadable_dirs > 0 {
                sub_parts.push(format!("{} unreadable folders", e.unreadable_dirs));
            }
        }

        let size_str = if e.mount {
            "—".to_string()
        } else {
            human(e.bytes)
        };
        let row = widgets::size_row(&e.name, &sub_parts.join(" · "), &size_str, None);

        let prefix = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        prefix.set_valign(gtk::Align::Center);
        if e.bytes > 0 && orig_idx < 40 {
            prefix.append(&widgets::color_dot(treemap::tile_color(orig_idx, e.dir)));
        }
        let icon = if e.mount {
            "drive-harddisk-symbolic"
        } else if e.dir {
            "folder-symbolic"
        } else {
            "text-x-generic-symbolic"
        };
        prefix.append(&gtk::Image::from_icon_name(icon));
        row.add_prefix(&prefix);

        let open_target = if e.dir {
            full_path.clone()
        } else {
            listing.path.clone()
        };
        row.add_suffix(&entry_actions_button(
            &st.ctx.window,
            &st.ctx.toasts,
            &open_target,
            &full_path,
            e.bytes,
            e.files,
        ));

        if e.dir {
            widgets::make_nav_row(&row);
            let st_n = st.clone();
            let target = full_path.clone();
            row.connect_activated(move |_| navigate_to(&st_n, target.clone()));
        }
        g.add(&row);
    }
    st.body.append(&g);
}

fn entry_actions_button(
    window: &adw::ApplicationWindow,
    toasts: &adw::ToastOverlay,
    open_target: &Path,
    full_path: &Path,
    bytes: u64,
    files: u64,
) -> gtk::MenuButton {
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let pop = gtk::Popover::builder().child(&menu_box).build();

    let open_btn = gtk::Button::builder().label("Open in Files").build();
    open_btn.add_css_class("flat");
    {
        let w = window.clone();
        let t = toasts.clone();
        let p = open_target.to_path_buf();
        let pop_c = pop.clone();
        open_btn.connect_clicked(move |_| {
            pop_c.popdown();
            widgets::open_in_files(&w, &t, &p);
        });
    }
    menu_box.append(&open_btn);

    let copy_btn = gtk::Button::builder().label("Copy Path").build();
    copy_btn.add_css_class("flat");
    {
        let t = toasts.clone();
        let p = full_path.display().to_string();
        let pop_c = pop.clone();
        copy_btn.connect_clicked(move |b| {
            pop_c.popdown();
            widgets::copy_text(b, &t, &p, "Path copied");
        });
    }
    menu_box.append(&copy_btn);

    let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    menu_box.append(&sep);

    let detail = widgets::label(
        &format!(
            "{}\n{} · {} files",
            full_path.display(),
            widgets::exact_bytes(bytes),
            widgets::fmt_count(files)
        ),
        &["caption", "dim-label", "numeric"],
    );
    detail.set_max_width_chars(38);
    detail.set_margin_start(6);
    detail.set_margin_end(6);
    detail.set_margin_top(2);
    detail.set_margin_bottom(2);
    menu_box.append(&detail);

    let btn = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .popover(&pop)
        .tooltip_text("Actions & details")
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    btn
}

fn render_files(st: &Rc<State>) {
    clear_box(&st.body);
    let Some(res) = st.files_result.borrow().clone() else {
        return;
    };

    let summary = widgets::label(
        &format!(
            "Checked {} files ({}) in {:.1}s (showing files ≥ 1 MiB).",
            widgets::fmt_count(res.files),
            human(res.bytes),
            res.elapsed.as_secs_f64()
        ),
        &["dim-label", "caption", "numeric"],
    );
    st.body.append(&summary);

    let largest = res.largest.as_deref().unwrap_or(&[]);
    let oldest = res.oldest.as_deref().unwrap_or(&[]);

    if largest.is_empty() && oldest.is_empty() {
        let sp = adw::StatusPage::builder()
            .icon_name("folder-saved-search-symbolic")
            .title("No Large Files Found")
            .description("No single files of 1 MiB or larger were found under this folder.")
            .build();
        st.body.append(&sp);
        return;
    }

    if !largest.is_empty() {
        let g = widgets::group(
            &format!("Biggest Single Files ({})", largest.len()),
            Some("Largest individual files on disk inside this folder."),
        );
        for f in largest {
            g.add(&file_entry_row(st, f));
        }
        st.body.append(&g);
    }

    if !oldest.is_empty() {
        let atime = res
            .areas
            .first()
            .map(|a| a.access_times)
            .unwrap_or(AccessTimes::Daily);
        let atime_note = match atime {
            AccessTimes::Exact => {
                "Last-modified dates shown (this disk also records exact read times)."
            }
            AccessTimes::Daily => {
                "Sorted by oldest change date (skipping placeholder package timestamps before 1990)."
            }
            AccessTimes::NotKept => {
                "Sorted by oldest change date (this disk does not record last-read times)."
            }
        };
        let g = widgets::group(
            &format!("Oldest Large Files ({})", oldest.len()),
            Some(atime_note),
        );
        for f in oldest {
            g.add(&file_entry_row(st, f));
        }
        st.body.append(&g);
    }
}

fn file_entry_row(st: &Rc<State>, f: &FileEntry) -> adw::ActionRow {
    let name = f
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| f.path.display().to_string());
    let mut sub_parts = vec![f.path.display().to_string()];
    if let Some(d) = widgets::format_date(f.modified) {
        sub_parts.push(format!("modified {d}"));
    }
    if f.apparent_bytes > f.bytes + (1 << 20) {
        sub_parts.push(format!("sparse, apparent {}", human(f.apparent_bytes)));
    }
    if f.links > 1 {
        sub_parts.push(format!("{} hard links", f.links));
    }

    let row = widgets::size_row(&name, &sub_parts.join(" · "), &human(f.bytes), None);
    if f.links > 1 {
        row.add_suffix(&help::help_button(Term::HardLink));
    }
    if let Some(parent) = f.path.parent() {
        row.add_suffix(&widgets::open_files_button(
            &st.ctx.window,
            &st.ctx.toasts,
            parent,
        ));
    }
    row.add_suffix(&widgets::copy_path_button(&st.ctx.toasts, &f.path));
    row
}

fn show_error(st: &Rc<State>, msg: &str) {
    clear_box(&st.body);
    let sp = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Couldn't Inspect Folder")
        .description(msg)
        .build();
    st.body.append(&sp);
}

fn clear_box(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}
