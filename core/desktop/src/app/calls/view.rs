//! What a call draws: the chat's call button, and the call's panel over the chats at the window's
//! top right (`CallWindow.swift`'s window, 320 wide), which leaves the chats usable during a call.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::{Conversation, ConversationKind};
use sig_core::{AudioDevice, ConnectionState};

use super::group::{can_call_group, group_state};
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
        let up = self.any_call_up();
        let group = c.kind == ConversationKind::Group;
        let callable = match group {
            true => can_call_group(c),
            false => can_call(c, self.own_aci.as_deref()),
        };
        if !up && !callable {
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
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.any_call_up() {
                    this.show_call(true, cx);
                } else if group {
                    this.start_group_call(id.clone(), true, cx);
                } else {
                    this.start_call(id.clone(), cx);
                }
            }));
        Some(button)
    }

    /// The call's panel, unless hidden (`CallView`): the group call's, if that's the one.
    pub(in crate::app) fn render_call(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        // a group's call ringing, no call being up
        if let Some(ring) = self.calls.group_ring.as_ref().filter(|_| !self.any_call_up()) {
            return self.render_group_ring(ring, p, cx);
        }
        // a group call over, still on show, gives way to a 1:1 call come meanwhile
        if self.calls.group.is_some() && (self.group_call_up() || !self.calls.up()) {
            return self.render_group_call(p, cx);
        }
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
            .child(label("call-state", Role::Status, state).text_color(p.secondary));
        let panel = self
            .with_mic_problem(panel, p, cx)
            .child(div().h(px(8.)))
            .child(controls);
        Some(div().absolute().top(px(TOP)).right(px(12.)).child(panel))
    }

    /// Why the other side can't hear us, if they can't (`mic_problem`), with the way to the
    /// microphone's setting where there is one.
    fn with_mic_problem(&self, panel: Stateful<Div>, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        panel.when_some(self.mic_problem(), |panel, problem| {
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
    }

    /// The group call's panel, unless hidden: where the call is, who else is in it (a slashed
    /// microphone for the muted, the speaking in the accent), mute (ringed while we're heard), the
    /// speaker and the microphone, Leave; once over, why and Close.
    fn render_group_call(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let g = self
            .calls
            .group
            .as_ref()
            .filter(|_| self.calls.shown && matches!(self.screen, Screen::Chats))?;
        let picture = self
            .chats
            .iter()
            .find(|c| c.id == g.conversation_id)
            .and_then(|c| c.avatar.as_deref())
            .and_then(|path| self.picture(path));
        // the first few, by name; the rest counted
        const LISTED: usize = 6;
        let others = g.call.others.iter().take(LISTED).enumerate().map(|(i, m)| {
            let speaking = g.call.speaking.contains(&m.aci);
            h_flex()
                .id(("group-call-member", i))
                .debug_selector(move || format!("group-call-member-{i}"))
                .role(Role::ListItem)
                .gap(px(6.))
                .max_w_full()
                .child(
                    label(("group-call-name", i), Role::Label, self.name(&m.aci))
                        .truncate()
                        .text_size(px(13.))
                        .when(speaking, |name| name.text_color(p.accent)),
                )
                .when(m.muted, |row| {
                    let muted = div().debug_selector(move || format!("group-call-muted-{i}"));
                    row.child(muted.child(icon("mic-off", 12., p.secondary)))
                        .aria_label(format!("{}, muted", self.name(&m.aci)))
                })
                .when(speaking, |row| {
                    let heard = div().debug_selector(move || format!("group-call-speaking-{i}"));
                    row.child(heard.child(icon("audio-lines", 12., p.accent)))
                        .aria_label(format!("{}, speaking", self.name(&m.aci)))
                })
        });
        let we_speak = !g.muted && self.own_aci.as_ref().is_some_and(|me| g.call.speaking.contains(me));
        let more = g.call.others.len().saturating_sub(LISTED);
        let controls = if !g.up() {
            h_flex().child(
                Button::new("group-call-close")
                    .debug_selector(|| "group-call-close".into())
                    .label("Close")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_group_call(cx))),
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
            let (mic, said) = match g.muted {
                true => ("mic-off", "Unmute"),
                false => ("mic", "Mute"),
            };
            h_flex()
                .gap(px(14.))
                .child(
                    Button::new("group-call-mute")
                        .debug_selector(|| "group-call-mute".into())
                        .when(g.muted, |b| b.warning())
                        .when(we_speak, |b| b.border_2().border_color(p.accent))
                        .large()
                        .icon(glyph(mic, 17.))
                        .accessibility_label(said)
                        .tooltip(said)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_group_muted(cx))),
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
                    Button::new("group-call-leave")
                        .debug_selector(|| "group-call-leave".into())
                        .danger()
                        .large()
                        .icon(glyph("phone-off", 17.))
                        .accessibility_label("Leave")
                        .tooltip("Leave the call")
                        .on_click(cx.listener(|this, _, _, cx| this.leave_group_call(cx))),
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
            .id("group-call")
            .debug_selector(|| "group-call".into())
            .role(Role::Dialog)
            .aria_label(format!("Call in {}", g.title))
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
                    .when(g.up(), |d| d.child(hide)),
            )
            .child(avatar(&g.conversation_id, &g.title, picture, 64.))
            .child(
                label("call-title", Role::Heading, g.title.clone())
                    .aria_level(1)
                    .max_w_full()
                    .truncate()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(label("call-state", Role::Status, group_state(&g.call)).text_color(p.secondary))
            .when(g.up() && !g.call.others.is_empty(), |panel| {
                let list = v_flex()
                    .id("group-call-others")
                    .role(Role::List)
                    .aria_label("In the call");
                panel.child(
                    list.items_center()
                        .gap(px(4.))
                        .max_w_full()
                        .children(others)
                        .when(more > 0, |list| {
                            list.child(
                                label("group-call-more", Role::Label, format!("and {more} more"))
                                    .text_color(p.secondary)
                                    .text_size(px(12.)),
                            )
                        }),
                )
            });
        let panel = self
            .with_mic_problem(panel, p, cx)
            .child(div().h(px(8.)))
            .child(controls);
        Some(div().absolute().top(px(TOP)).right(px(12.)).child(panel))
    }

    /// A group's call ringing us: who rings, Decline and Accept.
    fn render_group_ring(&self, ring: &super::group::GroupRingView, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        if !self.calls.shown || !matches!(self.screen, Screen::Chats) {
            return None;
        }
        let picture = self
            .chats
            .iter()
            .find(|c| c.id == ring.conversation_id)
            .and_then(|c| c.avatar.as_deref())
            .and_then(|path| self.picture(path));
        let controls = h_flex()
            .w_full()
            .gap(px(12.))
            .child(
                Button::new("group-ring-decline")
                    .debug_selector(|| "group-ring-decline".into())
                    .danger()
                    .large()
                    .flex_1()
                    .icon(glyph("phone-off", 16.))
                    .label("Decline")
                    .on_click(cx.listener(|this, _, _, cx| this.decline_group_ring(cx))),
            )
            .child(
                Button::new("group-ring-accept")
                    .debug_selector(|| "group-ring-accept".into())
                    .success()
                    .large()
                    .flex_1()
                    .icon(glyph("phone", 16.))
                    .label("Accept")
                    .on_click(cx.listener(|this, _, _, cx| this.accept_group_ring(cx))),
            );
        let panel = card(p)
            .id("group-ring")
            .debug_selector(|| "group-ring".into())
            .role(Role::Dialog)
            .aria_label(format!("{} is calling {}", ring.sender, ring.title))
            .occlude()
            .w(px(320.))
            .items_center()
            .pt(px(24.))
            .child(avatar(&ring.conversation_id, &ring.title, picture, 64.))
            .child(
                label("call-title", Role::Heading, ring.title.clone())
                    .aria_level(1)
                    .max_w_full()
                    .truncate()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(label("call-state", Role::Status, format!("{} is calling", ring.sender)).text_color(p.secondary))
            .child(div().h(px(8.)))
            .child(controls);
        Some(div().absolute().top(px(TOP)).right(px(12.)).child(panel))
    }

    /// A group chat whose call is going without us: who's in it, and Join.
    pub(in crate::app) fn render_group_call_banner(
        &self,
        c: &Conversation,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (chat, peek) = self.calls.looked.as_ref()?;
        let in_it = self
            .calls
            .group
            .as_ref()
            .is_some_and(|g| g.conversation_id == c.id && g.up());
        if *chat != c.id || peek.joined.is_empty() || in_it {
            return None;
        }
        // us on our other devices aside: whoever else is in it (none else: no banner)
        let me = self.own_aci.as_deref();
        let names: Vec<String> = peek
            .joined
            .iter()
            .filter(|aci| Some(aci.as_str()) != me)
            .map(|aci| self.name(aci))
            .collect();
        let said = match names.as_slice() {
            [one] => format!("{one} is in a call"),
            [one, two] => format!("{one} and {two} are in a call"),
            [one, two, rest @ ..] => format!("{one}, {two} and {} more are in a call", rest.len()),
            [] => return None,
        };
        let id = c.id.clone();
        // one call at a time; its messages go only once Hush is connected
        let can_join = !self.any_call_up() && self.connection == ConnectionState::Online;
        Some(
            h_flex()
                .id("group-call-banner")
                .debug_selector(|| "group-call-banner".into())
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .gap(px(10.))
                .border_b_1()
                .border_color(p.separator)
                .child(icon("phone-call", 14., p.accent))
                .child(
                    label("group-call-going", Role::Status, said)
                        .flex_1()
                        .truncate()
                        .text_size(px(13.)),
                )
                .child(
                    Button::new("group-call-join")
                        .debug_selector(|| "group-call-join".into())
                        .success()
                        .small()
                        .label("Join")
                        .disabled(!can_join)
                        .on_click(cx.listener(move |this, _, _, cx| this.start_group_call(id.clone(), false, cx))),
                ),
        )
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
