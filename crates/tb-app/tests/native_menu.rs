#![allow(clippy::expect_used)]

use std::fs;
use std::path::Path;

use rune::{App, AppSpec, ColorScheme, Env, Runtime, TextEdit};
use tb_app::platform::{self, Action, MenuContext, dispatch_action};
use tb_app::scenes::sample_store_data;
use tb_app::state::{AppState, ConnectionState, Screen, SessionState};
use tb_app::views;
use tb_core::RequestId;

fn build_launcher_state() -> AppState {
    let mut state = AppState::init_in_memory(sample_store_data());
    state.appearance = ColorScheme::Dark;
    state
}

fn build_workspace_state() -> AppState {
    let mut state = build_launcher_state();
    let sid = state.alloc_session_id();
    let mut session = SessionState::new(sid, state.connections[0].clone(), RequestId::new(1));
    session.status = ConnectionState::Disconnected { reason: None };
    state.sessions.insert(sid, session);
    state.screen = Screen::Workspace(sid);
    state
}

#[test]
fn install_native_menu_builds_without_errors_for_launcher_and_workspace() {
    platform::configure_labels();

    let launcher_ctx = MenuContext::for_launcher(ColorScheme::Dark);
    assert!(!platform::native_menu_items(launcher_ctx).is_empty());
    let launcher_spec = AppSpec::new(
        "TableBricks",
        (1280.0, 800.0),
        build_launcher_state,
        views::view,
    );
    let launcher_app = platform::install_native_menu(
        App::new(launcher_spec)
            .color_scheme(launcher_ctx.appearance)
            .standard_menus(),
        launcher_ctx,
    );
    assert!(launcher_app.handle().take_menu_errors().is_empty());

    let workspace_state = build_workspace_state();
    let workspace_ctx = MenuContext::from_state(&workspace_state);
    assert!(workspace_ctx.in_workspace);
    assert!(!platform::native_menu_items(workspace_ctx).is_empty());
    let workspace_spec = AppSpec::new(
        "TableBricks",
        (1280.0, 800.0),
        build_workspace_state,
        views::view,
    );
    let workspace_app = platform::install_native_menu(
        App::new(workspace_spec)
            .color_scheme(workspace_ctx.appearance)
            .standard_menus(),
        workspace_ctx,
    );
    assert!(workspace_app.handle().take_menu_errors().is_empty());
}

#[test]
fn menu_actions_drive_settings_appearance_edit_delete_and_workspace_transitions() {
    let mut rt = Runtime::new(
        build_launcher_state(),
        views::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.on_key = Some(platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    // Settings open and dismiss.
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::OpenSettings, tx));
    });
    rt.frame(0.0);
    assert!(rt.find("settings-modal-dialog").is_some());

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::DismissOverlay, tx));
    });
    rt.frame(0.0);
    assert!(rt.find("settings-modal-dialog").is_none());

    // Appearance actions update AppState and MenuContext.
    rt.update(|s, tx| {
        assert!(dispatch_action(
            s,
            Action::SetColorScheme(ColorScheme::Light),
            tx,
        ));
    });
    rt.frame(0.0);
    assert_eq!(rt.state.appearance, ColorScheme::Light);
    assert_eq!(MenuContext::from_state(&rt.state).appearance, ColorScheme::Light);

    rt.update(|s, tx| {
        assert!(dispatch_action(
            s,
            Action::SetColorScheme(ColorScheme::System),
            tx,
        ));
    });
    rt.frame(0.0);
    assert_eq!(rt.state.appearance, ColorScheme::System);
    assert_eq!(MenuContext::from_state(&rt.state).appearance, ColorScheme::System);

    // Edit > Delete forwards Key::Delete to the focused text field.
    rt.update(|s, _| {
        s.launcher_search = TextEdit::new("greendale");
    });
    rt.frame(0.0);
    let (sx, sy) = rt
        .find("launcher-search-wrap")
        .expect("launcher search wrap");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.0);
    rt.update(|s, tx| {
        s.launcher_search.set_selection(0, 9);
        assert!(dispatch_action(s, Action::EditDelete, tx));
    });
    rt.frame(0.0);
    assert!(
        rt.state.launcher_search.text.is_empty(),
        "EditDelete should clear selected text in focused launcher search, got {:?}",
        rt.state.launcher_search.text
    );

    // Transition into a workspace session, edit connection, then return to launcher.
    rt.update(|s, _| {
        let sid = s.alloc_session_id();
        let mut session = SessionState::new(sid, s.connections[0].clone(), RequestId::new(1));
        session.status = ConnectionState::Disconnected { reason: None };
        s.sessions.insert(sid, session);
        s.screen = Screen::Workspace(sid);
    });
    rt.frame(0.0);
    let ws_ctx = MenuContext::from_state(&rt.state);
    assert!(ws_ctx.in_workspace);
    assert!(ws_ctx.can_edit_connection);

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::EditActiveConnection, tx));
    });
    rt.frame(0.0);
    assert!(rt.find("connection-form-dialog").is_some());

    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::ShowLauncher, tx));
    });
    rt.frame(0.0);
    assert!(rt.find("launcher-screen").is_some());
    assert!(!MenuContext::from_state(&rt.state).in_workspace);

    // ToggleFullScreen and CloseWindow handle cleanly.
    rt.update(|s, tx| {
        assert!(dispatch_action(s, Action::ToggleFullScreen, tx));
        assert!(dispatch_action(s, Action::CloseWindow, tx));
    });
}

#[test]
fn macos_info_plist_contains_native_about_panel_metadata() {
    let plist_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/macos/Info.plist");
    let contents = fs::read_to_string(&plist_path).expect("read Info.plist");

    for key in [
        "CFBundleDisplayName",
        "CFBundleIconFile",
        "CFBundleShortVersionString",
        "CFBundleVersion",
        "NSHumanReadableCopyright",
    ] {
        let key_tag = format!("<key>{key}</key>");
        let idx = contents
            .find(&key_tag)
            .unwrap_or_else(|| panic!("missing {key_tag} in Info.plist"));
        let rest = &contents[idx + key_tag.len()..];
        let start = rest
            .find("<string>")
            .unwrap_or_else(|| panic!("missing <string> value for {key}"))
            + "<string>".len();
        let end = rest[start..]
            .find("</string>")
            .unwrap_or_else(|| panic!("unterminated <string> value for {key}"));
        let value = rest[start..start + end].trim();
        assert!(!value.is_empty(), "empty Info.plist value for {key}");
    }
}
