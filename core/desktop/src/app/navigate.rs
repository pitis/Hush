//! Moving between chats from the keyboard: the Mac app's Chats menu (`HushApp.swift`'s
//! `ChatCommands` and `ChatList.neighbor`), after Desktop's shortcuts.

use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::Conversation;

use super::attach::AttachFiles;
use super::search::{Search, SearchInChat};
use super::Hush;

actions!(
    hush,
    [
        FindChat,
        PreviousChat,
        NextChat,
        PreviousUnreadChat,
        NextUnreadChat,
        FocusComposer,
        CloseChat
    ]
);

/// ⌘1–⌘9: the chat at that place in the list.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = hush, no_json)]
pub struct JumpToChat(pub usize);

/// ⌘K, ⌥↑ ⌥↓, ⌥⇧↑ ⌥⇧↓, ⌘1–⌘9, ⇧⌘T and ⇧⌘C; Ctrl for ⌘ off macOS, Alt is ⌥.
pub fn keys() -> Vec<KeyBinding> {
    // not `secondary-`: `KeyBinding::new` doesn't know the system and panics on it
    let (find, composer, close, numbers) = if cfg!(target_os = "macos") {
        (
            "cmd-k",
            "cmd-shift-t",
            "cmd-shift-c",
            [
                "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
            ],
        )
    } else {
        (
            "ctrl-k",
            "ctrl-shift-t",
            "ctrl-shift-c",
            [
                "ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8", "ctrl-9",
            ],
        )
    };
    let mut keys = vec![
        KeyBinding::new(find, FindChat, None),
        KeyBinding::new("alt-up", PreviousChat, None),
        KeyBinding::new("alt-down", NextChat, None),
        KeyBinding::new("alt-shift-up", PreviousUnreadChat, None),
        KeyBinding::new("alt-shift-down", NextUnreadChat, None),
        // over the text fields' own on Linux (another cursor)
        KeyBinding::new("alt-shift-up", PreviousUnreadChat, Some("Input")),
        KeyBinding::new("alt-shift-down", NextUnreadChat, Some("Input")),
        KeyBinding::new(composer, FocusComposer, None),
        KeyBinding::new(close, CloseChat, None),
    ];
    let jump = numbers
        .into_iter()
        .zip(1..)
        .map(|(key, n)| KeyBinding::new(key, JumpToChat(n), None));
    keys.extend(jump);
    keys
}

impl Hush {
    /// What `keys` and the Chats menu do, on the window's root while they can act (the Mac app's
    /// `ChatCommands` rules, and not under the history transfer's screen, which the Mac's ignore):
    /// a menu item greys and its keys do nothing when no element on the focused one's way handles
    /// its action. The chat-switching ones land in the composer, as in Desktop.
    pub(super) fn chats_actions(&self, root: Div, cx: &mut Context<Self>) -> Div {
        let can = self.can_search();
        let open = can && self.selected.is_some();
        root.when(can, |root| {
            root.on_action(cx.listener(|app, _: &FindChat, window, cx| app.focus_search(window, cx)))
                .on_action(cx.listener(|app, _: &Search, window, cx| app.focus_search(window, cx)))
                .on_action(cx.listener(|app, _: &PreviousChat, window, cx| app.step_chat(true, false, window, cx)))
                .on_action(cx.listener(|app, _: &NextChat, window, cx| app.step_chat(false, false, window, cx)))
                .on_action(cx.listener(|app, _: &PreviousUnreadChat, window, cx| app.step_chat(true, true, window, cx)))
                .on_action(cx.listener(|app, _: &NextUnreadChat, window, cx| app.step_chat(false, true, window, cx)))
                .on_action(cx.listener(|app, n: &JumpToChat, window, cx| app.jump_to_chat(n.0, window, cx)))
        })
        .when(open, |root| {
            root.on_action(cx.listener(|app, _: &SearchInChat, window, cx| app.search_in_chat(window, cx)))
                .on_action(cx.listener(|app, _: &FocusComposer, window, cx| app.focus_composer(window, cx)))
                .on_action(cx.listener(|app, _: &CloseChat, window, cx| app.close_chat(window, cx)))
        })
        // not in a message request, nor while editing
        .when(can && self.can_attach(), |root| {
            root.on_action(cx.listener(|app, _: &AttachFiles, window, cx| app.choose_files(window, cx)))
        })
    }
}

