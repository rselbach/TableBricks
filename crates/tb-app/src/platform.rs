use rune::{ColorScheme, Key, KeyEvent, KeyPlatform, Keybind, Label, MenuItem, Mods, Shortcut, Tx};
use tb_update::UpdateStatus;

use crate::state::{AppState, OverlayState, PickerKind, Screen};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    NewConnection,
    ImportUrl,
    EditActiveConnection,
    OpenConnectionSwitcher,
    OpenDatabasePicker,
    QuickJumpObject,
    NewQueryTab,
    RunCurrentQuery,
    RunAllQueries,
    ExplainQuery,
    CancelQuery,
    FormatSql,
    SaveQuery,
    ExportData,
    ToggleSidebar,
    ToggleConsole,
    ToggleInspector,
    ReloadWorkspace,
    ReloadActiveTab,
    CloseActiveTab,
    CloseSession,
    CloseWindow,
    Quit,
    EditUndo,
    EditRedo,
    EditCut,
    EditCopy,
    EditPaste,
    EditDelete,
    EditSelectAll,
    PrevTab,
    NextTab,
    PrevSession,
    NextSession,
    FocusFilter,
    Reconnect,
    Disconnect,
    ShowLauncher,
    CheckForUpdates,
    OpenSettings,
    ShowAbout,
    SetColorScheme(ColorScheme),
    ToggleFullScreen,
    OpenExternalUrl(&'static str),
    DismissOverlay,
}

pub const MENU_BAR_MENUS: &[(&str, char)] = &[
    ("File", 'f'),
    ("Edit", 'e'),
    ("View", 'v'),
    ("Connection", 'c'),
    ("Query", 'q'),
    ("Go", 'g'),
    ("Help", 'h'),
];

pub const fn show_in_window_menu_bar() -> bool {
    !cfg!(target_os = "macos")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuContext {
    pub appearance: ColorScheme,
    pub in_workspace: bool,
    pub choosing_database: bool,
    pub save_label: Option<&'static str>,
    pub showing_plan: bool,
    pub can_edit_connection: bool,
    pub sidebar_open: bool,
    pub console_open: bool,
    pub inspector_open: bool,
    pub can_check_updates: bool,
}

impl MenuContext {
    pub const fn for_launcher(appearance: ColorScheme) -> Self {
        Self {
            appearance,
            in_workspace: false,
            choosing_database: false,
            save_label: None,
            showing_plan: false,
            can_edit_connection: false,
            sidebar_open: false,
            console_open: false,
            inspector_open: false,
            can_check_updates: true,
        }
    }

    pub fn from_state(s: &AppState) -> Self {
        let active = s.active_session();
        let in_workspace = active.is_some();
        let can_edit_connection = in_workspace || s.launcher_selected.is_some();
        let choosing_database = active.is_some_and(|sess| sess.choosing_database());
        let sidebar_open = !choosing_database && active.is_some_and(|sess| sess.sidebar_pane.is_open());
        let console_open = active.is_some_and(|sess| sess.console_visible(s.workspace_size[1]));
        let inspector_open = !choosing_database && active.is_some_and(|sess| sess.inspector_visible(s.split_width()));
        let can_check_updates = !matches!(
            s.update.snapshot.status,
            UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        );
        Self {
            appearance: s.appearance,
            in_workspace,
            choosing_database,
            save_label: active.and_then(|s| s.active_tab()).map(|tab| {
                if tab.as_query().is_some() { "Save SQL Query" } else { "Review Changes…" }
            }),
            showing_plan: active.and_then(|s| s.active_query_tab()).is_some_and(|q| q.show_explain),
            can_edit_connection,
            sidebar_open,
            console_open,
            inspector_open,
            can_check_updates,
        }
    }
}

/// Note: Rune sets `mods.cmd` alongside `mods.ctrl` off macOS (and alongside `mods.logo` on macOS),
/// so checking `mods.ctrl && !mods.cmd` would always fail on Linux and Windows.
pub const fn is_primary_mod(mods: Mods) -> bool {
    is_primary_mod_on(mods, KeyPlatform::current())
}

pub const fn is_primary_mod_on(mods: Mods, platform: KeyPlatform) -> bool {
    match platform {
        KeyPlatform::Mac => mods.cmd && !mods.ctrl && !mods.alt,
        KeyPlatform::Linux | KeyPlatform::Windows => (mods.ctrl || mods.cmd) && !mods.logo && !mods.alt,
    }
}

pub const fn primary_prefix() -> &'static str {
    if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" }
}

const fn primary_mods(shift: bool) -> Mods {
    Mods {
        shift,
        cmd: true,
        alt: false,
        ctrl: !cfg!(target_os = "macos"),
        logo: cfg!(target_os = "macos"),
    }
}

pub fn edit_key_event(action: Action) -> Option<KeyEvent> {
    match action {
        Action::EditUndo => Some(KeyEvent {
            key: Key::Command('z'),
            mods: primary_mods(false),
        }),
        Action::EditRedo => Some(KeyEvent {
            key: Key::Command('z'),
            mods: primary_mods(true),
        }),
        Action::EditCut => Some(KeyEvent {
            key: Key::Command('x'),
            mods: primary_mods(false),
        }),
        Action::EditCopy => Some(KeyEvent {
            key: Key::Command('c'),
            mods: primary_mods(false),
        }),
        Action::EditPaste => Some(KeyEvent {
            key: Key::Command('v'),
            mods: primary_mods(false),
        }),
        Action::EditDelete => Some(KeyEvent {
            key: Key::Delete,
            mods: Mods::default(),
        }),
        Action::EditSelectAll => Some(KeyEvent {
            key: Key::Command('a'),
            mods: primary_mods(false),
        }),
        _ => None,
    }
}

