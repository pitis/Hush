//! Quitting waits for the core to stop, 6 s at most, however Hush is asked to quit, as the Mac app's
//! `applicationShouldTerminate` does (`HushApp.swift`): ⌘Q (Ctrl+Q elsewhere) and the tray's Quit
//! (`quit`), the Dock's Quit and logging out on macOS (AppKit's ask, which GPUI's app delegate
//! doesn't answer: answered here), SIGTERM (logging out on Linux) and SIGINT, and GPUI's own quit
//! (Windows' end of session, Linux losing its display).

use std::future::Future;
use std::pin::pin;
use std::time::Duration;

#[cfg(target_os = "macos")]
use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
use futures::future::{self, Either, Shared};
use futures::FutureExt;
#[cfg(unix)]
use futures::StreamExt;
use gpui_kit::*;

/// For `stop`: the drafts, then the core's 5 s at most (`Client::stop`); this, should even that
/// hang.
pub(super) const WITHIN: Duration = Duration::from_secs(6);

/// The stop the first ask to quit started; later ones wait on it.
pub(super) struct Stopping(pub(super) Shared<Task<()>>);

impl Global for Stopping {}

/// `stop`, `WITHIN` at most, started once however many ask (`quit`, then GPUI's own quit).
pub(super) fn stopping(cx: &mut App) -> Shared<Task<()>> {
    if let Some(Stopping(stopping)) = cx.try_global() {
        return stopping.clone();
    }
    // a task of its own: the timer ends the wait even while the stop blocks its thread
    let stopped = within(
        cx.background_spawn(super::stop(cx)),
        cx.background_executor().timer(WITHIN),
    );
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

/// Quits, the core stopped (`quit`).
pub(super) fn now(cx: &mut App) {
    #[cfg(target_os = "macos")]
    STOPPED.set(true);
    cx.quit();
}

/// GPUI's own quit, which gives what it runs 200 ms: waits for the stop here, the main thread
/// blocked. Comes this way with the core still running: Windows' end of session (in
/// `WM_ENDSESSION`), Linux losing its display, macOS without `install`'s answer.
/// shortcut: past 5 s Windows lists Hush as keeping the PC from shutting down, with no reason
/// given; give one (`ShutdownBlockReasonCreate` on a window of ours) if a stop that long should
/// say why.
pub(super) fn ended(cx: &mut App) {
    let stopping = stopping(cx);
    // the stop's own wait ends first
    let longer = WITHIN + Duration::from_secs(1);
    if cx.foreground_executor().block_with_timeout(longer, stopping).is_err() {
        tracing::error!("the stop outlasted its own wait: quitting without it");
    }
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
        Err(e) => tracing::error!(error = %e, "SIGTERM and SIGINT end Hush without stopping the core"),
    }
}

/// AppKit's asks to quit, for `answer`. Set once a process (`start`, or the one test of it).
#[cfg(target_os = "macos")]
pub(super) static ASKS: std::sync::OnceLock<UnboundedSender<()>> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
thread_local! {
    /// `now` ran, on the main thread: the ask that follows comes from inside the main-queue block
    /// GPUI quits from, where no main-queue reply (GPUI's tasks) could ever run.
    static STOPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gives GPUI's app delegate an `applicationShouldTerminate:`, so the stop runs with the main
/// thread free (without it `ended` waits with it blocked). Before GPUI sets its delegate: AppKit
/// may check which methods a delegate has only as it is set.
#[cfg(target_os = "macos")]
pub fn install() {
    use objc2::runtime::{AnyClass, Imp};

    type ShouldTerminate = extern "C-unwind" fn(
        &objc2::runtime::AnyObject,
        objc2::runtime::Sel,
        *mut objc2::runtime::AnyObject,
    ) -> objc2_app_kit::NSApplicationTerminateReply;
    let Some(delegate) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return tracing::error!("GPUI's app delegate isn't there: quitting from the Dock blocks the window");
    };
    // SAFETY: `should_terminate`'s types: self, the selector and the sender in (`@:@`), an
    // NSUInteger back (`Q`, NSApplicationTerminateReply)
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

/// Quits later, once `answer` replies; at once after `now` (the core stopped) or before Hush
/// starts (nothing runs to stop).
#[cfg(target_os = "macos")]
extern "C-unwind" fn should_terminate(
    _: &objc2::runtime::AnyObject,
    _: objc2::runtime::Sel,
    _: *mut objc2::runtime::AnyObject,
) -> objc2_app_kit::NSApplicationTerminateReply {
    use objc2_app_kit::NSApplicationTerminateReply;
    if STOPPED.get() {
        return NSApplicationTerminateReply::TerminateNow;
    }
    match ASKS.get().map(|asks| asks.unbounded_send(())) {
        Some(Ok(())) => NSApplicationTerminateReply::TerminateLater,
        Some(Err(_)) => {
            tracing::error!("nothing answers quitting: quitting without stopping the core");
            NSApplicationTerminateReply::TerminateNow
        }
        None => NSApplicationTerminateReply::TerminateNow,
    }
}

/// Replies to each of AppKit's asks once the core has stopped, 6 s at most (`stopping`).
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

/// AppKit may quit now. `answer` runs it on GPUI's main thread, AppKit's.
#[cfg(target_os = "macos")]
fn reply() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    match MainThreadMarker::new() {
        Some(main) => NSApplication::sharedApplication(main).replyToApplicationShouldTerminate(true),
        None => tracing::error!("AppKit can't be told off its main thread: Hush stays until forced to quit"),
    }
}

/// Each of `signals` quits as `quit` does.
#[cfg(unix)]
pub(super) fn on_signals(mut signals: async_signal::Signals, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(signal) = signals.next().await {
            match signal {
                Ok(_) => cx.update(super::quit),
                // its pipe broke (it doesn't): the signals are ignored from now on
                Err(e) => return tracing::error!(error = %e, "signals can't be read: SIGTERM and SIGINT are ignored"),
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

    use futures::channel::oneshot;
    use futures::FutureExt;
    use gpui_kit::{gpui, AppContext as _, TestAppContext};

    use super::{ended, within, Stopping, WITHIN};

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

    /// A stop under way that takes longer than the 200 ms GPUI gives its quit.
    #[gpui::test]
    fn gpuis_own_quit_waits_for_the_stop_under_way(cx: &mut TestAppContext) {
        let (stopped, stop) = oneshot::channel::<()>();
        let stopping = cx.background_spawn(stop.map(drop)).shared();
        cx.update(|cx| cx.set_global(Stopping(stopping.clone())));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let _ = stopped.send(());
        });
        // in real time, not a few test ticks
        cx.executor().allow_parking();
        cx.executor().set_block_on_ticks(usize::MAX..=usize::MAX);
        cx.update(ended);
        assert!(stopping.peek().is_some());
    }

    /// The Dock's Quit, then logging out, while the stop is under way.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn appkit_is_answered_once_the_stop_under_way_ends(cx: &mut TestAppContext) {
        let (stopped, stop) = oneshot::channel::<()>();
        let stopping = cx.background_spawn(stop.map(drop)).shared();
        cx.update(|cx| cx.set_global(Stopping(stopping)));
        let (asked, asks) = futures::channel::mpsc::unbounded();
        let replies = Rc::new(Cell::new(0));
        let seen = replies.clone();
        cx.update(|cx| super::answer(asks, move || seen.set(seen.get() + 1), cx));
        asked.unbounded_send(()).unwrap();
        asked.unbounded_send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(replies.get(), 0, "not before it ends");
        stopped.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(replies.get(), 2, "both, by the one stop");
    }
}
