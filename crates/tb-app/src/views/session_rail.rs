use std::collections::HashSet;

use rune::{Align, Color, Cursor, Cx, Drag, El, Phase, PointerPress, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, MenuItem, Placement, Spinner, context_menu,
    popover,
};
use tb_core::{ConnectionId, DbEngine, SafetyPolicy, SessionId};

use crate::icons;
use crate::state::{
    AppState, ConnectionState, OverlayState, PickerKind, SESSION_RAIL_EXPANDED_THRESHOLD, SESSION_RAIL_MIN_WIDTH,
    SessionState,
};
use crate::theme;
use crate::views::pill_badge;

struct PodGroup<'a> {
    conn_id: ConnectionId,
    sessions: Vec<&'a SessionState>,
}

pub fn build(
    s: &AppState,
    active_sid: SessionId,
    rail_w: f32,
    window_w: f32,
    k: &Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let rail_pal = theme::rail_surface_colors(k.dark);
    let expanded = rail_w >= SESSION_RAIL_EXPANDED_THRESHOLD;
    let max_w = AppState::session_rail_max_width(window_w);

    let pods = group_pods(s);
    let mut seen_conns = HashSet::new();
    let mut pods_col = col().w_full().gap(8.0).pl(6.0).pr(8.0).py(6.0);

    for (idx, group) in pods.iter().enumerate() {
        let pod_key = if seen_conns.insert(group.conn_id) {
            format!("session-rail/pod/{}", group.conn_id)
        } else {
            format!("session-rail/pod/{}-{}", group.conn_id, idx)
        };
        pods_col = pods_col.child(build_pod(group, pod_key, s, active_sid, expanded, rail_pal, k));
    }

    let top_pad = if cx.titlebar_inset() > 0.0 {
        el().w_full().h(48.0).window_drag()
    } else {
        el().w_full().h(8.0)
    };

    let scroller = col()
        .key("session-rail-scroll")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(pods_col);

    let add_btn = if expanded {
        Button::new("Open Connection")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .icon(&icons::PLUS)
            .shortcut("mod+shift+k")
            .on_press(|s: &mut AppState, tx: &mut Tx| s.open_picker(PickerKind::Connection, tx))
            .build(k)
            .w_full()
            .key("session-rail-add")
    } else {
        IconButton::new(&icons::PLUS)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Regular)
            .label("Open Connection")
            .help("Open Connection")
            .shortcut("mod+shift+k")
            .on_press(|s: &mut AppState, tx: &mut Tx| s.open_picker(PickerKind::Connection, tx))
            .build(k)
            .key("session-rail-add")
    };

    let footer = col()
        .w_full()
        .pl(6.0)
        .pr(8.0)
        .py(8.0)
        .center()
        .border_sides([1.0, 0.0, 0.0, 0.0], c.border_muted)
        .child(add_btn);

    let mut resize_grip = el()
        .key("session-rail-grip")
        .role("separator")
        .label("Resize connections sidebar")
        .range_value(
            f64::from(rail_w),
            f64::from(SESSION_RAIL_MIN_WIDTH),
            f64::from(max_w),
        )
        .range_step(16.0)
        .focusable(false)
        .w(6.0)
        .h_full()
        .fill(Color::TRANSPARENT)
        .hover(c.hover)
        .cursor(Cursor::ResizeColumn)
        .pin(None, Some(0.0), Some(0.0), Some(0.0))
        .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => {
                d.data = rail_w;
                s.begin_session_rail_drag();
            }
            Phase::Move => {
                s.set_session_rail_width(d.data + d.dx, window_w);
                tx.instant();
            }
            Phase::Up => {
                if d.cancelled() {
                    s.cancel_session_rail_drag();
                    tx.instant();
                } else {
                    if d.dx != 0.0 {
                        s.set_session_rail_width(d.data + d.dx, window_w);
                    }
                    s.finish_session_rail_drag();
                }
            }
        })
        .on_double_press(|s: &mut AppState, tx: &mut Tx| {
            s.reset_session_rail_width();
            tx.instant();
        })
        .on_step(move |s: &mut AppState, steps, _| {
            s.step_session_rail_width(steps as f32 * 16.0, window_w);
        })
        .on_set_value(move |s: &mut AppState, value, _| {
            s.set_session_rail_width(value as f32, window_w);
            if s.settings_save_error.is_none() {
                s.persist_settings();
            }
        });

    if s.session_rail_drag_saved_width.is_some() {
        resize_grip = resize_grip.child(
            el().w(2.0)
                .h_full()
                .fill(c.border_focus)
                .pin(None, Some(0.0), Some(0.0), Some(0.0))
                .inert(),
        );
    }

    let rail = col()
        .key("session-rail")
        .role("tablist")
        .w(rail_w)
        .min_w(rail_w)
        .h_full()
        .min_h(0.0)
        .fill(rail_pal.rail_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], c.border_muted)
        .child(top_pad)
        .child(scroller)
        .child(footer)
        .child(resize_grip);

    if let Some(hover_sid) = s.rail_hovered_session
        && s.session_rail_drag_saved_width.is_none()
        && s.rail_context_menu.is_none()
        && matches!(s.overlay, OverlayState::None)
        && let Some(hover_card) = build_hover_card(s, hover_sid, k)
    {
        layer.push(hover_card);
    }

    wrap_context_menu(rail, s, active_sid, k, layer)
}

