//! This computer's data folder: "Hush" in the OS's local app data folder, on every system. On macOS
//! that is the Mac app's own (`AppStore.dataDirectory`): it opens as it is, with the Mac app's key
//! (`key.rs`) and, once, the choices it kept in its user defaults (`settings::adopt_mac`). A folder
//! left by this app's old name, "Hush Desktop", moves there with its key once, while there's no
//! "Hush" folder (as the Mac app's `Legacy` moved Semaphore's); otherwise it's left alone.
//! `HUSH_DATA_DIR` points it at a folder of its own instead, for development and tests.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::Home;
use crate::key;

/// Set, the data is in this folder and its key in a file there (`key::file_key`): for development
/// and tests only, the key sitting next to the data. Nothing of this computer's Hush is touched: its
/// folder, its key, its login item, the Mac app's settings.
const DEV_FOLDER: &str = "HUSH_DATA_DIR";

/// Inside the OS's local app data folder (not Windows' roaming one: this device's keys stay on this
/// computer).
const FOLDER: &str = "Hush";
/// Where this app kept its data as "Hush Desktop", apart from the Mac app's.
const OLD_FOLDER: &str = "Hush Desktop";

/// The data folder (`home`).
pub fn folder() -> Result<PathBuf, String> {
    home().map(|home| home.folder)
}

/// The data folder and its key, settled at the first ask (a failure too, until the next launch):
/// the real app's only (tests have homes of their own). Without `HUSH_DATA_DIR`, the old name's
/// login item gives way to Hush's (`login::replace_old`) then too, and moving "Hush Desktop" here
/// may ask the keychain, before any window is up.
pub(super) fn home() -> Result<Home, String> {
    static SETTLED: LazyLock<Result<Home, String>> = LazyLock::new(|| {
        let keychain = Home {
            folder: PathBuf::new(),
            key: |_| key::db_key(),
            forget_key: |_| key::forget(),
        };
        settle(std::env::var_os(DEV_FOLDER), keychain, || {
            // shortcut: the warnings here come before the core's log is up (`Client::open` starts
            // it) and are lost; start sig-core's log first if they need seeing
            if let Err(e) = super::login::replace_old() {
                tracing::warn!(error = %e, "the old name's login item couldn't be replaced");
            }
            let local = dirs::data_local_dir().ok_or("this system has no folder for app data")?;
            // the Mac app's bundle id is Hush's: its user defaults are under it
            #[cfg(target_os = "macos")]
            let mac = super::settings::mac_defaults(super::notifications::APP_ID);
            #[cfg(not(target_os = "macos"))]
            let mac = |_: &str| None;
            take_over(&local, key::copy_old, key::forget_old, mac)
        })
    });
    SETTLED.clone()
}

