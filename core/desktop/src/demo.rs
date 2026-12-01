//! Made-up chats for `--snapshot`: the screens render without a core or anyone's real messages.

use sig_core::projection::{
    Attachment, AttachmentState, BodyRange, ChatEvent, ChatEventKind, Conversation, ConversationKind, FileSummary,
    LinkPreview, Message, MessageKey, MessageKind, MessageStatus, OutgoingFile, Poll, PollOption, PreviewDraft, Quote,
    Reaction, SearchHit, StickerInfo, StickerPackInfo, Story, StoryText, TextStyle, HIGHLIGHT_END, HIGHLIGHT_START,
};

pub const ME: &str = "00000000-0000-4000-8000-000000000000";
pub const ANA: &str = "11111111-1111-4111-8111-111111111111";
pub const BOGDAN: &str = "22222222-2222-4222-8222-222222222222";
/// Asks to message us: a message request.
pub const STRANGER: &str = "33333333-3333-4333-8333-333333333333";
/// Ana's number (a fictional one, 555-01xx), which the made-up Contacts has a photo for.
pub const ANA_PHONE: &str = "+12025550142";
const HOUR: i64 = 3_600_000;

pub fn names() -> Vec<(String, String)> {
    [(ANA, "Ana Popescu"), (BOGDAN, "Bogdan Ionescu")]
        .into_iter()
        .map(|(aci, name)| (aci.to_owned(), name.to_owned()))
        .collect()
}

/// The Family group's members but us.
pub fn members() -> Vec<String> {
    vec![ANA.into(), BOGDAN.into()]
}

/// What `Hush::demo_compose` types: "Thanks" bold, a mention of Ana, "big pot" italic.
pub fn compose_ranges() -> Vec<BodyRange> {
    vec![
        styled(0, 6, TextStyle::Bold),
        BodyRange {
            start: 7,
            length: 1,
            style: TextStyle::Mention { aci: ANA.into() },
        },
        styled(25, 7, TextStyle::Italic),
    ]
}

fn styled(start: u32, length: u32, style: TextStyle) -> BodyRange {
    BodyRange { start, length, style }
}

fn chat(id: &str, kind: ConversationKind, title: &str, ago_hours: i64, preview: &str) -> Conversation {
    let now = chrono::Utc::now().timestamp_millis();
    Conversation {
        id: id.into(),
        kind,
        title: title.into(),
        last_message_at: now - ago_hours * HOUR,
        last_message_preview: preview.into(),
        last_message_ranges: vec![],
        unread_count: 0,
        last_message_author: ANA.into(),
        last_message_outgoing: false,
        last_message_status: MessageStatus::Read,
        last_message_deleted: false,
        last_message_file: None,
        expire_timer: 0,
        last_message_kind: MessageKind::Normal,
        last_message_undecryptable: false,
        archived: false,
        pinned_order: None,
        mute_until: 0,
        marked_unread: false,
        blocked: false,
        whitelisted: true,
        message_request: false,
        group_invitation: false,
        group_join_requested: false,
        avatar: None,
        username: None,
        note: None,
        phone: None,
        chat_color: None,
        wallpaper: None,
    }
}

