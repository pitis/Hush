//! Windows' toasts, sent here rather than through GPUI, whose toasts are silent and have buttons
//! only: a box to reply in, the system's sound, and a chat's under its name in the notification
//! center (its header).

use super::{group, Posted, MARK_READ, REPLY};

/// A toast as Windows takes it: no `audio`, so the system's sound plays.
pub(super) fn xml(n: &Posted) -> String {
    let mut xml = String::from("<toast>");
    if let Some(name) = &n.chat_name {
        let chat = escape(group(&n.tag));
        xml += &format!(r#"<header id="{chat}" title="{}" arguments=""/>"#, escape(name));
    }
    xml += &format!(
        r#"<visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual>"#,
        escape(&n.title),
        escape(&n.body)
    );
    if n.actions {
        xml += &format!(
            concat!(
                r#"<actions><input id="{reply}" type="text" placeHolderContent="Message"/>"#,
                r#"<action content="Send" arguments="{reply}" hint-inputId="{reply}"/>"#,
                r#"<action content="Mark as Read" arguments="{mark_read}"/></actions>"#,
            ),
            reply = REPLY,
            mark_read = MARK_READ
        );
    }
    xml + "</toast>"
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(not(test))]
pub(super) use system::{dismiss, show, start};

#[cfg(not(test))]
mod system {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    use futures::channel::mpsc::UnboundedSender;
    use windows::core::{IInspectable, Interface as _, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::{IPropertyValue, TypedEventHandler};
    use windows::UI::Notifications::{
        ToastActivatedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier,
    };

    use super::super::{group, Posted, Response, APP_ID, REPLY};

    struct Toasts {
        notifier: ToastNotifier,
        used: UnboundedSender<Response>,
        /// Those on show, by tag: a toast let go may no longer tell its clicks (as GPUI keeps them).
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
        toast.SetTag(&id(&n.tag))?;
        toast.SetGroup(&HSTRING::from(group(&n.tag)))?;
        let (used, tag) = (toasts.used.clone(), n.tag.clone());
        let clicked = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, arguments| {
            let arguments = arguments
                .as_ref()
                .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok());
            let action = arguments.as_ref().and_then(|a| a.Arguments().ok());
            let action = action.map(|a| a.to_string()).filter(|a| !a.is_empty());
            let text = arguments.and_then(|a| a.UserInput().ok());
            let text = text.and_then(|typed| typed.Lookup(&HSTRING::from(REPLY)).ok());
            let text = text.and_then(|t| t.cast::<IPropertyValue>().ok()?.GetString().ok());
            let text = text.map(|t| t.to_string());
            // the app quit: none to tell
            let _ = used.unbounded_send(Response {
                tag: tag.clone(),
                action,
                text,
            });
            Ok(())
        });
        toast.Activated(&clicked)?;
        toasts.notifier.Show(&toast)?;
        toasts.shown.insert(n.tag, toast);
        Ok(())
    }

    /// From the notification center too, by tag and group: also one shown before the app last
    /// started.
    pub fn dismiss(tag: &str) {
        TOASTS.with_borrow_mut(|toasts| {
            if let Some(toasts) = toasts {
                toasts.shown.remove(tag);
            }
        });
        let history = ToastNotificationManager::History();
        let gone = history
            .and_then(|h| h.RemoveGroupedTagWithId(&id(tag), &HSTRING::from(group(tag)), &HSTRING::from(APP_ID)));
        if let Err(e) = gone {
            tracing::warn!(error = %e, "taking a notification back failed");
        }
    }

    /// Windows takes tags of up to 64 characters: ours hashed, the same in every run.
    fn id(tag: &str) -> HSTRING {
        let mut hash = DefaultHasher::new();
        tag.hash(&mut hash);
        HSTRING::from(format!("{:016x}", hash.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Posted;
    use super::xml;

    fn posted(actions: bool, chat_name: Option<&str>) -> Posted {
        Posted {
            tag: "chat-1|ana-1|1|".into(),
            title: "Ana in Family & <Friends>".into(),
            body: r#"Say "hi""#.into(),
            actions,
            chat_name: chat_name.map(Into::into),
        }
    }

    #[test]
    fn a_toast_has_a_box_to_reply_in_and_mark_as_read_with_its_content_shown() {
        assert_eq!(
            xml(&posted(true, Some("Family & <Friends>"))),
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
        let toast = xml(&posted(false, None));
        assert!(toast.starts_with("<toast><visual>"), "{toast}");
        assert!(!toast.contains("<actions>"), "{toast}");
        assert!(!toast.contains("<audio"), "{toast}");
    }
}
