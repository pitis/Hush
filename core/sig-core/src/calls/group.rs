//! Group calls, the core's part: RingRTC's requests to Signal's call server (the SFU), carried
//! here; a group's call token (its membership proof) and its members as RingRTC names them; and
//! what a peek says.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use presage::libsignal_service::configuration::Endpoint;
use presage::libsignal_service::prelude::{PushService, Uuid};
use presage::libsignal_service::protocol::{Aci, ServiceId};
use presage::libsignal_service::push_service::HttpAuthOverride;
use presage::libsignal_service::zkgroup;
use presage::libsignal_service::zkgroup::groups::{GroupMasterKey, GroupSecretParams};
use ringrtc::lite::{http, sfu};

use super::{GroupCallMember, GroupCallPeek};

/// Signal's call server (Signal-Desktop's production config).
pub(crate) const SFU_URL: &str = "https://sfu.voip.signal.org/";

/// A group's call token is good for a day (the call server takes it for 30 hours; RingRTC asks
/// again daily during a call): reused this long.
const TOKEN_KEPT: Duration = Duration::from_secs(12 * 60 * 60);

/// The call tokens fetched, by group master key. Aged by the wall clock, as the server ages them:
/// a monotonic clock stops while the computer sleeps.
#[derive(Default)]
pub(crate) struct Tokens(HashMap<[u8; 32], (String, SystemTime)>);

impl Tokens {
    /// One fetched less than `TOKEN_KEPT` ago; a clock set back counts as too old.
    pub(crate) fn get(&self, key: &[u8; 32], now: SystemTime) -> Option<String> {
        let (token, at) = self.0.get(key)?;
        now.duration_since(*at)
            .is_ok_and(|age| age < TOKEN_KEPT)
            .then(|| token.clone())
    }

    pub(crate) fn put(&mut self, key: [u8; 32], token: String, now: SystemTime) {
        self.0.insert(key, (token, now));
    }

    /// A peek with it failed (refused, say): the next one fetches a new one.
    pub(crate) fn forget(&mut self, key: &[u8; 32]) {
        self.0.remove(key);
    }
}

/// The group's members as RingRTC names them: each ACI's bytes, and the ACI encrypted with the
/// group's key, which is how the call server knows them. An ACI that doesn't parse is left out.
pub(crate) fn members(master_key: &[u8; 32], acis: &[String]) -> Vec<sfu::GroupMember> {
    let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(*master_key));
    acis.iter()
        .filter_map(|aci| Uuid::parse_str(aci).ok())
        .map(|uuid| sfu::GroupMember {
            user_id: uuid.as_bytes().to_vec(),
            member_id: zkgroup::serialize(&params.encrypt_service_id(ServiceId::from(Aci::from(uuid)))),
        })
        .collect()
}

/// Where a look's answer goes.
pub(crate) type PeekReply = tokio::sync::oneshot::Sender<Result<GroupCallPeek, String>>;

/// Who's in the group's call, asked of the call server over the core's connection: RingRTC's own
/// look (`sfu::peek`), without its call engine, so a look opens no audio stack.
pub(crate) async fn peek(
    push: PushService,
    token: &str,
    members: &[sfu::GroupMember],
) -> Result<GroupCallPeek, String> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let http = CoreHttp {
        push,
        runtime: tokio::runtime::Handle::current(),
    };
    peek_with(&http, token, members, move |peek| {
        let _ = reply.send(peek);
    });
    answer
        .await
        .map_err(|_| "the call server's answer was lost".to_owned())?
}

/// The look, over `http`; `done` has the answer.
fn peek_with(
    http: &dyn http::Client,
    token: &str,
    members: &[sfu::GroupMember],
    done: impl FnOnce(Result<GroupCallPeek, String>) + Send + 'static,
) {
    // RingRTC takes the token's bytes as the membership proof
    let Some(auth_header) = sfu::auth_header_from_membership_proof(token.as_bytes()) else {
        return done(Err("the group's call token isn't one".into()));
    };
    let args = sfu::PeekArgs {
        room_id_header: None,
        auth_header,
        member_resolver: Arc::new(sfu::MemberMap::new(members)),
        call_link_root_key: None,
    };
    sfu::peek(http, SFU_URL, args, Box::new(move |result| done(peek_result(&result))));
}

/// What a look's answer says: who's in the call; not found is no call.
fn peek_result(result: &sfu::PeekResult) -> Result<GroupCallPeek, String> {
    match result {
        Ok(info) => Ok(peeked(info)),
        // no call going in the group (a body says why only for call links)
        Err(status) if *status == http::ResponseStatus::GROUP_CALL_NOT_STARTED => Ok(GroupCallPeek::default()),
        // RingRTC's own codes (600 and up): no answer came
        Err(status) if status.code >= 600 => Err("the call server couldn't be reached".into()),
        Err(status) => Err(format!("the call server answered {}", status.code)),
    }
}

