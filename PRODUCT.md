# Product

## Register

product

## Users

The owner, every day, alongside their phone. Most sessions are short: glance, reply, back to work.
Some are long conversations. And, since Hush runs on macOS, Windows and Linux, anyone at any
desktop computer, not only Mac users: "this way it's for everyone".

## Product Purpose

A desktop client for Signal on macOS, Windows and Linux: read and reply fast, keep history, without
the Electron app. One app and one look on every system. Success: it feels at home on the desktop
it runs on, and nothing about it gets in the way of the conversation.

## Brand Personality

Quiet, precise, native. The conversation is the loudest thing on screen; chrome recedes. Every
alignment and type step is deliberate. Hush is a compiled app, not a web page: where the system has
something of its own (its font, title bar, menu bar, tray, notifications, alerts), Hush uses it, and
it draws the rest itself, the same everywhere.

References: Messages.app (a floating sidebar, little chrome of its own), Telegram for macOS
(polished density and bubbles), Linear and Raycast (precision, restraint, keyboard first).

## Anti-references

- A web app in a window: custom title bars, web spacing (Signal Desktop).
- Decoration: blur, glass and shadows standing in for structure.
- Busy or colourful: accent colour, badges and icons competing for attention.
- A generic chat template or AI-made mockup.

## Design Principles

1. The system's where it has one: its font, title bar, menu bar on macOS, tray, notifications and
   alerts. Hush draws the rest, one way on every system.
2. Content over chrome: messages carry the colour and weight; controls stay quiet until needed.
3. Structure, not decoration: layers are told apart by fill, a hairline and their corners; nothing
   is drawn only to decorate.
4. Precise and consistent: one type scale, one spacing rhythm, aligned edges.
5. Say less: notices are rare, use names rather than IDs, and collapse when they repeat.
6. Every system's words: ⌘ on macOS and Ctrl elsewhere, "this computer" rather than "this Mac".

## Accessibility & Inclusion

Follows the system's light and dark appearance (Settings can fix one) and its reduced-motion
setting on all three systems, where moving things stand still. Every control and message has a role
and a spoken label for the system's screen reader (GPUI's AccessKit), and a keyboard path; dialogs
keep Tab inside and close on Esc. Body text and the secondary grey meet WCAG AA contrast (4.5:1)
on their surfaces; a bubble's 60% time and ticks (down to 2.7:1) and, in light mode, the accent and
red as text (3.3 to 4:1) fall short. High-contrast settings aren't followed.
