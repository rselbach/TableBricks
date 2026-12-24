use rune::{El, Key, ScrollSpec, Tx, col, el, icon, row, spacer, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit};
use tb_core::{ConnectionId, DbObjectKind};

use crate::icons;
use crate::state::{AppState, OverlayState, PickerKind, PickerState};
use crate::theme;
use crate::views::{format_bytes, pill_badge};

enum PickerEntry {
    Database {
        name: String,
        owner: String,
        size: Option<i64>,
        active: bool,
        open: bool,
    },
    Connection {
        id: ConnectionId,
        name: String,
        subtitle: String,
        env_tag: &'static str,
        env_pal: theme::EnvPalette,
        open_count: usize,
    },
    Object {
        schema: String,
        name: String,
        kind: DbObjectKind,
        rows: Option<i64>,
    },
}

fn picker_item_key(idx: usize) -> String {
    format!("picker/item/{idx}")
}

fn reset_picker_selection(s: &mut AppState, tx: &mut Tx) {
    if let OverlayState::Picker(p) = &mut s.overlay {
        p.highlighted = 0;
        tx.scroll_to_y("picker-scroll", 0.0);
    }
}

pub fn build(s: &AppState, picker: &PickerState, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let items = collect_entries(s, picker, k.dark);
    let count = items.len();
    let highlighted = if count == 0 {
        None
    } else {
        Some(picker.highlighted.min(count - 1))
    };

    let (title, placeholder, action_label) = match picker.kind {
        PickerKind::Database => ("Open database", "Search for database…", "Open"),
        PickerKind::Connection => ("Switch connection", "Search saved connections…", "Connect"),
        PickerKind::QuickJump => ("Jump to object", "Search tables and views…", "Open"),
    };

    let search = super::clearable_input(&picker.query, "picker-search", "Clear picker search", |s, tx| {
        s.picker_query_mut().clear();
        reset_picker_selection(s, tx);
    })
        .label(title)
        .placeholder(placeholder)
        .leading_icon(k.glyph.search)
        .active_descendant(highlighted.map(picker_item_key))
        .on_edit(AppState::picker_query_mut)
        .on_change(reset_picker_selection)
        .on_key(|s: &mut AppState, ev, tx| handle_picker_key(s, ev, tx))
        .on_submit(|s: &mut AppState, tx| activate_highlighted(s, tx))
        .build(k)
        .key("picker-search");

    let mut rows_col = col().key("picker-rows").role("listbox").label(title).w_full().gap(2.0);
    if let Some(idx) = highlighted {
        rows_col = rows_col.active_descendant(picker_item_key(idx));
    }
    if items.is_empty() {
        rows_col = rows_col.child(
            row()
                .w_full()
                .h(48.0)
                .center()
                .child(text("No matching items").font(k.ty.ui).color(c.text_muted)),
        );
    } else {
        for (idx, entry) in items.iter().enumerate() {
            let active = highlighted == Some(idx);
            rows_col = rows_col.child(render_entry(entry, idx, active, k));
        }
    }

    let list = k
        .scroll_bar(
            col()
                .key("picker-scroll")
                .w_full()
                .h((count as f32 * 36.0 + 8.0).clamp(52.0, 320.0))
                .min_h(0.0)
                .padding(4.0)
                .radius(k.radius.md)
                .fill(c.bg_base)
                .border(0.5, c.border_muted)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(rows_col),
        )
        .w_full()
        .min_h(0.0);

    let mut footer = row()
        .key("picker-footer")
        .w_full()
        .pt(4.0)
        .gap(8.0)
        .center_y();

    if picker.kind == PickerKind::Connection {
        footer = footer.child(
            Button::new("Manage Connections…")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState, tx: &mut Tx| {
                    s.show_launcher(tx);
                })
                .build(k),
        );
    }

    footer = footer
        .child(spacer())
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState| s.overlay = OverlayState::None)
                .build(k),
        )
        .child(
            Button::new(action_label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .disabled(highlighted.is_none())
                .on_press(|s: &mut AppState, tx: &mut Tx| activate_highlighted(s, tx))
                .build(k),
        );

    let body = col()
        .key("picker-body")
        .w_full()
        .px(16.0)
        .pb(16.0)
        .gap(12.0)
        .on_key_preview(|s: &mut AppState, ev, tx| handle_picker_key(s, ev, tx))
        .child(search)
        .child(list)
        .child(footer);

    Dialog::new("picker", title)
        .open(true)
        .width(460.0)
        .fit()
        .on_close(|s: &mut AppState| s.overlay = OverlayState::None)
        .child(body)
        .build(k, layer);
}

