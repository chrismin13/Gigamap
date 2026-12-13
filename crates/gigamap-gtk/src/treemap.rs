//! Squarified treemap layout and interactive GTK DrawingArea widget.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gigamap_core::report::human;

use crate::widgets;

/// Distinct, accessible GNOME-palette colors for treemap tiles.
pub const PALETTE: &[(f64, f64, f64)] = &[
    (0.208, 0.518, 0.894), // Blue 3
    (0.180, 0.761, 0.494), // Green 3
    (0.569, 0.255, 0.675), // Purple 3
    (0.902, 0.380, 0.000), // Orange 4
    (0.898, 0.647, 0.039), // Yellow 5
    (0.102, 0.373, 0.706), // Blue 5
    (0.753, 0.110, 0.157), // Red 4
    (0.149, 0.635, 0.412), // Green 4
    (0.380, 0.208, 0.514), // Purple 5
    (0.710, 0.514, 0.353), // Brown 2
    (0.384, 0.627, 0.918), // Blue 2
    (0.525, 0.369, 0.235), // Brown 3
];

pub fn tile_color(index: usize, is_dir: bool) -> (f64, f64, f64) {
    let base = PALETTE[index % PALETTE.len()];
    if is_dir {
        base
    } else {
        // Slightly muted tone for files so folders stand out visually.
        (
            base.0 * 0.75 + 0.12,
            base.1 * 0.75 + 0.12,
            base.2 * 0.75 + 0.12,
        )
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub index: usize,
    pub name: String,
    pub bytes: u64,
    pub files: u64,
    pub dir: bool,
    pub rgb: (f64, f64, f64),
}

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone)]
pub struct Tile {
    pub item: Item,
    pub rect: Rect,
}

/// Squarified treemap layout (Bruls, Huizing, van Wijk 2000).
/// Expects `items` sorted largest-first; drops zero-byte items.
pub fn squarify(items: &[Item], bounds: Rect) -> Vec<Tile> {
    let positive: Vec<Item> = items.iter().filter(|i| i.bytes > 0).cloned().collect();
    if positive.is_empty() || bounds.w <= 1.0 || bounds.h <= 1.0 {
        return Vec::new();
    }
    let total_bytes: f64 = positive.iter().map(|i| i.bytes as f64).sum();
    if total_bytes <= 0.0 {
        return Vec::new();
    }
    let total_area = bounds.w * bounds.h;
    let areas: Vec<f64> = positive
        .iter()
        .map(|i| (i.bytes as f64 / total_bytes) * total_area)
        .collect();

    let mut tiles = Vec::with_capacity(positive.len());
    let mut rem = bounds;
    let mut start = 0;

    while start < positive.len() && rem.w > 0.5 && rem.h > 0.5 {
        let short_side = rem.w.min(rem.h).max(1.0);
        let mut end = start + 1;
        let mut row_sum = areas[start];
        let mut best_worst = worst_aspect(&areas[start..end], row_sum, short_side);

        while end < positive.len() {
            let next_sum = row_sum + areas[end];
            let next_worst = worst_aspect(&areas[start..=end], next_sum, short_side);
            if next_worst <= best_worst {
                row_sum = next_sum;
                best_worst = next_worst;
                end += 1;
            } else {
                break;
            }
        }

        // Lay out items[start..end] along the shorter edge of `rem`.
        if rem.w >= rem.h {
            let col_w = (row_sum / rem.h).min(rem.w);
            let mut y = rem.y;
            for i in start..end {
                let h = if col_w > 0.0 {
                    (areas[i] / col_w).min(rem.y + rem.h - y)
                } else {
                    0.0
                };
                tiles.push(Tile {
                    item: positive[i].clone(),
                    rect: Rect {
                        x: rem.x,
                        y,
                        w: col_w,
                        h,
                    },
                });
                y += h;
            }
            rem.x += col_w;
            rem.w = (rem.w - col_w).max(0.0);
        } else {
            let row_h = (row_sum / rem.w).min(rem.h);
            let mut x = rem.x;
            for i in start..end {
                let w = if row_h > 0.0 {
                    (areas[i] / row_h).min(rem.x + rem.w - x)
                } else {
                    0.0
                };
                tiles.push(Tile {
                    item: positive[i].clone(),
                    rect: Rect {
                        x,
                        y: rem.y,
                        w,
                        h: row_h,
                    },
                });
                x += w;
            }
            rem.y += row_h;
            rem.h = (rem.h - row_h).max(0.0);
        }

        start = end;
    }

    tiles
}