pub fn chats() -> Vec<Conversation> {
    let mut family = chat(
        "g:01",
        ConversationKind::Group,
        "Family",
        0,
        "Dinner at 8? I'll bring dessert 🍰",
    );
    family.unread_count = 3;
    family.pinned_order = Some(0);
    let mut ana = chat(
        &format!("c:{ANA}"),
        ConversationKind::Direct,
        "Ana Popescu",
        1,
        "See you tomorrow!",
    );
    ana.username = Some("ana.42".into());
    ana.note = Some("Met at the climbing gym. Allergic to peanuts: no satay when she comes over".into());
    ana.phone = Some(ANA_PHONE.into());
    let mut bogdan = chat(
        &format!("c:{BOGDAN}"),
        ConversationKind::Direct,
        "Bogdan Ionescu",
        5,
        "",
    );
    bogdan.last_message_outgoing = true;
    bogdan.last_message_file = Some(FileSummary {
        content_type: "image/jpeg".into(),
        file_name: None,
        is_voice_note: false,
    });
    let mut note = chat(
        &format!("c:{ME}"),
        ConversationKind::Direct,
        "",
        30,
        "Passport number is in the drawer",
    );
    // all of Note to Self's are ours
    note.last_message_outgoing = true;
    let mut club = chat(
        "g:02",
        ConversationKind::Group,
        "Book club",
        80,
        "Next one: The Left Hand of Darkness",
    );
    club.last_message_author = BOGDAN.into();
    club.unread_count = 12;
    let mut stranger = chat(&format!("c:{STRANGER}"), ConversationKind::Direct, "", 200, "Hi!");
    stranger.message_request = true;
    stranger.username = Some("radu.42".into());
    // archived: the archive, or a search, shows it
    let mut swap = chat("g:03", ConversationKind::Group, "Book swap", 900, "Who has Dune?");
    swap.archived = true;
    vec![family, ana, bogdan, note, club, stranger, swap]
}

fn message(author: &str, ago_minutes: i64, body: &str) -> Message {
    let at = chrono::Utc::now().timestamp_millis() - ago_minutes * 60_000;
    Message {
        conversation_id: "g:01".into(),
        author: author.into(),
        sent_at: at,
        received_at: at,
        body: Some(body.into()),
        ranges: vec![],
        is_outgoing: author == ME,
        status: MessageStatus::Read,
        edited: false,
        deleted: false,
        quote: None,
        kind: MessageKind::Normal,
        expires_in: 0,
        expires_at: None,
        story: None,
    }
}

/// Ana's chat, disappearing messages turned on: its messages, oldest first, and its events of each
/// kind, among them messages a day back (answered by a reset) and just now that couldn't be
/// decrypted.
pub fn timed_chat() -> (Vec<Message>, Vec<ChatEvent>) {
    use ChatEventKind::*;
    let chat = format!("c:{ANA}");
    let say = |author: &str, ago_minutes: i64, body: &str, timed: bool| {
        let mut m = message(author, ago_minutes, body);
        m.conversation_id = chat.clone();
        m.expires_in = if timed { 604_800 } else { 0 };
        m
    };
    let messages = vec![
        say(ANA, 120, "Did you get my messages yesterday?", false),
        say(ME, 118, "Only some, the rest didn't come through", false),
        say(ANA, 58, "I've turned on disappearing messages here", true),
        say(ME, 55, "Good idea 👍", true),
    ];
    let now = chrono::Utc::now().timestamp_millis();
    let event = |id: i64, ago_minutes: i64, kind, value| ChatEvent {
        id,
        conversation_id: chat.clone(),
        at: now - ago_minutes * 60_000,
        kind,
        author: ANA.into(),
        value,
    };
    let day_back = 26 * 60;
    let events = vec![
        event(1, day_back + 10, DecryptionFailed, None),
        event(2, day_back + 9, DecryptionFailed, None),
        event(3, day_back, SessionReset, None),
        event(4, 100, MissedCall, None),
        event(5, 95, OutgoingCall, Some(125)),
        event(6, 60, TimerChanged, Some(604_800)),
        event(7, 50, SafetyNumberChanged, None),
        event(8, 30, IncomingCall, Some(42)),
        event(9, 10, DecryptionFailed, None),
    ];
    (messages, events)
}

/// The Family group's call, going: Ana started it and rang us, and the ring was missed.
pub fn group_call_events() -> Vec<ChatEvent> {
    let now = chrono::Utc::now().timestamp_millis();
    let event = |id: i64, ago_seconds: i64, kind| ChatEvent {
        id,
        conversation_id: "g:01".into(),
        at: now - ago_seconds * 1000,
        kind,
        author: ANA.into(),
        value: None,
    };
    vec![
        event(1, 50, ChatEventKind::GroupCall),
        event(2, 0, ChatEventKind::MissedGroupCall),
    ]
}