fn group_pods(s: &AppState) -> Vec<PodGroup<'_>> {
    let mut pods: Vec<PodGroup<'_>> = Vec::new();
    for sess in s.sessions.values() {
        if let Some(last) = pods.last_mut()
            && last.conn_id == sess.profile.id
        {
            last.sessions.push(sess);
        } else {
            pods.push(PodGroup {
                conn_id: sess.profile.id,
                sessions: vec![sess],
            });
        }
    }
    pods
}

fn build_pod(
    group: &PodGroup<'_>,
    pod_key: String,
    s: &AppState,
    active_sid: SessionId,
    expanded: bool,
    rail_pal: theme::RailSurfacePalette,
    k: &Kit,
) -> El {
    let in_multi_pod = group.sessions.len() > 1;
    let mut pod = if expanded {
        col().key(pod_key).w_full().gap(2.0).px(4.0).py(4.0)
    } else {
        col().key(pod_key).w_full().gap(4.0).px(3.0).py(4.0)
    };
    if in_multi_pod {
        pod = pod
            .radius(k.radius.md)
            .fill(rail_pal.pod_bg)
            .border(1.0, rail_pal.pod_border);
        if expanded && let Some(&first) = group.sessions.first() {
            let dot = theme::env_colors(first.profile.env, first.profile.color, k.dark).dot;
            pod = pod.child(
                row()
                    .w_full()
                    .px(6.0)
                    .pt(2.0)
                    .pb(3.0)
                    .gap(6.0)
                    .center_y()
                    .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
                    .child(
                        text(first.profile.name.clone())
                            .font(k.ty.small_medium)
                            .color(k.c.text_faint)
                            .grow(1.0)
                            .shrink()
                            .truncate()
                            .max_lines(1),
                    ),
            );
        }
    }
    for &sess in &group.sessions {
        let is_active = sess.id == active_sid;
        let is_hovered = s.rail_hovered_session == Some(sess.id);
        let item = if expanded {
            build_expanded_row(sess, is_active, in_multi_pod, rail_pal, k)
        } else {
            build_compact_tile(sess, is_active, is_hovered, rail_pal, k)
        };
        pod = pod.child(item);
    }
    pod
}

fn env_palettes(
    sess: &SessionState,
    dark: bool,
) -> (bool, theme::EnvPalette, theme::RailEnvPalette) {
    let is_offline = matches!(
        sess.status,
        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
    );
    let env_pal = if is_offline {
        theme::disconnected_banner_colors(dark)
    } else {
        theme::env_colors(sess.profile.env, sess.profile.color, dark)
    };
    let rail_env = if is_offline {
        theme::disconnected_rail_env_colors(dark)
    } else {
        theme::rail_env_colors(sess.profile.env, sess.profile.color, dark)
    };
    (is_offline, env_pal, rail_env)
}

