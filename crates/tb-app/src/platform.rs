use rune::{ColorScheme, Key, KeyEvent, Label, MenuItem, Mods, Shortcut, Tx};
use tb_update::UpdateStatus;

use crate::state::{AppState, OverlayState, PickerKind, Screen};

/// Logical user actions triggered by shortcuts, native menus, or toolbar controls.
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
    CloseWindow,
    EditDelete,
    PrevTab,
    NextTab,
    FocusFilter,
    Reconnect,
    Disconnect,
    ShowLauncher,
    CheckForUpdates,
    OpenSettings,
    SetColorScheme(ColorScheme),
    ToggleFullScreen,
    OpenExternalUrl(&'static str),
    DismissOverlay,
}

/// Snapshot of state flags reflected in native menu checked and enabled states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuContext {
    pub appearance: ColorScheme,
    pub in_workspace: bool,
    pub can_edit_connection: bool,
    pub sidebar_open: bool,
    pub console_open: bool,
    pub inspector_open: bool,
    pub can_check_updates: bool,
}

impl MenuContext {
    /// Initial menu context for the launcher before a session is opened.
    pub const fn for_launcher(appearance: ColorScheme) -> Self {
        Self {
            appearance,
            in_workspace: false,
            can_edit_connection: false,
            sidebar_open: false,
            console_open: false,
            inspector_open: false,
            can_check_updates: true,
        }
    }

    /// Derives current menu checked/enabled states from [`AppState`].
    pub fn from_state(s: &AppState) -> Self {
        let active = s.active_session();
        let in_workspace = active.is_some();
        let can_edit_connection = in_workspace || s.launcher_selected.is_some();
        let sidebar_open = active.is_some_and(|sess| sess.sidebar_pane.is_open());
        let console_open = active.is_some_and(|sess| sess.console_open);
        let inspector_open = active.is_some_and(|sess| sess.inspector_pane.is_open());
        let can_check_updates = !matches!(
            s.update.snapshot.status,
            UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
        );
        Self {
            appearance: s.appearance,
            in_workspace,
            can_edit_connection,
            sidebar_open,
            console_open,
            inspector_open,
            can_check_updates,
        }
    }
}

/// Returns whether the platform primary shortcut modifier (`Cmd` on macOS, `Ctrl` elsewhere) is pressed.
pub const fn is_primary_mod(mods: Mods) -> bool {
    if cfg!(target_os = "macos") {
        mods.cmd && !mods.ctrl
    } else {
        mods.ctrl && !mods.cmd
    }
}

/// Platform-aware primary modifier glyph (`⌘` on macOS, `Ctrl+` elsewhere).
pub const fn primary_prefix() -> &'static str {
    if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" }
}

const fn has_extra_ctrl(mods: Mods) -> bool {
    cfg!(target_os = "macos") && mods.ctrl
}

fn is_primary_enter(ev: &KeyEvent) -> bool {
    if ev.key != Key::Enter || ev.mods.alt || has_extra_ctrl(ev.mods) {
        return false;
    }
    if cfg!(target_os = "macos") {
        ev.mods.cmd && !ev.mods.ctrl
    } else {
        ev.mods.ctrl && !ev.mods.cmd
    }
}

