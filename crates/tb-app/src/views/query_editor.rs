use std::borrow::Cow;

use rune::{
    Align, ClipboardOffer, Cursor, Cx, Drag, El, Phase, PointerEvent, PointerPress, Tx, col, el, icon, row,
    spacer, text,
};
use rune_kit::syntax::{self, SyntaxTheme};
use rune_kit::{
    Button, ButtonVariant, Cell, Checkbox, CodeEditor, ControlSize, Dialog, Field, IconButton, IconButtonVariant, Kit,
    Menu, MenuItem, Placement, RollingText, ScrollBarStyle, Select, SelectAppearance, Spinner, Table, TextInput,
    context_menu,
};
use tb_core::{
    CellValue, DbObjectKind, ExportFormat, FkLookupComponent, ForeignKeyRef, SafetyPolicy, StagedCellValue,
    TableTransactionSupport, export_rows_for_engine, format_fk_lookup_display,
};

use crate::icons;
use crate::platform::{self, Action};
use crate::state::{
    AppState, GridSelection, GridRows, OverlayState, QUERY_LIMIT_OPTIONS, QueryResultTabState, QueryTabState, RowKey, SaveQueryModalState,
    SessionState,
};
use crate::views::explain_view;
use crate::views::pill_badge;
use crate::views::table_grid::{
    self, INLINE_EDITOR_WINDOW_MARGIN, InlineEditorBounds, cell_pill_el, is_numeric_udt,
    mount_fk_peek_popover, mount_inline_cell_editor,
};
use crate::views::table_scroll::attach_table_hscroll_shim;

const DISPLAY_LIMIT_HELP: &str =
    "Controls how many rows TableBricks keeps per result. The database still runs the full query.";

