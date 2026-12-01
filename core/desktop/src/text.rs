//! What the screen says, ported from the Mac app (`MessageText.swift`, `ChatList.swift`,
//! `Placeholder.swift`, `Files.swift`, `AppStore.swift`'s titles) so Hush words things as it did
//! there. Times and delivery states are simpler than the Mac app's.

use std::ops::Range;

use sig_core::projection::{
    BodyRange, Conversation, ConversationKind, FileSummary, Message, MessageKind, MessageStatus, TextStyle,
};

const HIDDEN_SPOILER: &str = "■■■■";

/// `body` as plain text: mentions read "@name", spoilers are hidden. Ranges count UTF-16 units,
/// as the phone sends them; one that doesn't fit the text is skipped, except a spoiler, which
/// hides up to the end of the text.
pub fn plain(body: &str, ranges: &[BodyRange], name: impl Fn(&str) -> String) -> String {
    let units: Vec<u16> = body.encode_utf16().collect();
    let span = |r: &BodyRange| (r.start as usize, r.start as usize + r.length as usize);
    let spoilers: Vec<(usize, usize, Option<&str>)> = ranges
        .iter()
        .filter(|r| r.style == TextStyle::Spoiler && (r.start as usize) < units.len())
        .map(|r| (span(r).0, span(r).1.min(units.len()), None))
        .collect();
    // a mention a hidden spoiler covers goes with it
    let mentions = ranges.iter().filter_map(|r| match &r.style {
        TextStyle::Mention { aci } => Some((span(r).0, span(r).1, Some(aci.as_str()))),
        _ => None,
    });
    let mentions = mentions.filter(|&(s, e, _)| !spoilers.iter().any(|&(ss, se, _)| s < se && ss < e));
    let mut replaced: Vec<_> = spoilers.iter().copied().chain(mentions).collect();
    // last first; a range overlapping one already replaced is skipped
    replaced.sort_by_key(|r| std::cmp::Reverse(r.0));
    let fits = |i: usize| i == units.len() || !(0xDC00..=0xDFFF).contains(&units[i]);
    let mut text = units.clone();
    let mut end = units.len();
    for (start, stop, aci) in replaced {
        if stop > end || stop == start || !fits(start) || !fits(stop) {
            continue;
        }
        let with = aci.map_or_else(|| HIDDEN_SPOILER.to_string(), |aci| format!("@{}", name(aci)));
        text.splice(start..stop, with.encode_utf16());
        end = start;
    }
    String::from_utf16_lossy(&text)
}

/// A run's styles (`MessageText.Styles`), as bits.
pub const BOLD: u8 = 1;
pub const ITALIC: u8 = 2;
pub const STRIKETHROUGH: u8 = 4;
pub const MONOSPACE: u8 = 8;
/// A hidden spoiler's cover in a bubble; in the composer, its shade.
pub const SPOILER: u8 = 16;
/// Only in the composer: a mention, in the accent colour (a bubble's are bold).
pub const MENTION: u8 = 32;
/// A link a click opens (a group's invite link), underlined.
pub const LINK: u8 = 64;

/// Styled runs: byte ranges of a text, in order, with their styles.
pub type Runs = Vec<(Range<usize>, u8)>;

/// A style's bit; 0 for a mention.
pub fn bit(style: &TextStyle) -> u8 {
    match style {
        TextStyle::Bold => BOLD,
        TextStyle::Italic => ITALIC,
        TextStyle::Strikethrough => STRIKETHROUGH,
        TextStyle::Monospace => MONOSPACE,
        TextStyle::Spoiler => SPOILER,
        TextStyle::Mention { .. } => 0,
    }
}

