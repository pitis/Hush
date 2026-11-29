//! What a message's actions draw (the Mac app's `MessageRow` and `ComposerView` sizes): the
//! buttons beside a bubble on hover, its menu, its quote, its reactions, the reply or edit bar
//! above the composer, message text that can be selected, and the timeline's keys: the message
//! selected from them, its band and its menu.

use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui_kit::base::{TextSelection, TextSelectionHandle, TextSelectionRegistration, TextSelectionRun, POPUP_PRIORITY};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, MoveUp};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::{Popover, PopoverState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, Selectable as SelectableTrigger};
use gpui_kit::prelude::*;
use gpui_kit::*;
use sig_core::projection::Message;

use super::{Item, Key, RowActions, Shown, QUICK_REACTIONS};
use crate::app::view::{icon, pressable};
use crate::app::{previews, Hush};
use crate::style::Palette;
use crate::text::{BOLD, ITALIC, LINK, MENTION, MONOSPACE, SPOILER, STRIKETHROUGH};

/// The row the pointer is over: its buttons show.
const GROUP: &str = "message";

/// What a row's actions act on.
#[derive(Clone)]
pub(in crate::app) struct ActionCx {
    app: WeakEntity<Hush>,
    focus: FocusHandle,
    /// The font monospace text is in.
    pub mono: SharedString,
    /// The reaction picker's field that "+" focuses.
    other: Entity<InputState>,
    /// The message ↑↓ selected, while the timeline (or its menu) has the keys.
    selected: Option<Key>,
    /// Its menu, opened from the keys.
    menu: Option<Entity<PopupMenu>>,
    shown: Rc<Shown>,
}

impl Hush {
    pub(in crate::app) fn action_cx(&self, window: &Window, cx: &Context<Self>) -> ActionCx {
        let a = &self.actions;
        let keys = a.timeline.is_focused(window) || a.menu.is_some();
        ActionCx {
            app: cx.weak_entity(),
            focus: a.focus().clone(),
            mono: cx.theme().mono_font_family.clone(),
            other: a.other.clone(),
            selected: a.selected.clone().filter(|_| keys),
            menu: a.menu.as_ref().map(|(menu, _)| menu.clone()),
            shown: a.shown.clone(),
        }
    }