pub fn build_query_tab(
    s: &AppState,
    session: &SessionState,
    tab: &QueryTabState,
    k: &Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let action_bar = build_action_bar(
        tab,
        session,
        s.record_query_history,
        cx.layout_size("workspace-main-inner").map_or(300.0, |size| size[0]),
        k,
        layer,
    );

    let split_key = format!("query-split-body-{}", tab.tab_id.get());
    let total_h = cx.layout_size(&split_key).map_or(540.0, |sz| sz[1]).max(260.0);
    let max_editor_h = (total_h - 148.0).max(110.0);
    let editor_h = (total_h * tab.split_ratio).clamp(110.0, max_editor_h);

    let editor_pane = build_editor_pane(tab, editor_h, k);
    let splitter = build_split_handle(total_h, k);
    let results_pane = build_results_pane(s, session, tab, k, cx, layer);

    let split_body = col()
        .key(split_key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(editor_pane)
        .child(splitter)
        .child(results_pane);

    col()
        .key(format!("query-tab-root-{}", tab.tab_id.get()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(action_bar)
        .child(split_body)
}

fn build_action_bar(
    tab: &QueryTabState,
    session: &SessionState,
    record_query_history: bool,
    width: f32,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let width = width / k.text_scale().max(1.0);
    let timer_font = k.ty.small.mono().features("'tnum'");
    let tab_recording = tab.effective_record_history(record_query_history);
    let (current_excluded, buffer_excluded) = if tab_recording {
        tab.history_indicator_exclusions(session.profile.engine, session.sql_mode())
    } else {
        (false, false)
    };
    let history_label = if !tab_recording {
        "History Off"
    } else if current_excluded {
        "History Skipped"
    } else if buffer_excluded {
        "History: Current Only"
    } else {
        "History On"
    };
    // Leave room for Run selection and the longer history warnings.
    let history_width = if current_excluded || buffer_excluded { 140.0 } else { 90.0 };
    let show_limit = width >= 470.0;
    let show_history = width >= 470.0 + history_width;
    let overflow = width < 620.0 + history_width || tab.actions_menu.is_open();

    let mut bar = row()
        .key("query-action-bar")
        .w_full()
        .h(38.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .fill(c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted);

    if width >= 820.0 && !tab.running {
        let (line, col_num) = tab.cursor_line_col();
        bar = bar.child(
            text(format!("Ln {line}, Col {col_num}"))
                .key("query-cursor-pos")
                .font(timer_font)
                .color(c.text_muted)
                .shrink()
                .truncate(),
        );
    }
    if show_history {
        bar = bar.child(
            Button::new(history_label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(AppState::toggle_active_query_tab_history)
                .build(k)
                .key("query-history-toggle-btn"),
        );
    }
    if tab.running {
        bar = bar
            .child(Spinner::new().size(13.0).color(c.text_accent).build(k))
            .child(
                RollingText::new(format!("q-timer-{}", tab.tab_id.get()), format!("{:.1}s", tab.elapsed_ms as f64 / 1000.0))
                    .font(timer_font)
                    .color(c.text_base)
                    .value((tab.elapsed_ms / 100) as f64)
                    .trailing()
                    .build(k)
                    .px(2.0),
            );
    }
    bar = bar.child(spacer());
    if show_limit {
        bar = bar.child(build_query_limit(tab, k, layer));
    }
    let save_label = if tab.saving { "Saving…" } else if tab.is_dirty() { "Save •" } else { "Save" };
    let mut menu = Menu::new("query-more")
        .label("More query actions")
        .placement(Placement::BottomEnd)
        .trigger(
            Button::new("More")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .trailing(icon(k.glyph.triangle_down, 10.0))
                .build(k)
                .key("query-more-btn"),
        )
        .open_state(&tab.actions_menu, AppState::active_query_actions_mut);

    let actions = [
        ("Explain", "query-explain-btn", Action::ExplainQuery, "mod+shift+e", Some(&icons::EXPLAIN_TREE)),
        ("Format", "query-format-btn", Action::FormatSql, "mod+shift+f", None),
        (save_label, "query-save-btn", Action::SaveQuery, "mod+s", Some(&icons::BOOKMARK)),
        ("Run All", "query-run-all-btn", Action::RunAllQueries, "mod+shift+enter", Some(&icons::PLAY)),
    ];
    for (label, key, action, shortcut, glyph) in actions {
        if tab.running && action == Action::RunAllQueries {
            continue;
        }
        let disabled = (tab.running && action != Action::SaveQuery)
            || (tab.saving && action == Action::SaveQuery)
            || (tab.explain_loading && action == Action::ExplainQuery);
        let dispatch = move |s: &mut AppState, tx: &mut Tx| {
            platform::dispatch_action(s, action, tx);
        };
        if overflow && (action != Action::SaveQuery || tab.running || width < 285.0) {
            menu = menu.item(
                MenuItem::new(label)
                    .shortcut(platform::shortcut_label(action))
                    .disabled(disabled)
                    .on_select_tx(dispatch),
            );
        } else {
            let mut button = Button::new(label)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .shortcut(shortcut)
                .disabled(disabled)
                .on_press(dispatch);
            if let Some(icon) = glyph {
                button = button.icon(icon);
            }
            bar = bar.child(button.build(k).key(key));
        }
    }
    if !show_history {
        menu = menu.separator().item(MenuItem::new(history_label).on_select(AppState::toggle_active_query_tab_history));
    }
    if !show_limit {
        menu = menu.separator();
        for &(limit, label) in QUERY_LIMIT_OPTIONS {
            menu = menu.item(MenuItem::new(label).radio(tab.row_limit == limit).help(DISPLAY_LIMIT_HELP)
                .on_select(move |s: &mut AppState| s.set_active_query_row_limit(limit)));
        }
    }
    if overflow {
        bar = bar.child(menu.build(k, layer));
    }

    bar.child(if tab.running {
        Button::new(if tab.cancelling { "Cancelling…" } else { "Cancel" })
            .variant(ButtonVariant::Danger)
            .control_size(ControlSize::Small)
            .icon(&icons::STOP_SQUARE)
            .shortcut("mod+period")
            .disabled(tab.cancelling)
            .on_press(|s: &mut AppState| { s.cancel_active_query(); })
            .build(k)
            .key("query-cancel-btn")
    } else {
        Button::new(if tab.editor.anchor != tab.editor.focus { "Run selection" } else { "Run current" })
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Small)
            .icon(&icons::PLAY)
            .shortcut("mod+enter")
            .on_press(|s: &mut AppState| { s.run_active_query(false); })
            .build(k)
            .key("query-run-cur-btn")
    })
}

fn build_query_limit(tab: &QueryTabState, k: &Kit, layer: &mut Vec<El>) -> El {
    let limit_labels: Vec<&str> = QUERY_LIMIT_OPTIONS.iter().map(|(_, label)| *label).collect();
    Select::new(format!("query-limit-{}", tab.tab_id.get()), &limit_labels)
        .label("Rows to display per result")
        .help(DISPLAY_LIMIT_HELP)
        .appearance(SelectAppearance::Inline)
        .placement(Placement::BottomEnd)
        .current(Some(tab.row_limit_label()))
        .open(tab.limit_dropdown_open)
        .on_toggle(|s: &mut AppState| {
            if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
                q.limit_dropdown_open = !q.limit_dropdown_open;
            }
        })
        .on_close(|s: &mut AppState| {
            if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
                q.limit_dropdown_open = false;
            }
        })
        .on_choose(|s: &mut AppState, val, _| {
            let chosen = QUERY_LIMIT_OPTIONS
                .iter()
                .find(|(_, label)| *label == val)
                .map_or(Some(1000), |(lim, _)| *lim);
            s.set_active_query_row_limit(chosen);
        })
        .build(k, layer)
}

fn build_editor_pane(tab: &QueryTabState, editor_h: f32, k: &Kit) -> El {
    let c = &k.c;
    let code_style = k.ty.mono.lh(20.0);
    let placeholder = format!(
        "-- Write SQL here ({} Run Current, {} Run All)",
        platform::shortcut_label(Action::RunCurrentQuery),
        platform::shortcut_label(Action::RunAllQueries),
    );

    let editor = CodeEditor::new(&tab.editor)
        .key(format!("sql-editor-{}", tab.tab_id.get()))
        .language("sql")
        .wrap_anywhere(true)
        .style(code_style)
        .label("SQL query editor")
        .placeholder(placeholder)
        .plain()
        .height(editor_h.max(110.0))
        .scroll_bar(true)
        .line_home_end(true)
        .reveal_caret_on_focus(true)
        .highlight_active_line(true)
        .highlight_matching_brackets(true)
        .on_edit(AppState::active_query_editor_mut)
        .on_change(AppState::on_active_query_text_changed)
        .build(k)
        .w_full()
        .min_h(0.0);

    col()
        .key(format!("sql-editor-pane-{}", tab.tab_id.get()))
        .w_full()
        .h(editor_h)
        .min_h(110.0)
        .fill(c.bg_base)
        .child(editor)
}

fn build_split_handle(total_h: f32, k: &Kit) -> El {
    let c = &k.c;
    row()
        .key("sql-split-handle")
        .w_full()
        .h(6.0)
        .center()
        .fill(c.layer_01)
        .border_sides([1.0, 0.0, 1.0, 0.0], c.border_muted)
        .hover(c.hover)
        .cursor(Cursor::ResizeRow)
        .on_drag(move |s: &mut AppState, d: &mut Drag, _| match d.phase {
            Phase::Down => {
                d.data = s
                    .active_session()
                    .and_then(SessionState::active_query_tab)
                    .map_or(0.42, |q| q.split_ratio);
            }
            Phase::Move | Phase::Up => {
                let next = if d.cancelled() {
                    d.data
                } else {
                    d.data + d.dy / total_h
                };
                s.set_active_query_split_ratio(next);
            }
        })
        .child(el().size(36.0, 2.0).radius(1.0).fill(c.border_strong))
}

fn build_results_pane(
    s: &AppState,
    session: &SessionState,
    tab: &QueryTabState,
    k: &Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let header = build_results_header(session, tab, k);

    let body = if tab.show_explain {
        explain_view::build_explain_pane(tab, session, k)
    } else if let Some(err) = &tab.batch_error
        && tab.results.is_empty()
    {
        build_error_card(
            if tab.batch_cancelled {
                "Query Cancelled"
            } else {
                "Execution Failed"
            },
            err,
            None,
            tab.batch_cancelled,
            k,
        )
    } else if let Some(res) = tab.active_result_state() {
        if let Some(err) = &res.statement.error {
            build_error_card(
                &format!("Statement {} Failed", tab.active_result + 1),
                err,
                Some(&res.statement.sql),
                false,
                k,
            )
        } else if res.statement.is_tabular() {
            build_result_grid(s, session, tab, res, k, cx, layer)
        } else {
            build_dml_card(res, k)
        }
    } else if tab.running {
        col()
            .key("query-results-running")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .gap(10.0)
            .child(Spinner::new().size(18.0).color(c.text_accent).build(k))
            .child(
                text(format!("Executing SQL… ({:.1}s)", tab.elapsed_ms as f64 / 1000.0))
                    .font(k.ty.ui)
                    .color(c.text_muted),
            )
    } else {
        col()
            .key("query-results-empty")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .gap(6.0)
            .padding(24.0)
            .on_secondary_press(|s: &mut AppState, press, _| {
                s.clear_active_session_menus();
                if let Some(sess) = s.active_session_mut() {
                    sess.workspace_menu = Some(press);
                }
            })
            .child(text("No results yet").font(k.ty.body_medium).color(c.text_base))
            .child(
                text(format!(
                    "Press {} to execute the current statement, or {} to run all statements.",
                    platform::shortcut_label(Action::RunCurrentQuery),
                    platform::shortcut_label(Action::RunAllQueries),
                ))
                .font(k.ty.ui_compact)
                .color(c.text_muted),
            )
    };

    let mut pane = col()
        .key(format!("query-results-pane-{}", tab.tab_id.get()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(c.bg_base)
        .child(header);

    if !tab.show_explain && !tab.results.is_empty() {
        let status = if tab.running {
            let action = if tab.cancelling { "Cancelling" } else { "Running" };
            Some((format!("{action} · previous results"), c.text_accent, c.layer_01))
        } else if let Some(error) = &tab.batch_error {
            if tab.batch_cancelled {
                Some(("Cancelled · previous results".to_owned(), c.warning.fg, c.warning.bg))
            } else {
                Some((format!("Previous results · {error}"), c.danger.fg, c.danger.bg))
            }
        } else {
            None
        };
        if let Some((message, fg, bg)) = status {
            pane = pane.child(
                row().key("query-previous-results").w_full().px(10.0).py(5.0).fill(bg)
                    .child(text(&message).font(k.ty.ui_compact).color(fg).shrink().truncate().help(message)),
            );
        }
    }
    pane = pane.child(body);

    if !tab.show_explain
        && let Some(res) = tab.active_result_state()
        && res.statement.is_tabular()
        && res.statement.error.is_none()
    {
        let tx_support = res.transaction_support(session.profile.engine);
        if res
            .edit_target()
            .is_some_and(|t| t.object_kind == DbObjectKind::Table)
            && session.profile.safety != SafetyPolicy::ReadOnly
            && !matches!(tx_support, TableTransactionSupport::Supported)
        {
            pane = pane.child(table_grid::build_nontransactional_banner_for_support(&tx_support, k));
        }
        if res.staged.has_changes() && !res.diff_drawer_open {
            pane = pane.child(table_grid::build_staged_banner_for_changes(
                None,
                &res.staged,
                res.committing,
                k,
            ));
        }
    }

    pane
}

fn build_results_header(session: &SessionState, tab: &QueryTabState, k: &Kit) -> El {
    let c = &k.c;
    let mut tabs_row = row().gap(4.0).center_y().shrink();

    let has_explain_tab = tab.explain_plan.is_some() || tab.explain_loading || tab.explain_error.is_some();

    if tab.results.is_empty() && !has_explain_tab {
        tabs_row = tabs_row.child(text("Results").font(k.ty.small_medium).color(c.text_muted));
    } else {
        for (idx, res) in tab.results.iter().enumerate() {
            let selected = !tab.show_explain && idx == tab.active_result;
            let num = idx + 1;
            let base_label = if res.statement.error.is_some() {
                format!("Error {num}")
            } else if res.statement.is_tabular() {
                let suffix = if res.statement.truncated { "+" } else { "" };
                format!("Result {num} ({}{suffix})", res.statement.rows.len())
            } else if let Some(n) = res.statement.rows_affected {
                if n == 1 {
                    format!("Stmt {num} (1 row)")
                } else {
                    format!("Stmt {num} ({n} rows)")
                }
            } else {
                format!("Stmt {num} (OK)")
            };
            let label = if res.staged.has_changes() {
                format!("{base_label} • {}", res.staged.change_count())
            } else {
                base_label
            };
            let fg = if res.statement.error.is_some() {
                c.danger.fg
            } else if selected {
                c.text_base
            } else {
                c.text_muted
            };
            let bg = if selected { c.layer_02 } else { rune::Color::TRANSPARENT };
            let border = if selected { c.border_base } else { rune::Color::TRANSPARENT };

            tabs_row = tabs_row.child(
                row()
                    .key(format!("query-result-tab-{idx}"))
                    .role("tab")
                    .label(&label)
                    .focusable(true)
                    .h(24.0)
                    .px(9.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(bg)
                    .border(0.5, border)
                    .hover(c.hover)
                    .on_press(move |s: &mut AppState| s.select_active_query_result_tab(idx))
                    .child(
                        text(&label)
                            .font(if selected { k.ty.small_medium } else { k.ty.small })
                            .color(fg),
                    ),
            );
        }
        if has_explain_tab {
            let selected = tab.show_explain;
            let label = if tab.explain_loading {
                "Plan…"
            } else if tab.explain_error.is_some() {
                "Plan Error"
            } else {
                "Plan"
            };
            let fg = if tab.explain_error.is_some() {
                c.danger.fg
            } else if selected {
                c.text_accent
            } else {
                c.text_muted
            };
            tabs_row = tabs_row.child(
                row()
                    .key("query-result-tab-explain")
                    .role("tab")
                    .label(label)
                    .focusable(true)
                    .h(24.0)
                    .px(9.0)
                    .gap(5.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(if selected { c.layer_02 } else { rune::Color::TRANSPARENT })
                    .border(0.5, if selected { c.border_base } else { rune::Color::TRANSPARENT })
                    .hover(c.hover)
                    .on_press(|s: &mut AppState| s.show_active_query_explain_tab())
                    .child(rune::icon(&icons::EXPLAIN_TREE, 12.0).color(fg))
                    .child(
                        text(label)
                            .font(if selected { k.ty.small_medium } else { k.ty.small })
                            .color(fg),
                    ),
            );
        }
    }

    let mut summary_row = row().gap(8.0).center_y();
    if tab.batch_cancelled && tab.batch_error.is_none() {
        summary_row = summary_row.child(pill_badge(
            "query/cancelled-badge",
            "Cancelled",
            c.layer_02,
            c.warning.fg,
            c.border_muted,
            k,
        ));
    }
    if !tab.show_explain
        && let Some(res) = tab.active_result_state()
    {
        if res.refreshing {
            summary_row = summary_row.child(Spinner::new().size(12.0).color(c.icon_muted).build(k));
        }
        if res.statement.is_tabular() && res.statement.error.is_none() && res.edit_target().is_some() {
            let engine = session.profile.engine;
            let safety = session.profile.safety;
            let can_insert = session.check_grid_ready().is_ok()
                && res
                    .can_edit_target(engine, safety)
                    .is_ok_and(|t| t.column_sources.iter().any(Option::is_some));
            let can_delete = session.check_grid_ready().is_ok()
                && res.can_edit_target(engine, safety).is_ok()
                && res.selection.row().is_some_and(|rk| match rk {
                    RowKey::Draft(_) => true,
                    RowKey::Existing(idx) => {
                        res.staged.is_row_deleted(idx) || res.can_edit_existing_row(engine, safety, idx).is_ok()
                    }
                });
            summary_row = summary_row
                .child(
                    Button::new("Row")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Mini)
                        .icon(&icons::PLUS)
                        .disabled(!can_insert)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            s.insert_staged_row(tx);
                        })
                        .build(k)
                        .key("query-insert-row-btn"),
                )
                .child(
                    IconButton::new(&icons::TRASH)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Mini)
                        .label("Delete selected row")
                        .help("Toggle delete on selected row")
                        .disabled(!can_delete)
                        .on_press(|s: &mut AppState| s.toggle_delete_selected_row())
                        .build(k)
                        .key("query-delete-row-btn"),
                );
        }
        if res.statement.truncated {
            summary_row = summary_row.child(pill_badge(
                "query/truncated-badge",
                format!(
                    "Showing {} of {} rows",
                    res.statement.rows.len(),
                    res.statement.total_rows_seen
                ),
                c.layer_02,
                c.warning.fg,
                c.border_muted,
                k,
            ));
        } else if res.statement.is_tabular() && res.statement.error.is_none() {
            let summary = if res.statement.columns.is_empty() {
                if res.statement.rows.len() == 1 {
                    format!("1 row · 0 columns · {} ms", res.statement.elapsed_ms)
                } else {
                    format!("{} rows · 0 columns · {} ms", res.statement.rows.len(), res.statement.elapsed_ms)
                }
            } else {
                format!("{} rows · {} ms", res.statement.rows.len(), res.statement.elapsed_ms)
            };
            summary_row = summary_row.child(
                text(summary)
                    .font(k.ty.small)
                    .color(c.text_muted),
            );
        }
        if res.statement.is_tabular()
            && res.statement.error.is_none()
            && !res.statement.columns.is_empty()
            && !res.statement.rows.is_empty()
        {
            summary_row = summary_row.child(
                Button::new("Export")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Mini)
                    .icon(&icons::DOWNLOAD)
                    .help("Export loaded rows")
                    .shortcut("mod+e")
                    .on_press(|s: &mut AppState, tx: &mut Tx| {
                        s.open_export_modal_for_active_tab(tx);
                    })
                    .build(k)
                    .key("query-export-btn"),
            );
        }
    } else if !tab.show_explain
        && let Some(total_ms) = tab.total_duration_ms
    {
        summary_row = summary_row.child(
            text(format!("{total_ms} ms"))
                .font(k.ty.small)
                .color(c.text_muted),
        );
    }

    row()
        .key("query-results-header")
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .fill(c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(tabs_row)
        .child(spacer())
        .child(summary_row)
}

fn build_result_grid(
    s: &AppState,
    session: &SessionState,
    tab: &QueryTabState,
    res: &QueryResultTabState,
    k: &Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    if res.statement.columns.is_empty() {
        return build_zero_column_result(res, k);
    }

    let null_bg = c.layer_02;
    let null_fg = c.text_faint;
    let null_border = c.border_muted;
    let hover_bg = c.hover;
    let bool_true_fg = c.success.fg;
    let muted_fg = c.text_muted;
    let text_base = c.text_base;
    let text_accent = c.text_accent;
    let warn_bg = c.warning.bg;
    let warn_fg = c.warning.fg;
    let warn_border = c.warning.border;
    let success_bg = c.success.bg;
    let success_fg = c.success.fg;
    let danger_bg = c.danger.bg;
    let danger_fg = c.danger.fg;
    let ui_font = k.ty.ui_compact;
    let mono_font = k.ty.mono;
    let small_font = k.ty.small;
    let radius_xs = k.radius.xs;
    let anchor_rect = res
        .editing_cell
        .as_ref()
        .and_then(|_| rune::memo::window_layout("inline-editor-anchor"));
    let editor_size = res
        .editing_cell
        .as_ref()
        .and_then(|_| rune::memo::layout_size("inline-editor-wrap"));
    let win_size = res
        .editing_cell
        .as_ref()
        .and_then(|_| rune::memo::layout_size("tb-app-base"));
    let grid_rect = res
        .editing_cell
        .as_ref()
        .and_then(|_| rune::memo::layout("query-grid-clip"));
    let table_style = rune_kit::TableStyle::from_kit(k);
    let header_h = table_style.header_height;
    let row_h = table_style.row_height;
    let frozen_w = res.table.column_width("#").unwrap_or(52.0);

    let mut table = Table::new(
        |s: &AppState| s.active_query_result_table(),
        |s: &mut AppState| s.active_query_result_table_mut(),
        |s: &AppState| {
            s.active_session()
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_state)
                .map_or(0, QueryResultTabState::visual_row_count)
        },
        |s: &AppState, i| {
            let row_id = s
                .active_session()
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_state)
                .map_or_else(|| format!("r-{i}"), |r| r.row_id_string(i));
            Cow::Owned(row_id)
        },
    );
    for column in table_grid::grid_columns(&res.statement.columns, true) {
        table = table.column(column);
    }

    let visible_columns = table.visible_columns(s);
    let can_insert = session.check_grid_ready().is_ok()
        && res
            .can_edit_target(session.profile.engine, session.profile.safety)
            .is_ok_and(|t| t.column_sources.iter().any(Option::is_some));
    let mut built = table
        .row(move |s: &AppState, visual_idx, r| {
            let Some(res) = s
                .active_session()
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_state)
            else {
                return r;
            };
            let Some(row_key) = res.visual_row_key(visual_idx) else {
                return r;
            };
            let row_id = res.row_id_string(visual_idx);
            let is_sel = res.table.is_selected(&row_id);
            let mut r = r.on_secondary_press(move |s: &mut AppState, press, _| {
                s.clear_active_session_menus();
                if !s.commit_inline_cell_edit() {
                    return;
                }
                if let Some(res_mut) = s
                    .active_session_mut()
                    .and_then(SessionState::active_query_tab_mut)
                    .and_then(QueryTabState::active_result_if_visible_mut)
                {
                    res_mut.table.select(row_id.clone());
                    res_mut.selection = GridSelection::Row(row_key);
                    res_mut.row_menu = Some((row_key, press));
                }
            });
            if !is_sel {
                match row_key {
                    RowKey::Draft(_) => {
                        r = r.fill(success_bg);
                    }
                    RowKey::Existing(idx) if res.staged.is_row_deleted(idx) => {
                        r = r.fill(danger_bg);
                    }
                    _ => {}
                }
            }
            r
        })
        .cell(move |s: &AppState, visual_idx, col_id| {
            let Some(res) = s
                .active_session()
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_state)
            else {
                return Cell::text("");
            };
            let Some(row_key) = res.visual_row_key(visual_idx) else {
                return Cell::text("");
            };
            if col_id == "#" {
                return match row_key {
                    RowKey::Draft(_) => Cell::text("+").mono().color(success_fg),
                    RowKey::Existing(idx) if res.staged.is_row_deleted(idx) => {
                        Cell::text("−").mono().color(danger_fg)
                    }
                    RowKey::Existing(idx) if res.staged.is_row_updated(idx) => {
                        Cell::text(format!("• {}", idx + 1)).mono().color(warn_fg)
                    }
                    RowKey::Existing(idx) => Cell::text((idx + 1).to_string()).mono().muted(),
                };
            }
            let Some(col_idx) = col_id.strip_prefix("c-").and_then(|n| n.parse::<usize>().ok()) else {
                return Cell::text("");
            };
            let Some(col_meta) = res.statement.columns.get(col_idx) else {
                return Cell::text("");
            };
            let row_id_str = res.row_id_string(visual_idx);

            if let Some(ref editing) = res.editing_cell
                && editing.row_key == row_key
                && editing.col_idx == col_idx
            {
                let anchor = row()
                    .key("inline-editor-anchor")
                    .w_full()
                    .h(24.0)
                    .px(4.0)
                    .center_y()
                    .radius(radius_xs)
                    .fill(text_accent.alpha(0.10))
                    .border(1.0, text_accent.alpha(0.55));
                return Cell::el(anchor);
            }

            let is_draft_default = matches!(row_key, RowKey::Draft(id) if res
                .staged
                .insert_row(id)
                .and_then(|d| d.values.get(col_idx))
                .is_some_and(|v| matches!(v, StagedCellValue::DefaultExpr)));
            let is_draft_computed = matches!(row_key, RowKey::Draft(_))
                && res
                    .edit_target()
                    .is_some_and(|t| t.source_column(col_idx).is_none());
            let is_cell_edited =
                matches!(row_key, RowKey::Existing(idx) if res.staged.effective_existing_cell(idx, col_idx).is_some());
            let val = res.effective_cell(row_key, col_idx);

            let display_el = if is_draft_computed {
                text("—").font(small_font).color(null_fg)
            } else if is_draft_default {
                cell_pill_el("DEFAULT", null_bg, null_fg, null_border, small_font, radius_xs)
                    .key(format!("cell-default/{row_id_str}/{col_idx}"))
            } else {
                match &val {
                    CellValue::Null => cell_pill_el("NULL", null_bg, null_fg, null_border, small_font, radius_xs),
                    CellValue::Bool(b) => text(if *b { "true" } else { "false" })
                        .font(mono_font)
                        .color(if *b { bool_true_fg } else { muted_fg })
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                    v if v.is_mono() => text(v.display_compact())
                        .font(mono_font)
                        .color(text_base)
                        .align(if is_numeric_udt(&col_meta.udt_name) {
                            Align::End
                        } else {
                            Align::Start
                        })
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                    v => text(v.display_compact())
                        .font(ui_font)
                        .color(text_base)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                }
            };

            let right_aligned = is_numeric_udt(&col_meta.udt_name);
            let pad = table_style.cell_pad;
            let mut inner = row().role("none").grow(1.0).h_full().min_w(0.0)
                .ml(-pad).mr(-pad).px(pad).gap(4.0).center_y();
            if right_aligned {
                inner = inner.child(spacer()).child(display_el);
            } else {
                inner = inner.child(el().grow(1.0).min_w(0.0).child(display_el));
            }
            if is_cell_edited {
                inner = inner
                    .radius(radius_xs)
                    .fill(warn_bg)
                    .border(0.5, warn_border);
            }

            let col_fks: Vec<(ForeignKeyRef, Vec<FkLookupComponent>)> = res
                .edit_target()
                .and_then(|t| {
                    let src = t.source_column(col_idx)?;
                    Some(
                        t.foreign_keys_for_source_column(&src.name)
                            .into_iter()
                            .filter_map(|fk| res.resolve_fk_for_row(fk, row_key).map(|comps| (fk.clone(), comps)))
                            .collect::<Vec<_>>(),
                    )
                })
                .unwrap_or_default();
            let anchor_key = format!("fk-peek-{row_id_str}-{col_idx}");
            let fk_for_press = col_fks.clone();
            let anchor_for_cell = anchor_key.clone();

            if res.selection == GridSelection::Cell(row_key, col_idx) {
                inner = inner.outline(1.5, -1.5, text_accent);
            }
            inner = inner
                .on_secondary_press(move |s: &mut AppState, press, _| {
                    s.clear_active_session_menus();
                    if !s.select_table_cell(row_key, col_idx) {
                        return;
                    }
                    if let Some(res) = s.active_session_mut().and_then(SessionState::active_query_tab_mut)
                        .and_then(QueryTabState::active_result_if_visible_mut)
                    {
                        res.row_menu = Some((row_key, press));
                    }
                })
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    if platform::is_primary_mod(tx.mods()) && !fk_for_press.is_empty() {
                        if fk_for_press.len() == 1 {
                            let (ref fk, ref comps) = fk_for_press[0];
                            s.jump_to_foreign_key(fk.clone(), comps.clone(), tx);
                        } else {
                            s.open_fk_peek_choices(anchor_for_cell.clone(), fk_for_press.clone());
                        }
                    } else {
                        s.select_table_cell(row_key, col_idx);
                    }
                })
                .on_double_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.begin_cell_edit(row_key, col_idx, tx);
                });

            if !col_fks.is_empty() {
                let anchor_for_click = anchor_key.clone();
                let btn_label = if col_fks.len() == 1 {
                    format!("Inspect {} foreign key", col_fks[0].0.target_table)
                } else {
                    format!("Inspect {} foreign keys", col_fks.len())
                };
                let fk_btn = row()
                    .key(anchor_key)
                    .role("button")
                    .label(btn_label)
                    .focusable(false)
                    .size(18.0, 18.0)
                    .center()
                    .radius(radius_xs)
                    .fill(null_bg)
                    .border(0.5, null_border)
                    .hover(hover_bg)
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        if platform::is_primary_mod(tx.mods()) && col_fks.len() == 1 {
                            let (ref fk, ref comps) = col_fks[0];
                            s.jump_to_foreign_key(fk.clone(), comps.clone(), tx);
                        } else {
                            s.open_fk_peek_choices(anchor_for_click.clone(), col_fks.clone());
                        }
                    })
                    .child(icon(&icons::ARROW_UP_RIGHT, 11.0).color(text_accent));
                inner = inner.child(fk_btn);
            }

            Cell::el(inner)
        })
        .zebra(true)
        .scroll_wide(true)
        .virtual_columns(true)
        .frozen_columns(1)
        .scroll_bar_styled(ScrollBarStyle::from_kit(k).always_visible())
        .name(format!("{} result rows", tab.title))
        .on_select(|s: &mut AppState, row_id, _| s.select_active_tab_row(row_id))
        .build(s, k)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_secondary_press_local(move |s: &mut AppState, ev: PointerEvent, _| {
            if ev.y >= header_h {
                s.clear_active_session_menus();
                if let Some(res_mut) = s
                    .active_session_mut()
                    .and_then(SessionState::active_query_tab_mut)
                    .and_then(QueryTabState::active_result_if_visible_mut)
                {
                    res_mut.space_menu = Some(PointerPress {
                        x: ev.window_x,
                        y: ev.window_y,
                    });
                }
            }
        });

    if can_insert {
        built = built.on_double_press(move |s: &mut AppState, tx: &mut Tx| {
            let Some(point) = tx.press_point() else {
                return;
            };
            let row_count = s
                .active_session()
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_if_visible)
                .map_or(0, QueryResultTabState::visual_row_count);
            let rows_bottom = header_h + row_count as f32 * row_h;
            if point.y >= rows_bottom {
                s.insert_staged_row(tx);
            }
        });
    }

    let grid = if res.visual_row_count() == 0 {
        el().w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(built.w_full().h_full())
            .child(
                el().pin(Some(0.0), Some(32.0), Some(0.0), Some(0.0))
                    .inert()
                    .center()
                    .child(
                        text("Query returned 0 rows")
                            .font(k.ty.ui)
                            .color(c.text_muted),
                    ),
            )
    } else {
        built
    };

    let table_key = res.table_key.clone();
    let grid_host = attach_table_hscroll_shim(&table_key, grid, cx)
        .on_key_preview(move |s, ev, tx| table_grid::grid_key(s, ev, tx, &table_key, &visible_columns));

    let visible_anchor = anchor_rect.filter(|&[ax, ay, aw, ah]| {
        grid_rect.is_none_or(|[gx, gy, gw, gh]| {
            ax + aw > gx + frozen_w && ax < gx + gw && ay + ah > gy && ay < gy + gh
        })
    });
    let min_y = grid_rect.map_or(INLINE_EDITOR_WINDOW_MARGIN, |[_, gy, _, _]| {
        (gy + header_h).max(INLINE_EDITOR_WINDOW_MARGIN)
    });

    let mut grid_host = col()
        .key("query-grid-clip")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(grid_host);
    if res.editing_cell.is_some() && visible_anchor.is_none() {
        grid_host = grid_host.on_any_press(|s: &mut AppState, _btn, _p, _| {
            s.commit_inline_cell_edit();
        });
    }

    if let Some(ref editing) = res.editing_cell
        && let Some(col_meta) = res
            .edit_target()
            .and_then(|t| t.source_column(editing.col_idx))
            .or_else(|| res.statement.columns.get(editing.col_idx))
        && let Some(anchor) = visible_anchor
    {
        let bounds = InlineEditorBounds {
            anchor,
            min_y,
            editor_size,
            win_size,
        };
        mount_inline_cell_editor(editing, col_meta, bounds, res.table_key.clone(), k, layer);
    }

    if let Some(ref peek) = res.fk_peek {
        mount_fk_peek_popover(session.profile.engine, peek, k, layer);
    }

    if let Some((row_key, press)) = res.row_menu {
        build_query_row_context_menu(session, res, row_key, press, grid_host, k, layer)
    } else if let Some(press) = res.space_menu {
        context_menu("query-space-ctx", grid_host, Some(press))
            .item(
                MenuItem::new("Refresh")
                    .disabled(tab.running)
                    .icon(&icons::REFRESH)
                    .on_select(|s: &mut AppState| s.refresh_active_query_result()),
            )
            .on_close(|s: &mut AppState| {
                if let Some(res_mut) = s
                    .active_session_mut()
                    .and_then(SessionState::active_query_tab_mut)
                    .and_then(QueryTabState::active_result_if_visible_mut)
                {
                    res_mut.space_menu = None;
                }
            })
            .build(k, layer)
            .w_full()
            .grow(1.0)
            .min_h(0.0)
    } else {
        grid_host
    }
}

