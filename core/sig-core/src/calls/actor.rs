//! The call engine's thread: owns RingRTC's `CallManager` and `PeerConnectionFactory`, driven
//! by `CallCommand`s, reporting through the `EventListener` and `CallOutput`s. RingRTC calls
//! back from its own worker threads; nothing here touches presage.

use std::sync::{Arc, Mutex};

use ringrtc::common::{CallConfig, CallId, CallMediaType};
use ringrtc::core::call_manager::CallManager;
use ringrtc::core::signaling;
use ringrtc::lite::http;
use ringrtc::native::{
    CallState, CallStateHandler, GroupUpdateHandler, NativeCallContext, NativePlatform, SignalingSender,
};
use ringrtc::webrtc::media::{AudioTrack, VideoSink, VideoTrack};
use ringrtc::webrtc::peer_connection_factory::{AudioConfig, IceServer, PeerConnectionFactory};
use ringrtc::webrtc::peer_connection_observer::NetworkRoute;

use crate::calls::state::{map_state, ActiveCall};
use crate::calls::{group, wire};
use crate::calls::{CallEnd, CallPhase, GroupCall, GroupCallConnection, GroupCallEnd, GroupCallJoin, GroupCallPeek};
use crate::events::{CoreEvent, EventListener};
use crate::projection::ChatEventKind;

/// Commands from the core actor (and through it, the app).
pub(crate) enum CallCommand {
    /// Start a voice call to this ACI (bare uuid string).
    Start {
        peer_aci: String,
    },
    /// Accept the ringing incoming call (held until RingRTC can take it).
    Accept,
    Hangup,
    SetMuted(bool),
    /// An incoming envelope, pre-translated. The identity keys come from presage's protocol
    /// store (the core actor has it); RingRTC feeds them into the call fingerprint, and real
    /// phones send their real keys, so ours must match.
    Incoming {
        sender_aci: String,
        sender_device_id: u32,
        age_secs: u64,
        /// When the envelope was sent (`IncomingEnvelope::sent_at_ms`).
        sent_at_ms: i64,
        sender_identity_key: Vec<u8>,
        receiver_identity_key: Vec<u8>,
        calls: Vec<wire::IncomingCall>,
    },
    /// The relays answer for a pending proceed (possibly empty: direct ICE still tries). Tagged
    /// with the call it was fetched for, so a late answer can't proceed a later call.
    Relays {
        call_id_u64: u64,
        servers: Vec<IceServer>,
    },
    /// The send outcome of an outgoing envelope.
    SendResult {
        call_id_u64: u64,
        ok: bool,
    },
    ListAudioDevices {
        reply: tokio::sync::oneshot::Sender<AudioDevices>,
    },
    /// Select a device by its unique id.
    SetAudioInput(String),
    SetAudioOutput(String),
    /// The call server's answer to RingRTC's request `request_id` (`CallOutput::Http`); none if
    /// it couldn't be had.
    HttpAnswer {
        request_id: u32,
        response: Option<http::Response>,
    },
    /// A group-call message (rings, their answers, media keys) from `sender_aci`'s device, for
    /// RingRTC to read.
    Opaque {
        sender_aci: String,
        sender_device_id: u32,
        age_secs: u64,
        data: Vec<u8>,
    },
    /// Who's in a group's call: the group's call token and its members (`group::members`).
    Peek {
        token: String,
        members: Vec<ringrtc::lite::sfu::GroupMember>,
        reply: PeekReply,
    },
    /// Join a group's call (`group_id`: the group's identifier), and ring the group if `ring`.
    JoinGroup {
        conversation_id: String,
        group_id: Vec<u8>,
        ring: bool,
    },
    /// Leave the group's call joined.
    LeaveGroup,
    /// The group's call token, as RingRTC asked (`CallOutput::GroupNeeds`).
    GroupProof {
        client_id: u32,
        token: String,
    },
    /// The group's members, as RingRTC asked (`CallOutput::GroupNeeds`).
    GroupMembers {
        client_id: u32,
        members: Vec<ringrtc::lite::sfu::GroupMember>,
    },
    /// RingRTC said the group call `client_id` ended: its client goes.
    GroupEnded(u32),
    /// What RingRTC asked for couldn't be had (the group's token, say): the call can't go on,
    /// RingRTC would wait for it, so it ends as failed, saying `why`.
    GroupFailed {
        client_id: u32,
        why: String,
    },
    /// The last `CallThread` was dropped: end any call and close the engine.
    Close,
}

/// Where a peek's answer goes.
pub(crate) type PeekReply = tokio::sync::oneshot::Sender<Result<GroupCallPeek, String>>;

/// The peeks asked for, by request id, until RingRTC answers.
type Peeks = Arc<Mutex<std::collections::HashMap<u32, PeekReply>>>;

/// What the call thread asks the core actor to do.
pub(crate) enum CallOutput {
    /// Send this envelope to the peer, then answer with `SendResult`.
    Send {
        peer_aci: String,
        call_id_u64: u64,
        proto: presage::proto::CallMessage,
    },
    /// Fetch relays and answer with `CallCommand::Relays` for this call.
    NeedRelays { call_id_u64: u64 },
    /// Write a chat event into the peer's conversation, at `at` (ms).
    ChatEvent {
        peer_aci: String,
        kind: ChatEventKind,
        value: Option<i64>,
        at: i64,
    },
    /// Send RingRTC's request to the call server, and answer with `CallCommand::HttpAnswer`.
    Http { request_id: u32, request: http::Request },
    /// Send RingRTC's group-call message; `urgent` tells the receiver to handle it at once (the
    /// others it may drop). The envelope can't say it: libsignal-service sends every one urgent.
    SendOpaque { to: OpaqueTo, data: Vec<u8>, urgent: bool },
    /// RingRTC asks for the group's call token or its members, for its call `client_id`: answered
    /// with `GroupProof` or `GroupMembers`.
    GroupNeeds {
        client_id: u32,
        conversation_id: String,
        need: GroupNeed,
    },
    /// Tell the group a call's era, as Signal's apps do when they join a call and leave it.
    GroupCallUpdate { conversation_id: String, era_id: String },
    /// A group's call rings us, or stops ringing (`update`), from `sender_aci`.
    GroupRing {
        group_id: Vec<u8>,
        ring_id: ringrtc::core::group_call::RingId,
        sender_aci: String,
        update: ringrtc::core::group_call::RingUpdate,
    },
}

/// What RingRTC needs for a group call.
#[derive(Debug, PartialEq)]
pub(crate) enum GroupNeed {
    Proof,
    Members,
}

/// The group call joined (one at a time), shared with RingRTC's callbacks.
struct ActiveGroup {
    client_id: u32,
    conversation_id: String,
    call: GroupCall,
    /// The call's era, from the call server's peeks.
    era_id: Option<String>,
    /// The group was told we joined (`GroupCallUpdate`).
    announced: bool,
    /// The core is fetching the group's token: RingRTC asks on connecting and again on joining,
    /// one answer does for both.
    proof_asked: bool,
}

type Group = Arc<Mutex<Option<ActiveGroup>>>;

/// Who a group-call message goes to.
#[derive(Debug, PartialEq)]
pub(crate) enum OpaqueTo {
    /// These members (ACIs), each on their own.
    Members(Vec<String>),
    /// The whole group, by its identifier.
    Group(Vec<u8>),
}

/// An ACI as RingRTC names users (its 16 bytes) as our string; none for anything else.
fn aci_of(user_id: &[u8]) -> Option<String> {
    presage::libsignal_service::prelude::Uuid::from_slice(user_id)
        .ok()
        .map(|u| u.to_string())
}

#[derive(Clone, Debug)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct AudioDevices {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
    pub current_input: Option<String>,
    pub current_output: Option<String>,
}

/// Call state shared between the thread and RingRTC's callbacks.
#[derive(Default)]
struct Shared {
    active: Option<ActiveCall>,
    /// A Start was handed to RingRTC and its Outgoing state hasn't come back yet: a second
    /// Start meanwhile would make RingRTC kill the first call as "already in progress".
    starting: bool,
    /// An incoming call can be accepted only once RingRTC says it rings locally.
    ringing: bool,
    /// The user accepted before that: taken as soon as it rings.
    accept_pending: bool,
    /// The user muted this call: the relays coming in later mustn't unmute it.
    muted: bool,
    /// When each offer handed to RingRTC was sent, by call id, until RingRTC's first state for it.
    /// Kept across calls: a batch of offers can outlast the call one of them starts.
    offers: std::collections::HashMap<u64, i64>,
    /// The calls RingRTC holds, by id: from their first state until `Concluded` (it tore the call
    /// down, which comes after `Ended`). Kept across calls, as `offers`.
    held: std::collections::HashSet<u64>,
}

impl Shared {
    /// RingRTC still has a call here: closing the engine now would keep it (and the engine) alive.
    fn holds_a_call(&self) -> bool {
        self.starting || !self.held.is_empty()
    }
}

