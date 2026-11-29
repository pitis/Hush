//! Our safety number with a contact, to compare with the one their phone shows (the Mac app's
//! `SafetyNumber.swift`): the QR code their phone scans, and 60 digits in 12 groups of 5. It opens
//! from Chat Options › View Safety Number… and from View Safety Number under "Your safety number
//! with … changed".

use async_compat::Compat;
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, FocusTrapElement};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::CoreError;

use super::view::{card, label, modal};
use super::{describe, Hush, Screen};
use crate::qr;
use crate::style::Palette;

/// The safety number sheet, while it's open.
#[derive(Default)]
pub(super) struct Safety {
    sheet: Option<Sheet>,
}

impl Safety {
    /// Its sheet is over the window.
    pub(super) fn showing(&self) -> bool {
        self.sheet.is_some()
    }
}

struct Sheet {
    /// With whom: their ACI, and their name.
    aci: String,
    name: String,
    read: Read,
    /// Tab and Shift-Tab stay inside it.
    focus: FocusHandle,
}

/// Reading it (`AppStore.SafetyRead`).
#[derive(Clone, Debug, PartialEq)]
enum Read {
    Reading,
    /// The 60 digits, and what its QR code holds.
    Known {
        digits: String,
        scannable: Vec<u8>,
    },
    /// No session with them yet: no key of theirs to make it from.
    Unknown,
    Failed(String),
}

impl Hush {
    /// The sheet over the window, read from the core.
    pub(super) fn open_safety_number(
        &mut self,
        aci: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        // the composer behind doesn't keep the keys
        focus.focus(window, cx);
        let read = match self.client.clone() {
            None => Read::Failed("Not linked yet.".into()),
            Some(client) => {
                let asked = aci.clone();
                cx.spawn(async move |this, cx| {
                    let read = Compat::new(client.safety_number(asked.clone())).await;
                    let _ = this.update(cx, |app, cx| {
                        // closed, or someone else's opened since
                        let Some(sheet) = app.safety.sheet.as_mut().filter(|s| s.aci == asked) else {
                            return;
                        };
                        sheet.read = match read {
                            Ok(Some(n)) => Read::Known {
                                digits: n.digits,
                                scannable: n.scannable,
                            },
                            Ok(None) => Read::Unknown,
                            Err(CoreError::NotLinked) => Read::Failed("Not linked yet.".into()),
                            Err(e) => Read::Failed(format!("Couldn't read the safety number: {}", describe(&e))),
                        };
                        cx.notify();
                    });
                })
                .detach();
                Read::Reading
            }
        };
        self.safety.sheet = Some(Sheet { aci, name, read, focus });
        cx.notify();
    }

    /// Done, Esc or Return: back to the chat's composer.
    pub(super) fn close_safety_number(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.safety.sheet.take().is_some() {
            self.composer.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    /// The sheet over the window (`SafetyNumberView`).
    pub(super) fn render_safety_number(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let s = self
            .safety
            .sheet
            .as_ref()
            .filter(|_| matches!(self.screen, Screen::Chats))?;
        let title = format!("Safety Number with {}", s.name);
        let says =
            |id: &'static str, role, words: String, color| label(id, role, words).text_center().text_color(color);
        let body: Vec<AnyElement> = match &s.read {
            Read::Reading => vec![div()
                .size(px(200.))
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new())
                .into_any_element()],
            Read::Known { digits, scannable } => {
                let code = qr::code(scannable, 200.).map(|code| {
                    div()
                        .id("safety-code")
                        .role(Role::Image)
                        .aria_label("Safety number code")
                        .child(code)
                        .into_any_element()
                });
                let digits = div()
                    .id("safety-digits")
                    .role(Role::Label)
                    .aria_label(spoken(digits))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(17.))
                    .child(SelectableText::new("safety-digits-text", formatted(digits)))
                    .into_any_element();
                let how = format!(
                    "To check that your chat with {} is end-to-end encrypted, compare these numbers with the \
                     ones their phone shows, or let it scan this code.",
                    s.name
                );
                let how = says("safety-how", Role::Label, how, p.secondary)
                    .text_size(px(12.))
                    .into_any_element();
                code.into_iter().chain([digits, how]).collect()
            }
            Read::Unknown => {
                let none = format!(
                    "There's no safety number with {} yet: there is one once you've exchanged messages.",
                    s.name
                );
                vec![says("safety-none", Role::Label, none, p.secondary).into_any_element()]
            }
            Read::Failed(why) => vec![says("safety-failure", Role::Alert, why.clone(), p.danger).into_any_element()],
        };
        Some(modal(
            card(p)
                .id("safety-number")
                .role(Role::Dialog)
                .aria_label(title.clone())
                .w(px(360.))
                .items_center()
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                    // Done is the default button
                    if let "escape" | "enter" = e.keystroke.key.as_str() {
                        this.close_safety_number(window, cx);
                    }
                }))
                .child(
                    label("safety-title", Role::Heading, title)
                        .aria_level(1)
                        .text_center()
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .children(body)
                .child(
                    Button::new("safety-done")
                        .primary()
                        .label("Done")
                        .on_click(cx.listener(|this, _, window, cx| this.close_safety_number(window, cx))),
                )
                .focus_trap("safety-number", &s.focus),
        ))
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s sheet: a made-up number with Ana.
    pub(super) fn demo_safety_number(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_safety_number(crate::demo::ANA.into(), "Ana Popescu".into(), window, cx);
        let (digits, scannable) = crate::demo::safety_number();
        if let Some(s) = &mut self.safety.sheet {
            s.read = Read::Known { digits, scannable };
        }
    }
}

