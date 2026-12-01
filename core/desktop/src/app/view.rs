//! What the window draws: its components (`DESIGN.md`, Components).

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Escape, Input, InputState, MoveDown, MoveUp};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, FocusTrapElement, Icon, Sizable, ThemeStyled as _};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::{Conversation, ConversationKind, MessageKind, MessageStatus};
use sig_core::{ConnectionState, HistoryStage};

use super::actions::{self, view::ActionCx};
use super::layout::{self, SidebarEdge};
use super::options::{self, backed};
use super::{
    events, files, join_step, matching, polls, previews, stories, typing, view_once, Dialog, DialogKind, Hush,
    JoinStep, Screen,
};
use crate::style::{self, Palette};
use crate::{qr, text};

/// The toolbar's height; on macOS the sidebar's top holds the window buttons.
const TOOLBAR: f32 = 52.;
/// Consecutive messages of one author join a run when this close (`Timeline.runGap`).
const RUN_GAP_MS: i64 = 3 * 60_000;

/// A message as the timeline shows it.
pub(super) struct Row {
    /// A day separator above it ("Today").
    day: Option<String>,
    outgoing: bool,
    /// The first of a run: more space above it.
    first: bool,
    /// Above the first of a run in a group: the sender's name, in their colour.
    sender: Option<(String, Hsla)>,
    pub(super) gutter: Gutter,
    pub(super) text: String,
    /// Its styles (`text::styled`).
    runs: text::Runs,
    /// Deleted: said in italics.
    note: bool,
    /// Above the text, which is empty without a caption.
    files: Vec<files::Shown>,
    /// A sticker message's picture, in place of its words and its bubble; or, not downloaded,
    /// its download beside its words.
    pub(super) sticker: Option<files::Sticker>,
    /// Under the files.
    preview: Option<previews::Card>,
    /// What story it replies or reacts to, above its files and text.
    pub(super) story: Option<stories::Quote>,
    // a poll's card or view-once media's button, in place of its words
    poll: Option<polls::Card>,
    view_once: Option<view_once::State>,
    edited: bool,
    time: String,
    status: Option<MessageStatus>,
    /// What assistive technology reads: who, what, when.
    pub(super) label: String,
    actions: Rc<actions::RowActions>,
    /// Just opened from the search: outlined for a moment.
    found: bool,
    /// What happened before it that isn't a message.
    events: Vec<events::Line>,
    /// The last row's only: what happened after it.
    after: Vec<events::Line>,
    /// The last row's only: someone typing, after everything.
    pub(super) typing: Option<typing::Bubble>,
    /// Gone once its timer runs out: an hourglass by its time.
    disappears: bool,
    /// The chat has a wallpaper: what isn't in a bubble gets a backing.
    backed: bool,
}

/// The space beside incoming messages in a group: the sender's picture by the last of a run.
pub(super) enum Gutter {
    None,
    Blank,
    Avatar {
        id: String,
        name: String,
        picture: Option<Arc<RenderImage>>,
    },
}