/// A panic in one callback must not take the whole engine down with a poisoned lock.
fn lock<T>(shared: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// The core's handle on the call thread. Dropping the last clone ends the thread: a call up here
/// ends (the peer may not hear of it: the core that sends its hangup is gone) and the engine
/// closes. The channel can't end it by itself: the thread keeps a sender for the engine's callbacks.
#[derive(Clone)]
pub(crate) struct CallThread(Arc<Closer>);

struct Closer(std::sync::mpsc::Sender<CallCommand>);

impl Drop for Closer {
    fn drop(&mut self) {
        let _ = self.0.send(CallCommand::Close);
    }
}

impl CallThread {
    pub(crate) fn send(&self, cmd: CallCommand) -> Result<(), std::sync::mpsc::SendError<CallCommand>> {
        self.0 .0.send(cmd)
    }
}

/// Spawns the call thread; it runs until the last `CallThread` is dropped. `our_aci`: our ACI's
/// 16 bytes, how group calls name us.
pub(crate) fn spawn(
    our_device_id: u32,
    our_aci: Vec<u8>,
    listener: Arc<dyn EventListener>,
    out_tx: tokio::sync::mpsc::UnboundedSender<CallOutput>,
) -> CallThread {
    let (tx, rx) = std::sync::mpsc::channel::<CallCommand>();
    let commands = tx.clone();
    std::thread::Builder::new()
        .name("sig-calls".into())
        .spawn(move || run(our_device_id, our_aci, listener, out_tx, commands, rx))
        .expect("spawn the call thread");
    CallThread(Arc::new(Closer(tx)))
}

/// After a group call ends, RingRTC's own thread for it still lets go of what it held (its peer
/// connection, a call manager): the engine (its connection factory) outlives that by this much on
/// closing, or the thread finishes on freed memory.
const GROUP_WOUND_DOWN: std::time::Duration = std::time::Duration::from_millis(300);

/// Closing: a call up gets this long to be torn down before the engine closes.
const CONCLUDING: std::time::Duration = std::time::Duration::from_secs(2);

/// The engine, created on first use (it opens the audio stack).
struct Engine {
    call_manager: CallManager<NativePlatform>,
    pcf: PeerConnectionFactory,
    audio_track: AudioTrack,
    video_track: VideoTrack,
}

fn run(
    our_device_id: u32,
    our_aci: Vec<u8>,
    listener: Arc<dyn EventListener>,
    out_tx: tokio::sync::mpsc::UnboundedSender<CallOutput>,
    commands: std::sync::mpsc::Sender<CallCommand>,
    rx: std::sync::mpsc::Receiver<CallCommand>,
) {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let peeks = Peeks::default();
    let group = Group::default();
    let mut group_used = false;
    let mut peeked = 0u32;
    let mut engine: Option<Engine> = None;
    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, CallCommand::Close) {
            break;
        }
        // Lazy init: the audio stack opens on first use, not at app start.
        if engine.is_none()
            && matches!(
                cmd,
                CallCommand::Start { .. }
                    | CallCommand::Incoming { .. }
                    | CallCommand::ListAudioDevices { .. }
                    | CallCommand::SetAudioInput(_)
                    | CallCommand::SetAudioOutput(_)
                    | CallCommand::Peek { .. }
                    | CallCommand::JoinGroup { .. }
                    | CallCommand::Opaque { .. }
            )
        {
            match init_engine(&shared, &peeks, &group, &our_aci, &listener, &out_tx, &commands) {
                Ok(e) => engine = Some(e),
                Err(e) => {
                    let message = format!("the call engine couldn't start: {e}");
                    match cmd {
                        CallCommand::Start { peer_aci } => refused(&*listener, &peer_aci, message),
                        CallCommand::Peek { reply, .. } => {
                            let _ = reply.send(Err(message));
                        }
                        CallCommand::JoinGroup { conversation_id, .. } => {
                            listener.on_event(CoreEvent::Error { message });
                            group_failed(&*listener, conversation_id, GroupCallEnd::Failed);
                        }
                        _ => listener.on_event(CoreEvent::Error { message }),
                    }
                    continue;
                }
            }
        }
        let Some(engine) = engine.as_mut() else { continue };
        match cmd {
            CallCommand::Start { peer_aci } => {
                {
                    let in_group = lock(&group).as_ref().is_some_and(|g| g.call.ended.is_none());
                    let mut shared = lock(&shared);
                    if in_group || shared.active.is_some() || shared.starting {
                        drop(shared);
                        refused(&*listener, &peer_aci, "already in a call".into());
                        continue;
                    }
                    shared.starting = true;
                    shared.muted = false;
                }
                // a call never starts muted, whatever the last one ended as
                engine.audio_track.set_enabled(true);
                engine.call_manager.call(peer_aci, CallMediaType::Audio, our_device_id);
            }
            CallCommand::Accept => {
                let mut shared = lock(&shared);
                match shared.active.clone() {
                    Some(active) if active.incoming && shared.ringing => {
                        engine.call_manager.accept_call(CallId::new(active.call_id_u64));
                    }
                    // RingRTC takes an accept only once the call rings locally: hold it
                    Some(active) if active.incoming => shared.accept_pending = true,
                    _ => {}
                }
            }
            CallCommand::Hangup => {
                if lock(&shared).active.is_some() {
                    engine.call_manager.hangup();
                }
            }
            CallCommand::SetMuted(muted) => {
                let joined = lock(&group).as_ref().map(|g| g.client_id);
                match joined {
                    // RingRTC tells the others; the microphone is ours to turn off (as Signal's apps do)
                    Some(client_id) => {
                        engine.audio_track.set_enabled(!muted);
                        engine.call_manager.set_outgoing_audio_muted(client_id, muted);
                    }
                    None => {
                        lock(&shared).muted = muted;
                        engine.audio_track.set_enabled(!muted);
                    }
                }
            }
            CallCommand::JoinGroup {
                conversation_id,
                group_id,
                ring,
            } => {
                // one that ended (its client not gone yet) doesn't count
                let up = lock(&group)
                    .as_ref()
                    .filter(|g| g.call.ended.is_none())
                    .map(|g| (g.conversation_id.clone(), g.call.clone()));
                match up {
                    // in it already (joined twice): as it is
                    Some((chat, call)) if chat == conversation_id => {
                        listener.on_event(CoreEvent::GroupCallChanged { conversation_id, call });
                        continue;
                    }
                    Some(_) => {}
                    None if !lock(&shared).holds_a_call() => {}
                    None => {}
                }
                if up.is_some() || lock(&shared).holds_a_call() {
                    listener.on_event(CoreEvent::Error {
                        message: "already in a call".into(),
                    });
                    group_failed(&*listener, conversation_id, GroupCallEnd::Busy);
                    continue;
                }
                let params = ringrtc::core::call_manager::CreateGroupCallParams {
                    group_id,
                    sfu_url: group::SFU_URL.to_owned(),
                    hkdf_extra_info: vec![],
                    audio_levels_interval: None,
                    dred_duration: 0,
                    svc_config: None,
                    peer_connection_factory: Some(engine.pcf.clone()),
                    outgoing_audio_track: engine.audio_track.clone(),
                    outgoing_video_track: engine.video_track.clone(),
                    incoming_video_sink: Some(Box::new(NoVideo)),
                };
                let client_id = match engine.call_manager.create_group_call_client(params) {
                    Ok(client_id) => client_id,
                    Err(e) => {
                        listener.on_event(CoreEvent::Error {
                            message: format!("the group call couldn't start: {e}"),
                        });
                        group_failed(&*listener, conversation_id, GroupCallEnd::Failed);
                        continue;
                    }
                };
                group_used = true;
                let call = GroupCall {
                    join: GroupCallJoin::Joining,
                    ..GroupCall::default()
                };
                *lock(&group) = Some(ActiveGroup {
                    client_id,
                    conversation_id: conversation_id.clone(),
                    call: call.clone(),
                    era_id: None,
                    announced: false,
                    proof_asked: false,
                });
                // before RingRTC's own updates, which come from its thread
                listener.on_event(CoreEvent::GroupCallChanged { conversation_id, call });
                // voice only, and a call never starts muted
                engine.audio_track.set_enabled(true);
                let cm = &mut engine.call_manager;
                cm.set_outgoing_video_muted(client_id, true);
                cm.set_outgoing_audio_muted(client_id, false);
                cm.connect(client_id);
                cm.join(client_id);
                if ring {
                    // RingRTC rings only a call we start (no one else in it yet)
                    cm.group_ring(client_id, None);
                }
            }
            CallCommand::LeaveGroup => {
                // the group hears we left once it's over (`GroupUpdate::Ended`)
                if let Some(client_id) = lock(&group).as_ref().map(|g| g.client_id) {
                    engine.call_manager.leave(client_id);
                    engine.call_manager.disconnect(client_id);
                }
            }
            CallCommand::GroupProof { client_id, token } => {
                // a later ask (RingRTC's daily one) is answered again
                if let Some(g) = lock(&group).as_mut().filter(|g| g.client_id == client_id) {
                    g.proof_asked = false;
                }
                engine.call_manager.set_membership_proof(client_id, token.into_bytes());
            }
            CallCommand::GroupFailed { client_id, why } => {
                listener.on_event(CoreEvent::Error { message: why });
                let mut joined = lock(&group);
                let Some(active) = joined.as_mut().filter(|g| g.client_id == client_id) else {
                    continue;
                };
                active.call = GroupCall {
                    ended: Some(GroupCallEnd::Failed),
                    ..GroupCall::default()
                };
                let (conversation_id, call) = (active.conversation_id.clone(), active.call.clone());
                *joined = None;
                drop(joined);
                listener.on_event(CoreEvent::GroupCallChanged { conversation_id, call });
                engine.call_manager.disconnect(client_id);
                engine.call_manager.delete_group_call_client(client_id);
            }
            CallCommand::GroupMembers { client_id, members } => {
                engine.call_manager.set_group_members(client_id, members);
            }
            CallCommand::GroupEnded(client_id) => {
                let mut joined = lock(&group);
                if joined.as_ref().is_some_and(|g| g.client_id == client_id) {
                    *joined = None;
                }
                drop(joined);
                engine.call_manager.delete_group_call_client(client_id);
            }
            CallCommand::Incoming {
                sender_aci,
                sender_device_id,
                age_secs,
                sent_at_ms,
                sender_identity_key,
                receiver_identity_key,
                calls,
            } => {
                for incoming in calls {
                    let call_id = incoming.call_id;
                    match incoming.message {
                        signaling::Message::Offer(offer) => {
                            lock(&shared).offers.insert(call_id.as_u64(), sent_at_ms);
                            engine.call_manager.received_offer(
                                sender_aci.clone(),
                                call_id,
                                signaling::ReceivedOffer {
                                    offer,
                                    age: std::time::Duration::from_secs(age_secs),
                                    sender_device_id,
                                    receiver_device_id: our_device_id,
                                    sender_identity_key: sender_identity_key.clone(),
                                    receiver_identity_key: receiver_identity_key.clone(),
                                },
                            )
                        }
                        signaling::Message::Answer(answer) => engine.call_manager.received_answer(
                            sender_aci.clone(),
                            call_id,
                            signaling::ReceivedAnswer {
                                answer,
                                sender_device_id,
                                sender_identity_key: sender_identity_key.clone(),
                                receiver_identity_key: receiver_identity_key.clone(),
                            },
                        ),
                        signaling::Message::Ice(ice) => engine.call_manager.received_ice(
                            sender_aci.clone(),
                            call_id,
                            signaling::ReceivedIce { ice, sender_device_id },
                        ),
                        signaling::Message::Hangup(hangup) => engine.call_manager.received_hangup(
                            sender_aci.clone(),
                            call_id,
                            signaling::ReceivedHangup {
                                hangup,
                                sender_device_id,
                            },
                        ),
                        signaling::Message::Busy => engine.call_manager.received_busy(
                            sender_aci.clone(),
                            call_id,
                            signaling::ReceivedBusy { sender_device_id },
                        ),
                    }
                }
            }
            CallCommand::Relays { call_id_u64, servers } => {
                let active = lock(&shared).active.clone();
                let Some(active) = active else { continue };
                if active.call_id_u64 != call_id_u64 {
                    continue; // fetched for a call that is already over
                }
                // No relays (fetch failed or timed out) is not fatal: with hide_ip=false, Signal's
                // default, a call tries a direct connection anyway, relays or not. When "Always
                // relay calls" lands (M4), an empty relay list must fail the call instead.
                engine.audio_track.set_enabled(!lock(&shared).muted);
                let context = NativeCallContext::new(
                    // hide_ip=false is Signal's own default: a 1:1 call may connect peer-to-peer,
                    // which shows your IP to your contact. The "Always relay calls" privacy
                    // setting (which sets this true and forces TURN) is planned M4 settings work.
                    false,
                    servers,
                    engine.audio_track.clone(),
                    engine.video_track.clone(),
                    Box::new(NoVideo),
                );
                engine
                    .call_manager
                    .proceed(CallId::new(call_id_u64), context, CallConfig::default(), None);
            }
            CallCommand::SendResult { call_id_u64, ok } => {
                if ok {
                    engine.call_manager.message_sent(CallId::new(call_id_u64));
                } else {
                    engine.call_manager.message_send_failure(CallId::new(call_id_u64));
                }
            }
            CallCommand::ListAudioDevices { reply } => {
                let _ = reply.send(list_devices(&mut engine.pcf));
            }
            CallCommand::SetAudioInput(id) => {
                if let Err(e) = engine.pcf.set_audio_recording_device_by_id(&id) {
                    listener.on_event(CoreEvent::Error {
                        message: format!("switching the microphone failed: {e}"),
                    });
                }
            }
            CallCommand::SetAudioOutput(id) => {
                if let Err(e) = engine.pcf.set_audio_playout_device_by_id(&id) {
                    listener.on_event(CoreEvent::Error {
                        message: format!("switching the speaker failed: {e}"),
                    });
                }
            }
            CallCommand::HttpAnswer { request_id, response } => {
                engine.call_manager.received_http_response(request_id, response);
            }
            CallCommand::Opaque {
                sender_aci,
                sender_device_id,
                age_secs,
                data,
            } => {
                let Ok(sender) = presage::libsignal_service::prelude::Uuid::parse_str(&sender_aci) else {
                    continue;
                };
                engine.call_manager.received_call_message(
                    sender.as_bytes().to_vec(),
                    sender_device_id,
                    our_device_id,
                    data,
                    std::time::Duration::from_secs(age_secs),
                );
            }
            CallCommand::Peek { token, members, reply } => {
                peeked = peeked.wrapping_add(1);
                lock(&peeks).insert(peeked, reply);
                // RingRTC takes the token's bytes as the membership proof
                engine
                    .call_manager
                    .peek_group_call(peeked, group::SFU_URL.to_owned(), token.into_bytes(), members);
            }
            CallCommand::Close => {} // ends the loop above
        }
    }
    // the core is going away (unlink, relink): end whatever call is up with it
    if let Some(mut engine) = engine {
        // a group call joined: left, and over (RingRTC says so) before its client goes
        let joined = lock(&group).as_ref().map(|g| g.client_id);
        if let Some(client_id) = joined {
            engine.call_manager.leave(client_id);
            engine.call_manager.disconnect(client_id);
            let deadline = std::time::Instant::now() + CONCLUDING;
            let over = || lock(&group).as_ref().is_none_or(|g| g.call.ended.is_some());
            while !over() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if !over() {
                tracing::warn!("a group call wasn't over before the call engine closed");
            }
            engine.call_manager.delete_group_call_client(client_id);
        }
        if group_used {
            std::thread::sleep(GROUP_WOUND_DOWN);
        }
        // RingRTC's close stops its worker without running the reset it queues first: a call it
        // holds would outlive it, keeping the engine and the microphone. So: torn down first
        // (`Concluded`); one that already ended is torn down already (a second teardown fails).
        let ongoing = {
            let shared = lock(&shared);
            shared.active.is_some() || shared.starting
        };
        if ongoing {
            engine.call_manager.reset();
        }
        let deadline = std::time::Instant::now() + CONCLUDING;
        while lock(&shared).holds_a_call() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if lock(&shared).holds_a_call() {
            tracing::warn!("a call wasn't torn down before the call engine closed");
        }
        if let Err(e) = engine.call_manager.close() {
            tracing::warn!("closing the call engine failed: {e}");
        }
    }
    tracing::info!("the call thread ended");
}

