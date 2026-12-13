//! Folder explorer: squarified treemap, breadcrumbs, sortable list, Open in
//! Files, Copy Path, Move to Trash (with undo), Delete Permanently, and
//! Biggest & Oldest single files view.

use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use adw::prelude::*;
use gigamap_core::du::{Entry, Listing};
use gigamap_core::files::{FileEntry, FilesOptions, FilesResult};
use gigamap_core::report::human;
use gigamap_core::trash::Trashed;
use gtk::{gdk, gio, glib};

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
    /// Set when files are moved to the trash or deleted (the report is out
    /// of date).
    pub files_changed: Rc<Cell<bool>>,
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
    /// Every folder page, to update them all after a change.
    pages: RefCell<Vec<Weak<State>>>,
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
    scroller: gtk::ScrolledWindow,
    /// Measuring again after a change: keep showing the old content, then
    /// redraw in place.
    in_place: Cell<bool>,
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
        pages: RefCell::new(Vec::new()),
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
        scroller: scroller.clone(),
        in_place: Cell::new(false),
    });
    build_breadcrumbs(&state, &crumbs);
    {
        let mut pages = s.pages.borrow_mut();
        pages.retain(|p| p.strong_count() > 0);
        pages.push(Rc::downgrade(&state));
    }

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
    st.in_place.set(false);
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
    if !st.in_place.get() {
        loading_status(st, "Measuring…");
    }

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
                if st.in_place.replace(false) {
                    redraw_in_place(&st);
                } else {
                    show_current(&st);
                }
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
    if !st.in_place.get() {
        loading_status(st, "Searching…");
    }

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
                if st.in_place.replace(false) {
                    redraw_in_place(&st);
                } else {
                    show_current(&st);
                }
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
            {
                let w = Rc::downgrade(st);
                let entries = listing.entries.clone();
                let base = listing.path.clone();
                Rc::new(move |da, idx, x, y| {
                    if let Some(st) = w.upgrade()
                        && let Some(e) = entries.get(idx)
                    {
                        popup_menu_on(&st.s, &Item::entry(&base, e), da, x, y);
                    }
                })
            },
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

        attach_menu(&st.s, &row, Item::entry(&listing.path, e));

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

/// A file or folder the Explorer shows, for its menu.
#[derive(Clone)]
struct Item {
    path: PathBuf,
    dir: bool,
    /// Another disk is mounted here: nothing to trash or delete.
    mount: bool,
    bytes: u64,
    files: u64,
}

impl Item {
    fn entry(base: &Path, e: &Entry) -> Self {
        Item {
            path: base.join(&e.name),
            dir: e.dir,
            mount: e.mount,
            bytes: e.bytes,
            files: e.files,
        }
    }

    fn file(f: &FileEntry) -> Self {
        Item {
            path: f.path.clone(),
            dir: false,
            mount: false,
            bytes: f.bytes,
            files: 1,
        }
    }

    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// What Open in Files opens: a folder itself, a file's folder.
    fn open_target(&self) -> &Path {
        if self.dir {
            &self.path
        } else {
            self.path.parent().unwrap_or(&self.path)
        }
    }

    fn detail(&self) -> String {
        let mut s = format!(
            "{}\n{} ({})",
            self.path.display(),
            human(self.bytes),
            widgets::exact_bytes(self.bytes)
        );
        if self.dir {
            s.push_str(&format!(" · {} files", widgets::fmt_count(self.files)));
        }
        s
    }
}

/// The `entry.*` actions for one item.
fn item_actions(s: &Rc<Session>, item: &Item) -> gio::SimpleActionGroup {
    let group = gio::SimpleActionGroup::new();
    let add = |name: &str, enabled: bool, f: fn(&Rc<Session>, &Item)| {
        let a = gio::SimpleAction::new(name, None);
        a.set_enabled(enabled);
        let (s, item) = (s.clone(), item.clone());
        a.connect_activate(move |_, _| f(&s, &item));
        group.add_action(&a);
    };
    add("open", true, |s, item| {
        widgets::open_in_files(&s.ctx.window, &s.ctx.toasts, item.open_target())
    });
    add("copy", true, |s, item| {
        let p = item.path.display().to_string();
        widgets::copy_text(&s.ctx.window, &s.ctx.toasts, &p, "Path copied");
    });
    add("trash", !item.mount, move_to_trash);
    add("delete", !item.mount, confirm_delete);
    group
}