/// A call's microphones and speakers, the built-in ones in use.
pub fn audio_devices() -> sig_core::AudioDevices {
    let device = |id: &str, name: &str| sig_core::AudioDevice {
        id: id.into(),
        name: name.into(),
    };
    sig_core::AudioDevices {
        inputs: vec![device("mic", "Built-in Microphone"), device("headset-mic", "Headset")],
        outputs: vec![device("speakers", "Built-in Speakers"), device("headset", "Headset")],
        current_input: Some("mic".into()),
        current_output: Some("speakers".into()),
    }
}

/// A made-up safety number with Ana: its digits, and bytes for its code, as many as a real one's.
pub fn safety_number() -> (String, Vec<u8>) {
    let digits = "053168194274630518092736415280937164052839174605283917460528391746";
    (digits[..60].into(), (0..74u8).map(|i| i.wrapping_mul(97)).collect())
}

/// The message request's messages.
pub fn request() -> Vec<Message> {
    let mut hi = message(STRANGER, 200 * 60, "Hi!");
    hi.conversation_id = format!("c:{STRANGER}");
    vec![hi]
}

/// Messages found for "book" in every chat, newest first.
pub fn hits() -> Vec<SearchHit> {
    let hit = |chat: &str, author: &str, ago_minutes: i64, snippet: &str| {
        let mut message = message(author, ago_minutes, "");
        message.conversation_id = chat.into();
        SearchHit {
            message,
            snippet: snippet
                .replace('[', &HIGHLIGHT_START.to_string())
                .replace(']', &HIGHLIGHT_END.to_string()),
        }
    };
    vec![
        hit(
            "g:01",
            ANA,
            44,
            "…says the table is [book]ed for 8, the usual place near the park…",
        ),
        hit(&format!("c:{ANA}"), ME, 3 * 60, "I'll bring back your [book] tomorrow"),
        hit("g:02", BOGDAN, 80 * 60, "Next [book]: The Left Hand of Darkness"),
        hit(
            "g:03",
            ANA,
            900 * 60,
            "Anyone want my old [book]s? Dune, Solaris and a few more",
        ),
    ]
}

/// The messages with `word` in them, newest first, as the core finds them.
pub fn found(messages: &[Message], word: &str) -> Vec<SearchHit> {
    let marked = format!("{HIGHLIGHT_START}{word}{HIGHLIGHT_END}");
    let with = messages
        .iter()
        .rev()
        .filter(|m| m.body.as_deref().is_some_and(|b| b.contains(word)));
    with.map(|m| SearchHit {
        message: m.clone(),
        snippet: m.body.clone().unwrap_or_default().replace(word, &marked),
    })
    .collect()
}