#[allow(clippy::too_many_arguments)]
fn init_engine(
    shared: &Arc<Mutex<Shared>>,
    peeks: &Peeks,
    group: &Group,
    our_aci: &[u8],
    listener: &Arc<dyn EventListener>,
    out_tx: &tokio::sync::mpsc::UnboundedSender<CallOutput>,
    commands: &std::sync::mpsc::Sender<CallCommand>,
) -> Result<Engine, String> {
    let pcf = PeerConnectionFactory::new(&AudioConfig::default(), false, "", None).map_err(|e| e.to_string())?;
    let audio_track = pcf.create_outgoing_audio_track().map_err(|e| e.to_string())?;
    let video_source = pcf.create_outgoing_video_source().map_err(|e| e.to_string())?;
    let video_track = pcf
        .create_outgoing_video_track(&video_source)
        .map_err(|e| e.to_string())?;
    // voice only: the camera never turns on
    video_track.set_enabled(false);
    let bridge = Bridge {
        shared: shared.clone(),
        peeks: peeks.clone(),
        group: group.clone(),
        us: our_aci.to_vec(),
        listener: listener.clone(),
        out_tx: out_tx.clone(),
        commands: commands.clone(),
    };
    let platform = NativePlatform::new(
        pcf.clone(),
        Box::new(bridge.clone()),
        false, // sends are acked through SendResult
        Box::new(bridge.clone()),
        Box::new(bridge.clone()),
    );
    let http = http::DelegatingClient::new(Http(out_tx.clone()));
    let mut call_manager = CallManager::new(platform, http).map_err(|e| e.to_string())?;
    call_manager
        .set_self_uuid(our_aci.to_vec())
        .map_err(|e| e.to_string())?;
    Ok(Engine {
        call_manager,
        pcf,
        audio_track,
        video_track,
    })
}

/// A group's call we didn't get into: the app shows it over, and why.
fn group_failed(listener: &dyn EventListener, conversation_id: String, why: GroupCallEnd) {
    let call = GroupCall {
        ended: Some(why),
        ..GroupCall::default()
    };
    listener.on_event(CoreEvent::GroupCallChanged { conversation_id, call });
}

fn group_connection(state: &ringrtc::core::group_call::ConnectionState) -> GroupCallConnection {
    use ringrtc::core::group_call::ConnectionState;
    match state {
        ConnectionState::NotConnected => GroupCallConnection::NotConnected,
        ConnectionState::Connecting => GroupCallConnection::Connecting,
        ConnectionState::Connected => GroupCallConnection::Connected,
        ConnectionState::Reconnecting => GroupCallConnection::Reconnecting,
    }
}