fn collect_entries(s: &AppState, picker: &PickerState, dark: bool) -> Vec<PickerEntry> {
    let q = picker.query.text.trim().to_ascii_lowercase();
    match picker.kind {
        PickerKind::Database => {
            let Some(sess) = s.active_session() else {
                return Vec::new();
            };
            let Some(connected) = sess.status.as_connected() else {
                return Vec::new();
            };
            let conn_id = sess.profile.id;
            connected
                .databases
                .iter()
                .filter(|db| q.is_empty() || db.name.to_ascii_lowercase().contains(&q))
                .map(|db| PickerEntry::Database {
                    name: db.name.clone(),
                    owner: db.owner.clone(),
                    size: db.size_bytes,
                    active: connected.active_database.as_deref() == Some(&db.name),
                    open: s
                        .find_session_for_connection_and_database(conn_id, &db.name)
                        .is_some(),
                })
                .collect()
        }
        PickerKind::Connection => s
            .connections
            .iter()
            .filter(|conn| {
                q.is_empty()
                    || conn.name.to_ascii_lowercase().contains(&q)
                    || conn.engine.label().to_ascii_lowercase().contains(&q)
                    || conn.host.to_ascii_lowercase().contains(&q)
                    || conn
                        .database
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
                    || conn
                        .file_path
                        .as_ref()
                        .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().contains(&q))
            })
            .map(|conn| PickerEntry::Connection {
                id: conn.id,
                name: conn.name.clone(),
                subtitle: conn.endpoint_summary(),
                env_tag: conn.env.short_tag(),
                env_pal: theme::env_colors(conn.env, conn.color, dark),
                open_count: s.sessions_for_connection(conn.id).count(),
            })
            .collect(),
        PickerKind::QuickJump => {
            let Some(connected) = s.active_session().and_then(|sess| sess.status.as_connected()) else {
                return Vec::new();
            };
            connected
                .objects
                .iter()
                .filter(|obj| q.is_empty() || obj.name.to_ascii_lowercase().contains(&q))
                .map(|obj| PickerEntry::Object {
                    schema: obj.schema.clone(),
                    name: obj.name.clone(),
                    kind: obj.kind,
                    rows: obj.estimated_rows,
                })
                .collect()
        }
    }
}