/// The "Family" group's newest messages, oldest first.
pub fn messages() -> Vec<Message> {
    let mut mention = message(BOGDAN, 26 * 60, "\u{FFFC} can you bring the big pot?");
    mention.ranges = vec![BodyRange {
        start: 0,
        length: 1,
        style: TextStyle::Mention { aci: ME.into() },
    }];
    let mut salad = message(ME, 26 * 60 - 3, "Sure! And I'll make the salad.");
    salad.quote = Some(Quote {
        author: BOGDAN.into(),
        sent_at: mention.sent_at,
        text: mention.body.clone(),
        ranges: mention.ranges.clone(),
    });
    let mut delivered = message(ME, 40, "On my way, 20 minutes");
    delivered.status = MessageStatus::Delivered;
    delivered.edited = true;
    delivered.ranges = vec![styled(11, 10, TextStyle::Monospace)];
    let mut booked = message(ANA, 44, "Mum says the table is booked for 8, the usual place near the park. Parking is tricky, so come early or take the tram.");
    booked.ranges = vec![styled(33, 1, TextStyle::Bold), styled(36, 15, TextStyle::Italic)];
    let mut surprise = message(ANA, 42, "Don't tell Mum: the surprise is a cake from Dulce 🎂");
    surprise.ranges = vec![styled(32, 20, TextStyle::Spoiler)];
    let mut traffic = message(BOGDAN, 5, "Traffic is terrible today");
    traffic.ranges = vec![styled(11, 8, TextStyle::Strikethrough)];
    let mut failed = message(ME, 3, "Running a bit late");
    failed.status = MessageStatus::Failed;
    let mut sending = message(ME, 1, "Dinner at 8? I'll bring dessert 🍰");
    sending.status = MessageStatus::Pending;
    let mut deleted = message(ANA, 30, "");
    deleted.deleted = true;
    deleted.body = None;
    vec![
        message(ANA, 26 * 60 + 5, "Who's coming on Sunday?"),
        mention,
        salad,
        message(ANA, 45, "Great, everyone's in 🎉"),
        booked,
        surprise,
        delivered,
        deleted,
        traffic,
        failed,
        sending,
    ]
}

/// `n` older messages of the "Family" group, oldest first: the days before `messages`.
pub fn history(n: usize) -> Vec<Message> {
    const SAID: [&str; 6] = [
        "Did anyone see the match last night?",
        "Photos from the weekend are in the album",
        "Who's bringing the chairs?",
        "Sounds good 👍",
        "I can pick up Grandma on the way, if that helps. Tell me by Friday.",
        "Running late, start without me",
    ];
    let authors = [ANA, BOGDAN, ME];
    (0..n)
        .map(|i| message(authors[i % 3], 3 * 24 * 60 + (n - i) as i64 * 7, SAID[i % SAID.len()]))
        .collect()
}

/// Newer than `messages`: Ana's link with its preview (the picture made up below), then Bogdan's
/// group invite link.
pub fn link_messages() -> (Vec<Message>, LinkPreview) {
    let url = "https://dulce.example/menu";
    let mut place = message(ANA, 0, &format!("This is the place, with the terrace: {url}"));
    place.sent_at += 1_000;
    let mut group = message(
        BOGDAN,
        0,
        "Cousins, join here: https://signal.group/#CjQKIBXf3rEcaOEPjx",
    );
    group.sent_at += 2_000;
    let preview = LinkPreview {
        url: url.into(),
        title: Some("Dulce — cakes, coffee and a garden terrace".into()),
        description: None,
        image: Some(Attachment {
            id: 100,
            message: place.key(),
            content_type: "image/png".into(),
            file_name: None,
            size: 120_000,
            width: None,
            height: None,
            is_voice_note: false,
            path: Some("demo-preview".into()),
            state: AttachmentState::Ready,
            available: true,
        }),
    };
    (vec![place, group], preview)
}

/// The preview of the link being written.
pub fn preview_draft() -> PreviewDraft {
    PreviewDraft {
        url: "https://maps.example/dulce".into(),
        title: Some("Dulce · Strada Florilor 12".into()),
        description: Some("Cakes and coffee, with a garden terrace. Open every day 8–22.".into()),
        image: Some(OutgoingFile {
            path: "demo-draft".into(),
            content_type: "image/png".into(),
            width: None,
            height: None,
            is_voice_note: false,
        }),
    }
}

/// Who sent the messages with files in Bogdan's chat, and how many minutes ago, oldest first.
const FILES_AGO: [(&str, i64); 7] = [
    (BOGDAN, 90),
    (BOGDAN, 80),
    (BOGDAN, 70),
    (BOGDAN, 60),
    (BOGDAN, 50),
    (BOGDAN, 40),
    (ME, 20),
];

