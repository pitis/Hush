# Hush

An unofficial, personal Signal client for macOS, Windows and Linux: a Rust core built on
[presage](https://github.com/whisperfish/presage) and an app written in Rust on
[GPUI](https://www.gpui.rs) (`core/desktop`). It links to your phone as a secondary device, like
Signal Desktop. Not affiliated with Signal. AGPL-3.0.

```sh
make setup   # once, on macOS: protobuf, git hooks
make run     # build the app and launch it (or: cd core && cargo run -p hush-desktop)
make check   # lint + all tests
```

The app keeps its data in "Hush" in the system's app data folder (on macOS the former Swift app's,
opened as it is) and its key in the keychain. For development and testing only, `HUSH_DATA_DIR=<a
throwaway folder>` makes it use that folder instead, with the key in a file next to the data
(`dev-key`), and leave the keychain, the real folder and the login item alone.

Linux (x86-64) needs `protobuf-compiler clang cmake pkg-config libxkbcommon-x11-dev libwayland-dev
libx11-xcb-dev libfontconfig-dev libfreetype-dev libvulkan-dev libasound2-dev` and a Secret Service
(GNOME Keyring or KWallet) for the database key. arm64 Linux doesn't build yet: the SQLCipher fork's
Rust crypto assumes a signed C `char`. Windows is untested: expect it to need `protoc`, Git Bash
(RingRTC's build runs its WebRTC download script with bash), and `OPENSSL_DIR` set to any folder
with `lib` and `include` in it (the SQLite build script asks for it although SQLCipher doesn't use
OpenSSL there).
