//! Linux's (and the BSDs') freedesktop notifications over D-Bus, sent here rather than through
//! GPUI, which can't take a reply typed in, ask for a sound or take one back: Reply where the
//! server takes a reply typed in (`inline-reply`: KDE Plasma; not GNOME, where a click opens the
//! chat, ready to type), the sound named for a message come in, and one with the same tag
//! replacing the older. The specification has no grouping: the shade lists them under the app.
//! This run's are closed once Hush quits (`clear`).

use std::collections::HashMap;

use super::{Buttons, Response, ACCEPT, DECLINE, MARK_READ, REPLY};

/// The action a server with the `inline-reply` capability shows as a box to reply in.
const INLINE_REPLY: &str = "inline-reply";

/// A notification's actions as the server takes them, each key then label: a click, and a
/// message's Reply (if the server takes one typed in) and Mark as Read, or a ring's Accept and
/// Decline.
fn actions(buttons: Buttons, reply: bool) -> Vec<&'static str> {
    let mut actions = vec!["default", "Open"];
    match buttons {
        Buttons::None => {}
        Buttons::Message => {
            if reply {
                actions.extend([INLINE_REPLY, "Reply"]);
            }
            actions.extend([MARK_READ, "Mark as Read"]);
        }
        Buttons::Call => actions.extend([ACCEPT, "Accept", DECLINE, "Decline"]),
    }
    actions
}

/// What the server's signal `member` says was done with our notification `tag`, from what it said
/// (an action's key, or the reply typed).
fn response(member: &str, tag: String, said: String) -> Option<Response> {
    let (action, text) = match member {
        "ActionInvoked" if said == "default" => (None, None),
        // the reply comes as `NotificationReplied`
        "ActionInvoked" if said == INLINE_REPLY => return None,
        "ActionInvoked" => (Some(said), None),
        "NotificationReplied" => (Some(REPLY.to_owned()), Some(said)),
        _ => return None,
    };
    Some(Response { tag, action, text })
}

/// The server's id of each of ours on show, by tag: this run's only.
#[derive(Default)]
struct Live(HashMap<String, u32>);

impl Live {
    /// The id a newer one with the same tag replaces on screen; 0 for none.
    fn replaces(&self, tag: &str) -> u32 {
        self.0.get(tag).copied().unwrap_or(0)
    }

    fn shown(&mut self, tag: String, id: u32) {
        self.0.insert(tag, id);
    }

    /// The server closed it: clicked, dismissed or expired.
    fn closed(&mut self, id: u32) {
        self.0.retain(|_, shown| *shown != id);
    }

    fn tag_of(&self, id: u32) -> Option<String> {
        self.0
            .iter()
            .find(|(_, shown)| **shown == id)
            .map(|(tag, _)| tag.clone())
    }

    /// Its id, to close it.
    fn take(&mut self, tag: &str) -> Option<u32> {
        self.0.remove(tag)
    }

    /// Every id on show, to close them: Hush quits.
    fn take_all(&mut self) -> Vec<u32> {
        self.0.drain().map(|(_, id)| id).collect()
    }
}

#[cfg(not(test))]
pub(super) use bus::{clear, dismiss, show, start};

#[cfg(not(test))]
mod bus {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
    use futures::future::Either;
    use futures::{stream, StreamExt as _};
    use zbus::zvariant::Value;

    use super::super::{Buttons, Posted, Response};
    use super::Live;

    enum Ask {
        Show(Posted),
        Dismiss(String),
        Clear,
    }

    thread_local! {
        /// Asked from the main thread only.
        static ASKS: RefCell<Option<UnboundedSender<Ask>>> = const { RefCell::new(None) };
    }

    /// Talks to the notification server from a thread of its own, over one connection: clicks on
    /// notifications, and what was typed into them, are told to `used`.
    pub fn start(used: UnboundedSender<Response>) {
        let (asks, asked) = unbounded();
        let started = std::thread::Builder::new().name("notifications".into()).spawn(move || {
            if let Err(e) = zbus::block_on(serve(asked, used)) {
                tracing::warn!(error = %e, "no notifications");
            }
        });
        match started {
            Ok(_) => ASKS.set(Some(asks)),
            Err(e) => tracing::warn!(error = %e, "no notifications"),
        }
    }

    pub fn show(n: Posted) {
        ask(Ask::Show(n));
    }

    /// Only one shown in this run: the server's ids of earlier ones aren't known.
    pub fn dismiss(tag: &str) {
        ask(Ask::Dismiss(tag.to_owned()));
    }

    /// Hush quits: this run's are closed while the core stops, not waited for.
    pub fn clear() {
        ask(Ask::Clear);
    }

    fn ask(ask: Ask) {
        ASKS.with_borrow(|asks| {
            if let Some(asks) = asks {
                // the thread ended: said when it did
                let _ = asks.unbounded_send(ask);
            }
        });
    }

