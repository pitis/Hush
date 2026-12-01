//! Hush for Windows, Linux and macOS: a GPUI window over the core (`sig-core`).

// Windows: no console window with it (at every login, with Open at login). Its stderr, where the
// core logs there, then goes nowhere unless the launcher hands it one (`cargo run`, a redirect): the
// log goes to `hush.log` in the data folder too (`sig_core::logging::keep_in`)
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod clock;
#[cfg(feature = "snapshot")]
mod demo;
mod key;
mod qr;
mod style;
mod text;

use gpui_kit::*;

gpui_kit::actions!(hush, [Quit, Hide, HideOthers, ShowAll]);

#[cfg(target_os = "macos")]
const QUIT_KEY: &str = "cmd-q";
#[cfg(not(target_os = "macos"))]
const QUIT_KEY: &str = "ctrl-q";

fn main() {
    // from the start, not from the core's open (`Client::open` starts it too): what goes wrong
    // before is logged
    sig_core::logging::init();
    #[cfg(feature = "snapshot")]
    if let [_, flag, dir] = std::env::args().collect::<Vec<_>>().as_slice() {
        if flag == "--snapshot" {
            return snapshot(dir.into());
        }
    }
    let folder = app::folder();
    #[cfg(windows)]
    if let Ok(folder) = &folder {
        sig_core::logging::keep_in(folder);
        // each launch's first line in the file, with its version (and the release check's sign that
        // lines reach it)
        let version = option_env!("HUSH_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
        tracing::info!(version, "Hush started");
    }
    // one Hush over the data: a later launch brings the running one's window up instead
    if folder.is_ok_and(|folder| app::running::show_running(&folder)) {
        return;
    }
    // the whole Lucide set: the default one lacks icons used here (the clock, for one)
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        // never on its own as the last window closes (GPUI's default on Windows and Linux):
        // `app::running` decides, then `app::quit`
        .with_quit_mode(QuitMode::Explicit)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            // before any window or notification
            cx.set_app_identity(app::notifications::APP_ID, "Hush");
            cx.on_action(|_: &Quit, cx| app::quit(cx));
            cx.on_action(|_: &Hide, cx| cx.hide());
            cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
            cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
            cx.bind_keys(key_bindings());
            // closed for good only with no core open (`app::running`): nothing runs, so Hush quits
            cx.on_window_closed(|cx, _| app::quit(cx)).detach();
            let mut options = window_options(cx);
            app::layout::restore(&mut options, cx);
            let (window, hush) =
                gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| app::Hush::new(window, cx)))
                    .expect("the window opens");
            // the View menu says whether the sidebar shows
            cx.set_menus(menus(hush.read(cx).sidebar_hidden()));
            app::settings::shortcut(window, hush.downgrade(), cx);
            // after `gpui_kit::init`: on macOS this takes the notification center's delegate from GPUI
            app::notifications::responses(window, hush.downgrade(), cx);
            app::systray::start(window, hush.downgrade(), cx);
            app::network::watch(hush.downgrade(), cx);
            app::running::start(window, hush.downgrade(), cx);
            #[cfg(target_os = "macos")]
            app::contact_photos::start(hush.downgrade(), cx);
            #[cfg(unix)]
            app::quitting::start(cx);
            cx.activate(true);
        });
}

/// Every shortcut the app binds, before the menus are set (which show them).
fn key_bindings() -> Vec<KeyBinding> {
    let mut all = vec![KeyBinding::new(QUIT_KEY, Quit, None)];
    all.extend(app::search::keys());
    all.extend(app::compose::keys());
    all.extend(app::attach::keys());
    all.extend(app::navigate::keys());
    all.extend(app::settings::keys());
    all.extend(app::layout::keys());
    // the Mac app's menus show these; elsewhere the system and the window's buttons do them
    if cfg!(target_os = "macos") {
        all.extend([
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("alt-cmd-h", HideOthers, None),
            KeyBinding::new("cmd-m", app::menus::Minimize, None),
            KeyBinding::new("cmd-w", app::menus::CloseWindow, None),
        ]);
    }
    all
}