fn item_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    let open = gio::Menu::new();
    open.append(Some("Open in Files"), Some("entry.open"));
    open.append(Some("Copy Path"), Some("entry.copy"));
    menu.append_section(None, &open);
    let remove = gio::Menu::new();
    for (label, action, accel) in [
        ("Move to Trash", "entry.trash", "Delete"),
        ("Delete Permanently…", "entry.delete", "<Shift>Delete"),
    ] {
        let i = gio::MenuItem::new(Some(label), Some(action));
        i.set_attribute_value("accel", Some(&accel.to_variant()));
        remove.append_item(&i);
    }
    menu.append_section(None, &remove);
    let detail = gio::Menu::new();
    let i = gio::MenuItem::new(None, None);
    i.set_attribute_value("custom", Some(&"detail".to_variant()));
    detail.append_item(&i);
    menu.append_section(None, &detail);
    menu
}

fn item_popover(item: &Item, group: &gio::SimpleActionGroup) -> gtk::PopoverMenu {
    let pop = gtk::PopoverMenu::from_model(Some(&item_menu()));
    let detail = widgets::label(&item.detail(), &["caption", "dim-label", "numeric"]);
    detail.set_max_width_chars(38);
    detail.set_margin_start(12);
    detail.set_margin_end(12);
    detail.set_margin_top(4);
    detail.set_margin_bottom(4);
    pop.add_child(&detail, "detail");
    pop.insert_action_group("entry", Some(group));
    pop
}

/// A row's menu: the More button, right-click or long-press on the row, and
/// Delete, Shift+Delete, Menu and Shift+F10 while the row has focus.
fn attach_menu(s: &Rc<Session>, row: &adw::ActionRow, item: Item) {
    let group = item_actions(s, &item);
    row.insert_action_group("entry", Some(&group));
    let pop = item_popover(&item, &group);
    pop.connect_closed(|p| p.set_pointing_to(None));
    let btn = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .popover(&pop)
        .tooltip_text("More")
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    row.add_suffix(&btn);

    let at = glib::clone!(
        #[weak]
        btn,
        #[weak]
        pop,
        move |from: Option<gtk::Widget>, x: f64, y: f64| {
            if let Some(p) = from
                .and_then(|w| w.compute_point(&btn, &gtk::graphene::Point::new(x as f32, y as f32)))
            {
                pop.set_pointing_to(Some(&gdk::Rectangle::new(p.x() as i32, p.y() as i32, 1, 1)));
            }
            btn.popup();
        }
    );
    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    let a = at.clone();
    click.connect_pressed(move |g, _, x, y| {
        g.set_state(gtk::EventSequenceState::Claimed);
        a(g.widget(), x, y);
    });
    row.add_controller(click);
    let long = gtk::GestureLongPress::builder().touch_only(true).build();
    long.connect_pressed(move |g, x, y| {
        g.set_state(gtk::EventSequenceState::Claimed);
        at(g.widget(), x, y);
    });
    row.add_controller(long);

    let keys = gtk::ShortcutController::new();
    for (trigger, action) in [("Delete", "entry.trash"), ("<Shift>Delete", "entry.delete")] {
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(trigger),
            Some(gtk::NamedAction::new(action)),
        ));
    }
    keys.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Menu|<Shift>F10"),
        Some(gtk::CallbackAction::new(glib::clone!(
            #[weak]
            btn,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _| {
                btn.popup();
                glib::Propagation::Stop
            }
        ))),
    ));
    row.add_controller(keys);
}

