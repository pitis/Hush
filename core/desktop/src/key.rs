//! The database key, created once per computer and kept in the OS keychain (macOS Keychain,
//! Windows Credential Manager, Secret Service on Linux) under the Mac app's name (`Keychain.swift`,
//! not its move from Semaphore's), so on macOS its key opens its data folder as it is (`app::home`).
//! With `HUSH_DATA_DIR`, for development and tests, it is in a file in the data folder instead.
//! shortcut: unsigned, this app reads the Mac app's item only through the keychain's prompt, again
//! for each build; sign it as the Mac app is once it ships.

use std::path::Path;

const SERVICE: &str = "dev.pitis.hush";
/// Where this app kept it as "Hush Desktop": it moves with its folder (`app::home`).
const OLD_SERVICE: &str = "dev.pitis.hush.desktop";
const ACCOUNT: &str = "db-key";
/// In the data folder, with `HUSH_DATA_DIR` (`app::home`): the key, never the keychain's.
const FILE: &str = "dev-key";

/// 32 random bytes as 64 lowercase hex characters; created on first use.
pub fn db_key() -> Result<String, String> {
    key_in(&entry(SERVICE)?)
}

/// Removes the key, once the data it opened is gone (unlinking); none kept is fine.
pub fn forget() -> Result<(), String> {
    forget_in(&entry(SERVICE)?)
}

/// The key kept under the old name, kept under Hush's too, before its folder moves; none is fine.
pub fn copy_old() -> Result<(), String> {
    copy_in(&entry(OLD_SERVICE)?, &entry(SERVICE)?)
}

/// Removes the key kept under the old name, once its folder moved.
pub fn forget_old() -> Result<(), String> {
    forget_in(&entry(OLD_SERVICE)?)
}

/// `folder`'s key, in a file in it that only this user reads, made on first use: for development and
/// tests only (`HUSH_DATA_DIR`), the key sitting next to the data.
pub fn file_key(folder: &Path) -> Result<String, String> {
    let path = folder.join(FILE);
    // made only if there is none: of two first launches at once, both read the one that stayed
    match make_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(format!("couldn't keep the database key in {}: {e}", path.display()))
        }
        _ => {}
    }
    let hex = std::fs::read_to_string(&path)
        .map_err(|e| format!("couldn't read the database key in {}: {e}", path.display()))?;
    // one that isn't a key is never replaced: that would make the data unreadable
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{} doesn't hold a database key", path.display()));
    }
    Ok(hex)
}

fn make_file(path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)?
        .write_all(hex::encode(rand::random::<[u8; 32]>()).as_bytes())
}

/// Removes `folder`'s key file, once the data it opened is gone; none kept is fine.
pub fn forget_file(folder: &Path) -> Result<(), String> {
    match std::fs::remove_file(folder.join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("couldn't remove the database key in {FILE}: {e}"))
        }
        _ => Ok(()),
    }
}

fn entry(service: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(service, ACCOUNT).map_err(|e| match keyring::Entry::store_status() {
        // the store's own reason; `e` only says there is no store
        Err(why) => {
            format!("the keychain isn't available ({why}); on Linux, Hush needs GNOME Keyring or KWallet running")
        }
        Ok(()) => format!("the keychain isn't available: {e}"),
    })
}

fn forget_in(entry: &keyring::Entry) -> Result<(), String> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("couldn't remove the database key from the keychain: {e}")),
    }
}

fn copy_in(old: &keyring::Entry, new: &keyring::Entry) -> Result<(), String> {
    match old.get_password() {
        // over any kept under Hush's name: called only while there's no "Hush" folder
        // (`app::home`), so that one opens nothing
        Ok(hex) => new
            .set_password(&hex)
            .map_err(|e| format!("couldn't keep the database key under Hush's name: {e}")),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("couldn't read the database key of “Hush Desktop”: {e}")),
    }
}

