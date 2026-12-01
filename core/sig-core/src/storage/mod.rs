//! Chat settings follow the phone through Signal's Storage Service: the account's encrypted,
//! server-stored records (contacts, groups, the account) that every device reads and writes.
//! Spec: `docs/superpowers/specs/2026-10-16-m4-storage-sync-design.md`.

use presage::libsignal_service::content::{sync_message, ContentBody, SyncMessage};
use presage::libsignal_service::master_key::StorageServiceKey;
use presage::libsignal_service::prelude::{ProfileKey, Uuid};
use presage::libsignal_service::protocol::Aci;
use presage::store::{ContentsStore as _, StateStore};
use presage_store_sqlite::SqliteStore;
use sha2::{Digest, Sha256};

use crate::events::CoreEvent;
use crate::projection::{ChatFlags, ProjectionDb};
use client::{StorageError, StorageHttp};
use sync::{Keys, RunOutcome};

pub(crate) mod client;
pub(crate) mod records;
pub(crate) mod sync;

/// The account record's `ManifestRecord.Identifier.Type` (the one kind we look for by type).
pub(crate) const KIND_ACCOUNT: i32 = 4;

/// What a storage record means to us.
#[derive(Debug, PartialEq)]
pub(crate) enum Remote {
    /// A contact's or group's chat and its flags; `phone_contact`: a contact in the phone's
    /// address book (the record has system names).
    Chat {
        conversation_id: String,
        flags: ChatFlags,
        phone_contact: bool,
        /// A contact's username ("name.42"), when it has one.
        username: Option<String>,
        /// What the phone calls the contact: the nickname set for them, else their address-book
        /// name.
        name: Option<String>,
        /// The note written about the contact.
        note: Option<String>,
        /// The contact's phone number (E.164), when the record has one.
        phone: Option<String>,
        /// The contact's profile key, when the record has one (a group's has none): kept, as a
        /// contact sync from the phone drops it.
        profile_key: Option<[u8; 32]>,
    },
    /// The account: the pinned list, and Note to Self's (archived, marked unread).
    Account { pins: Vec<Pin>, note_to_self: (bool, bool) },
    /// A record we don't interpret (a contact without an ACI, an unknown type…): kept as is.
    Other,
}

/// One entry of the account's pinned list.
#[derive(Debug, PartialEq, Clone)]
pub(crate) enum Pin {
    /// A chat we can name (`c:<aci>` or `g:<hex master key>`).
    Chat(String),
    /// An entry we can't map (an e164-only contact…): its encoded `PinnedConversation`, carried
    /// unchanged when we write.
    Raw(Vec<u8>),
}

/// Why a sync runs: the debounce applies to local changes only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Trigger {
    /// Caught up with the server, or a new key arrived.
    Connected,
    /// The phone says its storage changed.
    Phone,
    /// A flag changed here, or writes were turned on.
    Local,
}

/// The phone's "my storage changed, fetch the manifest" sync message.
pub(crate) fn is_storage_fetch_latest(body: &ContentBody) -> bool {
    matches!(
        body,
        ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(sync_message::Content::FetchLatest(f)),
            ..
        }) if f.r#type == Some(sync_message::fetch_latest::Type::StorageManifest as i32)
    )
}

/// The phone's keys (presage stores the master key from it).
pub(crate) fn is_keys_sync(body: &ContentBody) -> bool {
    matches!(
        body,
        ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(sync_message::Content::Keys(_)),
            ..
        })
    )
}

/// One sync with the real service, under the master key presage holds. `Ok(None)`: no master
/// key yet (the phone hasn't sent it), nothing to do.
pub(crate) async fn sync_once(
    store: &SqliteStore,
    db: &ProjectionDb,
    data: &presage::manager::RegistrationData,
    pictures: &tokio::sync::Notify,
) -> Result<Option<RunOutcome>, StorageError> {
    let master = store
        .fetch_master_key()
        .await
        .map_err(|e| StorageError::Local(format!("reading the master key: {e}")))?;
    let Some(master) = master else {
        tracing::info!("storage sync skipped: no master key yet");
        return Ok(None);
    };
    let key = StorageServiceKey::from_master_key(&master);
    let keys = Keys {
        fingerprint: Sha256::digest(key.inner).to_vec(),
    };
    let mut http = StorageHttp::new(data, key).map_err(StorageError::Network)?;
    let me = data.service_ids.aci.to_string();
    let device_id = data.device_id.unwrap_or(1);
    let mut found = vec![];
    let result = sync::run(&mut http, db, &keys, &me, device_id, tokio::time::sleep, &mut found).await;
    if keep_profile_keys(store, db, found).await > 0 {
        pictures.notify_one();
    }
    result.map(Some)
}

