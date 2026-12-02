//! Cleanup flow: checkable suggestions, live dry-run preview via worker::plan,
//! safe apply (user actions as user, root actions via pkexec worker), and
//! step-by-step results showing space freed.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gigamap_core::cleanup::{Action, Outcome, Plan, Runner, Step};
use gigamap_core::report::{Report, human};
use gigamap_core::sandbox::UnsafeToElevate;
use gigamap_core::suggest::{Risk, Suggestion};
use gtk::glib;

use crate::help::{self, Term};
use crate::jobs::{self, RootSlot, Who};
use crate::widgets;

#[derive(Clone)]
pub struct Context {
    pub window: adw::ApplicationWindow,
    pub nav: adw::NavigationView,
    pub root: RootSlot,
    pub elevated: bool,
    pub on_finished: Rc<dyn Fn()>,
}

/// Build the Cleanup selection page for `report.suggestions`.
pub fn build_page(report: &Report, ctx: Context) -> adw::NavigationPage {
    let header = adw::HeaderBar::new();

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
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroller));

    let page = adw::NavigationPage::builder()
        .title("Clean Up")
        .tag("cleanup")
        .child(&tv)
        .build();

    if report.suggestions.is_empty() {
        let sp = adw::StatusPage::builder()
            .icon_name("checkbox-checked-symbolic")
            .title("Nothing to Clean Up")
            .description(
                "Gigamap didn't find any caches, unused runtimes or leftover files worth clearing.",
            )
            .build();
        body.append(&sp);
        return page;
    }

    // Intro card explaining safety guarantees.
    let total_all: u64 = report.suggestions.iter().map(|s| s.bytes).sum();
    let intro = gtk::Box::new(gtk::Orientation::Vertical, 8);
    intro.add_css_class("card");
    intro.add_css_class("disk-hero");

    let intro_top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let intro_title = widgets::label(
        &format!("Up to {} Could Be Freed", human(total_all)),
        &["title-2", "numeric"],
    );
    intro_title.set_hexpand(true);
    intro_top.append(&intro_title);
    intro_top.append(&help::help_button(Term::TrashVsDelete));
    intro.append(&intro_top);
    intro.append(&widgets::label(
        "Pick what you want to clear, then preview every file and command before anything changes. \
         Personal data goes to your Trash; caches and logs are deleted right away.",
        &["dim-label"],
    ));
    body.append(&intro);

    // Bottom action bar: selection summary + Preview Cleanup button.
    let bottom = gtk::ActionBar::new();
    let sel_label = widgets::label("Nothing selected", &["numeric", "dim-label"]);
    sel_label.set_wrap(false);
    bottom.pack_start(&sel_label);

    let preview_btn = gtk::Button::builder()
        .label("Preview Cleanup…")
        .sensitive(false)
        .build();
    preview_btn.add_css_class("suggested-action");
    bottom.pack_end(&preview_btn);
    tv.add_bottom_bar(&bottom);

    let checks: Rc<RefCell<Vec<(Suggestion, gtk::CheckButton)>>> =
        Rc::new(RefCell::new(Vec::new()));

    let update_summary: Rc<dyn Fn()> = {
        let checks = checks.clone();
        let sel_label = sel_label.clone();
        let preview_btn = preview_btn.clone();
        Rc::new(move || {
            let list = checks.borrow();
            let mut count = 0usize;
            let mut bytes = 0u64;
            for (s, cb) in list.iter() {
                if cb.is_active() {
                    count += 1;
                    bytes = bytes.saturating_add(s.bytes);
                }
            }
            if count == 0 {
                sel_label.set_label("Nothing selected");
                preview_btn.set_sensitive(false);
            } else {
                let item_word = if count == 1 { "item" } else { "items" };
                sel_label.set_label(&format!("{count} {item_word} · up to {}", human(bytes)));
                preview_btn.set_sensitive(true);
            }
        })
    };

    let safe: Vec<&Suggestion> = report
        .suggestions
        .iter()
        .filter(|s| s.risk == Risk::Safe)
        .collect();
    let caution: Vec<&Suggestion> = report
        .suggestions
        .iter()
        .filter(|s| s.risk == Risk::Caution)
        .collect();

    if !safe.is_empty() {
        let select_safe = gtk::Button::builder()
            .label("Select All Safe")
            .tooltip_text("Toggle all safe cleanup suggestions")
            .valign(gtk::Align::Center)
            .build();
        select_safe.add_css_class("flat");
        let checks_s = checks.clone();
        let upd_s = update_summary.clone();
        select_safe.connect_clicked(move |btn| {
            let list = checks_s.borrow();
            let all_checked = list
                .iter()
                .filter(|(s, _)| s.risk == Risk::Safe)
                .all(|(_, cb)| cb.is_active());
            let target = !all_checked;
            for (s, cb) in list.iter() {
                if s.risk == Risk::Safe {
                    cb.set_active(target);
                }
            }
            btn.set_label(if target {
                "Clear Safe"
            } else {
                "Select All Safe"
            });
            upd_s();
        });

        let safe_bytes: u64 = safe.iter().map(|s| s.bytes).sum();
        let g = widgets::group(
            &format!("Safe to Clear ({}, {})", safe.len(), human(safe_bytes)),
            Some("Rebuilt or re-downloaded automatically when needed. Nothing personal is lost."),
        );
        g.set_header_suffix(Some(&select_safe));
        for s in safe {
            g.add(&suggestion_row(s, &checks, &update_summary));
        }
        body.append(&g);
    }

    if !caution.is_empty() {
        let caution_bytes: u64 = caution.iter().map(|s| s.bytes).sum();
        let g = widgets::group(
            &format!("Review First ({}, {})", caution.len(), human(caution_bytes)),
            Some(
                "Check the items inside each row before selecting — removing them may not be \
                 reversible or may remove a rollback option.",
            ),
        );
        for s in caution {
            g.add(&suggestion_row(s, &checks, &update_summary));
        }
        body.append(&g);
    }

    // Preview button pushes Step 2
    {
        let checks = checks.clone();
        let ctx_p = ctx.clone();
        preview_btn.connect_clicked(move |_| {
            let selected: Vec<Suggestion> = checks
                .borrow()
                .iter()
                .filter(|(_, cb)| cb.is_active())
                .map(|(s, _)| s.clone())
                .collect();
            if !selected.is_empty() {
                push_preview(selected, ctx_p.clone(), None);
            }
        });
    }

    page
}

