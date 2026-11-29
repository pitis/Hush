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

On macOS, Hush ships as an app bundle (`make run`'s bare program gets no notifications):

```sh
make bundle    # the release app, signed, in core/target/bundle.noindex/Hush.app
make install   # the same, then into /Applications in place of the Hush.app there (quit Hush first)
```

Hush.app reads the key the former Swift app kept (`dev.pitis.hush`/`db-key`), and the keychain lets
it only under a signature it trusts. `make bundle` signs with the owner's Apple Development identity
(team `95KQ82C586`) when it is in the login keychain: the keychain then trusts every rebuild, so a
key a Hush signed with that identity made opens without asking, and any other asks once. Without the
identity the app is signed ad-hoc (the script warns), which the keychain trusts for that build only:
macOS asks at the first launch of each build. Enter the login password and choose Always Allow. A
development run with `HUSH_DATA_DIR` never asks (`make run`, or the bundle's `Contents/MacOS/hush`
for notifications). The app isn't notarized, so Gatekeeper lets it open only on the Mac that built
it. The build folder ends in `.noindex` (Spotlight skips it) and the script unregisters the build
from LaunchServices, so the Dock and Spotlight open only the installed copy (until the build itself
is opened).

Linux (x86-64) needs `protobuf-compiler clang cmake pkg-config libxkbcommon-x11-dev libwayland-dev
libx11-xcb-dev libfontconfig-dev libfreetype-dev libvulkan-dev libasound2-dev` and a Secret Service
(GNOME Keyring or KWallet) for the database key. arm64 Linux doesn't build yet: the SQLCipher fork's
Rust crypto assumes a signed C `char`. Windows is untested: expect it to need `protoc`, Git Bash
(RingRTC's build runs its WebRTC download script with bash), and `OPENSSL_DIR` set to any folder
with `lib` and `include` in it (the SQLite build script asks for it although SQLCipher doesn't use
OpenSSL there).
