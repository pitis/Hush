//! Hush keeps running with its window closed, as the Mac app does (`HushApp.swift`): notifications
//! keep coming, the unread count keeps counting and the tray stays. The tray's Open Hush, a
//! notification, the Dock icon (macOS) or launching Hush again bring the window back; ⌘Q (Ctrl+Q
//! elsewhere) or the tray's Quit quit. One Hush runs over the data folder: a later launch asks it to
//! show its window, and ends.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use futures::channel::mpsc::{unbounded, UnboundedReceiver};
use futures::StreamExt;
use gpui_kit::*;

use super::{quitting, Core, Home, Hush};

/// In the data folder while Hush runs (a crash leaves it): its port on the loopback, and the token
/// it answers to.
const FILE: &str = "running";
/// The running Hush's answer to a later launch.
const SHOWN: &str = "shown\n";
/// How long a launch waits for the running Hush's answer, and the running Hush for a launch to
/// speak.
const WITHIN: Duration = Duration::from_secs(2);
/// A loopback connection is made at once: one refused (a crash left the file) mustn't hold a
/// launch for the seconds Windows retries it.
const CONNECT_WITHIN: Duration = Duration::from_millis(250);

/// Keeps Hush running with `window` closed: closing puts it out of sight while the core is open,
/// GPUI's own quit still keeps the drafts typed and stops the core, and later launches bring the
/// window back.
pub fn start(window: AnyWindowHandle, hush: WeakEntity<Hush>, cx: &mut App) {
    // the system's close: the close button, Alt+F4, a taskbar's Close. A Close Window of our own
    // must close through it too, not `remove_window`.
    let _ = window.update(cx, |_, window, cx| {
        window.on_window_should_close(cx, move |window, cx| closing(&hush, window, cx))
    });
    // GPUI's own quit: the Dock's Quit and logging out (macOS), Windows' end of session, among
    // others, get here with the core running (`quitting::ended`); the window freezes while it waits
    cx.on_app_quit(|cx| {
        quitting::ended(cx);
        async {}
    })
    .detach();
    // only once the core opened: a launch refused the data (two at once) mustn't take later
    // launches from the Hush that has it
    let mut listening = false;
    cx.observe_global::<Core>(move |cx| {
        if !listening && cx.has_global::<Core>() {
            listening = true;
            answer_launches(window, cx);
        }
    })
    .detach();
}

/// Later launches bring the window up.
fn answer_launches(window: AnyWindowHandle, cx: &mut App) {
    let Some(folder) = cx.try_global::<Home>().map(|home| home.folder.clone()) else {
        return;
    };
    let mut launches = match listen(&folder) {
        Ok(launches) => launches,
        Err(e) => return tracing::warn!(error = %e, "a later launch can't bring this one up"),
    };
    cx.spawn(async move |cx| {
        while launches.next().await.is_some() {
            if let Err(e) = window.update(cx, |_, window, cx| show(window, cx)) {
                tracing::warn!(error = %e, "a later launch went nowhere");
            }
        }
    })
    .detach();
}

/// The system's close: with the core open the window only goes out of sight and Hush runs on;
/// without one (not open yet, or it couldn't open: nothing runs) it closes, and Hush quits with it.
pub(super) fn closing(hush: &WeakEntity<Hush>, window: &mut Window, cx: &mut App) -> bool {
    if !cx.has_global::<Core>() {
        return true;
    }
    // what plays or shows over the window goes with it, as the Mac app's views do
    let _ = hush.update(cx, |app, cx| {
        app.stop_playing();
        app.end_view_once(cx);
    });
    hide(window, cx);
    false
}

