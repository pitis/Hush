//! The open chat's options (the Mac app's Chat Options menu, `ConversationChrome`): a direct
//! chat's disappearing-message timer (a group's is in Group Info), its colour and wallpaper
//! (`ChatStylePicker`, this computer's only), Search in Chat, a group's info, a contact's safety
//! number, and what's known of them: their phone number and username (not the Mac app's) and the
//! note written about them on the phone.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::{ChatColor, Conversation, ConversationKind};
use sig_core::GroupChange;

use super::actions::view::Trigger;
use super::search::SearchInChat;
use super::view::{icon, pressable};
use super::Hush;
use crate::style::{self, Palette};
use crate::text;

/// The timers offered, as in Desktop (seconds; 0: off; `Placeholder.timerChoices`).
const TIMERS: [u32; 8] = [0, 30, 300, 3_600, 28_800, 86_400, 604_800, 2_419_200];

#[derive(Default)]
pub(super) struct Options {
    /// The colour and wallpaper picker is open, over the chat open then (its `generation`).
    styling: Option<u64>,
}

/// Sets one of a chat's styles (None: the default).
type SetStyle = fn(&mut Hush, String, Option<ChatColor>, &mut Context<Hush>);

impl Hush {
    /// The Chat Options menu (ⓘ), at the toolbar's right, and the colour and wallpaper picker,
    /// which shows under it.
    pub(super) fn render_options(&self, c: &Conversation, p: Palette, cx: &mut Context<Self>) -> Div {
        let this = cx.entity().downgrade();
        let (id, current, timer) = (c.id.clone(), c.expire_timer, can_set_timer(c));
        let group = c.kind == ConversationKind::Group;
        let me = self.own_aci.as_deref();
        let known = about(c, me);
        let safety = contact_aci(c, me).map(|aci| (aci.to_owned(), text::title(c, me)));
        let menu = {
            let this = this.clone();
            Button::new("chat-options")
                .debug_selector(|| "chat-options".into())
                .ghost()
                .icon(icon("info", 16., p.secondary))
                .accessibility_label("Chat Options")
                .tooltip("Chat options")
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                    let menu = match timer {
                        true => {
                            let (this, id) = (this.clone(), id.clone());
                            menu.submenu("Disappearing Messages", window, cx, move |mut menu, _, _| {
                                for seconds in timer_choices(current) {
                                    let (this, id) = (this.clone(), id.clone());
                                    let item = PopupMenuItem::new(timer_choice(seconds))
                                        .checked(seconds == current)
                                        .on_click(move |_, _, cx| {
                                            let _ = this.update(cx, |app, cx| app.set_timer(id.clone(), seconds, cx));
                                        });
                                    menu = menu.item(item);
                                }
                                menu
                            })
                        }
                        false => menu,
                    };
                    let style = this.clone();
                    let (this, id) = (this.clone(), id.clone());
                    menu.item(
                        PopupMenuItem::new("Chat Colour and Wallpaper…").on_click(move |_, _, cx| {
                            let _ = style.update(cx, |app, cx| {
                                app.options.styling = Some(app.generation);
                                cx.notify();
                            });
                        }),
                    )
                    .menu("Search in Chat", Box::new(SearchInChat))
                    .when_some(safety.clone(), |menu, (aci, name)| {
                        let this = this.clone();
                        menu.item(
                            PopupMenuItem::new("View Safety Number…").on_click(move |_, window, cx| {
                                let _ = this.update(cx, |app, cx| {
                                    app.open_safety_number(aci.clone(), name.clone(), window, cx)
                                });
                            }),
                        )
                    })
                    .when(group, |menu| {
                        menu.item(PopupMenuItem::new("Group Info…").on_click(move |_, window, cx| {
                            let _ = this.update(cx, |app, cx| app.open_group_info(id.clone(), window, cx));
                        }))
                    })
                    // greyed and skipped by the arrows (disabled), as the Mac app's note; each an
                    // element of its own to wrap, as a menu's label stays on one line, past the
                    // menu's edge
                    .when(!known.is_empty(), |menu| {
                        known.iter().fold(menu.separator(), |menu, (id, said, label)| {
                            let id = *id;
                            let said = SharedString::from(format!("{said}{label}"));
                            let label = SharedString::from(label.clone());
                            let shown = move |_: &mut Window, _: &mut App| {
                                div()
                                    .id(id)
                                    .debug_selector(move || id.into())
                                    .role(Role::Label)
                                    .aria_label(said.clone())
                                    .max_w(px(320.))
                                    .child(label.clone())
                            };
                            menu.item(PopupMenuItem::element(shown).disabled(true))
                        })
                    })
                })
        };
        let (id, color, wallpaper) = (c.id.clone(), c.chat_color.clone(), c.wallpaper.clone());
        let picker = Popover::new("chat-style")
            .anchor(Anchor::TopRight)
            .open(self.options.styling == Some(self.generation))
            .on_open_change({
                let this = this.clone();
                move |open, _, cx| {
                    if !*open {
                        let _ = this.update(cx, |app, cx| {
                            app.options.styling = None;
                            cx.notify();
                        });
                    }
                }
            })
            // shown from the menu only: under the button, at its right edge
            .trigger(Trigger(div().id("chat-style-anchor").h(px(28.))))
            .content(move |_, _, _| {
                let section = |title, presets, current: &Option<ChatColor>, set| {
                    swatches(title, presets, current.as_ref(), set, &id, &this, p)
                };
                v_flex()
                    .gap(px(10.))
                    .child(section(
                        "Chat colour",
                        sig_core::chat_color_presets(),
                        &color,
                        Hush::set_chat_color,
                    ))
                    .child(div().h(px(1.)).bg(p.separator))
                    .child(section(
                        "Wallpaper",
                        sig_core::wallpaper_presets(),
                        &wallpaper,
                        Hush::set_wallpaper,
                    ))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.secondary)
                            .child("For this chat, on this computer."),
                    )
            });
        h_flex().child(menu).child(picker)
    }

    /// Sets a chat's disappearing-message timer, for everyone in it: a group's as a change to the
    /// group (its panel waits for it), a direct chat's for both sides. The one set is left as it
    /// is: sent again, it would show again in both timelines.
    pub(super) fn set_timer(&mut self, id: String, seconds: u32, cx: &mut Context<Self>) {
        let Some(c) = self.chats.iter().find(|c| c.id == id) else {
            return;
        };
        if c.expire_timer == seconds {
            return;
        }
        if c.kind == ConversationKind::Group {
            return self.change_group_in(id, vec![GroupChange::Timer { seconds }], cx);
        }
        self.change("set the disappearing timer", cx, move |client| async move {
            client.set_disappearing_timer(id, seconds).await
        });
    }

    fn set_chat_color(&mut self, id: String, color: Option<ChatColor>, cx: &mut Context<Self>) {
        self.change("set the chat colour", cx, move |client| async move {
            client.set_chat_color(id, color).await
        });
    }

    fn set_wallpaper(&mut self, id: String, wallpaper: Option<ChatColor>, cx: &mut Context<Self>) {
        self.change("set the wallpaper", cx, move |client| async move {
            client.set_wallpaper(id, wallpaper).await
        });
    }

    /// `--snapshot`'s chat colour and wallpaper, with the picker open.
    #[cfg(feature = "snapshot")]
    pub(super) fn demo_style(&mut self) {
        let Some(id) = self.selected.clone() else { return };
        if let Some(c) = self.chats.iter_mut().find(|c| c.id == id) {
            c.chat_color = sig_core::chat_color_presets().into_iter().nth(15);
            c.wallpaper = sig_core::wallpaper_presets().into_iter().nth(19);
        }
        self.options.styling = Some(self.generation);
    }
}

