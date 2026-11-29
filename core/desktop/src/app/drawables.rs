//! The window's spare drawables, let go while it draws nothing (macOS): once another app is in
//! use, and on the minute.
//!
//! GPUI's Metal layer keeps every window-sized drawable that frames in a row needed (five after
//! the "Connecting…" spinner at launch: 11 MB each at the default window's size, more for a larger
//! one) for as long as the window lives, out of sight too. A new drawable size empties that pool;
//! set back, the frame shown stays, and the next frame is drawn in a drawable made for it.

use std::time::Duration;

use gpui_kit::{Context, Window};

use super::Hush;

/// How long the window draws nothing before its spare drawables go: by then the drawable the last
/// frame replaced is back in the pool too.
const WAITING: Duration = Duration::from_secs(1);

/// `WAITING` from now, if the window drew nothing meanwhile (another app is in use, or no one is
/// using it), its spare drawables go.
pub(super) fn let_go_soon(window: &Window, cx: &mut Context<Hush>) {
    cx.spawn_in(window, async |this, cx| {
        cx.background_executor().timer(WAITING).await;
        let _ = this.update_in(cx, |app, window, _| {
            if app.drawn_at.elapsed() >= WAITING {
                let_go(window);
            }
        });
    })
    .detach();
}

/// Lets the window's Metal layer drop the drawables it isn't showing.
/// shortcut: reaches into GPUI's layer (its view's backing layer) from outside; drop it once GPUI
/// lets go of an idle window's drawables itself.
#[cfg(target_os = "macos")]
fn let_go(window: &Window) {
    use objc2_app_kit::NSView;
    use objc2_quartz_core::CAMetalLayer;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    // none in GPUI's test windows (GPUI's own `window_handle` is another)
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: GPUI's own view, which lives as long as its window; on the main thread, as GPUI
    // calls the window's observers
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    if let Some(layer) = view.layer().and_then(|layer| layer.downcast::<CAMetalLayer>().ok()) {
        empty_pool(&layer);
    }
}

/// Only macOS's Metal layer was seen keeping them: elsewhere nothing is let go.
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
