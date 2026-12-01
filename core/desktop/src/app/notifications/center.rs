//! macOS's notifications, posted to `UNUserNotificationCenter` here rather than through GPUI, whose
//! actions are buttons only and which sets no sound and no thread: a box to reply in, the system's
//! sound, and a chat's grouped in its thread. Only from Hush.app: the center needs a bundle
//! (`cargo run`'s bare program shows none). They outlast Hush: a click relaunches it.

use super::{Response, ACCEPT, DECLINE, MARK_READ, REPLY};

/// What was done with our notification `tag`: `action` is the button's id, or the system's for a
/// click on the notification (its dismissal isn't asked for: it would read as a click); `typed`,
/// what was typed into Reply.
fn response(tag: String, action: String, typed: Option<String>) -> Response {
    let action = [REPLY, MARK_READ, ACCEPT, DECLINE]
        .contains(&action.as_str())
        .then_some(action);
    Response {
        tag,
        action,
        text: typed,
    }
}

#[cfg(not(test))]
pub(super) use system::{dismiss, show, start};

// in macOS tests too: only the center needs the bundle
#[cfg(target_os = "macos")]
mod system {
    use std::cell::{Cell, RefCell};

    use block2::{DynBlock, RcBlock};
    use futures::channel::mpsc::UnboundedSender;
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread as _, DefinedClass as _};
    use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSSet, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
        UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
        UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse, UNNotificationSound,
        UNTextInputNotificationAction, UNTextInputNotificationResponse, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    use super::super::{group, Buttons, Posted, Response, ACCEPT, DECLINE, MARK_READ, REPLY};
    use super::response;

    /// The category of a notification with its content shown (a message's or a reaction's): Reply
    /// and Mark as Read.
    const MESSAGE: &str = "message";
    /// The category of a call's ring: Accept and Decline.
    const CALL: &str = "call";

    struct Center {
        center: Retained<UNUserNotificationCenter>,
        /// The center's delegate is weak: kept here for the app's life.
        _delegate: Retained<Delegate>,
        /// Permission was asked for (at the first notification, as GPUI asked).
        asked: Cell<bool>,
    }

    thread_local! {
        /// Shown and taken back from the main thread only.
        static CENTER: RefCell<Option<Center>> = const { RefCell::new(None) };
    }

    /// Clicks on notifications, and what was typed into them, are told to `used`.
    pub fn start(used: UnboundedSender<Response>) {
        // the center aborts a process that isn't an app bundle, as GPUI checks
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return tracing::info!("no notifications: not run from Hush.app");
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let delegate = Delegate::new(used);
        // the center keeps one delegate: ours replaces GPUI's (gpui-component's init has GPUI set
        // it, once), so this runs after `gpui_kit::init`; GPUI's own notifications, whose
        // categories would replace ours, aren't shown outside tests
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        center.setNotificationCategories(&NSSet::from_retained_slice(&[message(), call()]));
        CENTER.set(Some(Center {
            center,
            _delegate: delegate,
            asked: Cell::new(false),
        }));
    }

    /// Reply, a box with Send, and Mark as Read: neither brings a running Hush to the front.
    pub(super) fn message() -> Retained<UNNotificationCategory> {
        let reply =
            UNTextInputNotificationAction::actionWithIdentifier_title_options_textInputButtonTitle_textInputPlaceholder(
                &NSString::from_str(REPLY),
                &NSString::from_str("Reply"),
                UNNotificationActionOptions::empty(),
                &NSString::from_str("Send"),
                &NSString::from_str("Message"),
            );
        let mark_read = UNNotificationAction::actionWithIdentifier_title_options(
            &NSString::from_str(MARK_READ),
            &NSString::from_str("Mark as Read"),
            UNNotificationActionOptions::empty(),
        );
        UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
            &NSString::from_str(MESSAGE),
            &NSArray::from_retained_slice(&[Retained::into_super(reply), mark_read]),
            &NSArray::new(),
            UNNotificationCategoryOptions::empty(),
        )
    }

    /// Accept brings Hush to the front, where the call is; Decline doesn't.
    pub(super) fn call() -> Retained<UNNotificationCategory> {
        let button = |id: &str, title: &str, options| {
            UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(id),
                &NSString::from_str(title),
                options,
            )
        };
        UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
            &NSString::from_str(CALL),
            &NSArray::from_retained_slice(&[
                button(ACCEPT, "Accept", UNNotificationActionOptions::Foreground),
                button(DECLINE, "Decline", UNNotificationActionOptions::Destructive),
            ]),
            &NSArray::new(),
            UNNotificationCategoryOptions::empty(),
        )
    }

    pub fn show(n: Posted) {
        CENTER.with_borrow(|center| {
            let Some(center) = center else { return };
            if !center.asked.replace(true) {
                ask(&center.center);
            }
            let shown = RcBlock::new(|error: *mut NSError| {
                // SAFETY: when not null, a valid NSError for the call
                if let Some(e) = unsafe { error.as_ref() } {
                    tracing::warn!(error = %e.localizedDescription(), "showing a notification failed");
                }
            });
            center
                .center
                .addNotificationRequest_withCompletionHandler(&request(&n), Some(&shown));
        });
    }

    /// With the system's sound, in its chat's thread (its opaque id, which starts the tag: a chat's
    /// notifications group together, its "Reply not sent" too), and in the category of its buttons.
    /// Its id is the tag: a newer one with the same tag replaces it, and it is taken back by it.
    pub(super) fn request(n: &Posted) -> Retained<UNNotificationRequest> {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&n.title));
        content.setBody(&NSString::from_str(&n.body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        content.setThreadIdentifier(&NSString::from_str(group(&n.tag)));
        match n.buttons {
            Buttons::None => {}
            Buttons::Message => content.setCategoryIdentifier(&NSString::from_str(MESSAGE)),
            Buttons::Call => content.setCategoryIdentifier(&NSString::from_str(CALL)),
        }
        // no trigger: now
        UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&n.tag), &content, None)
    }

    /// Banners and the sound; macOS asks once per bundle id (Hush.app's is the Mac app's).
    fn ask(center: &UNUserNotificationCenter) {
        let answered = RcBlock::new(|granted: Bool, error: *mut NSError| {
            // SAFETY: when not null, a valid NSError for the call
            if let Some(e) = unsafe { error.as_ref() } {
                tracing::warn!(error = %e.localizedDescription(), "asking to show notifications failed");
            } else if !granted.as_bool() {
                tracing::info!("notifications are turned off for Hush in System Settings");
            }
        });
        let wanted = UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound;
        center.requestAuthorizationWithOptions_completionHandler(wanted, &answered);
    }

    /// Also one shown before the app last started: the system keeps them by tag.
    pub fn dismiss(tag: &str) {
        CENTER.with_borrow(|center| {
            let Some(center) = center else { return };
            let tags = NSArray::from_retained_slice(&[NSString::from_str(tag)]);
            center.center.removePendingNotificationRequestsWithIdentifiers(&tags);
            center.center.removeDeliveredNotificationsWithIdentifiers(&tags);
        });
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and `Delegate` doesn't implement Drop.
        #[unsafe(super(NSObject))]
        #[ivars = UnboundedSender<Response>]
        pub(super) struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            // a click, a button or a reply typed in, told on a thread of the system's
            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn received(
                &self,
                _center: &UNUserNotificationCenter,
                r: &UNNotificationResponse,
                done: &DynBlock<dyn Fn()>,
            ) {
                let tag = r.notification().request().identifier().to_string();
                let typed = r.downcast_ref::<UNTextInputNotificationResponse>();
                let typed = typed.map(|t| t.userText().to_string());
                // the app quit: none to tell
                let _ = self.ivars().unbounded_send(response(tag, r.actionIdentifier().to_string(), typed));
                done.call(());
            }

            // shown, with the sound, also while Hush is the active app (its window minimized, or
            // the screen locked): Hush posts none while its window is in front
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn presented(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                let shown = UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound;
                done.call((shown,));
            }
        }
    );

    impl Delegate {
        pub(super) fn new(used: UnboundedSender<Response>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(used);
            // SAFETY: NSObject's `init` is its designated initializer
            unsafe { msg_send![super(this), init] }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{asked, Asked};
    use super::response;

    #[test]
    fn a_click_mark_as_read_and_a_reply_ask_what_they_ask_on_the_other_systems() {
        let asks =
            |action: &str, typed: Option<&str>| asked(&response("t".into(), action.into(), typed.map(Into::into)));
        assert_eq!(
            asks("com.apple.UNNotificationDefaultActionIdentifier", None),
            Some(Asked::Open)
        );
        assert_eq!(asks("mark-read", None), Some(Asked::MarkRead));
        assert_eq!(asks("accept", None), Some(Asked::Accept));
        assert_eq!(asks("decline", None), Some(Asked::Decline));
        assert_eq!(
            asks("reply", Some(" on my way\n")),
            Some(Asked::Reply(Some("on my way".into())))
        );
        assert_eq!(asks("reply", Some("")), None, "Send with nothing typed");
        assert_eq!(asks("reply", None), Some(Asked::Reply(None)), "said as not sent");
    }

    /// The system's objects, made as Hush.app makes them.
    #[cfg(target_os = "macos")]
    mod objects {
        use objc2::sel;
        use objc2_foundation::NSObjectProtocol as _;
        use objc2_user_notifications::{UNNotificationActionOptions, UNTextInputNotificationAction};

        use super::super::super::{reply_failed_tag, Buttons, Posted};
        use super::super::system::{call, dismiss, message, request, show, start, Delegate};

        fn posted(tag: &str, buttons: Buttons) -> Posted {
            Posted {
                tag: tag.into(),
                title: "Ana in Family".into(),
                body: "a < b & c".into(),
                buttons,
                chat_name: Some("Family".into()),
            }
        }

        #[test]
        fn a_notification_plays_the_sound_groups_in_its_chat_and_goes_by_its_tag() {
            let message = request(&posted("chat-1|ana-1|1|", Buttons::Message));
            let content = message.content();
            assert_eq!(
                message.identifier().to_string(),
                "chat-1|ana-1|1|",
                "replaced and taken back by it"
            );
            assert_eq!(content.body().to_string(), "a < b & c", "plain text: nothing escaped");
            assert!(content.sound().is_some());
            assert_eq!(content.threadIdentifier().to_string(), "chat-1");
            assert_eq!(content.categoryIdentifier().to_string(), "message");
            let reaction = request(&posted("chat-1|me-1|2|ana-1|👍", Buttons::Message));
            assert_eq!(reaction.content().threadIdentifier().to_string(), "chat-1");
            let failed = request(&posted(&reply_failed_tag("chat-1|ana-1|1|"), Buttons::None));
            assert_eq!(
                failed.content().threadIdentifier().to_string(),
                "chat-1",
                "with its chat's"
            );
            assert_eq!(failed.content().categoryIdentifier().to_string(), "", "no buttons");
            let ring = request(&posted("chat-1|call", Buttons::Call));
            assert_eq!(ring.content().categoryIdentifier().to_string(), "call");
        }

        #[test]
        fn a_rings_accept_brings_hush_up_and_its_decline_doesnt() {
            let category = call();
            assert_eq!(category.identifier().to_string(), "call");
            let actions = category.actions().to_vec();
            let ids: Vec<_> = actions.iter().map(|a| a.identifier().to_string()).collect();
            assert_eq!(ids, ["accept", "decline"]);
            let foreground = UNNotificationActionOptions::Foreground;
            assert!(actions[0].options().contains(foreground));
            assert!(!actions[1].options().contains(foreground));
        }

        #[test]
        fn reply_takes_text_and_neither_button_brings_hush_up() {
            let category = message();
            assert_eq!(category.identifier().to_string(), "message");
            let actions = category.actions().to_vec();
            let ids: Vec<_> = actions.iter().map(|a| a.identifier().to_string()).collect();
            assert_eq!(ids, ["reply", "mark-read"]);
            let foreground = UNNotificationActionOptions::Foreground;
            assert!(actions.iter().all(|a| !a.options().contains(foreground)));
            let reply = actions[0].downcast_ref::<UNTextInputNotificationAction>();
            assert_eq!(
                reply.map(|r| r.textInputButtonTitle().to_string()).as_deref(),
                Some("Send")
            );
        }

        #[test]
        fn outside_hush_app_nothing_shows_and_nothing_aborts() {
            // a test has no bundle id, as `cargo run`'s program: the center would abort it
            let (used, mut heard) = futures::channel::mpsc::unbounded();
            start(used);
            show(posted("chat-1|ana-1|1|", Buttons::Message));
            dismiss("chat-1|ana-1|1|");
            assert!(heard.try_recv().is_err_and(|e| e.is_closed()), "nothing kept to tell");
        }

        /// A selector the protocol lacks fails here, in a debug build.
        #[test]
        fn the_delegate_answers_both_of_the_centers_calls() {
            let (used, _) = futures::channel::mpsc::unbounded();
            let delegate = Delegate::new(used);
            assert!(delegate.respondsToSelector(
                sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:)
            ));
            assert!(delegate
                .respondsToSelector(sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:)));
        }
    }
}
