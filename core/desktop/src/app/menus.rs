//! The menu bar's actions on the window (the Mac app's standard Window menu and About Hush), and
//! the sheets they open over it: About and the Core Log, windows of their own in the Mac app.
//! Settings opens both too: Windows and Linux have no menu bar.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, FocusTrapElement};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::core_log::OpenCoreLog;
use super::layout::ToggleSidebar;
use super::running;
use super::view::{card, label, modal};
use super::Hush;
use crate::style::Palette;

actions!(hush, [About, Minimize, Zoom, CloseWindow]);

/// About or the Core Log over the window, one at a time.
#[derive(Default)]
pub(super) struct Sheets(Option<Open>);

struct Open {
    sheet: Sheet,
    /// Tab and Shift-Tab stay inside it.
    focus: FocusHandle,
    /// What had the keys before it, given them back when it closes.
    back: Option<FocusHandle>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Sheet {
    About,
    CoreLog,
}

impl Sheets {
    pub(super) fn showing(&self) -> bool {
        self.0.is_some()
    }
}

impl Hush {
    /// The menus' actions on Hush's root, under which the keys always are (`Hush::focus`): the
    /// Window menu's and these sheets' always, the View and Chats menus' while they can act.
    pub(super) fn menu_actions(&self, root: Div, cx: &mut Context<Self>) -> Div {
        self.chats_actions(root, cx)
            .when(self.can_search(), |root| {
                root.on_action(cx.listener(|app, _: &ToggleSidebar, _, cx| app.toggle_sidebar(cx)))
            })
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action({
                let hush = cx.entity().downgrade();
                // the window closes as from its close button: out of sight while the core is open
                move |_: &CloseWindow, window, cx| {
                    let closes = hush.update(cx, |app, cx| app.close_top(window, cx)).unwrap_or(false);
                    if closes && running::closing(&hush, window, cx) {
                        window.remove_window();
                    }
                }
            })
            .on_action(cx.listener(|app, _: &About, window, cx| app.show_sheet(Sheet::About, window, cx)))
            .on_action(cx.listener(|app, _: &OpenCoreLog, window, cx| app.show_sheet(Sheet::CoreLog, window, cx)))
    }

    /// Over everything, Settings too (About and the Core Log open from it).
    pub(super) fn show_sheet(&mut self, sheet: Sheet, window: &mut Window, cx: &mut Context<Self>) {
        match &mut self.sheets.0 {
            Some(open) => open.sheet = sheet,
            None => {
                let focus = cx.focus_handle();
                let back = window.focused(cx);
                focus.focus(window, cx);
                self.sheets.0 = Some(Open { sheet, focus, back });
            }
        }
        cx.notify();
    }

    /// ⌘W, as in the Mac app, where About, the Core Log and Settings are windows of their own:
    /// closes the one on top, or says the window itself closes.
    /// shortcut: a dialog over the chats doesn't hold the window as a sheet does on the Mac; make
    /// ⌘W wait for it too if closing the window under one loses something typed.
    fn close_top(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.sheets.showing() {
            self.hide_sheet(window, cx);
        } else if self.settings_open() && !self.backup.showing() {
            self.close_settings(window, cx);
        } else {
            // Back Up or Restore: a sheet on its window there, which holds it
            return !self.backup.showing();
        }
        false
    }