/// The Mac app's menu bar (SwiftUI's standard menus and `ChatCommands`): macOS only, the one
/// system with one.
fn menus(sidebar_hidden: bool) -> [Menu; 5] {
    use app::menus::*;
    use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    [
        Menu::new("Hush").items([
            MenuItem::action("About Hush", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", app::settings::OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Hide Hush", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Hush", Quit),
        ]),
        // the focused text field's, offered while one has the keys (Copy always: gpui-kit's root
        // copies selected message text too). macOS adds Emoji & Symbols (⌃⌘Space) to the menu
        // named Edit, as to the Mac app's: the palette types into the focused field
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([app::layout::sidebar_item(sidebar_hidden)]),
        Menu::new("Chats").items(chats_menu()),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
            MenuItem::action("Close Window", CloseWindow),
            MenuItem::separator(),
            MenuItem::action("Core Log", app::core_log::OpenCoreLog),
        ]),
    ]
}

/// The Mac app's Chats menu (`ChatCommands`).
fn chats_menu() -> Vec<MenuItem> {
    use app::navigate::*;
    let jump = (1..=9).map(|n| MenuItem::action(format!("Chat {n}"), JumpToChat(n)));
    vec![
        MenuItem::action("Find Chat…", FindChat),
        MenuItem::action("Search", app::search::Search),
        MenuItem::action("Search in Chat", app::search::SearchInChat),
        MenuItem::separator(),
        MenuItem::action("Previous Chat", PreviousChat),
        MenuItem::action("Next Chat", NextChat),
        MenuItem::action("Previous Unread Chat", PreviousUnreadChat),
        MenuItem::action("Next Unread Chat", NextUnreadChat),
        MenuItem::submenu(Menu::new("Jump to Chat").items(jump)),
        MenuItem::separator(),
        MenuItem::action("Focus Composer", FocusComposer),
        MenuItem::action("Attach Files…", app::attach::AttachFiles),
        MenuItem::action("Close Chat", CloseChat),
    ]
}

fn window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1000.), px(720.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Hush".into()),
            // macOS: the window buttons sit in the sidebar, as in the Mac app's split view
            appears_transparent: cfg!(target_os = "macos"),
            traffic_light_position: Some(point(px(22.), px(22.))),
        }),
        window_min_size: Some(size(px(820.), px(520.))),
        // Linux: ties the window to the launcher entry named `APP_ID` (the one with the unread count)
        app_id: Some(app::notifications::APP_ID.into()),
        ..Default::default()
    }
}

