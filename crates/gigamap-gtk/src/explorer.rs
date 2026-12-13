//! Folder explorer: squarified treemap, breadcrumbs, sortable list, Open in
//! Files, Copy Path, and Biggest & Oldest single files view.

use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use adw::prelude::*;
use gigamap_core::du::{Entry, Listing};
use gigamap_core::files::{FileEntry, FilesOptions, FilesResult};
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
    pub nav: adw::NavigationView,
    pub toasts: adw::ToastOverlay,
    pub root: RootSlot,
    pub elevated: bool,
}

/// One Explorer, shared by the page of each folder it shows. Each folder is
/// its own page, so going back (button, swipe, Alt+Left) goes up a folder.
struct Session {
    ctx: Context,
    id: u64,
    mode: Cell<Mode>,
    sort_by: Cell<SortBy>,
    descending: Cell<bool>,
    on_ready: RefCell<Option<Box<dyn FnOnce()>>>,
}

/// One folder's page. Only the page's own handlers hold it strongly; handlers
/// on its widgets hold it weakly, so a popped page is freed.
struct State {
    s: Rc<Session>,
    path: PathBuf,
    mode_folders: gtk::ToggleButton,
    mode_files: gtk::ToggleButton,
    live_bar: gtk::Revealer,
    live_label: gtk::Label,
    body: gtk::Box,
    listing: RefCell<Option<Listing>>,
    files_result: RefCell<Option<FilesResult>>,
    active_job: RefCell<Option<Arc<Job>>>,
    /// The mode `active_job` is loading.
    loading: Cell<Option<Mode>>,
    req_gen: Cell<u64>,
    /// What `body` shows; `None` while loading.
    shown: Cell<Option<(Mode, SortBy, bool)>>,
}

static SESSIONS: AtomicU64 = AtomicU64::new(0);

/// Build an interactive Folder Explorer `AdwNavigationPage` starting at `path`.
/// `on_ready` (optional) fires once the initial listing finishes (used by screenshot mode).
pub fn build_page(
    initial_path: PathBuf,
    ctx: Context,
    on_ready: Option<Box<dyn FnOnce()>>,
) -> adw::NavigationPage {
    let s = Rc::new(Session {
        ctx,
        id: SESSIONS.fetch_add(1, Relaxed),
        mode: Cell::new(Mode::Folders),
        sort_by: Cell::new(SortBy::Size),
        descending: Cell::new(true),
        on_ready: RefCell::new(on_ready),
    });
    folder_page(&s, initial_path, true)
}

fn tag_prefix(s: &Session) -> String {
    format!("explorer-{}:", s.id)
}

fn tag(s: &Session, path: &Path) -> String {
    format!("{}{path:?}", tag_prefix(s))
}

/// The page for one folder. `first`: the Explorer's bottom page, where going
/// back leaves the Explorer, so it also gets a Parent Folder button.
fn folder_page(s: &Rc<Session>, path: PathBuf, first: bool) -> adw::NavigationPage {
    let header = adw::HeaderBar::new();

    let up_btn = gtk::Button::builder()
        .icon_name("go-up-symbolic")
        .tooltip_text("Parent Folder (Alt+Up)")
        .visible(first)
        .sensitive(path.parent().is_some())
        .build();
    header.pack_start(&up_btn);

    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    mode_box.add_css_class("linked");
    let mode_folders = gtk::ToggleButton::builder()
        .label("Folders")
        .tooltip_text("Folder sizes")
        .active(s.mode.get() == Mode::Folders)
        .build();
    let mode_files = gtk::ToggleButton::builder()
        .label("Files")
        .tooltip_text("Biggest and oldest files")
        .group(&mode_folders)
        .active(s.mode.get() == Mode::Files)
        .build();
    mode_box.append(&mode_folders);
    mode_box.append(&mode_files);
    header.set_title_widget(Some(&mode_box));

    let copy_btn = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy Path")
        .build();
    copy_btn.add_css_class("flat");
    let open_btn = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Open in Files")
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
    let live_label = widgets::label("Measuring…", &["numeric"]);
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
        .title(folder_title(&path))
        .tag(tag(s, &path))
        .child(&tv)
        .build();

    let state = Rc::new(State {
        s: s.clone(),
        path,
        mode_folders: mode_folders.clone(),
        mode_files: mode_files.clone(),
        live_bar,
        live_label,
        body,
        listing: RefCell::new(None),
        files_result: RefCell::new(None),
        active_job: RefCell::new(None),
        loading: Cell::new(None),
        req_gen: Cell::new(0),
        shown: Cell::new(None),
    });
    build_breadcrumbs(&state, &crumbs);

    let w = Rc::downgrade(&state);
    up_btn.connect_clicked(move |_| {
        if let Some(st) = w.upgrade() {
            open_parent(&st);
        }
    });
    let w = Rc::downgrade(&state);
    copy_btn.connect_clicked(move |b| {
        if let Some(st) = w.upgrade() {
            let p = st.path.display().to_string();
            widgets::copy_text(b, &st.s.ctx.toasts, &p, "Path copied");
        }
    });
    let w = Rc::downgrade(&state);
    open_btn.connect_clicked(move |_| {
        if let Some(st) = w.upgrade() {
            widgets::open_in_files(&st.s.ctx.window, &st.s.ctx.toasts, &st.path);
        }
    });
    let w = Rc::downgrade(&state);
    cancel_btn.connect_clicked(move |_| {
        if let Some(st) = w.upgrade() {
            cancel_active(&st);
        }
    });
    for (btn, mode) in [(&mode_folders, Mode::Folders), (&mode_files, Mode::Files)] {
        let w = Rc::downgrade(&state);
        btn.connect_toggled(move |b| {
            if let Some(st) = w.upgrade()
                && b.is_active()
                && st.s.mode.get() != mode
            {
                st.s.mode.set(mode);
                show_current(&st);
            }
        });
    }

    let keys = gtk::ShortcutController::new();
    let w = Rc::downgrade(&state);
    keys.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("<Alt>Up"),
        Some(gtk::CallbackAction::new(move |_, _| {
            if let Some(st) = w.upgrade() {
                open_parent(&st);
            }
            glib::Propagation::Stop
        })),
    ));
    page.add_controller(keys);

    // Load (or redraw after a mode or sort change elsewhere) when shown; stop
    // any running worker job when another page covers this one or it's popped.
    let st = state.clone();
    page.connect_showing(move |_| show_current(&st));
    page.connect_hidden(move |_| stop(&state));
    page
}

