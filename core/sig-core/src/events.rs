use crate::projection::db::Applied;
use crate::projection::{ChatEventKind, MessageKey, Op};

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionState {
    Connecting,
    Online,
    Offline,
    /// Not linked to a phone (never linked, or linking failed).
    Unlinked,
}

/// Everything the core tells the app, delivered on the core thread through `EventListener`.
#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    /// Show this `sgnl://linkdevice?…` URL as a QR code for the phone to scan.
    LinkUrl {
        url: String,
    },
    Linked,
    /// The server queue is drained: the app is caught up.
    Ready,
    ConversationsChanged,
    /// A story came, or its file changed: reload `stories`.
    StoriesChanged,
    MessageChanged {
        conversation_id: String,
        key: MessageKey,
    },
    /// A disappearing message's timer ran out: it is gone, with its notifications.
    MessageExpired {
        conversation_id: String,
        key: MessageKey,
    },
    Typing {
        conversation_id: String,
        who: String,
        started: bool,
    },
    /// Someone's message arrived while we are live (not while catching up after being offline):
    /// worth a notification. Also comes with `MessageChanged`.
    NewMessage {
        conversation_id: String,
        key: MessageKey,
    },
    /// Someone reacted to one of our messages, live.
    NewReaction {
        conversation_id: String,
        target: MessageKey,
        reactor: String,
        emoji: String,
    },
    /// Something was added to a chat's timeline that isn't a message (`Client::chat_events`);
    /// a `GroupCall` comes with each word of its call (someone joined or left), shown once.
    ChatEventAdded {
        conversation_id: String,
        kind: ChatEventKind,
    },
    /// How the history import is doing. `done`/`total` are bytes while `Downloading` (total 0
    /// until known), imported items while `Importing` (total 0: unknown).
    HistoryProgress {
        stage: crate::history::HistoryStage,
        done: u64,
        total: u64,
    },
    /// A 1:1 call changed state. `conversation_id` is the peer's chat; `reason` is set for
    /// `Ended`.
    CallChanged {
        conversation_id: String,
        phase: crate::calls::CallPhase,
        reason: Option<crate::calls::CallEnd>,
    },
    /// A group's call rings us, or its ring stopped (`state`). `ring_id` names the ring, for
    /// `Client::decline_group_ring`.
    GroupRing {
        conversation_id: String,
        ring_id: i64,
        sender_aci: String,
        state: crate::calls::GroupRingState,
    },
    /// A group's call we're in (or joining, or just left) changed: all of it, as it is now.
    GroupCallChanged {
        conversation_id: String,
        call: crate::calls::GroupCall,
    },
    /// A message's file was added or changed state (downloading, ready, failed).
    AttachmentChanged {
        conversation_id: String,
        message: MessageKey,
        id: i64,
    },
    Connection {
        state: ConnectionState,
    },
    Error {
        message: String,
    },
}

pub trait EventListener: Send + Sync {
    fn on_event(&self, event: CoreEvent);
}

pub fn from_applied(a: Applied) -> CoreEvent {
    match a {
        Applied::MessageChanged { conversation_id, key } => CoreEvent::MessageChanged { conversation_id, key },
        Applied::Typing {
            conversation_id,
            who,
            started,
        } => CoreEvent::Typing {
            conversation_id,
            who,
            started,
        },
        Applied::AttachmentChanged {
            conversation_id,
            message,
            id,
        } => CoreEvent::AttachmentChanged {
            conversation_id,
            message,
            id,
        },
        Applied::ChatEvent { conversation_id, kind } => CoreEvent::ChatEventAdded { conversation_id, kind },
        Applied::ConversationsChanged => CoreEvent::ConversationsChanged,
        Applied::StoriesChanged => CoreEvent::StoriesChanged,
    }
}

/// The notification-worthy event of an op that was just applied (`applied` is what it changed),
/// if any: a new message from someone else, or someone's reaction to our message.
pub fn alert(op: &Op, applied: &[Applied], me: &str) -> Option<CoreEvent> {
    let conversation_id = applied.iter().find_map(|a| match a {
        Applied::MessageChanged { conversation_id, .. } => Some(conversation_id.clone()),
        Applied::Typing { .. }
        | Applied::AttachmentChanged { .. }
        | Applied::ChatEvent { .. }
        | Applied::ConversationsChanged
        | Applied::StoriesChanged => None,
    })?;
    match op {
        Op::InsertMessage(m) if !m.is_outgoing && m.author != me => Some(CoreEvent::NewMessage {
            conversation_id,
            key: m.key(),
        }),
        Op::React {
            target,
            reactor,
            emoji: Some(emoji),
        } if target.author == me && reactor != me && may_react_in(&conversation_id, reactor) => {
            Some(CoreEvent::NewReaction {
                conversation_id,
                target: target.clone(),
                reactor: reactor.clone(),
                emoji: emoji.clone(),
            })
        }
        _ => None,
    }
}