/// The screens `--snapshot` renders.
#[cfg(feature = "snapshot")]
#[derive(Clone, Copy)]
pub enum Demo {
    Link,
    Empty,
    Chat,
    /// The chat, with the New Group dialog over it.
    NewGroup,
    /// The chat, replying to a message whose buttons and reaction picker show.
    Reply,
    /// The chat with the keys in its timeline, Ana's long message selected.
    Selected,
    /// That message's menu opened from the keys.
    SelectedMenu,
    /// A chat's pictures, recordings and files, and files waiting to be sent.
    Files,
    /// That chat, our photo's right-click menu open: its file's items, then its message's.
    FileMenu,
    /// The chat, writing a styled message with a mention, the mention picker open.
    Compose,
    /// Every chat searched.
    Search,
    /// The open chat searched, its newest match opened.
    SearchInChat,
    /// The chat scrolled back: an older page loading, a message come in unseen.
    History,
    /// The chat with a received link preview and a group's invite link, writing a link with its
    /// preview above the composer.
    LinkPreview,
    /// A chat with disappearing messages on, and events of each kind among its messages.
    Events,
    /// That chat in its colour, on its wallpaper, the picker open.
    ChatStyle,
    /// That picker, its first swatch reached with Tab: its focus ring.
    Focused,
    /// Our safety number with Ana over that chat.
    SafetyNumber,
    /// Ana's chat (as in `Events`), its Chat Options menu open, her number, username and the note
    /// written about her on the phone at its foot.
    ChatOptions,
    /// The chat, a row's right-click menu open.
    ChatMenu,
    /// A message request open: its answers in place of the composer.
    Request,
    /// That request, its message's menu opened from the keys: only Copy.
    RequestMenu,
    /// The archived chats listed.
    Archive,
    /// The Family group's info, as an admin sees it.
    GroupInfo,
    /// Its name and description being edited.
    EditGroup,
    /// Members being added to it.
    AddMembers,
    /// Settings over the chat, with our made-up profile.
    Settings,
    /// Removed on the phone: Link Again.
    Unlinked,
    /// The Family group's polls and view-once media.
    Polls,
    /// A view-once photo shown over that chat.
    ViewOnce,
    /// The chat with someone typing in it, and in another chat.
    Typing,
    /// Back Up's dialog over Settings, its passphrase in the first field only.
    BackUp,
    /// The link screen after a restore.
    Restored,
    /// The chat with stickers received, sent and still to download.
    Stickers,
    /// The sticker picker open over it.
    StickerPicker,
    /// The stories window over the chats, this many stories on from the first.
    Stories(usize),
    /// Ana's chat with replies and reactions to stories, one whose story went.
    StoryReplies,
    /// The Core Log over the chat, with this many errors.
    CoreLog(usize),
    /// About Hush over the chat.
    About,
    /// The chat with the sidebar hidden.
    SidebarHidden,
    /// The chat with the sidebar dragged to its widest.
    SidebarWidest,
    /// The chat under the title bar Hush draws on GNOME (Wayland).
    TitleBar,
    /// A call with Ana over her chat: ringing here, ringing there, two minutes in, or over.
    Call(sig_core::CallPhase),
    /// The Family group's call: in it (`true`), or going without us, its Join banner showing.
    GroupCall(bool),
    /// The Family group's call ringing us.
    GroupRing,
}

