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

On macOS, Hush ships as an app bundle (`make run`'s bare program gets no notifications, and the
keychain asks for its key after every rebuild):

```sh
make bundle    # the release app, signed, in core/target/bundle.noindex/Hush.app
make install   # the same, then into /Applications in place of the Hush.app there (quit Hush first)
```

`make bundle` signs with the owner's Apple Development identity (team `95KQ82C586`) when it is in
the login keychain: the keychain then trusts every rebuild, so macOS asks whether Hush may use its
key once at most, and never for a key made by an app signed with that identity. Without it the app
is signed ad-hoc (the script warns), which the keychain trusts for that build only: macOS asks at
the first launch of each build. Enter the login password and choose Always Allow. The app isn't
notarized, so Gatekeeper lets it open only on the Mac that built it. The build folder ends in
`.noindex` (Spotlight skips it) and the script unregisters the build from LaunchServices, so the
Dock and Spotlight open only the installed copy (until the build itself is opened).

Linux (x86-64) needs `protobuf-compiler clang cmake pkg-config libxkbcommon-x11-dev libwayland-dev
libx11-xcb-dev libfontconfig-dev libfreetype-dev libvulkan-dev libasound2-dev` and a Secret Service
(GNOME Keyring or KWallet) for the database key. arm64 Linux doesn't build yet: the SQLCipher fork's
Rust crypto assumes a signed C `char`. Windows is untested: expect it to need `protoc`, Git Bash
(RingRTC's build runs its WebRTC download script with bash), and `OPENSSL_DIR` set to any folder
with `lib` and `include` in it (the SQLite build script asks for it although SQLCipher doesn't use
OpenSSL there).