pub fn keybind_for_action(action: Action) -> Option<Keybind> {
    let kb = match action {
        Action::DismissOverlay => Keybind::new("escape"),
        Action::RunCurrentQuery => Keybind::new("mod+enter"),
        Action::RunAllQueries => Keybind::new("mod+shift+enter"),
        Action::NewQueryTab => Keybind::new("mod+t"),
        Action::SaveQuery => Keybind::new("mod+s"),
        Action::ExplainQuery => Keybind::new("mod+shift+e"),
        Action::ExportData => Keybind::new("mod+e"),
        Action::OpenConnectionSwitcher => Keybind::new("mod+shift+k"),
        Action::OpenDatabasePicker => Keybind::new("mod+k"),
        Action::QuickJumpObject => Keybind::new("mod+p"),
        Action::Reconnect => Keybind::new("mod+shift+r"),
        Action::ReloadActiveTab => Keybind::new("mod+alt+r")
            .on(KeyPlatform::Linux, "mod+alt+r, ctrl+f5, shift+f5")
            .on(KeyPlatform::Windows, "mod+alt+r, ctrl+f5, shift+f5"),
        Action::ReloadWorkspace => Keybind::new("mod+r")
            .on(KeyPlatform::Linux, "mod+r, f5")
            .on(KeyPlatform::Windows, "mod+r, f5"),
        Action::CloseSession => Keybind::new("mod+alt+w"),
        Action::CloseWindow => Keybind::new("mod+shift+w"),
        Action::CloseActiveTab => Keybind::new("mod+w")
            .on(KeyPlatform::Linux, "mod+w, ctrl+f4")
            .on(KeyPlatform::Windows, "mod+w, ctrl+f4"),
        Action::Quit => Keybind::new("none")
            .on(KeyPlatform::Linux, "mod+q")
            .on(KeyPlatform::Windows, "ctrl+q"),
        Action::PrevSession => Keybind::new("mod+alt+bracketleft"),
        Action::NextSession => Keybind::new("mod+alt+bracketright"),
        Action::PrevTab => Keybind::new("mod+shift+bracketleft")
            .on(
                KeyPlatform::Linux,
                "ctrl+pageup, ctrl+shift+tab, mod+shift+bracketleft",
            )
            .on(
                KeyPlatform::Windows,
                "ctrl+pageup, ctrl+shift+tab, mod+shift+bracketleft",
            ),
        Action::NextTab => Keybind::new("mod+shift+bracketright")
            .on(
                KeyPlatform::Linux,
                "ctrl+pagedown, ctrl+tab, mod+shift+bracketright",
            )
            .on(
                KeyPlatform::Windows,
                "ctrl+pagedown, ctrl+tab, mod+shift+bracketright",
            ),
        Action::ToggleFullScreen => Keybind::new("ctrl+mod+f")
            .on(KeyPlatform::Linux, "f11")
            .on(KeyPlatform::Windows, "f11"),
        Action::FormatSql => Keybind::new("mod+shift+f"),
        Action::FocusFilter => Keybind::new("mod+f"),
        Action::Disconnect => Keybind::new("mod+alt+period"),
        Action::CancelQuery => Keybind::new("mod+period")
            .on(KeyPlatform::Linux, "mod+period, shift+escape, ctrl+pause")
            .on(KeyPlatform::Windows, "mod+period, shift+escape, ctrl+pause"),
        Action::NewConnection => Keybind::new("mod+n"),
        Action::ImportUrl => Keybind::new("mod+i"),
        Action::ToggleSidebar => Keybind::new("mod+1, mod+shift+b")
            .on(KeyPlatform::Linux, "mod+1, mod+shift+b, mod+b")
            .on(KeyPlatform::Windows, "mod+1, mod+shift+b, mod+b"),
        Action::ToggleConsole => Keybind::new("mod+2"),
        Action::ToggleInspector => Keybind::new("mod+3"),
        Action::OpenSettings => Keybind::new("mod+comma"),
        Action::EditUndo => Keybind::new("mod+z"),
        Action::EditRedo => Keybind::new("mod+shift+z"),
        Action::EditCut => Keybind::new("mod+x"),
        Action::EditCopy => Keybind::new("mod+c"),
        Action::EditPaste => Keybind::new("mod+v"),
        Action::EditDelete => Keybind::new("delete"),
        Action::EditSelectAll => Keybind::new("mod+a"),
        Action::EditActiveConnection
        | Action::ShowLauncher
        | Action::CheckForUpdates
        | Action::ShowAbout
        | Action::SetColorScheme(_)
        | Action::OpenExternalUrl(_) => return None,
    };
    Some(kb)
}

pub fn shortcut_label(action: Action) -> String {
    shortcut_label_on(action, KeyPlatform::current())
}

pub fn shortcut_label_on(action: Action, platform: KeyPlatform) -> String {
    keybind_for_action(action)
        .map(|kb| kb.label_on(platform))
        .unwrap_or_default()
}

pub fn shortcut_spec(action: Action) -> Option<String> {
    shortcut_spec_on(action, KeyPlatform::current())
}

pub fn shortcut_spec_on(action: Action, platform: KeyPlatform) -> Option<String> {
    keybind_for_action(action)
        .and_then(|kb| kb.chords_on(platform).first().map(ToString::to_string))
}

const GLOBAL_SHORTCUT_ACTIONS: &[Action] = &[
    Action::DismissOverlay,
    Action::RunAllQueries,
    Action::RunCurrentQuery,
    Action::NewQueryTab,
    Action::SaveQuery,
    Action::ExplainQuery,
    Action::ExportData,
    Action::OpenConnectionSwitcher,
    Action::OpenDatabasePicker,
    Action::QuickJumpObject,
    Action::Reconnect,
    Action::ReloadActiveTab,
    Action::ReloadWorkspace,
    Action::CloseWindow,
    Action::CloseSession,
    Action::CloseActiveTab,
    Action::Quit,
    Action::PrevSession,
    Action::NextSession,
    Action::PrevTab,
    Action::NextTab,
    Action::ToggleFullScreen,
    Action::FormatSql,
    Action::FocusFilter,
    Action::Disconnect,
    Action::CancelQuery,
    Action::NewConnection,
    Action::ImportUrl,
    Action::ToggleSidebar,
    Action::ToggleConsole,
    Action::ToggleInspector,
    Action::OpenSettings,
];

pub fn action_for_key(ev: &KeyEvent) -> Option<Action> {
    action_for_key_on(ev, KeyPlatform::current())
}

pub fn action_for_key_on(ev: &KeyEvent, platform: KeyPlatform) -> Option<Action> {
    for &action in GLOBAL_SHORTCUT_ACTIONS {
        if let Some(kb) = keybind_for_action(action)
            && kb.matches_on(ev, platform)
        {
            return Some(action);
        }
    }
    None
}

pub fn action_for_key_tx(ev: &KeyEvent, tx: &Tx) -> Option<Action> {
    let platform = KeyPlatform::current();
    for &action in GLOBAL_SHORTCUT_ACTIONS {
        if let Some(kb) = keybind_for_action(action)
            && kb.matches_tx_on(ev, tx, platform)
        {
            return Some(action);
        }
    }
    None
}

pub fn menu_bar_mnemonic_for_key(ev: &KeyEvent) -> Option<usize> {
    if !show_in_window_menu_bar() {
        return None;
    }
    if !ev.mods.alt || ev.mods.ctrl || ev.mods.cmd || ev.mods.shift || ev.mods.logo {
        return None;
    }
    let Key::Text(text) = &ev.key else {
        return None;
    };
    let mut chars = text.chars();
    let ch = chars.next()?.to_ascii_lowercase();
    if chars.next().is_some() {
        return None;
    }
    MENU_BAR_MENUS.iter().position(|(_, mnemonic)| *mnemonic == ch)
}

