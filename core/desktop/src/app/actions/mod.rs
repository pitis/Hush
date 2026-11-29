//! What can be done to a message (the Mac app's `MessageActions.swift`, after Signal Desktop):
//! react, reply, edit, copy, retry and delete for everyone; its reactions, the reply or edit
//! waiting in the composer, and the message selected from the keys in the timeline.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use async_compat::Compat;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::*;
use sig_core::projection::{BodyRange, Message, MessageDetails, MessageKey, MessageStatus, Quote, Reaction, TextStyle};
use unicode_properties::{EmojiStatus, UnicodeEmoji};
use unicode_segmentation::UnicodeSegmentation;

use super::compose::{self, Typed};
use super::Hush;
use crate::text;

pub(super) mod view;

/// Signal's default reactions.
pub const QUICK_REACTIONS: [&str; 6] = ["❤️", "👍", "👎", "😂", "😮", "😢"];
/// What the reaction picker's field says where it shows (on macOS the palette shows instead): how to
/// put an emoji in it.
const MORE_HINT: &str = if cfg!(windows) { "Win + ." } else { "Type an emoji" };
/// How long the field waits for the rest of an emoji typed in parts: Windows types each character
/// (code point) of one on its own.
const SETTLE: Duration = Duration::from_millis(50);
/// Signal lets you edit or delete a message for everyone this long after sending it.
const CHANGE_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// A message's identity as a map key (`MessageKey` isn't `Hash`).
type Key = (String, i64);

fn key(m: &Message) -> Key {
    (m.author.clone(), m.sent_at)
}

/// Our own message, sent, not deleted, within the window (the core checks this again).
pub fn can_delete(m: &Message, me: Option<&str>, now_ms: i64) -> bool {
    let sent = matches!(
        m.status,
        MessageStatus::Sent | MessageStatus::Delivered | MessageStatus::Read
    );
    me.is_some_and(|me| m.author == me) && m.is_outgoing && !m.deleted && sent && now_ms - m.sent_at <= CHANGE_WINDOW_MS
}

/// The Mac app's rule: as `can_delete`, and it has text to edit whose mentions a composer can
/// hold (each on its own placeholder): an edit would lose any other. Not a reply to a story: an
/// edit goes without the story it answers.
pub fn can_edit(m: &Message, me: Option<&str>, now_ms: i64) -> bool {
    let units: Vec<u16> = m.body.as_deref().unwrap_or_default().encode_utf16().collect();
    let length = units.len();
    // stricter than the Mac app's: one beside its placeholder (on half an emoji) would break it
    let holdable = m.ranges.iter().all(|r| match r.style {
        TextStyle::Mention { .. } => r.length == 1 && units.get(r.start as usize) == Some(&0xFFFC),
        _ => true,
    });
    can_delete(m, me, now_ms) && length > 0 && m.story.is_none() && holdable
}

/// Our reaction among a message's reactions.
pub fn mine<'a>(reactions: &'a [Reaction], me: Option<&str>) -> Option<&'a str> {
    reactions
        .iter()
        .find(|r| Some(r.reactor.as_str()) == me)
        .map(|r| r.emoji.as_str())
}

/// A picked character that can be a reaction (the Mac app's `isReaction`): one emoji, as a picker
/// gives it. That is one character made only of emoji and their joiners that begins as an emoji:
/// one shown as an emoji alone (😀, a flag's letter), in its emoji form (❤️), with a skin tone on an
/// emoji that takes one (☝🏽), or a keycap (1️⃣), the only way a digit, "#" or "*" is one. The rest
/// of a longer one (joined emoji 👩‍👩‍👧, a flag) isn't checked. Not text: a digit or symbol
/// without its keycap or emoji form ("1", "1️", "#", "©"), letters with marks or not, punctuation,
/// space, or two emoji.
pub fn is_reaction(s: &str) -> bool {
    let mut scalars = s.chars();
    let (Some(first), second) = (scalars.next(), scalars.next()) else {
        return false;
    };
    // the joiners are the emoji components that aren't emoji: the joiner, the emoji form, the
    // keycap and the tags (a subdivision's flag)
    if s.graphemes(true).nth(1).is_some()
        || !first.is_emoji_char()
        || !s.chars().all(UnicodeEmoji::is_emoji_char_or_emoji_component)
    {
        return false;
    }
    // a digit, "#" or "*" (the only ASCII emoji) is an emoji only as a keycap
    if first.is_ascii() {
        return s.ends_with('\u{20E3}');
    }
    let status = first.emoji_status();
    // a skin tone (the only emoji modifier) goes only on an emoji that takes one
    if second.map(UnicodeEmoji::emoji_status) == Some(EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent) {
        return matches!(
            status,
            EmojiStatus::EmojiModifierBase | EmojiStatus::EmojiPresentationAndModifierBase
        );
    }
    matches!(
        status,
        EmojiStatus::EmojiPresentation
            | EmojiStatus::EmojiPresentationAndModifierBase
            | EmojiStatus::EmojiPresentationAndEmojiComponent
            | EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent
    ) || second == Some('\u{FE0F}')
}

/// What the field "+" focuses was given, as a reaction: its first character, if it is one.
pub fn picked(given: &str) -> Option<&str> {
    given.graphemes(true).next().filter(|c| is_reaction(c))
}

/// Whether choosing `emoji` takes our reaction back: our current one again does, any other
/// replaces it (one reaction each).
pub fn removes(emoji: &str, mine: Option<&str>) -> bool {
    Some(emoji) == mine
}

/// Drops our reactions sent but not loaded back once the loaded ones show them. Not sooner: a
/// reload can come before the core recorded ours (it records each, sent or not).
fn settle(pending: &mut HashMap<Key, Option<String>>, loaded: &HashMap<Key, Vec<Reaction>>, me: Option<&str>) {
    pending.retain(|k, wanted| mine(loaded.get(k).map(Vec::as_slice).unwrap_or_default(), me) != wanted.as_deref());
}

/// `target` was deleted: the loaded `page` has it deleted. One older than the page is unknown, not
/// gone (a disappearing one is told by `MessageExpired`).
fn gone(target: &Message, page: &[Message]) -> bool {
    page.iter().any(|m| key(m) == key(target) && m.deleted)
}

#[derive(Clone, Debug, PartialEq)]
pub struct PillEntry {
    pub emoji: String,
    pub count: usize,
    pub mine: bool,
}

/// The reaction pill: each emoji once with how many, most first, ours marked.
pub fn pill(reactions: &[Reaction], me: Option<&str>) -> Vec<PillEntry> {
    let ours = mine(reactions, me);
    let mut entries: Vec<PillEntry> = vec![];
    for r in reactions {
        match entries.iter_mut().find(|e| e.emoji == r.emoji) {
            Some(e) => e.count += 1,
            None => entries.push(PillEntry {
                emoji: r.emoji.clone(),
                count: 1,
                mine: Some(r.emoji.as_str()) == ours,
            }),
        }
    }
    // stable: equal counts keep the order they first came in
    entries.sort_by_key(|e| std::cmp::Reverse(e.count));
    entries
}

/// Opens a message's menu in the timeline: Return, and off macOS (`mac` false) the menu key or ⇧F10,
/// the system's keys for a context menu.
fn opens_menu(k: &Keystroke, mac: bool) -> bool {
    let plain = !k.modifiers.modified();
    let system = match k.key.as_str() {
        "menu" => plain,
        "f10" => k.modifiers == Modifiers::shift(),
        _ => false,
    };
    (k.key == "enter" && plain) || (system && !mac)
}

/// ↑ in an empty composer: the newest message of ours that can be edited.
pub fn last_editable<'a>(messages: &'a [Message], me: Option<&str>, now_ms: i64) -> Option<&'a Message> {
    messages.iter().rev().find(|m| can_edit(m, me, now_ms))
}

/// A message's menu item (its right-click menu and its … button).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    React,
    Reply,
    Edit,
    Copy,
    Retry,
    Delete,
}

/// The items a message's menu offers, in order (`MessageRow.menuItems`). Without a `composer` (a
/// request, a blocked chat) only Copy and Delete for Everyone…: as Signal, nothing else goes to
/// the other side before the chat is answered, and a reply or edit would go to a composer that
/// isn't there.
pub fn menu(m: &Message, me: Option<&str>, now_ms: i64, composer: bool) -> Vec<Item> {
    let mut items = vec![];
    if composer && !m.deleted {
        items.extend([Item::React, Item::Reply]);
    }
    if composer && can_edit(m, me, now_ms) {
        items.push(Item::Edit);
    }
    if m.body.is_some() && !m.deleted {
        items.push(Item::Copy);
    }
    if composer && m.status == MessageStatus::Failed {
        items.push(Item::Retry);
    }
    if can_delete(m, me, now_ms) {
        items.push(Item::Delete);
    }
    items
}

/// What a reply sends along: the message it answers.
pub(super) fn quote(m: &Message) -> Quote {
    Quote {
        author: m.author.clone(),
        sent_at: m.sent_at,
        text: m.body.clone(),
        ranges: m.ranges.clone(),
    }
}