/// Into a subfolder: a new page on top, so going back goes up.
fn open_child(st: &Rc<State>, path: PathBuf) {
    st.s.ctx.nav.push(&folder_page(&st.s, path, false));
}

fn open_parent(st: &Rc<State>) {
    if let Some(p) = st.path.parent() {
        open_ancestor(st, p.to_path_buf());
    }
}

/// Up to an ancestor: back to its page, or, above where the Explorer
/// started, to a new bottom page.
fn open_ancestor(st: &Rc<State>, path: PathBuf) {
    let nav = &st.s.ctx.nav;
    if let Some(page) = nav.find_page(&tag(&st.s, &path)) {
        nav.pop_to_page(&page);
        return;
    }
    let page = folder_page(&st.s, path, true);
    let prefix = tag_prefix(&st.s);
    let mut stack: Vec<adw::NavigationPage> = nav
        .navigation_stack()
        .iter::<adw::NavigationPage>()
        .filter_map(Result::ok)
        .collect();
    let bottom = stack
        .iter()
        .position(|p| p.tag().is_some_and(|t| t.starts_with(&prefix)))
        .unwrap_or(stack.len());
    stack.insert(bottom, page.clone());
    nav.replace(&stack);
    nav.pop_to_page(&page);
}

/// Bring the page in line with the Explorer's mode and sort: draw what's
/// loaded, or load it.
fn show_current(st: &Rc<State>) {
    let mode = st.s.mode.get();
    st.mode_folders.set_active(mode == Mode::Folders);
    st.mode_files.set_active(mode == Mode::Files);
    let have = match mode {
        Mode::Folders => st.listing.borrow().is_some(),
        Mode::Files => st.files_result.borrow().is_some(),
    };
    if have {
        if st.shown.get() != Some(view(st)) {
            match mode {
                Mode::Folders => render_folders(st),
                Mode::Files => render_files(st),
            }
        }
    } else if st.loading.get() != Some(mode) {
        match mode {
            Mode::Folders => load_folder(st),
            Mode::Files => load_files(st),
        }
    }
}

fn view(st: &State) -> (Mode, SortBy, bool) {
    (st.s.mode.get(), st.s.sort_by.get(), st.s.descending.get())
}

fn cancel_active(st: &State) {
    if let Some(job) = st.active_job.borrow().as_ref() {
        job.cancel();
    }
}

/// Cancel the running job and drop its result; showing the page loads again.
fn stop(st: &State) {
    cancel_active(st);
    st.req_gen.set(st.req_gen.get().wrapping_add(1));
    *st.active_job.borrow_mut() = None;
    st.loading.set(None);
    st.live_bar.set_reveal_child(false);
}

fn folder_title(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn build_breadcrumbs(st: &Rc<State>, crumbs: &gtk::Box) {
    let mut acc = PathBuf::new();
    let parts: Vec<(String, PathBuf)> = st
        .path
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
            crumbs.append(&sep);
        }
        let btn = gtk::Button::builder().label(label).build();
        btn.add_css_class("flat");
        if i + 1 == parts.len() {
            btn.add_css_class("heading");
            btn.set_sensitive(false);
        } else {
            let w = Rc::downgrade(st);
            let t = target.clone();
            btn.connect_clicked(move |_| {
                if let Some(st) = w.upgrade() {
                    open_ancestor(&st, t.clone());
                }
            });
        }
        crumbs.append(&btn);
    }
}

