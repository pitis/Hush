---
name: Hush
description: A Signal client for macOS, Windows and Linux. Quiet, precise, the same everywhere.
colors:
  window-light: "#FFFFFF"
  window-dark: "#1B1B1D"
  sidebar-light: "#F0F0F0"
  sidebar-dark: "#2B2B2D"
  separator-light: "#0000001A"
  separator-dark: "#FFFFFF1A"
  text-light: "#000000D9"
  text-dark: "#FFFFFFD9"
  secondary-text-light: "#6B6B6B"
  secondary-text-dark: "#9E9E9E"
  accent-light: "#007AFF"
  accent-dark: "#0A84FF"
  on-accent: "#FFFFFF"
  bubble-outgoing: "#2C6BED"
  bubble-incoming-light: "#E9E9E9"
  bubble-incoming-dark: "#3B3B3D"
  text-incoming-light: "#1B1B1D"
  text-incoming-dark: "#FFFFFF"
  field-light: "#F0F0F0"
  field-dark: "#2C2C2E"
  fill-light: "#0000000F"
  fill-dark: "#FFFFFF1A"
  selection-light: "#DCDCDC"
  selection-dark: "#3A3A3C"
  danger-light: "#FF3B30"
  danger-dark: "#FF453A"
  warning-light: "#FFCC00"
  warning-dark: "#FFD60A"
typography:
  body:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "13px"
    fontWeight: 400
  chat-title:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "13px"
    fontWeight: 600
  toolbar-title:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "15px"
    fontWeight: 700
  message:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "14px"
    fontWeight: 400
  meta:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "12px"
    fontWeight: 400
  section-title:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "11px"
    fontWeight: 600
  bubble-time:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "10px"
    fontWeight: 400
  dialog-title:
    fontFamily: "System UI (.SystemUIFont)"
    fontSize: "17px"
    fontWeight: 600
rounded:
  bubble: "18px"
  field: "18px"
  sidebar: "16px"
  panel: "16px"
  card: "12px"
  picture: "12px"
  quote: "10px"
  row: "8px"
  input: "6px"
components:
  composer-field:
    rounded: "{rounded.field}"
    padding: "9px 14px"
    height: "35px"
  composer-panel:
    rounded: "{rounded.panel}"
    padding: "8px"
  bubble:
    rounded: "{rounded.bubble}"
    padding: "8px 12px"
  chat-row:
    rounded: "{rounded.row}"
    height: "56px"
  search-field:
    rounded: "{rounded.row}"
    height: "30px"
  dialog-card:
    rounded: "{rounded.card}"
    padding: "20px"
  dialog-field:
    rounded: "{rounded.input}"
    height: "28px"
---

# Design System: Hush

## 1. Overview

**Creative North Star: "The Quiet Window"**

Hush is one window and a messenger inside it: the chat list in a sidebar on the left, the open chat
on the right, the composer at its foot. It is a Rust app on GPUI (through `gpui-kit` and its
gpui-component), and it draws the same on macOS, Windows and Linux: macOS's look, its greys and
blue, the conversation the loudest thing on screen. The system keeps what GPUI lets it keep: the
tray and notifications everywhere, the menu bar on macOS, and on macOS and Windows the font, the
title bar and confirmation alerts (Linux gets fewer: see the table). The system rejects what
`PRODUCT.md` names: a web app in a window, decoration, busy colour, a generic chat template.

**Key Characteristics:**
- One look on every system; only the system's own parts differ (below).
- Colour lives in the content: bubbles, chat colours, wallpapers, avatars. Chrome is neutral; the
  accent marks selection, unread badges, the send button and links.
- Flat: no blur, no glass, no shadows of Hush's own. The sidebar floats as a rounded, bordered
  panel.
- Light and dark are both first-class: Hush follows the system, or Settings ▸ Appearance forces one.
- The window opens at 1000×720, centred, and can't go under 820×520. Its place and size, and the
  sidebar's width and whether it shows, are kept between launches.
- Sizes here are logical pixels.

### What differs per system

