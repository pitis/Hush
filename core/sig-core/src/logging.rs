//! The core's log (its info and up, the app's too, presage's warnings and up, every panic) goes to
//! the unified log on Apple platforms (Console.app, subsystem `dev.pitis.hush`), to stderr
//! elsewhere. Windows has no console for it: there it goes to `hush.log` in the data folder too
//! (`keep_in`). Never log message content, nor anyone's id: the core names chats by opaque id
//! (`ProjectionDb::opaque_id`), and every line is scrubbed of what presage's and libsignal's
//! messages and errors carry.

#[cfg(any(windows, test))]
use std::fs::File;
#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Once};

use tracing::field::{display, Field, FieldSet, Value, ValueSet, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::EnvFilter;

/// Starts the log, once: the app first thing, `Client::open` again (nothing then).
pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // sqlx statements stay off even if someone raises the level: they can carry key pragmas.
        // RingRTC's warnings come through the `log` bridge (its info level narrates every call;
        // its debug level carries the call server's token, in each request's headers).
        // Warnings only: they carry call ids and states, which is what debugging a failed call
        // needs; nothing finer, which could carry network addresses, reaches the log.
        // libsignal-service's warnings about messages it drops dump whole envelopes: `Scrub`
        // blanks who wrote them. `hush` is the app (`core/desktop`'s binary): its info lines,
        // `make perf`'s `conversations:` among them.
        let filter = EnvFilter::new("warn,sig_core=info,hush=info,sqlx=off,ringrtc=warn");
        let subscriber = tracing_subscriber::registry().with(filter);
        #[cfg(target_vendor = "apple")]
        let subscriber = subscriber.with(Scrub(tracing_oslog::OsLogger::new("dev.pitis.hush", "core")));
        #[cfg(not(target_vendor = "apple"))]
        let writer = std::io::stderr;
        #[cfg(windows)]
        let writer = tracing_subscriber::fmt::writer::MakeWriterExt::and(writer, || &LOG_FILE);
        #[cfg(not(target_vendor = "apple"))]
        let subscriber = subscriber.with(Scrub(
            tracing_subscriber::fmt::layer().with_writer(writer).with_ansi(false),
        ));
        let _ = tracing::subscriber::set_global_default(subscriber);
        let _ = tracing_log::LogTracer::init();
        log_panics();
    });
}

/// Windows' `hush.log`, about 1 MB (and the one before it).
#[cfg(windows)]
static LOG_FILE: LogFile = LogFile::new(1 << 20);

/// Windows: the log goes on in `hush.log` in `folder` (made if needed), after the lines it kept
/// waiting since `init` (dropped if they can't be written). Called once the app has settled its data
/// folder: made before, the folder would stop the move of an old "Hush Desktop" into its place.
#[cfg(windows)]
pub fn keep_in(folder: &Path) {
    if let Err(e) = LOG_FILE.open_in(folder) {
        tracing::warn!(error = %e, "the log file couldn't be written");
    }
}

/// Each panic into the log with its place. The message is whatever the code that panicked wrote
/// (an `expect`'s text, an `unwrap`'s error, a dependency's own), scrubbed like every line. Only a
/// debug build then hands it to the hook before (std's: stderr, with a backtrace under
/// `RUST_BACKTRACE=1`): that prints the message as it is, ids and all, which a release build keeps
/// out of every log.
fn log_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let place = panic.location().map(ToString::to_string).unwrap_or_default();
        let message = panic.payload_as_str().unwrap_or("(not text)");
        tracing::error!("panicked at {place}: {message}");
        if cfg!(debug_assertions) {
            before(panic);
        }
    }));
}

#[cfg(any(windows, test))]
const LOG: &str = "hush.log";
#[cfg(any(windows, test))]
const OLD_LOG: &str = "hush.log.1";

/// `hush.log` in a folder, kept to about `cap` bytes: a line that would pass it first moves the file
/// to `hush.log.1` (in place of the one there) and starts a new one; a longer line goes in alone.
/// While the move is refused (another program has either file open without delete sharing, as a
/// viewer following it may), lines go on in it past the cap. Until the folder is known (`open_in`),
/// lines wait in memory while they fit in `cap`; later ones are dropped. Opened for each line, never
/// held open: once another launch has moved the file, the next line goes into the new one. A line
/// that can't be written is dropped, as the fmt layer drops write errors, and the next tries again.
#[cfg(any(windows, test))]
struct LogFile {
    cap: u64,
    state: std::sync::Mutex<LogState>,
}

