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

use super::{stop, Core, Home};

/// In the data folder: the running Hush's port on the loopback, and the token it answers to.
const FILE: &str = "running";
/// The running Hush's answer to a later launch.
const SHOWN: &str = "shown\n";
/// How long a launch waits for the running Hush, and the running Hush for a launch to speak.
const WITHIN: Duration = Duration::from_secs(2);

/// Keeps Hush running with `window` closed: closing hides it while the core is open, quitting from
/// the Dock or at logout still stops the core, and later launches bring the window back.
pub fn start(window: AnyWindowHandle, cx: &mut App) {
    // the close button's path, which Close Window takes too
    let _ = window.update(cx, |_, window, cx| window.on_window_should_close(cx, closing));
    // the Dock's Quit and logging out end Hush without `quit`: GPUI gives this 200 ms, enough for
    // the drafts typed, maybe not for the core to stop
    cx.on_app_quit(|cx| stop(cx)).detach();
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

/// The close button, or Close Window: with the core open the window only goes out of sight and
/// Hush runs on; without one (it couldn't open: nothing runs) it closes, and Hush quits with it.
fn closing(window: &mut Window, cx: &mut App) -> bool {
    if !cx.has_global::<Core>() {
        return true;
    }
    hide(window, cx);
    false
}

/// Out of sight, still running: on macOS the app hides (its Dock icon brings it back).
/// shortcut: minimized elsewhere, so the taskbar keeps its button (GPUI can't hide a window, and
/// Wayland has no hidden windows); hide it (`ShowWindow(SW_HIDE)`, unmapping on X11) if a closed
/// window shouldn't show there.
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

/// A launch: asks the Hush running over `folder` to show its window; true once it said it did.
/// False with none running or one that can't be reached: this launch goes on, and says so if the
/// data is open already.
pub fn show_running(folder: &Path) -> bool {
    let ask = || -> io::Result<bool> {
        let found = std::fs::read_to_string(folder.join(FILE))?;
        let (port, token) = found.split_once(' ').ok_or(io::ErrorKind::InvalidData)?;
        let port: u16 = port.parse().map_err(|_| io::ErrorKind::InvalidData)?;
        let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), WITHIN)?;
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
                // quitting: the launch, unanswered, goes on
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

    use async_compat::Compat;
    use futures::channel::mpsc::unbounded;
    use futures::StreamExt;

    use super::super::{open, Home};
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

    #[test]
    fn a_launch_that_cant_reach_the_running_hush_says_it_runs() {
        let folder = folder("open");
        let home = Home {
            folder: folder.clone(),
            key: || Ok("ab".repeat(32)),
            forget_key: || Ok(()),
        };
        let (events, _) = unbounded();
        let (running, _) = open(&home, events.clone()).unwrap();
        let again = open(&home, events).map(drop);
        assert_eq!(again, Err("Hush is already running.".into()));
        futures::executor::block_on(Compat::new(running.stop()));
        drop::<Arc<_>>(running);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// In a real (headless) window over the made-up chats.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use async_compat::Compat;
    use gpui_kit::{gpui, AnyWindowHandle, AppContext as _, Entity, TestAppContext, VisualTestContext, WindowOptions};
    use sig_core::Client;

    use super::super::{Core, Hush};
    use crate::demo::ANA;
    use crate::Demo;

    struct Quiet;

    impl sig_core::EventListener for Quiet {
        fn on_event(&self, _: sig_core::CoreEvent) {}
    }

    fn reopen(dir: &Path) -> Arc<Client> {
        Client::open(dir.to_str().unwrap().into(), "ab".repeat(32), Arc::new(Quiet)).unwrap()
    }

    /// The demo's chat (Family) kept running by `start`, its composer focused.
    fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Hush>) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens");
            super::start(window, cx);
            (window, hush)
        });
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| app.composer.update(cx, |c, cx| c.focus(window, cx)))
            })
            .unwrap();
        cx.run_until_parked();
        (window, hush)
    }

    /// The app's core, over a folder of its own with Ana's draft from the last launch, once its
    /// drafts are read: that folder, and the core.
    fn with_core(name: &str, hush: &Entity<Hush>, cx: &mut TestAppContext) -> (PathBuf, Arc<Client>) {
        let dir = std::env::temp_dir().join(format!("hush-desktop-running-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let client = reopen(&dir);
        // never dropped: a database still closing as the test binary exits crashes it
        std::mem::forget(client.clone());
        let set = client.set_draft(format!("c:{ANA}"), "for ana".into());
        futures::executor::block_on(Compat::new(set)).unwrap();
        let writer = hush.update(cx, |app, cx| app.load_drafts(client.clone(), cx));
        cx.update(|cx| cx.set_global(Core(client.clone(), writer)));
        // the core answers from its own threads
        cx.executor().allow_parking();
        for _ in 0..500 {
            cx.run_until_parked();
            if hush.read_with(cx, |app, _| app.listed_draft(&format!("c:{ANA}")).is_some()) {
                return (dir, client);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the drafts weren't read in 5 s");
    }

    /// Stops the core and lets it go, so the test's end has none to stop.
    fn stop(client: Arc<Client>, dir: &Path, cx: &mut TestAppContext) {
        futures::executor::block_on(Compat::new(client.stop()));
        cx.update(|cx| cx.remove_global::<Core>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn closing_the_window_keeps_hush_running_once_its_core_is_open(cx: &mut TestAppContext) {
        let (window, hush) = open(cx);
        let close = |cx: &mut TestAppContext| VisualTestContext::from_window(window, cx).simulate_close();
        assert!(close(cx), "no core (it couldn't open): nothing runs, so it closes");

        let (dir, client) = with_core("close", &hush, cx);
        assert!(!close(cx), "out of sight, still running");
        // the tray's Open Hush, a later launch
        VisualTestContext::from_window(window, cx).deactivate_window();
        window
            .update(cx, |_, window, cx| super::show(window, cx))
            .expect("the window is there");
        cx.run_until_parked();
        assert!(hush.read_with(cx, |app, _| app.window_active), "brought up");
        stop(client, &dir, cx);
    }

    #[gpui::test]
    fn quitting_from_the_dock_or_at_logout_keeps_the_draft_and_stops_the_core(cx: &mut TestAppContext) {
        let (window, hush) = open(cx);
        let (dir, client) = with_core("quit", &hush, cx);
        cx.simulate_input(window, "half");
        // GPUI's own quit, not `quit`: its 200 ms run in real time
        cx.executor().set_block_on_ticks(usize::MAX..=usize::MAX);
        cx.quit();
        drop((hush, client));
        // stopped: the data opens again
        let again = reopen(&dir);
        let kept = futures::executor::block_on(Compat::new(again.drafts())).unwrap();
        let ana = format!("c:{ANA}");
        assert_eq!(
            kept,
            HashMap::from([(ana, "for ana".into()), ("g:01".into(), "half".into())])
        );
        drop(again);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