/// Bogdan's chat: a voice message, a file, files still to download, on their way or failed, a
/// captioned photo, and one of ours (the pictures last, where the timeline opens).
pub fn file_messages() -> Vec<Message> {
    let captions = [None, None, None, None, None, Some("The view from the hotel"), None];
    FILES_AGO
        .iter()
        .zip(captions)
        .map(|(&(author, ago), caption)| {
            let mut m = message(author, ago, caption.unwrap_or_default());
            m.conversation_id = format!("c:{BOGDAN}");
            m.body = caption.map(Into::into);
            m
        })
        .collect()
}

/// The files of `file_messages`, one each.
pub fn files(messages: &[Message]) -> Vec<Attachment> {
    let file = |i: usize, content_type: &str, name: Option<&str>, size: u64, state: AttachmentState| Attachment {
        id: i as i64 + 1,
        message: messages[i].key(),
        content_type: content_type.into(),
        file_name: name.map(Into::into),
        size,
        width: None,
        height: None,
        is_voice_note: false,
        path: (state == AttachmentState::Ready).then(|| format!("demo-{i}")),
        state,
        available: true,
    };
    let mut voice = file(0, "audio/aac", None, 160_000, AttachmentState::Ready);
    voice.is_voice_note = true;
    let mut later = file(2, "image/jpeg", None, 3_100_000, AttachmentState::Pending);
    (later.width, later.height) = (Some(4032), Some(3024));
    let mut hotel = file(5, "image/jpeg", None, 2_400_000, AttachmentState::Ready);
    (hotel.width, hotel.height) = (Some(1600), Some(1200));
    let mut ours = file(6, "image/jpeg", None, 1_800_000, AttachmentState::Ready);
    (ours.width, ours.height) = (Some(1200), Some(800));
    vec![
        voice,
        file(
            1,
            "application/pdf",
            Some("Menu.pdf"),
            1_234_567,
            AttachmentState::Ready,
        ),
        later,
        file(
            3,
            "video/mp4",
            Some("Beach.mp4"),
            18_500_000,
            AttachmentState::Downloading,
        ),
        file(
            4,
            "application/zip",
            Some("Tickets.zip"),
            340_000,
            AttachmentState::Failed,
        ),
        hotel,
        ours,
    ]
}

/// A made-up photo, as PNG: a dusk sky over the sea.
pub fn picture() -> Vec<u8> {
    let sky = image::RgbaImage::from_fn(800, 600, |_, y| {
        let t = y as f32 / 600.;
        let (top, bottom) = if t < 0.62 {
            ([64., 92., 170.], [244., 164., 120.])
        } else {
            ([40., 70., 110.], [20., 36., 60.])
        };
        let t = if t < 0.62 { t / 0.62 } else { (t - 0.62) / 0.38 };
        let mix = |i: usize| (top[i] + (bottom[i] - top[i]) * t) as u8;
        image::Rgba([mix(0), mix(1), mix(2), 255])
    });
    let mut out = std::io::Cursor::new(vec![]);
    sky.write_to(&mut out, image::ImageFormat::Png)
        .expect("a picture in memory is written");
    out.into_inner()
}

/// Reactions to "everyone's in" (ours among them) and to the salad.
pub fn reactions(messages: &[Message]) -> Vec<(MessageKey, Vec<Reaction>)> {
    let react = |reactor: &str, emoji: &str| Reaction {
        reactor: reactor.into(),
        emoji: emoji.into(),
    };
    let to = |body: &str| {
        messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .map(Message::key)
    };
    let everyone = [react(BOGDAN, "❤️"), react(ME, "❤️"), react(ANA, "🎉")];
    let salad = [react(ANA, "👍")];
    [
        ("Great, everyone's in 🎉", everyone.to_vec()),
        ("Sure! And I'll make the salad.", salad.to_vec()),
    ]
    .into_iter()
    .filter_map(|(body, r)| Some((to(body)?, r)))
    .collect()
}