pub fn dispatch_action(s: &mut AppState, action: Action, tx: &mut Tx) -> bool {
    match action {
        Action::NewQueryTab | Action::ToggleSidebar | Action::ToggleInspector | Action::QuickJumpObject
            if s.active_session().is_some_and(|sess| sess.choosing_database()) => false,
        Action::DismissOverlay => {
            if s.menu_bar.open_menu.is_some() {
                s.menu_bar.close_and_restore_focus(tx);
                return true;
            }
            if !matches!(s.overlay, OverlayState::None) {
                s.overlay = OverlayState::None;
                return true;
            }
            if s.launcher_context_menu.is_some() {
                s.launcher_context_menu = None;
                return true;
            }
            if s.rail_context_menu.is_some() {
                s.rail_context_menu = None;
                return true;
            }
            if let Some(session) = s.active_session_mut() {
                if session.sidebar_obj_menu.is_some() {
                    session.sidebar_obj_menu = None;
                    return true;
                }
                if session.workspace_menu.is_some() {
                    session.workspace_menu = None;
                    return true;
                }
                if session.schema_dropdown_open {
                    session.schema_dropdown_open = false;
                    return true;
                }
                if let Some(tab) = session.active_table_tab_mut() {
                    if tab.editing_cell.is_some() {
                        tab.editing_cell = None;
                        tx.focus(format!("tb-data-{}", tab.tab_id.get()), true);
                        return true;
                    }
                    if tab.fk_peek.is_some() {
                        tab.fk_peek = None;
                        return true;
                    }
                    if tab.row_menu.is_some() {
                        tab.row_menu = None;
                        return true;
                    }
                    if tab.header_menu.is_some() {
                        tab.header_menu = None;
                        return true;
                    }
                    if tab.space_menu.is_some() {
                        tab.space_menu = None;
                        return true;
                    }
                    if tab.page_size_open {
                        tab.page_size_open = false;
                        return true;
                    }
                    if tab.diff_drawer_open {
                        tab.diff_drawer_open = false;
                        return true;
                    }
                }
                if let Some(q) = session.active_query_tab_mut() {
                    if q.actions_menu.is_open() {
                        q.actions_menu.close();
                        return true;
                    }
                    if let Some(res) = q.active_result_if_visible_mut() {
                        if res.editing_cell.is_some() {
                            res.editing_cell = None;
                            tx.focus(res.table_key.clone(), true);
                            return true;
                        }
                        if res.fk_peek.is_some() {
                            res.fk_peek = None;
                            return true;
                        }
                        if res.row_menu.is_some() {
                            res.row_menu = None;
                            return true;
                        }
                        if res.space_menu.is_some() {
                            res.space_menu = None;
                            return true;
                        }
                        if res.diff_drawer_open {
                            res.diff_drawer_open = false;
                            return true;
                        }
                    }
                    if q.limit_dropdown_open {
                        q.limit_dropdown_open = false;
                        return true;
                    }
                }
            }
            false
        }
        Action::NewConnection => {
            s.open_new_connection_form(tx);
            true
        }
        Action::ImportUrl => {
            s.open_import_url_dialog(tx);
            true
        }
        Action::EditActiveConnection => {
            if let Some(session) = s.active_session() {
                let id = session.profile.id;
                s.open_edit_connection_form(id, tx);
                true
            } else if let Some(id) = s.launcher_selected {
                s.open_edit_connection_form(id, tx);
                true
            } else {
                false
            }
        }
        Action::OpenConnectionSwitcher => {
            s.open_picker(PickerKind::Connection, tx);
            true
        }
        Action::OpenDatabasePicker => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.open_picker(PickerKind::Database, tx);
                true
            } else {
                false
            }
        }
        Action::QuickJumpObject => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.open_picker(PickerKind::QuickJump, tx);
                true
            } else {
                false
            }
        }
        Action::NewQueryTab => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.open_new_query_tab(tx);
                true
            } else {
                false
            }
        }
        Action::RunCurrentQuery => s.run_active_query(false),
        Action::RunAllQueries => s.run_active_query(true),
        Action::ExplainQuery => s.run_active_query_explain(false),
        Action::CancelQuery => s.cancel_active_query(),
        Action::FormatSql => s.format_active_query_sql(),
        Action::SaveQuery => s.handle_primary_save(tx),
        Action::ExportData => s.open_export_modal_for_active_tab(tx),
        Action::ToggleSidebar => {
            if let Some(session) = s.active_session_mut() {
                session.sidebar_pane.toggle();
                true
            } else {
                false
            }
        }
        Action::ToggleConsole => {
            let height = s.workspace_size[1];
            if let Some(session) = s.active_session_mut() {
                session.console_open = Some(!session.console_visible(height));
                true
            } else {
                false
            }
        }
        Action::ToggleInspector => {
            let width = s.split_width();
            if let Some(session) = s.active_session_mut() {
                session.toggle_inspector(width);
                true
            } else {
                false
            }
        }
        Action::ReloadWorkspace => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.reload_workspace();
                true
            } else {
                false
            }
        }
        Action::ReloadActiveTab => {
            if s.active_session().and_then(|sess| sess.active_tab).is_some() {
                s.reload_active_tab();
                true
            } else {
                false
            }
        }
        Action::CloseActiveTab => s.close_active_tab(tx),
        Action::CloseSession => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.close_active_session(tx);
                true
            } else {
                false
            }
        }
        Action::CloseWindow => {
            if s.handle_close_request(tx) == rune::CloseResponse::Close {
                tx.close_window();
            }
            true
        }
        Action::Quit => {
            tx.request_quit();
            true
        }
        Action::EditUndo
        | Action::EditRedo
        | Action::EditCut
        | Action::EditCopy
        | Action::EditPaste
        | Action::EditDelete
        | Action::EditSelectAll => {
            if let Some(ev) = edit_key_event(action) {
                tx.send_key(ev);
                true
            } else {
                false
            }
        }
        Action::PrevTab => s.cycle_tab(-1, tx),
        Action::NextTab => s.cycle_tab(1, tx),
        Action::PrevSession => {
            if s.sessions.len() > 1 {
                s.cycle_session(-1, tx);
                true
            } else {
                false
            }
        }
        Action::NextSession => {
            if s.sessions.len() > 1 {
                s.cycle_session(1, tx);
                true
            } else {
                false
            }
        }
        Action::FocusFilter => {
            if matches!(
                s.active_session().and_then(|sess| sess.active_table_tab()),
                Some(t) if t.view_mode == crate::state::TableViewMode::Data
            ) {
                tx.focus("table-filter-input", true);
                true
            } else {
                false
            }
        }
        Action::Reconnect => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.reconnect_active(tx);
                true
            } else {
                false
            }
        }
        Action::Disconnect => {
            if matches!(s.screen, Screen::Workspace(_)) {
                s.disconnect_active(tx);
                true
            } else {
                false
            }
        }
        Action::ShowLauncher => {
            s.show_launcher(tx);
            true
        }
        Action::CheckForUpdates => {
            s.check_for_updates();
            true
        }
        Action::OpenSettings => {
            s.open_settings();
            true
        }
        Action::ShowAbout => {
            s.open_about();
            true
        }
        Action::SetColorScheme(scheme) => {
            s.set_appearance(scheme, tx);
            true
        }
        Action::ToggleFullScreen => {
            tx.toggle_full_screen();
            true
        }
        Action::OpenExternalUrl(url) => {
            if tx.open_url(url).is_err() {
                s.set_notice(format!("Could not open browser for {url}"), true);
            }
            true
        }
    }
}

