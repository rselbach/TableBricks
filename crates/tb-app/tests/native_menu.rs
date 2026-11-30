#![allow(clippy::expect_used)]

use std::fs;
use std::path::Path;

#[cfg(not(target_os = "macos"))]
use rune::{Key, KeyEvent, Mods};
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

#[cfg(not(target_os = "macos"))]
#[test]
fn linux_menu_bar_supports_click_hover_scrub_keyboard_nav_edit_focus_restore_and_about() {
    let mut rt = Runtime::new(
        build_launcher_state(),
        views::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.on_key = Some(platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    // Menu bar mounts with all 7 top-level menus on Linux.
    assert!(rt.find("app-menu-bar").is_some());
    for slug in ["file", "edit", "view", "connection", "query", "go", "help"] {
        assert!(
            rt.find(&format!("menubar/btn/{slug}")).is_some(),
            "missing menu bar button for {slug}"
        );
    }

    // Clicking File opens the File menu dropdown; hovering View switches smoothly across the bar.
    let (fx, fy) = rt.find("menubar/btn/file").expect("File button");
    rt.pointer_down(fx, fy);
    rt.pointer_up(fx, fy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(0));
    assert!(rt.find("File/Settings").is_some());
    assert!(rt.find("File/Quit").is_some());

    let (vx, vy) = rt.find("menubar/btn/view").expect("View button");
    rt.pointer_move(vx, vy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(2));
    assert!(rt.find("View/ToggleFullScreen").is_some());

    // Clicking File > Settings opens the Settings dialog and closes the menu bar.
    rt.pointer_move(fx, fy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(0));
    let (sx, sy) = rt.find("File/Settings").expect("File/Settings item");
    rt.pointer_down(sx, sy);
    rt.pointer_up(sx, sy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, None);
    assert!(rt.find("settings-modal-dialog").is_some());
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert!(rt.find("settings-modal-dialog").is_none());

    // Keyboard activation: F10 opens File, Right moves to Edit, Left returns to File, F10 closes.
    rt.key(KeyEvent::from(Key::Function(10)));
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(0));
    rt.key(KeyEvent::from(Key::Right));
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(1));
    rt.key(KeyEvent::from(Key::Left));
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(0));
    rt.key(KeyEvent::from(Key::Function(10)));
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, None);

    // Alt+H opens Help, and clicking About TableBricks opens the About dialog.
    rt.key(KeyEvent {
        key: Key::Text("h".to_owned()),
        mods: Mods {
            alt: true,
            ..Mods::default()
        },
    });
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(6));
    let (ax, ay) = rt.find("Help/About").expect("Help/About item");
    rt.pointer_down(ax, ay);
    rt.pointer_up(ax, ay);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, None);
    assert!(rt.find("about-modal-dialog").is_some());
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert!(rt.find("about-modal-dialog").is_none());

    // Clicking Edit > Select All and Edit > Delete from the menu bar restores focus to the text field.
    rt.update(|s, _| {
        s.launcher_search = TextEdit::new("greendale");
    });
    rt.frame(0.0);
    let (lx, ly) = rt.find("launcher-search-wrap").expect("launcher search");
    rt.pointer_down(lx, ly);
    rt.pointer_up(lx, ly);
    rt.frame(0.0);

    let (ex, ey) = rt.find("menubar/btn/edit").expect("Edit button");
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.0);
    let (sel_x, sel_y) = rt.find("Edit/SelectAll").expect("Edit/SelectAll");
    rt.pointer_down(sel_x, sel_y);
    rt.pointer_up(sel_x, sel_y);
    rt.frame(0.0);
    rt.frame(0.016);
    assert_eq!(rt.state.launcher_search.range(), (0, 9));

    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(0.0);
    let (del_x, del_y) = rt.find("Edit/Delete").expect("Edit/Delete");
    rt.pointer_down(del_x, del_y);
    rt.pointer_up(del_x, del_y);
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(
        rt.state.launcher_search.text.is_empty(),
        "Edit > Delete from menu bar should clear selected text in focused field, got {:?}",
        rt.state.launcher_search.text
    );

    // View > Appearance > Light submenu updates appearance and closes the menu.
    let (vx, vy) = rt.find("menubar/btn/view").expect("View button");
    rt.pointer_down(vx, vy);
    rt.pointer_up(vx, vy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(2));
    rt.update(|s, _| {
        s.menu_bar.open_submenu = Some("View/Appearance");
    });
    rt.frame(0.0);
    let (light_x, light_y) = rt.find("View/Appearance/Light").expect("Light item");
    rt.pointer_down(light_x, light_y);
    rt.pointer_up(light_x, light_y);
    rt.frame(0.0);
    assert_eq!(rt.state.appearance, ColorScheme::Light);
    assert_eq!(rt.state.menu_bar.open_menu, None);

    // Clicking outside on the scrim dismisses an open menu.
    rt.pointer_down(vx, vy);
    rt.pointer_up(vx, vy);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, Some(2));
    rt.pointer_down(900.0, 500.0);
    rt.pointer_up(900.0, 500.0);
    rt.frame(0.0);
    assert_eq!(rt.state.menu_bar.open_menu, None);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn linux_native_shortcuts_work_with_real_ctrl_cmd_modifiers() {
    let mut state = build_launcher_state();
    let (_, apply) = tb_app::scenes::SCENES
        .iter()
        .find(|(name, _)| *name == "workspace-data-grid-dark")
        .expect("workspace-data-grid-dark scene");
    apply(&mut state);

    let mut rt = Runtime::new(state, views::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.on_key = Some(platform::handle_global_key);
    rt.poll = Some(AppState::poll);
    rt.frame(0.0);

    let linux_ctrl = Mods {
        cmd: true,
        ctrl: true,
        ..Mods::default()
    };
    let linux_ctrl_shift = Mods {
        cmd: true,
        ctrl: true,
        shift: true,
        ..Mods::default()
    };

    let tab_ids: Vec<_> = rt
        .state
        .active_session()
        .expect("session")
        .tabs
        .iter()
        .map(|t| t.id)
        .collect();
    assert!(tab_ids.len() >= 2);
    let first_tab = rt.state.active_session().expect("session").active_tab;

    // Ctrl+PageDown and Ctrl+PageUp cycle workspace tabs.
    rt.key(KeyEvent {
        key: Key::PageDown,
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    let after_pgdn = rt.state.active_session().expect("session").active_tab;
    assert_ne!(after_pgdn, first_tab);

    rt.key(KeyEvent {
        key: Key::PageUp,
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").active_tab, first_tab);

    // Ctrl+Tab and Ctrl+Shift+Tab also cycle workspace tabs.
    rt.key(KeyEvent {
        key: Key::Tab,
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").active_tab, after_pgdn);

    rt.key(KeyEvent {
        key: Key::Tab,
        mods: linux_ctrl_shift,
    });
    rt.frame(0.0);
    assert_eq!(rt.state.active_session().expect("session").active_tab, first_tab);

    // Ctrl+B toggles the sidebar.
    let sidebar_before = rt.state.active_session().expect("session").sidebar_pane.is_open();
    rt.key(KeyEvent {
        key: Key::Command('b'),
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    assert_ne!(
        rt.state.active_session().expect("session").sidebar_pane.is_open(),
        sidebar_before
    );

    // Ctrl+K opens the database picker (previously broken when mods.ctrl was true).
    rt.key(KeyEvent {
        key: Key::Command('k'),
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    assert!(rt.find("picker-dialog").is_some());
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert!(rt.find("picker-dialog").is_none());

    // Ctrl+F4 closes the active tab.
    let tabs_before = rt.state.active_session().expect("session").tabs.len();
    rt.key(KeyEvent {
        key: Key::Function(4),
        mods: linux_ctrl,
    });
    rt.frame(0.0);
    assert_eq!(
        rt.state.active_session().expect("session").tabs.len(),
        tabs_before - 1
    );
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

#[test]
fn macos_info_plist_disables_rune_concurrent_symbol_prewarm() {
    // Workaround for an upstream Rune bug (`rune::platform::macos::launch::begin` spawning
    // `NSImage.imageWithSystemSymbolName:` on a background thread concurrently with
    // `NSApplication.sharedApplication`), which causes macOS WindowServer/Dock to flag
    // TableBricks as "Application Not Responding" even while the app runs normally.
    let plist_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/macos/Info.plist");
    let contents = fs::read_to_string(&plist_path).expect("read Info.plist");

    let env_idx = contents
        .find("<key>LSEnvironment</key>")
        .expect("missing LSEnvironment in Info.plist");
    let after_env = &contents[env_idx..];
    let dict_start = after_env
        .find("<dict>")
        .expect("missing <dict> for LSEnvironment")
        + "<dict>".len();
    let dict_end = after_env[dict_start..]
        .find("</dict>")
        .expect("unterminated <dict> for LSEnvironment");
    let env_dict = &after_env[dict_start..dict_start + dict_end];

    let key_tag = "<key>RUNE_LAUNCH_PLAIN</key>";
    let key_idx = env_dict
        .find(key_tag)
        .expect("missing RUNE_LAUNCH_PLAIN in LSEnvironment");
    let rest = &env_dict[key_idx + key_tag.len()..];
    let start = rest
        .find("<string>")
        .expect("missing <string> value for RUNE_LAUNCH_PLAIN")
        + "<string>".len();
    let end = rest[start..]
        .find("</string>")
        .expect("unterminated <string> value for RUNE_LAUNCH_PLAIN");
    assert_eq!(rest[start..start + end].trim(), "1");
}