fn build_query_row_context_menu(
    session: &SessionState,
    res: &QueryResultTabState,
    row_key: RowKey,
    press: rune::PointerPress,
    grid_host: El,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let engine = session.profile.engine;
    let safety = session.profile.safety;
    let col_count = res.statement.columns.len();
    let ready = session.check_grid_ready().is_ok();
    let can_insert = ready && res
        .can_edit_target(engine, safety)
        .is_ok_and(|t| t.column_sources.iter().any(Option::is_some));
    let delete_allowed = ready && match row_key {
        RowKey::Draft(_) => res.can_edit_target(engine, safety).is_ok(),
        RowKey::Existing(idx) => {
            (res.staged.is_row_deleted(idx) && res.can_edit_target(engine, safety).is_ok())
                || res.can_edit_existing_row(engine, safety, idx).is_ok()
        }
    };

    let delete_label = match row_key {
        RowKey::Draft(_) => "Remove Draft Row",
        RowKey::Existing(idx) if res.staged.is_row_deleted(idx) => "Undo Row Delete",
        RowKey::Existing(_) => "Delete Row",
    };

    let mut menu = context_menu("query-row-ctx", grid_host, Some(press));
    if let Some(col) = res.selection.column_for(row_key) {
        let nullable = res.edit_target().and_then(|t| t.source_column(col)).is_some_and(|c| c.nullable);
        let editable = ready && res.can_edit_cell(engine, safety, row_key, col).is_ok();
        menu = table_grid::cell_menu_items(menu, res, row_key, col, editable, nullable);
    }

    menu = menu
        .item(
            MenuItem::new("Insert New Row")
                .disabled(!can_insert)
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.insert_staged_row(tx);
                }),
        )
        .item(
            MenuItem::new(delete_label)
                .disabled(!delete_allowed)
                .on_select(move |s: &mut AppState| s.toggle_delete_row(row_key)),
        );

    let eff_row: Vec<CellValue> = (0..col_count).map(|ci| res.effective_cell(row_key, ci)).collect();
    let mut fk_links = Vec::new();
    for fk in res.all_foreign_keys() {
        let Some(comps) = res.resolve_fk_for_row(&fk, row_key) else {
            continue;
        };
        fk_links.push((fk, comps));
    }
    if !fk_links.is_empty() {
        menu = menu.separator();
        for (fk, comps) in fk_links {
            let label = if let Some(target_col) = fk.target_column()
                && let Some(comp) = comps.first()
            {
                format!(
                    "Open FK → {}.{} ({})",
                    fk.target_table,
                    target_col,
                    comp.value.display_compact()
                )
            } else {
                format!("Open FK → {} ({})", fk.target_table, format_fk_lookup_display(&comps))
            };
            menu = menu.item(MenuItem::new(label).on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                s.jump_to_foreign_key(fk.clone(), comps.clone(), tx);
            }));
        }
    }

    let (export_schema, export_table) = match res.edit_target() {
        Some(t) => (Some(t.schema.as_str()), t.table.as_str()),
        None => (None, "query_result"),
    };
    let row_slice = vec![eff_row];
    let json_text = export_rows_for_engine(
        engine,
        ExportFormat::Json,
        export_schema,
        export_table,
        &res.statement.columns,
        &row_slice,
    );
    let insert_text = export_rows_for_engine(
        engine,
        ExportFormat::SqlInsert,
        export_schema,
        export_table,
        &res.statement.columns,
        &row_slice,
    );

    menu.separator()
        .item(MenuItem::new("Copy Row as JSON").on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
            let offer = ClipboardOffer::new()
                .mime("application/json", json_text.as_bytes().to_vec())
                .text(json_text.clone());
            tx.copy_formats(offer);
            s.set_notice("Copied row as JSON", false);
        }))
        .item(MenuItem::new("Copy Row as SQL INSERT").on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
            let offer = ClipboardOffer::new()
                .mime("application/sql", insert_text.as_bytes().to_vec())
                .text(insert_text.clone());
            tx.copy_formats(offer);
            s.set_notice("Copied row as SQL INSERT", false);
        }))
        .separator()
        .item(
            MenuItem::new("Refresh")
                .disabled(!ready)
                .icon(&icons::REFRESH)
                .on_select(|s: &mut AppState| s.refresh_active_query_result()),
        )
        .on_close(|s: &mut AppState| {
            if let Some(res_mut) = s
                .active_session_mut()
                .and_then(SessionState::active_query_tab_mut)
                .and_then(QueryTabState::active_result_if_visible_mut)
            {
                res_mut.row_menu = None;
            }
        })
        .build(k, layer)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
}