fn loading_status(st: &State, title: &str) {
    st.shown.set(None);
    clear_box(&st.body);
    st.body.append(
        &adw::StatusPage::builder()
            .title(title)
            .description(st.path.display().to_string())
            .child(
                &adw::Spinner::builder()
                    .width_request(36)
                    .height_request(36)
                    .halign(gtk::Align::Center)
                    .build(),
            )
            .build(),
    );
}

fn who(st: &State) -> Who {
    if st.s.ctx.elevated {
        Who::Root
    } else {
        Who::User
    }
}

/// Start a request: cancel the previous one, return its generation.
fn begin(st: &State, mode: Mode, live: String) -> u64 {
    cancel_active(st);
    let gen_id = st.req_gen.get().wrapping_add(1);
    st.req_gen.set(gen_id);
    st.loading.set(Some(mode));
    st.live_label.set_label(&live);
    st.live_bar.set_reveal_child(true);
    gen_id
}

/// A request ended. `false` if it was superseded and its result is dropped.
fn end(st: &State, gen_id: u64) -> bool {
    if st.req_gen.get() != gen_id {
        return false;
    }
    *st.active_job.borrow_mut() = None;
    st.loading.set(None);
    st.live_bar.set_reveal_child(false);
    true
}

fn finish(st: &State, err: Option<anyhow::Error>) {
    match err {
        None => {}
        Some(e) if jobs::is_cancelled(&e) => {
            let t = adw::Toast::new("Stopped");
            t.set_timeout(2);
            st.s.ctx.toasts.add_toast(t);
        }
        Some(e) => show_error(st, &format!("{e:#}")),
    }
    if let Some(cb) = st.s.on_ready.borrow_mut().take() {
        cb();
    }
}

fn load_folder(st: &Rc<State>) {
    let path = st.path.clone();
    let gen_id = begin(st, Mode::Folders, format!("Measuring {}…", path.display()));
    loading_status(st, "Measuring…");

    let p_clone = path.clone();
    let (job, fut) = jobs::start(&st.s.ctx.root, who(st), move |w, progress| {
        w.list_folder(&p_clone, |n| progress.store(n, Relaxed))
    });
    *st.active_job.borrow_mut() = Some(job.clone());

    let st_t = st.clone();
    let disp = path.display().to_string();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        if st_t.req_gen.get() != gen_id {
            return glib::ControlFlow::Break;
        }
        let n = job.progress.load(Relaxed);
        if n > 0 {
            st_t.live_label.set_label(&format!(
                "Measuring {disp} · {} items",
                widgets::fmt_count(n)
            ));
        }
        glib::ControlFlow::Continue
    });

    let st = Rc::clone(st);
    glib::spawn_future_local(async move {
        let res = fut.await;
        tick.remove();
        if !end(&st, gen_id) {
            return;
        }
        let err = match res {
            Ok(listing) => {
                *st.listing.borrow_mut() = Some(listing);
                show_current(&st);
                None
            }
            Err(e) => Some(e),
        };
        finish(&st, err);
    });
}

fn load_files(st: &Rc<State>) {
    let path = st.path.clone();
    let gen_id = begin(st, Mode::Files, format!("Searching {}…", path.display()));
    loading_status(st, "Searching…");

    let opts = FilesOptions {
        paths: vec![path],
        count: 25,
        min_bytes: 1 << 20,
        largest: true,
        oldest: true,
        unused: false,
        ..Default::default()
    };
    let (job, fut) = jobs::start(&st.s.ctx.root, who(st), move |w, progress| {
        w.files(&opts, |n| progress.store(n, Relaxed))
    });
    *st.active_job.borrow_mut() = Some(job.clone());

    let st_t = st.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
        if st_t.req_gen.get() != gen_id {
            return glib::ControlFlow::Break;
        }
        let n = job.progress.load(Relaxed);
        if n > 0 {
            st_t.live_label
                .set_label(&format!("{} files…", widgets::fmt_count(n)));
        }
        glib::ControlFlow::Continue
    });

    let st = Rc::clone(st);
    glib::spawn_future_local(async move {
        let res = fut.await;
        tick.remove();
        if !end(&st, gen_id) {
            return;
        }
        let err = match res {
            Ok(result) => {
                *st.files_result.borrow_mut() = Some(result);
                show_current(&st);
                None
            }
            Err(e) => Some(e),
        };
        finish(&st, err);
    });
}