fn suggestion_row(
    s: &Suggestion,
    checks: &Rc<RefCell<Vec<(Suggestion, gtk::CheckButton)>>>,
    update_summary: &Rc<dyn Fn()>,
) -> adw::ExpanderRow {
    let needs_root = s.actions.iter().any(|a| a.runner() == Runner::Root);

    let exp = adw::ExpanderRow::builder()
        .title(&s.title)
        .subtitle(&s.detail)
        .use_markup(false)
        .build();

    let cb = gtk::CheckButton::builder()
        .valign(gtk::Align::Center)
        .build();
    let upd = update_summary.clone();
    cb.connect_toggled(move |_| upd());
    exp.add_prefix(&cb);

    let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    right.set_valign(gtk::Align::Center);
    if needs_root {
        right.append(&widgets::pill("Admin", "pill-muted"));
    }
    let risk_pill = match s.risk {
        Risk::Safe => widgets::pill("Safe", "pill-safe"),
        Risk::Caution => widgets::pill("Review", "pill-caution"),
    };
    right.append(&risk_pill);
    let sz = widgets::label(&human(s.bytes), &["numeric"]);
    sz.set_wrap(false);
    right.append(&sz);
    exp.add_suffix(&right);

    // Expanded preview of items that would be touched
    let who_text = if needs_root {
        "Needs administrator password to apply"
    } else {
        "Runs as your user (no password needed)"
    };
    exp.add_row(
        &adw::ActionRow::builder()
            .title("How this runs")
            .subtitle(who_text)
            .use_markup(false)
            .build(),
    );

    let shown = s.items.len().min(20);
    for item in &s.items[..shown] {
        exp.add_row(
            &adw::ActionRow::builder()
                .title(item)
                .use_markup(false)
                .build(),
        );
    }
    if s.items.len() > shown {
        exp.add_row(
            &adw::ActionRow::builder()
                .title(format!("… and {} more items", s.items.len() - shown))
                .use_markup(false)
                .build(),
        );
    }

    checks.borrow_mut().push((s.clone(), cb));
    exp
}