/// The menu for a treemap tile, at the pointer.
fn popup_menu_on(s: &Rc<Session>, item: &Item, on: &gtk::DrawingArea, x: f64, y: f64) {
    let group = item_actions(s, item);
    let pop = item_popover(item, &group);
    pop.set_parent(on);
    pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // Unparented once closed and its action (if any) has run.
    pop.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    pop.popup();
}

fn toast(s: &Session, title: &str, timeout: u32) -> adw::Toast {
    let t = adw::Toast::builder()
        .title(title)
        .use_markup(false)
        .timeout(timeout)
        .build();
    s.ctx.toasts.add_toast(t.clone());
    t
}

fn move_to_trash(s: &Rc<Session>, item: &Item) {
    let path = item.path.clone();
    let (_, fut) = jobs::start(&s.ctx.root, Who::User, move |w, _| w.trash(&path));
    let (s, item) = (s.clone(), item.clone());
    glib::spawn_future_local(async move {
        match fut.await {
            Ok(trashed) => {
                removed(&s, &item);
                let t = adw::Toast::builder()
                    .title(format!("“{}” moved to Trash", item.name()))
                    .use_markup(false)
                    .button_label("Undo")
                    .timeout(8)
                    .build();
                let s2 = s.clone();
                t.connect_button_clicked(move |_| restore(&s2, &trashed, &item.path));
                s.ctx.toasts.add_toast(t);
            }
            Err(e) => {
                toast(&s, &format!("Couldn't move to Trash: {e:#}"), 6);
            }
        }
    });
}

/// Undo a Move to Trash. `shown`: the item's path as the Explorer shows it.
fn restore(s: &Rc<Session>, trashed: &Trashed, shown: &Path) {
    let t = trashed.clone();
    let (_, fut) = jobs::start(&s.ctx.root, Who::User, move |w, _| w.restore(&t));
    let (s, shown) = (s.clone(), shown.to_path_buf());
    glib::spawn_future_local(async move {
        match fut.await {
            Ok(()) => reload_above(&s, &shown),
            Err(e) => {
                toast(&s, &format!("Couldn't restore: {e:#}"), 6);
            }
        }
    });
}

fn confirm_delete(s: &Rc<Session>, item: &Item) {
    let d = adw::AlertDialog::new(
        Some(&format!("Delete “{}” Permanently?", item.name())),
        Some(&item.detail()),
    );
    d.add_response("cancel", "Cancel");
    d.add_response("delete", "Delete");
    d.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    let (s2, item) = (s.clone(), item.clone());
    d.connect_response(None, move |_, r| {
        if r == "delete" {
            delete(&s2, &item);
        }
    });
    d.present(Some(&s.ctx.window));
}

fn delete(s: &Rc<Session>, item: &Item) {
    let path = item.path.clone();
    let (_, fut) = jobs::start(&s.ctx.root, Who::User, move |w, _| w.delete(&path));
    // Big folders take a while: say so if it isn't done at once.
    let done = Rc::new(Cell::new(false));
    let busy: Rc<RefCell<Option<adw::Toast>>> = Rc::default();
    {
        let (s, done, busy, name) = (s.clone(), done.clone(), busy.clone(), item.name());
        glib::timeout_add_local_once(Duration::from_millis(400), move || {
            if !done.get() {
                *busy.borrow_mut() = Some(toast(&s, &format!("Deleting “{name}”…"), 0));
            }
        });
    }
    let (s, item) = (s.clone(), item.clone());
    glib::spawn_future_local(async move {
        let res = fut.await;
        done.set(true);
        if let Some(t) = busy.borrow_mut().take() {
            t.dismiss();
        }
        match res {
            Ok(()) => {
                removed(&s, &item);
                toast(&s, &format!("“{}” deleted", item.name()), 3);
            }
            Err(e) => {
                // Part of it may be gone: measure again.
                reload_above(&s, &item.path);
                toast(&s, &format!("Couldn't delete: {e:#}"), 6);
            }
        }
    });
}

/// Every folder page of the Explorer that is still open.
fn pages(s: &Session) -> Vec<Rc<State>> {
    s.pages.borrow().iter().filter_map(Weak::upgrade).collect()
}