const CARMEN: &str = "44444444-4444-4444-8444-444444444444";
const IOANA: &str = "55555555-5555-4555-8555-555555555555";

/// The names Group Info shows beyond the chats'.
pub fn group_names() -> Vec<(String, String)> {
    [(CARMEN, "Carmen Dobre"), (IOANA, "Ioana Marin")]
        .into_iter()
        .map(|(aci, name)| (aci.to_owned(), name.to_owned()))
        .collect()
}

/// The Family group as its admin sees it: Ana an admin too, Ioana invited, Bogdan asking to join.
pub fn group_info() -> sig_core::GroupInfo {
    let member = |aci: &str, admin| sig_core::GroupMember { aci: aci.into(), admin };
    sig_core::GroupInfo {
        description: "Sunday dinners and who brings what".into(),
        members: vec![member(CARMEN, false), member(ANA, true), member(ME, true)],
        invited: vec![IOANA.into()],
        requesting: vec![BOGDAN.into()],
        link_access: sig_core::LinkAccess::Approval,
        link: Some("https://signal.group/#demo".into()),
        member: true,
        admin: true,
        can_edit_details: true,
        can_add_members: true,
    }
}

/// The "Family" group's polls and view-once media, oldest first: ours (open, so it can be ended),
/// Ana's ended with our vote; view-once media viewed, still to download and to open. With each
/// poll's votes.
pub fn poll_messages() -> (Vec<Message>, Vec<(MessageKey, Poll)>) {
    let kind = |m: &mut Message, kind: MessageKind| {
        m.body = None;
        m.kind = kind;
    };
    let poll = |author: &str, ago: i64, question: &str| {
        let mut m = message(author, ago, "");
        kind(
            &mut m,
            MessageKind::Poll {
                question: Some(question.into()),
            },
        );
        m
    };
    let once = |author: &str, ago: i64, viewed: bool| {
        let mut m = message(author, ago, "");
        kind(&mut m, MessageKind::ViewOnce { viewed });
        m
    };
    let option = |text: &str, voters: &[&str]| PollOption {
        text: text.into(),
        voters: voters.iter().map(|v| v.to_string()).collect(),
    };
    let trip = poll(ME, 60, "Which weekend for the trip?");
    let dinner = poll(ANA, 30, "Where should we eat on Saturday?");
    let polls = vec![
        (
            trip.key(),
            Poll {
                options: vec![option("June 7–8", &[ANA, ME]), option("June 14–15", &[ANA, BOGDAN, ME])],
                allow_multiple: true,
                ended: false,
            },
        ),
        (
            dinner.key(),
            Poll {
                options: vec![
                    option("The pizza place", &[ANA, BOGDAN]),
                    option("Thai", &[ME]),
                    option("Cooking at home", &[]),
                ],
                allow_multiple: false,
                ended: true,
            },
        ),
    ];
    let messages = vec![
        trip,
        dinner,
        once(BOGDAN, 20, true),
        once(BOGDAN, 10, false),
        once(ANA, 5, false),
    ];
    (messages, polls)
}

/// The view-once media's files of `poll_messages` still to open: Bogdan's video still to download,
/// Ana's photo here. None is a file on disk.
pub fn view_once_files(messages: &[Message]) -> Vec<Attachment> {
    let unopened = messages
        .iter()
        .filter(|m| m.kind == MessageKind::ViewOnce { viewed: false });
    let file = |m: &Message, content_type: &str, state: AttachmentState| Attachment {
        id: m.sent_at,
        message: m.key(),
        content_type: content_type.into(),
        file_name: None,
        size: 2_400_000,
        width: None,
        height: None,
        is_voice_note: false,
        path: None,
        state,
        available: true,
    };
    let (video, photo): (Vec<&Message>, Vec<&Message>) = unopened.partition(|m| m.author == BOGDAN);
    let videos = video
        .into_iter()
        .map(|m| file(m, "video/mp4", AttachmentState::Pending));
    let photos = photo.into_iter().map(|m| file(m, "image/jpeg", AttachmentState::Ready));
    videos.chain(photos).collect()
}

