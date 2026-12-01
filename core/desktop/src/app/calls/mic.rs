//! Whether the system lets Hush use the microphone. macOS asks at the first call and keeps the
//! answer (System Settings → Privacy & Security → Microphone): without it a call goes silent for
//! the other side.
//! shortcut: Windows' privacy switch for desktop apps isn't read (an unpackaged app has no API for
//! it) and Linux has none: there only a missing microphone is said; read it if calls go silent.

#[cfg(test)]
use std::cell::Cell;

use gpui_kit::{BackgroundExecutor, Task};

/// Where the user turns it back on.
pub(super) const SETTINGS: Option<&str> = if cfg!(target_os = "macos") {
    Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
} else {
    None
};

#[cfg(test)]
thread_local! {
    /// The system's answer, as a test sets it.
    pub(super) static ALLOWED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Not turned off: not asked yet counts as allowed (macOS asks as the call opens it). Read off the
/// UI thread: the system answers through its privacy service, tens of milliseconds when busy.
pub(super) fn allowed(executor: &BackgroundExecutor) -> Task<bool> {
    #[cfg(test)]
    if let Some(allowed) = ALLOWED.get() {
        return Task::ready(allowed);
    }
    // `--snapshot`'s made-up calls don't depend on this Mac's setting
    if cfg!(all(feature = "snapshot", not(test))) {
        return Task::ready(true);
    }
    executor.spawn(async { system() })
}

#[cfg(target_os = "macos")]
fn system() -> bool {
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {
        static AVMediaTypeAudio: &'static NSString;
    }
    // AVAuthorizationStatus: 0 not asked yet, 1 restricted, 2 denied, 3 authorized
    // SAFETY: a class method of AVCaptureDevice taking AVFoundation's own media type constant
    let status: isize =
        unsafe { msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio] };
    !matches!(status, 1 | 2)
}

#[cfg(not(target_os = "macos"))]
fn system() -> bool {
    true
}