fn attach_tile_handlers(tile: El, sid: SessionId) -> El {
    tile.on_press(move |s: &mut AppState, tx: &mut Tx| s.switch_to_session(sid, tx))
        .on_middle_press(move |s: &mut AppState, tx: &mut Tx| s.close_session(sid, tx))
        .on_secondary_press(move |s: &mut AppState, press: PointerPress, _tx: &mut Tx| {
            s.rail_hovered_session = None;
            s.rail_context_menu = Some((sid, press));
        })
        .on_hover_change(move |s: &mut AppState, inside: bool, _tx: &mut Tx| {
            if inside {
                s.rail_hovered_session = Some(sid);
            } else if s.rail_hovered_session == Some(sid) {
                s.rail_hovered_session = None;
            }
        })
}

fn expanded_row_labels(sess: &SessionState, in_multi_pod: bool) -> (&str, Option<&str>) {
    if sess.profile.engine == DbEngine::Sqlite {
        return (&sess.profile.name, None);
    }
    match sess.current_database_name().filter(|db| !db.trim().is_empty()) {
        Some(db) => {
            let subtitle = (!in_multi_pod && db != sess.profile.name).then_some(sess.profile.name.as_str());
            (db, subtitle)
        }
        None => (&sess.profile.name, None),
    }
}

fn build_expanded_row(
    sess: &SessionState,
    is_active: bool,
    in_multi_pod: bool,
    rail_pal: theme::RailSurfacePalette,
    k: &Kit,
) -> El {
    let c = &k.c;
    let sid = sess.id;
    let (is_offline, env_pal, rail_env) = env_palettes(sess, k.dark);
    let (primary_label, subtitle) = expanded_row_labels(sess, in_multi_pod);
    let row_h = if subtitle.is_some() { 40.0 } else { 32.0 };

    let icon_bg = if is_active { env_pal.pill_bg } else { c.layer_01 };
    let icon_border = if is_active { env_pal.strip } else { rail_env.soft_border };
    let engine_color = if is_active { env_pal.pill_fg } else { rail_env.soft_fg };

    let mut icon_box = el()
        .key(format!("session-rail/icon/{}", sid.get()))
        .size(24.0, 24.0)
        .radius(k.radius.sm)
        .fill(icon_bg)
        .border(1.0, icon_border)
        .center()
        .child(icon(icons::engine(sess.profile.engine), 14.0).color(engine_color));

    if sess.has_running_activity() {
        icon_box = icon_box.child(
            el().size(11.0, 11.0)
                .radius(5.5)
                .fill(c.surface_raised)
                .border(1.0, c.border_muted)
                .center()
                .inert()
                .child(Spinner::new().size(8.0).color(env_pal.strip).build(k))
                .absolute(13.0, 13.0),
        );
    } else if is_offline {
        icon_box = icon_box.child(
            el().size(7.0, 7.0)
                .radius(3.5)
                .fill(env_pal.dot)
                .border(1.5, rail_pal.rail_bg)
                .inert()
                .absolute(17.0, 17.0),
        );
    } else if sess.profile.safety != SafetyPolicy::Unrestricted {
        icon_box = icon_box.child(
            el().size(11.0, 11.0)
                .radius(5.5)
                .fill(c.surface_raised)
                .border(1.0, c.border_muted)
                .center()
                .inert()
                .child(icon(&icons::SHIELD, 7.5).color(env_pal.strip))
                .absolute(13.0, 13.0),
        );
    }

    let mut labels = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(1.0)
        .child(
            text(primary_label)
                .font(if is_active { k.ty.small_medium } else { k.ty.small })
                .color(if is_active { c.text_base } else { c.text_muted })
                .w_full()
                .truncate()
                .max_lines(1),
        );
    if let Some(sub) = subtitle {
        labels = labels.child(
            text(sub)
                .font(k.ty.text_xsmall)
                .color(c.text_faint)
                .w_full()
                .truncate()
                .max_lines(1),
        );
    }

    let staged = sess.staged_edit_count();
    let badge_label = if staged > 99 {
        "99+".to_owned()
    } else {
        staged.to_string()
    };
    let a11y_label = if staged > 0 {
        format!("{} — {primary_label}, {badge_label} staged", sess.profile.name)
    } else {
        format!("{} — {primary_label}", sess.profile.name)
    };
    let mut r = row()
        .key(format!("session-rail/item/{}", sid.get()))
        .role("tab")
        .label(a11y_label)
        .focusable(true)
        .hover_group()
        .w_full()
        .h(row_h)
        .pl(8.0)
        .pr(4.0)
        .gap(7.0)
        .center_y()
        .radius(k.radius.sm)
        .cursor(Cursor::Pointer)
        .child(icon_box)
        .child(labels);

    if is_active {
        r = r
            .fill(env_pal.pill_bg)
            .border(1.0, env_pal.pill_border)
            .child(
                el().w(3.0)
                    .h(16.0)
                    .radius(1.5)
                    .fill(env_pal.strip)
                    .inert()
                    .absolute(0.0, (row_h - 16.0) * 0.5),
            );
    } else {
        r = r.fill(Color::TRANSPARENT).hover(c.hover);
    }

    if staged > 0 {
        r = r.child(
            el().key(format!("session-rail/staged/{}", sid.get()))
                .h(14.0)
                .min_w(14.0)
                .px(3.5)
                .radius(7.0)
                .fill(c.warning.bg)
                .border(1.0, c.warning.border)
                .center()
                .inert()
                .child(text(badge_label).font(k.ty.small_medium).color(c.warning.fg)),
        );
    }

    let close_btn = el()
        .key(format!("session-rail/close/{}", sid.get()))
        .role("button")
        .label(format!("Close {primary_label}"))
        .size(18.0, 18.0)
        .radius(4.0)
        .hover(c.hover)
        .center()
        .cursor(Cursor::Pointer)
        .focusable(false)
        .group_opacity(0.0, 1.0)
        .child(icon(k.glyph.close, 10.0).color(c.text_muted))
        .on_press(move |s: &mut AppState, tx: &mut Tx| s.close_session(sid, tx));
    r = r.child(close_btn);

    attach_tile_handlers(r, sid)
}