    async fn serve(asked: UnboundedReceiver<Ask>, used: UnboundedSender<Response>) -> zbus::Result<()> {
        let bus = zbus::Connection::session().await?;
        let server = zbus::Proxy::new(
            &bus,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await?;
        // none read (no server yet, at login): each notification says if it fails
        let capabilities: Vec<String> = server.call("GetCapabilities", &()).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the notification server's capabilities didn't read");
            vec![]
        });
        let reply = capabilities.iter().any(|c| c == super::INLINE_REPLY);
        // other people's words stay words
        let markup = capabilities.iter().any(|c| c == "body-markup");
        let signals = server.receive_all_signals().await?;
        let mut live = Live::default();
        let mut events = stream::select(asked.map(Either::Left), signals.map(Either::Right));
        while let Some(event) = events.next().await {
            match event {
                Either::Left(Ask::Show(n)) => {
                    let replaces = live.replaces(&n.tag);
                    let actions = super::actions(n.buttons, reply);
                    let mut hints = HashMap::from([
                        ("sound-name", Value::from("message-new-instant")),
                        ("category", Value::from("im.received")),
                    ]);
                    // critical: a ring stays on screen until it's answered or taken back
                    if n.buttons == Buttons::Call {
                        hints.insert("urgency", Value::from(2_u8));
                    }
                    let text = if markup { super::super::escape(&n.body) } else { n.body };
                    let body = (
                        "Hush",
                        replaces,
                        "",
                        n.title.as_str(),
                        text.as_str(),
                        actions,
                        hints,
                        -1_i32,
                    );
                    match server.call::<_, _, u32>("Notify", &body).await {
                        Ok(id) => live.shown(n.tag, id),
                        Err(e) => tracing::warn!(error = %e, "showing a notification failed"),
                    }
                }
                Either::Left(Ask::Dismiss(tag)) => {
                    if let Some(id) = live.take(&tag) {
                        close(&server, id).await;
                    }
                }
                Either::Left(Ask::Clear) => {
                    for id in live.take_all() {
                        close(&server, id).await;
                    }
                }
                Either::Right(signal) => {
                    let header = signal.header();
                    let Some(member) = header.member().map(|m| m.as_str()) else {
                        continue;
                    };
                    if member == "NotificationClosed" {
                        if let Ok((id, _reason)) = signal.body().deserialize::<(u32, u32)>() {
                            live.closed(id);
                        }
                        continue;
                    }
                    let (id, said) = match signal.body().deserialize::<(u32, String)>() {
                        Ok(said) => said,
                        // a click or a reply lost: said, though maybe another app's
                        Err(e) if matches!(member, "ActionInvoked" | "NotificationReplied") => {
                            tracing::warn!(error = %e, "a notification's click didn't read");
                            continue;
                        }
                        // a signal of another shape
                        Err(_) => continue,
                    };
                    // another app's, or one from an earlier run
                    let Some(tag) = live.tag_of(id) else { continue };
                    let Some(response) = super::response(member, tag, said) else {
                        continue;
                    };
                    if used.unbounded_send(response).is_err() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn close(server: &zbus::Proxy<'_>, id: u32) {
        if let Err(e) = server.call::<_, _, ()>("CloseNotification", &(id,)).await {
            tracing::warn!(error = %e, "taking a notification back failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{actions, response, Buttons, Live, INLINE_REPLY};

    #[test]
    fn reply_is_offered_only_where_the_server_takes_one_typed_in_and_only_with_the_content_shown() {
        let open = ["default", "Open"];
        let mark_read = ["mark-read", "Mark as Read"];
        assert_eq!(
            actions(Buttons::Message, true),
            [&open[..], &[INLINE_REPLY, "Reply"], &mark_read].concat()
        );
        assert_eq!(actions(Buttons::Message, false), [open, mark_read].concat());
        assert_eq!(actions(Buttons::None, true), open);
        let ring = ["accept", "Accept", "decline", "Decline"];
        assert_eq!(actions(Buttons::Call, true), [&open[..], &ring].concat());
    }

    #[test]
    fn the_servers_signals_read_as_a_click_mark_as_read_or_the_reply_typed() {
        let told =
            |member: &str, said: &str| response(member, "t".into(), said.into()).map(|r| (r.tag, r.action, r.text));
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(told("ActionInvoked", "default"), Some(("t".into(), None, None)));
        assert_eq!(
            told("ActionInvoked", "mark-read"),
            Some(("t".into(), some("mark-read"), None))
        );
        assert_eq!(
            told("NotificationReplied", "on my way"),
            Some(("t".into(), some("reply"), some("on my way")))
        );
        assert_eq!(told("ActionInvoked", INLINE_REPLY), None);
        assert_eq!(told("ActivationToken", "x11:42"), None);
    }

    #[test]
    fn the_servers_ids_follow_what_is_on_show() {
        let mut live = Live::default();
        live.shown("a".into(), 1);
        live.shown("b".into(), 2);
        assert_eq!(live.replaces("a"), 1, "a newer one with the same tag replaces it");
        assert_eq!(live.replaces("new"), 0);
        assert_eq!(live.tag_of(2).as_deref(), Some("b"));
        assert_eq!(live.tag_of(9), None, "another app's");
        live.closed(2);
        assert_eq!(live.tag_of(2), None);
        assert_eq!(live.take("a"), Some(1));
        assert_eq!(live.take("a"), None, "once");
    }

    #[test]
    fn quitting_closes_exactly_the_ones_on_show() {
        let mut live = Live::default();
        for (tag, id) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
            live.shown(tag.into(), id);
        }
        live.closed(2);
        assert_eq!(live.take("c"), Some(3));
        let mut closing = live.take_all();
        closing.sort();
        assert_eq!(closing, [1, 4]);
        assert!(live.take_all().is_empty(), "once");
    }
}