/// A reaction names its target only by author and time, so it could point at our message in a
/// chat with someone else; a notification would then show those words. In a 1:1 chat only its
/// contact may react. (Group membership isn't known here; reacting in a group takes one of its
/// message timestamps, which only members receive.)
fn may_react_in(conversation_id: &str, reactor: &str) -> bool {
    match conversation_id.strip_prefix("c:") {
        Some(contact) => contact == reactor,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::{Message, MessageStatus, Op};

    const ME: &str = "me";

    fn incoming(author: &str, outgoing: bool) -> Op {
        Op::InsertMessage(Message {
            conversation_id: "c:alice".into(),
            author: author.into(),
            sent_at: 5,
            received_at: 5,
            ranges: vec![],
            body: Some("hi".into()),
            is_outgoing: outgoing,
            status: MessageStatus::Delivered,
            edited: false,
            deleted: false,
            quote: None,
            kind: crate::projection::MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        })
    }

    fn changed(sent_at: i64, author: &str) -> Vec<Applied> {
        vec![Applied::MessageChanged {
            conversation_id: "c:alice".into(),
            key: MessageKey {
                author: author.into(),
                sent_at,
            },
        }]
    }

    #[test]
    fn new_messages_from_others_alert_once_stored() {
        assert_eq!(
            alert(&incoming("alice", false), &changed(5, "alice"), ME),
            Some(CoreEvent::NewMessage {
                conversation_id: "c:alice".into(),
                key: MessageKey {
                    author: "alice".into(),
                    sent_at: 5
                }
            })
        );
        // a duplicate changed nothing; our own (sent from the phone) never alerts
        assert_eq!(alert(&incoming("alice", false), &[], ME), None);
        assert_eq!(alert(&incoming(ME, true), &changed(5, ME), ME), None);
    }

    #[test]
    fn reactions_alert_only_on_our_messages_by_others() {
        let react = |target: &str, reactor: &str, emoji: Option<&str>| Op::React {
            target: MessageKey {
                author: target.into(),
                sent_at: 1,
            },
            reactor: reactor.into(),
            emoji: emoji.map(Into::into),
        };
        assert_eq!(
            alert(&react(ME, "alice", Some("👍")), &changed(1, ME), ME),
            Some(CoreEvent::NewReaction {
                conversation_id: "c:alice".into(),
                target: MessageKey {
                    author: ME.into(),
                    sent_at: 1
                },
                reactor: "alice".into(),
                emoji: "👍".into()
            })
        );
        assert_eq!(alert(&react(ME, "alice", None), &changed(1, ME), ME), None);
        // a reaction can't reach into a chat with someone else to show our words there
        let elsewhere = vec![Applied::MessageChanged {
            conversation_id: "c:bob".into(),
            key: MessageKey {
                author: ME.into(),
                sent_at: 1,
            },
        }];
        assert_eq!(alert(&react(ME, "alice", Some("👍")), &elsewhere, ME), None);
        assert_eq!(alert(&react("bob", "alice", Some("👍")), &changed(1, "bob"), ME), None);
        assert_eq!(alert(&react(ME, ME, Some("👍")), &changed(1, ME), ME), None);
        assert_eq!(alert(&react(ME, "alice", Some("👍")), &[], ME), None);
    }

    #[test]
    fn applied_maps_to_events() {
        let key = MessageKey {
            author: "a".into(),
            sent_at: 1,
        };
        let e = from_applied(Applied::MessageChanged {
            conversation_id: "c:a".into(),
            key: key.clone(),
        });
        assert_eq!(
            e,
            CoreEvent::MessageChanged {
                conversation_id: "c:a".into(),
                key
            }
        );
        let e = from_applied(Applied::Typing {
            conversation_id: "c:a".into(),
            who: "a".into(),
            started: true,
        });
        assert_eq!(
            e,
            CoreEvent::Typing {
                conversation_id: "c:a".into(),
                who: "a".into(),
                started: true
            }
        );
    }
}