/// The packs the sticker picker lists: Faces, of eight, and Moods, of five; their pictures are
/// `sticker`'s, a colour each (`sticker_colour`).
pub fn sticker_packs() -> Vec<StickerPackInfo> {
    let pack = |n: usize, title: &str, emoji: &[&str]| StickerPackInfo {
        id: format!("{n:032x}"),
        title: title.into(),
        author: "Ana".into(),
        stickers: emoji
            .iter()
            .enumerate()
            .map(|(i, e)| StickerInfo {
                id: i as u32,
                emoji: Some((*e).into()),
                path: format!("demo-sticker-{n}-{i}"),
            })
            .collect(),
    };
    vec![
        pack(1, "Faces", &["😀", "😂", "😍", "😎", "🤔", "😴", "😮", "🥳"]),
        pack(2, "Moods", &["🙂", "😢", "😡", "🥰", "😇"]),
    ]
}

/// Made-up sticker colour `i`, of eight, round again past the last.
pub fn sticker_colour(i: usize) -> [u8; 3] {
    const COLOURS: [[u8; 3]; 8] = [
        [255, 196, 0],
        [255, 120, 80],
        [240, 90, 160],
        [80, 170, 255],
        [120, 200, 120],
        [160, 130, 230],
        [255, 160, 60],
        [60, 200, 200],
    ];
    COLOURS[i % COLOURS.len()]
}

/// A made-up sticker, as PNG: a round smiling face of `colour`, on nothing (512², as stickers are).
pub fn sticker(colour: [u8; 3]) -> Vec<u8> {
    let face = image::RgbaImage::from_fn(512, 512, |x, y| {
        let at = |cx: f32, cy: f32| ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
        let [r, g, b] = colour;
        let eye = at(190., 210.) < 30. || at(322., 210.) < 30.;
        let smile = (130. ..150.).contains(&at(256., 260.)) && y > 300;
        match at(256., 256.) {
            _ if eye || smile => image::Rgba([40, 30, 30, 255]),
            d if d < 230. => image::Rgba([r, g, b, 255]),
            _ => image::Rgba([0, 0, 0, 0]),
        }
    });
    let mut out = std::io::Cursor::new(vec![]);
    face.write_to(&mut out, image::ImageFormat::Png)
        .expect("a picture in memory is written");
    out.into_inner()
}

/// The Family group's newest: Ana's "Table booked!", then stickers: hers, Bogdan's (not
/// downloaded yet) and ours; and their files.
pub fn sticker_messages() -> (Vec<Message>, Vec<Attachment>) {
    let sticker = |author: &str, ago: i64, emoji: &str| {
        let mut m = message(author, ago, "");
        m.body = None;
        m.kind = MessageKind::Sticker {
            emoji: Some(emoji.into()),
        };
        m
    };
    let messages = vec![
        message(ANA, 3, "Table booked!"),
        sticker(ANA, 2, "🥳"),
        sticker(BOGDAN, 1, "😎"),
        sticker(ME, 0, "😍"),
    ];
    let file = |m: &Message, state: AttachmentState| Attachment {
        id: m.sent_at,
        message: m.key(),
        content_type: "image/webp".into(),
        file_name: None,
        size: 24_000,
        width: Some(512),
        height: Some(512),
        is_voice_note: false,
        path: (state == AttachmentState::Ready).then(|| format!("demo-sticker-{}", m.sent_at)),
        state,
        available: true,
    };
    let files = vec![
        file(&messages[1], AttachmentState::Ready),
        file(&messages[2], AttachmentState::Pending),
        file(&messages[3], AttachmentState::Ready),
    ];
    (messages, files)
}

