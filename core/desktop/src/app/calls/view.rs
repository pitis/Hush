//! What a call draws: the chat's call button, and the call's panel over the chats at the window's
//! top right (`CallWindow.swift`'s window, 320 wide), which leaves the chats usable during a call.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::Conversation;
use sig_core::{AudioDevice, ConnectionState};

use super::{can_call, mic};
use crate::app::view::{avatar, card, icon, label};
use crate::app::{Hush, Screen};
use crate::style::Palette;

/// Under the chat's toolbar.
const TOP: f32 = 60.;

impl Hush {
    /// The chat toolbar's Voice Call, in a person's chat; while a call is up, Show the Call in every
    /// chat, which brings back its hidden panel (`ConversationView.callButton`).
    pub(in crate::app) fn render_call_button(
        &self,
        c: &Conversation,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let up = self.calls.up();
        if !up && !can_call(c, self.own_aci.as_deref()) {
            return None;
        }
        let (symbol, said, tip) = match up {
            true => ("phone-call", "Show the Call", "Show the call"),
            false => ("phone", "Voice Call", "Voice call"),
        };
        let id = c.id.clone();
        let button = Button::new("call-button")
            .debug_selector(|| "call-button".into())
            .ghost()
            .icon(icon(symbol, 16., p.secondary))
            .accessibility_label(said)
            .tooltip(tip)
            // the call's messages go as messages do: none before Hush is connected
            .disabled(!up && self.connection != ConnectionState::Online)
            .on_click(cx.listener(move |this, _, _, cx| match this.calls.up() {
                true => this.show_call(true, cx),
                false => this.start_call(id.clone(), cx),
            }));
        Some(button)
    }

    /// The call's panel, unless hidden (`CallView`).
    pub(in crate::app) fn render_call(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let call = self
            .calls
            .call
            .as_ref()
            .filter(|_| self.calls.shown && matches!(self.screen, Screen::Chats))?;
        let picture = self
            .chats
            .iter()
            .find(|c| c.id == call.conversation_id)
            .and_then(|c| c.avatar.as_deref())
            .and_then(|path| self.picture(path));
        let state = call.state(cx.background_executor().now());
        let controls = if call.answerable() {
            h_flex()
                .w_full()
                .gap(px(12.))
                .child(
                    Button::new("call-decline")
                        .debug_selector(|| "call-decline".into())
                        .danger()
                        .large()
                        .flex_1()
                        .icon(glyph("phone-off", 16.))
                        .label("Decline")
                        .on_click(cx.listener(|this, _, _, cx| this.hangup_call(cx))),
                )
                .child(
                    Button::new("call-accept")
                        .debug_selector(|| "call-accept".into())
                        .success()
                        .large()
                        .flex_1()
                        .icon(glyph("phone", 16.))
                        .label("Accept")
                        .on_click(cx.listener(|this, _, _, cx| this.accept_call(cx))),
                )
        } else if !call.up() {
            h_flex().child(
                Button::new("call-close")
                    .debug_selector(|| "call-close".into())
                    .label("Close")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_call(cx))),
            )
        } else {
            let (inputs, outputs, input, output) = match &self.calls.devices {
                Some(d) => (
                    d.inputs.clone(),
                    d.outputs.clone(),
                    d.current_input.clone(),
                    d.current_output.clone(),
                ),
                None => Default::default(),
            };
            let (mic, said) = match call.muted {
                true => ("mic-off", "Unmute"),
                false => ("mic", "Mute"),
            };
            h_flex()
                .gap(px(14.))
                .child(
                    Button::new("call-mute")
                        .debug_selector(|| "call-mute".into())
                        .when(call.muted, |b| b.warning())
                        .large()
                        .icon(glyph(mic, 17.))
                        .accessibility_label(said)
                        .tooltip(said)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_call_muted(cx))),
                )
                .child(devices(
                    "call-speaker",
                    "volume-2",
                    "Speaker",
                    outputs,
                    output,
                    false,
                    cx,
                ))
                .child(devices(
                    "call-microphone",
                    "mic-vocal",
                    "Microphone",
                    inputs,
                    input,
                    true,
                    cx,
                ))
                .child(
                    Button::new("call-hang-up")
                        .debug_selector(|| "call-hang-up".into())
                        .danger()
                        .large()
                        .icon(glyph("phone-off", 17.))
                        .accessibility_label("Hang Up")
                        .tooltip("Hang up")
                        .on_click(cx.listener(|this, _, _, cx| this.hangup_call(cx))),
                )
        };
        let hide = Button::new("call-hide")
            .debug_selector(|| "call-hide".into())
            .ghost()
            .small()
            .icon(icon("minimize-2", 14., p.secondary))
            .accessibility_label("Hide the Call")
            .tooltip("Hide the call")
            .on_click(cx.listener(|this, _, _, cx| this.show_call(false, cx)));
        let panel = card(p)
            .id("call")
            .debug_selector(|| "call".into())
            .role(Role::Dialog)
            .aria_label(format!("Call with {}", call.title))
            // the chats under it take no clicks meant for it
            .occlude()
            .relative()
            .w(px(320.))
            .items_center()
            .pt(px(24.))
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .when(call.up(), |d| d.child(hide)),
            )
            .child(avatar(&call.conversation_id, &call.title, picture, 64.))
            .child(
                label("call-title", Role::Heading, call.title.clone())
                    .aria_level(1)
                    .max_w_full()
                    .truncate()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(label("call-state", Role::Status, state).text_color(p.secondary))
            .when_some(self.mic_problem(), |panel, problem| {
                let settings = mic::SETTINGS.filter(|_| self.calls.mic_off);
                panel
                    .child(
                        label("call-mic-problem", Role::Alert, problem)
                            .debug_selector(|| "call-mic-problem".into())
                            .px(px(16.))
                            .text_center()
                            .text_size(px(12.))
                            .text_color(p.danger),
                    )
                    .when_some(settings, |panel, url| {
                        panel.child(
                            Button::new("call-mic-settings")
                                .debug_selector(|| "call-mic-settings".into())
                                .small()
                                .label("Open Settings")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    crate::app::files::launch(url, "the microphone's settings".into(), cx)
                                })),
                        )
                    })
            })
            .child(div().h(px(8.)))
            .child(controls);
        Some(div().absolute().top(px(TOP)).right(px(12.)).child(panel))
    }
}

/// A button's icon, in the button's colour (a danger button's red, say).
fn glyph(name: &str, size: f32) -> Icon {
    Icon::empty()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .size(px(size))
}

/// A menu of the call's speakers or microphones (`input`), the one in use ticked
/// (`DeviceMenu`); none to choose from before they're read.
fn devices(
    id: &'static str,
    symbol: &str,
    said: &'static str,
    devices: Vec<AudioDevice>,
    current: Option<String>,
    input: bool,
    cx: &mut Context<Hush>,
) -> impl IntoElement {
    let this = cx.entity().downgrade();
    Button::new(id)
        .debug_selector(move || id.into())
        .ghost()
        .large()
        .icon(glyph(symbol, 17.))
        .accessibility_label(said)
        .tooltip(said)
        .disabled(devices.is_empty())
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
            for d in &devices {
                let (this, chosen) = (this.clone(), d.id.clone());
                let item = PopupMenuItem::new(d.name.clone())
                    .checked(current.as_ref() == Some(&d.id))
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |app, cx| app.set_call_device(input, chosen.clone(), cx));
                    });
                menu = menu.item(item);
            }
            menu
        })
}
