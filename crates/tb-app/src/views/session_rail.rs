use std::collections::HashSet;

use rune::{Align, Cursor, Cx, El, PointerPress, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{
    ControlSize, IconButton, IconButtonVariant, Kit, MenuItem, Placement, Spinner, context_menu, popover,
};
use tb_core::{ConnectionId, SafetyPolicy, SessionId};

use crate::icons;
use crate::state::{AppState, ConnectionState, OverlayState, PickerKind, SessionState};
use crate::theme;
use crate::views::pill_badge;

/// Width in points of the vertical Concept A "Environment Spine" session rail.
pub const RAIL_WIDTH: f32 = 72.0;

struct PodGroup<'a> {
    conn_id: ConnectionId,
    sessions: Vec<&'a SessionState>,
}

/// Builds the Concept A ("Environment Spine") outer vertical rail for switching
/// between concurrent connection and database sessions.
pub fn build(
    s: &AppState,
    active_sid: SessionId,
    k: &Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let rail_pal = theme::rail_surface_colors(k.dark);
    let pods = group_pods(s);
    let mut seen_conns = HashSet::new();
    let mut pods_col = col().w_full().gap(8.0).px(5.0).py(6.0);

    for (idx, group) in pods.iter().enumerate() {
        let pod_key = if seen_conns.insert(group.conn_id) {
            format!("session-rail/pod/{}", group.conn_id)
        } else {
            format!("session-rail/pod/{}-{}", group.conn_id, idx)
        };
        pods_col = pods_col.child(build_pod(group, pod_key, s, active_sid, rail_pal, k));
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

    let add_btn = IconButton::new(&icons::PLUS)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .label("Open Connection")
        .help("Open Connection")
        .shortcut("mod+shift+k")
        .on_press_tx(|s: &mut AppState, tx: &mut Tx| s.open_picker(PickerKind::Connection, tx))
        .build(k)
        .key("session-rail-add");

    let footer = col()
        .w_full()
        .py(8.0)
        .center()
        .border_sides([1.0, 0.0, 0.0, 0.0], c.border_muted)
        .child(add_btn);

    let mut rail = col()
        .key("session-rail")
        .role("tablist")
        .w(RAIL_WIDTH)
        .min_w(RAIL_WIDTH)
        .h_full()
        .min_h(0.0)
        .fill(rail_pal.rail_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], c.border_muted)
        .child(top_pad)
        .child(scroller)
        .child(footer);

    if let Some(active_sess) = s.sessions.get(&active_sid)
        && let Some(conduit) = build_conduit(active_sess, active_sid, k, cx)
    {
        rail = rail.child(conduit);
    }

    if let Some(hover_sid) = s.rail_hovered_session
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
    for sid in s.ordered_session_ids() {
        let Some(sess) = s.sessions.get(&sid) else {
            continue;
        };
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
    rail_pal: theme::RailSurfacePalette,
    k: &Kit,
) -> El {
    let mut pod = col().key(pod_key).w_full().gap(4.0).px(3.0).py(4.0);
    if group.sessions.len() > 1 {
        pod = pod
            .radius(k.radius.md)
            .fill(rail_pal.pod_bg)
            .border(1.0, rail_pal.pod_border);
    }
    for &sess in &group.sessions {
        let is_active = sess.id == active_sid;
        let is_hovered = s.rail_hovered_session == Some(sess.id);
        pod = pod.child(build_tile(sess, is_active, is_hovered, rail_pal, k));
    }
    pod
}

fn build_tile(
    sess: &SessionState,
    is_active: bool,
    is_hovered: bool,
    rail_pal: theme::RailSurfacePalette,
    k: &Kit,
) -> El {
    let c = &k.c;
    let sid = sess.id;
    let is_offline = matches!(
        sess.status,
        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
    );
    let env_pal = if is_offline {
        theme::disconnected_banner_colors(k.dark)
    } else {
        theme::env_colors(sess.profile.env, sess.profile.color, k.dark)
    };
    let rail_env = if is_offline {
        theme::disconnected_rail_env_colors(k.dark)
    } else {
        theme::rail_env_colors(sess.profile.env, sess.profile.color, k.dark)
    };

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
    if staged > 0 {
        let badge_label = if staged > 99 {
            "99+".to_owned()
        } else {
            staged.to_string()
        };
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
            .child(text(badge_label).font(k.ty.small_medium).color(c.warning.fg))
            .absolute(24.0, -3.0);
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
            .absolute(26.0, 24.0);
        icon_box = icon_box.child(spin);
    } else if is_offline {
        let dot = el()
            .size(9.0, 9.0)
            .radius(4.5)
            .fill(env_pal.dot)
            .border(1.5, rail_pal.rail_bg)
            .inert()
            .absolute(30.0, 28.0);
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
            .absolute(26.0, 24.0);
        icon_box = icon_box.child(shield);
    }

    let short_label = sess.rail_short_label();
    let label_color = if is_active { c.text_base } else { c.text_muted };
    let db_title = sess
        .current_database_name()
        .unwrap_or(sess.profile.engine.label());
    let a11y_label = format!("{} — {}", sess.profile.name, db_title);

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
                .max_lines(1),
        )
        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| s.switch_to_session(sid, tx))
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
        });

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
        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| s.close_session(sid, tx))
        .absolute(4.0, 1.0);
    tile = tile.child(close_btn);

    tile
}

fn build_conduit(
    active_sess: &SessionState,
    active_sid: SessionId,
    k: &Kit,
    cx: &Cx<AppState>,
) -> Option<El> {
    let ([rx, ry, _rw, _rh], [ix, iy, _iw, ih]) = cx
        .window_layout("session-rail")
        .zip(cx.window_layout(&format!("session-rail/icon/{}", active_sid.get())))?;
    let mid_screen_y = iy + ih * 0.5;
    if let Some([_sx, sy, _sw, sh]) = cx.window_layout("session-rail-scroll")
        && (mid_screen_y < sy || mid_screen_y > sy + sh)
    {
        return None;
    }
    if iy < ry {
        return None;
    }
    let env_pal = if matches!(
        active_sess.status,
        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
    ) {
        theme::disconnected_banner_colors(k.dark)
    } else {
        theme::env_colors(active_sess.profile.env, active_sess.profile.color, k.dark)
    };

    let spine_x = 4.0_f32;
    let mid_y = (mid_screen_y - ry).max(3.0);
    let elbow_w = (ix - rx - spine_x).max(0.0);

    Some(
        el().key("session-rail-conduit")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .inert()
            .child(
                el().absolute(spine_x, 0.0)
                    .w(3.0)
                    .h(mid_y)
                    .corners([0.0, 0.0, 1.5, 1.5])
                    .fill(env_pal.strip),
            )
            .child(
                el().absolute(spine_x, (mid_y - 1.5).max(0.0))
                    .w(elbow_w)
                    .h(3.0)
                    .corners([0.0, 1.5, 1.5, 0.0])
                    .fill(env_pal.strip),
            ),
    )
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
    let can_pick_db = ctx_sess.profile.engine != tb_core::DbEngine::Sqlite;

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
