//! 1:1 voice calls (the Mac app's `AppStore` calls and `CallWindow.swift`): Voice Call in a
//! person's chat, the call's panel over the chats (who, its state or duration, Accept and Decline,
//! mute, the microphone and the speaker, hang up), the ring and the missed-call notification. The
//! core runs the call (`Client::start_call`, `CoreEvent::CallChanged`). Voice only: no video.

use std::time::{Duration, Instant};

use async_compat::Compat;
use gpui_kit::*;
use sig_core::projection::{Conversation, ConversationKind};
use sig_core::{AudioDevices, CallEnd, CallPhase};

use super::{describe, Hush};
use crate::text;

mod group;
mod mic;
mod view;

/// How long a hang-up may take to come back as `Ended` before the call ends here anyway: a stopped
/// engine mustn't hold the user in a call they can't leave (`AppStore.hangupGrace`).
const HANGUP_GRACE: Duration = Duration::from_secs(5);
/// What the call says when the microphone is turned off for Hush.
const MIC_OFF: &str = "Hush can't use the microphone: they can't hear you.";
/// What the call says when there's no microphone at all.
const NO_MIC: &str = "No microphone found: they can't hear you.";
/// How long the ended call stays on show (`AppStore.endedLinger`).
const ENDED_LINGER: Duration = Duration::from_secs(3);

/// The one call (`AppStore.ActiveCall`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Call {
    /// Which call this is (`Calls.count`): a timer of an earlier one with the same person doesn't
    /// act on it.
    n: u64,
    conversation_id: String,
    title: String,
    phase: CallPhase,
    /// They called us.
    incoming: bool,
    /// From its first `Connected`: the duration counts from it.
    connected_at: Option<Instant>,
    muted: bool,
    /// Why it ended, shown briefly.
    ended: Option<CallEnd>,
}

impl Call {
    fn new(conversation_id: String, title: String, phase: CallPhase) -> Self {
        Self {
            n: 0,
            conversation_id,
            title,
            phase,
            incoming: phase == CallPhase::Incoming,
            connected_at: None,
            muted: false,
            ended: None,
        }
    }

    fn up(&self) -> bool {
        self.phase != CallPhase::Ended
    }

    /// Accept and Decline show: RingRTC takes an accept only once the call rings here (`Ringing`),
    /// and the core holds an earlier one until then.
    fn answerable(&self) -> bool {
        self.incoming && matches!(self.phase, CallPhase::Incoming | CallPhase::Ringing)
    }

    /// What the panel says under the name (`CallView.stateLine`).
    fn state(&self, now: Instant) -> String {
        match self.phase {
            CallPhase::Incoming => "Incoming voice call…".into(),
            CallPhase::Outgoing => "Calling…".into(),
            CallPhase::Ringing if self.incoming => "Incoming voice call".into(),
            CallPhase::Ringing => "Ringing…".into(),
            CallPhase::Connecting => "Connecting…".into(),
            CallPhase::Connected => match self.connected_at {
                Some(at) => {
                    let s = now.saturating_duration_since(at).as_secs();
                    format!("{}:{:02}", s / 60, s % 60)
                }
                None => "Connected".into(),
            },
            CallPhase::Ended => format!("Call over — {}", ended(self.ended)),
        }
    }
}

/// Why a call ended, as the panel says it (`CallView.wording`).
fn ended(reason: Option<CallEnd>) -> &'static str {
    match reason {
        Some(CallEnd::HungUp | CallEnd::RemoteHungUp) | None => "hung up",
        Some(CallEnd::AnsweredElsewhere) => "answered on your phone",
        Some(CallEnd::DeclinedElsewhere) => "declined on your phone",
        Some(CallEnd::Busy) => "busy",
        Some(CallEnd::NoAnswer) => "no answer",
        Some(CallEnd::Failed) => "the call failed",
    }
}

/// The caller gave up, or nobody could answer: a call we never took is missed then; not one we
/// declined, nor one our phone took (`AppStore.isMissed`).
fn missed(reason: CallEnd) -> bool {
    match reason {
        CallEnd::RemoteHungUp | CallEnd::NoAnswer | CallEnd::Failed => true,
        CallEnd::HungUp | CallEnd::AnsweredElsewhere | CallEnd::DeclinedElsewhere | CallEnd::Busy => false,
    }
}

/// A person one can call: a direct chat (the core refuses groups), not a phone number's, Note to
/// Self, a blocked chat or a request (`ConversationView.canCall`).
fn can_call(c: &Conversation, own_aci: Option<&str>) -> bool {
    let aci = c.id.strip_prefix("c:");
    c.kind == ConversationKind::Direct
        && !c.blocked
        && !c.message_request
        && aci.is_some_and(|aci| !aci.starts_with("PNI:") && Some(aci) != own_aci)
}

/// The call, its panel, its devices and its duration's clock.
#[derive(Default)]
pub(super) struct Calls {
    call: Option<Call>,
    /// The calls so far, which numbers them.
    count: u64,
    /// Its panel shows over the chats; hidden, the chat's call button brings it back.
    shown: bool,
    /// The microphones and speakers, read as the call starts.
    devices: Option<AudioDevices>,
    /// The system won't let Hush use the microphone (`mic`), as last read.
    mic_off: bool,
    /// Each second while the call is up: its duration drawn again, the microphone's access read.
    ticking: Option<Task<()>>,
    /// The group call joined, or just over (one call at a time, 1:1 or group).
    group: Option<group::GroupCallView>,
    /// The last look into a group chat's call (`look_into_call`), for its Join banner.
    looked: Option<(String, sig_core::GroupCallPeek)>,
    /// Looks asked for: only the latest one's answer shows (looks run side by side).
    looks: u64,
    /// A group's call ringing us.
    group_ring: Option<group::GroupRingView>,
}

/// What a `CallChanged` asks of the window besides the call's state.
#[derive(Debug, Default, PartialEq)]
struct Changed {
    /// A call came in: it rings.
    ring: bool,
    /// The ring stops: the call was answered or is over.
    unring: bool,
    /// A notification says we missed it.
    missed: bool,
    /// A new call: its devices are read.
    fresh: bool,
    /// It's over: it stays on show `ENDED_LINGER`, then goes.
    ended: bool,
    /// The core goes on with a call none is up for here (one ended here, the core not having
    /// confirmed): it's hung up.
    orphan: bool,
}

impl Calls {
    /// A call is up (not over).
    pub(super) fn up(&self) -> bool {
        self.call.as_ref().is_some_and(Call::up)
    }

    /// A new call: it never takes an earlier one's state, and its panel shows.
    fn begin(&mut self, chat: &str, title: String, phase: CallPhase) {
        self.count += 1;
        let n = self.count;
        self.call = Some(Call {
            n,
            ..Call::new(chat.to_owned(), title, phase)
        });
        self.devices = None;
        self.mic_off = false;
        self.shown = true;
    }

