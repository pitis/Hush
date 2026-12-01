# Chat pictures (M4 design)

## Context
Issue #54: "Real avatars in place of initials." presage fetches a contact's profile avatar with
their profile key (`retrieve_profile_avatar_by_uuid`) and a group's avatar with its master key
(`retrieve_group_avatar`), caching both in its store without ever re-checking (its own TODO).

## Goals
1. Chats show their picture (a contact's profile avatar, a group's avatar, ours for Note to
   Self) wherever their avatar shows; initials when there is none.
2. Pictures are fetched in the background, a few at a time, without holding up messages.

## Design
- Migration 0018: `conversations.avatar` (the picture's file) and `avatar_checked_at`.
- After catch-up and each contact sync, a task beside the receiving (one pass at a time, never
  holding up messages, sending or `Ready`; asked for during one, another follows it) takes up to 20 listed, accepted chats (not blocked,
  not message requests: a stranger chooses that picture) not looked at in the last day (`avatars_to_fetch`, newest first) and fetches each (10 s each): a
  contact's with the profile key presage holds for them (ours for Note to Self; none known: no
  picture, logged), a group's with its master key, by the picture path presage holds for it
  (none: no picture, logged). A contact's profile key is presage's `profile_keys` entry, else the
  contact's own: a contact sync from the phone rewrites contacts without their keys, so the
  Storage Service sync keeps each `ContactRecord`'s key in `profile_keys`
  (`storage::keep_profile_keys`; one it couldn't keep has every record read once more), and a
  contact whose key is new there is looked at again in a new pass, without waiting a day. The
  history import seeds groups with their snapshot's picture path; a group we're in held without
  one (as groups seeded before paths were carried are) is fetched afresh first, which keeps its
  picture if it has one: a group without a picture costs one fetch a day.
  `store_avatar` writes a new picture to a new file
  beside the attachments (`avatar-<opaque id>-<time>`: a group's chat id is its key, so files are
  named by the chat's keyed hash; the app caches pictures by path), removes
  the old one, and reports a change; a failed fetch only marks
  the chat looked at, and is tried again in a day. A change announces `ConversationsChanged`.
- Migration 0032: chats looked at without a picture before keys and paths were kept are looked
  at again, and every storage record is read once more for its profile key.
- App: `AvatarPictures.shared` (paths by chat id, filled with the chat list, none for blocked
  chats and requests); `Avatar` draws the picture (downsampled, a circle) when there is one.
- macOS (#328): a chat without a picture of its own shows its person's photo from the Mac's
  Contacts, matched by phone number; its own picture always wins. The core keeps a contact's number
  in E.164 (migration 0033: their `ContactRecord.e164`, else the phone's contact sync's; every
  storage record is read once more) and lists it (`Conversation.phone`). The app asks for Contacts
  at launch, from Hush.app only (its `NSContactsUsageDescription` and the hardened runtime's
  addressbook entitlement), then reads the thumbnails for the numbers of chats without a picture,
  Contacts' numbers read in E.164 in the region Contacts uses (`CNContactsUserDefaults.countryCode`),
  and keeps them in memory only, decoded small. Declined: initials, as before. A failed read is
  tried again at the next refresh; access taken back, Contacts isn't read again. Blocked chats and
  requests show initials, as for their own pictures. Windows, Linux: none.

## Limits
presage never re-checks its cached profiles and avatars: a contact's new picture shows once
their profile key changes (clearing presage's cache would also drop the profile keys it sends
with), and a group's changed or removed picture once presage fetches the group again (a newer
revision). A group member who isn't a listed chat keeps initials. A number is looked for in
Contacts once per launch: a photo added, changed or removed there shows at the next.

## Testing
- db: listed chats are asked for once a day, newest first, as many as asked; a picture is kept
  as a file, unchanged ones don't announce, one taken away goes with its file.
- App: chats' pictures reach `AvatarPictures`. Avatars checked from a snapshot.
- Numbers: a contact's is their record's, else the contact sync's (db, storage pull, contact sync,
  migration 0033). App (macOS): Contacts' numbers read in E.164 in Contacts' region; a chat's own
  picture wins over Contacts'; Contacts isn't read before it's allowed. The demo's Ana has a
  Contacts photo.