fn key_in(entry: &keyring::Entry) -> Result<String, String> {
    match entry.get_password() {
        Ok(hex) => Ok(hex),
        Err(keyring::Error::NoEntry) => {
            let hex = hex::encode(rand::random::<[u8; 32]>());
            entry
                .set_password(&hex)
                .map_err(|e| format!("couldn't keep the database key in the keychain: {e}"))?;
            // read back: of two first launches at once, both must use the key that stayed
            entry
                .get_password()
                .map_err(|e| format!("couldn't read the database key back from the keychain: {e}"))
        }
        // Any other failure must not fall through to creating a new key: that would make the
        // existing (encrypted) data unreadable.
        Err(e) => Err(format!("couldn't read the database key from the keychain: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use keyring_core::api::CredentialStoreApi as _;
    use keyring_core::mock;

    use super::*;

    fn entry() -> keyring::Entry {
        let inner = mock::Store::new().unwrap().build(SERVICE, ACCOUNT, None).unwrap();
        keyring::Entry { inner }
    }

    fn refusing(entry: &keyring::Entry) {
        let cred = entry.inner.as_any().downcast_ref::<mock::Cred>().unwrap();
        cred.set_error(keyring::Error::NoStorageAccess("locked".into()));
    }

    #[test]
    fn the_old_names_key_is_kept_under_hushs_over_any_there() {
        let (old, new) = (entry(), entry());
        old.set_password("old key").unwrap();
        new.set_password("a key with no data").unwrap();
        copy_in(&old, &new).unwrap();
        assert_eq!(new.get_password().unwrap(), "old key");
        assert_eq!(
            old.get_password().unwrap(),
            "old key",
            "removed only once the folder moved"
        );
        forget_in(&old).unwrap();
        assert!(matches!(old.get_password(), Err(keyring::Error::NoEntry)));
    }

    #[test]
    fn a_folders_key_is_made_once_in_a_file_only_this_user_reads() {
        let folder = std::env::temp_dir().join(format!("hush-desktop-file-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let key = file_key(&folder).unwrap();
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(file_key(&folder).unwrap(), key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(folder.join(FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        forget_file(&folder).unwrap();
        assert!(!folder.join(FILE).exists());
        forget_file(&folder).expect("none kept is fine");
        assert_ne!(file_key(&folder).unwrap(), key, "a new one after it was forgotten");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_key_file_that_isnt_one_is_never_replaced() {
        let folder = std::env::temp_dir().join(format!("hush-desktop-file-key-odd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(FILE), "not a key").unwrap();
        assert!(file_key(&folder).is_err());
        assert_eq!(std::fs::read_to_string(folder.join(FILE)).unwrap(), "not a key");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_names_are_the_mac_apps_and_the_old_ones() {
        // `Keychain.swift`'s service and account: another name makes a new key, which can't read
        // its data
        assert_eq!((SERVICE, ACCOUNT), ("dev.pitis.hush", "db-key"));
        assert_eq!(OLD_SERVICE, "dev.pitis.hush.desktop");
    }

    #[test]
    fn an_old_key_that_cant_be_kept_under_hushs_name_stops_the_move() {
        let (old, new) = (entry(), entry());
        old.set_password("old key").unwrap();
        refusing(&new);
        assert!(copy_in(&old, &new).is_err());
        assert_eq!(old.get_password().unwrap(), "old key");
    }

    #[test]
    fn no_old_key_copies_nothing() {
        let (old, new) = (entry(), entry());
        copy_in(&old, &new).unwrap();
        assert!(matches!(new.get_password(), Err(keyring::Error::NoEntry)));
    }

    #[test]
    fn an_old_key_that_doesnt_read_stops_the_move() {
        let (old, new) = (entry(), entry());
        old.set_password("old key").unwrap();
        refusing(&old);
        assert!(copy_in(&old, &new).is_err());
        assert!(matches!(new.get_password(), Err(keyring::Error::NoEntry)));
    }

    #[test]
    fn a_key_is_created_once_and_then_kept() {
        let entry = entry();
        let key = key_in(&entry).unwrap();
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(key_in(&entry).unwrap(), key);
    }

    #[test]
    fn a_forgotten_key_is_followed_by_a_new_one() {
        let entry = entry();
        forget_in(&entry).expect("none kept is fine");
        let old = key_in(&entry).unwrap();
        forget_in(&entry).unwrap();
        assert!(matches!(entry.get_password(), Err(keyring::Error::NoEntry)));
        assert_ne!(key_in(&entry).unwrap(), old);
    }

    #[test]
    fn an_unreadable_key_is_never_replaced() {
        let entry = entry();
        entry.set_secret(&[0xff, 0xfe]).unwrap();
        assert!(key_in(&entry).is_err());
        assert_eq!(entry.get_secret().unwrap(), [0xff, 0xfe]);
    }

    #[test]
    fn a_keychain_that_refuses_access_keeps_the_key() {
        let entry = entry();
        entry.set_password("old").unwrap();
        refusing(&entry);
        assert!(key_in(&entry).is_err());
        assert_eq!(entry.get_password().unwrap(), "old");
    }
}