fn build_compact_tile(
    sess: &SessionState,
    is_active: bool,
    is_hovered: bool,
    rail_pal: theme::RailSurfacePalette,
    k: &Kit,
) -> El {
    let c = &k.c;
    let sid = sess.id;
    let (is_offline, env_pal, rail_env) = env_palettes(sess, k.dark);

    let icon_bg = if is_active {
        env_pal.pill_bg
    } else if is_hovered {
        c.surface_hover
    } else {
        c.layer_01
    };
    let icon_border_w = if is_active { 1.5 } else { 1.0 };
    let icon_border_color = if is_active {
        env_pal.strip
    } else {
        rail_env.soft_border
    };
    let engine_color = if is_active {
        env_pal.pill_fg
    } else {
        rail_env.soft_fg
    };

    let mut icon_box = el()
        .key(format!("session-rail/icon/{}", sid.get()))
        .size(38.0, 36.0)
        .radius(k.radius.md)
        .fill(icon_bg)
        .border(icon_border_w, icon_border_color)
        .center()
        .child(icon(icons::engine(sess.profile.engine), 18.0).color(engine_color));

    if !is_active {
        let bar = el()
            .w(20.0)
            .h(2.0)
            .radius(1.0)
            .fill(env_pal.strip)
            .inert()
            .absolute(9.0, 31.0);
        icon_box = icon_box.child(bar);
    }

    let staged = sess.staged_edit_count();
    let badge_label = if staged > 99 {
        "99+".to_owned()
    } else {
        staged.to_string()
    };
    if staged > 0 {
        let badge = el()
            .key(format!("session-rail/staged/{}", sid.get()))
            .h(14.0)
            .min_w(14.0)
            .px(3.5)
            .radius(7.0)
            .fill(c.warning.bg)
            .border(1.0, c.warning.border)
            .center()
            .inert()
            .child(text(badge_label.clone()).font(k.ty.small_medium).color(c.warning.fg))
            .pin(Some(0.0), Some(0.0), None, None);
        icon_box = icon_box.child(badge);
    }

    if sess.has_running_activity() {
        let spin = el()
            .size(14.0, 14.0)
            .radius(7.0)
            .fill(c.surface_raised)
            .border(1.0, c.border_muted)
            .center()
            .inert()
            .child(Spinner::new().size(10.0).color(env_pal.strip).build(k))
            .absolute(24.0, 22.0);
        icon_box = icon_box.child(spin);
    } else if is_offline {
        let dot = el()
            .size(9.0, 9.0)
            .radius(4.5)
            .fill(env_pal.dot)
            .border(1.5, rail_pal.rail_bg)
            .inert()
            .absolute(29.0, 27.0);
        icon_box = icon_box.child(dot);
    } else if sess.profile.safety != SafetyPolicy::Unrestricted {
        let shield = el()
            .size(14.0, 14.0)
            .radius(7.0)
            .fill(c.surface_raised)
            .border(1.0, c.border_muted)
            .center()
            .inert()
            .child(icon(&icons::SHIELD, 9.0).color(env_pal.strip))
            .absolute(24.0, 22.0);
        icon_box = icon_box.child(shield);
    }

    let short_label = sess.rail_short_label();
    let label_color = if is_active { c.text_base } else { c.text_muted };
    let db_title = sess
        .current_database_name()
        .unwrap_or(sess.profile.engine.label());
    let a11y_label = if staged > 0 {
        format!("{} — {db_title}, {badge_label} staged", sess.profile.name)
    } else {
        format!("{} — {db_title}", sess.profile.name)
    };

    let mut tile = col()
        .key(format!("session-rail/item/{}", sid.get()))
        .role("tab")
        .label(a11y_label)
        .focusable(true)
        .hover_group()
        .w_full()
        .center_y()
        .gap(3.0)
        .py(4.0)
        .px(2.0)
        .radius(k.radius.sm)
        .cursor(Cursor::Pointer)
        .child(icon_box)
        .child(
            text(short_label.clone())
                .font(if is_active { k.ty.small_medium } else { k.ty.small })
                .color(label_color)
                .w_full()
                .align(Align::Center)
                .truncate()
                .max_lines(1)
                .a11y_hidden(),
        );

    if is_active {
        tile = tile.child(
            el().w(3.0)
                .h(22.0)
                .radius(1.5)
                .fill(env_pal.strip)
                .inert()
                .absolute(0.0, 11.0),
        );
    }

    tile = attach_tile_handlers(tile, sid);

    let close_btn = el()
        .key(format!("session-rail/close/{}", sid.get()))
        .role("button")
        .label(format!("Close {short_label}"))
        .size(16.0, 16.0)
        .radius(8.0)
        .fill(c.surface_raised)
        .border(1.0, c.border_muted)
        .center()
        .cursor(Cursor::Pointer)
        .focusable(false)
        .group_opacity(0.0, 1.0)
        .child(icon(k.glyph.close, 9.0).color(c.text_muted))
        .on_press(move |s: &mut AppState, tx: &mut Tx| s.close_session(sid, tx))
        .absolute(4.0, 1.0);
    tile.child(close_btn)
}