/// Translates a `KeyEvent` into a TableBricks [`Action`].
pub fn action_for_key(ev: &KeyEvent) -> Option<Action> {
    if ev.key == Key::Escape {
        return Some(Action::DismissOverlay);
    }
    if is_primary_enter(ev) {
        return Some(if ev.mods.shift {
            Action::RunAllQueries
        } else {
            Action::RunCurrentQuery
        });
    }
    if ev.is_command('t') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::NewQueryTab);
    }
    if ev.is_command('s') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::SaveQuery);
    }
    if ev.is_command('e') {
        if !has_extra_ctrl(ev.mods) {
            if ev.mods.shift && !ev.mods.alt {
                return Some(Action::ExplainQuery);
            }
            if !ev.mods.shift && !ev.mods.alt {
                return Some(Action::ExportData);
            }
        }
        return None;
    }
    if ev.is_command('k') {
        if has_extra_ctrl(ev.mods) {
            return None;
        }
        return Some(if ev.mods.shift {
            Action::OpenConnectionSwitcher
        } else if !ev.mods.alt && !ev.mods.ctrl {
            Action::OpenDatabasePicker
        } else {
            return None;
        });
    }
    if ev.is_command('p') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::QuickJumpObject);
    }
    if ev.is_command('r') {
        if !has_extra_ctrl(ev.mods) {
            if ev.mods.shift && !ev.mods.alt {
                return Some(Action::Reconnect);
            }
            if ev.mods.alt && !ev.mods.shift {
                return Some(Action::ReloadActiveTab);
            }
            if !ev.mods.shift && !ev.mods.alt {
                return Some(Action::ReloadWorkspace);
            }
        }
        return None;
    }
    if ev.is_command('w') && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(if ev.mods.shift {
            Action::CloseWindow
        } else {
            Action::CloseActiveTab
        });
    }
    if (ev.is_command('[') || ev.is_command('{'))
        && ev.mods.shift
        && !ev.mods.alt
        && !has_extra_ctrl(ev.mods)
    {
        return Some(Action::PrevTab);
    }
    if (ev.is_command(']') || ev.is_command('}'))
        && ev.mods.shift
        && !ev.mods.alt
        && !has_extra_ctrl(ev.mods)
    {
        return Some(Action::NextTab);
    }
    if ev.is_command('f') {
        if cfg!(target_os = "macos") && ev.mods.ctrl && !ev.mods.shift && !ev.mods.alt {
            return Some(Action::ToggleFullScreen);
        }
        if !has_extra_ctrl(ev.mods) {
            if ev.mods.shift && !ev.mods.alt {
                return Some(Action::FormatSql);
            }
            if !ev.mods.shift && !ev.mods.alt {
                return Some(Action::FocusFilter);
            }
        }
        return None;
    }
    if ev.is_command('.') {
        if has_extra_ctrl(ev.mods) {
            return None;
        }
        if ev.mods.alt {
            return Some(Action::Disconnect);
        }
        if !ev.mods.shift && !ev.mods.ctrl {
            return Some(Action::CancelQuery);
        }
        return None;
    }
    if ev.is_command('n') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::NewConnection);
    }
    if ev.is_command('i') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::ImportUrl);
    }
    if ev.is_command('1') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::ToggleSidebar);
    }
    if ev.is_command('b') && ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::ToggleSidebar);
    }
    if ev.is_command('2') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::ToggleConsole);
    }
    if ev.is_command('3') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::ToggleInspector);
    }
    if ev.is_command(',') && !ev.mods.shift && !ev.mods.alt && !has_extra_ctrl(ev.mods) {
        return Some(Action::OpenSettings);
    }
    None
}