#[cfg(all(test, feature = "snapshot"))]
thread_local! {
    /// The rows `Hush::row` built on this thread: a test counts those the timeline draws.
    pub(super) static ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Hush {
    /// The open chat's message `i` as its row shows it; built only for the rows on screen, so a
    /// long history costs nothing until it is scrolled to.
    pub(super) fn row(&self, c: &Conversation, i: usize, now: chrono::DateTime<chrono::Local>) -> Option<Row> {
        #[cfg(all(test, feature = "snapshot"))]
        ROWS_BUILT.set(ROWS_BUILT.get() + 1);
        let group = c.kind == ConversationKind::Group;
        let ms = &self.messages;
        let m = ms.get(i)?;
        let joins = |a: &sig_core::projection::Message, b: &sig_core::projection::Message| {
            a.author == b.author
                && a.is_outgoing == b.is_outgoing
                && (b.sent_at - a.sent_at).abs() < RUN_GAP_MS
                && text::same_day(a.sent_at, b.sent_at)
        };
        let prev = i.checked_sub(1).map(|j| &ms[j]);
        let next = ms.get(i + 1);
        // an event between two messages breaks their run
        let (before, after) = (self.events_before(i), self.events_before(i + 1));
        let above = before.last().map(|e| e.at).or(prev.map(|p| p.sent_at));
        let new_day = above.is_none_or(|at| !text::same_day(at, m.sent_at));
        let first = new_day || !before.is_empty() || !prev.is_some_and(|p| joins(p, m));
        let last = !after.is_empty() || !next.is_some_and(|n| joins(m, n));
        let name = self.name(&m.author);
        let person = format!("c:{}", m.author);
        let files = self.files.of(m);
        let (body, runs) = text::message(m, !files.is_empty(), self.revealed(m), |aci| self.name(aci));
        let hidden = runs.iter().any(|(_, s)| s & text::SPOILER != 0);
        let spoken = match files.first() {
            Some(f) if body.is_empty() => text::describe(&files::summary(&f.file), ""),
            // what a spoiler covers isn't read out either
            _ if hidden => text::plain(m.body.as_deref().unwrap_or_default(), &m.ranges, |aci| self.name(aci)),
            _ => body.clone(),
        };
        let (poll, view_once, sticker) = (self.poll_card(m), self.view_once_state(m), self.files.sticker(m));
        let story = self.story_quote(m);
        // a reaction to a story is its header alone, read out in its place
        let reacted = story
            .as_ref()
            .filter(|_| matches!(m.kind, MessageKind::StoryReaction { .. }));
        let spoken = reacted.map_or(spoken, |q| q.header.clone());
        // its card, button, picture or story header stands for its words (what it says is still read out)
        let pictured = matches!(sticker, Some(files::Sticker::Picture(_)));
        let (body, runs) = match poll.is_some() || view_once.is_some() || pictured || reacted.is_some() {
            true => (String::new(), vec![]),
            false => (body, runs),
        };
        let time = text::bubble_time(m.sent_at);
        let status = m.is_outgoing.then_some(m.status);
        let said = status.map(|s| format!(", {}", text::status(s))).unwrap_or_default();
        let disappears = m.expires_in > 0;
        let gone = if disappears { ", disappears" } else { "" };
        Some(Row {
            day: new_day.then(|| text::day(m.sent_at, now)),
            outgoing: m.is_outgoing,
            first,
            sender: (group && !m.is_outgoing && first).then(|| (name.clone(), style::avatar_color(&person))),
            gutter: match () {
                _ if !group || m.is_outgoing => Gutter::None,
                _ if last => Gutter::Avatar {
                    id: person,
                    name: name.clone(),
                    picture: self.person_picture(&m.author),
                },
                _ => Gutter::Blank,
            },
            label: format!("{name}: {spoken}. {time}{gone}{said}"),
            text: body,
            files,
            sticker,
            preview: self.preview_card(m),
            story,
            poll,
            view_once,
            runs,
            note: m.deleted,
            edited: m.edited && !m.deleted,
            time,
            status,
            actions: self.row_actions(m, !answer_first(c), now.timestamp_millis()),
            found: self.is_found(&m.key()),
            events: self.event_lines(c, i, now),
            after: match next {
                None => self.event_lines(c, i + 1, now),
                Some(_) => vec![],
            },
            typing: next.is_none().then(|| self.typing_bubble(c)).flatten(),
            disappears,
            backed: c.wallpaper.is_some(),
        })
    }

    fn render_link(&self, url: Option<&str>, p: Palette, cx: &mut Context<Self>) -> Div {
        let failed = url.is_none() && self.error.is_some();
        let code = match url {
            Some(url) => qr::code(url, 280.).map(IntoElement::into_any_element),
            None if failed => Some(icon("triangle-alert", 26., p.secondary).into_any_element()),
            None => Some(Spinner::new().into_any_element()),
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(18.))
            .p(px(40.))
            .child(
                label("link-title", Role::Heading, "Link Hush to your phone")
                    .aria_level(1)
                    .text_size(px(17.))
                    .font_weight(FontWeight::BOLD),
            )
            .child(
                label(
                    "link-how",
                    Role::Label,
                    "On your phone: Settings → Linked devices → Link new device, then scan this code.",
                )
                .max_w(px(360.))
                .text_center()
                .text_color(p.secondary),
            )
            .child(
                label(
                    "link-history",
                    Role::Label,
                    "If your phone offers to transfer your message history, accept it to see your older messages here.",
                )
                .max_w(px(360.))
                .text_center()
                .text_size(px(12.))
                .text_color(p.secondary),
            )
            .children(self.render_restore_note())
            .child(
                div()
                    .id("link-code")
                    .when(url.is_some(), |this| {
                        this.role(Role::Image).aria_label("Linking QR code")
                    })
                    .size(px(280.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(code),
            )
            .when_some(self.error.clone().filter(|_| failed), |this, error| {
                this.child(
                    label("link-error", Role::Alert, error)
                        .max_w(px(360.))
                        .text_center()
                        .text_size(px(12.))
                        .text_color(p.danger),
                )
                .child(
                    Button::new("retry")
                        .primary()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, _, cx| this.retry_link(cx))),
                )
            })
            .child(self.render_restore_button(p, cx))
    }

    fn render_sidebar(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let shown = self.listed();
        let archive = self.in_archive();
        let pinned = self.query.is_empty() && !archive && shown.iter().any(|c| c.pinned_order.is_some());
        let mut list = v_flex()
            .id("chat-list")
            .role(Role::List)
            .aria_label("Chats")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.find.scroll)
            .pb(px(8.))
            .children(self.render_scope(p, cx));
        if !self.query.is_empty() && !shown.is_empty() {
            list = list.child(section("Chats", p));
        }
        // no title while searching one chat: it lists none
        if archive && self.find.scope.is_none() {
            list = list.child(section("Archived", p));
        }
        for (ix, c) in shown.iter().enumerate() {
            let first_unpinned = c.pinned_order.is_none() && ix > 0 && shown[ix - 1].pinned_order.is_some();
            if pinned && ix == 0 {
                list = list.child(section("Pinned", p));
            }
            if pinned && first_unpinned {
                list = list.child(section("Chats", p));
            }
            list = list.child(self.with_chat_menu(self.render_chat_row(ix, c, p, cx), &c.id, cx));
        }
        let list = list
            .children(self.render_archive_row(p, cx))
            .children(self.render_results(p, cx));
        // macOS 26's sidebar: a panel floating in the window, inset from its edges
        v_flex()
            .debug_selector(|| "sidebar".into())
            .w(px(self.layout.sidebar.width))
            .flex_none()
            .m(px(layout::INSET))
            .mr_0()
            .rounded(px(16.))
            .overflow_hidden()
            .bg(p.sidebar)
            .border_1()
            .border_color(p.separator)
            .when(cfg!(target_os = "macos"), |this| {
                this.child(
                    h_flex()
                        .h(px(TOOLBAR - layout::INSET))
                        .flex_none()
                        .pl(px(layout::WINDOW_BUTTONS - layout::INSET))
                        .window_control_area(WindowControlArea::Drag)
                        .child(self.render_sidebar_button(p, cx)),
                )
            })
            .child(
                h_flex()
                    .px(px(10.))
                    .pb(px(8.))
                    .pt(px(8.))
                    .gap(px(6.))
                    .flex_none()
                    .children(archive.then(|| self.render_archive_back(p, cx)))
                    .child(
                        h_flex()
                            .debug_selector(|| "search-field".into())
                            .flex_1()
                            .h(px(30.))
                            .px(px(8.))
                            .gap(px(6.))
                            .rounded(px(8.))
                            .bg(p.fill)
                            // while browsing the messages found, the arrows step through them
                            .capture_action(
                                cx.listener(|this, _: &MoveUp, window, cx| this.step_results(-1, window, cx)),
                            )
                            .capture_action(
                                cx.listener(|this, _: &MoveDown, window, cx| this.step_results(1, window, cx)),
                            )
                            .capture_action(cx.listener(|this, _: &Escape, window, cx| this.escape_search(window, cx)))
                            .child(icon("search", 14., p.secondary))
                            .child(
                                Input::new(&self.search)
                                    .appearance(false)
                                    // its ✕ empties the field, as typing it away does
                                    .cleanable(true)
                                    .aria_label("Search")
                                    .text_size(px(13.))
                                    .flex_1(),
                            ),
                    )
                    .children((!archive).then(|| self.render_new_chat(p, cx)))
                    .children(self.render_stories_button(p, cx).filter(|_| !archive))
                    .child(self.render_settings_button(p, cx)),
            )
            // the stories window, over it, says it there
            .children(
                self.error
                    .clone()
                    .filter(|_| !self.stories.showing())
                    .map(|e| self.render_error(e, p, cx)),
            )
            .child(list)
            .children(self.render_connection(p, cx))
    }

    /// The Mac app's New Chat menu (`SidebarView.swift`).
    fn render_new_chat(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        Button::new("new-chat")
            .ghost()
            .icon(icon("square-pen", 15., p.secondary))
            .accessibility_label("New Chat")
            .tooltip("New chat")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let item = |label: &'static str, kind: fn() -> DialogKind| {
                    let this = this.clone();
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _ = this.update(cx, |app, cx| app.open_dialog(kind(), window, cx));
                    })
                };
                menu.item(item("New Chat by Username…", || DialogKind::Username))
                    .item(item("New Group…", || DialogKind::Group(Default::default())))
                    .item(item("Join Group by Link…", || DialogKind::Join(None)))
            })
    }

    /// The open New Chat dialog over the window (the Mac app's sheets).
    fn render_dialog(&self, d: &Dialog, p: Palette, cx: &mut Context<Self>) -> Div {
        let asked = !d.field.read(cx).value().trim().is_empty();
        let (title, detail) = match &d.kind {
            DialogKind::Username => ("New chat", Some("Enter their username, as it shows in their profile.")),
            DialogKind::Group(_) => ("New group", None),
            DialogKind::Join(_) => ("Join a group", None),
        };
        let primary = match &d.kind {
            DialogKind::Username => "Find",
            DialogKind::Group(_) => "Create",
            DialogKind::Join(None) => "Show Group",
            DialogKind::Join(Some(g)) => match join_step(g, self.chats.iter().any(|c| c.id == g.conversation_id)) {
                JoinStep::Open | JoinStep::List => "Open Chat",
                JoinStep::Join => "Join",
                JoinStep::AskToJoin => "Ask to Join",
            },
        };
        let body = match &d.kind {
            DialogKind::Group(chosen) => d.search.as_ref().map(|search| {
                let no_one = "No one to add yet; members can be added later.";
                self.people(&self.contacts, chosen, search, no_one, Hush::toggle_member, cx)
                    .into_any_element()
            }),
            DialogKind::Join(Some(g)) => {
                let members = match g.member_count {
                    1 => "1 member".to_string(),
                    n => format!("{n} members"),
                };
                let standing = match () {
                    _ if g.member => "You're in this group.",
                    _ if g.requested => "You asked to join: an admin has to let you in.",
                    _ if g.approval => "An admin has to approve you.",
                    _ => "",
                };
                Some(
                    v_flex()
                        .gap(px(4.))
                        .child(
                            label(
                                "group-title",
                                Role::Label,
                                if g.title.is_empty() {
                                    "Unnamed group".into()
                                } else {
                                    g.title.clone()
                                },
                            )
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .when(!g.description.is_empty(), |this| {
                            this.child(
                                label("group-description", Role::Label, g.description.clone())
                                    .text_size(px(12.))
                                    .text_color(p.secondary),
                            )
                        })
                        .child(label("group-members", Role::Label, members).text_size(px(12.)))
                        .when(!standing.is_empty(), |this| {
                            this.child(
                                label("group-standing", Role::Label, standing)
                                    .text_size(px(12.))
                                    .text_color(p.secondary),
                            )
                        })
                        .into_any_element(),
                )
            }
            _ => None,
        };
        modal(
            card(p)
                .id("dialog")
                .role(Role::Dialog)
                .aria_label(title)
                .w(px(380.))
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" {
                        this.close_dialog(cx);
                    }
                }))
                .child(
                    label("dialog-title", Role::Heading, title)
                        .aria_level(1)
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .children(detail.map(|d| {
                    label("dialog-detail", Role::Label, d)
                        .text_size(px(12.))
                        .text_color(p.secondary)
                }))
                .child(field(
                    Input::new(&d.field)
                        .appearance(false)
                        .aria_label(title)
                        .disabled(d.busy)
                        .w_full(),
                    p,
                ))
                .children(body)
                .children(d.problem.clone().map(|why| {
                    label("dialog-problem", Role::Alert, why)
                        .text_size(px(12.))
                        .text_color(p.danger)
                }))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .when(d.busy, |this| this.child(Spinner::new().xsmall()))
                        .child(div().flex_1())
                        .child(
                            Button::new("dialog-cancel")
                                .label("Cancel")
                                .disabled(d.busy)
                                .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                        )
                        .child(
                            Button::new("dialog-primary")
                                .primary()
                                .label(primary)
                                .disabled(d.busy || !asked)
                                .on_click(cx.listener(|this, _, window, cx| this.submit_dialog(window, cx))),
                        ),
                )
                .focus_trap("dialog", &d.focus),
        )
    }

    /// People to tick, with a search over their names (`PeoplePicker`); `no_one` says there's no
    /// one to pick at all.
    pub(super) fn people(
        &self,
        candidates: &[(String, String)],
        chosen: &HashSet<String>,
        search: &Entity<InputState>,
        no_one: &'static str,
        toggle: fn(&mut Hush, String, &mut Context<Hush>),
        cx: &mut Context<Self>,
    ) -> Div {
        let p = style::palette(cx);
        let filter = search.read(cx).value().to_string();
        // shortcut: names only; the Mac app's picker shows each one's picture too, add it when the
        // checkbox takes more than a label
        let people: Vec<_> = matching(candidates, &filter)
            .enumerate()
            .map(|(ix, (aci, name))| {
                let aci = aci.clone();
                let this = cx.entity().downgrade();
                Checkbox::new(("member", ix))
                    .label(name.clone())
                    .checked(chosen.contains(&aci))
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |app, cx| toggle(app, aci.clone(), cx));
                    })
            })
            .collect();
        let list = if people.is_empty() {
            let no_one = if candidates.is_empty() {
                no_one
            } else {
                "No one matches."
            };
            label("no-one", Role::Label, no_one)
                .text_size(px(12.))
                .text_color(p.secondary)
        } else {
            v_flex()
                .id("members")
                .role(Role::List)
                .aria_label("Members")
                .max_h(px(240.))
                .overflow_y_scroll()
                .gap(px(6.))
                .children(people)
        };
        v_flex()
            .gap(px(12.))
            .child(field(
                Input::new(search).appearance(false).aria_label("Search").w_full(),
                p,
            ))
            .child(list)
    }

    fn render_chat_row(&self, ix: usize, c: &Conversation, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let title = text::title(c, self.own_aci.as_deref());
        let selected = self.selected.as_deref() == Some(c.id.as_str());
        let draft = self.listed_draft(&c.id);
        // someone typing comes first (`ChatList.line`)
        let typing = self.is_typing(&c.id);
        let line = match typing {
            true => typing::WORDS.to_string(),
            false => text::preview(c, draft, &self.name(&c.last_message_author), |aci| self.name(aci)),
        };
        // unless the line says what the chat is
        let drafted = draft.is_some() && line.starts_with(text::DRAFT);
        // the system's sidebar: the accent while the window is active, else grey
        let focused = selected && self.window_active;
        let (fg, secondary) = if focused {
            (p.on_accent, p.on_accent.opacity(0.8))
        } else {
            (p.text, p.secondary)
        };
        let unread = c.unread_count > 0 || c.marked_unread;
        let muted = c.mute_until > chrono::Utc::now().timestamp_millis();
        // the last message's, not shown under a draft or while someone types
        let tick = (!drafted && !typing && c.last_message_outgoing && c.last_message_at > 0 && !c.last_message_deleted)
            .then(|| {
                let behind = if focused {
                    p.accent
                } else if selected {
                    p.selection
                } else {
                    p.sidebar
                };
                tick(
                    c.last_message_status,
                    12.,
                    if unread { fg } else { secondary },
                    behind,
                    p,
                )
            });
        let badge = unread.then(|| {
            let (bg, color) = if focused {
                (p.on_accent, p.accent)
            } else {
                (p.accent, p.on_accent)
            };
            match c.unread_count {
                0 => div().size(px(8.)).flex_none().rounded_full().bg(bg),
                n => div()
                    .flex_none()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(bg)
                    .text_color(color)
                    .text_size(px(11.))
                    .font_weight(FontWeight::BOLD)
                    .child(n.to_string()),
            }
        });
        let spoken = match (c.unread_count, unread) {
            (n, true) if n > 0 => format!("{title}, {n} unread. {line}"),
            (_, true) => format!("{title}, unread. {line}"),
            _ => format!("{title}. {line}"),
        };
        // "Draft:" bold and italic, as `SidebarView` draws it
        let mut shown = StyledText::new(line.clone());
        if drafted {
            let marked = HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            };
            shown = shown.with_highlights([(0..text::DRAFT.len(), marked)]);
        }
        // a blocked chat's or a request's picture isn't shown (a stranger chose it)
        let picture = c
            .avatar
            .as_deref()
            .filter(|_| !c.blocked && !c.message_request)
            .and_then(|p| self.picture(p));
        let id = c.id.clone();
        div()
            .id(("chat", ix))
            .role(Role::ListItem)
            .aria_label(spoken)
            .aria_selected(selected)
            .px(px(10.))
            .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)))
            .child(
                h_flex()
                    .h(px(56.))
                    .px(px(8.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .when(selected, |this| this.bg(if focused { p.accent } else { p.selection }))
                    .child(avatar(&c.id, &title, picture, 40.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(fg)
                                            .font_weight(if unread { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                                            .child(title),
                                    )
                                    .when(muted, |this| this.child(icon("bell-off", 10., secondary)))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(12.))
                                            .text_color(secondary)
                                            .child(text::list_time(c.last_message_at, chrono::Local::now())),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .children(tick)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(if unread { fg } else { secondary })
                                            .when(typing, Styled::italic)
                                            .child(shown),
                                    )
                                    .children(badge),
                            ),
                    ),
            )
    }

    pub(super) fn render_error(&self, error: String, p: Palette, cx: &mut Context<Self>) -> Div {
        div().px(px(10.)).pb(px(6.)).flex_none().child(
            h_flex()
                .items_start()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(10.))
                .bg(p.fill)
                .child(icon("triangle-alert", 13., p.warning))
                .child(
                    label("error", Role::Alert, error)
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .line_clamp(3),
                )
                .child(
                    pressable(div().id("error-close"))
                        .role(Role::Button)
                        .aria_label("Dismiss")
                        .cursor_pointer()
                        .child(icon("x", 12., p.secondary))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        })),
                ),
        )
    }

    /// One quiet line at the sidebar's foot; nothing while online.
    fn render_connection(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let line = h_flex()
            .flex_none()
            .gap(px(6.))
            .px(px(16.))
            .py(px(8.))
            .text_size(px(12.))
            .text_color(p.secondary);
        match self.connection {
            ConnectionState::Online | ConnectionState::Unlinked => None,
            ConnectionState::Connecting => Some(line.child(Spinner::new().xsmall()).child(label(
                "connection",
                Role::Status,
                "Connecting…",
            ))),
            ConnectionState::Offline => Some(
                line.child(icon("wifi-off", 12., p.secondary))
                    .child(label("connection", Role::Status, "Offline").flex_1())
                    .child(
                        pressable(div().id("reconnect"))
                            .role(Role::Button)
                            .aria_label("Retry")
                            .cursor_pointer()
                            .text_color(p.accent)
                            .child("Retry")
                            .on_click(cx.listener(|this, _, _, cx| this.reconnect(cx))),
                    ),
            ),
        }
    }

    fn render_chat(&self, p: Palette, window: &Window, cx: &mut Context<Self>) -> Div {
        let open = self
            .selected
            .as_ref()
            .and_then(|id| self.chats.iter().find(|c| &c.id == id));
        let Some(c) = open else {
            let (title, detail) = match (self.chats.is_empty(), &self.connection) {
                (false, _) => ("Select a chat", ""),
                (true, ConnectionState::Online) => (
                    "Connected — no messages yet",
                    "New messages appear here as they arrive.",
                ),
                (true, _) => ("Connecting…", "New messages appear here as they arrive."),
            };
            return v_flex()
                .flex_1()
                .h_full()
                .child(
                    h_flex()
                        .h(px(TOOLBAR))
                        .flex_none()
                        .children(self.render_toolbar_start(p, cx))
                        .child(div().flex_1().h_full().window_control_area(WindowControlArea::Drag)),
                )
                .child(empty_state("messages-square", title, detail, p));
        };
        let (open, now) = (c.clone(), chrono::Local::now());
        let out_fill = style::bubble_fill(c.chat_color.as_ref(), p.bubble_out);
        let title = text::title(c, self.own_aci.as_deref());
        let subtitle = subtitle(c, &self.connection, self.is_typing(&c.id));
        let answer_first = answer_first(c);
        let this = cx.entity().downgrade();
        let mut row_style = StyleRefinement::default();
        row_style.padding.bottom = Some(px(0.).into());
        let act = self.action_cx(window, cx);
        v_flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .bg(p.window)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                // Esc drops the reply or the edit
                if e.keystroke.key == "escape" && this.cancel(window, cx) {
                    cx.stop_propagation();
                }
            }))
            // where the keyboard goes while message text is selected; on no area, so clicks in
            // the chat leave the composer's focus alone
            .child(div().track_focus(self.actions.focus()))
            .child(
                h_flex()
                    .h(px(TOOLBAR))
                    .flex_none()
                    .pr(px(10.))
                    .children(self.render_toolbar_start(p, cx))
                    .child(
                        v_flex()
                            .h_full()
                            .flex_1()
                            .min_w_0()
                            .justify_center()
                            .px(px(16.))
                            .window_control_area(WindowControlArea::Drag)
                            .child(
                                label("chat-title", Role::Heading, title)
                                    .aria_level(2)
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::BOLD)
                                    .truncate(),
                            )
                            .when(!subtitle.is_empty(), |this| {
                                this.child(
                                    label("chat-subtitle", Role::Label, subtitle)
                                        .text_size(px(11.))
                                        .text_color(p.secondary),
                                )
                            }),
                    )
                    .children(self.render_call_button(c, p, cx))
                    .child(self.render_options(c, p, cx)),
            )
            .children(self.render_group_call_banner(c, p, cx))
            .child(
                self.with_paging(
                    MessageScroller::new("timeline", self.timeline.clone(), move |ix, _, cx| {
                        let app = this.upgrade();
                        let row = app.as_ref().and_then(|app| app.read(cx).row(&open, ix, now));
                        // a picture drawn with none decoded (new, or let go past the budget) is decoded
                        if app.is_some_and(|app| app.read(cx).files.wants_pictures()) {
                            let this = this.clone();
                            cx.defer(move |cx| {
                                let _ = this.update(cx, |app, cx| app.decode_pictures(cx));
                            });
                        }
                        match row {
                            Some(row) => render_row(&row, &out_fill, &act, &this, style::palette(cx)),
                            None => div().id(("row", ix)),
                        }
                    })
                    .with_row_style(row_style),
                    p,
                )
                .map(|timeline| options::with_wallpaper(self.with_events(timeline, c, p, cx), c, cx))
                .map(|timeline| self.with_keys(timeline, window, cx)),
            )
            .child(if answer_first {
                self.render_request_bar(c, p, cx)
            } else {
                let composer = self.with_attach(self.render_composer(p, cx), p, cx);
                self.with_compose(self.with_composer_bar(composer, p, cx), p, cx)
            })
            .map(|chat| self.with_drop(chat, !answer_first, p, cx))
    }

    fn render_composer(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let editing = self.actions.editing();
        let empty = !self.shows_send();
        div().flex_none().px(px(14.)).pt(px(8.)).pb(px(12.)).child(
            h_flex()
                .items_end()
                .min_h(px(35.))
                .rounded(px(18.))
                .bg(p.field)
                // with the field's own 10×8 padding: the Mac app's 14×9
                .pl(px(4.))
                .pr(px(if empty { 4. } else { 6. }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py(px(1.))
                        .text_size(px(14.))
                        .child(self.composer_field(p)),
                )
                .when(!empty, |this| {
                    this.child(
                        div()
                            .id("send")
                            .role(Role::Button)
                            .aria_label(if editing { "Save edit" } else { "Send" })
                            .tooltip(move |window, cx| {
                                let key = if cfg!(target_os = "macos") { "↩" } else { "Enter" };
                                let tip = if editing { "Save the edit" } else { "Send" };
                                Tooltip::new(format!("{tip} ({key})")).build(window, cx)
                            })
                            .h(px(35.))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .child(
                                div()
                                    .size(px(24.))
                                    .rounded_full()
                                    .bg(p.accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon("arrow-up", 15., p.on_accent)),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    )
                }),
        )
    }

    /// The history transfer's progress over the chats, with a way out at every stage (the Mac
    /// app's `HistoryView.swift`).
    fn render_history(
        &self,
        (stage, done, total): (HistoryStage, u64, u64),
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let failed = stage == HistoryStage::Failed;
        let title = match stage {
            HistoryStage::Waiting => "Preparing to transfer…",
            HistoryStage::Downloading => "Transferring your messages…",
            HistoryStage::Importing => "Importing your messages…",
            HistoryStage::Failed => "The transfer didn't finish",
            HistoryStage::Done | HistoryStage::NoHistory => "",
        };
        let detail = match stage {
            HistoryStage::Waiting => Some("Keep the app open on your phone.".to_string()),
            HistoryStage::Downloading if total > 0 => Some(format!(
                "{:.0} of {:.0} MB",
                done as f64 / 1_048_576.,
                total as f64 / 1_048_576.
            )),
            HistoryStage::Importing if done > 0 => Some(format!("{done} items")),
            HistoryStage::Failed => Some("Your chats keep working; new messages arrive once you continue.".into()),
            _ => None,
        };
        let progress = match stage {
            HistoryStage::Failed => icon("triangle-alert", 26., p.secondary).into_any_element(),
            HistoryStage::Downloading if total > 0 => div()
                .w(px(220.))
                .h(px(4.))
                .rounded_full()
                .bg(p.fill)
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .bg(p.accent)
                        .w(relative((done as f32 / total as f32).clamp(0., 1.))),
                )
                .into_any_element(),
            _ => Spinner::new().into_any_element(),
        };
        modal(
            v_flex()
                .max_w(px(380.))
                .p(px(28.))
                .gap(px(14.))
                .items_center()
                .rounded(px(12.))
                .bg(p.window)
                .border_1()
                .border_color(p.separator)
                // once it failed, Esc is Continue Without History; before, a stray Esc would give the
                // history up
                .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                    if failed && e.keystroke.key == "escape" {
                        this.cancel_history(cx);
                    }
                }))
                .child(progress)
                .child(label("history-title", Role::Status, title).font_weight(FontWeight::BOLD))
                .children(detail.map(|d| {
                    label("history-detail", Role::Label, d)
                        .text_size(px(12.))
                        .text_color(p.secondary)
                        .text_center()
                }))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            Button::new("history-continue")
                                .label("Continue Without History")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_history(cx))),
                        )
                        .when(failed, |this| {
                            this.child(
                                Button::new("history-retry")
                                    .primary()
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, _, cx| this.retry_history(cx))),
                            )
                        }),
                )
                // the window's root, which has the keys when nothing else does: Tab stays in here
                .focus_trap("history", &self.focus),
        )
    }
}