#[cfg(any(windows, test))]
enum LogState {
    Waiting(Vec<u8>),
    In(PathBuf),
}

#[cfg(any(windows, test))]
impl LogFile {
    const fn new(cap: u64) -> Self {
        Self {
            cap,
            state: std::sync::Mutex::new(LogState::Waiting(Vec::new())),
        }
    }

    fn open_in(&self, folder: &Path) -> std::io::Result<()> {
        // held through the waiting lines: a line logged meanwhile goes after them
        let mut state = self.lock();
        let LogState::Waiting(waiting) = std::mem::replace(&mut *state, LogState::In(folder.into())) else {
            return Ok(());
        };
        std::fs::create_dir_all(folder)?;
        self.put(folder, &waiting)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogState> {
        // nothing may panic or log while it's held: the panic hook logs here, on the same thread, and
        // would wait for it forever. Poisoned, it's taken as it is: the hook mustn't panic here
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn put(&self, folder: &Path, line: &[u8]) -> std::io::Result<()> {
        let log = folder.join(LOG);
        let open = || File::options().create(true).append(true).open(&log);
        let mut file = open()?;
        let len = file.metadata()?.len();
        if len > 0 && len + line.len() as u64 > self.cap {
            drop(file);
            // refused, the line goes on in this one (past the cap) rather than nowhere, and the next
            // line tries again
            let _ = std::fs::rename(&log, folder.join(OLD_LOG));
            file = open()?;
        }
        std::io::Write::write_all(&mut file, line)
    }
}

/// One event at a time (the fmt layer writes each whole).
#[cfg(any(windows, test))]
impl std::io::Write for &LogFile {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        let mut state = self.lock();
        match &mut *state {
            LogState::Waiting(lines) => {
                if (lines.len() + line.len()) as u64 <= self.cap {
                    lines.extend_from_slice(line);
                }
            }
            LogState::In(folder) => self.put(folder, line)?,
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `text` with service ids (UUIDs), keys and other long hex, phone numbers and byte dumps
/// blanked out. Known limit: base64 and phone numbers without their `+` pass; no log line is
/// known to print either.
fn scrub(text: &str) -> String {
    static SECRETS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            r"|[0-9a-f]{32,}",
            r"|\+[0-9]{7,15}",
            r"|\[(?:[0-9]{1,3}, ){15,}[0-9]{1,3}\]",
        ))
        .expect("a valid pattern")
    });
    SECRETS.replace_all(text, "<redacted>").into_owned()
}

/// Hands each event and span on to its layer (the log) with every field scrubbed.
struct Scrub<L>(L);

/// Fields as text.
#[derive(Default)]
struct Fields(Vec<(&'static str, String)>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push((field.name(), value.to_owned()));
    }

    /// As hex, so a key or a binary service id is blanked like one in text.
    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.0.push((field.name(), hex::encode(value)));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push((field.name(), format!("{value:?}")));
    }
}

