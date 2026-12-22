use rune::{El, SurfaceFit, Tx, col, el, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Divider, Kit, Menu, MenuEntry, MenuItem, Menubar, MenubarMenu,
    Placement,
};

use crate::icons;
use crate::platform::{self, Action, MENU_BAR_MENUS, MenuContext, MenuNode};
use crate::state::{AppState, OverlayState};

pub const MENU_BAR_HEIGHT: f32 = 28.0;

pub fn build(s: &AppState, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let ctx = MenuContext::from_state(s);
    let open_key = s
        .menu_bar
        .open_menu
        .and_then(|idx| MENU_BAR_MENUS.get(idx))
        .map(|(title, _)| title.to_ascii_lowercase());

    let mut menubar = Menubar::new("app-menu-bar")
        .label("Application menu")
        .control_size(ControlSize::Small)
        .gap(2.0)
        .open(open_key.as_deref())
        .on_open_change_tx(|s: &mut AppState, open, tx: &mut Tx| match open {
            Some(slug) => {
                if let Some(idx) = MENU_BAR_MENUS
                    .iter()
                    .position(|(title, _)| title.eq_ignore_ascii_case(slug))
                {
                    s.menu_bar.open(idx, tx);
                }
            }
            None => s.menu_bar.close(),
        });

    if let Some(ref key) = s.menu_bar.restore_focus {
        menubar = menubar.focus_return(key.clone());
    }

    for &(title, mnemonic) in MENU_BAR_MENUS {
        let slug = title.to_ascii_lowercase();
        let mut menu = Menu::new(slug)
            .label(title)
            .placement(Placement::BottomStart)
            .gutter(2.0)
            .min_width(220.0);
        for node in platform::menu_bar_entries(ctx, title) {
            menu = push_menu_node(menu, node, s.menu_bar.open_submenu);
        }
        menubar = menubar.menu(MenubarMenu::new(title, menu).access_key(mnemonic));
    }

    let bar = menubar.build(k, layer);
    row()
        .key("app-menu-bar-shell")
        .w_full()
        .h(MENU_BAR_HEIGHT)
        .px(6.0)
        .center_y()
        .fill(c.bg_deep)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(bar)
}

fn push_menu_node(menu: Menu, node: MenuNode, open_submenu: Option<&'static str>) -> Menu {
    match node {
        MenuNode::Action {
            id,
            title,
            shortcut_text,
            action,
            enabled,
            checkable,
            checked,
            ..
        } => {
            let mut item = MenuItem::new(title)
                .key(id)
                .disabled(!enabled)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    platform::dispatch_menu_bar_action(s, action, tx);
                });
            if let Some(sc) = shortcut_text {
                item = item.shortcut(sc);
            }
            if checkable {
                item = item.checked(checked);
            }
            menu.item(item)
        }
        MenuNode::Separator { .. } => menu.separator(),
        MenuNode::Submenu {
            id,
            title,
            children,
            ..
        } => {
            let entries = children.into_iter().map(node_to_entry).collect();
            let item = MenuItem::new(title)
                .key(id)
                .submenu(entries, open_submenu == Some(id))
                .on_submenu(move |s: &mut AppState, open| {
                    if open {
                        s.menu_bar.open_submenu = Some(id);
                    } else if s.menu_bar.open_submenu == Some(id) {
                        s.menu_bar.open_submenu = None;
                    }
                });
            menu.item(item)
        }
    }
}

fn node_to_entry(node: MenuNode) -> MenuEntry {
    match node {
        MenuNode::Action {
            id,
            title,
            shortcut_text,
            action,
            enabled,
            checkable,
            checked,
            ..
        } => {
            let mut item = MenuItem::new(title)
                .key(id)
                .disabled(!enabled)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    platform::dispatch_menu_bar_action(s, action, tx);
                });
            if let Some(sc) = shortcut_text {
                item = item.shortcut(sc);
            }
            if checkable {
                item = item.checked(checked);
            }
            MenuEntry::item(item)
        }
        MenuNode::Separator { .. } => MenuEntry::Separator,
        MenuNode::Submenu {
            id,
            title,
            children,
            ..
        } => MenuEntry::item(
            MenuItem::new(title)
                .key(id)
                .submenu(children.into_iter().map(node_to_entry).collect(), false),
        ),
    }
}

pub fn build_about_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;

    let body = col()
        .key("about-modal-body")
        .w_full()
        .px(20.0)
        .pb(18.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .gap(14.0)
                .center_y()
                .child(
                    el().key("about-app-icon")
                        .size(52.0, 52.0)
                        .pixels_fit(icons::app_icon(), SurfaceFit::Fit),
                )
                .child(
                    col()
                        .gap(3.0)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(text("TableBricks").font(k.ty.body_medium).color(c.text_base))
                        .child(
                            text(format!("Version {}", s.update.running_version))
                                .font(k.ty.ui_compact)
                                .color(c.text_muted),
                        ),
                ),
        )
        .child(
            text("Native SQL client for PostgreSQL, MySQL, and SQLite.")
                .font(k.ty.ui)
                .color(c.text_muted)
                .w_full()
                .wrap(),
        )
        .child(Divider::horizontal().build(k))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(text("MIT License").font(k.ty.small).color(c.text_faint))
                .child(spacer())
                .child(
                    Button::new("GitHub")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            platform::dispatch_action(
                                s,
                                Action::OpenExternalUrl("https://github.com/rselbach/TableBricks"),
                                tx,
                            );
                        })
                        .build(k),
                )
                .child(
                    Button::new("Close")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut AppState| s.overlay = OverlayState::None)
                        .build(k),
                ),
        );

    Dialog::new("about-modal", "About TableBricks")
        .open(true)
        .width(380.0)
        .fit()
        .on_close(|s: &mut AppState| s.overlay = OverlayState::None)
        .child(body)
        .build(k, layer);
}
