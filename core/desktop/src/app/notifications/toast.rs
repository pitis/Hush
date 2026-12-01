//! Windows' toasts, sent here rather than through GPUI, whose toasts are silent and have buttons
//! only: a box to reply in, the system's sound, and a chat's under its name in the notification
//! center (its header). None stays once Hush quits (`clear`).

use super::{escape, group, Buttons, Posted, ACCEPT, DECLINE, MARK_READ, REPLY};

/// A toast as Windows takes it: no `audio`, so the system's sound plays.
/// A ring is an incoming call's toast: it stays on screen, ringing, until answered or taken back.
pub(super) fn xml(n: &Posted) -> String {
    let mut xml = String::from(match n.buttons {
        Buttons::Call => r#"<toast scenario="incomingCall">"#,
        _ => "<toast>",
    });
    if let Some(name) = &n.chat_name {
        let chat = escape(group(&n.tag));
        xml += &format!(r#"<header id="{chat}" title="{}" arguments=""/>"#, escape(name));
    }
    xml += &format!(
        r#"<visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual>"#,
        escape(&n.title),
        escape(&n.body)
    );
    match n.buttons {
        Buttons::None => {}
        Buttons::Message => {
            xml += &format!(
                concat!(
                    r#"<actions><input id="{reply}" type="text" placeHolderContent="Message"/>"#,
                    r#"<action content="Send" arguments="{reply}" hint-inputId="{reply}"/>"#,
                    r#"<action content="Mark as Read" arguments="{mark_read}"/></actions>"#,
                ),
                reply = REPLY,
                mark_read = MARK_READ
            )
        }
        Buttons::Call => {
            xml += &format!(
                r#"<actions><action content="Accept" arguments="{ACCEPT}"/><action content="Decline" arguments="{DECLINE}"/></actions>"#
            )
        }
    }
    xml + "</toast>"
}

/// Windows takes tags of up to 64 characters: ours hashed, with a hash that stays the same in
/// every build (FNV-1a), so that one shown before the app last started is found by its tag.
fn id(tag: &str) -> String {
    let hash = tag.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

#[cfg(not(test))]
pub(super) use system::{clear, dismiss, show, start};

#[cfg(not(test))]
mod system {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use futures::channel::mpsc::UnboundedSender;
    use windows::core::{IInspectable, Interface as _, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::{IPropertyValue, TypedEventHandler};
    use windows::UI::Notifications::{
        ToastActivatedEventArgs, ToastFailedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier,
    };

    use super::super::{group, Posted, Response, APP_ID, REPLY};
    use super::id;

    struct Toasts {
        notifier: ToastNotifier,
        used: UnboundedSender<Response>,
        /// Those shown this run and not taken back, by tag: a toast let go may no longer tell its
        /// clicks, in the notification center too (as GPUI keeps them).
        shown: HashMap<String, ToastNotification>,
    }

    thread_local! {
        /// Shown and taken back from the main thread only.
        static TOASTS: RefCell<Option<Toasts>> = const { RefCell::new(None) };
    }

    /// Clicks on toasts, and what was typed into them, are told to `used`.
    pub fn start(used: UnboundedSender<Response>) {
        // an app not installed as a package is named to Windows in the registry, as GPUI's are
        let named = windows_registry::CURRENT_USER
            .create(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))
            .and_then(|key| key.set_string("DisplayName", "Hush"));
        if let Err(e) = named {
            tracing::warn!(error = %e, "notifications may not show: Hush isn't named to Windows");
        }
        match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID)) {
            Ok(notifier) => TOASTS.set(Some(Toasts {
                notifier,
                used,
                shown: HashMap::new(),
            })),
            Err(e) => tracing::warn!(error = %e, "no notifications"),
        }
    }

    pub fn show(n: Posted) {
        TOASTS.with_borrow_mut(|toasts| {
            let Some(toasts) = toasts else { return };
            if let Err(e) = toast(toasts, n) {
                tracing::warn!(error = %e, "showing a notification failed");
            }
        });
    }

    fn toast(toasts: &mut Toasts, n: Posted) -> windows::core::Result<()> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(super::xml(&n)))?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        // one with the same tag and group replaces it
        toast.SetTag(&HSTRING::from(id(&n.tag)))?;
        toast.SetGroup(&HSTRING::from(group(&n.tag)))?;
        let (used, tag) = (toasts.used.clone(), n.tag.clone());
        let clicked = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, arguments| {
            let arguments = arguments.as_ref().map(|a| a.cast::<ToastActivatedEventArgs>());
            let (action, text) = match arguments {
                Some(Ok(arguments)) => said(&arguments),
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "a notification's click didn't read");
                    (None, None)
                }
                None => (None, None),
            };
            // the app quit: none to tell
            let _ = used.unbounded_send(Response {
                tag: tag.clone(),
                action,
                text,
            });
            Ok(())
        });
        toast.Activated(&clicked)?;
        let failed = TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(|_, failed| {
            let code = failed.as_ref().and_then(|f| f.ErrorCode().ok());
            tracing::warn!(error = ?code, "Windows didn't show a notification");
            Ok(())
        });
        toast.Failed(&failed)?;
        toasts.notifier.Show(&toast)?;
        toasts.shown.insert(n.tag, toast);
        Ok(())
    }

    /// The button and what was typed: an action's arguments (the toast's own are empty).
    fn said(arguments: &ToastActivatedEventArgs) -> (Option<String>, Option<String>) {
        let action = match arguments.Arguments() {
            Ok(action) => Some(action.to_string()).filter(|a| !a.is_empty()),
            Err(e) => {
                tracing::warn!(error = %e, "a notification's button didn't read");
                None
            }
        };
        if action.as_deref() != Some(REPLY) {
            return (action, None);
        }
        let typed = || -> windows::core::Result<String> {
            let value = arguments.UserInput()?.Lookup(&HSTRING::from(REPLY))?;
            Ok(value.cast::<IPropertyValue>()?.GetString()?.to_string())
        };
        // none: said as a reply not sent
        let text = typed()
            .inspect_err(|e| tracing::warn!(error = %e, "a reply typed into a notification didn't read"))
            .ok();
        (action, text)
    }

    /// None of Hush's stays, on screen or in the notification center, earlier runs' too: Hush quits.
    pub fn clear() {
        TOASTS.with_borrow_mut(|toasts| {
            let Some(toasts) = toasts else { return };
            for (_, toast) in toasts.shown.drain() {
                // the history's clearing below says if that failed
                let _ = toasts.notifier.Hide(&toast);
            }
        });
        let cleared = ToastNotificationManager::History().and_then(|h| h.ClearWithId(&HSTRING::from(APP_ID)));
        if let Err(e) = cleared {
            tracing::warn!(error = %e, "Hush's notifications stayed after it quit");
        }
    }

    /// From the screen, and from the notification center by tag and group: also one shown before
    /// the app last started.
    pub fn dismiss(tag: &str) {
        TOASTS.with_borrow_mut(|toasts| {
            let Some(toasts) = toasts else { return };
            if let Some(toast) = toasts.shown.remove(tag) {
                // one no longer on screen: the history's removal below says if that failed
                let _ = toasts.notifier.Hide(&toast);
            }
        });
        let gone = ToastNotificationManager::History().and_then(|history| {
            let (tag, group) = (HSTRING::from(id(tag)), HSTRING::from(group(tag)));
            history.RemoveGroupedTagWithId(&tag, &group, &HSTRING::from(APP_ID))
        });
        if let Err(e) = gone {
            tracing::warn!(error = %e, "taking a notification back failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Buttons, Posted};
    use super::{id, xml};

    fn posted(buttons: Buttons, chat_name: Option<&str>) -> Posted {
        Posted {
            tag: "chat-1|ana-1|1|".into(),
            title: "Ana in Family & <Friends>".into(),
            body: r#"Say "hi""#.into(),
            buttons,
            chat_name: chat_name.map(Into::into),
        }
    }

    #[test]
    fn a_toast_has_a_box_to_reply_in_and_mark_as_read_with_its_content_shown() {
        assert_eq!(
            xml(&posted(Buttons::Message, Some("Family & <Friends>"))),
            concat!(
                r#"<toast><header id="chat-1" title="Family &amp; &lt;Friends&gt;" arguments=""/>"#,
                r#"<visual><binding template="ToastGeneric"><text>Ana in Family &amp; &lt;Friends&gt;</text>"#,
                r#"<text>Say &quot;hi&quot;</text></binding></visual>"#,
                r#"<actions><input id="reply" type="text" placeHolderContent="Message"/>"#,
                r#"<action content="Send" arguments="reply" hint-inputId="reply"/>"#,
                r#"<action content="Mark as Read" arguments="mark-read"/></actions></toast>"#,
            )
        );
    }

    #[test]
    fn a_toast_that_names_no_one_has_no_header_nor_buttons_and_plays_the_systems_sound() {
        let toast = xml(&posted(Buttons::None, None));
        assert!(toast.starts_with("<toast><visual>"), "{toast}");
        assert!(!toast.contains("<actions>"), "{toast}");
        assert!(!toast.contains("<audio"), "{toast}");
    }

    #[test]
    fn a_rings_toast_has_accept_and_decline() {
        let toast = xml(&posted(Buttons::Call, None));
        assert!(
            toast.starts_with(r#"<toast scenario="incomingCall">"#),
            "stays on screen: {toast}"
        );
        assert!(
            toast.ends_with(concat!(
                r#"<actions><action content="Accept" arguments="accept"/>"#,
                r#"<action content="Decline" arguments="decline"/></actions></toast>"#,
            )),
            "{toast}"
        );
    }

    #[test]
    fn a_toasts_tag_is_hashed_the_same_in_every_build() {
        // FNV-1a's published value for "a"
        assert_eq!(id("a"), "af63dc4c8601ec8c");
        let reaction = "0123456789abcdef|0123456789abcdef|1700000000000|0123456789abcdef|👍";
        assert_eq!(id(reaction).len(), 16, "within Windows' 64");
        assert_ne!(id(reaction), id("0123456789abcdef|0123456789abcdef|1700000000000|"));
    }
}