/// A style's presets as swatches, the one chosen ringed; a click sets one, Use Default the default.
fn swatches(
    title: &'static str,
    presets: Vec<ChatColor>,
    current: Option<&ChatColor>,
    set: SetStyle,
    id: &str,
    this: &WeakEntity<Hush>,
    p: Palette,
) -> Stateful<Div> {
    let choose = |color: Option<ChatColor>| {
        let (this, id) = (this.clone(), id.to_owned());
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |app, cx| set(app, id.clone(), color.clone(), cx));
        }
    };
    let shown = presets.into_iter().enumerate().map(|(i, c)| {
        let chosen = current == Some(&c);
        let name = format!("{title} {}", i + 1);
        pressable(div().id(("swatch", i)))
            .role(Role::Button)
            .aria_label(name.clone())
            .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
            .aria_selected(chosen)
            .size(px(38.))
            .rounded_full()
            .border_2()
            .border_color(if chosen { p.text } else { transparent_black() })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .child(
                div()
                    .size(px(30.))
                    .rounded_full()
                    .bg(style::bubble_fill(Some(&c), p.bubble_out)),
            )
            .on_click(choose(Some(c)))
    });
    v_flex()
        .id(title)
        .gap(px(10.))
        .child(
            h_flex()
                .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(
                    Button::new("use-default")
                        .small()
                        .label("Use Default")
                        .on_click(choose(None)),
                ),
        )
        // six to a row, as the Mac app's
        .child(h_flex().w(px(238.)).flex_wrap().gap(px(2.)).children(shown))
}