/// `dev`'s folder (`HUSH_DATA_DIR`, if set and not empty) with its key in a file there, or Hush's
/// own (`hush`) with `keychain`'s key.
fn settle(
    dev: Option<OsString>,
    keychain: Home,
    hush: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Home, String> {
    match dev.filter(|dev| !dev.is_empty()) {
        Some(folder) => Ok(Home {
            folder: folder.into(),
            key: key::file_key,
            forget_key: key::forget_file,
        }),
        None => Ok(Home {
            folder: hush()?,
            ..keychain
        }),
    }
}

/// "Hush" in `local`, the old "Hush Desktop" moved there first if it has none: its key kept under
/// Hush's name before (`copy_key`), and the old name's removed after (`forget_old_key`); then the
/// Mac app's choices, read by `mac`, for those not made here (`settings::adopt_mac`). A failure
/// before the move leaves the old folder where it was, and none is made in its place.
fn take_over(
    local: &Path,
    copy_key: impl FnOnce() -> Result<(), String>,
    forget_old_key: impl FnOnce() -> Result<(), String>,
    mac: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let folder = moved(local, copy_key, forget_old_key)?;
    super::settings::adopt_mac(&folder, mac);
    Ok(folder)
}

fn moved(
    local: &Path,
    copy_key: impl FnOnce() -> Result<(), String>,
    forget_old_key: impl FnOnce() -> Result<(), String>,
) -> Result<PathBuf, String> {
    let (folder, old) = (local.join(FOLDER), local.join(OLD_FOLDER));
    // one that can't be looked at counts as there: the key copy would replace the one it has
    if folder.try_exists().unwrap_or(true) || !old.exists() {
        return Ok(folder);
    }
    // an older copy running (its core holds the folder's lock) keeps it; the lock is let go before
    // the move, which Windows refuses for a folder with a file open in it
    if let Ok(lock) = std::fs::File::open(old.join(".lock")) {
        match lock.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("an older copy of Hush still has its data open: quit it, then open Hush again".into())
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(not_moved(format!("its folder can't be locked: {e}"))),
            Ok(()) => {}
        }
    }
    // the key first: the data moved without it would open with a new one, which can't read it
    copy_key().map_err(not_moved)?;
    match std::fs::rename(&old, &folder) {
        Ok(()) => {}
        // a launch at the same time moved it
        Err(_) if folder.exists() && !old.exists() => return Ok(folder),
        Err(e) => return Err(not_moved(e.to_string())),
    }
    // one left behind opens nothing
    if let Err(e) = forget_old_key() {
        tracing::warn!(error = %e, "the old name's database key couldn't be removed");
    }
    Ok(folder)
}

/// Why "Hush Desktop" stayed, and that nothing is lost.
fn not_moved(why: String) -> String {
    format!("couldn't move the data from “Hush Desktop” to “Hush” ({why}). Nothing was moved: open Hush again to try again.")
}

