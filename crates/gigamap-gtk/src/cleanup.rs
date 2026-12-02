//! Cleanup: pick suggestions (snapshots one by one), preview exactly what
//! goes (a dry run in the worker), apply, and show what happened, with the
//! space actually freed measured from the disk before and after.
//!
//! Your own files are cleaned by an unprivileged worker running as you;
//! system-wide actions go through the shared administrator worker. Every
//! action is planned again right before it runs (see `cleanup::apply`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adw::prelude::*;
use gigamap_core::balance;
use gigamap_core::cleanup::{Action, Outcome, Plan, Runner, Step, StepResult};
use gigamap_core::report::{Report, human};
use gigamap_core::sandbox::UnsafeToElevate;
use gigamap_core::snapshots;
use gigamap_core::suggest::{Risk, Suggestion};
use gtk::glib;

use crate::help::{self, Term};
use crate::jobs::{self, RootSlot, Who};
use crate::widgets;

#[derive(Clone)]
pub struct Context {
    pub window: adw::ApplicationWindow,
    pub nav: adw::NavigationView,
    pub toasts: adw::ToastOverlay,
    pub root: RootSlot,
    /// The administrator worker is already running (exact sizes unlocked).
    pub elevated: bool,
    /// Go through every step without changing anything (screenshots,
    /// `GIGAMAP_DRY_RUN=1`).
    pub dry_run: bool,
    /// Set while a cleanup runs, so the app doesn't rescan halfway through.
    pub busy: Rc<Cell<bool>>,
    /// Called once a real cleanup finished (rescans the disk).
    pub on_finished: Rc<dyn Fn()>,
}

/// One thing to clean, as chosen on the first page.
#[derive(Clone)]
pub struct Chosen {
    /// The suggestion's title, to name errors.
    pub title: String,
    pub action: Action,
}

// ───────────────────────────── Page 1: choose ─────────────────────────────

/// One suggestion on the page, with its checkboxes.
struct Choice {
    suggestion: Suggestion,
    /// Actions this user can run (other users' files left out).
    runnable: Vec<Action>,
    check: gtk::CheckButton,
    /// Snapshots are chosen one by one.
    picks: Vec<Pick>,
}

struct Pick {
    fs: String,
    uuid: String,
    bytes: u64,
    check: gtk::CheckButton,
}

impl Choice {
    /// What's chosen: the actions to run and the most they could free.
    fn selected(&self) -> (Vec<Action>, u64) {
        if self.picks.is_empty() {
            return if self.check.is_active() && !self.runnable.is_empty() {
                (self.runnable.clone(), self.suggestion.bytes)
            } else {
                (Vec::new(), 0)
            };
        }
        let chosen: Vec<(String, String)> = self
            .picks
            .iter()
            .filter(|p| p.check.is_active())
            .map(|p| (p.fs.clone(), p.uuid.clone()))
            .collect();
        let bytes = self
            .picks
            .iter()
            .filter(|p| p.check.is_active())
            .map(|p| p.bytes)
            .sum();
        (narrow_snapshots(&self.runnable, &chosen), bytes)
    }
}

/// Keep only the chosen snapshots (by filesystem and snapshot UUID) in
/// `DeleteSnapshots` actions; other actions are dropped. Never adds a
/// snapshot that wasn't in the action already.
fn narrow_snapshots(actions: &[Action], chosen: &[(String, String)]) -> Vec<Action> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::DeleteSnapshots { fs, snapshots } => {
                let keep: Vec<String> = snapshots
                    .iter()
                    .filter(|u| chosen.iter().any(|(f, c)| f == fs && c == *u))
                    .cloned()
                    .collect();
                (!keep.is_empty()).then(|| Action::DeleteSnapshots {
                    fs: fs.clone(),
                    snapshots: keep,
                })
            }
            _ => None,
        })
        .collect()
}

/// The name of the user running the app, if the report knows them.
fn me(report: &Report) -> Option<String> {
    let uid = gigamap_core::users::current_uid();
    report
        .users
        .iter()
        .find(|u| u.uid == uid)
        .map(|u| u.name.clone())
}

/// Whether this app can run `a`: system-wide actions (with the password),
/// and actions on the app user's own files.
fn runnable_here(a: &Action, me: Option<&str>) -> bool {
    match a.runner() {
        Runner::Root => true,
        Runner::User(u) => me.is_none_or(|m| m == u),
    }
}

/// Which help topic explains a suggestion, if any.
fn term_for(kind: &str) -> Option<Term> {
    Some(match kind {
        "snapshots" => Term::Snapshot,
        "os-previous" | "os-live-apply" => Term::SystemVersion,
        "os-pinned" => Term::Pinned,
        "os-update-cache" => Term::LayeredPackages,
        "flatpak-unused" | "flatpak-pinned-unused" => Term::Runtime,
        "flatpak-sdks" => Term::Sdk,
        "flatpak-leftover-data" | "empty-trash" => Term::TrashVsDelete,
        "docker-build-cache" => Term::BuildCache,
        "steam-shader-cache" => Term::ShaderCache,
        "crash-dumps" => Term::CrashDump,
        "vm-unused-images" => Term::SparseDisk,
        "balance" => Term::Balance,
        k if k.ends_with("-images") => Term::ContainerImage,
        _ => return None,
    })
}

fn page_shell(
    title: &str,
    tag: &str,
) -> (
    adw::NavigationPage,
    adw::ToolbarView,
    gtk::Box,
    gtk::ScrolledWindow,
) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 20);
    body.set_margin_top(20);
    body.set_margin_bottom(24);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let clamp = adw::Clamp::builder().maximum_size(860).child(&body).build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    tv.set_content(Some(&scroller));
    let page = adw::NavigationPage::builder()
        .title(title)
        .tag(tag)
        .child(&tv)
        .build();
    (page, tv, body, scroller)
}

/// A card at the top of a page: a big headline, an optional help button and
/// a plain explanation below.
fn hero(headline: &str, text: &str, term: Option<Term>) -> (gtk::Box, gtk::Label, gtk::Label) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("card");
    card.add_css_class("disk-hero");
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let hl = widgets::label(headline, &["title-2", "numeric"]);
    hl.set_hexpand(true);
    top.append(&hl);
    if let Some(t) = term {
        top.append(&help::help_button(t));
    }
    card.append(&top);
    let sub = widgets::label(text, &["dim-label"]);
    card.append(&sub);
    (card, hl, sub)
}