fn group_join(state: &ringrtc::core::group_call::JoinState) -> GroupCallJoin {
    use ringrtc::core::group_call::JoinState;
    match state {
        JoinState::NotJoined(_) => GroupCallJoin::NotJoined,
        JoinState::Joining => GroupCallJoin::Joining,
        JoinState::Pending(_) => GroupCallJoin::Pending,
        JoinState::Joined(_) => GroupCallJoin::Joined,
    }
}

fn group_ended(reason: &ringrtc::common::CallEndReason) -> GroupCallEnd {
    use ringrtc::common::CallEndReason;
    match reason {
        CallEndReason::DeviceExplicitlyDisconnected => GroupCallEnd::Left,
        CallEndReason::ServerExplicitlyDisconnected
        | CallEndReason::DeniedRequestToJoinCall
        | CallEndReason::RemovedFromCall => GroupCallEnd::Removed,
        CallEndReason::CallManagerIsBusy => GroupCallEnd::Busy,
        CallEndReason::HasMaxDevices => GroupCallEnd::Full,
        _ => GroupCallEnd::Failed,
    }
}

/// A call to `peer_aci` didn't start: why, and its end, so the app's "Calling…" doesn't stay.
fn refused(listener: &dyn EventListener, peer_aci: &str, message: String) {
    listener.on_event(CoreEvent::Error { message });
    listener.on_event(CoreEvent::CallChanged {
        conversation_id: format!("c:{peer_aci}"),
        phase: CallPhase::Ended,
        reason: Some(CallEnd::Failed),
    });
}

fn list_devices(pcf: &mut PeerConnectionFactory) -> AudioDevices {
    let map = |devices: Vec<ringrtc::webrtc::peer_connection_factory::AudioDevice>| {
        devices
            .into_iter()
            .map(|d| AudioDevice {
                id: d.unique_id,
                name: d.name,
            })
            .collect::<Vec<_>>()
    };
    let inputs = pcf
        .get_audio_recording_devices()
        .inspect_err(|e| tracing::warn!("listing microphones failed: {e}"))
        .map(map)
        .unwrap_or_default();
    let outputs = pcf
        .get_audio_playout_devices()
        .inspect_err(|e| tracing::warn!("listing speakers failed: {e}"))
        .map(map)
        .unwrap_or_default();
    AudioDevices {
        current_input: inputs.first().map(|d| d.id.clone()),
        current_output: outputs.first().map(|d| d.id.clone()),
        inputs,
        outputs,
    }
}

/// RingRTC's callbacks (its worker threads): map and forward, never block, never touch presage,
/// never call back into the engine (that goes through `commands`, handled on the call thread).
#[derive(Clone)]
struct Bridge {
    shared: Arc<Mutex<Shared>>,
    peeks: Peeks,
    group: Group,
    /// Our ACI's bytes: how group calls name us.
    us: Vec<u8>,
    listener: Arc<dyn EventListener>,
    out_tx: tokio::sync::mpsc::UnboundedSender<CallOutput>,
    commands: std::sync::mpsc::Sender<CallCommand>,
}

impl Bridge {
    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// One state change of the call with `remote_peer_id`, at `now`.
    fn state_changed(&self, remote_peer_id: &str, call_id: CallId, state: CallState, now: i64) {
        // ids, states and reasons only: this is what a failed call leaves to debug with
        match &state {
            CallState::Ended(reason, _) => tracing::warn!(call = %call_id, ?reason, "call ended"),
            CallState::Rejected(reason) => tracing::warn!(call = %call_id, ?reason, "offer rejected"),
            other => tracing::info!(call = %call_id, state = %other, "call state"),
        }
        let mut shared = lock(&self.shared);
        let offered_at = shared.offers.remove(&call_id.as_u64());
        match &state {
            CallState::Incoming(_) | CallState::Outgoing(_) => _ = shared.held.insert(call_id.as_u64()),
            CallState::Concluded => _ = shared.held.remove(&call_id.as_u64()),
            _ => {}
        }
        // an offer that couldn't start a call (expired while we were away, or we were busy)
        // still was a call we missed, made when it was sent; it needs no active call to be recorded
        if let CallState::Rejected(_) = state {
            let _ = self.out_tx.send(CallOutput::ChatEvent {
                peer_aci: remote_peer_id.to_owned(),
                kind: ChatEventKind::MissedCall,
                value: None,
                at: offered_at.unwrap_or_else(|| {
                    tracing::warn!(call = %call_id, "a rejected offer's send time is unknown: recorded now");
                    now
                }),
            });
            return;
        }
        // the first we hear of a call: remember it
        if matches!(state, CallState::Incoming(_) | CallState::Outgoing(_)) && shared.active.is_none() {
            *shared = Shared {
                active: Some(ActiveCall {
                    call_id_u64: call_id.as_u64(),
                    incoming: matches!(state, CallState::Incoming(_)),
                    connected_at: None,
                }),
                starting: false,
                ringing: false,
                accept_pending: false,
                // muted while it was starting
                muted: shared.muted,
                offers: std::mem::take(&mut shared.offers),
                held: std::mem::take(&mut shared.held),
            };
        }
        let Some(active) = shared.active.clone() else {
            // a call that failed before it started (RingRTC's own refusal): nothing is shown,
            // so say why
            if let CallState::Ended(reason, _) = &state {
                shared.starting = false;
                drop(shared);
                let message = format!("the call couldn't start: {reason:?}");
                refused(&*self.listener, remote_peer_id, message);
            }
            return;
        };
        if active.call_id_u64 != call_id.as_u64() {
            return; // a stale state of a call that is already over
        }
        if matches!(state, CallState::Connected) {
            if let Some(active) = shared.active.as_mut() {
                active.connected_at.get_or_insert(now);
            }
        }
        // an incoming call can be accepted from now on; take an accept the user already gave
        if matches!(state, CallState::Ringing) && active.incoming {
            shared.ringing = true;
            if std::mem::take(&mut shared.accept_pending) {
                let _ = self.commands.send(CallCommand::Accept);
            }
        }
        let mapped = map_state(&active, &state, now);
        if matches!(state, CallState::Incoming(_) | CallState::Outgoing(_)) {
            let _ = self.out_tx.send(CallOutput::NeedRelays {
                call_id_u64: call_id.as_u64(),
            });
        }
        if let Some((kind, value)) = mapped.chat_event {
            let _ = self.out_tx.send(CallOutput::ChatEvent {
                peer_aci: remote_peer_id.to_owned(),
                kind,
                value,
                at: now,
            });
        }
        if mapped.call_over {
            *shared = Shared {
                offers: std::mem::take(&mut shared.offers),
                held: std::mem::take(&mut shared.held),
                ..Shared::default()
            };
        }
        drop(shared);
        if let Some((phase, reason)) = mapped.phase {
            self.listener.on_event(CoreEvent::CallChanged {
                conversation_id: format!("c:{remote_peer_id}"),
                phase,
                reason,
            });
        }
    }
}

impl SignalingSender for Bridge {
    fn send_signaling(
        &self,
        recipient_id: &str,
        call_id: CallId,
        receiver_device_id: Option<ringrtc::common::DeviceId>,
        message: signaling::Message,
    ) -> ringrtc::common::Result<()> {
        let proto = wire::to_proto(call_id, receiver_device_id, &message);
        // a closed router means the core is gone: fail the call now rather than at the timeout
        self.out_tx
            .send(CallOutput::Send {
                peer_aci: recipient_id.to_owned(),
                call_id_u64: call_id.as_u64(),
                proto,
            })
            .map_err(|_| std::io::Error::other("the call router is gone").into())
    }

    fn send_call_message(
        &self,
        recipient_id: ringrtc::lite::sfu::UserId,
        message: Vec<u8>,
        urgency: ringrtc::core::group_call::SignalingMessageUrgency,
    ) -> ringrtc::common::Result<()> {
        let Some(aci) = aci_of(&recipient_id) else {
            return Err(std::io::Error::other("a call message to someone who isn't an ACI").into());
        };
        self.send_opaque(OpaqueTo::Members(vec![aci]), message, urgency)
    }

    fn send_call_message_to_group(
        &self,
        group_id: ringrtc::core::group_call::GroupId,
        message: Vec<u8>,
        urgency: ringrtc::core::group_call::SignalingMessageUrgency,
        recipients_override: std::collections::HashSet<ringrtc::lite::sfu::UserId>,
    ) -> ringrtc::common::Result<()> {
        // only some of the group (media keys go to those in the call): each on their own
        let to = if recipients_override.is_empty() {
            OpaqueTo::Group(group_id)
        } else {
            let mut acis: Vec<String> = recipients_override.iter().filter_map(|u| aci_of(u)).collect();
            acis.sort();
            OpaqueTo::Members(acis)
        };
        self.send_opaque(to, message, urgency)
    }

    fn send_call_message_to_adhoc_group(
        &self,
        _message: Vec<u8>,
        _urgency: ringrtc::core::group_call::SignalingMessageUrgency,
        _expiration: u64,
        _recipients_to_endorsements: std::collections::HashMap<ringrtc::lite::sfu::UserId, Vec<u8>>,
    ) -> ringrtc::common::Result<()> {
        tracing::warn!("call links aren't supported yet");
        Ok(())
    }
}