fn build_zero_column_result(res: &QueryResultTabState, k: &Kit) -> El {
    let c = &k.c;
    let headline = if res.statement.truncated {
        format!(
            "Query returned {} of {} rows with 0 columns",
            res.statement.rows.len(),
            res.statement.total_rows_seen
        )
    } else if res.statement.rows.len() == 1 {
        "Query returned 1 row with 0 columns".to_owned()
    } else {
        format!("Query returned {} rows with 0 columns", res.statement.rows.len())
    };

    col()
        .key("query-zero-columns")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .gap(6.0)
        .padding(24.0)
        .child(text(headline).font(k.ty.body_medium).color(c.text_base))
        .child(
            text("No columns were returned for this result set. Check your SELECT list if you expected column values.")
                .font(k.ty.ui_compact)
                .color(c.text_muted)
                .wrap(),
        )
}

fn build_dml_card(res: &QueryResultTabState, k: &Kit) -> El {
    let c = &k.c;
    let headline = match res.statement.rows_affected {
        Some(1) => "1 row affected".to_owned(),
        Some(n) => format!("{n} rows affected"),
        None => "Statement executed successfully".to_owned(),
    };
    let highlighted = syntax::Highlighter::builtin().highlight(Some("sql"), &res.statement.sql);
    let spans = SyntaxTheme::from_kit(k).spans(&highlighted, 0);

    col()
        .key("query-dml-summary")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(20.0)
        .child(
            col()
                .w_full()
                .max_w(620.0)
                .padding(14.0)
                .gap(10.0)
                .radius(k.radius.md)
                .fill(c.layer_01)
                .border(0.5, c.border_base)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(pill_badge(
                            "query/dml-ok",
                            "OK",
                            c.success.bg,
                            c.success.fg,
                            c.success.border,
                            k,
                        ))
                        .child(text(headline).font(k.ty.ui_medium).color(c.text_base))
                        .child(spacer())
                        .child(
                            text(format!("{} ms", res.statement.elapsed_ms))
                                .font(k.ty.small)
                                .color(c.text_muted),
                        ),
                )
                .child(
                    col()
                        .w_full()
                        .padding(10.0)
                        .radius(k.radius.sm)
                        .fill(c.bg_base)
                        .border(0.5, c.border_muted)
                        .child(
                            rune::rich(&res.statement.sql, spans)
                                .font(k.ty.mono)
                                .color(c.text_base)
                                .w_full()
                                .wrap(),
                        ),
                ),
        )
}