    /// `chat`'s call went to `phase` (`AppStore.callChanged`); `title` names a new one.
    fn changed(
        &mut self,
        chat: &str,
        title: String,
        phase: CallPhase,
        reason: Option<CallEnd>,
        now: Instant,
    ) -> Changed {
        let mut changed = Changed::default();
        let none_up = !self.up();
        // a state of a call that is over, or of another, isn't this one's
        let current = self.call.as_mut().filter(|c| c.conversation_id == chat && c.up());
        match phase {
            CallPhase::Ended => {
                changed.unring = true;
                let Some(call) = current else { return changed };
                changed.missed = call.incoming && call.connected_at.is_none() && reason.is_some_and(missed);
                call.phase = phase;
                call.ended = reason;
                // said even with its panel hidden: the microphone is off now
                self.shown = true;
                changed.ended = true;
            }
            CallPhase::Incoming | CallPhase::Outgoing => {
                match current {
                    Some(call) => call.phase = phase,
                    None => {
                        self.begin(chat, title, phase);
                        changed.fresh = true;
                    }
                }
                self.shown = true;
                changed.ring = phase == CallPhase::Incoming;
            }
            CallPhase::Ringing | CallPhase::Connecting | CallPhase::Connected => {
                changed.orphan = none_up;
                let Some(call) = current else { return changed };
                call.phase = phase;
                if phase == CallPhase::Connected {
                    changed.unring = true;
                    call.connected_at.get_or_insert(now);
                }
            }
        }
        changed
    }
}

impl Hush {
    /// A call changed state (`CoreEvent::CallChanged`).
    pub(super) fn call_changed(
        &mut self,
        chat: String,
        phase: CallPhase,
        reason: Option<CallEnd>,
        cx: &mut Context<Self>,
    ) {
        let title = self.call_title(&chat);
        let now = cx.background_executor().now();
        let changed = self.calls.changed(&chat, title, phase, reason, now);
        let title = self.calls.call.as_ref().map_or_else(String::new, |c| c.title.clone());
        if changed.unring {
            self.unring(&chat, cx);
        }
        if changed.ring {
            self.ring(&chat, &title, cx);
        }
        if changed.missed {
            self.missed_call(&chat, &title, cx);
        }
        if changed.fresh {
            self.read_call_devices(cx);
        }
        if changed.ended {
            self.linger_ended_call(cx);
        }
        if changed.orphan {
            tracing::warn!(?phase, "the core went on with a call ended here: hung up");
            self.hang_up_in_core();
        }
        self.check_mic(cx);
        self.keep_call_ticking(cx);
        cx.notify();
    }

    /// Whom a call is with: their chat's name, else their name or short id.
    fn call_title(&self, chat: &str) -> String {
        let listed = self.chats.iter().find(|c| c.id == chat);
        let me = self.own_aci.as_deref();
        listed.map_or_else(
            || self.name(chat.strip_prefix("c:").unwrap_or(chat)),
            |c| text::title(c, me),
        )
    }

    /// Calls the person of chat `chat` (`AppStore.startCall`): its panel shows at once, so a second
    /// click can't start a second call before the core answers.
    pub(super) fn start_call(&mut self, chat: String, cx: &mut Context<Self>) {
        if self.calls.up() {
            return self.call_failed("You're already in a call.".into(), cx);
        }
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        if let Err(e) = client.start_call(chat.clone()) {
            return self.call_failed(format!("Couldn't start the call: {}", describe(&e)), cx);
        }
        let title = self.call_title(&chat);
        self.calls.begin(&chat, title, CallPhase::Outgoing);
        self.read_call_devices(cx);
        cx.notify();
    }

    pub(super) fn call_failed(&mut self, why: String, cx: &mut Context<Self>) {
        tracing::warn!(error = %why, "a call action failed");
        self.error = Some(why);
        cx.notify();
    }

    /// Asks the core to hang up whatever call it has, for one ended here.
    fn hang_up_in_core(&self) {
        let hung_up = self.client.as_ref().map(|c| c.hangup_call());
        if let Some(Err(e)) = hung_up {
            tracing::warn!(error = %e, "a call ended here couldn't be hung up in the core");
        }
    }

    pub(super) fn accept_call(&mut self, cx: &mut Context<Self>) {
        if !self.calls.up() {
            return self.call_failed("That call is over.".into(), cx);
        }
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        if let Err(e) = client.accept_call() {
            self.call_failed(format!("Couldn't accept the call: {}", describe(&e)), cx);
        }
    }

    /// Accept or Decline on the ring of `chat`'s call: for that call only, as another chat's may
    /// ring since. Accept brings it up, its chat under the call's panel (Hush was asked to the front:
    /// where the system only flags it, it's there once Hush is).
    pub(super) fn answer_ring(&mut self, chat: String, accept: bool, window: &mut Window, cx: &mut Context<Self>) {
        // a group's call ringing: Accept joins it, Decline declines it
        if self
            .calls
            .group_ring
            .as_ref()
            .is_some_and(|r| r.conversation_id == chat)
        {
            if !accept {
                return self.decline_group_ring(cx);
            }
            self.chat_seen(&chat, cx);
            self.select(chat, window, cx);
            return self.accept_group_ring(cx);
        }
        let ringing = self
            .calls
            .call
            .as_ref()
            .is_some_and(|c| c.conversation_id == chat && c.up());
        if !accept {
            if ringing {
                self.hangup_call(cx);
            }
            return;
        }
        if !ringing {
            return self.call_failed("That call is over.".into(), cx);
        }
        self.chat_seen(&chat, cx);
        self.select(chat, window, cx);
        self.show_call(true, cx);
        self.accept_call(cx);
    }