|  | macOS | Windows | Linux |
| --- | --- | --- | --- |
| UI font | the system font (SF Pro) | the system's UI font (Segoe UI by default) | IBM Plex Sans if installed, else GPUI's fallback |
| Monospace | Menlo | Consolas | DejaVu Sans Mono |
| Title bar | transparent: window buttons in the sidebar's top strip | the system's | the window manager's (X11, KDE); Hush's where the compositor leaves it to the app (GNOME on Wayland) |
| Menu bar | Hush, Edit, View, Chats, Window | none: Settings opens from its gear, About Hush and the Core Log from Settings | none, as Windows |
| Shortcuts | ⌘, ⌥ | Ctrl, Alt (⌃⌘S is Ctrl+Shift+S) | as Windows |
| Tray | menu bar item, black for the bar to tint, the unread count beside it; a click opens its menu | notification area, accent blue; left click opens the window, right click the menu | StatusNotifierItem, as Windows |
| Unread count | the Dock's badge and the menu bar item | the tray's only: no taskbar badge | the launcher's (Unity LauncherEntry), once a `.desktop` file is installed |
| Notifications | Notification Center, from Hush.app only (`make bundle`): Reply box, Mark as Read, sound, grouped by chat (its thread) | toasts: Reply box, Mark as Read, sound, grouped by chat | freedesktop: Mark as Read, Reply where the server takes one (KDE), sound |
| Confirmations | the system's alert | the system's task dialog | GPUI's alert, drawn in the window |
| Text field menu | drawn by the system | drawn by the system | drawn by gpui-component |
| Closing the window | hides Hush (the Dock brings it back) | minimizes it | minimizes it |

The tray icon is Lucide's two bubbles, the left one filled while something is unread; its tooltip
says "Hush, 3 unread". Closing the window hides it only once the core is open: before, Hush quits.
Words follow
the system: "↩" or "Enter" in the send button's tooltip, "Show in menu bar" or "Show in
system tray".

## 2. Colors

Restrained: macOS's system greys and blue, as fixed values on every system (Hush doesn't read the
system's accent), with colour reserved for messages. Two sources:
- Hush's palette (`core/desktop/src/style.rs`): everything Hush draws itself, but selected text
  (the library's selection blue).
- gpui-component's stock Default Light and Default Dark themes: its controls (buttons, checkboxes,
  radios, the segmented control, menus, popovers, tooltips, spinners, text fields' caret and
  selection). Its primary is near-black in light and near-white in dark, so a primary button
  (Done, Create, Link Again) is neutral; only the timeline's "New messages" pill is painted in the
  accent.

### Primary
- **Outgoing Blue** (#2C6BED): outgoing bubbles; a chat's colour replaces it (one colour, or a
  gradient of its first and last at its angle). Also our reaction (45%, 50% in the picker), the
  ring of a story not seen and the frame of files dragged over a chat. Never chrome.
- **Accent** (#007AFF light / #0A84FF dark): the selected chat while the window is active (white
  text on it), unread badges, the send button, mentions, link-style actions (the connection's
  Retry, View Safety Number), the history transfer's progress, the "New messages" pill; the picked
  mention at 30%, the message selected from the keys at 20%.