fn size_label(bytes: u64) -> gtk::Label {
    let l = widgets::label(&human(bytes), &["numeric"]);
    l.set_wrap(false);
    l.set_valign(gtk::Align::Center);
    l.set_tooltip_text(Some(&widgets::exact_bytes(bytes)));
    l
}

fn risk_pill(risk: Risk) -> gtk::Label {
    let p = match risk {
        Risk::Safe => widgets::pill("Safe", "pill-safe"),
        Risk::Caution => widgets::pill("Review", "pill-caution"),
    };
    p.set_tooltip_text(Some(match risk {
        Risk::Safe => "Comes back by itself when needed; nothing personal is lost",
        Risk::Caution => "Can't be undone, or removes a way back: check what goes first",
    }));
    p
}

/// A padlock: this one is system-wide and asks for the administrator password.
fn admin_icon() -> gtk::Image {
    let i = gtk::Image::from_icon_name("changes-prevent-symbolic");
    i.add_css_class("dim-label");
    i.set_valign(gtk::Align::Center);
    let text = "System-wide: asks for your administrator password";
    i.set_tooltip_text(Some(text));
    i.update_property(&[gtk::accessible::Property::Label(text)]);
    i
}

/// Build the page listing everything that could be cleaned up.
pub fn build_page(report: &Report, ctx: Context) -> adw::NavigationPage {
    let (page, tv, body, _) = page_shell("Clean Up", "cleanup");

    if report.suggestions.is_empty() {
        let sp = adw::StatusPage::builder()
            .icon_name("checkbox-checked-symbolic")
            .title("Nothing to Clean Up")
            .description(
                "Gigamap didn't find any caches, unused runtimes or leftover files worth clearing.",
            )
            .vexpand(true)
            .build();
        body.append(&sp);
        return page;
    }

    let me = me(report);
    // Other people's files are listed but can't be chosen: leave them out of totals.
    let can_run = |s: &Suggestion| s.actions.iter().any(|a| runnable_here(a, me.as_deref()));
    let total_all: u64 = report
        .suggestions
        .iter()
        .filter(|s| can_run(s))
        .map(|s| s.bytes)
        .sum();
    let mut intro = String::from(
        "Pick what to clear, then check the preview: it lists every file, folder and command \
         before anything changes. Personal data goes to your Trash; caches and logs are deleted \
         right away.",
    );
    if !report.privileged && report.filesystems.iter().any(|f| f.is_btrfs()) {
        intro.push_str(" Snapshots are listed once you unlock exact sizes on the overview.");
    }
    let (card, _, _) = hero(
        &format!("Up to {} Could Be Freed", human(total_all)),
        &intro,
        Some(Term::TrashVsDelete),
    );
    body.append(&card);

    // Bottom bar: what's chosen, and the way forward.
    let bottom = gtk::ActionBar::new();
    let sel_label = widgets::label("Nothing selected", &["numeric", "dim-label"]);
    sel_label.set_wrap(false);
    sel_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    bottom.pack_start(&sel_label);
    let preview_btn = gtk::Button::builder()
        .label("Preview…")
        .tooltip_text("See exactly what would be removed. Nothing changes yet.")
        .sensitive(false)
        .build();
    preview_btn.add_css_class("suggested-action");
    bottom.pack_end(&preview_btn);
    tv.add_bottom_bar(&bottom);

    let choices: Rc<RefCell<Vec<Choice>>> = Rc::new(RefCell::new(Vec::new()));
    let update: Rc<dyn Fn()> = {
        let choices = choices.clone();
        let sel_label = sel_label.clone();
        let preview_btn = preview_btn.clone();
        Rc::new(move || {
            let (mut count, mut bytes) = (0usize, 0u64);
            for c in choices.borrow().iter() {
                let (actions, b) = c.selected();
                if !actions.is_empty() {
                    count += 1;
                    bytes = bytes.saturating_add(b);
                }
            }
            if count == 0 {
                sel_label.set_label("Nothing selected");
            } else {
                let word = if count == 1 { "item" } else { "items" };
                sel_label.set_label(&format!("{count} {word} · up to {}", human(bytes)));
            }
            sel_label.set_tooltip_text((count > 0).then(|| widgets::exact_bytes(bytes)).as_deref());
            preview_btn.set_sensitive(count > 0);
        })
    };

    for (risk, title, about) in [
        (
            Risk::Safe,
            "Safe to Clear",
            "Comes back by itself when needed (rebuilt or downloaded again). Nothing personal is \
             lost.",
        ),
        (
            Risk::Caution,
            "Review First",
            "Can't be undone, or removes a way back (an older system version, a snapshot). Open a \
             row to see what's in it before you choose it.",
        ),
    ] {
        let list: Vec<&Suggestion> = report
            .suggestions
            .iter()
            .filter(|s| s.risk == risk)
            .collect();
        if list.is_empty() {
            continue;
        }
        let bytes: u64 = list.iter().filter(|s| can_run(s)).map(|s| s.bytes).sum();
        let g = widgets::group(&format!("{title} · {}", human(bytes)), Some(about));
        if risk == Risk::Safe {
            g.set_header_suffix(Some(&select_all_button(&choices, &update)));
        }
        for s in list {
            g.add(&suggestion_row(report, s, me.as_deref(), &choices, &update));
        }
        body.append(&g);
    }

    let choices_p = choices.clone();
    preview_btn.connect_clicked(move |_| {
        let chosen: Vec<Chosen> = choices_p
            .borrow()
            .iter()
            .flat_map(|c| {
                let title = c.suggestion.title.clone();
                c.selected().0.into_iter().map(move |action| Chosen {
                    title: title.clone(),
                    action,
                })
            })
            .collect();
        if !chosen.is_empty() {
            push_preview(chosen, ctx.clone(), None);
        }
    });

    page
}

fn select_all_button(choices: &Rc<RefCell<Vec<Choice>>>, update: &Rc<dyn Fn()>) -> gtk::Button {
    let btn = gtk::Button::builder()
        .label("Select All")
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    let choices = choices.clone();
    let update = update.clone();
    btn.connect_clicked(move |btn| {
        let list = choices.borrow();
        let safe = || {
            list.iter()
                .filter(|c| c.suggestion.risk == Risk::Safe && c.check.is_sensitive())
        };
        let target = !safe().all(|c| c.check.is_active());
        for c in safe() {
            c.check.set_active(target);
        }
        btn.set_label(if target { "Select None" } else { "Select All" });
        drop(list);
        update();
    });
    btn
}

