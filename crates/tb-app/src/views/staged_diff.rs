use rune::{El, Tx, col, row, spacer, text};
use rune_kit::diff::{DiffMode, DiffView};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit, SegmentedControl, Spinner};
use tb_core::{SafetyPolicy, StagedChanges};

use crate::icons;
use crate::state::{AppState, OverlayState, QueryResultTabState, QueryTabState, SessionState, StagedDiscard, TableTabState};
use crate::views::pill_badge;

pub(super) fn change_label(count: usize) -> String {
    match count {
        1 => "1 change".to_owned(),
        count => format!("{count} changes"),
    }
}

pub(super) fn build_discard_confirmation(target: &StagedDiscard, k: &Kit, layer: &mut Vec<El>) {
    let cancel = |s: &mut AppState| s.overlay = OverlayState::None;
    let footer = row().gap(8.0)
        .child(Button::new("Cancel").variant(ButtonVariant::Ghost)
            .on_press(cancel).build(k).key("discard-staged-cancel"))
        .child(Button::new("Discard").variant(ButtonVariant::Danger)
            .on_press(AppState::confirm_staged_discard).build(k));
    let message = format!("You’ll lose the staged edits in {}. The database won’t change.", target.source);
    Dialog::new("discard-staged", format!("Discard {}?", change_label(target.count)))
        .open(true)
        .width(420.0)
        .fit()
        .footer(footer)
        .on_close(cancel)
        .child(col().w_full().px(20.0).pb(18.0)
            .child(text(message).font(k.ty.ui).color(k.c.text_muted).wrap().w_full()))
        .build(k, layer);
}

pub fn build_drawer(s: &AppState, session: &SessionState, tab: &TableTabState, k: &Kit) -> El {
    let sql_for_copy = tab
        .columns()
        .and_then(|cols| {
            tab.staged
                .build_transaction_sql_for_engine(session.profile.engine, &tab.schema, &tab.object_name, cols)
                .ok()
        })
        .unwrap_or_default();
    let can_commit = tab.staged.has_changes()
        && !tab.committing
        && tab.can_edit_table(session.profile.safety).is_ok()
        && session.profile.safety != SafetyPolicy::ReadOnly;
    build_drawer_inner(
        s,
        format!("staged-diff-view-{}", tab.tab_id.get()),
        tab.diff_state.mode() == DiffMode::Split,
        &tab.staged,
        tab.committing,
        tab.commit_error.as_deref(),
        sql_for_copy,
        can_commit,
        "No staged changes on this table.",
        k,
    )
}