const fn action_allowed_with_overlay(action: Action) -> bool {
    matches!(
        action,
        Action::Quit
            | Action::EditUndo
            | Action::EditRedo
            | Action::EditCut
            | Action::EditCopy
            | Action::EditPaste
            | Action::EditDelete
            | Action::EditSelectAll
    )
}

pub fn dispatch_native_menu_action(s: &mut AppState, action: Action, tx: &mut Tx) -> bool {
    if !matches!(s.overlay, OverlayState::None) && !action_allowed_with_overlay(action) {
        return false;
    }
    dispatch_action(s, action, tx)
}

pub fn dispatch_menu_bar_action(s: &mut AppState, action: Action, tx: &mut Tx) -> bool {
    if let Some(ev) = edit_key_event(action) {
        s.menu_bar.queue_edit_key(ev, tx);
        return true;
    }
    s.menu_bar.close();
    s.menu_bar.restore_focus = None;
    dispatch_native_menu_action(s, action, tx)
}

pub fn handle_global_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let plain = ev.mods == Mods::default();

    if let Some(open_idx) = s.menu_bar.open_menu {
        if let Some(idx) = menu_bar_mnemonic_for_key(ev) {
            s.menu_bar.open(idx, tx);
            return true;
        }
        if plain && ev.key == Key::Function(10) {
            s.menu_bar.close_and_restore_focus(tx);
            return true;
        }
        if plain && s.menu_bar.open_submenu.is_none() {
            let count = MENU_BAR_MENUS.len();
            if ev.key == Key::Right {
                s.menu_bar.open((open_idx + 1) % count, tx);
                return true;
            }
            if ev.key == Key::Left {
                s.menu_bar.open((open_idx + count - 1) % count, tx);
                return true;
            }
        }
        if matches!(action_for_key_tx(ev, tx), Some(Action::Quit)) {
            s.menu_bar.close();
            return dispatch_action(s, Action::Quit, tx);
        }
        return false;
    }

    if !matches!(s.overlay, OverlayState::None) {
        if matches!(action_for_key_tx(ev, tx), Some(Action::Quit)) {
            return dispatch_action(s, Action::Quit, tx);
        }
        return false;
    }

    if show_in_window_menu_bar() {
        if plain && ev.key == Key::Function(10) {
            s.menu_bar.open(0, tx);
            return true;
        }
        if let Some(idx) = menu_bar_mnemonic_for_key(ev) {
            s.menu_bar.open(idx, tx);
            return true;
        }
    }

    if let Some(action) = action_for_key_tx(ev, tx) {
        return dispatch_action(s, action, tx);
    }
    false
}

/// Ensures unbundled `cargo run` launches show `"TableBricks"` instead of the binary name `tb-app`.
pub fn configure_labels() {
    rune::set_labels(|label| match label {
        Label::About(_) => Some("About TableBricks".to_owned()),
        Label::Hide(_) => Some("Hide TableBricks".to_owned()),
        Label::Quit(_) => Some("Quit TableBricks".to_owned()),
        _ => None,
    });
}

fn shortcut(spec: &str, platform: KeyPlatform) -> Option<Shortcut> {
    Shortcut::parse_on(spec, platform).ok()
}

#[derive(Clone, Debug)]
pub(crate) enum MenuNode {
    Action {
        id: &'static str,
        title: &'static str,
        menu: Option<&'static str>,
        after: Option<&'static str>,
        chord: Option<String>,
        shortcut_text: Option<String>,
        action: Action,
        enabled: bool,
        checkable: bool,
        checked: bool,
    },
    Separator {
        menu: Option<&'static str>,
        after: Option<&'static str>,
    },
    Submenu {
        id: &'static str,
        title: &'static str,
        menu: Option<&'static str>,
        children: Vec<MenuNode>,
    },
}

impl MenuNode {
    const fn item(id: &'static str, title: &'static str, action: Action) -> Self {
        Self::Action {
            id,
            title,
            menu: None,
            after: None,
            chord: None,
            shortcut_text: None,
            action,
            enabled: true,
            checkable: false,
            checked: false,
        }
    }

    const fn sep() -> Self {
        Self::Separator {
            menu: None,
            after: None,
        }
    }

    const fn submenu(
        id: &'static str,
        title: &'static str,
        menu: &'static str,
        children: Vec<Self>,
    ) -> Self {
        Self::Submenu {
            id,
            title,
            menu: Some(menu),
            children,
        }
    }

    const fn in_menu(mut self, target: &'static str) -> Self {
        match &mut self {
            Self::Action { menu, .. } | Self::Separator { menu, .. } | Self::Submenu { menu, .. } => {
                *menu = Some(target);
            }
        }
        self
    }

    const fn after(mut self, anchor: &'static str) -> Self {
        match &mut self {
            Self::Action { after, .. } | Self::Separator { after, .. } => *after = Some(anchor),
            Self::Submenu { .. } => {}
        }
        self
    }

    fn with_action_shortcut(mut self, platform: KeyPlatform) -> Self {
        if let Self::Action {
            action,
            chord,
            shortcut_text,
            ..
        } = &mut self
        {
            *chord = shortcut_spec_on(*action, platform);
            let label = shortcut_label_on(*action, platform);
            *shortcut_text = (!label.is_empty()).then_some(label);
        }
        self
    }

    const fn enabled(mut self, value: bool) -> Self {
        if let Self::Action { enabled, .. } = &mut self {
            *enabled = value;
        }
        self
    }

    const fn checked(mut self, value: bool) -> Self {
        if let Self::Action {
            checkable, checked, ..
        } = &mut self
        {
            *checkable = true;
            *checked = value;
        }
        self
    }

    fn into_menu_item(self, platform: KeyPlatform) -> MenuItem<AppState> {
        match self {
            Self::Action {
                id,
                title,
                menu,
                after,
                chord,
                action,
                enabled,
                checked,
                ..
            } => {
                let mut item = MenuItem::with_action(title, move |s: &mut AppState, tx: &mut Tx| {
                    dispatch_native_menu_action(s, action, tx);
                })
                .id(id)
                .enabled(enabled)
                .checked(checked);
                if let Some(m) = menu {
                    if let Some((_, ch)) = MENU_BAR_MENUS.iter().find(|(t, _)| *t == m) {
                        item = item.menu_access_key(*ch);
                    }
                    item = item.menu(m);
                }
                if let Some(a) = after {
                    item = item.after(a);
                }
                if let Some(spec) = chord {
                    item = item.keys_first();
                    if let Some(sc) = shortcut(&spec, platform) {
                        item = item.key_equivalent(sc);
                    }
                }
                item
            }
            Self::Separator { menu, after } => {
                let mut item = MenuItem::separator();
                if let Some(m) = menu {
                    if let Some((_, ch)) = MENU_BAR_MENUS.iter().find(|(t, _)| *t == m) {
                        item = item.menu_access_key(*ch);
                    }
                    item = item.menu(m);
                }
                if let Some(a) = after {
                    item = item.after(a);
                }
                item
            }
            Self::Submenu {
                id,
                title,
                menu,
                children,
            } => {
                let mut item = MenuItem::submenu(
                    title,
                    children
                        .into_iter()
                        .map(|child| child.into_menu_item(platform)),
                )
                .id(id);
                if let Some(m) = menu {
                    if let Some((_, ch)) = MENU_BAR_MENUS.iter().find(|(t, _)| *t == m) {
                        item = item.menu_access_key(*ch);
                    }
                    item = item.menu(m);
                }
                item
            }
        }
    }
}

