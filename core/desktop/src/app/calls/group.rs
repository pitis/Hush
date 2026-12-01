//! Group voice calls (epic #19, "like a normal chat app"): a group chat's Voice Call joins its
//! call, starting it and ringing a small group's phones if none is going; the call's panel (who's
//! in it and who's muted, mute, the devices, Leave: `view::render_group_call`); and a Join banner in
//! a group chat whose call is going (`view::render_group_call_banner`). The core runs the call
//! (`Client::join_group_call`, `CoreEvent::GroupCallChanged`) and looks into one
//! (`Client::peek_group_call`). Voice only.

use async_compat::Compat;
use gpui_kit::*;
use sig_core::projection::{Conversation, ConversationKind};
use sig_core::{GroupCall, GroupCallConnection, GroupCallEnd, GroupCallJoin, GroupRingState};

use super::{ENDED_LINGER, HANGUP_GRACE};
use crate::app::{describe, Hush};

/// Signal's apps ring a group's phones only in a group this small.
const RING_UNDER: usize = 16;

/// The group call joined, or just over, as its panel shows it.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct GroupCallView {
    pub(super) conversation_id: String,
    pub(super) title: String,
    pub(super) call: GroupCall,
    pub(super) muted: bool,
    /// Which one (`Calls.count`): an earlier one's linger doesn't clear a later.
    n: u64,
}

/// A group's call ringing us (`CoreEvent::GroupRing`): Accept joins it.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct GroupRingView {
    pub(super) conversation_id: String,
    pub(super) title: String,
    /// Who rings, by name.
    pub(super) sender: String,
    ring_id: i64,
}

impl GroupCallView {
    pub(super) fn up(&self) -> bool {
        self.call.ended.is_none()
    }
}

/// A group one can call: not blocked, nor an invitation or a request to join. One we left fails
/// to join (no call token for it), saying so.
pub(super) fn can_call_group(c: &Conversation) -> bool {
    c.kind == ConversationKind::Group
        && !c.blocked
        && !c.message_request
        && !c.group_invitation
        && !c.group_join_requested
}

/// What the panel says of the call: where the join is, or why it ended.
pub(super) fn group_state(call: &GroupCall) -> String {
    if let Some(end) = call.ended {
        let said = match end {
            GroupCallEnd::Left => "You left the call",
            GroupCallEnd::Removed => "You're not in the call",
            GroupCallEnd::Busy => "You're in another call",
            GroupCallEnd::Full => "The call is full",
            GroupCallEnd::Failed => "The call failed",
        };
        return said.into();
    }
    match (call.join, call.connection) {
        (_, GroupCallConnection::Reconnecting) => "Reconnecting…".into(),
        (GroupCallJoin::Pending, _) => "Waiting to be let in…".into(),
        (GroupCallJoin::Joined, _) => match call.others.len() {
            0 => "Waiting for others…".into(),
            1 => "1 other in the call".into(),
            n => format!("{n} others in the call"),
        },
        _ => "Joining…".into(),
    }
}

impl Hush {
    /// A group call is up (joining or in it).
    pub(super) fn group_call_up(&self) -> bool {
        self.calls.group.as_ref().is_some_and(GroupCallView::up)
    }

    /// Voice Call in a group chat: joins its call, starting it if none is going, and rings the
    /// group's phones if it's small (as Signal's apps do) and `ring` (not Join, which joins one
    /// going: a call already over by then would start a new one).
    pub(super) fn start_group_call(&mut self, chat: String, ring: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        // joining a call that rings us answers it, however it's joined (RingRTC says so)
        if self
            .calls
            .group_ring
            .as_ref()
            .is_some_and(|r| r.conversation_id == chat)
        {
            self.calls.group_ring = None;
            self.unring(&chat, cx);
        }
        // the open group's members but us, and us; none loaded yet rings no one
        let members = self.compose.members.len();
        let ring = ring && members > 0 && members + 1 < RING_UNDER;
        if let Err(e) = client.join_group_call(chat, ring) {
            self.call_failed(format!("Couldn't join the call: {}", describe(&e)), cx);
        }
    }