/// Step 2: Plan every selected action via the worker (read-only dry run) and
/// show exact files, commands and bytes before confirming.
pub fn push_preview(selected: Vec<Suggestion>, ctx: Context, on_ready: Option<Box<dyn FnOnce()>>) {
    let header = adw::HeaderBar::new();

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

    let bottom = gtk::ActionBar::new();
    let cancel_btn = gtk::Button::builder().label("Back").build();
    let apply_btn = gtk::Button::builder()
        .label("Clean Up Now")
        .sensitive(false)
        .build();
    apply_btn.add_css_class("destructive-action");
    bottom.pack_start(&cancel_btn);
    bottom.pack_end(&apply_btn);

    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroller));
    tv.add_bottom_bar(&bottom);

    let page = adw::NavigationPage::builder()
        .title("Preview Cleanup")
        .tag("cleanup-preview")
        .child(&tv)
        .build();

    {
        let nav = ctx.nav.clone();
        cancel_btn.connect_clicked(move |_| {
            nav.pop();
        });
    }

    let sp = adw::StatusPage::builder()
        .title("Checking Exact Files to Remove…")
        .description("Dry run only — nothing is being changed.")
        .child(
            &adw::Spinner::builder()
                .width_request(40)
                .height_request(40)
                .halign(gtk::Align::Center)
                .build(),
        )
        .build();
    body.append(&sp);

    ctx.nav.push(&page);

    let actions: Vec<Action> = selected
        .iter()
        .flat_map(|s| s.actions.iter().cloned())
        .collect();
    let who = if ctx.elevated { Who::Root } else { Who::User };
    let (_job, fut) = jobs::start(&ctx.root, who, move |w, _| {
        let mut planned = Vec::new();
        let mut errors = Vec::new();
        for action in actions {
            match w.plan(&action) {
                Ok(p) => planned.push(p),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        Ok((planned, errors))
    });

    glib::spawn_future_local(async move {
        let res = fut.await;
        while let Some(c) = body.first_child() {
            body.remove(&c);
        }

        match res {
            Ok((plans, errors)) => {
                let executable: Vec<Plan> =
                    plans.into_iter().filter(|p| !p.steps.is_empty()).collect();

                let immediate: u64 = executable.iter().map(|p| p.bytes).sum();
                let trashed: u64 = executable.iter().map(|p| p.trash_bytes).sum();
                let needs_root = executable.iter().any(|p| p.runner == Runner::Root);

                // Summary card
                let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
                card.add_css_class("card");
                card.add_css_class("disk-hero");
                let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let headline = if immediate > 0 && trashed > 0 {
                    format!(
                        "Will Free {} + Move {} to Trash",
                        human(immediate),
                        human(trashed)
                    )
                } else if trashed > 0 {
                    format!("Will Move {} to Trash", human(trashed))
                } else {
                    format!("Will Free {}", human(immediate))
                };
                let hl = widgets::label(&headline, &["title-2", "numeric"]);
                hl.set_hexpand(true);
                top.append(&hl);
                top.append(&help::help_button(Term::TrashVsDelete));
                card.append(&top);

                let mut note = format!(
                    "{} action(s) planned against the current state of your disk. Every action \
                     is re-checked right before it runs.",
                    executable.len()
                );
                if needs_root {
                    note.push_str(
                        " Actions marked “Admin” will ask for your administrator password.",
                    );
                }
                card.append(&widgets::label(&note, &["dim-label"]));
                body.append(&card);

                if !errors.is_empty() {
                    let eg = widgets::group(
                        "Skipped",
                        Some("These couldn't be planned right now (for example, an app is open)."),
                    );
                    for err in &errors {
                        let row = adw::ActionRow::builder()
                            .title(err)
                            .use_markup(false)
                            .build();
                        row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
                        eg.add(&row);
                    }
                    body.append(&eg);
                }

                if executable.is_empty() {
                    let sp = adw::StatusPage::builder()
                        .icon_name("checkbox-checked-symbolic")
                        .title("Nothing Left to Remove")
                        .description("The selected items are already gone or skipped.")
                        .build();
                    body.append(&sp);
                } else {
                    let pg = widgets::group(
                        "Exact Cleanup Plan",
                        Some("Expand any action to inspect every file, folder or command."),
                    );
                    for (idx, plan) in executable.iter().enumerate() {
                        let row = plan_expander_row(plan);
                        if idx == 0 {
                            row.set_expanded(true);
                        }
                        pg.add(&row);
                    }
                    body.append(&pg);

                    apply_btn.set_sensitive(true);
                    let ctx_a = ctx.clone();
                    apply_btn.connect_clicked(move |_| {
                        push_apply(executable.clone(), ctx_a.clone());
                    });
                }
            }
            Err(e) => {
                let sp = adw::StatusPage::builder()
                    .icon_name("dialog-error-symbolic")
                    .title("Couldn't Build Preview")
                    .description(format!("{e:#}"))
                    .build();
                body.append(&sp);
            }
        }

        if let Some(cb) = on_ready {
            cb();
        }
    });
}

fn plan_expander_row(plan: &Plan) -> adw::ExpanderRow {
    let size_text = if plan.bytes > 0 && plan.trash_bytes > 0 {
        format!(
            "{} + {} to Trash",
            human(plan.bytes),
            human(plan.trash_bytes)
        )
    } else if plan.trash_bytes > 0 {
        format!("{} to Trash", human(plan.trash_bytes))
    } else {
        human(plan.bytes)
    };
    let who = match &plan.runner {
        Runner::Root => "Needs administrator password",
        Runner::User(u) => &format!("Runs as {u}"),
    };
    let exp = adw::ExpanderRow::builder()
        .title(&plan.title)
        .subtitle(format!("{who} · {} step(s)", plan.steps.len()))
        .use_markup(false)
        .build();

    let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    right.set_valign(gtk::Align::Center);
    if plan.runner == Runner::Root {
        right.append(&widgets::pill("Admin", "pill-muted"));
    }
    let pill = match plan.risk {
        Risk::Safe => widgets::pill("Safe", "pill-safe"),
        Risk::Caution => widgets::pill("Review", "pill-caution"),
    };
    right.append(&pill);
    let sz = widgets::label(&size_text, &["numeric"]);
    sz.set_wrap(false);
    right.append(&sz);
    exp.add_suffix(&right);

    for item in plan.items.iter().take(25) {
        let row = widgets::size_row(&item.label, "", &human(item.bytes), None);
        exp.add_row(&row);
    }
    if plan.items.len() > 25 {
        exp.add_row(
            &adw::ActionRow::builder()
                .title(format!("… and {} more items", plan.items.len() - 25))
                .use_markup(false)
                .build(),
        );
    }
    for step in &plan.steps {
        let (verb, target) = describe_step(step);
        exp.add_row(
            &adw::ActionRow::builder()
                .title(verb)
                .subtitle(target)
                .use_markup(false)
                .build(),
        );
    }
    exp
}

/// Human-readable description of a single cleanup [`Step`].
pub fn describe_step(step: &Step) -> (&'static str, String) {
    match step {
        Step::RemoveContents(p) => ("Empty folder", p.display().to_string()),
        Step::RemoveTree(p) => ("Delete", p.display().to_string()),
        Step::RemoveReadOnlyTree(p) => ("Delete (read-only cache)", p.display().to_string()),
        Step::Run(argv) => ("Run command", argv.join(" ")),
        Step::RunWithWritableSysroot(argv) => {
            ("Run command (private writable /sysroot)", argv.join(" "))
        }
        Step::Trash(p) => ("Move to Trash", p.display().to_string()),
    }
}

/// Step 3: Apply planned actions one by one (user actions as user, root actions
/// via pkexec worker) and display exact results and space freed.
fn push_apply(plans: Vec<Plan>, ctx: Context) {
    let header = adw::HeaderBar::new();

    let body = gtk::Box::new(gtk::Orientation::Vertical, 20);
    body.set_margin_top(20);
    body.set_margin_bottom(32);
    body.set_margin_start(12);
    body.set_margin_end(12);

    let clamp = adw::Clamp::builder().maximum_size(860).child(&body).build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();

    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroller));

    let page = adw::NavigationPage::builder()
        .title("Cleaning Up")
        .tag("cleanup-results")
        .can_pop(false)
        .child(&tv)
        .build();

    let progress_bar = gtk::ProgressBar::builder()
        .show_text(true)
        .fraction(0.0)
        .build();
    let status_lbl = widgets::label("Starting cleanup…", &["heading"]);
    let prog_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    prog_box.add_css_class("card");
    prog_box.add_css_class("disk-hero");
    prog_box.append(&status_lbl);
    prog_box.append(&progress_bar);
    prog_box.append(&widgets::label(
        "Please wait until the running action finishes — Gigamap never stops halfway through a change.",
        &["dim-label", "caption"],
    ));
    body.append(&prog_box);

    ctx.nav.push(&page);

    glib::spawn_future_local(async move {
        let total = plans.len().max(1);
        let mut results: Vec<(Plan, anyhow::Result<Outcome>)> = Vec::with_capacity(plans.len());

        for (idx, plan) in plans.into_iter().enumerate() {
            status_lbl.set_label(&format!(
                "Applying {} of {}: {}…",
                idx + 1,
                total,
                plan.title
            ));
            progress_bar.set_fraction(idx as f64 / total as f64);
            progress_bar.set_text(Some(&format!("{} / {}", idx + 1, total)));

            let who = match plan.runner {
                Runner::Root => Who::Root,
                Runner::User(_) => Who::User,
            };
            let action = plan.action.clone();
            let (_job, fut) = jobs::start(&ctx.root, who, move |w, _| w.apply(&action));
            let res = fut.await;
            if let Err(e) = &res
                && let Some(refusal) = e.downcast_ref::<UnsafeToElevate>()
            {
                let d = adw::AlertDialog::new(
                    Some("Can't Run System Cleanup"),
                    Some(&refusal.to_string()),
                );
                d.add_response("close", "Close");
                d.present(Some(&ctx.window));
            }
            results.push((plan, res));
        }

        page.set_can_pop(true);
        page.set_title("Cleanup Results");
        while let Some(c) = body.first_child() {
            body.remove(&c);
        }

        let summary = summarize_results(&results);

        let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
        hero.add_css_class("card");
        hero.add_css_class("disk-hero");
        let h_top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let icon = gtk::Image::from_icon_name(if summary.failed == 0 {
            "checkbox-checked-symbolic"
        } else {
            "dialog-warning-symbolic"
        });
        h_top.append(&icon);
        let headline = if summary.freed_bytes > 0 && summary.trashed_bytes > 0 {
            format!(
                "Freed {} and Moved {} to Trash",
                human(summary.freed_bytes),
                human(summary.trashed_bytes)
            )
        } else if summary.trashed_bytes > 0 {
            format!("Moved {} to Trash", human(summary.trashed_bytes))
        } else if summary.freed_bytes > 0 {
            format!("Freed {}", human(summary.freed_bytes))
        } else if summary.failed == 0 {
            "Cleanup Finished".to_string()
        } else {
            "Cleanup Finished with Issues".to_string()
        };
        h_top.append(&widgets::label(&headline, &["title-2", "numeric"]));
        hero.append(&h_top);

        let sub = if summary.failed == 0 {
            format!(
                "All {} action(s) completed cleanly. Disk totals will refresh when you return to Overview.",
                summary.succeeded
            )
        } else {
            format!(
                "{} action(s) succeeded, {} had errors. Expand any row below for details.",
                summary.succeeded, summary.failed
            )
        };
        hero.append(&widgets::label(&sub, &["dim-label"]));
        body.append(&hero);

        let g = widgets::group("Action Results", None);
        for (plan, res) in &results {
            match res {
                Ok(outcome) => {
                    let ok = outcome.ok();
                    let exp = adw::ExpanderRow::builder()
                        .title(&outcome.plan.title)
                        .subtitle(if ok {
                            format!("{} step(s) succeeded", outcome.results.len())
                        } else {
                            "One or more steps failed".to_string()
                        })
                        .use_markup(false)
                        .build();
                    exp.add_prefix(&widgets::pill(
                        if ok { "Done" } else { "Partial" },
                        if ok { "pill-safe" } else { "pill-caution" },
                    ));
                    let freed = outcome.plan.bytes.saturating_add(outcome.plan.trash_bytes);
                    let sz = widgets::label(&human(freed), &["numeric"]);
                    sz.set_valign(gtk::Align::Center);
                    sz.set_wrap(false);
                    exp.add_suffix(&sz);

                    for sr in &outcome.results {
                        let (verb, target) = describe_step(&sr.step);
                        let sub = match &sr.message {
                            Some(m) => format!("{target} — {m}"),
                            None => target,
                        };
                        let row = adw::ActionRow::builder()
                            .title(verb)
                            .subtitle(sub)
                            .use_markup(false)
                            .build();
                        row.add_prefix(&gtk::Image::from_icon_name(if sr.ok {
                            "checkbox-checked-symbolic"
                        } else {
                            "dialog-error-symbolic"
                        }));
                        exp.add_row(&row);
                    }
                    g.add(&exp);
                }
                Err(e) => {
                    let row = adw::ActionRow::builder()
                        .title(&plan.title)
                        .subtitle(format!("{e:#}"))
                        .use_markup(false)
                        .build();
                    row.add_prefix(&widgets::pill("Failed", "pill-caution"));
                    g.add(&row);
                }
            }
        }
        body.append(&g);

        let done_btn = gtk::Button::builder()
            .label("Back to Overview")
            .halign(gtk::Align::Center)
            .build();
        done_btn.add_css_class("pill");
        done_btn.add_css_class("suggested-action");
        let nav = ctx.nav.clone();
        let on_finished = ctx.on_finished.clone();
        done_btn.connect_clicked(move |_| {
            nav.pop_to_tag("overview");
            on_finished();
        });
        body.append(&done_btn);
    });
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ResultSummary {
    succeeded: usize,
    failed: usize,
    freed_bytes: u64,
    trashed_bytes: u64,
}

