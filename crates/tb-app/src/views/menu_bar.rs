use rune::{Color, El, SurfaceFit, Tx, col, el, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Divider, Kit, Menu, MenuEntry, MenuItem, Placement, scrim_tx,
};

use crate::icons;
use crate::platform::{self, Action, MENU_BAR_MENUS, MenuContext, MenuNode};
use crate::state::{AppState, OverlayState};

/// Height of the in-window application menu bar on Linux and Windows.
pub const MENU_BAR_HEIGHT: f32 = 28.0;

/// Builds the in-window application menu bar (`File`, `Edit`, `View`, `Connection`, `Query`, `Go`, `Help`).
///
/// While a top-level dropdown is open, the bar mounts in `layer` above the menu scrim so hovering
/// or clicking sibling top-level menus switches smoothly, while returning a fixed-height spacer
/// for normal document flow.
pub fn build(s: &AppState, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let ctx = MenuContext::from_state(s);
    let any_open = s.menu_bar.open_menu.is_some();

    let mut menu_layer: Vec<El> = Vec::new();
    let mut bar = row()
        .key("app-menu-bar")
        .role("menubar")
        .label("Application menu")
        .absolute(0.0, 0.0)
        .w_full()
        .h(MENU_BAR_HEIGHT)
        .px(6.0)
        .gap(2.0)
        .center_y()
        .fill(c.bg_deep)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .preserve_focus_on_press(true)
        .transition(rune::Transition::identity());

    for (idx, &(title, _mnemonic)) in MENU_BAR_MENUS.iter().enumerate() {
        let is_open = s.menu_bar.open_menu == Some(idx);
        let slug = title.to_ascii_lowercase();
        let menu_key = format!("menubar-{slug}");

        let mut trigger = row()
            .key(format!("menubar/btn/{slug}"))
            .role("menuitem")
            .label(title)
            .h(22.0)
            .px(8.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(if is_open { c.layer_02 } else { Color::TRANSPARENT })
            .hover(if is_open { c.layer_02 } else { c.hover })
            .press(c.pressed)
            .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
                if s.menu_bar.open_menu == Some(idx) {
                    s.menu_bar.close_and_restore_focus(tx);
                } else {
                    s.menu_bar.open(idx, tx);
                }
            })
            .child(
                text(title)
                    .font(k.ty.ui_compact)
                    .color(if is_open { c.text_base } else { c.text_muted }),
            );

        if any_open && !is_open {
            trigger = trigger.on_hover_change(move |s: &mut AppState, inside: bool, _| {
                if inside && s.menu_bar.open_menu.is_some() {
                    s.menu_bar.open_menu = Some(idx);
                    s.menu_bar.open_submenu = None;
                }
            });
        }

        let mut menu = Menu::new(menu_key)
            .label(title)
            .trigger(trigger)
            .placement(Placement::BottomStart)
            .gutter(2.0)
            .min_width(220.0)
            .open(is_open);

        if is_open {
            for node in platform::menu_bar_entries(ctx, title) {
                menu = push_menu_node(menu, node, s.menu_bar.open_submenu);
            }
        }

        bar = bar.child(menu.build(k, &mut menu_layer));
    }

    if any_open && !menu_layer.is_empty() {
        layer.push(scrim_tx("app-menu-bar-scrim", |s: &mut AppState, tx: &mut Tx| {
            s.menu_bar.close_and_restore_focus(tx);
        }));
        layer.push(bar.modal_tx(true, |s: &mut AppState, tx: &mut Tx| {
            s.menu_bar.close_and_restore_focus(tx);
        }));
        layer.extend(menu_layer);
    } else {
        layer.push(bar);
    }

    el().key("app-menu-bar-spacer")
        .w_full()
        .h(MENU_BAR_HEIGHT)
        .fill(c.bg_deep)
        .inert()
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

/// Builds the About TableBricks dialog used by `Help > About TableBricks` on Linux and Windows.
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
                        .on_press_tx(|s: &mut AppState, tx: &mut Tx| {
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