/// The timeline over the chat's wallpaper, if it has one.
pub(super) fn with_wallpaper(timeline: Div, c: &Conversation, cx: &App) -> Div {
    let dark = cx.theme().mode.is_dark();
    timeline.when_some(c.wallpaper.as_ref(), |t, w| t.bg(style::wallpaper_fill(w, dark)))
}

/// What sits on the timeline outside a bubble, on a backing when there's a wallpaper under it, to
/// stay readable (`wallpaperBacked`).
pub(super) fn backed(content: Div, wallpaper: bool, p: Palette) -> Div {
    if !wallpaper {
        return content;
    }
    h_flex().child(content.px(px(10.)).py(px(4.)).rounded_full().bg(p.window.opacity(0.8)))
}

/// The choices, with `current` among them when the phone set another (2 days, say).
pub(super) fn timer_choices(current: u32) -> Vec<u32> {
    let mut all = TIMERS.to_vec();
    if !all.contains(&current) {
        all.push(current);
        all.sort();
    }
    all
}

pub(super) fn timer_choice(seconds: u32) -> String {
    match seconds {
        0 => "Off".into(),
        s => text::duration(s),
    }
}

/// A group's timer changes with the group (from the phone); a blocked or unaccepted chat has
/// nothing to send it to.
fn can_set_timer(c: &Conversation) -> bool {
    c.kind == ConversationKind::Direct && !c.blocked && !c.message_request && !c.id.starts_with("c:PNI:")
}

/// What's known of a contact, for the menu's foot: their number and username (not Note to Self's,
/// which are ours) and the note written about them on the phone; a group has none. Each as its
/// selector, what a screen reader says before it, and what shows.
fn about(c: &Conversation, own_aci: Option<&str>) -> Vec<(&'static str, &'static str, String)> {
    let theirs = own_aci.is_none_or(|me| c.id.strip_prefix("c:") != Some(me));
    [
        (
            "phone",
            "Phone number: ",
            c.phone.as_deref().filter(|_| theirs).map(text::phone),
        ),
        (
            "username",
            "Username: ",
            c.username.as_ref().filter(|_| theirs).map(|u| format!("@{u}")),
        ),
        ("note", "", c.note.as_ref().map(|n| format!("Note: {n}"))),
    ]
    .into_iter()
    .filter_map(|(id, said, shown)| Some((id, said, shown?)))
    .collect()
}