/// `body` styled for a bubble (`MessageText.attributed`): mentions read "@name" in bold, in the
/// styles of their placeholder; a hidden spoiler covers its text (one that doesn't fit runs to the
/// end of the text) unless `reveal`. The styled runs are byte ranges of the text, in order.
pub fn styled(body: &str, ranges: &[BodyRange], name: impl Fn(&str) -> String, reveal: bool) -> (String, Runs) {
    let mut units: Vec<(u16, u8)> = body.encode_utf16().map(|u| (u, 0)).collect();
    let len = units.len();
    let unit = |units: &[(u16, u8)], i: usize| units.get(i).map(|u| u.0);
    // neither edge between the halves of a surrogate pair (an emoji)
    let fits = |units: &[(u16, u8)], start: usize, end: usize| {
        start < end && end <= units.len() && [start, end].iter().all(|&i| !unit(units, i).is_some_and(is_trail))
    };
    for r in ranges {
        let start = r.start as usize;
        let mut end = start.saturating_add(r.length as usize);
        let bit = match r.style {
            TextStyle::Spoiler if reveal => continue,
            TextStyle::Spoiler => {
                end = end.min(len);
                SPOILER
            }
            ref style => bit(style),
        };
        if bit != 0 && fits(&units, start, end) {
            units[start..end].iter_mut().for_each(|u| u.1 |= bit);
        }
    }
    // last first, so the earlier offsets hold; one overlapping one already replaced is skipped
    let mut mentions: Vec<(usize, usize, &str)> = ranges
        .iter()
        .filter_map(|r| match &r.style {
            TextStyle::Mention { aci } => Some((
                r.start as usize,
                (r.start as usize).saturating_add(r.length as usize),
                aci.as_str(),
            )),
            _ => None,
        })
        .collect();
    mentions.sort_by_key(|m| std::cmp::Reverse(m.0));
    let mut end = len;
    for (start, stop, aci) in mentions {
        if stop > end || !fits(&units, start, stop) {
            continue;
        }
        let around = units[start].1 | BOLD;
        let shown = format!("@{}", name(aci))
            .encode_utf16()
            .map(|u| (u, around))
            .collect::<Vec<_>>();
        units.splice(start..stop, shown);
        end = start;
    }
    // into text, each character with its first unit's styles, and runs of the same styles
    let mut text = String::with_capacity(body.len());
    let mut runs: Runs = vec![];
    let decoded = char::decode_utf16(units.iter().map(|u| u.0));
    let mut i = 0;
    for c in decoded {
        let styles = units[i].1;
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        i += c.len_utf16();
        let at = text.len();
        text.push(c);
        match runs.last_mut() {
            Some((r, s)) if *s == styles && r.end == at => r.end = text.len(),
            _ if styles != 0 => runs.push((at..text.len(), styles)),
            _ => {}
        }
    }
    (text, runs)
}

fn is_trail(unit: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&unit)
}

/// A chat's name ("Note to Self" for our own), or until it is known "Group", the contact's
/// "@username", or a short form of its id.
pub fn title(c: &Conversation, own_aci: Option<&str>) -> String {
    if own_aci.is_some_and(|me| c.id.strip_prefix("c:") == Some(me)) {
        return "Note to Self".into();
    }
    if !c.title.is_empty() {
        return c.title.clone();
    }
    if c.kind == ConversationKind::Group {
        return "Group".into();
    }
    match &c.username {
        Some(username) => format!("@{username}"),
        None => short_id(c.id.get(2..).unwrap_or_default()),
    }
}

pub fn short_id(aci: &str) -> String {
    aci.chars().take(8).collect()
}

/// What a row's second line says before a chat's draft (`ChatList.line`, `SidebarView`).
pub const DRAFT: &str = "Draft:";