fn render_folders(st: &Rc<State>) {
    clear_box(&st.body);
    let Some(listing) = st.listing.borrow().clone() else {
        return;
    };
    st.shown.set(Some(view(st)));

    if !listing.readable {
        let sp = adw::StatusPage::builder()
            .icon_name("system-lock-screen-symbolic")
            .title("No Access")
            .description("Unlock exact sizes to open this folder.")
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
        let w = Rc::downgrade(st);
        let tm = treemap::build_widget(
            tm_items,
            total_bytes,
            Rc::new(move |idx| {
                if let Some(st) = w.upgrade()
                    && let Some(e) = entries_click.get(idx)
                {
                    if e.dir {
                        open_child(&st, base_path.join(&e.name));
                    } else {
                        widgets::open_in_files(&st.s.ctx.window, &st.s.ctx.toasts, &base_path);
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
            "{} · {} items · {:.1}s",
            human(total_bytes),
            widgets::fmt_count(listing.entries.len() as u64),
            listing.elapsed.as_secs_f64()
        ),
        &["heading", "numeric"],
    );
    controls.append(&summary);

    let sort_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);

    let sort_model = gtk::StringList::new(&["Size", "Name", "Files", "Modified"]);
    let sort_dd = gtk::DropDown::builder()
        .model(&sort_model)
        .selected(match st.s.sort_by.get() {
            SortBy::Size => 0,
            SortBy::Name => 1,
            SortBy::Files => 2,
            SortBy::Modified => 3,
        })
        .build();
    {
        let w = Rc::downgrade(st);
        sort_dd.connect_selected_notify(move |dd| {
            let Some(st) = w.upgrade() else { return };
            let next = match dd.selected() {
                1 => SortBy::Name,
                2 => SortBy::Files,
                3 => SortBy::Modified,
                _ => SortBy::Size,
            };
            if st.s.sort_by.get() != next {
                st.s.sort_by.set(next);
                // Natural defaults: Name ascending, others descending.
                st.s.descending.set(next != SortBy::Name);
                render_folders(&st);
            }
        });
    }
    sort_box.append(&sort_dd);

    let dir_btn = gtk::Button::builder()
        .icon_name(if st.s.descending.get() {
            "view-sort-descending-symbolic"
        } else {
            "view-sort-ascending-symbolic"
        })
        .tooltip_text(if st.s.descending.get() {
            "Descending"
        } else {
            "Ascending"
        })
        .build();
    {
        let w = Rc::downgrade(st);
        dir_btn.connect_clicked(move |_| {
            if let Some(st) = w.upgrade() {
                st.s.descending.set(!st.s.descending.get());
                render_folders(&st);
            }
        });
    }
    sort_box.append(&dir_btn);
    controls.append(&sort_box);
    st.body.append(&controls);

    // 3. Sortable list of entries
    let mut indexed: Vec<(usize, &Entry)> = listing.entries.iter().enumerate().collect();
    let sort_by = st.s.sort_by.get();
    let desc = st.s.descending.get();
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

    let g = widgets::group("", None);
    let total_f = total_bytes.max(1) as f64;

    for (orig_idx, e) in indexed.into_iter().take(200) {
        let full_path = listing.path.join(&e.name);
        let pct = e.bytes as f64 * 100.0 / total_f;

        let mut sub_parts = Vec::new();
        if e.mount {
            sub_parts.push("Mount point".to_string());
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
            &st.s.ctx.window,
            &st.s.ctx.toasts,
            &open_target,
            &full_path,
            e.bytes,
            e.files,
        ));

        if e.dir {
            widgets::make_nav_row(&row);
            let w = Rc::downgrade(st);
            let target = full_path.clone();
            row.connect_activated(move |_| {
                if let Some(st) = w.upgrade() {
                    open_child(&st, target.clone());
                }
            });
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
        .tooltip_text("More")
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
    st.shown.set(Some(view(st)));

    let summary = widgets::label(
        &format!(
            "{} files · {} · {:.1}s · showing ≥ 1 MiB",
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
            .title("No Files ≥ 1 MiB")
            .build();
        st.body.append(&sp);
        return;
    }

    if !largest.is_empty() {
        let g = widgets::group(&format!("Biggest Files ({})", largest.len()), None);
        for f in largest {
            g.add(&file_entry_row(st, f));
        }
        st.body.append(&g);
    }

    if !oldest.is_empty() {
        let g = widgets::group(&format!("Oldest Files ({})", oldest.len()), None);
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
        sub_parts.push(d);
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
            &st.s.ctx.window,
            &st.s.ctx.toasts,
            parent,
        ));
    }
    row.add_suffix(&widgets::copy_path_button(&st.s.ctx.toasts, &f.path));
    row
}

fn show_error(st: &State, msg: &str) {
    st.shown.set(None);
    clear_box(&st.body);
    let sp = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Can't Read Folder")
        .description(msg)
        .build();
    st.body.append(&sp);
}

fn clear_box(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}