fn summarize_results(results: &[(Plan, anyhow::Result<Outcome>)]) -> ResultSummary {
    let mut s = ResultSummary::default();
    for (_, res) in results {
        match res {
            Ok(outcome) if outcome.ok() => {
                s.succeeded += 1;
                s.freed_bytes = s.freed_bytes.saturating_add(outcome.plan.bytes);
                s.trashed_bytes = s.trashed_bytes.saturating_add(outcome.plan.trash_bytes);
            }
            _ => {
                s.failed += 1;
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use gigamap_core::cleanup;
    use gigamap_core::host::Host;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn cleanup_plan_apply_and_results_in_fake_home() {
        // Test the full plan -> apply -> summarize_results flow against a
        // scratch fake home (never touching real user files on this machine).
        let root = std::env::temp_dir().join(format!("gigamap-gtk-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("etc")).unwrap();
        let uid = fs::metadata(&root).unwrap().uid();
        let home_rel = "home/testuser";
        let home = root.join(home_rel);
        fs::write(
            root.join("etc/passwd"),
            format!("testuser:x:{uid}:{uid}::/{home_rel}:/bin/sh\n"),
        )
        .unwrap();

        // Populate a fake ~/.cache entry and a fake uninstalled Flatpak app data folder.
        let cache_dir = home.join(".cache/dummy-app");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("blob.bin"), vec![42u8; 256 * 1024]).unwrap();

        let app_data = home.join(".var/app/com.example.RemovedApp");
        fs::create_dir_all(&app_data).unwrap();
        fs::write(app_data.join("settings.db"), vec![7u8; 128 * 1024]).unwrap();

        let host = Host::new(&root);

        // 1. Plan both actions (read-only)
        let cache_action = Action::ClearCache {
            user: "testuser".into(),
            entries: Some(vec!["dummy-app".into()]),
        };
        let app_action = Action::RemoveAppData {
            user: "testuser".into(),
            app_ids: vec!["com.example.RemovedApp".into()],
        };
        let p1 = cleanup::plan(&host, &cache_action).expect("plan cache");
        let p2 = cleanup::plan(&host, &app_action).expect("plan app data");
        assert!(p1.bytes >= 200 * 1024);
        assert_eq!(p1.trash_bytes, 0);
        assert!(p2.trash_bytes >= 100 * 1024);
        assert_eq!(p2.bytes, 0);

        // Verify human step descriptions
        assert_eq!(describe_step(&p1.steps[0]).0, "Delete");
        assert_eq!(describe_step(&p2.steps[0]).0, "Move to Trash");

        // 2. Apply both inside the fake home
        let o1 = cleanup::apply(&host, &cache_action).expect("apply cache");
        let o2 = cleanup::apply(&host, &app_action).expect("apply app data");
        assert!(o1.ok());
        assert!(o2.ok());
        assert!(!cache_dir.exists(), "cache entry should be deleted");
        assert!(
            !app_data.exists(),
            "leftover app data should be moved to trash"
        );
        assert!(
            home.join(".local/share/Trash/files/com.example.RemovedApp")
                .exists(),
            "personal app data should appear in fake home Trash"
        );
        assert!(
            fs::metadata(home.join(".local/share/Trash/info/com.example.RemovedApp.trashinfo"))
                .unwrap()
                .size()
                > 0
        );

        // 3. Verify results summary reports freed vs trashed accurately
        let sum = summarize_results(&[(p1, Ok(o1)), (p2, Ok(o2))]);
        assert_eq!(sum.succeeded, 2);
        assert_eq!(sum.failed, 0);
        assert!(sum.freed_bytes >= 200 * 1024);
        assert!(sum.trashed_bytes >= 100 * 1024);

        fs::remove_dir_all(&root).unwrap();
    }
}