### Neutral
- **Window** (#FFFFFF / #1B1B1D): the conversation, the toolbar and dialog cards.
- **Sidebar** (#F0F0F0 / #2B2B2D): the sidebar's panel.
- **Separator** (black 10% / white 10%): the sidebar's and cards' 1px border, dividers.
- **Text** (black 85% / white 85%); **Secondary Text** (#6B6B6B / #9E9E9E): times, previews,
  notices, section titles, icons.
- **Incoming Grey** (#E9E9E9 / #3B3B3D) with its text (#1B1B1D / #FFFFFF); outgoing text is white.
- **Field** (#F0F0F0 / #2C2C2E): the composer, its panels and bars, the "+", tray chips, the
  reaction pill, dialog text fields.
- **Fill** (black 6% / white 10%): the sidebar's search field, the error banner, the progress track.
- **Selection** (#DCDCDC / #3A3A3C): the selected chat while the window isn't active, the search
  result picked, the story's chat.
- **Danger** (#FF3B30 / #FF453A): errors, a missed call (at 90%), Unlink This Computer….
- **Warning** (#FFCC00 / #FFD60A): the error banner's icon, a failed send's "Not sent" and Retry.
- **Avatars:** initials on one of eight colours, picked by FNV-1a over the chat's or person's id
  (the same on every launch), lighter at the top: #DB5C5C, #E38C45, #CCA833, #5CAD6B, #409EAD,
  #527DD9, #8F6BD6, #CC66A8. A group sender's name is in their colour.
- **Wallpaper:** a chat's preset behind its timeline, dimmed under black at 40% in dark. What sits
  on it outside a bubble (day lines, notices, names) gets a pill of the window colour at 80%.
- **Fixed, outside the palette:** the found message's 3px #FFCC00 outline; file errors in #FF9500;
  black at 18% (quotes, link cards) or 25% (pictures loading) over a bubble; the dialogs' black 35%
  scrim; #334566 behind a text story that names no colour; the call panel's tinted red, green and
  yellow buttons (gpui-component's danger, success and warning).

**The Content Carries Colour Rule.** A fill behind chrome (the sidebar, the toolbar, a banner, a
dialog) is a neutral of the palette, or it is wrong.

## 3. Typography

**Font:** GPUI's `.SystemUIFont` at fixed pixel sizes. That is the system's UI font on macOS (its
system font) and Windows (the font it names for icon titles, Segoe UI unless changed); on Linux GPUI
asks for IBM Plex Sans, not the desktop's font, and where that isn't installed gpui-component names
the family GPUI falls back to. No display faces: only text stories take fonts of their own.
Monospace text (the monospace style, the safety number) is gpui-component's
default per system, or an installed alternate when that's missing.

### Hierarchy
- **Body** (regular 13): the window's base size: the chat list's second line, the search field.
- **Chat title** (semibold 13, bold when unread): chat list rows.
- **Toolbar title** (bold 15) and **subtitle** (regular 11, secondary): the open chat's name, and
  under it the most pressing thing in words.
- **Message** (regular 14): message text in bubbles and in the composer. Its styles: bold, italic,
  strikethrough, monospace, spoilers (a block until clicked), mentions in the accent, and a
  group's invite link underlined (a click shows the group).
- **Meta** (regular 12): list times, notices, quotes, dialog details, errors; medium 12 for day
  separators; semibold 12 for a group sender's name.
- **Small** (11): section titles and accessory or quote headers (semibold), unread counts (bold),
  link-card and file details (regular).
- **Bubble time** (regular 10): "edited", the hourglass, the time and the tick inside a bubble.
- **Titles** (17): dialogs and Settings (semibold); empty states and the link screen (bold).
- **Avatar initials:** semibold, white, 38% of the circle.
- **Story text:** 28 (script 32), regular, bold, serif, script or semibold by its style. Serif is
  Georgia (macOS, Windows) or DejaVu Serif (Linux); script is Snell Roundhand (macOS), Segoe Script
  (Windows) or the system font (Linux).

## 4. Elevation

No shadows of Hush's own and no blur. Depth is a stack of flat layers, told apart by fill, a 1px
separator and the radius:
1. The window: the toolbar and the timeline (or its wallpaper) in the window colour, the composer
   and its panels on it in the field colour, borderless. No divider lines between them.
2. The sidebar: a panel inset 8 from the window's top, left and bottom edges, 16 corners, the
   sidebar fill and a separator border (macOS 26's floating sidebar, drawn the same everywhere).
3. Menus, popovers and tooltips: gpui-component's, with its own border and shadow.
4. Dialogs: `modal()` lays black at 35% over the window, which takes no clicks while it shows, and
   a `card()` on it. A view-once photo lays black at 92%. A call's panel is a `card()` on the chats,
   under the dialogs, with nothing laid over the window.
5. Confirmations: the system's alert, or GPUI's on Linux.

**The Flat Layers Rule.** A layer is told apart by its fill, a hairline and its corners. Never
blur, glass or a drop shadow of Hush's own; only gpui-component's menus, popovers and tooltips
have one, and the window's frame where Hush draws the title bar.

## 5. Components

### Window and sidebar
- The sidebar is 340 wide and drags between 300 and 460 at its edge. The panel button
  (`panel-left`) hides and shows it, as View ▸ Hide Sidebar and ⌃⌘S (Ctrl+Shift+S) do.
- macOS: the sidebar's top 44 hold the window buttons (at 22, 22) and the panel button after them,
  and drag the window, as the toolbar's title does. With the sidebar hidden, the toolbar leaves room
  for the window buttons and starts with the panel button. Windows and Linux: the panel button
  starts the chat's toolbar.
- Under it: the search field (30 tall, 8 corners, fill; a 14 search icon, 13 text, ✕ empties it)
  and ghost icon buttons (15 icons): New Chat (a menu: New Chat by Username…, New Group…, Join
  Group by Link…), Stories (while there are any: a dashed circle, with a dot while some are new)
  and Settings (gear). In the archive a back chevron comes first, and New Chat and Stories go.
- Where the compositor leaves the title bar to the app (GNOME on Wayland): Hush's, 36 tall across
  the window's top in the window colour; dialogs cover what's under it, not the bar. "Hush" centred
  (semibold 13, secondary), and at its right edge 24 ghost buttons with 14 icons: Minimize,
  Maximize (Restore while maximized) and Close, the first two where the compositor offers them;
  none is in the Tab order. A drag moves the window, a double click maximizes or restores it, a
  right click opens the system's window menu (where it has one), and Close closes as the system's
  does. The frame around the window (its shadow, border and resize edges) is gpui-component's,
  square-cornered.

### Chat list
- Rows are 56 tall with 8 corners: a 40 avatar, the title with a muted bell (10) and the time
  (12, secondary); under it our last message's tick, the preview and the unread badge (an accent
  capsule with a bold 11 count, or an 8 dot when marked unread).
- The preview says "typing…" in italics while someone types, and starts with a bold italic
  "Draft:" for a draft. A blocked chat's or a request's picture isn't shown.
- Selection: the accent with white text while the window is active, the selection grey otherwise.
- Section titles (semibold 11, secondary): Pinned, Chats, Archived; while searching, Chats and
  Messages (the messages found). "Archived Chats" and their count close the inbox.
- Connection: one quiet line at the foot (12, secondary): "Connecting…" with a spinner, "Offline"
  with Retry; nothing while online.

### Conversation toolbar
- 52 tall. The chat's name (bold 15) and under it one line (11, secondary): typing…, Offline,
  Connecting…, "Disappearing messages: 1 week", or the contact's @username.
- Trailing: Voice Call or Show the Call (Calls), then ⓘ, one Chat Options menu: Disappearing
  Messages ▸ (a direct chat that can be written to), Chat Colour and Wallpaper…, Search in Chat,
  View Safety Number… (a contact's chat), Group Info… (a group's), and, greyed at its foot, a
  contact's phone number (grouped: "+1 202-555-0142"), @username and the note written about
  them, each if known.
- Chat Colour and Wallpaper opens under ⓘ: presets six to a row (30 swatches, the chosen ringed in
  the text colour), Use Default for each, and "For this chat, on this computer."
- With no chat open: an empty state ("Select a chat"; with no chats yet, "Connecting…" or
  "Connected — no messages yet").

### Timeline and bubbles
- Rows keep 16 from the sides. A bubble is at most 560 wide and leaves 80 free on its far side,
  where its hover buttons go. 18 corners, 12×8 padding, no tail.
- Messages of one author within 3 minutes on one day form a run: 2 apart, 8 above a run. In a
  group, the sender's name sits above a run and their 28 avatar beside its last message.
- In the bubble, top to bottom: the quote (black 18%, 10 corners, a semibold 11 header, two lines of
  12), the story it answers, files, the link preview, then the text with its time line.
- The time line (10, the text's colour at 60%): "edited", an hourglass if it disappears, the time,
  and our tick: a clock (sending), a check (sent), a check in a circle (delivered), a filled circle
  (read); a failed send shows ⚠ Retry.
- Pictures fit 320 either way, never enlarged, with 12 corners. A sticker stands alone at 160, no
  bubble. Link previews are 296-wide cards (black 18%, 10 corners), polls 220 to 320, files a
  260-wide row. A deleted message says so in italics at 60%.
- Day separators: centred, medium 12, secondary. A message opened from the search is outlined in
  yellow for a moment.
- While messages came in below the view, a "New messages" pill (the accent, white text) sits at
  the bottom right; while an older page loads, a spinner sits at the top.
- Hover: React, Reply and More (…) as 26 round ghost buttons in the free space beside the bubble; a
  right-click anywhere on the line opens More's menu. React offers the six quick reactions and "+"
  for any emoji.
- A chat without a composer (a request, a blocked chat) is read-only, as Signal's: no React or Reply
  buttons, its menus only Copy and Delete for Everyone…, a failed send shows ⚠ Not sent (no
  Retry), and our reaction can't be removed.
- Reactions: a pill (field fill, a 2px window-coloured border) over the bubble's lower edge, each
  emoji at 12 (with its count when more than one), ours tinted. A click lists who reacted, ours
  with Remove.
- From the keys: the timeline is a Tab stop of its own. Taking the keys it selects the newest
  message (or, scrolled back, the top one in view), or brings back into view the one still
  selected (Esc or another chat drops it); ↑↓ move the selection, scrolling it into view a row at a
  time. The selection is a band of the accent at 20% behind the message's line (its avatar,
  sender's name, bubble and reactions), 2 above and below it and 8 past its sides, with 8 corners,
  shown while the timeline or its menu has the keys. Return (off macOS the menu key or ⇧F10 too)
  opens More's menu 4 under the bubble, from its outer edge, kept in the window; it closes as its
  keys go elsewhere. Esc gives the keys back to the composer (in a request, which has none, they
  stay).

### Typing bubble
- While someone types, the timeline ends with an incoming bubble (14×12 padding, 18 corners) of
  three 7-wide dots pulsing left to right over 1.25 s, still under Reduce Motion, after the typer's
  28 picture in a group. The toolbar and the chat's row also say "typing…".

### Notices
- Centred between messages, 12 secondary with a 12 icon; a missed call in red. Actions are accent
  words under the line: View Safety Number, Reset Secure Session… (it asks first). Messages that
  couldn't be decrypted, one after another on one day, collapse into one notice with one action.

### Composer
- A round 35 "+" in the field colour beside the field: Attach Files… (⇧⌘A) and Stickers… (a 316×336
  picker above it).
- The field: at least 35 tall, 18 corners, the field fill, 14 text (14×9 inside), "Message" until
  typed in; it grows up to 8 lines. A mention reads "@Name" in the accent. Its right-click menu
  has Format ▸ (Bold, Italic, Strikethrough, Monospace, Spoiler), Cut, Copy, Paste and Select All.
- Send: a 24 accent circle with an arrow at the field's trailing edge while there is something to
  send; ↩ does the same, ⇧↩ or ⌥↩ adds a line, ↑ in the empty field edits our last message.
- Above the field, each in its own panel (16 corners, 8 padding, the field fill): the mention picker
  (22 avatars; the picked one in the accent at 30%), the link preview to send (✕ leaves it off),
  and "Formatted", the styled text as it goes out.
- Reply and edit bars: 16 corners, the field fill, a 14 icon, a semibold 11 title, a 12 secondary
  line and ⓧ (or Esc) to drop it. They lead with an icon, never a coloured stripe.
- The file tray: chips (10 corners, the field fill) with a 36 thumbnail or a file icon, the name
  (12) and ⓧ. Files dragged over the chat frame it in Outgoing Blue; pasted ones join the tray.
- A message request, an invitation, a join request or a blocked chat has a request bar instead: the
  question centred in secondary, then its buttons, the default one primary.

### Dialogs
- `modal()` and `card()` (`app/view.rs`): the card has 20 padding, 12 between its parts, 12
  corners, the window fill and a separator border. A 17 semibold title, 12 secondary detail, 12 red
  problems, and the buttons at the bottom right: Cancel, then the primary action. Esc closes; Tab
  stays inside.
- Widths: New chat, New group and Join a group 380, Group Info 400, Back Up 420, Settings 440, a
  safety number 360; the stories window 720×520.
- Text fields in dialogs: `field()`, 28 tall, 6 corners, the field fill and a separator border.
- The history transfer is its own panel over the chats (28 padding, at most 380 wide, 12 corners):
  a spinner, a 220×4 accent bar, or on failure a warning and Retry; Continue Without History at
  every stage, and Esc does the same once it has failed.

### Settings
- A dialog 440 wide that scrolls in a short window, laid out as a form: labels right-aligned in a
  120 column. Appearance (System, Light, Dark), Notification content, Open at login, Show in menu
  bar (Show in system tray off macOS); once linked, the profile, Transfer Message History…, Back
  Up…, Sync chat settings to your phone and Unlink This Computer… in red. About Hush and Core Log…
  sit at its foot on every system (Windows and Linux have no menu bar to hold them), Done at the
  right.
- Its gear is by the search field; on the link, unlinked and failed screens, in the top right.

### Stories
- A window over the chats: on the left (220 wide) the chats with stories, a 30 avatar ringed in
  Outgoing Blue while one isn't seen; on the right, under its author, time, ‹ › and ✕, the
  story: a text or video story in a 9:16 card with 14 corners, a photo fitted to the space. A text
  story sits on its colour or gradient; a video plays in the system's player.

### Calls
- Voice calls only. Voice Call (`phone`) in a person's chat's toolbar, before ⓘ; while a call is up,
  Show the Call (`phone-call`) in every chat's.
- The call's panel: a `card()` 320 wide at the window's top right (60 from the top, 12 from the
  right), on the chats and under every dialog, with no black over the chats, which stay usable. A
  64 avatar, the name (17 semibold), the state or duration (secondary), then large buttons:
  Decline and Accept while it rings; mute, the speaker's and the microphone's menus (the one in use
  ticked) and Hang Up in a call. Once it's over, a Close button, and the panel says how it ended
  for 3 s, then goes. Its `minimize-2` hides it mid-call; the chat's button brings it back.
- Decline and Hang Up are gpui-component's danger buttons, Accept its success one and mute, while
  muted, its warning one: its tinted red, green and yellow, not the palette's.

### Empty and first screens
- An empty state: a 44 secondary icon, a bold 17 title, a secondary line at most 360 wide ("Select a
  chat", "Hush couldn't start", "This computer is no longer linked" with Link Again).
- Linking: "Link Hush to your phone", how, and a 280 QR code.

### Error banner
- At the top of the chat list: 10 corners, the fill, a 13 warning triangle, up to three lines of 12
  and ✕; never a full-bleed fill.

## 6. Do's and Don'ts

### Do:
- **Do** let the system draw what GPUI lets it: the tray and notifications, the menu bar on macOS,
  and where the system has them, the font, the title bar and window buttons and alerts.
- **Do** draw with the palette (`style::palette`) and the shared pieces in `app/view.rs` (`modal`,
  `card`, `field`, `section`, `avatar`, `icon`, `label`, `empty_state`, and `pressable` for a
  small control of Hush's own, which Tab then reaches and Return or Space presses, with the
  theme's focus ring); use gpui-component's controls for buttons, checkboxes, menus and popovers.
- **Do** give everything that shows something a role and a spoken label (`label()`); a message reads
  "who: what. when".
- **Do** name people by name wherever the name is known; never show an enum case or an id.
- **Do** collapse repeated notices into one, with one action.
- **Do** keep every keyboard path on every system, Ctrl for ⌘ off macOS: ⌘K, ⌘F, ⇧⌘F, ⌥↑↓, ⌥⇧↑↓,
  ⌘1–9, ⇧⌘T, ⇧⌘C, ⇧⌘A, ⌘Q, ⌘ and comma (Settings), ⌃⌘S (Ctrl+Shift+S), ↩, ⇧↩, ⌥↩, ↑, Esc, and
  ⌘B, ⌘I, ⇧⌘X, ⌘E, ⇧⌘B in the composer; ↑↓, ↩ (the menu key or ⇧F10 too off macOS) and Esc in
  the timeline.

### Don't:
- **Don't** look like a web app in a window: no custom title bar or window buttons where the system
  draws them (Hush draws them only where the compositor leaves them to the app, as GNOME on
  Wayland does), no web spacing.
- **Don't** add blur, glass or shadows of Hush's own.
- **Don't** go busy or colourful: no accent on inactive states, no competing badges, no colour on
  chrome.
- **Don't** look like a generic chat template or an AI-made mockup.
- **Don't** use a coloured side stripe to mark a reply, an edit or a notice.
- **Don't** show the Signal name or logo anywhere in the app: Hush is unofficial.
