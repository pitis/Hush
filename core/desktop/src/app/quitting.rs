//! Quitting waits for the core to stop, 6 s at most, however Hush is asked to quit, as the Mac app's
//! `applicationShouldTerminate` does (`HushApp.swift`): ⌘Q (Ctrl+Q elsewhere) and the tray's Quit
//! (`quit`), the Dock's Quit and logging out on macOS (AppKit's ask, which GPUI's app delegate
//! doesn't answer: answered here), SIGTERM (logging out on Linux) and SIGINT, and GPUI's own quit
//! (Windows' end of session).

use std::future::Future;
use std::pin::pin;
use std::time::Duration;

#[cfg(target_os = "macos")]
use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
use futures::future::{self, Either, Shared};
use futures::{FutureExt, StreamExt};
use gpui_kit::*;

/// The core takes 5 s at most (`Client::stop`); this, should even that hang.
pub(super) const WITHIN: Duration = Duration::from_secs(6);

/// The stop the first ask to quit started; later ones wait on it.
pub(super) struct Stopping(pub(super) Shared<Task<()>>);

impl Global for Stopping {}

/// `stop`, `WITHIN` at most, started once however many ask (`quit`, then GPUI's own quit).
pub(super) fn stopping(cx: &mut App) -> Shared<Task<()>> {
    if let Some(Stopping(stopping)) = cx.try_global() {
        return stopping.clone();
    }
    let stopped = within(super::stop(cx), cx.background_executor().timer(WITHIN));
    // off the main thread, which GPUI's own quit blocks while it waits (`ended`)
    let stopping = cx.background_spawn(stopped).shared();
    cx.set_global(Stopping(stopping.clone()));
    stopping
}

/// `stopped`, or `timer` should it end first.
pub(super) async fn within(stopped: impl Future<Output = ()>, timer: impl Future<Output = ()>) {
    if let Either::Right(_) = future::select(pin!(stopped), pin!(timer)).await {
        tracing::error!("the core didn't answer quitting in time: quitting anyway");
    }
}

/// GPUI's own quit, which gives what it runs 200 ms: waits for the stop here, the main thread
/// blocked. Windows' end of session comes only this way (in `WM_ENDSESSION`); the others stopped
/// already.
/// shortcut: past 5 s Windows lists Hush as keeping the PC from shutting down, with no reason
/// given; give one (`ShutdownBlockReasonCreate` on a window of ours) if a stop that long should
/// say why.
pub(super) fn ended(cx: &mut App) {
    let stopping = stopping(cx);
    let _ = cx.foreground_executor().block_with_timeout(WITHIN, stopping);
}

/// Answers the system's asks to quit for as long as Hush runs: AppKit's (macOS, `install` first),
/// SIGTERM and SIGINT (Linux and macOS).
pub fn start(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        let (asked, asks) = unbounded();
        if ASKS.set(asked).is_ok() {
            answer(asks, reply, cx);
        }
    }
    #[cfg(unix)]
    match async_signal::Signals::new([async_signal::Signal::Term, async_signal::Signal::Int]) {
        Ok(signals) => on_signals(signals, cx),
        Err(e) => tracing::warn!(error = %e, "SIGTERM ends Hush without stopping the core"),
    }
}

/// AppKit's asks to quit, for `answer`.
#[cfg(target_os = "macos")]
pub(super) static ASKS: std::sync::OnceLock<UnboundedSender<()>> = std::sync::OnceLock::new();

/// Gives GPUI's app delegate an `applicationShouldTerminate:`: without one AppKit quits at once,
/// leaving GPUI's own quit 200 ms. Before GPUI sets its delegate, which AppKit may look over only
/// then.
#[cfg(target_os = "macos")]
pub fn install() {
    use objc2::runtime::{AnyClass, Imp};

    type ShouldTerminate = extern "C-unwind" fn(
        &objc2::runtime::AnyObject,
        objc2::runtime::Sel,
        *mut objc2::runtime::AnyObject,
    ) -> objc2_app_kit::NSApplicationTerminateReply;
    let Some(delegate) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return tracing::error!("GPUI's app delegate isn't there: quitting from the Dock won't wait for the core");
    };
    // SAFETY: `should_terminate`'s types: an object and a selector in, an NSUInteger back
    let added = unsafe {
        objc2::ffi::class_addMethod(
            (delegate as *const AnyClass).cast_mut(),
            objc2::sel!(applicationShouldTerminate:),
            std::mem::transmute::<ShouldTerminate, Imp>(should_terminate),
            c"Q@:@".as_ptr(),
        )
    };
    // refused if the class has one already: GPUI's own, which may not wait
    if !added.as_bool() {
        tracing::warn!("GPUI's app delegate answers quitting itself: quitting from the Dock may not wait for the core");
    }
}

/// Quits later, once `answer` replies; at once before Hush starts (nothing runs to stop).
#[cfg(target_os = "macos")]
extern "C-unwind" fn should_terminate(
    _: &objc2::runtime::AnyObject,
    _: objc2::runtime::Sel,
    _: *mut objc2::runtime::AnyObject,
) -> objc2_app_kit::NSApplicationTerminateReply {
    use objc2_app_kit::NSApplicationTerminateReply;
    match ASKS.get().map(|asks| asks.unbounded_send(())) {
        Some(Ok(())) => NSApplicationTerminateReply::TerminateLater,
        _ => NSApplicationTerminateReply::TerminateNow,
    }
}

/// Replies to each of AppKit's asks once the core has stopped (`stopping`).
#[cfg(target_os = "macos")]
pub(super) fn answer(mut asks: UnboundedReceiver<()>, mut reply: impl FnMut() + 'static, cx: &mut App) {
    cx.spawn(async move |cx| {
        while asks.next().await.is_some() {
            cx.update(stopping).await;
            reply();
        }
    })
    .detach();
}

/// AppKit may quit now. Only from the main thread: AppKit's, which tests don't run on.
#[cfg(target_os = "macos")]
fn reply() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    if let Some(main) = MainThreadMarker::new() {
        NSApplication::sharedApplication(main).replyToApplicationShouldTerminate(true);
    }
}

/// Each of `signals` quits as Ctrl+Q does.
#[cfg(unix)]
pub(super) fn on_signals(mut signals: async_signal::Signals, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(signal) = signals.next().await {
            match signal {
                Ok(_) => cx.update(super::quit),
                // its pipe broke (it doesn't): the signals are ignored from now on
                Err(e) => return tracing::error!(error = %e, "signals can't be read: SIGTERM no longer quits"),
            }
        }
    })
    .detach();
}

#[cfg(all(test, feature = "snapshot"))]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui_kit::{gpui, TestAppContext};

    use super::{within, WITHIN};

    #[gpui::test]
    fn a_stop_that_hangs_is_waited_for_six_seconds_at_most(cx: &mut TestAppContext) {
        let ended = Rc::new(Cell::new(false));
        let timer = cx.executor().timer(WITHIN);
        let seen = ended.clone();
        cx.foreground_executor()
            .spawn(async move {
                within(futures::future::pending(), timer).await;
                seen.set(true);
            })
            .detach();
        cx.executor().advance_clock(WITHIN - Duration::from_millis(1));
        cx.run_until_parked();
        assert!(!ended.get(), "waited for");
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(ended.get(), "6 s at most");
    }
}