fn build_hover_card(s: &AppState, hover_sid: SessionId, k: &Kit) -> Option<El> {
    let sess = s.sessions.get(&hover_sid)?;
    let c = &k.c;
    let is_offline = matches!(
        sess.status,
        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
    );
    let env_pal = if is_offline {
        theme::disconnected_banner_colors(k.dark)
    } else {
        theme::env_colors(sess.profile.env, sess.profile.color, k.dark)
    };

    let db_line = sess
        .current_database_name()
        .filter(|db| !db.trim().is_empty())
        .map_or_else(|| "No database selected".to_owned(), str::to_owned);
    let status_line = session_status_summary(sess);

    let header = row()
        .w_full()
        .center_y()
        .justify_between()
        .gap(8.0)
        .child(
            text(sess.profile.name.clone())
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .truncate()
                .max_lines(1),
        )
        .child(pill_badge(
            format!("session-rail-hover-env-{}", hover_sid.get()),
            sess.profile.env.label(),
            env_pal.pill_bg,
            env_pal.pill_fg,
            env_pal.pill_border,
            k,
        ));

    let mut content = col()
        .w(230.0)
        .gap(4.0)
        .px(10.0)
        .py(10.0)
        .inert()
        .child(header)
        .child(
            text(db_line)
                .font(k.ty.small_medium)
                .color(c.text_base)
                .truncate()
                .max_lines(1),
        )
        .child(
            text(sess.profile.endpoint_summary())
                .font(k.ty.small.mono())
                .color(c.text_muted)
                .truncate()
                .max_lines(1),
        )
        .child(
            text(status_line)
                .font(k.ty.small)
                .color(if is_offline { c.danger.fg } else { c.text_muted })
                .truncate()
                .max_lines(1),
        );

    let staged = sess.staged_edit_count();
    if staged > 0 {
        content = content.child(
            text(format!(
                "{staged} uncommitted staged {}",
                if staged == 1 { "edit" } else { "edits" }
            ))
            .font(k.ty.small_medium)
            .color(c.warning.fg),
        );
    }

    if sess.profile.safety != SafetyPolicy::Unrestricted {
        content = content.child(
            text(format!("Guardrail: {}", sess.profile.safety.label()))
                .font(k.ty.small)
                .color(c.text_muted),
        );
    }

    let surface = popover::raised(k, content, k.radius.md).inert();
    Some(
        popover::anchored(
            k,
            surface,
            &format!("session-rail/item/{}", hover_sid.get()),
            Placement::RightStart,
            8.0,
        )
        .key("session-rail-hover-card")
        .inert(),
    )
}