/// RingRTC's HTTP client for a look: each request over the core's connection (`send`), on the
/// core's runtime.
struct CoreHttp {
    push: PushService,
    runtime: tokio::runtime::Handle,
}

impl http::Client for CoreHttp {
    fn send_request(&self, request: http::Request, callback: http::ResponseCallback) {
        let push = self.push.clone();
        self.runtime.spawn(async move { callback(send(&push, request).await) });
    }
}

/// Who's in the call, from a peek: each member once, however many devices they joined with.
pub(crate) fn peeked(info: &sfu::PeekInfo) -> GroupCallPeek {
    let aci = |bytes: &[u8]| Uuid::from_slice(bytes).ok().map(|u| u.to_string());
    let mut joined: Vec<String> = Vec::new();
    for member in info.devices.iter().filter_map(|d| d.user_id.as_deref().and_then(aci)) {
        if !joined.contains(&member) {
            joined.push(member);
        }
    }
    GroupCallPeek {
        joined,
        devices: info.devices.len(),
        creator: info.creator.as_deref().and_then(aci),
        era_id: info.era_id.clone(),
    }
}

/// The others in a call, from RingRTC's devices (each device's user and whether it's muted): each
/// person once, in the order they came, us (`own`, our other devices) left out. Muted when any of
/// their devices says so; one that hasn't said yet isn't.
pub(crate) fn others<'a>(
    devices: impl IntoIterator<Item = (&'a [u8], Option<bool>)>,
    own: &[u8],
) -> Vec<GroupCallMember> {
    let mut others: Vec<GroupCallMember> = Vec::new();
    for (user, muted) in devices {
        let Some(aci) = (user != own).then(|| Uuid::from_slice(user).ok()).flatten() else {
            continue;
        };
        let aci = aci.to_string();
        let muted = muted.unwrap_or(false);
        match others.iter_mut().find(|m| m.aci == aci) {
            Some(known) => known.muted |= muted,
            None => others.push(GroupCallMember { aci, muted }),
        }
    }
    others
}

/// RingRTC's audio level (0 to 32767) from which one is heard speaking: Signal-Desktop's lowest
/// (`truncateAudioLevel`, after Signal-Android's `CallParticipant`).
const SPEAKING: u16 = 500;

/// Each of the others' devices' ACI by its demux id, which RingRTC's audio levels name devices by:
/// from RingRTC's devices (each one's demux id and user), ours (`own`, our other devices) left out.
pub(crate) fn demux_ids<'a>(devices: impl IntoIterator<Item = (u32, &'a [u8])>, own: &[u8]) -> HashMap<u32, String> {
    devices
        .into_iter()
        .filter(|&(_, user)| user != own)
        .filter_map(|(demux_id, user)| Some((demux_id, Uuid::from_slice(user).ok()?.to_string())))
        .collect()
}

/// Who's speaking, from RingRTC's audio levels: us (`own`) by our microphone's (`captured`), the
/// others by their devices' (`received`, by demux id), each device's ACI in `devices`.
pub(crate) fn speaking(
    captured: u16,
    received: impl IntoIterator<Item = (u32, u16)>,
    devices: &HashMap<u32, String>,
    own: &[u8],
) -> BTreeSet<String> {
    let us = Uuid::from_slice(own).ok().filter(|_| captured >= SPEAKING);
    let others = received
        .into_iter()
        .filter(|&(_, level)| level >= SPEAKING)
        .filter_map(|(demux_id, _)| devices.get(&demux_id).cloned());
    us.map(|u| u.to_string()).into_iter().chain(others).collect()
}

/// RingRTC's request to the call server, over libsignal-service's connection: the server's
/// certificate chains to Signal's own root, which that connection trusts and the system doesn't.
/// RingRTC sets the authorization (the group's token); the account's credentials aren't sent.
pub(crate) fn request(push: &PushService, request: http::Request) -> Result<reqwest::RequestBuilder, String> {
    let method = match request.method {
        http::Method::Get => reqwest::Method::GET,
        http::Method::Put => reqwest::Method::PUT,
        http::Method::Post => reqwest::Method::POST,
        http::Method::Delete => reqwest::Method::DELETE,
    };
    let url = url::Url::parse(&request.url).map_err(|e| format!("the call server's address: {e}"))?;
    let mut builder = push
        .request(method, Endpoint::Absolute(url), HttpAuthOverride::Unidentified)
        .map_err(|e| e.to_string())?;
    for (name, value) in request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    Ok(builder)
}