fn render_row(row: &Row, out_fill: &Background, act: &ActionCx, this: &WeakEntity<Hush>, p: Palette) -> Stateful<Div> {
    let (fill, color, behind) = if row.outgoing {
        (*out_fill, p.on_accent, p.bubble_out)
    } else {
        (p.bubble_in.into(), p.text_in, p.bubble_in)
    };
    // a sticker stands on its own, without a bubble (`MessageRow`): its time is on the timeline
    let lone = matches!(row.sticker, Some(files::Sticker::Picture(_)));
    let (color, behind) = if lone { (p.text, p.window) } else { (color, behind) };
    let meta_color = color.opacity(0.6);
    let meta = h_flex()
        .flex_none()
        .gap(px(3.))
        .pb(px(1.))
        .text_size(px(10.))
        .text_color(meta_color)
        .when(row.edited, |this| this.child("edited"))
        .when(row.disappears, |this| this.child(icon("hourglass", 10., meta_color)))
        .child(row.time.clone())
        .children(row.status.map(|s| match s {
            MessageStatus::Failed if row.actions.items.contains(&actions::Item::Retry) => {
                actions::view::retry(&row.actions, act, p)
            }
            s => tick(s, 10., meta_color, behind, p),
        }));
    let line = h_flex()
        .max_w_full()
        .items_end()
        .gap(px(8.))
        .when(!row.text.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .text_size(px(14.))
                    .when(row.note, |this| this.italic().text_color(color.opacity(0.6)))
                    .child(actions::view::message_text(
                        &row.actions,
                        row.text.clone(),
                        &row.runs,
                        act,
                        p,
                        behind,
                    )),
            )
        })
        .children(polls::card(&row.poll, this, color, behind))
        .children(view_once::bubble(&row.view_once, this, color))
        .children(row.sticker.as_ref().map(|s| files::sticker(s, this, color, behind)))
        .child(if lone { backed(meta, row.backed, p) } else { meta });
    let bubble = v_flex()
        .max_w_full()
        .gap(px(4.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(18.))
        .when(!lone, |this| this.bg(fill))
        .text_color(color)
        .children(actions::view::quote(&row.actions, act, p, behind))
        .children(row.story.as_ref().map(stories::view::quote))
        // files without a caption: the time sits under them on the right (a reaction's, as the
        // Mac's, under its story on the left)
        .when(row.text.is_empty() && row.story.is_none(), |this| this.items_end())
        .children(files::render(&row.files, this, &row.actions, act, color, behind))
        .children(previews::card(&row.preview, this, color))
        .child(line)
        // over the bubble, so its size doesn't change: the system's yellow, as on the Mac
        .when(row.found, |this| {
            this.relative().child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(18.))
                    .border_3()
                    .border_color(rgb(0xffcc00)),
            )
        });
    let gutter = match &row.gutter {
        Gutter::None => None,
        Gutter::Blank => Some(div().size(px(28.)).flex_none()),
        Gutter::Avatar { id, name, picture } => Some(avatar(id, name, picture.clone(), 28.)),
    };
    let selected = actions::view::selected(&row.actions, act);
    v_flex()
        .id(row.actions.id.clone())
        .role(Role::ListItem)
        .aria_label(row.label.clone())
        // read out as the timeline's current message
        .when(selected, |this| {
            this.aria_selected(true)
                .aria_active_descendant()
                .relative()
                .child(actions::view::in_view(act))
                // where the window tests find it (recorded only in debug builds with `snapshot`)
                .debug_selector(|| "selected message".into())
        })
        .w_full()
        .px(px(16.))
        .children(events::render(&row.events, row.backed, this, p))
        .children(row.day.clone().map(|day| day_line(day, row.backed, p)))
        .child(
            h_flex()
                .w_full()
                .items_end()
                .gap(px(8.))
                .pt(px(if row.first { 8. } else { 2. }))
                .map(|this| {
                    if row.outgoing {
                        this.justify_end().pl(px(80.))
                    } else {
                        this.pr(px(80.))
                    }
                })
                .when(selected, |this| {
                    this.relative().child(actions::view::band(row.first, p))
                })
                .children(gutter)
                .child(
                    v_flex()
                        .max_w(px(560.))
                        .min_w_0()
                        .gap(px(2.))
                        .when(row.outgoing, |this| this.items_end())
                        .children(row.sender.clone().map(|(name, color)| {
                            div()
                                .px(px(12.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(backed(div().child(name), row.backed, p))
                        }))
                        .child(actions::view::beside(bubble, &row.actions, row.outgoing, act, p))
                        .children(actions::view::pill(&row.actions, row.outgoing, act, p)),
                )
                .map(|line| actions::view::with_menu(line, &row.actions, act)),
        )
        .children(events::render(&row.after, row.backed, this, p))
        .children(row.typing.clone())
}

/// Under the chat's name: what matters most now, in words ("" for nothing;
/// `ConversationChrome.subtitle`).
pub(super) fn subtitle(c: &Conversation, connection: &ConnectionState, typing: bool) -> String {
    match connection {
        _ if typing => typing::WORDS.to_string(),
        ConnectionState::Offline => "Offline".to_string(),
        ConnectionState::Connecting => "Connecting…".to_string(),
        _ if c.expire_timer > 0 => format!("Disappearing messages: {}", text::duration(c.expire_timer)),
        _ => match (&c.kind, &c.username) {
            (ConversationKind::Direct, Some(u)) if !c.title.is_empty() => format!("@{u}"),
            _ => String::new(),
        },
    }
}

/// A day separator in the timeline ("Today").
pub(super) fn day_line(day: String, wallpaper: bool, p: Palette) -> Div {
    div()
        .w_full()
        .pt(px(18.))
        .pb(px(2.))
        .flex()
        .justify_center()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.secondary)
        .child(backed(div().child(day), wallpaper, p))
}