/// As Signal's apps show it: 3 rows of 4 groups of 5 digits.
fn formatted(digits: &str) -> String {
    let digits: Vec<char> = digits.chars().collect();
    let groups: Vec<String> = digits.chunks(5).map(String::from_iter).collect();
    groups.chunks(4).map(|row| row.join(" ")).collect::<Vec<_>>().join("\n")
}

/// For screen readers: digit by digit, a pause between groups.
fn spoken(digits: &str) -> String {
    let group = |g: &str| g.chars().map(String::from).collect::<Vec<_>>().join(" ");
    formatted(digits)
        .split_whitespace()
        .map(group)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{formatted, spoken};

    #[test]
    fn the_digits_show_in_three_rows_of_four_groups_of_five() {
        let digits: String = (0..60).map(|i| char::from(b'0' + i % 10)).collect();
        assert_eq!(
            formatted(&digits),
            "01234 56789 01234 56789\n01234 56789 01234 56789\n01234 56789 01234 56789"
        );
        assert_eq!(formatted("1234567"), "12345 67", "short: as many as there are");
        assert_eq!(&spoken(&digits)[..22], "0 1 2 3 4, 5 6 7 8 9, ");
        assert!(spoken(&digits).ends_with("0 1 2 3 4, 5 6 7 8 9"));
    }
}

/// The sheet in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use gpui_kit::{gpui, AnyWindowHandle, AppContext as _, Entity, Focusable as _, TestAppContext, WindowOptions};

    use super::super::attach::window_tests::with_core;
    use super::super::{settings, Hush};
    use super::Read;
    use crate::demo::ANA;
    use crate::Demo;

    fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Hush>) {
        let opened = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Events, window, cx))
            })
            .expect("the window opens");
            settings::shortcut(window, hush.downgrade(), cx);
            (window, hush)
        });
        cx.run_until_parked();
        opened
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

    fn read(hush: &Entity<Hush>, cx: &mut TestAppContext) -> Option<Read> {
        hush.read_with(cx, |app, _| app.safety.sheet.as_ref().map(|s| s.read.clone()))
    }

    #[gpui::test]
    fn the_sheet_says_why_the_core_couldnt_read_it_and_closes(cx: &mut TestAppContext) {
        let (window, hush) = open(cx);
        let view = |window, cx: &mut TestAppContext| {
            act(window, &hush, cx, |app, window, cx| {
                app.open_safety_number(ANA.into(), "Ana Popescu".into(), window, cx)
            })
        };
        // a made-up screen has no core
        view(window, cx);
        assert_eq!(read(&hush, cx), Some(Read::Failed("Not linked yet.".into())));
        act(window, &hush, cx, |app, window, cx| app.close_safety_number(window, cx));
        assert_eq!(read(&hush, cx), None);

        let data = std::env::temp_dir().join(format!("hush-desktop-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        with_core(&hush, &data, cx);
        // any other failure: the core's reason, as the Mac says it
        act(window, &hush, cx, |app, window, cx| {
            app.open_safety_number("not-an-aci".into(), "Ana Popescu".into(), window, cx)
        });
        assert_eq!(
            read(&hush, cx),
            Some(Read::Failed("Couldn't read the safety number: not an ACI".into()))
        );
        // a core not linked yet: it refuses, and the sheet says why, as without a core
        view(window, cx);
        assert_eq!(read(&hush, cx), Some(Read::Failed("Not linked yet.".into())));
        // the chat behind waits for it, and Settings; Esc closes it
        assert!(!hush.read_with(cx, |app, _| app.can_search() || app.can_attach()));
        let ana = Some(format!("c:{ANA}"));
        cx.simulate_keystrokes(window, "alt-down secondary-,");
        assert_eq!(hush.read_with(cx, |app, _| app.selected.clone()), ana);
        assert!(!hush.read_with(cx, |app, _| app.settings_open()));
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(read(&hush, cx), None);
        let composer = window
            .update(cx, |_, window, cx| {
                hush.read(cx).composer.focus_handle(cx).is_focused(window)
            })
            .unwrap();
        assert!(composer, "the keys go back to the chat");
        assert!(hush.read_with(cx, |app, _| app.can_search()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[gpui::test]
    fn a_notification_for_the_chat_open_leaves_the_sheet_and_one_for_another_closes_it(cx: &mut TestAppContext) {
        let (window, hush) = open(cx);
        let view = |cx: &mut TestAppContext| {
            act(window, &hush, cx, |app, window, cx| {
                app.open_safety_number(ANA.into(), "Ana Popescu".into(), window, cx)
            })
        };
        // the chat open: nothing changes, as in the Mac app, and the sheet keeps the keys
        view(cx);
        act(window, &hush, cx, |app, window, cx| {
            app.select(format!("c:{ANA}"), window, cx)
        });
        assert!(read(&hush, cx).is_some());
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(read(&hush, cx), None, "Esc closes it");
        // another chat: it goes
        view(cx);
        act(window, &hush, cx, |app, window, cx| {
            app.select("g:01".into(), window, cx)
        });
        assert_eq!(read(&hush, cx), None);
    }
}