fn app_menu(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    if platform != KeyPlatform::Mac {
        return Vec::new();
    }
    vec![
        MenuNode::item("App/CheckForUpdates", "Check for Updates…", Action::CheckForUpdates)
            .enabled(ctx.can_check_updates),
        MenuNode::sep(),
        MenuNode::item("App/Settings", "Settings…", Action::OpenSettings).with_action_shortcut(platform),
    ]
}

fn file_menu(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    let export = MenuNode::item("File/Export", "Export Loaded Rows…", Action::ExportData).in_menu("File");
    let save = MenuNode::item("File/Save", ctx.save_label.unwrap_or("Save"), Action::SaveQuery).in_menu("File");
    let mut items = vec![
        MenuNode::item("File/NewConnection", "New Connection…", Action::NewConnection)
            .in_menu("File")
            .with_action_shortcut(platform),
        MenuNode::item("File/ImportUrl", "Import URL…", Action::ImportUrl)
            .in_menu("File")
            .with_action_shortcut(platform),
        MenuNode::item("File/NewQuery", "New SQL Query", Action::NewQueryTab)
            .enabled(!ctx.choosing_database)
            .in_menu("File")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("File"),
        if ctx.save_label.is_some() { save.with_action_shortcut(platform) } else { save.enabled(false) },
        if ctx.showing_plan { export.enabled(false) } else { export.with_action_shortcut(platform) },
    ];
    if platform != KeyPlatform::Mac {
        items.push(MenuNode::sep().in_menu("File"));
        items.push(
            MenuNode::item("File/Settings", "Settings…", Action::OpenSettings)
                .in_menu("File")
                .with_action_shortcut(platform),
        );
    }
    items.push(MenuNode::sep().in_menu("File"));
    items.push(
        MenuNode::item("File/CloseTab", "Close Tab", Action::CloseActiveTab)
            .in_menu("File")
            .with_action_shortcut(platform),
    );
    items.push(
        MenuNode::item("File/CloseWindow", "Close Window", Action::CloseWindow)
            .in_menu("File")
            .with_action_shortcut(platform),
    );
    if platform != KeyPlatform::Mac {
        items.push(
            MenuNode::item("File/Quit", "Quit", Action::Quit)
                .in_menu("File")
                .with_action_shortcut(platform),
        );
    }
    items
}

fn edit_menu(platform: KeyPlatform) -> Vec<MenuNode> {
    if platform == KeyPlatform::Mac {
        vec![
            MenuNode::item("Edit/Delete", "Delete", Action::EditDelete)
                .in_menu("Edit")
                .after("paste:"),
            MenuNode::sep().in_menu("Edit").after("selectAll:"),
            MenuNode::item("Edit/Filter", "Filter Table…", Action::FocusFilter)
                .in_menu("Edit")
                .after("selectAll:")
                .with_action_shortcut(platform),
        ]
    } else {
        vec![
            MenuNode::item("Edit/Undo", "Undo", Action::EditUndo)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::item("Edit/Redo", "Redo", Action::EditRedo)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::sep().in_menu("Edit"),
            MenuNode::item("Edit/Cut", "Cut", Action::EditCut)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::item("Edit/Copy", "Copy", Action::EditCopy)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::item("Edit/Paste", "Paste", Action::EditPaste)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::item("Edit/Delete", "Delete", Action::EditDelete)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::item("Edit/SelectAll", "Select All", Action::EditSelectAll)
                .in_menu("Edit")
                .with_action_shortcut(platform),
            MenuNode::sep().in_menu("Edit"),
            MenuNode::item("Edit/Filter", "Filter Table…", Action::FocusFilter)
                .in_menu("Edit")
                .with_action_shortcut(platform),
        ]
    }
}

fn view_menu(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    vec![
        MenuNode::item("View/ToggleSidebar", "Toggle Sidebar", Action::ToggleSidebar)
            .enabled(!ctx.choosing_database)
            .in_menu("View")
            .with_action_shortcut(platform)
            .checked(ctx.in_workspace && ctx.sidebar_open),
        MenuNode::item("View/ToggleConsole", "Toggle Console Log", Action::ToggleConsole)
            .in_menu("View")
            .with_action_shortcut(platform)
            .checked(ctx.in_workspace && ctx.console_open),
        MenuNode::item("View/ToggleInspector", "Toggle Inspector", Action::ToggleInspector)
            .enabled(!ctx.choosing_database)
            .in_menu("View")
            .with_action_shortcut(platform)
            .checked(ctx.in_workspace && ctx.inspector_open),
        MenuNode::sep().in_menu("View"),
        MenuNode::item("View/ReloadWorkspace", "Reload Workspace", Action::ReloadWorkspace)
            .in_menu("View")
            .with_action_shortcut(platform),
        MenuNode::item("View/ReloadTab", "Reload Current Tab", Action::ReloadActiveTab)
            .in_menu("View")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("View"),
        MenuNode::submenu(
            "View/Appearance",
            "Appearance",
            "View",
            vec![
                MenuNode::item(
                    "View/Appearance/System",
                    "System",
                    Action::SetColorScheme(ColorScheme::System),
                )
                .checked(ctx.appearance == ColorScheme::System),
                MenuNode::item(
                    "View/Appearance/Light",
                    "Light",
                    Action::SetColorScheme(ColorScheme::Light),
                )
                .checked(ctx.appearance == ColorScheme::Light),
                MenuNode::item(
                    "View/Appearance/Dark",
                    "Dark",
                    Action::SetColorScheme(ColorScheme::Dark),
                )
                .checked(ctx.appearance == ColorScheme::Dark),
            ],
        ),
        MenuNode::sep().in_menu("View"),
        MenuNode::item("View/ToggleFullScreen", "Toggle Full Screen", Action::ToggleFullScreen)
            .in_menu("View")
            .with_action_shortcut(platform),
    ]
}

fn connection_menu(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    vec![
        MenuNode::item("Connection/Edit", "Edit Connection…", Action::EditActiveConnection)
            .in_menu("Connection")
            .enabled(ctx.can_edit_connection),
        MenuNode::sep().in_menu("Connection"),
        MenuNode::item("Connection/Reconnect", "Reconnect", Action::Reconnect)
            .in_menu("Connection")
            .with_action_shortcut(platform),
        MenuNode::item("Connection/Disconnect", "Disconnect", Action::Disconnect)
            .in_menu("Connection")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("Connection"),
        MenuNode::item("Connection/CloseSession", "Close Connection Tab", Action::CloseSession)
            .in_menu("Connection")
            .with_action_shortcut(platform),
    ]
}