    /// Done, Esc or Return. What had the keys may have gone meanwhile: Hush's root takes them then.
    pub(super) fn hide_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.sheets.0.take() {
            if let Some(back) = open.back {
                back.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn render_sheets(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let open = self.sheets.0.as_ref()?;
        let (id, title, body, more): (&'static str, _, _, Option<Button>) = match open.sheet {
            Sheet::About => {
                let version = format!(
                    "Version {} (core {})",
                    // the release's (`make publish`, the release workflow), else Cargo's
                    option_env!("HUSH_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
                    sig_core::core_version()
                );
                let body = label("about-version", Role::Label, version).text_color(p.secondary);
                ("about", "Hush", body.into_any_element(), None)
            }
            Sheet::CoreLog => {
                let (list, copy) = self.render_core_log(p, cx);
                ("core-log", "Core Log", list, Some(copy))
            }
        };
        Some(modal(
            card(p)
                .id(id)
                .role(Role::Dialog)
                .aria_label(title)
                .min_w(px(280.))
                .items_center()
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                    // Done is the default button; Copy All reached with Tab keeps its Return, as
                    // Windows and Linux press the focused button
                    let own = this.sheets.0.as_ref().is_some_and(|o| o.focus.is_focused(window));
                    match e.keystroke.key.as_str() {
                        "escape" => this.hide_sheet(window, cx),
                        "enter" if own && !e.keystroke.modifiers.modified() => this.hide_sheet(window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(
                    label("sheet-title", Role::Heading, title)
                        .aria_level(1)
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(body)
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .children(more)
                        .child(div().flex_1())
                        .child(
                            Button::new("sheet-done")
                                .primary()
                                .label("Done")
                                .on_click(cx.listener(|this, _, window, cx| this.hide_sheet(window, cx))),
                        ),
                )
                .focus_trap(id, &open.focus),
        ))
    }
}

/// The sheets and the window's actions in a real (headless) window:
/// `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use gpui_kit::component::input::{Paste, Undo};
    use gpui_kit::{
        gpui, Action, AppContext as _, Focusable as _, Modifiers, TestAppContext, VisualTestContext, WindowOptions,
    };
    use sig_core::CoreEvent;

    use super::super::core_log::OpenCoreLog;
    use super::super::settings::{self, OpenSettings};
    use super::super::Hush;
    use super::{CloseWindow, Sheet};
    use crate::Demo;

    #[gpui::test]
    fn the_core_log_keeps_the_cores_errors_and_gives_the_keys_back(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens");
            settings::shortcut(window, hush.downgrade(), cx);
            (window, hush)
        });
        cx.run_until_parked();
        let sheet = |cx: &mut TestAppContext| hush.read_with(cx, |app, _| app.sheets.0.as_ref().map(|o| o.sheet));
        let composer_focused = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    hush.read(cx).composer.focus_handle(cx).is_focused(window)
                })
                .unwrap()
        };
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| {
                    app.composer.update(cx, |c, cx| c.focus(window, cx));
                    app.handle(
                        CoreEvent::Error {
                            message: "couldn't send: no network".into(),
                        },
                        cx,
                    );
                })
            })
            .unwrap();

        // Edit's items are the focused text field's
        window.update(cx, |_, window, _| window.activate_window()).unwrap();
        let offered = |action: &dyn Action, cx: &mut TestAppContext| cx.update(|cx| cx.is_action_available(action));
        assert!(offered(&Paste, cx) && offered(&Undo, cx));

        cx.dispatch_action(window, OpenCoreLog);
        assert_eq!(sheet(cx), Some(Sheet::CoreLog));
        assert!(!offered(&Paste, cx), "no field has the keys");
        let errors = hush.read_with(cx, |app, _| app.core_log.text());
        assert!(errors.ends_with("Z couldn't send: no network"), "{errors}");
        // the chats behind wait for it, and Settings
        assert!(!hush.read_with(cx, |app, _| app.can_search()));
        cx.dispatch_action(window, OpenSettings);
        assert!(!hush.read_with(cx, |app, _| app.settings_open()));
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(sheet(cx), None);
        assert!(composer_focused(cx), "the keys go back to the chat");

        // Return closes it too
        cx.dispatch_action(window, OpenCoreLog);
        cx.simulate_keystrokes(window, "enter");
        assert_eq!(sheet(cx), None);

        // a notification's click for the chat open changes nothing, as in the Mac app: it keeps
        // the keys
        cx.dispatch_action(window, OpenCoreLog);
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| app.select("g:01".into(), window, cx))
            })
            .unwrap();
        assert_eq!(sheet(cx), Some(Sheet::CoreLog));
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(sheet(cx), None);

        // one for another chat: the sheet goes, and the keys go to that chat
        cx.dispatch_action(window, OpenCoreLog);
        let ana = format!("c:{}", crate::demo::ANA);
        window
            .update(cx, |_, window, cx| {
                hush.update(cx, |app, cx| app.select(ana, window, cx))
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(sheet(cx), None);
        assert!(composer_focused(cx));

        // over Settings, where Windows and Linux open it: Esc and ⌘W close what's on top, one at a time
        let close = if cfg!(target_os = "macos") { "cmd-w" } else { "escape" };
        for keys in ["escape", close] {
            cx.dispatch_action(window, OpenSettings);
            cx.dispatch_action(window, OpenCoreLog);
            cx.simulate_keystrokes(window, keys);
            assert_eq!(sheet(cx), None, "{keys}");
            assert!(hush.read_with(cx, |app, _| app.settings_open()), "{keys}");
            cx.simulate_keystrokes(window, keys);
            assert!(!hush.read_with(cx, |app, _| app.settings_open()), "{keys}");
        }

        // Close Window: the window goes, as from its close button
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        cx.update(|cx| cx.on_window_closed(move |_, _| seen.set(true)).detach());
        if cfg!(target_os = "macos") {
            cx.simulate_keystrokes(window, "cmd-w");
        } else {
            cx.dispatch_action(window, CloseWindow);
        }
        cx.run_until_parked();
        assert!(closed.get());
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }

    #[gpui::test]
    fn settings_opens_about_and_the_core_log_on_every_system(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
        });
        cx.run_until_parked();
        let sheet = |cx: &mut TestAppContext| hush.read_with(cx, |app, _| app.sheets.0.as_ref().map(|o| o.sheet));
        for (button, opens) in [("about-hush", Sheet::About), ("core-log", Sheet::CoreLog)] {
            window
                .update(cx, |_, window, cx| {
                    hush.update(cx, |app, cx| app.open_settings(window, cx))
                })
                .unwrap();
            let mut vcx = VisualTestContext::from_window(window, cx);
            let at = vcx
                .debug_bounds(button)
                .unwrap_or_else(|| panic!("Settings has {button}"));
            vcx.simulate_click(at.center(), Modifiers::none());
            assert_eq!(sheet(cx), Some(opens));
            cx.simulate_keystrokes(window, "escape");
            assert_eq!(sheet(cx), None, "{button}");
            assert!(hush.read_with(cx, |app, _| app.settings_open()), "{button}");
            // the keys are Settings' again: its own Esc closes it
            cx.simulate_keystrokes(window, "escape");
            assert!(!hush.read_with(cx, |app, _| app.settings_open()), "{button}");
        }
    }
}