/// A contact's ACI, for their safety number: not a phone number's chat, nor Note to Self
/// (`contactAci`).
fn contact_aci<'a>(c: &'a Conversation, own_aci: Option<&str>) -> Option<&'a str> {
    let aci = c.id.strip_prefix("c:")?;
    (c.kind == ConversationKind::Direct && !aci.starts_with("PNI:") && Some(aci) != own_aci).then_some(aci)
}

#[cfg(test)]
mod tests {
    use sig_core::projection::Conversation;

    use super::super::tests::chat;
    use super::{about, can_set_timer, contact_aci, timer_choice, timer_choices};

    #[test]
    fn a_contact_is_told_by_number_username_and_note_in_that_order() {
        let ana = Conversation {
            phone: Some("+12025550142".into()),
            username: Some("ana.42".into()),
            note: Some("Climbs".into()),
            ..chat("c:ana", "Ana")
        };
        assert_eq!(
            about(&ana, Some("me")),
            [
                ("phone", "Phone number: ", "+1 202-555-0142".to_string()),
                ("username", "Username: ", "@ana.42".to_string()),
                ("note", "", "Note: Climbs".to_string()),
            ]
        );
        let number_only = Conversation {
            phone: ana.phone.clone(),
            ..chat("c:bo", "Bo")
        };
        assert_eq!(about(&number_only, Some("me")).len(), 1);
        // Note to Self: the number and username are ours, not a contact's
        let ours = Conversation {
            id: "c:me".into(),
            ..ana.clone()
        };
        assert_eq!(about(&ours, Some("me")), [("note", "", "Note: Climbs".to_string())]);
        assert!(about(&chat("g:01", "Family"), Some("me")).is_empty());
    }

    #[test]
    fn a_contacts_chat_offers_their_safety_number() {
        assert_eq!(contact_aci(&chat("c:ana", "Ana"), Some("me")), Some("ana"));
        assert_eq!(contact_aci(&chat("c:me", "Me"), Some("me")), None, "Note to Self");
        assert_eq!(contact_aci(&chat("c:PNI:p", "By number"), Some("me")), None);
        assert_eq!(contact_aci(&chat("g:01", "Family"), Some("me")), None);
    }

    #[test]
    fn the_timers_offered_are_desktops_with_the_one_set_on_the_phone() {
        let desktops = [0, 30, 300, 3_600, 28_800, 86_400, 604_800, 2_419_200];
        assert_eq!(timer_choices(3_600), desktops);
        assert_eq!(
            timer_choices(172_800),
            [0, 30, 300, 3_600, 28_800, 86_400, 172_800, 604_800, 2_419_200]
        );
        assert_eq!(timer_choice(0), "Off");
        assert_eq!(timer_choice(28_800), "8 hours");
        assert_eq!(timer_choice(2_419_200), "4 weeks");
    }

    #[test]
    fn the_timer_is_set_here_in_accepted_direct_chats_only() {
        assert!(can_set_timer(&chat("c:ana", "Ana")));
        assert!(
            !can_set_timer(&chat("g:01", "Family")),
            "a group's changes with the group"
        );
        assert!(!can_set_timer(&chat("c:PNI:p", "By number")));
        let blocked = Conversation {
            blocked: true,
            ..chat("c:b", "Blocked")
        };
        let request = Conversation {
            message_request: true,
            ..chat("c:s", "Stranger")
        };
        assert!(!can_set_timer(&blocked));
        assert!(!can_set_timer(&request));
    }
}