pub fn build_drawer_for_query_result(
    s: &AppState,
    session: &SessionState,
    tab: &QueryTabState,
    res: &QueryResultTabState,
    k: &Kit,
) -> El {
    let engine = session.profile.engine;
    let sql_for_copy = res
        .edit_target()
        .and_then(|target| {
            res.staged
                .build_transaction_sql_with_sources(
                    engine,
                    &target.schema,
                    &target.table,
                    &target.column_sources,
                    &target.table_columns,
                )
                .ok()
        })
        .unwrap_or_default();
    let can_commit = res.staged.has_changes()
        && session.check_grid_ready().is_ok()
        && res.can_edit_target(engine, session.profile.safety).is_ok()
        && session.profile.safety != SafetyPolicy::ReadOnly;
    build_drawer_inner(
        s,
        format!("staged-diff-view-q-{}-{}", tab.tab_id.get(), tab.active_result),
        res.diff_state.mode() == DiffMode::Split,
        &res.staged,
        res.committing,
        res.commit_error.as_deref(),
        sql_for_copy,
        can_commit,
        "No staged changes on this query result.",
        k,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_drawer_inner(
    s: &AppState,
    diff_view_key: String,
    is_split: bool,
    staged: &StagedChanges,
    committing: bool,
    commit_error: Option<&str>,
    sql_for_copy: String,
    can_commit: bool,
    empty_label: &'static str,
    k: &Kit,
) -> El {
    let c = &k.c;

    let mut header = row()
        .key("staged-diff-header")
        .w_full()
        .h(38.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .fill(c.layer_01)
        .border_sides([1.0, 0.0, 1.0, 0.0], c.border_base)
        .child(icon_el(&icons::DIFF_CHANGES, c.text_accent))
        .child(text("Staged changes").font(k.ty.ui_medium).color(c.text_base).shrink().truncate());

    if staged.insert_count() > 0 {
        header = header.child(pill_badge(
            "staged-diff/ins",
            format!("+{}", staged.insert_count()),
            c.success.bg,
            c.success.fg,
            c.success.border,
            k,
        ));
    }
    if staged.update_count() > 0 {
        header = header.child(pill_badge(
            "staged-diff/upd",
            format!("~{}", staged.update_count()),
            c.warning.bg,
            c.warning.fg,
            c.warning.border,
            k,
        ));
    }
    if staged.delete_count() > 0 {
        header = header.child(pill_badge(
            "staged-diff/del",
            format!("-{}", staged.delete_count()),
            c.danger.bg,
            c.danger.fg,
            c.danger.border,
            k,
        ));
    }

    let mode_switch = SegmentedControl::new(&["Unified", "Split"], Some(usize::from(is_split)))
        .label("Diff layout mode")
        .as_tabs()
        .fit()
        .scrolls(false)
        .on_pick(|s: &mut AppState, idx, _| {
            s.set_staged_diff_mode(if idx == 1 { DiffMode::Split } else { DiffMode::Unified });
        })
        .build(k)
        .key("staged-diff-mode-switch");

    header = header
        .child(spacer())
        .child(mode_switch)
        .child(
            Button::new("Copy SQL")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .icon(&icons::COPY)
                .disabled(sql_for_copy.is_empty())
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    tx.copy(sql_for_copy.clone());
                    s.set_notice("Copied transaction SQL to clipboard", false);
                })
                .build(k)
                .key("staged-copy-sql-btn"),
        )
        .child(
            Button::new("Discard…")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .disabled(!staged.has_changes() || committing)
                .on_press(AppState::request_staged_discard)
                .build(k)
                .key("staged-discard-btn"),
        );

    let commit_label = if committing {
        header = header.child(Spinner::new().size(13.0).color(c.text_accent).build(k));
        "Committing…".to_owned()
    } else if staged.is_empty() {
        "Commit".to_owned()
    } else {
        format!("Commit {}", change_label(staged.change_count()))
    };

    header = header
        .child(
            Button::new(commit_label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Small)
                .icon(&icons::CHECK)
                .disabled(!can_commit)
                .on_press(|s: &mut AppState| s.commit_staged_changes())
                .build(k)
                .key("staged-commit-btn"),
        )
        .child(
            IconButton::new(k.glyph.close)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Mini)
                .label("Close staged diff drawer")
                .on_press(|s: &mut AppState| s.close_staged_diff_drawer())
                .build(k)
                .key("staged-close-btn"),
        );

    let mut drawer = col()
        .key("staged-diff-drawer")
        .w_full()
        .h_frac(0.45)
        .max_h(340.0)
        .min_h(0.0)
        .fill(c.bg_base)
        .child(header);

    if let Some(err) = commit_error {
        drawer = drawer.child(
            row()
                .key("staged-commit-error")
                .w_full()
                .px(12.0)
                .py(7.0)
                .gap(8.0)
                .center_y()
                .fill(c.danger.bg)
                .border_sides([0.0, 0.0, 1.0, 0.0], c.danger.border)
                .child(text(err).font(k.ty.small).color(c.danger.fg).grow(1.0).wrap()),
        );
    }

    if staged.is_empty() {
        drawer.child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .center()
                .child(text(empty_label).font(k.ty.ui).color(c.text_muted)),
        )
    } else {
        let diff = DiffView::new(AppState::active_staged_diff, AppState::active_staged_diff_mut)
            .key(diff_view_key)
            .scroll_bar(true)
            .a11y_line_labels(true)
            .build(s, k)
            .w_full()
            .grow(1.0)
            .min_h(0.0);
        drawer.child(diff)
    }
}

fn icon_el(ic: &'static rune::Icon, color: rune::Color) -> El {
    rune::icon(ic, 14.0).color(color)
}