/// Message requests, invitations, join requests and blocked chats are answered before anything is
/// written in them: they have no composer.
pub(super) fn answer_first(c: &Conversation) -> bool {
    c.message_request || c.group_invitation || c.group_join_requested || c.blocked
}

/// A person's or chat's picture, or their initials on their colour. Pictures are decoded for at
/// most 64pt (`files::AVATAR_PIXELS`): a larger `size` must raise it.
pub(super) fn avatar(id: &str, name: &str, picture: Option<Arc<RenderImage>>, size: f32) -> Div {
    let base = style::avatar_color(id);
    let top = Hsla {
        l: (base.l + 0.08).min(1.),
        ..base
    };
    let circle = div()
        .size(px(size))
        .flex_none()
        .rounded_full()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center();
    match picture {
        // rounded itself: the circle's `overflow_hidden` clips to its square
        Some(image) => circle.child(img(image).size_full().rounded_full().object_fit(ObjectFit::Cover)),
        None => circle
            .bg(linear_gradient(
                180.,
                linear_color_stop(top, 0.),
                linear_color_stop(base, 1.),
            ))
            .text_color(white())
            .text_size(px(size * 0.38))
            .font_weight(FontWeight::SEMIBOLD)
            .child(style::initials(name)),
    }
}

/// Delivery as the Mac app draws it: a clock, a check, a check in a circle, a filled circle
/// (its check cut out of `behind`, the colour it sits on).
fn tick(status: MessageStatus, size: f32, color: Hsla, behind: Hsla, p: Palette) -> AnyElement {
    match status {
        MessageStatus::Pending => icon("clock", size, color).into_any_element(),
        MessageStatus::Sent => icon("check", size, color).into_any_element(),
        MessageStatus::Delivered => icon("circle-check", size, color).into_any_element(),
        MessageStatus::Read => div()
            .size(px(size))
            .rounded_full()
            .bg(color)
            .flex()
            .items_center()
            .justify_center()
            .child(icon("check", size * 0.7, behind))
            .into_any_element(),
        MessageStatus::Failed => h_flex()
            .gap(px(3.))
            .text_color(p.warning)
            .child(icon("triangle-alert", size, p.warning))
            .child("Not sent")
            .into_any_element(),
    }
}