fn suggestion_row(
    report: &Report,
    s: &Suggestion,
    me: Option<&str>,
    choices: &Rc<RefCell<Vec<Choice>>>,
    update: &Rc<dyn Fn()>,
) -> adw::ExpanderRow {
    let runnable: Vec<Action> = s
        .actions
        .iter()
        .filter(|a| runnable_here(a, me))
        .cloned()
        .collect();
    let others: Vec<String> = s
        .actions
        .iter()
        .filter(|a| !runnable_here(a, me))
        .filter_map(|a| match a.runner() {
            Runner::User(u) => Some(u),
            Runner::Root => None,
        })
        .collect();
    let needs_root = runnable.iter().any(|a| a.runner() == Runner::Root);

    let detail = if s.kind == "snapshots" {
        format!(
            "{} Choose the ones you no longer need below.",
            snapshots::EXPLAIN
        )
    } else {
        widgets::gui_text(&s.detail)
    };
    let exp = adw::ExpanderRow::builder()
        .title(&s.title)
        .subtitle(&detail)
        .use_markup(false)
        .build();

    let check = gtk::CheckButton::builder()
        .valign(gtk::Align::Center)
        .tooltip_text(format!("Clean up: {}", s.title))
        .build();
    check.update_property(&[gtk::accessible::Property::Label(&s.title)]);
    exp.add_prefix(&check);

    let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    right.set_valign(gtk::Align::Center);
    if needs_root {
        right.append(&admin_icon());
    }
    if s.bytes > 0 {
        right.append(&size_label(s.bytes));
    }
    if let Some(t) = term_for(&s.kind) {
        right.append(&help::help_button(t));
    }
    exp.add_suffix(&right);

    exp.add_row(
        &adw::ActionRow::builder()
            .title("How this runs")
            .subtitle(if needs_root {
                "System-wide: asks for your administrator password"
            } else {
                "Runs as you, no password needed"
            })
            .use_markup(false)
            .build(),
    );

    // Snapshots are chosen one by one; everything else as a whole.
    let mut picks = Vec::new();
    for a in &runnable {
        let Action::DeleteSnapshots { fs, snapshots: ids } = a else {
            continue;
        };
        let listed = report
            .filesystems
            .iter()
            .find(|f| &f.fs.uuid == fs)
            .and_then(|f| f.snapshots.as_ref());
        for id in ids {
            let snap = listed.and_then(|l| l.snapshots.iter().find(|x| &x.uuid == id));
            let title = snap.map_or_else(|| id.clone(), snapshots::describe);
            let bytes = snap.and_then(|x| x.exclusive_bytes).unwrap_or(0);
            let row = adw::ActionRow::builder()
                .title(&title)
                .use_markup(false)
                .activatable(true)
                .build();
            if let Some(p) = snap.and_then(|x| x.visible_at.as_ref()) {
                row.set_subtitle(&p.display().to_string());
            }
            let c = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .build();
            c.update_property(&[gtk::accessible::Property::Label(&title)]);
            row.add_prefix(&c);
            row.set_activatable_widget(Some(&c));
            let sz = widgets::label(
                &if bytes > 0 {
                    format!("frees {}", human(bytes))
                } else {
                    "size unknown".into()
                },
                &["numeric", "dim-label"],
            );
            sz.set_wrap(false);
            sz.set_tooltip_text(Some(&widgets::exact_bytes(bytes)));
            row.add_suffix(&sz);
            exp.add_row(&row);
            picks.push(Pick {
                fs: fs.clone(),
                uuid: id.clone(),
                bytes,
                check: c,
            });
        }
    }

    if picks.is_empty() {
        let shown = s.items.len().min(20);
        for item in &s.items[..shown] {
            exp.add_row(
                &adw::ActionRow::builder()
                    .title(item)
                    .use_markup(false)
                    .title_selectable(true)
                    .build(),
            );
        }
        if s.items.len() > shown {
            exp.add_row(
                &adw::ActionRow::builder()
                    .title(format!(
                        "…and {} more (all listed in the preview)",
                        s.items.len() - shown
                    ))
                    .use_markup(false)
                    .build(),
            );
        }
    }

    if !others.is_empty() {
        let names = others.join(", ");
        exp.add_row(
            &adw::ActionRow::builder()
                .title("Not included: other people's files")
                .subtitle(format!(
                    "These belong to {names}. They can clean them up from their own account."
                ))
                .use_markup(false)
                .build(),
        );
    }
    if runnable.is_empty() {
        check.set_sensitive(false);
        check.set_tooltip_text(Some("These are other people's files"));
    }

    // Keep the row's checkbox and the snapshot checkboxes in step.
    let syncing = Rc::new(Cell::new(false));
    if !picks.is_empty() {
        let pick_checks: Vec<gtk::CheckButton> = picks.iter().map(|p| p.check.clone()).collect();
        let (sync, upd) = (syncing.clone(), update.clone());
        let pc = pick_checks.clone();
        check.connect_toggled(move |c| {
            if !sync.replace(true) {
                c.set_inconsistent(false);
                for p in &pc {
                    p.set_active(c.is_active());
                }
                sync.set(false);
            }
            upd();
        });
        for p in &pick_checks {
            let (sync, upd) = (syncing.clone(), update.clone());
            let (all, parent) = (pick_checks.clone(), check.clone());
            p.connect_toggled(move |_| {
                if !sync.replace(true) {
                    let on = all.iter().filter(|x| x.is_active()).count();
                    parent.set_active(on > 0);
                    parent.set_inconsistent(on > 0 && on < all.len());
                    sync.set(false);
                }
                upd();
            });
        }
    } else {
        let upd = update.clone();
        check.connect_toggled(move |_| upd());
    }

    choices.borrow_mut().push(Choice {
        suggestion: s.clone(),
        runnable,
        check,
        picks,
    });
    exp
}

// ───────────────────────────── Page 2: preview ─────────────────────────────

/// For screenshots: what to do once a page is ready.
pub enum Shot {
    /// The preview is shown.
    Preview(Box<dyn FnOnce()>),
    /// Go on to a (dry-run) apply; called once its results are shown.
    Results(Box<dyn FnOnce()>),
}