    /// The core's word on the group call: a new one's panel shows; one over stays on show
    /// `ENDED_LINGER`, and its chat is looked into again (the call may go on without us).
    pub(in crate::app) fn group_call_changed(&mut self, chat: String, call: GroupCall, cx: &mut Context<Self>) {
        let ongoing = self
            .calls
            .group
            .as_mut()
            .filter(|g| g.conversation_id == chat && g.up());
        match ongoing {
            Some(g) => g.call = call.clone(),
            None => {
                self.calls.count += 1;
                self.calls.group = Some(GroupCallView {
                    conversation_id: chat.clone(),
                    title: self.call_title(&chat),
                    call: call.clone(),
                    muted: false,
                    n: self.calls.count,
                });
                self.calls.shown = true;
                if call.ended.is_none() {
                    self.read_call_devices(cx);
                }
            }
        }
        if call.ended.is_some() {
            // said even with its panel hidden
            self.calls.shown = true;
            self.linger_group_call(cx);
            self.look_into_call(chat, cx);
        }
        self.check_mic(cx);
        self.keep_call_ticking(cx);
        cx.notify();
    }

    fn linger_group_call(&mut self, cx: &mut Context<Self>) {
        let n = self.calls.group.as_ref().map(|g| g.n);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ENDED_LINGER).await;
            let _ = this.update(cx, |app, cx| {
                if app.calls.group.as_ref().map(|g| g.n) == n {
                    app.dismiss_group_call(cx);
                }
            });
        })
        .detach();
    }

    /// Close, or the call over shown long enough: its panel goes (the devices too, unless a
    /// 1:1 call came meanwhile).
    pub(super) fn dismiss_group_call(&mut self, cx: &mut Context<Self>) {
        if self.calls.group.as_ref().is_some_and(|g| !g.up()) {
            self.calls.group = None;
            if !self.any_call_up() {
                self.calls.devices = None;
            }
            cx.notify();
        }
    }

    /// Leave. If the core doesn't say the call is over within `HANGUP_GRACE` (its engine
    /// stopped), it's over here anyway: no one is held in a call they can't leave.
    pub(super) fn leave_group_call(&mut self, cx: &mut Context<Self>) {
        let Some(n) = self.calls.group.as_ref().filter(|g| g.up()).map(|g| g.n) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return self.end_group_call_here("Hush isn't running.".into(), cx);
        };
        if let Err(e) = client.leave_group_call() {
            return self.end_group_call_here(format!("Couldn't leave the call: {}", describe(&e)), cx);
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HANGUP_GRACE).await;
            let _ = this.update(cx, |app, cx| {
                // this call, not a next one
                if app.calls.group.as_ref().is_some_and(|g| g.n == n && g.up()) {
                    app.end_group_call_here("The call didn't end; the call engine may have stopped.".into(), cx);
                }
            });
        })
        .detach();
    }

    /// The group call is over here, the core not having said so: why, and its panel's end.
    fn end_group_call_here(&mut self, why: String, cx: &mut Context<Self>) {
        self.call_failed(why, cx);
        if let Some(g) = self.calls.group.as_mut().filter(|g| g.up()) {
            g.call = GroupCall {
                ended: Some(GroupCallEnd::Failed),
                ..GroupCall::default()
            };
            self.calls.shown = true;
            self.linger_group_call(cx);
            cx.notify();
        }
    }

    /// Mutes or unmutes our microphone in the group call; the button shows it once the core took
    /// it.
    pub(super) fn toggle_group_muted(&mut self, cx: &mut Context<Self>) {
        let Some(muted) = self.calls.group.as_ref().filter(|g| g.up()).map(|g| !g.muted) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return self.call_failed("Hush isn't running.".into(), cx);
        };
        match client.set_call_muted(muted) {
            Ok(()) => {
                if let Some(g) = &mut self.calls.group {
                    g.muted = muted;
                }
                cx.notify();
            }
            Err(e) => self.call_failed(format!("Couldn't change the microphone: {}", describe(&e)), cx),
        }
    }

    /// The core's word on a group call's ring: it rings (the panel and the notification, with
    /// Accept and Decline), or it stops, missed or not.
    pub(in crate::app) fn group_ring_changed(
        &mut self,
        chat: String,
        ring_id: i64,
        sender_aci: String,
        state: GroupRingState,
        cx: &mut Context<Self>,
    ) {
        let title = self.call_title(&chat);
        match state {
            // in a call RingRTC says we're busy instead; another group's ringing already: that one
            // rings on
            GroupRingState::Ringing
                if !self.any_call_up() && self.calls.group_ring.as_ref().is_none_or(|r| r.conversation_id == chat) =>
            {
                self.calls.group_ring = Some(GroupRingView {
                    conversation_id: chat.clone(),
                    title: title.clone(),
                    sender: self.name(&sender_aci),
                    ring_id,
                });
                self.calls.shown = true;
                self.ring(&chat, &title, cx);
            }
            GroupRingState::Ringing => {}
            GroupRingState::Stopped | GroupRingState::Missed => {
                let this_ring = |r: &GroupRingView| r.conversation_id == chat && r.ring_id == ring_id;
                // missed only if it was still ringing here: RingRTC times out a ring answered,
                // declined or taken on the phone too
                if self.calls.group_ring.as_ref().is_some_and(this_ring) {
                    self.calls.group_ring = None;
                    self.unring(&chat, cx);
                    if state == GroupRingState::Missed {
                        self.missed_call(&chat, &title, cx);
                        // and in its chat
                        let recorded = self.client.as_ref().map(|c| c.missed_group_ring(chat, sender_aci));
                        if let Some(Err(e)) = recorded {
                            tracing::warn!(error = %e, "a missed group call couldn't be recorded");
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    /// Accept on a group call's ring: its call joined (ringing no one: it's going), which takes
    /// the ring.
    pub(super) fn accept_group_ring(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.calls.group_ring.as_ref().map(|r| r.conversation_id.clone()) else {
            return self.call_failed("That call is over.".into(), cx);
        };
        self.start_group_call(chat, false, cx);
        cx.notify();
    }

    /// Decline on a group call's ring: it stops here, and our other devices are told.
    pub(super) fn decline_group_ring(&mut self, cx: &mut Context<Self>) {
        let Some(ring) = self.calls.group_ring.take() else {
            return;
        };
        self.unring(&ring.conversation_id, cx);
        let declined = self
            .client
            .as_ref()
            .map(|c| c.decline_group_ring(ring.conversation_id, ring.ring_id));
        if let Some(Err(e)) = declined {
            tracing::warn!(error = %e, "a group call's ring couldn't be declined in the core");
        }
        cx.notify();
    }

    /// Looks into a group chat's call, for its Join banner: as the chat opens, and once a call in
    /// it is over for us. A look costs one request to Signal's call server (no call engine).
    pub(in crate::app) fn look_into_call(&mut self, chat: String, cx: &mut Context<Self>) {
        if !chat.starts_with("g:") {
            return;
        }
        let Some(client) = self.client.clone().filter(|c| c.is_linked()) else {
            return;
        };
        self.calls.looks += 1;
        let look = self.calls.looks;
        cx.spawn(async move |this, cx| {
            let peek = Compat::new(client.peek_group_call(chat.clone())).await;
            let _ = this.update(cx, |app, cx| {
                // a late answer for a chat left isn't the open chat's, nor one a later look overtook
                if app.selected.as_ref() != Some(&chat) || app.calls.looks != look {
                    return;
                }
                match peek {
                    Ok(peek) => app.calls.looked = Some((chat, peek)),
                    // no banner: an older look isn't news
                    Err(e) => {
                        tracing::warn!(error = %e, "a group's call couldn't be looked into");
                        app.calls.looked = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s ring of the Family group's call, from Ana.
    pub(in crate::app) fn demo_group_ring(&mut self, cx: &mut Context<Self>) {
        self.calls.group_ring = Some(GroupRingView {
            conversation_id: "g:01".into(),
            title: self.call_title("g:01"),
            sender: self.name(crate::demo::ANA),
            ring_id: 1,
        });
        self.calls.shown = true;
        cx.notify();
    }

    /// `--snapshot`'s group call in the Family chat: in it with Ana (muted) and Bogdan, he and we
    /// speaking, or (not `joined`) going without us, its Join banner and its events showing.
    pub(in crate::app) fn demo_group_call(&mut self, joined: bool, cx: &mut Context<Self>) {
        use sig_core::{GroupCallMember, GroupCallPeek};
        let family = "g:01".to_owned();
        self.selected = Some(family.clone());
        self.compose.members = vec![crate::demo::ANA.into(), crate::demo::BOGDAN.into()];
        let member = |aci: &str, muted| GroupCallMember { aci: aci.into(), muted };
        if joined {
            let call = GroupCall {
                join: GroupCallJoin::Joined,
                connection: GroupCallConnection::Connected,
                others: vec![member(crate::demo::ANA, true), member(crate::demo::BOGDAN, false)],
                speaking: [crate::demo::BOGDAN.into(), crate::demo::ME.into()].into(),
                ended: None,
            };
            self.group_call_changed(family, call, cx);
            self.calls.devices = Some(crate::demo::audio_devices());
        } else {
            let peek = GroupCallPeek {
                joined: vec![crate::demo::ANA.into(), crate::demo::BOGDAN.into()],
                devices: 2,
                creator: Some(crate::demo::ANA.into()),
                era_id: Some("era".into()),
            };
            self.calls.looked = Some((family, peek));
            self.demo_group_call_events(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use sig_core::projection::ConversationKind;
    use sig_core::{GroupCall, GroupCallConnection, GroupCallEnd, GroupCallJoin, GroupCallMember};

    use super::super::super::tests::chat;
    use super::{can_call_group, group_state};

    #[test]
    fn a_group_can_be_called_unless_blocked_or_only_invited() {
        let mut family = chat("g:01", "Family");
        family.kind = ConversationKind::Group;
        assert!(can_call_group(&family));
        let mut invited = family.clone();
        invited.group_invitation = true;
        assert!(!can_call_group(&invited));
        let mut asked = family.clone();
        asked.group_join_requested = true;
        assert!(!can_call_group(&asked));
        let mut blocked = family.clone();
        blocked.blocked = true;
        assert!(!can_call_group(&blocked));
        assert!(!can_call_group(&chat("c:ana", "Ana")), "a person's chat");
    }

    #[test]
    fn the_panel_says_where_the_call_is() {
        let call = |join, others: usize, ended| GroupCall {
            join,
            connection: GroupCallConnection::Connected,
            others: (0..others)
                .map(|i| GroupCallMember {
                    aci: i.to_string(),
                    muted: false,
                })
                .collect(),
            speaking: Default::default(),
            ended,
        };
        assert_eq!(group_state(&call(GroupCallJoin::Joining, 0, None)), "Joining…");
        assert_eq!(
            group_state(&call(GroupCallJoin::Pending, 0, None)),
            "Waiting to be let in…"
        );
        assert_eq!(
            group_state(&call(GroupCallJoin::Joined, 0, None)),
            "Waiting for others…"
        );
        assert_eq!(
            group_state(&call(GroupCallJoin::Joined, 2, None)),
            "2 others in the call"
        );
        let full = call(GroupCallJoin::NotJoined, 0, Some(GroupCallEnd::Full));
        assert_eq!(group_state(&full), "The call is full");
        let mut reconnecting = call(GroupCallJoin::Joined, 1, None);
        reconnecting.connection = GroupCallConnection::Reconnecting;
        assert_eq!(group_state(&reconnecting), "Reconnecting…");
    }
}