/// Out of sight, still running: on macOS the app hides (its Dock icon brings it back).
/// shortcut: minimized elsewhere, so the taskbar keeps its button (GPUI can't hide a window, and
/// Wayland has no hidden windows), and a tiling window manager that ignores minimizing leaves it
/// in place; hide it (`ShowWindow(SW_HIDE)`, unmapping on X11) if a closed window shouldn't show.
fn hide(window: &Window, cx: &App) {
    // GPUI's test platform can neither hide nor minimize
    if cfg!(test) {
        return;
    }
    if cfg!(target_os = "macos") {
        cx.hide();
    } else {
        window.minimize_window();
    }
}

/// Brings the window up: from the tray, a notification or a later launch (the Dock icon unhides
/// the app itself). The system's focus rules (Windows', Wayland's) may only let it ask for
/// attention.
pub(super) fn show(window: &Window, cx: &App) {
    #[cfg(target_os = "macos")]
    unhide();
    cx.activate(true);
    window.activate_window();
}

/// macOS: closing hid the app, which activating it isn't documented to undo. Only from the main
/// thread: AppKit's, which tests don't run on.
#[cfg(target_os = "macos")]
fn unhide() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    if let Some(main) = MainThreadMarker::new() {
        NSApplication::sharedApplication(main).unhide(None);
    }
}

/// A launch: asks the Hush running over `folder` to show its window; true once it answered (it
/// brings the window up as it can).
/// False with none running or one that can't be reached: this launch goes on (`open`), waits a few
/// seconds if the data is open already (one quitting lets it go, one still opening answers), and
/// says Hush is already running if it stays open.
pub fn show_running(folder: &Path) -> bool {
    let ask = || -> io::Result<bool> {
        let found = std::fs::read_to_string(folder.join(FILE))?;
        let (port, token) = found.split_once(' ').ok_or(io::ErrorKind::InvalidData)?;
        let port: u16 = port.parse().map_err(|_| io::ErrorKind::InvalidData)?;
        let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), CONNECT_WITHIN)?;
        stream.set_read_timeout(Some(WITHIN))?;
        stream.write_all(format!("{token}\n").as_bytes())?;
        let mut answer = String::new();
        stream.take(SHOWN.len() as u64).read_to_string(&mut answer)?;
        Ok(answer == SHOWN)
    };
    ask().unwrap_or(false)
}

/// Listens on the loopback for later launches, each sent on; where, is written in `folder`. Only
/// a launch that read the folder (this user's) is answered, so nothing else that took a port this
/// Hush left after a crash is taken for it.
fn listen(folder: &Path) -> io::Result<UnboundedReceiver<()>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = hex::encode(rand::random::<[u8; 16]>());
    std::fs::create_dir_all(folder)?;
    std::fs::write(folder.join(FILE), format!("{} {token}", listener.local_addr()?.port()))?;
    let (launched, launches) = unbounded();
    std::thread::Builder::new()
        .name("later-launches".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                if !matches!(asked(&mut stream, &token), Ok(true)) {
                    continue;
                }
                // Hush is ending: the launch, unanswered, goes on
                if launched.unbounded_send(()).is_err() {
                    break;
                }
                if let Err(e) = stream.write_all(SHOWN.as_bytes()) {
                    tracing::warn!(error = %e, "a later launch wasn't answered");
                }
            }
        })?;
    Ok(launches)
}

/// Quitting: later launches stop looking for this Hush (on Windows a closed port takes seconds to
/// refuse them); they find the data open until the core has stopped.
pub(super) fn forget(folder: &Path) {
    match std::fs::remove_file(folder.join(FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(error = %e, "later launches may still look for this Hush")
        }
        _ => {}
    }
}