/// Executes a logical action against [`AppState`]. Returns `true` if handled/consumed.
pub fn dispatch_action(s: &mut AppState, action: Action, tx: &mut Tx) -> bool {
    match action {
        Action::DismissOverlay => {
            if !matches!(s.overlay, OverlayState::None) {
                s.overlay = OverlayState::None;
                return true;
            }
            if s.launcher_context_menu.is_some() {
                s.launcher_context_menu = None;
                return true;
            }
            if let Some(session) = s.active_session_mut() {
                if session.schema_dropdown_open {
                    session.schema_dropdown_open = false;
                    return true;
                }
                if let Some(tab) = session.active_table_tab_mut() {
                    if tab.editing_cell.is_some() {
                        tab.editing_cell = None;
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
                    if let Some(res) = q.active_result_if_visible_mut() {
                        if res.editing_cell.is_some() {
                            res.editing_cell = None;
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
            if let Some(session) = s.active_session_mut() {
                session.console_open = !session.console_open;
                true
            } else {
                false
            }
        }
        Action::ToggleInspector => {
            if let Some(session) = s.active_session_mut() {
                session.inspector_pane.toggle();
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
        Action::CloseWindow => {
            tx.close_window();
            true
        }
        Action::EditDelete => {
            tx.send_key(KeyEvent {
                key: Key::Delete,
                mods: Mods::default(),
            });
            true
        }
        Action::PrevTab => s.cycle_tab(-1, tx),
        Action::NextTab => s.cycle_tab(1, tx),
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
            s.overlay = OverlayState::None;
            s.screen = Screen::Launcher;
            s.sync_window_title(tx);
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

/// Global keyboard handler shared between root `on_key_preview` and `AppSpec::on_key`.
pub fn handle_global_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !matches!(s.overlay, OverlayState::None) {
        return false;
    }
    if let Some(action) = action_for_key(ev) {
        return dispatch_action(s, action, tx);
    }
    false
}

/// Registers TableBricks's app-menu display name for AppKit's standard About, Hide, and Quit items.
///
/// Ensures unbundled `cargo run` launches show `"TableBricks"` instead of the binary name `tb-app`.
pub fn configure_labels() {
    rune::set_labels(|label| match label {
        Label::About(_) => Some("About TableBricks".to_owned()),
        Label::Hide(_) => Some("Hide TableBricks".to_owned()),
        Label::Quit(_) => Some("Quit TableBricks".to_owned()),
        _ => None,
    });
}

fn shortcut(spec: &str) -> Option<Shortcut> {
    spec.parse::<Shortcut>().ok()
}

#[derive(Clone, Debug)]
enum MenuNode {
    Action {
        id: &'static str,
        title: &'static str,
        menu: Option<&'static str>,
        after: Option<&'static str>,
        chord: Option<&'static str>,
        action: Action,
        enabled: bool,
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
            action,
            enabled: true,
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

    const fn chord(mut self, spec: &'static str) -> Self {
        if let Self::Action { chord, .. } = &mut self {
            *chord = Some(spec);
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
        if let Self::Action { checked, .. } = &mut self {
            *checked = value;
        }
        self
    }

    fn into_menu_item(self) -> MenuItem<AppState> {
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
            } => {
                let mut item = MenuItem::with_action(title, move |s: &mut AppState, tx: &mut Tx| {
                    dispatch_action(s, action, tx);
                })
                .id(id)
                .enabled(enabled)
                .checked(checked);
                if let Some(m) = menu {
                    item = item.menu(m);
                }
                if let Some(a) = after {
                    item = item.after(a);
                }
                if let Some(spec) = chord {
                    item = item.keys_first();
                    if let Some(sc) = shortcut(spec) {
                        item = item.key_equivalent(sc);
                    }
                }
                item
            }
            Self::Separator { menu, after } => {
                let mut item = MenuItem::separator();
                if let Some(m) = menu {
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
                let mut item =
                    MenuItem::submenu(title, children.into_iter().map(Self::into_menu_item)).id(id);
                if let Some(m) = menu {
                    item = item.menu(m);
                }
                item
            }
        }
    }
}

fn app_menu(ctx: MenuContext) -> Vec<MenuNode> {
    vec![
        MenuNode::item("App/CheckForUpdates", "Check for Updates…", Action::CheckForUpdates)
            .enabled(ctx.can_check_updates),
        MenuNode::sep(),
        MenuNode::item("App/Settings", "Settings…", Action::OpenSettings).chord("mod+comma"),
    ]
}

fn file_menu() -> Vec<MenuNode> {
    vec![
        MenuNode::item("File/NewConnection", "New Connection…", Action::NewConnection)
            .in_menu("File")
            .chord("mod+n"),
        MenuNode::item("File/ImportUrl", "Import URL…", Action::ImportUrl)
            .in_menu("File")
            .chord("mod+i"),
        MenuNode::item("File/NewQuery", "New SQL Query", Action::NewQueryTab)
            .in_menu("File")
            .chord("mod+t"),
        MenuNode::sep().in_menu("File"),
        MenuNode::item("File/Save", "Save / Review Changes…", Action::SaveQuery)
            .in_menu("File")
            .chord("mod+s"),
        MenuNode::item("File/Export", "Export Data…", Action::ExportData)
            .in_menu("File")
            .chord("mod+e"),
        MenuNode::sep().in_menu("File"),
        MenuNode::item("File/CloseTab", "Close Tab", Action::CloseActiveTab)
            .in_menu("File")
            .chord("mod+w"),
        MenuNode::item("File/CloseWindow", "Close Window", Action::CloseWindow)
            .in_menu("File")
            .chord("mod+shift+w"),
    ]
}

fn edit_menu() -> Vec<MenuNode> {
    vec![
        MenuNode::item("Edit/Delete", "Delete", Action::EditDelete)
            .in_menu("Edit")
            .after("paste:"),
        MenuNode::sep().in_menu("Edit").after("selectAll:"),
        MenuNode::item("Edit/Filter", "Filter Table…", Action::FocusFilter)
            .in_menu("Edit")
            .after("selectAll:")
            .chord("mod+f"),
    ]
}

fn view_menu(ctx: MenuContext) -> Vec<MenuNode> {
    vec![
        MenuNode::item("View/ToggleSidebar", "Toggle Sidebar", Action::ToggleSidebar)
            .in_menu("View")
            .chord("mod+1")
            .checked(ctx.in_workspace && ctx.sidebar_open),
        MenuNode::item("View/ToggleConsole", "Toggle Console Log", Action::ToggleConsole)
            .in_menu("View")
            .chord("mod+2")
            .checked(ctx.in_workspace && ctx.console_open),
        MenuNode::item("View/ToggleInspector", "Toggle Inspector", Action::ToggleInspector)
            .in_menu("View")
            .chord("mod+3")
            .checked(ctx.in_workspace && ctx.inspector_open),
        MenuNode::sep().in_menu("View"),
        MenuNode::item("View/ReloadWorkspace", "Reload Workspace", Action::ReloadWorkspace)
            .in_menu("View")
            .chord("mod+r"),
        MenuNode::item("View/ReloadTab", "Reload Current Tab", Action::ReloadActiveTab)
            .in_menu("View")
            .chord("mod+alt+r"),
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
            .chord("ctrl+mod+f"),
    ]
}

fn connection_menu(ctx: MenuContext) -> Vec<MenuNode> {
    vec![
        MenuNode::item("Connection/Edit", "Edit Connection…", Action::EditActiveConnection)
            .in_menu("Connection")
            .enabled(ctx.can_edit_connection),
        MenuNode::sep().in_menu("Connection"),
        MenuNode::item("Connection/Reconnect", "Reconnect", Action::Reconnect)
            .in_menu("Connection")
            .chord("mod+shift+r"),
        MenuNode::item("Connection/Disconnect", "Disconnect", Action::Disconnect)
            .in_menu("Connection")
            .chord("mod+alt+period"),
    ]
}

fn query_menu() -> Vec<MenuNode> {
    vec![
        MenuNode::item("Query/RunCurrent", "Run Current Query", Action::RunCurrentQuery)
            .in_menu("Query")
            .chord("mod+enter"),
        MenuNode::item("Query/RunAll", "Run All Queries", Action::RunAllQueries)
            .in_menu("Query")
            .chord("mod+shift+enter"),
        MenuNode::item("Query/Explain", "Explain Current Query", Action::ExplainQuery)
            .in_menu("Query")
            .chord("mod+shift+e"),
        MenuNode::item("Query/Cancel", "Cancel Running Query", Action::CancelQuery)
            .in_menu("Query")
            .chord("mod+period"),
        MenuNode::sep().in_menu("Query"),
        MenuNode::item("Query/Format", "Format SQL", Action::FormatSql)
            .in_menu("Query")
            .chord("mod+shift+f"),
    ]
}

fn go_menu(ctx: MenuContext) -> Vec<MenuNode> {
    vec![
        MenuNode::item("Go/Launcher", "Connection Launcher", Action::ShowLauncher)
            .in_menu("Go")
            .enabled(ctx.in_workspace),
        MenuNode::item("Go/OpenConnection", "Open Connection…", Action::OpenConnectionSwitcher)
            .in_menu("Go")
            .chord("mod+shift+k"),
        MenuNode::item("Go/OpenDatabase", "Open Database…", Action::OpenDatabasePicker)
            .in_menu("Go")
            .chord("mod+k"),
        MenuNode::item("Go/JumpToTable", "Jump to Table…", Action::QuickJumpObject)
            .in_menu("Go")
            .chord("mod+p"),
        MenuNode::sep().in_menu("Go"),
        MenuNode::item("Go/PreviousTab", "Previous Tab", Action::PrevTab)
            .in_menu("Go")
            .chord("mod+shift+bracketleft"),
        MenuNode::item("Go/NextTab", "Next Tab", Action::NextTab)
            .in_menu("Go")
            .chord("mod+shift+bracketright"),
    ]
}

fn help_menu() -> Vec<MenuNode> {
    vec![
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
    ]
}

fn menu_specs(ctx: MenuContext) -> Vec<MenuNode> {
    [
        app_menu(ctx),
        file_menu(),
        edit_menu(),
        view_menu(ctx),
        connection_menu(ctx),
        query_menu(),
        go_menu(ctx),
        help_menu(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Builds native macOS menu items (`App`, `File`, `Edit`, `View`, `Connection`, `Query`, `Go`, `Help`)
/// keeping AppKit's standard About, Hide, Services, Quit, Edit, and Window items intact.
pub fn native_menu_items(ctx: MenuContext) -> Vec<MenuItem<AppState>> {
    menu_specs(ctx)
        .into_iter()
        .map(MenuNode::into_menu_item)
        .collect()
}

/// Installs native macOS menus and keeps checked/enabled menu states synchronized with [`AppState`].
pub fn install_native_menu(
    app: rune::App<AppState>,
    initial: MenuContext,
) -> rune::App<AppState> {
    #[cfg(target_os = "macos")]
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
    #[cfg(not(target_os = "macos"))]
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

    #[test]
    fn menu_specs_have_unique_ids_valid_distinct_chords_and_valid_structure() {
        let specs = menu_specs(MenuContext::for_launcher(ColorScheme::Dark));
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
                    assert!(ids.insert(*id), "duplicate menu item id: {id}");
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
                        let parsed = spec
                            .parse::<Shortcut>()
                            .unwrap_or_else(|e| panic!("invalid shortcut {spec} on {id}: {e}"));
                        assert!(
                            chords.insert(parsed.to_string()),
                            "duplicate shortcut {spec} ({parsed}) on {id}"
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

        assert!(
            !flat.iter().any(|(node, _)| matches!(
                node,
                MenuNode::Action { id, title, .. } if *id == "tb-about" || title.contains("About")
            )),
            "custom About item must stay absent so AppKit's standard About panel remains active"
        );

        assert!(flat.iter().any(|(node, nested)| matches!(
            node,
            MenuNode::Action {
                id: "Edit/Delete",
                menu: Some("Edit"),
                after: Some("paste:"),
                ..
            } if !nested
        )));

        let edit_nodes: Vec<&MenuNode> = flat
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
    fn action_for_key_maps_window_and_fullscreen_chords_without_extra_ctrl_bleed() {
        let cmd = Mods {
            cmd: true,
            ..Mods::default()
        };
        let cmd_shift = Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        };
        let ctrl_cmd = Mods {
            cmd: true,
            ctrl: true,
            ..Mods::default()
        };

        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command('w'),
                mods: cmd,
            }),
            Some(Action::CloseActiveTab)
        );
        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command('w'),
                mods: cmd_shift,
            }),
            Some(Action::CloseWindow)
        );
        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command('f'),
                mods: cmd,
            }),
            Some(Action::FocusFilter)
        );
        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command('f'),
                mods: cmd_shift,
            }),
            Some(Action::FormatSql)
        );
        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command('['),
                mods: cmd_shift,
            }),
            Some(Action::PrevTab)
        );
        assert_eq!(
            action_for_key(&KeyEvent {
                key: Key::Command(']'),
                mods: cmd_shift,
            }),
            Some(Action::NextTab)
        );

        if cfg!(target_os = "macos") {
            assert_eq!(
                action_for_key(&KeyEvent {
                    key: Key::Command('f'),
                    mods: ctrl_cmd,
                }),
                Some(Action::ToggleFullScreen)
            );
            assert_eq!(
                action_for_key(&KeyEvent {
                    key: Key::Command('t'),
                    mods: ctrl_cmd,
                }),
                None
            );
            assert_eq!(
                action_for_key(&KeyEvent {
                    key: Key::Command('w'),
                    mods: ctrl_cmd,
                }),
                None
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
        session.console_open = true;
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

        // Ensure menu_specs reflects workspace flags dynamically.
        let specs = menu_specs(ws_ctx);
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
        assert_eq!(find_item("App/CheckForUpdates"), (true, false));
        assert_eq!(find_item("View/ToggleSidebar"), (true, true));
        assert_eq!(find_item("View/ToggleConsole"), (true, true));
        assert_eq!(find_item("View/ToggleInspector"), (true, false));
        assert_eq!(find_item("View/Appearance/Light"), (true, true));
        assert_eq!(find_item("View/Appearance/Dark"), (true, false));
        assert_eq!(find_item("Connection/Edit"), (true, false));
        assert_eq!(find_item("Go/Launcher"), (true, false));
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
