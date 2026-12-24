#![allow(clippy::expect_used)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::{ColorScheme, Env, Key, KeyEvent, Mods, Runtime, WheelEvent};
use rune_kit::diff::DiffMode;
use tb_app::platform::{Action, MenuContext, dispatch_action};
use tb_app::scenes::{reset_to_sample_state, sample_store_data};
use tb_app::state::{
    AppState, GridRows, CONSOLE_DEFAULT_HEIGHT, CONSOLE_MIN_HEIGHT, CONSOLE_MIN_STAGE_HEIGHT, ConnectionState,
    ConsoleLogEntry, OverlayState, PickerKind, RowKey, SESSION_RAIL_DEFAULT_WIDTH, SESSION_RAIL_MAX_WIDTH,
    SESSION_RAIL_MIN_WIDTH, Screen, SessionState, SidebarTab, TableViewMode, WORKSPACE_AUTOSAVE_DEBOUNCE_SECS,
};
use tb_app::views;
use tb_app::worker::{CredentialBackend, SessionConnector, WorkerBridge, WorkerCmd};
use tb_core::{
    AppearancePreference, CellValue, ColumnMeta, ColumnSummary, ConnectionProfile, ConnectionStore, DatabaseInfo,
    DbEngine, DbError, DbObject, DbObjectKind, DbSession, EnvTag, ExecutedSql, ExplainPlan, ExportFormat,
    FkLookupComponent, FkPeekRow, ForeignKeyRef, IndexInfo, MysqlQuoteMode, PageRequest, PasswordMode,
    PostgresSessionMode, QueryBatchResult, QueryStatementResult, RawCellValue, SafetyPolicy, SavedQuery,
    SavedQueryId, SchemaInfo, ServerInfo, SettingsStore, SqlSessionMode, SqliteRawValue, StagedCellValue,
    StagedCommitBatch, StoreData, TablePage, TableStats, TableStructure, TableTransactionSupport,
    TransactionOutcome, WorkspaceStateStore, build_fk_where_clause_for_engine, connect_session,
    format_fk_lookup_display,
};
use tb_update::{UpdateFailure, UpdateStatus};

fn sample_runtime(dark: bool) -> Runtime<AppState> {
    let mut state = AppState::init_in_memory(sample_store_data());
    reset_to_sample_state(&mut state, dark);
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(dark, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt
}

#[test]
fn launcher_renders_filters_and_opens_and_dismisses_connection_form() {
    let mut rt = sample_runtime(true);
    rt.frame(0.0);

    let tree = rt.accessibility_tree();
    let has_label = |label: &str| tree.nodes.iter().any(|(_, n)| n.label() == Some(label));
    assert!(has_label("greendale_local"));
    assert!(has_label("greendale_prod"));

    let (x, y) = rt.find("launcher/filter/Production").expect("Production filter");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.0);
    let filtered_tree = rt.accessibility_tree();
    assert!(filtered_tree.nodes.iter().any(|(_, n)| n.label() == Some("greendale_prod")));
    assert!(!filtered_tree.nodes.iter().any(|(_, n)| n.label() == Some("greendale_local")));

    rt.key(KeyEvent {
        key: Key::Command('n'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(matches!(rt.state.overlay, OverlayState::ConnectionForm(_)));
    assert!(rt.find("connection-form-dialog").is_some());

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.find("connection-form-dialog").is_none());
}

#[test]
fn connected_workspace_focuses_on_one_database_chooser_until_open() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    let id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| rt.find("stage-no-db").is_some());
    let workspace_controls = [
        "toolbar-open-db",
        "toolbar-new-sql",
        "sidebar-search",
        "inspector-pane-inner",
        "workspace-console",
    ];
    for size in [(1280.0, 800.0), (860.0, 560.0)] {
        rt.set_viewport(size, 1.0);
        rt.frame(0.5);
        settle_frames(&mut rt);
        for key in workspace_controls {
            assert!(rt.find(key).is_none(), "{key}");
        }
        let elements = rt.elements();
        let button = find_el_by_key(&elements, "choose-database");
        assert!(button.visible[2] > 0.0 && button.visible[3] > 0.0);
        assert!(!elements.iter().any(|e| {
            e.label.as_deref().is_some_and(|label| label.contains("Switch database") || label == "greendale_idp_dev")
        }));
    }
    rt.update(|s, tx| {
        let menu = MenuContext::from_state(s);
        assert!(menu.choosing_database && !menu.sidebar_open && !menu.inspector_open);
        for action in [Action::NewQueryTab, Action::QuickJumpObject, Action::ToggleSidebar, Action::ToggleInspector] {
            assert!(!dispatch_action(s, action, tx));
        }
    });
    let (x, y) = rt.find("choose-database").expect("Open Database");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.5);
    assert!(matches!(&rt.state.overlay, OverlayState::Picker(p) if p.kind == PickerKind::Database));
    rt.key(KeyEvent::from(Key::Text("greendale".into())));
    settle_frames(&mut rt);
    rt.key(KeyEvent::from(Key::Enter));
    poll_until(&mut rt, Duration::from_secs(3), |rt| rt.find("stage-ready").is_some());
    rt.set_viewport((1280.0, 800.0), 1.0);
    rt.frame(0.5);
    settle_frames(&mut rt);
    assert_eq!(rt.state.sessions.len(), 1);
    assert_eq!(rt.state.active_session().expect("session").current_database_name(), Some("greendale_idp_dev"));
    assert!(rt.find("choose-database").is_none());
    for key in workspace_controls {
        assert!(rt.find(key).is_some(), "{key}");
    }
}

#[test]
fn workspace_database_picker_and_pane_toggles_work() {
    let mut rt = sample_runtime(false);
    rt.update(|s, _| {
        let (_, apply) = tb_app::scenes::SCENES
            .iter()
            .find(|(name, _)| *name == "workspace-connected-light")
            .expect("connected light scene");
        apply(s);
    });
    rt.frame(0.0);

    assert!(matches!(rt.state.screen, Screen::Workspace(_)));
    assert!(rt.find("workspace-console").is_some());
    assert!(rt.find("inspector-pane-inner").is_some());

    rt.key(KeyEvent {
        key: Key::Command('2'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").console_open, Some(false));
    assert!(rt.find("workspace-console").is_none());

    rt.key(KeyEvent {
        key: Key::Command('3'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(!rt.state.active_session().expect("session").inspector_pane.is_open());

    rt.key(KeyEvent {
        key: Key::Command('1'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(!rt.state.active_session().expect("session").sidebar_pane.is_open());

    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::Picker(ref p) if p.kind == PickerKind::Database
    ));
    assert!(rt.find("picker-dialog").is_some());

    rt.key(KeyEvent::from(Key::Text("study".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);

    assert!(matches!(rt.state.overlay, OverlayState::None));
    let active_db = rt
        .state
        .active_session()
        .expect("session")
        .status
        .as_connected()
        .expect("connected")
        .active_database
        .as_deref();
    assert_eq!(active_db, Some("study_groups_dev"));
}

#[test]
fn responsive_workspace_restores_pane_widths_and_respects_explicit_toggles() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.sidebar_pane.set_width(280.0);
        session.inspector_pane.set_width(328.0);
    });
    settle_frames(&mut rt);
    let wide = element_rect(&rt, "workspace-main-inner");
    let tab = rt.state.active_session().expect("session").active_tab.expect("tab").get();
    let results = format!("query-results-pane-{tab}");
    for (width, height) in [(860.0, 800.0), (1280.0, 560.0), (1152.0, 720.0), (1280.0, 800.0), (860.0, 560.0)] {
        rt.set_viewport((width, height), 1.0);
        settle_frames(&mut rt);
        let menu = MenuContext::from_state(&rt.state);
        let full = width > 860.0;
        assert_eq!(menu.inspector_open, full);
        assert_eq!(menu.console_open, height > 560.0);
        assert_eq!(rt.find("workspace-console").is_some(), menu.console_open);
        let main = element_rect(&rt, "workspace-main-inner");
        assert!((main[2] - (width - 280.0 - if full { 328.0 } else { 0.0 })).abs() <= 2.0, "{main:?}");
        if (width, height) == (1280.0, 800.0) {
            assert_eq!(main, wide);
        }
    }
    let expanded = element_rect(&rt, &results)[3];
    click_button_by_label(&mut rt, "Toggle console log");
    click_button_by_label(&mut rt, "Toggle inspector");
    for _ in 0..24 {
        rt.frame(1.0 / 60.0);
    }
    let menu = MenuContext::from_state(&rt.state);
    assert!(menu.console_open && menu.inspector_open);
    assert!(rt.find("workspace-console").is_some());
    assert!(element_rect(&rt, &results)[3] < expanded);
    let main = element_rect(&rt, "workspace-main-inner");
    assert!((298.0..400.0).contains(&main[2]), "{main:?}");
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.inspector_pane.width(), 328.0);
    assert_eq!(session.sidebar_pane.width(), 280.0);
    for key in ['2', '3'] {
        rt.key(KeyEvent { key: Key::Command(key), mods: Mods { cmd: true, ..Default::default() } });
    }
    for _ in 0..24 {
        rt.frame(1.0 / 60.0);
    }
    rt.set_viewport((1280.0, 800.0), 1.0);
    settle_frames(&mut rt);
    let menu = MenuContext::from_state(&rt.state);
    assert!(!menu.console_open && !menu.inspector_open);
    assert!(rt.find("workspace-console").is_none());
    assert!(element_rect(&rt, "workspace-main-inner")[2] > wide[2]);
}

#[test]
fn responsive_workspace_keeps_resized_details_open_across_sessions() {
    let mut rt = sample_runtime(true);
    rt.set_viewport((1152.0, 720.0), 1.0);
    apply_scene(&mut rt, "workspace-multi-session-dark");
    settle_frames(&mut rt);
    let (x, y) = rt.find("inspector-grip").expect("Details resize handle");
    let initial = rt.state.active_session().expect("session").inspector_pane.width();
    rt.pointer_down(x, y);
    rt.pointer_move(x - 64.0, y);
    rt.pointer_up(x - 64.0, y);
    settle_frames(&mut rt);
    for id in [1, 2, 1] {
        rt.update(|s, tx| s.switch_to_session(tb_core::SessionId::new(id), tx));
        settle_frames(&mut rt);
        assert!(MenuContext::from_state(&rt.state).inspector_open);
        assert_eq!(rt.state.active_session().expect("session").inspector_pane.width(), initial + 64.0);
        assert!(element_rect(&rt, "workspace-main-inner")[2] < 400.0);
    }
}

#[test]
fn query_actions_fit_and_execute_the_visible_scope_with_both_panes_open() {
    for scene in ["workspace-connected-dark", "workspace-multi-session-dark"] {
        let mut rt = sample_runtime(true);
        apply_scene(&mut rt, scene);
        rt.update(|s, tx| {
            s.open_new_query_tab(tx);
            let session = s.active_session_mut().expect("session");
            session.sidebar_pane.set_open(true);
            session.inspector_pane.set_open(true);
            session.profile.safety = SafetyPolicy::ConfirmWrites;
            let q = session.active_query_tab_mut().expect("query");
            q.title = "Greendale Community College student enrollment by study group".into();
            q.editor = rune::TextEdit::new("DELETE FROM students; UPDATE students SET full_name = 'Troy Barnes'");
        });
        for size in [(1280.0, 800.0), (1152.0, 720.0), (860.0, 560.0)] {
            rt.set_viewport(size, 1.0);
            settle_frames(&mut rt);
            if !MenuContext::from_state(&rt.state).inspector_open {
                click_button_by_label(&mut rt, "Toggle inspector");
                settle_frames(&mut rt);
            }
            for selection in [false, true] {
                rt.update(|s, _| {
                    let editor = s.active_query_editor_mut();
                    editor.anchor = if selection { 22 } else { 0 };
                    editor.focus = if selection { editor.text.len() } else { 0 };
                });
                settle_frames(&mut rt);
                let label = if selection { "Run selection" } else { "Run current" };
                assert_query_controls_fit(&rt);
                click_button_by_label(&mut rt, label);
                settle_frames(&mut rt);
                let OverlayState::SafetyConfirm(modal) = &rt.state.overlay else {
                    panic!("{scene} {size:?} {label} did not run");
                };
                assert_eq!(modal.statements.len(), 1);
                assert!(modal.statements[0].sql.starts_with(if selection { "UPDATE" } else { "DELETE" }));
                rt.key(KeyEvent::from(Key::Escape));
                rt.frame(0.5);
            }
            rt.update(|s, _| {
                let q = s.active_session_mut().and_then(SessionState::active_query_tab_mut).expect("query");
                q.running = true;
                q.elapsed_ms = 65000;
            });
            settle_frames(&mut rt);
            assert_query_controls_fit(&rt);
            click_button_by_label(&mut rt, "Cancel");
            settle_frames(&mut rt);
            assert!(rt.state.active_session().and_then(SessionState::active_query_tab).expect("query").cancelling);
            assert_query_controls_fit(&rt);
            rt.update(|s, _| {
                let q = s.active_session_mut().and_then(SessionState::active_query_tab_mut).expect("query");
                q.running = false;
                q.cancelling = false;
            });
        }
    }
}

fn assert_query_controls_fit(rt: &Runtime<AppState>) {
    let bar = element_rect(rt, "query-action-bar");
    for el in rt.elements().iter().filter(|e| {
        !e.exiting && e.path.contains("query-action-bar") && matches!(e.role, "button" | "combobox")
    }) {
        let [x, y, w, h] = el.rect;
        assert!(x >= bar[0] && x + w <= bar[0] + bar[2] && y >= bar[1] && y + h <= bar[1] + bar[3],
            "{:?} {:?} outside {bar:?}", el.label, el.rect);
    }
}

#[test]
fn query_display_limit_fits_with_long_history_and_selection_labels() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.inspector_pane.set_open(true);
        session.sidebar_pane.set_open(true);
        let q = session.active_query_tab_mut().expect("query");
        q.editor = rune::TextEdit::new("SELECT 1; CREATE ROLE troy PASSWORD 'sample';");
        q.editor.anchor = 0;
        q.editor.focus = 8;
    });
    for width in [1022.0, 1162.0, 1312.0] {
        rt.set_viewport((width, 800.0), 1.0);
        rt.frame(0.5);
        settle_frames(&mut rt);
        assert_query_controls_fit(&rt);
        let limit = rt.elements().into_iter().find(|e| e.label.as_deref() == Some("Rows to display per result"))
            .expect("visible display limit");
        assert!(limit.help.as_deref().is_some_and(|h| h.contains("full query")));
    }
    let id = rt.state.active_session().and_then(|s| s.active_tab).expect("query").get();
    let (x, y) = rt.find(&format!("query-limit-{id}-trigger")).expect("display limit");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    let option = rt.elements().into_iter().find(|e| e.text.as_deref() == Some("Show all rows"))
        .expect("unlimited option").rect;
    let (x, y) = (option[0] + option[2] / 2.0, option[1] + option[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    assert_eq!(rt.state.active_session().and_then(SessionState::active_query_tab).expect("query").row_limit, None);
}

#[test]
fn narrow_query_menu_keeps_run_all_separate_from_an_empty_selection() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    rt.set_viewport((860.0, 560.0), 1.0);
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Toggle inspector");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.profile.safety = SafetyPolicy::ConfirmWrites;
        let q = session.active_query_tab_mut().expect("query");
        q.editor = rune::TextEdit::new("DELETE FROM students; DELETE FROM study_groups");
        q.editor.anchor = 6;
        q.editor.focus = 7;
    });
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Run selection");
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.message.contains("No SQL statement")));
    click_button_by_label(&mut rt, "More");
    settle_frames(&mut rt);
    for label in ["Explain", "Format", "Run All", "History On", "Show up to 1,000 rows"] {
        assert!(rt.elements().iter().any(|e| e.label.as_deref() == Some(label)), "{label}");
    }
    click_menu_item(&mut rt, "Show up to 500 rows");
    assert_eq!(rt.state.active_session().and_then(SessionState::active_query_tab).expect("query").row_limit, Some(500));
    click_button_by_label(&mut rt, "More");
    settle_frames(&mut rt);
    click_menu_item(&mut rt, "History On");
    settle_frames(&mut rt);
    assert!(rt.find("query-more-menu").is_none(), "history selection left More open");
    click_button_by_label(&mut rt, "More");
    settle_frames(&mut rt);
    assert!(has_text(&rt, &tb_app::platform::shortcut_label(Action::RunAllQueries)));
    click_menu_item(&mut rt, "Run All");
    assert!(rt.find("query-more-menu").is_none(), "Run All left More open");
    let OverlayState::SafetyConfirm(modal) = &rt.state.overlay else { panic!("expected confirmation") };
    assert_eq!(modal.statements.len(), 2);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.find("query-more-menu").is_none());
}

#[test]
fn narrow_workspace_keeps_database_and_review_controls_reachable() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-staged-edits-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.profile.env = EnvTag::Production;
        session.profile.safety = SafetyPolicy::Unrestricted;
    });
    for width in [860.0, 1280.0, 1920.0] {
        rt.set_viewport((width, 560.0), 1.0);
        settle_frames(&mut rt);
        let sql = element_rect(&rt, "toolbar-new-sql");
        let status = element_rect(&rt, "toolbar/status-pill");
        let safety = element_rect(&rt, "toolbar/safety");
        assert!(has_text(&rt, "Direct writes"));
        assert!(sql[0] + sql[2] <= status[0] && status[0] + status[2] <= safety[0]);
        let banner = element_rect(&rt, "table-staged-banner");
        let review = element_rect(&rt, "staged-review-btn");
        assert!(review[0] + review[2] <= banner[0] + banner[2]);
        let (x, y) = rt.find("staged-review-btn").expect("review");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle_frames(&mut rt);
        let header = element_rect(&rt, "staged-diff-header");
        let commit = element_rect(&rt, "staged-commit-btn");
        let close = element_rect(&rt, "staged-close-btn");
        assert!(commit[0] + commit[2] <= close[0]);
        assert!(close[0] + close[2] <= header[0] + header[2]);
        assert!(rt.find("table-staged-banner").is_none());
        assert!(has_text(&rt, "Commit 3 changes"));
        let (x, y) = rt.find("staged-close-btn").expect("close");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle_frames(&mut rt);
        assert!(rt.find("staged-diff-drawer").is_none());
    }
}

#[test]
fn read_only_review_keeps_the_staged_count_without_enabling_commit() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-staged-diff-drawer");
    rt.update(|s, _| s.active_session_mut().expect("session").profile.safety = SafetyPolicy::ReadOnly);
    settle_frames(&mut rt);
    let elements = rt.elements();
    let commit = find_el_by_key(&elements, "staged-commit-btn");
    assert!(commit.disabled);
    assert_eq!(commit.label.as_deref(), Some("Commit 3 changes"));
}

#[test]
fn all_scenes_render_cleanly_in_dark_and_light_modes() {
    for &(name, apply) in tb_app::scenes::SCENES {
        let mut rt = sample_runtime(true);
        rt.update(|s, _| apply(s));
        rt.frame(0.0);
        assert!(rt.find("kit-root").is_some(), "scene {name} failed to mount root");
    }
}

fn apply_scene(rt: &mut Runtime<AppState>, scene_name: &str) {
    rt.update(|s, _| {
        let (_, apply) = tb_app::scenes::SCENES
            .iter()
            .find(|(name, _)| *name == scene_name)
            .expect("registered scene");
        apply(s);
    });
    rt.frame(0.0);
}

#[test]
fn workspace_tabs_open_switch_and_close_via_cmd_w() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");

    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 2);

    let (ex, ey) = rt.find("sidebar/obj/public.enrollments").expect("enrollments item");
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 3);

    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 3);

    rt.key(KeyEvent {
        key: Key::Command('w'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 2);
}

#[test]
fn workspace_data_grid_row_selection_populates_typed_inspector() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");

    assert!(rt.find("inspector-row-fields").is_some());
    assert!(rt.find("inspector/row-badge").is_some());

    let tree = rt.accessibility_tree();
    assert!(tree.nodes.iter().any(|(_, n)| n.label() == Some("Copy profile")));

    let r1 = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("r-1"))
        .expect("second row r-1");
    let (rx, ry) = (r1.rect[0] + 100.0, r1.rect[1] + r1.rect[3] / 2.0);
    rt.pointer_down(rx, ry);
    rt.pointer_up(rx, ry);
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .selection
            .row(),
        Some(RowKey::Existing(1))
    );
    assert!(rt.find("inspector/null/3").is_some(), "email column NULL badge rendered");

    rt.update(|s, _| s.clear_active_tab_row_selection());
    rt.frame(0.0);
    assert!(rt.find("inspector-table-stats").is_some());
}

#[test]
fn table_footer_keeps_paging_and_export_reachable_without_scrolling() {
    for scene in ["workspace-data-grid-dark", "workspace-multi-session-dark"] {
        for (width, height, reopen) in [
            (1280.0, 800.0, false),
            (1152.0, 720.0, false),
            (860.0, 560.0, false),
            (860.0, 560.0, true),
        ] {
            let mut rt = sample_runtime(true);
            rt.set_viewport((width, height), 1.0);
            apply_scene(&mut rt, scene);
            rt.update(|s, _| {
                let tab = s.active_session_mut().and_then(SessionState::active_table_tab_mut).expect("table");
                tab.page_size = 1000;
                tab.offset = 1000;
                let page = tab.page.as_mut().expect("page");
                page.offset = 1000;
                page.has_more = true;
                page.total_rows_estimate = Some(12_345_678);
            });
            settle_frames(&mut rt);
            if reopen {
                click_button_by_label(&mut rt, "Toggle inspector");
                for _ in 0..36 {
                    rt.frame(1.0 / 60.0);
                }
                rt.update(|_, tx| tx.focus("table-view-switch", true));
                settle_frames(&mut rt);
                for (key, mode) in [
                    (Key::Right, TableViewMode::Structure),
                    (Key::Right, TableViewMode::Indexes),
                    (Key::Home, TableViewMode::Data),
                ] {
                    rt.key(KeyEvent::from(key));
                    settle_frames(&mut rt);
                    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
                    assert_eq!(tab.view_mode, mode);
                }
            }
            let [left, top, w, h] = element_rect(&rt, "table-footer");
            assert!(left >= 0.0 && left + w <= width && top + h <= height);
            for el in rt.elements().iter().filter(|e| !e.exiting && e.path.contains("table-footer") && e.label.is_some()) {
                let [x, y, ew, eh] = el.rect;
                assert!(ew > 0.0 && eh > 0.0 && x >= left && y >= top && x + ew <= left + w && y + eh <= top + h,
                    "{scene} {width} {:?} {:?} outside {left},{top} {w}×{h}", el.label, el.rect);
            }
            let offset = |rt: &Runtime<AppState>| rt.state.active_session()
                .and_then(SessionState::active_table_tab).expect("table").offset;
            click_button_by_label(&mut rt, "Next page");
            settle_frames(&mut rt);
            assert_eq!(offset(&rt), 2000);
            click_button_by_label(&mut rt, "Previous page");
            settle_frames(&mut rt);
            assert_eq!(offset(&rt), 1000);
            let (x, y) = rt.find("table-page-size-trigger").expect("page size");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            settle_frames(&mut rt);
            let option = rt.elements().into_iter().find(|e| e.text.as_deref() == Some("100 / page"))
                .expect("page size option").rect;
            let (x, y) = (option[0] + option[2] / 2.0, option[1] + option[3] / 2.0);
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            settle_frames(&mut rt);
            let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
            assert_eq!(tab.page_size, 100);
            assert!(!tab.page_size_open);
            click_button_by_label(&mut rt, "Export current page");
            settle_frames(&mut rt);
            assert!(matches!(rt.state.overlay, OverlayState::Export(_)));
        }
    }
}

#[test]
fn workspace_view_modes_switch_between_data_structure_and_indexes() {
    let mut rt = sample_runtime(false);
    apply_scene(&mut rt, "workspace-data-grid-light");

    assert!(rt.find("table-filter-bar").is_some());

    let (sx, sy) = rt
        .find("table-view-switch/segment1")
        .expect("Structure segment button");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .view_mode,
        TableViewMode::Structure
    );
    assert!(rt.find("structure-view-root").is_some());
    assert!(rt.find("structure-ddl-section").is_some());

    let (ix, iy) = rt
        .find("table-view-switch/segment2")
        .expect("Indexes segment button");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .view_mode,
        TableViewMode::Indexes
    );
    assert!(rt.find("tb-idx-1").is_some());
}

#[test]
fn grid_sort_stays_in_the_header_and_leaves_room_for_the_filter() {
    let mut rt = sample_runtime(true);
    rt.set_viewport((860.0, 560.0), 1.0);
    apply_scene(&mut rt, "workspace-multi-session-dark");
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Toggle inspector");
    for _ in 0..36 {
        rt.frame(1.0 / 60.0);
    }
    let (x, y) = rt.find("table-filter-input").expect("filter");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.key(KeyEvent::from(Key::Text("enrolled = true".into())));
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);
    let sorted = element_rect(&rt, "table-filter-input");
    assert!(sorted[2] >= 150.0, "{sorted:?}");
    let elements = rt.elements();
    let header = find_el_by_path_suffix(&elements, "/header/student_id").expect("student ID header");
    assert!(find_el_by_path_suffix(&elements, "/header/student_id/inner/sort").is_some());
    let (x, y) = (header.rect[0] + 12.0, header.rect[1] + header.rect[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    let clear = "Clear sort by student_id (descending)";
    assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
        node.label() == Some(clear) && node.description().is_none()
    }));
    click_button_by_label(&mut rt, clear);
    settle_frames(&mut rt);
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert!(tab.sort.is_none() && tab.data_table.sort().is_none());
    assert_eq!(tab.applied_filter.as_deref(), Some("enrolled = true"));
    assert_eq!(element_rect(&rt, "table-filter-input"), sorted);

    rt.update(|s, tx| {
        s.sort_active_tab("student_id".into(), true);
        let tab = s.active_session_mut().and_then(SessionState::active_table_tab_mut).expect("table");
        tab.data_table.hide_column("student_id");
        tx.focus_when_shown("table-clear-sort", true);
    });
    settle_frames(&mut rt);
    assert!(find_el_by_key(&rt.elements(), "table-clear-sort").focused);
    rt.key(KeyEvent::from(Key::Text(" ".into())));
    settle_frames(&mut rt);
    assert!(rt.state.active_session().and_then(SessionState::active_table_tab).expect("table").sort.is_none());
}

#[test]
fn grid_sort_keeps_the_original_direction_when_staged_edits_block_sorting() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-staged-edits-dark");
    settle_frames(&mut rt);
    let elements = rt.elements();
    let header = find_el_by_path_suffix(&elements, "/header/student_id").expect("student ID header");
    let (x, y) = (header.rect[0] + 12.0, header.rect[1] + header.rect[3] / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert!(tab.diff_drawer_open);
    assert_eq!(tab.data_table.sort(), Some(("student_id", rune_kit::SortDir::Ascending)));
}

fn type_in(rt: &mut Runtime<AppState>, field: &str, value: &str) {
    let (x, y) = rt.find(field).expect("search field");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.key(KeyEvent::from(Key::Text(value.into())));
    settle_frames(rt);
}

#[test]
fn search_clear_buttons_restore_results_and_keep_the_input_focused() {
    let mut rt = sample_runtime(true);
    rt.frame(0.5);
    let clear = |rt: &mut Runtime<AppState>, label: &str, field: &str| {
        click_button_by_label(rt, label);
        settle_frames(rt);
        let elements = rt.elements();
        assert!(!elements.iter().any(|e| !e.exiting && e.label.as_deref() == Some(label)));
        assert!(elements.iter().any(|e| e.focused && e.path.contains(field)), "{field}");
    };

    type_in(&mut rt, "launcher-search-wrap", "prod");
    assert_eq!(rt.state.filtered_connections().len(), 1);
    clear(&mut rt, "Clear connection search", "launcher-search-wrap");
    assert_eq!(rt.state.filtered_connections().len(), rt.state.connections.len());
    rt.key(KeyEvent::from(Key::Text("prod".into())));
    settle_frames(&mut rt);
    assert_eq!(rt.state.launcher_search.text, "prod");

    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);
    type_in(&mut rt, "sidebar-search", "students");
    assert!(rt.find("sidebar/obj/public.enrollments").is_none());
    clear(&mut rt, "Clear sidebar search", "sidebar-search");
    assert!(rt.find("sidebar/obj/public.enrollments").is_some());
    type_in(&mut rt, "inspector-search-row", "email");
    assert!(rt.find("inspector/edit/2").is_none());
    clear(&mut rt, "Clear inspector search", "inspector-search-row");
    assert!(rt.find("inspector/edit/2").is_some());

    rt.update(|s, tx| s.open_picker(PickerKind::Connection, tx));
    rt.frame(0.5);
    type_in(&mut rt, "picker-search", "greendale");
    rt.key(KeyEvent::from(Key::Down));
    settle_frames(&mut rt);
    assert!(matches!(&rt.state.overlay, OverlayState::Picker(p) if p.highlighted == 1));
    clear(&mut rt, "Clear picker search", "picker-search");
    assert!(matches!(&rt.state.overlay, OverlayState::Picker(p) if p.query.text.is_empty() && p.highlighted == 0));
}

#[test]
fn picker_keyboard_keeps_the_selected_result_visible_through_filtering() {
    let mut rt = sample_runtime(true);
    rt.update(|s, tx| {
        s.connections = (0..30)
            .map(|i| {
                let name = if i < 5 { "Greendale" } else { "Troy Barnes" };
                ConnectionProfile::new_postgres(format!("{name} {i}"), "localhost", "abed")
            })
            .collect();
        s.open_picker(PickerKind::Connection, tx);
    });
    rt.frame(0.5);
    settle_frames(&mut rt);
    let navigate = |rt: &mut Runtime<AppState>, key: Key, steps: usize| {
        for _ in 0..steps {
            rt.key(KeyEvent::from(key.clone()));
            rt.frame(1.0 / 60.0);
        }
        settle_frames(rt);
    };
    let check = |rt: &Runtime<AppState>, idx: usize, name: &str| {
        let [_, top, _, height] = element_rect(rt, "picker-scroll");
        let [_, y, _, h] = element_rect(rt, &format!("picker/item/{idx}"));
        assert!(h > 0.0 && y >= top && y + h <= top + height, "{name} at {y}+{h} outside {top}+{height}");
        let tree = rt.accessibility_tree();
        let (_, input) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).expect("focused search");
        let (_, option) = tree
            .nodes
            .iter()
            .find(|(id, _)| Some(*id) == input.active_descendant())
            .expect("highlighted option");
        let label = option.label().expect("connection and endpoint");
        assert!(label.starts_with(&format!("{name} ")), "{label}");
        assert_eq!(option.is_selected(), Some(true));
    };

    navigate(&mut rt, Key::Down, 14);
    check(&rt, 14, "Troy Barnes 14");
    navigate(&mut rt, Key::Up, 12);
    check(&rt, 2, "Greendale 2");
    navigate(&mut rt, Key::Down, 12);
    rt.key(KeyEvent::from(Key::Text("Troy".into())));
    settle_frames(&mut rt);
    check(&rt, 0, "Troy Barnes 5");
    navigate(&mut rt, Key::Down, 14);
    check(&rt, 14, "Troy Barnes 19");
    click_button_by_label(&mut rt, "Clear picker search");
    settle_frames(&mut rt);
    check(&rt, 0, "Greendale 0");
    rt.key(KeyEvent::from(Key::Text("Troy".into())));
    settle_frames(&mut rt);
    navigate(&mut rt, Key::Down, 14);
    check(&rt, 14, "Troy Barnes 19");

    // A refresh can shorten the visible list without changing the search.
    rt.update(|s, _| s.connections.truncate(17));
    settle_frames(&mut rt);
    check(&rt, 11, "Troy Barnes 16");
    navigate(&mut rt, Key::Up, 1);
    check(&rt, 10, "Troy Barnes 15");
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);
    assert_eq!(rt.state.active_session().expect("session").profile.name, "Troy Barnes 15");
}

#[test]
fn workspace_filter_bar_applies_and_clears_where_clause() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");

    let (fx, fy) = rt.find("table-filter-input").expect("filter input");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.0);

    rt.key(KeyEvent::from(Key::Text("enrolled = true".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);

    let applied = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .applied_filter
        .as_deref();
    assert_eq!(applied, Some("enrolled = true"));

    click_button_by_label(&mut rt, "Clear SQL filter");
    settle_frames(&mut rt);
    assert!(rt.elements().iter().any(|e| e.focused && e.path.contains("table-filter-input")));
    assert!(!rt.elements().iter().any(|e| !e.exiting && e.label.as_deref() == Some("Clear SQL filter")));
    assert!(rt.state.active_session().and_then(SessionState::active_table_tab).expect("table").filter_input.text.is_empty());

    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .applied_filter,
        None
    );
}

#[test]
fn sql_workbench_opens_formats_and_saves_query() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");

    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 2);

    rt.key(KeyEvent {
        key: Key::Command('t'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 3);
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .is_some()
    );
    let tab_id = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("active tab")
        .get();
    let editor_key = format!("sql-editor-{tab_id}");
    assert!(rt.find(&editor_key).is_some());
    let focused_input = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("input") && e.path.contains(&editor_key));
    assert!(
        focused_input.as_ref().is_some_and(|e| e.focused),
        "expected CodeEditor inner input to be focused, found={:?}",
        focused_input.as_ref().map(|e| (&e.path, e.focused))
    );

    rt.key(KeyEvent::from(Key::Text("select full_name, gpa".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("from public.students where gpa >= 3.5".to_owned())));
    rt.frame(0.0);
    let typed = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .editor
        .text
        .clone();
    assert!(typed.contains('\n'), "plain Enter should insert newline in SQL editor: {typed:?}");

    rt.frame(0.5);
    let (fx, fy) = rt.find("query-format-btn").expect("format button");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.1);
    let formatted = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .editor
        .text
        .clone();
    assert!(formatted.contains("SELECT"));
    assert!(formatted.contains("FROM"));
    assert!(formatted.contains("WHERE"));

    rt.key(KeyEvent {
        key: Key::Command('s'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::SaveQuery(_)));
    assert!(rt.find("save-query-name").is_some());

    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("High GPA Roster".to_owned())));
    rt.frame(0.0);

    let (sx, sy) = rt.find("save-query-submit-btn").expect("save submit");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);

    assert!(matches!(rt.state.overlay, OverlayState::None));
    let sess = rt.state.active_session().expect("session");
    assert!(sess.saved_queries.iter().any(|q| q.name == "High GPA Roster"));
    let active_q = sess.active_query_tab().expect("active query tab");
    assert_eq!(active_q.title, "High GPA Roster");
    assert!(!active_q.is_dirty());
}

#[test]
fn query_save_waits_for_the_worker_and_keeps_newer_edits_dirty() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.state.worker = WorkerBridge::spawn_with_connector(MockCluster::new(Duration::ZERO).connector());
    rt.update(|s, tx| s.open_new_query_tab(tx));
    settle_frames(&mut rt);
    for (first_save, sql, next) in [(true, "SELECT 1", "SELECT 2"), (false, "SELECT 2", "SELECT 3")] {
        rt.poll = None;
        rt.update(|s, _| s.active_query_editor_mut().text = sql.into());
        settle_frames(&mut rt);
        click_button_by_label(&mut rt, "Save •");
        settle_frames(&mut rt);
        if first_save {
            click_button_by_label(&mut rt, "Save Query");
            settle_frames(&mut rt);
        }
        assert!(matches!(rt.state.overlay, OverlayState::None));
        assert!(rt.state.status_notice.is_none());
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some("query-save-btn")
            && e.label.as_deref() == Some("Saving…") && e.disabled));
        assert_query_controls_fit(&rt);
        rt.update(|s, _| s.active_query_editor_mut().text = next.into());
        rt.poll = Some(AppState::poll);
        poll_until(&mut rt, Duration::from_secs(3), |rt| {
            rt.elements().iter().any(|e| e.key.as_deref() == Some("query-save-btn")
                && e.label.as_deref() == Some("Save •") && !e.disabled)
        });
        let session = rt.state.active_session().expect("session");
        let tab = session.active_query_tab().expect("query");
        assert_eq!(tab.saved_snapshot, sql);
        assert_eq!(tab.editor.text, next);
        assert!(tab.is_dirty());
        assert_eq!(session.saved_queries.len(), 1);
        assert_eq!(session.saved_queries[0].sql, sql);
        assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.message.contains("earlier version")));
        rt.update(|s, _| s.dismiss_status_notice());
    }
}

#[test]
fn sql_gutter_tracks_wrapped_comments_and_statements_after_resize() {
    let mut rt = sample_runtime(true);
    rt.set_viewport((860.0, 560.0), 1.0);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Toggle inspector");
    rt.frame(0.5);
    let sql = concat!(
        "-- Greendale Community College active roster\n",
        "SELECT full_name AS greendale_community_college_study_group_member_name\n",
        "FROM public.students;"
    );
    rt.update(|s, _| *s.active_query_editor_mut() = rune::TextEdit::new(sql));
    for width in [860.0, 1440.0, 860.0] {
        rt.set_viewport((width, 560.0), 1.0);
        rt.frame(0.5);
        settle_frames(&mut rt);
        let elements = rt.elements();
        let gutter = find_el_by_key(&elements, "gutter-numbers");
        let numbers = gutter.text.as_deref().expect("line numbers");
        let input = elements
            .iter()
            .find(|e| e.path.contains("sql-editor-") && e.key.as_deref() == Some("input"))
            .expect("SQL input");
        let row_height = gutter.rect[3] / numbers.lines().count() as f32;
        let mut previous = 0;
        // The narrow pane wraps the comment and splits the long, unbroken alias.
        for (number, start, min_rows) in [("2", "SELECT", 2), ("3", "FROM", 3)] {
            let row = numbers.lines().position(|n| n.trim() == number).expect("number");
            if width == 860.0 {
                assert!(row >= previous + min_rows, "{width} {numbers:?}");
            } else {
                assert_eq!(row, previous + 1, "{width} {numbers:?}");
            }
            previous = row;
            let x = input.rect[0] + 1.0;
            let y = gutter.rect[1] + (row as f32 + 0.5) * row_height;
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            settle_frames(&mut rt);
            let query = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
            assert_eq!(query.editor.focus, sql.find(start).expect("SQL token"), "{width} {start}");
        }
    }
}

#[test]
fn sql_workbench_switches_multi_results_and_populates_inspector() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");

    assert!(rt.find("inspector-row-fields").is_some());
    assert!(rt.find("inspector/row-badge").is_some());

    let r1 = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("r-1"))
        .expect("second result row r-1");
    let (rx, ry) = (r1.rect[0] + 100.0, r1.rect[1] + r1.rect[3] / 2.0);
    rt.pointer_down(rx, ry);
    rt.pointer_up(rx, ry);
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .expect("query tab")
            .active_result_state()
            .expect("res0")
            .selection
            .row(),
        Some(RowKey::Existing(1))
    );
    assert!(rt.find("inspector/null/3").is_some());

    let (tx, ty) = rt.find("query-result-tab-1").expect("result tab 1");
    rt.pointer_down(tx, ty);
    rt.pointer_up(tx, ty);
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .expect("query tab")
            .active_result,
        1
    );
    assert!(rt.find("r-0").is_some());
}

fn pick_sidebar_tab(rt: &mut Runtime<AppState>, label: &str) {
    let tab = rt
        .elements()
        .into_iter()
        .find(|e| e.role == "tab" && e.label.as_deref() == Some(label))
        .expect("sidebar tab");
    let x = tab.rect[0] + tab.rect[2] / 2.0;
    let y = tab.rect[1] + tab.rect[3] / 2.0;
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(rt);
}

#[test]
fn sidebar_searches_stay_with_their_sections() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    let saved = &rt.state.active_session().expect("session").saved_queries;
    let roster = format!("sidebar/saved/{}", saved[0].id);
    let budget = format!("sidebar/saved/{}", saved[2].id);
    type_in(&mut rt, "sidebar-search", "enrollments");
    assert!(rt.find("sidebar/obj/public.students").is_none());
    pick_sidebar_tab(&mut rt, "Queries");
    assert!(rt.find(&roster).is_some());
    type_in(&mut rt, "sidebar-search", "Dean Pelton");
    assert!(rt.find(&roster).is_none());
    assert!(rt.find(&budget).is_some());
    pick_sidebar_tab(&mut rt, "History");
    assert!(rt.find("sidebar/history/1").is_some());
    type_in(&mut rt, "sidebar-search", "Annie Edison");
    assert!(rt.find("sidebar/history/1").is_none());

    pick_sidebar_tab(&mut rt, "Items");
    assert!(rt.find("sidebar/obj/public.enrollments").is_some());
    assert!(rt.find("sidebar/obj/public.students").is_none());
    click_button_by_label(&mut rt, "Clear sidebar search");
    settle_frames(&mut rt);
    assert!(rt.find("sidebar/obj/public.students").is_some());
    pick_sidebar_tab(&mut rt, "Queries");
    assert!(rt.find(&roster).is_none());
    assert!(rt.find(&budget).is_some());
    pick_sidebar_tab(&mut rt, "History");
    assert!(rt.find("sidebar/history/1").is_none());
    assert!(rt.find("sidebar/history/2").is_some());
}

#[test]
fn sidebar_queries_and_history_open_without_duplicating_saved_tabs() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-saved-queries");

    let first_saved = rt
        .state
        .active_session()
        .expect("session")
        .saved_queries[0]
        .clone();
    let initial_tabs = rt.state.active_session().expect("session").tabs.len();
    assert_eq!(initial_tabs, 3);

    let key = format!("sidebar/saved/{}", first_saved.id);
    let (qx, qy) = rt.find(&key).expect("saved query sidebar item");
    rt.pointer_down(qx, qy);
    rt.pointer_up(qx, qy);
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 4);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .expect("query tab")
            .title,
        first_saved.name
    );

    let (qx2, qy2) = rt.find(&key).expect("saved query sidebar item");
    rt.pointer_down(qx2, qy2);
    rt.pointer_up(qx2, qy2);
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 4);

    let hist_node = rt
        .accessibility_tree()
        .nodes
        .into_iter()
        .find(|(_, n)| n.label() == Some("History"))
        .map(|(id, _)| id)
        .expect("History sidebar tab");
    let _ = hist_node;
    pick_sidebar_tab(&mut rt, "History");

    let (hx, hy) = rt.find("sidebar/history/1").expect("history entry 1");
    rt.pointer_down(hx, hy);
    rt.pointer_up(hx, hy);
    rt.frame(0.1);
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 5);
}

#[test]
fn history_groups_older_queries_by_local_date_and_opens_filtered_rows() {
    use chrono::{Local, TimeZone, Utc};

    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.sidebar_tab = SidebarTab::History;
        session.sidebar_pane.set_width(180.0);
        let history = &mut session.query_history;
        for (entry, (day, hour, minute)) in history.iter_mut().zip([(12, 0, 15), (11, 23, 45), (11, 19, 30)]) {
            entry.executed_at = Local.with_ymd_and_hms(2024, 12, day, hour, minute, 0)
                .single().expect("local time").with_timezone(&Utc);
        }
    });
    rt.frame(0.5);
    settle_frames(&mut rt);
    for date in ["Dec 12, 2024", "Dec 11, 2024"] {
        assert_eq!(rt.elements().iter().filter(|e| e.text.as_deref() == Some(date)).count(), 1);
    }
    assert!(has_text(&rt, "00:15") && has_text(&rt, "23:45"));
    rt.update(|s, _| *s.sidebar_search_mut() = rune::TextEdit::new("Annie Edison"));
    rt.frame(0.5);
    settle_frames(&mut rt);
    assert!(!has_text(&rt, "Dec 12, 2024") && has_text(&rt, "Dec 11, 2024"));
    let (x, y) = rt.find("sidebar/history/2").expect("filtered history entry");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    let query = rt.state.active_session().and_then(SessionState::active_query_tab).expect("opened query");
    assert!(query.editor.text.contains("Annie Edison"));
}

#[test]
fn history_search_keeps_the_recent_window_visible_while_typing() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.sidebar_tab = SidebarTab::History;
        session.sidebar_pane.set_width(180.0);
    });
    settle_frames(&mut rt);
    let scope = "Latest 200 entries only";
    assert!(!has_text(&rt, scope));
    rt.update(|s, _| {
        let history = &mut s.active_session_mut().expect("session").query_history;
        let entry = history[0].clone();
        history.extend((4..=200).map(|id| tb_core::QueryHistoryEntry { id, ..entry.clone() }));
    });
    rt.frame(0.5);
    let elements = rt.elements();
    let hint = elements.iter().find(|e| e.text.as_deref() == Some(scope)).expect("history scope");
    let [x, y, w, h] = element_rect(&rt, "sidebar-header");
    assert!(hint.rect[0] >= x && hint.rect[0] + hint.rect[2] <= x + w && hint.rect[1] + hint.rect[3] <= y + h);
    let [x, y, w, h] = elements.iter().find(|e| e.label.as_deref() == Some("Filter sidebar")).expect("search").rect;
    rt.pointer_down(x + w / 2.0, y + h / 2.0);
    rt.pointer_up(x + w / 2.0, y + h / 2.0);
    rt.key(KeyEvent::from(Key::Text("Annie".into())));
    settle_frames(&mut rt);
    assert!(has_text(&rt, scope) && rt.find("sidebar/history/2").is_some() && rt.find("sidebar/history/1").is_none());
    rt.key(KeyEvent::from(Key::Text(" Kim".into())));
    settle_frames(&mut rt);
    assert!(has_text(&rt, scope) && has_text(&rt, "No matches in recent history."));
}

#[test]
fn clearing_filtered_history_confirms_the_whole_connection() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.sidebar_pane.set_width(180.0);
        session.sidebar_tab = SidebarTab::History;
        *s.sidebar_search_mut() = rune::TextEdit::new("Annie Edison");
    });
    rt.frame(0.5);
    settle_frames(&mut rt);
    assert!(rt.find("sidebar/history/2").is_some());
    assert!(rt.find("sidebar/history/1").is_none());
    let footer = element_rect(&rt, "sidebar-footer");
    let button = element_rect(&rt, "sidebar-clear-history-btn");
    assert!(button[0] >= footer[0] && button[0] + button[2] <= footer[0] + footer[2], "{button:?} {footer:?}");
    click_button_by_label(&mut rt, "Clear connection history…");
    rt.frame(0.5);
    let session = rt.state.active_session().expect("session");
    assert!(rt.elements().iter().any(|e| e.text.as_ref().is_some_and(|text|
        text.contains(&session.profile.name) && text.contains("all databases") && text.contains("hidden by search"))));
    assert!(find_el_by_key(&rt.elements(), "library-delete-cancel").focused);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert_eq!(rt.state.active_session().expect("session").query_history.len(), 3);
    click_button_by_label(&mut rt, "Clear connection history…");
    rt.frame(0.5);
    click_button_by_label(&mut rt, "Clear History");
    rt.frame(0.5);
    let session = rt.state.active_session().expect("session");
    assert!(session.query_history.is_empty());
    assert_eq!(session.saved_queries.len(), 3);
}

#[test]
fn saved_query_deletion_requires_confirmation_and_keeps_open_sql() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-saved-queries");
    settle_frames(&mut rt);
    let session = rt.state.active_session().expect("session");
    let global = session.saved_queries[1].clone();
    let open = session.saved_queries[2].clone();
    let profile = session.profile.name.clone();
    let request = |rt: &mut Runtime<AppState>, id| {
        let (x, y) = rt.find(&format!("sidebar/saved/{id}/delete")).expect("trash button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.5);
        settle_frames(rt);
        assert!(has_text(rt, "Delete Saved Query"));
        assert_eq!(rt.state.active_session().expect("session").saved_queries.len(), 3);
    };
    request(&mut rt, global.id);
    assert!(matches!(&rt.state.overlay, OverlayState::DeleteFromLibrary { prompt, .. }
        if prompt.contains(&global.name) && prompt.contains("all connections")));
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    request(&mut rt, open.id);
    assert!(matches!(&rt.state.overlay, OverlayState::DeleteFromLibrary { prompt, .. }
        if prompt.contains(&open.name) && prompt.contains(&profile)));
    click_button_by_label(&mut rt, "Cancel");
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    request(&mut rt, open.id);
    click_button_by_label(&mut rt, "Delete");
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.saved_queries.len(), 2);
    assert!(!session.saved_queries.iter().any(|q| q.id == open.id));
    let draft = session.active_query_tab().expect("open draft");
    assert_eq!(draft.editor.text, open.sql);
    assert!(draft.saved_query_id.is_none() && draft.is_dirty());
    rt.update(|s, tx| { s.close_active_tab(tx); });
    assert!(matches!(&rt.state.overlay, OverlayState::SaveQuery(m) if m.editing_id.is_none()));
}

#[test]
fn milestone4_inline_editing_insert_delete_and_staged_diff_drawer() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);

    let (ix, iy) = rt.find("table-insert-row-btn").expect("insert row btn");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    rt.frame(0.5);
    assert!(rt.find("inline-cell-editor").is_some());

    rt.key(KeyEvent::from(Key::Text("Señor Chang".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert_eq!(tab.staged.insert_count(), 1);

    rt.update(|s, tx| {
        s.begin_cell_edit(RowKey::Existing(0), 2, tx);
    });
    rt.frame(0.2);
    rt.key(KeyEvent::from(Key::Text("Troy Updated".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    rt.update(|s, _| {
        s.toggle_delete_row(RowKey::Existing(3));
    });
    rt.frame(0.1);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert_eq!(tab.staged.update_count(), 1);
    assert_eq!(tab.staged.delete_count(), 1);
    assert!(rt.find("table-staged-banner").is_some());
    assert_eq!(MenuContext::from_state(&rt.state).save_label, Some("Review Changes…"));

    rt.key(KeyEvent {
        key: Key::Command('s'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.5);
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .diff_drawer_open
    );
    assert!(rt.find("staged-diff-drawer").is_some());

    let (sx, sy) = rt
        .find("staged-diff-mode-switch/segment1")
        .expect("Split segment");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .diff_state
            .mode(),
        DiffMode::Split
    );

    let (dx, dy) = rt.find("staged-discard-btn").expect("discard btn");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(0.5);
    assert!(has_text(&rt, "Discard 3 changes?"));
    assert!(rt.elements().iter().any(|e| e.text.as_deref().is_some_and(|t| t.contains("public.students"))));
    assert!(find_el_by_key(&rt.elements(), "discard-staged-cancel").focused);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.find("staged-diff-drawer").is_some());
    assert!(has_text(&rt, "Commit 3 changes"));
    click_button_by_label(&mut rt, "Discard…");
    rt.frame(0.5);
    click_button_by_label(&mut rt, "Discard");
    rt.frame(0.1);
    let tab_after = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(!tab_after.diff_drawer_open);
    assert!(tab_after.staged.is_empty());
}

#[test]
fn inline_cell_editor_closes_on_outside_click() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);

    let begin_email_edit = |rt: &mut Runtime<AppState>| {
        rt.update(|s, tx| {
            assert!(s.begin_cell_edit(RowKey::Existing(0), 3, tx));
        });
        rt.frame(0.2);
        assert!(rt.find("inline-cell-editor").is_some());
        assert!(rt.find("inline-null-btn").is_some());
    };

    begin_email_edit(&mut rt);
    let (ex, ey) = rt.find("inline-cell-editor").expect("inline cell editor");
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_some());
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .editing_cell
            .is_some()
    );

    let data_view = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("data-view-root"))
        .expect("data-view-root");
    let empty_x = data_view.rect[0] + data_view.rect[2] * 0.5;
    let empty_y = data_view.rect[1] + data_view.rect[3] - 24.0;
    rt.pointer_down(empty_x, empty_y);
    rt.pointer_up(empty_x, empty_y);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_none());
    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(tab.editing_cell.is_none());
    assert!(tab.staged.is_empty());

    begin_email_edit(&mut rt);
    let (ix, iy) = rt.find("inspector/edit/2").expect("inspector edit full_name");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    rt.frame(0.2);
    assert!(rt.find("inline-cell-editor").is_some());
    let editing = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .editing_cell
        .as_ref()
        .expect("editing switched to col 2");
    assert_eq!(editing.col_idx, 2);

    let (fx, fy) = rt.find("table-filter-input").expect("table filter input");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_none());
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .editing_cell
            .is_none()
    );
    rt.key(KeyEvent::from(Key::Text("gpa > 3.0".to_owned())));
    rt.frame(0.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .filter_input
            .text,
        "gpa > 3.0"
    );

    begin_email_edit(&mut rt);
    let (sx, sy) = rt
        .find("sidebar/obj/public.students/toggle")
        .expect("students sidebar toggle");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_none());
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .editing_cell
            .is_none()
    );

    begin_email_edit(&mut rt);
    let (nx, ny) = rt.find("inline-null-btn").expect("inline NULL button");
    rt.pointer_down(nx, ny);
    rt.pointer_up(nx, ny);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_none());
    let tab_after = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(tab_after.editing_cell.is_none());
    assert_eq!(tab_after.staged.update_count(), 1);

    begin_email_edit(&mut rt);
    let inspector = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("inspector-pane-inner"))
        .expect("inspector-pane-inner");
    let insp_x = inspector.rect[0] + inspector.rect[2] * 0.5;
    let insp_y = inspector.rect[1] + inspector.rect[3] - 24.0;
    rt.pointer_down(insp_x, insp_y);
    rt.pointer_up(insp_x, insp_y);
    rt.frame(0.1);
    assert!(rt.find("inline-cell-editor").is_none());
    let tab_insp = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(tab_insp.editing_cell.is_none());
    assert_eq!(tab_insp.staged.update_count(), 1);
}

#[test]
fn inline_cell_editor_expands_for_long_and_multiline_values() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);

    let elem_rect = |rt: &Runtime<AppState>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing element {key}"))
            .rect
    };

    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx));
    });
    rt.frame(0.2);

    let anchor_rect = elem_rect(&rt, "inline-editor-anchor");
    let wrap_rect = elem_rect(&rt, "inline-editor-wrap");
    let editor_rect = elem_rect(&rt, "inline-cell-editor");
    assert!(
        wrap_rect[2] > anchor_rect[2],
        "floating editor width {} should exceed cell anchor width {}",
        wrap_rect[2],
        anchor_rect[2]
    );
    assert!(
        wrap_rect[3] <= 34.0,
        "UUID editor should stay single-line, got height {}",
        wrap_rect[3]
    );
    assert!(rt.find("inline-editor-footer").is_none());
    assert!(
        editor_rect[1] + editor_rect[3] <= wrap_rect[1] + wrap_rect[3] + 0.5,
        "editor text {:?} overflowed wrap {:?}",
        editor_rect,
        wrap_rect
    );

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.1);
    assert!(rt.find("inline-editor-wrap").is_none());
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .editing_cell
            .is_none()
    );

    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 2, tx));
    });
    rt.frame(0.2);
    rt.key(KeyEvent::from(Key::Text(
        "Troy Barnes and Abed Nadir in the Morning at Greendale Community College Study Room F".to_owned(),
    )));
    rt.frame(0.1);

    let multi_wrap = elem_rect(&rt, "inline-editor-wrap");
    let multi_editor = elem_rect(&rt, "inline-cell-editor");
    assert!(multi_wrap[2] >= 340.0, "expected >= 340 width, got {}", multi_wrap[2]);
    assert!(multi_wrap[3] > 48.0, "expected multi-line height > 48, got {}", multi_wrap[3]);
    assert!(rt.find("inline-editor-footer").is_some());
    assert!(
        multi_editor[1] + multi_editor[3] <= multi_wrap[1] + multi_wrap[3] + 0.5,
        "multi-line editor {:?} overflowed wrap {:?}",
        multi_editor,
        multi_wrap
    );
    assert!(multi_wrap[0] >= 8.0);
    assert!(multi_wrap[0] + multi_wrap[2] <= 1272.5);
    assert!(multi_wrap[1] + multi_wrap[3] <= 792.5);

    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            shift: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("Second line".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(tab.editing_cell.is_none());
    assert_eq!(tab.staged.update_count(), 1);
    match tab.staged.effective_existing_cell(0, 2) {
        Some(tb_core::StagedCellValue::Literal(val)) => {
            assert!(
                val.contains("\nSecond line"),
                "expected Shift+Enter newline in staged value, got {val:?}"
            );
        }
        other => panic!("expected staged literal update, got {other:?}"),
    }
}

#[test]
fn milestone4_safety_policies_block_and_gate_production_destructive_writes() {
    let mut rt = sample_runtime(true);
    rt.set_viewport((860.0, 560.0), 1.0);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.5);

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.profile.safety = SafetyPolicy::ReadOnly;
        let q = sess.active_query_tab_mut().expect("query tab");
        q.editor = rune::TextEdit::new("DELETE FROM public.students WHERE student_id = 4;");
        s.run_active_query(true);
    });
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    let err = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .batch_error
        .as_deref()
        .expect("blocked error");
    assert!(err.contains("Read-Only"), "unexpected block msg: {err}");

    let connection = "Greendale_Community_College_Production_Registrar_".repeat(3);
    let database = "study_room_f_enrollment_and_graduation_records_for_greendale";
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.profile.env = EnvTag::Production;
        sess.profile.safety = SafetyPolicy::ConfirmWrites;
        sess.profile.name = connection.clone();
        sess.status.as_connected_mut().expect("connected").active_database = Some(database.into());
        let q = sess.active_query_tab_mut().expect("query tab");
        q.batch_error = None;
        q.editor = rune::TextEdit::new(format!(
            "SELECT 'Troy; Barnes'; DELETE FROM public.students; UPDATE public.students SET full_name = '{}';",
            "Troy Barnes ".repeat(36)
        ));
        s.run_active_query(true);
    });
    rt.frame(0.5);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::SafetyConfirm(ref m) if m.is_destructive && !m.destructive_ack && m.statements.len() == 2
    ));
    let [left, _, width, _] = element_rect(&rt, "safety-confirm-modal-dialog");
    for value in [connection.as_str(), database, "3 statements to run · 2 writes shown"] {
        let item = rt.elements().into_iter().find(|e| {
            e.path.contains("safety-confirm-modal-dialog") && e.text.as_deref() == Some(value)
        }).expect("confirmation details");
        assert!(item.rect[0] >= left && item.rect[0] + item.rect[2] <= left + width);
    }
    let ack = element_rect(&rt, "safety-prod-ack");
    let last = element_rect(&rt, "safety/stmt/1");
    rt.wheel_xy(left + width / 2.0, 250.0, 0.0, -1000.0);
    settle_frames(&mut rt);
    let scrolled = element_rect(&rt, "safety/stmt/1");
    assert!(scrolled[1] < last[1] && scrolled[1] + scrolled[3] <= ack[1], "{last:?} -> {scrolled:?}, ack {ack:?}");
    assert_eq!(element_rect(&rt, "safety-prod-ack"), ack);

    let (ax, ay) = rt.find("safety-prod-ack").expect("prod ack checkbox");
    rt.pointer_down(ax, ay);
    rt.pointer_up(ax, ay);
    rt.frame(0.1);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::SafetyConfirm(ref m) if m.destructive_ack
    ));

    let (cx, cy) = rt.find("safety-cancel-btn").expect("safety cancel");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));
}

#[test]
fn confirmation_reports_the_connected_database_before_a_picker_selection() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.state.connections[0].safety = SafetyPolicy::ConfirmWrites;
    let id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(|s| s.status.as_connected()).is_some()
    });
    rt.update(|s, tx| {
        assert!(s.active_session().expect("session").current_database_name().is_none());
        s.open_new_query_tab(tx);
        *s.active_query_editor_mut() = rune::TextEdit::new("DELETE FROM students WHERE student_id = 1");
        assert!(s.run_active_query(true));
    });
    settle_frames(&mut rt);
    assert!(matches!(&rt.state.overlay, OverlayState::SafetyConfirm(m)
        if m.database.as_deref() == Some("postgres") && m.connection_name == "greendale_local"));
    assert!(has_text(&rt, "1 statement to run · 1 write shown"));
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 0);
}

#[test]
fn write_confirmation_labels_an_empty_mysql_database_after_reload() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-no-db");
    rt.update(|s, tx| {
        let session = s.active_session_mut().expect("session");
        session.profile.engine = DbEngine::Mysql;
        session.profile.safety = SafetyPolicy::ConfirmWrites;
        session.status.as_connected_mut().expect("connected").active_database = Some(String::new());
        s.open_new_query_tab(tx);
        *s.active_query_editor_mut() = rune::TextEdit::new("DELETE FROM greendale.students WHERE student_id = 1");
        assert!(s.run_active_query(true));
    });
    settle_frames(&mut rt);
    assert!(rt.elements().iter().any(|e| {
        e.path.contains("safety-confirm-modal-dialog") && e.text.as_deref() == Some("No database selected")
    }));
}

#[test]
fn refreshing_a_write_identifies_the_sqlite_target_before_dispatch() {
    let mut rt = editable_students_query();
    rt.update(|s, _| {
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new(
                "INSERT INTO students (student_id, full_name, nickname) VALUES (3, 'Annie Edison', 'Little Annie Adderall') RETURNING *;\n\
                 SELECT student_id, full_name FROM students ORDER BY student_id;",
            );
        }
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 2)
    });
    rt.update(|s, _| {
        s.active_session_mut().expect("session").profile.safety = SafetyPolicy::ConfirmWrites;
        s.select_active_query_result_tab(0);
        s.reload_active_tab();
    });
    settle_frames(&mut rt);
    let OverlayState::SafetyConfirm(modal) = &rt.state.overlay else { panic!("expected refresh confirmation") };
    assert_eq!(modal.database.as_deref(), Some(":memory:"));
    assert!(modal.statements[0].sql.starts_with("INSERT"));
    assert!(matches!(
        modal.pending,
        tb_app::state::PendingProtectedAction::RefreshQueryResult { result_idx: 0, .. }
    ));
    assert!(has_text(&rt, "1 statement to run · 1 write shown"));

    rt.update(|s, _| s.confirm_safety_modal());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.results[0].refreshing)
    });
    let q = rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .expect("query");
    assert_eq!(q.results.len(), 2);
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| {
        n.is_error
            && n.message.contains("Refreshing query result failed:")
            && !n.message.contains("Changes committed")
    }));
}

#[test]
fn milestone4_fk_peek_opens_and_jumps_to_referenced_table_tab() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-fk-peek");
    rt.frame(0.5);

    assert!(rt.find("fk-peek-card").is_some());
    assert!(rt.find("fk-peek-open-tab-btn").is_some());

    let (jx, jy) = rt.find("fk-peek-open-tab-btn").expect("Open in Tab button");
    rt.pointer_down(jx, jy);
    rt.pointer_up(jx, jy);
    rt.frame(0.2);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("jumped table tab");
    assert_eq!(tab.schema, "public");
    assert_eq!(tab.object_name, "study_groups");
    assert_eq!(tab.applied_filter.as_deref(), Some("\"group_id\" = 1"));
    assert!(tab.fk_peek.is_none());
}

#[test]
fn milestone4_visual_explain_renders_and_toggles_json() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-explain-plan");
    rt.frame(0.5);

    assert!(rt.find("explain-pane-root").is_some());
    assert!(rt.find("explain/node/0").is_some());
    assert!(rt.find("explain-json-scroll").is_none());

    let (jx, jy) = rt.find("explain-mode-switch/segment1").expect("JSON segment");
    rt.pointer_down(jx, jy);
    rt.pointer_up(jx, jy);
    rt.frame(0.1);

    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .expect("query tab")
            .explain_raw_json
    );
    assert!(rt.find("explain-json-scroll").is_some());
}

#[test]
fn table_export_identifies_the_fetched_range_and_excludes_staged_values() {
    let mut rt = sample_runtime(true);
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    rt.set_viewport((860.0, 560.0), 1.0);
    apply_scene(&mut rt, "workspace-staged-edits-dark");
    rt.update(|s, _| {
        let tab = s.active_session_mut().and_then(SessionState::active_table_tab_mut).expect("table");
        tab.object_name = "greendale_community_college_students_enrolled_in_spanish_101".to_owned();
        let page = tab.page.as_mut().expect("page");
        page.offset = 100;
        page.total_rows_estimate = Some(108);
        tab.offset = page.offset;
    });
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Export current page");
    rt.frame(0.5);
    assert!(has_text(&rt, "Export current page"));
    assert!(has_text(&rt, "Rows 101–108 · 9 columns"));
    let [x, _, width, _] = element_rect(&rt, "export-format-switch");
    let [left, _, dialog_width, _] = element_rect(&rt, "export-modal-dialog");
    assert!(x + width <= left + dialog_width);
    let warning = rt.elements().into_iter().find(|e| e.text.as_deref() == Some("Excludes staged edits"))
        .expect("staged warning").rect;
    assert!(warning[0] + warning[2] <= x);
    rt.update(|s, tx| s.copy_export_to_clipboard(tx));
    let csv = clipboard.text().expect("CSV");
    assert!(csv.contains("Troy Barnes"));
    assert!(!csv.contains("T-Bone"));
}

#[test]
fn query_export_reports_retained_rows_and_cannot_export_from_a_plan() {
    let mut rt = editable_students_query();
    rt.update(|s, _| {
        s.set_active_query_row_limit(Some(1));
        *s.active_query_editor_mut() = rune::TextEdit::new("SELECT * FROM students ORDER BY student_id");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| !q.running)
    });
    rt.update(|s, _| s.show_active_query_explain_tab());
    settle_frames(&mut rt);
    assert!(MenuContext::from_state(&rt.state).showing_plan);
    rt.key(KeyEvent { key: Key::Command('e'), mods: Mods { cmd: true, ..Default::default() } });
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    rt.update(|s, _| {
        s.select_active_query_result_tab(0);
        s.toggle_delete_row(RowKey::Existing(0));
    });
    settle_frames(&mut rt);
    assert!(!MenuContext::from_state(&rt.state).showing_plan);
    rt.key(KeyEvent { key: Key::Command('e'), mods: Mods { cmd: true, ..Default::default() } });
    rt.frame(0.5);
    assert!(has_text(&rt, "Export loaded rows"));
    assert!(has_text(&rt, "1 of 2 rows · 3 columns"));
    assert!(has_text(&rt, "Excludes staged edits"));
    assert!(matches!(&rt.state.overlay, OverlayState::Export(m) if m.rows.len() == 1));
}

#[test]
fn milestone4_export_modal_switches_formats_and_copies() {
    let mut rt = sample_runtime(false);
    apply_scene(&mut rt, "workspace-export-modal");
    rt.frame(0.5);

    assert!(rt.find("export-modal-dialog").is_some());
    assert!(rt.find("export-table-name").is_some());
    assert!(!has_text(&rt, "Excludes staged edits"));

    let (jx, jy) = rt.find("export-format-switch/segment1").expect("JSON segment");
    rt.pointer_down(jx, jy);
    rt.pointer_up(jx, jy);
    rt.frame(0.1);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::Export(ref m) if m.format == ExportFormat::Json
    ));

    let (sx, sy) = rt.find("export-format-switch/segment2").expect("SQL INSERT segment");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::Export(ref m) if m.format == ExportFormat::SqlInsert
    ));

    let (cx, cy) = rt.find("export-copy-btn").expect("Copy to Clipboard button");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| !n.is_error && n.message.contains("Copied 8 rows as SQL INSERT"))
    );
}

fn has_text(rt: &Runtime<AppState>, expected: &str) -> bool {
    rt.elements()
        .iter()
        .any(|e| e.text.as_deref() == Some(expected))
}

#[test]
fn update_card_hidden_when_no_update_attention_needed() {
    let mut rt = sample_runtime(true);
    rt.frame(0.0);
    assert!(rt.find("update-dock-card").is_none());

    for status in [
        UpdateStatus::Idle,
        UpdateStatus::Checking,
        UpdateStatus::UpToDate,
        UpdateStatus::Failed(UpdateFailure::Check),
        UpdateStatus::Failed(UpdateFailure::Verify),
    ] {
        rt.update(|s, _| s.update.snapshot.status = status);
        rt.frame(0.0);
        assert!(rt.find("update-dock-card").is_none());
    }

    apply_scene(&mut rt, "workspace-connected-light");
    rt.frame(0.0);
    assert!(rt.find("update-dock-card").is_none());
    assert!(rt.find("sidebar-toggle-unread").is_none());
}

#[test]
fn launcher_update_ready_renders_and_toggles_notes() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "launcher-update-ready");
    rt.frame(0.1);

    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("update-card-restart-btn").is_some());
    assert!(rt.find("update-card-notes").is_none());
    assert!(has_text(&rt, "v0.2.0 Ready"));
    assert!(has_text(&rt, "Restart TableBricks to update"));

    let (nx, ny) = rt.find("update-card-notes-btn").expect("Notes toggle button");
    rt.pointer_down(nx, ny);
    rt.pointer_up(nx, ny);
    rt.frame(0.1);

    assert!(rt.find("update-card-notes").is_some());
    assert!(rt.find("update-card-open-notes-btn").is_some());
    assert!(rt.state.update.notes_expanded);

    let (hx, hy) = rt.find("update-card-notes-btn").expect("Hide notes toggle button");
    rt.pointer_down(hx, hy);
    rt.pointer_up(hx, hy);
    rt.frame(0.1);

    assert!(rt.find("update-card-notes").is_none());
    assert!(!rt.state.update.notes_expanded);

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::CheckForUpdates, tx));
    });
    let notice = rt.state.status_notice.as_ref().expect("status notice");
    assert_eq!(notice.message, "TableBricks 0.2.0 is ready to install on restart.");
    assert!(!notice.is_error);
}

#[test]
fn workspace_update_ready_persists_across_tabs_collapse_dot_and_staged_warning() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-update-ready");
    rt.frame(0.2);

    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("sidebar-toggle-unread").is_some());

    for segment_suffix in ["segment1", "segment2"] {
        let seg = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref().is_some_and(|k| k.ends_with(segment_suffix)))
            .expect("sidebar tab segment");
        rt.pointer_down(seg.rect[0] + seg.rect[2] / 2.0, seg.rect[1] + seg.rect[3] / 2.0);
        rt.pointer_up(seg.rect[0] + seg.rect[2] / 2.0, seg.rect[1] + seg.rect[3] / 2.0);
        rt.frame(0.1);
        assert!(rt.find("update-dock-card").is_some());
    }

    rt.key(KeyEvent {
        key: Key::Command('1'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.2);
    assert!(!rt.state.active_session().expect("session").sidebar_pane.is_open());
    assert!(rt.find("sidebar-toggle-unread").is_some());

    rt.key(KeyEvent {
        key: Key::Command('1'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.2);
    assert!(rt.state.active_session().expect("session").sidebar_pane.is_open());
    assert!(rt.find("update-dock-card").is_some());

    let (ix, iy) = rt.find("table-insert-row-btn").expect("insert row btn");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    rt.frame(0.2);
    rt.key(KeyEvent::from(Key::Text("Britta Perry".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    assert!(rt.state.has_uncommitted_staged_edits());
    assert!(has_text(&rt, "Review staged changes before restarting."));
    let (x, y) = rt.find("update-card-restart-btn").expect("restart");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    assert!(rt.find("staged-diff-drawer").is_some());
}

#[test]
fn update_card_renders_available_downloading_relaunch_and_os_warning_states() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "launcher-dark");
    rt.frame(0.1);

    rt.update(|s, _| {
        s.update.snapshot.status = UpdateStatus::Available {
            version: "0.3.0".to_owned(),
            download_url: "https://github.com/rselbach/TableBricks/releases/download/v0.3.0/TableBricks-0.3.0-macos-arm64.dmg".to_owned(),
            notes_url: Some("https://github.com/rselbach/TableBricks/releases/tag/v0.3.0".to_owned()),
            highlights: vec!["Adds signed update feed support".to_owned()],
        };
    });
    rt.frame(0.1);
    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("update-card-download-btn").is_some());
    let (nx, ny) = rt.find("update-card-notes-btn").expect("notes btn");
    rt.pointer_down(nx, ny);
    rt.pointer_up(nx, ny);
    rt.frame(0.1);
    assert!(rt.find("update-card-notes").is_some());

    apply_scene(&mut rt, "workspace-update-downloading");
    rt.frame(0.2);
    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("update-card-progress-track").is_some());
    assert!(rt.find("sidebar-toggle-unread").is_some());
    assert!(has_text(&rt, "Downloading v0.2.0"));
    assert!(has_text(&rt, "64%"));

    rt.update(|s, _| {
        s.update.snapshot.status = UpdateStatus::Failed(UpdateFailure::Relaunch {
            version: "0.2.0".to_owned(),
        });
    });
    rt.frame(0.1);
    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("sidebar-toggle-unread").is_some());
    assert!(has_text(&rt, "v0.2.0 Installed"));
    assert!(has_text(&rt, "Quit and reopen TableBricks to finish updating."));

    rt.update(|s, _| {
        s.update.snapshot.status = UpdateStatus::Failed(UpdateFailure::RelaunchRecovery {
            version: "0.2.0".to_owned(),
            log_path: "/tmp/relaunch.log".to_owned(),
        });
    });
    rt.frame(0.1);
    assert!(rt.find("update-dock-card").is_some());
    assert!(rt.find("sidebar-toggle-unread").is_some());
    assert!(rt.find("update-card-retry-btn").is_some());
    assert!(has_text(&rt, "v0.2.0 Update Incomplete"));

    rt.update(|s, _| {
        s.update.snapshot.status = UpdateStatus::Failed(UpdateFailure::RequiresNewerOs {
            version: "0.9.0".to_owned(),
            minimum_os: "16.0".to_owned(),
        });
    });
    rt.frame(0.1);
    assert!(rt.find("update-dock-card").is_some());
    assert!(has_text(&rt, "v0.9.0 needs macOS 16.0+"));
    let (dx, dy) = rt.find("update-card-dismiss-btn").expect("dismiss button");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(0.1);
    assert!(rt.state.update.dismissed_os_warning);
    assert!(rt.find("update-dock-card").is_none());
}

#[test]
fn launcher_omits_bottom_left_appearance_and_opens_settings_dialog() {
    let mut rt = sample_runtime(true);
    rt.frame(0.0);

    assert!(rt.find("launcher-theme-wrap").is_none());
    assert!(!has_text(&rt, "APPEARANCE"));

    let (sx, sy) = rt.find("launcher-settings-btn").expect("launcher settings button");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);

    assert!(matches!(rt.state.overlay, OverlayState::Settings));
    assert!(rt.find("settings-modal-dialog").is_some());
    assert!(has_text(&rt, "APPEARANCE"));
    assert!(has_text(&rt, "UPDATES"));

    let (lx, ly) = rt.find("settings-appearance/segment1").expect("Light theme segment");
    rt.pointer_down(lx, ly);
    rt.pointer_up(lx, ly);
    rt.frame(0.1);
    assert_eq!(rt.state.appearance, ColorScheme::Light);

    let (dx, dy) = rt.find("settings-appearance/segment2").expect("Dark theme segment");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(0.1);
    assert_eq!(rt.state.appearance, ColorScheme::Dark);

    let (sys_x, sys_y) = rt.find("settings-appearance/segment0").expect("System theme segment");
    rt.pointer_down(sys_x, sys_y);
    rt.pointer_up(sys_x, sys_y);
    rt.frame(0.1);
    assert_eq!(rt.state.appearance, ColorScheme::System);

    let (done_x, done_y) = rt.find("settings-done-btn").expect("settings done button");
    rt.pointer_down(done_x, done_y);
    rt.pointer_up(done_x, done_y);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.find("settings-modal-dialog").is_none());
}

#[test]
fn settings_shortcut_and_workspace_button_open_and_escape_dismisses() {
    let mut rt = sample_runtime(false);
    rt.frame(0.0);

    let open_settings_key = KeyEvent {
        key: Key::Command(','),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    };
    rt.key(open_settings_key.clone());
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::Settings));
    assert!(rt.find("settings-modal-dialog").is_some());

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    apply_scene(&mut rt, "workspace-connected-dark");
    rt.frame(0.5);
    let (wx, wy) = rt.find("workspace-settings-btn").expect("workspace settings button");
    rt.pointer_down(wx, wy);
    rt.pointer_up(wx, wy);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::Settings));
    assert!(rt.find("settings-modal-dialog").is_some());

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.key(open_settings_key);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::Settings));
}

#[test]
fn settings_dialog_updates_controls_and_persists_appearance() {
    let mut rt = sample_runtime(true);
    rt.update(|s, _| s.overlay = OverlayState::Settings);
    rt.frame(0.1);

    assert!(!rt.state.update.snapshot.automatic);
    let (sw_x, sw_y) = rt
        .find("settings-auto-updates-switch")
        .expect("automatic updates switch");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    rt.frame(0.1);
    assert!(!rt.state.update.snapshot.automatic);

    rt.update(|s, _| {
        s.update.snapshot.status = UpdateStatus::UpToDate;
        s.update.snapshot.automatic = true;
    });
    rt.frame(0.1);
    let (sw_x, sw_y) = rt
        .find("settings-auto-updates-switch")
        .expect("automatic updates switch");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    rt.frame(0.1);
    assert!(!rt.state.update.snapshot.automatic);

    let (act_x, act_y) = rt
        .find("settings-update-action-btn")
        .expect("update action button");
    rt.pointer_down(act_x, act_y);
    rt.pointer_up(act_x, act_y);
    rt.frame(0.1);
    assert!(rt.state.status_notice.is_some());

    let dir = tempfile::tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings.json");
    let store_path = dir.path().join("connections.json");
    rt.update(|s, tx| {
        s.store_path = store_path;
        s.settings_path = settings_path.clone();
        s.persist_enabled = true;
        assert!(dispatch_action(s, Action::SetColorScheme(ColorScheme::Light), tx));
    });
    let reloaded = SettingsStore::at(settings_path.clone())
        .load()
        .expect("load persisted settings");
    assert_eq!(reloaded.appearance, AppearancePreference::Light);

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::SetColorScheme(ColorScheme::Dark), tx));
    });
    let reloaded = SettingsStore::at(settings_path)
        .load()
        .expect("load updated settings");
    assert_eq!(reloaded.appearance, AppearancePreference::Dark);
}

#[test]
fn status_notice_auto_dismisses_unless_hovered_or_clicked() {
    let mut rt = sample_runtime(false);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.1);

    rt.update(|s, _| {
        s.set_notice("Committed 1 change(s) (1 rows affected · 4 ms)", false);
    });
    rt.frame(0.1);
    assert!(rt.state.status_notice.is_some());
    assert!(rt.find("tb-notice").is_some());

    rt.frame(3.0);
    assert!(rt.state.status_notice.is_some(), "notice must remain before 4s");

    rt.frame(1.5);
    assert!(rt.state.status_notice.is_none(), "notice must auto-dismiss after 4s");
    rt.frame(0.5);
    assert!(rt.find("tb-notice").is_none());

    rt.update(|s, _| {
        s.set_notice("Failed to commit staged changes", true);
    });
    rt.frame(0.1);
    rt.frame(4.5);
    assert!(rt.state.status_notice.is_some(), "error notice must remain at 4.6s");
    rt.frame(2.0);
    assert!(rt.state.status_notice.is_none(), "error notice must auto-dismiss after 6s");
    rt.frame(0.5);

    rt.update(|s, _| {
        s.set_notice("Copied row as JSON", false);
    });
    rt.frame(0.1);
    let (tx, ty) = rt.find("tb-notice").expect("tb-notice");
    rt.pointer_move(tx, ty);
    rt.frame(0.1);
    rt.frame(5.0);
    rt.frame(5.0);
    assert!(rt.state.status_notice.is_some(), "hovered notice must not auto-dismiss");
    assert!(rt.find("tb-notice").is_some());

    rt.pointer_move(10.0, 10.0);
    rt.frame(0.1);
    rt.frame(4.5);
    rt.frame(0.5);
    assert!(rt.state.status_notice.is_none(), "notice must auto-dismiss after pointer leaves");

    rt.update(|s, _| {
        s.set_notice("Copied DDL to clipboard", false);
    });
    rt.frame(0.1);
    let toast_rect = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("tb-notice"))
        .expect("tb-notice")
        .rect;
    let body_x = toast_rect[0] + 40.0;
    let body_y = toast_rect[1] + toast_rect[3] * 0.5;
    rt.pointer_down(body_x, body_y);
    rt.pointer_up(body_x, body_y);
    rt.frame(0.1);
    rt.pointer_move(10.0, 10.0);
    rt.frame(0.1);
    rt.frame(10.0);
    rt.frame(10.0);
    assert!(rt.state.status_notice.is_some(), "clicked notice must remain pinned");
    assert!(rt.find("tb-notice").is_some());

    let (cx, cy) = rt.find("tb-notice/top/close").expect("tb-notice close button");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(0.5);
    assert!(rt.state.status_notice.is_none());
    assert!(rt.find("tb-notice").is_none());

    rt.update(|s, _| {
        s.set_notice("Pinned notice", false);
    });
    rt.frame(0.1);
    let toast_rect = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("tb-notice"))
        .expect("tb-notice")
        .rect;
    rt.pointer_down(toast_rect[0] + 40.0, toast_rect[1] + toast_rect[3] * 0.5);
    rt.pointer_up(toast_rect[0] + 40.0, toast_rect[1] + toast_rect[3] * 0.5);
    rt.frame(0.1);
    rt.pointer_move(10.0, 10.0);
    rt.frame(0.1);

    rt.update(|s, _| {
        s.set_notice("Replacement notice", false);
    });
    rt.frame(0.1);
    rt.frame(4.5);
    assert!(rt.state.status_notice.is_none(), "replacement notice must auto-dismiss");
}

#[test]
fn status_notice_wraps_long_messages_and_clamps_to_narrow_viewports() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);

    let path_rect = |rt: &Runtime<AppState>, suffix: &str| -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|el| el.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("missing element with path ending in {suffix}"))
            .rect
    };

    let short_msg = "Copied row as JSON";
    rt.update(|s, _| s.set_notice(short_msg, false));
    settle_frames(&mut rt);

    let short_title = path_rect(&rt, "tb-notice/top/content/title");
    let short_card = element_rect(&rt, "tb-notice");
    assert!((short_card[2] - 400.0).abs() < 0.5, "preferred toast width should be 400 pt: {short_card:?}");
    assert!(
        (short_title[3] - 20.0).abs() < 0.5,
        "short notice should stay single-line: {short_title:?}"
    );
    let tree = rt.accessibility_tree();
    let notice_node = &tree
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some(short_msg))
        .expect("status notice a11y node")
        .1;
    assert_eq!(notice_node.role(), rune::a11y::Role::Status);

    let long_err = "Query results can only be edited when selecting from a single base table";
    rt.update(|s, _| s.set_notice(long_err, true));
    settle_frames(&mut rt);

    let card = element_rect(&rt, "tb-notice");
    let title = path_rect(&rt, "tb-notice/top/content/title");
    let close = path_rect(&rt, "tb-notice/top/close");
    assert!((card[2] - 400.0).abs() < 0.5, "error toast width on 1280px viewport: {card:?}");
    assert!(
        title[3] > 24.0,
        "long error notice must wrap across multiple lines instead of truncating: title={title:?}"
    );
    assert!(
        card[3] > short_card[3],
        "wrapped error toast must grow vertically to fit its full message: card={card:?} short={short_card:?}"
    );
    assert!(
        title[0] + title[2] <= close[0] + 0.5,
        "wrapped notice must not overlap close button: title={title:?} close={close:?}"
    );
    let err_tree = rt.accessibility_tree();
    let err_node = &err_tree
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some(long_err))
        .expect("error notice a11y node")
        .1;
    assert_eq!(err_node.role(), rune::a11y::Role::Alert);

    // Narrow viewport: toast shrinks to fit within symmetric 32 pt horizontal margins.
    rt.set_viewport((360.0, 600.0), 1.0);
    settle_frames(&mut rt);
    let narrow_card = element_rect(&rt, "tb-notice");
    let narrow_title = path_rect(&rt, "tb-notice/top/content/title");
    let narrow_close = path_rect(&rt, "tb-notice/top/close");
    assert!(
        (narrow_card[2] - 296.0).abs() < 0.5,
        "narrow viewport toast width should clamp to 360 - 64 = 296 pt: {narrow_card:?}"
    );
    assert!(
        narrow_card[0] >= 31.5 && narrow_card[0] + narrow_card[2] <= 360.0 - 31.5,
        "narrow toast should remain inside horizontal margins: {narrow_card:?}"
    );
    assert!(
        narrow_title[3] > title[3],
        "narrower toast should wrap onto additional lines: narrow={narrow_title:?} wide={title:?}"
    );
    assert!(
        narrow_title[0] + narrow_title[2] <= narrow_close[0] + 0.5,
        "narrow wrapped notice must not overlap close button: title={narrow_title:?} close={narrow_close:?}"
    );
}

fn form_viewport(rt: &Runtime<AppState>) -> [f32; 4] {
    rt.elements()
        .into_iter()
        .find(|e| e.path.contains("connection-form-dialog") && e.key.as_deref() == Some("body"))
        .expect("dialog scroller")
        .rect
}

#[test]
fn direct_writes_stay_explicit_when_selecting_production() {
    let mut rt = sample_runtime(true);
    rt.set_viewport((860.0, 560.0), 1.0);
    rt.frame(0.0);
    assert!(has_text(&rt, "Direct writes"));
    rt.update(|s, tx| s.open_new_connection_form(tx));
    rt.frame(0.5);
    let pick = |rt: &mut Runtime<AppState>, field: &str, choice: &str| {
        let (x, y) = rt.find(field).expect("selector");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle_frames(rt);
        let [x, y, w, h] = rt.elements().into_iter()
            .find(|e| !e.exiting && e.role == "option" && e.label.as_deref() == Some(choice))
            .expect("option").rect;
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        settle_frames(rt);
    };
    pick(&mut rt, "form-env-trigger", "Production");
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(f)
        if f.env == EnvTag::Production && f.safety == SafetyPolicy::Unrestricted));
    let hint = rt.elements().into_iter()
        .find(|e| e.text.as_deref() == Some(SafetyPolicy::Unrestricted.description()))
        .expect("direct writes explanation").rect;
    let viewport = form_viewport(&rt);
    assert!(hint[1] >= viewport[1] && hint[1] + hint[3] <= viewport[1] + viewport[3]);
    pick(&mut rt, "form-safety-trigger", "Confirm Writes");
    assert!(has_text(&rt, SafetyPolicy::ConfirmWrites.description()));
    pick(&mut rt, "form-safety-trigger", "Direct writes");
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(f)
        if f.env == EnvTag::Production && f.safety == SafetyPolicy::Unrestricted));
}

#[test]
fn connection_form_keeps_actions_visible_while_scrolling_fields_and_feedback() {
    let inside = |[x, y, w, h]: [f32; 4], [left, top, width, height]: [f32; 4]| {
        assert!(w > 0.0 && h > 0.0 && x >= left && y >= top && x + w <= left + width && y + h <= top + height,
            "{x},{y} {w}×{h} outside {left},{top} {width}×{height}");
    };
    for (width, height) in [(860.0, 560.0), (1152.0, 720.0), (1280.0, 800.0)] {
        let mut rt = sample_runtime(true);
        rt.set_viewport((width, height), 1.0);
        apply_scene(&mut rt, "connection-form");
        settle_frames(&mut rt);
        assert_eq!(element_rect(&rt, "form-feedback")[3], 0.0);
        rt.update(|s, _| {
            let OverlayState::ConnectionForm(f) = &mut s.overlay else { panic!() };
            f.ssl_mode = tb_core::SslMode::VerifyFull;
            f.name = rune::TextEdit::new("");
            f.test_status = tb_app::state::TestStatus::Err("Greendale Community College connection failed.\n".repeat(10));
        });
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
            let actions = element_rect(&rt, "form-footer");
            let feedback = element_rect(&rt, "form-feedback");
            inside(actions, [0.0, 0.0, width, height]);
            assert!(feedback[1] + feedback[3] <= actions[1], "{feedback:?} overlaps {actions:?}");
        }
        let dialog = element_rect(&rt, "connection-form-dialog");
        let footer = element_rect(&rt, "form-footer");
        let feedback = element_rect(&rt, "form-feedback");
        inside(dialog, [0.0, 0.0, width, height]);
        inside(feedback, dialog);
        inside(footer, dialog);
        assert!(feedback[1] + feedback[3] <= footer[1]);
        for label in ["Test", "Cancel", "Save", "Save & Connect"] {
            let button = rt.elements().into_iter().find(|e| {
                e.path.contains("form-footer") && e.role == "button" && e.label.as_deref() == Some(label)
            }).expect("action in footer");
            inside(button.rect, footer);
        }
        let error_y = |rt: &Runtime<AppState>| rt.elements().into_iter()
            .find(|e| e.text.as_deref().is_some_and(|t| t.starts_with("Greendale Community College connection failed.")))
            .expect("test error").rect[1];
        let name = element_rect(&rt, "form-name");
        rt.pointer_down(name[0] + 10.0, name[1] + 10.0);
        rt.pointer_up(name[0] + 10.0, name[1] + 10.0);
        rt.key(KeyEvent::from(Key::Text("greendale_study_room".to_owned())));
        settle_frames(&mut rt);
        let initial_y = error_y(&rt);
        rt.wheel_xy(width / 2.0, feedback[1] + 20.0, 0.0, -900.0);
        settle_frames(&mut rt);
        assert!(error_y(&rt) < initial_y);
        rt.wheel_xy(width / 2.0, 250.0, 0.0, -900.0);
        settle_frames(&mut rt);
        assert!((element_rect(&rt, "form-footer")[1] - footer[1]).abs() < 0.5);
        let key = element_rect(&rt, "form-key");
        inside(key, form_viewport(&rt));
        let (x, y) = (key[0] + 10.0, key[1] + 10.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle_frames(&mut rt);
        assert!(rt.elements().iter().any(|e| e.focused && e.path.contains("form-key")));
        click_button_by_label(&mut rt, "Save & Connect");
        settle_frames(&mut rt);
        assert!(rt.state.connections.iter().any(|c| c.name == "greendale_study_room"));
        assert!(matches!(rt.state.screen, Screen::Workspace(_)));
    }
}

#[test]
fn connection_edits_clear_success_and_ignore_a_late_test_reply() {
    use tb_app::state::TestStatus;

    let mut rt = sample_runtime(true);
    let edit = |rt: &mut Runtime<AppState>, key: &str| {
        let (x, y) = rt.find(key).expect("connection field");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.key(KeyEvent::from(Key::Text("greendale".into())));
        settle_frames(rt);
    };
    apply_scene(&mut rt, "connection-form");
    rt.update(|s, _| {
        let OverlayState::ConnectionForm(f) = &mut s.overlay else { panic!() };
        f.test_status = TestStatus::Ok("Connected: Greendale".into());
    });
    settle_frames(&mut rt);
    edit(&mut rt, "form-name");
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(f) if f.name.text != "greendale_study_room"));
    assert!(has_text(&rt, "Connected: Greendale"));
    edit(&mut rt, "form-host");
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(f)
        if f.host.text.contains("greendale") && f.test_status == TestStatus::Idle));
    assert!(!has_text(&rt, "Connected: Greendale"));

    // Hold worker replies until the original target has been edited.
    rt.poll = None;
    apply_scene(&mut rt, "connection-form-sqlite");
    rt.update(|s, _| {
        let OverlayState::ConnectionForm(f) = &mut s.overlay else { panic!() };
        f.file_path = rune::TextEdit::new(":memory:");
        s.worker = WorkerBridge::spawn_with_connector(MockCluster::new(Duration::ZERO).connector());
    });
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Test");
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Testing connection…"));
    edit(&mut rt, "form-sqlite-path");
    assert!(!has_text(&rt, "Testing connection…"));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        let mut received = false;
        rt.update(|s, tx| received = s.apply_worker_events(tx));
        received
    });
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(f)
        if f.file_path.text.contains("greendale") && f.test_status == TestStatus::Idle));
}

#[test]
fn connection_form_reveals_and_focuses_invalid_fields() {
    for (scene, key, message) in [
        ("connection-form", "form-key", "Add the matching client key."),
        ("connection-form-mysql", "form-port", "Use 1–65535."),
        ("connection-form-sqlite", "form-sqlite-path", "Choose a database file or enter :memory:."),
    ] {
        let mut rt = sample_runtime(true);
        rt.set_viewport((860.0, 560.0), 1.0);
        apply_scene(&mut rt, scene);
        rt.update(|s, _| {
            let OverlayState::ConnectionForm(f) = &mut s.overlay else { panic!() };
            match f.engine {
                DbEngine::Postgres => f.cert = rune::TextEdit::new("/greendale/jeff.pem"),
                DbEngine::Mysql => {
                    f.port = rune::TextEdit::new("70000");
                    s.worker = WorkerBridge::spawn_with_connector(MockCluster::new(Duration::ZERO).connector());
                }
                DbEngine::Sqlite => f.file_path = rune::TextEdit::new(""),
            }
        });
        settle_frames(&mut rt);
        let action = if key == "form-port" { "Test" } else { "Save" };
        click_button_by_label(&mut rt, action);
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        let elements = rt.elements();
        let error = elements.iter().find(|e| e.text.as_deref() == Some(message)).expect("inline error");
        let input = element_rect(&rt, key);
        assert!(elements.iter().any(|e| e.focused && e.path.contains(key)), "{key}");
        let body = form_viewport(&rt);
        assert!(input[1] >= body[1] && error.rect[1] >= input[1] + input[3]);
        assert!(error.rect[1] + error.rect[3] <= body[1] + body[3], "{key} {:?}", error.rect);
        rt.key(KeyEvent::from(Key::Text("a".to_owned())));
        settle_frames(&mut rt);
        assert!(!has_text(&rt, message));
    }
}

#[test]
fn connection_form_switches_engines_updates_defaults_and_swaps_sqlite_ui() {
    let mut rt = sample_runtime(true);
    rt.frame(0.0);

    rt.key(KeyEvent {
        key: Key::Command('n'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    assert!(rt.find("form-engine").is_some());
    assert!(has_text(&rt, "New PostgreSQL Connection"));
    assert!(rt.find("form-sqlite-path").is_none());

    let (mx, my) = rt.find("form-engine/segment1").expect("MySQL engine segment");
    rt.pointer_down(mx, my);
    rt.pointer_up(mx, my);
    rt.frame(0.1);
    assert!(has_text(&rt, "New MySQL Connection"));
    match &rt.state.overlay {
        OverlayState::ConnectionForm(form) => {
            assert_eq!(form.engine, DbEngine::Mysql);
            assert_eq!(form.port.text, "3306");
            assert_eq!(form.user.text, "root");
        }
        other => panic!("expected ConnectionForm, got {other:?}"),
    }

    let (sx, sy) = rt.find("form-engine/segment2").expect("SQLite engine segment");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.1);
    assert!(has_text(&rt, "New SQLite Connection"));
    assert!(rt.find("form-sqlite-path").is_some());
    assert!(rt.find("form-sqlite-browse").is_some());
    assert!(rt.find("form-ssl-mode").is_none());

    let (px, py) = rt.find("form-engine/segment0").expect("PostgreSQL engine segment");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    rt.frame(0.1);
    assert!(has_text(&rt, "New PostgreSQL Connection"));
    assert!(rt.find("form-sqlite-path").is_none());
    match &rt.state.overlay {
        OverlayState::ConnectionForm(form) => {
            assert_eq!(form.engine, DbEngine::Postgres);
            assert_eq!(form.port.text, "5432");
            assert_eq!(form.user.text, "postgres");
        }
        other => panic!("expected ConnectionForm, got {other:?}"),
    }
}

#[test]
fn import_url_modal_supports_mysql_and_sqlite_urls() {
    let mut rt = sample_runtime(true);
    rt.frame(0.0);

    rt.key(KeyEvent {
        key: Key::Command('i'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    assert!(has_text(&rt, "Import Connection URL"));
    assert!(rt.find("import-url-input").is_some());

    rt.key(KeyEvent::from(Key::Text(
        "mysql://abed:secret@study-room.greendale.edu:3307/study_db".to_owned(),
    )));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    match &rt.state.overlay {
        OverlayState::ConnectionForm(form) => {
            assert_eq!(form.engine, DbEngine::Mysql);
            assert_eq!(form.host.text, "study-room.greendale.edu");
            assert_eq!(form.port.text, "3307");
            assert_eq!(form.user.text, "abed");
            assert_eq!(form.database.text, "study_db");
            assert_eq!(form.password.text, "secret");
        }
        other => panic!("expected ConnectionForm after MySQL import, got {other:?}"),
    }
    assert!(has_text(&rt, "New MySQL Connection"));

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.1);
    rt.key(KeyEvent {
        key: Key::Command('i'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("sqlite:///tmp/greendale_notes.db".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    match &rt.state.overlay {
        OverlayState::ConnectionForm(form) => {
            assert_eq!(form.engine, DbEngine::Sqlite);
            assert_eq!(form.name.text, "greendale_notes");
            assert_eq!(form.file_path.text, "/tmp/greendale_notes.db");
        }
        other => panic!("expected ConnectionForm after SQLite import, got {other:?}"),
    }
    assert!(has_text(&rt, "New SQLite Connection"));
    assert!(rt.find("form-sqlite-path").is_some());
}

#[test]
fn launcher_displays_engine_badges_and_sqlite_subtitles_for_mixed_connections() {
    let mut rt = sample_runtime(true);
    let pg_id = rt.state.connections[0].id;
    let mysql_prof = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy_barnes");
    let sqlite_prof = ConnectionProfile::new_sqlite("greendale_sqlite", "/tmp/greendale.sqlite3");
    let mysql_id = mysql_prof.id;
    let sqlite_id = sqlite_prof.id;
    rt.update(|s, _| {
        s.connections.push(mysql_prof);
        s.connections.push(sqlite_prof);
    });
    rt.frame(0.1);

    assert!(!has_text(&rt, "PG"));
    assert!(!has_text(&rt, "MY"));
    assert!(!has_text(&rt, "SL"));
    assert!(rt.find(&format!("launcher/conn/{pg_id}/emblem")).is_some());
    assert!(rt.find(&format!("launcher/conn/{mysql_id}/emblem")).is_some());
    assert!(rt.find(&format!("launcher/conn/{sqlite_id}/emblem")).is_some());

    let tree = rt.accessibility_tree();
    let has_label = |label: &str| tree.nodes.iter().any(|(_, n)| n.label() == Some(label));
    assert!(has_label("PostgreSQL"));
    assert!(has_label("MySQL"));
    assert!(has_label("SQLite"));
    assert!(has_text(&rt, "/tmp/greendale.sqlite3"));

    let pg_icon = tb_app::icons::engine(DbEngine::Postgres);
    let my_icon = tb_app::icons::engine(DbEngine::Mysql);
    let sl_icon = tb_app::icons::engine(DbEngine::Sqlite);
    assert_ne!(pg_icon.name, my_icon.name);
    assert_ne!(my_icon.name, sl_icon.name);
    assert_ne!(pg_icon.name, sl_icon.name);

    rt.update(|s, _| s.launcher_search = rune::TextEdit::new("greendale.sqlite3"));
    rt.frame(0.0);
    assert_eq!(rt.state.filtered_connections().len(), 1);
    assert_eq!(rt.state.filtered_connections()[0].id, sqlite_id);

    rt.update(|s, _| s.launcher_search = rune::TextEdit::new("mysql"));
    rt.frame(0.0);
    assert_eq!(rt.state.filtered_connections().len(), 1);
    assert_eq!(rt.state.filtered_connections()[0].id, mysql_id);
}

#[test]
fn sqlite_workspace_hides_schema_dropdown_and_disables_multi_db_switching() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sqlite-dark");
    rt.frame(0.2);

    assert!(rt.find("sidebar-schema").is_none());
    assert!(has_text(&rt, "2 objects"));

    let open_db_btn = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("toolbar-open-db"))
        .expect("toolbar-open-db button");
    assert!(!open_db_btn.focusable);
    let (ox, oy) = rt.find("toolbar-open-db").expect("toolbar-open-db coords");
    rt.pointer_down(ox, oy);
    rt.pointer_up(ox, oy);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.key(KeyEvent {
        key: Key::Command('w'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    assert!(rt.find("stage-ready").is_some());
    assert!(!has_text(&rt, "Switch Database (⌘K)"));

    rt.key(KeyEvent {
        key: Key::Command('t'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    rt.update(|s, _| {
        let plan = ExplainPlan::parse_sqlite_query_plan(
            "SELECT * FROM students".to_owned(),
            &[(2, 0, "SCAN students".to_owned())],
        )
        .expect("sqlite plan");
        if let Some(q) = s.active_session_mut().and_then(|sess| sess.active_query_tab_mut()) {
            q.explain_plan = Some(plan);
            q.show_explain = true;
        }
    });
    rt.frame(0.1);
    assert!(rt.find("explain-pane-root").is_some());
    assert!(rt.find("explain-copy-btn").is_some());
    assert!(rt.find("explain-analyze-btn").is_none());
}

fn find_el_by_key<'a>(els: &'a [rune::ElementInfo], key: &str) -> &'a rune::ElementInfo {
    els.iter()
        .find(|el| el.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("missing element key {key}"))
}

fn find_el_by_path_suffix<'a>(els: &'a [rune::ElementInfo], suffix: &str) -> Option<&'a rune::ElementInfo> {
    els.iter().find(|el| el.path.ends_with(suffix))
}

fn settle_frames(rt: &mut Runtime<AppState>) {
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
}

fn find_table_viewport<'a>(els: &'a [rune::ElementInfo], table_key: &str) -> &'a rune::ElementInfo {
    els.iter()
        .find(|el| el.key.as_deref() == Some("viewport") && el.path.contains(table_key))
        .unwrap_or_else(|| panic!("expected viewport under {table_key}"))
}

fn find_table_content<'a>(els: &'a [rune::ElementInfo], table_key: &str) -> &'a rune::ElementInfo {
    els.iter()
        .find(|el| el.key.as_deref() == Some("content") && el.path.contains(table_key))
        .unwrap_or_else(|| panic!("expected content under {table_key}"))
}

fn find_hscroll_bar_and_thumb<'a>(
    els: &'a [rune::ElementInfo],
    table_key: &str,
) -> (&'a rune::ElementInfo, &'a rune::ElementInfo) {
    let track = els
        .iter()
        .find(|el| el.key.as_deref() == Some("scroll-bar-x") && el.path.contains(table_key))
        .unwrap_or_else(|| panic!("expected scroll-bar-x under {table_key}"));
    let thumb_prefix = format!("{}/", track.path);
    let thumb = els
        .iter()
        .find(|el| el.key.as_deref() == Some("thumb") && el.path.starts_with(&thumb_prefix))
        .unwrap_or_else(|| panic!("expected thumb under {}", track.path));
    (track, thumb)
}

#[test]
fn sql_results_horizontal_scrollbar_drag_wheel_shift_wheel_and_keys() {
    let mut rt = sample_runtime(true);
    rt.set_paint_keep_strict(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    settle_frames(&mut rt);

    let els = rt.elements();
    let (track, thumb) = find_hscroll_bar_and_thumb(&els, "tb-qres-3-0");
    assert!(track.rect[2] > 200.0, "expected wide hscroll track, got {:?}", track.rect);
    assert!(
        thumb.rect[2] >= 20.0 && thumb.rect[2] < track.rect[2],
        "expected overflowing hscroll thumb < track width, thumb={:?} track={:?}",
        thumb.rect,
        track.rect
    );
    let track_rect = track.rect;
    let start_thumb_x = thumb.rect[0];
    let mid_y = thumb.rect[1] + thumb.rect[3] * 0.5;
    let grab_x = thumb.rect[0] + thumb.rect[2] * 0.5;
    let right_target_x = track_rect[0] + track_rect[2] - 8.0;

    rt.pointer_down(grab_x, mid_y);
    rt.frame(0.0);
    rt.pointer_move(right_target_x, mid_y);
    rt.frame(0.1);
    rt.pointer_up(right_target_x, mid_y);
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty(), "live_only warnings: {:?}", rt.live_only_warnings());
    assert_eq!(rt.paint_keep_mismatches(), 0, "paint_keep mismatches");

    let els_dragged = rt.elements();
    let vp_rect = find_table_viewport(&els_dragged, "tb-qres-3-0").rect;
    let (_, thumb_after_drag) = find_hscroll_bar_and_thumb(&els_dragged, "tb-qres-3-0");
    assert!(
        thumb_after_drag.rect[0] > start_thumb_x + 40.0,
        "thumb did not move right: before={start_thumb_x}, after={:?}",
        thumb_after_drag.rect
    );
    let header_c8 = find_el_by_path_suffix(&els_dragged, "/header/c-8").expect("header c-8 visible after drag");
    let row0_c8 = find_el_by_path_suffix(&els_dragged, "/r-0/c-8").expect("row 0 c-8 visible after drag");
    assert!(header_c8.visible[2] > 20.0, "header c-8 not visible: {:?}", header_c8.visible);
    assert!(row0_c8.visible[2] > 20.0, "row0 c-8 not visible: {:?}", row0_c8.visible);
    let frozen_hash = find_el_by_path_suffix(&els_dragged, "/header/#").expect("frozen # header");
    assert!(
        (frozen_hash.rect[0] - vp_rect[0]).abs() <= 1.0,
        "frozen # drifted from left edge: hash={:?} vp={:?}",
        frozen_hash.rect,
        vp_rect
    );

    rt.pointer_down(track_rect[0] + 6.0, mid_y);
    rt.pointer_up(track_rect[0] + 6.0, mid_y);
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());
    let els_reset = rt.elements();
    let (_, thumb_reset) = find_hscroll_bar_and_thumb(&els_reset, "tb-qres-3-0");
    assert!(
        thumb_reset.rect[0] < thumb_after_drag.rect[0] - 10.0,
        "track click did not page back left: after_drag={:?} reset={:?}",
        thumb_after_drag.rect,
        thumb_reset.rect
    );

    let vx = vp_rect[0] + vp_rect[2] * 0.5;
    let vy = vp_rect[1] + vp_rect[3] * 0.5;
    rt.wheel_xy(vx, vy, -280.0, 0.0);
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());
    let els_wheel = rt.elements();
    let (_, wheel_thumb) = find_hscroll_bar_and_thumb(&els_wheel, "tb-qres-3-0");
    let thumb_after_wheel = wheel_thumb.rect[0];
    assert!(
        thumb_after_wheel > thumb_reset.rect[0] + 10.0,
        "horizontal wheel did not update thumb: {thumb_after_wheel} vs reset {}",
        thumb_reset.rect[0]
    );

    rt.wheel_event(
        WheelEvent::new(0.0, -240.0)
            .at(vx, vy)
            .mods(Mods {
                shift: true,
                ..Default::default()
            })
            .precise(true),
    );
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());
    let els_shift = rt.elements();
    let thumb_after_shift_wheel = find_hscroll_bar_and_thumb(&els_shift, "tb-qres-3-0").1.rect[0];
    assert!(
        thumb_after_shift_wheel > thumb_after_wheel + 10.0,
        "Shift+precise wheel did not scroll further right: before={thumb_after_wheel}, after={thumb_after_shift_wheel}"
    );

    let r0 = find_el_by_key(&rt.elements(), "r-0").visible;
    rt.pointer_down(r0[0] + 80.0, r0[1] + r0[3] * 0.5);
    rt.pointer_up(r0[0] + 80.0, r0[1] + r0[3] * 0.5);
    settle_frames(&mut rt);
    assert!(
        find_el_by_key(&rt.elements(), "tb-qres-3-0").focused,
        "clicking visible row should focus results table"
    );
    let els_k0 = rt.elements();
    let before_keys_x = find_hscroll_bar_and_thumb(&els_k0, "tb-qres-3-0").1.rect[0];
    rt.key(KeyEvent::from(Key::Left));
    rt.key(KeyEvent::from(Key::Left));
    settle_frames(&mut rt);
    let els_kl = rt.elements();
    let after_left_x = find_hscroll_bar_and_thumb(&els_kl, "tb-qres-3-0").1.rect[0];
    assert!(
        after_left_x < before_keys_x - 5.0,
        "Key::Left did not scroll left: before={before_keys_x}, after={after_left_x}"
    );
    rt.key(KeyEvent {
        key: Key::Right,
        mods: Mods {
            shift: true,
            ..Default::default()
        },
    });
    settle_frames(&mut rt);
    let els_ksr = rt.elements();
    let after_shift_right_x = find_hscroll_bar_and_thumb(&els_ksr, "tb-qres-3-0").1.rect[0];
    assert!(
        after_shift_right_x > after_left_x + 20.0,
        "Shift+Right did not scroll right: left={after_left_x}, right={after_shift_right_x}"
    );
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .expect("query tab")
            .active_result_state()
            .expect("res0")
            .selection
            .row(),
        Some(RowKey::Existing(0))
    );
    assert!(rt.live_only_warnings().is_empty());
    assert_eq!(rt.paint_keep_mismatches(), 0);

    let (tab1_x, tab1_y) = rt.find("query-result-tab-1").expect("result tab 1");
    rt.pointer_down(tab1_x, tab1_y);
    rt.pointer_up(tab1_x, tab1_y);
    settle_frames(&mut rt);
    let els_tab1 = rt.elements();
    let hidden = els_tab1
        .iter()
        .find(|el| el.key.as_deref() == Some("scroll-bar-x") && el.path.contains("tb-qres-3-1"));
    assert!(
        hidden.is_none_or(|el| el.rect[2] <= 0.0 || el.rect[3] <= 0.0 || el.opacity <= 0.0),
        "non-overflowing result tab should not show horizontal scrollbar: {:?}",
        hidden.map(|el| (el.rect, el.opacity))
    );
}

fn wide_greendale_columns() -> Vec<ColumnMeta> {
    let col = |name: &str, data_type: &str, udt_name: &str| ColumnMeta {
        name: name.to_owned(),
        data_type: data_type.to_owned(),
        udt_name: udt_name.to_owned(),
        nullable: false,
        default_expr: None,
        is_primary_key: name == "student_id",
        is_unique: false,
        comment: None,
        foreign_key: None,
    };
    vec![
        col("student_id", "integer", "int4"),
        col("campus_id", "integer", "int4"),
        col("full_name", "text", "text"),
        col("study_room", "text", "text"),
        col("campus_email", "text", "text"),
        col("air_conditioning_tier", "text", "text"),
        col("paintball_rank", "text", "text"),
        col("club_affiliation", "text", "text"),
        col("graduation_term", "text", "text"),
        col("organization_id", "uuid", "uuid"),
    ]
}

#[test]
fn sql_results_single_row_and_zero_row_wide_results_scroll_horizontally() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    settle_frames(&mut rt);

    let single_row = vec![vec![
        CellValue::Int(1422876),
        CellValue::Int(1413748),
        CellValue::Text("Troy Barnes".to_owned()),
        CellValue::Text("Greendale Community College - Study Room F".to_owned()),
        CellValue::Text("troy.barnes@greendale.edu".to_owned()),
        CellValue::Text("Truest Repairman Annex".to_owned()),
        CellValue::Text("Season 2 Paintball Co-Champion".to_owned()),
        CellValue::Text("Spanish 101 Study Group".to_owned()),
        CellValue::Text("Spring 2014".to_owned()),
        CellValue::Text("00000000-0000-0000-0000-000000000007".to_owned()),
    ]];
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        q.replace_results(vec![QueryStatementResult {
            sql: "SELECT * FROM public.greendale_roster WHERE student_id = 1422876;".to_owned(),
            has_result_set: true,
            columns: wide_greendale_columns(),
            rows: single_row,
            raw_rows: Vec::new(),
            edit_target: None,
            rows_affected: None,
            total_rows_seen: 1,
            truncated: false,
            elapsed_ms: 4,
            error: None,
        }]);
    });
    settle_frames(&mut rt);

    let key1 = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .active_result_state()
        .expect("res1")
        .table_key
        .clone();
    let els = rt.elements();
    let (track, thumb) = find_hscroll_bar_and_thumb(&els, &key1);
    assert!(thumb.rect[2] < track.rect[2]);
    let mid_y = thumb.rect[1] + thumb.rect[3] * 0.5;
    let right_x = track.rect[0] + track.rect[2] - 4.0;
    rt.pointer_down(thumb.rect[0] + thumb.rect[2] * 0.5, mid_y);
    rt.frame(0.0);
    rt.pointer_move(right_x, mid_y);
    rt.frame(0.1);
    rt.pointer_up(right_x, mid_y);
    settle_frames(&mut rt);

    let els_after = rt.elements();
    let last_cell = find_el_by_path_suffix(&els_after, "/r-0/c-9").expect("organization_id cell visible");
    assert!(last_cell.visible[2] > 40.0, "organization_id cell not visible: {:?}", last_cell.visible);
    assert!(rt.live_only_warnings().is_empty());

    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        q.replace_results(vec![QueryStatementResult {
            sql: "SELECT * FROM public.greendale_roster WHERE false;".to_owned(),
            has_result_set: true,
            columns: wide_greendale_columns(),
            rows: Vec::new(),
            raw_rows: Vec::new(),
            edit_target: None,
            rows_affected: None,
            total_rows_seen: 0,
            truncated: false,
            elapsed_ms: 2,
            error: None,
        }]);
    });
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Query returned 0 rows"));

    let key2 = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .active_result_state()
        .expect("res2")
        .table_key
        .clone();
    assert_ne!(key1, key2);
    let els_zero = rt.elements();
    let (track_zero, thumb_zero) = find_hscroll_bar_and_thumb(&els_zero, &key2);
    assert!(thumb_zero.rect[2] < track_zero.rect[2]);
    assert!(
        thumb_zero.rect[0] <= track_zero.rect[0] + 6.0,
        "new result should start scrolled at left edge: thumb={:?} track={:?}",
        thumb_zero.rect,
        track_zero.rect
    );
    let track_zero_rect = track_zero.rect;
    let thumb_zero_start_x = thumb_zero.rect[0];
    let mid_y0 = thumb_zero.rect[1] + thumb_zero.rect[3] * 0.5;
    let vp0 = find_table_viewport(&els_zero, &key2).rect;
    let content0_x = find_table_content(&els_zero, &key2).rect[0];

    let vx0 = vp0[0] + vp0[2] * 0.5;
    let vy0 = vp0[1] + 50.0;
    rt.wheel_xy(vx0, vy0, -160.0, 0.0);
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());

    let els_zero_wheel = rt.elements();
    let content_after_wheel_x = find_table_content(&els_zero_wheel, &key2).rect[0];
    assert!(
        (content0_x - content_after_wheel_x - 160.0).abs() <= 2.0,
        "expected ~160pt wheel scroll on 0-row header: before={content0_x}, after={content_after_wheel_x}"
    );
    let thumb_after_wheel_x = find_hscroll_bar_and_thumb(&els_zero_wheel, &key2).1.rect[0];
    assert!(
        thumb_after_wheel_x > thumb_zero_start_x + 15.0,
        "0-row horizontal wheel did not update thumb: start={thumb_zero_start_x}, after={thumb_after_wheel_x}"
    );

    rt.wheel_event(
        WheelEvent::new(0.0, -180.0)
            .at(vx0, vy0)
            .mods(Mods {
                shift: true,
                ..Default::default()
            })
            .precise(true),
    );
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());
    let els_zero_shift = rt.elements();
    let content_after_shift_x = find_table_content(&els_zero_shift, &key2).rect[0];
    assert!(
        content_after_shift_x < content_after_wheel_x - 100.0,
        "Shift+precise wheel did not scroll 0-row grid: before={content_after_wheel_x}, after={content_after_shift_x}"
    );
    let thumb_after_shift_x = find_hscroll_bar_and_thumb(&els_zero_shift, &key2).1.rect[0];
    assert!(thumb_after_shift_x > thumb_after_wheel_x + 10.0);

    rt.pointer_down(vx0, vy0);
    rt.pointer_up(vx0, vy0);
    settle_frames(&mut rt);
    assert!(
        find_el_by_key(&rt.elements(), &key2).focused,
        "clicking 0-row grid should focus table"
    );
    rt.key(KeyEvent::from(Key::Right));
    settle_frames(&mut rt);
    assert!(rt.live_only_warnings().is_empty());

    let els_zero_key = rt.elements();
    let content_after_key_x = find_table_content(&els_zero_key, &key2).rect[0];
    assert!(
        (content_after_shift_x - content_after_key_x - 40.0).abs() <= 2.0,
        "Key::Right on 0-row grid should step ~40pt: shift={content_after_shift_x}, key={content_after_key_x}"
    );

    rt.pointer_down(track_zero_rect[0] + track_zero_rect[2] - 4.0, mid_y0);
    rt.pointer_up(track_zero_rect[0] + track_zero_rect[2] - 4.0, mid_y0);
    settle_frames(&mut rt);
    let els_zero_after = rt.elements();
    let header_c9 = find_el_by_path_suffix(&els_zero_after, "/header/c-9").expect("0-row header c-9");
    assert!(header_c9.visible[2] > 40.0, "0-row header c-9 not visible: {:?}", header_c9.visible);
    assert!(rt.live_only_warnings().is_empty());
}

#[test]
fn table_data_grid_horizontal_scrollbar_scrolls_wide_columns() {
    let mut rt = sample_runtime(true);
    rt.set_paint_keep_strict(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);

    let els = rt.elements();
    let (track, thumb) = find_hscroll_bar_and_thumb(&els, "tb-data-1");
    assert!(thumb.rect[2] >= 20.0 && thumb.rect[2] < track.rect[2]);

    let mid_y = thumb.rect[1] + thumb.rect[3] * 0.5;
    let right_x = track.rect[0] + track.rect[2] - 6.0;
    rt.pointer_down(thumb.rect[0] + thumb.rect[2] * 0.5, mid_y);
    rt.frame(0.0);
    rt.pointer_move(right_x, mid_y);
    rt.frame(0.1);
    rt.pointer_up(right_x, mid_y);
    settle_frames(&mut rt);

    let els_after = rt.elements();
    let group_cell = find_el_by_path_suffix(&els_after, "/r-0/group_id").expect("group_id visible after drag");
    assert!(group_cell.visible[2] > 10.0, "group_id cell not visible: {:?}", group_cell.visible);
    assert!(rt.live_only_warnings().is_empty());
    assert_eq!(rt.paint_keep_mismatches(), 0);
}

fn empty_runtime(dark: bool) -> Runtime<AppState> {
    let mut state = AppState::init_in_memory(StoreData::default());
    state.appearance = if dark { ColorScheme::Dark } else { ColorScheme::Light };
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(dark, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt
}

fn click_button_by_label(rt: &mut Runtime<AppState>, label: &str) {
    let el = rt
        .elements()
        .into_iter()
        .find(|el| !el.exiting && !el.inert && el.role == "button" && el.label.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("expected button with label {label:?}"));
    let x = el.rect[0] + el.rect[2] * 0.5;
    let y = el.rect[1] + el.rect[3] * 0.5;
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
}

#[test]
fn launcher_creating_first_connection_updates_empty_list_immediately() {
    let mut rt = empty_runtime(true);
    rt.set_viewport((860.0, 560.0), 1.0);
    rt.frame(0.5);
    assert!(rt.find("launcher-empty").is_some());
    assert!(rt.find("launcher-settings-btn").is_some());
    let elements = rt.elements();
    for label in ["New Connection", "Import URL…"] {
        let count = elements
            .iter()
            .filter(|e| e.role == "button" && e.label.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(label)))
            .count();
        assert_eq!(count, 1, "{label}");
    }
    let list_controls = ["launcher-search-wrap", "launcher-sort-trigger", "launcher-env-filters"];
    for key in list_controls {
        assert!(rt.find(key).is_none(), "{key}");
    }

    click_button_by_label(&mut rt, "Import URL…");
    rt.frame(0.5);
    assert!(matches!(rt.state.overlay, OverlayState::ImportUrl(_)));
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.5);
    click_button_by_label(&mut rt, "New Connection");
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::ConnectionForm(_)));

    rt.key(KeyEvent::from(Key::Text("greendale_local".to_owned())));
    rt.frame(0.0);
    click_button_by_label(&mut rt, "Save");
    rt.frame(0.1);
    rt.frame(0.5);

    assert_eq!(rt.state.connections.len(), 1);
    let id = rt.state.connections[0].id;
    assert!(rt.find("launcher-empty").is_none());
    assert!(rt.find(&format!("launcher/conn/{id}")).is_some());
    assert!(has_text(&rt, "greendale_local"));
    for key in list_controls {
        assert!(rt.find(key).is_some(), "{key}");
    }
}

#[test]
fn deleting_the_last_profile_drops_hidden_launcher_filters() {
    let mut rt = empty_runtime(true);
    rt.update(|s, _| {
        let mut profile = ConnectionProfile::new_postgres("Greendale", "localhost", "abed");
        profile.env = EnvTag::Production;
        let id = profile.id;
        s.connections.push(profile);
        s.env_filter = Some(EnvTag::Production);
        s.launcher_search = rune::TextEdit::new("Greendale");
        s.delete_connection(id);
    });
    rt.frame(0.5);
    assert!(rt.state.connections.is_empty());
    assert!(rt.state.launcher_search.text.is_empty());
    click_button_by_label(&mut rt, "New Connection");
    rt.frame(0.5);
    assert!(matches!(&rt.state.overlay, OverlayState::ConnectionForm(form) if form.env == EnvTag::Local));
}

#[test]
fn launcher_new_connection_respects_and_reconciles_filters() {
    let mut rt = empty_runtime(true);
    rt.update(|s, _| {
        s.connections.push(ConnectionProfile::new_postgres("Greendale", "localhost", "abed"));
    });
    rt.frame(0.0);

    let (dx, dy) = rt.find("launcher/filter/Development").expect("Development filter");
    rt.pointer_down(dx, dy);
    rt.pointer_up(dx, dy);
    rt.frame(0.1);

    rt.key(KeyEvent {
        key: Key::Command('n'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    match &rt.state.overlay {
        OverlayState::ConnectionForm(form) => {
            assert_eq!(form.env, EnvTag::Development);
            assert_eq!(form.color, EnvTag::Development.default_color());
        }
        other => panic!("expected ConnectionForm, got {other:?}"),
    }

    rt.key(KeyEvent::from(Key::Text("study_room_dev".to_owned())));
    rt.frame(0.0);
    click_button_by_label(&mut rt, "Save");
    rt.frame(0.1);
    rt.frame(0.5);

    let dev_id = rt
        .state
        .connections
        .iter()
        .find(|c| c.name == "study_room_dev")
        .expect("study_room_dev saved")
        .id;
    assert_eq!(rt.state.env_filter, Some(EnvTag::Development));
    assert!(rt.find("launcher-empty").is_none());
    assert!(rt.find(&format!("launcher/conn/{dev_id}")).is_some());
    assert!(has_text(&rt, "study_room_dev"));

    let (px, py) = rt.find("launcher/filter/Production").expect("Production filter");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    rt.frame(0.1);
    assert!(rt.find("launcher-empty").is_some());

    rt.key(KeyEvent {
        key: Key::Command('i'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("sqlite:///tmp/greendale_campus.db".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);
    click_button_by_label(&mut rt, "Save");
    rt.frame(0.1);
    rt.frame(0.5);

    let sqlite_id = rt
        .state
        .connections
        .iter()
        .find(|c| c.name == "greendale_campus")
        .expect("greendale_campus saved")
        .id;
    assert_eq!(rt.state.env_filter, None);
    assert!(rt.find("launcher-empty").is_none());
    assert!(rt.find(&format!("launcher/conn/{sqlite_id}")).is_some());
    assert!(has_text(&rt, "greendale_campus"));

    let (px, py) = rt.find("launcher/filter/Production").expect("Production filter");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    rt.frame(0.1);
    assert!(rt.find("launcher-empty").is_some());

    rt.key(KeyEvent {
        key: Key::Command('n'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    rt.update(|s, _| {
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.env = EnvTag::Staging;
            form.color = EnvTag::Staging.default_color();
        }
    });
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("campus_staging".to_owned())));
    rt.frame(0.0);
    click_button_by_label(&mut rt, "Save");
    rt.frame(0.1);
    rt.frame(0.5);

    let staging_id = rt
        .state
        .connections
        .iter()
        .find(|c| c.name == "campus_staging")
        .expect("campus_staging saved")
        .id;
    assert_eq!(rt.state.env_filter, None);
    assert!(rt.find("launcher-empty").is_none());
    assert!(rt.find(&format!("launcher/conn/{staging_id}")).is_some());
    assert!(has_text(&rt, "campus_staging"));

    rt.update(|s, _| s.launcher_search = rune::TextEdit::new("dean_pelton_nonexistent"));
    rt.frame(0.1);
    assert!(rt.find("launcher-empty").is_some());

    rt.key(KeyEvent {
        key: Key::Command('n'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("troy_barnes_local".to_owned())));
    rt.frame(0.0);
    click_button_by_label(&mut rt, "Save");
    rt.frame(0.1);
    rt.frame(0.5);

    let local_id = rt
        .state
        .connections
        .iter()
        .find(|c| c.name == "troy_barnes_local")
        .expect("troy_barnes_local saved")
        .id;
    assert!(rt.state.launcher_search.text.is_empty());
    assert!(rt.find("launcher-empty").is_none());
    assert!(rt.find(&format!("launcher/conn/{local_id}")).is_some());
    assert!(has_text(&rt, "troy_barnes_local"));
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type MockFkPeekOverride = (Vec<ColumnMeta>, Option<Vec<CellValue>>);

struct TestGate {
    open: AtomicBool,
    notify: tokio::sync::Notify,
}

impl TestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn release(&self) {
        self.open.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if self.open.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

struct MockSession {
    engine: DbEngine,
    server_info: ServerInfo,
    mysql_quote_mode: Mutex<Option<MysqlQuoteMode>>,
    mysql_grid_quote_mode: Mutex<Option<MysqlQuoteMode>>,
    next_lease_mysql_mode: Mutex<Option<Option<MysqlQuoteMode>>>,
    postgres_session_mode: Mutex<Option<PostgresSessionMode>>,
    next_lease_pg_mode: Mutex<Option<Option<PostgresSessionMode>>>,
    disconnected: AtomicBool,
    half_open: AtomicBool,
    fail_next_sql: AtomicBool,
    fail_next_page: AtomicBool,
    disconnect_next_page: AtomicBool,
    fail_next_pre_dispatch: AtomicBool,
    fail_with_auth_on_disconnect: AtomicBool,
    ping_delay: Mutex<Duration>,
    pre_dispatch_gate: Mutex<Option<Arc<TestGate>>>,
    sql_delay_once: Mutex<Option<Duration>>,
    page_delay_once: Mutex<Option<Duration>>,
    objects_delay_once: Mutex<Option<Duration>>,
    columns_delay_once: Mutex<Option<Duration>>,
    columns_override: Mutex<Option<Vec<ColumnSummary>>>,
    table_columns_override: Mutex<Option<Vec<ColumnMeta>>>,
    foreign_keys_override: Mutex<Option<Vec<ForeignKeyRef>>>,
    table_tx_support: Mutex<TableTransactionSupport>,
    rows_override: Mutex<Option<Vec<Vec<CellValue>>>>,
    raw_rows_override: Mutex<Option<Vec<Vec<RawCellValue>>>>,
    page_override: Mutex<Option<TablePage>>,
    last_fk_lookup: Mutex<Option<(ForeignKeyRef, Vec<FkLookupComponent>)>>,
    fk_peek_override: Mutex<Option<MockFkPeekOverride>>,
    last_page_requests: Mutex<Vec<PageRequest>>,
    fail_next_staged_commit: Mutex<Option<DbError>>,
    last_staged_batch: Mutex<Option<StagedCommitBatch>>,
    cancelled_keys: Mutex<Vec<u64>>,
    executed_batches: Mutex<Vec<Vec<String>>>,
    ping_calls: AtomicUsize,
    page_calls: AtomicUsize,
    objects_calls: AtomicUsize,
    describe_calls: AtomicUsize,
    sql_calls: AtomicUsize,
    pre_dispatch_entries: AtomicUsize,
    explain_calls: AtomicUsize,
    tx_calls: AtomicUsize,
}

impl MockSession {
    fn with_engine(engine: DbEngine, database: &str, mysql_quote_mode: Option<MysqlQuoteMode>) -> Self {
        Self {
            engine,
            server_info: ServerInfo {
                version: match engine {
                    DbEngine::Postgres => "PostgreSQL 18.4".to_owned(),
                    DbEngine::Mysql => "MySQL 8.4.11".to_owned(),
                    DbEngine::Sqlite => "SQLite 3.49.1".to_owned(),
                },
                current_database: database.to_owned(),
                current_user: "troy_barnes".to_owned(),
            },
            mysql_quote_mode: Mutex::new(mysql_quote_mode),
            mysql_grid_quote_mode: Mutex::new(None),
            next_lease_mysql_mode: Mutex::new(None),
            postgres_session_mode: Mutex::new(
                (engine == DbEngine::Postgres).then(|| PostgresSessionMode::new(true)),
            ),
            next_lease_pg_mode: Mutex::new(None),
            disconnected: AtomicBool::new(false),
            half_open: AtomicBool::new(false),
            fail_next_sql: AtomicBool::new(false),
            fail_next_page: AtomicBool::new(false),
            disconnect_next_page: AtomicBool::new(false),
            fail_next_pre_dispatch: AtomicBool::new(false),
            fail_with_auth_on_disconnect: AtomicBool::new(false),
            ping_delay: Mutex::new(Duration::ZERO),
            pre_dispatch_gate: Mutex::new(None),
            sql_delay_once: Mutex::new(None),
            page_delay_once: Mutex::new(None),
            objects_delay_once: Mutex::new(None),
            columns_delay_once: Mutex::new(None),
            columns_override: Mutex::new(None),
            table_columns_override: Mutex::new(None),
            foreign_keys_override: Mutex::new(None),
            table_tx_support: Mutex::new(TableTransactionSupport::Supported),
            rows_override: Mutex::new(None),
            raw_rows_override: Mutex::new(None),
            page_override: Mutex::new(None),
            last_fk_lookup: Mutex::new(None),
            fk_peek_override: Mutex::new(None),
            last_page_requests: Mutex::new(Vec::new()),
            fail_next_staged_commit: Mutex::new(None),
            last_staged_batch: Mutex::new(None),
            cancelled_keys: Mutex::new(Vec::new()),
            executed_batches: Mutex::new(Vec::new()),
            ping_calls: AtomicUsize::new(0),
            page_calls: AtomicUsize::new(0),
            objects_calls: AtomicUsize::new(0),
            describe_calls: AtomicUsize::new(0),
            sql_calls: AtomicUsize::new(0),
            pre_dispatch_entries: AtomicUsize::new(0),
            explain_calls: AtomicUsize::new(0),
            tx_calls: AtomicUsize::new(0),
        }
    }

    fn set_disconnected(&self, value: bool) {
        self.disconnected.store(value, Ordering::Release);
    }

    fn set_half_open(&self, value: bool) {
        self.half_open.store(value, Ordering::Release);
    }

    fn set_fail_next_sql(&self, value: bool) {
        self.fail_next_sql.store(value, Ordering::Release);
    }

    fn set_fail_next_page(&self, value: bool) {
        self.fail_next_page.store(value, Ordering::Release);
    }

    fn set_disconnect_next_page(&self, value: bool) {
        self.disconnect_next_page.store(value, Ordering::Release);
    }

    fn set_mysql_grid_quote_mode(&self, mode: Option<MysqlQuoteMode>) {
        *self
            .mysql_grid_quote_mode
            .lock()
            .expect("mysql_grid_quote_mode lock") = mode;
    }

    fn set_fail_next_pre_dispatch(&self, value: bool) {
        self.fail_next_pre_dispatch.store(value, Ordering::Release);
    }

    fn set_fail_with_auth_on_disconnect(&self, value: bool) {
        self.fail_with_auth_on_disconnect.store(value, Ordering::Release);
    }

    fn set_ping_delay(&self, delay: Duration) {
        *self.ping_delay.lock().expect("ping_delay lock") = delay;
    }

    fn hold_next_pre_dispatch(&self) -> Arc<TestGate> {
        let gate = TestGate::new();
        *self.pre_dispatch_gate.lock().expect("pre_dispatch_gate lock") = Some(Arc::clone(&gate));
        gate
    }

    fn set_sql_delay_once(&self, delay: Duration) {
        *self.sql_delay_once.lock().expect("sql_delay_once lock") = Some(delay);
    }

    fn set_next_lease_mysql_mode(&self, mode: Option<MysqlQuoteMode>) {
        *self
            .next_lease_mysql_mode
            .lock()
            .expect("next_lease_mysql_mode lock") = Some(mode);
    }

    fn apply_lease_mysql_mode_override(&self) {
        if let Some(new_mode) = self
            .next_lease_mysql_mode
            .lock()
            .expect("next_lease_mysql_mode lock")
            .take()
        {
            *self.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = new_mode;
        }
    }

    fn normalize_pg_savepoint_ident(
        raw: &str,
        max_ident_bytes: usize,
        server_encoding: Option<tb_core::PostgresServerEncoding>,
    ) -> String {
        let limit = max_ident_bytes.max(1);
        let norm = match raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(quoted) => quoted.to_owned(),
            None => raw.to_ascii_lowercase(),
        };
        if norm.len() >= limit && norm.as_bytes()[..limit].is_ascii() {
            return norm[..limit].to_owned();
        }
        if norm.is_ascii() || server_encoding != Some(tb_core::PostgresServerEncoding::SingleByte) {
            let mut end = limit.min(norm.len());
            while end > 0 && !norm.is_char_boundary(end) {
                end -= 1;
            }
            norm[..end].to_owned()
        } else {
            norm.chars().take(limit).collect()
        }
    }

    fn parse_pg_rollback_to(
        clean_stmt: &str,
        max_ident_bytes: usize,
        server_encoding: Option<tb_core::PostgresServerEncoding>,
    ) -> Option<String> {
        let mut parts = clean_stmt.split_whitespace();
        let first = parts.next()?;
        if !first.eq_ignore_ascii_case("ROLLBACK") {
            return None;
        }
        let mut next = parts.next()?;
        if next.eq_ignore_ascii_case("WORK") || next.eq_ignore_ascii_case("TRANSACTION") {
            next = parts.next()?;
        }
        if !next.eq_ignore_ascii_case("TO") {
            return None;
        }
        let mut target = parts.next()?;
        if target.eq_ignore_ascii_case("SAVEPOINT") {
            target = parts.next()?;
        }
        Some(Self::normalize_pg_savepoint_ident(
            target,
            max_ident_bytes,
            server_encoding,
        ))
    }

    fn parse_pg_scs_mock_mutation(stmt_sql: &str) -> Option<(bool, bool)> {
        let upper = stmt_sql.to_ascii_uppercase();
        if upper.contains("CASE ") {
            return None;
        }
        let parse_val = |raw: &str| -> Option<bool> {
            let clean = raw
                .trim()
                .trim_end_matches([',', ')', ';'])
                .trim()
                .trim_matches('\'')
                .to_ascii_uppercase();
            match clean.as_str() {
                "OFF" | "0" | "FALSE" => Some(false),
                "ON" | "1" | "TRUE" => Some(true),
                _ => None,
            }
        };
        if let Some(pos) = upper.find("SET_CONFIG")
            && let Some(open) = upper[pos..].find('(')
            && let Some(close) = upper[pos + open + 1..].find(')')
        {
            let args: Vec<&str> = upper[pos + open + 1..pos + open + 1 + close]
                .split(',')
                .collect();
            if args.len() == 3
                && args[0].trim().trim_matches('\'') == "STANDARD_CONFORMING_STRINGS"
            {
                let val = parse_val(args[1])?;
                let is_local = parse_val(args[2])?;
                return Some((is_local, val));
            }
        }
        if let Some(pos) = upper.find("STANDARD_CONFORMING_STRINGS") {
            let is_local = upper[..pos].contains("LOCAL");
            let mut rest = upper[pos + "STANDARD_CONFORMING_STRINGS".len()..].trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                rest = after_eq.trim_start();
            } else {
                rest = rest.strip_prefix("TO")?.trim_start();
            }
            let val = parse_val(rest.split_whitespace().next().unwrap_or(rest))?;
            return Some((is_local, val));
        }
        None
    }

    fn set_postgres_session_mode(&self, val: Option<PostgresSessionMode>) {
        *self
            .postgres_session_mode
            .lock()
            .expect("postgres_session_mode lock") = val;
    }

    fn set_postgres_standard_conforming_strings(&self, val: Option<bool>) {
        let mut guard = self
            .postgres_session_mode
            .lock()
            .expect("postgres_session_mode lock");
        *guard = val.map(|b| match guard.clone() {
            Some(prev) => {
                let is_idle = prev.tx_state == Some(tb_core::PostgresTxState::Idle);
                PostgresSessionMode {
                    standard_conforming_strings: b,
                    session_standard_conforming_strings: Some(b),
                    pre_tx_standard_conforming_strings: if is_idle {
                        Some(b)
                    } else {
                        prev.pre_tx_standard_conforming_strings
                    },
                    ..prev
                }
            }
            None => PostgresSessionMode::new(b),
        });
    }

    fn set_next_lease_pg_scs(&self, val: Option<bool>) {
        let current = self
            .postgres_session_mode
            .lock()
            .expect("postgres_session_mode lock")
            .clone();
        let next = val.map(|b| match current {
            Some(prev) => {
                let is_idle = prev.tx_state == Some(tb_core::PostgresTxState::Idle);
                PostgresSessionMode {
                    standard_conforming_strings: b,
                    session_standard_conforming_strings: Some(b),
                    pre_tx_standard_conforming_strings: if is_idle {
                        Some(b)
                    } else {
                        prev.pre_tx_standard_conforming_strings
                    },
                    ..prev
                }
            }
            None => PostgresSessionMode::new(b),
        });
        *self
            .next_lease_pg_mode
            .lock()
            .expect("next_lease_pg_mode lock") = Some(next);
    }

    fn apply_lease_pg_scs_override(&self) {
        if let Some(new_mode) = self
            .next_lease_pg_mode
            .lock()
            .expect("next_lease_pg_mode lock")
            .take()
        {
            *self
                .postgres_session_mode
                .lock()
                .expect("postgres_session_mode lock") = new_mode;
        }
    }

    fn cancelled_keys(&self) -> Vec<u64> {
        self.cancelled_keys.lock().expect("cancelled_keys lock").clone()
    }

    fn check_transport(&self) -> Result<(), DbError> {
        if self.disconnected.load(Ordering::Acquire) || self.half_open.load(Ordering::Acquire) {
            if self.fail_with_auth_on_disconnect.load(Ordering::Acquire) {
                self.disconnected.store(true, Ordering::Release);
                return Err(DbError::AuthFailed("Access denied for user".to_owned()));
            }
            return Err(DbError::Disconnected);
        }
        Ok(())
    }
}

fn mock_columns_for(table: &str) -> Vec<ColumnMeta> {
    if table == "courses" {
        vec![
            ColumnMeta {
                name: "course_id".to_owned(),
                data_type: "integer".to_owned(),
                udt_name: "int4".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "title".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
        ]
    } else {
        vec![
            ColumnMeta {
                name: "student_id".to_owned(),
                data_type: "integer".to_owned(),
                udt_name: "int4".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "full_name".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
        ]
    }
}

impl DbSession for MockSession {
    fn engine(&self) -> DbEngine {
        self.engine
    }

    fn server_info(&self) -> &ServerInfo {
        &self.server_info
    }

    fn mysql_quote_mode(&self) -> Option<MysqlQuoteMode> {
        *self.mysql_quote_mode.lock().expect("mysql_quote_mode lock")
    }

    fn mysql_grid_quote_mode(&self) -> Option<MysqlQuoteMode> {
        self.mysql_grid_quote_mode
            .lock()
            .expect("mysql_grid_quote_mode lock")
            .or_else(|| self.mysql_quote_mode())
    }

    fn postgres_session_mode(&self) -> Option<PostgresSessionMode> {
        self.postgres_session_mode
            .lock()
            .expect("postgres_session_mode lock")
            .clone()
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    fn list_databases<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<(Vec<DatabaseInfo>, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.check_transport()?;
            Ok((
                vec![
                    DatabaseInfo {
                        name: "postgres".to_owned(),
                        owner: "troy_barnes".to_owned(),
                        size_bytes: Some(8_192),
                    },
                    DatabaseInfo {
                        name: "greendale_idp_dev".to_owned(),
                        owner: "troy_barnes".to_owned(),
                        size_bytes: Some(65_536),
                    },
                ],
                ExecutedSql {
                    sql: "SELECT datname FROM pg_database".to_owned(),
                    duration_ms: 1,
                    error: None,
                },
            ))
        })
    }

    fn list_schemas<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<(Vec<SchemaInfo>, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.check_transport()?;
            Ok((
                vec![
                    SchemaInfo {
                        name: "public".to_owned(),
                        is_system: false,
                    },
                    SchemaInfo {
                        name: "study_room".to_owned(),
                        is_system: false,
                    },
                ],
                ExecutedSql {
                    sql: "SELECT nspname FROM pg_namespace".to_owned(),
                    duration_ms: 1,
                    error: None,
                },
            ))
        })
    }

    fn list_objects<'life0, 'life1, 'async_trait>(
        &'life0 self,
        schema: &'life1 str,
    ) -> BoxFuture<'async_trait, Result<(Vec<DbObject>, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.check_transport()?;
            let delay = self
                .objects_delay_once
                .lock()
                .expect("objects_delay_once lock")
                .take();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            self.objects_calls.fetch_add(1, Ordering::AcqRel);
            let objects = if schema == "study_room" {
                vec![
                    DbObject {
                        schema: "study_room".to_owned(),
                        name: "courses".to_owned(),
                        kind: DbObjectKind::Table,
                        estimated_rows: Some(1),
                        total_bytes: Some(16_384),
                    },
                    DbObject {
                        schema: "study_room".to_owned(),
                        name: "students".to_owned(),
                        kind: DbObjectKind::Table,
                        estimated_rows: Some(2),
                        total_bytes: Some(32_768),
                    },
                ]
            } else {
                vec![DbObject {
                    schema: schema.to_owned(),
                    name: "campus_news".to_owned(),
                    kind: DbObjectKind::Table,
                    estimated_rows: Some(5),
                    total_bytes: Some(8_192),
                }]
            };
            Ok((
                objects,
                ExecutedSql {
                    sql: format!("SELECT relname FROM pg_class WHERE nspname = '{schema}'"),
                    duration_ms: 1,
                    error: None,
                },
            ))
        })
    }

    fn list_columns<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        schema: &'life1 str,
        object: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<(Vec<ColumnSummary>, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.check_transport()?;
            let delay = self
                .columns_delay_once
                .lock()
                .expect("columns_delay_once lock")
                .take();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let cols = if let Some(custom) =
                self.columns_override.lock().expect("columns_override lock").clone()
            {
                custom
            } else {
                mock_columns_for(object)
                    .into_iter()
                    .map(|c| ColumnSummary {
                        name: c.name,
                        data_type: c.data_type,
                        nullable: c.nullable,
                        is_primary_key: c.is_primary_key,
                    })
                    .collect()
            };
            Ok((
                cols,
                ExecutedSql {
                    sql: format!("SELECT attname FROM pg_attribute WHERE {schema}.{object}"),
                    duration_ms: 1,
                    error: None,
                },
            ))
        })
    }

    fn fetch_table_page<'life0, 'life1, 'async_trait>(
        &'life0 self,
        req: &'life1 PageRequest,
    ) -> BoxFuture<'async_trait, Result<(TablePage, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.page_calls.fetch_add(1, Ordering::AcqRel);
            self.last_page_requests
                .lock()
                .expect("last_page_requests lock")
                .push(req.clone());
            self.check_transport()?;
            if self.disconnect_next_page.swap(false, Ordering::AcqRel) {
                return Err(DbError::Disconnected);
            }
            if self.fail_next_page.swap(false, Ordering::AcqRel) {
                if self.engine == DbEngine::Postgres
                    && let Some(ref mut mode) = *self
                        .postgres_session_mode
                        .lock()
                        .expect("postgres_session_mode lock")
                    && mode.tx_state == Some(tb_core::PostgresTxState::InTransaction)
                {
                    mode.tx_state = Some(tb_core::PostgresTxState::Aborted);
                }
                return Err(DbError::InvalidInput("ERROR: division by zero".to_owned()));
            }
            let delay = self.page_delay_once.lock().expect("page_delay_once lock").take();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if let Some(page) = self.page_override.lock().expect("page_override lock").take() {
                let sql = format!("SELECT * FROM \"{}\".\"{}\"", req.schema, req.table);
                return Ok((
                    page,
                    vec![ExecutedSql {
                        sql,
                        duration_ms: 1,
                        error: None,
                    }],
                ));
            }
            let columns = self
                .table_columns_override
                .lock()
                .expect("table_columns_override lock")
                .clone()
                .unwrap_or_else(|| mock_columns_for(&req.table));
            let rows = if let Some(custom) =
                self.rows_override.lock().expect("rows_override lock").clone()
            {
                custom
            } else if req.table == "courses" {
                vec![vec![CellValue::Int(101), CellValue::Text("Spanish 101".to_owned())]]
            } else {
                vec![
                    vec![CellValue::Int(1), CellValue::Text("Troy Barnes".to_owned())],
                    vec![CellValue::Int(2), CellValue::Text("Abed Nadir".to_owned())],
                ]
            };
            let raw_rows = self
                .raw_rows_override
                .lock()
                .expect("raw_rows_override lock")
                .clone()
                .unwrap_or_default();
            let foreign_keys = self
                .foreign_keys_override
                .lock()
                .expect("foreign_keys_override lock")
                .clone()
                .unwrap_or_default();
            let transaction_support = self
                .table_tx_support
                .lock()
                .expect("table_tx_support lock")
                .clone();
            let len = rows.len() as i64;
            let sql = format!("SELECT * FROM \"{}\".\"{}\"", req.schema, req.table);
            Ok((
                TablePage {
                    columns,
                    foreign_keys,
                    rows,
                    raw_rows,
                    transaction_support,
                    offset: req.offset,
                    limit: req.limit,
                    total_rows_estimate: Some(len),
                    total_is_exact: true,
                    has_more: false,
                    elapsed_ms: 2,
                },
                vec![ExecutedSql {
                    sql,
                    duration_ms: 2,
                    error: None,
                }],
            ))
        })
    }

    fn describe_table<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        schema: &'life1 str,
        table: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<(TableStructure, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.describe_calls.fetch_add(1, Ordering::AcqRel);
            self.check_transport()?;
            let columns = self
                .table_columns_override
                .lock()
                .expect("table_columns_override lock")
                .clone()
                .unwrap_or_else(|| mock_columns_for(table));
            let foreign_keys = self
                .foreign_keys_override
                .lock()
                .expect("foreign_keys_override lock")
                .clone()
                .unwrap_or_default();
            let pk_col = columns[0].name.clone();
            Ok((
                TableStructure {
                    columns,
                    foreign_keys,
                    indexes: vec![IndexInfo {
                        name: format!("{table}_pkey"),
                        columns: vec![pk_col.clone()],
                        is_unique: true,
                        is_primary: true,
                        method: "btree".to_owned(),
                        size_bytes: Some(8_192),
                        definition: format!("CREATE UNIQUE INDEX {table}_pkey ON {schema}.{table} ({pk_col})"),
                    }],
                    stats: TableStats {
                        total_bytes: Some(16_384),
                        data_bytes: Some(8_192),
                        index_bytes: Some(8_192),
                        estimated_rows: Some(2),
                        comment: None,
                        ddl: format!("CREATE TABLE \"{schema}\".\"{table}\" ();"),
                        transaction_support: self
                            .table_tx_support
                            .lock()
                            .expect("table_tx_support lock")
                            .clone(),
                    },
                },
                vec![ExecutedSql {
                    sql: format!("DESCRIBE {schema}.{table}"),
                    duration_ms: 1,
                    error: None,
                }],
            ))
        })
    }

    fn execute_sql<'life0, 'life1, 'async_trait>(
        &'life0 self,
        statements: &'life1 [String],
        _row_limit: Option<usize>,
    ) -> BoxFuture<'async_trait, Result<(QueryBatchResult, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.sql_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_next_sql.swap(false, Ordering::AcqRel) {
                return Err(DbError::Disconnected);
            }
            self.check_transport()?;
            self.executed_batches
                .lock()
                .expect("executed_batches lock")
                .push(statements.to_vec());
            let mut results = Vec::new();
            let mut logs = Vec::new();
            for sql in statements {
                if sql.contains("/*UNKNOWN_MODE*/") {
                    *self.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = None;
                    return Err(DbError::Cancelled);
                }
                let deferred_commit_fail = sql.contains("/*DEFERRED_COMMIT_FAIL*/");
                let sql_stripped = if deferred_commit_fail {
                    sql.replace("/*DEFERRED_COMMIT_FAIL*/", "")
                } else {
                    sql.clone()
                };
                let clean_raw = sql_stripped.trim_end_matches(';').trim();
                let upper = sql_stripped.to_ascii_uppercase();
                let mut stmt_error: Option<String> = None;
                if self.engine == DbEngine::Mysql && upper.contains("SQL_MODE") {
                    let new_mode = if upper.contains("MSSQL") && upper.contains("NO_BACKSLASH_ESCAPES") {
                        MysqlQuoteMode::MSSQL_AND_NO_BACKSLASH
                    } else if upper.contains("MSSQL") {
                        MysqlQuoteMode::MSSQL
                    } else if upper.contains("NO_BACKSLASH_ESCAPES") {
                        MysqlQuoteMode::NO_BACKSLASH_ESCAPES
                    } else if upper.contains("ANSI_QUOTES") {
                        MysqlQuoteMode::ANSI_QUOTES
                    } else {
                        MysqlQuoteMode::DEFAULT
                    };
                    if upper.contains("GLOBAL") || upper.contains("PERSIST") {
                        *self
                            .mysql_grid_quote_mode
                            .lock()
                            .expect("mysql_grid_quote_mode lock") = Some(new_mode);
                    } else {
                        let mut grid_guard = self
                            .mysql_grid_quote_mode
                            .lock()
                            .expect("mysql_grid_quote_mode lock");
                        if grid_guard.is_none() {
                            *grid_guard = *self.mysql_quote_mode.lock().expect("mysql_quote_mode lock");
                        }
                        drop(grid_guard);
                        *self.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = Some(new_mode);
                    }
                }
                if self.engine == DbEngine::Postgres {
                    let mut guard = self
                        .postgres_session_mode
                        .lock()
                        .expect("postgres_session_mode lock");
                    if let Some(ref mut mode) = *guard {
                        let clean_upper = upper.trim_end_matches(';').trim();
                        let max_ident_bytes = mode.max_identifier_length;
                        if mode.tx_state == Some(tb_core::PostgresTxState::Aborted) {
                            if clean_upper == "COMMIT"
                                || clean_upper == "END"
                                || clean_upper == "ROLLBACK"
                                || clean_upper == "ABORT"
                            {
                                mode.tx_state = Some(tb_core::PostgresTxState::Idle);
                                mode.session_standard_conforming_strings =
                                    mode.pre_tx_standard_conforming_strings;
                                if let Some(pre) = mode.pre_tx_standard_conforming_strings {
                                    mode.standard_conforming_strings = pre;
                                }
                                mode.savepoints.clear();
                                mode.has_untracked_savepoints = false;
                                if deferred_commit_fail {
                                    stmt_error = Some(
                                        "ERROR: duplicate key value violates unique constraint (deferred)"
                                            .to_owned(),
                                    );
                                }
                            } else if let Some(sp_name) =
                                Self::parse_pg_rollback_to(
                                clean_raw,
                                max_ident_bytes,
                                mode.server_encoding,
                            )
                                && let Some(pos) =
                                    mode.savepoints.iter().rposition(|sp| sp.name == sp_name)
                            {
                                let saved = mode.savepoints[pos].clone();
                                if let Some(active) = saved.active_standard_conforming_strings {
                                    mode.standard_conforming_strings = active;
                                }
                                mode.session_standard_conforming_strings =
                                    saved.session_standard_conforming_strings;
                                mode.savepoints.truncate(pos + 1);
                                mode.tx_state = Some(tb_core::PostgresTxState::InTransaction);
                            } else {
                                stmt_error = Some(
                                    "ERROR: current transaction is aborted, commands ignored until end of transaction block"
                                        .to_owned(),
                                );
                            }
                        } else if clean_upper == "BEGIN"
                            || clean_upper.starts_with("START TRANSACTION")
                        {
                            if mode.tx_state == Some(tb_core::PostgresTxState::Idle) {
                                mode.tx_state = Some(tb_core::PostgresTxState::InTransaction);
                                mode.pre_tx_standard_conforming_strings =
                                    mode.session_standard_conforming_strings;
                                mode.savepoints.clear();
                                mode.has_untracked_savepoints = false;
                            }
                        } else if clean_upper == "COMMIT" || clean_upper == "END" {
                            if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction) {
                                mode.tx_state = Some(tb_core::PostgresTxState::Idle);
                                if deferred_commit_fail {
                                    mode.session_standard_conforming_strings =
                                        mode.pre_tx_standard_conforming_strings;
                                    if let Some(pre) = mode.pre_tx_standard_conforming_strings {
                                        mode.standard_conforming_strings = pre;
                                    }
                                    stmt_error = Some(
                                        "ERROR: duplicate key value violates unique constraint (deferred)"
                                            .to_owned(),
                                    );
                                } else {
                                    if let Some(sess) = mode.session_standard_conforming_strings {
                                        mode.standard_conforming_strings = sess;
                                    }
                                    mode.pre_tx_standard_conforming_strings =
                                        mode.session_standard_conforming_strings;
                                }
                                mode.savepoints.clear();
                                mode.has_untracked_savepoints = false;
                            }
                        } else if clean_upper == "ROLLBACK" || clean_upper == "ABORT" {
                            if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction) {
                                mode.tx_state = Some(tb_core::PostgresTxState::Idle);
                                mode.session_standard_conforming_strings =
                                    mode.pre_tx_standard_conforming_strings;
                                if let Some(pre) = mode.pre_tx_standard_conforming_strings {
                                    mode.standard_conforming_strings = pre;
                                }
                                mode.savepoints.clear();
                                mode.has_untracked_savepoints = false;
                            }
                        } else if clean_upper.starts_with("SAVEPOINT ") {
                            let sp_raw = clean_raw
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or_default();
                            if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction)
                                && !sp_raw.is_empty()
                            {
                                mode.savepoints.push(tb_core::PostgresSavepointMode {
                                    name: Self::normalize_pg_savepoint_ident(
                                        sp_raw,
                                        max_ident_bytes,
                                        mode.server_encoding,
                                    ),
                                    active_standard_conforming_strings: Some(
                                        mode.standard_conforming_strings,
                                    ),
                                    session_standard_conforming_strings: mode
                                        .session_standard_conforming_strings,
                                });
                            }
                        } else if clean_upper.starts_with("RELEASE ") {
                            let mut parts = clean_raw.split_whitespace();
                            let _ = parts.next();
                            let sp_raw = match parts.next() {
                                Some(w) if w.eq_ignore_ascii_case("SAVEPOINT") => parts.next(),
                                other => other,
                            };
                            if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction)
                                && let Some(sp_raw) = sp_raw
                            {
                                let name =
                                    Self::normalize_pg_savepoint_ident(
                                        sp_raw,
                                        max_ident_bytes,
                                        mode.server_encoding,
                                    );
                                if let Some(pos) =
                                    mode.savepoints.iter().rposition(|sp| sp.name == name)
                                {
                                    mode.savepoints.truncate(pos);
                                } else {
                                    mode.tx_state = Some(tb_core::PostgresTxState::Aborted);
                                    stmt_error =
                                        Some(format!("ERROR: savepoint \"{name}\" does not exist"));
                                }
                            }
                        } else if let Some(sp_name) =
                            Self::parse_pg_rollback_to(
                                clean_raw,
                                max_ident_bytes,
                                mode.server_encoding,
                            )
                        {
                            if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction) {
                                if let Some(pos) =
                                    mode.savepoints.iter().rposition(|sp| sp.name == sp_name)
                                {
                                    let saved = mode.savepoints[pos].clone();
                                    if let Some(active) = saved.active_standard_conforming_strings {
                                        mode.standard_conforming_strings = active;
                                    }
                                    mode.session_standard_conforming_strings =
                                        saved.session_standard_conforming_strings;
                                    mode.savepoints.truncate(pos + 1);
                                } else {
                                    mode.tx_state = Some(tb_core::PostgresTxState::Aborted);
                                    stmt_error = Some(format!(
                                        "ERROR: savepoint \"{sp_name}\" does not exist"
                                    ));
                                }
                            }
                        } else if clean_upper.starts_with("RESET ")
                            && clean_upper.contains("STANDARD_CONFORMING_STRINGS")
                        {
                            let restored = mode.reset_standard_conforming_strings.unwrap_or(true);
                            mode.standard_conforming_strings = restored;
                            mode.session_standard_conforming_strings = Some(restored);
                            if mode.tx_state == Some(tb_core::PostgresTxState::Idle) {
                                mode.pre_tx_standard_conforming_strings = Some(restored);
                            }
                        } else if let Some((is_local, v)) = Self::parse_pg_scs_mock_mutation(sql) {
                            if is_local {
                                if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction) {
                                    mode.standard_conforming_strings = v;
                                }
                            } else {
                                mode.standard_conforming_strings = v;
                                mode.session_standard_conforming_strings = Some(v);
                                if mode.tx_state == Some(tb_core::PostgresTxState::Idle) {
                                    mode.pre_tx_standard_conforming_strings = Some(v);
                                }
                            }
                        } else if clean_upper.contains("1/0")
                            && mode.tx_state == Some(tb_core::PostgresTxState::InTransaction)
                        {
                            mode.tx_state = Some(tb_core::PostgresTxState::Aborted);
                            stmt_error = Some("ERROR: division by zero".to_owned());
                        }
                    }
                }
                if let Some(err_msg) = stmt_error {
                    results.push(QueryStatementResult {
                        sql: sql.clone(),
                        has_result_set: false,
                        columns: Vec::new(),
                        rows: Vec::new(),
                        raw_rows: Vec::new(),
                        edit_target: None,
                        rows_affected: None,
                        truncated: false,
                        total_rows_seen: 0,
                        elapsed_ms: 1,
                        error: Some(err_msg.clone()),
                    });
                    logs.push(ExecutedSql {
                        sql: sql.clone(),
                        duration_ms: 1,
                        error: Some(err_msg),
                    });
                    break;
                }
                let is_select = sql.trim_start().to_ascii_uppercase().starts_with("SELECT");
                let (columns, rows, rows_affected) = if is_select {
                    (
                        vec![ColumnMeta {
                            name: "full_name".to_owned(),
                            data_type: "text".to_owned(),
                            udt_name: "text".to_owned(),
                            nullable: false,
                            default_expr: None,
                            is_primary_key: false,
                            is_unique: false,
                            comment: None,
                            foreign_key: None,
                        }],
                        vec![vec![CellValue::Text("Troy Barnes".to_owned())]],
                        None,
                    )
                } else {
                    (Vec::new(), Vec::new(), Some(1))
                };
                let has_result_set = !columns.is_empty();
                results.push(QueryStatementResult {
                    sql: sql.clone(),
                    has_result_set,
                    columns,
                    rows,
                    raw_rows: Vec::new(),
                    edit_target: None,
                    rows_affected,
                    truncated: false,
                    total_rows_seen: 1,
                    elapsed_ms: 1,
                    error: None,
                });
                logs.push(ExecutedSql {
                    sql: sql.clone(),
                    duration_ms: 1,
                    error: None,
                });
            }
            let delay = self.sql_delay_once.lock().expect("sql_delay_once lock").take();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            Ok((
                QueryBatchResult {
                    results,
                    total_elapsed_ms: 1,
                    cancelled: false,
                },
                logs,
            ))
        })
    }

    fn execute_sql_cancellable<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        statements: &'life1 [String],
        row_limit: Option<usize>,
        _cancel_key: u64,
        cancel_flag: Option<&'life2 AtomicBool>,
    ) -> BoxFuture<'async_trait, Result<(QueryBatchResult, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.pre_dispatch_entries.fetch_add(1, Ordering::AcqRel);
            let gate = self.pre_dispatch_gate.lock().expect("pre_dispatch_gate lock").take();
            if let Some(gate) = gate {
                gate.wait().await;
            }
            if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
                return Err(DbError::Cancelled);
            }
            if self.fail_next_pre_dispatch.swap(false, Ordering::AcqRel) {
                self.disconnected.store(true, Ordering::Release);
                return Err(DbError::DisconnectedBeforeDispatch(Box::new(DbError::Disconnected)));
            }
            self.execute_sql(statements, row_limit).await
        })
    }

    fn execute_sql_cancellable_checked<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        statements: &'life1 [String],
        row_limit: Option<usize>,
        cancel_key: u64,
        cancel_flag: Option<&'life2 AtomicBool>,
        expected_sql_mode: SqlSessionMode,
    ) -> BoxFuture<'async_trait, Result<(QueryBatchResult, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.apply_lease_mysql_mode_override();
            self.apply_lease_pg_scs_override();
            match self.engine {
                DbEngine::Mysql => {
                    let live_mode = self.mysql_quote_mode();
                    if live_mode != expected_sql_mode.mysql {
                        return Err(DbError::MysqlModeMismatch);
                    }
                    if let Err(msg) = tb_core::validate_mysql_single_statement_batch(statements, live_mode) {
                        return Err(DbError::InvalidInput(msg));
                    }
                }
                DbEngine::Postgres => {
                    if let Some(ref expected_pg) = expected_sql_mode.postgres {
                        if self.postgres_session_mode().as_ref() != Some(expected_pg) {
                            return Err(DbError::PostgresStringModeMismatch);
                        }
                        if let Some(first_stmt) = statements
                            .iter()
                            .map(|s| tb_core::trim_sql_whitespace_for_engine(DbEngine::Postgres, s))
                            .find(|s| !s.is_empty())
                            && tb_core::postgres_slice_has_multiple_statements(
                                first_stmt,
                                expected_pg.standard_conforming_strings,
                            )
                        {
                            return Err(DbError::InvalidInput(
                                "PostgreSQL statement contains multiple semicolon-separated statements; split statements before executing"
                                    .to_owned(),
                            ));
                        }
                    }
                }
                DbEngine::Sqlite => {}
            }
            self.execute_sql_cancellable(statements, row_limit, cancel_key, cancel_flag)
                .await
        })
    }

    fn execute_transaction<'life0, 'life1, 'async_trait>(
        &'life0 self,
        statements: &'life1 [String],
    ) -> BoxFuture<'async_trait, Result<(TransactionOutcome, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.tx_calls.fetch_add(1, Ordering::AcqRel);
            self.check_transport()?;
            if self.engine == DbEngine::Postgres
                && let Some(ref mut mode) = *self
                    .postgres_session_mode
                    .lock()
                    .expect("postgres_session_mode lock")
            {
                mode.tx_state = Some(tb_core::PostgresTxState::Idle);
                if let Some(sess) = mode.session_standard_conforming_strings {
                    mode.standard_conforming_strings = sess;
                }
                mode.pre_tx_standard_conforming_strings =
                    mode.session_standard_conforming_strings;
                mode.savepoints.clear();
                mode.has_untracked_savepoints = false;
            }
            let logs = statements
                .iter()
                .map(|sql| ExecutedSql {
                    sql: sql.clone(),
                    duration_ms: 1,
                    error: None,
                })
                .collect();
            Ok((
                TransactionOutcome {
                    statements_executed: statements.len(),
                    total_rows_affected: statements.len() as u64,
                    elapsed_ms: 2,
                },
                logs,
            ))
        })
    }

    fn execute_staged_mutations<'life0, 'life1, 'async_trait>(
        &'life0 self,
        batch: &'life1 StagedCommitBatch,
    ) -> BoxFuture<'async_trait, Result<(TransactionOutcome, Vec<ExecutedSql>), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            *self
                .last_staged_batch
                .lock()
                .expect("last_staged_batch lock") = Some(batch.clone());
            self.tx_calls.fetch_add(1, Ordering::AcqRel);
            self.check_transport()?;
            if let Some(err) = self
                .fail_next_staged_commit
                .lock()
                .expect("fail_next_staged_commit lock")
                .take()
            {
                return Err(err);
            }
            if self.engine == DbEngine::Mysql {
                let support = self
                    .table_tx_support
                    .lock()
                    .expect("table_tx_support lock")
                    .clone();
                match &support {
                    TableTransactionSupport::Supported => {}
                    TableTransactionSupport::Unsupported { engine } => {
                        let message = format!("non-transactional engine '{engine}'");
                        return Err(DbError::NonTransactionalTable { support, message });
                    }
                    TableTransactionSupport::Unknown => {
                        return Err(DbError::NonTransactionalTable {
                            support,
                            message: "unverified transactional storage engine".to_owned(),
                        });
                    }
                }
            }
            let stmts = batch
                .render_sql(self.engine)
                .map_err(|e| DbError::InvalidInput(e.to_string()))?;
            let logs = stmts
                .iter()
                .map(|sql| ExecutedSql {
                    sql: sql.clone(),
                    duration_ms: 1,
                    error: None,
                })
                .collect();
            Ok((
                TransactionOutcome {
                    statements_executed: batch.mutations.len(),
                    total_rows_affected: batch.mutations.len() as u64,
                    elapsed_ms: 2,
                },
                logs,
            ))
        })
    }

    fn explain_sql<'life0, 'life1, 'async_trait>(
        &'life0 self,
        statement: &'life1 str,
        analyze: bool,
    ) -> BoxFuture<'async_trait, Result<(ExplainPlan, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.explain_calls.fetch_add(1, Ordering::AcqRel);
            self.check_transport()?;
            if self.engine == DbEngine::Postgres {
                if analyze {
                    let mut guard = self
                        .postgres_session_mode
                        .lock()
                        .expect("postgres_session_mode lock");
                    if let Some(ref mut mode) = *guard {
                        if mode.tx_state == Some(tb_core::PostgresTxState::Aborted) {
                            return Err(DbError::InvalidInput(
                                "current transaction is aborted, commands ignored until end of transaction block"
                                    .to_owned(),
                            ));
                        }
                        if let Some((is_local, v)) = Self::parse_pg_scs_mock_mutation(statement) {
                            if is_local {
                                if mode.tx_state == Some(tb_core::PostgresTxState::InTransaction) {
                                    mode.standard_conforming_strings = v;
                                }
                            } else {
                                mode.standard_conforming_strings = v;
                                mode.session_standard_conforming_strings = Some(v);
                                if mode.tx_state == Some(tb_core::PostgresTxState::Idle) {
                                    mode.pre_tx_standard_conforming_strings = Some(v);
                                }
                            }
                        }
                    }
                }
                let plan = ExplainPlan::parse_json(
                    statement.to_owned(),
                    analyze,
                    r#"[{"Plan": {"Node Type": "Result", "Startup Cost": 0.0, "Total Cost": 0.01, "Plan Rows": 1, "Plan Width": 4}}]"#,
                )
                .map_err(|e| DbError::InvalidInput(e.to_string()))?;
                return Ok((
                    plan,
                    ExecutedSql {
                        sql: tb_core::build_explain_sql(statement, analyze),
                        duration_ms: 1,
                        error: None,
                    },
                ));
            }
            Err(DbError::InvalidInput(format!("unused mock explain for {statement}")))
        })
    }

    fn explain_sql_checked<'life0, 'life1, 'async_trait>(
        &'life0 self,
        statement: &'life1 str,
        analyze: bool,
        expected_sql_mode: SqlSessionMode,
    ) -> BoxFuture<'async_trait, Result<(ExplainPlan, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.apply_lease_mysql_mode_override();
            self.apply_lease_pg_scs_override();
            match self.engine {
                DbEngine::Mysql => {
                    let live_mode = self.mysql_quote_mode();
                    if live_mode != expected_sql_mode.mysql {
                        return Err(DbError::MysqlModeMismatch);
                    }
                    if tb_core::mysql_slice_has_multiple_statements(
                        tb_core::trim_sql_whitespace_for_engine(DbEngine::Mysql, statement),
                        live_mode,
                    ) {
                        return Err(DbError::InvalidInput(
                            "cannot EXPLAIN a MySQL slice containing multiple statements; select or split a single statement"
                                .to_owned(),
                        ));
                    }
                }
                DbEngine::Postgres => {
                    if let Some(ref expected_pg) = expected_sql_mode.postgres {
                        if self.postgres_session_mode().as_ref() != Some(expected_pg) {
                            return Err(DbError::PostgresStringModeMismatch);
                        }
                        if tb_core::postgres_slice_has_multiple_statements(
                            tb_core::trim_sql_whitespace_for_engine(DbEngine::Postgres, statement),
                            expected_pg.standard_conforming_strings,
                        ) {
                            return Err(DbError::InvalidInput(
                                "cannot EXPLAIN a PostgreSQL slice containing multiple statements; select or split a single statement"
                                    .to_owned(),
                            ));
                        }
                    }
                }
                DbEngine::Sqlite => {}
            }
            self.explain_sql(statement, analyze).await
        })
    }

    fn fetch_fk_row<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        fk: &'life1 ForeignKeyRef,
        components: &'life2 [FkLookupComponent],
    ) -> BoxFuture<'async_trait, Result<(FkPeekRow, ExecutedSql), DbError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.check_transport()?;
            *self.last_fk_lookup.lock().expect("last_fk_lookup lock") = Some((fk.clone(), components.to_vec()));
            if let Some((columns, row)) = self.fk_peek_override.lock().expect("fk_peek_override lock").clone() {
                let lookup_display = format_fk_lookup_display(components);
                return Ok((
                    FkPeekRow {
                        fk: fk.clone(),
                        lookup_display,
                        columns,
                        row,
                        elapsed_ms: 1,
                    },
                    ExecutedSql {
                        sql: format!("SELECT * FROM \"{}\".\"{}\"", fk.target_schema, fk.target_table),
                        duration_ms: 1,
                        error: None,
                    },
                ));
            }
            Err(DbError::InvalidInput(format!("unused mock fk {}", fk.constraint_name)))
        })
    }

    fn cancel_running_query<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFuture<'async_trait, Result<(), DbError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { Ok(()) })
    }

    fn cancel_query_by_key<'life0, 'async_trait>(
        &'life0 self,
        cancel_key: u64,
    ) -> BoxFuture<'async_trait, Result<(), DbError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.cancelled_keys.lock().expect("cancelled_keys lock").push(cancel_key);
            Ok(())
        })
    }

    fn ping<'life0, 'async_trait>(&'life0 self) -> BoxFuture<'async_trait, Result<(), DbError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let delay = *self.ping_delay.lock().expect("ping_delay lock");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.ping_calls.fetch_add(1, Ordering::AcqRel);
            self.check_transport()
        })
    }
}

struct MockCluster {
    connect_calls: Mutex<Vec<(Option<String>, Option<String>)>>,
    connect_hosts: Mutex<Vec<String>>,
    fail_connect: Mutex<Option<DbError>>,
    expected_password: Mutex<Option<String>>,
    mysql_quote_mode: Mutex<Option<MysqlQuoteMode>>,
    sessions: Mutex<Vec<Arc<MockSession>>>,
    connect_delay: Duration,
    connect_started: AtomicUsize,
    connect_gate: Mutex<Option<Arc<TestGate>>>,
}

impl MockCluster {
    fn new(connect_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            connect_calls: Mutex::new(Vec::new()),
            connect_hosts: Mutex::new(Vec::new()),
            fail_connect: Mutex::new(None),
            expected_password: Mutex::new(None),
            mysql_quote_mode: Mutex::new(None),
            sessions: Mutex::new(Vec::new()),
            connect_delay,
            connect_started: AtomicUsize::new(0),
            connect_gate: Mutex::new(None),
        })
    }

    fn hold_next_connect(&self) -> Arc<TestGate> {
        let gate = TestGate::new();
        *self.connect_gate.lock().expect("connect_gate lock") = Some(Arc::clone(&gate));
        gate
    }

    fn connector(self: &Arc<Self>) -> SessionConnector {
        let cluster = Arc::clone(self);
        Arc::new(move |profile, password, database| {
            let cluster = Arc::clone(&cluster);
            let engine = profile.engine;
            let host = profile.host.clone();
            Box::pin(async move {
                cluster.connect_started.fetch_add(1, Ordering::AcqRel);
                let gate = cluster.connect_gate.lock().expect("connect_gate lock").take();
                if let Some(gate) = gate {
                    gate.wait().await;
                }
                if !cluster.connect_delay.is_zero() {
                    tokio::time::sleep(cluster.connect_delay).await;
                }
                cluster
                    .connect_calls
                    .lock()
                    .expect("connect_calls lock")
                    .push((password.clone(), database.clone()));
                cluster
                    .connect_hosts
                    .lock()
                    .expect("connect_hosts lock")
                    .push(host);

                if let Some(err) = cluster.fail_connect.lock().expect("fail_connect lock").clone() {
                    return Err(err);
                }
                if let Some(expected) = cluster
                    .expected_password
                    .lock()
                    .expect("expected_password lock")
                    .clone()
                    && password.as_deref() != Some(expected.as_str())
                {
                    return Err(DbError::AuthFailed("password authentication failed".to_owned()));
                }

                let db_name = database.unwrap_or_else(|| "postgres".to_owned());
                let mysql_mode = *cluster
                    .mysql_quote_mode
                    .lock()
                    .expect("mysql_quote_mode lock");
                let sess = Arc::new(MockSession::with_engine(engine, &db_name, mysql_mode));
                cluster.sessions.lock().expect("sessions lock").push(Arc::clone(&sess));
                Ok((
                    sess as Arc<dyn DbSession>,
                    vec![ExecutedSql {
                        sql: "SELECT version(), current_database(), current_user".to_owned(),
                        duration_ms: 1,
                        error: None,
                    }],
                ))
            })
        })
    }

    fn connect_count(&self) -> usize {
        self.connect_calls.lock().expect("connect_calls lock").len()
    }

    fn connect_calls(&self) -> Vec<(Option<String>, Option<String>)> {
        self.connect_calls.lock().expect("connect_calls lock").clone()
    }

    fn connect_hosts(&self) -> Vec<String> {
        self.connect_hosts.lock().expect("connect_hosts lock").clone()
    }

    fn latest_session(&self) -> Arc<MockSession> {
        Arc::clone(
            self.sessions
                .lock()
                .expect("sessions lock")
                .last()
                .expect("at least one mock session"),
        )
    }

    fn set_fail_connect(&self, err: Option<DbError>) {
        *self.fail_connect.lock().expect("fail_connect lock") = err;
    }

    fn set_expected_password(&self, pw: Option<&str>) {
        *self.expected_password.lock().expect("expected_password lock") = pw.map(str::to_owned);
    }
}

fn worker_runtime(cluster: &Arc<MockCluster>) -> Runtime<AppState> {
    let mut store = sample_store_data();
    store.connections.retain(|c| c.name == "greendale_local");
    store.connections[0].database = None;
    let mut state = AppState::init_in_memory(store);
    state.appearance = ColorScheme::Dark;
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn mock worker"));
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt
}

fn poll_until(
    rt: &mut Runtime<AppState>,
    timeout: Duration,
    mut pred: impl FnMut(&mut Runtime<AppState>) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        rt.frame(0.02);
        if pred(rt) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async UI condition"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn connect_select_db_schema_and_students(rt: &mut Runtime<AppState>) {
    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    poll_until(rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
        })
    });

    rt.update(|s, _| s.select_schema("study_room".to_owned()));
    poll_until(rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| {
                c.active_schema.as_deref() == Some("study_room")
                    && c.objects.iter().any(|o| o.name == "students")
            })
    });

    let (sx, sy) = rt
        .find("sidebar/obj/study_room.students")
        .expect("students sidebar item");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    poll_until(rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| t.object_name == "students" && t.page.is_some() && t.structure.is_some())
    });
}

fn explain_first_statement(rt: &mut Runtime<AppState>, sql: &str) {
    rt.update(|s, _| {
        let editor = s.active_query_editor_mut();
        *editor = rune::TextEdit::new(sql);
        editor.anchor = 0;
        editor.focus = 0;
        assert!(s.run_active_query_explain(false));
    });
    poll_until(rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.explain_loading && q.explain_plan.is_some())
    });
    settle_frames(rt);
}

#[test]
fn analyze_uses_the_displayed_plan_after_moving_the_caret_or_replacing_sql() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);
    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| {
        s.active_session_mut().expect("session").profile.safety = SafetyPolicy::ConfirmWrites;
        s.open_new_query_tab(tx);
    });
    let select = "SELECT full_name FROM study_room.students";
    let update = "UPDATE study_room.students SET full_name = 'Abed Nadir' WHERE student_id = 2";
    explain_first_statement(&mut rt, &format!("{select}; {update}"));
    assert!(has_text(&rt, "greendale_local / greendale_idp_dev"));
    assert!(has_text(&rt, select));
    rt.update(|s, _| {
        let editor = s.active_query_editor_mut();
        editor.anchor = editor.text.len() - 1;
        editor.focus = editor.anchor;
    });
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Analyze this statement");
    assert!(matches!(rt.state.overlay, OverlayState::None));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab)
            .and_then(|q| q.explain_plan.as_ref()).is_some_and(|p| p.analyzed && p.sql == select)
    });

    explain_first_statement(&mut rt, update);
    rt.update(|s, _| *s.active_query_editor_mut() = rune::TextEdit::new(select));
    settle_frames(&mut rt);
    assert!(has_text(&rt, update));
    click_button_by_label(&mut rt, "Analyze this statement");
    settle_frames(&mut rt);
    let OverlayState::SafetyConfirm(modal) = &rt.state.overlay else {
        panic!("expected write confirmation for the displayed UPDATE");
    };
    assert_eq!(modal.statements[0].sql, tb_core::build_explain_sql(update, true));
    assert!(has_text(&rt, "1 statement to run · 1 write shown"));
    rt.update(|s, _| {
        let session = s.active_session_mut().expect("session");
        session.pending_db_switch_req = Some(session.latest_req_id);
        s.confirm_safety_modal();
    });
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.message.contains("run Explain again")));
    assert_eq!(cluster.latest_session().explain_calls.load(Ordering::Acquire), 3);
    settle_frames(&mut rt);
    assert!(rt.find("explain-analyze-btn").is_none());
}

#[test]
fn analyze_requires_a_fresh_explain_after_switching_database() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-explain-plan");
    settle_frames(&mut rt);
    assert!(rt.find("explain-analyze-btn").is_some());
    rt.update(|s, tx| s.select_database("study_groups_dev".to_owned(), tx));
    settle_frames(&mut rt);
    assert!(rt.find("explain-pane-root").is_some());
    assert!(rt.find("explain-analyze-btn").is_none());
    rt.update(|s, _| assert!(s.run_active_query_explain(true)));
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.message.contains("run Explain again")));
}

#[test]
fn idle_disconnect_silently_reconnects_in_background_on_table_click() {
    let cluster = MockCluster::new(Duration::from_millis(25));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let connects_before = cluster.connect_count();

    cluster.latest_session().set_disconnected(true);

    let (cx, cy) = rt
        .find("sidebar/obj/study_room.courses")
        .expect("courses sidebar item");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        assert!(
            rt.find("stage-disconnected").is_none(),
            "stage-disconnected must never flash during silent reconnect"
        );
        let sess = rt.state.active_session().expect("session");
        assert!(sess.status.as_connected().is_some());
        sess.active_table_tab()
            .is_some_and(|t| t.object_name == "courses" && t.page.is_some() && t.structure.is_some())
    });

    assert_eq!(cluster.connect_count(), connects_before + 1);
    assert_eq!(
        cluster.connect_calls().last().and_then(|(_, db)| db.as_deref()),
        Some("greendale_idp_dev")
    );

    let sess = rt.state.active_session().expect("session");
    assert!(!sess.console_entries.iter().any(|entry| {
        entry
            .error
            .as_deref()
            .is_some_and(|err| err.contains("database session is disconnected"))
    }));
}

#[test]
fn half_open_disconnect_silently_reconnects_for_reads_sql_and_staged_commit() {
    let cluster = MockCluster::new(Duration::from_millis(20));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);

    let mut connects = cluster.connect_count();
    let stale_read = cluster.latest_session();
    stale_read.set_half_open(true);
    let (cx, cy) = rt
        .find("sidebar/obj/study_room.courses")
        .expect("courses sidebar item");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| t.object_name == "courses" && t.page.is_some() && t.structure.is_some())
    });
    assert_eq!(cluster.connect_count(), connects + 1);
    connects = cluster.connect_count();

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.1);
    cluster.latest_session().set_half_open(true);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT full_name FROM study_room.students;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && !q.results.is_empty())
    });
    assert_eq!(cluster.connect_count(), connects + 1);
    let qtab = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab");
    assert!(qtab.batch_error.is_none());
    assert_eq!(qtab.results[0].statement.rows.len(), 1);
    connects = cluster.connect_count();

    let students_tab_id = rt
        .state
        .active_session()
        .expect("session")
        .tabs
        .iter()
        .find(|t| t.schema_and_name() == Some(("study_room", "students")))
        .expect("students tab")
        .id;
    rt.update(|s, tx| s.activate_tab(students_tab_id, tx));
    rt.frame(0.1);
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx));
    });
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("Troy 'T-Bone' Barnes".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    let stale_tx_sess = cluster.latest_session();
    stale_tx_sess.set_half_open(true);
    rt.update(|s, _| s.commit_staged_changes());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| !t.committing && !t.staged.has_changes() && !t.page_loading)
    });
    assert_eq!(cluster.connect_count(), connects + 1);
    assert!(stale_tx_sess.ping_calls.load(Ordering::Acquire) >= 1);
    assert_eq!(stale_tx_sess.tx_calls.load(Ordering::Acquire), 0);
    assert_eq!(cluster.latest_session().tx_calls.load(Ordering::Acquire), 1);
    connects = cluster.connect_count();

    let query_tab_id = rt
        .state
        .active_session()
        .expect("session")
        .tabs
        .iter()
        .find(|t| t.as_query().is_some())
        .expect("query tab")
        .id;
    rt.update(|s, tx| s.activate_tab(query_tab_id, tx));
    rt.frame(0.1);
    let stale_write_sess = cluster.latest_session();
    stale_write_sess.set_half_open(true);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("UPDATE study_room.students SET full_name = 'Troy' WHERE student_id = 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| r.statement.rows_affected == Some(1)))
    });
    assert_eq!(cluster.connect_count(), connects + 1);
    assert!(stale_write_sess.ping_calls.load(Ordering::Acquire) >= 1);
    assert_eq!(stale_write_sess.sql_calls.load(Ordering::Acquire), 0);
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 1);
}

#[test]
fn failed_silent_reconnect_and_manual_reconnect_restores_database_schema_and_tab() {
    let cluster = MockCluster::new(Duration::from_millis(25));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let connects_before = cluster.connect_count();

    cluster.latest_session().set_disconnected(true);
    cluster.set_fail_connect(Some(DbError::ConnectionFailed("Connection refused".to_owned())));

    let (cx, cy) = rt
        .find("sidebar/obj/study_room.courses")
        .expect("courses sidebar item");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.find("stage-disconnected").is_some()
            && rt
                .state
                .active_session()
                .is_some_and(|s| matches!(s.status, ConnectionState::Disconnected { .. }))
    });

    assert_eq!(cluster.connect_count(), connects_before + 1);
    match &rt.state.active_session().expect("session").status {
        ConnectionState::Disconnected { reason: Some(reason) } => {
            assert!(reason.contains("Connection refused"), "unexpected reason: {reason}");
        }
        other => panic!("expected Disconnected with Connection refused, got {other:?}"),
    }

    cluster.set_fail_connect(None);
    let stage_rect = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some("stage-disconnected"))
        .expect("stage-disconnected")
        .rect;
    let reconnect_btn = rt
        .elements()
        .into_iter()
        .find(|el| {
            !el.exiting
                && !el.inert
                && el.role == "button"
                && el.label.as_deref() == Some("Reconnect")
                && el.rect[0] >= stage_rect[0]
                && el.rect[1] >= stage_rect[1]
                && el.rect[0] + el.rect[2] <= stage_rect[0] + stage_rect[2]
                && el.rect[1] + el.rect[3] <= stage_rect[1] + stage_rect[3]
        })
        .expect("Reconnect button inside stage-disconnected");
    rt.pointer_down(
        reconnect_btn.rect[0] + reconnect_btn.rect[2] * 0.5,
        reconnect_btn.rect[1] + reconnect_btn.rect[3] * 0.5,
    );
    rt.pointer_up(
        reconnect_btn.rect[0] + reconnect_btn.rect[2] * 0.5,
        reconnect_btn.rect[1] + reconnect_btn.rect[3] * 0.5,
    );

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        assert!(rt.find("stage-no-db").is_none(), "must never return to Open Database screen");
        let sess = rt.state.active_session().expect("session");
        sess.status.as_connected().is_some()
            && sess
                .active_table_tab()
                .is_some_and(|t| t.object_name == "courses" && t.page.is_some() && t.structure.is_some())
    });

    let sess = rt.state.active_session().expect("session");
    let connected = sess.status.as_connected().expect("connected");
    assert_eq!(connected.active_database.as_deref(), Some("greendale_idp_dev"));
    assert_eq!(connected.active_schema.as_deref(), Some("study_room"));
    assert_eq!(
        connected.selected_object,
        Some(("study_room".to_owned(), "courses".to_owned()))
    );
    assert!(
        sess.tabs
            .iter()
            .any(|t| t.schema_and_name() == Some(("study_room", "students"))),
        "previous students tab must remain open"
    );
}

#[test]
fn explicit_disconnect_stays_disconnected_and_reconnect_restores_context() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let connects_before = cluster.connect_count();

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Disconnect, tx));
    });
    rt.frame(0.2);
    assert!(rt.find("stage-disconnected").is_some());

    rt.update(|s, _| s.reload_active_tab());
    std::thread::sleep(Duration::from_millis(50));
    rt.frame(0.1);
    assert_eq!(cluster.connect_count(), connects_before);
    assert!(rt.find("stage-disconnected").is_some());

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        assert!(rt.find("stage-no-db").is_none());
        let sess = rt.state.active_session().expect("session");
        sess.status.as_connected().is_some()
            && sess
                .active_table_tab()
                .is_some_and(|t| t.object_name == "students" && t.page.is_some() && t.structure.is_some())
    });

    let connected = rt
        .state
        .active_session()
        .expect("session")
        .status
        .as_connected()
        .expect("connected");
    assert_eq!(connected.active_database.as_deref(), Some("greendale_idp_dev"));
    assert_eq!(connected.active_schema.as_deref(), Some("study_room"));
}

#[test]
fn ask_every_time_password_prompt_reconnects_in_place_preserving_context() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    cluster.set_expected_password(Some("dean_pelton_secret"));
    let mut rt = worker_runtime(&cluster);
    rt.update(|s, _| {
        s.connections[0].password_mode = PasswordMode::AskEveryTime;
    });
    rt.frame(0.0);

    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::PasswordPrompt(_)));

    rt.key(KeyEvent::from(Key::Text("dean_pelton_secret".to_owned())));
    rt.frame(0.0);
    rt.update(|s, tx| s.submit_password_prompt(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
        })
    });
    rt.update(|s, _| s.select_schema("study_room".to_owned()));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| {
                c.active_schema.as_deref() == Some("study_room")
                    && c.objects.iter().any(|o| o.name == "students")
            })
    });
    let (sx, sy) = rt
        .find("sidebar/obj/study_room.students")
        .expect("students sidebar item");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| t.page.is_some() && t.structure.is_some())
    });

    let original_sid = rt.state.active_session().expect("session").id;

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Disconnect, tx));
    });
    rt.frame(0.1);
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    rt.frame(0.1);
    match &rt.state.overlay {
        OverlayState::PasswordPrompt(prompt) => {
            assert_eq!(prompt.session_id, Some(original_sid));
            assert_eq!(prompt.database_override.as_deref(), Some("greendale_idp_dev"));
            assert_eq!(prompt.preferred_schema.as_deref(), Some("study_room"));
        }
        other => panic!("expected PasswordPrompt overlay, got {other:?}"),
    }

    rt.key(KeyEvent::from(Key::Text("dean_pelton_secret".to_owned())));
    rt.frame(0.0);
    rt.update(|s, tx| s.submit_password_prompt(tx));

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
            && rt
                .state
                .active_session()
                .and_then(|s| s.active_table_tab())
                .is_some_and(|t| t.page.is_some() && t.structure.is_some())
    });

    let sess = rt.state.active_session().expect("session");
    assert_eq!(sess.id, original_sid);
    let connected = sess.status.as_connected().expect("connected");
    assert_eq!(connected.active_database.as_deref(), Some("greendale_idp_dev"));
    assert_eq!(connected.active_schema.as_deref(), Some("study_room"));
    assert_eq!(
        sess.active_table_tab().map(|t| t.object_name.as_str()),
        Some("students")
    );
}

#[test]
fn superseded_write_does_not_execute_on_switched_database_or_disconnect_it() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let db_a_sess = cluster.latest_session();
    db_a_sess.set_ping_delay(Duration::from_millis(120));
    db_a_sess.set_half_open(true);

    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("UPDATE study_room.students SET full_name = 'Troy' WHERE student_id = 1;");
        assert!(s.run_active_query(true));
    });
    std::thread::sleep(Duration::from_millis(20));
    rt.frame(0.02);

    rt.update(|s, tx| s.select_database("postgres".to_owned(), tx));

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("postgres"))
                && s.active_query_tab().is_some_and(|q| !q.running)
        })
    });

    let settle_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_until {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(rt.find("stage-disconnected").is_none());
    let sess = rt.state.active_session().expect("session");
    let connected = sess.status.as_connected().expect("postgres stays connected");
    assert_eq!(connected.active_database.as_deref(), Some("postgres"));
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 0);
}

#[test]
fn mid_flight_sql_does_not_replay_and_cancel_during_reconnect_skips_dispatch() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let seq_sess = cluster.latest_session();
    seq_sess.set_fail_next_sql(true);
    let connects_before = cluster.connect_count();

    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT nextval('study_room.students_id_seq');");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.find("stage-disconnected").is_some()
            && rt
                .state
                .active_session()
                .and_then(|s| s.active_query_tab())
                .is_some_and(|q| !q.running)
    });
    assert_eq!(cluster.connect_count(), connects_before);
    assert_eq!(seq_sess.sql_calls.load(Ordering::Acquire), 1);

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    cluster.latest_session().set_disconnected(true);
    let connects_started = cluster.connect_started.load(Ordering::Acquire);
    let reconnect_gate = cluster.hold_next_connect();
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 42;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        cluster.connect_started.load(Ordering::Acquire) > connects_started
    });

    rt.update(|s, _| {
        assert!(s.cancel_active_query());
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.batch_cancelled)
    });
    reconnect_gate.release();

    let settle_until = Instant::now() + Duration::from_millis(160);
    while Instant::now() < settle_until {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 0);

    let connects_before_c = cluster.connect_count();
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        cluster.connect_count() == connects_before_c + 1
            && rt
                .state
                .active_session()
                .and_then(|s| s.status.as_connected())
                .is_some()
    });

    let active_sess = cluster.latest_session();
    let connects_before_c_query = cluster.connect_count();
    let pre_gate = active_sess.hold_next_pre_dispatch();
    let mut cancelled_req_id = None;
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 99;");
        assert!(s.run_active_query(true));
        cancelled_req_id = s
            .active_session()
            .and_then(|sess| sess.active_query_tab())
            .and_then(|qt| qt.active_req_id)
            .map(tb_core::RequestId::get);
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        active_sess.pre_dispatch_entries.load(Ordering::Acquire) == 1
    });

    rt.update(|s, _| {
        assert!(s.cancel_active_query());
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        !active_sess.cancelled_keys().is_empty()
    });
    pre_gate.release();
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.batch_cancelled)
    });

    let settle_part_c = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_part_c {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(cluster.connect_count(), connects_before_c_query);
    assert_eq!(active_sess.pre_dispatch_entries.load(Ordering::Acquire), 1);
    assert_eq!(active_sess.sql_calls.load(Ordering::Acquire), 0);
    assert_eq!(
        active_sess.cancelled_keys(),
        vec![cancelled_req_id.expect("active_req_id")]
    );
}

#[test]
fn mysql_pool_replacement_auth_failure_prompts_ask_every_time() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    cluster.set_expected_password(Some("old_secret"));
    let mut rt = worker_runtime(&cluster);
    rt.update(|s, _| {
        s.connections[0].password_mode = PasswordMode::AskEveryTime;
    });
    rt.frame(0.0);

    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("old_secret".to_owned())));
    rt.frame(0.0);
    rt.update(|s, tx| s.submit_password_prompt(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
        })
    });
    rt.update(|s, _| s.select_schema("study_room".to_owned()));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| {
                c.active_schema.as_deref() == Some("study_room")
                    && c.objects.iter().any(|o| o.name == "students")
            })
    });
    let (sx, sy) = rt
        .find("sidebar/obj/study_room.students")
        .expect("students sidebar item");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| t.page.is_some() && t.structure.is_some())
    });

    let original_sid = rt.state.active_session().expect("session").id;

    cluster.set_expected_password(Some("new_secret"));
    let stale_sess = cluster.latest_session();
    stale_sess.set_half_open(true);
    stale_sess.set_fail_with_auth_on_disconnect(true);

    let (cx, cy) = rt
        .find("sidebar/obj/study_room.courses")
        .expect("courses sidebar item");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(rt.state.overlay, OverlayState::PasswordPrompt(_))
    });
    match &rt.state.overlay {
        OverlayState::PasswordPrompt(prompt) => {
            assert_eq!(prompt.session_id, Some(original_sid));
            assert_eq!(prompt.database_override.as_deref(), Some("greendale_idp_dev"));
            assert_eq!(prompt.preferred_schema.as_deref(), Some("study_room"));
            assert!(prompt.error.is_some());
        }
        other => panic!("expected PasswordPrompt overlay, got {other:?}"),
    }

    rt.key(KeyEvent::from(Key::Text("new_secret".to_owned())));
    rt.frame(0.0);
    rt.update(|s, tx| s.submit_password_prompt(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
            && rt
                .state
                .active_session()
                .and_then(|s| s.active_table_tab())
                .is_some_and(|t| t.object_name == "courses" && t.page.is_some() && t.structure.is_some())
    });
}

#[test]
fn reconnect_preserves_none_selected_object_after_schema_switch() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, _| s.select_schema("public".to_owned()));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| c.active_schema.as_deref() == Some("public") && c.selected_object.is_none())
    });

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Disconnect, tx));
    });
    rt.frame(0.1);
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    let connected = rt
        .state
        .active_session()
        .expect("session")
        .status
        .as_connected()
        .expect("connected");
    assert_eq!(connected.active_schema.as_deref(), Some("public"));
    assert_eq!(connected.selected_object, None);
}

#[test]
fn disconnect_and_manual_reconnect_ignores_stale_query_from_reused_slot() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let stale_sess = cluster.latest_session();
    stale_sess.set_ping_delay(Duration::from_millis(120));
    stale_sess.set_half_open(true);

    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("UPDATE study_room.students SET full_name = 'Troy' WHERE student_id = 1;");
        assert!(s.run_active_query(true));
    });
    std::thread::sleep(Duration::from_millis(20));
    rt.frame(0.02);

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Disconnect, tx));
    });
    std::thread::sleep(Duration::from_millis(20));
    rt.frame(0.02);
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
            && rt
                .state
                .active_session()
                .and_then(|s| s.active_query_tab())
                .is_some_and(|q| !q.running)
    });

    let settle_until = Instant::now() + Duration::from_millis(160);
    while Instant::now() < settle_until {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(rt.find("stage-disconnected").is_none());
    let sess = rt.state.active_session().expect("session");
    assert!(sess.status.as_connected().is_some());
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 0);
}

#[test]
fn pre_dispatch_disconnect_reconnects_write_once_and_failed_db_switch_keeps_prior_db() {
    let cluster = MockCluster::new(Duration::from_millis(10));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let before_s5 = cluster.connect_count();
    let pre_drop_sess = cluster.latest_session();
    pre_drop_sess.set_fail_next_pre_dispatch(true);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("UPDATE study_room.students SET full_name = 'Abed' WHERE student_id = 2;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| r.statement.rows_affected == Some(1)))
    });
    assert!(rt.find("stage-disconnected").is_none());
    assert_eq!(cluster.connect_count(), before_s5 + 1);
    assert_eq!(pre_drop_sess.sql_calls.load(Ordering::Acquire), 0);
    assert_eq!(cluster.latest_session().sql_calls.load(Ordering::Acquire), 1);

    cluster.set_fail_connect(Some(DbError::ConnectionFailed("permission denied".to_owned())));
    rt.update(|s, tx| s.select_database("postgres".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|s| s.pending_db_switch_req.is_none())
    });
    {
        let sess = rt.state.active_session().expect("session");
        let connected = sess.status.as_connected().expect("still connected");
        assert_eq!(connected.active_database.as_deref(), Some("greendale_idp_dev"));
    }

    cluster.set_fail_connect(None);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT full_name FROM study_room.students;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| !r.statement.rows.is_empty()))
    });

    explain_first_statement(&mut rt, "UPDATE study_room.students SET full_name = 'Annie' WHERE student_id = 2;");
    let db_a = cluster.latest_session();
    db_a.set_ping_delay(Duration::from_millis(120));
    db_a.set_half_open(true);
    rt.update(|s, _| assert!(s.run_active_query_explain(true)));
    std::thread::sleep(Duration::from_millis(20));
    rt.frame(0.02);

    rt.update(|s, tx| s.select_database("postgres".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("postgres"))
                && s.active_query_tab().is_some_and(|q| !q.explain_loading)
        })
    });

    let settle_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_until {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rt.find("stage-disconnected").is_none());
    assert_eq!(cluster.latest_session().explain_calls.load(Ordering::Acquire), 0);
}

#[test]
fn cancel_after_database_switch_targets_executing_session_only() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let sess_a = cluster.latest_session();
    let pre_gate = sess_a.hold_next_pre_dispatch();
    let mut query_req_id = None;
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
        query_req_id = s
            .active_session()
            .and_then(|sess| sess.active_query_tab())
            .and_then(|qt| qt.active_req_id)
            .map(tb_core::RequestId::get);
    });
    let query_req_id = query_req_id.expect("query_req_id");
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        sess_a.pre_dispatch_entries.load(Ordering::Acquire) == 1
    });

    rt.update(|s, tx| s.select_database("postgres".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("postgres"))
        })
    });
    let sess_b = cluster.latest_session();
    assert!(!Arc::ptr_eq(&sess_a, &sess_b));

    rt.update(|s, _| {
        assert!(s.cancel_active_query());
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        !sess_a.cancelled_keys().is_empty()
    });
    pre_gate.release();
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.batch_cancelled)
    });

    let settle_until = Instant::now() + Duration::from_millis(120);
    while Instant::now() < settle_until {
        rt.frame(0.02);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sess_a.cancelled_keys(), vec![query_req_id]);
    assert!(sess_b.cancelled_keys().is_empty());
}

#[test]
fn select_schema_during_database_switch_does_not_drop_switch() {
    let cluster = MockCluster::new(Duration::from_millis(120));
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| {
        s.select_database("greendale_idp_dev".to_owned(), tx);
        assert!(
            s.active_session()
                .is_some_and(|sess| sess.pending_db_switch_req.is_some())
        );
        s.select_schema("public".to_owned());
    });

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
        })
    });

    let db_b_sess = cluster.latest_session();
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| !r.statement.rows.is_empty()))
    });

    assert_eq!(db_b_sess.sql_calls.load(Ordering::Acquire), 1);
    assert!(rt.find("stage-disconnected").is_none());
}

#[test]
fn queued_db_b_success_preserved_when_db_c_fails() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while cluster.connect_count() < 2 {
        assert!(Instant::now() < wait_deadline, "timed out waiting for DB B connect");
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(25));

    cluster.set_fail_connect(Some(DbError::ConnectionFailed("db C denied".to_owned())));
    rt.update(|s, tx| s.select_database("study_room_c".to_owned(), tx));

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|s| s.pending_db_switch_req.is_none())
    });
    assert_eq!(
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .and_then(|c| c.active_database.as_deref()),
        Some("greendale_idp_dev")
    );

    cluster.set_fail_connect(None);
    let db_b_sess = cluster.latest_session();
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| !r.statement.rows.is_empty()))
    });
    assert_eq!(db_b_sess.sql_calls.load(Ordering::Acquire), 1);
    assert!(rt.find("stage-disconnected").is_none());
}

#[test]
fn background_disconnect_of_db_a_does_not_drop_in_flight_switch_to_db_b() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    let conn_id = rt.state.connections[0].id;
    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let sess_a = cluster.latest_session();
    sess_a.set_fail_next_sql(true);

    let db_b_gate = cluster.hold_next_connect();
    rt.update(|s, tx| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
        s.select_database("greendale_idp_dev".to_owned(), tx);
    });

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.find("stage-disconnected").is_some()
            && rt
                .state
                .active_session()
                .is_some_and(|s| s.pending_db_switch_req.is_some())
    });
    db_b_gate.release();

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|s| {
            s.pending_db_switch_req.is_none()
                && s.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
        })
    });
    assert!(rt.find("stage-disconnected").is_none());

    let db_b_sess = cluster.latest_session();
    assert!(!Arc::ptr_eq(&sess_a, &db_b_sess));
    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .and_then(|sess| sess.active_query_tab_mut())
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|q| !q.running && q.results.first().is_some_and(|r| !r.statement.rows.is_empty()))
    });
    assert_eq!(db_b_sess.sql_calls.load(Ordering::Acquire), 1);
    assert!(rt.find("stage-disconnected").is_none());
}

fn element_rect(rt: &Runtime<AppState>, key: &str) -> [f32; 4] {
    rt.elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("missing element {key}"))
        .rect
}

fn visible_console_sql(rt: &Runtime<AppState>) -> (usize, [f32; 4]) {
    let scroll_rect = element_rect(rt, "console-scroll");
    let visible = rt
        .elements()
        .into_iter()
        .filter(|el| {
            el.key
                .as_deref()
                .is_some_and(|k| k.starts_with("console/entry/") && k.ends_with("/sql"))
        })
        .find(|el| {
            let cy = el.rect[1] + el.rect[3] * 0.5;
            el.rect[2] > 20.0
                && cy >= scroll_rect[1] + 2.0
                && cy <= scroll_rect[1] + scroll_rect[3] - 2.0
        })
        .expect("visible console sql element");
    let idx = visible
        .key
        .as_deref()
        .expect("sql key")
        .strip_prefix("console/entry/")
        .and_then(|s| s.strip_suffix("/sql"))
        .and_then(|n| n.parse().ok())
        .expect("entry index");
    (idx, visible.rect)
}

fn drag_select_sql_line(rt: &mut Runtime<AppState>, rect: [f32; 4]) {
    let y = rect[1] + (rect[3] * 0.5).min(8.0);
    let x_start = rect[0] + 4.0;
    let x_end = (rect[0] + rect[2] - 4.0).min(x_start + 180.0);
    rt.pointer_down(x_start, y);
    rt.pointer_move(x_end, y);
    rt.pointer_up(x_end, y);
    rt.frame(0.0);
}

#[test]
fn console_log_pane_resizes_clamps_cancels_and_resets_on_double_click() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-connected-dark");
    rt.frame(0.0);

    let initial_rect = element_rect(&rt, "workspace-console");
    assert_eq!(initial_rect[3], CONSOLE_DEFAULT_HEIGHT);

    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_move(hx, hy - 100.0);
    rt.pointer_up(hx, hy - 100.0);
    rt.frame(0.0);
    assert_eq!(element_rect(&rt, "workspace-console")[3], 284.0);
    assert_eq!(
        rt.state.active_session().expect("session").console_height,
        284.0
    );

    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_move(hx, hy + 400.0);
    rt.pointer_up(hx, hy + 400.0);
    rt.frame(0.0);
    assert_eq!(element_rect(&rt, "workspace-console")[3], CONSOLE_MIN_HEIGHT);
    assert_eq!(
        rt.state.active_session().expect("session").console_height,
        CONSOLE_MIN_HEIGHT
    );

    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_move(hx, hy - 1000.0);
    rt.pointer_up(hx, hy - 1000.0);
    rt.frame(0.0);
    let main_h = element_rect(&rt, "workspace-main-inner")[3];
    let max_h = SessionState::console_max_height(main_h);
    let clamped_console_h = element_rect(&rt, "workspace-console")[3];
    assert_eq!(clamped_console_h, max_h);
    assert!(main_h - clamped_console_h >= CONSOLE_MIN_STAGE_HEIGHT);

    let saved_h = rt.state.active_session().expect("session").console_height;
    rt.set_viewport((1280.0, 560.0), 1.0);
    rt.frame(0.0);
    rt.frame(0.0);
    assert!(element_rect(&rt, "workspace-console")[3] < saved_h);
    assert_eq!(rt.state.active_session().expect("session").console_height, saved_h);

    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_move(hx, hy + 40.0);
    rt.frame(0.0);
    assert_ne!(
        rt.state.active_session().expect("session").console_height,
        saved_h
    );
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").console_height, saved_h);

    rt.set_viewport((1280.0, 800.0), 1.0);
    rt.frame(0.0);
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").console_height, saved_h);
    assert_eq!(element_rect(&rt, "workspace-console")[3], saved_h);

    rt.set_viewport((1280.0, 560.0), 1.0);
    settle_frames(&mut rt);
    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_up(hx, hy);
    rt.frame(0.05);
    rt.pointer_down(hx, hy);
    rt.pointer_up(hx, hy);
    rt.frame(0.0);
    assert_eq!(
        rt.state.active_session().expect("session").console_height,
        CONSOLE_DEFAULT_HEIGHT
    );
    assert!(MenuContext::from_state(&rt.state).console_open);
    assert_eq!(
        element_rect(&rt, "workspace-console")[3],
        rt.state.active_session().expect("session").clamped_console_height(element_rect(&rt, "workspace-main-inner")[3])
    );
}

#[test]
fn console_log_max_resize_preserves_sql_workbench_results_viewport() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    rt.frame(0.0);

    let tab_id = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("active tab")
        .get();
    let (hx, hy) = rt.find("console-resize-handle").expect("console resize handle");
    rt.pointer_down(hx, hy);
    rt.pointer_move(hx, hy - 1000.0);
    rt.pointer_up(hx, hy - 1000.0);
    rt.frame(0.0);
    rt.frame(0.0);

    let console_rect = element_rect(&rt, "workspace-console");
    let split_rect = element_rect(&rt, "sql-split-handle");
    let results_header_rect = element_rect(&rt, "query-results-header");
    let results_pane_rect = element_rect(&rt, &format!("query-results-pane-{tab_id}"));

    assert!(split_rect[1] + split_rect[3] <= console_rect[1]);
    assert!(results_header_rect[1] + results_header_rect[3] <= console_rect[1]);
    assert!(results_pane_rect[1] + results_pane_rect[3] <= console_rect[1]);
    assert!(results_pane_rect[3] - results_header_rect[3] >= 80.0);
}

#[test]
fn console_log_text_can_be_selected_and_copied_without_hijacking_inputs() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);

    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut() {
            sess.console_entries.push(ConsoleLogEntry {
                timestamp: "2026-11-26 15:34:31.042".to_owned(),
                sql: "SELECT * FROM greendale_missing;".to_owned(),
                duration_ms: 2,
                error: Some("ERROR: relation \"greendale_missing\" does not exist".to_owned()),
            });
        }
    });
    rt.frame(0.0);

    let (visible_entry_idx, visible_sql_rect) = visible_console_sql(&rt);
    let expected_entry_sql = rt
        .state
        .active_session()
        .expect("session")
        .console_entries[visible_entry_idx]
        .sql
        .clone();

    drag_select_sql_line(&mut rt, visible_sql_rect);
    assert!(rt.selection().is_some());

    let cmd_mods = Mods {
        cmd: true,
        ..Default::default()
    };
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    let dragged_copy = clipboard.text().expect("copied selection");
    assert!(!dragged_copy.is_empty());
    assert!(
        expected_entry_sql.contains(dragged_copy.as_str()),
        "expected {:?} inside {expected_entry_sql:?}",
        dragged_copy.as_str()
    );

    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    let all_copied = clipboard.text().expect("copied all console entries");
    let entries = &rt.state.active_session().expect("session").console_entries;
    let first_meta = format!("-- {} ({} ms)", entries[0].timestamp, entries[0].duration_ms);
    let second_meta = format!("-- {} ({} ms)", entries[1].timestamp, entries[1].duration_ms);
    assert!(all_copied.contains(&first_meta), "missing first meta in {all_copied:?}");
    assert!(all_copied.contains(&entries[0].sql), "missing first sql in {all_copied:?}");
    assert!(
        all_copied.contains(&format!("\n\n{second_meta}")),
        "missing blank-line separator before second entry in {all_copied:?}"
    );
    assert!(
        all_copied.contains("ERROR: relation \"greendale_missing\" does not exist"),
        "missing error text in {all_copied:?}"
    );

    let (fx, fy) = rt.find("table-filter-input").expect("filter input");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("gpa > 3.0".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    assert_eq!(clipboard.text().as_deref().map(String::as_str), Some("gpa > 3.0"));

    let (after_idx, visible_sql_rect) = visible_console_sql(&rt);
    let after_expected_sql = rt
        .state
        .active_session()
        .expect("session")
        .console_entries[after_idx]
        .sql
        .clone();
    drag_select_sql_line(&mut rt, visible_sql_rect);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: cmd_mods,
    });
    rt.frame(0.0);
    let after_focus_copy = clipboard.text().expect("copied console selection after input focus");
    assert_ne!(after_focus_copy.as_str(), "gpa > 3.0");
    assert!(!after_focus_copy.is_empty());
    assert!(
        after_expected_sql.contains(after_focus_copy.as_str()),
        "expected {:?} inside {after_expected_sql:?}",
        after_focus_copy.as_str()
    );
}

#[test]
fn settings_history_toggle_persists_pauses_recording_and_omits_raw_errors() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let settings_path = dir.path().join("settings.json");

    let sqlite_profile = ConnectionProfile::new_sqlite("greendale_sqlite", ":memory:");
    let conn_id = sqlite_profile.id;
    let store = StoreData {
        connections: vec![sqlite_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    state.store_path = dir.path().join("connections.json");
    state.settings_path = settings_path.clone();
    state.persist_enabled = true;
    state.appearance = ColorScheme::Dark;

    let sqlite_connector: SessionConnector = Arc::new(|profile, password, db_override| {
        let profile = profile.clone();
        let password = password.clone();
        let db_override = db_override.clone();
        Box::pin(async move { connect_session(&profile, password.as_deref(), db_override.as_deref()).await })
    });
    state.worker = Some(WorkerBridge::spawn_with_connector(sqlite_connector).expect("spawn sqlite worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, _| s.open_settings());
    rt.frame(0.1);
    assert!(rt.find("settings-history-card").is_some());
    assert!(has_text(&rt, "HISTORY"));
    assert!(has_text(&rt, "Record query history"));
    assert!(rt.state.record_query_history);

    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(!rt.state.record_query_history);

    let persisted_off = SettingsStore::at(settings_path.clone())
        .load()
        .expect("load settings with history disabled");
    assert!(!persisted_off.record_query_history);

    let (done_x, done_y) = rt.find("settings-done-btn").expect("settings done button");
    rt.pointer_down(done_x, done_y);
    rt.pointer_up(done_x, done_y);
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.update(|s, tx| {
        if let Some(sess) = s.active_session_mut() {
            sess.sidebar_tab = SidebarTab::History;
        }
        s.open_new_query_tab(tx);
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "Query history recording is paused in Settings."));
    assert!(has_text(&rt, "History Off"));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SELECT 1 AS troy_barnes;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| !t.running)
    });
    let session = rt.state.active_session().expect("session");
    assert!(session.query_history.is_empty(), "history must stay empty while paused");
    assert_eq!(
        session.active_query_tab().expect("query tab").results[0].statement.rows[0][0],
        CellValue::Int(1)
    );

    let session_id = session.id;
    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut() {
            sess.query_history.push(tb_core::QueryHistoryEntry {
                id: -999,
                connection_id: Some(conn_id),
                connection_name: "sentinel".to_owned(),
                database_name: None,
                sql: "SELECT 0".to_owned(),
                executed_at: chrono::Utc::now(),
                duration_ms: 0,
                rows_count: None,
                error: None,
            });
        }
        if let Some(worker) = &s.worker {
            worker.send(WorkerCmd::LoadQueryLibrary {
                session_id,
                connection_id: conn_id,
            });
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|s| s.query_history.iter().all(|h| h.id != -999))
    });
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .query_history
            .is_empty()
    );

    rt.update(|s, _| s.open_settings());
    rt.frame(0.1);
    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(rt.state.record_query_history);
    assert!(
        SettingsStore::at(settings_path.clone())
            .load()
            .expect("reload enabled settings")
            .record_query_history
    );
    let (done_x, done_y) = rt.find("settings-done-btn").expect("settings done button");
    rt.pointer_down(done_x, done_y);
    rt.pointer_up(done_x, done_y);
    rt.frame(0.1);

    let tab1_id = rt
        .state
        .active_session()
        .and_then(|s| s.active_tab)
        .expect("tab 1 active");
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    let tab2_id = rt
        .state
        .active_session()
        .and_then(|s| s.active_tab)
        .expect("tab 2 active");
    assert_ne!(tab1_id, tab2_id);

    rt.update(|s, _| {
        s.active_session_mut().expect("session").active_tab = Some(tab1_id);
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History On"));
    let (ht_x, ht_y) = rt
        .find("query-history-toggle-btn")
        .expect("tab 1 history toggle button");
    rt.pointer_down(ht_x, ht_y);
    rt.pointer_up(ht_x, ht_y);
    rt.frame(0.05);
    assert!(has_text(&rt, "History Off"));
    assert!(rt.state.record_query_history);
    assert!(
        SettingsStore::at(settings_path)
            .load()
            .expect("global setting unchanged")
            .record_query_history
    );

    rt.update(|s, _| {
        s.active_session_mut().expect("session").active_tab = Some(tab2_id);
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History On"));
    let (ht2_x, ht2_y) = rt
        .find("query-history-toggle-btn")
        .expect("tab 2 history toggle button");
    rt.pointer_down(ht2_x, ht2_y);
    rt.pointer_up(ht2_x, ht2_y);
    rt.frame(0.05);
    assert!(has_text(&rt, "History Off"));
    rt.pointer_down(ht2_x, ht2_y);
    rt.pointer_up(ht2_x, ht2_y);
    rt.frame(0.05);
    assert!(has_text(&rt, "History On"));

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.active_tab = Some(tab1_id);
        let tab1 = sess.active_query_tab_mut().expect("tab 1");
        tab1.editor = rune::TextEdit::new("SELECT 10 AS troy;");
        assert!(s.run_active_query(true));
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History Off"));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| !t.running)
    });
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .query_history
            .is_empty(),
        "tab 1 override off must not record queries even after tab 2 toggled on"
    );

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.active_tab = Some(tab2_id);
        let tab2 = sess.active_query_tab_mut().expect("tab 2");
        tab2.editor = rune::TextEdit::new("SELECT 20 AS abed;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| !t.running)
    });
    assert_eq!(rt.state.active_session().expect("session").query_history.len(), 1);
    assert_eq!(
        rt.state.active_session().expect("session").query_history[0].sql,
        "SELECT 20 AS abed;"
    );

    for cred_sql in [
        "PRAGMA key = 'greendale-top-secret';",
        "PRAGMA [key] = 'greendale-bracket';",
        "PRAGMA main.'rekey' = 'greendale-quoted';",
    ] {
        rt.update(|s, _| {
            let tab = s
                .active_session_mut()
                .expect("session")
                .active_query_tab_mut()
                .expect("query tab");
            tab.editor = rune::TextEdit::new(cred_sql);
        });
        rt.frame(0.05);
        assert!(
            has_text(&rt, "History Skipped"),
            "expected History Skipped label for {cred_sql}"
        );
        assert!(
            !has_text(&rt, "History On"),
            "must not show History On for credential query {cred_sql}"
        );
        rt.update(|s, _| {
            assert!(s.run_active_query(true));
        });
        poll_until(&mut rt, Duration::from_secs(3), |rt| {
            rt.state
                .active_session()
                .and_then(|s| s.active_query_tab())
                .is_some_and(|t| !t.running)
        });
        assert_eq!(
            rt.state.active_session().expect("session").query_history.len(),
            1,
            "credential-setting SQL must not be recorded in query history: {cred_sql}"
        );
    }

    let mixed_sql = "SELECT 1;\nPRAGMA [key] = 'greendale-placeholder';";
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(mixed_sql);
        tab.editor.anchor = 0;
        tab.editor.focus = 0;
    });
    rt.frame(0.05);
    assert!(
        has_text(&rt, "History: Current Only"),
        "expected History: Current Only when Run Current persists but Run All skips"
    );
    assert!(!has_text(&rt, "History On"));

    let pragma_pos = mixed_sql.find("PRAGMA").expect("find PRAGMA");
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor.anchor = pragma_pos;
        tab.editor.focus = pragma_pos;
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History Skipped"));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SELECT * FROM greendale_secret_salaries;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| !t.running)
    });

    let session = rt.state.active_session().expect("session");
    let raw_err = session
        .active_query_tab()
        .expect("query tab")
        .results[0]
        .statement
        .error
        .as_deref()
        .expect("live query error shown");
    assert!(
        raw_err.contains("greendale_secret_salaries"),
        "expected backend detail in live error, got {raw_err:?}"
    );
    assert_eq!(session.query_history.len(), 2);
    assert_eq!(session.query_history[0].error.as_deref(), Some("Query failed"));

    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut() {
            sess.query_history.clear();
        }
        if let Some(worker) = &s.worker {
            worker.send(WorkerCmd::LoadQueryLibrary {
                session_id,
                connection_id: conn_id,
            });
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|s| !s.query_history.is_empty())
    });
    let reloaded_history = &rt.state.active_session().expect("session").query_history;
    assert_eq!(reloaded_history.len(), 2);
    assert_eq!(reloaded_history[1].sql, "SELECT 20 AS abed;");
    let stored_err = reloaded_history[0].error.as_deref().expect("stored failure flag");
    assert_eq!(stored_err, "Query failed");
    assert!(!stored_err.contains("greendale_secret_salaries"));
    assert!(!stored_err.contains("no such table"));

    let blocked_settings_path = dir.path().join("blocked_settings_dir");
    std::fs::create_dir_all(&blocked_settings_path).expect("create blocking directory");
    rt.update(|s, _| {
        s.settings_path = blocked_settings_path;
        s.open_settings();
    });
    rt.frame(0.1);
    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(!rt.state.record_query_history);
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("Failed to save settings")),
        "expected error toast on failed settings save"
    );
    assert!(rt.find("settings-save-error").is_some(), "expected settings modal save error");

    rt.update(|s, _| {
        s.settings_path = dir.path().join("recovered_settings.json");
    });
    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch on retry");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(rt.state.record_query_history);
    assert!(rt.state.settings_save_error.is_none());
    assert!(rt.state.status_notice.is_none(), "recovery save must clear settings failure toast");
    assert!(rt.find("settings-save-error").is_none());

    rt.update(|s, _| {
        s.settings_path = blocked_settings_path_recovery_check(dir.path());
    });
    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch for fail");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(rt.state.settings_save_error.is_some());

    rt.update(|s, _| {
        s.settings_path = dir.path().join("recovered_settings_2.json");
        s.set_notice("Unrelated Greendale notice", false);
    });
    let (sw_x, sw_y) = rt
        .find("settings-record-history-switch")
        .expect("record query history switch for unrelated notice");
    rt.pointer_down(sw_x, sw_y);
    rt.pointer_up(sw_x, sw_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state.has_pending_settings_save()
    });
    rt.frame(0.1);
    assert!(rt.state.settings_save_error.is_none());
    assert_eq!(
        rt.state.status_notice.as_ref().map(|n| n.message.as_str()),
        Some("Unrelated Greendale notice")
    );
}

fn blocked_settings_path_recovery_check(root: &std::path::Path) -> std::path::PathBuf {
    let p = root.join("blocked_settings_dir_2");
    std::fs::create_dir_all(&p).expect("create second blocking directory");
    p
}

#[test]
fn mysql_no_backslash_escapes_run_current_uses_live_session_mode() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") =
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let sql = "SELECT 'Troy\\'; SELECT 2; -- '";
    let caret = 18;
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(sql);
        tab.editor.anchor = caret;
        tab.editor.focus = caret;
    });
    rt.frame(0.05);

    let (btn_x, btn_y) = rt.find("query-run-cur-btn").expect("Run Current button");
    rt.pointer_down(btn_x, btn_y);
    rt.pointer_up(btn_x, btn_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
            && cluster
                .sessions
                .lock()
                .expect("sessions lock")
                .first()
                .is_some_and(|s| s.sql_calls.load(Ordering::Acquire) == 1)
    });

    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        let batches = sessions[0].executed_batches.lock().expect("executed_batches lock");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0], vec!["SELECT 2".to_owned()]);
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SET SESSION sql_mode = ''");
        tab.editor.anchor = 0;
        tab.editor.focus = 0;
    });
    rt.frame(0.05);
    let (btn_x, btn_y) = rt.find("query-run-cur-btn").expect("Run Current button");
    rt.pointer_down(btn_x, btn_y);
    rt.pointer_up(btn_x, btn_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
            && cluster
                .sessions
                .lock()
                .expect("sessions lock")
                .first()
                .is_some_and(|s| s.sql_calls.load(Ordering::Acquire) == 2)
    });
    assert_eq!(
        rt.state.active_session().and_then(|s| s.mysql_quote_mode()),
        Some(MysqlQuoteMode::DEFAULT)
    );
    assert_eq!(
        rt.state.active_session().and_then(|s| s.mysql_grid_quote_mode()),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SET GLOBAL sql_mode = ''");
        tab.editor.anchor = 0;
        tab.editor.focus = 0;
    });
    rt.frame(0.05);
    let (btn_x, btn_y) = rt.find("query-run-cur-btn").expect("Run Current button");
    rt.pointer_down(btn_x, btn_y);
    rt.pointer_up(btn_x, btn_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(|s| s.mysql_grid_quote_mode())
            == Some(MysqlQuoteMode::DEFAULT)
    });
    assert_eq!(
        rt.state.active_session().and_then(|s| s.mysql_quote_mode()),
        Some(MysqlQuoteMode::DEFAULT)
    );

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(sql);
        tab.editor.anchor = caret;
        tab.editor.focus = caret;
    });
    rt.frame(0.05);
    let (btn_x, btn_y) = rt.find("query-run-cur-btn").expect("Run Current button");
    rt.pointer_down(btn_x, btn_y);
    rt.pointer_up(btn_x, btn_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
            && cluster
                .sessions
                .lock()
                .expect("sessions lock")
                .first()
                .is_some_and(|s| s.sql_calls.load(Ordering::Acquire) == 4)
    });

    let inline_batch = "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'; SELECT 'Troy\\'; SELECT 2; -- '";
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(inline_batch);
    });
    rt.frame(0.05);
    let (all_x, all_y) = rt.find("query-run-all-btn").expect("Run All button");
    rt.pointer_down(all_x, all_y);
    rt.pointer_up(all_x, all_y);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
            && cluster
                .sessions
                .lock()
                .expect("sessions lock")
                .first()
                .is_some_and(|s| s.sql_calls.load(Ordering::Acquire) == 5)
    });

    let sessions = cluster.sessions.lock().expect("sessions lock");
    let batches = sessions[0].executed_batches.lock().expect("executed_batches lock");
    assert_eq!(batches[3], vec![sql.to_owned()]);
    assert_eq!(
        batches[4],
        vec![
            "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'".to_owned(),
            "SELECT 'Troy\\'".to_owned(),
            "SELECT 2".to_owned(),
        ]
    );
    drop(batches);
    drop(sessions);
    assert_eq!(
        rt.state.active_session().and_then(|s| s.mysql_quote_mode()),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );
}

#[test]
fn mysql_stale_query_completion_after_db_switch_does_not_overwrite_quote_mode() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = Some(MysqlQuoteMode::DEFAULT);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        Some(MysqlQuoteMode::DEFAULT)
    );

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    let tab_id = rt
        .state
        .active_session()
        .and_then(|s| s.active_tab)
        .expect("query tab");

    let pre_gate = cluster
        .sessions
        .lock()
        .expect("sessions lock")[0]
        .hold_next_pre_dispatch();
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tab = sess
            .tab_mut(tab_id)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SELECT 1");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |_rt| {
        cluster
            .sessions
            .lock()
            .expect("sessions lock")
            .first()
            .is_some_and(|s| s.pre_dispatch_entries.load(Ordering::Acquire) == 1)
    });

    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") =
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES);
    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );
    pre_gate.release();

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == tab_id))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );
}

#[test]
fn mysql_batch_credentials_with_mid_batch_mode_change_excluded_from_history() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    state.record_query_history = true;
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") =
        Some(MysqlQuoteMode::ANSI_QUOTES);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let batch_sql = "CREATE USER \"Troy\\\" /*! IDENTIFIED BY 'greendale-placeholder' */ # \";\nSET SESSION sql_mode = '';";
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(batch_sql);
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
            && rt.state.active_session().and_then(|s| s.mysql_quote_mode())
                == Some(MysqlQuoteMode::DEFAULT)
    });

    let sess = rt.state.active_session().expect("session");
    assert!(
        sess.query_history.is_empty(),
        "credential batch followed by SET SESSION sql_mode must never be persisted to history"
    );
}

#[test]
fn corrupt_settings_load_pauses_history_and_surfaces_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let settings_path = dir.path().join("settings.json");

    let mut rt = Runtime::new(
        AppState::init_in_memory(StoreData::default()),
        views::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.update(|s, _| {
        s.persist_enabled = true;
        s.load_settings_from(settings_path.clone());
    });
    assert!(rt.state.record_query_history);
    assert!(rt.state.settings_save_error.is_none());
    assert!(rt.state.status_notice.is_none());

    std::fs::write(
        &settings_path,
        r#"{"version":1,"appearance":"greendale_neon","record_query_history":false}"#,
    )
    .expect("write corrupt settings json");
    rt.update(|s, _| {
        s.load_settings_from(settings_path.clone());
        s.open_settings();
    });
    rt.frame(0.1);
    assert!(
        !rt.state.record_query_history,
        "corrupt settings.json must keep query history recording paused"
    );
    assert!(
        rt.state
            .settings_save_error
            .as_deref()
            .is_some_and(|e| e.contains("Failed to load settings")),
        "expected settings modal load error"
    );
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.starts_with("Failed to load settings:")),
        "expected error toast on failed settings load"
    );
    assert!(
        rt.find("settings-save-error").is_some(),
        "expected settings error banner in Settings modal"
    );

    rt.update(|s, _| {
        s.set_record_query_history(false);
    });
    rt.frame(0.1);
    assert!(rt.state.settings_save_error.is_none());
    assert!(
        rt.state.status_notice.is_none(),
        "valid settings save must clear failed settings load toast"
    );
    assert!(rt.find("settings-save-error").is_none());
    let reloaded = SettingsStore::at(settings_path.clone())
        .load()
        .expect("reloaded settings");
    assert!(!reloaded.record_query_history);

    let dangling_path = dir.path().join("dangling_settings.json");
    std::os::unix::fs::symlink(dir.path().join("missing_target.json"), &dangling_path)
        .expect("create dangling symlink");
    rt.update(|s, _| {
        s.record_query_history = true;
        s.load_settings_from(dangling_path);
        s.open_settings();
    });
    rt.frame(0.1);
    assert!(!rt.state.record_query_history);
    assert!(
        rt.state
            .settings_save_error
            .as_deref()
            .is_some_and(|e| e.contains("Failed to load settings"))
    );
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.starts_with("Failed to load settings:"))
    );
    assert!(rt.find("settings-save-error").is_some());
}

#[test]
fn mysql_cancelled_global_mode_invalidation_and_standalone_run_current() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = Some(MysqlQuoteMode::DEFAULT);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        Some(MysqlQuoteMode::DEFAULT)
    );

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let sql = "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES';\nSELECT 'Troy\\'; SELECT 2; -- '";
    let caret = sql.find("SELECT 2").expect("SELECT 2 offset");
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(sql);
        tab.editor.anchor = caret;
        tab.editor.focus = caret;
        assert!(s.run_active_query(false));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        let batches = sessions[0].executed_batches.lock().expect("executed_batches lock");
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0],
            vec!["SELECT 'Troy\\'; SELECT 2; -- '".to_owned()],
            "Run Current must not dispatch an unterminated string using skipped SET SESSION mode"
        );
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("tab");
        let tab = sess.tab_mut(tid).and_then(|t| t.as_query_mut()).expect("query tab");
        tab.editor = rune::TextEdit::new("SET GLOBAL sql_mode = 'ANSI_QUOTES'; SELECT 1 /*UNKNOWN_MODE*/");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    assert_eq!(
        rt.state.active_session().expect("session").mysql_quote_mode(),
        None,
        "cancelled sql_mode batch with unknown mode must clear cached quote mode"
    );
}

#[test]
fn mysql_mode_change_before_dispatch_or_confirm_rejects_stale_approval() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::ConfirmWrites;
    mysql_profile.env = EnvTag::Production;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = Some(MysqlQuoteMode::DEFAULT);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    {
        let sess0 = Arc::clone(&cluster.sessions.lock().expect("sessions lock")[0]);
        sess0.set_fail_next_pre_dispatch(true);
    }
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") =
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES);

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SELECT 'Troy\\'; DROP TABLE students; -- '");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });

    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        assert_eq!(sessions.len(), 2, "expected reconnect to spawn replacement session");
        assert!(
            sessions[1]
                .executed_batches
                .lock()
                .expect("executed_batches lock")
                .is_empty(),
            "worker must not execute slices approved under old MySQL mode after reconnecting into new mode"
        );
    }
    let sess = rt.state.active_session().expect("session");
    assert_eq!(
        sess.mysql_quote_mode(),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES),
        "rejected dispatch must still refresh cached UI quote mode"
    );
    assert!(
        sess.active_query_tab()
            .and_then(|t| t.batch_error.as_deref())
            .is_some_and(|e| e.contains("changed before dispatch")),
        "expected mode mismatch error on tab"
    );

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("UPDATE students SET gpa = 4.0 WHERE student_id = 1;");
        assert!(s.run_active_query(true));
    });
    assert!(matches!(rt.state.overlay, tb_app::state::OverlayState::SafetyConfirm(_)));

    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut()
            && let ConnectionState::Connected(ref mut data) = sess.status
        {
            data.mysql_quote_mode = Some(MysqlQuoteMode::ANSI_QUOTES);
        }
        s.confirm_safety_modal();
    });
    assert!(matches!(rt.state.overlay, tb_app::state::OverlayState::None));
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("MySQL session mode changed")),
        "expected error notice when session mode changes before confirmation"
    );
    let sessions = cluster.sessions.lock().expect("sessions lock");
    assert!(
        sessions[1]
            .executed_batches
            .lock()
            .expect("executed_batches lock")
            .is_empty(),
        "confirmation under stale mode must not dispatch SQL"
    );

    assert_eq!(
        sessions[1].mysql_quote_mode(),
        Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES)
    );
    drop(sessions);

    let live_lease_mode_1 = MysqlQuoteMode::ANSI_QUOTES
        .with_server_version(tb_core::MysqlServerVersion::from_version_str("8.4.0"));
    let live_lease_mode_2 = MysqlQuoteMode::ANSI_QUOTES
        .with_server_version(tb_core::MysqlServerVersion::from_version_str("MariaDB 11.4.2"));

    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut()
            && let ConnectionState::Connected(ref mut data) = sess.status
        {
            data.mysql_quote_mode = Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES);
        }
    });
    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        sessions[1].set_next_lease_mysql_mode(Some(live_lease_mode_1));
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });

    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        assert!(sessions[1].executed_batches.lock().expect("executed_batches").is_empty());
        assert_eq!(sessions[1].sql_calls.load(Ordering::Acquire), 0);
        sessions[1].set_next_lease_mysql_mode(Some(live_lease_mode_2));
    }
    {
        let sess = rt.state.active_session().expect("session");
        assert_eq!(sess.mysql_quote_mode(), Some(live_lease_mode_1));
        assert!(sess.query_history.is_empty(), "mode mismatch must skip query history");
        assert!(
            sess.active_query_tab()
                .and_then(|t| t.batch_error.as_deref())
                .is_some_and(|e| e.contains("changed before dispatch")),
            "expected lease mode mismatch error on tab"
        );
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query_explain(false));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.explain_loading)
    });

    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        assert_eq!(sessions[1].explain_calls.load(Ordering::Acquire), 0);
    }
    let sess = rt.state.active_session().expect("session");
    assert_eq!(sess.mysql_quote_mode(), Some(live_lease_mode_2));
    assert!(
        sess.active_query_tab()
            .and_then(|t| t.explain_error.as_deref())
            .is_some_and(|e| e.contains("changed before dispatch")),
        "expected EXPLAIN lease mode mismatch error on tab"
    );

    let live_lease_mode_3 = MysqlQuoteMode::MSSQL
        .with_server_version(tb_core::MysqlServerVersion::from_version_str("MariaDB 11.4.2"));
    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        sessions[1].set_next_lease_mysql_mode(Some(live_lease_mode_3));
    }
    rt.update(|s, _| {
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        assert_eq!(sess.mysql_quote_mode(), Some(live_lease_mode_3));
        assert!(
            sess.active_query_tab()
                .and_then(|t| t.batch_error.as_deref())
                .is_some_and(|e| e.contains("changed before dispatch"))
        );
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new("SELECT 1 /*! ; DROP TABLE students */");
        assert!(s.run_active_query_explain(false));
    });
    rt.frame(0.05);
    {
        let sessions = cluster.sessions.lock().expect("sessions lock");
        assert_eq!(sessions[1].explain_calls.load(Ordering::Acquire), 0);
        let sess = rt.state.active_session().expect("session");
        assert!(
            sess.active_query_tab()
                .and_then(|t| t.explain_error.as_deref())
                .is_some_and(|e| e.contains("single SQL statement"))
        );
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.profile.safety = SafetyPolicy::Unrestricted;
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.batch_error = None;
        tab.editor = rune::TextEdit::new("SELECT 1 /*! ; SELECT 2 */");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let sessions = cluster.sessions.lock().expect("sessions lock");
    assert_eq!(sessions[1].sql_calls.load(Ordering::Acquire), 0);
    let sess = rt.state.active_session().expect("session");
    assert!(
        sess.active_query_tab()
            .and_then(|t| t.batch_error.as_deref())
            .is_some_and(|e| e.contains("multiple semicolon-separated statements"))
    );
}

#[test]
fn postgres_600_set_config_history_indicator_cached_and_records_history() {
    let mut pg_profile = ConnectionProfile::new_postgres("greendale_pg", "127.0.0.1", "troy");
    pg_profile.database = Some("greendale".to_owned());
    pg_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = pg_profile.id;

    let store = StoreData {
        connections: vec![pg_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    let sql_600 = vec!["SELECT set_config('work_mem'::pg_catalog.text, '4MB', false)"; 600].join("; ");
    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let tid = sess.active_tab.expect("query tab");
        let tab = sess
            .tab_mut(tid)
            .and_then(|t| t.as_query_mut())
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(&sql_600);
        tab.editor.anchor = 0;
        tab.editor.focus = 0;
    });

    rt.frame(0.05);
    assert!(has_text(&rt, "History On"));
    let computes_after_first = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .history_indicator_compute_count();
    assert!(computes_after_first > 0);
    for _ in 0..3 {
        rt.frame(0.05);
        assert!(has_text(&rt, "History On"));
    }
    let computes_after_cached = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .history_indicator_compute_count();
    assert_eq!(
        computes_after_cached, computes_after_first,
        "repeated History On frames must hit the indicator cache"
    );

    rt.update(|s, _| {
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        let tab = sess.active_query_tab().expect("query tab");
        assert_eq!(tab.batch_error, None);
        assert_eq!(
            sess.query_history.len(),
            1,
            "600-statement non-secret set_config batch must record history"
        );
    }

    let computes_before_mixed = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .history_indicator_compute_count();
    let mixed_sql = "SELECT 1;\nSELECT set_config('greendale.password', 'greendale-placeholder', false);";
    let secret_caret = mixed_sql.find("set_config").expect("set_config offset");
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab mut");
        tab.editor = rune::TextEdit::new(mixed_sql);
        tab.editor.anchor = 0;
        tab.editor.focus = 0;
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History: Current Only"));
    let computes_after_mixed = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .history_indicator_compute_count();
    assert!(computes_after_mixed > computes_before_mixed);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab mut");
        tab.editor.anchor = secret_caret;
        tab.editor.focus = secret_caret;
    });
    rt.frame(0.05);
    assert!(has_text(&rt, "History Skipped"));
    let computes_after_caret = rt
        .state
        .active_session()
        .expect("session")
        .active_query_tab()
        .expect("query tab")
        .history_indicator_compute_count();
    assert!(computes_after_caret > computes_after_mixed);
}

#[test]
fn postgres_standard_conforming_strings_tracks_live_mode_and_rejects_mismatch() {
    let mut pg_profile = ConnectionProfile::new_postgres("greendale_pg", "127.0.0.1", "troy");
    pg_profile.database = Some("greendale".to_owned());
    pg_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = pg_profile.id;

    let store = StoreData {
        connections: vec![pg_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .postgres_standard_conforming_strings(),
        Some(true)
    );

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SET standard_conforming_strings = off");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .postgres_standard_conforming_strings(),
        Some(false)
    );

    let escape_sql = "SELECT 'Troy\\'; Barnes'; SELECT 2;";
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(escape_sql);
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "SELECT 'Troy\\'; Barnes'".to_owned(),
                "SELECT 2".to_owned(),
            ])
        );
    }

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(escape_sql);
        tab.editor.anchor = 10;
        tab.editor.focus = 10;
        assert!(s.run_active_query(false));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec!["SELECT 'Troy\\'; Barnes'".to_owned()])
        );
    }

    let mock_sess = cluster.latest_session();
    let prev_sql_calls = mock_sess.sql_calls.load(Ordering::Acquire);
    let prev_hist_len = rt.state.active_session().expect("session").query_history.len();
    mock_sess.set_next_lease_pg_scs(Some(true));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.batch_error = None;
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });

    assert_eq!(mock_sess.sql_calls.load(Ordering::Acquire), prev_sql_calls);
    let sess = rt.state.active_session().expect("session");
    assert_eq!(sess.postgres_standard_conforming_strings(), Some(true));
    assert!(
        sess.active_query_tab()
            .and_then(|t| t.batch_error.as_deref())
            .is_some_and(|e| e.contains("string escaping mode changed before dispatch"))
    );
    assert_eq!(sess.query_history.len(), prev_hist_len);

    let prev_explain_calls = mock_sess.explain_calls.load(Ordering::Acquire);
    mock_sess.set_postgres_standard_conforming_strings(Some(false));
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SELECT 42");
        tab.explain_error = None;
        assert!(s.run_active_query_explain(false));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.explain_loading)
    });
    assert_eq!(mock_sess.explain_calls.load(Ordering::Acquire), prev_explain_calls);
    let sess = rt.state.active_session().expect("session");
    assert_eq!(sess.postgres_standard_conforming_strings(), Some(false));
    assert!(
        sess.active_query_tab()
            .and_then(|t| t.explain_error.as_deref())
            .is_some_and(|e| e.contains("string escaping mode changed before dispatch"))
    );
}

#[test]
fn postgres_cross_run_transactions_conditional_set_config_and_reset_default() {
    let mut pg_profile = ConnectionProfile::new_postgres("greendale_pg", "127.0.0.1", "troy");
    pg_profile.database = Some("greendale".to_owned());
    pg_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = pg_profile.id;

    let store = StoreData {
        connections: vec![pg_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("BEGIN;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .postgres_session_mode()
            .and_then(|m| m.tx_state),
        Some(tb_core::PostgresTxState::InTransaction)
    );

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SET LOCAL standard_conforming_strings = off; SELECT 'Troy\\'; Barnes';");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "SET LOCAL standard_conforming_strings = off".to_owned(),
                "SELECT 'Troy\\'; Barnes'".to_owned(),
            ])
        );
    }

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("COMMIT; SELECT 'Abed\\' ; SELECT 2;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "COMMIT".to_owned(),
                "SELECT 'Abed\\'".to_owned(),
                "SELECT 2".to_owned(),
            ])
        );
    }
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .postgres_session_mode()
            .and_then(|m| m.tx_state),
        Some(tb_core::PostgresTxState::Idle)
    );

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(
            "SELECT CASE WHEN false THEN set_config('standard_conforming_strings', 'off', false) END; SELECT 'a\\' AS first; SELECT 'b' AS second -- ",
        );
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "SELECT CASE WHEN false THEN set_config('standard_conforming_strings', 'off', false) END".to_owned(),
                "SELECT 'a\\' AS first".to_owned(),
                "SELECT 'b' AS second --".to_owned(),
            ])
        );

        let async_rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let prev_calls = mock_sess.sql_calls.load(Ordering::Acquire);
        let rejected = async_rt.block_on(mock_sess.execute_sql_cancellable_checked(
            &["SELECT 'a\\' AS first; SELECT 'b' AS second -- ".to_owned()],
            None,
            1,
            None,
            SqlSessionMode::postgres(true),
        ));
        assert!(matches!(rejected, Err(DbError::InvalidInput(_))));
        assert_eq!(mock_sess.sql_calls.load(Ordering::Acquire), prev_calls);
    }

    let reset_off_mode = PostgresSessionMode::new(false).with_reset_val(Some(false));
    cluster.latest_session().set_postgres_session_mode(Some(reset_off_mode));
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SELECT 1");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(
            "SET standard_conforming_strings = on; RESET standard_conforming_strings; SELECT 'Troy\\'; Barnes';",
        );
        tab.batch_error = None;
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let mock_sess = cluster.latest_session();
    let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
    assert_eq!(
        batches.last().cloned(),
        Some(vec![
            "SET standard_conforming_strings = on".to_owned(),
            "RESET standard_conforming_strings".to_owned(),
            "SELECT 'Troy\\'; Barnes'".to_owned(),
        ])
    );
}

#[test]
fn postgres_aborted_tx_explain_analyze_and_cross_run_savepoints_stay_synced() {
    let mut pg_profile = ConnectionProfile::new_postgres("greendale_pg", "127.0.0.1", "troy");
    pg_profile.database = Some("greendale".to_owned());
    pg_profile.env = EnvTag::Development;
    pg_profile.safety = SafetyPolicy::ConfirmWrites;
    let conn_id = pg_profile.id;

    let store = StoreData {
        connections: vec![pg_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("BEGIN; SET standard_conforming_strings = off; SELECT 1/0;");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let aborted_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(aborted_mode.tx_state, Some(tb_core::PostgresTxState::Aborted));
    assert!(!aborted_mode.standard_conforming_strings);
    assert_eq!(aborted_mode.pre_tx_standard_conforming_strings, Some(true));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("COMMIT; SELECT 'Troy\\'; SELECT 2; -- '");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "COMMIT".to_owned(),
                "SELECT 'Troy\\'".to_owned(),
                "SELECT 2".to_owned(),
            ])
        );
    }
    let after_commit_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(after_commit_mode.tx_state, Some(tb_core::PostgresTxState::Idle));
    assert!(after_commit_mode.standard_conforming_strings);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("BEGIN; SET LOCAL standard_conforming_strings = off;");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let before_explain_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert!(!before_explain_mode.standard_conforming_strings);
    assert_eq!(before_explain_mode.session_standard_conforming_strings, Some(true));

    explain_first_statement(&mut rt, "SELECT set_config('standard_conforming_strings', 'off', false);");
    rt.update(|s, _| {
        assert!(s.run_active_query_explain(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.explain_loading)
    });
    {
        let tab = rt
            .state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .expect("query tab");
        assert!(tab.explain_error.is_none());
    }
    let after_explain_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(
        after_explain_mode.tx_state,
        Some(tb_core::PostgresTxState::InTransaction)
    );
    assert_eq!(after_explain_mode.session_standard_conforming_strings, Some(false));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("COMMIT; SELECT 'Troy\\'; SELECT 2; -- '");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let mock_sess = cluster.latest_session();
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "COMMIT".to_owned(),
                "SELECT 'Troy\\'; SELECT 2; -- '".to_owned(),
            ])
        );
    }

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(
            "SET standard_conforming_strings = on; BEGIN; SET LOCAL standard_conforming_strings = off; SAVEPOINT greendale; SET LOCAL standard_conforming_strings = on;",
        );
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let sp_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert!(sp_mode.savepoints.iter().any(|sp| {
        sp.name == "greendale" && sp.active_standard_conforming_strings == Some(false)
    }));

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("ROLLBACK TO SAVEPOINT greendale; SELECT 'Troy\\'; SELECT 2; -- '");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let mock_sess = cluster.latest_session();
    let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
    assert_eq!(
        batches.last().cloned(),
        Some(vec![
            "ROLLBACK TO SAVEPOINT greendale".to_owned(),
            "SELECT 'Troy\\'; SELECT 2; -- '".to_owned(),
        ])
    );
    drop(batches);

    // 4. Failed COMMIT (e.g. deferred unique constraint) returns PostgreSQL to Idle so subsequent
    //    SET scs = off + SELECT 1 executes cleanly without being dropped under Aborted state.
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("COMMIT; SET standard_conforming_strings = on; BEGIN; SET standard_conforming_strings = off;");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("COMMIT /*DEFERRED_COMMIT_FAIL*/;");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    let after_deferred_mode = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(after_deferred_mode.tx_state, Some(tb_core::PostgresTxState::Idle));
    assert!(after_deferred_mode.standard_conforming_strings);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SET standard_conforming_strings = off; SELECT 1;");
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                "SET standard_conforming_strings = off".to_owned(),
                "SELECT 1".to_owned(),
            ])
        );
    }

    // 5. Cross-run savepoints sharing a 63-byte prefix restore the newer snapshot on ROLLBACK TO.
    let prefix = "g".repeat(60);
    let sp_first = format!("{prefix}abc_first");
    let sp_second = format!("{prefix}abc_second");
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(format!(
            "SET standard_conforming_strings = on; BEGIN; SAVEPOINT {sp_first}; SET LOCAL standard_conforming_strings = off; SAVEPOINT {sp_second}; SET LOCAL standard_conforming_strings = on;"
        ));
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(format!(
            "ROLLBACK TO SAVEPOINT {sp_first}; SELECT 'Troy\\'; SELECT 2; -- '"
        ));
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                format!("ROLLBACK TO SAVEPOINT {sp_first}"),
                "SELECT 'Troy\\'; SELECT 2; -- '".to_owned(),
            ])
        );
    }

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        let sql_mode = sess.sql_mode();
        let tab = sess.active_query_tab_mut().expect("query tab");
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config(array_to_string(ARRAY['greendale.pass', 'word'], ''), 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config(array_to_string(ARRAY['greendale.passwordextra']::varchar(18)[], ''), 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config(replace(array_to_string(ARRAY['greendale.db'::char(13), 'password'], ''), ' ', '_'), 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config(array_to_string(ARRAY['a'::varchar(18), 'greendale.passwordextra'], ','), 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "SELECT set_config(array_to_string(ARRAY['work_mem'::varchar(8)], ''), '4MB', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "SELECT set_config(array_to_string(ARRAY['work_' || 'mem'], ''), '4MB', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "SELECT set_config('work_mem'::pg_catalog.text, '4MB', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (false, false)
        );
        tab.editor = rune::TextEdit::new(
            "SELECT set_config('search_path', 'public', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (false, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT pg_catalog.set_config(N'greendale.app.password ', 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config('greendale.app.password_extra'::text, 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config((ARRAY['work_mem'] || '{greendale.password}')[2], 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode.clone()),
            (true, false)
        );
        tab.editor = rune::TextEdit::new(
            "ROLLBACK; SELECT set_config('greendale.pass' || (ARRAY['word'])[1], 'Troy Barnes', false);",
        );
        assert_eq!(
            tab.history_indicator_exclusions(DbEngine::Postgres, sql_mode),
            (true, false)
        );
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        assert!(
            !sess
                .query_history
                .iter()
                .any(|h| h.sql.contains("Troy Barnes") || h.sql.contains("greendale.pass")),
            "computed array_to_string credential statement must never enter query history"
        );
    }

    // 7. Non-UTF8 LATIN1 (SingleByte) encoding keeps 32x 'é' + 'a'/'b' savepoints distinct across runs.
    let lat_prefix = "é".repeat(32);
    let sp_lat_a = format!("\"{lat_prefix}a\"");
    let sp_lat_b = format!("\"{lat_prefix}b\"");
    mock_sess.set_postgres_session_mode(Some(
        PostgresSessionMode::new(true)
            .with_server_encoding(Some(tb_core::PostgresServerEncoding::from_pg_name("LATIN1"))),
    ));
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(format!(
            "BEGIN; SAVEPOINT {sp_lat_a}; SET LOCAL standard_conforming_strings = off; SAVEPOINT {sp_lat_b}; SET LOCAL standard_conforming_strings = on;"
        ));
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        tab.editor = rune::TextEdit::new(format!(
            "ROLLBACK TO SAVEPOINT {sp_lat_a}; SELECT 'Troy\\'; SELECT 2; -- '"
        ));
        assert!(s.run_active_query(true));
        if matches!(s.overlay, OverlayState::SafetyConfirm(_)) {
            s.confirm_safety_modal();
        }
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.active_query_tab())
            .is_some_and(|t| t.running)
    });
    {
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec![
                format!("ROLLBACK TO SAVEPOINT {sp_lat_a}"),
                "SELECT 'Troy\\'".to_owned(),
                "SELECT 2".to_owned(),
            ])
        );
    }
    {
        let sess = rt.state.active_session().expect("session");
        assert!(
            !sess
                .query_history
                .iter()
                .any(|h| h.sql.contains("Troy Barnes") || h.sql.contains("greendale.db")),
            "padded char(n) replace array_to_string statement must never enter query history"
        );
    }
}

#[test]
fn postgres_aux_errors_staged_commit_and_concurrent_tabs_keep_mode_in_sync() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.state.connections[0].safety = SafetyPolicy::Unrestricted;
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let mock_sess = cluster.latest_session();
    let students_tab_id = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("students tab");

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    let query_tab_a = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("query tab a");

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new("BEGIN; SET standard_conforming_strings = off;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == query_tab_a))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });
    let after_begin = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(after_begin.tx_state, Some(tb_core::PostgresTxState::InTransaction));
    assert!(!after_begin.standard_conforming_strings);

    rt.update(|s, tx| s.activate_tab(students_tab_id, tx));
    rt.frame(0.05);
    mock_sess.set_fail_next_page(true);
    let (fx, fy) = rt.find("table-filter-input").expect("filter input");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("1/0 = 1".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| !t.page_loading && t.filter_error.is_some())
    });
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .postgres_session_mode()
            .and_then(|m| m.tx_state),
        Some(tb_core::PostgresTxState::Aborted)
    );

    rt.update(|s, tx| s.activate_tab(query_tab_a, tx));
    rt.frame(0.05);
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new("COMMIT; SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == query_tab_a))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        let tab = sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_a)
            .and_then(|t| t.as_query())
            .expect("query tab a");
        assert_eq!(tab.batch_error, None);
        let mode = sess.postgres_session_mode().expect("pg mode");
        assert_eq!(mode.tx_state, Some(tb_core::PostgresTxState::Idle));
        assert!(mode.standard_conforming_strings);
    }

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new("BEGIN; SET LOCAL standard_conforming_strings = off;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == query_tab_a))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });

    rt.update(|s, tx| s.activate_tab(students_tab_id, tx));
    rt.frame(0.1);
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx));
    });
    rt.frame(0.1);
    rt.key(KeyEvent::from(Key::Text("Abed Nadir".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);
    rt.update(|s, _| s.commit_staged_changes());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.active_table_tab())
            .is_some_and(|t| !t.committing && !t.staged.has_changes() && !t.page_loading)
    });
    let after_staged_commit = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert_eq!(
        after_staged_commit.tx_state,
        Some(tb_core::PostgresTxState::InTransaction)
    );
    assert!(!after_staged_commit.standard_conforming_strings);

    rt.update(|s, tx| s.activate_tab(query_tab_a, tx));
    rt.frame(0.05);
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new("ROLLBACK; SELECT 'Troy\\';");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == query_tab_a))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        let tab = sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_a)
            .and_then(|t| t.as_query())
            .expect("query tab a");
        assert_eq!(tab.batch_error, None);
    }

    rt.update(|s, tx| s.open_new_query_tab(tx));
    rt.frame(0.05);
    let query_tab_b = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("query tab b");

    let calls_before_a = mock_sess.sql_calls.load(Ordering::Acquire);
    mock_sess.set_sql_delay_once(Duration::from_millis(80));
    rt.update(|s, tx| {
        s.record_query_history = true;
        s.activate_tab(query_tab_a, tx);
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        mock_sess.sql_calls.load(Ordering::Acquire) > calls_before_a
    });

    rt.update(|s, tx| {
        s.record_query_history = false;
        s.activate_tab(query_tab_b, tx);
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab b");
        tab.editor = rune::TextEdit::new("SET standard_conforming_strings = off;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        let Some(sess) = rt.state.active_session() else {
            return false;
        };
        let a_done = !sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_a)
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running);
        let b_done = !sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_b)
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running);
        a_done && b_done
    });
    let after_concurrent = rt
        .state
        .active_session()
        .expect("session")
        .postgres_session_mode()
        .expect("pg mode");
    assert!(!after_concurrent.standard_conforming_strings);

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab b");
        tab.editor = rune::TextEdit::new("SELECT 'Troy\\'; SELECT 2; -- ");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(|s| s.tabs.iter().find(|t| t.id == query_tab_b))
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running)
    });
    {
        let sess = rt.state.active_session().expect("session");
        let tab = sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_b)
            .and_then(|t| t.as_query())
            .expect("query tab b");
        assert_eq!(tab.batch_error, None);
        let batches = mock_sess.executed_batches.lock().expect("executed_batches lock");
        assert_eq!(
            batches.last().cloned(),
            Some(vec!["SELECT 'Troy\\'; SELECT 2; --".to_owned()])
        );
    }

    let cred_under_off =
        "SELECT 'Troy\\'', set_config('greendale.password', 'greendale-placeholder', false) -- '";
    assert!(tb_core::batch_sets_credentials_with_session_mode(
        DbEngine::Postgres,
        &[cred_under_off.to_owned()],
        cred_under_off,
        SqlSessionMode::postgres(false),
    ));
    assert!(!tb_core::batch_sets_credentials_with_session_mode(
        DbEngine::Postgres,
        &[cred_under_off.to_owned()],
        cred_under_off,
        SqlSessionMode::postgres(true),
    ));

    let pre_entries = mock_sess.pre_dispatch_entries.load(Ordering::Acquire);
    let cancel_count_before = mock_sess.cancelled_keys().len();
    let pre_gate = mock_sess.hold_next_pre_dispatch();
    rt.update(|s, tx| {
        s.record_query_history = true;
        s.activate_tab(query_tab_a, tx);
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab a");
        tab.editor = rune::TextEdit::new(cred_under_off);
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        mock_sess.pre_dispatch_entries.load(Ordering::Acquire) > pre_entries
    });

    rt.update(|s, tx| {
        s.activate_tab(query_tab_a, tx);
        assert!(s.cancel_active_query());
    });
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        mock_sess.cancelled_keys().len() > cancel_count_before
    });
    pre_gate.release();
    rt.update(|s, tx| {
        s.activate_tab(query_tab_b, tx);
        let tab = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab b");
        tab.editor = rune::TextEdit::new("SET standard_conforming_strings = on;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        let Some(sess) = rt.state.active_session() else {
            return false;
        };
        let a_done = !sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_a)
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running);
        let b_done = !sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_b)
            .and_then(|t| t.as_query())
            .is_some_and(|t| t.running);
        a_done && b_done
    });
    {
        let sess = rt.state.active_session().expect("session");
        let tab_a = sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_a)
            .and_then(|t| t.as_query())
            .expect("query tab a");
        let tab_b = sess
            .tabs
            .iter()
            .find(|t| t.id == query_tab_b)
            .and_then(|t| t.as_query())
            .expect("query tab b");
        assert!(tab_a.batch_cancelled);
        assert_eq!(tab_b.batch_error, None);
        let live_mode = sess.postgres_session_mode().expect("pg mode");
        assert!(live_mode.standard_conforming_strings);
        assert!(
            sess.query_history.iter().all(|h| {
                !h.sql.contains("greendale.password") && !h.sql.contains("greendale-placeholder")
            }),
            "cancelled query must still be filtered from history under dispatch-time scs=off"
        );
    }
}

#[test]
fn corrupt_connection_store_preserves_file_and_supports_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("connections.json");

    let mut initial = StoreData::default();
    let greendale = ConnectionProfile::new_postgres("study_group_db", "127.0.0.1", "annie_edison");
    initial.upsert(greendale.clone());
    ConnectionStore::at(store_path.clone())
        .save(&initial)
        .expect("seed valid connections json");

    let corrupt_payload = "{corrupt greendale connections json";
    std::fs::write(&store_path, corrupt_payload).expect("write corrupt connections json");

    let mut rt = empty_runtime(true);
    rt.update(|s, _| {
        s.persist_enabled = true;
        s.load_connections_from(store_path.clone());
    });
    rt.frame(0.1);

    assert!(rt.state.store_load_error.is_some());
    assert!(rt.state.connections.is_empty());
    assert!(rt.find("launcher-store-error").is_some());
    assert!(rt.find("launcher-store-retry").is_some());
    assert!(rt.find("launcher-store-reset").is_some());

    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("should_not_overwrite");
        }
        s.save_connection_form(false, tx);
    });
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::ConnectionForm(_)));
    if let OverlayState::ConnectionForm(ref form) = rt.state.overlay {
        assert!(
            form.validation_error
                .as_deref()
                .is_some_and(|e| e.contains("Failed to save connection profile")),
            "expected save block validation error, got {:?}",
            form.validation_error
        );
    }
    assert_eq!(
        std::fs::read_to_string(&store_path).expect("corrupt file unchanged"),
        corrupt_payload
    );
    assert!(rt.state.persist_connections().is_err());

    rt.update(|s, _| s.dismiss_connection_form());
    ConnectionStore::at(store_path.clone())
        .save(&initial)
        .expect("restore repaired connections json");
    rt.frame(0.1);
    let (rx, ry) = rt.find("launcher-store-retry").expect("retry load button");
    rt.pointer_down(rx, ry);
    rt.pointer_up(rx, ry);
    rt.frame(0.1);

    assert!(rt.state.store_load_error.is_none());
    assert!(rt.find("launcher-store-error").is_none());
    assert_eq!(rt.state.connections.len(), 1);
    assert_eq!(rt.state.connections[0].name, "study_group_db");

    let second_corrupt = "{second corrupt greendale store";
    std::fs::write(&store_path, second_corrupt).expect("write second corrupt json");
    rt.update(|s, _| s.load_connections_from(store_path.clone()));
    rt.frame(0.1);
    assert!(rt.find("launcher-store-reset").is_some());

    let (px, py) = rt.find("launcher/filter/Production").expect("Production filter");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    settle_frames(&mut rt);
    type_in(&mut rt, "launcher-search-wrap", "Greendale");
    assert_eq!(rt.state.env_filter, Some(EnvTag::Production));
    assert_eq!(rt.state.launcher_search.text, "Greendale");

    let (bx, by) = rt.find("launcher-store-reset").expect("backup & reset button");
    rt.pointer_down(bx, by);
    rt.pointer_up(bx, by);
    rt.frame(0.1);

    assert!(rt.state.store_load_error.is_none());
    assert!(rt.find("launcher-store-error").is_none());
    assert!(rt.state.connections.is_empty());
    assert_eq!(rt.state.env_filter, None);
    assert!(rt.state.launcher_search.text.is_empty());

    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read tempdir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".backup-"))
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one backup file");
    assert_eq!(
        std::fs::read_to_string(backups[0].path()).expect("read backup payload"),
        second_corrupt
    );

    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("dean_office_db");
        }
        s.save_connection_form(false, tx);
    });
    rt.frame(0.1);
    let persisted = ConnectionStore::at(store_path).load().expect("reload fresh store");
    assert_eq!(persisted.connections.len(), 1);
    assert_eq!(persisted.connections[0].name, "dean_office_db");
}

struct MockCredentialBackend {
    secrets: Mutex<std::collections::HashMap<String, (String, String)>>,
    ops_log: Mutex<Vec<String>>,
    fail_read: Mutex<Option<String>>,
    fail_write: Mutex<Option<String>>,
    fail_delete: Mutex<Option<String>>,
    delete_chmod_readonly: Mutex<Option<std::path::PathBuf>>,
    write_delay: Mutex<Duration>,
    write_calls: AtomicUsize,
}

impl MockCredentialBackend {
    fn new() -> Self {
        Self {
            secrets: Mutex::new(std::collections::HashMap::new()),
            ops_log: Mutex::new(Vec::new()),
            fail_read: Mutex::new(None),
            fail_write: Mutex::new(None),
            fail_delete: Mutex::new(None),
            delete_chmod_readonly: Mutex::new(None),
            write_delay: Mutex::new(Duration::ZERO),
            write_calls: AtomicUsize::new(0),
        }
    }
}

impl CredentialBackend for MockCredentialBackend {
    fn read(&self, service: &str) -> Result<Option<String>, String> {
        self.ops_log
            .lock()
            .expect("ops_log")
            .push(format!("read:{service}"));
        if let Some(err) = self.fail_read.lock().expect("fail_read").clone() {
            return Err(err);
        }
        Ok(self
            .secrets
            .lock()
            .expect("secrets")
            .get(service)
            .map(|(_, secret)| secret.clone()))
    }

    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.write_calls.fetch_add(1, Ordering::AcqRel);
        self.ops_log
            .lock()
            .expect("ops_log")
            .push(format!("start_write:{service}:{secret}"));
        let delay = *self.write_delay.lock().expect("write_delay");
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if let Some(err) = self.fail_write.lock().expect("fail_write").clone() {
            self.ops_log
                .lock()
                .expect("ops_log")
                .push(format!("write:{service}:{secret}"));
            return Err(err);
        }
        self.secrets
            .lock()
            .expect("secrets")
            .insert(service.to_owned(), (account.to_owned(), secret.to_owned()));
        self.ops_log
            .lock()
            .expect("ops_log")
            .push(format!("write:{service}:{secret}"));
        Ok(())
    }

    fn delete(&self, service: &str) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;

        self.ops_log
            .lock()
            .expect("ops_log")
            .push(format!("delete:{service}"));
        if let Some(path) = self.delete_chmod_readonly.lock().expect("delete_chmod_readonly").as_ref() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
                .expect("chmod store readonly during delete");
        }
        if let Some(err) = self.fail_delete.lock().expect("fail_delete").clone() {
            return Err(err);
        }
        self.secrets.lock().expect("secrets").remove(service);
        Ok(())
    }
}

#[test]
fn profile_and_keychain_save_failures_report_recover_and_serialize() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreWritable(std::path::PathBuf);
    impl Drop for RestoreWritable {
        fn drop(&mut self) {
            drop(std::fs::set_permissions(
                &self.0,
                std::fs::Permissions::from_mode(0o644),
            ));
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("connections.json");
    let store = ConnectionStore::at(store_path.clone());
    store.save(&StoreData::default()).expect("seed empty store");

    let cluster = MockCluster::new(Duration::ZERO);
    cluster.set_expected_password(Some("human_beings"));
    let cred_backend = Arc::new(MockCredentialBackend::new());
    let cred_trait: Arc<dyn CredentialBackend> = cred_backend.clone();

    let mut state = AppState::init_in_memory(StoreData::default());
    state.persist_enabled = true;
    state.store_path = store_path.clone();
    state.appearance = ColorScheme::Dark;
    state.worker = Some(
        WorkerBridge::spawn_with_connector_and_credentials(cluster.connector(), cred_trait)
            .expect("spawn worker"),
    );
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    *cred_backend.fail_write.lock().expect("fail_write") =
        Some("keychain access denied".to_owned());
    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("greendale_pg");
            form.user = rune::TextEdit::new("troy_barnes");
            form.password = rune::TextEdit::new("human_beings");
            form.password_touched = true;
        }
        s.save_connection_form(true, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    assert_eq!(rt.state.screen, Screen::Launcher);
    assert_eq!(cluster.connect_count(), 0);
    assert!(rt.state.connections.is_empty());
    assert!(store.load().expect("reload after rollback").connections.is_empty());
    assert!(matches!(rt.state.overlay, OverlayState::ConnectionForm(_)));
    if let OverlayState::ConnectionForm(ref form) = rt.state.overlay {
        assert!(form.saving_req_id.is_none());
        assert!(
            form.validation_error
                .as_deref()
                .is_some_and(|e| e.contains("keychain access denied") && e.contains("reverted")),
            "unexpected validation error: {:?}",
            form.validation_error
        );
    }

    *cred_backend.fail_write.lock().expect("fail_write") = None;
    rt.update(|s, tx| s.save_connection_form(true, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
            && rt
                .state
                .active_session()
                .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    let saved_id = rt
        .state
        .connections
        .first()
        .expect("saved profile")
        .id;
    let service = rt.state.connections[0].credential_service();
    assert_eq!(store.load().expect("reload saved").connections.len(), 1);
    assert_eq!(
        cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .get(&service)
            .map(|(a, s)| (a.as_str(), s.as_str())),
        Some(("troy_barnes", "human_beings"))
    );
    let ops = cred_backend.ops_log.lock().expect("ops_log").clone();
    let write_pos = ops
        .iter()
        .position(|op| op == &format!("write:{service}:human_beings"))
        .expect("expected keychain write");
    let read_pos = ops
        .iter()
        .rposition(|op| op == &format!("read:{service}"))
        .expect("expected Save & Connect to read from keychain");
    assert!(write_pos < read_pos, "keychain write must complete before connect read: {ops:?}");

    *cred_backend.fail_read.lock().expect("fail_read") =
        Some("initial read blocked".to_owned());
    rt.update(|s, tx| s.reconnect_active(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Failed(_)))
    });
    let connects_before_s1 = cluster.connect_count();
    *cred_backend.fail_read.lock().expect("fail_read") =
        Some("keychain read denied".to_owned());
    rt.update(|s, tx| {
        s.open_edit_connection_form(saved_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.password = rune::TextEdit::new("human_beings");
            form.password_touched = true;
        }
        s.save_connection_form(true, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
            && rt.state.active_session().is_some_and(|sess| {
                matches!(&sess.status, ConnectionState::Failed(msg) if msg.contains("keychain read denied"))
            })
    });
    assert_eq!(cluster.connect_count(), connects_before_s1);
    let sess = rt.state.active_session().expect("active session");
    assert!(sess.session_password.is_none());
    *cred_backend.fail_read.lock().expect("fail_read") = None;
    rt.update(|s, tx| s.reconnect_active(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    assert_eq!(cluster.connect_count(), connects_before_s1 + 1);

    cred_backend.ops_log.lock().expect("ops_log").clear();
    let connects_before_db_edit = cluster.connect_count();
    rt.update(|s, tx| {
        s.open_edit_connection_form(saved_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.database = rune::TextEdit::new("greendale_new");
        }
        s.save_connection_form(true, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
            && rt.state.active_session().is_some_and(|sess| {
                sess.status
                    .as_connected()
                    .is_some_and(|c| c.active_database.as_deref() == Some("greendale_new"))
            })
    });
    assert_eq!(cluster.connect_count(), connects_before_db_edit + 1);
    assert!(
        cred_backend
            .ops_log
            .lock()
            .expect("ops_log")
            .contains(&format!("read:{service}")),
        "expected Save & Connect reconnect to read password from keychain"
    );

    std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o444))
        .expect("chmod store 0444");
    let _restore = RestoreWritable(store_path.clone());
    let writes_before = cred_backend.write_calls.load(Ordering::Acquire);
    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("abed_pg");
            form.password = rune::TextEdit::new("cool_cool_cool");
            form.password_touched = true;
        }
        s.save_connection_form(false, tx);
    });
    rt.frame(0.1);
    assert!(rt.state.pending_profile_save.is_none());
    assert_eq!(cred_backend.write_calls.load(Ordering::Acquire), writes_before);
    assert!(matches!(rt.state.overlay, OverlayState::ConnectionForm(_)));
    if let OverlayState::ConnectionForm(ref form) = rt.state.overlay {
        assert!(
            form.validation_error
                .as_deref()
                .is_some_and(|e| e.contains("Failed to save connection profile")),
            "expected JSON save failure error, got {:?}",
            form.validation_error
        );
    }
    assert_eq!(store.load().expect("store unchanged").connections.len(), 1);

    rt.update(|s, tx| {
        s.dismiss_connection_form();
        s.status_notice = None;
        s.reconnect_active(tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
            && rt.state.status_notice.is_some()
    });
    assert!(
        rt.state.status_notice.as_ref().is_some_and(|n| {
            n.is_error && n.message.contains("failed to update connection metadata on disk")
        }),
        "expected metadata persistence error notice, got {:?}",
        rt.state.status_notice
    );

    drop(_restore);
    let _restore_s2 = RestoreWritable(store_path.clone());
    *cred_backend.fail_delete.lock().expect("fail_delete") =
        Some("keychain locked".to_owned());
    *cred_backend
        .delete_chmod_readonly
        .lock()
        .expect("delete_chmod_readonly") = Some(store_path.clone());
    rt.update(|s, tx| {
        s.open_edit_connection_form(saved_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.password_mode = tb_core::PasswordMode::AskEveryTime;
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    assert_eq!(
        rt.state.connections[0].password_mode,
        tb_core::PasswordMode::AskEveryTime
    );
    assert!(rt.state.pending_credential_deletes.contains(&saved_id));
    assert!(
        cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .contains_key(&service)
    );
    if let OverlayState::ConnectionForm(ref form) = rt.state.overlay {
        assert!(
            form.validation_error
                .as_deref()
                .is_some_and(|e| e.contains("failed to revert") && e.contains("Retry Save")),
            "expected rollback failure guidance, got {:?}",
            form.validation_error
        );
    } else {
        panic!("expected ConnectionForm to remain open after rollback failure");
    }

    drop(_restore_s2);
    *cred_backend.fail_delete.lock().expect("fail_delete") = None;
    *cred_backend
        .delete_chmod_readonly
        .lock()
        .expect("delete_chmod_readonly") = None;
    rt.update(|s, tx| s.save_connection_form(false, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
            && !rt.state.pending_credential_deletes.contains(&saved_id)
    });
    assert!(
        !cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .contains_key(&service),
        "Retry Save should remove the lingering keychain credential"
    );
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.update(|s, tx| {
        s.open_edit_connection_form(saved_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.password_mode = tb_core::PasswordMode::Keychain;
            form.password = rune::TextEdit::new("human_beings");
            form.password_touched = true;
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none() && matches!(rt.state.overlay, OverlayState::None)
    });

    *cred_backend.fail_delete.lock().expect("fail_delete") =
        Some("keychain delete blocked".to_owned());
    rt.update(|s, _| {
        s.open_delete_confirm(saved_id);
        s.delete_connection(saved_id);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_delete.is_none()
    });
    assert_eq!(rt.state.connections.len(), 1);
    assert_eq!(store.load().expect("rolled back delete").connections.len(), 1);
    assert!(
        rt.state
            .delete_confirm_error
            .as_deref()
            .is_some_and(|e| e.contains("keychain delete blocked")),
        "expected delete error, got {:?}",
        rt.state.delete_confirm_error
    );
    assert!(rt.find("delete-confirm-error").is_some());

    *cred_backend.fail_delete.lock().expect("fail_delete") = None;
    rt.update(|s, _| s.delete_connection(saved_id));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_delete.is_none() && rt.state.connections.is_empty()
    });
    assert!(store.load().expect("deleted from disk").connections.is_empty());
    assert!(
        !cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .contains_key(&service)
    );
    assert_eq!(rt.state.screen, Screen::Launcher);

    let fifo_service = "tablebricks.connection.greendale-fifo".to_owned();
    cred_backend.ops_log.lock().expect("ops_log").clear();
    *cred_backend.write_delay.lock().expect("write_delay") = Duration::from_millis(80);
    let worker = rt.state.worker.as_ref().expect("worker");
    let r1 = tb_core::RequestId::new(9001);
    let r2 = tb_core::RequestId::new(9002);
    worker.send(WorkerCmd::SaveCredential {
        req_id: r1,
        connection_id: saved_id,
        service: fifo_service.clone(),
        account: "jeff_winger".to_owned(),
        secret: "first-secret".to_owned(),
    });
    worker.send(WorkerCmd::SaveCredential {
        req_id: r2,
        connection_id: saved_id,
        service: fifo_service.clone(),
        account: "jeff_winger".to_owned(),
        secret: "second-secret".to_owned(),
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if cred_backend.ops_log.lock().expect("ops_log").len() >= 4 {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for serialized credential ops");
        std::thread::sleep(Duration::from_millis(10));
    }
    *cred_backend.write_delay.lock().expect("write_delay") = Duration::ZERO;
    assert_eq!(
        *cred_backend.ops_log.lock().expect("ops_log"),
        vec![
            format!("start_write:{fifo_service}:first-secret"),
            format!("write:{fifo_service}:first-secret"),
            format!("start_write:{fifo_service}:second-secret"),
            format!("write:{fifo_service}:second-secret"),
        ]
    );
    assert_eq!(
        cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .get(&fifo_service)
            .map(|(_, s)| s.as_str()),
        Some("second-secret")
    );
}

#[test]
fn pending_save_preserves_concurrent_recent_timestamp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("connections.json");
    let store = ConnectionStore::at(store_path.clone());
    store.save(&StoreData::default()).expect("seed empty store");

    let cluster = MockCluster::new(Duration::ZERO);
    let cred_backend = Arc::new(MockCredentialBackend::new());
    let cred_trait: Arc<dyn CredentialBackend> = cred_backend.clone();

    let mut state = AppState::init_in_memory(StoreData::default());
    state.persist_enabled = true;
    state.store_path = store_path;
    state.appearance = ColorScheme::Dark;
    state.worker = Some(
        WorkerBridge::spawn_with_connector_and_credentials(cluster.connector(), cred_trait)
            .expect("spawn worker"),
    );
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("greendale_pg");
            form.user = rune::TextEdit::new("troy_barnes");
            form.password = rune::TextEdit::new("human_beings");
            form.password_touched = true;
        }
        s.save_connection_form(true, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
            && rt
                .state
                .active_session()
                .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    let greendale_id = rt.state.connections[0].id;

    rt.update(|s, _| {
        s.connections[0].last_connected_at = None;
    });
    let mut reset_disk = store.load().expect("reload seeded store");
    reset_disk.connections[0].last_connected_at = None;
    store.save(&reset_disk).expect("save reset timestamp");

    *cred_backend.write_delay.lock().expect("write_delay") = Duration::from_millis(300);
    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("abed_pg");
            form.user = rune::TextEdit::new("abed_nadir");
            form.password = rune::TextEdit::new("cool_cool_cool");
            form.password_touched = true;
        }
        s.save_connection_form(false, tx);
    });
    assert!(rt.state.pending_profile_save.is_some());

    rt.update(|s, tx| s.reconnect_active(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .connections
            .iter()
            .find(|c| c.id == greendale_id)
            .and_then(|c| c.last_connected_at)
            .is_some()
    });
    assert!(
        rt.state.pending_profile_save.is_some(),
        "reconnect should finish while profile save is still pending"
    );

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none() && rt.state.connections.len() == 2
    });
    *cred_backend.write_delay.lock().expect("write_delay") = Duration::ZERO;

    assert!(
        rt.state
            .connections
            .iter()
            .find(|c| c.id == greendale_id)
            .and_then(|c| c.last_connected_at)
            .is_some(),
        "in-memory Recent timestamp should be preserved across pending save completion"
    );
    let reloaded = store.load().expect("reload after merged save");
    assert_eq!(reloaded.connections.len(), 2);
    assert!(
        reloaded
            .connections
            .iter()
            .find(|c| c.id == greendale_id)
            .and_then(|c| c.last_connected_at)
            .is_some(),
        "disk Recent timestamp should be persisted after pending save completion"
    );
}

#[test]
fn staged_edits_preserved_across_reload_close_db_switch_fk_jump_and_races() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);

    rt.update(|s, tx| {
        s.begin_cell_edit(RowKey::Existing(0), 2, tx);
    });
    rt.frame(0.2);
    rt.key(KeyEvent::from(Key::Text("Troy Updated".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.1);

    let (table_tab_id, schema, obj) = {
        let sess = rt.state.active_session().expect("session");
        let tab = sess.active_table_tab().expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        (tab.tab_id, tab.schema.clone(), tab.object_name.clone())
    };

    rt.update(|s, _| s.reload_active_tab());
    rt.frame(0.1);
    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        assert!(tab.diff_drawer_open);
        assert!(
            rt.state
                .status_notice
                .as_ref()
                .is_some_and(|n| n.message.contains("reloading table"))
        );
    }

    rt.update(|s, tx| {
        s.close_staged_diff_drawer();
        s.close_tab(table_tab_id, tx);
    });
    rt.frame(0.1);
    {
        let sess = rt.state.active_session().expect("session");
        assert!(sess.tabs.iter().any(|t| t.id == table_tab_id));
        let tab = sess.active_table_tab().expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        assert!(tab.diff_drawer_open);
        assert!(
            rt.state
                .status_notice
                .as_ref()
                .is_some_and(|n| n.message.contains("staged edits"))
        );
    }

    rt.update(|s, tx| {
        s.close_staged_diff_drawer();
        s.select_database("greendale_other".to_owned(), tx);
    });
    rt.frame(0.1);
    {
        let sess = rt.state.active_session().expect("session");
        let tab = sess.active_table_tab().expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        assert!(tab.diff_drawer_open);
        assert!(
            rt.state
                .status_notice
                .as_ref()
                .is_some_and(|n| n.message.contains("switching database"))
        );
    }

    let source_col = ColumnMeta {
        name: "student_id".to_owned(),
        data_type: "integer".to_owned(),
        udt_name: "int4".to_owned(),
        nullable: false,
        default_expr: None,
        is_primary_key: true,
        is_unique: true,
        comment: None,
        foreign_key: None,
    };
    rt.update(|s, tx| {
        s.close_staged_diff_drawer();
        s.open_new_query_tab(tx);
        s.jump_to_foreign_key(
            ForeignKeyRef::single("fk_student", "student_id", schema.clone(), obj.clone(), "student_id"),
            vec![FkLookupComponent {
                target_column: "student_id".to_owned(),
                source_col,
                value: CellValue::Int(1),
                raw_value: None,
            }],
            tx,
        );
    });
    rt.frame(0.1);
    {
        let sess = rt.state.active_session().expect("session");
        assert_eq!(sess.active_tab, Some(table_tab_id));
        let tab = sess.active_table_tab().expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        assert!(tab.applied_filter.is_none());
        assert!(tab.diff_drawer_open);
    }

    rt.update(|s, tx| {
        if let Some(tab) = s.active_session_mut().and_then(SessionState::active_table_tab_mut) {
            tab.committing = true;
            tab.commit_req_id = Some(tb_core::RequestId::new(999));
            tab.commit_staged_gen = Some(tab.staged_gen);
        }
        assert!(!s.insert_staged_row(tx));
        s.toggle_delete_row(RowKey::Existing(1));
        s.stage_cell_null(RowKey::Existing(0), 3);
        s.discard_staged_changes();
    });
    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.staged.update_count(), 1);
        assert_eq!(tab.staged.insert_count(), 0);
        assert_eq!(tab.staged.delete_count(), 0);
    }

    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt_worker = worker_runtime(&cluster);
    let conn_id = rt_worker.state.connections[0].id;
    rt_worker.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    rt_worker.update(|s, tx| s.select_object("public".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });

    *cluster
        .latest_session()
        .page_delay_once
        .lock()
        .expect("page_delay_once") = Some(Duration::from_millis(250));
    rt_worker.update(|s, _| {
        s.reload_active_tab();
        assert!(
            s.active_session()
                .and_then(SessionState::active_table_tab)
                .is_some_and(|t| t.page_loading)
        );
        s.toggle_delete_row(RowKey::Existing(0));
    });
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading)
    });
    let tab_after = rt_worker
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert_eq!(tab_after.staged.delete_count(), 1);

    rt_worker.update(|s, _| s.discard_staged_changes());
    *cluster
        .latest_session()
        .page_delay_once
        .lock()
        .expect("page_delay_once") = Some(Duration::from_millis(200));
    rt_worker.update(|s, _| {
        s.set_active_tab_page_size(100);
        s.toggle_delete_row(RowKey::Existing(0));
        s.discard_staged_changes();
    });
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading)
    });
    let page_after_discard = rt_worker
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .page
        .as_ref()
        .expect("updated page");
    assert_eq!(page_after_discard.limit, 100);

    *cluster
        .latest_session()
        .page_delay_once
        .lock()
        .expect("page_delay_once") = Some(Duration::from_millis(200));
    rt_worker.update(|s, _| s.set_active_tab_page_size(50));
    rt_worker.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading)
    });
    {
        let tab = rt_worker
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.page.as_ref().expect("old page").limit, 100);
        assert_eq!(tab.page_size, 100);
        assert_eq!(tab.staged.delete_count(), 1);
        assert_eq!(tab.pending_page.as_ref().expect("deferred page").limit, 50);
    }
    rt_worker.update(|s, _| s.discard_staged_changes());
    {
        let tab = rt_worker
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.page.as_ref().expect("applied deferred page").limit, 50);
        assert_eq!(tab.page_size, 50);
        assert!(tab.pending_page.is_none());
    }

    *cluster
        .latest_session()
        .page_delay_once
        .lock()
        .expect("page_delay_once") = Some(Duration::from_millis(200));
    rt_worker.update(|s, _| s.set_active_tab_page_size(25));
    rt_worker.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading)
    });
    rt_worker.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    {
        let tab = rt_worker
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.staged.delete_count(), 0);
        assert_eq!(tab.page.as_ref().expect("applied deferred page on undo").limit, 25);
        assert!(tab.pending_page.is_none());
    }

    let stale_sess = cluster.latest_session();
    *stale_sess.columns_delay_once.lock().expect("columns_delay_once") =
        Some(Duration::from_millis(250));
    *stale_sess.columns_override.lock().expect("columns_override") = Some(vec![
        tb_core::ColumnSummary {
            name: "stale_db_a_col".to_owned(),
            data_type: "text".to_owned(),
            nullable: false,
            is_primary_key: false,
        },
    ]);
    rt_worker.update(|s, _| {
        s.toggle_object_expand("public".to_owned(), "students".to_owned());
    });
    std::thread::sleep(Duration::from_millis(20));
    rt_worker.update(|s, tx| {
        s.select_database("greendale_idp_dev".to_owned(), tx);
    });
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|sess| {
            sess.pending_db_switch_req.is_none()
                && sess
                    .status
                    .as_connected()
                    .and_then(|c| c.active_database.as_deref())
                    == Some("greendale_idp_dev")
        })
    });
    rt_worker.update(|s, _| {
        s.toggle_object_expand("public".to_owned(), "students".to_owned());
    });
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|sess| sess.status.as_connected())
            .and_then(|c| c.expanded_columns.get(&("public".to_owned(), "students".to_owned())))
            .is_some_and(|st| matches!(st, tb_app::state::ColumnLoadState::Loaded(_)))
    });
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(50));
        rt_worker.frame(0.05);
    }
    let final_col_state = rt_worker
        .state
        .active_session()
        .and_then(|sess| sess.status.as_connected())
        .and_then(|c| c.expanded_columns.get(&("public".to_owned(), "students".to_owned())))
        .expect("expanded columns present");
    match final_col_state {
        tb_app::state::ColumnLoadState::Loaded(cols) => {
            assert!(cols.iter().any(|c| c.name == "student_id"));
            assert!(!cols.iter().any(|c| c.name == "stale_db_a_col"));
        }
        other => panic!("expected DB B loaded columns, got {other:?}"),
    }

    rt_worker.update(|s, tx| s.select_object("public".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });
    rt_worker.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    let race_sess = cluster.latest_session();
    let objects_before = race_sess.objects_calls.load(Ordering::Acquire);
    *race_sess
        .objects_delay_once
        .lock()
        .expect("objects_delay_once") = Some(Duration::from_millis(250));
    rt_worker.update(|s, _| s.reload_workspace());
    std::thread::sleep(Duration::from_millis(30));
    race_sess.set_half_open(true);
    cluster.set_fail_connect(Some(DbError::AuthFailed("Access denied".to_owned())));
    rt_worker.update(|s, _| s.toggle_object_expand("public".to_owned(), "campus_news".to_owned()));
    poll_until(&mut rt_worker, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Disconnected { .. }))
    });
    poll_until(&mut rt_worker, Duration::from_secs(3), |_| {
        race_sess.objects_calls.load(Ordering::Acquire) > objects_before
    });
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(25));
        rt_worker.frame(0.05);
    }
    let race_tab = rt_worker
        .state
        .active_session()
        .expect("session still present")
        .active_table_tab()
        .expect("table tab must survive late refresh after disconnect");
    assert_eq!(race_tab.staged.delete_count(), 1);
}

#[test]
fn profile_edits_bind_active_session_and_guard_pending_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("connections.json");
    let store = ConnectionStore::at(store_path.clone());

    let mut prof_ro = ConnectionProfile::new_postgres("greendale_ro", "greendale-a.local", "troy_barnes");
    prof_ro.safety = SafetyPolicy::ReadOnly;
    prof_ro.env = EnvTag::Production;
    prof_ro.password_mode = tb_core::PasswordMode::Keychain;

    let mut prof_cw = ConnectionProfile::new_postgres("greendale_cw", "studya.local", "abed_nadir");
    prof_cw.safety = SafetyPolicy::ConfirmWrites;
    prof_cw.env = EnvTag::Production;
    prof_cw.password_mode = tb_core::PasswordMode::Keychain;

    let initial_store = StoreData {
        connections: vec![prof_ro.clone(), prof_cw.clone()],
        ..StoreData::default()
    };
    store.save(&initial_store).expect("seed store");

    let cluster = MockCluster::new(Duration::ZERO);
    let cred_backend = Arc::new(MockCredentialBackend::new());
    cred_backend.secrets.lock().expect("secrets").insert(
        prof_ro.credential_service(),
        ("troy_barnes".to_owned(), "human_beings".to_owned()),
    );
    cred_backend.secrets.lock().expect("secrets").insert(
        prof_cw.credential_service(),
        ("abed_nadir".to_owned(), "cool_cool_cool".to_owned()),
    );
    let cred_trait: Arc<dyn CredentialBackend> = cred_backend.clone();

    let mut state = AppState::init_in_memory(initial_store);
    state.persist_enabled = true;
    state.store_path = store_path;
    state.appearance = ColorScheme::Dark;
    state.worker = Some(
        WorkerBridge::spawn_with_connector_and_credentials(cluster.connector(), cred_trait)
            .expect("spawn worker"),
    );
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    let ro_id = prof_ro.id;
    let cw_id = prof_cw.id;
    rt.update(|s, tx| s.start_or_focus_connection(ro_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    assert_eq!(cluster.connect_hosts(), vec!["greendale-a.local".to_owned()]);
    let gen_ro = rt
        .state
        .active_session()
        .expect("ro session")
        .active_connect_req_id;

    rt.update(|s, tx| s.open_edit_connection_form(ro_id, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(
            &rt.state.overlay,
            OverlayState::ConnectionForm(f) if !f.loading_credential
        )
    });
    rt.update(|s, tx| {
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.host = rune::TextEdit::new("greendale-b.local");
            form.password = rune::TextEdit::new("new_host_b_secret");
            form.password_touched = true;
            form.safety = SafetyPolicy::Unrestricted;
            form.env = EnvTag::Local;
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    rt.frame(0.1);
    assert!(rt.find("toolbar-apply-profile").is_some());
    {
        let sess = rt.state.active_session().expect("ro session");
        assert_eq!(sess.profile.host, "greendale-a.local");
        assert_eq!(sess.profile.safety, SafetyPolicy::ReadOnly);
        assert_eq!(sess.profile.env, EnvTag::Production);
        assert!(sess.profile_out_of_sync);
    }

    rt.update(|s, tx| s.select_object("public".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });
    rt.update(|s, tx| {
        assert!(!s.insert_staged_row(tx));
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.message.contains("Read-Only"))
        );
        s.open_new_query_tab(tx);
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new("DELETE FROM public.students;");
        }
        s.run_active_query(true);
    });
    rt.frame(0.1);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(|q| q.batch_error.as_deref())
            .is_some_and(|e| e.contains("Read-Only"))
    );

    let ro_mock = cluster.latest_session();
    ro_mock.set_disconnected(true);
    rt.update(|s, tx| {
        s.select_object("public".to_owned(), "students".to_owned(), tx);
        s.reload_active_tab();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
            && cluster.connect_hosts().len() >= 2
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("greendale-a.local")
    );
    assert_eq!(
        rt.state
            .active_session()
            .expect("ro session")
            .active_connect_req_id,
        gen_ro
    );

    rt.update(|s, tx| s.select_database("greendale_idp_dev".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|sess| {
            sess.pending_db_switch_req.is_none()
                && sess
                    .status
                    .as_connected()
                    .and_then(|c| c.active_database.as_deref())
                    == Some("greendale_idp_dev")
        })
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("greendale-a.local")
    );
    assert_eq!(
        cluster
            .connect_calls()
            .last()
            .and_then(|(pw, _)| pw.as_deref()),
        Some("human_beings")
    );

    let unsaved_q_tab = {
        rt.update(|s, tx| {
            s.open_new_query_tab(tx);
            if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
                q.editor = rune::TextEdit::new("SELECT 'unsaved_sql';");
            }
            s.disconnect_active(tx);
            s.start_or_focus_connection(ro_id, None, None, tx);
        });
        assert!(matches!(
            &rt.state.overlay,
            OverlayState::PasswordPrompt(p) if p.error.as_deref().is_some_and(|e| e.contains("Profile settings changed"))
        ));
        let connects_before_empty_submit = cluster.connect_count();
        rt.update(|s, tx| s.submit_password_prompt(tx));
        assert_eq!(cluster.connect_count(), connects_before_empty_submit);
        assert!(matches!(
            &rt.state.overlay,
            OverlayState::PasswordPrompt(p) if p.error.as_deref().is_some_and(|e| e.contains("Enter a password"))
        ));
        let sess = rt.state.active_session().expect("ro session");
        assert_eq!(sess.profile.host, "greendale-a.local");
        let q = sess.active_query_tab().expect("preserved query tab");
        assert_eq!(q.editor.text, "SELECT 'unsaved_sql';");
        q.tab_id
    };
    assert!(
        rt.state
            .active_session()
            .expect("ro session")
            .tabs
            .iter()
            .any(|t| t.id == unsaved_q_tab)
    );
    rt.update(|s, _| s.overlay = OverlayState::None);

    rt.update(|s, tx| s.start_or_focus_connection(cw_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| sess.profile.id == cw_id && matches!(sess.status, ConnectionState::Connected(_)))
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("studya.local")
    );
    let gen_cw = rt
        .state
        .active_session()
        .expect("cw session")
        .active_connect_req_id;

    rt.update(|s, tx| s.select_object("public".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });
    let cw_table_tab = rt
        .state
        .active_session()
        .expect("cw session")
        .active_tab
        .expect("table tab id");
    rt.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));

    rt.update(|s, tx| s.open_edit_connection_form(cw_id, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(
            &rt.state.overlay,
            OverlayState::ConnectionForm(f) if !f.loading_credential
        )
    });
    rt.update(|s, tx| {
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.name = rune::TextEdit::new("greendale_cw_renamed");
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    {
        let sess = rt.state.active_session().expect("cw session");
        assert_eq!(sess.profile.name, "greendale_cw_renamed");
        assert!(!sess.profile_out_of_sync);
        assert_eq!(sess.active_connect_req_id, gen_cw);
        assert_eq!(
            sess.active_table_tab().expect("table tab").staged.delete_count(),
            1
        );
    }

    let stale_safety_overlay = {
        rt.update(|s, tx| {
            s.open_new_query_tab(tx);
            if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
                q.editor = rune::TextEdit::new("DELETE FROM public.students;");
            }
            s.run_active_query(true);
        });
        let captured = match &rt.state.overlay {
            OverlayState::SafetyConfirm(m) => {
                let mut cloned = (**m).clone();
                cloned.destructive_ack = true;
                cloned
            }
            other => panic!("expected SafetyConfirm modal, got {other:?}"),
        };
        assert_eq!(captured.connect_req_id, gen_cw);
        rt.update(|s, _| s.overlay = OverlayState::None);
        captured
    };

    rt.update(|s, tx| s.open_edit_connection_form(cw_id, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(
            &rt.state.overlay,
            OverlayState::ConnectionForm(f) if !f.loading_credential
        )
    });
    rt.update(|s, tx| {
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.host = rune::TextEdit::new("studyb.local");
            form.safety = SafetyPolicy::Unrestricted;
            form.env = EnvTag::Local;
        }
        s.save_connection_form(true, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    {
        let sess = rt.state.active_session().expect("cw session");
        assert_eq!(sess.profile.host, "studya.local");
        assert_eq!(sess.active_connect_req_id, gen_cw);
        assert!(sess.profile_out_of_sync);
        assert_eq!(sess.active_tab, Some(cw_table_tab));
        let tab = sess.active_table_tab().expect("dirty table tab");
        assert_eq!(tab.staged.delete_count(), 1);
        assert!(tab.diff_drawer_open);
        assert!(
            rt.state
                .status_notice
                .as_ref()
                .is_some_and(|n| n.message.contains("staged edits"))
        );
    }

    rt.update(|s, tx| s.apply_updated_profile_to_active_session(tx));
    assert_eq!(
        rt.state.active_session().expect("cw session").profile.host,
        "studya.local"
    );

    rt.update(|s, tx| {
        s.discard_staged_changes();
        s.apply_updated_profile_to_active_session(tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|sess| {
            sess.active_connect_req_id != gen_cw
                && matches!(sess.status, ConnectionState::Connected(_))
        })
    });
    let studyb_mock = cluster.latest_session();
    {
        let sess = rt.state.active_session().expect("rebound cw session");
        assert_ne!(sess.active_connect_req_id, gen_cw);
        assert_eq!(sess.profile.host, "studyb.local");
        assert_eq!(sess.profile.safety, SafetyPolicy::Unrestricted);
        assert!(!sess.profile_out_of_sync);
        assert!(sess.tabs.is_empty());
        assert_eq!(
            cluster.connect_hosts().last().map(String::as_str),
            Some("studyb.local")
        );
    }

    rt.update(|s, _| {
        s.overlay = OverlayState::SafetyConfirm(Box::new(stale_safety_overlay));
        s.confirm_safety_modal();
    });
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.message.contains("Connection or safety policy changed")),
        "expected stale confirmation notice, got {:?}",
        rt.state.status_notice
    );
    assert_eq!(studyb_mock.sql_calls.load(Ordering::Acquire), 0);

    let mut prof_nokey =
        ConnectionProfile::new_postgres("greendale_nokey", "host-a.greendale.test", "chang");
    prof_nokey.password_mode = tb_core::PasswordMode::Keychain;
    let nokey_id = prof_nokey.id;
    rt.update(|s, _| {
        s.connections.push(prof_nokey.clone());
    });
    let mut updated_store = store.load().expect("reload store");
    updated_store.connections.push(prof_nokey);
    store.save(&updated_store).expect("save store with nokey");

    rt.update(|s, tx| s.start_or_focus_connection(nokey_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|sess| {
            sess.profile.id == nokey_id && matches!(sess.status, ConnectionState::Connected(_))
        })
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("host-a.greendale.test")
    );
    assert_eq!(
        cluster
            .connect_calls()
            .last()
            .and_then(|(pw, _)| pw.as_deref()),
        None
    );

    rt.update(|s, tx| s.open_edit_connection_form(nokey_id, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(
            &rt.state.overlay,
            OverlayState::ConnectionForm(f) if !f.loading_credential
        )
    });
    *cred_backend.write_delay.lock().expect("write_delay") = Duration::from_millis(250);
    let connects_before_pending = cluster.connect_count();
    rt.update(|s, tx| {
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.host = rune::TextEdit::new("host-b.greendale.test");
            form.password = rune::TextEdit::new("new_host_b_secret");
            form.password_touched = true;
        }
        s.save_connection_form(false, tx);
    });
    assert!(rt.state.pending_profile_save.is_some());
    rt.update(|s, tx| s.reconnect_active(tx));
    assert_eq!(cluster.connect_count(), connects_before_pending);
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.message.contains("pending profile save"))
    );

    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none()
    });
    *cred_backend.write_delay.lock().expect("write_delay") = Duration::ZERO;

    let nokey_mock = cluster.latest_session();
    nokey_mock.set_disconnected(true);
    rt.update(|s, tx| s.select_object("public".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
            && cluster.connect_count() > connects_before_pending
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("host-a.greendale.test")
    );
    assert_eq!(
        cluster
            .connect_calls()
            .last()
            .and_then(|(pw, _)| pw.as_deref()),
        None
    );
}

#[test]
fn nontransactional_tables_null_pk_and_stale_conflicts_guard_staged_edits() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy_barnes");
    mysql_profile.database = Some("greendale".to_owned());
    let mysql_id = mysql_profile.id;

    let sqlite_dir = tempfile::tempdir().expect("tempdir");
    let sqlite_profile =
        ConnectionProfile::new_sqlite("greendale_sqlite", sqlite_dir.path().join("identity.db"));
    let sqlite_id = sqlite_profile.id;

    let cluster = MockCluster::new(Duration::ZERO);
    let mut state = AppState::init_in_memory(StoreData {
        connections: vec![mysql_profile, sqlite_profile],
        ..StoreData::default()
    });
    state.appearance = ColorScheme::Dark;
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    rt.update(|s, tx| s.start_or_focus_connection(mysql_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });
    let mysql_mock = cluster.latest_session();
    *mysql_mock
        .table_tx_support
        .lock()
        .expect("table_tx_support") = TableTransactionSupport::Unsupported {
        engine: "MyISAM".to_owned(),
    };

    rt.update(|s, tx| s.select_object("greendale".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });
    rt.update(|s, _| {
        s.select_table_cell(RowKey::Existing(0), 1);
    });
    rt.frame(0.1);
    assert!(rt.find("table-nontransactional-banner").is_some());
    assert!(rt.elements().iter().any(|e| {
        e.text
            .as_deref()
            .is_some_and(|t| t.contains("MyISAM") && t.contains("non-transactional"))
    }));
    rt.update(|s, tx| {
        assert!(!s.insert_staged_row(tx));
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 1, tx));
        s.stage_cell_null(RowKey::Existing(0), 1);
        s.toggle_delete_row(RowKey::Existing(0));
    });
    let my_tab = rt
        .state
        .active_session()
        .expect("mysql session")
        .active_table_tab()
        .expect("mysql table tab");
    assert!(my_tab.staged.is_empty());
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.message.contains("MyISAM"))
    );
    assert_eq!(mysql_mock.tx_calls.load(Ordering::Acquire), 0);

    *mysql_mock
        .table_tx_support
        .lock()
        .expect("table_tx_support") = TableTransactionSupport::Supported;
    rt.update(|s, tx| s.select_object("greendale".to_owned(), "grades".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.object_name == "grades" && !t.page_loading && t.page.is_some())
    });
    rt.frame(0.1);
    assert!(rt.find("table-nontransactional-banner").is_none());

    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx));
        if let Some(tab) = s.active_session_mut().and_then(SessionState::active_table_tab_mut)
            && let Some(ref mut edit) = tab.editing_cell
        {
            edit.edit = rune::TextEdit::new("Dean Pelton");
        }
        s.commit_inline_cell_edit();
    });
    *mysql_mock
        .fail_next_staged_commit
        .lock()
        .expect("fail_next_staged_commit") = Some(DbError::NonTransactionalTable {
        support: TableTransactionSupport::Unsupported {
            engine: "MyISAM".to_owned(),
        },
        message: "Table `greendale`.`grades` uses non-transactional storage engine 'MyISAM'; staged commits require a transactional engine (such as InnoDB).".to_owned(),
    });
    rt.update(|s, _| s.commit_staged_changes());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.committing)
    });
    rt.frame(0.1);
    let grades_tab = rt
        .state
        .active_session()
        .expect("mysql session")
        .active_table_tab()
        .expect("grades table tab");
    assert_eq!(
        grades_tab.transaction_support(),
        TableTransactionSupport::Unsupported {
            engine: "MyISAM".to_owned(),
        }
    );
    assert_eq!(grades_tab.staged.update_count(), 1);
    assert!(grades_tab.diff_drawer_open);
    assert!(
        grades_tab
            .commit_error
            .as_deref()
            .is_some_and(|e| e.contains("MyISAM"))
    );
    assert!(rt.find("table-nontransactional-banner").is_some());
    rt.update(|s, tx| {
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 1, tx));
    });

    rt.update(|s, tx| s.start_or_focus_connection(sqlite_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().is_some_and(|sess| {
            sess.profile.id == sqlite_id && matches!(sess.status, ConnectionState::Connected(_))
        })
    });
    let sqlite_mock = cluster.latest_session();
    *sqlite_mock.rows_override.lock().expect("rows_override") = Some(vec![
        vec![CellValue::Null, CellValue::Text("Nullable Chang".to_owned())],
        vec![CellValue::Int(1), CellValue::Text("Troy Barnes".to_owned())],
    ]);
    *sqlite_mock
        .raw_rows_override
        .lock()
        .expect("raw_rows_override") = Some(vec![
        vec![
            RawCellValue::Sqlite(SqliteRawValue::Null),
            RawCellValue::Sqlite(SqliteRawValue::Text("Nullable Chang".to_owned())),
        ],
        vec![
            RawCellValue::Sqlite(SqliteRawValue::Integer(1)),
            RawCellValue::Sqlite(SqliteRawValue::Text("Troy Barnes".to_owned())),
        ],
    ]);

    rt.update(|s, tx| s.select_object("main".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });

    rt.update(|s, tx| {
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 1, tx));
        s.toggle_delete_row(RowKey::Existing(0));
    });
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.message.contains("NULL")),
        "expected NULL PK rejection notice, got {:?}",
        rt.state.status_notice
    );
    assert!(
        rt.state
            .active_session()
            .expect("sqlite session")
            .active_table_tab()
            .expect("sqlite tab")
            .staged
            .is_empty()
    );

    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(1), 1, tx));
        if let Some(tab) = s.active_session_mut().and_then(SessionState::active_table_tab_mut)
            && let Some(ref mut edit) = tab.editing_cell
        {
            edit.edit = rune::TextEdit::new("Troy 'T-Bone' Barnes");
        }
        s.commit_inline_cell_edit();
    });
    *sqlite_mock
        .fail_next_staged_commit
        .lock()
        .expect("fail_next_staged_commit") = Some(DbError::StaleRowConflict(
        "Staged update (student_id=1) matched 0 rows: the row was modified or deleted since it was loaded."
            .to_owned(),
    ));
    rt.update(|s, _| s.commit_staged_changes());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.committing)
    });

    let sl_tab = rt
        .state
        .active_session()
        .expect("sqlite session")
        .active_table_tab()
        .expect("sqlite tab");
    assert_eq!(sl_tab.staged.update_count(), 1);
    assert!(sl_tab.diff_drawer_open);
    assert!(
        sl_tab
            .commit_error
            .as_deref()
            .is_some_and(|e| e.contains("matched 0 rows"))
    );
    assert_eq!(sqlite_mock.tx_calls.load(Ordering::Acquire), 1);
}

#[test]
fn failed_filter_keeps_the_displayed_page_and_never_leaks_into_navigation() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);
    connect_select_db_schema_and_students(&mut rt);
    let db = cluster.latest_session();
    let wait = |rt: &mut Runtime<AppState>| {
        poll_until(rt, Duration::from_secs(3), |rt| {
            rt.state.active_session().and_then(SessionState::active_table_tab).is_some_and(|t| !t.page_loading)
        });
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
    };
    let displayed = |rt: &Runtime<AppState>| {
        rt.state.active_session().and_then(SessionState::active_table_tab).expect("table").page_request()
    };
    rt.update(|s, _| {
        *s.active_filter_input_mut() = rune::TextEdit::new("student_id > 0");
        s.apply_active_tab_filter();
    });
    wait(&mut rt);
    rt.update(|s, _| s.sort_active_tab("student_id".into(), false));
    wait(&mut rt);
    rt.update(|s, _| {
        let tab = s.active_session_mut().and_then(SessionState::active_table_tab_mut).expect("table");
        tab.page.as_mut().expect("page").has_more = true;
        s.paginate_active_tab(true);
    });
    wait(&mut rt);
    let original = displayed(&rt);
    assert_eq!(original.filter_where.as_deref(), Some("student_id > 0"));
    assert_eq!(original.offset, original.limit);
    assert!(!original.sort.as_ref().expect("sort").ascending);

    db.set_fail_next_page(true);
    rt.update(|s, _| {
        *s.active_filter_input_mut() = rune::TextEdit::new("1/0 = 1");
        s.apply_active_tab_filter();
        let tab = s.active_session().and_then(SessionState::active_table_tab).expect("table");
        assert!(tab.page_loading);
        assert_eq!(tab.page_request(), original);
        s.sort_active_tab("full_name".into(), true);
        s.reload_active_tab();
    });
    wait(&mut rt);
    assert_eq!(displayed(&rt), original);
    assert!(has_text(&rt, "Filter failed · showing previous rows"));
    click_button_by_label(&mut rt, "Dismiss filter error");
    settle_frames(&mut rt);
    let session = rt.state.active_session().expect("session");
    assert!(session.active_tab().expect("tab").has_error());
    let tab = session.active_table_tab().expect("table");
    assert!(matches!(tab.filter_error, Some(tb_app::state::FilterError::Dismissed)), "did not click");
    assert_eq!(tab.filter_input.text, "1/0 = 1");
    assert_eq!(tab.page.as_ref().expect("page").offset, original.offset);
    assert!(has_text(&rt, "Filter failed · showing previous rows"));
    assert!(!rt.elements().iter().any(|e| !e.exiting && e.label.as_deref() == Some("Dismiss filter error")));

    db.set_fail_next_page(true);
    rt.update(|s, _| s.reload_active_tab());
    wait(&mut rt);
    assert_eq!(db.last_page_requests.lock().expect("requests").last(), Some(&original));
    assert!(has_text(&rt, "Refresh failed · showing previous rows"));
    click_button_by_label(&mut rt, "Retry");
    wait(&mut rt);
    assert!(rt.find("table-refresh-error").is_none());
    assert!(has_text(&rt, "Filter failed · showing previous rows"));

    db.set_fail_next_page(true);
    rt.update(|s, _| s.sort_active_tab("full_name".into(), true));
    wait(&mut rt);
    assert_eq!(displayed(&rt), original);
    assert_eq!(db.last_page_requests.lock().expect("requests").last().expect("sort").filter_where, original.filter_where);
    rt.update(|s, _| s.paginate_active_tab(false));
    wait(&mut rt);
    assert_eq!(displayed(&rt), PageRequest { offset: 0, ..original.clone() });
    assert_eq!(db.last_page_requests.lock().expect("requests").last(), Some(&displayed(&rt)));
    assert!(has_text(&rt, "Filter failed · showing previous rows"));
    let before_restore = db.page_calls.load(Ordering::Acquire);
    click_button_by_label(&mut rt, "Restore filter");
    settle_frames(&mut rt);
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert_eq!(tab.filter_input.text, "student_id > 0");
    assert!(tab.filter_error.is_none());
    assert!(rt.elements().iter().any(|e| e.focused && e.path.contains("table-filter-input")));
    assert_eq!(db.page_calls.load(Ordering::Acquire), before_restore);

    // A locally rejected edit supersedes an earlier request even without another worker round trip.
    rt.update(|s, _| {
        s.clear_active_tab_filter();
        assert!(s.active_session().and_then(SessionState::active_table_tab).is_some_and(|t| t.page_loading));
        *s.active_filter_input_mut() = rune::TextEdit::new("student_id = 1; SELECT 2");
        s.apply_active_tab_filter();
        let tab = s.active_session().and_then(SessionState::active_table_tab).expect("table");
        assert!(tab.latest_page_req.is_none());
        assert!(!tab.page_loading);
    });
    wait(&mut rt);
    assert_eq!(displayed(&rt).filter_where, original.filter_where);
    assert!(has_text(&rt, "Filter failed · showing previous rows"));

    click_button_by_label(&mut rt, "Clear SQL filter");
    wait(&mut rt);
    assert_eq!(displayed(&rt).filter_where, None);
    assert_eq!(db.last_page_requests.lock().expect("requests").last(), Some(&displayed(&rt)));
    assert!(rt.find("table-filter-error").is_none());
    let calls = db.page_calls.load(Ordering::Acquire);
    rt.update(|s, _| {
        s.select_table_cell(RowKey::Existing(0), 1);
        *s.active_filter_input_mut() = rune::TextEdit::new("student_id >");
    });
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Clear SQL filter");
    settle_frames(&mut rt);
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert!(tab.filter_input.text.is_empty() && !tab.page_loading);
    assert_eq!(tab.selection.row(), Some(RowKey::Existing(0)));
    assert_eq!(db.page_calls.load(Ordering::Acquire), calls);
}

#[test]
fn deferred_filter_survives_commit_and_disconnected_refresh_preserves_edits() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);
    connect_select_db_schema_and_students(&mut rt);
    let db = cluster.latest_session();
    let filter = "student_id > 0";
    rt.update(|s, _| {
        *s.active_filter_input_mut() = rune::TextEdit::new(filter);
        s.apply_active_tab_filter();
        s.toggle_delete_row(RowKey::Existing(0));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_table_tab).is_some_and(|t| t.pending_page.is_some())
    });
    rt.update(|s, _| s.commit_staged_changes());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.committing && !t.staged.has_changes() && !t.page_loading)
    });
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert_eq!(tab.applied_filter.as_deref(), Some(filter));
    assert_eq!(db.last_page_requests.lock().expect("requests").last(), Some(&tab.page_request()));

    db.set_disconnect_next_page(true);
    rt.update(|s, _| {
        s.reload_active_tab();
        s.toggle_delete_row(RowKey::Existing(0));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_table_tab).is_some_and(|t| t.reload_on_reconnect)
    });
    rt.update(|s, tx| assert!(dispatch_action(s, Action::Reconnect, tx)));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(|s| s.status.as_connected()).is_some()
    });
    let tab = rt.state.active_session().and_then(SessionState::active_table_tab).expect("table");
    assert_eq!(tab.staged.delete_count(), 1);
    assert!(tab.page_error.is_none());
    assert!(tab.filter_error.is_none());
}

#[test]
fn table_filters_enforce_safety_no_filter_retry_and_destructive_ddl_confirm() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);

    let before_pages = cluster.latest_session().page_calls.load(Ordering::Acquire);
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("students table tab");
        tab.filter_input = rune::TextEdit::new("1=1; DROP TABLE study_room.students");
        s.apply_active_tab_filter();
    });
    rt.frame(0.05);
    {
        let tab = rt
            .state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .expect("students tab");
        assert!(tab.filter_error.is_some());
        assert!(tab.applied_filter.is_none());
    }
    assert_eq!(
        cluster.latest_session().page_calls.load(Ordering::Acquire),
        before_pages
    );

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("students table tab");
        tab.filter_input = rune::TextEdit::new("student_id = 1");
        s.apply_active_tab_filter();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| {
                !t.page_loading && t.applied_filter.as_deref() == Some("student_id = 1")
            })
    });

    let connects = cluster.connect_count();
    let filtered_sess = cluster.latest_session();
    filtered_sess.set_disconnect_next_page(true);
    let before_mid_flight = filtered_sess.page_calls.load(Ordering::Acquire);
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("students table tab");
        tab.filter_input = rune::TextEdit::new("student_id = 2");
        s.apply_active_tab_filter();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.reload_on_reconnect)
    });
    assert_eq!(cluster.connect_count(), connects);
    assert_eq!(
        filtered_sess.page_calls.load(Ordering::Acquire),
        before_mid_flight + 1
    );
    assert!(
        rt.state
            .active_session()
            .is_some_and(|s| s.status.as_connected().is_none())
    );

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::Reconnect, tx));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
            && rt
                .state
                .active_session()
                .and_then(SessionState::active_table_tab)
                .is_some_and(|t| !t.page_loading && !t.reload_on_reconnect)
    });
    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        let sess = s.active_session_mut().expect("session");
        sess.profile.env = EnvTag::Production;
        sess.profile.safety = SafetyPolicy::Unrestricted;
        let q = sess.active_query_tab_mut().expect("query tab");
        q.editor = rune::TextEdit::new("ALTER TABLE study_room.students DROP COLUMN full_name;");
        s.run_active_query(true);
    });
    rt.frame(0.2);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::SafetyConfirm(ref m) if m.is_destructive && !m.destructive_ack
    ));
    assert!(rt.find("safety-confirm-modal-dialog").is_some());
}

#[test]
fn mysql_table_filter_uses_grid_quote_mode_independent_of_editor_mode() {
    let mut mysql_profile = ConnectionProfile::new_mysql("greendale_mysql", "127.0.0.1", "troy");
    mysql_profile.database = Some("greendale".to_owned());
    mysql_profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = mysql_profile.id;

    let store = StoreData {
        connections: vec![mysql_profile],
        ..StoreData::default()
    };
    let mut state = AppState::init_in_memory(store);
    let cluster = MockCluster::new(Duration::ZERO);
    *cluster.mysql_quote_mode.lock().expect("mysql_quote_mode lock") = Some(MysqlQuoteMode::DEFAULT);
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });
    rt.update(|s, _| s.select_schema("study_room".to_owned()));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| {
                c.active_schema.as_deref() == Some("study_room")
                    && c.objects.iter().any(|o| o.name == "students")
            })
    });

    let (sx, sy) = rt
        .find("sidebar/obj/study_room.students")
        .expect("students sidebar item");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.is_some())
    });

    let sess_mock = cluster.latest_session();
    sess_mock.set_mysql_grid_quote_mode(Some(MysqlQuoteMode::DEFAULT));
    *sess_mock
        .mysql_quote_mode
        .lock()
        .expect("mysql_quote_mode lock") = Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES);

    let students_tab_id = rt
        .state
        .active_session()
        .expect("session")
        .active_tab
        .expect("students tab id");
    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        let q = s
            .active_session_mut()
            .and_then(SessionState::active_query_tab_mut)
            .expect("query tab");
        q.editor = rune::TextEdit::new("SELECT 1;");
        assert!(s.run_active_query(true));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        !rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| q.running)
    });

    rt.update(|s, tx| {
        s.activate_tab(students_tab_id, tx);
    });
    rt.frame(0.05);
    {
        let sess = rt.state.active_session().expect("session");
        assert_eq!(sess.mysql_quote_mode(), Some(MysqlQuoteMode::NO_BACKSLASH_ESCAPES));
        assert_eq!(sess.mysql_grid_quote_mode(), Some(MysqlQuoteMode::DEFAULT));
    }

    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("students table tab");
        tab.filter_input = rune::TextEdit::new("full_name = 'Troy\\'s'");
        s.apply_active_tab_filter();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| {
                !t.page_loading && t.applied_filter.as_deref() == Some("full_name = 'Troy\\'s'")
            })
    });
    let tab = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("students tab");
    assert!(tab.filter_error.is_none());

    sess_mock.set_mysql_grid_quote_mode(None);
    rt.update(|s, _| {
        if let Some(sess) = s.active_session_mut()
            && let tb_app::state::ConnectionState::Connected(ref mut data) = sess.status
        {
            data.mysql_grid_quote_mode = None;
        }
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("students table tab");
        tab.filter_input = rune::TextEdit::new("full_name = 'Troy\\'s' AND student_id = 1");
        s.apply_active_tab_filter();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| {
                !t.page_loading
                    && t.applied_filter.as_deref() == Some("full_name = 'Troy\\'s' AND student_id = 1")
            })
    });
    let tab = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("students tab");
    assert!(tab.filter_error.is_none());
}

#[test]
fn composite_fk_navigation_uses_full_key_and_disables_partial_null_or_unresolved() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let sess_mock = cluster.latest_session();

    let comp_fk = ForeignKeyRef {
        constraint_name: "students_section_fk".to_owned(),
        target_schema: "study_room".to_owned(),
        target_table: "courses".to_owned(),
        source_columns: vec!["course_code".to_owned(), "term".to_owned()],
        target_columns: vec!["code".to_owned(), "semester".to_owned()],
    };
    let unresolved_fk = ForeignKeyRef {
        constraint_name: "students_unresolved_fk".to_owned(),
        target_schema: "study_room".to_owned(),
        target_table: "broken_parent".to_owned(),
        source_columns: vec!["broken_ref".to_owned()],
        target_columns: Vec::new(),
    };

    let cols = vec![
        ColumnMeta {
            name: "course_code".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: true,
            is_unique: false,
            comment: None,
            foreign_key: Some(comp_fk.clone()),
        },
        ColumnMeta {
            name: "term".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: true,
            is_unique: false,
            comment: None,
            foreign_key: Some(comp_fk.clone()),
        },
        ColumnMeta {
            name: "broken_ref".to_owned(),
            data_type: "integer".to_owned(),
            udt_name: "int4".to_owned(),
            nullable: true,
            default_expr: None,
            is_primary_key: false,
            is_unique: false,
            comment: None,
            foreign_key: Some(unresolved_fk.clone()),
        },
    ];
    *sess_mock
        .table_columns_override
        .lock()
        .expect("table_columns_override") = Some(cols);
    *sess_mock.rows_override.lock().expect("rows_override") = Some(vec![
        vec![
            CellValue::Text("SPAN-101".to_owned()),
            CellValue::Text("Fall".to_owned()),
            CellValue::Int(7),
        ],
        vec![
            CellValue::Text("FILM-201".to_owned()),
            CellValue::Null,
            CellValue::Int(8),
        ],
    ]);
    *sess_mock.fk_peek_override.lock().expect("fk_peek_override") = Some((
        vec![
            ColumnMeta {
                name: "code".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "semester".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "room".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
        ],
        Some(vec![
            CellValue::Text("SPAN-101".to_owned()),
            CellValue::Text("Fall".to_owned()),
            CellValue::Text("Study Room F".to_owned()),
        ]),
    ));

    rt.update(|s, _| s.reload_active_tab());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.as_ref().is_some_and(|p| p.columns.len() == 3))
    });
    rt.frame(0.1);

    let comps_row0 = {
        let tab = rt
            .state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .expect("students tab");
        assert_eq!(tab.resolve_fk_for_row(&comp_fk, RowKey::Existing(1)), None);
        assert_eq!(tab.resolve_fk_for_row(&unresolved_fk, RowKey::Existing(0)), None);
        tab.resolve_fk_for_row(&comp_fk, RowKey::Existing(0))
            .expect("row 0 composite FK resolved")
    };
    if !rt
        .state
        .active_session()
        .expect("session")
        .inspector_pane
        .is_open()
    {
        rt.key(KeyEvent {
            key: Key::Command('3'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
    }
    rt.update(|s, _| s.select_active_tab_row("r-0"));
    rt.frame(0.1);

    assert!(rt.find("fk-peek-r-0-0").is_some());
    assert!(rt.find("fk-peek-r-0-2").is_none(), "unresolved FK button must be hidden");
    assert!(rt.find("fk-peek-r-1-0").is_none(), "partial NULL FK button must be hidden");
    assert!(rt.find("inspector/fk/0").is_some());
    assert!(rt.find("inspector/fk/2").is_none());

    rt.update(|s, _| s.select_active_tab_row("r-1"));
    rt.frame(0.05);
    assert!(rt.find("inspector/fk/0").is_none());
    rt.update(|s, _| s.select_active_tab_row("r-0"));
    rt.frame(0.05);

    rt.update(|s, _| {
        s.open_fk_peek("fk-peek-r-0-0".to_owned(), comp_fk.clone(), comps_row0.clone());
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .and_then(|t| t.fk_peek.as_ref())
            .is_some_and(|p| !p.loading && p.result.is_some())
    });
    rt.frame(0.1);
    assert!(has_text(&rt, "Study Room F"));
    let (_, sent_comps) = sess_mock
        .last_fk_lookup
        .lock()
        .expect("last_fk_lookup")
        .clone()
        .expect("fetch_fk_row called");
    assert_eq!(sent_comps.len(), 2);
    assert_eq!(sent_comps[0].target_column, "code");
    assert_eq!(sent_comps[1].target_column, "semester");

    let (jx, jy) = rt.find("fk-peek-open-tab-btn").expect("Open in Tab button");
    rt.pointer_down(jx, jy);
    rt.pointer_up(jx, jy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.object_name == "courses" && !t.page_loading)
    });
    let jumped_tab = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("courses tab");
    assert_eq!(
        jumped_tab.applied_filter.as_deref(),
        Some("\"code\" = 'SPAN-101' AND \"semester\" = 'Fall'")
    );
}

#[test]
fn recovered_out_of_range_page_updates_tab_offset_readout_and_reload_request() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let sess_mock = cluster.latest_session();
    let cols = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .and_then(|t| t.columns())
        .expect("columns")
        .to_vec();

    *sess_mock.page_override.lock().expect("page_override") = Some(TablePage {
        columns: cols.clone(),
        foreign_keys: Vec::new(),
        rows: vec![vec![CellValue::Int(5), CellValue::Text("Jeff Winger".to_owned())]],
        raw_rows: Vec::new(),
        transaction_support: TableTransactionSupport::Supported,
        offset: 4,
        limit: 2,
        total_rows_estimate: Some(5),
        total_is_exact: true,
        has_more: false,
        elapsed_ms: 2,
    });
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        tab.page_size = 2;
        tab.offset = 10;
        s.reload_active_tab();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.offset == 4)
    });
    rt.frame(0.05);

    {
        let tab = rt
            .state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .expect("table tab");
        assert_eq!(tab.offset, 4);
        assert_eq!(tab.page_request().offset, 4);
    }
    assert!(has_text(&rt, "5–5 of 5 rows · 2 ms"));

    *sess_mock.page_override.lock().expect("page_override") = Some(TablePage {
        columns: cols,
        foreign_keys: Vec::new(),
        rows: Vec::new(),
        raw_rows: Vec::new(),
        transaction_support: TableTransactionSupport::Supported,
        offset: 0,
        limit: 2,
        total_rows_estimate: Some(0),
        total_is_exact: true,
        has_more: false,
        elapsed_ms: 1,
    });
    rt.update(|s, _| s.reload_active_tab());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.offset == 0)
    });
    rt.frame(0.05);

    {
        let reqs = sess_mock.last_page_requests.lock().expect("last_page_requests");
        assert_eq!(reqs.last().expect("last reload request").offset, 4);
    }
    let tab = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab");
    assert_eq!(tab.offset, 0);
    assert_eq!(tab.page_request().offset, 0);
    assert!(has_text(&rt, "0 rows · 1 ms"));
}

#[test]
fn overlapping_fks_and_lossless_raw_fk_resolution_in_grid_peek_inspector_and_structure() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let sess_mock = cluster.latest_session();

    let fk_term = ForeignKeyRef::single("fk_term", "term", "study_room", "terms", "term");
    let fk_code = ForeignKeyRef::single("fk_code", "course_code", "study_room", "courses", "code");
    let fk_section = ForeignKeyRef {
        constraint_name: "fk_section".to_owned(),
        target_schema: "study_room".to_owned(),
        target_table: "course_sections".to_owned(),
        source_columns: vec!["term".to_owned(), "course_code".to_owned()],
        target_columns: vec!["term".to_owned(), "code".to_owned()],
    };
    let fk_flag = ForeignKeyRef::single("fk_flag", "flag", "study_room", "bool_parents", "flag");

    let cols = vec![
        ColumnMeta {
            name: "term".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: true,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_term.clone()),
        },
        ColumnMeta {
            name: "course_code".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: true,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_code.clone()),
        },
        ColumnMeta {
            name: "flag".to_owned(),
            data_type: "BOOLEAN".to_owned(),
            udt_name: "boolean".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: false,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_flag.clone()),
        },
    ];
    *sess_mock.table_columns_override.lock().expect("table_columns_override") = Some(cols);
    *sess_mock.foreign_keys_override.lock().expect("foreign_keys_override") = Some(vec![
        fk_term.clone(),
        fk_code.clone(),
        fk_section.clone(),
        fk_flag.clone(),
    ]);
    *sess_mock.rows_override.lock().expect("rows_override") = Some(vec![vec![
        CellValue::Text("Fall".to_owned()),
        CellValue::Text("SPAN-101".to_owned()),
        CellValue::Bool(true),
    ]]);
    *sess_mock.raw_rows_override.lock().expect("raw_rows_override") = Some(vec![vec![
        RawCellValue::Sqlite(SqliteRawValue::Text("Fall".to_owned())),
        RawCellValue::Sqlite(SqliteRawValue::Text("SPAN-101".to_owned())),
        RawCellValue::Sqlite(SqliteRawValue::Text("true".to_owned())),
    ]]);
    *sess_mock.fk_peek_override.lock().expect("fk_peek_override") = Some((
        vec![
            ColumnMeta {
                name: "term".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "code".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "room".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
        ],
        Some(vec![
            CellValue::Text("Fall".to_owned()),
            CellValue::Text("SPAN-101".to_owned()),
            CellValue::Text("Study Room F".to_owned()),
        ]),
    ));

    rt.update(|s, _| s.reload_active_tab());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| {
                !t.page_loading
                    && !t.structure_loading
                    && t.page.as_ref().is_some_and(|p| p.foreign_keys.len() == 4)
                    && t.structure.as_ref().is_some_and(|st| st.foreign_keys.len() == 4)
            })
    });
    if !rt
        .state
        .active_session()
        .expect("session")
        .inspector_pane
        .is_open()
    {
        rt.key(KeyEvent {
            key: Key::Command('3'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
    }
    rt.update(|s, _| s.select_active_tab_row("r-0"));
    rt.frame(0.1);

    assert!(rt.find("inspector/fk/0").is_some());
    assert!(rt.find("inspector/fk/0/1").is_some());

    let (px, py) = rt.find("fk-peek-r-0-0").expect("grid fk peek button");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .and_then(|t| t.fk_peek.as_ref())
            .is_some_and(|p| !p.loading)
    });
    rt.frame(0.1);
    assert!(rt.find("fk-peek-choice/0").is_some());
    let (cx, cy) = rt.find("fk-peek-choice/1").expect("composite FK choice button");
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .and_then(|t| t.fk_peek.as_ref())
            .is_some_and(|p| !p.loading && p.fk == fk_section)
    });
    let (sent_fk, sent_comps) = sess_mock
        .last_fk_lookup
        .lock()
        .expect("last_fk_lookup")
        .clone()
        .expect("fetch_fk_row called for choice");
    assert_eq!(sent_fk, fk_section);
    assert_eq!(sent_comps.len(), 2);

    rt.update(|s, _| {
        s.close_fk_peek();
        if let Some(tab) = s.active_session_mut().and_then(SessionState::active_table_tab_mut) {
            tab.view_mode = TableViewMode::Structure;
        }
    });
    rt.frame(0.1);
    assert!(
        rt.elements().iter().any(|e| {
            e.text.as_deref().is_some_and(|text| {
                text.contains("FK → study_room.terms.term")
                    && text.contains("FK → study_room.course_sections (term, code)")
            })
        }),
        "Structure view should render both overlapping FKs for `term`"
    );

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("session");
        sess.profile.engine = DbEngine::Sqlite;
        let tab = sess.active_table_tab_mut().expect("table tab");
        tab.engine = DbEngine::Sqlite;
        tab.view_mode = TableViewMode::Data;
        let raw_comps = tab
            .resolve_fk_for_row(&fk_flag, RowKey::Existing(0))
            .expect("resolve raw flag FK");
        assert_eq!(
            build_fk_where_clause_for_engine(DbEngine::Sqlite, &fk_flag, &raw_comps),
            Some("\"flag\" = 'true'".to_owned())
        );

        let existing_row = tab.page.as_ref().expect("page").rows[0].clone();
        tab.staged
            .stage_cell_edit(0, &existing_row, 2, StagedCellValue::Literal("false".to_owned()));
        let edited_comps = tab
            .resolve_fk_for_row(&fk_flag, RowKey::Existing(0))
            .expect("resolve edited flag FK");
        assert!(edited_comps[0].raw_value.is_none());
        assert_eq!(
            build_fk_where_clause_for_engine(DbEngine::Sqlite, &fk_flag, &edited_comps),
            Some("\"flag\" = 0".to_owned())
        );
    });
}

#[test]
fn overlapping_fks_on_same_target_disambiguate_source_columns() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    rt.frame(0.0);

    connect_select_db_schema_and_students(&mut rt);
    let sess_mock = cluster.latest_session();

    let fk_home = ForeignKeyRef {
        constraint_name: "fk_home_room".to_owned(),
        target_schema: "study_room".to_owned(),
        target_table: "rooms".to_owned(),
        source_columns: vec!["school".to_owned(), "home_room".to_owned()],
        target_columns: vec!["school".to_owned(), "room".to_owned()],
    };
    let fk_work = ForeignKeyRef {
        constraint_name: "fk_work_room".to_owned(),
        target_schema: "study_room".to_owned(),
        target_table: "rooms".to_owned(),
        source_columns: vec!["school".to_owned(), "work_room".to_owned()],
        target_columns: vec!["school".to_owned(), "room".to_owned()],
    };

    let cols = vec![
        ColumnMeta {
            name: "school".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: true,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_home.clone()),
        },
        ColumnMeta {
            name: "home_room".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: false,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_home.clone()),
        },
        ColumnMeta {
            name: "work_room".to_owned(),
            data_type: "text".to_owned(),
            udt_name: "text".to_owned(),
            nullable: false,
            default_expr: None,
            is_primary_key: false,
            is_unique: false,
            comment: None,
            foreign_key: Some(fk_work.clone()),
        },
    ];
    *sess_mock.table_columns_override.lock().expect("table_columns_override") = Some(cols);
    *sess_mock.foreign_keys_override.lock().expect("foreign_keys_override") =
        Some(vec![fk_home, fk_work]);
    *sess_mock.rows_override.lock().expect("rows_override") = Some(vec![vec![
        CellValue::Text("Greendale".to_owned()),
        CellValue::Text("Room F".to_owned()),
        CellValue::Text("AC Annex".to_owned()),
    ]]);

    rt.update(|s, _| s.reload_active_tab());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| !t.page_loading && t.page.as_ref().is_some_and(|p| p.foreign_keys.len() == 2))
    });
    if !rt
        .state
        .active_session()
        .expect("session")
        .inspector_pane
        .is_open()
    {
        rt.key(KeyEvent {
            key: Key::Command('3'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
    }
    rt.update(|s, _| s.select_active_tab_row("r-0"));
    rt.frame(0.1);

    assert!(has_text(&rt, "→ rooms (school, home_room → school, room)"));
    assert!(has_text(&rt, "→ rooms (school, work_room → school, room)"));

    let (px, py) = rt.find("fk-peek-r-0-0").expect("grid fk peek button");
    rt.pointer_down(px, py);
    rt.pointer_up(px, py);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .and_then(|t| t.fk_peek.as_ref())
            .is_some_and(|p| !p.loading)
    });
    rt.frame(0.1);
    assert!(has_text(&rt, "rooms (school, home_room → school, room)"));
    assert!(has_text(&rt, "rooms (school, work_room → school, room)"));
}

fn editable_students_query() -> Runtime<AppState> {
    let mut profile = ConnectionProfile::new_sqlite("Greendale SQLite", ":memory:");
    profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = profile.id;

    let mut state = AppState::init_in_memory(StoreData {
        version: tb_core::storage::STORE_SCHEMA_VERSION,
        folders: Vec::new(),
        connections: vec![profile],
    });
    state.appearance = ColorScheme::Dark;

    let sqlite_connector: SessionConnector = Arc::new(|profile, password, db_override| {
        let profile = profile.clone();
        let password = password.clone();
        let db_override = db_override.clone();
        Box::pin(async move { connect_session(&profile, password.as_deref(), db_override.as_deref()).await })
    });
    state.worker = Some(WorkerBridge::spawn_with_connector(sqlite_connector).expect("spawn sqlite worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new(
                "CREATE TABLE students (student_id INTEGER PRIMARY KEY, full_name TEXT NOT NULL, nickname TEXT);\n\
                 INSERT INTO students (student_id, full_name, nickname) VALUES (1, 'Troy Barnes', 'T-Bone'), (2, 'Abed Nadir', 'Batman');\n\
                 SELECT student_id, full_name AS display_name, nickname, UPPER(full_name) AS loud FROM students ORDER BY student_id;",
            );
        }
        s.run_active_query(true);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 3)
    });
    rt.update(|s, _| s.select_active_query_result_tab(2));
    settle_frames(&mut rt);

    assert!(rt.find("query-insert-row-btn").is_some());
    assert!(rt.find("query-delete-row-btn").is_some());

    if !rt
        .state
        .active_session()
        .expect("session")
        .inspector_pane
        .is_open()
    {
        rt.key(KeyEvent {
            key: Key::Command('3'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
    }
    rt.update(|s, _| {
        s.select_table_cell(RowKey::Existing(0), 1);
    });
    settle_frames(&mut rt);
    rt
}

#[test]
fn result_banner_discard_requires_confirmation_for_the_same_edits() {
    let mut rt = editable_students_query();
    rt.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    settle_frames(&mut rt);
    let request = |rt: &mut Runtime<AppState>| {
        click_button_by_label(rt, "Discard…");
        rt.frame(0.5);
        assert!(has_text(rt, "Discard 1 change?"));
        assert!(rt.elements().iter().any(|e| e.text.as_deref().is_some_and(|t| t.contains("Result 3"))));
    };
    request(&mut rt);
    click_button_by_label(&mut rt, "Cancel");
    rt.frame(0.5);
    request(&mut rt);
    rt.update(|s, _| {
        s.toggle_delete_row(RowKey::Existing(0));
        s.toggle_delete_row(RowKey::Existing(1));
    });
    click_button_by_label(&mut rt, "Discard");
    rt.frame(0.5);
    let q = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
    assert!(q.results[2].staged.is_row_deleted(1));
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.is_error));
    request(&mut rt);
    click_button_by_label(&mut rt, "Discard");
    rt.frame(0.5);
    let q = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
    assert!(!q.has_staged_changes());
    assert_eq!(q.results[2].statement.rows.len(), 2);
}

#[test]
fn saving_sql_leaves_staged_result_rows_for_explicit_review() {
    let mut rt = editable_students_query();
    rt.update(|s, _| s.stage_cell_null(RowKey::Existing(0), 2));
    settle_frames(&mut rt);
    assert_eq!(MenuContext::from_state(&rt.state).save_label, Some("Save SQL Query"));
    let review = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("staged-review-btn")).expect("review");
    assert!(review.help.is_none());

    rt.key(KeyEvent { key: Key::Command('s'), mods: Mods { cmd: true, ..Mods::default() } });
    settle_frames(&mut rt);
    assert!(rt.find("save-query-name").is_some());
    assert!(rt.find("staged-diff-drawer").is_none());
    click_button_by_label(&mut rt, "Save Query");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| q.saved_query_id.is_some())
    });
    rt.update(|s, _| s.active_query_editor_mut().text = "SELECT * FROM students".into());
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Save •");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab)
            .is_some_and(|q| q.saved_snapshot == "SELECT * FROM students")
    });
    let q = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
    assert_eq!(q.total_staged_change_count(), 1);
    assert!(!q.is_committing());
    rt.update(|s, _| s.active_session_mut().expect("session").profile.safety = SafetyPolicy::ReadOnly);
    settle_frames(&mut rt);
    click_button_by_label(&mut rt, "Review Changes");
    settle_frames(&mut rt);
    assert!(rt.find("staged-diff-drawer").is_some());
    assert!(find_el_by_key(&rt.elements(), "staged-commit-btn").disabled);
    assert!(has_text(&rt, "Commit 1 change"));
}

#[test]
fn pending_rerun_keeps_previous_rows_read_only_until_worker_completion() {
    let mut rt = editable_students_query();
    // Hold delivery of the real SQLite worker response without relying on a slow query.
    rt.poll = None;
    rt.update(|s, _| {
        s.active_query_editor_mut().text = "SELECT COUNT(*) AS total FROM students".into();
        assert!(s.run_active_query(true));
    });
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Running · previous results"));
    assert!(rt.find("inspector/edit/1").is_none());
    for key in ["query-insert-row-btn", "query-delete-row-btn"] {
        assert!(rt.elements().iter().any(|e| e.key.as_deref() == Some(key) && e.disabled), "{key}");
    }
    let nickname = find_el_by_path_suffix(&rt.elements(), "/r-0/c-2").expect("nickname").rect;
    right_click(&mut rt, nickname[0] + 8.0, nickname[1] + 8.0);
    for label in ["Edit Cell", "Set Cell to NULL", "Insert New Row", "Delete Row"] {
        assert!(rt.elements().iter().any(|e| e.label.as_deref() == Some(label) && e.disabled), "{label}");
    }
    click_menu_item(&mut rt, "Copy Row as JSON");
    rt.update(|s, tx| {
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 1, tx));
        assert!(!s.insert_staged_row(tx));
        s.stage_cell_null(RowKey::Existing(0), 2);
        s.toggle_delete_selected_row();
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert!(q.running && !q.has_staged_changes() && !q.is_committing());
        assert_eq!(q.results[2].statement.rows[0][1], CellValue::Text("Troy Barnes".into()));
    });
    rt.poll = Some(AppState::poll);
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| !q.running)
    });
    settle_frames(&mut rt);
    assert!(rt.find("query-previous-results").is_none());
    let q = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
    assert_eq!(q.results.len(), 1);
    assert_eq!(q.results[0].statement.columns[0].name, "total");
}

#[test]
fn rerun_cannot_commit_or_replace_a_late_edit_in_another_result() {
    let mut rt = editable_students_query();
    rt.update(|s, _| {
        s.active_query_editor_mut().text = "SELECT COUNT(*) FROM students".into();
        assert!(s.run_active_query(true));
        let q = s.active_session_mut().and_then(SessionState::active_query_tab_mut).expect("query");
        let res = &mut q.results[2];
        res.staged.toggle_delete_row(0, &res.statement.rows[0]);
        s.commit_staged_changes();
        assert!(!s.active_session().and_then(SessionState::active_query_tab).expect("query").is_committing());
        s.select_active_query_result_tab(1);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| !q.running)
    });
    let q = rt.state.active_session().and_then(SessionState::active_query_tab).expect("query");
    assert!(q.results[2].staged.is_row_deleted(0));
    assert!(q.batch_error.as_deref().is_some_and(|e| e.contains("preserve edits")));
}

#[test]
fn cancelling_a_rerun_restores_editing_on_previous_rows() {
    let mut rt = editable_students_query();
    rt.update(|s, _| {
        s.active_query_editor_mut().text = "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000000) SELECT sum(i) FROM n".into();
        assert!(s.run_active_query(true));
        assert!(s.cancel_active_query());
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| !q.running)
    });
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Cancelled · previous results"));
    assert!(rt.find("inspector/edit/1").is_some());
    rt.update(|s, tx| assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx)));
}

#[test]
fn rerun_preserves_inline_edits_and_reports_failures_above_retained_results() {
    let mut rt = editable_students_query();
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 1, tx));
        s.inline_cell_edit_mut().text = "Troy Barnes Jr.".into();
        s.run_active_query(true);
        assert_eq!(s.inline_cell_edit_mut().text, "Troy Barnes Jr.");
        s.cancel_inline_cell_edit();
        let session = s.active_session_mut().expect("session");
        session.profile.safety = SafetyPolicy::ReadOnly;
        s.active_query_editor_mut().text = "DELETE FROM students".into();
        s.run_active_query(true);
    });
    settle_frames(&mut rt);
    assert!(rt.elements().iter().any(|e| e.text.as_deref().is_some_and(|t| t.starts_with("Previous results · Blocked by"))));
    assert!(rt.find("r-0").is_some());
}

#[test]
fn query_results_pane_supports_inline_edit_insert_delete_diff_commit_and_refresh() {
    let mut rt = editable_students_query();
    assert!(rt.find("inspector/edit/1").is_some(), "real column should be editable in inspector");
    assert!(
        rt.find("inspector/edit/3").is_none(),
        "computed column should not offer edit button in inspector"
    );

    rt.update(|s, tx| {
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 3, tx));
    });
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("computed"))
    );

    let name = find_el_by_path_suffix(&rt.elements(), "/r-0/c-1").expect("name").rect;
    right_click(&mut rt, name[0] + 14.0, name[1] + 12.0);
    click_menu_item(&mut rt, "Edit Cell");
    assert!(rt.find("inline-cell-editor").is_some());
    rt.update(|s, _| {
        let edit = s.inline_cell_edit_mut();
        assert_eq!(edit.text, "Troy Barnes");
        edit.text = "Troy \"Butt Soup\" Barnes".to_owned();
        edit.anchor = edit.text.len();
        edit.focus = edit.text.len();
        s.commit_inline_cell_edit();
    });
    settle_frames(&mut rt);
    assert!(rt.find("table-staged-banner").is_some());
    assert!(has_text(&rt, "1 change"));

    rt.update(|s, _| {
        s.run_active_query(false);
    });
    settle_frames(&mut rt);
    assert!(rt.find("staged-diff-drawer").is_some());
    assert!(has_text(&rt, "Commit 1 change"));
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("re-running query"))
    );

    rt.update(|s, tx| {
        s.stage_cell_null(RowKey::Existing(0), 2);
        assert!(s.insert_staged_row(tx));
        let edit = s.inline_cell_edit_mut();
        edit.text = "Annie Edison".to_owned();
        edit.anchor = edit.text.len();
        edit.focus = edit.text.len();
        s.commit_inline_cell_edit();
        let draft_id = s
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .expect("active result")
            .staged
            .inserts[0]
            .id;
        assert!(s.begin_cell_edit(RowKey::Draft(draft_id), 0, tx));
        let edit = s.inline_cell_edit_mut();
        edit.text = "3".to_owned();
        edit.anchor = edit.text.len();
        edit.focus = edit.text.len();
        s.commit_inline_cell_edit();
        s.toggle_delete_row(RowKey::Existing(1));
    });
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Commit 3 changes"));

    let q_tab_id = rt.state.active_session().expect("session").active_tab.expect("active tab");
    rt.update(|s, tx| s.close_tab(q_tab_id, tx));
    assert_eq!(rt.state.active_session().expect("session").tabs.len(), 1);

    click_button_by_label(&mut rt, "Commit 3 changes");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .is_some_and(|r| {
                !r.committing
                    && !r.refreshing
                    && !r.staged.has_changes()
                    && r.statement.rows.len() == 2
                    && r.statement.rows[0][1] == CellValue::Text("Troy \"Butt Soup\" Barnes".to_owned())
                    && r.statement.rows[0][2] == CellValue::Null
                    && r.statement.rows[1][1] == CellValue::Text("Annie Edison".to_owned())
            })
    });
    settle_frames(&mut rt);
    let result = rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .and_then(tb_app::state::QueryTabState::active_result_state)
        .expect("refreshed result");
    assert_eq!(result.selection.row(), None, "committed draft no longer exists");
    assert!(rt.find("staged-diff-drawer").is_none());
    assert!(rt.find("table-staged-banner").is_none());

    rt.update(|s, _| {
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new("SELECT COUNT(*) AS total FROM students");
        }
        s.run_active_query(false);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 1 && q.results[0].statement.columns[0].name == "total")
    });
    settle_frames(&mut rt);
    assert!(rt.find("query-insert-row-btn").is_none());
    rt.update(|s, tx| {
        assert!(!s.begin_cell_edit(RowKey::Existing(0), 0, tx));
    });
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("single base table"))
    );
}

#[test]
fn launcher_renders_decoded_app_icon_in_light_and_dark_scenes() {
    let (w, h) = tb_app::icons::app_icon().size();
    assert!(w > 0 && h > w);
    assert_eq!(h, 152);

    for (scene, dark) in [("launcher-light", false), ("launcher-dark", true)] {
        let mut rt = sample_runtime(dark);
        apply_scene(&mut rt, scene);
        assert!(rt.find("launcher-logo").is_some(), "{scene} failed to mount launcher-logo");
    }
}

#[test]
fn legacy_keychain_service_reads_migrates_on_save_and_deletes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("connections.json");
    let store = ConnectionStore::at(store_path.clone());

    let greendale = ConnectionProfile::new_postgres("greendale_legacy_pg", "greendale.local", "troy_barnes");
    let pierce = ConnectionProfile::new_postgres("pierce_legacy_pg", "hawthorne.local", "pierce_hawthorne");
    let greendale_id = greendale.id;
    let pierce_id = pierce.id;
    let greendale_service = greendale.credential_service();
    let greendale_legacy = greendale.legacy_credential_service();
    let pierce_legacy = pierce.legacy_credential_service();

    let initial_store = StoreData {
        connections: vec![greendale, pierce],
        ..StoreData::default()
    };
    store.save(&initial_store).expect("seed store");

    let cluster = MockCluster::new(Duration::ZERO);
    cluster.set_expected_password(Some("human_beings"));
    let cred_backend = Arc::new(MockCredentialBackend::new());
    cred_backend.secrets.lock().expect("secrets").insert(
        greendale_legacy.clone(),
        ("troy_barnes".to_owned(), "human_beings".to_owned()),
    );
    cred_backend.secrets.lock().expect("secrets").insert(
        pierce_legacy.clone(),
        ("pierce_hawthorne".to_owned(), "streets_ahead".to_owned()),
    );
    let cred_trait: Arc<dyn CredentialBackend> = cred_backend.clone();

    let mut state = AppState::init_in_memory(initial_store);
    state.persist_enabled = true;
    state.store_path = store_path;
    state.appearance = ColorScheme::Dark;
    state.worker = Some(
        WorkerBridge::spawn_with_connector_and_credentials(cluster.connector(), cred_trait)
            .expect("spawn worker"),
    );
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    rt.update(|s, tx| s.start_or_focus_connection(greendale_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .is_some_and(|sess| matches!(sess.status, ConnectionState::Connected(_)))
    });

    rt.update(|s, tx| s.open_edit_connection_form(greendale_id, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(
            &rt.state.overlay,
            OverlayState::ConnectionForm(form) if !form.loading_credential
        )
    });
    if let OverlayState::ConnectionForm(ref form) = rt.state.overlay {
        assert_eq!(form.password.text, "human_beings");
    } else {
        panic!("expected ConnectionForm overlay");
    }

    rt.update(|s, tx| s.save_connection_form(false, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none() && matches!(rt.state.overlay, OverlayState::None)
    });
    {
        let secrets = cred_backend.secrets.lock().expect("secrets");
        assert_eq!(
            secrets.get(&greendale_service).map(|(a, s)| (a.as_str(), s.as_str())),
            Some(("troy_barnes", "human_beings"))
        );
        assert!(
            !secrets.contains_key(&greendale_legacy),
            "saving should remove migrated legacy keychain entry"
        );
    }

    rt.update(|s, _| {
        s.open_delete_confirm(pierce_id);
        s.delete_connection(pierce_id);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_delete.is_none()
            && !rt.state.connections.iter().any(|c| c.id == pierce_id)
    });
    assert!(
        !cred_backend
            .secrets
            .lock()
            .expect("secrets")
            .contains_key(&pierce_legacy),
        "deleting profile should remove legacy keychain entry"
    );
}

#[test]
fn multi_session_rail_auto_hides_opens_sibling_via_cmd_k_dedups_and_fills_no_db_in_place() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");

    assert_eq!(rt.state.sessions.len(), 1);
    assert!(
        rt.find("session-rail").is_none(),
        "session-rail must auto-hide when only one session is open"
    );
    let conn_id = rt.state.active_session().expect("session").profile.id;
    let sid1 = tb_core::SessionId::new(1);

    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(matches!(
        rt.state.overlay,
        OverlayState::Picker(ref p) if p.kind == PickerKind::Database
    ));
    rt.key(KeyEvent::from(Key::Text("study".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);

    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert_eq!(rt.state.sessions.len(), 2);
    assert_eq!(
        rt.state.active_session().expect("session").current_database_name(),
        Some("study_groups_dev")
    );
    assert_eq!(
        rt.state.sessions.get(&sid1).expect("original tab preserved").current_database_name(),
        Some("greendale_idp_dev")
    );
    assert!(
        rt.find("session-rail").is_some(),
        "session-rail must mount once 2+ sessions are open"
    );
    assert!(
        rt.find(&format!("session-rail/pod/{conn_id}")).is_some(),
        "sibling DB tabs must group in a server pod"
    );

    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("greendale_idp_dev".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);

    assert_eq!(rt.state.sessions.len(), 2);
    assert_eq!(rt.state.screen, Screen::Workspace(sid1));

    apply_scene(&mut rt, "workspace-no-db");
    assert_eq!(rt.state.sessions.len(), 1);
    assert!(rt.state.active_session().expect("no-db").current_database_name().is_none());
    assert!(rt.find("session-rail").is_none());

    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Text("study_groups_dev".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);

    assert_eq!(rt.state.sessions.len(), 1);
    assert!(rt.find("session-rail").is_none());
    assert_eq!(
        rt.state.active_session().expect("session").current_database_name(),
        Some("study_groups_dev")
    );
}

#[test]
fn new_database_joins_its_siblings_and_closing_it_selects_the_next_connection() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-multi-session-dark");
    let original = rt.state.sessions.keys().copied().collect::<Vec<_>>();
    rt.update(|s, tx| s.open_database_session("greendale_library".to_owned(), tx));
    let added = rt.state.active_session().expect("new session").id;
    assert_eq!(
        rt.state.sessions.keys().copied().collect::<Vec<_>>(),
        [original[0], original[1], added, original[2], original[3]]
    );
    rt.update(|s, tx| s.close_active_session(tx));
    assert_eq!(rt.state.sessions.keys().copied().collect::<Vec<_>>(), original);
    assert_eq!(rt.state.screen, Screen::Workspace(original[2]));
}

#[test]
fn multi_session_rail_resize_click_hover_close_dirty_guard_and_shortcuts() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-multi-session-dark");
    rt.frame(0.0);

    let sid1 = tb_core::SessionId::new(1);
    let sid2 = tb_core::SessionId::new(2);
    let sid3 = tb_core::SessionId::new(3);
    let sid4 = tb_core::SessionId::new(4);

    assert_eq!(rt.state.sessions.len(), 4);
    assert_eq!(rt.state.screen, Screen::Workspace(sid1));
    assert!(rt.find("session-rail").is_some());
    assert!(
        rt.find("session-rail-conduit").is_none(),
        "vertical top-to-bottom conduit line must not render"
    );
    assert_eq!(element_rect(&rt, "session-rail")[2], SESSION_RAIL_DEFAULT_WIDTH);
    assert_eq!(rt.state.session_rail_width, SESSION_RAIL_DEFAULT_WIDTH);

    rt.set_viewport((860.0, 560.0), 1.0);
    settle_frames(&mut rt);
    let main = element_rect(&rt, "workspace-main-inner");
    assert!(main[2] >= 398.0, "{main:?}");
    rt.set_viewport((1280.0, 800.0), 1.0);
    settle_frames(&mut rt);

    let (gx, gy) = rt.find("session-rail-grip").expect("rail resize grip");
    rt.pointer_down(gx, gy);
    rt.pointer_move(gx + 80.0, gy);
    rt.pointer_up(gx + 80.0, gy);
    rt.frame(0.0);
    assert_eq!(rt.state.session_rail_width, 240.0);
    assert_eq!(element_rect(&rt, "session-rail")[2], 240.0);

    let (gx, gy) = rt.find("session-rail-grip").expect("rail resize grip");
    rt.pointer_down(gx, gy);
    rt.pointer_move(gx - 250.0, gy);
    rt.pointer_up(gx - 250.0, gy);
    rt.frame(0.0);
    assert_eq!(rt.state.session_rail_width, SESSION_RAIL_MIN_WIDTH);
    assert_eq!(element_rect(&rt, "session-rail")[2], SESSION_RAIL_MIN_WIDTH);

    let (cx_item, cy_item) = rt.find("session-rail/item/2").expect("compact session 2 item");
    rt.pointer_move(cx_item, cy_item);
    rt.frame(0.0);
    rt.frame(0.3);
    assert!(
        rt.presented("session-rail/close/2").expect("compact close 2 visible").1 > 0.9,
        "close button should still reveal cleanly in compact mode"
    );
    rt.pointer_leave();
    rt.frame(0.0);
    rt.frame(0.3);
    assert!(
        rt.presented("session-rail/close/2").expect("close 2 faded out").1 < 0.01,
        "close button should fade back out once pointer leaves"
    );

    let (gx, gy) = rt.find("session-rail-grip").expect("rail resize grip");
    rt.pointer_down(gx, gy);
    rt.pointer_move(gx + 500.0, gy);
    rt.pointer_up(gx + 500.0, gy);
    rt.frame(0.0);
    assert_eq!(rt.state.session_rail_width, SESSION_RAIL_MAX_WIDTH);
    assert_eq!(element_rect(&rt, "session-rail")[2], SESSION_RAIL_MAX_WIDTH);

    let (gx, gy) = rt.find("session-rail-grip").expect("rail resize grip");
    rt.pointer_down(gx, gy);
    rt.pointer_move(gx - 100.0, gy);
    rt.frame(0.0);
    assert_ne!(rt.state.session_rail_width, SESSION_RAIL_MAX_WIDTH);
    rt.key(KeyEvent::from(Key::Escape));
    rt.pointer_up(gx - 100.0, gy);
    rt.frame(0.0);
    assert_eq!(rt.state.session_rail_width, SESSION_RAIL_MAX_WIDTH);

    let (gx, gy) = rt.find("session-rail-grip").expect("rail resize grip");
    rt.pointer_down(gx, gy);
    rt.pointer_up(gx, gy);
    rt.frame(0.05);
    rt.pointer_down(gx, gy);
    rt.pointer_up(gx, gy);
    rt.frame(0.0);
    assert_eq!(rt.state.session_rail_width, SESSION_RAIL_DEFAULT_WIDTH);
    assert_eq!(element_rect(&rt, "session-rail")[2], SESSION_RAIL_DEFAULT_WIDTH);

    rt.update(|s, _| {
        let sess = s.active_session_mut().expect("active");
        sess.sidebar_pane.set_width(310.0);
        sess.sidebar_pane.set_open(false);
    });
    rt.frame(0.0);

    let (x3, y3) = rt.find("session-rail/item/3").expect("session 3 item");
    rt.pointer_down(x3, y3);
    rt.pointer_up(x3, y3);
    rt.frame(0.0);

    assert_eq!(rt.state.screen, Screen::Workspace(sid3));
    let s3 = rt.state.sessions.get(&sid3).expect("session 3");
    assert!((s3.sidebar_pane.width() - 310.0).abs() < 0.5);
    assert!(!s3.sidebar_pane.is_open());

    rt.key(KeyEvent {
        key: Key::Command(']'),
        mods: Mods {
            cmd: true,
            alt: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.screen, Screen::Workspace(sid4));

    rt.key(KeyEvent {
        key: Key::Command(']'),
        mods: Mods {
            cmd: true,
            alt: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.screen, Screen::Workspace(sid1));

    rt.key(KeyEvent {
        key: Key::Command('['),
        mods: Mods {
            cmd: true,
            alt: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.screen, Screen::Workspace(sid4));

    assert!(
        rt.presented("session-rail/close/2").expect("close 2 mounted").1 < 0.01,
        "close button should stay invisible while tile is unhovered"
    );
    let (x2, y2) = rt.find("session-rail/item/2").expect("session 2 item");
    rt.pointer_move(x2, y2);
    rt.frame(0.0);
    rt.frame(0.3);
    assert_eq!(rt.state.rail_hovered_session, Some(sid2));
    assert!(rt.find("session-rail-hover-card").is_some());
    assert!(
        rt.presented("session-rail/close/2").expect("close 2 visible").1 > 0.9,
        "close button should become visible on hover"
    );

    let (cx2, cy2) = rt.find("session-rail/close/2").expect("close 2 btn");
    rt.pointer_down(cx2, cy2);
    rt.pointer_up(cx2, cy2);
    rt.frame(0.0);
    assert!(rt.state.sessions.contains_key(&sid2));
    assert_eq!(rt.state.screen, Screen::Workspace(sid2));
    assert!(
        rt.state
            .status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("staged edits"))
    );

    let (x3, y3) = rt.find("session-rail/item/3").expect("session 3 item");
    rt.pointer_move(x3, y3);
    rt.frame(0.0);
    rt.frame(0.3);
    let (cx3, cy3) = rt.find("session-rail/close/3").expect("close 3 btn");
    rt.pointer_down(cx3, cy3);
    rt.pointer_up(cx3, cy3);
    rt.frame(0.0);
    assert!(!rt.state.sessions.contains_key(&sid3));
    assert_eq!(rt.state.sessions.len(), 3);

    rt.update(|s, tx| s.switch_to_session(sid4, tx));
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('w'),
        mods: Mods {
            cmd: true,
            alt: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(!rt.state.sessions.contains_key(&sid4));
    assert_eq!(rt.state.sessions.len(), 2);
    assert!(rt.find("session-rail").is_some());

    rt.update(|s, tx| s.switch_to_session(sid1, tx));
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('w'),
        mods: Mods {
            cmd: true,
            alt: true,
            ..Default::default()
        },
    });
    rt.frame(0.0);
    assert!(!rt.state.sessions.contains_key(&sid1));
    assert_eq!(rt.state.sessions.len(), 1);
    assert_eq!(rt.state.screen, Screen::Workspace(sid2));
    assert!(
        rt.find("session-rail").is_none(),
        "rail must auto-hide again once back down to 1 session"
    );
}

#[test]
fn multi_session_profile_delete_profile_apply_and_query_library_fanout() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut store = sample_store_data();
    store.connections.retain(|c| c.name == "greendale_local" || c.name == "study_room_dev");
    store.connections[0].database = Some("greendale_idp_dev".to_owned());
    store.connections[1].password_mode = PasswordMode::None;
    store.connections[1].database = Some("study_groups_dev".to_owned());

    let conn0_id = store.connections[0].id;
    let conn1_id = store.connections[1].id;

    let mut state = AppState::init_in_memory(store);
    state.appearance = ColorScheme::Dark;
    state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("spawn mock worker"));
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);

    rt.update(|s, tx| s.start_or_focus_connection(conn0_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| c.active_database.as_deref() == Some("greendale_idp_dev"))
    });
    let sid1 = rt.state.active_session().expect("sid1").id;

    rt.update(|s, tx| s.open_database_session("study_groups_dev".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.sessions.len() == 2
            && rt
                .state
                .active_session()
                .and_then(|s| s.status.as_connected())
                .is_some_and(|c| c.active_database.as_deref() == Some("study_groups_dev"))
    });
    let sid2 = rt.state.active_session().expect("sid2").id;
    assert_ne!(sid1, sid2);

    rt.update(|s, tx| s.start_or_focus_connection(conn1_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.sessions.len() == 3
            && rt
                .state
                .active_session()
                .is_some_and(|s| s.profile.id == conn1_id && s.status.as_connected().is_some())
    });
    let sid3 = rt.state.active_session().expect("sid3").id;

    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT * FROM students".into();
        s.run_active_query(true);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| !rt.state.sessions[&sid3].query_history.is_empty());

    rt.update(|s, tx| {
        s.switch_to_session(sid2, tx);
        s.open_new_query_tab(tx);
        if let Some(q) = s.active_session_mut().and_then(|sess| sess.active_tab_mut()).and_then(|t| t.as_query_mut()) {
            q.editor = rune::TextEdit::new("SELECT * FROM public.study_groups;");
        }
        s.open_save_query_modal(tx);
        if let OverlayState::SaveQuery(ref mut modal) = s.overlay {
            modal.name = rune::TextEdit::new("Study Groups Shared");
            modal.scope_all_connections = false;
        }
        s.submit_save_query_modal(tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .sessions
            .get(&sid1)
            .is_some_and(|s| s.saved_queries.iter().any(|q| q.name == "Study Groups Shared"))
            && rt
                .state
                .sessions
                .get(&sid2)
                .is_some_and(|s| s.saved_queries.iter().any(|q| q.name == "Study Groups Shared"))
    });
    assert!(
        !rt.state
            .sessions
            .get(&sid3)
            .expect("sid3")
            .saved_queries
            .iter()
            .any(|q| q.name == "Study Groups Shared"),
        "connection-scoped query must not leak to unrelated connections"
    );

    rt.update(|s, _| {
        s.run_active_query(false);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .sessions
            .get(&sid1)
            .is_some_and(|s| s.query_history.iter().any(|h| h.sql.contains("study_groups")))
            && rt
                .state
                .sessions
                .get(&sid2)
                .is_some_and(|s| s.query_history.iter().any(|h| h.sql.contains("study_groups")))
    });

    let saved_id = rt.state.sessions[&sid1]
        .saved_queries
        .iter()
        .find(|q| q.name == "Study Groups Shared")
        .expect("saved query")
        .id;
    rt.update(|s, tx| {
        s.switch_to_session(sid1, tx);
        s.request_clear_history(tx);
        s.confirm_library_deletion();
        assert!(matches!(s.overlay, OverlayState::DeleteFromLibrary { pending: true, .. }));
        assert!(!s.sessions[&sid1].query_history.is_empty());
        assert!(!s.sessions[&sid2].query_history.is_empty());
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        matches!(rt.state.overlay, OverlayState::None) && rt.state.sessions[&sid1].query_history.is_empty()
            && rt.state.sessions[&sid2].query_history.is_empty()
    });
    assert!(!rt.state.sessions[&sid3].query_history.is_empty());
    rt.update(|s, _| {
        s.sessions.get_mut(&sid3).expect("other connection").query_history.clear();
        let worker = s.worker.as_ref().expect("worker");
        worker.send(WorkerCmd::LoadQueryLibrary { session_id: sid1, connection_id: conn0_id });
        worker.send(WorkerCmd::LoadQueryLibrary { session_id: sid3, connection_id: conn1_id });
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| !rt.state.sessions[&sid3].query_history.is_empty());
    assert!(rt.state.sessions[&sid1].query_history.is_empty());
    rt.update(|s, tx| {
        s.request_delete_saved_query(saved_id, tx);
        s.confirm_library_deletion();
        assert!(s.sessions[&sid1].saved_queries.iter().any(|q| q.id == saved_id));
        assert!(matches!(s.overlay, OverlayState::DeleteFromLibrary { pending: true, .. }));
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.sessions.get(&sid1).is_some_and(|s| s.query_history.is_empty() && s.saved_queries.is_empty())
            && rt
                .state
                .sessions
                .get(&sid2)
                .is_some_and(|s| s.query_history.is_empty() && s.saved_queries.is_empty())
    });

    let draft = rt.state.sessions[&sid2].active_query_tab().expect("open draft");
    assert!(draft.saved_query_id.is_none() && draft.is_dirty());
    assert_eq!(draft.editor.text, "SELECT * FROM public.study_groups;");

    rt.update(|s, tx| {
        s.open_edit_connection_form(conn0_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.host = rune::TextEdit::new("updated-local.greendale.internal");
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none() && matches!(rt.state.overlay, OverlayState::None)
    });
    let calls_before = cluster.connect_count();
    rt.update(|s, tx| {
        s.switch_to_session(sid2, tx);
        s.apply_updated_profile_to_active_session(tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        cluster.connect_count() > calls_before
            && rt
                .state
                .sessions
                .get(&sid2)
                .and_then(|s| s.status.as_connected())
                .is_some_and(|c| c.active_database.as_deref() == Some("study_groups_dev"))
    });
    assert_eq!(
        cluster.connect_hosts().last().map(String::as_str),
        Some("updated-local.greendale.internal")
    );

    rt.update(|s, tx| {
        s.open_edit_connection_form(conn0_id, tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.database = rune::TextEdit::new("campus_billing_dev");
        }
        s.save_connection_form(false, tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_save.is_none() && matches!(rt.state.overlay, OverlayState::None)
    });
    let calls_before_db = cluster.connect_count();
    rt.update(|s, tx| {
        s.switch_to_session(sid2, tx);
        s.apply_updated_profile_to_active_session(tx);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        cluster.connect_count() > calls_before_db
            && rt
                .state
                .sessions
                .get(&sid2)
                .and_then(|s| s.status.as_connected())
                .is_some_and(|c| c.active_database.as_deref() == Some("campus_billing_dev"))
    });

    rt.update(|s, _| {
        s.open_delete_confirm(conn0_id);
        s.delete_connection(conn0_id);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.pending_profile_delete.is_none()
            && !rt.state.connections.iter().any(|c| c.id == conn0_id)
    });
    assert!(!rt.state.sessions.contains_key(&sid1));
    assert!(!rt.state.sessions.contains_key(&sid2));
    assert_eq!(rt.state.sessions.len(), 1);
    assert_eq!(rt.state.screen, Screen::Workspace(sid3));
}

fn double_click(rt: &mut Runtime<AppState>, x: f32, y: f32) {
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.02);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(rt);
}

#[test]
fn insert_row_appears_at_bottom_and_double_click_empty_space_adds_records() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);

    // Trim the sample page to 3 rows so there is clear empty space below the last record.
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        if let Some(page) = tab.page.as_mut() {
            page.rows.truncate(3);
            page.raw_rows.truncate(3);
        }
    });
    rt.frame(0.5);
    settle_frames(&mut rt);

    let (ix, iy) = rt.find("table-insert-row-btn").expect("insert row btn");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    settle_frames(&mut rt);
    assert!(rt.find("inline-cell-editor").is_some());

    let (draft1_id, last_existing_y, draft1_y) = {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.staged.insert_count(), 1);
        let id = tab.staged.inserts[0].id;
        assert_eq!(tab.visual_row_key(0), Some(RowKey::Existing(0)));
        assert_eq!(tab.visual_row_key(2), Some(RowKey::Existing(2)));
        assert_eq!(tab.visual_row_key(3), Some(RowKey::Draft(id)));
        assert_eq!(tab.row_key_to_visual_idx(RowKey::Existing(0)), Some(0));
        assert_eq!(tab.row_key_to_visual_idx(RowKey::Draft(id)), Some(3));
        let last_rect = element_rect(&rt, "r-2");
        let draft_rect = element_rect(&rt, &id.to_string());
        (id, last_rect[1], draft_rect[1])
    };
    assert!(
        draft1_y > last_existing_y,
        "new draft row ({draft1_y}) should render below the last existing row ({last_existing_y})"
    );

    rt.key(KeyEvent::from(Key::Text("Britta Perry".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);

    // Double-click in the empty space well below the last (draft) row.
    let grid_rect = element_rect(&rt, "data-grid-clip");
    let draft1_rect = element_rect(&rt, &draft1_id.to_string());
    let empty_x = grid_rect[0] + 180.0;
    let empty_y = (draft1_rect[1] + draft1_rect[3] + 40.0).min(grid_rect[1] + grid_rect[3] - 20.0);
    assert!(
        empty_y > draft1_rect[1] + draft1_rect[3],
        "expected empty space below draft1 ({draft1_rect:?}) inside grid ({grid_rect:?})"
    );
    double_click(&mut rt, empty_x, empty_y);

    assert!(
        rt.find("inline-cell-editor").is_some(),
        "double-clicking empty space should insert a row and open inline editor"
    );
    let draft2_id = {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(tab.staged.insert_count(), 2);
        let id2 = tab.staged.inserts[1].id;
        assert_eq!(tab.visual_row_key(3), Some(RowKey::Draft(draft1_id)));
        assert_eq!(tab.visual_row_key(4), Some(RowKey::Draft(id2)));
        assert_eq!(tab.row_key_to_visual_idx(RowKey::Draft(id2)), Some(4));
        let d1_rect = element_rect(&rt, &draft1_id.to_string());
        let d2_rect = element_rect(&rt, &id2.to_string());
        assert!(
            d2_rect[1] > d1_rect[1],
            "second draft row ({}) should render below first draft row ({})",
            d2_rect[1],
            d1_rect[1]
        );
        id2
    };

    rt.key(KeyEvent::from(Key::Text("Abed Nadir".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);
    assert!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_row(draft2_id)
            .expect("draft2")
            .values
            .iter()
            .any(|v| matches!(v, StagedCellValue::Literal(t) if t == "Abed Nadir")),
        "expected typed value to be staged on second draft row"
    );

    // Double-clicking on an existing row's `#` gutter cell must NOT insert a new row.
    let row0_rect = element_rect(&rt, "r-0");
    double_click(&mut rt, row0_rect[0] + 20.0, row0_rect[1] + row0_rect[3] * 0.5);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_count(),
        2,
        "double-clicking an existing row's `#` cell must not insert a row"
    );

    // Double-clicking on the header row must NOT insert a new row.
    let header_y = grid_rect[1] + 10.0;
    double_click(&mut rt, grid_rect[0] + 20.0, header_y);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_count(),
        2,
        "double-clicking the table header must not insert a row"
    );

    // Double-clicking empty space on a 0-row editable table should also insert a row.
    rt.update(|s, _| {
        s.discard_staged_changes();
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        if let Some(page) = tab.page.as_mut() {
            page.rows.clear();
            page.raw_rows.clear();
        }
    });
    settle_frames(&mut rt);
    assert!(rt.find("data-empty-rows").is_some());
    double_click(&mut rt, empty_x, grid_rect[1] + grid_rect[3] - 40.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_count(),
        1,
        "double-clicking empty space on a 0-row table should insert a row"
    );
    assert!(rt.find("inline-cell-editor").is_some());

    // Double-clicking empty space on a Read-Only connection should do nothing silently.
    rt.update(|s, _| {
        s.discard_staged_changes();
        s.status_notice = None;
        if let Some(sess) = s.active_session_mut() {
            sess.profile.safety = SafetyPolicy::ReadOnly;
        }
    });
    settle_frames(&mut rt);
    double_click(&mut rt, empty_x, grid_rect[1] + grid_rect[3] - 40.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_count(),
        0,
        "read-only table must not insert a row on empty-space double-click"
    );
    assert!(
        rt.state.status_notice.is_none(),
        "read-only empty-space double-click should not show an error notice"
    );
}

#[test]
fn insert_row_at_bottom_of_tall_table_scrolls_and_opens_inline_editor() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);

    // Expand the sample page to 100 rows so the bottom is far below the viewport.
    rt.update(|s, _| {
        let tab = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        if let Some(page) = tab.page.as_mut() {
            let template = page.rows[0].clone();
            let raw_template = page.raw_rows.first().cloned();
            while page.rows.len() < 100 {
                let mut next = template.clone();
                next[0] = CellValue::Int(page.rows.len() as i64 + 1);
                page.rows.push(next);
                if let Some(raw) = raw_template.as_ref() {
                    page.raw_rows.push(raw.clone());
                }
            }
        }
    });
    settle_frames(&mut rt);

    assert!(rt.find("r-0").is_some(), "top row should be mounted initially");
    assert!(rt.find("r-99").is_none(), "bottom row should be virtualized out initially");

    let (ix, iy) = rt.find("table-insert-row-btn").expect("insert row btn");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    settle_frames(&mut rt);

    let draft_id = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .staged
        .inserts[0]
        .id;
    assert!(
        rt.find(&draft_id.to_string()).is_some(),
        "newly inserted bottom draft row should be scrolled into view and mounted"
    );
    assert!(
        rt.find("inline-cell-editor").is_some(),
        "inline cell editor should mount for newly inserted bottom row on a tall table"
    );

    rt.key(KeyEvent::from(Key::Text("Pierce Hawthorne".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert_eq!(tab.staged.insert_count(), 1);
    assert!(
        tab.staged
            .insert_row(draft_id)
            .expect("draft")
            .values
            .iter()
            .any(|v| matches!(v, StagedCellValue::Literal(t) if t == "Pierce Hawthorne"))
    );
}

#[test]
fn query_result_draft_rows_at_bottom_and_empty_space_double_click() {
    let mut profile = ConnectionProfile::new_sqlite("Greendale SQLite", ":memory:");
    profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = profile.id;

    let mut state = AppState::init_in_memory(StoreData {
        version: tb_core::storage::STORE_SCHEMA_VERSION,
        folders: Vec::new(),
        connections: vec![profile],
    });
    state.appearance = ColorScheme::Dark;

    let sqlite_connector: SessionConnector = Arc::new(|profile, password, db_override| {
        let profile = profile.clone();
        let password = password.clone();
        let db_override = db_override.clone();
        Box::pin(async move { connect_session(&profile, password.as_deref(), db_override.as_deref()).await })
    });
    state.worker = Some(WorkerBridge::spawn_with_connector(sqlite_connector).expect("spawn sqlite worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new(
                "CREATE TABLE students (student_id INTEGER PRIMARY KEY, full_name TEXT NOT NULL);\n\
                 INSERT INTO students (student_id, full_name) VALUES (1, 'Troy Barnes'), (2, 'Abed Nadir');\n\
                 SELECT student_id, full_name FROM students ORDER BY student_id;",
            );
        }
        s.run_active_query(true);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 3)
    });
    rt.update(|s, _| s.select_active_query_result_tab(2));
    settle_frames(&mut rt);

    let grid_rect = element_rect(&rt, "query-grid-clip");
    let last_existing_rect = element_rect(&rt, "r-1");

    // Double-clicking on a non-sortable query column header or empty right header area must NOT insert a row.
    double_click(&mut rt, grid_rect[0] + 100.0, grid_rect[1] + 10.0);
    double_click(&mut rt, grid_rect[0] + grid_rect[2] - 40.0, grid_rect[1] + 10.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .expect("active result")
            .staged
            .insert_count(),
        0,
        "double-clicking query result header must not insert a row"
    );

    // Double-clicking empty space below the last query result row inserts at the bottom.
    let empty_y = (last_existing_rect[1] + last_existing_rect[3] + 36.0).min(grid_rect[1] + grid_rect[3] - 16.0);
    double_click(&mut rt, grid_rect[0] + 160.0, empty_y);
    assert!(rt.find("inline-cell-editor").is_some());

    let draft_id = {
        let res = rt
            .state
            .active_session()
            .expect("session")
            .active_query_tab()
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .expect("active result");
        assert_eq!(res.staged.insert_count(), 1);
        let id = res.staged.inserts[0].id;
        assert_eq!(res.visual_row_key(0), Some(RowKey::Existing(0)));
        assert_eq!(res.visual_row_key(1), Some(RowKey::Existing(1)));
        assert_eq!(res.visual_row_key(2), Some(RowKey::Draft(id)));
        assert_eq!(res.row_key_to_visual_idx(RowKey::Draft(id)), Some(2));
        id
    };
    let draft_rect = element_rect(&rt, &draft_id.to_string());
    assert!(
        draft_rect[1] > last_existing_rect[1],
        "draft row ({}) in query result should render below last existing row ({})",
        draft_rect[1],
        last_existing_rect[1]
    );

    check_reopened_integer(&mut rt, RowKey::Draft(draft_id), 0);

    // Non-editable query result should silently ignore empty-space double-clicks.
    rt.update(|s, _| {
        s.discard_staged_changes();
        s.status_notice = None;
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new("SELECT COUNT(*) AS total FROM students");
        }
        s.run_active_query(false);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 1 && q.results[0].statement.columns[0].name == "total")
    });
    settle_frames(&mut rt);

    let grid_rect = element_rect(&rt, "query-grid-clip");
    double_click(&mut rt, grid_rect[0] + 160.0, grid_rect[1] + grid_rect[3] - 20.0);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_query_tab()
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .expect("active result")
            .staged
            .insert_count(),
        0
    );
    assert!(rt.state.status_notice.is_none());
}

fn check_reopened_integer(rt: &mut Runtime<AppState>, row: RowKey, column: usize) {
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(row, column, tx));
        s.inline_cell_edit_mut().text = "007".to_owned();
        s.commit_inline_cell_edit();
        assert!(s.begin_cell_edit(row, column, tx));
        assert_eq!(s.inline_cell_edit_mut().text, "007");
        s.commit_inline_cell_edit();
    });
}

#[test]
fn reopening_a_table_cell_keeps_the_literal() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);
    let original = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table")
        .effective_cell(RowKey::Existing(0), 0)
        .to_edit_string();
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 0, tx));
        s.commit_inline_cell_edit();
        assert_eq!(s.active_session().expect("session").staged_edit_count(), 0);
    });
    check_reopened_integer(&mut rt, RowKey::Existing(0), 0);
    rt.update(|s, tx| {
        let tab = s
            .active_session()
            .and_then(SessionState::active_table_tab)
            .expect("table");
        assert_eq!(tab.staged_gen, 1);
        assert!(s.begin_cell_edit(RowKey::Existing(0), 0, tx));
        s.inline_cell_edit_mut().text = original;
        s.commit_inline_cell_edit();
        assert_eq!(s.active_session().expect("session").staged_edit_count(), 0);
    });
}

#[test]
fn inline_cell_edit_commits_on_leave_tab_and_cmd_s_and_discards_on_escape() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.frame(0.5);

    // Insert a draft row at the bottom.
    let (ix, iy) = rt.find("table-insert-row-btn").expect("insert row btn");
    rt.pointer_down(ix, iy);
    rt.pointer_up(ix, iy);
    settle_frames(&mut rt);

    let (draft_id, start_col) = {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        let id = tab.staged.inserts[0].id;
        let col = tab.editing_cell.as_ref().expect("initial editing cell").col_idx;
        (id, col)
    };
    assert!(rt.find("inline-cell-editor").is_some());

    // 1. Type into the first editable field, then double-click directly on the next cell (`email`)
    //    in the same draft row without pressing Enter: the first field must commit and the second must open.
    rt.key(KeyEvent::from(Key::Text("Shirley Bennett".to_owned())));
    rt.frame(0.0);

    let (email_x, email_y) = rt
        .find(&format!("{draft_id}/email"))
        .expect("email cell in draft row");
    double_click(&mut rt, email_x, email_y);

    let next_col = start_col + 1;
    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(
            tab.staged.insert_row(draft_id).expect("draft").values[start_col],
            StagedCellValue::Literal("Shirley Bennett".to_owned()),
            "leaving the field to edit the next cell must keep typed contents"
        );
        let editing = tab
            .editing_cell
            .as_ref()
            .expect("double-clicking next cell should open it for editing");
        assert_eq!(editing.row_key, RowKey::Draft(draft_id));
        assert_eq!(editing.col_idx, next_col);
    }

    let other_row_rect = element_rect(&rt, "r-0");

    // 2. Type into `email`, then press Tab to commit and advance to the following column.
    rt.key(KeyEvent::from(Key::Text("shirley@greendale.edu".to_owned())));
    rt.frame(0.0);

    let col_after_next_initial = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .staged
        .insert_row(draft_id)
        .expect("draft")
        .values[next_col + 1]
        .clone();

    rt.key(KeyEvent::from(Key::Tab));
    settle_frames(&mut rt);

    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(
            tab.staged.insert_row(draft_id).expect("draft").values[next_col],
            StagedCellValue::Literal("shirley@greendale.edu".to_owned()),
            "Tab must commit the current cell edit"
        );
        let editing = tab.editing_cell.as_ref().expect("Tab should open next column");
        assert_eq!(editing.row_key, RowKey::Draft(draft_id));
        assert_eq!(editing.col_idx, next_col + 1);
    }

    // 3. Shift+Tab without typing must preserve untouched DEFAULT/NULL value and move back.
    rt.key(KeyEvent {
        key: Key::Tab,
        mods: Mods {
            shift: true,
            ..Default::default()
        },
    });
    settle_frames(&mut rt);

    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert_eq!(
            tab.staged.insert_row(draft_id).expect("draft").values[next_col + 1],
            col_after_next_initial,
            "Tabbing past an untouched cell must not overwrite DEFAULT/NULL with empty string"
        );
        let editing = tab.editing_cell.as_ref().expect("Shift+Tab should return to previous column");
        assert_eq!(editing.row_key, RowKey::Draft(draft_id));
        assert_eq!(editing.col_idx, next_col);
    }

    // 4. Typing and pressing Escape must discard the unsaved edit.
    rt.key(KeyEvent::from(Key::Text("discard-me@greendale.edu".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Escape));
    settle_frames(&mut rt);

    {
        let tab = rt
            .state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab");
        assert!(tab.editing_cell.is_none());
        assert_eq!(
            tab.staged.insert_row(draft_id).expect("draft").values[next_col],
            StagedCellValue::Literal("shirley@greendale.edu".to_owned()),
            "Escape must discard the in-progress edit"
        );
    }

    // 5. Clicking inside a DEFAULT cell and clicking outside without typing preserves DEFAULT.
    let default_col = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab")
        .staged
        .insert_row(draft_id)
        .expect("draft")
        .values
        .iter()
        .position(|v| matches!(v, StagedCellValue::DefaultExpr))
        .expect("draft should have a DEFAULT column");
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Draft(draft_id), default_col, tx));
    });
    settle_frames(&mut rt);
    let (ex, ey) = rt.find("inline-cell-editor").expect("inline editor on default col");
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.05);
    rt.pointer_down(other_row_rect[0] + 180.0, other_row_rect[1] + other_row_rect[3] * 0.5);
    rt.pointer_up(other_row_rect[0] + 180.0, other_row_rect[1] + other_row_rect[3] * 0.5);
    settle_frames(&mut rt);
    assert_eq!(
        rt.state
            .active_session()
            .expect("session")
            .active_table_tab()
            .expect("table tab")
            .staged
            .insert_row(draft_id)
            .expect("draft")
            .values[default_col],
        StagedCellValue::DefaultExpr,
        "clicking inside and leaving an unmodified DEFAULT cell must keep DEFAULT"
    );

    // 6. Pressing Cmd+S while editing commits the field and opens the staged diff drawer.
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Draft(draft_id), next_col, tx));
    });
    settle_frames(&mut rt);
    rt.key(KeyEvent::from(Key::Text("bennett@greendale.edu".to_owned())));
    rt.frame(0.0);
    rt.key(KeyEvent {
        key: Key::Command('s'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    settle_frames(&mut rt);

    let tab = rt
        .state
        .active_session()
        .expect("session")
        .active_table_tab()
        .expect("table tab");
    assert!(tab.editing_cell.is_none());
    assert!(tab.diff_drawer_open);
    assert_eq!(
        tab.staged.insert_row(draft_id).expect("draft").values[next_col],
        StagedCellValue::Literal("bennett@greendale.edu".to_owned()),
        "Cmd+S must commit the active inline cell edit before opening the diff drawer"
    );
}

fn right_click(rt: &mut Runtime<AppState>, x: f32, y: f32) {
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    settle_frames(rt);
}

fn click_menu_item(rt: &mut Runtime<AppState>, label: &str) {
    let item = rt
        .elements()
        .into_iter()
        .find(|el| matches!(el.role, "menuitem" | "menuitemradio") && el.label.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("missing menu item {label:?}"));
    let cx = item.rect[0] + item.rect[2] * 0.5;
    let cy = item.rect[1] + item.rect[3] * 0.5;
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    settle_frames(rt);
}

#[test]
fn grid_keys_follow_visible_cells_and_leave_text_copy_to_the_editor() {
    for (scene, name, hidden, id) in [
        ("workspace-data-grid-dark", "full_name", "email", "student_id"),
        ("workspace-sql-editor-dark", "c-2", "c-3", "c-0"),
    ] {
        let mut rt = sample_runtime(true);
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        apply_scene(&mut rt, scene);
        rt.update(|s, _| {
            let table = if s.active_session().expect("session").active_table_tab().is_some() {
                s.active_data_table_mut()
            } else {
                s.active_query_result_table_mut()
            };
            table.set_column_order([name, "#", hidden, id]);
            table.hide_column(hidden);
        });
        settle_frames(&mut rt);
        let (x, y) = rt.find(&format!("r-0/{name}")).expect("name cell");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle_frames(&mut rt);
        let copy = tb_app::platform::edit_key_event(Action::EditCopy).expect("copy");
        rt.key(copy.clone());
        settle_frames(&mut rt);
        assert_eq!(clipboard.text().as_deref().map(String::as_str), Some("Troy Barnes"), "{scene}");
        for (key, row, col) in [(Key::Right, 0, 0), (Key::Down, 1, 0), (Key::Left, 1, 2), (Key::Up, 0, 2)] {
            rt.key(KeyEvent::from(key));
            settle_frames(&mut rt);
            let session = rt.state.active_session().expect("session");
            let selection = match session.active_table_tab() {
                Some(tab) => tab.selection,
                None => session.active_query_tab().expect("query").active_result_state().expect("result").selection,
            };
            assert_eq!(selection.column_for(RowKey::Existing(row)), Some(col), "{scene}");
        }
        rt.key(KeyEvent::from(Key::Enter));
        settle_frames(&mut rt);
        if name == "full_name" {
            assert!(rt.find("inline-cell-editor").is_some());
            rt.update(|s, _| s.inline_cell_edit_mut().set_selection(0, 4));
            rt.key(copy);
            settle_frames(&mut rt);
            assert_eq!(clipboard.text().as_deref().map(String::as_str), Some("Troy"));
            rt.key(KeyEvent::from(Key::Enter));
            settle_frames(&mut rt);
            assert!(find_el_by_key(&rt.elements(), "tb-data-1").focused, "resume navigating after edit");
            rt.key(KeyEvent::from(Key::Enter));
            settle_frames(&mut rt);
            assert!(rt.find("inline-cell-editor").is_some());
            rt.key(KeyEvent::from(Key::Escape));
            settle_frames(&mut rt);
            assert!(find_el_by_key(&rt.elements(), "tb-data-1").focused, "resume navigating after cancel");
        } else {
            assert!(rt.find("inline-cell-editor").is_none(), "read-only result");
        }
    }
}

#[test]
fn grid_keys_reveal_virtual_columns_and_copy_the_full_value() {
    let mut rt = sample_runtime(true);
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);
    let (x, y) = rt.find("r-0/student_id").expect("first column");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    for (key, count, name) in [(Key::Right, 6, "profile"), (Key::Right, 2, "group_id"), (Key::Left, 8, "student_id")] {
        for _ in 0..count {
            rt.key(KeyEvent::from(key.clone()));
            rt.frame(0.0);
        }
        settle_frames(&mut rt);
        let els = rt.elements();
        let cell = find_el_by_path_suffix(&els, &format!("/r-0/{name}")).expect("selected cell");
        let gutter = find_el_by_path_suffix(&els, "/r-0/#").expect("gutter");
        assert!(cell.rect[0] >= gutter.rect[0] + gutter.rect[2] - 1.0, "{name} behind gutter");
        assert!(cell.visible[2] >= cell.rect[2] - 1.0, "{name} clipped: {:?} {:?}", cell.rect, cell.visible);
        if name == "profile" {
            rt.key(tb_app::platform::edit_key_event(Action::EditCopy).expect("copy"));
            settle_frames(&mut rt);
            let tab = rt.state.active_session().expect("session").active_table_tab().expect("table");
            assert_eq!(*clipboard.text().expect("full JSON"), tab.effective_cell(RowKey::Existing(0), 6).copy_text());
        }
    }

    for _ in 0..3 {
        rt.key(KeyEvent { key: Key::Right, mods: Mods { shift: true, ..Mods::default() } });
        settle_frames(&mut rt);
    }
    assert!(find_el_by_path_suffix(&rt.elements(), "/r-0/student_id").is_none(), "column unmounted");
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);
    let els = rt.elements();
    assert!(find_el_by_key(&els, "inline-cell-editor").focused);
    let anchor = find_el_by_key(&els, "inline-editor-anchor");
    let gutter = find_el_by_path_suffix(&els, "/r-0/#").expect("gutter");
    assert!(anchor.rect[0] >= gutter.rect[0] + gutter.rect[2]);
}

#[test]
fn right_click_targets_the_pressed_cell_and_never_guesses_a_gutter_column() {
    for (scene, column, index) in [
        ("workspace-data-grid-dark", "full_name", 2),
        ("workspace-sql-editor-dark", "c-2", 2),
    ] {
        let mut rt = sample_runtime(true);
        apply_scene(&mut rt, scene);
        settle_frames(&mut rt);
        let rect = find_el_by_path_suffix(&rt.elements(), &format!("/r-0/{column}"))
            .expect("name cell").rect;
        for offset in [rect[2] / 2.0, 2.0] {
            right_click(&mut rt, rect[0] + offset, rect[1] + rect[3] / 2.0);
            let session = rt.state.active_session().expect("session");
            let selection = match session.active_table_tab() {
                Some(tab) => tab.selection,
                None => session.active_query_tab().expect("query").active_result_state().expect("result").selection,
            };
            assert_eq!(selection.column_for(RowKey::Existing(0)), Some(index), "{scene} at {offset}");
            rt.key(KeyEvent::from(Key::Escape));
            settle_frames(&mut rt);
            rt.update(|s, _| {
                s.select_table_cell(RowKey::Existing(0), 1);
            });
            settle_frames(&mut rt);
        }
        let gutter = find_el_by_path_suffix(&rt.elements(), "/r-0/#").expect("row number").rect;
        right_click(&mut rt, gutter[0] + 12.0, gutter[1] + 12.0);
        assert!(!rt.elements().iter().any(|el| el.label.as_deref() == Some("Edit Cell")));
        click_menu_item(&mut rt, "Refresh");
    }
}

#[test]
fn cell_menu_closes_after_null_and_disables_edits_until_delete_is_undone() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);
    let email = find_el_by_path_suffix(&rt.elements(), "/r-0/email").expect("email").rect;
    let open = |rt: &mut Runtime<AppState>| right_click(rt, email[0] + 12.0, email[1] + 12.0);
    open(&mut rt);
    click_menu_item(&mut rt, "Set Cell to NULL");
    let tab = rt.state.active_session().expect("session").active_table_tab().expect("table");
    assert!(tab.row_menu.is_none());
    assert_eq!(tab.effective_cell(RowKey::Existing(0), 3), CellValue::Null);

    open(&mut rt);
    click_menu_item(&mut rt, "Delete Row");
    open(&mut rt);
    for label in ["Edit Cell", "Set Cell to NULL"] {
        assert!(rt.elements().iter().any(|e| e.label.as_deref() == Some(label) && e.disabled));
    }
    click_menu_item(&mut rt, "Undo Row Delete");
    open(&mut rt);
    click_menu_item(&mut rt, "Edit Cell");
    assert!(rt.find("inline-cell-editor").is_some());
}

#[test]
fn right_click_refresh_works_on_records_empty_space_and_open_sidebar_table() {
    let mut profile = ConnectionProfile::new_sqlite("Greendale SQLite", ":memory:");
    profile.safety = SafetyPolicy::Unrestricted;
    let conn_id = profile.id;

    let mut state = AppState::init_in_memory(StoreData {
        version: tb_core::storage::STORE_SCHEMA_VERSION,
        folders: Vec::new(),
        connections: vec![profile],
    });
    state.appearance = ColorScheme::Dark;

    let sqlite_connector: SessionConnector = Arc::new(|profile, password, db_override| {
        let profile = profile.clone();
        let password = password.clone();
        let db_override = db_override.clone();
        Box::pin(async move { connect_session(&profile, password.as_deref(), db_override.as_deref()).await })
    });
    state.worker = Some(WorkerBridge::spawn_with_connector(sqlite_connector).expect("spawn sqlite worker"));

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(tb_app::platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some()
    });

    // Seed two tables (`students` and `courses`) via SQL and reload workspace objects.
    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        if let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            q.editor = rune::TextEdit::new(
                "CREATE TABLE students (student_id INTEGER PRIMARY KEY, full_name TEXT NOT NULL);\n\
                 INSERT INTO students (student_id, full_name) VALUES (1, 'Troy Barnes'), (2, 'Abed Nadir');\n\
                 CREATE TABLE courses (course_id INTEGER PRIMARY KEY, title TEXT NOT NULL);\n\
                 INSERT INTO courses (course_id, title) VALUES (1, 'Ladders');\n\
                 SELECT student_id, full_name FROM students ORDER BY student_id;",
            );
        }
        s.run_active_query(true);
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|q| !q.running && q.results.len() == 5)
    });
    rt.update(|s, _| s.reload_workspace());
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(|s| s.status.as_connected())
            .is_some_and(|c| c.objects.iter().any(|o| o.name == "students") && c.objects.iter().any(|o| o.name == "courses"))
    });

    // 1. Query result: right-click a record -> Refresh, and right-click empty space -> Refresh.
    rt.update(|s, _| s.select_active_query_result_tab(4));
    settle_frames(&mut rt);

    let (qr0_x, qr0_y) = rt.find("r-0").expect("query result row 0");
    right_click(&mut rt, qr0_x, qr0_y);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .is_some_and(|r| r.row_menu.is_some())
    );
    let q_req_before = rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .and_then(tb_app::state::QueryTabState::active_result_state)
        .expect("res")
        .refresh_req_id;
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .is_some_and(|r| !r.refreshing && r.statement.rows.len() == 2)
    });
    let q_logs_after_row_refresh = rt.state.active_session().expect("session").console_entries.len();
    assert!(q_req_before.is_none());

    let q_grid_rect = element_rect(&rt, "query-grid-clip");
    let q_last_rect = element_rect(&rt, "r-1");
    let q_empty_y = (q_last_rect[1] + q_last_rect[3] + 36.0).min(q_grid_rect[1] + q_grid_rect[3] - 12.0);
    right_click(&mut rt, q_grid_rect[0] + 160.0, q_empty_y);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .is_some_and(|r| r.space_menu.is_some())
    );
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(tb_app::state::QueryTabState::active_result_state)
            .is_some_and(|r| !r.refreshing)
            && rt.state.active_session().expect("session").console_entries.len() > q_logs_after_row_refresh
    });

    // 2. Open `students` table tab (leaving `courses` closed in the sidebar).
    rt.update(|s, tx| s.select_object("main".to_owned(), "students".to_owned(), tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.object_name == "students" && !t.page_loading && !t.structure_loading && t.page.is_some())
    });
    settle_frames(&mut rt);

    // Closed table in sidebar must NOT open sidebar context menu.
    let (courses_x, courses_y) = rt.find("sidebar/obj/main.courses").expect("sidebar courses item");
    right_click(&mut rt, courses_x, courses_y);
    assert!(
        rt.state.active_session().expect("session").sidebar_obj_menu.is_none(),
        "non-open table in sidebar should not open refresh context menu"
    );

    // Open table in sidebar opens `sidebar-obj-ctx` with Refresh (and Escape dismisses it).
    let (students_x, students_y) = rt.find("sidebar/obj/main.students").expect("sidebar students item");
    right_click(&mut rt, students_x, students_y);
    assert!(rt.state.active_session().expect("session").sidebar_obj_menu.is_some());
    rt.key(KeyEvent::from(Key::Escape));
    settle_frames(&mut rt);
    assert!(rt.state.active_session().expect("session").sidebar_obj_menu.is_none());

    right_click(&mut rt, students_x, students_y);
    assert!(rt.state.active_session().expect("session").sidebar_obj_menu.is_some());
    let req_before_sidebar = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab")
        .latest_page_req;
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.latest_page_req != req_before_sidebar && !t.page_loading && !t.structure_loading)
    });

    // 3. Record in table data grid -> Refresh.
    let (tr0_x, tr0_y) = rt.find("r-0").expect("table row 0");
    right_click(&mut rt, tr0_x, tr0_y);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.row_menu.is_some())
    );
    let req_before_row = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab")
        .latest_page_req;
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.latest_page_req != req_before_row && !t.page_loading && !t.structure_loading)
    });

    // 4. Empty space below records in table data grid -> Refresh.
    let data_grid_rect = element_rect(&rt, "data-grid-clip");
    let data_last_rect = element_rect(&rt, "r-1");
    let data_empty_y = (data_last_rect[1] + data_last_rect[3] + 40.0).min(data_grid_rect[1] + data_grid_rect[3] - 20.0);
    right_click(&mut rt, data_grid_rect[0] + 180.0, data_empty_y);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.space_menu.is_some() && t.row_menu.is_none() && t.header_menu.is_none())
    );
    let req_before_space = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab")
        .latest_page_req;
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.latest_page_req != req_before_space && !t.page_loading && !t.structure_loading)
    });

    // Right-clicking a column header still opens header_menu, not space_menu.
    let (hdr_x, hdr_y) = rt.find("header/full_name").expect("full_name header");
    right_click(&mut rt, hdr_x, hdr_y);
    assert!(
        rt.state
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some_and(|t| t.header_menu.is_some() && t.space_menu.is_none())
    );
    rt.key(KeyEvent::from(Key::Escape));
    settle_frames(&mut rt);

    // 5. Empty workspace stage (`stage-ready`, no open tabs) -> Refresh reloads workspace.
    rt.update(|s, tx| {
        let tab_ids: Vec<_> = s
            .active_session()
            .expect("session")
            .tabs
            .iter()
            .map(|t| t.id)
            .collect();
        for tid in tab_ids {
            s.close_tab(tid, tx);
        }
    });
    settle_frames(&mut rt);

    // The SQL setup script is an unsaved draft.
    click_button_by_label(&mut rt, "Discard");
    settle_frames(&mut rt);
    let stage_rect = element_rect(&rt, "stage-ready");
    right_click(&mut rt, stage_rect[0] + 40.0, stage_rect[1] + 40.0);
    assert!(rt.state.active_session().expect("session").workspace_menu.is_some());
    let ws_req_before = rt.state.active_session().expect("session").latest_req_id;
    click_menu_item(&mut rt, "Refresh");
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        let sess = rt.state.active_session().expect("session");
        sess.latest_req_id != ws_req_before
            && sess
                .status
                .as_connected()
                .is_some_and(|c| c.objects.iter().any(|o| o.name == "students"))
    });
}

#[test]
fn closing_a_session_discards_an_unfinished_connection() {
    let cluster = MockCluster::new(Duration::ZERO);
    let mut rt = worker_runtime(&cluster);
    let gate = cluster.hold_next_connect();
    let session_id = tb_core::SessionId::new(42);
    let connect = |n| WorkerCmd::Connect {
        session_id,
        req_id: tb_core::RequestId::new(n),
        profile: sample_store_data().connections[0].clone(),
        prompt_password: None,
        database: None,
        preferred_schema: None,
    };
    let worker = rt.state.worker.take().expect("worker");
    worker.send(connect(1));
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        cluster.connect_gate.lock().expect("gate").is_none()
    });
    worker.send(WorkerCmd::Disconnect { session_id });
    worker.send(connect(2));
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        worker.drain_events().iter().any(|event| matches!(event,
            tb_app::worker::WorkerEvent::Connected { req_id, .. } if req_id.get() == 2
        ))
    });
    gate.release();
    poll_until(&mut rt, Duration::from_secs(3), |_| {
        let sessions = cluster.sessions.lock().expect("mock sessions");
        sessions.len() == 2 && Arc::strong_count(&sessions[1]) == 1
    });
    assert!(worker.drain_events().is_empty());
}

#[test]
fn export_reveal_toast_and_multi_mime_clipboard() {
    let clipboard = rune::clipboard::memory();
    let mut rt = sample_runtime(true);
    rt.use_clipboard(&clipboard);
    apply_scene(&mut rt, "workspace-export-modal");
    rt.frame(0.1);

    rt.update(|s, tx| {
        s.set_export_format(ExportFormat::Json);
        s.copy_export_to_clipboard(tx);
    });
    rt.frame(0.1);
    let plain = clipboard.text().expect("plain clipboard text");
    let json_bytes = clipboard
        .read_format("application/json")
        .expect("application/json clipboard payload");
    assert_eq!(json_bytes, plain.as_bytes());
    assert!(plain.contains('['));

    rt.update(|s, _| {
        s.set_notice_with_reveal(
            "Exported 3 rows to /tmp/greendale.json",
            std::path::PathBuf::from("/tmp/greendale.json"),
        );
    });
    rt.frame(0.1);
    let reveal_btn = rt
        .elements()
        .into_iter()
        .find(|e| e.label.as_deref() == Some("Reveal"));
    assert!(reveal_btn.is_some(), "export success toast should include Reveal action");
}

#[test]
fn sql_close_from_keyboard_and_tab_button_can_cancel_save_or_discard() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, tx| s.open_new_query_tab(tx));
    settle_frames(&mut rt);
    let sql = "SELECT full_name FROM students";
    rt.key(KeyEvent::from(Key::Text(sql.into())));
    rt.key(KeyEvent { key: Key::Command('w'), mods: Mods { cmd: true, ..Mods::default() } });
    settle_frames(&mut rt);
    assert!(rt.find("save-query-discard-btn").is_some());
    rt.key(KeyEvent::from(Key::Escape));
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.active_query_tab().expect("draft").editor.text, sql);

    let close = rt.elements().into_iter().filter(|e| {
        e.path.contains("session-tabs-") && e.key.as_deref() == Some("close")
    }).max_by(|a, b| a.rect[0].total_cmp(&b.rect[0])).expect("last tab close button").rect;
    let (x, y) = (close[0] + close[2] / 2.0, close[1] + close[3] / 2.0);
    rt.pointer_move(x, y);
    settle_frames(&mut rt);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    assert!(rt.find("save-query-name").is_some());
    rt.update(|s, _| *s.save_query_name_mut() = rune::TextEdit::new("Greendale roster"));
    click_button_by_label(&mut rt, "Save");
    settle_frames(&mut rt);
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.tabs.len(), 2);
    let saved = session.saved_queries.iter().find(|q| q.name == "Greendale roster").expect("saved");
    assert_eq!(saved.sql, sql);
    let id = saved.id;
    rt.update(|s, tx| {
        s.open_saved_query(id, tx);
        s.active_query_editor_mut().text.push_str(" ORDER BY full_name");
        s.close_active_tab(tx);
    });
    settle_frames(&mut rt);
    assert!(rt.find("save-query-name").is_none());
    click_button_by_label(&mut rt, "Discard");
    settle_frames(&mut rt);
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.tabs.len(), 2);
    assert_eq!(session.saved_queries.iter().find(|q| q.id == id).expect("original").sql, sql);
}

#[test]
fn closing_a_session_autosaves_and_restores_query_drafts_on_reopen() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    let (conn_id, db_name) = {
        let session = rt.state.active_session().expect("session");
        (
            session.profile.id,
            session.current_database_name().expect("db name").to_owned(),
        )
    };
    let first_sql = "SELECT * FROM students";
    let second_sql = "SELECT * FROM study_groups";
    rt.update(|s, tx| {
        for sql in [first_sql, second_sql] {
            s.open_new_query_tab(tx);
            s.active_query_editor_mut().text = sql.into();
        }
        s.close_active_session(tx);
    });
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(rt.state.sessions.is_empty());

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, Some(db_name), tx));
    settle_frames(&mut rt);
    let session = rt.state.active_session().expect("reopened session");
    let queries: Vec<_> = session.tabs.iter().filter_map(|t| t.as_query()).collect();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].editor.text, first_sql);
    assert_eq!(queries[1].editor.text, second_sql);
    assert!(queries[0].is_dirty());
    assert!(queries[1].is_dirty());
    assert!(queries[0].results.is_empty());
    assert!(queries[1].results.is_empty());
    assert_eq!(session.active_tab, Some(queries[1].tab_id));

    rt.update(|s, tx| s.open_new_query_tab(tx));
    let newest = rt.state.active_session().expect("session").active_query_tab().expect("new tab");
    assert_eq!(newest.title, "Query 3");
}

#[test]
fn sql_draft_autosaves_on_window_close_restart_and_quit() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-update-ready");
    let (conn_id, db_name) = {
        let session = rt.state.active_session().expect("session");
        (
            session.profile.id,
            session.current_database_name().expect("db name").to_owned(),
        )
    };
    let sql = "SELECT * FROM students";
    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = sql.into();
        assert_eq!(s.handle_close_request(tx), rune::CloseResponse::Close);
    });
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    rt.update(|s, tx| s.restart_to_update(tx));
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    rt.update(|s, tx| assert_eq!(s.handle_quit_request(rune::QuitReason::User, tx), rune::QuitResponse::Quit));
    rt.frame(0.1);
    assert!(matches!(rt.state.overlay, OverlayState::None));

    rt.update(|s, tx| {
        s.sessions.clear();
        s.screen = Screen::Launcher;
        s.start_or_focus_connection(conn_id, None, Some(db_name), tx);
    });
    let session = rt.state.active_session().expect("reopened session");
    let q = session.active_query_tab().expect("restored draft");
    assert_eq!(q.editor.text, sql);
    assert!(q.is_dirty());
    assert!(q.results.is_empty());
}

#[test]
fn save_before_close_rechecks_the_buffer_after_the_worker_replies() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    let cluster = MockCluster::new(Duration::ZERO);
    rt.state.worker = Some(WorkerBridge::spawn_with_connector(cluster.connector()).expect("worker"));
    rt.update(|s, tx| {
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT 1".into();
        s.close_active_tab(tx);
        s.submit_save_query_modal(tx);
        assert_eq!(s.active_session().expect("session").tabs.len(), 3);
        s.active_query_editor_mut().text = "SELECT 2".into();
    });
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().and_then(SessionState::active_query_tab).is_some_and(|q| q.saved_query_id.is_some())
    });
    let tab = rt.state.active_session().expect("session").active_query_tab().expect("newer draft");
    let id = tab.saved_query_id.expect("saved query");
    assert_eq!(tab.saved_snapshot, "SELECT 1");
    assert_eq!(tab.editor.text, "SELECT 2");
    assert!(tab.is_dirty());
    assert!(matches!(rt.state.overlay, OverlayState::SaveQuery(_)));
    rt.update(|s, tx| s.submit_save_query_modal(tx));
    poll_until(&mut rt, Duration::from_secs(3), |rt| {
        rt.state.active_session().expect("session").tabs.len() == 2
    });
    let session = rt.state.active_session().expect("session");
    assert_eq!(session.saved_queries.iter().find(|q| q.id == id).expect("updated").sql, "SELECT 2");
}

#[test]
fn close_shortcut_stages_the_active_edit_before_deciding_whether_to_close() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, tx| assert!(s.begin_cell_edit(RowKey::Existing(0), 2, tx)));
    settle_frames(&mut rt);
    rt.key(KeyEvent::from(Key::Text("Troy and Abed".to_owned())));
    rt.key(KeyEvent { key: Key::Command('w'), mods: Mods { cmd: true, ..Mods::default() } });
    settle_frames(&mut rt);
    let tab = rt.state.active_session().expect("session").active_table_tab().expect("table");
    assert!(tab.editing_cell.is_none());
    assert_eq!(tab.effective_cell(RowKey::Existing(0), 2), CellValue::Text("Troy and Abed".to_owned()));
    assert!(rt.find("staged-diff-drawer").is_some());
}

#[test]
fn closing_an_unchanged_background_editor_keeps_the_current_screen_and_tab() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, tx| {
        let tid = s.active_session().expect("session").active_tab.expect("table");
        assert!(s.begin_cell_edit(RowKey::Existing(0), 2, tx));
        s.open_new_query_tab(tx);
        let current = s.active_session().expect("session").active_tab;
        s.close_tab(tid, tx);
        let session = s.active_session().expect("session");
        assert_eq!(session.active_tab, current);
        assert!(!session.tabs.iter().any(|tab| tab.id == tid));
    });
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, tx| {
        let sid = s.active_session().expect("session").id;
        assert!(s.begin_cell_edit(RowKey::Existing(0), 2, tx));
        s.screen = Screen::Launcher;
        s.overlay = OverlayState::Settings;
        s.close_session(sid, tx);
        assert!(!s.sessions.contains_key(&sid));
        assert_eq!(s.screen, Screen::Launcher);
        assert!(matches!(s.overlay, OverlayState::Settings));
    });
}

#[test]
fn session_close_preserves_an_inactive_edit_if_staging_fails() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, tx| {
        assert!(s.begin_cell_edit(RowKey::Existing(0), 0, tx));
        s.inline_cell_edit_mut().text = "101".to_owned();
        let session = s.active_session_mut().expect("session");
        session.profile.safety = SafetyPolicy::ReadOnly;
        session.active_table_tab_mut().expect("table").view_mode = TableViewMode::Structure;
        let other = session.tabs[1].id;
        s.activate_tab(other, tx);
    });
    settle_frames(&mut rt);
    rt.update(|s, tx| s.close_active_session(tx));
    settle_frames(&mut rt);
    let tab = rt.state.active_session().expect("session").active_table_tab().expect("table");
    assert_eq!(tab.editing_cell.as_ref().expect("editor").edit.text, "101");
    assert!(find_el_by_key(&rt.elements(), "inline-cell-editor").focused);
    assert!(!tab.staged.has_changes());
    rt.update(|_, tx| tx.scroll_to_x("tb-data-1/viewport-scroll-area/viewport", 3000.0));
    settle_frames(&mut rt);
    assert!(rt.find("inline-cell-editor").is_none());
    rt.update(|s, tx| s.close_active_session(tx));
    settle_frames(&mut rt);
    assert!(find_el_by_key(&rt.elements(), "inline-cell-editor").focused);
}

#[test]
fn closing_a_running_query_keeps_cancel_available_until_completion() {
    let mut rt = sample_runtime(false);
    apply_scene(&mut rt, "workspace-sql-editor-light");
    let session = rt.state.active_session().expect("session");
    let sid = session.id;
    let tid = session.active_tab.expect("query");
    let other = session.tabs[0].id;
    rt.update(|s, tx| {
        s.activate_tab(other, tx);
        s.close_tab(tid, tx);
    });
    settle_frames(&mut rt);
    let (x, y) = rt.find("query-cancel-btn").expect("running tab remains reachable");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle_frames(&mut rt);
    rt.update(|s, tx| s.close_session(sid, tx));
    let tab = rt.state.active_session().expect("session").active_query_tab().expect("query");
    assert!(tab.cancelling);
    rt.update(|s, tx| {
        let tab = s.active_session_mut().expect("session").active_query_tab_mut().expect("query");
        tab.running = false;
        tab.cancelling = false;
        tab.active_req_id = None;
        s.close_session(sid, tx);
    });
    assert!(!rt.state.sessions.contains_key(&sid));
}

#[test]
fn quit_and_window_close_route_staged_edits_to_review() {
    let spec = rune::AppSpec::new(
        "TableBricks",
        (1280.0, 800.0),
        || AppState::init_in_memory(sample_store_data()),
        views::view,
    );
    let mut rt = rune::App::new(spec)
        .on_close_request(AppState::handle_close_request)
        .on_quit_request_with_reason(AppState::handle_quit_request)
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, _| s.toggle_delete_row(RowKey::Existing(0)));
    assert_eq!(rt.request_close(), rune::CloseResponse::Defer);
    settle_frames(&mut rt);
    assert!(rt.find("staged-diff-drawer").is_some());
    rt.update(|s, tx| {
        s.close_staged_diff_drawer();
        assert!(dispatch_action(s, Action::CloseWindow, tx));
    });
    settle_frames(&mut rt);
    assert!(rt.take_shell_request().is_none());
    assert!(rt.find("staged-diff-drawer").is_some());
    for reason in [rune::QuitReason::User, rune::QuitReason::Update, rune::QuitReason::SessionEnd] {
        rt.update(|s, _| {
            s.close_staged_diff_drawer();
            if reason == rune::QuitReason::Update {
                s.update.snapshot.status = UpdateStatus::Installing { version: "0.3.0".into() };
            }
        });
        assert_eq!(rt.request_quit(reason), rune::QuitResponse::Defer);
        settle_frames(&mut rt);
        assert!(!rt.quitted());
        assert!(rt.find("staged-diff-drawer").is_some());
        if reason == rune::QuitReason::Update {
            assert!(has_text(&rt, "Quit and reopen TableBricks to finish updating."));
        }
    }
    rt.update(|s, _| s.discard_staged_changes());
    assert!(!rt.state.has_uncommitted_staged_edits());
    assert_eq!(rt.request_quit(rune::QuitReason::User), rune::QuitResponse::Quit);
    assert!(rt.quitted());
}

#[test]
fn all_scenes_pass_strict_keys_overflow_and_a11y_audit() {
    let mut dup_report = Vec::new();
    let mut overflow_report = Vec::new();
    let mut a11y_report = Vec::new();

    let audit_opts = rune::A11yAuditOptions::new()
        // Dense desktop SQL grid, menubar, and toolbar rows intentionally use <24pt hit height.
        .disable(rune::A11yAuditRule::SmallTarget)
        // Upstream rune_kit::TextInput::clear_button() renders an internal non-focusable `key("action")` button.
        .allow_key("action");

    for (name, _) in tb_app::scenes::SCENES {
        let mut rt = sample_runtime(true).strict_keys(true);
        apply_scene(&mut rt, name);
        settle_frames(&mut rt);

        let dups = rt.duplicate_keys();
        if !dups.is_empty() {
            dup_report.push(format!("{name}: {dups:?}"));
        }
        let overflows = rt.overflow_warnings();
        if !overflows.is_empty() {
            overflow_report.push(format!("{name}: {overflows:?}"));
        }
        let issues = rt.a11y_audit_with(&audit_opts);
        if !issues.is_empty() {
            a11y_report.push(format!("{name}: {issues:?}"));
        }
    }

    assert!(
        dup_report.is_empty() && overflow_report.is_empty() && a11y_report.is_empty(),
        "scene sweep findings:\nDUPLICATES ({}):\n{}\nOVERFLOWS ({}):\n{}\nA11Y ({}):\n{}",
        dup_report.len(),
        dup_report.join("\n"),
        overflow_report.len(),
        overflow_report.join("\n"),
        a11y_report.len(),
        a11y_report.join("\n"),
    );
}

#[test]
fn zero_column_select_renders_result_view_instead_of_dml_rows_affected() {
    let mut rt = sample_runtime(true);
    apply_scene(&mut rt, "workspace-sql-editor-dark");
    settle_frames(&mut rt);

    rt.update(|s, _| {
        let q = s
            .active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("query tab");
        q.replace_results(vec![
            QueryStatementResult {
                sql: "select from people.students where id in (select student_id from people.club_memberships where club_id = 31)".to_owned(),
                has_result_set: true,
                columns: Vec::new(),
                rows: vec![Vec::new(); 30],
                raw_rows: vec![Vec::new(); 30],
                edit_target: None,
                rows_affected: None,
                truncated: false,
                total_rows_seen: 30,
                elapsed_ms: 1,
                error: None,
            },
            QueryStatementResult {
                sql: "select from people.students where false".to_owned(),
                has_result_set: true,
                columns: Vec::new(),
                rows: Vec::new(),
                raw_rows: Vec::new(),
                edit_target: None,
                rows_affected: None,
                truncated: false,
                total_rows_seen: 0,
                elapsed_ms: 1,
                error: None,
            },
            QueryStatementResult {
                sql: "select from people.students".to_owned(),
                has_result_set: true,
                columns: Vec::new(),
                rows: vec![Vec::new(); 10],
                raw_rows: vec![Vec::new(); 10],
                edit_target: None,
                rows_affected: None,
                truncated: true,
                total_rows_seen: 30,
                elapsed_ms: 2,
                error: None,
            },
        ]);
    });
    settle_frames(&mut rt);

    assert!(has_text(&rt, "Result 1 (30)"));
    assert!(has_text(&rt, "30 rows · 0 columns · 1 ms"));
    assert!(has_text(&rt, "Query returned 30 rows with 0 columns"));
    assert!(!has_text(&rt, "30 rows affected"));
    assert!(!has_text(&rt, "Stmt 1 (30 rows)"));
    assert!(rt.find("query-zero-columns").is_some());
    assert!(rt.find("query-dml-summary").is_none());
    assert!(rt.find("query-export-btn").is_none());

    rt.update(|s, tx| {
        assert!(s.open_export_modal_for_active_tab(tx));
    });
    settle_frames(&mut rt);
    assert!(matches!(rt.state.overlay, OverlayState::None));
    assert!(has_text(&rt, "No columns available to export"));

    rt.update(|s, _| s.select_active_query_result_tab(1));
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Result 2 (0)"));
    assert!(has_text(&rt, "Query returned 0 rows with 0 columns"));
    assert!(rt.find("query-dml-summary").is_none());

    rt.update(|s, _| s.select_active_query_result_tab(2));
    settle_frames(&mut rt);
    assert!(has_text(&rt, "Result 3 (10+)"));
    assert!(has_text(&rt, "Showing 10 of 30 rows"));
    assert!(has_text(&rt, "Query returned 10 of 30 rows with 0 columns"));
    assert!(rt.find("query-dml-summary").is_none());
}

#[test]
fn workspace_queries_persist_across_restart_without_results_and_tab_close_still_prompts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_dir = dir.path().join("workspaces");
    let store_data = sample_store_data();
    let conn_id = store_data.connections[0].id;
    let clean_saved_id = SavedQueryId::new();
    let dirty_saved_id = SavedQueryId::new();

    let make_runtime = |ws_path: std::path::PathBuf| {
        let mut state = AppState::init_in_memory(store_data.clone());
        state.persist_enabled = true;
        state.store_path = dir.path().join("connections.json");
        state.settings_path = dir.path().join("settings.json");
        state.workspace_state_dir = Some(ws_path);
        let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.on_key = Some(tb_app::platform::handle_global_key);
        rt.poll = Some(AppState::poll);
        rt
    };

    let mut rt = make_runtime(ws_dir.clone());
    rt.update(|s, tx| {
        s.start_or_focus_connection(conn_id, None, None, tx);
        let session = s.active_session_mut().expect("session");
        session.saved_queries = vec![
            SavedQuery {
                id: clean_saved_id,
                connection_id: Some(conn_id),
                folder: None,
                name: "Clean roster".to_owned(),
                sql: "SELECT id FROM students".to_owned(),
                updated_at: chrono::Utc::now(),
            },
            SavedQuery {
                id: dirty_saved_id,
                connection_id: Some(conn_id),
                folder: None,
                name: "Dirty study groups".to_owned(),
                sql: "SELECT * FROM study_groups".to_owned(),
                updated_at: chrono::Utc::now(),
            },
        ];
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT full_name FROM students".to_owned();
        let draft_tab_id = s.active_session().expect("session").active_tab.expect("draft tab");
        s.active_session_mut()
            .expect("session")
            .active_query_tab_mut()
            .expect("draft query")
            .replace_results(vec![QueryStatementResult {
                sql: "SELECT full_name FROM students".to_owned(),
                has_result_set: true,
                columns: vec![ColumnMeta {
                    name: "full_name".to_owned(),
                    data_type: "text".to_owned(),
                    udt_name: "text".to_owned(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    is_unique: false,
                    comment: None,
                    foreign_key: None,
                }],
                rows: vec![vec![CellValue::Text("Troy Barnes".to_owned())]],
                raw_rows: Vec::new(),
                edit_target: None,
                rows_affected: None,
                truncated: false,
                total_rows_seen: 1,
                elapsed_ms: 4,
                error: None,
            }]);

        s.open_saved_query(clean_saved_id, tx);
        s.open_saved_query(dirty_saved_id, tx);
        s.active_query_editor_mut().text = "SELECT * FROM study_groups WHERE name = 'Spanish 101'".to_owned();
        // Untouched blank tab should not be persisted.
        s.open_new_query_tab(tx);
        // Reorder dirty saved tab before clean saved tab, then focus draft tab.
        s.reorder_tabs(2, 1);
        s.activate_tab(draft_tab_id, tx);
        assert_eq!(s.handle_quit_request(rune::QuitReason::User, tx), rune::QuitResponse::Quit);
    });

    let ws_store = WorkspaceStateStore::at(ws_dir.clone());
    assert!(ws_store.path_for(conn_id).is_file());

    // Fresh app instance restarts from disk.
    let mut rt2 = make_runtime(ws_dir.clone());
    rt2.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    settle_frames(&mut rt2);

    let session = rt2.state.active_session().expect("restored session");
    let queries: Vec<_> = session.tabs.iter().filter_map(|t| t.as_query()).collect();
    assert_eq!(queries.len(), 3, "untouched blank tab must not be restored");
    assert_eq!(queries[0].title, "Query 1");
    assert_eq!(queries[0].editor.text, "SELECT full_name FROM students");
    assert_eq!(queries[0].saved_query_id, None);
    assert!(queries[0].is_dirty());
    assert!(queries[0].results.is_empty());
    assert!(!queries[0].running);
    assert_eq!(queries[1].title, "Dirty study groups");
    assert_eq!(queries[1].saved_query_id, Some(dirty_saved_id));
    assert_eq!(queries[1].saved_snapshot, "SELECT * FROM study_groups");
    assert_eq!(queries[1].editor.text, "SELECT * FROM study_groups WHERE name = 'Spanish 101'");
    assert!(queries[1].is_dirty());
    assert_eq!(queries[2].title, "Clean roster");
    assert_eq!(queries[2].saved_query_id, Some(clean_saved_id));
    assert_eq!(queries[2].saved_snapshot, "SELECT id FROM students");
    assert!(!queries[2].is_dirty());
    assert_eq!(session.active_tab, Some(queries[0].tab_id));

    // Closing a restored dirty tab still offers to save; discarding removes it from disk.
    rt2.update(|s, tx| {
        s.close_active_tab(tx);
    });
    settle_frames(&mut rt2);
    assert!(matches!(rt2.state.overlay, OverlayState::SaveQuery(_)));
    click_button_by_label(&mut rt2, "Discard");
    settle_frames(&mut rt2);
    assert_eq!(rt2.state.active_session().expect("session").tabs.len(), 2);

    // Third restart verifies the discarded tab does not reappear.
    let mut rt3 = make_runtime(ws_dir);
    rt3.update(|s, tx| s.start_or_focus_connection(conn_id, None, None, tx));
    let session3 = rt3.state.active_session().expect("third session");
    let titles: Vec<_> = session3.tabs.iter().map(|t| t.title()).collect();
    assert_eq!(titles, vec!["Dirty study groups", "Clean roster"]);
}

#[test]
fn typing_in_query_editor_debounces_autosave_to_disk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_dir = dir.path().join("workspaces");
    let mut rt = sample_runtime(true);

    apply_scene(&mut rt, "workspace-data-grid-dark");
    rt.update(|s, _| {
        s.persist_enabled = true;
        s.store_path = dir.path().join("connections.json");
        s.settings_path = dir.path().join("settings.json");
        s.workspace_state_dir = Some(ws_dir.clone());
    });
    let conn_id = rt.state.active_session().expect("session").profile.id;
    let ws_store = WorkspaceStateStore::at(ws_dir);
    rt.update(|s, tx| s.open_new_query_tab(tx));
    settle_frames(&mut rt);

    let typed = "SELECT 'Troy Barnes' AS student";
    rt.key(KeyEvent::from(Key::Text(typed.to_owned())));
    rt.frame(0.1);
    assert!(!ws_store.path_for(conn_id).exists(), "autosave should wait for debounce");

    rt.frame(WORKSPACE_AUTOSAVE_DEBOUNCE_SECS + 0.1);
    let persisted = ws_store.load(conn_id).expect("load autosaved state");
    let scope = rt
        .state
        .active_session()
        .expect("session")
        .current_database_name()
        .expect("db name");
    let db_state = persisted.database(scope).expect("database scope saved");
    assert_eq!(db_state.query_tabs.len(), 1);
    assert_eq!(db_state.query_tabs[0].sql, typed);
}

#[test]
fn multi_database_and_no_db_connections_isolate_and_restore_queries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_dir = dir.path().join("workspaces");
    let mut profile = ConnectionProfile::new_postgres("greendale_multi", "127.0.0.1", "troy");
    profile.database = Some("greendale".to_owned());
    let conn_id = profile.id;
    let store_data = StoreData {
        connections: vec![profile.clone()],
        ..StoreData::default()
    };

    let mut state = AppState::init_in_memory(store_data.clone());
    state.persist_enabled = true;
    state.store_path = dir.path().join("connections.json");
    state.settings_path = dir.path().join("settings.json");
    state.workspace_state_dir = Some(ws_dir.clone());
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.poll = Some(AppState::poll);

    rt.update(|s, tx| {
        s.start_or_focus_connection(conn_id, None, None, tx);
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT * FROM greendale_students".to_owned();
        s.open_database_session("study_room_f".to_owned(), tx);
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT * FROM study_room_logs".to_owned();
        let sids: Vec<_> = s.sessions.keys().copied().collect();
        for sid in sids {
            s.close_session(sid, tx);
        }
    });
    assert!(rt.state.sessions.is_empty());

    rt.update(|s, tx| s.start_or_focus_connection(conn_id, None, Some("greendale".to_owned()), tx));
    let db1_sql = rt.state.active_session().expect("db1").active_query_tab().expect("q1").editor.text.clone();
    assert_eq!(db1_sql, "SELECT * FROM greendale_students");

    rt.update(|s, tx| s.open_database_session("study_room_f".to_owned(), tx));
    let db2_sql = rt.state.active_session().expect("db2").active_query_tab().expect("q2").editor.text.clone();
    assert_eq!(db2_sql, "SELECT * FROM study_room_logs");

    // Connection profile with database = None restores queries once a database is selected.
    let mut no_db_profile = profile;
    no_db_profile.database = None;
    let mut state2 = AppState::init_in_memory(StoreData {
        connections: vec![no_db_profile],
        ..StoreData::default()
    });
    state2.persist_enabled = true;
    state2.store_path = dir.path().join("connections.json");
    state2.settings_path = dir.path().join("settings.json");
    state2.workspace_state_dir = Some(ws_dir);
    let mut rt2 = Runtime::new(state2, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt2.update(|s, tx| {
        s.start_or_focus_connection(conn_id, None, None, tx);
        assert!(s.active_session().expect("no-db session").tabs.is_empty());
        s.select_database("greendale".to_owned(), tx);
    });
    let restored = rt2.state.active_session().expect("selected db session").active_query_tab().expect("restored");
    assert_eq!(restored.editor.text, "SELECT * FROM greendale_students");
}

#[test]
fn delete_connection_cleans_workspace_file_and_corrupt_file_is_preserved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_dir = dir.path().join("workspaces");
    let ws_store = WorkspaceStateStore::at(ws_dir.clone());
    let store_data = sample_store_data();
    let conn_id = store_data.connections[0].id;
    let conn2_id = store_data.connections[1].id;

    let mut state = AppState::init_in_memory(store_data);
    state.persist_enabled = true;
    state.store_path = dir.path().join("connections.json");
    state.settings_path = dir.path().join("settings.json");
    state.workspace_state_dir = Some(ws_dir.clone());
    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));

    rt.update(|s, tx| {
        s.start_or_focus_connection(conn_id, None, None, tx);
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT * FROM study_groups".to_owned();
        s.flush_all_workspace_states();
    });

    // Deleting the connection removes its workspace file from disk.
    let ws_file = ws_store.path_for(conn_id);
    assert!(ws_file.is_file());
    rt.update(|s, _| s.delete_connection(conn_id));
    assert!(!ws_file.exists());

    // Corrupt workspace file surfaces an error notice, allows opening, and is preserved on disk.
    let corrupt_path = ws_store.path_for(conn2_id);
    std::fs::create_dir_all(&ws_dir).expect("create ws_dir");
    std::fs::write(&corrupt_path, b"{corrupt").expect("write corrupt file");
    rt.update(|s, tx| {
        s.start_or_focus_connection(conn2_id, None, None, tx);
        s.open_new_query_tab(tx);
        s.active_query_editor_mut().text = "SELECT * FROM students".to_owned();
        s.flush_all_workspace_states();
    });
    assert!(rt.state.status_notice.as_ref().is_some_and(|n| n.is_error));
    assert_eq!(std::fs::read(&corrupt_path).expect("read corrupt file"), b"{corrupt");
}

#[test]
fn inline_editor_stays_open_when_validation_fails_on_navigation() {
    let mut rt = editable_students_query();
    rt.update(|s, tx| {
        assert!(s.insert_staged_row(tx));
        let origin_key = s
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(|q| q.active_result_if_visible())
            .and_then(|r| r.editing_cell.as_ref())
            .expect("draft inline editor")
            .row_key;
        let RowKey::Draft(draft_id) = origin_key else { panic!("expected draft row") };
        let origin_col = 1;
        // Force a NOT NULL column edit with EditOrigin::Null + empty text so staging fails validation.
        s.cancel_inline_cell_edit();
        s.active_session_mut()
            .and_then(SessionState::active_query_tab_mut)
            .and_then(|q| q.active_result_if_visible_mut())
            .expect("active result")
            .staged
            .stage_insert_cell_edit(draft_id, origin_col, StagedCellValue::Null);
        assert!(s.begin_cell_edit(origin_key, origin_col, tx));

        // Moving to another cell, row, editor, Tab, result tab, Explain, or Save must fail and preserve the editor.
        assert!(!s.select_table_cell(RowKey::Existing(0), 1));
        assert!(s.active_session().and_then(SessionState::active_query_tab).and_then(|q| q.active_result_if_visible()).and_then(|r| r.editing_cell.as_ref()).is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));
        assert!(s.status_notice.as_ref().is_some_and(|n| n.is_error && n.message.contains("NOT NULL")));

        s.select_active_tab_row("r-0");
        assert!(s.active_session().and_then(SessionState::active_query_tab).and_then(|q| q.active_result_if_visible()).and_then(|r| r.editing_cell.as_ref()).is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        assert!(!s.begin_cell_edit(RowKey::Existing(0), 2, tx));
        assert!(s.active_session().and_then(SessionState::active_query_tab).and_then(|q| q.active_result_if_visible()).and_then(|r| r.editing_cell.as_ref()).is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        assert!(s.commit_and_advance_inline_cell_edit(false, tx));
        assert!(s.active_session().and_then(SessionState::active_query_tab).and_then(|q| q.active_result_if_visible()).and_then(|r| r.editing_cell.as_ref()).is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        s.select_active_query_result_tab(0);
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert_eq!(q.active_result, 2);
        assert!(q.results[2].editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        s.show_active_query_explain_tab();
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert!(!q.show_explain);
        assert!(q.results[2].editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        assert!(s.handle_primary_save(tx));
        assert!(matches!(s.overlay, OverlayState::None));
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert!(q.results[2].editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        s.clear_active_tab_row_selection();
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert_eq!(q.results[2].selection, tb_app::state::GridSelection::Cell(origin_key, origin_col));
        assert!(q.results[2].editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));

        assert!(s.run_active_query_explain(false));
        let q = s.active_session().and_then(SessionState::active_query_tab).expect("query");
        assert!(!q.show_explain);
        assert!(q.results[2].editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == origin_col));
    });

    settle_frames(&mut rt);
    let (origin_key, origin_id) = {
        let editing = rt
            .state
            .active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(|q| q.active_result_if_visible())
            .and_then(|r| r.editing_cell.as_ref())
            .expect("draft inline editor");
        let RowKey::Draft(draft_id) = editing.row_key else { panic!("expected draft row") };
        (editing.row_key, format!("new-{}", draft_id.0))
    };

    let gutter = find_el_by_path_suffix(&rt.elements(), "/r-0/#").expect("row 0 gutter").rect;
    rt.pointer_down(gutter[0] + 6.0, gutter[1] + 6.0);
    rt.pointer_up(gutter[0] + 6.0, gutter[1] + 6.0);
    settle_frames(&mut rt);
    let res = &rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .expect("query")
        .results[2];
    assert!(res.table.is_selected(&origin_id));
    assert!(!res.table.is_selected("r-0"));
    assert_eq!(res.selection, tb_app::state::GridSelection::Cell(origin_key, 1));
    assert!(res.editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == 1));

    let other_cell = find_el_by_path_suffix(&rt.elements(), "/r-0/c-2").expect("row 0 col 2").rect;
    right_click(&mut rt, other_cell[0] + 8.0, other_cell[1] + 8.0);
    let res = &rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .expect("query")
        .results[2];
    assert!(res.row_menu.is_none());
    assert!(res.editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == 1));

    let gutter = find_el_by_path_suffix(&rt.elements(), "/r-0/#").expect("row 0 gutter").rect;
    right_click(&mut rt, gutter[0] + 6.0, gutter[1] + 6.0);
    let res = &rt
        .state
        .active_session()
        .and_then(SessionState::active_query_tab)
        .expect("query")
        .results[2];
    assert!(res.row_menu.is_none());
    assert!(res.editing_cell.as_ref().is_some_and(|e| e.row_key == origin_key && e.col_idx == 1));
}

#[test]
fn m7_ca_cert_visibility_hidden_column_recovery_and_picker_clamp() {
    // Medium #24: non-empty ca_cert remains visible even when ssl_mode is Disable.
    let mut rt = sample_runtime(true);
    rt.update(|s, tx| {
        s.open_new_connection_form(tx);
        if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
            form.ssl_mode = tb_core::SslMode::Disable;
            form.ca_cert.text = "/certs/greendale.pem".to_owned();
        }
    });
    settle_frames(&mut rt);
    assert!(rt.find("form-ca-cert").is_some(), "expected form-ca-cert to stay visible when non-empty");

    // Medium #25: hiding all data columns remains recoverable from "#" header and space menus.
    apply_scene(&mut rt, "workspace-data-grid-dark");
    settle_frames(&mut rt);
    let col_names: Vec<String> = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .and_then(|t| t.page.as_ref())
        .expect("table page")
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert!(!col_names.is_empty());

    rt.update(|s, _| {
        let t = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        for name in &col_names {
            t.data_table.hide_column(name.clone());
        }
    });
    settle_frames(&mut rt);
    let gutter_hdr = rt
        .elements()
        .into_iter()
        .find(|el| el.role == "columnheader" && el.label.as_deref() == Some("#"))
        .expect("gutter header")
        .rect;
    right_click(&mut rt, gutter_hdr[0] + 6.0, gutter_hdr[1] + 6.0);
    click_menu_item(&mut rt, "Show All Hidden Columns");
    let any_still_hidden = &rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab")
        .data_table;
    assert!(
        col_names.iter().all(|name| !any_still_hidden.is_column_hidden(name)),
        "expected '#' header menu to restore all hidden columns"
    );

    rt.update(|s, _| {
        let t = s
            .active_session_mut()
            .and_then(SessionState::active_table_tab_mut)
            .expect("table tab");
        for name in &col_names {
            t.data_table.hide_column(name.clone());
        }
    });
    settle_frames(&mut rt);
    let space_anchor = element_rect(&rt, "data-grid-clip");
    right_click(&mut rt, space_anchor[0] + space_anchor[2] - 20.0, space_anchor[1] + space_anchor[3] - 20.0);
    click_menu_item(&mut rt, "Show All Hidden Columns");
    let t = rt
        .state
        .active_session()
        .and_then(SessionState::active_table_tab)
        .expect("table tab");
    assert!(
        col_names.iter().all(|name| !t.data_table.is_column_hidden(name)),
        "expected table space menu to restore all hidden columns"
    );

    // Medium #26: picker Enter clamps highlighted index after backing list shrinks.
    rt.update(|s, tx| {
        if let Some(connected) = s.active_session_mut().and_then(|sess| sess.status.as_connected_mut()) {
            connected.objects.truncate(3);
        }
        s.open_picker(PickerKind::QuickJump, tx);
        if let OverlayState::Picker(ref mut p) = s.overlay {
            p.highlighted = 2;
        }
        if let Some(connected) = s.active_session_mut().and_then(|sess| sess.status.as_connected_mut()) {
            connected.objects.truncate(1);
        }
    });
    settle_frames(&mut rt);
    rt.key(KeyEvent::from(Key::Enter));
    settle_frames(&mut rt);
    assert!(
        matches!(rt.state.overlay, OverlayState::None),
        "expected picker Enter to clamp and activate the remaining object"
    );
}
