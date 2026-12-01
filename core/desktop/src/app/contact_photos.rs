//! On macOS, a chat without a picture of its own shows its person's photo from the Mac's Contacts,
//! matched by phone number: the core's (E.164) against Contacts' numbers, read in the region
//! Contacts uses. Hush asks for Contacts at launch, from Hush.app only (macOS ends a program that
//! asks without saying why in its Info.plist); declined, nothing changes. Each number of a chat
//! without a picture is looked for once a launch; the photos are kept in memory only, decoded small.
//! Windows and Linux: none.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::*;
use sig_core::projection::Conversation;

use super::Hush;

#[derive(Default)]
pub(super) struct ContactPhotos {
    /// Photos from Contacts by number (E.164), decoded small (`files::avatar`).
    by_number: HashMap<String, Arc<RenderImage>>,
    /// Contacts may be read: allowed when asked at launch.
    #[cfg(target_os = "macos")]
    allowed: bool,
    /// The numbers looked for already, found or not.
    #[cfg(target_os = "macos")]
    looked_for: std::collections::HashSet<String>,
}

impl Hush {
    /// The picture chat `c` shows: its own if it has one (None until read), else its person's photo
    /// from Contacts.
    pub(super) fn chat_picture(&self, c: &Conversation) -> Option<Arc<RenderImage>> {
        match &c.avatar {
            Some(path) => self.picture(path),
            None => c
                .phone
                .as_ref()
                .and_then(|n| self.contact_photos.by_number.get(n).cloned()),
        }
    }
}

/// Asks for Contacts; once allowed, the chats without a picture look there.
#[cfg(target_os = "macos")]
pub fn start(hush: WeakEntity<Hush>, cx: &mut App) {
    use futures::StreamExt as _;
    let (answer, mut answered) = futures::channel::mpsc::unbounded();
    if !system::ask(answer) {
        return;
    }
    cx.spawn(async move |cx| {
        if answered.next().await == Some(true) {
            let _ = hush.update(cx, |app, cx| {
                app.contact_photos.allowed = true;
                app.load_contact_photos(cx);
            });
        }
    })
    .detach();
}

#[cfg(target_os = "macos")]
impl Hush {
    /// Looks in Contacts, once allowed, for the numbers of chats without a picture of their own that
    /// weren't looked for yet. A read that failed is tried again at the next refresh; access taken
    /// back, Contacts isn't read again.
    /// shortcut: a number is looked for once per launch, so a photo added, changed or removed in
    /// Contacts meanwhile shows at the next launch; watch `CNContactStoreDidChangeNotification` if
    /// that matters.
    pub(super) fn load_contact_photos(&mut self, cx: &mut Context<Self>) {
        let photos = &mut self.contact_photos;
        if !photos.allowed {
            return;
        }
        let wanted: std::collections::HashSet<String> = self
            .chats
            .iter()
            .filter(|c| c.avatar.is_none())
            .filter_map(|c| c.phone.clone())
            .filter(|n| photos.looked_for.insert(n.clone()))
            .collect();
        if wanted.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    let photos = system::photos(&wanted).map_err(|denied| (wanted, denied))?;
                    let decoded = photos.into_iter().filter_map(|(number, photo)| {
                        let decoded = super::files::avatar(&photo);
                        // its initials show instead
                        let decoded =
                            decoded.inspect_err(|e| tracing::warn!(error = %e, "a photo from Contacts isn't shown"));
                        decoded.ok().map(|p| (number, Arc::new(p)))
                    });
                    Ok::<_, (std::collections::HashSet<String>, bool)>(decoded.collect::<Vec<_>>())
                })
                .await;
            let _ = this.update(cx, |app, cx| match read {
                Ok(found) if found.is_empty() => {}
                Ok(found) => {
                    app.contact_photos.by_number.extend(found);
                    cx.notify();
                }
                Err((_, true)) => app.contact_photos.allowed = false,
                Err((wanted, false)) => app.contact_photos.looked_for.retain(|n| !wanted.contains(n)),
            });
        })
        .detach();
    }
}

