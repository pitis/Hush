# Product

## Register

product

## Users

Anyone with Signal on their phone, on macOS, Windows or Linux (the owner first), every day,
alongside the phone. Most sessions are short: glance, reply, back to work.
Some are long conversations.

## Product Purpose

A desktop client for Signal: read and reply fast, keep history, without the Electron app. It runs
on macOS, Windows and Linux, one app and one look on each, not only on the Mac: "this way it's for
everyone". Success: on whichever system it runs, nothing about it gets in the way of the
conversation.

## Brand Personality

Quiet, precise, native. The conversation is the loudest thing on screen; chrome recedes. Every
alignment and type step is deliberate. Hush is a compiled app, not a web page: it uses the system's
own parts where GPUI reaches them (fewer on Linux; `DESIGN.md` lists them) and draws the rest
itself, the same everywhere.

References: Messages.app (a floating sidebar, little chrome of its own), Telegram for macOS
(polished density and bubbles), Linear and Raycast (precision, restraint, keyboard first).

## Anti-references

- A web app in a window: custom title bars, web spacing (Signal Desktop).
- Decoration: blur, glass and shadows standing in for structure.
- Busy or colourful: accent colour, badges and icons competing for attention.
- A generic chat template or AI-made mockup.

## Design Principles

1. The system's where GPUI reaches it: the tray, notifications, the menu bar on macOS, and on macOS
   and Windows the font, title bar and alerts. Hush draws the rest, one way on every system.
2. Content over chrome: messages carry the colour and weight; controls stay quiet until needed.
3. Structure, not decoration: layers are told apart by fill, a hairline and their corners; nothing
   is drawn only to decorate.
4. Precise and consistent: one type scale, one spacing rhythm, aligned edges.
5. Say less: notices are rare, use names rather than IDs, and collapse when they repeat.
6. Every system's words: ⌘ on macOS and Ctrl elsewhere, "this computer" rather than "this Mac".

## Accessibility & Inclusion

- Follows the system's light and dark appearance (Settings can fix one) and its reduced-motion
  setting, read at launch on macOS and Windows and followed live on Linux (through the desktop
  portal): moving things, the typing dots and spinners, stand still.
- Every control and message has a role and a spoken label for the system's screen reader (GPUI's
  AccessKit).
- The keyboard reaches the chats, the composer, the menus, gpui-component's buttons and fields,
  every shortcut, and Hush's own small controls (notice actions, reaction pills and picker, poll
  options, swatches, stickers, the banner's ✕, a file's download…): Tab reaches each, Return or
  Space presses it, and it shows the theme's focus ring. The timeline is a Tab stop of its own:
  there ↑↓ select a message (read out as the timeline's current one), Return (off macOS the menu
  key or ⇧F10 too) opens its menu (React, Reply, Edit, Copy, Retry, Delete for Everyone…), and Esc
  gives the keys back to the composer. A message's hover buttons (React, Reply, More) show under
  the pointer only, and a chat's and a file's right-click menus open from the pointer only.
- Dialogs keep Tab inside and close on Esc. The history transfer takes Esc only once it has failed,
  as Continue Without History; while it runs, a stray Esc doesn't give the history up.
- Contrast (WCAG AA, 4.5:1): body text passes everywhere, and the secondary grey on the window,
  sidebar and field. Short of it: the time and ticks on an outgoing bubble (2.7:1), white on the
  accent (the selected chat while the window is active, unread badges: 3.6 to 4:1; the row's second
  line 2.9 to 3.1:1), the secondary grey on the selection grey (3.9 to 4.2:1), the accent and red as
  text in most places (3.3 to 4.3:1), and the yellow warnings ("Not sent" in a light chat list:
  1.3:1).
- High-contrast settings aren't followed.
