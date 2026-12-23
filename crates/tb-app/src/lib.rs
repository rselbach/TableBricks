#![forbid(unsafe_code)]

pub mod icons;
pub mod platform;
pub mod scenes;
pub mod state;
pub mod theme;
pub mod update;
pub mod views;
pub mod worker;

use rune::{App, AppSpec, ColorScheme};

use crate::state::AppState;

pub fn run() {
    tb_core::migrate_legacy_storage();

    let spec = AppSpec::<AppState> {
        min_size: Some((860.0, 560.0)),
        scenes: scenes::SCENES,
        setup: Some(|s, waker| {
            if let Some(worker) = &s.worker {
                worker.set_waker(waker.clone());
            }
            if let Some(update) = &s.update_bridge {
                update.set_waker(waker);
            }
        }),
        poll: Some(AppState::poll),
        on_key: Some(platform::handle_global_key),
        ..AppSpec::new("TableBricks", (1280.0, 800.0), AppState::init_default, views::view)
    };

    let initial_scheme = tb_core::SettingsStore::open_default()
        .and_then(|store| store.load())
        .map(|settings| state::appearance_from_pref(settings.appearance))
        .unwrap_or(ColorScheme::System);

    rune::set_app_id("com.rselbach.tablebricks");
    platform::configure_labels();

    let base = App::new(spec)
        .color_scheme(initial_scheme)
        .standard_menus()
        .on_popup_menu(|s: &mut AppState, req, _| {
            s.menu_bar.close();
            s.popup_menu = Some(req);
        })
        .on_close_request(AppState::handle_close_request)
        .on_quit_request_with_reason(AppState::handle_quit_request)
        .on_quit(|s: &mut AppState, _| {
            s.flush_all_workspace_states();
            s.install_update_on_quit();
        });

    let initial_menu_ctx = platform::MenuContext::for_launcher(initial_scheme);
    let app = platform::install_native_menu(base, initial_menu_ctx);

    app.run();
}