    /// Hangs up, or declines while it rings (`AppStore.hangupCall`). If the core doesn't say it
    /// ended within `HANGUP_GRACE`, it ends here anyway.
    pub(super) fn hangup_call(&mut self, cx: &mut Context<Self>) {
        let Some((n, chat)) = self
            .calls
            .call
            .as_ref()
            .filter(|c| c.up())
            .map(|c| (c.n, c.conversation_id.clone()))
        else {
            return;
        };
        self.unring(&chat, cx);
        let Some(client) = self.client.clone() else {
            return self.end_call_here(cx);
        };
        if let Err(e) = client.hangup_call() {
            self.call_failed(format!("Couldn't hang up: {}", describe(&e)), cx);
            return self.end_call_here(cx);
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HANGUP_GRACE).await;
            let _ = this.update(cx, |app, cx| {
                // this call, not a next one
                if app.calls.call.as_ref().is_some_and(|c| c.n == n && c.up()) {
                    app.call_failed("The call didn't end; the call engine may have stopped.".into(), cx);
                    // one hung up as it started may only now be the core's
                    app.hang_up_in_core();
                    app.end_call_here(cx);
                }
            });
        })
        .detach();
    }

    /// Ends the call that is up without the core, as failed.
    fn end_call_here(&mut self, cx: &mut Context<Self>) {
        let Some(call) = self.calls.call.as_mut().filter(|c| c.up()) else {
            return;
        };
        call.phase = CallPhase::Ended;
        call.ended = Some(CallEnd::Failed);
        self.keep_call_ticking(cx);
        self.linger_ended_call(cx);
        cx.notify();
    }

    /// The ended call stays on show `ENDED_LINGER`, then goes, unless another call came meanwhile.
    fn linger_ended_call(&mut self, cx: &mut Context<Self>) {
        let ended = self.calls.call.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ENDED_LINGER).await;
            let _ = this.update(cx, |app, cx| {
                if app.calls.call == ended {
                    app.dismiss_call(cx);
                }
            });
        })
        .detach();
    }

    /// Close, or the ended call shown long enough: its panel goes.
    pub(super) fn dismiss_call(&mut self, cx: &mut Context<Self>) {
        if self.calls.call.as_ref().is_some_and(|c| !c.up()) {
            self.calls.call = None;
            // a group call may have come meanwhile, its devices read
            if !self.any_call_up() {
                self.calls.devices = None;
            }
            cx.notify();
        }
    }

    /// Mutes or unmutes our microphone; the button shows it once the core took it.
    pub(super) fn toggle_call_muted(&mut self, cx: &mut Context<Self>) {
        let Some(muted) = self.calls.call.as_ref().filter(|c| c.up()).map(|c| !c.muted) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        match client.set_call_muted(muted) {
            Ok(()) => {
                if let Some(call) = &mut self.calls.call {
                    call.muted = muted;
                }
                cx.notify();
            }
            Err(e) => self.call_failed(format!("Couldn't change the microphone: {}", describe(&e)), cx),
        }
    }

    /// Switches the call's microphone (`input`) or speaker to the device `id`.
    /// shortcut: ticked once asked; a switch the core then fails is said in the banner only, the
    /// tick staying on the device not in use. Have the core answer the switch if that matters.
    pub(super) fn set_call_device(&mut self, input: bool, id: String, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        let set = match input {
            true => client.set_call_audio_input(id.clone()),
            false => client.set_call_audio_output(id.clone()),
        };
        match set {
            Ok(()) => {
                if let Some(d) = &mut self.calls.devices {
                    *(if input {
                        &mut d.current_input
                    } else {
                        &mut d.current_output
                    }) = Some(id);
                }
                cx.notify();
            }
            Err(e) => {
                let device = if input { "microphone" } else { "speaker" };
                self.call_failed(format!("Couldn't switch the {device}: {}", describe(&e)), cx)
            }
        }
    }

    /// Shows or hides the call's panel; hidden mid-call, the chat's call button brings it back.
    pub(super) fn show_call(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.calls.shown = shown && (self.calls.call.is_some() || self.calls.group.is_some());
        cx.notify();
    }

    /// Why the other side can't hear us, while the call is up: the microphone turned off for Hush,
    /// or none at all.
    pub(super) fn mic_problem(&self) -> Option<&'static str> {
        if !self.any_call_up() {
            return None;
        }
        if self.calls.mic_off {
            return Some(MIC_OFF);
        }
        // speakers but no microphone: a list still filling (the engine reads the system's as it
        // opens) or that failed to read has neither
        let none = self
            .calls
            .devices
            .as_ref()
            .is_some_and(|d| d.inputs.is_empty() && !d.outputs.is_empty());
        none.then_some(NO_MIC)
    }

    /// Reads again whether the system lets Hush use the microphone: it can change mid-call (macOS
    /// asks as the call opens it, and the setting can be changed any time).
    fn check_mic(&mut self, cx: &mut Context<Self>) {
        if !self.any_call_up() {
            self.calls.mic_off = false;
            return;
        }
        let read = mic::allowed(cx.background_executor());
        cx.spawn(async move |this, cx| {
            let off = !read.await;
            let _ = this.update(cx, |app, cx| {
                if app.any_call_up() && off != app.calls.mic_off {
                    app.calls.mic_off = off;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A call is up, 1:1 or group.
    pub(super) fn any_call_up(&self) -> bool {
        self.calls.up() || self.group_call_up()
    }

    /// The microphones and speakers the call can use, read from the core.
    fn read_call_devices(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        cx.spawn(async move |this, cx| {
            let devices = Compat::new(client.call_audio_devices()).await;
            let _ = this.update(cx, |app, cx| match devices {
                // the call may have ended meanwhile
                Ok(mut devices) if app.any_call_up() => {
                    // read again (no microphone listed yet): the speaker chosen stays
                    let chosen = app.calls.devices.take().and_then(|d| d.current_output);
                    devices.current_output = chosen.or(devices.current_output);
                    app.calls.devices = Some(devices);
                    cx.notify();
                }
                Ok(_) => {}
                // the menus stay empty
                Err(e) => tracing::warn!(error = %e, "the call's devices didn't read"),
            });
        })
        .detach();
    }

    /// Each second while the call is up: the duration is drawn again, and the microphone's access
    /// read again.
    fn keep_call_ticking(&mut self, cx: &mut Context<Self>) {
        let up = self.any_call_up();
        if up == self.calls.ticking.is_some() {
            return;
        }
        self.calls.ticking = up.then(|| {
            cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let ticked = this.update(cx, |app, cx| {
                    app.check_mic(cx);
                    // none listed yet (or a microphone plugged in since)
                    if app.calls.devices.as_ref().is_some_and(|d| d.inputs.is_empty()) {
                        app.read_call_devices(cx);
                    }
                    if app.calls.call.as_ref().is_some_and(|c| c.phase == CallPhase::Connected) {
                        cx.notify(); // the duration
                    }
                });
                if ticked.is_err() {
                    break;
                }
            })
        });
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s call with Ana in `phase`: ringing here, ringing there, two minutes in and
    /// muted, or over.
    pub(super) fn demo_call(&mut self, phase: CallPhase, cx: &mut Context<Self>) {
        let ana = format!("c:{}", crate::demo::ANA);
        let steps: &[CallPhase] = match phase {
            CallPhase::Incoming => &[CallPhase::Incoming],
            CallPhase::Ended => &[CallPhase::Outgoing, CallPhase::Ended],
            phase => &[CallPhase::Outgoing, phase],
        };
        for &step in steps {
            let reason = (step == CallPhase::Ended).then_some(CallEnd::NoAnswer);
            self.call_changed(ana.clone(), step, reason, cx);
        }
        let now = cx.background_executor().now();
        if let Some(call) = self.calls.call.as_mut().filter(|c| c.phase == CallPhase::Connected) {
            call.connected_at = now.checked_sub(Duration::from_secs(125));
            call.muted = true;
        }
        self.calls.devices = Some(crate::demo::audio_devices());
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use sig_core::projection::Conversation;
    use sig_core::{CallEnd, CallPhase};

    use super::super::tests::chat;
    use super::{can_call, Call, Calls, Changed};

    const ANA: &str = "c:ana";

    fn changed(calls: &mut Calls, chat: &str, phase: CallPhase, reason: Option<CallEnd>, now: Instant) -> Changed {
        calls.changed(chat, "Ana".into(), phase, reason, now)
    }

    fn call(calls: &Calls) -> &Call {
        calls.call.as_ref().expect("a call")
    }

    #[test]
    fn an_incoming_call_rings_until_it_connects_then_ends() {
        let (mut calls, now) = (Calls::default(), Instant::now());
        let rang = changed(&mut calls, ANA, CallPhase::Incoming, None, now);
        assert_eq!(
            rang,
            Changed {
                ring: true,
                fresh: true,
                ..Default::default()
            }
        );
        assert!(call(&calls).incoming && call(&calls).answerable());
        assert!(calls.shown, "its panel shows");
        assert_eq!(
            changed(&mut calls, ANA, CallPhase::Connecting, None, now),
            Changed::default()
        );
        assert_eq!(call(&calls).phase, CallPhase::Connecting);
        assert!(!call(&calls).answerable());

        let later = now + Duration::from_secs(2);
        let connected = changed(&mut calls, ANA, CallPhase::Connected, None, later);
        assert_eq!(
            connected,
            Changed {
                unring: true,
                ..Default::default()
            }
        );
        assert_eq!(call(&calls).connected_at, Some(later), "the duration counts from here");
        // a second Connected (a reconnect) doesn't start it again
        changed(
            &mut calls,
            ANA,
            CallPhase::Connected,
            None,
            later + Duration::from_secs(9),
        );
        assert_eq!(call(&calls).connected_at, Some(later));

        calls.shown = false;
        let over = changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), later);
        assert_eq!(
            over,
            Changed {
                unring: true,
                ended: true,
                ..Default::default()
            },
            "answered: not missed"
        );
        assert_eq!(
            (call(&calls).phase, call(&calls).ended),
            (CallPhase::Ended, Some(CallEnd::RemoteHungUp))
        );
        assert!(calls.shown, "how it ended is said, its panel hidden or not");
        assert!(!calls.up());
    }

    #[test]
    fn an_incoming_call_stays_answerable_while_it_rings_here() {
        let (mut calls, now) = (Calls::default(), Instant::now());
        changed(&mut calls, ANA, CallPhase::Incoming, None, now);
        changed(&mut calls, ANA, CallPhase::Ringing, None, now);
        assert_eq!(call(&calls).phase, CallPhase::Ringing);
        assert!(call(&calls).answerable());
        assert_eq!(call(&calls).state(now), "Incoming voice call");
    }

    #[test]
    fn a_new_call_after_an_ended_one_starts_afresh() {
        let (mut calls, now) = (Calls::default(), Instant::now());
        changed(&mut calls, ANA, CallPhase::Incoming, None, now);
        changed(&mut calls, ANA, CallPhase::Connected, None, now);
        calls.muted_for_test();
        changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), now);
        // the ended one is still on show
        let again = changed(&mut calls, "c:bob", CallPhase::Outgoing, None, now);
        assert!(again.fresh && !again.ring);
        let bob = call(&calls);
        assert_eq!(bob.conversation_id, "c:bob");
        assert!(!bob.incoming && !bob.muted);
        assert_eq!((bob.connected_at, bob.ended), (None, None));
        // and the same person's new call too
        changed(&mut calls, "c:bob", CallPhase::Ended, Some(CallEnd::Busy), now);
        assert!(changed(&mut calls, "c:bob", CallPhase::Incoming, None, now).fresh);
        assert_eq!(call(&calls).ended, None);
    }

    #[test]
    fn a_call_the_caller_gave_up_on_is_missed_but_not_one_declined_or_taken_elsewhere() {
        let now = Instant::now();
        let end = |reason| {
            let mut calls = Calls::default();
            changed(&mut calls, ANA, CallPhase::Incoming, None, now);
            changed(&mut calls, ANA, CallPhase::Ended, Some(reason), now).missed
        };
        assert!(end(CallEnd::RemoteHungUp));
        assert!(end(CallEnd::NoAnswer));
        assert!(end(CallEnd::Failed));
        assert!(!end(CallEnd::HungUp), "declined here");
        assert!(!end(CallEnd::AnsweredElsewhere));
        assert!(!end(CallEnd::DeclinedElsewhere));
        assert!(!end(CallEnd::Busy));

        // nor one that connected, nor one we made
        let mut calls = Calls::default();
        changed(&mut calls, ANA, CallPhase::Incoming, None, now);
        changed(&mut calls, ANA, CallPhase::Connected, None, now);
        assert!(!changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), now).missed);
        let mut calls = Calls::default();
        changed(&mut calls, ANA, CallPhase::Outgoing, None, now);
        assert!(!changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::NoAnswer), now).missed);
    }

    #[test]
    fn a_state_of_no_call_up_is_hung_up_and_one_of_another_changes_nothing() {
        let (mut calls, now) = (Calls::default(), Instant::now());
        let orphan = Changed {
            orphan: true,
            ..Default::default()
        };
        assert_eq!(
            changed(&mut calls, ANA, CallPhase::Connected, None, now),
            orphan,
            "the core's call none is up for here is hung up"
        );
        assert!(calls.call.is_none(), "a connect without a ring or a start");
        let stale = changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), now);
        assert!(!stale.missed && !stale.ended && calls.call.is_none());

        changed(&mut calls, ANA, CallPhase::Incoming, None, now);
        let other = changed(&mut calls, "c:bob", CallPhase::Ended, Some(CallEnd::RemoteHungUp), now);
        assert!(!other.missed && !other.ended);
        let bobs = changed(&mut calls, "c:bob", CallPhase::Connected, None, now);
        assert_eq!(bobs, Changed::default(), "not with Ana's call up");
        assert_eq!(
            (call(&calls).conversation_id.as_str(), call(&calls).phase),
            (ANA, CallPhase::Incoming)
        );
        // an end of the one that is over already says nothing again
        changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), now);
        let again = changed(&mut calls, ANA, CallPhase::Ended, Some(CallEnd::RemoteHungUp), now);
        assert!(!again.missed && !again.ended);
        // ended here while the core went on with it
        assert_eq!(changed(&mut calls, ANA, CallPhase::Connected, None, now), orphan);
        assert_eq!(call(&calls).phase, CallPhase::Ended);
    }

    #[test]
    fn the_panel_says_the_state_the_duration_or_how_it_ended() {
        let now = Instant::now();
        let mut ours = Call::new(ANA.into(), "Ana".into(), CallPhase::Outgoing);
        let said = |phase, c: &mut Call| {
            c.phase = phase;
            c.state(now)
        };
        assert_eq!(said(CallPhase::Outgoing, &mut ours), "Calling…");
        assert_eq!(said(CallPhase::Ringing, &mut ours), "Ringing…");
        assert!(!ours.answerable(), "ours never offers Accept");
        assert_eq!(said(CallPhase::Connecting, &mut ours), "Connecting…");
        assert_eq!(said(CallPhase::Connected, &mut ours), "Connected");
        ours.connected_at = now.checked_sub(Duration::from_secs(125));
        assert_eq!(ours.state(now), "2:05");
        ours.connected_at = Some(now);
        assert_eq!(ours.state(now), "0:00");
        let theirs = Call::new(ANA.into(), "Ana".into(), CallPhase::Incoming);
        assert_eq!(theirs.state(now), "Incoming voice call…");

        let over = |reason| {
            let mut c = Call::new(ANA.into(), "Ana".into(), CallPhase::Ended);
            c.ended = reason;
            c.state(now)
        };
        assert_eq!(over(Some(CallEnd::HungUp)), "Call over — hung up");
        assert_eq!(over(Some(CallEnd::RemoteHungUp)), "Call over — hung up");
        assert_eq!(over(None), "Call over — hung up");
        assert_eq!(
            over(Some(CallEnd::AnsweredElsewhere)),
            "Call over — answered on your phone"
        );
        assert_eq!(
            over(Some(CallEnd::DeclinedElsewhere)),
            "Call over — declined on your phone"
        );
        assert_eq!(over(Some(CallEnd::Busy)), "Call over — busy");
        assert_eq!(over(Some(CallEnd::NoAnswer)), "Call over — no answer");
        assert_eq!(over(Some(CallEnd::Failed)), "Call over — the call failed");
    }

    #[test]
    fn only_a_person_can_be_called() {
        let me = Some("me");
        assert!(can_call(&chat("c:ana", "Ana"), me));
        assert!(!can_call(&chat("g:01", "Family"), me), "the core refuses groups");
        assert!(!can_call(&chat("c:PNI:p", "By number"), me));
        assert!(!can_call(&chat("c:me", "Me"), me), "Note to Self");
        let blocked = Conversation {
            blocked: true,
            ..chat("c:ana", "Ana")
        };
        let request = Conversation {
            message_request: true,
            ..chat("c:ana", "Ana")
        };
        assert!(!can_call(&blocked, me));
        assert!(!can_call(&request, me));
    }

    impl Calls {
        fn muted_for_test(&mut self) {
            if let Some(c) = &mut self.call {
                c.muted = true;
            }
        }
    }
}

