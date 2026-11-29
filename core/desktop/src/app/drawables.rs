//! The window's spare drawables, let go (macOS) once another app is in front, and on the minute
//! while the window draws nothing.
//!
//! GPUI's Metal layer keeps the window-sized drawables that frames in a row took for as long as
//! the window lives, out of sight too: after the launch's "Connecting…" spinner vmmap counted five
//! (GPUI asks for at most three), 11 MB each at the default window's size and more for a larger
//! one. A new drawable size empties that pool; set back, the frame shown stays, and the next frame
//! is drawn in a drawable made for it.

use std::time::Duration;

use gpui_kit::{Context, Window};

use super::Hush;

/// How long a window in front draws nothing before its spare drawables go: by then the drawable
/// the last frame replaced is back in the pool too.
const WAITING: Duration = Duration::from_secs(1);

/// `WAITING` from now, the window's spare drawables go if another app is in front (what it draws
/// then, a caret blinking or someone typing, needs no more than a drawable or two), or if it has
/// drawn nothing for `WAITING`. The frame the asker drew comes just after it asked, so a window in
/// front gets one more wait for that; one that keeps drawing keeps them until it's asked again.
pub(super) fn let_go_soon(window: &Window, cx: &mut Context<Hush>) {
    cx.spawn_in(window, async |this, cx| {
        let mut wait = WAITING;
        for _ in 0..2 {
            cx.background_executor().timer(wait).await;
            let rest = this.update_in(cx, |app, window, cx| {
                let quiet = cx.background_executor().now().saturating_duration_since(app.drawn_at);
                if window.is_window_active() && quiet < WAITING {
                    return Some(WAITING - quiet);
                }
                #[cfg(test)]
                LET_GO.with(|n| n.set(n.get() + 1));
                let_go(window);
                None
            });
            match rest {
                Ok(Some(rest)) => wait = rest,
                _ => return,
            }
        }
    })
    .detach();
}

#[cfg(test)]
thread_local! {
    /// The times the window was let go of its spare drawables (`let_go` does nothing in GPUI's
    /// test windows).
    static LET_GO: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Lets the window's Metal layer drop the drawables it isn't showing.
/// shortcut: reaches into GPUI's layer (its view's backing layer) from outside; drop it once GPUI
/// lets go of an idle window's drawables itself.
#[cfg(target_os = "macos")]
fn let_go(window: &Window) {
    use objc2_app_kit::NSView;
    use objc2_quartz_core::CAMetalLayer;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    // none in GPUI's test windows; the trait's, as `Window::window_handle` is GPUI's own handle
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: GPUI's own view, alive as long as `window`, which is borrowed here; on the main
    // thread, where GPUI runs a window's foreground tasks
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    match view.layer().and_then(|layer| layer.downcast::<CAMetalLayer>().ok()) {
        Some(layer) => empty_pool(&layer),
        // GPUI's renderer changed: said once, as the idle memory goes back up
        None => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!("the window has no Metal layer: its spare drawables stay"));
        }
    }
}

/// shortcut: Windows' and Linux's renderers weren't measured; let go there too if they keep them.
#[cfg(not(target_os = "macos"))]
fn let_go(_: &Window) {}

/// A new drawable size empties the layer's pool; the size set back, nothing shown changes.
#[cfg(target_os = "macos")]
fn empty_pool(layer: &objc2_quartz_core::CAMetalLayer) {
    let size = layer.drawableSize();
    layer.setDrawableSize(objc2_core_foundation::CGSize::new(size.width, size.height + 1.));
    layer.setDrawableSize(size);
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use objc2_core_foundation::CGSize;
    use objc2_quartz_core::CAMetalLayer;

    #[test]
    fn letting_go_keeps_the_drawables_size() {
        let layer = CAMetalLayer::new();
        layer.setDrawableSize(CGSize::new(2000., 1442.));
        super::empty_pool(&layer);
        assert_eq!(layer.drawableSize(), CGSize::new(2000., 1442.));
    }
}

#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::time::Duration;

    use gpui_kit::{gpui, Entity, TestAppContext, VisualTestContext};

    use super::super::view::window_tests::open;
    use super::super::Hush;
    use super::{let_go_soon, LET_GO, WAITING};
    use crate::Demo;

    const FRAME: Duration = Duration::from_millis(16);

    /// `Demo::Chat` in its window, in front (GPUI's test windows start behind).
    fn in_front(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Hush>) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()));
        (cx, hush)
    }

    fn let_goes() -> usize {
        LET_GO.with(|n| n.get())
    }

    fn ask(hush: &Entity<Hush>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| hush.update(cx, |_, cx| let_go_soon(window, cx)));
    }

    /// `wait` later, a frame drawn.
    fn draw_after(wait: Duration, hush: &Entity<Hush>, cx: &mut VisualTestContext) {
        cx.executor().advance_clock(wait);
        hush.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }

    fn after(wait: Duration, cx: &mut VisualTestContext) {
        cx.executor().advance_clock(wait);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_window_lets_go_a_second_after_the_frame_its_asker_drew(cx: &mut TestAppContext) {
        let (mut cx, hush) = in_front(cx);
        let before = let_goes();
        // the minute's tick asks, then its redraw comes a frame later
        ask(&hush, &mut cx);
        draw_after(FRAME, &hush, &mut cx);
        after(WAITING - FRAME, &mut cx);
        assert_eq!(
            let_goes(),
            before,
            "a second after asking: the frame was less than a second ago"
        );
        after(FRAME, &mut cx);
        assert_eq!(let_goes(), before + 1, "a second after that frame");
    }

    #[gpui::test]
    fn a_window_in_use_that_keeps_drawing_keeps_its_drawables(cx: &mut TestAppContext) {
        let (mut cx, hush) = in_front(cx);
        let before = let_goes();
        ask(&hush, &mut cx);
        for _ in 0..30 {
            draw_after(Duration::from_millis(100), &hush, &mut cx);
        }
        assert_eq!(let_goes(), before, "scrolling, say: never quiet");
    }

    #[gpui::test]
    fn a_window_another_app_is_in_front_of_lets_go_though_its_caret_blinks(cx: &mut TestAppContext) {
        let (mut cx, hush) = in_front(cx);
        let before = let_goes();
        cx.deactivate_window();
        cx.run_until_parked();
        for _ in 0..2 {
            draw_after(WAITING / 2, &hush, &mut cx);
        }
        assert_eq!(let_goes(), before + 1, "a second after it went behind");
    }
}