fn render_entry(entry: &PickerEntry, idx: usize, highlighted: bool, k: &Kit) -> El {
    let c = &k.c;
    let base = row()
        .key(picker_item_key(idx))
        .role("option")
        .checked(highlighted)
        .focusable(false)
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(if highlighted { c.layer_03 } else { rune::Color::TRANSPARENT })
        .hover(c.hover)
        .on_press(move |s: &mut AppState, tx: &mut Tx| activate_index(s, idx, tx));

    match entry {
        PickerEntry::Database {
            name,
            owner,
            size,
            active,
            open,
        } => {
            let mut r = base
                .child(icon(&icons::DATABASE, 14.0).color(if *active { c.text_accent } else { c.icon_muted }))
                .child(
                    text(name)
                        .font(if *active { k.ty.ui_medium } else { k.ty.ui_compact })
                        .color(c.text_base)
                        .grow(1.0)
                        .shrink()
                        .truncate(),
                );
            if let Some(bytes) = size {
                r = r.child(text(format_bytes(*bytes)).font(k.ty.small).color(c.text_faint));
            } else if !owner.is_empty() {
                r = r.child(text(owner).font(k.ty.small).color(c.text_faint));
            }
            if *active {
                r = r.child(icon(k.glyph.check_small, 14.0).color(c.text_accent));
            } else if *open {
                r = r.child(text("Open").font(k.ty.small_medium).color(c.success.fg));
            }
            r
        }
        PickerEntry::Connection {
            id: _,
            name,
            subtitle,
            env_tag,
            env_pal,
            open_count,
        } => {
            let mut r = base
                .child(el().size(8.0, 8.0).radius(4.0).fill(env_pal.dot))
                .child(
                    text(name)
                        .font(k.ty.ui_medium)
                        .color(c.text_base)
                        .shrink()
                        .truncate(),
                )
                .child(pill_badge(
                    format!("picker/env/{idx}"),
                    *env_tag,
                    env_pal.pill_bg,
                    env_pal.pill_fg,
                    env_pal.pill_border,
                    k,
                ))
                .child(
                    text(subtitle)
                        .font(k.ty.small)
                        .color(c.text_faint)
                        .grow(1.0)
                        .shrink()
                        .truncate(),
                );
            if *open_count > 0 {
                let badge_text = if *open_count == 1 {
                    "Open".to_owned()
                } else {
                    format!("{open_count} open")
                };
                r = r.child(text(badge_text).font(k.ty.small_medium).color(c.success.fg));
            }
            r
        }
        PickerEntry::Object {
            schema: _,
            name,
            kind,
            rows,
        } => {
            let obj_icon = match kind {
                DbObjectKind::View => &icons::VIEW_EYE,
                DbObjectKind::MaterializedView => &icons::MATERIALIZED_VIEW,
                _ => &icons::TABLE,
            };
            let mut r = base
                .child(icon(obj_icon, 14.0).color(c.icon_muted))
                .child(
                    text(name)
                        .font(k.ty.ui_compact)
                        .color(c.text_base)
                        .grow(1.0)
                        .shrink()
                        .truncate(),
                );
            if let Some(n) = rows {
                r = r.child(text(format!("~{n} rows")).font(k.ty.small).color(c.text_faint));
            }
            r
        }
    }
}

fn handle_picker_key(s: &mut AppState, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    let OverlayState::Picker(ref picker) = s.overlay else {
        return false;
    };
    match ev.key {
        Key::Escape => {
            s.overlay = OverlayState::None;
            true
        }
        Key::Down | Key::Up => {
            let count = collect_entries(s, picker, false).len();
            if let OverlayState::Picker(p) = &mut s.overlay
                && count > 0
            {
                p.highlighted = if ev.key == Key::Down {
                    (p.highlighted + 1).min(count - 1)
                } else {
                    p.highlighted.min(count - 1).saturating_sub(1)
                };
                tx.scroll_into_view_in("picker-scroll", picker_item_key(p.highlighted));
            }
            true
        }
        Key::Enter => {
            activate_highlighted(s, tx);
            true
        }
        _ => false,
    }
}

fn activate_highlighted(s: &mut AppState, tx: &mut Tx) {
    let entries = match &s.overlay {
        OverlayState::Picker(picker) => collect_entries(s, picker, false),
        _ => return,
    };
    if entries.is_empty() {
        return;
    }
    let idx = match &mut s.overlay {
        OverlayState::Picker(picker) => {
            let clamped = picker.highlighted.min(entries.len() - 1);
            picker.highlighted = clamped;
            clamped
        }
        _ => return,
    };
    let mut entries = entries;
    activate_entry(s, entries.swap_remove(idx), tx);
}

fn activate_index(s: &mut AppState, idx: usize, tx: &mut Tx) {
    let OverlayState::Picker(ref picker) = s.overlay else {
        return;
    };
    let entries = collect_entries(s, picker, false);
    let Some(entry) = entries.into_iter().nth(idx) else {
        return;
    };
    activate_entry(s, entry, tx);
}

fn activate_entry(s: &mut AppState, entry: PickerEntry, tx: &mut Tx) {
    match entry {
        PickerEntry::Database { name, .. } => {
            s.open_database_session(name, tx);
        }
        PickerEntry::Connection { id, .. } => {
            s.start_or_focus_connection(id, None, None, tx);
        }
        PickerEntry::Object { schema, name, .. } => {
            s.overlay = OverlayState::None;
            s.select_object(schema, name, tx);
        }
    }
}
