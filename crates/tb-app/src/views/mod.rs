pub mod connection_form;
pub mod explain_view;
pub mod export_modal;
pub mod inspector;
pub mod launcher;
pub mod menu_bar;
pub mod pickers;
pub mod query_editor;
pub mod safety_modal;
pub mod session_rail;
pub mod settings_modal;
pub mod staged_diff;
pub mod table_grid;
pub mod table_scroll;
pub mod update_card;
pub mod workspace;

use rune::{ColorScheme, Cx, El, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Menu, Toast, ToastRegion};

use crate::platform;
use crate::state::{AppState, OverlayState, Screen};
use crate::theme;

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = match s.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    };
    let k = theme::kit(dark);
    let mut layer: Vec<El> = Vec::new();

    let screen_el = match s.screen {
        Screen::Launcher => launcher::build(s, &k, cx, &mut layer),
        Screen::Workspace(session_id) => {
            if let Some(session) = s.sessions.get(&session_id) {
                workspace::build(s, session, &k, cx, &mut layer)
            } else {
                launcher::build(s, &k, cx, &mut layer)
            }
        }
    };

    let mut base = col()
        .key("tb-app-base")
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_key_preview(platform::handle_global_key);

    if !cx.has_native_menubar() {
        base = base.child(menu_bar::build(s, &k, &mut layer));
    }

    let base = base.child(
        el().key("tb-screen-slot")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .child(screen_el),
    );

    if let Some(req) = &s.popup_menu {
        let _ = Menu::from_popup_menu("tb-popup-fallback", req, |s: &mut AppState, picked, tx: &mut Tx| {
            s.popup_menu = None;
            tx.resolve_popup_menu(picked);
        })
        .build(&k, &mut layer);
    }

    match &s.overlay {
        OverlayState::None => {}
        OverlayState::ConnectionForm(form) => {
            connection_form::build_form(s, form, &k, &mut layer);
        }
        OverlayState::ImportUrl(import) => {
            connection_form::build_import_url(import, &k, &mut layer);
        }
        OverlayState::Picker(picker) => {
            pickers::build(s, picker, &k, &mut layer);
        }
        OverlayState::PasswordPrompt(prompt) => {
            connection_form::build_password_prompt(prompt, &k, &mut layer);
        }
        OverlayState::SaveQuery(modal) => {
            query_editor::build_save_query_modal(modal, &k, &mut layer);
        }
        OverlayState::SafetyConfirm(modal) => {
            safety_modal::build_safety_modal(modal, &k, &mut layer);
        }
        OverlayState::Export(modal) => {
            export_modal::build_export_modal(modal, &k, &mut layer);
        }
        OverlayState::DeleteConfirm(id) => {
            connection_form::build_delete_confirm(s, *id, &k, &mut layer);
        }
        OverlayState::Settings => {
            settings_modal::build_settings_modal(s, &k, &mut layer);
        }
        OverlayState::About => {
            menu_bar::build_about_modal(s, &k, &mut layer);
        }
        OverlayState::QuitConfirm => {
            build_quit_confirm_modal(&k, &mut layer);
        }
    }

    if let Some(notice) = &s.status_notice {
        let dot_color = if notice.is_error { k.c.danger.fg } else { k.c.success.fg };
        let mut toast = Toast::new("tb-notice", &notice.message)
            .lead(el().size(8.0, 8.0).radius(4.0).fill(dot_color))
            .on_close(AppState::dismiss_status_notice);
        if let Some(path) = &notice.reveal_path {
            let reveal_path = path.clone();
            toast = toast.action(&k, "Reveal", false, move |s: &mut AppState, tx: &mut Tx| {
                match tx.reveal_path(&reveal_path) {
                    Ok(()) => s.dismiss_status_notice(),
                    Err(err) => s.set_notice(format!("Could not reveal file: {err}"), true),
                }
            });
        }
        let toast = toast
            .build(&k)
            .on_hover_change(AppState::hover_status_notice)
            .on_background_press(AppState::pin_status_notice);
        layer.push(ToastRegion::new().toast(toast).build(&k));
    }

    rune_kit::root(base, layer)
}

pub fn format_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return "0 B".to_owned();
    }
    let b = bytes as f64;
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn pill_badge(
    key: impl Into<String>,
    label: impl Into<String>,
    bg: rune::Color,
    fg: rune::Color,
    border: rune::Color,
    k: &Kit,
) -> El {
    let label = label.into();
    row()
        .key(key.into())
        .h(18.0)
        .px(6.0)
        .center()
        .radius(k.radius.xs)
        .fill(bg)
        .border(0.5, border)
        .child(text(label).font(k.ty.small_medium).color(fg))
}

pub fn empty_cta(label: &str, k: &Kit, primary: bool, on_press: fn(&mut AppState, &mut rune::Tx)) -> El {
    Button::new(label)
        .variant(if primary {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Outline
        })
        .control_size(ControlSize::Regular)
        .on_press(on_press)
        .build(k)
}

fn build_quit_confirm_modal(k: &Kit, layer: &mut Vec<El>) {
    let body = col()
        .w_full()
        .px(20.0)
        .pb(18.0)
        .child(
            text("You have uncommitted staged changes. Quitting now will discard them.")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        );
    let footer = row()
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(AppState::cancel_quit)
                .build(k)
                .key("quit-cancel-btn"),
        )
        .child(
            Button::new("Discard & Quit")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(AppState::confirm_quit)
                .build(k)
                .key("quit-confirm-btn"),
        );

    Dialog::new("quit-confirm", "Uncommitted Changes")
        .open(true)
        .width(420.0)
        .fit()
        .footer(footer)
        .on_close_tx(AppState::cancel_quit)
        .child(body)
        .build(k, layer);
}