/// Keeps the contacts' profile keys their records carry in presage's store (`profile_keys`),
/// where a contact sync from the phone, which rewrites the contacts without them, leaves them be.
/// A contact whose key is new here has its picture looked for again; returns how many. A key
/// that couldn't be kept has every record read once more at the next sync (theirs count as read).
pub(crate) async fn keep_profile_keys(store: &SqliteStore, db: &ProjectionDb, found: Vec<(String, [u8; 32])>) -> usize {
    let mut store = store.clone();
    let (mut renewed, mut failed) = (0, false);
    for (chat, key) in found {
        let Some(aci) = chat.strip_prefix("c:").and_then(|a| Uuid::parse_str(a).ok()) else {
            continue;
        };
        let kept = match store.profile_key(&Aci::from(aci).into()).await {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!(chat = %db.opaque_id(&chat), error = %e, "a contact's profile key couldn't be read");
                failed = true;
                continue;
            }
        };
        if kept.is_some_and(|k| k.get_bytes() == key) {
            continue;
        }
        if let Err(e) = store.upsert_profile_key(&aci, ProfileKey::create(key)).await {
            tracing::warn!(chat = %db.opaque_id(&chat), error = %e, "a contact's profile key couldn't be kept");
            failed = true;
            continue;
        }
        match db.set_avatar_checked(&chat, 0).await {
            Ok(()) => renewed += 1,
            // the key is kept: the daily look finds it
            Err(e) => {
                tracing::warn!(chat = %db.opaque_id(&chat), error = %e, "a chat's picture couldn't be asked for again")
            }
        }
    }
    if failed {
        if let Err(e) = db.mark_storage_details_read(false).await {
            tracing::warn!(error = %e, "the storage records couldn't be marked to read again");
        }
    }
    renewed
}

/// What one sync's result means: the events for the app, and whether to tell our other devices
/// that the storage changed (we wrote).
pub(crate) fn effects(result: &Result<Option<RunOutcome>, StorageError>) -> (Vec<CoreEvent>, bool) {
    match result {
        Ok(None) => (vec![], false),
        Ok(Some(out)) => {
            let events = if out.pulled.chats_changed {
                vec![CoreEvent::ConversationsChanged]
            } else {
                vec![]
            };
            (events, out.pushed.as_ref().is_some_and(|p| p.written > 0))
        }
        Err(e) => {
            let why = match e {
                StorageError::Conflict => "another device kept writing; it will be tried again at the next sync".into(),
                e => e.to_string(),
            };
            let message = format!("Syncing chat settings with the phone failed: {why}");
            // a pull may have applied the phone's changes before the failure: refresh anyway
            (
                vec![CoreEvent::ConversationsChanged, CoreEvent::Error { message }],
                false,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use presage::libsignal_service::content::DataMessage;

    fn sync(content: sync_message::Content) -> ContentBody {
        ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(content),
            ..Default::default()
        })
    }

    #[test]
    fn only_the_storage_manifest_fetch_latest_counts() {
        let fetch = |t: sync_message::fetch_latest::Type| {
            sync(sync_message::Content::FetchLatest(sync_message::FetchLatest {
                r#type: Some(t as i32),
            }))
        };
        assert!(is_storage_fetch_latest(&fetch(
            sync_message::fetch_latest::Type::StorageManifest
        )));
        assert!(!is_storage_fetch_latest(&fetch(
            sync_message::fetch_latest::Type::LocalProfile
        )));
        assert!(!is_storage_fetch_latest(&sync(sync_message::Content::Sent(
            Default::default()
        ))));
        assert!(!is_storage_fetch_latest(&ContentBody::DataMessage(
            DataMessage::default()
        )));
    }

    fn outcome(chats_changed: bool, written: usize) -> RunOutcome {
        RunOutcome {
            pulled: sync::PullOutcome {
                applied: 1,
                chats_changed,
                version: 4,
            },
            pushed: Some(sync::PushOutcome {
                written,
                skipped_no_record: 0,
            }),
        }
    }

    #[test]
    fn a_sync_announces_what_changed_and_tells_the_phone_after_a_write() {
        assert_eq!(effects(&Ok(None)), (vec![], false));
        assert_eq!(effects(&Ok(Some(outcome(false, 0)))), (vec![], false));
        assert_eq!(
            effects(&Ok(Some(outcome(true, 2)))),
            (vec![CoreEvent::ConversationsChanged], true)
        );
    }

    #[test]
    fn a_failed_sync_still_refreshes_the_list_and_says_why() {
        // a pull may have applied the phone's changes before the failure
        let (events, nudge) = effects(&Err(StorageError::Network("offline".into())));
        assert!(!nudge);
        assert_eq!(events[0], CoreEvent::ConversationsChanged);
        assert!(matches!(&events[1], CoreEvent::Error { message } if message.ends_with("offline")));
        let (events, _) = effects(&Err(StorageError::Conflict));
        assert!(matches!(&events[1], CoreEvent::Error { message } if message.contains("next sync")));
    }

    #[test]
    fn a_keys_sync_is_recognised() {
        assert!(is_keys_sync(&sync(sync_message::Content::Keys(Default::default()))));
        assert!(!is_keys_sync(&sync(sync_message::Content::Sent(Default::default()))));
        assert!(!is_keys_sync(&ContentBody::DataMessage(DataMessage::default())));
    }
}