/// The options in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use gpui_kit::{
        gpui, px, AppContext as _, Entity, Focusable as _, Modifiers, TestAppContext, VisualTestContext, WindowOptions,
    };

    use super::super::attach::window_tests::with_core;
    use super::super::view::window_tests::{open, press, said, tab_to};
    use super::super::Hush;
    use crate::Demo;

    #[gpui::test]
    fn a_swatch_is_chosen_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::ChatStyle, cx);
        let data = std::env::temp_dir().join(format!("hush-desktop-swatch-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        // not linked, and the made-up chat isn't the core's: the change it asks for fails at once
        with_core(&hush, &data, &mut cx);
        cx.executor().allow_parking();
        tab_to(&mut cx, "swatch-0");
        press(&mut cx, "enter");
        assert!(said(&hush, &mut cx).starts_with("Couldn't set the chat colour: "));
        let _ = std::fs::remove_dir_all(&data);
    }

    /// `screen`'s open chat with its Chat Options menu open.
    fn open_menu(screen: Demo, cx: &mut TestAppContext) -> (VisualTestContext, Entity<Hush>) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(screen, window, cx))
            })
            .expect("the window opens");
            (window, hush)
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.run_until_parked();
        let button = cx.debug_bounds("chat-options").expect("the button is drawn");
        cx.simulate_click(button.center(), Modifiers::none());
        (cx, hush)
    }

    #[gpui::test]
    fn search_in_chat_is_offered_in_the_menu(cx: &mut TestAppContext) {
        let (mut cx, hush) = open_menu(Demo::Chat, cx);
        assert_eq!(cx.debug_bounds("note"), None, "a group has no note");
        // the Family group's: Chat Colour and Wallpaper…, Search in Chat, Group Info…
        cx.simulate_keystrokes("down down enter");
        let (scope, group) = hush.read_with(&cx, |app, _| (app.find.scope.clone(), app.group.is_some()));
        assert_eq!(scope.as_deref(), Some("g:01"));
        assert!(!group);
        let field = cx.update(|window, cx| hush.read(cx).search.focus_handle(cx).is_focused(window));
        assert!(field, "the search field has the keys");
    }

    #[gpui::test]
    fn a_contacts_note_ends_the_menu_wrapped(cx: &mut TestAppContext) {
        // Ana's chat, whose note is longer than the line it wraps at
        let (mut cx, _) = open_menu(Demo::Events, cx);
        let note = cx.debug_bounds("note").expect("the note is drawn");
        assert!(note.size.width <= px(320.), "{note:?}");
        assert!(note.size.height > px(30.), "on two lines: {note:?}");
    }

    #[gpui::test]
    fn a_contacts_number_and_username_show_when_known(cx: &mut TestAppContext) {
        // Ana's chat, her number and username known
        let (mut cx, hush) = open_menu(Demo::ChatOptions, cx);
        for label in ["phone", "username", "note"] {
            assert!(cx.debug_bounds(label).is_some(), "{label} is drawn");
        }
        cx.simulate_keystrokes("escape");
        hush.update(&mut cx, |app, cx| {
            let ana = app.selected.clone();
            let c = app.chats.iter_mut().find(|c| Some(&c.id) == ana.as_ref()).unwrap();
            (c.phone, c.username) = (None, None);
            cx.notify();
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("chat-options").expect("the button is drawn");
        cx.simulate_click(button.center(), Modifiers::none());
        assert!(cx.debug_bounds("note").is_some(), "the menu is open again");
        assert_eq!(cx.debug_bounds("phone"), None);
        assert_eq!(cx.debug_bounds("username"), None);
    }

    #[gpui::test]
    fn a_change_the_core_refuses_is_said(cx: &mut TestAppContext) {
        let (_, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Events, window, cx))
            })
            .expect("the window opens")
        });
        let data = std::env::temp_dir().join(format!("hush-desktop-options-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        // not linked: it sends nothing
        with_core(&hush, &data, cx);
        let chat = hush.read_with(cx, |app, _| app.selected.clone().unwrap());
        let error = |cx: &mut TestAppContext| hush.read_with(cx, |app, _| app.error.clone());
        // the one set already (a week): nothing is sent, so nothing fails
        hush.update(cx, |app, cx| app.set_timer(chat.clone(), 604_800, cx));
        cx.run_until_parked();
        assert_eq!(error(cx), None);
        hush.update(cx, |app, cx| app.set_timer(chat, 30, cx));
        cx.run_until_parked();
        let error = error(cx).unwrap_or_default();
        assert!(error.starts_with("Couldn't set the disappearing timer: "), "{error}");
    }
}