/// `f` on the app for each `A`, wherever the keys are, and always offered by the menus.
pub(super) fn on<A: Action + Clone>(
    window: AnyWindowHandle,
    hush: &WeakEntity<Hush>,
    cx: &mut App,
    f: fn(&mut Hush, &A, &mut Window, &mut Context<Hush>),
) {
    let hush = hush.clone();
    cx.on_action(move |action: &A, cx| {
        let (hush, action) = (hush.clone(), action.clone());
        // once the dispatch is over: it holds the window, which can't be updated inside it
        cx.defer(move |cx| {
            let done = window.update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| f(app, &action, window, cx))
            });
            if let Err(e) = done.and_then(|r| r) {
                tracing::warn!(error = %e, "a shortcut found no window");
            }
        });
    });
}

impl Hush {
    /// ⌥↑/⌥↓, or ⌥⇧ for unread chats: the chat above or below the open one in the list.
    fn step_chat(&mut self, up: bool, unread_only: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_search() {
            let next = neighbor(&self.listed(), self.selected.as_deref(), up, unread_only);
            self.open_listed(next, window, cx);
        }
    }

    /// ⌘1–⌘9: the chat at place `n` in the list.
    fn jump_to_chat(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_search() {
            let found = n
                .checked_sub(1)
                .and_then(|i| self.listed().get(i).map(|c| c.id.clone()));
            self.open_listed(found, window, cx);
        }
    }

    /// Opens a listed chat, shown in the list, or stays in the open one: either way the keys go to
    /// its composer.
    fn open_listed(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        match id {
            Some(id) => {
                self.reveal_chat(&id);
                self.select(id, window, cx);
            }
            None => self.focus_composer(window, cx),
        }
    }

    /// ⇧⌘T: the open chat's composer gets the keys.
    fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_search() && self.selected.is_some() {
            self.composer.update(cx, |c, cx| c.focus(window, cx));
        }
    }

    /// ⇧⌘C: no chat is open; what was typed in it stays as its draft.
    fn close_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_search() && self.selected.is_some() {
            self.switch(None, window, cx);
        }
    }

    /// ↑ or ↓ in the search field, but for stepping through messages found: the chat above or
    /// below opens, and the keys stay in the field (`SidebarView.moveInSearch`).
    pub(super) fn step_listed(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if let Some(id) = neighbor(&self.listed(), self.selected.as_deref(), up, false) {
            self.reveal_chat(&id);
            self.select(id, window, cx);
            self.focus_search(window, cx);
        }
    }

    /// Scrolls the chat list to the row of `id`, which keys can open out of view.
    fn reveal_chat(&self, id: &str) {
        let shown = self.listed();
        let Some(ix) = shown.iter().position(|c| c.id == id) else {
            return;
        };
        // the titles above it: "Chats" while searching, "Archived" in the archive; else "Pinned",
        // and "Chats" after those
        let archive = self.in_archive();
        let pinned = self.query.is_empty() && !archive && shown.iter().any(|c| c.pinned_order.is_some());
        let titles = match () {
            _ if !self.query.is_empty() || archive => 1,
            _ if pinned && shown[ix].pinned_order.is_none() => 2,
            _ if pinned => 1,
            _ => 0,
        };
        self.find.scroll.scroll_to_item(ix + titles);
    }
}

/// The chat above (`up`) or below `selected`, as Desktop's ⌥↑/⌥↓: round the ends of the list;
/// with `unread_only` (⌥⇧↑/⌥⇧↓) the nearest unread chat that way, not round. With none open,
/// the last or the first (`ChatList.neighbor`).
fn neighbor(list: &[&Conversation], selected: Option<&str>, up: bool, unread_only: bool) -> Option<String> {
    let unread = |c: &&&Conversation| c.unread_count > 0 || c.marked_unread;
    let at = selected.and_then(|id| list.iter().position(|c| c.id == id));
    let found = match at {
        None if unread_only && up => list.iter().rev().find(unread),
        None if unread_only => list.iter().find(unread),
        None if up => list.last(),
        None => list.first(),
        Some(i) if unread_only && up => list[..i].iter().rev().find(unread),
        Some(i) if unread_only => list[i + 1..].iter().find(unread),
        Some(i) if up => list.get(i.checked_sub(1).unwrap_or(list.len() - 1)),
        Some(i) => list.get(i + 1).or(list.first()),
    };
    found.map(|c| c.id.clone())
}