/// Calls in a real (headless) window: `cargo test -p hush-desktop --features snapshot`. No call is
/// placed: the core's events are made up, and a core, where there is one, isn't linked.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui_kit::{gpui, Entity, Modifiers, SystemNotificationResponse, TestAppContext, VisualTestContext};
    use sig_core::{CallEnd, CallPhase, CoreEvent};

    use super::super::attach::window_tests::with_core;
    use super::super::notifications::{responses, APP_ID};
    use super::super::settings::NotificationContent;
    use super::super::view::window_tests::open;
    use super::super::Hush;
    use super::{ENDED_LINGER, HANGUP_GRACE, MIC_OFF, NO_MIC};
    use crate::demo::{ANA, BOGDAN};
    use crate::Demo;

    fn ana() -> String {
        format!("c:{ANA}")
    }

    /// Ana's call goes to `phase`, as the core would say.
    fn event(hush: &Entity<Hush>, phase: CallPhase, reason: Option<CallEnd>, cx: &mut VisualTestContext) {
        let conversation_id = ana();
        let event = CoreEvent::CallChanged {
            conversation_id,
            phase,
            reason,
        };
        hush.update(cx, |app, cx| app.handle(event, cx));
        cx.run_until_parked();
    }

    fn drawn(id: &'static str, cx: &mut VisualTestContext) -> bool {
        cx.debug_bounds(id).is_some()
    }

    fn click(id: &'static str, cx: &mut VisualTestContext) {
        let at = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} isn't drawn"));
        cx.simulate_click(at.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn state(hush: &Entity<Hush>, cx: &mut VisualTestContext) -> Option<String> {
        hush.read_with(cx, |app, cx| {
            let call = app.calls.call.as_ref()?;
            Some(call.state(cx.background_executor().now()))
        })
    }

    fn error(hush: &Entity<Hush>, cx: &mut VisualTestContext) -> Option<String> {
        hush.update(cx, |app, _| app.error.take())
    }

    /// Ana's chat open, behind other windows, with a core that isn't linked in a data folder of its
    /// own (removed by the caller).
    fn with_unlinked_core(name: &str, cx: &mut TestAppContext) -> (VisualTestContext, Entity<Hush>, PathBuf) {
        let (mut cx, hush) = open(Demo::Events, cx);
        // the test platform shows no notification without it, as Windows wouldn't
        cx.update(|_, cx| cx.set_app_identity(APP_ID, "Hush"));
        cx.deactivate_window();
        let data = std::env::temp_dir().join(format!("hush-desktop-calls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        with_core(&hush, &data, &mut cx);
        cx.executor().allow_parking();
        (cx, hush, data)
    }

    /// A call says when the other side can't hear us: the microphone turned off for Hush (with the
    /// way to its setting, on macOS), seen as the call starts and while it's up, or no microphone.
    #[gpui::test]
    fn a_call_says_when_hush_cant_use_the_microphone(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Events, cx);
        let problem = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.mic_problem());
        super::mic::ALLOWED.set(Some(false));
        event(&hush, CallPhase::Outgoing, None, &mut cx);
        assert_eq!(problem(&cx), Some(MIC_OFF));
        assert!(drawn("call-mic-problem", &mut cx));
        assert_eq!(drawn("call-mic-settings", &mut cx), cfg!(target_os = "macos"));

        // turned on in the settings meanwhile: gone within a second
        super::mic::ALLOWED.set(Some(true));
        event(&hush, CallPhase::Connected, None, &mut cx);
        super::mic::ALLOWED.set(Some(false));
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(problem(&cx), Some(MIC_OFF), "turned off mid-call: said within a second");
        super::mic::ALLOWED.set(Some(true));
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(problem(&cx), None);
        assert!(!drawn("call-mic-problem", &mut cx));

        // a list still filling (the engine reads the system's as it opens): nothing said yet
        hush.update(&mut cx, |app, _| {
            app.calls.devices = Some(sig_core::AudioDevices {
                inputs: vec![],
                outputs: vec![],
                current_input: None,
                current_output: None,
            })
        });
        assert_eq!(problem(&cx), None);
        // no microphone at all
        let speaker = sig_core::AudioDevice {
            id: "s".into(),
            name: "Speakers".into(),
        };
        hush.update(&mut cx, |app, cx| {
            app.calls.devices = Some(sig_core::AudioDevices {
                inputs: vec![],
                outputs: vec![speaker],
                current_input: None,
                current_output: Some("s".into()),
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(problem(&cx), Some(NO_MIC));
        assert!(drawn("call-mic-problem", &mut cx) && !drawn("call-mic-settings", &mut cx));
        event(&hush, CallPhase::Ended, Some(CallEnd::HungUp), &mut cx);
        assert_eq!(problem(&cx), None, "over: nothing to hear");
    }

    /// Like a normal chat app, the ring's notification answers or declines the call: Accept brings
    /// Hush up on the call, Decline leaves Hush where it is.
    #[gpui::test]
    fn the_rings_notification_answers_or_declines_the_call(cx: &mut TestAppContext) {
        let (mut cx, hush, data) = with_unlinked_core("ring-buttons", cx);
        // as `main` does: the notifications' buttons reach the window
        cx.update(|window, cx| responses(window.window_handle(), hush.downgrade(), cx));
        let ring = |cx: &VisualTestContext| {
            let shown = cx.delivered_system_notifications();
            shown
                .iter()
                .find(|n| n.tag.ends_with("|call"))
                .map(|n| n.tag.to_string())
        };
        let press = |tag: &str, action: &str, cx: &mut VisualTestContext| {
            cx.simulate_system_notification_response(SystemNotificationResponse {
                tag: tag.to_owned().into(),
                action_id: Some(action.to_owned().into()),
            });
            cx.run_until_parked();
        };
        let in_front = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.window_active);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        let buttons: Vec<_> = cx.shown_system_notifications()[0]
            .actions
            .iter()
            .map(|a| a.label.to_string())
            .collect();
        assert_eq!(buttons, ["Accept", "Decline"]);

        let tag = ring(&cx).unwrap();
        press(&tag, "decline", &mut cx);
        assert_eq!(ring(&cx), None, "the ring stops");
        assert!(!in_front(&cx), "Hush stays behind");
        // hung up as the panel's Decline does: this core never confirms it, so it ends here
        cx.executor().advance_clock(HANGUP_GRACE);
        cx.run_until_parked();
        assert_eq!(
            error(&hush, &mut cx).as_deref(),
            Some("The call didn't end; the call engine may have stopped.")
        );
        cx.executor().advance_clock(ENDED_LINGER);
        cx.run_until_parked();

        // from another chat: Accept brings Hush up on the call's, under its panel
        cx.update(|window, cx| hush.update(cx, |app, cx| app.select("g:01".into(), window, cx)));
        cx.deactivate_window();
        event(&hush, CallPhase::Incoming, None, &mut cx);
        let tag = ring(&cx).unwrap();
        // its panel hidden, and no core to answer with: Accept says so, as it asks the core
        hush.update(&mut cx, |app, cx| app.show_call(false, cx));
        let core = hush.update(&mut cx, |app, _| app.client.take());
        press(&tag, "accept", &mut cx);
        assert_eq!(
            error(&hush, &mut cx).as_deref(),
            Some("Hush isn't running."),
            "asked to accept"
        );
        hush.update(&mut cx, |app, _| app.client = core);
        assert!(in_front(&cx));
        assert_eq!(hush.read_with(&cx, |app, _| app.selected.clone()), Some(ana()));
        assert!(drawn("call", &mut cx), "its panel brought back");

        // pressed once the call is over: nothing is answered
        event(&hush, CallPhase::Ended, Some(CallEnd::RemoteHungUp), &mut cx);
        press(&tag, "accept", &mut cx);
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("That call is over."));
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// The Family group's call goes to `call`, as the core would say.
    fn group_event(hush: &Entity<Hush>, call: sig_core::GroupCall, cx: &mut VisualTestContext) {
        let event = CoreEvent::GroupCallChanged {
            conversation_id: "g:01".into(),
            call,
        };
        hush.update(cx, |app, cx| app.handle(event, cx));
        cx.run_until_parked();
    }

    fn group_state(hush: &Entity<Hush>, cx: &mut VisualTestContext) -> Option<String> {
        hush.read_with(cx, |app, _| {
            app.calls.group.as_ref().map(|g| super::group::group_state(&g.call))
        })
    }

    /// A group call's panel: who else is in it (the muted and the speaking marked), mute and
    /// Leave; once over, why, then it goes by itself.
    #[gpui::test]
    fn a_group_calls_panel_shows_who_is_in_it_and_goes_once_over(cx: &mut TestAppContext) {
        use sig_core::{GroupCall, GroupCallConnection, GroupCallEnd, GroupCallJoin, GroupCallMember};
        let (mut cx, hush) = open(Demo::Events, cx);
        cx.update(|window, cx| hush.update(cx, |app, cx| app.select("g:01".into(), window, cx)));
        cx.run_until_parked();
        assert!(drawn("call-button", &mut cx), "a group can be called");
        let member = |aci: &str, muted| GroupCallMember { aci: aci.into(), muted };
        let joined = GroupCall {
            join: GroupCallJoin::Joined,
            connection: GroupCallConnection::Connected,
            others: vec![member(ANA, true), member(BOGDAN, false)],
            speaking: [BOGDAN.into()].into(),
            ended: None,
        };
        group_event(&hush, joined, &mut cx);
        for id in [
            "group-call",
            "group-call-member-0",
            "group-call-muted-0",
            "group-call-speaking-1",
            "group-call-mute",
            "group-call-leave",
            "call-speaker",
            "call-microphone",
        ] {
            assert!(drawn(id, &mut cx), "{id}");
        }
        assert!(!drawn("group-call-muted-1", &mut cx) && !drawn("group-call-speaking-0", &mut cx));
        assert_eq!(group_state(&hush, &mut cx).as_deref(), Some("2 others in the call"));
        click("call-hide", &mut cx);
        assert!(!drawn("group-call", &mut cx), "hidden mid-call");
        click("call-button", &mut cx);
        assert!(drawn("group-call", &mut cx), "brought back");

        // hidden as it ends (left on the phone, say): how it ended is said all the same
        click("call-hide", &mut cx);
        let left = GroupCall {
            ended: Some(GroupCallEnd::Left),
            ..GroupCall::default()
        };
        group_event(&hush, left, &mut cx);
        assert!(drawn("group-call-close", &mut cx) && !drawn("group-call-leave", &mut cx));
        assert_eq!(group_state(&hush, &mut cx).as_deref(), Some("You left the call"));
        cx.executor().advance_clock(ENDED_LINGER);
        cx.run_until_parked();
        assert!(!drawn("group-call", &mut cx), "it went by itself");

        // Leave that can't reach the core (none here) ends it here: no one is held in a call
        group_event(&hush, GroupCall::default(), &mut cx);
        click("group-call-leave", &mut cx);
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("Hush isn't running."));
        assert_eq!(group_state(&hush, &mut cx).as_deref(), Some("The call failed"));
        assert!(drawn("group-call-close", &mut cx));
    }

    /// A group's call rings as a 1:1 call does: its panel and a notification with Accept and
    /// Decline. Decline stops it; another ring's end doesn't; one the caller gives up is missed;
    /// Accept joins the call.
    #[gpui::test]
    fn a_group_call_rings_and_is_declined_missed_or_answered(cx: &mut TestAppContext) {
        use sig_core::GroupRingState;
        let (mut cx, hush, data) = with_unlinked_core("group-ring", cx);
        let ring = |ring_id: i64, state, cx: &mut VisualTestContext| {
            let event = CoreEvent::GroupRing {
                conversation_id: "g:01".into(),
                ring_id,
                sender_aci: ANA.into(),
                state,
            };
            hush.update(cx, |app, cx| app.handle(event, cx));
            cx.run_until_parked();
        };
        let said = |cx: &VisualTestContext| cx.shown_system_notifications().last().map(|n| n.body.to_string());
        let ringing = |cx: &VisualTestContext| {
            let shown = cx.delivered_system_notifications();
            shown.iter().any(|n| n.tag.ends_with("|call"))
        };

        ring(1, GroupRingState::Ringing, &mut cx);
        assert!(drawn("group-ring", &mut cx) && ringing(&cx));
        assert_eq!(said(&cx).as_deref(), Some("Incoming group call"));
        click("group-ring-decline", &mut cx);
        assert!(!drawn("group-ring", &mut cx) && !ringing(&cx), "declined");
        // RingRTC times out every ring a minute on, declined or not: that's no missed call
        let shown = |cx: &VisualTestContext| cx.shown_system_notifications().len();
        let before = shown(&cx);
        ring(1, GroupRingState::Missed, &mut cx);
        assert_eq!(shown(&cx), before, "nothing said of a ring declined");

        ring(2, GroupRingState::Ringing, &mut cx);
        ring(3, GroupRingState::Stopped, &mut cx);
        assert!(drawn("group-ring", &mut cx), "another ring's end");
        ring(2, GroupRingState::Missed, &mut cx);
        assert!(!drawn("group-ring", &mut cx) && !ringing(&cx));
        assert_eq!(said(&cx).as_deref(), Some("Missed group call"));

        ring(4, GroupRingState::Ringing, &mut cx);
        // another group's ring meanwhile: this one rings on
        let other = CoreEvent::GroupRing {
            conversation_id: format!("g:{}", "09".repeat(32)),
            ring_id: 5,
            sender_aci: ANA.into(),
            state: GroupRingState::Ringing,
        };
        hush.update(&mut cx, |app, cx| app.handle(other, cx));
        cx.run_until_parked();
        let ringing_chat = hush.read_with(&cx, |app, _| {
            app.calls.group_ring.as_ref().map(|r| r.conversation_id.clone())
        });
        assert_eq!(ringing_chat.as_deref(), Some("g:01"));
        click("group-ring-accept", &mut cx);
        // this core isn't linked: joining says so
        assert!(error(&hush, &mut cx).is_some_and(|e| e.starts_with("Couldn't join the call")));
        assert!(!drawn("group-ring", &mut cx) && !ringing(&cx), "answered");
        let before = shown(&cx);
        ring(4, GroupRingState::Missed, &mut cx);
        assert_eq!(shown(&cx), before, "nothing said of a ring answered");
        // only the ring missed shows in the chat, not those declined or answered: the core records
        // in order, so once a later record shows, any of theirs would have
        let client = hush.read_with(&cx, |app, _| app.client.clone()).expect("a core");
        let events = |chat: &str| {
            let read = futures::executor::block_on(async_compat::Compat::new(client.chat_events(chat.into(), 0)));
            read.unwrap()
                .into_iter()
                .map(|e| (e.kind, e.author))
                .collect::<Vec<_>>()
        };
        client.missed_group_ring("g:02".into(), BOGDAN.into()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while events("g:02").is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            events("g:01"),
            [(sig_core::projection::ChatEventKind::MissedGroupCall, ANA.to_owned())]
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// A group chat whose call is going without us says who's in it, with Join; not once we're in
    /// that call.
    #[gpui::test]
    fn a_group_chat_with_a_call_going_offers_to_join(cx: &mut TestAppContext) {
        use sig_core::{GroupCall, GroupCallJoin, GroupCallPeek};
        let (mut cx, hush) = open(Demo::Events, cx);
        cx.update(|window, cx| hush.update(cx, |app, cx| app.select("g:01".into(), window, cx)));
        cx.run_until_parked();
        let look = |joined: &[&str], cx: &mut VisualTestContext| {
            let peek = GroupCallPeek {
                joined: joined.iter().map(|aci| aci.to_string()).collect(),
                devices: joined.len(),
                creator: None,
                era_id: Some("era".into()),
            };
            hush.update(cx, |app, cx| {
                app.calls.looked = Some(("g:01".into(), peek));
                cx.notify();
            });
            cx.run_until_parked();
        };
        // us alone in it (on the phone): nothing to join here
        look(&[crate::demo::ME], &mut cx);
        assert!(!drawn("group-call-banner", &mut cx));
        look(&[crate::demo::ME, ANA], &mut cx);
        assert!(drawn("group-call-banner", &mut cx) && drawn("group-call-join", &mut cx));
        // no core here: Join asks it, and says it isn't running
        click("group-call-join", &mut cx);
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("Hush isn't running."));

        let joining = GroupCall {
            join: GroupCallJoin::Joining,
            ..GroupCall::default()
        };
        group_event(&hush, joining, &mut cx);
        assert!(!drawn("group-call-banner", &mut cx), "in it");
    }

    #[gpui::test]
    fn each_phase_has_its_buttons_and_a_hidden_call_comes_back_from_any_chat(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Events, cx);
        assert!(drawn("call-button", &mut cx), "a person's chat can be called");
        assert!(!drawn("call", &mut cx));

        event(&hush, CallPhase::Incoming, None, &mut cx);
        assert!(drawn("call-accept", &mut cx) && drawn("call-decline", &mut cx));
        assert!(!drawn("call-mute", &mut cx));
        event(&hush, CallPhase::Connecting, None, &mut cx);
        assert!(!drawn("call-accept", &mut cx), "answered");
        event(&hush, CallPhase::Connected, None, &mut cx);
        for id in ["call-mute", "call-speaker", "call-microphone", "call-hang-up"] {
            assert!(drawn(id, &mut cx), "{id}");
        }

        click("call-hide", &mut cx);
        assert!(!drawn("call", &mut cx), "hidden mid-call");
        assert!(hush.read_with(&cx, |app, _| app.calls.up()), "and still up");
        // a group's button shows the call while one is up
        cx.update(|window, cx| hush.update(cx, |app, cx| app.select("g:01".into(), window, cx)));
        cx.run_until_parked();
        click("call-button", &mut cx);
        assert!(drawn("call", &mut cx), "brought back");

        click("call-hide", &mut cx);
        event(&hush, CallPhase::Ended, Some(CallEnd::RemoteHungUp), &mut cx);
        assert!(drawn("call-close", &mut cx), "how it ended is said, hidden or not");
        assert_eq!(state(&hush, &mut cx).as_deref(), Some("Call over — hung up"));
        assert!(
            drawn("call-button", &mut cx),
            "the group's own Voice Call, once the call is over"
        );
        cx.executor().advance_clock(ENDED_LINGER);
        cx.run_until_parked();
        assert!(!drawn("call", &mut cx), "it went by itself");
        assert_eq!(state(&hush, &mut cx), None);

        // Close takes it away at once
        event(&hush, CallPhase::Incoming, None, &mut cx);
        event(&hush, CallPhase::Ended, Some(CallEnd::NoAnswer), &mut cx);
        click("call-close", &mut cx);
        assert!(!drawn("call", &mut cx));
    }

    #[gpui::test]
    fn the_duration_counts_each_second_from_the_connect(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Events, cx);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        event(&hush, CallPhase::Connected, None, &mut cx);
        assert_eq!(state(&hush, &mut cx).as_deref(), Some("0:00"));
        let redrawn = Rc::new(Cell::new(false));
        let _watch = cx.update(|_, cx| {
            let redrawn = redrawn.clone();
            cx.observe(&hush, move |_, _| redrawn.set(true))
        });
        for _ in 0..2 {
            redrawn.set(false);
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            assert!(redrawn.get(), "drawn again each second");
        }
        cx.executor().advance_clock(Duration::from_secs(63));
        cx.run_until_parked();
        assert_eq!(state(&hush, &mut cx).as_deref(), Some("1:05"));
        event(&hush, CallPhase::Ended, Some(CallEnd::HungUp), &mut cx);
        assert!(
            hush.read_with(&cx, |app, _| app.calls.ticking.is_none()),
            "the clock stops with it"
        );
    }

    #[gpui::test]
    fn a_second_call_or_an_answer_to_one_over_is_refused_with_a_reason(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Events, cx);
        click("call-button", &mut cx);
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("Hush isn't running."));
        assert!(!drawn("call", &mut cx), "nothing started");

        event(&hush, CallPhase::Incoming, None, &mut cx);
        hush.update(&mut cx, |app, cx| app.start_call(format!("c:{BOGDAN}"), cx));
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("You're already in a call."));
        assert_eq!(
            hush.read_with(&cx, |app, _| app.calls.call.as_ref().map(|c| c.conversation_id.clone())),
            Some(ana())
        );

        event(&hush, CallPhase::Ended, Some(CallEnd::RemoteHungUp), &mut cx);
        hush.update(&mut cx, |app, cx| app.accept_call(cx));
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("That call is over."));
    }

    #[gpui::test]
    fn a_hang_up_the_core_never_confirms_ends_the_call_anyway(cx: &mut TestAppContext) {
        let (mut cx, hush, data) = with_unlinked_core("hang-up", cx);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        click("call-decline", &mut cx);
        assert!(
            hush.read_with(&cx, |app, _| app.calls.up()),
            "until the core says so, or the grace ends"
        );
        cx.executor().advance_clock(HANGUP_GRACE);
        cx.run_until_parked();
        let ended = hush.read_with(&cx, |app, _| app.calls.call.as_ref().map(|c| (c.phase, c.ended)));
        assert_eq!(ended, Some((CallPhase::Ended, Some(CallEnd::Failed))));
        assert_eq!(
            error(&hush, &mut cx).as_deref(),
            Some("The call didn't end; the call engine may have stopped.")
        );
        cx.executor().advance_clock(ENDED_LINGER);
        cx.run_until_parked();
        assert!(!drawn("call", &mut cx));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[gpui::test]
    fn the_hang_up_check_leaves_the_next_call_alone(cx: &mut TestAppContext) {
        let (mut cx, hush, data) = with_unlinked_core("next-call", cx);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        click("call-decline", &mut cx);
        event(&hush, CallPhase::Ended, Some(CallEnd::HungUp), &mut cx);
        // she calls again at once
        event(&hush, CallPhase::Incoming, None, &mut cx);
        cx.executor().advance_clock(HANGUP_GRACE);
        cx.run_until_parked();
        assert!(hush.read_with(&cx, |app, _| app.calls.up()), "the new call rings on");
        assert_eq!(error(&hush, &mut cx), None);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[gpui::test]
    fn a_mute_the_core_didnt_take_isnt_shown(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Events, cx);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        event(&hush, CallPhase::Connected, None, &mut cx);
        click("call-mute", &mut cx);
        assert!(!hush.read_with(&cx, |app, _| app.calls.call.as_ref().unwrap().muted));
        assert_eq!(error(&hush, &mut cx).as_deref(), Some("Hush isn't running."));
    }

    /// What the app shows once the core took each: an unlinked core takes them and drops them.
    #[gpui::test]
    fn mute_and_a_device_choice_show_once_the_core_took_them(cx: &mut TestAppContext) {
        let (mut cx, hush, data) = with_unlinked_core("mute", cx);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        hush.update(&mut cx, |app, cx| app.accept_call(cx));
        event(&hush, CallPhase::Connected, None, &mut cx);
        click("call-mute", &mut cx);
        let muted = |cx: &mut VisualTestContext| hush.read_with(cx, |app, _| app.calls.call.as_ref().unwrap().muted);
        assert!(muted(&mut cx));
        click("call-mute", &mut cx);
        assert!(!muted(&mut cx));
        hush.update(&mut cx, |app, _| app.calls.devices = Some(crate::demo::audio_devices()));
        hush.update(&mut cx, |app, cx| app.set_call_device(true, "headset-mic".into(), cx));
        hush.update(&mut cx, |app, cx| app.set_call_device(false, "headset".into(), cx));
        let current = hush.read_with(&cx, |app, _| {
            let d = app.calls.devices.as_ref().unwrap();
            (d.current_input.clone(), d.current_output.clone())
        });
        assert_eq!(current, (Some("headset-mic".into()), Some("headset".into())));
        assert_eq!(error(&hush, &mut cx), None);
        // a core that isn't linked can't call
        event(&hush, CallPhase::Ended, Some(CallEnd::HungUp), &mut cx);
        hush.update(&mut cx, |app, cx| app.start_call(ana(), cx));
        assert!(error(&hush, &mut cx).is_some_and(|e| e.starts_with("Couldn't start the call: ")));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[gpui::test]
    fn a_call_rings_until_answered_and_a_missed_one_is_said_in_front_too(cx: &mut TestAppContext) {
        let (mut cx, hush, data) = with_unlinked_core("notified", cx);
        let said = |cx: &VisualTestContext| -> Vec<(String, String)> {
            let shown = cx.shown_system_notifications();
            shown
                .iter()
                .map(|n| (n.title.to_string(), n.body.to_string()))
                .collect()
        };
        let on_show = |cx: &VisualTestContext| cx.delivered_system_notifications().len();
        event(&hush, CallPhase::Incoming, None, &mut cx);
        assert_eq!(said(&cx), [("Ana Popescu".into(), "Incoming voice call".into())]);
        assert_eq!(on_show(&cx), 1);
        event(&hush, CallPhase::Connected, None, &mut cx);
        assert_eq!(on_show(&cx), 0, "answered: the ring stops");
        event(&hush, CallPhase::Ended, Some(CallEnd::RemoteHungUp), &mut cx);
        assert_eq!(said(&cx).len(), 1, "a call answered isn't missed");

        // in front: no ring, the panel shows it; a missed call is said all the same
        hush.update(&mut cx, |app, _| app.window_active = true);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        assert_eq!(said(&cx).len(), 1);
        event(&hush, CallPhase::Ended, Some(CallEnd::RemoteHungUp), &mut cx);
        assert_eq!(said(&cx)[1], ("Ana Popescu".into(), "Missed voice call".into()));

        // declined here: the ring stops at once, and it isn't missed
        hush.update(&mut cx, |app, _| app.window_active = false);
        event(&hush, CallPhase::Incoming, None, &mut cx);
        assert_eq!(said(&cx).len(), 3);
        click("call-decline", &mut cx);
        assert_eq!(on_show(&cx), 1, "only the missed call is left");
        event(&hush, CallPhase::Ended, Some(CallEnd::HungUp), &mut cx);
        assert_eq!(said(&cx).len(), 3);

        // what the setting lets them say
        cx.update(|_, cx| cx.set_global(NotificationContent::NoNameOrMessage));
        event(&hush, CallPhase::Incoming, None, &mut cx);
        event(&hush, CallPhase::Ended, Some(CallEnd::NoAnswer), &mut cx);
        let ringing = |cx: &VisualTestContext| {
            let shown = cx.delivered_system_notifications();
            shown.iter().any(|n| n.tag.ends_with("|call"))
        };
        assert!(!ringing(&cx), "the caller gave up: the ring went");
        let named: Vec<_> = said(&cx)[3..].iter().map(|(title, _)| title.clone()).collect();
        assert_eq!(named, ["Hush", "Hush"], "no name");
        cx.update(|_, cx| cx.set_global(NotificationContent::Off));
        event(&hush, CallPhase::Incoming, None, &mut cx);
        event(&hush, CallPhase::Ended, Some(CallEnd::NoAnswer), &mut cx);
        assert_eq!(said(&cx).len(), 5, "off: none for calls either");
        std::fs::remove_dir_all(&data).unwrap();
    }
}