impl Bridge {
    /// RingRTC needs the group's token or members for its call `client_id`: the core has them.
    fn group_needs(&self, client_id: u32, need: GroupNeed) {
        let mut joined = lock(&self.group);
        let Some(active) = joined.as_mut().filter(|g| g.client_id == client_id) else {
            return;
        };
        if need == GroupNeed::Proof && std::mem::replace(&mut active.proof_asked, true) {
            return; // being fetched
        }
        let conversation_id = Some(active.conversation_id.clone());
        drop(joined);
        if let Some(conversation_id) = conversation_id {
            let _ = self.out_tx.send(CallOutput::GroupNeeds {
                client_id,
                conversation_id,
                need,
            });
        }
    }

    /// The group call `client_id` changed: the app is told all of it, and the group that we
    /// joined, once we have and the call's era is known.
    fn group_changed(&self, client_id: u32, change: impl FnOnce(&mut ActiveGroup)) {
        let mut joined = lock(&self.group);
        let Some(active) = joined.as_mut().filter(|g| g.client_id == client_id) else {
            return;
        };
        change(active);
        let announce = active
            .era_id
            .clone()
            .filter(|_| active.call.join == GroupCallJoin::Joined && !active.announced);
        active.announced |= announce.is_some();
        let (conversation_id, call) = (active.conversation_id.clone(), active.call.clone());
        drop(joined);
        if let Some(era_id) = announce {
            let conversation_id = conversation_id.clone();
            let _ = self.out_tx.send(CallOutput::GroupCallUpdate {
                conversation_id,
                era_id,
            });
        }
        self.listener
            .on_event(CoreEvent::GroupCallChanged { conversation_id, call });
    }

    fn send_opaque(
        &self,
        to: OpaqueTo,
        data: Vec<u8>,
        urgency: ringrtc::core::group_call::SignalingMessageUrgency,
    ) -> ringrtc::common::Result<()> {
        use ringrtc::core::group_call::SignalingMessageUrgency;
        let urgent = matches!(urgency, SignalingMessageUrgency::HandleImmediately);
        self.out_tx
            .send(CallOutput::SendOpaque { to, data, urgent })
            .map_err(|_| std::io::Error::other("the call router is gone").into())
    }
}

impl CallStateHandler for Bridge {
    fn handle_call_state(
        &self,
        remote_peer_id: &str,
        call_id: CallId,
        state: CallState,
    ) -> ringrtc::common::Result<()> {
        self.state_changed(remote_peer_id, call_id, state, Self::now_ms());
        Ok(())
    }

    fn handle_remote_audio_state(&self, _remote_peer_id: &str, _enabled: bool) -> ringrtc::common::Result<()> {
        Ok(())
    }

    fn handle_remote_video_state(&self, _remote_peer_id: &str, _enabled: bool) -> ringrtc::common::Result<()> {
        Ok(())
    }

    fn handle_remote_sharing_screen(&self, _remote_peer_id: &str, _enabled: bool) -> ringrtc::common::Result<()> {
        Ok(())
    }

    fn handle_network_route(&self, _remote_peer_id: &str, _network_route: NetworkRoute) -> ringrtc::common::Result<()> {
        Ok(())
    }

    fn handle_audio_levels(
        &self,
        _remote_peer_id: &str,
        _captured_level: ringrtc::webrtc::peer_connection::AudioLevel,
        _received_level: ringrtc::webrtc::peer_connection::AudioLevel,
    ) -> ringrtc::common::Result<()> {
        Ok(())
    }

    fn handle_low_bandwidth_for_video(&self, _remote_peer_id: &str, _recovered: bool) -> ringrtc::common::Result<()> {
        Ok(())
    }
}

impl GroupUpdateHandler for Bridge {
    fn handle_group_update(&self, update: ringrtc::native::GroupUpdate) -> ringrtc::common::Result<()> {
        use ringrtc::native::GroupUpdate;
        match update {
            ringrtc::native::GroupUpdate::PeekResult {
                request_id,
                peek_result,
            } => {
                let reply = lock(&self.peeks).remove(&request_id);
                let peek = match &peek_result {
                    Ok(info) => Ok(group::peeked(info)),
                    // no call going in the group (a body says why only for call links)
                    Err(status) if *status == http::ResponseStatus::GROUP_CALL_NOT_STARTED => {
                        Ok(GroupCallPeek::default())
                    }
                    // RingRTC's own codes (600 and up): no answer came
                    Err(status) if status.code >= 600 => Err("the call server couldn't be reached".into()),
                    Err(status) => Err(format!("the call server answered {}", status.code)),
                };
                if let Some(reply) = reply {
                    let _ = reply.send(peek);
                }
            }
            GroupUpdate::RequestMembershipProof(client_id) => self.group_needs(client_id, GroupNeed::Proof),
            GroupUpdate::RequestGroupMembers(client_id) => self.group_needs(client_id, GroupNeed::Members),
            GroupUpdate::ConnectionStateChanged(client_id, state) => {
                self.group_changed(client_id, |g| g.call.connection = group_connection(&state));
            }
            GroupUpdate::JoinStateChanged(client_id, state) => {
                self.group_changed(client_id, |g| g.call.join = group_join(&state));
            }
            GroupUpdate::RemoteDeviceStatesChanged(client_id, devices) => {
                let seen = devices
                    .iter()
                    .map(|d| (d.user_id.as_slice(), d.heartbeat_state.audio_muted));
                let others = group::others(seen, &self.us);
                self.group_changed(client_id, |g| g.call.others = others);
            }
            GroupUpdate::PeekChanged { client_id, peek_info } => {
                self.group_changed(client_id, |g| {
                    if peek_info.era_id.is_some() {
                        g.era_id = peek_info.era_id.clone();
                    }
                });
            }
            GroupUpdate::Ended(client_id, reason, _) => {
                // the group hears we left, as it heard we joined (however the call ended)
                let left = lock(&self.group)
                    .as_ref()
                    .filter(|g| g.client_id == client_id && g.announced)
                    .and_then(|g| Some((g.conversation_id.clone(), g.era_id.clone()?)));
                self.group_changed(client_id, |g| {
                    g.call.ended = Some(group_ended(&reason));
                    g.call.join = GroupCallJoin::NotJoined;
                    g.call.connection = GroupCallConnection::NotConnected;
                });
                if let Some((conversation_id, era_id)) = left {
                    let _ = self.out_tx.send(CallOutput::GroupCallUpdate {
                        conversation_id,
                        era_id,
                    });
                }
                let _ = self.commands.send(CallCommand::GroupEnded(client_id));
            }
            ringrtc::native::GroupUpdate::Ring {
                group_id,
                ring_id,
                sender_id,
                update,
            } => match aci_of(&sender_id) {
                Some(sender_aci) => {
                    let _ = self.out_tx.send(CallOutput::GroupRing {
                        group_id,
                        ring_id,
                        sender_aci,
                        update,
                    });
                }
                None => tracing::warn!("a group call ring from someone who isn't an ACI was ignored"),
            },
            // what a voice call here doesn't use: video, reactions, raised hands, network routes,
            // others asking us to mute
            _ => {}
        }
        Ok(())
    }
}

/// Voice only: incoming frames are dropped.
#[derive(Clone)]
struct NoVideo;

impl VideoSink for NoVideo {
    fn on_video_frame(&self, _demux_id: u32, _frame: ringrtc::webrtc::media::VideoFrame) {}
    fn box_clone(&self) -> Box<dyn VideoSink> {
        Box::new(NoVideo)
    }
}

/// RingRTC's requests to the call server: the core sends them (`group::send`) and answers with
/// `CallCommand::HttpAnswer`.
struct Http(tokio::sync::mpsc::UnboundedSender<CallOutput>);

impl http::Delegate for Http {
    fn send_request(&self, request_id: u32, request: http::Request) {
        // none to send it: the core is gone, and the engine closes with it
        let _ = self.0.send(CallOutput::Http { request_id, request });
    }
}

#[cfg(test)]
mod tests {
    use ringrtc::common::{CallEndReason, CallMediaType};
    use ringrtc::core::call_summary::CallSummary;
    use ringrtc::native::RejectReason;

    use super::*;

    struct Quiet;
    impl EventListener for Quiet {
        fn on_event(&self, _: CoreEvent) {}
    }