    /// The timeline as a Tab stop of its own, with a message selected while it has the keys: ↑↓
    /// move the selection, Return (off macOS the menu key or ⇧F10 too) opens its menu, Esc gives the
    /// keys back to the composer.
    pub(in crate::app) fn with_keys(&self, timeline: Div, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let focus = self.actions.timeline();
        let (shown, app) = (self.actions.shown.clone(), cx.weak_entity());
        timeline
            .id("messages")
            .role(Role::List)
            .aria_label("Messages")
            // an empty chat has nothing to select
            .when(!self.messages.is_empty(), |this| this.track_focus(focus))
            // a click leaves the keys where they were, as on a pressable
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .on_key_down(cx.listener(|app, e: &KeyDownEvent, window, cx| {
                // not while a control in a message has them (a pill's Return is its own)
                if app.actions.timeline().is_focused(window) && app.timeline_key(&e.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            // where the window tests find it (recorded only in debug builds with `snapshot`)
            .when(focus.is_focused(window), |this| {
                this.debug_selector(|| "focused messages".into())
            })
            // after the rows: whether the selected one was drawn, and a selection its row didn't
            // bring into view goes to the top
            .child(
                canvas(
                    move |_, _, cx| {
                        shown.drawn.set(shown.drawing.replace(false));
                        if shown.reveal.replace(false) {
                            cx.defer(move |cx| {
                                let _ = app.update(cx, |app, cx| app.scroll_to_selected(cx));
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute(),
            )
    }

    /// The composer, under the reply or the edit (with ✕, or Esc, to drop it); ↑ in its empty
    /// field edits our last message, as in Desktop.
    pub(in crate::app) fn with_composer_bar(&self, composer: Div, p: Palette, cx: &mut Context<Self>) -> Div {
        let bar = self.composer_bar().map(|(symbol, title, detail, close)| {
            h_flex()
                .gap(px(8.))
                .p(px(8.))
                .px(px(12.))
                .rounded(px(16.))
                .bg(p.field)
                .child(div().w(px(18.)).flex_none().child(icon(symbol, 14., p.secondary)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.secondary)
                                .truncate()
                                .child(detail),
                        ),
                )
                .child(
                    pressable(div().id("composer-bar-close"))
                        .role(Role::Button)
                        .aria_label(close)
                        .cursor_pointer()
                        .child(icon("circle-x", 14., p.secondary))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel(window, cx);
                        })),
                )
        });
        v_flex()
            .flex_none()
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if this.edit_last(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .children(bar.map(|bar| div().px(px(14.)).pt(px(8.)).child(bar)))
            .children(self.render_tray(p, cx))
            .child(composer)
    }
}

/// A click that calls `f` with the row's message, as it is then.
fn on(
    act: &ActionCx,
    row: &Rc<RowActions>,
    f: impl Fn(&mut Hush, &Message, &mut Window, &mut Context<Hush>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let (app, k) = (act.app.clone(), row.key.clone());
    move |_, window, cx| {
        let _ = app.update(cx, |app, cx| {
            if let Some(m) = app.message(&k) {
                f(app, &m, window, cx);
            }
        });
    }
}

fn symbol(name: &str) -> Icon {
    Icon::empty().path(SharedString::from(format!("icons/{name}.svg")))
}

/// The message's menu: its right-click menu, the … button's, and the end of a file's (after `menu`'s
/// items).
pub(in crate::app) fn build_menu(
    mut menu: PopupMenu,
    row: &Rc<RowActions>,
    act: &ActionCx,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for item in &row.items {
        menu = match item {
            Item::React => {
                let (row, act) = (row.clone(), act.clone());
                menu.submenu_with_icon(
                    Some(symbol("face-slightly-smiling")),
                    "React",
                    window,
                    cx,
                    move |mut menu, _, _| {
                        for emoji in QUICK_REACTIONS {
                            let label = match row.mine.as_deref() == Some(emoji) {
                                true => format!("{emoji} ✓"),
                                false => emoji.into(),
                            };
                            let react = on(&act, &row, move |app, m, _, cx| app.react(m, emoji, cx));
                            menu = menu.item(PopupMenuItem::new(label).on_click(react));
                        }
                        menu
                    },
                )
            }
            Item::Reply => menu.item(PopupMenuItem::new("Reply").icon(symbol("reply")).on_click(on(
                act,
                row,
                Hush::reply,
            ))),
            Item::Edit => menu.item(PopupMenuItem::new("Edit").icon(symbol("pencil")).on_click(on(
                act,
                row,
                Hush::start_editing,
            ))),
            Item::Copy => menu.item(PopupMenuItem::new("Copy").icon(symbol("copy")).on_click(on(
                act,
                row,
                |app, m, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(app.copy_text(m))),
            ))),
            Item::Retry => menu.item(PopupMenuItem::new("Retry").icon(symbol("rotate-cw")).on_click(on(
                act,
                row,
                |app, m, _, cx| app.retry(m, cx),
            ))),
            Item::Delete => menu.separator().item(
                PopupMenuItem::new("Delete for Everyone…")
                    .icon(symbol("trash"))
                    .on_click(on(act, row, Hush::confirm_delete)),
            ),
        };
    }
    menu
}

/// Whether the row is the message ↑↓ selected, while the timeline (or its menu) has the keys.
pub(in crate::app) fn selected(row: &RowActions, act: &ActionCx) -> bool {
    act.selected.as_ref() == Some(&row.key)
}

/// In the selected row: it tells the timeline it was drawn, and once ↑↓ moved there, drawn partly
/// below the view, the timeline scrolls to show it, and a pixel of the next, so the next ↓ finds
/// that one drawn. Above the view, or not drawn, `with_keys` takes it to the top.
pub(in crate::app) fn in_view(act: &ActionCx) -> impl IntoElement {
    let shown = act.shown.clone();
    canvas(
        move |bounds, window, _| {
            shown.drawing.set(true);
            let view = window.content_mask().bounds;
            if !shown.reveal.get() || bounds.top() < view.top() {
                return;
            }
            shown.reveal.set(false);
            if bounds.bottom() > view.bottom() {
                let below = bounds.bottom_right() + point(px(0.), px(1.));
                window.request_autoscroll(Bounds::from_corners(bounds.origin, below));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Behind the selected message's line, 2 above and below it (the first of a run keeps 8 above, so
/// it starts 6 in) and 8 past its sides, with 8 corners: the accent at 20%.
pub(in crate::app) fn band(first: bool, p: Palette) -> Div {
    div()
        .absolute()
        .top(px(if first { 6. } else { 0. }))
        .bottom(px(-2.))
        .left(px(-8.))
        .right(px(-8.))
        .rounded(px(8.))
        .bg(p.accent.opacity(0.2))
}

/// The message's menu opened from the keys: 4 under its bubble, from the bubble's outer edge (right
/// for ours, left for theirs), kept in the window.
fn keys_menu(menu: Entity<PopupMenu>, outgoing: bool) -> Div {
    let corner = if outgoing { Anchor::TopRight } else { Anchor::TopLeft };
    // where a window test finds it (recorded only in debug builds with `snapshot`)
    let menu = div().debug_selector(|| "message menu".into()).child(menu);
    let menu = anchored().anchor(corner).snap_to_window_with_margin(px(8.)).child(menu);
    div()
        .absolute()
        .top(relative(1.))
        .mt(px(4.))
        .map(|this| if outgoing { this.right_0() } else { this.left_0() })
        .child(deferred(menu).with_priority(POPUP_PRIORITY))
}

/// A message's line: the pointer over it shows its buttons, a right-click its menu (the whole
/// line, gaps included).
pub(in crate::app) fn with_menu(line: Div, row: &Rc<RowActions>, act: &ActionCx) -> AnyElement {
    let line = line.group(GROUP);
    if row.items.is_empty() {
        return line.into_any_element();
    }
    let (row, act) = (row.clone(), act.clone());
    line.context_menu(move |menu, window, cx| build_menu(menu, &row, &act, window, cx))
        .into_any_element()
}

/// A hover button, as the Mac app's: a circle behind it under the pointer.
fn row_button(id: &'static str, name: &str, label: &'static str, p: Palette) -> Button {
    Button::new(id)
        .ghost()
        .icon(icon(name, 15., p.secondary))
        .accessibility_label(label)
        .size(px(26.))
        .rounded_full()
}

/// The bubble, with the menu, Reply and React (where its menu has them) beside it on hover (React
/// nearest the bubble), in the room the row keeps beside it, so they don't narrow it; and, opened
/// from the keys, its menu under it.
pub(in crate::app) fn beside(bubble: Div, row: &Rc<RowActions>, outgoing: bool, act: &ActionCx, p: Palette) -> Div {
    let opened = act.menu.clone().filter(|_| selected(row, act));
    let wrap = div()
        .relative()
        .max_w_full()
        .child(bubble)
        .children(opened.map(|menu| keys_menu(menu, outgoing)));
    if row.deleted {
        return wrap;
    }
    // as the menu: none where there is no composer
    let react = row.items.contains(&Item::React).then(|| {
        let (app, k, act) = (act.app.clone(), row.key.clone(), act.clone());
        let row = row.clone();
        // controlled: a picker whose row scrolled away and back shows again, as `picking` says
        Popover::new("react")
            .anchor(if outgoing {
                Anchor::BottomRight
            } else {
                Anchor::BottomLeft
            })
            .trigger(row_button("react-button", "face-slightly-smiling", "React", p))
            .open(row.picking)
            .on_open_change(move |open, _, cx| {
                let _ = app.update(cx, |app, cx| app.set_picking(&k, *open, cx));
            })
            .content(move |_, _, cx| picker(&row, &act, cx.entity(), p))
    });
    let reply = row
        .items
        .contains(&Item::Reply)
        .then(|| row_button("reply-button", "reply", "Reply", p).on_click(on(act, row, Hush::reply)));
    let more = {
        let (row, act) = (row.clone(), act.clone());
        row_button("more-button", "ellipsis", "More", p)
            .dropdown_menu(move |menu, window, cx| build_menu(menu, &row, &act, window, cx))
    };
    let buttons = h_flex()
        .absolute()
        .top_0()
        .bottom_0()
        .items_center()
        .invisible()
        .group_hover(GROUP, |s| s.visible())
        .when(row.picking, |this| this.visible());
    let buttons = match outgoing {
        true => buttons
            .right(relative(1.))
            .pr(px(2.))
            .child(more)
            .children(reply)
            .children(react),
        false => buttons
            .left(relative(1.))
            .pl(px(2.))
            .children(react)
            .children(reply)
            .child(more),
    };
    wrap.child(buttons)
}

/// Signal's reactions; ours is marked, and choosing it again takes it back. "+" takes any other
/// emoji, into the field beside it.
fn picker(row: &Rc<RowActions>, act: &ActionCx, popover: Entity<PopoverState>, p: Palette) -> Div {
    let app = act.app.clone();
    let more = pressable(div().id("more-reactions"))
        .role(Role::Button)
        .aria_label("More reactions")
        .p(px(4.))
        .rounded_full()
        .cursor_pointer()
        .child(icon("circle-plus", 20., p.secondary))
        .on_click(move |_, window, cx| {
            let _ = app.update(cx, |app, cx| app.more_reactions(window, cx));
        });
    let other = Input::new(&act.other).appearance(false).aria_label("Reaction");
    // macOS: the palette shows, the field only takes its pick (`ReactionPicker`'s)
    let other = match cfg!(target_os = "macos") {
        true => div().w(px(1.)).overflow_hidden().opacity(0.).child(other),
        false => div().w(px(110.)).child(other),
    };
    h_flex()
        .gap(px(4.))
        .children(QUICK_REACTIONS.into_iter().enumerate().map(|(i, emoji)| {
            let ours = row.mine.as_deref() == Some(emoji);
            let react = on(act, row, move |app, m, _, cx| app.react(m, emoji, cx));
            let popover = popover.clone();
            pressable(div().id(("reaction", i)))
                .role(Role::Button)
                .aria_label(if ours {
                    format!("{emoji}, yours: remove")
                } else {
                    emoji.into()
                })
                .p(px(4.))
                .rounded_full()
                .cursor_pointer()
                .text_size(px(22.))
                .when(ours, |this| this.bg(p.bubble_out.opacity(0.5)))
                .child(emoji)
                .on_click(move |e, window, cx| {
                    react(e, window, cx);
                    popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                })
        }))
        .child(more)
        .child(other)
}

/// What a reply answers, above the bubble's text, under a small header; its spoilers stay hidden.
/// `behind`: the bubble's colour.
pub(in crate::app) fn quote(row: &RowActions, act: &ActionCx, p: Palette, behind: Hsla) -> Option<Div> {
    let (header, text, runs) = row.quote.clone()?;
    Some(quote_box(header, Some(covered(text, &runs, act, p, behind))))
}

/// A quote's box (a reply's, a story's): its header, and under it what it quotes, if anything, in
/// two lines at most (`MessageRow.quoteBox`).
pub(in crate::app) fn quote_box(header: impl Into<SharedString>, quoted: Option<impl IntoElement>) -> Div {
    v_flex()
        .w_full()
        .gap(px(1.))
        .p(px(8.))
        .rounded(px(10.))
        .bg(black().opacity(0.18))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(header.into()),
        )
        .children(quoted.map(|q| div().text_size(px(12.)).line_clamp(2).child(q)))
}

/// A message's text in its styles (`behind`: the bubble's colour): selectable, or while it hides
/// a spoiler, a click shows it (as Desktop; there is nothing to select until then, so the hidden
/// words can't be copied).
pub(in crate::app) fn message_text(
    row: &Rc<RowActions>,
    text: String,
    runs: &[(Range<usize>, u8)],
    act: &ActionCx,
    p: Palette,
    behind: Hsla,
) -> AnyElement {
    if runs.iter().any(|(_, s)| s & SPOILER != 0) {
        return pressable(div().id("text"))
            .role(Role::Button)
            .aria_label("Reveal spoiler")
            .cursor_pointer()
            .tooltip(|window, cx| Tooltip::new("Click to reveal").build(window, cx))
            .on_click(on(act, row, |app, m, _, cx| app.reveal(m, cx)))
            .child(covered(text, runs, act, p, behind))
            .into_any_element();
    }
    // a group's invite link shows the group (`AppStore.handleLink`); other links stay text.
    // shortcut: a covered message's links (above) and a quote's don't open; the Mac's do, outside a
    // hidden spoiler. Mark them in `covered` and `quote` if they're wanted.
    let links = previews::group_links(&text);
    let linked = (!links.is_empty()).then(|| previews::linked(text.len(), runs, &links));
    let runs = linked.as_deref().unwrap_or(runs);
    let app = act.app.clone();
    Selectable::new("text", text.clone(), act)
        .with_highlights(highlights(runs, HighlightStyle::default(), p.accent))
        .with_font_family_overrides(fonts(runs, &act.mono))
        .with_links(links, move |link, window, cx| {
            let _ = app.update(cx, |app, cx| app.open_group_link(link, window, cx));
        })
        .into_any_element()
}

/// `text` in its styles, its hidden spoilers under blocks of the text's colour, half over the
/// bubble's (`behind`), as the Mac app's: opaque, as emoji don't take a text colour.
fn covered(text: String, runs: &[(Range<usize>, u8)], act: &ActionCx, p: Palette, behind: Hsla) -> Div {
    let text = styled(text, runs, HighlightStyle::default(), p.accent, &act.mono);
    let layout = text.layout().clone();
    let hidden: Vec<Range<usize>> = runs
        .iter()
        .filter(|(_, s)| s & SPOILER != 0)
        .map(|(r, _)| r.clone())
        .collect();
    let cover = behind.blend(p.text.opacity(0.45));
    let blocks = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            // a clamped quote's hidden lines stay inside it
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                for r in &hidden {
                    let (Some(start), Some(end)) =
                        (layout.position_for_index(r.start), layout.position_for_index(r.end))
                    else {
                        continue;
                    };
                    for quad in selection_quads(start, end, layout.bounds(), layout.line_height()) {
                        window.paint_quad(fill(quad, cover));
                    }
                }
            });
        },
    );
    div().relative().child(text).child(blocks.absolute().inset_0())
}

/// `text` drawn in its styles (`text::styled`'s runs): a spoiler as `spoiler`, a mention in the
/// composer in `mention`'s colour, monospace in `mono`.
pub(in crate::app) fn styled(
    text: impl Into<SharedString>,
    runs: &[(Range<usize>, u8)],
    spoiler: HighlightStyle,
    mention: Hsla,
    mono: &SharedString,
) -> StyledText {
    StyledText::new(text)
        .with_highlights(highlights(runs, spoiler, mention))
        .with_font_family_overrides(fonts(runs, mono))
}

fn highlights(
    runs: &[(Range<usize>, u8)],
    spoiler: HighlightStyle,
    mention: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let runs = runs.iter().map(|(range, s)| {
        let mut style = HighlightStyle {
            font_weight: (s & BOLD != 0).then_some(FontWeight::BOLD),
            font_style: (s & ITALIC != 0).then_some(FontStyle::Italic),
            strikethrough: (s & STRIKETHROUGH != 0).then_some(StrikethroughStyle {
                thickness: px(1.),
                color: None,
            }),
            color: (s & MENTION != 0).then_some(mention),
            underline: (s & LINK != 0).then_some(UnderlineStyle {
                thickness: px(1.),
                ..Default::default()
            }),
            ..Default::default()
        };
        if s & SPOILER != 0 {
            // a cover hides even a mention's colour
            style.color = spoiler.color.or(style.color);
            style.background_color = spoiler.background_color;
        }
        (range.clone(), style)
    });
    runs.collect()
}

fn fonts(runs: &[(Range<usize>, u8)], mono: &SharedString) -> Vec<(Range<usize>, SharedString)> {
    let mono_runs = runs.iter().filter(|(_, s)| s & MONOSPACE != 0);
    mono_runs.map(|(range, _)| (range.clone(), mono.clone())).collect()
}

/// A failed send's tick: Retry.
pub(in crate::app) fn retry(row: &Rc<RowActions>, act: &ActionCx, p: Palette) -> AnyElement {
    pressable(h_flex().id("retry"))
        .role(Role::Button)
        .aria_label("Not sent. Retry")
        .gap(px(3.))
        .cursor_pointer()
        .text_color(p.warning)
        .child(icon("triangle-alert", 10., p.warning))
        .child("Retry")
        .on_click(on(act, row, |app, m, _, cx| app.retry(m, cx)))
        .into_any_element()
}

/// Our own look as a popover's trigger.
pub(in crate::app) struct Trigger<E>(pub(in crate::app) E);

impl<E: IntoElement> SelectableTrigger for Trigger<E> {
    fn selected(self, _: bool) -> Self {
        self
    }

    fn is_selected(&self) -> bool {
        false
    }
}

impl<E: IntoElement> IntoElement for Trigger<E> {
    type Element = E::Element;

    fn into_element(self) -> Self::Element {
        self.0.into_element()
    }
}

/// Each emoji with how many, ours tinted, half over the bubble's edge. A click shows who reacted.
pub(in crate::app) fn pill(row: &Rc<RowActions>, outgoing: bool, act: &ActionCx, p: Palette) -> Option<Div> {
    if row.pill.is_empty() {
        return None;
    }
    let spoken: Vec<String> = row.pill.iter().map(|e| format!("{} {}", e.emoji, e.count)).collect();
    let entries = row.pill.iter().map(|e| {
        let shown = match e.count {
            1 => e.emoji.clone(),
            n => format!("{} {n}", e.emoji),
        };
        div()
            .text_size(px(12.))
            .when(e.mine, |this| {
                this.px(px(4.)).rounded_full().bg(p.bubble_out.opacity(0.45))
            })
            .child(shown)
    });
    // Return or Space opens it: the popover's own keys
    let trigger = pressable(h_flex().id("pill"))
        .role(Role::Button)
        .aria_label(spoken.join(", "))
        .gap(px(4.))
        .px(px(8.))
        .py(px(3.))
        .rounded_full()
        .bg(p.field)
        .border_2()
        .border_color(p.window)
        .cursor_pointer()
        .children(entries);
    let (row, act) = (row.clone(), act.clone());
    let popover = Popover::new("reactors")
        .trigger(Trigger(trigger))
        .content(move |_, _, cx| reactors(&row, &act, cx.entity()));
    // as wide as its emoji, on the bubble's side
    Some(
        h_flex()
            .when(outgoing, |this| this.justify_end())
            .mt(px(-8.))
            .px(px(6.))
            .child(popover),
    )
}

/// Who reacted with what; ours can be taken back where the chat can be reacted in.
fn reactors(row: &Rc<RowActions>, act: &ActionCx, popover: Entity<PopoverState>) -> Div {
    v_flex()
        // where a window test finds it (recorded only in debug builds with `snapshot`)
        .debug_selector(|| "reactors".into())
        .min_w(px(200.))
        .gap(px(6.))
        .children(row.reactors.iter().enumerate().map(|(i, (emoji, name, ours))| {
            let line = h_flex()
                .gap(px(8.))
                .child(emoji.clone())
                .child(div().flex_1().child(name.clone()));
            if !ours || !row.items.contains(&Item::React) {
                return line;
            }
            let (popover, emoji) = (popover.clone(), emoji.clone());
            // always a take-back, whatever was just sent: the list shows what's loaded
            let remove = on(act, row, move |app, m, _, cx| app.send_reaction(m, &emoji, true, cx));
            line.child(
                Button::new(("remove", i))
                    .label("Remove")
                    .on_click(move |e, window, cx| {
                        remove(e, window, cx);
                        popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                    }),
            )
        }))
}

type OnLink = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Message text that can be selected and copied (⌘C / Ctrl+C), as `gpui_base::SelectableText`,
/// with highlights (its "@name"s in bold), which that one can't draw.
pub(in crate::app) struct Selectable {
    id: ElementId,
    text: SharedString,
    styled: StyledText,
    /// Takes the keyboard when a drag starts in it.
    focus: FocusHandle,
    /// Byte ranges a click opens, and what it does with the one clicked.
    links: Rc<[Range<usize>]>,
    on_link: Option<OnLink>,
}

impl Selectable {
    pub(in crate::app) fn new(id: impl Into<ElementId>, text: impl Into<SharedString>, act: &ActionCx) -> Self {
        let text = text.into();
        Self {
            id: id.into(),
            styled: StyledText::new(text.clone()),
            text,
            focus: act.focus.clone(),
            links: Rc::new([]),
            on_link: None,
        }
    }

    /// `links` (byte ranges) open with a click that selects nothing: `on_link` gets the one clicked.
    fn with_links(
        mut self,
        links: Vec<Range<usize>>,
        on_link: impl Fn(String, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.links = links.into();
        self.on_link = Some(Rc::new(on_link));
        self
    }

    pub(in crate::app) fn with_highlights(
        mut self,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Self {
        self.styled = self.styled.with_highlights(highlights);
        self
    }

    fn with_font_family_overrides(mut self, overrides: Vec<(Range<usize>, SharedString)>) -> Self {
        self.styled = self.styled.with_font_family_overrides(overrides);
        self
    }
}

impl IntoElement for Selectable {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Selectable {
    type RequestLayoutState = TextSelectionHandle;
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let id = global_id.expect("a selectable text has an id");
        let handle = window.with_element_state(id, |kept: Option<TextSelectionHandle>, _| {
            let handle = kept.unwrap_or_else(|| {
                let handle = TextSelectionHandle::new(self.text.clone(), cx);
                let focus = self.focus.clone();
                handle.focus_with(move |window, cx| focus.focus(window, cx), cx);
                handle
            });
            (handle.clone(), handle)
        });
        let (layout, ()) = self.styled.request_layout(global_id, inspector_id, window, cx);
        (layout, handle)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        handle: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.styled
            .prepaint(global_id, inspector_id, bounds, &mut (), window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
            .with_text_bounds(vec![bounds])
            .with_rendered_element(handle, window, cx);
        handle.register(registration, window, cx);
        hitbox
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        handle: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();
        self.paint_links(&layout, hitbox, window);
        let projection = handle.update_runs(&[TextSelectionRun::new(self.text.clone(), layout.clone(), bounds)], cx);
        let color = gpui_kit::base::Theme::global(cx).tokens.colors.selection;
        for range in projection.ranges().iter().flatten() {
            let (Some(start), Some(end)) = (
                layout.position_for_index(range.start),
                layout.position_for_index(range.end),
            ) else {
                continue;
            };
            for quad in selection_quads(start, end, bounds, layout.line_height()) {
                window.paint_quad(fill(quad, color));
            }
        }
        self.styled
            .paint(global_id, inspector_id, bounds, &mut (), &mut (), window, cx);
    }
}

impl Selectable {
    /// The links' pointer, and a click on one, as `gpui_base`'s inline links take it: on release,
    /// when the press selected nothing.
    fn paint_links(&self, layout: &TextLayout, hitbox: &Hitbox, window: &mut Window) {
        let Some(on_link) = self.on_link.clone().filter(|_| !self.links.is_empty()) else {
            return;
        };
        let (layout, links) = (layout.clone(), self.links.clone());
        let at = Rc::new(move |position| {
            let ix = layout.index_for_position(position).ok()?;
            links.iter().position(|l| l.contains(&ix))
        });
        let over = hitbox.is_hovered(window) && at(window.mouse_position()).is_some();
        if over {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        }
        // onto a link or off one within the text: drawn again, for the pointer
        let (moved, on) = (hitbox.clone(), at.clone());
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, _| {
            if phase.bubble() && (moved.is_hovered(window) && on(e.position).is_some()) != over {
                window.refresh();
            }
        });
        let (hitbox, text, links) = (hitbox.clone(), self.text.clone(), self.links.clone());
        window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
            if !phase.bubble()
                || e.button != MouseButton::Left
                || !hitbox.is_hovered(window)
                || TextSelection::has_selection(window, cx)
            {
                return;
            }
            let Some(link) = at(e.position).and_then(|i| text.get(links[i].clone())) else {
                return;
            };
            TextSelection::end(window, cx);
            cx.stop_propagation();
            on_link(link.to_owned(), window, cx);
        });
    }
}

/// The selection between two caret positions: the rest of the first line, the lines between,
/// and the start of the last.
fn selection_quads(start: Point<Pixels>, end: Point<Pixels>, b: Bounds<Pixels>, line: Pixels) -> Vec<Bounds<Pixels>> {
    if start.y == end.y {
        return vec![Bounds::from_corners(start, point(end.x, end.y + line))];
    }
    let mut quads = vec![Bounds::from_corners(start, point(b.right(), start.y + line))];
    if end.y > start.y + line {
        quads.push(Bounds::from_corners(
            point(b.left(), start.y + line),
            point(b.right(), end.y),
        ));
    }
    quads.push(Bounds::from_corners(point(b.left(), end.y), point(end.x, end.y + line)));
    quads
}

/// A message's links in a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::component::input::InputState;
    use gpui_kit::prelude::*;
    use gpui_kit::{
        div, gpui, point, px, Context, Modifiers, MouseButton, TestAppContext, VisualTestContext, WeakEntity, Window,
        WindowOptions,
    };

    use super::{ActionCx, Selectable};

    /// Message text with a link at its start, and the links it opened.
    struct Text {
        act: ActionCx,
        opened: Rc<RefCell<Vec<String>>>,
    }

    impl Render for Text {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let opened = self.opened.clone();
            div().size_full().child(
                Selectable::new("text", "https://signal.group/#abc and more words", &self.act)
                    .with_links(std::iter::once(0..25).collect(), move |link, _, _| {
                        opened.borrow_mut().push(link)
                    }),
            )
        }
    }

    #[gpui::test]
    fn a_click_on_a_link_opens_it_and_a_drag_over_it_selects(cx: &mut TestAppContext) {
        let opened = Rc::new(RefCell::new(vec![]));
        let into = opened.clone();
        let (window, _) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Text {
                    act: ActionCx {
                        app: WeakEntity::new_invalid(),
                        focus: cx.focus_handle(),
                        mono: "Menlo".into(),
                        other: cx.new(|cx| InputState::new(window, cx)),
                        selected: None,
                        menu: None,
                        shown: Default::default(),
                    },
                    opened: into,
                })
            })
            .expect("the window opens")
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.run_until_parked();
        let (on_link, below) = (point(px(4.), px(6.)), point(px(4.), px(300.)));
        cx.simulate_click(on_link, Modifiers::none());
        assert_eq!(*opened.borrow(), ["https://signal.group/#abc"]);
        cx.simulate_click(below, Modifiers::none());
        assert_eq!(opened.borrow().len(), 1, "not on the text");

        cx.simulate_mouse_down(on_link, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(point(px(60.), px(6.)), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(point(px(60.), px(6.)), MouseButton::Left, Modifiers::none());
        assert_eq!(opened.borrow().len(), 1, "a selection, not a click");
    }
}