/// Plan every chosen action (a dry run: nothing changes) and show exactly
/// which files, folders and commands are involved before confirming.
pub fn push_preview(chosen: Vec<Chosen>, ctx: Context, shot: Option<Shot>) {
    let (page, tv, body, _) = page_shell("Preview", "cleanup-preview");

    let bottom = gtk::ActionBar::new();
    let back_btn = gtk::Button::builder().label("Back").build();
    let apply_btn = gtk::Button::builder()
        .label(if ctx.dry_run {
            "Try Cleanup (Dry Run)"
        } else {
            "Clean Up"
        })
        .sensitive(false)
        .build();
    apply_btn.add_css_class("destructive-action");
    bottom.pack_start(&back_btn);
    bottom.pack_end(&apply_btn);
    tv.add_bottom_bar(&bottom);

    let nav = ctx.nav.clone();
    back_btn.connect_clicked(move |_| {
        nav.pop();
    });

    body.append(
        &adw::StatusPage::builder()
            .title("Checking What Would Be Removed…")
            .description("This is a dry run: nothing is changed.")
            .child(
                &adw::Spinner::builder()
                    .width_request(32)
                    .height_request(32)
                    .halign(gtk::Align::Center)
                    .build(),
            )
            .vexpand(true)
            .build(),
    );
    ctx.nav.push(&page);

    // Root actions are planned by the administrator worker if it's already
    // running; otherwise unprivileged, so the preview never asks for a
    // password (applying re-plans as administrator anyway).
    let (as_root, as_user): (Vec<Chosen>, Vec<Chosen>) = chosen
        .into_iter()
        .partition(|c| ctx.elevated && c.action.runner() == Runner::Root);

    glib::spawn_future_local(async move {
        let mut plans: Vec<Plan> = Vec::new();
        let mut errors: Vec<(String, String)> = Vec::new();
        for (who, list) in [(Who::User, as_user), (Who::Root, as_root)] {
            if list.is_empty() {
                continue;
            }
            let titles: Vec<String> = list.iter().map(|c| c.title.clone()).collect();
            let actions: Vec<Action> = list.into_iter().map(|c| c.action).collect();
            let (_job, fut) = jobs::start(&ctx.root, who, move |w, _| {
                Ok(actions
                    .iter()
                    .map(|a| w.plan(a).map_err(|e| format!("{e:#}")))
                    .collect::<Vec<_>>())
            });
            match fut.await {
                Ok(results) => {
                    for (title, r) in titles.into_iter().zip(results) {
                        match r {
                            Ok(p) => plans.push(p),
                            Err(e) => errors.push((title, worker_text(&e))),
                        }
                    }
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    errors.extend(titles.into_iter().map(|t| (t, e.clone())));
                }
            }
        }

        while let Some(c) = body.first_child() {
            body.remove(&c);
        }
        let (plans, empty): (Vec<Plan>, Vec<Plan>) =
            plans.into_iter().partition(|p| !p.steps.is_empty());
        fill_preview(&body, &plans, &empty, &errors, ctx.dry_run);

        if !plans.is_empty() {
            apply_btn.set_sensitive(true);
            apply_btn.grab_focus();
            let (ctx_a, plans_a) = (ctx.clone(), plans.clone());
            apply_btn
                .connect_clicked(move |b| confirm_and_apply(b, plans_a.clone(), ctx_a.clone()));
        }
        match shot {
            Some(Shot::Preview(cb)) => cb(),
            Some(Shot::Results(cb)) if ctx.dry_run && !plans.is_empty() => {
                push_apply(plans, ctx, Some(cb))
            }
            Some(Shot::Results(cb)) => cb(),
            None => {}
        }
    });
}

/// "worker: " is how the worker's own errors arrive; users don't need it.
fn worker_text(e: &str) -> String {
    e.strip_prefix("worker: ").unwrap_or(e).to_string()
}

fn fill_preview(
    body: &gtk::Box,
    plans: &[Plan],
    empty: &[Plan],
    errors: &[(String, String)],
    dry_run: bool,
) {
    let now: u64 = plans.iter().map(|p| p.bytes).sum();
    let trash: u64 = plans.iter().map(|p| p.trash_bytes).sum();
    let needs_root = plans.iter().any(|p| p.runner == Runner::Root);
    let headline = match (now, trash) {
        (0, 0) if plans.is_empty() => "Nothing Left to Remove".to_string(),
        (0, 0) => "Ready to Clean Up".to_string(),
        (n, 0) => format!("Frees {}", human(n)),
        (0, t) => format!("Moves {} to the Trash", human(t)),
        (n, t) => format!("Frees {} and Moves {} to the Trash", human(n), human(t)),
    };
    let mut note = String::from(
        "Worked out from your disk as it is right now. Each action is checked again just \
         before it runs, so anything that changed in the meantime is handled safely.",
    );
    if trash > 0 {
        note.push_str(" Things moved to the Trash can be restored; their space comes back once you empty the Trash.");
    }
    if needs_root {
        note.push_str(
            " System-wide actions (marked with a padlock) ask for your administrator password.",
        );
    }
    if dry_run {
        note.push_str(" Dry run: the next step only pretends, nothing is changed.");
    }
    let (card, hl, _) = hero(&headline, &note, Some(Term::TrashVsDelete));
    hl.set_tooltip_text(Some(&format!(
        "Deleted: {}\nTo the Trash: {}",
        widgets::exact_bytes(now),
        widgets::exact_bytes(trash)
    )));
    body.append(&card);

    if !errors.is_empty() || !empty.is_empty() {
        let g = widgets::group(
            "Left Out",
            Some("These can't be cleaned up right now. Nothing in them will be touched."),
        );
        for (title, err) in errors {
            let row = adw::ActionRow::builder()
                .title(title)
                .subtitle(err)
                .use_markup(false)
                .subtitle_selectable(true)
                .build();
            let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
            icon.add_css_class("finding-warning-icon");
            row.add_prefix(&icon);
            g.add(&row);
        }
        for p in empty {
            g.add(
                &adw::ActionRow::builder()
                    .title(&p.title)
                    .subtitle("Already gone: nothing left to remove")
                    .use_markup(false)
                    .build(),
            );
        }
        body.append(&g);
    }

    if plans.is_empty() {
        return;
    }
    let g = widgets::group(
        "Exactly What Happens",
        Some("Open an action to see every item with its size, and each step in order."),
    );
    for (i, plan) in plans.iter().enumerate() {
        let row = plan_row(plan);
        row.set_expanded(i == 0 && plans.len() == 1);
        g.add(&row);
    }
    body.append(&g);
}