fn worst_aspect(row: &[f64], sum: f64, side: f64) -> f64 {
    if row.is_empty() || sum <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = sum * sum;
    let w2 = side * side;
    let mut worst = 0.0_f64;
    for &a in row {
        if a <= 0.0 {
            continue;
        }
        let r1 = (w2 * a) / s2;
        let r2 = s2 / (w2 * a);
        worst = worst.max(r1.max(r2));
    }
    worst
}

/// Called with the treemap, the tile's index and the pointer position.
pub type OnMenu = Rc<dyn Fn(&gtk::DrawingArea, usize, f64, f64)>;

/// Interactive treemap widget: hover highlights + tooltips, click triggers
/// `on_activate(index)`; right-click or long-press `on_menu(widget, index, x, y)`.
pub fn build_widget(
    items: Vec<Item>,
    total_bytes: u64,
    on_activate: Rc<dyn Fn(usize)>,
    on_menu: OnMenu,
) -> gtk::DrawingArea {
    let da = gtk::DrawingArea::builder()
        .content_height(240)
        .hexpand(true)
        .has_tooltip(true)
        .focusable(true)
        .build();
    da.add_css_class("treemap-frame");
    da.set_overflow(gtk::Overflow::Hidden);

    let tiles_cache: Rc<RefCell<(i32, i32, Vec<Tile>)>> = Rc::new(RefCell::new((0, 0, Vec::new())));
    let hovered: Rc<RefCell<Option<usize>>> = Rc::new(RefCell::new(None));
    let items_rc = Rc::new(items);

    let ensure_tiles = {
        let items_rc = items_rc.clone();
        let tiles_cache = tiles_cache.clone();
        move |w: i32, h: i32| {
            let mut cache = tiles_cache.borrow_mut();
            if cache.0 != w || cache.1 != h {
                let bounds = Rect {
                    x: 2.0,
                    y: 2.0,
                    w: (w as f64 - 4.0).max(0.0),
                    h: (h as f64 - 4.0).max(0.0),
                };
                cache.0 = w;
                cache.1 = h;
                cache.2 = squarify(&items_rc, bounds);
            }
        }
    };

    // Draw function
    {
        let ensure = ensure_tiles.clone();
        let tiles_cache = tiles_cache.clone();
        let hovered = hovered.clone();
        da.set_draw_func(move |widget, cr, w, h| {
            ensure(w, h);
            let fg = widget.color();
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.06);
            let _ = cr.paint();

            let cache = tiles_cache.borrow();
            let hov = *hovered.borrow();
            let pad = 1.5;

            for t in &cache.2 {
                let x = t.rect.x + pad;
                let y = t.rect.y + pad;
                let rw = (t.rect.w - pad * 2.0).max(0.0);
                let rh = (t.rect.h - pad * 2.0).max(0.0);
                if rw < 1.5 || rh < 1.5 {
                    continue;
                }
                let is_hov = hov == Some(t.item.index);
                let (r, g, b) = t.item.rgb;
                let boost = if is_hov { 0.12 } else { 0.0 };

                widgets::rounded_rect(cr, x, y, rw, rh, 5.0);
                cr.set_source_rgb(
                    (r + boost).min(1.0),
                    (g + boost).min(1.0),
                    (b + boost).min(1.0),
                );
                let _ = cr.fill_preserve();

                if is_hov {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
                    cr.set_line_width(2.0);
                    let _ = cr.stroke();
                } else {
                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.18);
                    cr.set_line_width(0.8);
                    let _ = cr.stroke();
                }

                // Draw label inside tiles big enough to read comfortably.
                if rw >= 64.0 && rh >= 32.0 {
                    let _ = cr.save();
                    widgets::rounded_rect(cr, x + 5.0, y + 3.0, rw - 10.0, rh - 6.0, 2.0);
                    cr.clip();

                    // Pick crisp white or dark text by perceived luminance.
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    if lum > 0.62 {
                        cr.set_source_rgba(0.08, 0.08, 0.10, 0.92);
                    } else {
                        cr.set_source_rgba(1.0, 1.0, 1.0, 0.96);
                    }

                    cr.select_font_face(
                        "Sans",
                        gtk::cairo::FontSlant::Normal,
                        gtk::cairo::FontWeight::Bold,
                    );
                    cr.set_font_size(12.0);
                    let title = if t.item.dir {
                        format!("{}/", t.item.name)
                    } else {
                        t.item.name.clone()
                    };
                    cr.move_to(x + 7.0, y + 17.0);
                    let _ = cr.show_text(&title);

                    if rh >= 42.0 {
                        cr.select_font_face(
                            "Sans",
                            gtk::cairo::FontSlant::Normal,
                            gtk::cairo::FontWeight::Normal,
                        );
                        cr.set_font_size(11.0);
                        cr.move_to(x + 7.0, y + 33.0);
                        let _ = cr.show_text(&human(t.item.bytes));
                    }
                    let _ = cr.restore();
                }
            }
        });
    }

    // Hover motion
    {
        let motion = gtk::EventControllerMotion::new();
        let tiles_cache = tiles_cache.clone();
        let hovered_m = hovered.clone();
        motion.connect_motion(move |c, x, y| {
            let hit = hit_test(&tiles_cache.borrow().2, x, y).map(|t| t.item.index);
            if *hovered_m.borrow() != hit {
                *hovered_m.borrow_mut() = hit;
                if let Some(w) = c.widget() {
                    w.queue_draw();
                }
            }
        });
        let hovered_l = hovered.clone();
        motion.connect_leave(move |c| {
            if hovered_l.borrow().is_some() {
                *hovered_l.borrow_mut() = None;
                if let Some(w) = c.widget() {
                    w.queue_draw();
                }
            }
        });
        da.add_controller(motion);
    }

    // Click to open folder / activate item
    {
        let click = gtk::GestureClick::new();
        let tiles_cache = tiles_cache.clone();
        let on_act = on_activate.clone();
        click.connect_released(move |_, _, x, y| {
            let hit = hit_test(&tiles_cache.borrow().2, x, y).map(|t| t.item.index);
            if let Some(idx) = hit {
                on_act(idx);
            }
        });
        da.add_controller(click);
    }

    // Right-click or long-press for the item's menu
    {
        let menu_at = {
            let tiles_cache = tiles_cache.clone();
            move |w: Option<gtk::Widget>, x: f64, y: f64| {
                let hit = hit_test(&tiles_cache.borrow().2, x, y).map(|t| t.item.index);
                if let (Some(idx), Some(da)) = (hit, w.and_downcast::<gtk::DrawingArea>()) {
                    on_menu(&da, idx, x, y);
                }
            }
        };
        let click = gtk::GestureClick::builder()
            .button(gtk::gdk::BUTTON_SECONDARY)
            .build();
        let m = menu_at.clone();
        click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            m(g.widget(), x, y);
        });
        da.add_controller(click);
        let long = gtk::GestureLongPress::builder().touch_only(true).build();
        long.connect_pressed(move |g, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            menu_at(g.widget(), x, y);
        });
        da.add_controller(long);
    }

    // Tooltip
    {
        let tiles_cache = tiles_cache.clone();
        let total = total_bytes.max(1);
        da.connect_query_tooltip(move |_, x, y, _, tooltip| {
            let cache = tiles_cache.borrow();
            let Some(tile) = hit_test(&cache.2, x as f64, y as f64) else {
                return false;
            };
            let pct = tile.item.bytes as f64 * 100.0 / total as f64;
            let text = if tile.item.dir {
                format!(
                    "{}/ — {} ({:.1}%, {} files)",
                    tile.item.name,
                    human(tile.item.bytes),
                    pct,
                    widgets::fmt_count(tile.item.files)
                )
            } else {
                format!(
                    "{} — {} ({:.1}%)",
                    tile.item.name,
                    human(tile.item.bytes),
                    pct
                )
            };
            tooltip.set_text(Some(&text));
            true
        });
    }

    da
}

fn hit_test(tiles: &[Tile], x: f64, y: f64) -> Option<&Tile> {
    tiles.iter().find(|t| {
        x >= t.rect.x && x <= t.rect.x + t.rect.w && y >= t.rect.y && y <= t.rect.y + t.rect.h
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_fills_bounds_without_overflow() {
        let items: Vec<Item> = [600u64, 300, 150, 80, 40, 20, 0]
            .into_iter()
            .enumerate()
            .map(|(i, b)| Item {
                index: i,
                name: format!("item-{i}"),
                bytes: b,
                files: 1,
                dir: true,
                rgb: tile_color(i, true),
            })
            .collect();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 800.0,
            h: 240.0,
        };
        let tiles = squarify(&items, bounds);
        assert_eq!(tiles.len(), 6);
        let area: f64 = tiles.iter().map(|t| t.rect.w * t.rect.h).sum();
        assert!((area - bounds.w * bounds.h).abs() < 1.0);
        for t in &tiles {
            assert!(t.rect.x >= -0.01 && t.rect.y >= -0.01);
            assert!(t.rect.x + t.rect.w <= bounds.w + 0.01);
            assert!(t.rect.y + t.rect.h <= bounds.h + 0.01);
        }
    }
}
