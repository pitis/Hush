//! The system's 12/24-hour choice, for the times in bubbles (the Mac app's short time style): the
//! locale's short time on macOS, which System Settings' 24-hour switch changes; the user's short
//! time format on Windows; GNOME's clock format on GNOME, else the locale's time format on Linux.
//! shortcut: only the choice of clock, in English ("9:05 AM"), not the locale's whole style
//! (Canadian French's "09 h 05", Korean's "오후 9:05"); follow the style too if users there ask.
//! shortcut: on Linux, GNOME's switch or the locale: Cinnamon's, XFCE's and MATE's clocks have a
//! switch of their own; read theirs too if their users ask.
//! Read once, at launch (`Hush::new`): a change shows from the next launch, as the Mac app makes its
//! formatter once (`Formatting.cached`).

use std::sync::LazyLock;

/// Whether bubble times read "9:05 AM" rather than "09:05" (the chat list's read "14:05", as the
/// Mac app's).
pub static TWELVE_HOUR: LazyLock<bool> = LazyLock::new(read);

#[cfg(target_os = "macos")]
fn read() -> bool {
    use objc2_foundation::{NSDateFormatter, NSDateFormatterStyle};
    // as the Mac app's formatter is made
    let f = NSDateFormatter::new();
    f.setDateStyle(NSDateFormatterStyle::NoStyle);
    f.setTimeStyle(NSDateFormatterStyle::ShortStyle);
    twelve_hour(&f.dateFormat().to_string())
}

#[cfg(windows)]
fn read() -> bool {
    use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SSHORTTIME};
    // at most 80 characters with the closing NUL
    let mut format = [0u16; 80];
    // SAFETY: the user's locale (a null name), into a buffer of the length given
    let n = unsafe {
        GetLocaleInfoEx(
            std::ptr::null(),
            LOCALE_SSHORTTIME,
            format.as_mut_ptr(),
            format.len() as i32,
        )
    };
    // the length with the NUL; 0 if it failed
    let Some(len) = usize::try_from(n).ok().and_then(|n| n.checked_sub(1)) else {
        let error = std::io::Error::last_os_error();
        tracing::warn!(%error, "the short time format couldn't be read: times use 24 hours");
        return false;
    };
    twelve_hour(&String::from_utf16_lossy(&format[..len]))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn read() -> bool {
    // GNOME's switch (Settings, Date & Time) sets its own clock, not the locale
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if desktop.split(':').any(|d| d == "GNOME") {
        let asked = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "clock-format"])
            .output();
        let unread = "GNOME's clock format couldn't be read: the locale's is used";
        match asked {
            Ok(out) if out.status.success() => match String::from_utf8_lossy(&out.stdout).trim() {
                "'12h'" => return true,
                "'24h'" => return false,
                value => tracing::warn!(value, "{unread}"),
            },
            Ok(out) => tracing::warn!(status = %out.status, "{unread}"),
            Err(error) => tracing::warn!(%error, "{unread}"),
        }
    }
    // the locale of LC_ALL, LC_TIME or LANG, as the environment sets it; none that can be opened
    // reads 24 hours
    // SAFETY: a locale object of our own, freed after its format is copied out
    unsafe {
        let locale = libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut());
        if locale.is_null() {
            let error = std::io::Error::last_os_error();
            tracing::warn!(%error, "the locale's time format couldn't be read: times use 24 hours");
            return false;
        }
        let format = std::ffi::CStr::from_ptr(libc::nl_langinfo_l(libc::T_FMT, locale))
            .to_string_lossy()
            .into_owned();
        libc::freelocale(locale);
        posix_twelve_hour(&format)
    }
}

/// Whether a macOS (ICU) or Windows time pattern counts the hours to 12 (`h`; ICU's `K`) rather
/// than 24 (`H`; ICU's `k`). Quoted text is literal (Canadian French's "HH 'h' mm").
#[cfg(any(test, target_os = "macos", windows))]
fn twelve_hour(pattern: &str) -> bool {
    let mut quoted = false;
    for c in pattern.chars() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => {}
            'h' | 'K' => return true,
            'H' | 'k' => return false,
            _ => {}
        }
    }
    false
}

/// Whether a POSIX locale's time format (`T_FMT`) counts the hours to 12: `%I` (or `%OI`, in the
/// locale's digits), `%l`, or `%r` (en_US's).
#[cfg(any(test, not(any(target_os = "macos", windows))))]
fn posix_twelve_hour(format: &str) -> bool {
    ["%I", "%OI", "%l", "%r"].iter().any(|hour| format.contains(hour))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_pattern_says_which_clock() {
        // macOS (ICU)
        assert!(twelve_hour("h:mm a"));
        assert!(twelve_hour("a h:mm"));
        assert!(twelve_hour("K:mm a"));
        assert!(!twelve_hour("HH:mm"));
        assert!(!twelve_hour("H:mm"));
        assert!(!twelve_hour("k:mm"));
        // quoted text is literal: Canadian French's "18 h 52", and an hour letter in a word
        assert!(!twelve_hour("HH 'h' mm"));
        assert!(!twelve_hour("'h' HH:mm"));
        assert!(twelve_hour("'o''clock' h:mm a"));
        // Windows
        assert!(twelve_hour("h:mm tt"));
        assert!(!twelve_hour("HH:mm"));
        // none: 24 hours (every read's fallback)
        assert!(!twelve_hour(""));
    }

    #[test]
    fn a_locales_time_format_says_which_clock() {
        // glibc's T_FMT: en_US, a 12-hour one spelled out, and en_GB's or de_DE's
        assert!(posix_twelve_hour("%r"));
        assert!(posix_twelve_hour("%I:%M:%S %p"));
        assert!(posix_twelve_hour("%l:%M:%S %p"));
        assert!(posix_twelve_hour("%OI:%OM %p"));
        assert!(!posix_twelve_hour("%T"));
        assert!(!posix_twelve_hour("%H:%M:%S"));
        assert!(!posix_twelve_hour(""));
    }
}