/// That a "Hush Desktop" folder beside `folder` was left alone, said in the log too: asked once the
/// core's log is up (nothing is logged before).
pub(super) fn left_alone(folder: &Path) -> Option<String> {
    if !folder.with_file_name(OLD_FOLDER).exists() {
        return None;
    }
    let note = "a “Hush Desktop” folder beside “Hush” was left alone: Hush opens “Hush”";
    tracing::warn!("{note}");
    Some(note.into())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    use super::super::Home;
    use super::{settle, take_over};

    /// A keychain that mustn't be asked.
    fn no_keychain() -> Home {
        Home {
            folder: PathBuf::new(),
            key: |_| panic!("the keychain is never asked"),
            forget_key: |_| panic!("the keychain is never asked"),
        }
    }

    #[test]
    fn hush_data_dir_has_the_data_and_its_key_and_nothing_else_is_touched() {
        let dev = std::env::temp_dir().join(format!("hush-desktop-home-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dev);
        let home = settle(Some(dev.clone().into()), no_keychain(), || {
            panic!("this computer's Hush folder, login item and Mac app settings are left alone")
        })
        .unwrap();
        assert_eq!(home.folder, dev);
        let key = (home.key)(&home.folder).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(
            std::fs::read_to_string(dev.join("dev-key")).unwrap(),
            key,
            "in a file in it"
        );
        assert_eq!((home.key)(&home.folder).unwrap(), key);
        (home.forget_key)(&home.folder).unwrap();
        assert!(!dev.join("dev-key").exists());
        std::fs::remove_dir_all(&dev).unwrap();
    }

    #[test]
    fn without_hush_data_dir_hush_has_its_own_folder_and_the_keychains_key() {
        let keychain = Home {
            folder: PathBuf::new(),
            key: |_| Ok("the keychain's".into()),
            forget_key: |_| Ok(()),
        };
        for dev in [None, Some("".into())] {
            let home = settle(dev, keychain.clone(), || Ok("/local/Hush".into())).unwrap();
            assert_eq!(home.folder, Path::new("/local/Hush"));
            assert_eq!((home.key)(&home.folder).unwrap(), "the keychain's");
        }
        let failed = settle(None, keychain, || Err("couldn't move".into()));
        assert!(failed.is_err_and(|e| e == "couldn't move"));
    }

    /// A local app data folder of its own, with these files in it, each holding its own path.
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

    /// `file` in `local` is there, as it was made.
    fn kept(local: &Path, file: &str) -> bool {
        std::fs::read_to_string(local.join(file)).is_ok_and(|kept| kept == file)
    }

    fn untouched() -> Result<(), String> {
        panic!("the keychain is left alone")
    }

    /// The Mac app's user defaults, with a choice made.
    fn mac(key: &str) -> Option<String> {
        (key == "appearance").then(|| "dark".into())
    }

    #[test]
    fn the_mac_apps_folder_opens_as_it_is_and_an_old_one_is_left_alone() {
        let local = local(
            "mac",
            &["Hush/presage.db", "Hush Desktop/presage.db", "Hush Desktop/tray"],
        );
        let folder = take_over(&local, untouched, untouched, mac).unwrap();
        assert_eq!(folder, local.join("Hush"));
        assert!(kept(&local, "Hush/presage.db"), "never merged");
        assert!(!folder.join("tray").exists());
        assert!(kept(&local, "Hush Desktop/presage.db") && kept(&local, "Hush Desktop/tray"));
        assert_eq!(std::fs::read_to_string(folder.join("appearance")).unwrap(), "dark");
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn a_computer_with_neither_gets_a_new_folder() {
        let local = local("fresh", &[]);
        assert_eq!(
            take_over(&local, untouched, untouched, |_| None).unwrap(),
            local.join("Hush")
        );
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
            mac,
        )
        .unwrap();
        assert!(copied.get() && forgotten.get());
        assert_eq!(folder, local.join("Hush"));
        assert!(!local.join("Hush Desktop").exists());
        let moved = |file: &str| std::fs::read_to_string(folder.join(file)).unwrap();
        assert_eq!(moved("presage.db"), "Hush Desktop/presage.db");
        assert_eq!(
            moved("appearance"),
            "Hush Desktop/appearance",
            "the choice made here wins"
        );
        assert_eq!(take_over(&local, untouched, untouched, mac).unwrap(), folder, "once");
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn the_old_folder_stays_while_its_key_doesnt_copy_and_moves_though_its_old_key_stays() {
        let local = local("refused", &["Hush Desktop/presage.db"]);
        let refused = take_over(&local, || Err("locked".into()), untouched, mac);
        assert!(refused.is_err_and(|e| e.contains("locked") && e.contains("Nothing was moved")));
        assert!(kept(&local, "Hush Desktop/presage.db"));
        assert!(
            !local.join("Hush").exists(),
            "none made in its place, not even for a choice"
        );
        let folder = take_over(&local, || Ok(()), || Err("locked".into()), mac).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("presage.db")).unwrap(),
            "Hush Desktop/presage.db"
        );
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn the_old_folder_stays_while_an_older_copy_has_it_open() {
        let local = local("open", &["Hush Desktop/.lock", "Hush Desktop/presage.db"]);
        let held = std::fs::File::open(local.join("Hush Desktop/.lock")).unwrap();
        held.lock().unwrap();
        let open = take_over(&local, untouched, untouched, mac);
        assert!(open.is_err_and(|e| e.contains("quit it")));
        assert!(kept(&local, "Hush Desktop/presage.db"));
        assert!(
            !local.join("Hush").exists(),
            "none made in its place, not even for a choice"
        );
        drop(held);
        let folder = take_over(&local, || Ok(()), || Ok(()), mac).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("presage.db")).unwrap(),
            "Hush Desktop/presage.db"
        );
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn a_move_refused_keeps_both_folders_and_the_old_key() {
        let local = local("raced", &["Hush Desktop/presage.db"]);
        // the Mac app made its folder meanwhile
        let made = || {
            std::fs::create_dir_all(local.join("Hush")).unwrap();
            std::fs::write(local.join("Hush/presage.db"), "Hush/presage.db").unwrap();
            Ok(())
        };
        let refused = take_over(&local, made, untouched, mac);
        assert!(refused.is_err_and(|e| e.contains("Nothing was moved")));
        assert!(kept(&local, "Hush/presage.db") && kept(&local, "Hush Desktop/presage.db"));
        std::fs::remove_dir_all(&local).unwrap();
    }
}