#[cfg(test)]
mod tests {
    use super::super::tests::chat;
    use super::neighbor;
    use sig_core::projection::Conversation;

    #[test]
    fn next_and_previous_go_round_but_unread_ones_stop_at_the_ends() {
        let unread = |id: &str, n: u32| Conversation {
            unread_count: n,
            ..chat(id, "")
        };
        let chats = [chat("c:1", ""), unread("c:2", 3), chat("c:3", ""), unread("c:4", 1)];
        let list: Vec<&Conversation> = chats.iter().collect();
        let go = |from: Option<&str>, up: bool, unread: bool| neighbor(&list, from, up, unread);
        assert_eq!(go(Some("c:1"), false, false).as_deref(), Some("c:2"));
        assert_eq!(go(Some("c:4"), false, false).as_deref(), Some("c:1"));
        assert_eq!(go(Some("c:1"), true, false).as_deref(), Some("c:4"));
        assert_eq!(go(None, false, false).as_deref(), Some("c:1"));
        assert_eq!(go(None, true, false).as_deref(), Some("c:4"));
        assert_eq!(go(Some("c:1"), false, true).as_deref(), Some("c:2"));
        assert_eq!(go(Some("c:2"), false, true).as_deref(), Some("c:4"));
        assert_eq!(go(Some("c:4"), false, true), None);
        assert_eq!(go(Some("c:4"), true, true).as_deref(), Some("c:2"));
        assert_eq!(go(Some("c:2"), true, true), None);
        assert_eq!(go(None, true, true).as_deref(), Some("c:4"));
        // the open chat isn't listed (a search that doesn't match it): as if none were open
        assert_eq!(go(Some("g:x"), false, false).as_deref(), Some("c:1"));
        assert_eq!(neighbor(&[], None, false, false), None);
    }

    #[test]
    fn a_chat_marked_unread_counts_as_unread() {
        let marked = Conversation {
            marked_unread: true,
            ..chat("c:u", "")
        };
        let chats = [chat("c:a", ""), marked];
        let list: Vec<&Conversation> = chats.iter().collect();
        assert_eq!(neighbor(&list, Some("c:a"), false, true).as_deref(), Some("c:u"));
    }
}