/// The open chat's reactions, and the reply or edit in the composer.
pub(super) struct Actions {
    /// By message.
    reactions: HashMap<Key, Vec<Reaction>>,
    /// Our reactions sent but not loaded back yet (None: taken back), so a second click acts on
    /// what we just did.
    pending: HashMap<Key, Option<String>>,
    /// Messages whose details (reactions, files, link previews) are to be read: rows that came
    /// in, or that changed.
    wanted: HashSet<Key>,
    /// A details load runs: it reads what is wanted meanwhile before it ends.
    loading: bool,
    reply_to: Option<Message>,
    /// Our message being edited in the composer; it ends replying (the two don't mix).
    editing: Option<Message>,
    /// What was typed before editing started; back once the edit is saved or cancelled.
    draft_before_edit: Option<Typed>,
    /// The edit is on its way to the core: ↩ again doesn't send it twice.
    saving: bool,
    /// The message whose reaction picker is open: its buttons stay shown.
    picking: Option<Key>,
    /// The picker's field that "+" focuses: an emoji typed into it is the reaction.
    other: Entity<InputState>,
    /// Takes what the field was given once no more comes.
    settling: Option<Task<()>>,
    /// Messages whose spoilers were clicked to show them.
    revealed: HashSet<Key>,
    /// Takes the keyboard when message text is selected: in the composer, ⌘C would copy
    /// the composer's own (empty) selection.
    focus: FocusHandle,
    window: AnyWindowHandle,
    /// The timeline's Tab stop, where ↑↓ select a message.
    timeline: FocusHandle,
    /// Selects a message as the timeline takes the keys.
    _focused: Subscription,
    /// The message ↑↓ selected, kept while the keys are elsewhere (Esc or another chat drops it);
    /// shown while the timeline or its menu has them.
    selected: Option<Key>,
    /// Its menu, opened from the keys, and what closes it as its keys go.
    menu: Option<(Entity<PopupMenu>, Subscription)>,
    shown: Rc<Shown>,
}

/// What the selected row's drawing and the timeline's tell each other, each frame.
#[derive(Default)]
pub(super) struct Shown {
    /// The selection moved: its row is brought into view as it is next drawn.
    reveal: Cell<bool>,
    /// Its row was drawn in view, so far this frame.
    drawing: Cell<bool>,
    /// …and in the last frame.
    drawn: Cell<bool>,
}

impl Actions {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Hush>) -> Self {
        let other = cx.new(|cx| InputState::new(window, cx).placeholder(MORE_HINT));
        cx.subscribe_in(&other, window, |app, _, event: &InputEvent, window, cx| {
            if let InputEvent::Change = event {
                app.other_changed(window, cx);
            }
        })
        .detach();
        let timeline = cx.focus_handle().tab_stop(true);
        // as it takes the keys with none selected, a message is (the newest, or scrolled back, the
        // top one in view), so they show where they are; one kept comes back into view. Deferred:
        // GPUI tells of focus at the end of a frame, where a notify asks for no new one.
        let focused = cx.on_focus(&timeline, window, |_, window, cx| {
            cx.defer_in(window, |app, _, cx| {
                if app.selected_ix().is_none() || !app.actions.shown.drawn.get() {
                    app.step_selection(0, cx);
                }
            })
        });
        Self {
            other,
            settling: None,
            reactions: HashMap::new(),
            pending: HashMap::new(),
            wanted: HashSet::new(),
            loading: false,
            reply_to: None,
            editing: None,
            draft_before_edit: None,
            saving: false,
            picking: None,
            revealed: HashSet::new(),
            focus: cx.focus_handle(),
            window: window.window_handle(),
            timeline,
            _focused: focused,
            selected: None,
            menu: None,
            shown: Rc::default(),
        }
    }

    /// Another chat opens: nothing follows it there (a load still running drops what it reads).
    /// Returns the draft of the one left (while editing, what was typed before).
    pub(super) fn leave(&mut self, typed: Typed) -> Typed {
        let draft = match self.editing.take() {
            Some(_) => self.draft_before_edit.take().unwrap_or_default(),
            None => typed,
        };
        self.reactions.clear();
        self.pending.clear();
        self.wanted.clear();
        self.loading = false;
        self.reply_to = None;
        self.saving = false;
        self.picking = None;
        self.revealed.clear();
        self.selected = None;
        self.menu = None;
        draft
    }

    pub(super) fn focus(&self) -> &FocusHandle {
        &self.focus
    }

    pub(super) fn timeline(&self) -> &FocusHandle {
        &self.timeline
    }

    pub(super) fn editing(&self) -> bool {
        self.editing.is_some()
    }

    /// A failed send's text while an edit is in the composer: it comes back when the edit ends.
    pub(super) fn set_aside(&mut self, typed: Typed) {
        self.draft_before_edit = Some(typed);
    }
}

/// What a row shows of a message's actions and reactions.
pub(super) struct RowActions {
    /// The message, as its row's id (`author:sent_at`): popups and a selection stay with it when
    /// the rows move.
    pub id: SharedString,
    key: Key,
    pub deleted: bool,
    pub items: Vec<Item>,
    /// Ours, counting one just sent.
    pub mine: Option<String>,
    /// The message it replies to, above its text: a header, the text and its styled runs.
    pub quote: Option<(&'static str, String, text::Runs)>,
    pub pill: Vec<PillEntry>,
    /// Who reacted: emoji, name, ours.
    pub reactors: Vec<(String, String, bool)>,
    pub picking: bool,
}

impl Hush {
    /// `composer`: the chat has one (it isn't `super::view::answer_first`).
    pub(super) fn row_actions(&self, m: &Message, composer: bool, now_ms: i64) -> Rc<RowActions> {
        let me = self.own_aci.as_deref();
        let k = key(m);
        let reactions = self.actions.reactions.get(&k).map(Vec::as_slice).unwrap_or_default();
        let quote = m.quote.as_ref().filter(|_| !m.deleted).map(|q| {
            let header = if q.author == m.author { "Reply" } else { "Quoted" };
            let (text, runs) = match &q.text {
                Some(t) => text::styled(t, &q.ranges, |aci| self.name(aci), false),
                None => ("Attachment".into(), vec![]),
            };
            (header, text, runs)
        });
        Rc::new(RowActions {
            id: format!("{}:{}", m.author, m.sent_at).into(),
            deleted: m.deleted,
            items: menu(m, me, now_ms, composer),
            mine: self.my_reaction(m),
            quote,
            pill: pill(reactions, me),
            reactors: reactions
                .iter()
                .map(|r| (r.emoji.clone(), self.name(&r.reactor), Some(r.reactor.as_str()) == me))
                .collect(),
            picking: self.actions.picking.as_ref() == Some(&k),
            key: k,
        })
    }

    /// Where the message ↑↓ selected is among the loaded ones.
    pub(super) fn selected_ix(&self) -> Option<usize> {
        let k = self.actions.selected.as_ref()?;
        self.messages.iter().position(|m| key(m) == *k)
    }

    /// A key in the timeline while it has them: ↑↓ move the selection; Return (off macOS the menu key
    /// or ⇧F10 too) opens the selected message's menu, or does nothing for one with none; Esc drops
    /// the selection and gives the keys back to the composer. False for any other key, and for Esc
    /// in a chat without a composer (a request), where the keys stay.
    pub(super) fn timeline_key(&mut self, k: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let plain = !k.modifiers.modified();
        let composer = self.has_composer();
        match k.key.as_str() {
            _ if opens_menu(k, cfg!(target_os = "macos")) => self.open_message_menu(window, cx),
            "up" if plain => self.step_selection(-1, cx),
            "down" if plain => self.step_selection(1, cx),
            "escape" if plain && composer => {
                self.actions.selected = None;
                self.composer.update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }
            _ => return false,
        }
        true
    }

    /// The open chat has a composer: it isn't one answered first (a request, a blocked chat).
    fn has_composer(&self) -> bool {
        let open = self
            .selected
            .as_ref()
            .and_then(|id| self.chats.iter().find(|c| &c.id == id));
        open.is_some_and(|c| !super::view::answer_first(c))
    }

    /// ↑ (`by` -1) or ↓ (1): the message before or after the one selected (0: that one), brought
    /// into view. With none selected: the newest, or the one at the top of the view when scrolled
    /// back.
    fn step_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(last) = self.messages.len().checked_sub(1) else {
            return;
        };
        let t = self.timeline.read(cx);
        let ix = match self.selected_ix() {
            Some(i) => i.saturating_add_signed(by).min(last),
            None if t.is_scrolled_up() => t.logical_scroll_top().item_ix.min(last),
            None => last,
        };
        self.actions.selected = Some(key(&self.messages[ix]));
        if ix == last {
            // the timeline follows the newest again
            self.timeline.update(cx, |t, cx| t.scroll_to_end(cx));
        } else {
            self.actions.shown.reveal.set(true);
        }
        cx.notify();
    }