/// The last day's stories: ours on a gradient (seen), Ana's words with a link and her photo, a
/// story in the Family group (none of those seen yet), and Bogdan's video (seen); and the photo's
/// file, whose picture is drawn, not read.
pub fn stories() -> (Vec<Story>, Attachment) {
    let now = chrono::Utc::now().timestamp_millis();
    let words = |text: &str, style, foreground, background: &[u32]| StoryText {
        text: text.into(),
        style,
        foreground: Some(foreground),
        text_background: None,
        background: background.to_vec(),
        angle: 135,
        link: None,
    };
    let story = |chat: String, author: &str, ago_hours: i64, viewed| Story {
        conversation_id: chat,
        author: author.into(),
        sent_at: now - ago_hours * HOUR,
        text: None,
        file: None,
        viewed,
    };
    let file = |s: &Story, id, content_type: &str, name: Option<&str>| Attachment {
        id,
        message: MessageKey {
            author: s.author.clone(),
            sent_at: s.sent_at,
        },
        content_type: content_type.into(),
        file_name: name.map(Into::into),
        size: 2_400_000,
        width: Some(800),
        height: Some(600),
        is_voice_note: false,
        path: Some(format!("demo-story-{id}")),
        state: AttachmentState::Ready,
        available: true,
    };
    let mut ours = story(format!("c:{ME}"), ME, 3, true);
    ours.text = Some(words("Sunday dinner prep", 2, 0xFFFFFFFF, &[0xFF4F6DD9, 0xFFC14DB1]));
    let mut terrace = story(format!("c:{ANA}"), ANA, 2, false);
    terrace.text = Some(StoryText {
        text_background: Some(0xFFFFFFFF),
        link: Some("https://dulce.example/terrace".into()),
        ..words("The terrace is open again", 3, 0xFF1B1B1D, &[0xFF2E7D6B])
    });
    let mut photo = story(format!("c:{ANA}"), ANA, 1, false);
    let picture = file(&photo, 201, "image/png", None);
    photo.file = Some(picture.clone());
    let mut family = story("g:01".into(), BOGDAN, 4, false);
    family.text = Some(words("Grandma turns 80 on Sunday!", 4, 0xFF5D2E0F, &[0xFFF2C38B]));
    let mut beach = story(format!("c:{BOGDAN}"), BOGDAN, 6, true);
    beach.file = Some(file(&beach, 202, "video/mp4", Some("Beach.mp4")));
    (vec![beach, ours, family, terrace, photo], picture)
}

/// Ana's chat, answering `stories` (the last day's): her reply to ours, our reply to her photo and
/// our reaction to her words, and her reaction to a story of ours from yesterday, gone since.
pub fn story_replies(stories: &[Story]) -> Vec<Message> {
    let of = |author: &str, photo: bool| {
        let s = stories.iter().find(|s| s.author == author && s.file.is_some() == photo);
        s.map(|s| MessageKey {
            author: s.author.clone(),
            sent_at: s.sent_at,
        })
    };
    let answer = |author: &str, ago_minutes: i64, body: Option<&str>, story: Option<MessageKey>| {
        let mut m = message(author, ago_minutes, body.unwrap_or_default());
        m.conversation_id = format!("c:{ANA}");
        m.body = body.map(Into::into);
        m.story = story;
        m
    };
    let mut hearts = answer(ME, 40, None, of(ANA, false));
    hearts.kind = MessageKind::StoryReaction { emoji: "❤️".into() };
    let yesterday = MessageKey {
        author: ME.into(),
        sent_at: chrono::Utc::now().timestamp_millis() - 30 * HOUR,
    };
    let mut fire = answer(ANA, 20, None, Some(yesterday));
    fire.kind = MessageKind::StoryReaction { emoji: "🔥".into() };
    vec![
        answer(ANA, 150, Some("Save me a plate!"), of(ME, false)),
        answer(ME, 50, Some("Where is this?"), of(ANA, true)),
        hearts,
        fire,
    ]
}
