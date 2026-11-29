//! Quitting waits for the core to stop, 6 s at most, however Hush is asked to quit, as the Mac app's
//! `applicationShouldTerminate` does (`HushApp.swift`): ⌘Q (Ctrl+Q elsewhere), the tray's Quit and
//! a launch handing over (`quit`), SIGTERM (logging out on Linux) and SIGINT, and GPUI's own quit
//! (the Dock's Quit and logging out on macOS, Windows' end of session, Linux losing its display).

use std::future::Future;
use std::pin::pin;
use std::time::Duration;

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

/// GPUI's own quit, which gives what it runs 200 ms: waits for the stop here, the main thread
/// blocked. Comes this way with the core still running: the Dock's Quit and logging out (macOS,
/// the window frozen while it waits), Windows' end of session (in `WM_ENDSESSION`), Linux losing
/// its display; after `quit` the stop has ended, and this ends at once.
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

/// SIGTERM and SIGINT quit as `quit` does, for as long as Hush runs (Linux and macOS).
#[cfg(unix)]
pub fn start(cx: &mut App) {
    match async_signal::Signals::new([async_signal::Signal::Term, async_signal::Signal::Int]) {
        Ok(signals) => on_signals(signals, cx),
        Err(e) => tracing::error!(error = %e, "SIGTERM and SIGINT end Hush without stopping the core"),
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
}
