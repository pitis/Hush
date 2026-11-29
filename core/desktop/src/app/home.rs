//! This computer's data folder: "Hush" in the OS's local app data folder, on every system. On macOS
//! that is the Mac app's own (`AppStore.dataDirectory`): it opens as it is, with the Mac app's key
//! (`key.rs`) and, once, the choices it kept in its user defaults (`settings::adopt_mac`). A folder
//! left by this app's old name, "Hush Desktop", moves there with its key once, while there is none
//! (as the Mac app's `Legacy` moved Semaphore's); otherwise it's left alone.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::key;

/// Inside the OS's local app data folder (not Windows' roaming one: this device's keys stay on this
/// computer).
const FOLDER: &str = "Hush";
/// Where this app kept its data as "Hush Desktop", before it was Hush's only app.
const OLD_FOLDER: &str = "Hush Desktop";

/// The data folder, settled at the first ask: the real app's only (tests have folders of their own).
/// Moving "Hush Desktop" here may ask the keychain, before any window is up.
pub fn folder() -> Result<PathBuf, String> {
    static SETTLED: LazyLock<Result<PathBuf, String>> = LazyLock::new(|| {
        if let Err(e) = super::login::replace_old() {
            tracing::warn!(error = %e, "the old name's login item couldn't be replaced");
        }
        let local = dirs::data_local_dir().ok_or("this system has no folder for app data")?;
        let folder = take_over(&local, key::copy_old, key::forget_old)?;
        // the Mac app's bundle id is Hush's: its user defaults are under it
        #[cfg(target_os = "macos")]
        super::settings::adopt_mac(&folder, super::settings::mac_defaults(super::notifications::APP_ID));
        Ok(folder)
    });
    SETTLED.clone()
}

/// "Hush" in `local`, the old "Hush Desktop" moved there first if it has none: its key kept under
/// Hush's name before (`copy_key`), and the old name's removed after (`forget_old_key`). A failure
/// leaves the old folder where it was, and none is made in its place.
fn take_over(
    local: &Path,
    copy_key: impl FnOnce() -> Result<(), String>,
    forget_old_key: impl FnOnce() -> Result<(), String>,
) -> Result<PathBuf, String> {
    let (folder, old) = (local.join(FOLDER), local.join(OLD_FOLDER));
    if folder.exists() || !old.exists() {
        return Ok(folder);
    }
    // an older copy running (its core holds the folder's lock) keeps it; the lock is let go before
    // the move, which Windows refuses for a folder with a file open in it
    if let Ok(lock) = std::fs::File::open(old.join(".lock")) {
        lock.try_lock()
            .map_err(|_| "an older copy of Hush still has its data open: quit it, then open Hush again")?;
    }
    // the key first: the data moved without it would open with a new one, which can't read it
    copy_key()?;
    std::fs::rename(&old, &folder).map_err(|e| format!("couldn't move the data from “Hush Desktop” to “Hush”: {e}"))?;
    // one left behind opens nothing
    if let Err(e) = forget_old_key() {
        tracing::warn!(error = %e, "the old name's database key couldn't be removed");
    }
    Ok(folder)
}

/// Says in the log that a "Hush Desktop" folder beside `folder` was left alone; called once the
/// core's log is up (nothing is logged before).
pub(super) fn left_alone(folder: &Path) {
    if folder.with_file_name(OLD_FOLDER).exists() {
        tracing::warn!("a “Hush Desktop” folder was left alone: Hush has its own data folder, “Hush”");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    use super::take_over;

    /// A local app data folder of its own, with these folders' files in it.
    fn local(name: &str, files: &[&str]) -> PathBuf {
        let local = std::env::temp_dir().join(format!("hush-desktop-home-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        for file in files {
            let path = local.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        local
    }

    fn untouched() -> Result<(), String> {
        panic!("the keychain is left alone")
    }

    fn has(path: &Path, file: &str) -> bool {
        std::fs::read_to_string(path.join(file)).is_ok_and(|kept| kept.ends_with(file))
    }

    #[test]
    fn the_mac_apps_folder_opens_as_it_is_and_an_old_one_is_left_alone() {
        let local = local("mac", &["Hush/presage.db", "Hush Desktop/presage.db"]);
        let folder = take_over(&local, untouched, untouched).unwrap();
        assert_eq!(folder, local.join("Hush"));
        assert!(has(&folder, "presage.db"));
        assert!(has(&local.join("Hush Desktop"), "presage.db"), "never merged");
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn a_computer_with_neither_gets_a_new_folder() {
        let local = local("fresh", &[]);
        assert_eq!(take_over(&local, untouched, untouched).unwrap(), local.join("Hush"));
        assert!(!local.join("Hush").exists(), "the core makes it");
    }

    #[test]
    fn the_old_folder_moves_with_its_key_once() {
        let local = local("old", &["Hush Desktop/presage.db", "Hush Desktop/appearance"]);
        let (copied, forgotten) = (Cell::new(false), Cell::new(false));
        let folder = take_over(
            &local,
            || {
                assert!(!local.join("Hush").exists(), "the key goes first");
                copied.set(true);
                Ok(())
            },
            || {
                assert!(local.join("Hush").exists(), "the old key goes last");
                forgotten.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(copied.get() && forgotten.get());
        assert_eq!(folder, local.join("Hush"));
        assert!(has(&folder, "presage.db") && has(&folder, "appearance"));
        assert!(!local.join("Hush Desktop").exists());
        assert_eq!(take_over(&local, untouched, untouched).unwrap(), folder, "once");
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn the_old_folder_stays_while_its_key_doesnt_copy_or_its_key_stays() {
        let local = local("refused", &["Hush Desktop/presage.db"]);
        let refused = take_over(&local, || Err("locked".into()), untouched);
        assert_eq!(refused, Err("locked".into()));
        assert!(has(&local.join("Hush Desktop"), "presage.db") && !local.join("Hush").exists());
        // the old key not removed: the move stands
        let folder = take_over(&local, || Ok(()), || Err("locked".into())).unwrap();
        assert!(has(&folder, "presage.db"));
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn the_old_folder_stays_while_an_old_copy_has_it_open() {
        let local = local("open", &["Hush Desktop/.lock", "Hush Desktop/presage.db"]);
        let held = std::fs::File::open(local.join("Hush Desktop/.lock")).unwrap();
        held.lock().unwrap();
        let open = take_over(&local, untouched, untouched);
        assert!(open.is_err_and(|e| e.contains("quit it")));
        assert!(has(&local.join("Hush Desktop"), "presage.db") && !local.join("Hush").exists());
        drop(held);
        let folder = take_over(&local, || Ok(()), || Ok(())).unwrap();
        assert!(has(&folder, "presage.db"));
        std::fs::remove_dir_all(&local).unwrap();
    }
}