fn query_menu(platform: KeyPlatform) -> Vec<MenuNode> {
    vec![
        MenuNode::item("Query/RunCurrent", "Run Current Query", Action::RunCurrentQuery)
            .in_menu("Query")
            .with_action_shortcut(platform),
        MenuNode::item("Query/RunAll", "Run All Queries", Action::RunAllQueries)
            .in_menu("Query")
            .with_action_shortcut(platform),
        MenuNode::item("Query/Explain", "Explain Current Query", Action::ExplainQuery)
            .in_menu("Query")
            .with_action_shortcut(platform),
        MenuNode::item("Query/Cancel", "Cancel Running Query", Action::CancelQuery)
            .in_menu("Query")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("Query"),
        MenuNode::item("Query/Format", "Format SQL", Action::FormatSql)
            .in_menu("Query")
            .with_action_shortcut(platform),
    ]
}

fn go_menu(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    vec![
        MenuNode::item("Go/Launcher", "Connection Launcher", Action::ShowLauncher)
            .in_menu("Go")
            .enabled(ctx.in_workspace),
        MenuNode::item("Go/OpenConnection", "Open Connection…", Action::OpenConnectionSwitcher)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::item("Go/OpenDatabase", "Open Database…", Action::OpenDatabasePicker)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::item("Go/JumpToTable", "Jump to Table…", Action::QuickJumpObject)
            .enabled(!ctx.choosing_database)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("Go"),
        MenuNode::item("Go/PreviousTab", "Previous Tab", Action::PrevTab)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::item("Go/NextTab", "Next Tab", Action::NextTab)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::sep().in_menu("Go"),
        MenuNode::item("Go/PreviousSession", "Previous Connection Tab", Action::PrevSession)
            .in_menu("Go")
            .with_action_shortcut(platform),
        MenuNode::item("Go/NextSession", "Next Connection Tab", Action::NextSession)
            .in_menu("Go")
            .with_action_shortcut(platform),
    ]
}

fn help_menu(platform: KeyPlatform) -> Vec<MenuNode> {
    let mut items = vec![
        MenuNode::item(
            "Help/GitHub",
            "TableBricks on GitHub",
            Action::OpenExternalUrl("https://github.com/rselbach/TableBricks"),
        )
        .in_menu("Help"),
        MenuNode::item(
            "Help/ReleaseNotes",
            "Release Notes",
            Action::OpenExternalUrl("https://github.com/rselbach/TableBricks/releases"),
        )
        .in_menu("Help"),
        MenuNode::sep().in_menu("Help"),
        MenuNode::item(
            "Help/ReportIssue",
            "Report an Issue…",
            Action::OpenExternalUrl("https://github.com/rselbach/TableBricks/issues/new"),
        )
        .in_menu("Help"),
    ];
    if platform != KeyPlatform::Mac {
        items.push(MenuNode::sep().in_menu("Help"));
        items.push(MenuNode::item("Help/About", "About TableBricks", Action::ShowAbout).in_menu("Help"));
    }
    items
}

fn menu_specs_for(ctx: MenuContext, platform: KeyPlatform) -> Vec<MenuNode> {
    [
        app_menu(ctx, platform),
        file_menu(ctx, platform),
        edit_menu(platform),
        view_menu(ctx, platform),
        connection_menu(ctx, platform),
        query_menu(platform),
        go_menu(ctx, platform),
        help_menu(platform),
    ]
    .into_iter()
    .flatten()
    .collect()
}

pub(crate) fn menu_bar_entries(ctx: MenuContext, title: &str) -> Vec<MenuNode> {
    let platform = KeyPlatform::current();
    match title {
        "File" => file_menu(ctx, platform),
        "Edit" => edit_menu(platform),
        "View" => view_menu(ctx, platform),
        "Connection" => connection_menu(ctx, platform),
        "Query" => query_menu(platform),
        "Go" => go_menu(ctx, platform),
        "Help" => help_menu(platform),
        _ => Vec::new(),
    }
}

pub fn native_menu_items(ctx: MenuContext) -> Vec<MenuItem<AppState>> {
    let platform = KeyPlatform::current();
    menu_specs_for(ctx, platform)
        .into_iter()
        .map(|node| node.into_menu_item(platform))
        .collect()
}