/// A chat row's second line. `draft` is the chat's unsent text (not blank) if it isn't open;
/// `author` is the last message's author's name.
pub fn preview(c: &Conversation, draft: Option<&str>, author: &str, name: impl Fn(&str) -> String) -> String {
    // what the chat is, not what was said in it
    if c.blocked {
        return "Blocked".into();
    }
    if c.group_invitation {
        return "Group invitation".into();
    }
    if c.group_join_requested {
        return "Asked to join".into();
    }
    if c.message_request {
        return "Message request".into();
    }
    if let Some(draft) = draft {
        return format!("{DRAFT} {}", one_line(draft));
    }
    if c.last_message_at <= 0 {
        return String::new();
    }
    // the core's notice; the older message's author and files don't belong to it
    if c.last_message_undecryptable {
        return c.last_message_preview.clone();
    }
    let author = if c.last_message_outgoing { "You" } else { author };
    if c.last_message_deleted {
        return format!("{author} deleted this message");
    }
    let text = plain(&c.last_message_preview, &c.last_message_ranges, name);
    let text = if let Some(placeholder) = placeholder(&c.last_message_kind) {
        placeholder
    } else if let Some(file) = &c.last_message_file {
        one_line(&describe(file, &text))
    } else if text.is_empty() {
        "Attachment".into()
    } else {
        one_line(&text)
    };
    match c.kind {
        ConversationKind::Group => format!("{author}: {text}"),
        ConversationKind::Direct => text,
    }
}

/// A message's text in the timeline, `styled` (its spoilers hidden unless `reveal`). `files`: its
/// files show above it, so without a caption it has none.
pub fn message(m: &Message, files: bool, reveal: bool, name: impl Fn(&str) -> String) -> (String, Runs) {
    if m.deleted {
        return ("This message was deleted".into(), vec![]);
    }
    if let Some(placeholder) = placeholder(&m.kind) {
        return (placeholder, vec![]);
    }
    match m.body.as_deref() {
        Some(body) if !body.trim().is_empty() => styled(body, &m.ranges, name, reveal),
        _ if files => (String::new(), vec![]),
        _ => ("Attachment".into(), vec![]),
    }
}

type Local = chrono::DateTime<chrono::Local>;

fn local(ms: i64) -> Option<Local> {
    use chrono::TimeZone as _;
    chrono::Local.timestamp_millis_opt(ms).single()
}

/// A chat row's time (`Formatting.listTime`): "Now", "5m", "14:05" today, "Mon" this week,
/// "Oct 12" this year, else "10/12/25".
pub fn list_time(ms: i64, now: Local) -> String {
    use chrono::Datelike as _;
    let Some(at) = local(ms).filter(|_| ms > 0) else {
        return String::new();
    };
    let ago = now.signed_duration_since(at);
    let days = now.date_naive().signed_duration_since(at.date_naive()).num_days();
    match () {
        _ if ago.num_seconds() < 60 => "Now".into(),
        _ if ago.num_minutes() < 60 => format!("{}m", ago.num_minutes()),
        _ if days == 0 => at.format("%H:%M").to_string(),
        _ if days < 7 => at.format("%a").to_string(),
        _ if at.year() == now.year() => at.format("%b %-d").to_string(),
        _ => at.format("%-m/%-d/%y").to_string(),
    }
}

/// The time inside a bubble, on the system's 12- or 24-hour clock (`Formatting.bubbleTime`).
pub fn bubble_time(ms: i64) -> String {
    local(ms)
        .map(|at| time_of_day(at, *crate::clock::TWELVE_HOUR))
        .unwrap_or_default()
}

/// "9:05 AM" on a 12-hour clock, else "09:05".
fn time_of_day(at: Local, twelve_hour: bool) -> String {
    at.format(if twelve_hour { "%-I:%M %p" } else { "%H:%M" }).to_string()
}

/// A day separator (`Formatting.daySeparator`): "Today", "Yesterday", "Mon, Oct 12", or
/// "Oct 12, 2024" in another year.
pub fn day(ms: i64, now: Local) -> String {
    use chrono::Datelike as _;
    let Some(at) = local(ms) else { return String::new() };
    match now.date_naive().signed_duration_since(at.date_naive()).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ if at.year() == now.year() => at.format("%a, %b %-d").to_string(),
        _ => at.format("%b %-d, %Y").to_string(),
    }
}

/// The same calendar day here.
pub fn same_day(a: i64, b: i64) -> bool {
    local(a)
        .zip(local(b))
        .is_some_and(|(a, b)| a.date_naive() == b.date_naive())
}

