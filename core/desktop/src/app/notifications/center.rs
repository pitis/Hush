//! macOS's notifications, posted to `UNUserNotificationCenter` here rather than through GPUI, whose
//! handler drops what was typed and which sets no sound and no thread: a box to reply in, the
//! system's sound, and a chat's grouped in its thread. Only from Hush.app: the center needs a
//! bundle (`cargo run`'s bare program shows none). They outlast Hush: a click relaunches it.

use super::{group, Posted, Response, MARK_READ, REPLY};

/// The category of a message's notification with its content shown: Reply and Mark as Read.
const MESSAGE: &str = "message";

/// The notification's thread, its chat's opaque id (a chat's notifications, its "Reply not sent"
/// too, group together), and with its content shown its category.
fn thread_and_category(n: &Posted) -> (&str, Option<&'static str>) {
    (group(&n.tag), n.actions.then_some(MESSAGE))
}

/// What was done with our notification `tag`: `action` is the button's id, or the system's for a
/// click on the notification (its dismissal isn't asked for); `typed`, what was typed into Reply.
fn response(tag: String, action: String, typed: Option<String>) -> Response {
    let action = [REPLY, MARK_READ].contains(&action.as_str()).then_some(action);
    Response {
        tag,
        action,
        text: typed,
    }
}

#[cfg(not(test))]
pub(super) use system::{dismiss, show, start};

// in macOS tests too, for its delegate's test
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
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

    use super::super::{Posted, Response, MARK_READ, REPLY};
    use super::{response, thread_and_category, MESSAGE};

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
        // it, once); GPUI's own notifications, whose categories would replace ours, aren't shown
        // outside tests
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        center.setNotificationCategories(&NSSet::from_retained_slice(&[message()]));
        CENTER.set(Some(Center {
            center,
            _delegate: delegate,
            asked: Cell::new(false),
        }));
    }

    /// Reply, a box with Send, and Mark as Read: neither brings Hush up.
    fn message() -> Retained<UNNotificationCategory> {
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

    pub fn show(n: Posted) {
        CENTER.with_borrow(|center| {
            let Some(center) = center else { return };
            if !center.asked.replace(true) {
                ask(&center.center);
            }
            let content = UNMutableNotificationContent::new();
            content.setTitle(&NSString::from_str(&n.title));
            content.setBody(&NSString::from_str(&n.body));
            content.setSound(Some(&UNNotificationSound::defaultSound()));
            let (thread, category) = thread_and_category(&n);
            content.setThreadIdentifier(&NSString::from_str(thread));
            if let Some(category) = category {
                content.setCategoryIdentifier(&NSString::from_str(category));
            }
            // no trigger: now; one with the same tag replaces it
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &NSString::from_str(&n.tag),
                &content,
                None,
            );
            let shown = RcBlock::new(|error: *mut NSError| {
                // SAFETY: when not null, a valid NSError for the call
                if let Some(e) = unsafe { error.as_ref() } {
                    tracing::warn!(error = %e.localizedDescription(), "showing a notification failed");
                }
            });
            center
                .center
                .addNotificationRequest_withCompletionHandler(&request, Some(&shown));
        });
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

            // shown, with the sound, also while Hush is the active app (its window closed or
            // minimized): Hush posts none while its window is in front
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
    use super::super::{reply_failed_tag, Posted};
    use super::{response, thread_and_category};

    fn posted(tag: &str, actions: bool) -> Posted {
        Posted {
            tag: tag.into(),
            title: "Ana in Family".into(),
            body: "hi".into(),
            actions,
            chat_name: Some("Family".into()),
        }
    }

    #[test]
    fn a_chats_notifications_share_its_thread_and_only_those_with_content_have_reply() {
        let message = posted("chat-1|ana-1|1|", true);
        let reaction = posted("chat-1|me-1|2|ana-1|👍", true);
        let failed = posted(&reply_failed_tag(&message.tag), false);
        assert_eq!(thread_and_category(&message), ("chat-1", Some("message")));
        assert_eq!(thread_and_category(&reaction), ("chat-1", Some("message")));
        assert_eq!(
            thread_and_category(&failed),
            ("chat-1", None),
            "Reply not sent: no buttons"
        );
        assert_eq!(thread_and_category(&posted("chat-2|bo-1|3|", false)), ("chat-2", None));
    }

    #[test]
    fn a_click_mark_as_read_and_a_reply_reach_the_app_as_on_the_other_systems() {
        let said = |action: &str, typed: Option<&str>| {
            let r = response("t".into(), action.into(), typed.map(Into::into));
            (r.tag, r.action, r.text)
        };
        let click = "com.apple.UNNotificationDefaultActionIdentifier";
        assert_eq!(said(click, None), ("t".into(), None, None));
        assert_eq!(said("mark-read", None), ("t".into(), Some("mark-read".into()), None));
        assert_eq!(
            said("reply", Some(" on my way")),
            ("t".into(), Some("reply".into()), Some(" on my way".into()))
        );
        // a reply whose text didn't come: said as not sent
        assert_eq!(said("reply", None), ("t".into(), Some("reply".into()), None));
    }

    /// Made as Hush.app makes it (a selector the protocol lacks fails here, in a debug build).
    #[cfg(target_os = "macos")]
    #[test]
    fn the_delegate_hears_responses_and_shows_notifications_while_hush_is_active() {
        use objc2::sel;
        use objc2_foundation::NSObjectProtocol as _;
        let (used, _) = futures::channel::mpsc::unbounded();
        let delegate = super::system::Delegate::new(used);
        assert!(delegate
            .respondsToSelector(sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:)));
        assert!(
            delegate.respondsToSelector(sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:))
        );
    }
}