pub fn install_native_menu(
    app: rune::App<AppState>,
    initial: MenuContext,
) -> rune::App<AppState> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let app = native_menu_items(initial)
            .into_iter()
            .fold(app, rune::App::menu_item);
        let handle = app.handle();
        let mut last = initial;
        app.on_frame_drawn(move |rt| {
            let next = MenuContext::from_state(&rt.state);
            if next != last {
                last = next;
                let _updated = handle.set_menu(native_menu_items(next));
            }
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = initial;
        app
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::scenes::sample_store_data;
    use crate::state::{ConnectionState, SessionState};
    use tb_core::RequestId;
    use tb_update::{UpdateFailure, UpdateStatus};

    fn collect_nodes<'a>(nodes: &'a [MenuNode], out: &mut Vec<(&'a MenuNode, bool)>, nested: bool) {
        for node in nodes {
            out.push((node, nested));
            if let MenuNode::Submenu { children, .. } = node {
                collect_nodes(children, out, true);
            }
        }
    }

    fn assert_menu_invariants(platform: KeyPlatform) {
        let specs = menu_specs_for(MenuContext::for_launcher(ColorScheme::Dark), platform);
        let mut flat = Vec::new();
        collect_nodes(&specs, &mut flat, false);

        let mut ids = HashSet::new();
        let mut chords = HashSet::new();
        let mut top_menus = Vec::new();

        for &(node, nested) in &flat {
            match node {
                MenuNode::Action {
                    id,
                    title,
                    menu,
                    after,
                    chord,
                    enabled,
                    ..
                } => {
                    assert!(!id.trim().is_empty(), "menu item id must not be empty");
                    assert!(!title.trim().is_empty(), "menu item title must not be empty");
                    assert!(ids.insert(*id), "duplicate menu item id: {id} ({platform:?})");
                    if nested {
                        assert!(menu.is_none(), "nested item {id} must not set menu");
                        assert!(after.is_none(), "nested item {id} must not set after");
                    } else if let Some(m) = menu
                        && !top_menus.contains(m)
                    {
                        top_menus.push(*m);
                    }
                    if let Some(spec) = chord {
                        assert!(
                            *enabled,
                            "menu item {id} has key_equivalent {spec} and must stay enabled"
                        );
                        let parsed = Shortcut::parse_on(spec, platform)
                            .unwrap_or_else(|e| panic!("invalid shortcut {spec} on {id} ({platform:?}): {e}"));
                        assert!(
                            chords.insert(parsed.to_string()),
                            "duplicate shortcut {spec} ({parsed}) on {id} ({platform:?})"
                        );
                    }
                }
                MenuNode::Separator { menu, after } => {
                    if nested {
                        assert!(menu.is_none(), "nested separator must not set menu");
                        assert!(after.is_none(), "nested separator must not set after");
                    }
                }
                MenuNode::Submenu {
                    id,
                    title,
                    menu,
                    children,
                } => {
                    assert!(!id.trim().is_empty(), "submenu id must not be empty");
                    assert!(!title.trim().is_empty(), "submenu title must not be empty");
                    assert!(ids.insert(*id), "duplicate submenu id: {id}");
                    assert!(!children.is_empty(), "submenu {id} must have children");
                    if let Some(m) = menu
                        && !top_menus.contains(m)
                    {
                        top_menus.push(*m);
                    }
                }
            }
        }

        assert_eq!(
            top_menus,
            vec!["File", "Edit", "View", "Connection", "Query", "Go", "Help"]
        );
        assert!(!top_menus.contains(&"Theme"));

        assert!(flat.iter().any(|(node, nested)| match node {
            MenuNode::Submenu {
                id: "View/Appearance",
                menu: Some("View"),
                children,
                ..
            } if !nested => {
                let child_ids: Vec<&str> = children
                    .iter()
                    .filter_map(|c| match c {
                        MenuNode::Action { id, .. } => Some(*id),
                        _ => None,
                    })
                    .collect();
                child_ids
                    == [
                        "View/Appearance/System",
                        "View/Appearance/Light",
                        "View/Appearance/Dark",
                    ]
            }
            _ => false,
        }));
    }

    #[test]
    fn menu_specs_have_unique_ids_valid_distinct_chords_and_valid_structure() {
        assert_menu_invariants(KeyPlatform::Mac);
        assert_menu_invariants(KeyPlatform::Linux);

        let mac_specs = menu_specs_for(MenuContext::for_launcher(ColorScheme::Dark), KeyPlatform::Mac);
        let mut mac_flat = Vec::new();
        collect_nodes(&mac_specs, &mut mac_flat, false);

        assert!(
            !mac_flat.iter().any(|(node, _)| matches!(
                node,
                MenuNode::Action { id, title, .. } if *id == "tb-about" || title.contains("About")
            )),
            "custom About item must stay absent on macOS so AppKit's standard About panel remains active"
        );
        assert!(mac_flat.iter().any(|(node, nested)| matches!(
            node,
            MenuNode::Action {
                id: "Edit/Delete",
                menu: Some("Edit"),
                after: Some("paste:"),
                ..
            } if !nested
        )));
        let edit_nodes: Vec<&MenuNode> = mac_flat
            .iter()
            .filter_map(|(node, nested)| {
                if *nested {
                    return None;
                }
                match node {
                    MenuNode::Action { menu: Some("Edit"), .. }
                    | MenuNode::Separator { menu: Some("Edit"), .. } => Some(*node),
                    _ => None,
                }
            })
            .collect();
        let filter_pos = edit_nodes
            .iter()
            .position(|node| matches!(
                node,
                MenuNode::Action {
                    id: "Edit/Filter",
                    after: Some("selectAll:"),
                    ..
                }
            ))
            .expect("Edit/Filter should be anchored after selectAll:");
        assert!(
            filter_pos > 0
                && matches!(
                    edit_nodes[filter_pos - 1],
                    MenuNode::Separator {
                        menu: Some("Edit"),
                        after: Some("selectAll:"),
                    }
                ),
            "Edit/Filter should be immediately preceded by a separator after selectAll:"
        );

        let linux_specs = menu_specs_for(MenuContext::for_launcher(ColorScheme::Dark), KeyPlatform::Linux);
        let mut linux_flat = Vec::new();
        collect_nodes(&linux_specs, &mut linux_flat, false);
        let has_linux_item = |target_id: &str, expected_shortcut: Option<&str>| {
            linux_flat.iter().any(|(node, _)| matches!(
                node,
                MenuNode::Action { id, shortcut_text, .. }
                    if *id == target_id && shortcut_text.as_deref() == expected_shortcut
            ))
        };
        assert!(has_linux_item("File/Settings", Some("Ctrl+,")));
        assert!(has_linux_item("File/Quit", Some("Ctrl+Q")));
        assert!(has_linux_item("Edit/Undo", Some("Ctrl+Z")));
        assert!(has_linux_item("Edit/Redo", Some("Ctrl+Shift+Z")));
        assert!(has_linux_item("Edit/Cut", Some("Ctrl+X")));
        assert!(has_linux_item("Edit/Copy", Some("Ctrl+C")));
        assert!(has_linux_item("Edit/Paste", Some("Ctrl+V")));
        assert!(has_linux_item("Edit/Delete", Some("Delete")));
        assert!(has_linux_item("Edit/SelectAll", Some("Ctrl+A")));
        assert!(has_linux_item("View/ToggleFullScreen", Some("F11")));
        assert!(has_linux_item("Go/PreviousTab", Some("Ctrl+Page Up")));
        assert!(has_linux_item("Go/NextTab", Some("Ctrl+Page Down")));
        assert!(has_linux_item("Help/About", None));
        assert!(
            !linux_flat
                .iter()
                .any(|(node, nested)| !*nested && matches!(node, MenuNode::Action { menu: None, .. })),
            "Linux menu bar must not contain unparented macOS App-menu items"
        );
    }

    #[test]
    fn action_for_key_maps_macos_and_linux_chords_cleanly() {
        let bare_cmd = Mods {
            cmd: true,
            ..Mods::default()
        };
        let bare_cmd_shift = Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        };
        // On Linux builds Rune mirrors `ctrl` into `cmd`, whereas on macOS builds `cmd` mirrors
        // `logo` (⌘), so setting both `cmd` and `ctrl` on a macOS host means Super+Ctrl.
        let linux_ctrl = Mods {
            cmd: !cfg!(target_os = "macos"),
            ctrl: true,
            ..Mods::default()
        };
        let linux_ctrl_shift = Mods {
            cmd: !cfg!(target_os = "macos"),
            ctrl: true,
            shift: true,
            ..Mods::default()
        };
        let linux_ctrl_alt = Mods {
            cmd: !cfg!(target_os = "macos"),
            ctrl: true,
            alt: true,
            ..Mods::default()
        };

        for platform in [KeyPlatform::Mac, KeyPlatform::Linux] {
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('w'), mods: bare_cmd }, platform),
                Some(Action::CloseActiveTab)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('w'), mods: bare_cmd_shift }, platform),
                Some(Action::CloseWindow)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('f'), mods: bare_cmd }, platform),
                Some(Action::FocusFilter)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('f'), mods: bare_cmd_shift }, platform),
                Some(Action::FormatSql)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('['), mods: bare_cmd_shift }, platform),
                Some(Action::PrevTab)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command(']'), mods: bare_cmd_shift }, platform),
                Some(Action::NextTab)
            );
        }

        assert!(is_primary_mod_on(
            Mods { cmd: true, ctrl: true, ..Mods::default() },
            KeyPlatform::Linux
        ));
        assert!(is_primary_mod_on(linux_ctrl, KeyPlatform::Linux));
        assert!(!is_primary_mod_on(
            Mods { logo: true, ..Mods::default() },
            KeyPlatform::Linux
        ));
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Enter, mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::RunCurrentQuery)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Enter, mods: linux_ctrl_shift }, KeyPlatform::Linux),
            Some(Action::RunAllQueries)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('k'), mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::OpenDatabasePicker)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('k'), mods: linux_ctrl_shift }, KeyPlatform::Linux),
            Some(Action::OpenConnectionSwitcher)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('.'), mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::CancelQuery)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('.'), mods: linux_ctrl_alt }, KeyPlatform::Linux),
            Some(Action::Disconnect)
        );
        assert_eq!(
            action_for_key_on(
                &KeyEvent { key: Key::Escape, mods: Mods { shift: true, ..Mods::default() } },
                KeyPlatform::Linux,
            ),
            Some(Action::CancelQuery)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Function(11), mods: Mods::default() }, KeyPlatform::Linux),
            Some(Action::ToggleFullScreen)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('q'), mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::Quit)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::PageUp, mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::PrevTab)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::PageDown, mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::NextTab)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Tab, mods: linux_ctrl_shift }, KeyPlatform::Linux),
            Some(Action::PrevTab)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Tab, mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::NextTab)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Function(5), mods: Mods::default() }, KeyPlatform::Linux),
            Some(Action::ReloadWorkspace)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Function(4), mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::CloseActiveTab)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('b'), mods: linux_ctrl }, KeyPlatform::Linux),
            Some(Action::ToggleSidebar)
        );
        assert_eq!(
            action_for_key_on(
                &KeyEvent {
                    key: Key::Command('w'),
                    mods: Mods { cmd: true, ctrl: true, logo: true, ..Mods::default() },
                },
                KeyPlatform::Linux,
            ),
            None
        );

        let mac_ctrl_cmd = Mods {
            cmd: true,
            logo: true,
            ctrl: true,
            ..Mods::default()
        };
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('f'), mods: mac_ctrl_cmd }, KeyPlatform::Mac),
            Some(Action::ToggleFullScreen)
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('t'), mods: mac_ctrl_cmd }, KeyPlatform::Mac),
            None
        );
        assert_eq!(
            action_for_key_on(&KeyEvent { key: Key::Command('w'), mods: mac_ctrl_cmd }, KeyPlatform::Mac),
            None
        );

        let mac_cmd_alt = Mods {
            cmd: cfg!(target_os = "macos"),
            logo: true,
            alt: true,
            ..Mods::default()
        };
        for (mods, platform) in [(mac_cmd_alt, KeyPlatform::Mac), (linux_ctrl_alt, KeyPlatform::Linux)] {
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('['), mods }, platform),
                Some(Action::PrevSession)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command(']'), mods }, platform),
                Some(Action::NextSession)
            );
            assert_eq!(
                action_for_key_on(&KeyEvent { key: Key::Command('w'), mods }, platform),
                Some(Action::CloseSession)
            );
        }
    }

    #[test]
    fn menu_context_tracks_launcher_workspace_panes_and_update_status() {
        let mut s = AppState::init_in_memory(sample_store_data());
        s.appearance = ColorScheme::Light;
        s.launcher_selected = None;

        let launcher_ctx = MenuContext::from_state(&s);
        assert_eq!(
            launcher_ctx,
            MenuContext {
                appearance: ColorScheme::Light,
                in_workspace: false,
                choosing_database: false,
                save_label: None,
                showing_plan: false,
                can_edit_connection: false,
                sidebar_open: false,
                console_open: false,
                inspector_open: false,
                can_check_updates: true,
            }
        );

        s.launcher_selected = Some(s.connections[0].id);
        assert!(MenuContext::from_state(&s).can_edit_connection);

        let sid = s.alloc_session_id();
        let mut session = SessionState::new(sid, s.connections[0].clone(), RequestId::new(1));
        session.status = ConnectionState::Disconnected { reason: None };
        session.console_open = Some(true);
        session.inspector_pane.set_open(false);
        s.sessions.insert(sid, session);
        s.screen = Screen::Workspace(sid);
        s.launcher_selected = None;

        let ws_ctx = MenuContext::from_state(&s);
        assert!(ws_ctx.in_workspace);
        assert!(ws_ctx.can_edit_connection);
        assert!(ws_ctx.sidebar_open);
        assert!(ws_ctx.console_open);
        assert!(!ws_ctx.inspector_open);

        s.update.snapshot.status = UpdateStatus::Checking;
        assert!(!MenuContext::from_state(&s).can_check_updates);

        s.update.snapshot.status = UpdateStatus::Downloading {
            version: "0.5.5".to_owned(),
            percent: 42,
        };
        assert!(!MenuContext::from_state(&s).can_check_updates);

        s.update.snapshot.status = UpdateStatus::Installing {
            version: "0.5.5".to_owned(),
        };
        assert!(!MenuContext::from_state(&s).can_check_updates);

        s.update.snapshot.status = UpdateStatus::Failed(UpdateFailure::Check);
        assert!(MenuContext::from_state(&s).can_check_updates);

        for platform in [KeyPlatform::Mac, KeyPlatform::Linux] {
            let specs = menu_specs_for(ws_ctx, platform);
            let mut flat = Vec::new();
            collect_nodes(&specs, &mut flat, false);
            let find_item = |target_id: &str| {
                flat.iter()
                    .find_map(|(node, _)| match node {
                        MenuNode::Action {
                            id,
                            enabled,
                            checked,
                            ..
                        } if *id == target_id => Some((*enabled, *checked)),
                        _ => None,
                    })
                    .expect("menu item should exist")
            };
            if platform == KeyPlatform::Mac {
                assert_eq!(find_item("App/CheckForUpdates"), (true, false));
            } else {
                assert_eq!(find_item("File/Settings"), (true, false));
                assert_eq!(find_item("File/Quit"), (true, false));
            }
            assert_eq!(find_item("View/ToggleSidebar"), (true, true));
            assert_eq!(find_item("View/ToggleConsole"), (true, true));
            assert_eq!(find_item("View/ToggleInspector"), (true, false));
            assert_eq!(find_item("View/Appearance/Light"), (true, true));
            assert_eq!(find_item("View/Appearance/Dark"), (true, false));
            assert_eq!(find_item("Connection/Edit"), (true, false));
            assert_eq!(find_item("Go/Launcher"), (true, false));
        }
    }

    #[test]
    fn configure_labels_uses_tablebricks_display_name() {
        configure_labels();
        assert_eq!(
            rune::labels::label(Label::About("tb-app")),
            "About TableBricks"
        );
        assert_eq!(
            rune::labels::label(Label::Hide("tb-app")),
            "Hide TableBricks"
        );
        assert_eq!(
            rune::labels::label(Label::Quit("tb-app")),
            "Quit TableBricks"
        );
        assert_eq!(rune::labels::label(Label::Services), "Services");
    }
}