pub(super) fn icon(name: &str, size: f32, color: Hsla) -> Icon {
    Icon::empty()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .size(px(size))
        .text_color(color)
}

/// A dialog over the window: the chats behind don't take clicks while it's open.
pub(super) fn modal(dialog: impl IntoElement) -> Div {
    div()
        .absolute()
        .inset_0()
        .occlude()
        .bg(black().opacity(0.35))
        .flex()
        .items_center()
        .justify_center()
        .child(dialog)
}

/// A dialog's card, as the Mac app's sheets.
pub(super) fn card(p: Palette) -> Div {
    v_flex()
        .p(px(20.))
        .gap(px(12.))
        .rounded(px(12.))
        .bg(p.window)
        .border_1()
        .border_color(p.separator)
}

/// A dialog's text field, in its box.
pub(super) fn field(input: Input, p: Palette) -> Div {
    div()
        .h(px(28.))
        .px(px(8.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .bg(p.field)
        .border_1()
        .border_color(p.separator)
        .child(input)
}

pub(super) fn section(title: &'static str, p: Palette) -> Div {
    div()
        .px(px(20.))
        .pt(px(10.))
        .pb(px(4.))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.secondary)
        .child(title)
}

pub(super) fn empty_state(symbol: &str, title: &'static str, detail: impl Into<SharedString>, p: Palette) -> Div {
    let detail = detail.into();
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .p(px(40.))
        .child(icon(symbol, 44., p.secondary))
        .child(
            label("empty-title", Role::Heading, title)
                .aria_level(1)
                .text_size(px(17.))
                .font_weight(FontWeight::BOLD),
        )
        .when(!detail.is_empty(), |this| {
            this.child(
                label("empty-detail", Role::Label, detail)
                    .max_w(px(360.))
                    .text_center()
                    .text_color(p.secondary),
            )
        })
}

/// Text that assistive technology reads too: GPUI shows it only elements with an id and a role;
/// the label is what it reads.
pub(super) fn label(id: impl Into<ElementId>, role: Role, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    div().id(id).role(role).aria_label(text.clone()).child(text)
}

/// One of Hush's own small controls (with an id, a role and a label), kept to the keys as
/// gpui-component's buttons are: Tab reaches it, Return or Space presses it (GPUI clicks a focused
/// element as either is let go), it has the theme's focus ring while it has the keys, and a click
/// leaves the keys where they were.
pub(super) fn pressable(control: Stateful<Div>) -> Pressable {
    Pressable(control)
}

#[derive(IntoElement)]
pub(super) struct Pressable(Stateful<Div>);

// built on as the div it wraps (a click, a context menu, a popover's trigger); its focus handle, tab
// order and, while it has the keys, debug selector are its own
impl InteractiveElement for Pressable {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}

impl StatefulInteractiveElement for Pressable {}

impl ParentElement for Pressable {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.0.extend(elements)
    }
}