/// Calls `then` with the values `record` gives `fields`, scrubbed.
fn scrubbed<T>(fields: &FieldSet, record: impl FnOnce(&mut dyn Visit), then: impl FnOnce(&ValueSet<'_>) -> T) -> T {
    let mut seen = Fields::default();
    record(&mut seen);
    let texts: Vec<_> = fields
        .iter()
        .map(|f| {
            seen.0
                .iter()
                .find(|(name, _)| *name == f.name())
                .map(|(_, v)| display(scrub(v)))
        })
        .collect();
    let values: Vec<Option<&dyn Value>> = texts.iter().map(|t| t.as_ref().map(|t| t as &dyn Value)).collect();
    then(&fields.value_set_all(&values))
}

impl<S: Subscriber + for<'a> LookupSpan<'a>, L: Layer<S>> Layer<S> for Scrub<L> {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        scrubbed(
            meta.fields(),
            |v| event.record(v),
            |values| {
                let scrubbed = match event.is_contextual() {
                    true => Event::new(meta, values),
                    false => Event::new_child_of(event.parent().cloned(), meta, values),
                };
                self.0.on_event(&scrubbed, ctx);
            },
        );
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        scrubbed(
            meta.fields(),
            |v| attrs.record(v),
            |values| {
                let scrubbed = match (attrs.is_contextual(), attrs.parent()) {
                    (true, _) => Attributes::new(meta, values),
                    (false, Some(parent)) => Attributes::child_of(parent.clone(), meta, values),
                    (false, None) => Attributes::new_root(meta, values),
                };
                self.0.on_new_span(&scrubbed, id, ctx);
            },
        );
    }

    fn on_record(&self, id: &Id, record: &Record<'_>, ctx: Context<'_, S>) {
        let Some(meta) = ctx.metadata(id) else { return };
        scrubbed(
            meta.fields(),
            |v| record.record(v),
            |values| self.0.on_record(id, &Record::new(values), ctx),
        );
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.0.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.0.on_exit(id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        self.0.on_close(id, ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use presage::libsignal_service::prelude::Uuid;
    use std::sync::{Arc, Mutex};

    /// Keeps each event's and span's fields as text.
    struct Capture(Arc<Mutex<Vec<String>>>);

    struct Text<'a>(&'a mut String);

    impl Visit for Text<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!("{}={value:?} ", field.name()));
        }
    }

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let mut line = String::new();
            event.record(&mut Text(&mut line));
            self.0.lock().unwrap().push(line);
        }

        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            let mut line = "span ".to_string();
            attrs.record(&mut Text(&mut line));
            self.0.lock().unwrap().push(line);
        }
    }

    #[test]
    fn no_service_id_phone_number_or_key_reaches_the_log() {
        let lines = Arc::new(Mutex::new(vec![]));
        let subscriber = tracing_subscriber::registry().with(Scrub(Capture(lines.clone())));
        let aci = "4a6e1f3c-2b7d-4c5e-9f80-1a2b3c4d5e6f";
        let uuid = Uuid::parse_str(aci).unwrap();
        let key = "ab".repeat(32);
        // as libsignal-service dumps one when it drops a message
        let envelope = presage::libsignal_service::proto::Envelope {
            source_service_id: Some(aci.into()),
            source_service_id_binary: Some(uuid.as_bytes().to_vec()),
            server_guid: Some("9f0c3a1e-5b6d-4e7f-8a9b-0c1d2e3f4a5b".into()),
            content: Some(vec![9; 40]),
            server_timestamp: Some(1_700_000_000_123),
            ..Default::default()
        };
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(sender = %aci, error = %format!("session with PNI:{} not found", aci.to_uppercase()), "a message couldn't be decrypted");
            tracing::warn!(
                "Thread(group={key}) has no message from +40712345678 at {}",
                1_700_000_000_000u64
            );
            tracing::warn!(envelope = ?vec![7u8; 32], chat = "0123456789abcdef", "dumped");
            tracing::warn!(?envelope, "Received a decryption error message.");
            tracing::warn!(id = uuid.as_bytes().as_slice(), pack = %crate::stickers::pack_tag(&[0xab; 16]), "bytes");
            tracing::warn_span!("a span", sender = %aci).in_scope(|| {});
        });
        let lines = lines.lock().unwrap();
        let all = lines.join("\n");
        let simple = uuid.simple().to_string();
        let bytes = format!("{:?}", uuid.as_bytes());
        for secret in [
            aci,
            &aci.to_uppercase(),
            &key,
            "40712345678",
            "7, 7, 7",
            "9, 9, 9",
            &simple,
            &bytes[1..20],
        ] {
            assert!(!all.contains(secret), "{secret} in {all}");
        }
        // what happened, its error kind, timestamps and opaque ids stay
        assert!(lines[0].contains("a message couldn't be decrypted") && lines[0].contains("session with PNI:"));
        assert!(lines[1].contains("1700000000000"));
        assert!(lines[2].contains("chat=0123456789abcdef"));
        assert!(lines[3].contains("Received a decryption error message.") && lines[3].contains("1700000000123"));
        assert!(
            lines[4].contains("pack=abababab"),
            "a pack's short tag stays: {}",
            lines[4]
        );
        assert!(lines[5].starts_with("span sender=<redacted>"), "{}", lines[5]);
    }

    /// A folder of its own in the temp folder, not made yet.
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hush-log-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn write(log: &LogFile, line: &str) {
        std::io::Write::write_all(&mut &*log, line.as_bytes()).unwrap();
    }

    #[test]
    fn lines_wait_for_the_folder_and_go_first_into_its_file() {
        let dir = temp_dir("waiting");
        let log = LogFile::new(12);
        for line in ["one\n", "two\n", "three\n"] {
            write(&log, line);
        }
        assert!(!dir.exists(), "made only once it's known");
        log.open_in(&dir).unwrap();
        let read = |name| std::fs::read_to_string(dir.join(name)).unwrap();
        // "three" didn't fit in the cap
        assert_eq!(read(LOG), "one\ntwo\n");
        write(&log, "four\n");
        assert_eq!((read(OLD_LOG), read(LOG)), ("one\ntwo\n".into(), "four\n".into()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn past_its_cap_the_log_starts_over_keeping_the_one_before() {
        let dir = temp_dir("rotating");
        let log = LogFile::new(10);
        log.open_in(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(LOG)).unwrap(), b"", "there from the start");
        let read = |name| std::fs::read_to_string(dir.join(name)).unwrap();
        write(&log, "aaaa\n");
        write(&log, "bbbb\n");
        assert_eq!(read(LOG), "aaaa\nbbbb\n", "up to the cap");
        assert!(!dir.join(OLD_LOG).exists());
        write(&log, "cccc\n");
        assert_eq!((read(OLD_LOG), read(LOG)), ("aaaa\nbbbb\n".into(), "cccc\n".into()));
        // the next launch goes on in it
        let again = LogFile::new(10);
        again.open_in(&dir).unwrap();
        write(&again, "dddd\n");
        assert_eq!(read(LOG), "cccc\ndddd\n");
        write(&again, "eeee\n");
        assert_eq!(
            (read(OLD_LOG), read(LOG)),
            ("cccc\ndddd\n".into(), "eeee\n".into()),
            "one kept"
        );
        // a line longer than the cap goes in whole, alone
        let long = format!("{}\n", "x".repeat(20));
        write(&again, &long);
        assert_eq!((read(OLD_LOG), read(LOG)), ("eeee\n".into(), long));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_that_cant_be_moved_goes_on_past_its_cap() {
        let dir = temp_dir("held");
        let log = LogFile::new(10);
        log.open_in(&dir).unwrap();
        // a folder with something in it can't be replaced, as a file held open can't on Windows
        std::fs::create_dir_all(dir.join(OLD_LOG).join("held")).unwrap();
        write(&log, "aaaa\nbbbb\n");
        write(&log, "cccc\n");
        let read = |name| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read(LOG), "aaaa\nbbbb\ncccc\n", "kept, past the cap");
        std::fs::remove_dir_all(dir.join(OLD_LOG)).unwrap();
        write(&log, "dddd\n");
        assert_eq!(
            (read(OLD_LOG), read(LOG)),
            ("aaaa\nbbbb\ncccc\n".into(), "dddd\n".into()),
            "moved once it can be"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_panic_is_logged_with_its_place_and_scrubbed() {
        // the hook as the app installs it, on every system: `init` hooks once, however many tests
        // open a core
        init();
        let lines = Arc::new(Mutex::new(vec![]));
        let subscriber = tracing_subscriber::registry().with(Scrub(Capture(lines.clone())));
        let aci = "4a6e1f3c-2b7d-4c5e-9f80-1a2b3c4d5e6f";
        let line = line!() + 2;
        let panicked = tracing::subscriber::with_default(subscriber, || {
            std::panic::catch_unwind(|| panic!("no session with {aci}"))
        });
        assert!(panicked.is_err());
        let lines = lines.lock().unwrap();
        let place = format!("panicked at {}:{line}:", file!());
        let logged = lines
            .iter()
            .filter(|l| l.contains(&place) && l.contains(": no session with <redacted>"));
        assert_eq!(logged.count(), 1, "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains(aci)), "{lines:?}");
    }
}
