//! Voice calls on RingRTC: signaling translation, relays, the call engine's thread, and group
//! calls' part in the core.

pub(crate) mod actor;
pub(crate) mod group;
pub(crate) mod relays;

use presage::libsignal_service::protocol::ServiceId;

pub use actor::{AudioDevice, AudioDevices};

/// Why a call ended, typed so the app can decide what to show and whether to notify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallEnd {
    /// We hung up (or declined).
    HungUp,
    /// The other side hung up (or declined our call).
    RemoteHungUp,
    /// One of our other devices (the phone) took the call.
    AnsweredElsewhere,
    /// One of our other devices declined it.
    DeclinedElsewhere,
    Busy,
    NoAnswer,
    Failed,
}

/// Who's in a group's call, as the call server says (`Client::peek_group_call`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupCallPeek {
    /// The members in it (ACIs), each once however many devices they joined with.
    pub joined: Vec<String>,
    /// The devices in it.
    pub devices: usize,
    /// Who started it (ACI).
    pub creator: Option<String>,
    /// None when no call is going; each new call has its own.
    pub era_id: Option<String>,
}

/// A group's call as the app shows it (`CoreEvent::GroupCallChanged`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupCall {
    pub join: GroupCallJoin,
    pub connection: GroupCallConnection,
    /// The others in it, each once (whatever their devices), in the order they came.
    pub others: Vec<GroupCallMember>,
    /// Who's heard speaking now, by ACI: us too, by our microphone, muted or not (RingRTC hears it
    /// either way; the app knows when we're muted).
    pub speaking: std::collections::BTreeSet<String>,
    /// Set once it's over: why.
    pub ended: Option<GroupCallEnd>,
}

/// Where we are in a group's call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GroupCallJoin {
    #[default]
    NotJoined,
    Joining,
    /// Waiting for an admin to let us in.
    Pending,
    Joined,
}

/// The call's connection to Signal's call server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GroupCallConnection {
    #[default]
    NotConnected,
    Connecting,
    Connected,
    Reconnecting,
}

/// Someone else in a group's call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupCallMember {
    pub aci: String,
    pub muted: bool,
}

/// Why a group's call ended for us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupCallEnd {
    /// We left.
    Left,
    /// The call server or an admin put us out, or didn't let us in.
    Removed,
    /// Another call was up.
    Busy,
    /// The call had as many as it takes.
    Full,
    Failed,
}

/// Where a group call's ring here is (`CoreEvent::GroupRing`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupRingState {
    /// It rings: joining the call answers it, `Client::decline_group_ring` declines it.
    Ringing,
    /// Answered or declined on another of our devices, or we were busy: it stops.
    Stopped,
    /// The caller gave up, or it timed out: missed if it was still ringing here (RingRTC also
    /// times out a ring already answered or declined).
    Missed,
}

/// A received `CallMessage`, as the receive loop hands it to the call router.
pub(crate) struct IncomingEnvelope {
    pub sender: ServiceId,
    pub sender_device: u32,
    /// When it was sent, on the sender's clock, as a message's time is.
    pub sent_at_ms: i64,
    pub server_timestamp_ms: i64,
    pub message: presage::proto::CallMessage,
}

/// Only an ACI may ring us: its bare uuid string (RingRTC's peer id and our `c:<aci>`).
pub(crate) fn call_sender_aci(sender: &ServiceId) -> Option<String> {
    match sender {
        ServiceId::Aci(aci) => Some(presage::libsignal_service::prelude::Uuid::from(*aci).to_string()),
        ServiceId::Pni(_) => None,
    }
}
pub(crate) mod state;
pub(crate) mod wire;

/// Where a call is, as the app shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPhase {
    /// Someone is calling us (rings until accepted or declined).
    Incoming,
    /// We are calling; the offer is on its way.
    Outgoing,
    /// The remote side is ringing.
    Ringing,
    Connecting,
    Connected,
    /// Over — `CallChanged.reason` says why (hung up, declined, busy, no answer, failed).
    Ended,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_aci_senders_may_ring() {
        use presage::libsignal_service::protocol::{Aci, Pni};
        let u = presage::libsignal_service::prelude::Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        assert_eq!(call_sender_aci(&ServiceId::from(Aci::from(u))), Some(u.to_string()));
        assert_eq!(call_sender_aci(&ServiceId::from(Pni::from(u))), None);
    }

    #[test]
    fn phases_are_distinct_and_ended_is_terminal() {
        // pins the enum's existence and that Ended compares as itself (the app's dismiss cue)
        assert_ne!(CallPhase::Incoming, CallPhase::Ended);
        assert_eq!(CallPhase::Ended, CallPhase::Ended);
    }
}