impl Styled for Pressable {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}

impl RenderOnce for Pressable {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = Element::id(&self.0).expect("a control has an id");
        let focus = window
            .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let focused = focus.is_focused(window);
        self.0
            .track_focus(&focus)
            // any button: a right-click's menu would hand the keys back to the control, not where they were
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .when(focused, |this| {
                // the window tests find what has the keys by this
                this.focus_ring_style(window, cx)
                    .debug_selector(|| format!("focused {id}"))
            })
    }
}

impl Render for Hush {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.files.new_frame();
        self.drawn_at = cx.background_executor().now();
        let p = style::palette(cx);
        let screen = match &self.screen {
            Screen::Opening => div().size_full().flex().items_center().justify_center().child(
                div()
                    .id("opening")
                    .role(Role::ProgressIndicator)
                    .aria_label("Opening")
                    .child(Spinner::new()),
            ),
            Screen::Link { url } => self.render_link(url.clone().as_deref(), p, cx),
            Screen::Chats => h_flex()
                .size_full()
                .items_stretch()
                // from the chats' own left edge: a window with client-side decorations has its
                // frame (shadow and border) before it
                .on_drag_move(cx.listener(|this, e: &DragMoveEvent<SidebarEdge>, _, cx| {
                    this.resize_sidebar(e.event.position.x - e.bounds.left(), cx)
                }))
                .when(!self.layout.sidebar.hidden, |row| {
                    row.child(self.render_sidebar(p, cx)).child(layout::sidebar_edge())
                })
                .child(self.render_chat(p, window, cx)),
            Screen::Unlinked => self.render_unlinked(p, cx),
            Screen::Failed(e) => {
                v_flex()
                    .size_full()
                    .child(empty_state("octagon-alert", "Hush couldn't start", e.clone(), p))
            }
        };
        // Settings' gear where there's no chat list to have it
        let gear = matches!(self.screen, Screen::Link { .. } | Screen::Unlinked | Screen::Failed(_)).then(|| {
            div()
                .absolute()
                .top(px(12.))
                .right(px(12.))
                .child(self.render_settings_button(p, cx))
        });
        let history = match self.screen {
            Screen::Chats => self.history.map(|h| self.render_history(h, p, cx)),
            _ => None,
        };
        let dialog = match self.screen {
            Screen::Chats => self.dialog.as_ref().map(|d| self.render_dialog(d, p, cx)),
            _ => None,
        };
        let group = match self.screen {
            Screen::Chats => self.render_group_info(p, cx),
            _ => vec![],
        };
        let root = div()
            .relative()
            .size_full()
            .bg(p.window)
            .text_color(p.text)
            .text_size(px(13.))
            // on no area, so clicks leave the focus where it is; the history transfer's screen
            // holds it while it shows
            .when(history.is_none(), |root| root.child(div().track_focus(&self.focus)));
        let title_bar = self.render_title_bar(p, window, cx);
        let root = self
            .menu_actions(root, cx)
            .child(screen)
            // on the chats, under every dialog and window
            .children(self.render_call(p, cx))
            .children(gear)
            .children(history)
            .children(dialog)
            .children(group)
            .children(self.render_safety_number(p, cx))
            .children(self.render_stories(p, cx))
            .children(self.render_view_once(p, cx))
            .children(self.render_settings(p, cx))
            // Back Up opens from Settings: over it
            .children(self.render_backup(p, cx))
            .children(self.render_sheets(p, cx));
        // the dialogs cover what's under the title bar, not the bar, as with the system's
        v_flex().size_full().children(title_bar).child(root.flex_1().min_h_0())
    }
}