fn plan_size_text(plan: &Plan) -> String {
    match (plan.bytes, plan.trash_bytes) {
        (n, 0) => human(n),
        (0, t) => format!("{} to Trash", human(t)),
        (n, t) => format!("{} + {} to Trash", human(n), human(t)),
    }
}

fn plan_row(plan: &Plan) -> adw::ExpanderRow {
    let who = match &plan.runner {
        Runner::Root => "System-wide, asks for your password".to_string(),
        Runner::User(u) => format!("Runs as {u}"),
    };
    let steps = plan.steps.len();
    let exp = adw::ExpanderRow::builder()
        .title(&plan.title)
        .subtitle(format!(
            "{who} · {} item{} · {steps} step{}{}",
            plan.items.len(),
            if plan.items.len() == 1 { "" } else { "s" },
            if steps == 1 { "" } else { "s" },
            if plan.trash_bytes > 0 {
                " · goes to the Trash"
            } else {
                ""
            },
        ))
        .use_markup(false)
        .build();

    let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    right.set_valign(gtk::Align::Center);
    if plan.runner == Runner::Root {
        right.append(&admin_icon());
    }
    if plan.risk == Risk::Caution {
        right.append(&risk_pill(plan.risk));
    }
    let sz = widgets::label(
        &human(plan.bytes.saturating_add(plan.trash_bytes)),
        &["numeric"],
    );
    sz.set_wrap(false);
    sz.set_tooltip_text(Some(&widgets::exact_bytes(
        plan.bytes.saturating_add(plan.trash_bytes),
    )));
    right.append(&sz);
    exp.add_suffix(&right);

    const SHOWN: usize = 50;
    for item in plan.items.iter().take(SHOWN) {
        let row = widgets::size_row(&item.label, "", &human(item.bytes), None);
        row.set_title_selectable(true);
        row.set_tooltip_text(Some(&widgets::exact_bytes(item.bytes)));
        exp.add_row(&row);
    }
    if plan.items.len() > SHOWN {
        let rest: u64 = plan.items[SHOWN..].iter().map(|i| i.bytes).sum();
        exp.add_row(&widgets::size_row(
            &format!("…and {} more", plan.items.len() - SHOWN),
            "",
            &human(rest),
            None,
        ));
    }
    for (i, step) in plan.steps.iter().enumerate() {
        let (verb, target) = describe_step(step);
        let row = adw::ActionRow::builder()
            .title(format!("Step {}: {verb}", i + 1))
            .subtitle(&target)
            .use_markup(false)
            .subtitle_selectable(true)
            .build();
        row.add_css_class("property");
        exp.add_row(&row);
    }
    exp
}

