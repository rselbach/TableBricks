use rune::{Cx, El, Key, KeyEvent, Tx, WheelEvent, col};

use crate::state::AppState;

const OVERFLOW_EPS: f32 = 0.5;

/// Wraps a `scroll_wide` `rune_kit::Table` to bridge two desktop interactions Rune's built-in
/// table viewport does not handle on its own:
/// - macOS precise `Shift+wheel` (kept vertical by Rune's wheel router) -> horizontal wheel forward.
/// - `Shift+Left` / `Shift+Right` page-sized horizontal stepping alongside `Table`'s 40pt arrows.
pub fn attach_table_hscroll_shim(table_key: &str, table_el: El, cx: &Cx<AppState>) -> El {
    let viewport_key = format!("{table_key}/viewport-scroll-area/viewport");
    let content_key = format!("{viewport_key}/content");
    let view_w = cx.layout_with(&viewport_key, |r| r[2]).unwrap_or(0.0);
    let content_w = cx.layout_with(&content_key, |r| r[2]).unwrap_or(0.0);
    let overflows = view_w > 0.0 && content_w > view_w + OVERFLOW_EPS;

    let wheel_vp_key = viewport_key.clone();
    let key_vp_key = viewport_key;

    col()
        .key(format!("{table_key}-scroll-shell"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_wheel(move |_s: &mut AppState, ev: WheelEvent, tx: &mut Tx| {
            let shift_vertical_precise = overflows
                && !ev.touch
                && ev.precise
                && ev.mods.shift
                && !ev.mods.ctrl
                && !ev.mods.cmd
                && !ev.mods.alt
                && !ev.mods.logo
                && ev.dx == 0.0
                && ev.dy.is_finite()
                && ev.dy != 0.0;
            if !shift_vertical_precise {
                return false;
            }
            let forwarded = WheelEvent::new(ev.dy, 0.0)
                .at(ev.x, ev.y)
                .phase(ev.phase)
                .momentum(ev.momentum)
                .precise(true);
            tx.live_only();
            tx.forward_wheel_event_to(&wheel_vp_key, forwarded);
            true
        })
        .on_key_any(move |ev: &KeyEvent, tx: &mut Tx| {
            if !overflows || !ev.mods.shift || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.logo {
                return false;
            }
            let dir = match ev.key {
                Key::Left => -1.0,
                Key::Right => 1.0,
                _ => return false,
            };
            let step = (view_w * 0.8).max(160.0);
            tx.live_only();
            tx.scroll_by_f64(&key_vp_key, Some(f64::from(dir * step)), None);
            true
        })
        .child(table_el)
}