/// The window's layers in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
pub(in crate::app) mod window_tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use gpui_kit::{
        gpui, AppContext as _, Entity, KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext,
        WindowOptions,
    };
    use sig_core::{CoreEvent, HistoryStage};

    use super::super::{now_ms, to_next_minute, Hush};
    use crate::Demo;

    /// `screen` in a real (headless) window, with the app's shortcuts.
    pub(in crate::app) fn open(screen: Demo, cx: &mut TestAppContext) -> (VisualTestContext, Entity<Hush>) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(screen, window, cx))
            })
            .expect("the window opens")
        });
        let cx = VisualTestContext::from_window(window, cx);
        cx.run_until_parked();
        (cx, hush)
    }

    /// Tab until the control with id `control` has the keys (its ring is drawn), or fails.
    pub(in crate::app) fn tab_to(cx: &mut VisualTestContext, control: &str) {
        let focused: &'static str = format!("focused {control}").leak();
        for _ in 0..200 {
            cx.simulate_keystrokes("tab");
            if cx.debug_bounds(focused).is_some() {
                return;
            }
        }
        panic!("Tab never reaches {control}");
    }

    /// `key` pressed and let go: a focused control is pressed as Return or Space is let go.
    pub(in crate::app) fn press(cx: &mut VisualTestContext, key: &'static str) {
        cx.simulate_keystrokes(key);
        let keystroke = Keystroke::parse(key).unwrap();
        cx.simulate_event(KeyUpEvent { keystroke });
        cx.run_until_parked();
    }

    /// How long a test waits for an answer from the core's own threads: enough for the slowest, a
    /// backup's key derivation (Argon2, seconds in a debug build), on a very busy machine, so only
    /// a hang waits it out.
    const ANSWER_WITHIN: Duration = Duration::from_secs(60);

    /// Runs the window's tasks until `done`, as the core answers from its own threads; fails with
    /// `what` after `ANSWER_WITHIN`, at the line that waited.
    #[track_caller]
    pub(in crate::app) fn until(
        what: &str,
        cx: &mut TestAppContext,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let by = Instant::now() + ANSWER_WITHIN;
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < by, "{what}: not in {ANSWER_WITHIN:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// What the app says, once the core answers from its own threads; taken, so the next `said`
    /// waits for a new one.
    #[track_caller]
    pub(in crate::app) fn said(hush: &Entity<Hush>, cx: &mut TestAppContext) -> String {
        let mut error = None;
        until("nothing was said", cx, |cx| {
            error = hush.update(cx, |app, _| app.error.take());
            error.is_some()
        });
        error.unwrap()
    }

    #[gpui::test]
    fn the_error_banners_close_is_pressed_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        hush.update(&mut cx, |app, cx| {
            app.error = Some("Couldn't send".into());
            cx.notify();
        });
        tab_to(&mut cx, "error-close");
        press(&mut cx, "enter");
        assert_eq!(hush.read_with(&cx, |app, _| app.error.clone()), None);
    }

    /// The core's events, kept to look at.
    struct Kept(Arc<Mutex<Vec<CoreEvent>>>);

    impl sig_core::EventListener for Kept {
        fn on_event(&self, event: CoreEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[gpui::test]
    fn esc_continues_without_the_history_only_once_the_transfer_failed(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        let data = std::env::temp_dir().join(format!("hush-desktop-history-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let events = Arc::new(Mutex::new(vec![]));
        let client = sig_core::Client::open(
            data.to_str().unwrap().into(),
            "ab".repeat(32),
            Arc::new(Kept(events.clone())),
        )
        .unwrap();
        hush.update(&mut cx, |app, _| app.client = Some(client));
        cx.executor().allow_parking();
        let ended = || {
            let events = events.lock().unwrap();
            events.iter().any(|e| {
                matches!(
                    e,
                    CoreEvent::HistoryProgress {
                        stage: HistoryStage::NoHistory,
                        ..
                    }
                )
            })
        };
        // Esc, then 2 s, ample for an idle core: on a busy machine the checks that it keeps the
        // transfer catch less, and the last one waits with `until`, so none fails wrongly
        let esc_at = |stage, cx: &mut VisualTestContext| {
            hush.update(cx, |app, cx| {
                app.history = Some((stage, 0, 0));
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("escape");
            for _ in 0..200 {
                if ended() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // while it waits for the phone or runs, Esc keeps it
        for stage in [HistoryStage::Waiting, HistoryStage::Downloading] {
            esc_at(stage, &mut cx);
            assert!(!ended(), "{stage:?}: the core wasn't asked to end it");
        }
        // failed: Esc is Continue Without History, as the button there
        esc_at(HistoryStage::Failed, &mut cx);
        until("the core was asked to end the transfer", &mut cx, |_| ended());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[gpui::test]
    fn the_history_transfer_takes_the_clicks_meant_for_the_chats_under_it(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        let transfer = |cx: &mut VisualTestContext, on: bool| {
            hush.update(cx, |app, cx| {
                app.history = on.then_some((HistoryStage::Waiting, 0, 0));
                cx.notify();
            });
            cx.run_until_parked();
        };
        let open = |cx: &mut VisualTestContext| hush.read_with(cx, |app, _| app.selected.clone());
        let ana = crate::ana_row();
        transfer(&mut cx, true);
        cx.simulate_click(ana, Modifiers::none());
        assert_eq!(open(&mut cx).as_deref(), Some("g:01"));
        // the transfer over: the same click opens Ana's chat
        transfer(&mut cx, false);
        cx.simulate_click(ana, Modifiers::none());
        assert_eq!(open(&mut cx), Some(format!("c:{}", crate::demo::ANA)));
    }

    #[gpui::test]
    fn an_idle_window_draws_its_times_again_as_each_minute_starts(cx: &mut TestAppContext) {
        let hush = cx.update(|cx| {
            gpui_kit::init(cx);
            let opened = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            });
            opened.expect("the window opens").1
        });
        cx.run_until_parked();
        let drawn = Rc::new(Cell::new(0));
        let _watch = cx.update(|cx| {
            let drawn = drawn.clone();
            cx.observe(&hush, move |_, _| drawn.set(drawn.get() + 1))
        });
        // the test's clock, which the window goes by
        let first = to_next_minute(now_ms(&cx.executor()));
        let after = |wait: Duration| {
            cx.executor().advance_clock(wait);
            cx.run_until_parked();
            drawn.get()
        };
        let ms = Duration::from_millis(1);
        assert_eq!(after(first - ms), 0, "not before the minute starts");
        assert_eq!(after(ms), 1, "as it starts");
        assert_eq!(after(Duration::from_secs(60) - ms), 1, "once a minute");
        assert_eq!(after(ms), 2, "as the next starts");
    }
}