/// `hush --snapshot <folder>`: renders made-up screens, light and dark, to PNGs there and quits,
/// to check the UI where the screen can't be captured:
/// `cargo run -p hush-desktop --features snapshot -- --snapshot <folder>`.
#[cfg(feature = "snapshot")]
fn snapshot(dir: std::path::PathBuf) {
    use gpui_kit::component::{Theme, ThemeMode};
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let shots = [
                ("link", Demo::Link),
                ("empty", Demo::Empty),
                ("chat", Demo::Chat),
                ("new-group", Demo::NewGroup),
                ("reply", Demo::Reply),
                ("selected", Demo::Selected),
                ("selected-menu", Demo::SelectedMenu),
                ("files", Demo::Files),
                ("file-menu", Demo::FileMenu),
                ("compose", Demo::Compose),
                ("search", Demo::Search),
                ("search-in-chat", Demo::SearchInChat),
                ("history", Demo::History),
                ("link-preview", Demo::LinkPreview),
                ("events", Demo::Events),
                ("chat-style", Demo::ChatStyle),
                ("focused", Demo::Focused),
                ("safety-number", Demo::SafetyNumber),
                ("chat-options", Demo::ChatOptions),
                ("chat-menu", Demo::ChatMenu),
                ("request", Demo::Request),
                ("request-menu", Demo::RequestMenu),
                ("archive", Demo::Archive),
                ("group-info", Demo::GroupInfo),
                ("edit-group", Demo::EditGroup),
                ("add-members", Demo::AddMembers),
                ("settings", Demo::Settings),
                ("unlinked", Demo::Unlinked),
                ("polls", Demo::Polls),
                ("view-once", Demo::ViewOnce),
                ("typing", Demo::Typing),
                ("back-up", Demo::BackUp),
                ("restored", Demo::Restored),
                ("stickers", Demo::Stickers),
                ("sticker-picker", Demo::StickerPicker),
                ("stories", Demo::Stories(0)),
                ("story-text", Demo::Stories(1)),
                ("story-photo", Demo::Stories(2)),
                ("story-group", Demo::Stories(3)),
                ("story-video", Demo::Stories(4)),
                ("story-replies", Demo::StoryReplies),
                ("core-log", Demo::CoreLog(3)),
                ("core-log-empty", Demo::CoreLog(0)),
                ("about", Demo::About),
                ("sidebar-hidden", Demo::SidebarHidden),
                ("sidebar-widest", Demo::SidebarWidest),
                ("title-bar", Demo::TitleBar),
                ("call-incoming", Demo::Call(sig_core::CallPhase::Incoming)),
                ("call-ringing", Demo::Call(sig_core::CallPhase::Ringing)),
                ("call-connected", Demo::Call(sig_core::CallPhase::Connected)),
                ("call-ended", Demo::Call(sig_core::CallPhase::Ended)),
                ("group-call", Demo::GroupCall(true)),
                ("group-call-banner", Demo::GroupCall(false)),
                ("group-ring", Demo::GroupRing),
            ];
            cx.spawn(async move |cx| {
                for (mode, theme) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
                    for (name, screen) in shots {
                        cx.update(|cx| Theme::change(theme, None, cx));
                        let opened = cx.update(|cx| {
                            let options = WindowOptions {
                                show: false,
                                focus: false,
                                ..window_options(cx)
                            };
                            gpui_kit::open_window(options, cx, |window, cx| {
                                cx.new(|cx| app::Hush::demo(screen, window, cx))
                            })
                        });
                        let Ok((window, _)) = opened else { continue };
                        // layout settles over a few frames (the timeline measures its rows)
                        for frame in 0..4 {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(150))
                                .await;
                            let _ = window.update(cx, |_, window, cx| {
                                match screen {
                                    Demo::ChatMenu if frame == 1 => right_click(ana_row(), window, cx),
                                    // our photo, the newest message, above the files waiting
                                    Demo::FileMenu if frame == 1 => right_click(point(px(800.), px(460.)), window, cx),
                                    // the toolbar's ⓘ, at the window's top right
                                    Demo::ChatOptions if frame == 1 => {
                                        click(point(px(974.), px(26.)), MouseButton::Left, window, cx)
                                    }
                                    // from the open picker past Use Default
                                    Demo::Focused if frame == 1 => {
                                        for _ in 0..2 {
                                            window.dispatch_keystroke(Keystroke::parse("tab").unwrap(), cx);
                                        }
                                    }
                                    _ => {}
                                }
                                window.refresh();
                                let _ = window.draw(cx);
                            });
                        }
                        let path = dir.join(format!("{name}-{mode}.png"));
                        match window.update(cx, |_, window, _| window.render_to_image()) {
                            Ok(Ok(image)) => eprintln!("{}: {:?}", path.display(), image.save(&path)),
                            Ok(Err(e)) => eprintln!("{}: {e}", path.display()),
                            Err(e) => eprintln!("{}: {e}", path.display()),
                        }
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}

/// Ana's row in the demo's chat list, under the search field, the pinned Family and the Chats
/// title, and on macOS the window buttons' strip.
#[cfg(feature = "snapshot")]
pub fn ana_row() -> Point<Pixels> {
    point(px(120.), px(if cfg!(target_os = "macos") { 238. } else { 194. }))
}

/// A right-click at `at` (after a frame has laid the window out).
#[cfg(feature = "snapshot")]
fn right_click(at: Point<Pixels>, window: &mut Window, cx: &mut App) {
    click(at, MouseButton::Right, window, cx);
}

/// A click of `button` at `at` (after a frame has laid the window out).
#[cfg(feature = "snapshot")]
fn click(at: Point<Pixels>, button: MouseButton, window: &mut Window, cx: &mut App) {
    let modifiers = Modifiers::default();
    let events = [
        PlatformInput::MouseMove(MouseMoveEvent {
            position: at,
            pressed_button: None,
            modifiers,
        }),
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: at,
            modifiers,
            click_count: 1,
            first_mouse: false,
        }),
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position: at,
            modifiers,
            click_count: 1,
        }),
    ];
    for event in events {
        window.dispatch_event(event, cx);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_shortcut_parses() {
        // `KeyBinding::new` panics on a keystroke it can't read (`secondary-`, a typo): at launch
        assert!(!super::key_bindings().is_empty());
    }
}
