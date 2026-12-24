use rune::{El, col, rich, row, text};
use rune_kit::syntax::{self, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, Checkbox, ControlSize, Dialog, Kit};
use tb_core::{EnvTag, StatementRisk};

use crate::icons;
use crate::state::{AppState, OverlayState, PendingProtectedAction, SafetyConfirmModalState};
use crate::views::pill_badge;

pub fn build_safety_modal(modal: &SafetyConfirmModalState, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let is_prod = modal.env == EnvTag::Production;
    let needs_prod_ack = modal.is_destructive && is_prod;
    let can_execute = !needs_prod_ack || modal.destructive_ack;

    let banner_bg = if modal.is_destructive { c.danger.bg } else { c.warning.bg };
    let banner_fg = if modal.is_destructive { c.danger.fg } else { c.warning.fg };
    let banner_border = if modal.is_destructive {
        c.danger.border
    } else {
        c.warning.border
    };

    let target_row = |label: &str, value: &str| {
        row()
            .w_full()
            .gap(8.0)
            .child(text(label).font(k.ty.ui_compact).color(c.text_muted).w(k.text_size(80.0)))
            .child(text(value).font(k.ty.ui_medium).color(c.text_base).grow(1.0).min_w(0.0).wrap_anywhere())
    };
    let banner = col()
        .w_full()
        .padding(12.0)
        .gap(6.0)
        .radius(k.radius.sm)
        .fill(banner_bg)
        .border(0.5, banner_border)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(rune::icon(&icons::SHIELD, 14.0).color(banner_fg))
                .child(pill_badge(
                    "safety/env-pill",
                    modal.env.banner_tag(),
                    c.layer_02,
                    banner_fg,
                    banner_border,
                    k,
                ))
                .child(pill_badge(
                    "safety/policy-pill",
                    modal.policy.label(),
                    c.layer_02,
                    c.text_base,
                    c.border_muted,
                    k,
                )),
        )
        .child(target_row("Connection", &modal.connection_name))
        .child(target_row("Database", modal.database.as_deref().unwrap_or("No database selected")))
        .child(text(&modal.reason).font(k.ty.ui_compact).color(banner_fg).w_full().wrap());

    let total = match &modal.pending {
        PendingProtectedAction::ExecuteSql { statements, .. } => statements.len(),
        PendingProtectedAction::ExplainAnalyze { .. }
        | PendingProtectedAction::RefreshQueryResult { .. } => 1,
    };
    let writes = modal.statements.len();
    let statements_label = if total == 1 { "statement" } else { "statements" };
    let writes_label = if writes == 1 { "write" } else { "writes" };
    let scope = format!("{total} {statements_label} to run · {writes} {writes_label} shown");
    let syntax_theme = SyntaxTheme::from_kit(k);
    let mut stmt_list = col().w_full().gap(8.0);
    for (idx, stmt) in modal.statements.iter().enumerate() {
        let highlights = syntax::Highlighter::builtin().highlight(Some("sql"), &stmt.sql);
        let spans = syntax_theme.spans(&highlights, 0);
        let (risk_bg, risk_fg, risk_border) = match stmt.risk {
            StatementRisk::Destructive => (c.danger.bg, c.danger.fg, c.danger.border),
            StatementRisk::WriteDdl | StatementRisk::WriteDml => (c.warning.bg, c.warning.fg, c.warning.border),
            StatementRisk::ReadOnly => (c.layer_02, c.text_muted, c.border_muted),
        };
        stmt_list = stmt_list.child(
            col()
                .key(format!("safety/stmt/{idx}"))
                .w_full()
                .padding(10.0)
                .gap(6.0)
                .radius(k.radius.sm)
                .fill(c.layer_01)
                .border(0.5, c.border_muted)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(pill_badge(
                            format!("safety/risk/{idx}"),
                            stmt.risk.badge_label(),
                            risk_bg,
                            risk_fg,
                            risk_border,
                            k,
                        ))
                        .child(
                            text(&stmt.summary)
                                .font(k.ty.small)
                                .color(c.text_muted)
                                .shrink()
                                .truncate(),
                        ),
                )
                .child(
                    rich(&stmt.sql, spans)
                        .font(k.ty.mono)
                        .color(c.text_base)
                        .w_full()
                        .wrap_anywhere(),
                ),
        );
    }

    let body = col()
        .w_full()
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(banner)
        .child(text(scope).font(k.ty.ui_medium).color(c.text_base).w_full().wrap())
        .child(stmt_list);

    let mut footer = col().w_full().gap(12.0);
    if needs_prod_ack {
        footer = footer.child(
            Checkbox::new(modal.destructive_ack)
                .label("I understand this destructive operation targets Production")
                .on_toggle(|s: &mut AppState| {
                    if let OverlayState::SafetyConfirm(ref mut m) = s.overlay {
                        m.destructive_ack = !m.destructive_ack;
                    }
                })
                .build(k)
                .key("safety-prod-ack"),
        );
    }

    let actions = row()
        .w_full()
        .justify_end()
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState| s.overlay = OverlayState::None)
                .build(k)
                .key("safety-cancel-btn"),
        )
        .child(
            Button::new("Execute SQL")
                .variant(if modal.is_destructive {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Contrast
                })
                .control_size(ControlSize::Regular)
                .icon(&icons::PLAY)
                .disabled(!can_execute)
                .on_press(|s: &mut AppState| s.confirm_safety_modal())
                .build(k)
                .key("safety-confirm-execute-btn"),
        );

    let title = if modal.is_destructive {
        "Confirm Destructive SQL"
    } else {
        "Confirm Write Query"
    };

    Dialog::new("safety-confirm-modal", title)
        .open(true)
        .width(540.0)
        .fit()
        .body_scrollable(true)
        .footer(footer.child(actions))
        .on_close(|s: &mut AppState| s.overlay = OverlayState::None)
        .child(body)
        .build(k, layer);
}
