//! Test binaries only: the core's, and those of crates that turn on `test-exit`. sqlx closes a
//! dropped connection on its own worker thread, after the drop returns, so the last tests'
//! databases can still be closing as the test binary exits. SQLCipher's exit handler then freed what
//! an encrypted database's close still used (SIGSEGV after `test result: ok`), until the
//! libsqlite3-sys patch in `core/Cargo.toml` left that handler out. A core still running then (a
//! test's task, never to run again, holds its `Client`) queries by itself, its expiry sweep every
//! 5 s: it is ended first.

use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::Client;

extern "C" {
    fn sqlite3_initialize() -> std::ffi::c_int;
    fn sqlcipher_extra_init(arg: *const std::ffi::c_char) -> std::ffi::c_int;
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
}

/// Called before an encrypted database opens. SQLCipher's init registered its exit handler, which
/// this one, registered after it, ran before (until the patch in `core/Cargo.toml` left it out):
/// ends the cores still open and waits for the connections still closing.
pub(crate) fn wait_at_exit_for_closing_databases() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // first: SQLCipher's init on an uninitialized SQLite deadlocks on SQLite's main mutex
        sqlite3_initialize();
        // SQLite runs SQLCipher's init after it counts as initialized: another test's first open can
        // still be in it. Called again, it waits for that one under SQLite's main mutex, or does it.
        sqlcipher_extra_init(std::ptr::null());
        atexit(wait);
    });
}

/// The cores opened, for those still open at exit: a GPUI test's task still waiting on one isn't
/// dropped with its app.
static OPENED: Mutex<Vec<Weak<Client>>> = Mutex::new(Vec::new());

pub(crate) fn opened(client: &Arc<Client>) {
    let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
    opened.retain(|c| c.strong_count() > 0);
    opened.push(Arc::downgrade(client));
}

/// Ends the cores still open, as dropping them would. Returns the connections they keep open: idle
/// for good, as a test's task that never runs again holds each core.
fn end_open_cores() -> usize {
    let open: Vec<_> = OPENED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    let idle = open.iter().map(|c| c.end_at_exit()).sum();
    // kept: dropping the last handle on one would start closing its connections
    std::mem::forget(open);
    idle
}

extern "C" fn wait() {
    let idle = end_open_cores();
    // a pool never dropped keeps its workers: not forever
    let deadline = Instant::now() + Duration::from_secs(5);
    while workers() > idle {
        if Instant::now() >= deadline {
            // not eprintln: a panic here aborts
            let _ = writeln!(std::io::stderr(), "sqlx's workers still run after 5 s");
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// sqlx's worker threads still running: one per connection, ending once it closed.
#[cfg(target_os = "macos")]
fn workers() -> usize {
    // <sys/proc_info.h>; not in libc
    const PROC_PIDLISTTHREADS: std::ffi::c_int = 6;
    let pid = std::process::id() as std::ffi::c_int;
    let mut ids = [0u64; 4096];
    let size = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDLISTTHREADS,
            0,
            ids.as_mut_ptr().cast(),
            size_of_val(&ids) as _,
        )
    };
    ids[..size.max(0) as usize / size_of::<u64>()]
        .iter()
        .filter(|&&id| {
            let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTHREADINFO,
                    id,
                    (&raw mut info).cast(),
                    size_of_val(&info) as _,
                )
            };
            read > 0
                && unsafe { std::ffi::CStr::from_ptr(info.pth_name.as_ptr()) }
                    .to_bytes()
                    .starts_with(b"sqlx-sqlite-worker")
        })
        .count()
}

/// sqlx's worker threads still running (names cut to 15 bytes there).
#[cfg(target_os = "linux")]
fn workers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|t| std::fs::read(t.path().join("comm")).is_ok_and(|name| name.starts_with(b"sqlx-sqlite-wor")))
        .count()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn workers() -> usize {
    0
}