/// A timer length in its largest whole unit: "30 seconds", "8 hours", "1 week"
/// (`Placeholder.duration`).
pub fn duration(seconds: u32) -> String {
    let units = [
        (604_800, "week"),
        (86_400, "day"),
        (3_600, "hour"),
        (60, "minute"),
        (1, "second"),
    ];
    let (size, name) = units
        .into_iter()
        .find(|&(size, _)| seconds >= size && seconds.is_multiple_of(size))
        .unwrap_or((1, "second"));
    let n = seconds / size;
    format!("{n} {name}{}", if n == 1 { "" } else { "s" })
}

/// A number stored in E.164, grouped in the international format: "+1 202-555-0142"; as stored
/// if it doesn't parse.
pub fn phone(e164: &str) -> String {
    match phonenumber::parse(None, e164) {
        Ok(number) => number.format().mode(phonenumber::Mode::International).to_string(),
        Err(_) => e164.to_owned(),
    }
}

/// What our own message's delivery says.
pub fn status(s: MessageStatus) -> &'static str {
    match s {
        MessageStatus::Failed => "Not sent",
        MessageStatus::Pending => "Sending",
        MessageStatus::Sent => "Sent",
        MessageStatus::Delivered => "Delivered",
        MessageStatus::Read => "Read",
    }
}

/// A placeholder message's text, or None for a normal one (Signal Desktop's words).
pub fn placeholder(kind: &MessageKind) -> Option<String> {
    Some(match kind {
        MessageKind::Normal => return None,
        MessageKind::Sticker { emoji } => match emoji {
            Some(emoji) => format!("{emoji} Sticker message"),
            None => "Sticker message".into(),
        },
        MessageKind::Contact { name } => format!("👤 {}", name.as_deref().unwrap_or("Contact")),
        MessageKind::Payment => "💳 Payment".into(),
        MessageKind::Poll { question } => format!("📊 Poll: {}", question.as_deref().unwrap_or_default()),
        MessageKind::GiftBadge => "✨ Gift badge".into(),
        MessageKind::ViewOnce { .. } => "View-once media".into(),
        MessageKind::StoryReaction { emoji } => format!("Reacted {emoji} to a story"),
    })
}

/// A message with files, as in Signal Desktop's lists: the kind's emoji, then the caption or the
/// kind ("📷 Photo", "📷 sunset").
pub fn describe(file: &FileSummary, caption: &str) -> String {
    let t = file.content_type.as_str();
    let (emoji, word) = match t {
        "image/gif" => ("🎡", "GIF"),
        _ if t.starts_with("image/") => ("📷", "Photo"),
        _ if t.starts_with("video/") => ("🎥", "Video"),
        _ if file.is_voice_note => ("🎤", "Voice Message"),
        _ if t.starts_with("audio/") => ("🔈", "Audio Message"),
        _ => ("📎", "File"),
    };
    let caption = caption.trim();
    format!("{emoji} {}", if caption.is_empty() { word } else { caption })
}