/// Sends it: the server's answer whatever its status (RingRTC reads it), or none if it couldn't
/// be had.
pub(crate) async fn send(push: &PushService, sent: http::Request) -> Option<http::Response> {
    let answer = async {
        let response = request(push, sent)?.send().await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(|e| e.to_string())?.to_vec();
        Ok::<_, String>(http::Response {
            status: status.into(),
            body,
        })
    };
    answer
        .await
        .inspect_err(|e| tracing::warn!(error = %e, "a request to the call server failed"))
        .ok()
}

#[cfg(test)]
mod tests {
    use presage::libsignal_service::configuration::SignalServers;
    use presage::libsignal_service::zkgroup::groups::UuidCiphertext;

    use super::*;

    const ANA: &str = "22222222-2222-2222-2222-222222222222";
    const BO: &str = "33333333-3333-3333-3333-333333333333";

    fn bytes(aci: &str) -> Vec<u8> {
        Uuid::parse_str(aci).unwrap().as_bytes().to_vec()
    }

    #[test]
    fn a_token_is_reused_for_half_a_day() {
        let (key, now) = ([1; 32], SystemTime::now());
        let mut tokens = Tokens::default();
        assert_eq!(tokens.get(&key, now), None);
        tokens.put(key, "t".into(), now);
        assert_eq!(tokens.get(&key, now + TOKEN_KEPT / 2).as_deref(), Some("t"));
        assert_eq!(tokens.get(&key, now + TOKEN_KEPT), None, "fetched again");
        assert_eq!(
            tokens.get(&key, now - Duration::from_secs(60)),
            None,
            "the clock set back"
        );
        assert_eq!(tokens.get(&[2; 32], now), None, "another group's");
        tokens.forget(&key);
        assert_eq!(tokens.get(&key, now), None, "a refused one goes");
    }