    /// Proves PCF + cubeb initialize inside sig-core (the spike proved it standalone). The
    /// device cache fills asynchronously on cubeb's worker thread, so poll briefly — the app's
    /// device menus open long after init.
    #[test]
    fn the_call_actor_spawns_and_lists_devices() {
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = spawn(1, vec![0; 16], Arc::new(Quiet), out_tx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(CallCommand::ListAudioDevices { reply }).unwrap();
            let devices = rx.blocking_recv().unwrap();
            if !devices.outputs.is_empty() {
                return; // this development Mac always has at least one output
            }
            assert!(std::time::Instant::now() < deadline, "no audio devices in 5s");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Every sender of `out_tx` is gone (the thread's and the engine's) within 5 s.
    fn wait_until_ended(out_rx: &mut tokio::sync::mpsc::UnboundedReceiver<CallOutput>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(
            out_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the call thread still runs 5s after its handle was dropped"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The core closing (unlink, relink) drops its handle: the thread ends and the engine goes,
    /// though the thread keeps a sender of its own for the engine's callbacks.
    #[test]
    fn dropping_the_handle_ends_the_call_thread() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = spawn(1, vec![0; 16], Arc::new(Quiet), out_tx);
        drop(tx.clone()); // the router drops clones all the time: only the last one ends it
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(CallCommand::ListAudioDevices { reply }).unwrap();
        rx.blocking_recv().unwrap(); // the engine is open
        drop(tx);
        wait_until_ended(&mut out_rx);
    }

    /// A call up as the core closes ends with it: RingRTC's own close can skip tearing it down,
    /// and the call would then keep the engine (and the microphone) alive.
    #[test]
    fn dropping_the_handle_ends_a_call_that_is_up() {
        use ringrtc::core::signaling::{Message, Offer};
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = spawn(1, vec![0; 16], Arc::new(Quiet), out_tx);
        tx.send(CallCommand::Incoming {
            sender_aci: BOB.into(),
            sender_device_id: 1,
            age_secs: 0,
            sent_at_ms: chrono::Utc::now().timestamp_millis(),
            sender_identity_key: vec![],
            receiver_identity_key: vec![],
            calls: vec![wire::IncomingCall {
                call_id: CallId::new(6),
                message: Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap()),
            }],
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // RingRTC took the call: it asks for relays to go on
        while !matches!(out_rx.try_recv(), Ok(CallOutput::NeedRelays { .. })) {
            assert!(
                std::time::Instant::now() < deadline,
                "the offer didn't start a call in 5s"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(tx);
        wait_until_ended(&mut out_rx);
    }

    /// A peek goes to the call server through the core: RingRTC's request, with the group's token
    /// for authorization, comes out as `Http`, and the server's answer, handed back, comes back as
    /// who's in the call. Not found is no call.
    #[test]
    fn a_peek_asks_the_call_server_through_the_core() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = spawn(1, vec![0; 16], Arc::new(Quiet), out_tx);
        let members = group::members(&[7; 32], &[BOB.into()]);
        let mut peek = |status: u16, body: &str| {
            let (reply, peeked) = tokio::sync::oneshot::channel();
            let (token, members) = ("bob:secret".into(), members.clone());
            tx.send(CallCommand::Peek { token, members, reply }).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let (request_id, request) = loop {
                match out_rx.try_recv() {
                    Ok(CallOutput::Http { request_id, request }) => break (request_id, request),
                    Ok(_) | Err(_) => {
                        assert!(std::time::Instant::now() < deadline, "no request in 5s");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            };
            assert_eq!(request.method, http::Method::Get);
            assert_eq!(request.url, "https://sfu.voip.signal.org/v2/conference/participants");
            assert!(request.headers["Authorization"].starts_with("Basic "));
            let response = http::Response {
                status: status.into(),
                body: body.as_bytes().to_vec(),
            };
            tx.send(CallCommand::HttpAnswer {
                request_id,
                response: Some(response),
            })
            .unwrap();
            peeked.blocking_recv().unwrap()
        };
        // the server knows Bob by the hash of his ciphertext under the group's key
        let opaque = ringrtc::lite::sfu::sha256_as_hexstring(&members[0].member_id);
        let going = format!(r#"{{"conferenceId":"era","participants":[{{"opaqueUserId":"{opaque}","demuxId":16}}]}}"#);
        let expected = GroupCallPeek {
            joined: vec![BOB.into()],
            devices: 1,
            creator: None,
            era_id: Some("era".into()),
        };
        assert_eq!(peek(200, &going), Ok(expected));
        assert_eq!(peek(404, ""), Ok(GroupCallPeek::default()), "no call going");
        let said = peek(404, r#"{"reason":"none"}"#);
        assert_eq!(said, Ok(GroupCallPeek::default()), "no call going, with a reason");
        assert_eq!(peek(500, ""), Err("the call server answered 500".into()));
    }

    /// Through the engine, a group call is joined as Signal's apps join one: RingRTC asks for the
    /// group's token and members (the core answers), then asks the call server to let us in. The
    /// server refusing ends the call, which the app hears.
    #[test]
    fn joining_a_group_call_asks_the_core_then_the_call_server() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let tx = spawn(1, vec![0; 16], events.clone(), out_tx);
        let family = format!("g:{}", "07".repeat(32));
        tx.send(CallCommand::JoinGroup {
            conversation_id: family.clone(),
            group_id: vec![9; 32],
            ring: false,
        })
        .unwrap();
        let ended = || {
            let events = events.0.lock().unwrap();
            events.iter().find_map(|e| match e {
                CoreEvent::GroupCallChanged { call, .. } => call.ended,
                _ => None,
            })
        };
        let (mut asked, mut joined) = (vec![], vec![]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ended().is_none() {
            assert!(std::time::Instant::now() < deadline, "not over in 10s; asked {asked:?}");
            match out_rx.try_recv() {
                Ok(CallOutput::GroupNeeds { client_id, need, .. }) => {
                    let answer = match need {
                        GroupNeed::Proof => CallCommand::GroupProof {
                            client_id,
                            token: "bob:token".into(),
                        },
                        GroupNeed::Members => CallCommand::GroupMembers {
                            client_id,
                            members: group::members(&[7; 32], &[BOB.into()]),
                        },
                    };
                    asked.push(need);
                    tx.send(answer).unwrap();
                }
                Ok(CallOutput::Http { request_id, request }) => {
                    // a look first (no call going), then the join, which the server refuses
                    let status = if request.method == http::Method::Get { 404 } else { 500 };
                    joined.push((request.method, request.url));
                    let response = http::Response {
                        status: status.into(),
                        body: vec![],
                    };
                    let response = Some(response);
                    tx.send(CallCommand::HttpAnswer { request_id, response }).unwrap();
                }
                Ok(_) | Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        assert!(
            asked.contains(&GroupNeed::Proof) && asked.contains(&GroupNeed::Members),
            "{asked:?}"
        );
        let participants = "https://sfu.voip.signal.org/v2/conference/participants".to_owned();
        assert!(joined.contains(&(http::Method::Put, participants)), "{joined:?}");
        assert_eq!(ended(), Some(GroupCallEnd::Failed));
    }

    fn group_events(events: &Recorder) -> Vec<(String, GroupCall)> {
        let events = events.0.lock().unwrap();
        let calls = events.iter().filter_map(|e| match e {
            CoreEvent::GroupCallChanged { conversation_id, call } => Some((conversation_id.clone(), call.clone())),
            _ => None,
        });
        calls.collect()
    }

    /// The engine's commands so far are all handled: a device list goes through the same queue.
    fn settled(tx: &CallThread) {
        let (reply, listed) = tokio::sync::oneshot::channel();
        tx.send(CallCommand::ListAudioDevices { reply }).unwrap();
        listed.blocking_recv().unwrap();
    }

    /// Joining the call we're in again is that call, as it is; another group's, while in one, is
    /// refused as busy, the one we're in untouched.
    #[test]
    fn a_second_join_is_the_same_call_and_another_group_is_busy() {
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let tx = spawn(1, vec![0; 16], events.clone(), out_tx);
        let (family, friends) = (format!("g:{}", "07".repeat(32)), format!("g:{}", "08".repeat(32)));
        let join = |conversation_id: &str, group_id| CallCommand::JoinGroup {
            conversation_id: conversation_id.to_owned(),
            group_id,
            ring: false,
        };
        tx.send(join(&family, vec![7; 32])).unwrap();
        tx.send(join(&family, vec![7; 32])).unwrap();
        tx.send(join(&friends, vec![8; 32])).unwrap();
        settled(&tx);
        let seen = group_events(&events);
        let ended = |chat: &str| seen.iter().filter(|(c, _)| c == chat).find_map(|(_, call)| call.ended);
        assert_eq!(ended(&family), None, "still in it");
        assert_eq!(ended(&friends), Some(GroupCallEnd::Busy));
    }

    /// A group call whose token can't be had ends as failed, saying why (RingRTC would wait for
    /// it a day), and the engine can join again.
    #[test]
    fn a_group_call_without_its_token_ends_as_failed() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let tx = spawn(1, vec![0; 16], events.clone(), out_tx);
        let family = format!("g:{}", "07".repeat(32));
        let join = || CallCommand::JoinGroup {
            conversation_id: family.clone(),
            group_id: vec![7; 32],
            ring: false,
        };
        tx.send(join()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let client_id = loop {
            match out_rx.try_recv() {
                Ok(CallOutput::GroupNeeds {
                    client_id,
                    need: GroupNeed::Proof,
                    ..
                }) => break client_id,
                Ok(_) | Err(_) => {
                    assert!(std::time::Instant::now() < deadline, "no token asked for in 5s");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        };
        let why = "the group's call token didn't come: offline".to_owned();
        tx.send(CallCommand::GroupFailed {
            client_id,
            why: why.clone(),
        })
        .unwrap();
        tx.send(join()).unwrap();
        settled(&tx);
        let said = events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::Error { message } if *message == why));
        assert!(said, "the reason is said");
        let calls: Vec<_> = group_events(&events).into_iter().map(|(_, call)| call).collect();
        let failed = calls.iter().position(|c| c.ended == Some(GroupCallEnd::Failed));
        let rejoined = calls.iter().rposition(|c| c.join == GroupCallJoin::Joining);
        assert!(
            failed.is_some() && rejoined > failed,
            "failed, then joined again: {calls:?}"
        );
        assert!(!calls.iter().any(|c| c.ended == Some(GroupCallEnd::Busy)), "not busy");
    }

    /// Leaving a group call before it's joined ends it as left, and the engine can join again.
    #[test]
    fn leaving_a_group_call_ends_it_as_left() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let tx = spawn(1, vec![0; 16], events.clone(), out_tx);
        let join = || CallCommand::JoinGroup {
            conversation_id: format!("g:{}", "07".repeat(32)),
            group_id: vec![9; 32],
            ring: false,
        };
        tx.send(join()).unwrap();
        tx.send(CallCommand::LeaveGroup).unwrap();
        let ends = || {
            let events = events.0.lock().unwrap();
            let ends = events.iter().filter_map(|e| match e {
                CoreEvent::GroupCallChanged { call, .. } => call.ended,
                _ => None,
            });
            ends.collect::<Vec<_>>()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ends().is_empty() {
            assert!(std::time::Instant::now() < deadline, "not over in 10s");
            while out_rx.try_recv().is_ok() {} // nothing answered: left before it got anywhere
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(ends(), [GroupCallEnd::Left]);
        // its client gone: a new join isn't refused as busy
        tx.send(join()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let joining = events
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(
                    |e| matches!(e, CoreEvent::GroupCallChanged { call, .. } if call.join == GroupCallJoin::Joining),
                )
                .count();
            if joining >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "not joined again in 5s: {:?}",
                ends()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(ends(), [GroupCallEnd::Left], "not busy");
    }

    /// Through the engine: an offer delivered a day late is missed when it was sent.
    #[test]
    fn an_offer_delivered_late_is_missed_when_it_was_sent() {
        use ringrtc::core::signaling::{Message, Offer};
        const OFFERED: i64 = 1_000;
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let tx = spawn(1, vec![0; 16], events.clone(), out_tx);
        tx.send(CallCommand::Incoming {
            sender_aci: BOB.into(),
            sender_device_id: 1,
            age_secs: 86_400,
            sent_at_ms: OFFERED,
            sender_identity_key: vec![],
            receiver_identity_key: vec![],
            calls: vec![wire::IncomingCall {
                call_id: CallId::new(5),
                message: Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap()),
            }],
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match out_rx.try_recv() {
                Ok(CallOutput::ChatEvent { peer_aci, kind, at, .. }) => {
                    assert_eq!((peer_aci.as_str(), kind, at), (BOB, ChatEventKind::MissedCall, OFFERED));
                    return;
                }
                Ok(_) => {}
                Err(_) => {
                    let said = events.0.lock().unwrap().clone();
                    assert!(std::time::Instant::now() < deadline, "no missed call in 5s: {said:?}");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }

    // The Bridge is RingRTC's view of us; it is plain state plus channels, so its sequencing is
    // tested without the engine.

    struct Recorder(Mutex<Vec<CoreEvent>>);
    impl EventListener for Recorder {
        fn on_event(&self, e: CoreEvent) {
            self.0.lock().unwrap().push(e);
        }
    }

    struct Harness {
        bridge: Bridge,
        events: Arc<Recorder>,
        out_rx: tokio::sync::mpsc::UnboundedReceiver<CallOutput>,
        commands_rx: std::sync::mpsc::Receiver<CallCommand>,
    }

    fn harness() -> Harness {
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let (commands, commands_rx) = std::sync::mpsc::channel();
        let events = Arc::new(Recorder(Mutex::new(vec![])));
        let bridge = Bridge {
            shared: Arc::new(Mutex::new(Shared::default())),
            peeks: Peeks::default(),
            group: Group::default(),
            us: vec![0; 16],
            listener: events.clone(),
            out_tx,
            commands,
        };
        Harness {
            bridge,
            events,
            out_rx,
            commands_rx,
        }
    }

    const ALICE: &str = "22222222-2222-2222-2222-222222222222";
    const BOB: &str = "33333333-3333-3333-3333-333333333333";

    fn phases(h: &Harness) -> Vec<(CallPhase, Option<CallEnd>)> {
        h.events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CoreEvent::CallChanged { phase, reason, .. } => Some((*phase, *reason)),
                _ => None,
            })
            .collect()
    }

    fn ended(reason: CallEndReason) -> CallState {
        CallState::Ended(reason, CallSummary::default())
    }

    /// `Ended` tells the app; only `Concluded` says RingRTC let go of the call, and closing the
    /// engine between the two would keep the call, and the engine, alive.
    #[test]
    fn a_call_is_held_until_ringrtc_concludes_it() {
        let h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        h.bridge
            .state_changed(ALICE, CallId::new(7), ended(CallEndReason::RemoteHangup), 2_000);
        assert!(
            h.bridge.shared.lock().unwrap().holds_a_call(),
            "ended, not yet torn down"
        );
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Concluded, 2_001);
        assert!(!h.bridge.shared.lock().unwrap().holds_a_call());
    }

    /// A phone starting a call in a group rings us: its ring intention, handed to RingRTC as a
    /// group-call message, comes back as that group's ring from its sender.
    #[test]
    fn a_group_ring_from_a_phone_rings() {
        use presage::libsignal_service::prelude::ProtobufMessage as _;
        use ringrtc::core::group_call::{RingId, RingUpdate};
        use ringrtc::protobuf::signaling::call_message::{ring_intention::Type, RingIntention};
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = spawn(1, vec![0; 16], Arc::new(Quiet), out_tx);
        let ring = ringrtc::protobuf::signaling::CallMessage {
            ring_intention: Some(RingIntention {
                group_id: Some(vec![9; 32]),
                r#type: Some(Type::Ring as i32),
                ring_id: Some(42),
            }),
            ..Default::default()
        };
        tx.send(CallCommand::Opaque {
            sender_aci: BOB.into(),
            sender_device_id: 1,
            age_secs: 0,
            data: ring.encode_to_vec(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match out_rx.try_recv() {
                Ok(CallOutput::GroupRing {
                    group_id,
                    ring_id,
                    sender_aci,
                    update,
                }) => {
                    assert_eq!(
                        (group_id, ring_id, sender_aci.as_str(), update),
                        (vec![9; 32], RingId::from(42), BOB, RingUpdate::Requested)
                    );
                    return;
                }
                Ok(_) | Err(_) => {
                    assert!(std::time::Instant::now() < deadline, "no ring in 5s");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    /// RingRTC's group-call messages: to one member, to the whole group, or (media keys) only to
    /// those it names, each on their own; urgent or not as RingRTC says.
    #[test]
    fn group_call_messages_go_where_ringrtc_says() {
        use ringrtc::core::group_call::SignalingMessageUrgency::{Droppable, HandleImmediately};
        let mut h = harness();
        let id = |aci: &str| {
            presage::libsignal_service::prelude::Uuid::parse_str(aci)
                .unwrap()
                .as_bytes()
                .to_vec()
        };
        let mut sent = || match h.out_rx.try_recv() {
            Ok(CallOutput::SendOpaque { to, data, urgent }) => (to, data, urgent),
            _ => panic!("nothing sent"),
        };
        h.bridge.send_call_message(id(BOB), vec![1], HandleImmediately).unwrap();
        assert_eq!(sent(), (OpaqueTo::Members(vec![BOB.into()]), vec![1], true));
        h.bridge
            .send_call_message_to_group(vec![9; 32], vec![2], Droppable, Default::default())
            .unwrap();
        assert_eq!(sent(), (OpaqueTo::Group(vec![9; 32]), vec![2], false));
        let only = std::collections::HashSet::from([id(BOB), id(ALICE)]);
        h.bridge
            .send_call_message_to_group(vec![9; 32], vec![3], Droppable, only)
            .unwrap();
        assert_eq!(
            sent(),
            (OpaqueTo::Members(vec![ALICE.into(), BOB.into()]), vec![3], false)
        );
        assert!(
            h.bridge.send_call_message(vec![1, 2], vec![4], Droppable).is_err(),
            "not an ACI"
        );
    }

    fn group_calls(h: &Harness) -> Vec<GroupCall> {
        let events = h.events.0.lock().unwrap();
        let calls = events.iter().filter_map(|e| match e {
            CoreEvent::GroupCallChanged { call, .. } => Some(call.clone()),
            _ => None,
        });
        calls.collect()
    }

    /// RingRTC's word on a group call: its needs go to the core; the app hears each change; the
    /// group hears we joined once, when the call's era is known; the end clears the call. Another
    /// call's updates are ignored.
    #[test]
    fn a_group_call_tells_the_app_and_the_group() {
        use ringrtc::core::group_call::JoinState;
        use ringrtc::native::GroupUpdate;
        let mut h = harness();
        let family = format!("g:{}", "07".repeat(32));
        *h.bridge.group.lock().unwrap() = Some(ActiveGroup {
            client_id: 7,
            conversation_id: family.clone(),
            call: GroupCall::default(),
            era_id: None,
            announced: false,
            proof_asked: false,
        });
        let update = |h: &Harness, u: GroupUpdate| h.bridge.handle_group_update(u).unwrap();
        update(&h, GroupUpdate::RequestMembershipProof(7));
        match h.out_rx.try_recv() {
            Ok(CallOutput::GroupNeeds {
                client_id: 7,
                conversation_id,
                need,
            }) => {
                assert_eq!((conversation_id, need), (family.clone(), GroupNeed::Proof))
            }
            _ => panic!("the token wasn't asked for"),
        }
        update(&h, GroupUpdate::RequestMembershipProof(7));
        assert!(h.out_rx.try_recv().is_err(), "being fetched: asked once");
        update(&h, GroupUpdate::RequestMembershipProof(8));
        assert!(h.out_rx.try_recv().is_err(), "another call's");

        update(&h, GroupUpdate::JoinStateChanged(7, JoinState::Joined(16)));
        assert_eq!(group_calls(&h).last().unwrap().join, GroupCallJoin::Joined);
        assert!(h.out_rx.try_recv().is_err(), "no era yet: the group isn't told");
        let era = |e: &str| GroupUpdate::PeekChanged {
            client_id: 7,
            peek_info: ringrtc::lite::sfu::PeekInfo {
                era_id: Some(e.into()),
                ..Default::default()
            },
        };
        update(&h, era("e1"));
        match h.out_rx.try_recv() {
            Ok(CallOutput::GroupCallUpdate {
                conversation_id,
                era_id,
            }) => {
                assert_eq!((conversation_id, era_id.as_str()), (family.clone(), "e1"))
            }
            _ => panic!("the group wasn't told"),
        }
        update(&h, era("e1"));
        assert!(h.out_rx.try_recv().is_err(), "once");

        update(
            &h,
            GroupUpdate::Ended(7, CallEndReason::DeviceExplicitlyDisconnected, CallSummary::default()),
        );
        let last = group_calls(&h).last().unwrap().clone();
        assert_eq!(
            (last.ended, last.join),
            (Some(GroupCallEnd::Left), GroupCallJoin::NotJoined)
        );
        match h.out_rx.try_recv() {
            Ok(CallOutput::GroupCallUpdate { era_id, .. }) => assert_eq!(era_id, "e1", "and that we left"),
            _ => panic!("the group wasn't told we left"),
        }
        assert!(matches!(h.commands_rx.try_recv(), Ok(CallCommand::GroupEnded(7))));
    }

    #[test]
    fn an_incoming_call_is_remembered_and_asks_for_relays() {
        let mut h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        let active = h.bridge.shared.lock().unwrap().active.clone().unwrap();
        assert_eq!(
            (active.call_id_u64, active.incoming, active.connected_at),
            (7, true, None)
        );
        assert!(matches!(
            h.out_rx.try_recv(),
            Ok(CallOutput::NeedRelays { call_id_u64: 7 })
        ));
        assert_eq!(phases(&h), vec![(CallPhase::Incoming, None)]);
    }

    /// Offers that sat in the queue while we were away arrive expired: no call starts, but the
    /// chat still shows the missed call, when it was made rather than when it reached us.
    #[test]
    fn an_expired_offer_is_a_missed_call() {
        let mut h = harness();
        const OFFERED: i64 = 1_000;
        h.bridge.shared.lock().unwrap().offers.insert(5, OFFERED); // what the thread does for an offer
        h.bridge.state_changed(
            BOB,
            CallId::new(5),
            CallState::Rejected(RejectReason::ReceivedOfferExpired {
                age: std::time::Duration::from_secs(86_400),
            }),
            OFFERED + 86_400_000,
        );
        match h.out_rx.try_recv() {
            Ok(CallOutput::ChatEvent {
                peer_aci,
                kind,
                value,
                at,
            }) => {
                assert_eq!(
                    (peer_aci.as_str(), kind, value, at),
                    (BOB, ChatEventKind::MissedCall, None, OFFERED)
                );
            }
            other => panic!("expected a missed-call event, got {}", other.is_ok()),
        }
        assert!(h.bridge.shared.lock().unwrap().active.is_none());
        assert!(h.bridge.shared.lock().unwrap().offers.is_empty(), "its time is let go");
        assert!(phases(&h).is_empty(), "nothing to show");
        // one whose time is unknown is recorded when it reaches us, as before
        h.bridge.state_changed(
            BOB,
            CallId::new(6),
            CallState::Rejected(RejectReason::ReceivedOfferWhileActive),
            5_000,
        );
        assert!(matches!(
            h.out_rx.try_recv(),
            Ok(CallOutput::ChatEvent { at: 5_000, .. })
        ));
    }

    #[test]
    fn a_rejected_offer_while_busy_is_missed_and_leaves_the_active_call_alone() {
        let mut h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        let _ = h.out_rx.try_recv();
        h.bridge.shared.lock().unwrap().offers.insert(8, 1_900);
        h.bridge.state_changed(
            BOB,
            CallId::new(8),
            CallState::Rejected(RejectReason::ReceivedOfferWhileActive),
            2_000,
        );
        match h.out_rx.try_recv() {
            Ok(CallOutput::ChatEvent { peer_aci, kind, at, .. }) => {
                assert_eq!((peer_aci.as_str(), kind, at), (BOB, ChatEventKind::MissedCall, 1_900));
            }
            _ => panic!("expected bob's missed call"),
        }
        assert_eq!(h.bridge.shared.lock().unwrap().active.as_ref().unwrap().call_id_u64, 7);
        assert_eq!(phases(&h).len(), 1, "no phase change for the active call");
    }

    /// Offers reach RingRTC in a batch (a queue drained on reconnect): one keeps its time while
    /// another call comes and goes. A call that rang is recorded when it ends.
    #[test]
    fn an_offer_keeps_its_time_while_another_call_comes_and_goes() {
        let mut h = harness();
        h.bridge.shared.lock().unwrap().offers.extend([(7, 900), (8, 950)]);
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        h.bridge
            .state_changed(ALICE, CallId::new(7), ended(CallEndReason::RemoteHangup), 2_000);
        h.bridge.state_changed(
            BOB,
            CallId::new(8),
            CallState::Rejected(RejectReason::ReceivedOfferExpired {
                age: std::time::Duration::from_secs(120),
            }),
            3_000,
        );
        let mut missed = vec![];
        while let Ok(output) = h.out_rx.try_recv() {
            if let CallOutput::ChatEvent { peer_aci, at, .. } = output {
                missed.push((peer_aci, at));
            }
        }
        assert_eq!(missed, [(ALICE.to_owned(), 2_000), (BOB.to_owned(), 950)]);
        assert!(h.bridge.shared.lock().unwrap().offers.is_empty());
    }

    /// An accept given before RingRTC can take it is replayed the moment the call rings.
    #[test]
    fn an_early_accept_is_taken_when_the_call_rings() {
        let h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        h.bridge.shared.lock().unwrap().accept_pending = true; // what the thread does for an early Accept
        h.bridge.state_changed(ALICE, CallId::new(7), CallState::Ringing, 1_500);
        assert!(matches!(h.commands_rx.try_recv(), Ok(CallCommand::Accept)));
        assert!(h.bridge.shared.lock().unwrap().ringing);
    }

    /// RingRTC refusing a call before it exists (busy engine, internal error) would otherwise
    /// be invisible: the window never opened, so the user needs to hear why.
    #[test]
    fn a_call_that_fails_to_start_is_reported() {
        let h = harness();
        h.bridge.shared.lock().unwrap().starting = true;
        h.bridge
            .state_changed(ALICE, CallId::new(7), ended(CallEndReason::InternalFailure), 1_000);
        let said = h
            .events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::Error { message } if message.contains("couldn't start")));
        assert!(said);
        assert!(!h.bridge.shared.lock().unwrap().starting, "a new Start may follow");
        assert_eq!(
            phases(&h),
            [(CallPhase::Ended, Some(CallEnd::Failed))],
            "the app's Calling… ends"
        );
    }

    #[test]
    fn the_duration_counts_from_the_first_connect() {
        let h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Outgoing(CallMediaType::Audio), 1_000);
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Connected, 5_000);
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Connected, 9_000);
        assert_eq!(
            h.bridge.shared.lock().unwrap().active.as_ref().unwrap().connected_at,
            Some(5_000)
        );
    }

    #[test]
    fn a_stale_end_of_another_call_changes_nothing() {
        let mut h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        let _ = h.out_rx.try_recv();
        h.bridge
            .state_changed(BOB, CallId::new(9), ended(CallEndReason::RemoteHangup), 2_000);
        assert!(h.out_rx.try_recv().is_err(), "no chat event for a foreign call");
        assert_eq!(phases(&h).len(), 1);
        assert!(h.bridge.shared.lock().unwrap().active.is_some());
    }

    #[test]
    fn the_active_call_ending_clears_it_and_reports_why() {
        let mut h = harness();
        h.bridge
            .state_changed(ALICE, CallId::new(7), CallState::Incoming(CallMediaType::Audio), 1_000);
        let _ = h.out_rx.try_recv();
        h.bridge
            .state_changed(ALICE, CallId::new(7), ended(CallEndReason::RemoteHangupAccepted), 3_000);
        assert!(
            h.out_rx.try_recv().is_err(),
            "the phone took it: nothing to record here"
        );
        assert!(h.bridge.shared.lock().unwrap().active.is_none());
        assert_eq!(
            phases(&h).last(),
            Some(&(CallPhase::Ended, Some(CallEnd::AnsweredElsewhere)))
        );
    }
}