    /// The selected row wasn't drawn in view, or its top was above it: it goes to the top of the
    /// timeline.
    // shortcut: one out of view below goes to the top too, not to the bottom (MessageScrollerState
    // scrolls only to a row's top, and only a row drawn can ask for more); upgrade when it exposes
    // ListState::scroll_to_reveal_item.
    fn scroll_to_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected_ix() {
            self.timeline.update(cx, |t, cx| t.scroll_to_item(ix, cx));
        }
    }

    /// Opened from the keys: the selected message's menu (its right-click one), under its bubble.
    /// Closed, it hands the keys back to the timeline, unless what was picked took them (Reply,
    /// Edit). It closes too as its keys go elsewhere (Tab, a shortcut, its row scrolled away).
    fn open_message_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m) = self.selected_ix().map(|i| self.messages[i].clone()) else {
            return;
        };
        let row = self.row_actions(&m, self.has_composer(), chrono::Utc::now().timestamp_millis());
        if row.items.is_empty() {
            return;
        }
        // drawn with its row: a row scrolled out of view comes back first
        if !self.actions.shown.drawn.get() {
            self.scroll_to_selected(cx);
        }
        let (act, timeline) = (self.action_cx(window, cx), self.actions.timeline.clone());
        let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
            view::build_menu(menu.action_context(timeline), &row, &act, window, cx)
        });
        cx.subscribe(&menu, |app, _, _: &DismissEvent, cx| {
            app.actions.menu = None;
            cx.notify();
        })
        .detach();
        let focus = menu.focus_handle(cx);
        // its row gone, the keys are on the window's root: they go back to the timeline. Not as the
        // window goes inactive: it is still open when the window comes back.
        let gone = cx.on_focus_out(&focus, window, |_, _, window, cx| {
            // deferred, as `Actions::new`'s
            cx.defer_in(window, |app, window, cx| {
                if window.is_window_active() {
                    app.actions.menu = None;
                    if app.focus.is_focused(window) {
                        app.actions.timeline.focus(window, cx);
                    }
                    cx.notify();
                }
            })
        });
        focus.focus(window, cx);
        self.actions.menu = Some((menu, gone));
        cx.notify();
    }

    /// One of the open chat's loaded messages.
    fn message(&self, k: &Key) -> Option<Message> {
        self.messages.iter().find(|m| key(m) == *k).cloned()
    }

    /// What Copy copies: the text, mentions as "@name", spoilers shown.
    fn copy_text(&self, m: &Message) -> String {
        let shown: Vec<_> = m
            .ranges
            .iter()
            .filter(|r| r.style != TextStyle::Spoiler)
            .cloned()
            .collect();
        let body = m.body.as_deref().unwrap_or_default();
        text::plain(body, &shown, |aci| self.name(aci))
    }

    /// Whether a click showed the message's spoilers.
    pub(super) fn revealed(&self, m: &Message) -> bool {
        self.actions.revealed.contains(&key(m))
    }

    /// Shows a message's spoilers (until another chat opens).
    pub(super) fn reveal(&mut self, m: &Message, cx: &mut Context<Self>) {
        self.actions.revealed.insert(key(m));
        cx.notify();
    }

    /// Our reaction to a message, counting one just sent.
    fn my_reaction(&self, m: &Message) -> Option<String> {
        let k = key(m);
        match self.actions.pending.get(&k) {
            Some(pending) => pending.clone(),
            None => {
                let reactions = self.actions.reactions.get(&k).map(Vec::as_slice).unwrap_or_default();
                mine(reactions, self.own_aci.as_deref()).map(str::to_owned)
            }
        }
    }

    /// The chat list was loaded again: if the open chat can't be written in any more (blocked or a
    /// request, here or on the phone), a reply or edit in it ends as Esc ends it, or it would come
    /// back unseen once the chat can be written in again. Nothing is said: the bar in place of the
    /// composer (`render_request_bar`) says why.
    pub(super) fn chats_loaded(&mut self, cx: &mut Context<Self>) {
        if self.has_composer() {
            return;
        }
        self.actions.reply_to = None;
        if self.actions.editing.is_some() {
            self.stop_editing_later(cx);
        }
    }

    /// The open chat's messages were loaded again: the details of the rows that `came` in are
    /// read, the rows that went take theirs with them, and a reply to one deleted meanwhile (here
    /// or on the phone), or an edit of one deleted elsewhere, ends (`confirm_delete` ends an edit
    /// of one deleted here).
    pub(super) fn messages_loaded(&mut self, came: Vec<Key>, cx: &mut Context<Self>) {
        if self.actions.reply_to.as_ref().is_some_and(|r| gone(r, &self.messages)) {
            self.actions.reply_to = None;
        }
        if self.actions.editing.as_ref().is_some_and(|e| gone(e, &self.messages)) {
            self.edit_gone(cx);
        }
        let loaded: HashSet<Key> = self.messages.iter().map(key).collect();
        self.actions.reactions.retain(|k, _| loaded.contains(k));
        self.actions.pending.retain(|k, _| loaded.contains(k));
        self.keep_files(&loaded, cx);
        self.keep_previews(&loaded, cx);
        self.polls.keep(&loaded);
        self.read_details(came, cx);
    }

    /// A disappearing message's timer ran out: a reply to it or an edit of it ends.
    pub(super) fn message_expired(&mut self, k: &MessageKey, cx: &mut Context<Self>) {
        let k = (k.author.clone(), k.sent_at);
        if self.actions.reply_to.as_ref().is_some_and(|r| key(r) == k) {
            self.actions.reply_to = None;
        }
        if self.actions.editing.as_ref().is_some_and(|e| key(e) == k) {
            self.edit_gone(cx);
        }
    }

    /// The message being edited is gone: the edit ends, and the user is told why.
    fn edit_gone(&mut self, cx: &mut Context<Self>) {
        self.error = Some("The message you were editing was deleted or disappeared, so the edit wasn't sent.".into());
        self.stop_editing_later(cx);
    }

    /// `stop_editing` from a load or an event: restoring the draft needs the window, which they
    /// don't have.
    fn stop_editing_later(&mut self, cx: &mut Context<Self>) {
        let (this, window) = (cx.entity().downgrade(), self.actions.window);
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| app.stop_editing(window, cx))
            });
        });
    }

    /// Reads these messages' details (reactions, files, link previews) with the others wanted
    /// meanwhile, while their chat stays open. One not loaded (yet) is left out: its row coming in
    /// asks again.
    pub(super) fn read_details(&mut self, keys: impl IntoIterator<Item = Key>, cx: &mut Context<Self>) {
        self.actions.wanted.extend(keys);
        let Some(client) = self.client.clone() else { return };
        if self.actions.loading {
            return;
        }
        self.actions.loading = true;
        let generation = self.generation;
        cx.spawn(async move |this, cx| loop {
            let keys = this.update(cx, |app, _| {
                if app.generation != generation {
                    return None; // another chat: its own load runs
                }
                let keys = app.take_wanted();
                app.actions.loading = !keys.is_empty();
                app.actions.loading.then_some(keys)
            });
            let Ok(Some(keys)) = keys else { break };
            let mut details = Compat::new(client.details(keys)).await;
            let read = this.update(cx, |app, cx| {
                if app.generation != generation {
                    return false;
                }
                // rows that went meanwhile keep nothing
                let loaded: HashSet<Key> = app.messages.iter().map(key).collect();
                details.retain(|d| loaded.contains(&(d.key.author.clone(), d.key.sent_at)));
                app.files_loaded(&details, cx);
                app.previews_loaded(&details, cx);
                app.polls_loaded(&details, cx);
                app.reactions_loaded(details, cx);
                true
            });
            if !read.unwrap_or(false) {
                break;
            }
        })
        .detach();
    }

    /// The loaded messages wanted, in their order; the wish list empties.
    pub(super) fn take_wanted(&mut self) -> Vec<MessageKey> {
        let wanted = std::mem::take(&mut self.actions.wanted);
        let loaded = self.messages.iter().filter(|m| wanted.contains(&key(m)));
        loaded.map(Message::key).collect()
    }

    fn reactions_loaded(&mut self, details: Vec<MessageDetails>, cx: &mut Context<Self>) {
        let before = self.actions.reactions.clone();
        // a message the core couldn't read isn't in it, and keeps what it showed
        for d in details {
            let k = (d.key.author, d.key.sent_at);
            if d.reactions.is_empty() {
                self.actions.reactions.remove(&k);
            } else {
                self.actions.reactions.insert(k, d.reactions);
            }
        }
        settle(
            &mut self.actions.pending,
            &self.actions.reactions,
            self.own_aci.as_deref(),
        );
        if self.actions.reactions != before {
            let reactors = self.actions.reactions.values().flatten().map(|r| r.reactor.clone());
            let reactors = reactors.collect();
            self.load_names(reactors, cx);
            self.timeline.update(cx, |t, cx| t.remeasure(cx));
        }
        cx.notify();
    }

    /// Reacts to a message: our current reaction again takes it back, another replaces it.
    pub(super) fn react(&mut self, m: &Message, emoji: &str, cx: &mut Context<Self>) {
        let remove = removes(emoji, self.my_reaction(m).as_deref());
        self.send_reaction(m, emoji, remove, cx);
    }

    /// Sends our reaction `emoji`, or takes it back (`remove`).
    pub(super) fn send_reaction(&mut self, m: &Message, emoji: &str, remove: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let (k, target, emoji) = (key(m), m.key(), emoji.to_owned());
        self.actions.picking = None;
        cx.spawn(async move |this, cx| {
            let sent = Compat::new(client.react(target, emoji.clone(), remove)).await;
            let _ = this.update(cx, |app, cx| {
                match sent {
                    Ok(()) => {
                        app.actions.pending.insert(k, (!remove).then_some(emoji));
                    }
                    Err(e) => app.error = Some(format!("Couldn't react: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Replies to a message (ends editing: the two don't mix). Not in a chat without a composer: a
    /// menu opened before it lost its composer still offers Reply.
    pub(super) fn reply(&mut self, m: &Message, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_composer() {
            return;
        }
        if self.actions.editing.is_some() {
            self.stop_editing(window, cx);
        }
        self.actions.reply_to = Some(m.clone());
        self.composer.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Puts one of our messages in the composer to edit it; not in a chat without one (as `reply`).
    pub(super) fn start_editing(&mut self, m: &Message, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_composer() {
            return;
        }
        self.actions.reply_to = None;
        if self.actions.editing.is_none() {
            self.actions.draft_before_edit = Some(self.typed(cx));
        }
        self.actions.editing = Some(m.clone());
        self.actions.saving = false;
        let body = m.body.as_deref().unwrap_or_default();
        let typed = compose::load(body, &m.ranges, |aci| self.name(aci));
        self.set_typed(typed, window, cx);
        self.composer.update(cx, |input, cx| input.focus(window, cx));
    }

    /// The edit ends: what was typed before comes back.
    fn stop_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.actions.editing.take().is_none() {
            return;
        }
        self.actions.saving = false;
        let draft = self.actions.draft_before_edit.take().unwrap_or_default();
        self.set_typed(draft, window, cx);
        // its link, as if typed: putting text in the field says nothing
        self.composer_changed(cx);
    }

    /// Esc: drops the edit or the reply. False if there was neither.
    pub(super) fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.actions.editing.is_some() {
            self.stop_editing(window, cx);
        } else if self.actions.reply_to.take().is_none() {
            return false;
        }
        cx.notify();
        true
    }

    /// ↑ in an empty composer: edits our newest message that can still be edited. False if none.
    pub(super) fn edit_last(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.actions.editing.is_some() || !self.composer.read(cx).value().is_empty() {
            return false;
        }
        let now = chrono::Utc::now().timestamp_millis();
        let Some(m) = last_editable(&self.messages, self.own_aci.as_deref(), now).cloned() else {
            return false;
        };
        self.start_editing(&m, window, cx);
        true
    }

    /// The reply the next message goes with, taken out of the composer.
    pub(super) fn take_reply(&mut self) -> Option<Message> {
        self.actions.reply_to.take()
    }

    /// The send failed and its text went back into the composer: so does its reply.
    pub(super) fn restore_reply(&mut self, reply: Option<Message>) {
        if self.actions.editing.is_none() && self.actions.reply_to.is_none() {
            self.actions.reply_to = reply;
        }
    }

    /// Sends `body` (and its styles and mentions) as the new text of the message being edited; the
    /// composer keeps it until the core took it. False if nothing is edited.
    pub(super) fn save_edit(
        &mut self,
        body: String,
        ranges: Vec<BodyRange>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(client), Some(m)) = (self.client.clone(), self.actions.editing.clone()) else {
            return false;
        };
        if std::mem::replace(&mut self.actions.saving, true) {
            return true;
        }
        cx.spawn_in(window, async move |this, cx| {
            let saved = Compat::new(client.edit(m.key(), body, ranges)).await;
            let _ = this.update_in(cx, |app, window, cx| {
                let still = app.actions.editing.as_ref().is_some_and(|e| key(e) == key(&m));
                if still {
                    app.actions.saving = false;
                }
                match saved {
                    Ok(()) if still => app.stop_editing(window, cx),
                    Ok(()) => {}
                    Err(e) => app.error = Some(format!("Couldn't edit the message: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// Sends a failed message again.
    pub(super) fn retry(&mut self, m: &Message, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let target = m.key();
        cx.spawn(async move |this, cx| {
            // false: it isn't failed any more, nothing to do
            if let Err(e) = Compat::new(client.retry(target)).await {
                let _ = this.update(cx, |app, cx| {
                    app.error = Some(format!("Couldn't send the message: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Asks first, as the Mac app's confirmation: everyone sees that it was deleted.
    pub(super) fn confirm_delete(&mut self, m: &Message, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete this message for everyone?",
            Some("Everyone in this chat sees that you deleted it."),
            &["Delete for Everyone", "Cancel"],
            cx,
        );
        let (k, target) = (key(m), m.key());
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let client = this.update_in(cx, |app, window, cx| {
                // deleted here: its edit ends now, quietly, as the Mac app's (even if the delete then
                // fails); the reload the delete brings can't tell it from one on the phone, which
                // `edit_gone` tells the user about
                if app.actions.editing.as_ref().is_some_and(|e| key(e) == k) {
                    app.stop_editing(window, cx);
                    cx.notify();
                }
                app.client.clone()
            });
            let Ok(Some(client)) = client else { return };
            if let Err(e) = Compat::new(client.delete_for_everyone(target)).await {
                let _ = this.update(cx, |app, cx| {
                    app.error = Some(format!("Couldn't delete the message: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// "+": the picker's field takes the keyboard, and on macOS the system's emoji palette opens to
    /// type into it (`ReactionPicker`). Elsewhere the system's own picker types there: Win + . on
    /// Windows, an input method's on Linux.
    // shortcut: Windows' and Linux's pickers aren't opened for the user (neither system has a call
    // for it): the field asks for an emoji (on Windows, Win + .); open them if that changes.
    fn more_reactions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.actions.other.update(cx, |f, cx| f.focus(window, cx));
        // GPUI's test window has no palette (it panics)
        if cfg!(all(target_os = "macos", not(test))) {
            window.show_character_palette();
        }
    }

    /// The field "+" focuses changed: what it was given is taken once no more comes for a moment, as
    /// Windows types an emoji in several characters (the old wait is dropped with its task).
    fn other_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.actions.settling = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update_in(cx, |app, window, cx| app.other_given(window, cx));
        }));
    }

    /// What the field "+" focuses was given: its first character, if an emoji, is the reaction to the
    /// message whose picker is open, as a quick one; the rest goes. Not while an input method is
    /// still composing in it: what it gives comes when it's done.
    fn other_given(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let other = self.actions.other.clone();
        if other.update(cx, |f, cx| f.marked_text_range(window, cx)).is_some() {
            return;
        }
        let given = other.read(cx).value();
        other.update(cx, |f, cx| f.set_value("", window, cx));
        let target = self.actions.picking.as_ref().and_then(|k| self.message(k));
        if let (Some(emoji), Some(m)) = (picked(&given), target) {
            self.react(&m, emoji, cx);
        }
    }

    /// The reaction picker opened or closed.
    fn set_picking(&mut self, k: &Key, open: bool, cx: &mut Context<Self>) {
        if open {
            self.actions.picking = Some(k.clone());
        } else if self.actions.picking.as_ref() == Some(k) {
            self.actions.picking = None;
        }
        cx.notify();
    }

    /// The reply or edit above the composer: icon, title, what it's about, and what ✕ is called.
    pub(super) fn composer_bar(&self) -> Option<(&'static str, String, String, &'static str)> {
        let name = |aci: &str| self.name(aci);
        if let Some(e) = &self.actions.editing {
            let detail = e
                .body
                .as_deref()
                .map(|b| text::plain(b, &e.ranges, name))
                .unwrap_or_default();
            return Some(("pencil", "Editing message".into(), detail, "Cancel editing"));
        }
        let r = self.actions.reply_to.as_ref()?;
        let title = if r.is_outgoing {
            "Replying to yourself".into()
        } else {
            format!("Replying to {}", self.name(&r.author))
        };
        let detail = match r.body.as_deref() {
            Some(b) => text::plain(b, &r.ranges, name),
            None => text::placeholder(&r.kind).unwrap_or_else(|| "Attachment".into()),
        };
        Some(("reply", title, detail, "Cancel reply"))
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s made-up reactions; `reply`: a reply waits in the composer, the buttons and
    /// the reaction picker of the message it answers show.
    pub(super) fn demo_actions(&mut self, reply: bool) {
        for (k, reactions) in crate::demo::reactions(&self.messages) {
            self.actions.reactions.insert((k.author, k.sent_at), reactions);
        }
        let answered = self
            .messages
            .iter()
            .rev()
            .find(|m| !m.is_outgoing && !m.deleted)
            .cloned();
        if let Some(m) = answered.filter(|_| reply) {
            self.actions.picking = Some(key(&m));
            self.actions.reply_to = Some(m);
        }
    }

    /// `--snapshot`'s timeline with the keys, the message starting with `body` selected; `menu`: its
    /// menu open.
    pub(super) fn demo_selected(&mut self, body: &str, menu: bool, window: &mut Window, cx: &mut Context<Self>) {
        let m = self
            .messages
            .iter()
            .find(|m| m.body.as_deref().is_some_and(|b| b.starts_with(body)));
        self.actions.selected = Some(key(m.expect("the demo has that message")));
        self.actions.timeline.focus(window, cx);
        if menu {
            cx.defer_in(window, |app, window, cx| app.open_message_menu(window, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    // not `super::*`: GPUI's glob brings its own `test` macro
    use std::collections::HashMap;

    use super::{
        can_delete, can_edit, gone, is_reaction, last_editable, menu, mine, opens_menu, picked, pill, removes, settle,
        Item, PillEntry, CHANGE_WINDOW_MS,
    };
    use sig_core::projection::{BodyRange, Message, MessageKey, MessageKind, MessageStatus, Reaction, TextStyle};

    const ME: &str = "me";
    const NOW: i64 = 1_800_000_000_000;

    fn message(author: &str, status: MessageStatus, ago_ms: i64) -> Message {
        Message {
            conversation_id: "g:01".into(),
            author: author.into(),
            sent_at: NOW - ago_ms,
            received_at: NOW - ago_ms,
            body: Some("hello".into()),
            ranges: vec![],
            is_outgoing: author == ME,
            status,
            edited: false,
            deleted: false,
            quote: None,
            kind: MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        }
    }

    fn ours(ago_ms: i64) -> Message {
        message(ME, MessageStatus::Delivered, ago_ms)
    }

    fn items(m: &Message) -> Vec<Item> {
        menu(m, Some(ME), NOW, true)
    }

    #[test]
    fn our_sent_message_offers_everything_and_theirs_no_changes() {
        use Item::*;
        assert_eq!(items(&ours(60_000)), [React, Reply, Edit, Copy, Delete]);
        assert_eq!(
            items(&message("ana", MessageStatus::Read, 60_000)),
            [React, Reply, Copy]
        );
        // no composer (a request): nothing goes to the other side but a delete
        assert_eq!(menu(&ours(60_000), Some(ME), NOW, false), [Copy, Delete]);
        assert_eq!(
            menu(&message(ME, MessageStatus::Failed, 0), Some(ME), NOW, false),
            [Copy]
        );
    }

    #[test]
    fn changes_stop_after_a_day_and_until_sent() {
        use Item::*;
        assert_eq!(items(&ours(CHANGE_WINDOW_MS)), [React, Reply, Edit, Copy, Delete]);
        assert_eq!(items(&ours(CHANGE_WINDOW_MS + 1)), [React, Reply, Copy]);
        assert_eq!(items(&message(ME, MessageStatus::Pending, 0)), [React, Reply, Copy]);
        assert_eq!(
            items(&message(ME, MessageStatus::Failed, 0)),
            [React, Reply, Copy, Retry]
        );
        // not ours without knowing who we are
        assert!(!can_delete(&ours(0), None, NOW));
    }

    #[test]
    fn a_deleted_message_offers_nothing() {
        let mut m = ours(0);
        m.deleted = true;
        m.body = None;
        assert_eq!(items(&m), []);
    }

    #[test]
    fn text_with_styles_and_mentions_is_edited_but_not_a_story_reply() {
        use Item::*;
        let mut story = ours(0);
        story.story = Some(MessageKey {
            author: "ana".into(),
            sent_at: 1,
        });
        assert_eq!(items(&story), [React, Reply, Copy, Delete]);
        let mut file = ours(0);
        file.body = None;
        assert_eq!(items(&file), [React, Reply, Delete]);
        file.body = Some(String::new());
        assert!(!can_edit(&file, Some(ME), NOW));
        let mut mention = ours(0);
        mention.body = Some("\u{FFFC} hi".into());
        mention.ranges = vec![BodyRange {
            start: 0,
            length: 1,
            style: TextStyle::Mention { aci: "ana".into() },
        }];
        assert_eq!(items(&mention), [React, Reply, Edit, Copy, Delete]);
        let mut bold = ours(0);
        bold.ranges = vec![BodyRange {
            start: 0,
            length: 5,
            style: TextStyle::Bold,
        }];
        assert!(can_edit(&bold, Some(ME), NOW));
        // a mention no composer can hold (the Mac app's neither): an edit would lose it
        mention.ranges[0].length = 2;
        assert!(!can_edit(&mention, Some(ME), NOW));
        // nor one that isn't on a placeholder (half of an emoji)
        mention.body = Some("👍 hi".into());
        mention.ranges[0].length = 1;
        assert!(!can_edit(&mention, Some(ME), NOW));
    }

    #[test]
    fn up_edits_the_newest_editable_message() {
        let old = ours(2 * CHANGE_WINDOW_MS);
        let mut editable = ours(10_000);
        editable.body = Some("this one".into());
        let theirs = message("ana", MessageStatus::Read, 5_000);
        let sending = message(ME, MessageStatus::Pending, 0);
        let all = [old.clone(), editable.clone(), theirs, sending];
        assert_eq!(last_editable(&all, Some(ME), NOW), Some(&editable));
        assert_eq!(last_editable(&[old], Some(ME), NOW), None);
    }

    fn reaction(reactor: &str, emoji: &str) -> Reaction {
        Reaction {
            reactor: reactor.into(),
            emoji: emoji.into(),
        }
    }

    #[test]
    fn the_pill_counts_each_emoji_most_first_and_marks_ours() {
        let all = [
            reaction("ana", "👍"),
            reaction(ME, "❤️"),
            reaction("bob", "❤️"),
            reaction("cid", "😂"),
        ];
        let entry = |emoji: &str, count, mine| PillEntry {
            emoji: emoji.into(),
            count,
            mine,
        };
        assert_eq!(
            pill(&all, Some(ME)),
            [entry("❤️", 2, true), entry("👍", 1, false), entry("😂", 1, false)]
        );
        assert_eq!(mine(&all, Some(ME)), Some("❤️"));
        assert_eq!(mine(&all, None), None);
    }

    #[test]
    fn choosing_our_reaction_again_takes_it_back() {
        assert!(removes("❤️", Some("❤️")));
        assert!(!removes("👍", Some("❤️")));
        assert!(!removes("👍", None));
    }

    #[test]
    fn a_reaction_is_one_emoji_with_its_skin_tone_or_joined_parts_not_text() {
        // shown as emoji alone, or a sequence (emoji form, skin tone, joined, flag, keycap with or
        // without the emoji form, tags)
        for emoji in [
            "😀",
            "👍",
            "🙏",
            "🇦",
            "🏽",
            "🇷🇴",
            "❤️",
            "©️",
            "👍🏽",
            "☝🏽",
            "👩‍👩‍👧",
            "🏳️‍🌈",
            "1️⃣",
            "1\u{20E3}",
            "#️⃣",
            "🏴󠁧󠁢󠁳󠁣󠁴󠁿",
        ] {
            assert!(is_reaction(emoji), "{emoji}");
        }
        // a digit or symbol alone, a digit without its keycap, the text form, a skin tone on an emoji
        // that takes none, letters (with marks too: a decomposed "é", "é" in an emoji form, an Indic
        // or Hangul cluster), punctuation, an emoji with a mark, space, joiners alone, two, nothing
        for text in [
            "1",
            "1\u{FE0F}",
            "#",
            "©",
            "❤",
            "☝",
            "❤\u{FE0E}",
            "👍\u{FE0E}",
            "©🏽",
            "😀🏽",
            "a",
            "e\u{301}",
            "\u{E9}\u{FE0F}",
            "कि",
            "\u{1112}\u{1161}\u{11AB}",
            "!",
            "?\u{301}",
            "😀\u{301}",
            " ",
            "\u{FE0F}",
            "\u{FE0F}\u{FE0F}",
            "ab",
            "😀😀",
            "😀a",
            "",
        ] {
            assert!(!is_reaction(text), "{text:?}");
        }
    }

    #[test]
    fn return_opens_a_messages_menu_and_off_macos_the_menu_key_and_shift_f10_too() {
        let opens = |k: &'static str, mac| opens_menu(&gpui_kit::Keystroke::parse(k).unwrap(), mac);
        for mac in [true, false] {
            assert!(opens("enter", mac));
            assert_eq!((opens("menu", mac), opens("shift-f10", mac)), (!mac, !mac));
            // the composer's ⇧↩ and ⌥↩, a modified menu key, F10 alone or with Ctrl too, Space
            for k in [
                "shift-enter",
                "alt-enter",
                "ctrl-menu",
                "f10",
                "ctrl-shift-f10",
                "space",
            ] {
                assert!(!opens(k, mac), "{k}");
            }
        }
    }

    #[test]
    fn the_first_character_given_is_the_reaction_if_it_is_one() {
        assert_eq!(picked("👍🏽"), Some("👍🏽"));
        assert_eq!(picked("😂 and more"), Some("😂"));
        assert_eq!(picked("a😂"), None);
        assert_eq!(picked("1"), None);
        assert_eq!(picked(""), None);
    }

    #[test]
    fn up_edits_the_newest_styled_one_and_goes_past_mentions_no_composer_holds() {
        let plain = ours(20_000);
        let mut bold = ours(10_000);
        bold.ranges = vec![BodyRange {
            start: 0,
            length: 5,
            style: TextStyle::Bold,
        }];
        assert_eq!(
            last_editable(&[plain.clone(), bold.clone()], Some(ME), NOW),
            Some(&bold)
        );
        // a mention the Mac app's composer can't hold either: not editable there, so ↑ goes past it
        let mut wide = ours(10_000);
        wide.ranges = vec![BodyRange {
            start: 0,
            length: 2,
            style: TextStyle::Mention { aci: "ana".into() },
        }];
        assert_eq!(last_editable(&[plain.clone(), wide], Some(ME), NOW), Some(&plain));
    }

    #[test]
    fn a_reaction_just_sent_counts_until_the_loaded_ones_show_it() {
        let k = ("ana".to_string(), 1);
        let mut pending = HashMap::from([(k.clone(), Some("❤️".to_string()))]);
        let mut loaded = HashMap::new();
        settle(&mut pending, &loaded, Some(ME));
        assert_eq!(
            pending.len(),
            1,
            "a reload before it was recorded (a receipt's) keeps it"
        );
        loaded.insert(k.clone(), vec![reaction(ME, "❤️")]);
        settle(&mut pending, &loaded, Some(ME));
        assert!(pending.is_empty());
        // taken back: until ours is gone from the loaded ones
        pending.insert(k.clone(), None);
        settle(&mut pending, &loaded, Some(ME));
        assert_eq!(pending.len(), 1);
        loaded.insert(k, vec![reaction("bob", "❤️")]);
        settle(&mut pending, &loaded, Some(ME));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_reply_or_edit_ends_when_its_message_is_deleted_not_when_older_than_the_page() {
        let m = ours(0);
        let mut deleted = m.clone();
        deleted.deleted = true;
        deleted.body = None;
        assert!(gone(&m, &[deleted]));
        assert!(!gone(&m, std::slice::from_ref(&m)));
        assert!(!gone(&m, &[]));
    }
}

/// The actions in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use gpui_kit::{
        gpui, point, px, AppContext as _, ClipboardItem, Context, Entity, EntityInputHandler as _, Focusable as _,
        Modifiers, MouseButton, TestAppContext, VisualTestContext, Window, WindowOptions,
    };

    use super::super::attach::window_tests::with_core;
    use super::super::compose::Typed;
    use super::super::view::window_tests::{open, press, tab_to};
    use super::super::Hush;
    use crate::Demo;

    #[gpui::test]
    fn a_reaction_pill_opens_who_reacted_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, _) = open(Demo::Chat, cx);
        assert_eq!(cx.debug_bounds("reactors"), None);
        tab_to(&mut cx, "pill");
        press(&mut cx, "enter");
        assert!(cx.debug_bounds("reactors").is_some(), "who reacted shows");
    }

    #[gpui::test]
    fn the_pickers_reaction_is_pressed_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Reply, cx);
        let picking = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.actions.picking.is_some());
        assert!(picking(&cx));
        tab_to(&mut cx, "reaction-0");
        press(&mut cx, "space");
        assert!(!picking(&cx), "pressed: the picker closes");
    }

    /// The demo chat in an active window: GPUI tells focus listeners only an active window's focus.
    fn chat(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Hush>) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        cx.update(|window, _| window.activate_window());
        (cx, hush)
    }

    /// The message ↑↓ selected.
    fn selected(hush: &Entity<Hush>, cx: &VisualTestContext) -> Option<String> {
        let at = |app: &Hush| app.selected_ix().and_then(|i| app.messages[i].body.clone());
        hush.read_with(cx, |app, _| at(app))
    }

    #[gpui::test]
    fn tab_reaches_the_timeline_where_up_and_down_move_the_selection(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        tab_to(&mut cx, "messages");
        let timeline = cx.debug_bounds("focused messages").expect("drawn");
        let newest = "Dinner at 8? I'll bring dessert 🍰";
        assert_eq!(
            selected(&hush, &cx).as_deref(),
            Some(newest),
            "the newest, as the timeline takes the keys"
        );
        assert!(cx.debug_bounds("selected message").is_some(), "drawn selected");
        cx.simulate_keystrokes("up up");
        assert_eq!(selected(&hush, &cx).as_deref(), Some("Traffic is terrible today"));
        cx.simulate_keystrokes("down down down");
        assert_eq!(selected(&hush, &cx).as_deref(), Some(newest), "the newest stays");
        // a click in the timeline (above its first message) leaves the keys where they were
        let composer = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| hush.read(cx).composer.focus_handle(cx).is_focused(window))
        };
        cx.update(|window, cx| hush.read(cx).composer.focus_handle(cx).focus(window, cx));
        cx.simulate_click(timeline.origin + point(px(8.), px(4.)), Modifiers::none());
        assert!(composer(&mut cx));
        assert_eq!(
            cx.debug_bounds("selected message"),
            None,
            "shown only while the timeline has the keys"
        );
        // ⌥↓ is still Next Chat's
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("alt-down");
        let open = hush.read_with(&cx, |app, _| app.selected.clone());
        assert_eq!(open, Some(format!("c:{}", crate::demo::ANA)));
    }

    #[gpui::test]
    fn the_selected_message_is_brought_into_view(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        hush.update(&mut cx, |app, cx| {
            let mut all = crate::demo::history(60);
            all.extend(crate::demo::messages());
            app.set_messages(all, cx);
        });
        cx.run_until_parked();
        tab_to(&mut cx, "messages");
        let timeline = cx.debug_bounds("focused messages").expect("drawn");
        let shown = |cx: &mut VisualTestContext, at: usize| {
            let row = cx.debug_bounds("selected message").expect("the selected row is drawn");
            assert!(
                row.top() >= timeline.top() - px(1.) && row.bottom() <= timeline.bottom() + px(1.),
                "row {at}: {row:?} in {timeline:?}"
            );
        };
        // up past the top of the view, then back down past its bottom
        for at in 0..40 {
            cx.simulate_keystrokes("up");
            shown(&mut cx, at);
        }
        for at in 0..40 {
            cx.simulate_keystrokes("down");
            shown(&mut cx, at);
            // a row at a time: a jump would put it at the top
            let row = cx.debug_bounds("selected message").expect("drawn");
            assert!(row.top() > timeline.top() + px(1.), "row {at} went to the top");
        }
    }

    #[gpui::test]
    fn return_opens_the_selected_messages_actions_under_it_and_they_work(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        let menu = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.actions.menu.is_some());
        let composer = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| hush.read(cx).composer.focus_handle(cx).is_focused(window))
        };
        tab_to(&mut cx, "messages");
        // the newest, at the window's foot: its menu stays in the window, and Esc closes it alone
        cx.simulate_keystrokes("enter");
        let window = cx.update(|window, _| window.viewport_size());
        let shown = cx.debug_bounds("message menu").expect("the menu shows");
        assert!(shown.bottom() <= window.height, "{shown:?} in {window:?}");
        cx.simulate_keystrokes("escape");
        assert!(!menu(&cx));
        assert!(
            cx.debug_bounds("focused messages").is_some(),
            "the keys stay in the timeline"
        );
        assert_eq!(
            selected(&hush, &cx).as_deref(),
            Some("Dinner at 8? I'll bring dessert 🍰")
        );
        assert!(!composer(&mut cx));

        // Ana's, five up (React, Reply, Copy): under its bubble, on her side
        cx.simulate_keystrokes("up up up up up enter");
        assert!(menu(&cx), "its menu opens");
        let row = cx.debug_bounds("selected message").expect("drawn");
        let under = cx.debug_bounds("message menu").expect("the menu shows");
        let below = under.top() >= row.bottom() && under.top() <= row.bottom() + px(8.);
        assert!(below && under.left() < row.center().x, "{under:?} under {row:?}");
        cx.simulate_keystrokes("down down down enter");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(
            copied.as_deref(),
            Some("Don't tell Mum: the surprise is a cake from Dulce 🎂")
        );
        assert!(!menu(&cx));
        assert!(
            cx.debug_bounds("focused messages").is_some(),
            "the keys are back in the timeline"
        );
        cx.simulate_keystrokes("enter down down enter");
        let bar = hush.read_with(&cx, |app, _| app.composer_bar().map(|(_, title, ..)| title));
        assert_eq!(bar.as_deref(), Some("Replying to Ana Popescu"));
        assert!(composer(&mut cx));
        assert_eq!(
            cx.debug_bounds("selected message"),
            None,
            "shown only while the timeline has the keys"
        );
    }

    #[gpui::test]
    fn the_menu_closes_when_its_keys_go_elsewhere(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter");
        assert!(hush.read_with(&cx, |app, _| app.actions.menu.is_some()));
        // Find Chat takes the keys to the search field
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-k" } else { "ctrl-k" });
        assert!(
            hush.read_with(&cx, |app, _| app.actions.menu.is_none()),
            "the menu closed"
        );
        assert_eq!(cx.debug_bounds("message menu"), None);
        assert_eq!(cx.debug_bounds("selected message"), None);
    }

    #[gpui::test]
    fn a_selection_out_of_view_comes_back_for_the_keys_and_its_menu(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        hush.update(&mut cx, |app, cx| {
            let mut all = crate::demo::history(60);
            all.extend(crate::demo::messages());
            app.set_messages(all, cx);
        });
        cx.run_until_parked();
        let away = |cx: &mut VisualTestContext| {
            hush.update(cx, |app, cx| app.timeline.update(cx, |t, cx| t.scroll_to_item(0, cx)));
            cx.run_until_parked();
        };
        tab_to(&mut cx, "messages");
        let timeline = cx.debug_bounds("focused messages").expect("drawn");
        let inside = |cx: &mut VisualTestContext| {
            let row = cx.debug_bounds("selected message").expect("the selected row is drawn");
            assert!(row.top() >= timeline.top() - px(1.) && row.bottom() <= timeline.bottom() + px(1.));
        };
        // Bogdan's (not the deleted one above it, which has no menu)
        cx.simulate_keystrokes("up up");
        let chosen = selected(&hush, &cx);

        // Return: the row comes into view with its menu, which has the keys
        away(&mut cx);
        assert_eq!(cx.debug_bounds("selected message"), None, "scrolled out of view");
        cx.simulate_keystrokes("enter");
        inside(&mut cx);
        assert!(cx.debug_bounds("message menu").is_some(), "the menu shows");
        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("focused messages").is_some(), "Esc reached the menu");

        // the keys coming back: the same message, in view
        cx.update(|window, cx| hush.read(cx).composer.focus_handle(cx).focus(window, cx));
        away(&mut cx);
        tab_to(&mut cx, "messages");
        assert_eq!(selected(&hush, &cx), chosen);
        inside(&mut cx);

        // its row scrolled away under the open menu: the menu closes, the keys stay in the timeline
        cx.simulate_keystrokes("enter");
        assert!(cx.debug_bounds("message menu").is_some());
        away(&mut cx);
        assert!(
            hush.read_with(&cx, |app, _| app.actions.menu.is_none()),
            "the menu closed"
        );
        assert!(cx.debug_bounds("focused messages").is_some());
    }

    #[gpui::test]
    fn scrolled_back_the_timeline_takes_the_keys_on_a_message_in_view(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        hush.update(&mut cx, |app, cx| {
            let mut all = crate::demo::history(60);
            all.extend(crate::demo::messages());
            app.set_messages(all, cx);
            app.timeline.update(cx, |t, cx| t.scroll_to_item(20, cx));
        });
        cx.run_until_parked();
        tab_to(&mut cx, "messages");
        let timeline = cx.debug_bounds("focused messages").expect("drawn");
        let row = cx.debug_bounds("selected message").expect("the selected row is drawn");
        assert!(row.top() >= timeline.top() - px(1.) && row.bottom() <= timeline.bottom() + px(1.));
        let at = hush.read_with(&cx, |app, _| app.selected_ix());
        assert_eq!(at, Some(20), "the top one in view, not the newest");
    }

    #[gpui::test]
    fn return_and_up_on_a_control_in_a_message_are_the_controls(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        tab_to(&mut cx, "messages");
        let before = selected(&hush, &cx);
        tab_to(&mut cx, "pill");
        cx.simulate_keystrokes("up");
        press(&mut cx, "enter");
        assert!(cx.debug_bounds("reactors").is_some(), "who reacted shows");
        assert!(
            hush.read_with(&cx, |app, _| app.actions.menu.is_none()),
            "no message menu"
        );
        assert_eq!(selected(&hush, &cx), before, "↑ there isn't the timeline's");
    }

    #[gpui::test]
    fn esc_in_a_chat_without_a_composer_leaves_the_keys_in_the_timeline(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        hush.update(&mut cx, |app, cx| {
            let family = app.chats.iter_mut().find(|c| c.id == "g:01").expect("the demo's group");
            family.message_request = true;
            cx.notify();
        });
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("escape");
        assert!(selected(&hush, &cx).is_some());
        assert!(cx.debug_bounds("focused messages").is_some());
    }

    #[gpui::test]
    fn a_chat_without_a_composer_offers_only_copy_and_delete(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        let request = |cx: &mut VisualTestContext, on: bool| {
            hush.update(cx, |app, cx| {
                let family = app.chats.iter_mut().find(|c| c.id == "g:01").expect("the demo's group");
                family.message_request = on;
                cx.notify();
            });
            cx.run_until_parked();
        };
        let right_click = |cx: &mut VisualTestContext| {
            let row = cx.debug_bounds("selected message").expect("drawn");
            cx.simulate_mouse_down(row.center(), MouseButton::Right, Modifiers::none());
            cx.simulate_mouse_up(row.center(), MouseButton::Right, Modifiers::none());
            cx.run_until_parked();
        };
        let copied = |cx: &mut VisualTestContext| {
            let text = cx
                .read_from_clipboard()
                .and_then(|c| c.text())
                .filter(|t| !t.is_empty());
            cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
            text
        };
        let bar = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.composer_bar().map(|(_, title, ..)| title));
        // whether Tab reaches the failed message's Retry, beside its time
        let retry = |cx: &mut VisualTestContext| {
            (0..200).any(|_| {
                cx.simulate_keystrokes("tab");
                cx.debug_bounds("focused retry").is_some()
            })
        };
        let on_my_way = Some("On my way, 20 minutes".to_string());

        // in a request: our "On my way" (four up; with a composer React, Reply, Edit, Copy, Delete
        // for Everyone…) has Copy first in both menus, and our failed "Running a bit late" (one
        // up; with a composer React, Reply, Copy, Retry) has Copy last, and no Retry by its time
        request(&mut cx, true);
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("up up up up enter down enter");
        assert_eq!(copied(&mut cx), on_my_way, "the keys' menu");
        right_click(&mut cx);
        cx.simulate_keystrokes("down enter");
        assert_eq!(copied(&mut cx), on_my_way, "the right-click menu");
        cx.simulate_keystrokes("down down down enter up enter");
        assert_eq!(copied(&mut cx).as_deref(), Some("Running a bit late"));
        assert_eq!(bar(&cx), None);
        assert!(!retry(&mut cx), "no Retry by its time");

        // with a composer, all of them
        request(&mut cx, false);
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter up enter");
        assert_eq!(copied(&mut cx), None, "Retry last, not Copy");
        assert!(retry(&mut cx), "Retry by its time");
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("up up up");
        right_click(&mut cx);
        cx.simulate_keystrokes("down down enter");
        assert_eq!(
            bar(&cx).as_deref(),
            Some("Replying to yourself"),
            "the right-click menu"
        );
        // Esc drops the reply
        cx.simulate_keystrokes("escape");
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter down down down enter");
        assert_eq!(bar(&cx).as_deref(), Some("Editing message"), "the keys' menu");
    }

    #[gpui::test]
    fn a_reply_or_edit_ends_as_on_esc_when_its_chat_loses_its_composer(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        let bar = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.composer_bar().map(|(_, title, ..)| title));
        let typed = |cx: &VisualTestContext| hush.read_with(cx, |app, cx| app.composer.read(cx).value().to_string());
        let draft = |cx: &VisualTestContext| hush.read_with(cx, |app, _| app.drafts.get("g:01").cloned());
        // the chats as the core lists them again after any change, `change` made to chat `id`: the
        // Family group blocked from the sidebar, say (the demo has no core: the reload stands in for
        // the block)
        let reload = |cx: &mut VisualTestContext, id: &str, change: fn(&mut sig_core::projection::Conversation)| {
            let mut chats = crate::demo::chats();
            change(chats.iter_mut().find(|c| c.id == id).expect("a demo chat"));
            hush.update(cx, |app, cx| app.set_chats(chats, cx));
            cx.run_until_parked();
        };
        let ours = hush.read_with(&cx, |app, _| {
            app.messages.iter().rev().find(|m| m.is_outgoing && !m.deleted).cloned()
        });
        let ours = ours.expect("one of ours");
        let ana = format!("c:{}", crate::demo::ANA);

        cx.update(|window, cx| hush.update(cx, |app, cx| app.reply(&ours, window, cx)));
        cx.simulate_input("half a reply");
        reload(&mut cx, &ana, |c| c.blocked = true);
        assert_eq!(
            bar(&cx).as_deref(),
            Some("Replying to yourself"),
            "another chat blocked: it stays"
        );
        reload(&mut cx, "g:01", |c| c.blocked = true);
        assert_eq!(bar(&cx), None, "blocked: the reply ends");
        assert_eq!(typed(&cx), "half a reply", "what was typed stays");
        assert_eq!(draft(&cx).as_deref(), Some("half a reply"));
        reload(&mut cx, "g:01", |c| c.blocked = true);
        assert_eq!(typed(&cx), "half a reply", "a reload again changes nothing");
        assert_eq!(draft(&cx).as_deref(), Some("half a reply"));
        reload(&mut cx, "g:01", |_| {});
        assert_eq!(bar(&cx), None, "unblocked: it doesn't come back");

        cx.update(|window, cx| hush.update(cx, |app, cx| app.start_editing(&ours, window, cx)));
        reload(&mut cx, "g:01", |_| {});
        assert_eq!(bar(&cx).as_deref(), Some("Editing message"), "a reload keeps it");
        reload(&mut cx, "g:01", |c| c.message_request = true);
        assert_eq!(bar(&cx), None, "a request: the edit ends");
        assert_eq!(typed(&cx), "half a reply", "the draft it replaced is back");
        assert_eq!(draft(&cx).as_deref(), Some("half a reply"));
        reload(&mut cx, "g:01", |c| c.message_request = true);
        assert_eq!(typed(&cx), "half a reply", "a reload again changes nothing");
        assert_eq!(draft(&cx).as_deref(), Some("half a reply"));
        assert_eq!(hush.read_with(&cx, |app, _| app.error.clone()), None, "nothing said");
        reload(&mut cx, "g:01", |_| {});
        assert_eq!(bar(&cx), None, "accepted: it doesn't come back");

        // a menu opened before the chat is blocked (here, a sync from the phone) still offers Reply
        // and Edit: picked, they start nothing
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("up up up up enter");
        reload(&mut cx, "g:01", |c| c.blocked = true);
        cx.simulate_keystrokes("down down enter");
        assert_eq!(bar(&cx), None, "Reply, picked once blocked");
        reload(&mut cx, "g:01", |_| {});
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter");
        reload(&mut cx, "g:01", |c| c.blocked = true);
        cx.simulate_keystrokes("down down down enter");
        assert_eq!(bar(&cx), None, "Edit, picked once blocked");
        assert_eq!(typed(&cx), "half a reply");
        // with a composer, those same picks reply and edit
        reload(&mut cx, "g:01", |_| {});
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter down down enter");
        assert_eq!(bar(&cx).as_deref(), Some("Replying to yourself"));
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("enter down down down enter");
        assert_eq!(bar(&cx).as_deref(), Some("Editing message"));
    }

    #[gpui::test]
    fn esc_gives_the_keys_back_to_the_composer_where_up_edits_our_last(cx: &mut TestAppContext) {
        let (mut cx, hush) = chat(cx);
        tab_to(&mut cx, "messages");
        cx.simulate_keystrokes("up");
        assert!(selected(&hush, &cx).is_some());
        cx.simulate_keystrokes("escape");
        assert!(hush.read_with(&cx, |app, _| app.actions.selected.is_none()));
        assert!(cx.update(|window, cx| hush.read(cx).composer.focus_handle(cx).is_focused(window)));
        cx.simulate_keystrokes("up");
        assert!(
            hush.read_with(&cx, |app, _| app.actions.editing()),
            "↑ in the empty composer edits"
        );
    }

    #[gpui::test]
    fn an_emoji_given_after_plus_reacts_as_a_quick_one_and_anything_else_goes(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
        });
        cx.run_until_parked();
        let data = std::env::temp_dir().join(format!("hush-desktop-reactions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        // not linked: a reaction that reaches the core fails at once
        with_core(&hush, &data, cx);
        cx.executor().allow_parking();
        let act = |cx: &mut TestAppContext, f: &dyn Fn(&mut Hush, &mut Window, &mut Context<Hush>)| {
            window
                .update(cx, |_, window, cx| hush.update(cx, |app, cx| f(app, window, cx)))
                .expect("the window is open");
            cx.run_until_parked();
        };
        let given =
            |cx: &mut TestAppContext| hush.read_with(cx, |app, cx| app.actions.other.read(cx).value().to_string());
        let picking = |cx: &mut TestAppContext| hush.read_with(cx, |app, _| app.actions.picking.is_some());
        let error = |cx: &mut TestAppContext| hush.read_with(cx, |app, _| app.error.clone());
        let theirs = hush.read_with(cx, |app, _| {
            let m = app.messages.iter().rev().find(|m| !m.is_outgoing && !m.deleted);
            super::key(m.expect("one of theirs"))
        });
        // the picker open, "+" clicked, and no reaction sent yet
        let pick = |cx: &mut TestAppContext| {
            hush.update(cx, |app, _| app.error = None);
            act(cx, &|app, _, cx| app.set_picking(&theirs, true, cx));
            act(cx, &|app, window, cx| app.more_reactions(window, cx));
        };
        let settle = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(super::SETTLE);
            cx.run_until_parked();
        };
        // sent as a quick one is (the core refuses it), the picker closed, the field emptied
        let reacted = |cx: &mut TestAppContext| {
            for _ in 0..200 {
                if error(cx).is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                cx.run_until_parked();
            }
            assert!(
                error(cx).is_some_and(|e| e.starts_with("Couldn't react")),
                "{:?}",
                error(cx)
            );
            assert!(!picking(cx));
            assert_eq!(given(cx), "");
        };
        let other = hush.read_with(cx, |app, _| app.actions.other.clone());
        let compose = |cx: &mut TestAppContext, text: &str| {
            act(cx, &|_, window, cx| {
                other.update(cx, |f, cx| {
                    f.replace_and_mark_text_in_range(None, text, None, window, cx)
                })
            })
        };
        let commit = |cx: &mut TestAppContext, text: &str| {
            act(cx, &|_, window, cx| {
                other.update(cx, |f, cx| f.replace_text_in_range(None, text, window, cx))
            })
        };

        // text: it goes once typing stops, and the picker stays
        pick(cx);
        cx.simulate_input(window, "a");
        settle(cx);
        assert_eq!(given(cx), "");
        assert!(picking(cx));
        assert_eq!(error(cx), None);

        // an input method composing when the wait ends: left alone until it's done
        cx.simulate_input(window, "a");
        compose(cx, "joy");
        settle(cx);
        assert_eq!(given(cx), "ajoy");
        commit(cx, "");
        settle(cx);
        assert_eq!(given(cx), "");
        assert!(picking(cx));

        // an input method's emoji (Linux's, Windows' panel searching): taken once it commits it
        compose(cx, "joy");
        commit(cx, "😂");
        settle(cx);
        reacted(cx);

        // an emoji typed one character at a time (as Windows types one; the macOS palette types it
        // whole): taken whole once they stop
        pick(cx);
        cx.simulate_input(window, "👍🏽");
        assert_eq!(given(cx), "👍🏽");
        assert!(picking(cx));
        settle(cx);
        reacted(cx);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[gpui::test]
    fn rows_that_go_take_their_reactions_with_them(cx: &mut TestAppContext) {
        let (_, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
        });
        cx.run_until_parked();
        assert_eq!(hush.read_with(cx, |app, _| app.actions.reactions.len()), 2);
        // only the newest rows stay, without reactions
        hush.update(cx, |app, cx| {
            let newest = app.messages[app.messages.len() - 2..].to_vec();
            app.set_messages(newest, cx);
        });
        cx.run_until_parked();
        assert_eq!(hush.read_with(cx, |app, _| app.actions.reactions.len()), 0);
    }

    #[gpui::test]
    fn deleting_the_message_being_edited_ends_the_edit_quietly(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
        });
        cx.run_until_parked();
        let now = chrono::Utc::now().timestamp_millis();
        let (page, m) = hush.read_with(cx, |app, _| {
            let m = super::last_editable(&app.messages, app.own_aci.as_deref(), now).cloned();
            (app.messages.clone(), m.expect("one of ours"))
        });
        let act = |cx: &mut TestAppContext, f: &dyn Fn(&mut Hush, &mut Window, &mut Context<Hush>)| {
            window
                .update(cx, |_, window, cx| hush.update(cx, |app, cx| f(app, window, cx)))
                .expect("the window is open");
            cx.run_until_parked();
        };
        // the core reloads the chat with it deleted
        let deleted = |cx: &mut TestAppContext| {
            hush.update(cx, |app, cx| {
                let mut page = app.messages.clone();
                let gone = page.iter_mut().find(|p| p.key() == m.key()).expect("loaded");
                (gone.deleted, gone.body) = (true, None);
                app.set_messages(page, cx);
            });
            cx.run_until_parked();
        };
        let composer =
            |cx: &mut TestAppContext| hush.read_with(cx, |app, cx| app.composer.read(cx).value().to_string());
        let start = |app: &mut Hush, window: &mut Window, cx: &mut Context<Hush>| {
            app.set_typed(Typed::plain("a draft".into()), window, cx);
            app.start_editing(&m, window, cx);
        };

        // deleted elsewhere (the phone): the edit ends, and says why
        act(cx, &start);
        deleted(cx);
        let said = hush.update(cx, |app, _| app.error.take());
        assert!(said.is_some_and(|e| e.contains("edit wasn't sent")));
        assert!(!hush.read_with(cx, |app, _| app.actions.editing()));
        assert_eq!(composer(cx), "a draft");

        // deleted here (the demo has no core: the reload stands in for the delete): not on Cancel,
        // nor for another message; on Delete for Everyone the edit ends with no notice
        let other = page.iter().find(|p| p.key() != m.key()).cloned().expect("another");
        hush.update(cx, |app, cx| app.set_messages(page, cx));
        act(cx, &start);
        act(cx, &|app, window, cx| app.confirm_delete(&m, window, cx));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        act(cx, &|app, window, cx| app.confirm_delete(&other, window, cx));
        cx.simulate_prompt_answer("Delete for Everyone");
        cx.run_until_parked();
        assert!(hush.read_with(cx, |app, _| app.actions.editing()));
        assert_eq!(composer(cx), m.body.clone().unwrap());
        act(cx, &|app, window, cx| app.confirm_delete(&m, window, cx));
        cx.simulate_prompt_answer("Delete for Everyone");
        cx.run_until_parked();
        deleted(cx);
        assert_eq!(hush.read_with(cx, |app, _| app.error.clone()), None);
        assert!(!hush.read_with(cx, |app, _| app.actions.editing()));
        assert_eq!(composer(cx), "a draft");
    }
}