/// Plain description of a single cleanup [`Step`]: what happens, and to what.
pub fn describe_step(step: &Step) -> (&'static str, String) {
    match step {
        Step::RemoveContents(p) => ("Empty this folder", p.display().to_string()),
        Step::RemoveTree(p) => ("Delete", p.display().to_string()),
        Step::RemoveReadOnlyTree(p) => ("Delete (write-protected cache)", p.display().to_string()),
        Step::Run(argv) => ("Run command", argv.join(" ")),
        Step::RunWithWritableSysroot(argv) => (
            "Run command (system folder unlocked for this command only)",
            argv.join(" "),
        ),
        Step::Trash(p) => ("Move to Trash", p.display().to_string()),
        Step::Dedupe { keep, copies } => (
            "Store identical copies once (nothing is deleted)",
            format!(
                "{} ← {}",
                keep.display(),
                copies
                    .iter()
                    .map(|c| c.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
    }
}

/// Things that can't be brought back get one more question first.
fn confirm_and_apply(button: &gtk::Button, plans: Vec<Plan>, ctx: Context) {
    let risky: Vec<&Plan> = plans.iter().filter(|p| p.risk == Risk::Caution).collect();
    if risky.is_empty() || ctx.dry_run {
        push_apply(plans, ctx, None);
        return;
    }
    let names: Vec<String> = risky.iter().map(|p| format!("• {}", p.title)).collect();
    let d = adw::AlertDialog::new(
        Some("Remove for Good?"),
        Some(&format!(
            "These can't be brought back afterwards:\n{}",
            names.join("\n")
        )),
    );
    d.add_response("cancel", "Cancel");
    d.add_response("apply", "Clean Up");
    d.set_response_appearance("apply", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    d.connect_response(None, move |_, r| {
        if r == "apply" {
            push_apply(plans.clone(), ctx.clone(), None);
        }
    });
    d.present(Some(button));
}

// ───────────────────────────── Page 3: apply and results ─────────────────────────────

/// How one action ended.
enum Done {
    Ran(Outcome),
    Failed(String),
    Skipped(String),
}

/// Free space on one disk at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Free {
    key: String,
    name: String,
    free: u64,
}

/// Free space on every disk the report knows (fast: no folder walk).
async fn measure(root: &RootSlot) -> Option<Vec<Free>> {
    let (_job, fut) = jobs::start(root, Who::User, |w, _| w.report(false, None, |_| {}));
    let r = fut.await.ok()?;
    let mut out: Vec<Free> = r
        .filesystems
        .iter()
        .map(|f| Free {
            key: f.fs.uuid.clone(),
            name: f.name(),
            free: f.free_estimate,
        })
        .collect();
    out.extend(r.other_volumes.iter().map(|v| Free {
        key: v.source.clone(),
        name: v.mount_point.display().to_string(),
        free: v.available,
    }));
    Some(out)
}

/// How much free space grew on each disk, largest first. Disks whose free
/// space shrank (something else was writing) count as 0, so the total is
/// never less than what any one disk gained.
fn gains(before: &[Free], after: &[Free]) -> Vec<(String, u64, u64)> {
    let mut v: Vec<(String, u64, u64)> = after
        .iter()
        .filter_map(|a| {
            let b = before.iter().find(|b| b.key == a.key)?;
            Some((a.name.clone(), b.free, a.free))
        })
        .collect();
    v.sort_by_key(|(_, b, a)| std::cmp::Reverse(a.saturating_sub(*b)));
    v
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    succeeded: usize,
    partial: usize,
    failed: usize,
    skipped: usize,
    /// What the plans said would be deleted / moved to the Trash, for the
    /// actions that fully succeeded.
    estimated: u64,
    trashed: u64,
}

fn summarize(results: &[(Plan, Done)]) -> Summary {
    let mut s = Summary::default();
    for (_, d) in results {
        match d {
            Done::Ran(o) if o.ok() => {
                s.succeeded += 1;
                s.estimated = s.estimated.saturating_add(o.plan.bytes);
                s.trashed = s.trashed.saturating_add(o.plan.trash_bytes);
            }
            Done::Ran(_) => s.partial += 1,
            Done::Failed(_) => s.failed += 1,
            Done::Skipped(_) => s.skipped += 1,
        }
    }
    s
}

/// Pretend to run a plan: every step "succeeds" without doing anything.
fn dry_outcome(plan: &Plan) -> Outcome {
    Outcome {
        plan: plan.clone(),
        results: plan
            .steps
            .iter()
            .map(|step| StepResult {
                step: step.clone(),
                ok: true,
                message: Some("dry run, not done".into()),
            })
            .collect(),
    }
}

fn balance_text(p: &balance::Progress) -> String {
    format!(
        "Step {} of {}: tidying chunks less than {}% full ({} of {} done) · {} unreserved",
        p.step + 1,
        p.steps,
        p.dusage,
        p.completed,
        p.expected.max(p.completed),
        human(p.unallocated)
    )
}

/// Run the plans one by one (your own files first, then system-wide ones),
/// then show what happened and measure how much space came back.
fn push_apply(mut plans: Vec<Plan>, ctx: Context, on_shown: Option<Box<dyn FnOnce()>>) {
    // Your own files first: the password prompt (if any) comes once, last.
    plans.sort_by_key(|p| p.runner == Runner::Root);

    let (page, _tv, body, _) = page_shell("Cleaning Up", "cleanup-results");
    page.set_can_pop(false);

    let status = widgets::label("Starting…", &["heading"]);
    let bar = gtk::ProgressBar::builder().show_text(true).build();
    let detail = widgets::label("", &["dim-label", "caption", "numeric"]);
    detail.set_visible(false);
    let stop_btn = gtk::Button::builder()
        .label("Stop After This Step")
        .halign(gtk::Align::Start)
        .tooltip_text("Finish the step that's running, then skip the rest")
        .build();
    let card = gtk::Box::new(gtk::Orientation::Vertical, 12);
    card.add_css_class("card");
    card.add_css_class("disk-hero");
    card.append(&status);
    card.append(&bar);
    card.append(&detail);
    card.append(&widgets::label(
        if ctx.dry_run {
            "Dry run: nothing is being changed."
        } else {
            "A step that has started always finishes, so nothing is left half done."
        },
        &["dim-label", "caption"],
    ));
    card.append(&stop_btn);
    body.append(&card);

    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        stop_btn.connect_clicked(move |b| {
            stop.store(true, Relaxed);
            b.set_sensitive(false);
            b.set_label("Stopping…");
        });
    }

    ctx.busy.set(true);
    ctx.nav.push(&page);

    glib::spawn_future_local(async move {
        let before = measure(&ctx.root).await;
        let total = plans.len();
        let mut results: Vec<(Plan, Done)> = Vec::with_capacity(total);
        let mut no_root: Option<String> = None;

        for (i, plan) in plans.into_iter().enumerate() {
            status.set_label(&format!("{} of {total}: {}", i + 1, plan.title));
            bar.set_fraction(i as f64 / total as f64);
            bar.set_text(Some(&format!("{} of {total}", i + 1)));
            let is_root = plan.runner == Runner::Root;
            if stop.load(Relaxed) {
                results.push((
                    plan,
                    Done::Skipped("You stopped the cleanup before this".into()),
                ));
                continue;
            }
            if let (true, Some(why)) = (is_root, &no_root) {
                results.push((plan, Done::Skipped(why.clone())));
                continue;
            }
            if ctx.dry_run {
                glib::timeout_future(Duration::from_millis(150)).await;
                let o = dry_outcome(&plan);
                results.push((plan, Done::Ran(o)));
                continue;
            }

            let action = plan.action.clone();
            let progress: Arc<Mutex<Option<balance::Progress>>> = Arc::default();
            let tick = {
                let (progress, detail) = (progress.clone(), detail.clone());
                glib::timeout_add_local(Duration::from_millis(250), move || {
                    if let Some(p) = progress.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        detail.set_label(&balance_text(p));
                        detail.set_visible(true);
                    }
                    glib::ControlFlow::Continue
                })
            };
            let (p2, s2) = (progress.clone(), stop.clone());
            let who = if is_root { Who::Root } else { Who::User };
            let (_job, fut) = jobs::start(&ctx.root, who, move |w, _| {
                w.apply_with_progress(&action, |p| {
                    *p2.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
                    !s2.load(Relaxed)
                })
            });
            let res = fut.await;
            tick.remove();
            detail.set_visible(false);

            match res {
                Ok(o) => results.push((plan, Done::Ran(o))),
                Err(e) => {
                    // No administrator worker after a failure: the password
                    // wasn't given (or the app can't ask). Don't ask again
                    // for every remaining action.
                    let root_gone =
                        is_root && ctx.root.lock().unwrap_or_else(|e| e.into_inner()).is_none();
                    if let Some(refusal) = e.downcast_ref::<UnsafeToElevate>() {
                        let d = adw::AlertDialog::new(
                            Some("Can't Run System-Wide Cleanups"),
                            Some(&refusal.to_string()),
                        );
                        d.add_response("close", "Close");
                        d.present(Some(&ctx.window));
                    }
                    if root_gone {
                        no_root =
                            Some("Skipped: needs administrator access, which wasn't given".into());
                    }
                    results.push((plan, Done::Failed(worker_text(&format!("{e:#}")))));
                }
            }
        }
        bar.set_fraction(1.0);
        ctx.busy.set(false);
        if !ctx.dry_run && results.iter().any(|(_, d)| matches!(d, Done::Ran(_))) {
            (ctx.on_finished)();
        }

        page.set_can_pop(true);
        page.set_title(if ctx.dry_run {
            "Dry Run Results"
        } else {
            "Cleanup Results"
        });
        while let Some(c) = body.first_child() {
            body.remove(&c);
        }
        show_results(&body, &page, &results, before, &ctx, on_shown);
    });
}

fn show_results(
    body: &gtk::Box,
    page: &adw::NavigationPage,
    results: &[(Plan, Done)],
    before: Option<Vec<Free>>,
    ctx: &Context,
    mut on_shown: Option<Box<dyn FnOnce()>>,
) {
    let s = summarize(results);
    let problems = s.partial + s.failed + s.skipped;
    let headline = if ctx.dry_run {
        "Dry Run Finished".to_string()
    } else if problems == 0 {
        "Cleanup Finished".to_string()
    } else {
        "Cleanup Finished With Problems".to_string()
    };
    let mut lines = Vec::new();
    if ctx.dry_run {
        lines.push("Nothing was changed. A real cleanup would do the steps below.".to_string());
    }
    if s.estimated > 0 {
        lines.push(format!(
            "Expected to free: {} (from the preview).",
            human(s.estimated)
        ));
    }
    if s.trashed > 0 {
        lines.push(format!(
            "Moved {} to the Trash: you can restore it from Files, and its space comes back once \
             you empty the Trash.",
            human(s.trashed)
        ));
    }
    let mut counts = vec![format!(
        "{} {}",
        s.succeeded,
        if ctx.dry_run { "tried" } else { "done" }
    )];
    for (n, what) in [
        (s.partial, "partly done"),
        (s.failed, "failed"),
        (s.skipped, "skipped"),
    ] {
        if n > 0 {
            counts.push(format!("{n} {what}"));
        }
    }
    lines.push(format!("{}.", counts.join(", ")));
    let (card, hl, _) = hero(&headline, &lines.join(" "), None);
    let icon = gtk::Image::from_icon_name(if problems == 0 {
        "object-select-symbolic"
    } else {
        "dialog-warning-symbolic"
    });
    icon.add_css_class(if problems == 0 { "success" } else { "warning" });
    icon.set_pixel_size(24);
    if let Some(top) = card.first_child().and_downcast::<gtk::Box>() {
        top.prepend(&icon);
    }
    body.append(&card);

    // Measured: free space before and after, refreshed for a little while
    // since btrfs hands space back in the background.
    let measured = widgets::group(
        "Space Actually Freed",
        Some(
            "Measured on the disk before and after. Btrfs can take up to a minute to hand space \
             back, and other programs writing at the same time change this too.",
        ),
    );
    let rows = gtk::ListBox::new();
    rows.add_css_class("boxed-list");
    rows.set_selection_mode(gtk::SelectionMode::None);
    measured.add(&rows);
    body.append(&measured);

    let g = widgets::group("What Happened", None);
    for (plan, done) in results {
        g.add(&result_row(plan, done, ctx.dry_run));
    }
    body.append(&g);

    let buttons = adw::WrapBox::builder()
        .child_spacing(12)
        .line_spacing(12)
        .justify(adw::JustifyMode::None)
        .halign(gtk::Align::Center)
        .build();
    let copy_btn = gtk::Button::builder()
        .label("Copy Details")
        .tooltip_text("Copy every step and its result as text")
        .build();
    copy_btn.add_css_class("pill");
    let (toasts, log) = (ctx.toasts.clone(), results_text(results, ctx.dry_run));
    copy_btn.connect_clicked(move |b| widgets::copy_text(b, &toasts, &log, "Details copied"));
    let done_btn = gtk::Button::builder().label("Back to Overview").build();
    done_btn.add_css_class("pill");
    done_btn.add_css_class("suggested-action");
    let nav = ctx.nav.clone();
    done_btn.connect_clicked(move |_| {
        nav.pop_to_tag("overview");
    });
    buttons.append(&copy_btn);
    buttons.append(&done_btn);
    body.append(&buttons);
    done_btn.grab_focus();

    let Some(before) = before else {
        rows.append(
            &adw::ActionRow::builder()
                .title("Couldn't measure free space")
                .build(),
        );
        if let Some(cb) = on_shown {
            cb();
        }
        return;
    };
    let root = ctx.root.clone();
    let page = page.downgrade();
    let hl = hl.clone();
    let dry = ctx.dry_run;
    glib::spawn_future_local(async move {
        // Right away, then every 5 s for half a minute.
        for round in 0..7 {
            if round > 0 {
                glib::timeout_future_seconds(5).await;
            }
            if page.upgrade().is_none_or(|p| p.root().is_none()) {
                return;
            }
            let Some(after) = measure(&root).await else {
                continue;
            };
            let g = gains(&before, &after);
            let total: u64 = g.iter().map(|(_, b, a)| a.saturating_sub(*b)).sum();
            if !dry && total > 0 {
                hl.set_label(&format!("Freed {}", human(total)));
                hl.set_tooltip_text(Some(&widgets::exact_bytes(total)));
            }
            while let Some(c) = rows.first_child() {
                rows.remove(&c);
            }
            for (name, b, a) in &g {
                let gain = a.saturating_sub(*b);
                let row = adw::ActionRow::builder()
                    .title(name)
                    .subtitle(format!(
                        "Free before: {} ({})\nFree now: {} ({})",
                        human(*b),
                        widgets::exact_bytes(*b),
                        human(*a),
                        widgets::exact_bytes(*a)
                    ))
                    .use_markup(false)
                    .subtitle_selectable(true)
                    .build();
                let l = widgets::label(
                    &if gain > 0 {
                        format!("+{}", human(gain))
                    } else {
                        "no change".into()
                    },
                    &["numeric", if gain > 0 { "heading" } else { "dim-label" }],
                );
                l.set_wrap(false);
                l.set_valign(gtk::Align::Center);
                row.add_suffix(&l);
                rows.append(&row);
            }
            if let Some(cb) = on_shown.take() {
                cb();
            }
        }
    });
}

/// Every action, step and result as plain text, for pasting elsewhere.
fn results_text(results: &[(Plan, Done)], dry_run: bool) -> String {
    let mut out = String::new();
    if dry_run {
        out.push_str("Dry run: nothing was changed.\n");
    }
    for (plan, done) in results {
        let state = match done {
            Done::Ran(o) if o.ok() => "done".to_string(),
            Done::Ran(_) => "partly done".to_string(),
            Done::Failed(e) => format!("failed: {e}"),
            Done::Skipped(why) => format!("skipped: {why}"),
        };
        out.push_str(&format!(
            "{} ({} deleted, {} to Trash): {state}\n",
            plan.title,
            widgets::exact_bytes(plan.bytes),
            widgets::exact_bytes(plan.trash_bytes)
        ));
        if let Done::Ran(o) = done {
            for r in &o.results {
                let (verb, target) = describe_step(&r.step);
                let mark = if r.ok { "ok" } else { "FAILED" };
                out.push_str(&format!("  [{mark}] {verb}: {target}\n"));
                if let Some(m) = &r.message {
                    out.push_str(&format!("         {m}\n"));
                }
            }
        }
    }
    out
}

fn result_row(plan: &Plan, done: &Done, dry_run: bool) -> adw::ExpanderRow {
    let (pill, sub) = match done {
        Done::Ran(o) if dry_run => (
            widgets::pill("Dry Run", "pill-muted"),
            format!(
                "Would remove {} · {} step{}",
                plan_size_text(&o.plan),
                o.results.len(),
                if o.results.len() == 1 { "" } else { "s" }
            ),
        ),
        Done::Ran(o) if o.ok() => (
            widgets::pill("Done", "pill-safe"),
            format!(
                "{} · {} step{} done",
                plan_size_text(&o.plan),
                o.results.len(),
                if o.results.len() == 1 { "" } else { "s" }
            ),
        ),
        Done::Ran(o) => {
            let bad = o.results.iter().filter(|r| !r.ok).count();
            (
                widgets::pill("Partly", "pill-caution"),
                format!("{bad} of {} steps didn't work", o.results.len()),
            )
        }
        Done::Failed(e) => (widgets::pill("Failed", "pill-caution"), e.clone()),
        Done::Skipped(why) => (widgets::pill("Skipped", "pill-muted"), why.clone()),
    };
    let exp = adw::ExpanderRow::builder()
        .title(&plan.title)
        .subtitle(&sub)
        .use_markup(false)
        .build();
    exp.add_prefix(&pill);
    let Done::Ran(o) = done else {
        exp.set_enable_expansion(false);
        return exp;
    };
    for r in &o.results {
        let (verb, target) = describe_step(&r.step);
        let row = adw::ActionRow::builder()
            .title(verb)
            .subtitle(match &r.message {
                Some(m) => format!("{target}\n{m}"),
                None => target,
            })
            .use_markup(false)
            .subtitle_selectable(true)
            .build();
        let icon = gtk::Image::from_icon_name(if r.ok {
            "object-select-symbolic"
        } else {
            "dialog-error-symbolic"
        });
        if !r.ok {
            icon.add_css_class("error");
        }
        row.add_prefix(&icon);
        exp.add_row(&row);
    }
    exp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snaps(fs: &str, ids: &[&str]) -> Action {
        Action::DeleteSnapshots {
            fs: fs.into(),
            snapshots: ids.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn pick(fs: &str, id: &str) -> (String, String) {
        (fs.into(), id.into())
    }

    #[test]
    fn narrowing_keeps_only_chosen_snapshots_on_the_right_disk() {
        let actions = vec![snaps("fs1", &["a", "b", "c"]), snaps("fs2", &["a", "d"])];
        // "a" chosen on fs2 only: fs1's "a" (same UUID text) must stay.
        let got = narrow_snapshots(&actions, &[pick("fs2", "a"), pick("fs1", "c")]);
        assert_eq!(got, vec![snaps("fs1", &["c"]), snaps("fs2", &["a"])]);
        // Nothing chosen: nothing to delete (never "all").
        assert!(narrow_snapshots(&actions, &[]).is_empty());
        // A pick that isn't in the suggestion is never added.
        assert!(narrow_snapshots(&actions, &[pick("fs1", "zzz")]).is_empty());
        // Other actions are dropped, not passed through.
        let other = Action::ClearUpdateCache;
        assert!(narrow_snapshots(&[other], &[pick("fs1", "a")]).is_empty());
    }

    #[test]
    fn other_users_files_are_not_runnable() {
        let mine = Action::EmptyTrash { user: "me".into() };
        let theirs = Action::EmptyTrash {
            user: "them".into(),
        };
        assert!(runnable_here(&mine, Some("me")));
        assert!(!runnable_here(&theirs, Some("me")));
        assert!(runnable_here(&Action::ClearUpdateCache, Some("me")));
    }

    #[test]
    fn freed_space_counts_each_disk_once_and_ignores_shrinking_ones() {
        let f = |key: &str, free| Free {
            key: key.into(),
            name: key.into(),
            free,
        };
        let before = vec![f("a", 100), f("b", 50), f("gone", 10)];
        let after = vec![f("a", 160), f("b", 40), f("new", 999)];
        let g = gains(&before, &after);
        let total: u64 = g.iter().map(|(_, b, a)| a.saturating_sub(*b)).sum();
        assert_eq!(total, 60);
        assert_eq!(g[0].0, "a");
        assert_eq!(g.len(), 2);
    }

    #[test]
    fn only_fully_successful_actions_count_as_freed() {
        let plan = |bytes, trash_bytes| Plan {
            action: Action::ClearUpdateCache,
            title: String::new(),
            risk: Risk::Safe,
            runner: Runner::Root,
            bytes,
            trash_bytes,
            items: Vec::new(),
            steps: vec![Step::Run(vec!["true".into()])],
        };
        let failed_step = |p: &Plan| Outcome {
            plan: p.clone(),
            results: vec![StepResult {
                step: p.steps[0].clone(),
                ok: false,
                message: None,
            }],
        };
        let (a, b, c, d) = (plan(10, 0), plan(0, 5), plan(7, 0), plan(3, 0));
        let results = vec![
            (a.clone(), Done::Ran(dry_outcome(&a))),
            (b.clone(), Done::Ran(dry_outcome(&b))),
            (c.clone(), Done::Ran(failed_step(&c))),
            (d.clone(), Done::Failed("no".into())),
            (d.clone(), Done::Skipped("stopped".into())),
        ];
        let s = summarize(&results);
        assert_eq!(
            s,
            Summary {
                succeeded: 2,
                partial: 1,
                failed: 1,
                skipped: 1,
                estimated: 10,
                trashed: 5,
            }
        );
    }
}