fn is_visible(st: &State) -> bool {
    st.s.ctx.nav.visible_page().and_then(|p| p.tag()).as_deref() == Some(&tag(&st.s, &st.path))
}

/// `item` is gone: take it out of every page and its size out of the
/// folders above it, without measuring again.
fn removed(s: &Session, item: &Item) {
    s.ctx.files_changed.set(true);
    for st in pages(s) {
        let Ok(rel) = item.path.strip_prefix(&st.path) else {
            continue;
        };
        let Some(Component::Normal(first)) = rel.components().next() else {
            continue;
        };
        if let Some(l) = st.listing.borrow_mut().as_mut() {
            let first = first.to_string_lossy();
            if rel.components().count() == 1 {
                l.entries.retain(|e| e.name != first);
            } else if let Some(e) = l.entries.iter_mut().find(|e| e.name == first) {
                e.bytes = e.bytes.saturating_sub(item.bytes);
                e.files = e.files.saturating_sub(item.files);
            }
        }
        if let Some(r) = st.files_result.borrow_mut().as_mut() {
            for list in [&mut r.largest, &mut r.oldest, &mut r.unused]
                .into_iter()
                .flatten()
            {
                list.retain(|f| !f.path.starts_with(&item.path));
            }
            r.files = r.files.saturating_sub(item.files);
            r.bytes = r.bytes.saturating_sub(item.bytes);
        }
        st.shown.set(None);
        if is_visible(&st) {
            redraw_in_place(&st);
        }
    }
}

/// Something under `path` came back or changed unpredictably: measure the
/// folders above it again.
fn reload_above(s: &Session, path: &Path) {
    s.ctx.files_changed.set(true);
    for st in pages(s) {
        if path.starts_with(&st.path) && path != st.path {
            stop(&st);
            *st.listing.borrow_mut() = None;
            *st.files_result.borrow_mut() = None;
            if is_visible(&st) {
                st.in_place.set(true);
                show_current(&st);
            } else {
                st.shown.set(None);
            }
        }
    }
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
    attach_menu(&st.s, &row, Item::file(f));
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

/// Redraw after a change without losing the reader's place: the same scroll
/// position, and keyboard focus on the row now where the focused one was.
fn redraw_in_place(st: &Rc<State>) {
    let adj = st.scroller.vadjustment();
    let at = adj.value();
    let focus = st.scroller.root().and_then(|r| r.focus());
    let focused_row = focus
        .filter(|f| f.is_ancestor(&st.body))
        .and_then(|f| f.ancestor(gtk::ListBoxRow::static_type()))
        .and_then(|r| {
            rows(&st.body)
                .iter()
                .position(|x| x.upcast_ref::<gtk::Widget>() == &r)
        });
    st.shown.set(None);
    show_current(st);
    adj.set_value(at);
    // Again once the new rows are laid out (tick callbacks run before
    // layout, so the second one sees the first frame's).
    let w = Rc::downgrade(st);
    let ticks = Cell::new(0);
    st.scroller.add_tick_callback(move |_, _| {
        ticks.set(ticks.get() + 1);
        if ticks.get() < 2 {
            return glib::ControlFlow::Continue;
        }
        if let Some(st) = w.upgrade() {
            st.scroller.vadjustment().set_value(at);
            let rows = rows(&st.body);
            if let Some(r) = focused_row.and_then(|i| rows.get(i.min(rows.len().saturating_sub(1))))
            {
                r.grab_focus();
            }
        }
        glib::ControlFlow::Break
    });
}

/// The list rows under `w`, top to bottom.
fn rows(w: &impl IsA<gtk::Widget>) -> Vec<gtk::ListBoxRow> {
    let mut out = Vec::new();
    let mut c = w.as_ref().first_child();
    while let Some(child) = c {
        match child.downcast_ref::<gtk::ListBoxRow>() {
            Some(r) => out.push(r.clone()),
            None => out.extend(rows(&child)),
        }
        c = child.next_sibling();
    }
    out
}