    /// The call server knows a member by their ACI encrypted with the group's key: it must
    /// decrypt back to them.
    #[test]
    fn members_are_named_by_their_aci_and_its_ciphertext() {
        let key = [7; 32];
        let members = members(&key, &[ANA.into(), "not an aci".into(), BO.into()]);
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].user_id, bytes(ANA));
        let params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key));
        let ciphertext: UuidCiphertext = zkgroup::deserialize(&members[1].member_id).unwrap();
        let bo = ServiceId::from(Aci::from(Uuid::parse_str(BO).unwrap()));
        assert_eq!(params.decrypt_service_id(ciphertext).unwrap(), bo);
    }

    #[test]
    fn the_others_in_a_call_are_each_once_without_us() {
        let (ana, bo, me) = (bytes(ANA), bytes(BO), bytes("11111111-1111-1111-1111-111111111111"));
        let devices = [
            (ana.as_slice(), Some(false)),
            (me.as_slice(), Some(true)),
            (bo.as_slice(), None),
            (ana.as_slice(), Some(true)),
            (&[1, 2][..], Some(true)),
        ];
        let member = |aci: &str, muted| GroupCallMember { aci: aci.into(), muted };
        assert_eq!(others(devices, &me), [member(ANA, true), member(BO, false)]);
    }

    /// Our other devices (the phone) aren't the others: heard there isn't us heard here.
    #[test]
    fn the_others_devices_are_named_by_demux_id_without_ours() {
        let (ana, me) = (bytes(ANA), bytes("11111111-1111-1111-1111-111111111111"));
        let devices = [
            (16, ana.as_slice()),
            (32, me.as_slice()),
            (48, &[1, 2][..]),
            (64, ana.as_slice()),
        ];
        let ids = demux_ids(devices, &me);
        assert_eq!(ids, HashMap::from([(16, ANA.to_owned()), (64, ANA.to_owned())]));
    }

    #[test]
    fn who_speaks_is_heard_from_the_lowest_level() {
        const ME: &str = "11111111-1111-1111-1111-111111111111";
        let devices = HashMap::from([(16, ANA.to_owned()), (32, BO.to_owned()), (48, ANA.to_owned())]);
        let heard = |captured, received: &[(u32, u16)]| speaking(captured, received.to_vec(), &devices, &bytes(ME));
        let set = |acis: &[&str]| acis.iter().map(|&a| a.to_owned()).collect::<BTreeSet<_>>();
        assert_eq!(
            heard(SPEAKING - 1, &[(16, SPEAKING - 1)]),
            set(&[]),
            "under it: silence"
        );
        assert_eq!(heard(SPEAKING, &[]), set(&[ME]), "us, by our microphone");
        assert_eq!(
            heard(0, &[(16, 0), (48, 20_000), (32, SPEAKING), (64, 30_000)]),
            set(&[ANA, BO]),
            "on any of their devices; one not listed is no one"
        );
    }

    /// How the fake call server answers a request.
    type Answer = Box<dyn Fn(&http::Request) -> Option<http::Response> + Send + Sync>;

    /// A fake call server: answers each request on the spot.
    struct Server(Answer);

    impl http::Client for Server {
        fn send_request(&self, request: http::Request, callback: http::ResponseCallback) {
            callback((self.0)(&request))
        }
    }

    /// A look asks the call server (no call engine): a GET to its participants, authorized with
    /// the group's token. The answer naming Bo by the hash of his ciphertext is Bo in the call;
    /// not found is no call; an error or no answer is said.
    #[test]
    fn a_look_at_a_call_asks_the_call_server() {
        let members = members(&[7; 32], &[BO.into()]);
        let look = |answer: Option<(u16, String)>| {
            let (tx, rx) = std::sync::mpsc::channel();
            let server = Server(Box::new(move |request| {
                assert_eq!(request.method, http::Method::Get);
                assert_eq!(request.url, "https://sfu.voip.signal.org/v2/conference/participants");
                // RingRTC's form: the token's first part, then the whole token
                assert_eq!(request.headers["Authorization"], "Basic Ym86Ym86dG9rZW4=");
                answer.clone().map(|(status, body)| http::Response {
                    status: status.into(),
                    body: body.into_bytes(),
                })
            }));
            peek_with(&server, "bo:token", &members, move |peek| tx.send(peek).unwrap());
            rx.recv().unwrap()
        };
        let opaque = sfu::sha256_as_hexstring(&members[0].member_id);
        let going = format!(r#"{{"conferenceId":"era","participants":[{{"opaqueUserId":"{opaque}","demuxId":16}}]}}"#);
        let expected = GroupCallPeek {
            joined: vec![BO.into()],
            devices: 1,
            creator: None,
            era_id: Some("era".into()),
        };
        assert_eq!(look(Some((200, going))), Ok(expected));
        assert_eq!(
            look(Some((404, String::new()))),
            Ok(GroupCallPeek::default()),
            "no call going"
        );
        let said = look(Some((404, r#"{"reason":"none"}"#.into())));
        assert_eq!(said, Ok(GroupCallPeek::default()), "no call going, with a reason");
        assert_eq!(
            look(Some((500, String::new()))),
            Err("the call server answered 500".into())
        );
        assert_eq!(look(None), Err("the call server couldn't be reached".into()));
    }

    #[test]
    fn a_peek_names_each_member_once() {
        let device = |demux_id, user: Option<&str>| sfu::PeekDeviceInfo {
            demux_id,
            user_id: user.map(bytes),
            requires_svc: false,
        };
        let info = sfu::PeekInfo {
            devices: vec![
                device(16, Some(ANA)),
                device(32, Some(BO)),
                device(48, Some(ANA)),
                device(64, None),
            ],
            creator: Some(bytes(BO)),
            era_id: Some("era".into()),
            ..Default::default()
        };
        assert_eq!(
            peeked(&info),
            GroupCallPeek {
                joined: vec![ANA.into(), BO.into()],
                devices: 4,
                creator: Some(BO.into()),
                era_id: Some("era".into()),
            }
        );
        assert_eq!(peeked(&sfu::PeekInfo::default()), GroupCallPeek::default(), "no call");
    }

    /// As RingRTC made it, its authorization included; nothing of the account's added, though the
    /// connection has the account's credentials (as the core's has).
    #[test]
    fn a_call_server_request_goes_as_ringrtc_made_it() {
        use presage::libsignal_service::configuration::ServiceCredentials;
        use std::str::FromStr as _;
        let credentials = ServiceCredentials {
            aci: Some(Uuid::parse_str(ANA).unwrap()),
            pni: None,
            phonenumber: presage::libsignal_service::protocol::E164::from_str("+15555550123").unwrap(),
            password: Some("account password".into()),
            device_id: None,
        };
        let push = PushService::new(SignalServers::Production, Some(credentials), "Hush");
        let url = "https://sfu.voip.signal.org/v2/conference/participants";
        let made = http::Request {
            method: http::Method::Put,
            url: url.into(),
            headers: HashMap::from([("Authorization".to_owned(), "Basic dG9rZW4=".to_owned())]),
            body: Some(vec![1, 2, 3]),
        };
        let built = request(&push, made).unwrap().build().unwrap();
        assert_eq!(built.method(), reqwest::Method::PUT);
        assert_eq!(built.url().as_str(), url);
        let auth: Vec<_> = built.headers().get_all("authorization").iter().collect();
        assert_eq!(auth, ["Basic dG9rZW4="], "RingRTC's alone");
        assert_eq!(built.body().and_then(|b| b.as_bytes()), Some(&[1, 2, 3][..]));
    }
}