/// A number as typed in Contacts, in E.164 ("+40722123456"): read as one of `region` when it has no
/// country code. None if it isn't a number, or has no country code and there is no `region`.
#[cfg(target_os = "macos")]
fn e164(typed: &str, region: Option<phonenumber::country::Id>) -> Option<String> {
    let number = phonenumber::parse(region, typed).ok()?;
    Some(number.format().mode(phonenumber::Mode::E164).to_string())
}

/// The region of Contacts' country code ("us"); None for none, or one unknown.
#[cfg(target_os = "macos")]
fn region(code: &str) -> Option<phonenumber::country::Id> {
    code.to_uppercase().parse().ok()
}

#[cfg(target_os = "macos")]
mod system {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::ptr::NonNull;

    use block2::{RcBlock, StackBlock};
    use futures::channel::mpsc::UnboundedSender;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::AnyThread as _;
    use objc2_contacts::{
        CNContact, CNContactFetchRequest, CNContactPhoneNumbersKey, CNContactStore, CNContactThumbnailImageDataKey,
        CNContactsUserDefaults, CNEntityType, CNErrorCode, CNKeyDescriptor,
    };
    use objc2_foundation::{NSArray, NSBundle, NSError, NSString};

    /// Asks for Contacts (the user is asked the first time only, then it answers at once) and tells
    /// `answer` whether they may be read. False when it can't ask: not run from Hush.app.
    pub fn ask(answer: UnboundedSender<bool>) -> bool {
        let why = NSString::from_str("NSContactsUsageDescription");
        if NSBundle::mainBundle().objectForInfoDictionaryKey(&why).is_none() {
            tracing::info!("no photos from Contacts: not run from Hush.app");
            return false;
        }
        let answered = RcBlock::new(move |allowed: Bool, error: *mut NSError| {
            if !allowed.as_bool() {
                // SAFETY: Contacts passes its error, or null
                let code = unsafe { error.as_ref() }.map(|e| e.code());
                tracing::info!(?code, "no photos from Contacts: access not given");
            }
            let _ = answer.unbounded_send(allowed.as_bool());
        });
        // SAFETY: Contacts calls it once, on a queue of its own; the block holds only the sender,
        // which is Send
        unsafe {
            CNContactStore::new().requestAccessForEntityType_completionHandler(CNEntityType::Contacts, &answered)
        };
        true
    }