/// The shortcuts in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use gpui_kit::WindowOptions;
    use gpui_kit::{
        gpui, Action, AnyWindowHandle, App, AppContext as _, Entity, FocusHandle, Focusable as _, TestAppContext,
    };
    use sig_core::HistoryStage;

    use super::super::attach::AttachFiles;
    use super::super::core_log::OpenCoreLog;
    use super::super::menus::{CloseWindow, Sheet};
    use super::super::search::{Search, SearchInChat};
    use super::super::{DialogKind, Hush, Outcome, Screen};
    use super::{
        CloseChat, FindChat, FocusComposer, JumpToChat, NextChat, NextUnreadChat, PreviousChat, PreviousUnreadChat,
    };
    use crate::demo::{BOGDAN, STRANGER};
    use crate::Demo;

    fn open(screen: Demo, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Hush>) {
        let opened = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(screen, window, cx))
            })
            .expect("the window opens");
            (window, hush)
        });
        cx.run_until_parked();
        opened
    }

    fn open_chat(hush: &Entity<Hush>, cx: &mut TestAppContext) -> Option<String> {
        hush.read_with(cx, |app, _| app.selected.clone())
    }

    fn focused(
        window: AnyWindowHandle,
        hush: &Entity<Hush>,
        field: fn(&Hush, &App) -> FocusHandle,
        cx: &mut TestAppContext,
    ) -> bool {
        window
            .update(cx, |_, window, cx| field(hush.read(cx), cx).is_focused(window))
            .expect("the window is open")
    }

    fn composer(app: &Hush, cx: &App) -> FocusHandle {
        app.composer.focus_handle(cx)
    }

    fn search(app: &Hush, cx: &App) -> FocusHandle {
        app.search.focus_handle(cx)
    }

    #[gpui::test]
    fn the_arrows_with_alt_move_through_the_chats_into_their_composer(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        let ana = format!("c:{}", "11111111-1111-4111-8111-111111111111");
        // the list: Family (pinned, unread), Ana, Bogdan, Note to Self, Book club (unread), a request
        cx.simulate_keystrokes(window, "alt-down");
        assert_eq!(open_chat(&hush, cx), Some(ana.clone()));
        assert!(focused(window, &hush, composer, cx));
        cx.simulate_keystrokes(window, "alt-up alt-up");
        assert_eq!(
            open_chat(&hush, cx).as_deref(),
            Some("c:33333333-3333-4333-8333-333333333333")
        );

        // unread ones: from Ana down to Book club, then none further
        cx.dispatch_action(window, NextChat);
        cx.simulate_keystrokes(window, "alt-down");
        assert_eq!(open_chat(&hush, cx), Some(ana));
        cx.simulate_keystrokes(window, "alt-shift-down");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:02"));
        cx.simulate_keystrokes(window, "alt-shift-down");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:02"));
        cx.simulate_keystrokes(window, "alt-shift-up");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:01"));
    }

    #[gpui::test]
    fn command_and_a_number_opens_the_chat_at_that_place(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| app.search.update(cx, |s, cx| s.focus(window, cx)))
            })
            .unwrap();
        cx.simulate_keystrokes(window, "secondary-3");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{BOGDAN}")));
        assert!(focused(window, &hush, composer, cx), "from the search field");
        // only six chats are listed
        cx.simulate_keystrokes(window, "secondary-9");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{BOGDAN}")));
    }

    #[gpui::test]
    fn find_chat_focus_composer_and_close_chat(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        cx.simulate_keystrokes(window, "secondary-k");
        assert!(focused(window, &hush, search, cx), "⌘K");
        cx.simulate_keystrokes(window, "secondary-shift-t");
        assert!(focused(window, &hush, composer, cx), "⇧⌘T");

        // what was typed stays as the chat's draft
        cx.simulate_input(window, "half-written");
        cx.simulate_keystrokes(window, "secondary-shift-c");
        assert_eq!(open_chat(&hush, cx), None);
        let draft = hush.read_with(cx, |app, _| app.drafts.get("g:01").cloned());
        assert_eq!(draft.as_deref(), Some("half-written"));
        // nothing to focus or close now
        cx.simulate_keystrokes(window, "secondary-shift-t secondary-shift-c");
        assert!(!focused(window, &hush, composer, cx));
        assert_eq!(open_chat(&hush, cx), None);
    }

    #[gpui::test]
    fn the_shortcuts_wait_for_the_dialog(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::NewGroup, cx);
        cx.simulate_keystrokes(window, "alt-down secondary-2 secondary-shift-c");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:01"));
    }

    #[gpui::test]
    fn a_chat_opened_from_a_notification_under_a_dialog_or_settings_leaves_them_the_keys(cx: &mut TestAppContext) {
        let ana = format!("c:{}", crate::demo::ANA);
        // the Core Log over Settings stays for the chat open and goes for another, giving Settings
        // its keys back; Back Up over Settings keeps them: Esc closes what's on top, one at a time
        let over = [
            ("New Group", Demo::NewGroup, None, "escape"),
            ("Settings", Demo::Settings, None, "escape"),
            (
                "the Core Log over Settings",
                Demo::Settings,
                Some(Sheet::CoreLog),
                "escape escape",
            ),
            ("Back Up over Settings", Demo::BackUp, None, "escape escape"),
        ];
        // the chat open, and another
        for chat in ["g:01".to_string(), ana.clone()] {
            for (name, screen, sheet, escape) in over {
                let (window, hush) = open(screen, cx);
                act(window, &hush, cx, |app, window, cx| {
                    if let Some(sheet) = sheet {
                        app.show_sheet(sheet, window, cx);
                    }
                    app.select(chat.clone(), window, cx)
                });
                let case = format!("{chat} under {name}");
                assert_eq!(open_chat(&hush, cx), Some(chat.clone()), "{case}");
                // what's typed doesn't reach the chat's composer behind, and Esc closes what's over it
                cx.simulate_input(window, "x");
                cx.simulate_keystrokes(window, escape);
                let typed = hush.read_with(cx, |app, cx| app.composer.read(cx).value().to_string());
                assert_eq!(typed, "", "{case}");
                assert!(hush.read_with(cx, |app, _| app.can_search()), "{case} closes");
            }
        }

        // a dialog's own chat (a group made, someone found): the dialog goes first, so the chat has
        // the keys
        let (window, hush) = open(Demo::NewGroup, cx);
        act(window, &hush, cx, |app, window, cx| {
            app.dialog_done(String::new(), Outcome::Open(ana.clone()), window, cx)
        });
        assert_eq!(open_chat(&hush, cx), Some(ana));
        assert!(focused(window, &hush, composer, cx));
    }

    #[gpui::test]
    fn the_arrows_in_the_search_field_move_through_the_chats_found(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        cx.simulate_keystrokes(window, "secondary-k");
        // Bogdan, Book club and the archived Book swap; the open Family isn't one of them
        cx.simulate_input(window, "bo");
        cx.simulate_keystrokes(window, "down");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{BOGDAN}")));
        cx.simulate_keystrokes(window, "down down");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:03"));
        cx.simulate_keystrokes(window, "down");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{BOGDAN}")), "round the end");
        cx.simulate_keystrokes(window, "up");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:03"));
        // the search goes on
        assert!(focused(window, &hush, search, cx));
        assert_eq!(hush.read_with(cx, |app, _| app.query.clone()), "bo");
    }

    /// Whether the menu bar offers `action`: macOS asks GPUI this of each item as its menu opens.
    fn offered(action: &dyn Action, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| cx.is_action_available(action))
    }

    fn act(
        window: AnyWindowHandle,
        hush: &Entity<Hush>,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Hush, &mut gpui_kit::Window, &mut gpui_kit::Context<Hush>),
    ) {
        window
            .update(cx, |_, window, cx| hush.update(cx, |app, cx| f(app, window, cx)))
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_chats_menu_offers_only_what_can_act(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        // the window the menus ask about
        window.update(cx, |_, window, _| window.activate_window()).unwrap();
        let in_chat: [&dyn Action; 4] = [&SearchInChat, &FocusComposer, &AttachFiles, &CloseChat];
        let anywhere: [&dyn Action; 5] = [&FindChat, &Search, &NextChat, &PreviousUnreadChat, &JumpToChat(1)];
        // the Family group open, no field focused yet (Hush's root has the keys)
        for action in in_chat.iter().chain(&anywhere) {
            assert!(offered(*action, cx), "{}", action.name());
        }
        // an edit changes the text only
        act(window, &hush, cx, |app, window, cx| {
            let ours = app.messages.iter().rev().find(|m| m.is_outgoing && !m.deleted).cloned();
            app.start_editing(&ours.expect("one of ours"), window, cx);
        });
        assert!(!offered(&AttachFiles, cx), "while editing");
        assert!(offered(&SearchInChat, cx));

        // a message request is answered before anything is sent; its composer goes, and Hush's
        // root takes the keys
        cx.simulate_keystrokes(window, "secondary-6");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{STRANGER}")));
        assert!(!offered(&AttachFiles, cx), "in a request");
        assert!(offered(&CloseChat, cx));

        // no chat open: what needs one is off, and the keys still do the rest
        cx.simulate_keystrokes(window, "secondary-shift-c");
        for action in in_chat {
            assert!(!offered(action, cx), "{}", action.name());
        }
        for action in anywhere {
            assert!(offered(action, cx), "{}", action.name());
        }
        cx.simulate_keystrokes(window, "secondary-2");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{}", crate::demo::ANA)));
        assert!(focused(window, &hush, composer, cx));

        // the whole menu waits for a dialog over the chats, and for the chats
        act(window, &hush, cx, |app, window, cx| {
            app.open_dialog(DialogKind::Username, window, cx)
        });
        for action in in_chat.iter().chain(&anywhere) {
            assert!(!offered(*action, cx), "{} under a dialog", action.name());
        }
        assert!(
            offered(&OpenCoreLog, cx) && offered(&CloseWindow, cx),
            "the Window menu's stay"
        );
        // Esc leaves no field with the keys: Hush's root takes them, each time
        cx.simulate_keystrokes(window, "escape alt-down");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{BOGDAN}")));
        act(window, &hush, cx, |app, window, cx| {
            app.open_dialog(DialogKind::Username, window, cx)
        });
        cx.simulate_keystrokes(window, "escape secondary-k");
        assert!(focused(window, &hush, search, cx));

        act(window, &hush, cx, |app, window, cx| {
            app.dialog = None;
            app.screen = Screen::Link { url: None };
            window.blur(cx);
            cx.notify();
        });
        for action in in_chat.iter().chain(&anywhere) {
            assert!(!offered(*action, cx), "{} while linking", action.name());
        }
        assert!(
            offered(&OpenCoreLog, cx) && offered(&CloseWindow, cx),
            "the Window menu's stay"
        );
    }

    /// The history transfer's screen over the chats, or not.
    fn transfer(window: AnyWindowHandle, hush: &Entity<Hush>, on: bool, cx: &mut TestAppContext) {
        act(window, hush, cx, |app, _, cx| {
            app.history = on.then_some((HistoryStage::Waiting, 0, 0));
            cx.notify();
        })
    }

    #[gpui::test]
    fn the_chats_menu_and_its_keys_wait_for_the_history_transfer(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        window.update(cx, |_, window, _| window.activate_window()).unwrap();
        transfer(window, &hush, true, cx);
        let menu: [&dyn Action; 11] = [
            &FindChat,
            &Search,
            &SearchInChat,
            &PreviousChat,
            &NextChat,
            &PreviousUnreadChat,
            &NextUnreadChat,
            &JumpToChat(1),
            &FocusComposer,
            &AttachFiles,
            &CloseChat,
        ];
        for action in menu {
            assert!(!offered(action, cx), "{} under the transfer", action.name());
        }
        assert!(
            offered(&OpenCoreLog, cx) && offered(&CloseWindow, cx),
            "the Window menu's stay"
        );
        // the keys change no chat behind it, and give no field there the keys, nor does Tab
        cx.simulate_keystrokes(window, "alt-down alt-shift-down secondary-2 secondary-shift-c");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:01"));
        for keys in [
            "secondary-k",
            "secondary-f",
            "secondary-shift-f",
            "secondary-shift-t",
            "tab",
            "tab",
            "shift-tab",
        ] {
            cx.simulate_keystrokes(window, keys);
            assert!(!focused(window, &hush, search, cx), "{keys}");
            assert!(!focused(window, &hush, composer, cx), "{keys}");
        }

        // the transfer over, they act again
        transfer(window, &hush, false, cx);
        for action in menu {
            assert!(offered(action, cx), "{} after the transfer", action.name());
        }
        cx.simulate_keystrokes(window, "alt-down");
        assert_eq!(open_chat(&hush, cx), Some(format!("c:{}", crate::demo::ANA)));
    }

    #[gpui::test]
    fn the_history_transfer_takes_the_keys_from_the_chats_behind_it(cx: &mut TestAppContext) {
        // the search field had them as it showed: its arrows open no chat behind it
        let (window, hush) = open(Demo::Chat, cx);
        act(window, &hush, cx, |app, window, cx| {
            app.search.update(cx, |s, cx| s.focus(window, cx))
        });
        transfer(window, &hush, true, cx);
        cx.simulate_keystrokes(window, "down");
        assert_eq!(open_chat(&hush, cx).as_deref(), Some("g:01"));
        assert!(!focused(window, &hush, search, cx));

        // the composer had them: what's typed doesn't reach it
        let (window, hush) = open(Demo::Chat, cx);
        act(window, &hush, cx, |app, window, cx| {
            app.composer.update(cx, |c, cx| c.focus(window, cx))
        });
        transfer(window, &hush, true, cx);
        cx.simulate_input(window, "x");
        let typed = hush.read_with(cx, |app, cx| app.composer.read(cx).value().to_string());
        assert_eq!(typed, "");

        // a chat opened under it (from a notification) doesn't give its composer them either
        act(window, &hush, cx, |app, window, cx| {
            app.select(format!("c:{}", crate::demo::ANA), window, cx)
        });
        assert!(!focused(window, &hush, composer, cx));
    }
}