fn build_error_card(title: &str, message: &str, sql: Option<&str>, is_warning: bool, k: &Kit) -> El {
    let c = &k.c;
    let tone_fg = if is_warning { c.warning.fg } else { c.danger.fg };
    let tone_border = if is_warning { c.warning.border } else { c.danger.border };
    let mut card = col()
        .key("query-error-card")
        .w_full()
        .max_w(680.0)
        .padding(14.0)
        .gap(10.0)
        .radius(k.radius.md)
        .fill(c.layer_01)
        .border(0.5, tone_border)
        .child(text(title).font(k.ty.ui_medium).color(tone_fg))
        .child(text(message).font(k.ty.mono).color(c.text_base).w_full().wrap());

    if let Some(stmt_sql) = sql {
        card = card.child(
            col()
                .w_full()
                .padding(10.0)
                .radius(k.radius.sm)
                .fill(c.bg_base)
                .border(0.5, c.border_muted)
                .child(text(stmt_sql).font(k.ty.mono).color(c.text_muted).w_full().wrap()),
        );
    }

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(20.0)
        .child(card)
}

pub fn build_save_query_modal(s: &AppState, modal: &SaveQueryModalState, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let closing = modal.close.is_some();
    let session = s.sessions.get(&modal.session_id);
    let query = session.and_then(|session| session.tabs.iter().find(|t| t.id == modal.tab_id))
        .and_then(|tab| tab.as_query());
    let saving = query.is_some_and(|q| q.saving);
    let mut body = col().w_full().px(20.0).pb(18.0).gap(12.0);
    if closing && let (Some(session), Some(query)) = (session, query) {
        body = body.child(
            text(format!("{} · {}", query.title, session.profile.name))
                .font(k.ty.ui).color(c.text_muted).wrap().w_full(),
        );
    }

    if modal.editing_id.is_none() && !saving {
        let name_input = TextInput::new(&modal.name)
            .label("Query name")
            .placeholder("Active Greendale Roster")
            .width(None)
            .on_edit(AppState::save_query_name_mut)
            .on_submit(|s: &mut AppState, tx| s.submit_save_query_modal(tx))
            .build(k)
            .key("save-query-name");

        let folder_input = TextInput::new(&modal.folder)
            .label("Folder")
            .placeholder("Reporting (optional)")
            .width(None)
            .on_edit(AppState::save_query_folder_mut)
            .on_submit(|s: &mut AppState, tx| s.submit_save_query_modal(tx))
            .build(k)
            .key("save-query-folder");

        let scope_check = Checkbox::new(modal.scope_all_connections)
            .label("Share across all connections")
            .on_toggle(|s: &mut AppState| {
                if let OverlayState::SaveQuery(ref mut m) = s.overlay {
                    m.scope_all_connections = !m.scope_all_connections;
                }
            })
            .build(k);

        body = body
            .child(Field::new().label("Name").control(name_input).build(k))
            .child(Field::new().label("Folder").control(folder_input).build(k))
            .child(scope_check);
    }
    if let Some(err) = &modal.error {
        body = body.child(text(err).font(k.ty.ui_compact).color(c.danger.fg).wrap().w_full());
    }

    let mut actions = row().w_full().gap(8.0);
    if closing && !saving {
        actions = actions.child(
            Button::new("Discard")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(AppState::discard_query_on_close)
                .build(k)
                .key("save-query-discard-btn"),
        );
    }
    let label = if saving { "Saving…" } else if closing { "Save" } else { "Save Query" };
    actions = actions.child(spacer())
        .child(
            Button::new(if saving { "Keep Open" } else { "Cancel" })
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(AppState::cancel_save_query)
                .build(k)
                .key("save-query-cancel-btn"),
        )
        .child(
            Button::new(label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .disabled(saving)
                .on_press(AppState::submit_save_query_modal)
                .build(k)
                .key("save-query-submit-btn"),
        );
    let title = if closing { "Save changes before closing?" } else { "Save SQL Query" };
    Dialog::new("save-query-modal", title)
        .open(true)
        .width(440.0)
        .fit()
        .on_close_tx(AppState::cancel_save_query)
        .child(body.child(actions))
        .build(k, layer);
}