fn wrap_context_menu(
    rail: El,
    s: &AppState,
    active_sid: SessionId,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let Some((ctx_sid, ctx_pt)) = s.rail_context_menu else {
        return rail;
    };
    let Some(ctx_sess) = s.sessions.get(&ctx_sid) else {
        return rail;
    };
    let conn_id = ctx_sess.profile.id;
    let is_disconnected = matches!(
        ctx_sess.status,
        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
    );
    let can_pick_db = ctx_sess.profile.engine != DbEngine::Sqlite;

    let mut menu = context_menu("session-rail-ctx", rail, Some(ctx_pt));
    if ctx_sid != active_sid {
        menu = menu.item(MenuItem::new("Switch to Tab").on_select_tx(
            move |s: &mut AppState, tx: &mut Tx| s.switch_to_session(ctx_sid, tx),
        ));
    }
    if can_pick_db {
        menu = menu.item(MenuItem::new("Open Another Database…").on_select_tx(
            move |s: &mut AppState, tx: &mut Tx| {
                s.switch_to_session(ctx_sid, tx);
                s.open_picker(PickerKind::Database, tx);
            },
        ));
    }
    menu = menu.separator();
    if is_disconnected {
        menu = menu.item(
            MenuItem::new("Reconnect")
                .icon(&icons::PLUG)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| s.reconnect_session(ctx_sid, tx)),
        );
    } else {
        menu = menu.item(
            MenuItem::new("Disconnect").on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                s.disconnect_session(ctx_sid, tx);
            }),
        );
    }
    menu = menu
        .item(
            MenuItem::new("Edit Connection…").on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                s.open_edit_connection_form(conn_id, tx);
            }),
        )
        .separator()
        .item(
            MenuItem::new("Close Tab")
                .danger(true)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| s.close_session(ctx_sid, tx)),
        )
        .on_close(|s: &mut AppState| s.rail_context_menu = None);

    menu.build(k, layer)
}

fn session_status_summary(sess: &SessionState) -> String {
    if sess.pending_db_switch_req.is_some() {
        return "Switching database…".to_owned();
    }
    match &sess.status {
        ConnectionState::Connecting => "Connecting…".to_owned(),
        ConnectionState::Reconnecting => "Reconnecting…".to_owned(),
        ConnectionState::Connected(data) => {
            if data.server_version.trim().is_empty() {
                "Connected".to_owned()
            } else {
                format!("Connected · {}", data.server_version.trim())
            }
        }
        ConnectionState::Disconnected { reason: Some(reason) } => {
            format!("Disconnected: {reason}")
        }
        ConnectionState::Disconnected { reason: None } => "Disconnected".to_owned(),
        ConnectionState::Failed(err) => format!("Failed: {err}"),
    }
}