/// Whether a launch sent our token.
fn asked(stream: &mut TcpStream, token: &str) -> io::Result<bool> {
    stream.set_read_timeout(Some(WITHIN))?;
    let mut line = String::new();
    BufReader::new(stream.take(token.len() as u64 + 1)).read_line(&mut line)?;
    Ok(line.trim_end() == token)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Instant;

    use async_compat::Compat;
    use futures::channel::mpsc::unbounded;
    use futures::StreamExt;

    use super::super::{open, Home, QUITTING_WITHIN};
    use super::{listen, show_running, FILE};

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("hush-desktop-running-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    fn port(folder: &Path) -> String {
        let found = std::fs::read_to_string(folder.join(FILE)).unwrap();
        found.split_once(' ').unwrap().0.to_owned()
    }

    #[test]
    fn a_later_launch_brings_up_the_running_hush() {
        let folder = folder("launch");
        assert!(!show_running(&folder), "none running");
        let mut launches = listen(&folder).unwrap();
        assert!(show_running(&folder));
        assert_eq!(futures::executor::block_on(launches.next()), Some(()));
        assert!(show_running(&folder), "and again");
        assert_eq!(futures::executor::block_on(launches.next()), Some(()));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_the_hush_that_wrote_the_folder_is_taken_for_running() {
        let (ours, theirs) = (folder("ours"), folder("theirs"));
        let mut their_launches = listen(&theirs).unwrap();
        std::fs::create_dir_all(&ours).unwrap();
        // a crash left our port, which another user's Hush took
        let file = format!("{} {}", port(&theirs), "ab".repeat(16));
        std::fs::write(ours.join(FILE), file).unwrap();
        assert!(!show_running(&ours));
        assert!(their_launches.try_recv().is_err(), "theirs wasn't brought up");
        // or nothing listens there now
        let gone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let file = format!("{} {}", gone.local_addr().unwrap().port(), "ab".repeat(16));
        drop(gone);
        std::fs::write(ours.join(FILE), file).unwrap();
        assert!(!show_running(&ours));
        std::fs::write(ours.join(FILE), "not a port").unwrap();
        assert!(!show_running(&ours));
        std::fs::remove_dir_all(&ours).unwrap();
        std::fs::remove_dir_all(&theirs).unwrap();
    }

    fn home(folder: &Path) -> Home {
        Home {
            folder: folder.to_owned(),
            key: |_| Ok("ab".repeat(32)),
            forget_key: |_| Ok(()),
        }
    }

    #[test]
    fn a_launch_that_cant_reach_the_running_hush_says_it_runs() {
        let folder = folder("open");
        let home = home(&folder);
        let (events, _) = unbounded();
        let (running, _) = open(&home, events.clone()).unwrap().expect("opened");
        let asked = Instant::now();
        let again = open(&home, events).map(drop);
        assert_eq!(
            again,
            Err("Hush is already running: quit it, then open Hush again.".into())
        );
        assert!(asked.elapsed() >= QUITTING_WITHIN, "after waiting for one quitting");
        futures::executor::block_on(Compat::new(running.stop()));
        drop::<Arc<_>>(running);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_launch_while_hush_quits_opens_once_the_data_is_let_go() {
        let folder = folder("quitting");
        let home = home(&folder);
        let (events, _) = unbounded();
        let (quitting, _) = open(&home, events.clone()).unwrap().expect("opened");
        // its core stops a moment into the launch's wait
        let stopped = std::thread::spawn(move || {
            std::thread::sleep(QUITTING_WITHIN / 5);
            futures::executor::block_on(Compat::new(quitting.stop()));
        });
        let (opened, _) = open(&home, events).unwrap().expect("opened");
        stopped.join().unwrap();
        futures::executor::block_on(Compat::new(opened.stop()));
        drop::<Arc<_>>(opened);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_launch_waiting_for_the_data_hands_over_to_the_hush_that_opened_it() {
        let folder = folder("handover");
        let home = home(&folder);
        let (events, _) = unbounded();
        // two launches at once: the first has the data, and answers later launches a moment on
        let (first, _) = open(&home, events.clone()).unwrap().expect("opened");
        let answering = std::thread::spawn({
            let folder = folder.clone();
            move || {
                std::thread::sleep(QUITTING_WITHIN / 5);
                listen(&folder).unwrap()
            }
        });
        assert!(matches!(open(&home, events), Ok(None)), "handed over");
        assert!(answering.join().unwrap().try_recv().is_ok(), "the first came up");
        futures::executor::block_on(Compat::new(first.stop()));
        drop::<Arc<_>>(first);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// The folder `left_open` leaves a core open over, when this binary runs it alone.
    #[cfg(unix)]
    const LEFT_OPEN: &str = "HUSH_TEST_LEFT_OPEN";

    /// A core a test leaves open (a GPUI task can keep one) still runs, and queries, as the test
    /// binary exits: sig-core's exit handler ends it before SQLCipher's handler runs.
    #[cfg(unix)]
    #[test]
    fn a_core_left_open_is_ended_as_the_test_binary_exits() {
        let folder = folder("left-open");
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "app::running::tests::left_open", "-q"])
            .env(LEFT_OPEN, &folder)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// Leaves a core open, and fails at the very end of the exit if it still holds its folder:
    /// registered before any database opens, this exit handler runs after every other.
    #[cfg(unix)]
    #[test]
    #[ignore = "run alone by a_core_left_open_is_ended_as_the_test_binary_exits"]
    fn left_open() {
        static FOLDER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        extern "C" fn last() {
            let lock = std::fs::File::open(FOLDER.get().unwrap().join(".lock"));
            if !lock.is_ok_and(|l| l.try_lock().is_ok()) {
                unsafe { libc::_exit(1) };
            }
        }
        let Some(folder) = std::env::var_os(LEFT_OPEN) else {
            return;
        };
        let folder = FOLDER.get_or_init(|| folder.into());
        unsafe { libc::atexit(last) };
        let (events, _) = unbounded();
        std::mem::forget(open(&home(folder), events).unwrap());
    }
}

/// In a real (headless) window over the made-up chats.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use async_compat::Compat;
    use gpui_kit::{
        gpui, AnyWindowHandle, AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, WindowOptions,
    };
    use sig_core::Client;

    use super::super::menus::CloseWindow;
    use super::super::quitting::Stopping;
    use super::super::{Core, Home, Hush};
    use super::{show_running, FILE};
    use crate::demo::ANA;
    use crate::Demo;

    struct Quiet;

    impl sig_core::EventListener for Quiet {
        fn on_event(&self, _: sig_core::CoreEvent) {}
    }

    fn reopen(dir: &Path) -> Arc<Client> {
        Client::open(dir.to_str().unwrap().into(), "ab".repeat(32), Arc::new(Quiet)).unwrap()
    }

    /// The demo's `screen` kept running by `start` over a data folder of its own (removed by the
    /// caller), its composer focused.
    fn open(name: &str, screen: Demo, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Hush>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("hush-desktop-running-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Home {
                folder: dir.clone(),
                key: |_| Err("not opened again in a test".into()),
                forget_key: |_| Ok(()),
            });
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(screen, window, cx))
            })
            .expect("the window opens");
            super::start(window, hush.downgrade(), cx);
            (window, hush)
        });
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| app.composer.update(cx, |c, cx| c.focus(window, cx)))
            })
            .unwrap();
        cx.run_until_parked();
        (window, hush, dir)
    }

    /// The app's core over `dir`, with Ana's draft from the last launch, once its drafts are read.
    fn with_core(dir: &Path, hush: &Entity<Hush>, cx: &mut TestAppContext) -> Arc<Client> {
        let client = reopen(dir);
        let set = client.set_draft(format!("c:{ANA}"), "for ana".into());
        futures::executor::block_on(Compat::new(set)).unwrap();
        let writer = hush.update(cx, |app, cx| app.load_drafts(client.clone(), cx));
        cx.update(|cx| cx.set_global(Core(client.clone(), writer)));
        until("the drafts read", cx, |cx| {
            hush.read_with(cx, |app, _| app.listed_draft(&format!("c:{ANA}")).is_some())
        });
        client
    }

    /// Runs the window's tasks until `done`, letting the core and later launches answer from
    /// their own threads.
    #[track_caller]
    fn until(what: &str, cx: &mut TestAppContext, done: impl FnMut(&mut TestAppContext) -> bool) {
        cx.executor().allow_parking();
        super::super::view::window_tests::until(what, cx, done);
    }

    /// Stops the core and lets it go, so the test's end has none to stop.
    fn stop(client: Arc<Client>, dir: &Path, cx: &mut TestAppContext) {
        futures::executor::block_on(Compat::new(client.stop()));
        cx.update(|cx| cx.remove_global::<Core>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn closing_the_window_keeps_hush_running_once_its_core_is_open(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("close", Demo::ViewOnce, cx);
        let close = |cx: &mut TestAppContext| VisualTestContext::from_window(window, cx).simulate_close();
        assert!(
            close(cx),
            "no core (not open yet, or it couldn't open): nothing runs, so it closes"
        );

        let client = with_core(&dir, &hush, cx);
        assert!(hush.read_with(cx, |app, _| app.view_once.showing()));
        assert!(!close(cx), "out of sight, still running");
        assert!(
            !hush.read_with(cx, |app, _| app.view_once.showing()),
            "the look went with it"
        );
        // the tray's Open Hush
        VisualTestContext::from_window(window, cx).deactivate_window();
        window
            .update(cx, |_, window, cx| super::show(window, cx))
            .expect("the window is there");
        cx.run_until_parked();
        assert!(hush.read_with(cx, |app, _| app.window_active), "brought up");
        stop(client, &dir, cx);
    }

    #[gpui::test]
    fn close_window_closes_as_the_close_button_does(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("close-window", Demo::ViewOnce, cx);
        let client = with_core(&dir, &hush, cx);
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        cx.update(|cx| cx.on_window_closed(move |_, _| seen.set(true)).detach());
        cx.dispatch_action(window, CloseWindow);
        assert!(!closed.get(), "out of sight, still running");
        assert!(
            !hush.read_with(cx, |app, _| app.view_once.showing()),
            "the look went with it"
        );

        // with no core, nothing runs: it closes
        futures::executor::block_on(Compat::new(client.stop()));
        cx.update(|cx| cx.remove_global::<Core>());
        cx.dispatch_action(window, CloseWindow);
        cx.run_until_parked();
        assert!(closed.get());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// GNOME on Wayland, where Hush draws the title bar (`layout`): its ✕ closes as the system's does.
    #[gpui::test]
    fn the_title_bars_close_closes_as_the_systems_does(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("title-bar-close", Demo::ViewOnce, cx);
        let client = with_core(&dir, &hush, cx);
        hush.update(cx, |app, cx| {
            app.layout.title_bar = true;
            cx.notify();
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        cx.update(|cx| cx.on_window_closed(move |_, _| seen.set(true)).detach());
        let click_close = |cx: &mut TestAppContext| {
            let mut cx = VisualTestContext::from_window(window, cx);
            let close = cx.debug_bounds("title-bar-close").expect("drawn");
            cx.simulate_click(close.center(), Modifiers::none());
        };
        // the look covers the window; the title bar, above it, still takes the click
        assert!(hush.read_with(cx, |app, _| app.view_once.showing()));
        click_close(cx);
        assert!(!closed.get(), "out of sight, still running");
        assert!(
            !hush.read_with(cx, |app, _| app.view_once.showing()),
            "the look went with it"
        );

        // with no core, nothing runs: it closes
        futures::executor::block_on(Compat::new(client.stop()));
        cx.update(|cx| cx.remove_global::<Core>());
        click_close(cx);
        cx.run_until_parked();
        assert!(closed.get());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_later_launch_brings_up_the_window_once_this_hush_has_the_data(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("window-launch", Demo::Chat, cx);
        // its core not open (another Hush has the data): that one answers later launches
        assert!(!dir.join(FILE).exists());

        let client = with_core(&dir, &hush, cx);
        for _ in 0..2 {
            VisualTestContext::from_window(window, cx).deactivate_window();
            assert!(show_running(&dir));
            until("brought up", cx, |cx| hush.read_with(cx, |app, _| app.window_active));
        }
        stop(client, &dir, cx);
    }

    /// After quitting: later launches look for this Hush no more, and the core stopped (the data
    /// opens again) with the draft typed in the group kept.
    fn quit_keeping_the_draft(dir: &Path) {
        assert!(!dir.join(FILE).exists(), "later launches look for it no more");
        let again = reopen(dir);
        let kept = futures::executor::block_on(Compat::new(again.drafts())).unwrap();
        let ana = format!("c:{ANA}");
        assert_eq!(
            kept,
            HashMap::from([(ana, "for ana".into()), ("g:01".into(), "half".into())])
        );
        drop(again);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Until the stop the first ask to quit started has ended.
    fn until_stopped(cx: &mut TestAppContext) {
        until("stopped", cx, |cx| {
            cx.update(|cx| cx.try_global::<Stopping>().is_some_and(|s| s.0.peek().is_some()))
        });
    }

    /// The Dock's Quit and logging out (macOS), Windows' end of session: GPUI's own quit, not
    /// `quit`.
    #[gpui::test]
    fn quitting_from_the_dock_or_at_logout_keeps_the_draft_and_stops_the_core(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("quit", Demo::Chat, cx);
        let client = with_core(&dir, &hush, cx);
        assert!(dir.join(FILE).exists(), "later launches find it");
        cx.simulate_input(window, "half");
        // `ended`'s wait, in real time (`until` allowed parking), not a few test ticks
        cx.executor().set_block_on_ticks(usize::MAX..=usize::MAX);
        cx.quit();
        drop((hush, client));
        quit_keeping_the_draft(&dir);
    }

    /// ⌘Q (and the tray's Quit, a launch handing over): `quit` stops, then GPUI's own quit, which
    /// follows it, ends at once with no stop of its own.
    #[gpui::test]
    fn quit_stops_once_and_gpuis_own_quit_after_it_ends_at_once(cx: &mut TestAppContext) {
        let (window, hush, dir) = open("cmd-q", Demo::Chat, cx);
        let client = with_core(&dir, &hush, cx);
        cx.simulate_input(window, "half");
        cx.update(super::super::quit);
        until_stopped(cx);
        let stopped = cx.update(|cx| cx.global::<Stopping>().0.clone());
        let asked = Instant::now();
        cx.quit();
        assert!(asked.elapsed() < Duration::from_secs(1), "no second wait");
        assert!(
            cx.update(|cx| cx.global::<Stopping>().0.ptr_eq(&stopped)),
            "no second stop"
        );
        drop((hush, client));
        quit_keeping_the_draft(&dir);
    }

    /// A launch the Hush that has the data took (it brought its window up) quits as `quit` does.
    #[gpui::test]
    fn a_launch_handed_over_quits(cx: &mut TestAppContext) {
        let (_, hush, dir) = open("handed-over", Demo::Chat, cx);
        hush.update(cx, |app, cx| app.opened(Ok(None), cx));
        until_stopped(cx);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// SIGTERM, which logging out sends on Linux.
    #[cfg(unix)]
    #[gpui::test]
    fn sigterm_quits_as_quit_does(cx: &mut TestAppContext) {
        use async_signal::{Signal, Signals};

        use super::super::quitting::on_signals;

        let (window, hush, dir) = open("sigterm", Demo::Chat, cx);
        let client = with_core(&dir, &hush, cx);
        cx.simulate_input(window, "half");
        // not SIGINT: Ctrl+C still ends the tests
        cx.update(|cx| on_signals(Signals::new([Signal::Term]).unwrap(), cx));
        // SAFETY: caught from here on (and ignored by the test binary once this test ends:
        // signal-hook keeps its handler)
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        until_stopped(cx);
        drop((hush, client));
        quit_keeping_the_draft(&dir);
    }
}