/// Lines joined by spaces; every Unicode line break counts, as in Swift's `isNewline`.
fn one_line(text: &str) -> String {
    let newline = |c: char| {
        matches!(
            c,
            '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    text.split(newline)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mention(start: u32, aci: &str) -> BodyRange {
        BodyRange {
            start,
            length: 1,
            style: TextStyle::Mention { aci: aci.into() },
        }
    }

    fn name(aci: &str) -> String {
        format!("<{aci}>")
    }

    #[test]
    fn mentions_read_as_names_after_wide_characters() {
        // 👋 is two UTF-16 units: the mention starts at unit 3
        let body = "👋 \u{FFFC} and \u{FFFC}";
        let ranges = [mention(3, "a"), mention(9, "b")];
        assert_eq!(plain(body, &ranges, name), "👋 @<a> and @<b>");
    }

    #[test]
    fn mentions_read_as_bold_names_in_a_bubble() {
        let body = "👋 \u{FFFC} and \u{FFFC}!";
        let (text, _) = styled(body, &[mention(3, "a"), mention(9, "b")], name, false);
        assert_eq!(text, "👋 @<a> and @<b>!");
        assert_eq!(
            runs(body, &[mention(3, "a"), mention(9, "b")], false),
            [("@<a>".into(), BOLD), ("@<b>".into(), BOLD)]
        );
    }

    #[test]
    fn spoilers_are_hidden_with_the_mentions_inside_them() {
        let spoiler = BodyRange {
            start: 4,
            length: 5,
            style: TextStyle::Spoiler,
        };
        let body = "the \u{FFFC} did it";
        assert_eq!(plain(body, &[spoiler, mention(4, "a")], name), "the ■■■■ it");
    }

    fn spoiler(start: u32, length: u32) -> BodyRange {
        BodyRange {
            start,
            length,
            style: TextStyle::Spoiler,
        }
    }

    #[test]
    fn a_spoiler_hides_a_mention_in_its_middle_and_runs_to_the_end_at_most() {
        assert_eq!(plain("a \u{FFFC} b", &[spoiler(0, 5), mention(2, "bob")], name), "■■■■");
        assert_eq!(plain("hi there", &[spoiler(3, 50)], name), "hi ■■■■");
    }

    #[test]
    fn hostile_ranges_dont_crash() {
        let huge = [
            mention(1, "a"),
            BodyRange {
                start: 1,
                length: u32::MAX,
                style: TextStyle::Mention { aci: "a".into() },
            },
            BodyRange {
                start: u32::MAX,
                length: u32::MAX,
                style: TextStyle::Mention { aci: "a".into() },
            },
            spoiler(u32::MAX, 1),
            spoiler(1, u32::MAX),
        ];
        for r in huge {
            plain("a\u{FFFC}", std::slice::from_ref(&r), name);
        }
    }

    #[test]
    fn ranges_splitting_an_emoji_leave_it_whole() {
        for body in ["👍", "👍👍 hi", "🇷🇴🇩🇪", "👨‍👩‍👧 z", "a👍b"] {
            for start in 0..6 {
                for length in 0..4 {
                    for r in [mention(start, "a"), spoiler(start, length)] {
                        let r = BodyRange { length, ..r };
                        let out = plain(body, &[r], name);
                        assert!(!out.contains('\u{FFFD}'), "{body:?} {start} {length}: {out:?}");
                    }
                }
            }
        }
    }

    fn style(start: u32, length: u32, style: TextStyle) -> BodyRange {
        BodyRange { start, length, style }
    }

    /// Each run's text and styles.
    fn runs(body: &str, ranges: &[BodyRange], reveal: bool) -> Vec<(String, u8)> {
        let (text, runs) = styled(body, ranges, name, reveal);
        runs.into_iter().map(|(r, s)| (text[r].to_string(), s)).collect()
    }

    #[test]
    fn styles_overlap_and_count_utf16_units() {
        // 👋 is two units: "bold it" starts at 3
        let ranges = [
            style(3, 7, TextStyle::Bold),
            style(8, 6, TextStyle::Italic),
            style(16, 3, TextStyle::Strikethrough),
            style(20, 4, TextStyle::Monospace),
        ];
        assert_eq!(
            runs("👋 bold it now, not that", &ranges, false),
            [
                ("bold ".into(), BOLD),
                ("it".into(), BOLD | ITALIC),
                (" now".into(), ITALIC),
                ("not".into(), STRIKETHROUGH),
                ("that".into(), MONOSPACE),
            ]
        );
    }

    #[test]
    fn a_mention_reads_as_a_bold_name_in_the_styles_around_it() {
        let ranges = [style(0, 8, TextStyle::Italic), mention(4, "a")];
        assert_eq!(
            runs("ask \u{FFFC} now", &ranges, false),
            [
                ("ask ".into(), ITALIC),
                ("@<a>".into(), ITALIC | BOLD),
                (" no".into(), ITALIC)
            ]
        );
    }

    #[test]
    fn a_hidden_spoiler_covers_its_text_and_mentions_to_the_end_at_most_until_revealed() {
        let ranges = [spoiler(4, 50), mention(4, "a")];
        assert_eq!(
            runs("the \u{FFFC} did it", &ranges, false),
            [("@<a>".into(), SPOILER | BOLD), (" did it".into(), SPOILER)]
        );
        assert_eq!(
            runs("the \u{FFFC} did it", &ranges, true),
            [("@<a>".into(), BOLD)],
            "revealed: plain text but the name"
        );
    }

    #[test]
    fn styled_runs_dont_join_across_plain_text() {
        let ranges = [style(0, 2, TextStyle::Bold), style(3, 2, TextStyle::Bold)];
        assert_eq!(
            runs("ab cd", &ranges, false),
            [("ab".into(), BOLD), ("cd".into(), BOLD)]
        );
    }

    #[test]
    fn styled_ranges_that_dont_fit_leave_the_text_whole() {
        for body in ["👍", "👍👍 hi", "🇷🇴🇩🇪", "👨‍👩‍👧 z", "a👍b"] {
            for start in [0, 1, 2, 3, 5, u32::MAX] {
                for length in [0, 1, 2, 3, u32::MAX] {
                    for s in [
                        TextStyle::Bold,
                        TextStyle::Spoiler,
                        TextStyle::Mention { aci: "a".into() },
                    ] {
                        let (text, runs) = styled(body, &[style(start, length, s)], name, false);
                        assert!(!text.contains('\u{FFFD}'), "{body:?} {start} {length}: {text:?}");
                        assert!(runs.iter().all(|(r, _)| text.get(r.clone()).is_some()));
                    }
                }
            }
        }
    }

    #[test]
    fn every_line_break_joins_the_preview_into_one_line() {
        assert_eq!(one_line("a\r\nb\u{2028}c\rd"), "a b c d");
    }

    #[test]
    fn ranges_that_dont_fit_the_text_are_skipped() {
        let past_the_end = mention(10, "a");
        // inside 👋: it would split the surrogate pair
        let splitting = mention(1, "b");
        assert_eq!(plain("👋 hi", &[past_the_end, splitting], name), "👋 hi");
    }

    fn chat(kind: ConversationKind, preview: &str) -> Conversation {
        Conversation {
            id: "g:00".into(),
            kind,
            title: String::new(),
            last_message_at: 1,
            last_message_preview: preview.into(),
            last_message_ranges: vec![],
            unread_count: 0,
            last_message_author: "a".into(),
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

    #[test]
    fn group_previews_say_who_wrote_and_files_say_what_they_are() {
        let mut c = chat(ConversationKind::Group, "line one\nline two");
        assert_eq!(preview(&c, None, "Ana", name), "Ana: line one line two");
        c.last_message_outgoing = true;
        c.last_message_file = Some(FileSummary {
            content_type: "image/jpeg".into(),
            file_name: None,
            is_voice_note: false,
        });
        c.last_message_preview = String::new();
        assert_eq!(preview(&c, None, "Ana", name), "You: 📷 Photo");
    }

    #[test]
    fn files_without_a_caption_say_nothing_and_a_message_with_neither_says_attachment() {
        let mut m = Message {
            conversation_id: "g:00".into(),
            author: "a".into(),
            sent_at: 1,
            received_at: 1,
            body: None,
            ranges: vec![],
            is_outgoing: false,
            status: MessageStatus::Read,
            edited: false,
            deleted: false,
            quote: None,
            kind: MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        };
        assert_eq!(message(&m, false, false, name).0, "Attachment");
        assert_eq!(message(&m, true, false, name).0, "");
        m.body = Some("the view from the hotel".into());
        assert_eq!(
            message(&m, true, false, name).0,
            "the view from the hotel",
            "a caption stays with its file"
        );
    }

    #[test]
    fn what_a_chat_is_comes_before_what_was_said() {
        let mut c = chat(ConversationKind::Direct, "hello");
        c.message_request = true;
        assert_eq!(preview(&c, None, "Ana", name), "Message request");
    }

    #[test]
    fn a_draft_shows_after_what_the_chat_is_and_before_what_was_said() {
        let mut c = chat(ConversationKind::Group, "hello");
        assert_eq!(preview(&c, Some("see you\nat 8"), "Ana", name), "Draft: see you at 8");
        c.last_message_at = 0;
        assert_eq!(
            preview(&c, Some("first"), "Ana", name),
            "Draft: first",
            "no message yet"
        );
        c.blocked = true;
        assert_eq!(preview(&c, Some("see you"), "Ana", name), "Blocked");
    }

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> Local {
        use chrono::TimeZone as _;
        chrono::Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    #[test]
    fn list_times_shrink_with_age() {
        let now = at(2026, 11, 9, 15, 0);
        let ms = |t: Local| t.timestamp_millis();
        assert_eq!(list_time(ms(at(2026, 11, 9, 14, 59)) + 30_000, now), "Now");
        assert_eq!(list_time(ms(at(2026, 11, 9, 14, 55)), now), "5m");
        assert_eq!(list_time(ms(at(2026, 11, 9, 9, 5)), now), "09:05");
        assert_eq!(list_time(ms(at(2026, 11, 5, 9, 5)), now), "Thu");
        assert_eq!(list_time(ms(at(2026, 10, 12, 9, 5)), now), "Oct 12");
        assert_eq!(list_time(ms(at(2025, 10, 12, 9, 5)), now), "10/12/25");
        assert_eq!(list_time(0, now), "");
    }

    #[test]
    fn bubble_times_read_on_the_clock_chosen() {
        assert_eq!(time_of_day(at(2026, 11, 9, 9, 5), true), "9:05 AM");
        assert_eq!(time_of_day(at(2026, 11, 9, 14, 30), true), "2:30 PM");
        assert_eq!(time_of_day(at(2026, 11, 9, 0, 0), true), "12:00 AM");
        assert_eq!(time_of_day(at(2026, 11, 9, 12, 15), true), "12:15 PM");
        assert_eq!(time_of_day(at(2026, 11, 9, 9, 5), false), "09:05");
        assert_eq!(time_of_day(at(2026, 11, 9, 14, 30), false), "14:30");
    }

    #[test]
    fn day_separators_name_the_day() {
        let now = at(2026, 11, 9, 15, 0);
        let ms = |t: Local| t.timestamp_millis();
        assert_eq!(day(ms(at(2026, 11, 9, 0, 1)), now), "Today");
        assert_eq!(day(ms(at(2026, 11, 8, 23, 59)), now), "Yesterday");
        assert_eq!(day(ms(at(2026, 10, 12, 9, 0)), now), "Mon, Oct 12");
        assert_eq!(day(ms(at(2024, 10, 12, 9, 0)), now), "Oct 12, 2024");
    }

    #[test]
    fn timers_read_in_their_largest_whole_unit() {
        assert_eq!(duration(30), "30 seconds");
        assert_eq!(duration(28_800), "8 hours");
        assert_eq!(duration(604_800), "1 week");
        assert_eq!(duration(5_400), "90 minutes");
        assert_eq!(duration(0), "0 seconds");
    }

    #[test]
    fn numbers_read_grouped_as_international_ones() {
        assert_eq!(phone("+12025550142"), "+1 202-555-0142");
        assert_eq!(phone("+40722123456"), "+40 722 123 456");
        assert_eq!(phone("not a number"), "not a number", "as stored when it doesn't parse");
    }

    #[test]
    fn our_own_chat_is_note_to_self() {
        let mut c = chat(ConversationKind::Direct, "");
        c.id = "c:me".into();
        assert_eq!(title(&c, Some("me")), "Note to Self");
        assert_eq!(title(&c, Some("someone")), "me");
    }
}