    /// The thumbnails of the people in Contacts with a number in `wanted` (E.164), by that number.
    /// Err if Contacts couldn't be read (logged): true if access was taken back. Blocks: run off the
    /// window's thread.
    pub fn photos(wanted: &HashSet<String>) -> Result<HashMap<String, Vec<u8>>, bool> {
        objc2::rc::autoreleasepool(|_| {
            // SAFETY: plain getters and a fetch with the keys it reads, on this thread
            unsafe {
                // the region Contacts reads numbers without a country code in ("us")
                let code = CNContactsUserDefaults::sharedDefaults().countryCode().to_string();
                let region = super::region(&code);
                if region.is_none() {
                    tracing::warn!(region = %code, "Contacts' region isn't known: only numbers with a country code match");
                }
                let keys = [CNContactPhoneNumbersKey, CNContactThumbnailImageDataKey]
                    .map(ProtocolObject::<dyn CNKeyDescriptor>::from_ref);
                let request = CNContactFetchRequest::initWithKeysToFetch(
                    CNContactFetchRequest::alloc(),
                    &NSArray::from_slice(&keys),
                );
                let found = RefCell::new(HashMap::new());
                let each = StackBlock::new(|contact: NonNull<CNContact>, _: NonNull<Bool>| {
                    let contact = contact.as_ref();
                    let Some(photo) = contact.thumbnailImageData() else {
                        return;
                    };
                    for number in contact.phoneNumbers() {
                        let typed = number.value().stringValue().to_string();
                        if let Some(n) = super::e164(&typed, region).filter(|n| wanted.contains(n)) {
                            found.borrow_mut().insert(n, photo.to_vec());
                        }
                    }
                });
                let mut error = None;
                let store = CNContactStore::new();
                if !store.enumerateContactsWithFetchRequest_error_usingBlock(&request, Some(&mut error), &each) {
                    // only the error's code is logged, never a number
                    let code = error.map(|e| e.code());
                    tracing::warn!(?code, "Contacts couldn't be read");
                    return Err(code == Some(CNErrorCode::AuthorizationDenied.0));
                }
                Ok(found.into_inner())
            }
        })
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s chats: Ana, without a picture of her own, has her photo from Contacts.
    pub(super) fn demo_contact_photos(&mut self) {
        let photo = super::files::avatar(&crate::demo::picture()).expect("the made-up picture decodes");
        let ana = crate::demo::ANA_PHONE.to_owned();
        self.contact_photos.by_number.insert(ana, Arc::new(photo));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// `region`: Contacts' country code, as it gives it ("ro").
    #[test]
    fn contacts_numbers_are_read_in_e164_in_the_macs_region() {
        let cases = [
            ("0722 123 456", "ro", Some("+40722123456")),
            ("+40 (722) 123-456", "us", Some("+40722123456")),
            ("0040 722 123 456", "de", Some("+40722123456")),
            ("(415) 555-0123", "us", Some("+14155550123")),
            ("+40 722 123 456", "", Some("+40722123456")),
            ("415.555.0123", "", None),
            ("415.555.0123", "zz", None),
            ("call me", "us", None),
        ];
        for (typed, region, e164) in cases {
            assert_eq!(
                super::e164(typed, super::region(region)).as_deref(),
                e164,
                "{typed} in {region:?}"
            );
        }
    }
}

/// In a real (headless) window: `cargo test -p hush-desktop --features snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::sync::Arc;

    use gpui_kit::{gpui, AppContext as _, TestAppContext, WindowOptions};

    use super::super::Hush;
    use crate::demo::{ANA, ANA_PHONE};
    use crate::Demo;

    fn open(cx: &mut TestAppContext) -> gpui_kit::Entity<Hush> {
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(Demo::Chat, window, cx))
            })
            .expect("the window opens")
            .1
        })
    }

    /// Not allowed (as here: not asked): Contacts isn't read, and no number counts as looked for.
    /// Asserted before the executor runs anything, so a broken check fails before any read.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn contacts_are_never_read_before_they_are_allowed(cx: &mut TestAppContext) {
        let hush = open(cx);
        hush.update(cx, |app, cx| {
            app.load_contact_photos(cx);
            assert!(app.contact_photos.looked_for.is_empty());
        });
    }

    #[gpui::test]
    fn a_chat_shows_its_own_picture_else_its_persons_photo_from_contacts(cx: &mut TestAppContext) {
        let hush = open(cx);
        hush.update(cx, |app, _| {
            let mut ana = app.chats.iter().find(|c| c.id == format!("c:{ANA}")).unwrap().clone();
            let photo = app.contact_photos.by_number[ANA_PHONE].clone();
            let shown = |app: &Hush, c: &_| app.chat_picture(c).map(|p| Arc::as_ptr(&p));
            assert_eq!(
                shown(app, &ana),
                Some(Arc::as_ptr(&photo)),
                "no picture of her own: Contacts'"
            );

            ana.phone = Some("+40700000000".into());
            assert_eq!(shown(app, &ana), None, "a number not in Contacts: her initials");

            let own = Arc::new(super::super::files::avatar(&crate::demo::picture()).unwrap());
            app.pictures.insert("ana.png".into(), Some(own.clone()));
            ana.avatar = Some("ana.png".into());
            ana.phone = Some(ANA_PHONE.into());
            assert_eq!(shown(app, &ana), Some(Arc::as_ptr(&own)), "her own picture wins");
        });
    }
}
