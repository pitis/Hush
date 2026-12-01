use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use tokio::sync::mpsc;

use crate::actor::{self, Command};
use crate::backup;
use crate::download::Download;
use crate::error::CoreError;
use crate::events::{from_applied, CoreEvent, EventListener};
use crate::files::Kept;
use crate::groups::{GroupChange, GroupInfo, GroupJoined, GroupPreview};
use crate::projection::db::MAX_ATTACHMENT;
use crate::projection::{
    Attachment, BodyRange, ChatColor, ChatEvent, Conversation, ConversationKind, Message, MessageDetails, MessageKey,
    MessageKind, MessageStatus, OutgoingFile, PreviewDraft, ProjectionDb, Quote, RequestResponse, SearchHit,
    StickerPackInfo,
};
use crate::safety::SafetyNumber;
use crate::send::{self, Job, SendJob};

/// Signal's limit for attachments in one message.
const MAX_ATTACHMENTS: usize = 32;
/// A peek at a group's call gives up after this long.
const PEEK_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);
/// Quitting never waits on the core longer (it ends within about 4.5 s: its drain, then closing
/// presage's store).
const STOP_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The app's handle on the core. Cheap to call from any thread; Signal work happens on the core
/// thread and reports back through the `EventListener`.
/// Keep the `EventListener` free of strong references back to the `Client`: the core thread lives
/// as long as the `Client` does.
pub struct Client {
    commands: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    thread: Mutex<Option<JoinHandle<actor::FolderLock>>>,
    db: ProjectionDb,
    linked: Arc<AtomicBool>,
    own_aci: Arc<Mutex<Option<String>>>,
    listener: Arc<dyn EventListener>,
    data_dir: PathBuf,
    /// The databases' key: a restored backup is re-encrypted with it.
    db_key: String,
    /// Last `sent_at` handed out: own messages need unique timestamps (they are their identity).
    last_sent_at: Mutex<i64>,
    /// The highest vote count handed out per poll (author, sent_at): our vote is stored only once
    /// sent, so a second quick vote must not reuse the first one's count (others keep only a
    /// higher one).
    vote_counts: Mutex<std::collections::HashMap<(String, i64), u32>>,
    /// How many storage syncs were asked for (tests can't see the core's commands).
    #[cfg(test)]
    storage_sync_requests: std::sync::atomic::AtomicUsize,
    /// The block and request jobs queued, by name (tests can't see the core's commands).
    #[cfg(test)]
    sent_jobs: Mutex<Vec<String>>,
    /// Runs as a restore, unlink or relink starts changing the folder after the core, and as it
    /// ends (a test tries a second core there).
    #[cfg(test)]
    folder_hook: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Drop for Client {
    /// Stops the core thread and waits for it, so the data directory is free when this returns.
    fn drop(&mut self) {
        self.end_core();
    }
}

impl Client {
    fn end_core(&self) {
        drop(self.commands.lock().ok().and_then(|mut c| c.take()));
        if let Some(t) = self.thread.lock().ok().and_then(|mut t| t.take()) {
            let _ = t.join();
        }
    }

    /// Ends the core as `drop` does, for one still open as a test binary exits (`test_exit`).
    /// Returns how many connections its database keeps open, idle for good.
    #[cfg(any(test, feature = "test-exit"))]
    pub(crate) fn end_at_exit(&self) -> usize {
        self.end_core();
        self.db.pool().size() as usize
    }

    /// Files (or a sticker: its image is the one file) as a pending message; see `send_attachments`.
    async fn queue_files(
        &self,
        conversation_id: String,
        files: Vec<OutgoingFile>,
        caption: Option<String>,
        ranges: Vec<BodyRange>,
        quote: Option<Quote>,
        sticker: Option<crate::send::SendSticker>,
    ) -> Result<MessageKey, CoreError> {
        let invalid = |message: String| CoreError::InvalidInput { message };
        if files.is_empty() || files.len() > MAX_ATTACHMENTS {
            return Err(invalid(format!(
                "between 1 and {MAX_ATTACHMENTS} files can be sent at once"
            )));
        }
        for f in &files {
            let name = std::path::Path::new(&f.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let size = std::fs::metadata(&f.path)
                .map_err(|e| invalid(format!("{name} can't be read: {e}")))?
                .len();
            if size > MAX_ATTACHMENT {
                return Err(invalid(format!("{name} is larger than 100 MB")));
            }
        }
        if crate::send::recipient(&conversation_id).is_none() {
            return Err(invalid(format!("not a conversation: {conversation_id}")));
        }
        let author = self.own_aci().ok_or(CoreError::NotLinked)?;
        // the chat's timer; ours start disappearing when sent
        let expires_in = self.db.expire_timer(&conversation_id).await?;
        let (body, ranges) = match caption.map(|c| trimmed(&c, ranges)) {
            Some((c, r)) if !c.is_empty() => (Some(c), r),
            _ => (None, vec![]),
        };
        let mut message = Message {
            conversation_id: conversation_id.clone(),
            author,
            sent_at: self.next_sent_at(),
            received_at: 0,
            ranges: ranges.clone(),
            body: body.clone(),
            is_outgoing: true,
            status: MessageStatus::Pending,
            edited: false,
            deleted: false,
            quote: quote.clone(),
            kind: match &sticker {
                Some(s) => MessageKind::Sticker { emoji: s.emoji.clone() },
                None => MessageKind::Normal,
            },
            expires_in,
            expires_at: None,
            story: None,
        };
        let was_archived = self.is_archived(&conversation_id).await?;
        // as in send_text: a timestamp collision takes the next one
        for _ in 0..1000 {
            message.received_at = message.sent_at;
            message.expires_at = (expires_in > 0).then(|| message.sent_at + i64::from(expires_in) * 1000);
            if self
                .db
                .insert_outgoing(&message, &files, None, sticker.as_ref())
                .await?
            {
                break;
            }
            message.sent_at = self.next_sent_at();
        }
        self.unarchived_by_sending(&conversation_id, was_archived).await?;
        let key = message.key();
        self.listener.on_event(CoreEvent::MessageChanged {
            conversation_id: conversation_id.clone(),
            key: key.clone(),
        });
        let attachments = self.db.attachments(&key).await?.iter().map(|a| a.id).collect();
        let queued = self.send(Command::Send(Job::Text(SendJob {
            sticker: sticker.map(Box::new),
            preview: None,
            key: key.clone(),
            conversation_id,
            body,
            ranges,
            quote,
            attachments,
        })));
        if let Err(e) = queued {
            self.db.set_failed(&key).await?;
            return Err(e);
        }
        Ok(key)
    }

    fn next_sent_at(&self) -> i64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut last = self.last_sent_at.lock().unwrap_or_else(|e| e.into_inner());
        *last = now.max(*last + 1);
        *last
    }

    /// A stored message, or why there is none.
    /// Our next vote count on the poll `key`: above both what's stored and what was handed out.
    async fn next_vote_count(&self, key: &MessageKey, me: &str) -> Result<u32, CoreError> {
        let stored = self.db.my_poll_vote_count(key, me).await?;
        let mut handed = self.vote_counts.lock().map_err(|_| CoreError::InvalidInput {
            message: "vote counts unavailable".into(),
        })?;
        let slot = handed.entry((key.author.clone(), key.sent_at)).or_insert(0);
        *slot = (*slot).max(stored) + 1;
        Ok(*slot)
    }

    /// Where fetched preview images wait until sent.
    fn previews_dir(&self) -> PathBuf {
        self.data_dir.join(crate::files::PREVIEWS)
    }

    /// The stored link preview of our message `key`, for the send job.
    async fn send_preview(&self, key: &MessageKey) -> Result<Option<Box<crate::send::SendPreview>>, CoreError> {
        Ok(self.db.link_preview(key).await?.map(|p| {
            Box::new(crate::send::SendPreview {
                url: p.url,
                title: p.title,
                description: p.description,
                image: p.image.map(|i| i.id),
            })
        }))
    }

    async fn stored(&self, key: &MessageKey) -> Result<Message, CoreError> {
        self.db.message(key).await?.ok_or(CoreError::InvalidInput {
            message: "unknown message".into(),
        })
    }

    /// A conversation id that is well-formed and in the projection.
    async fn known_conversation(&self, id: &str) -> Result<(), CoreError> {
        check_conversation(id)?;
        if !self.db.has_conversation(id).await? {
            return Err(CoreError::InvalidInput {
                message: format!("no such chat: {}", self.db.opaque_id(id)),
            });
        }
        Ok(())
    }

    /// Queues a reaction, edit or delete of `conversation_id`'s message sent at `at`.
    fn send_mutation(
        &self,
        conversation_id: String,
        body: impl Into<presage::libsignal_service::content::ContentBody>,
        at: u64,
    ) -> Result<(), CoreError> {
        self.send(Command::Send(Job::Mutation {
            conversation_id,
            body: Box::new(body.into()),
            at,
        }))
    }

    async fn is_archived(&self, conversation_id: &str) -> Result<bool, CoreError> {
        Ok(self.db.chat_flags(conversation_id).await?.is_some_and(|f| f.archived))
    }

    /// Sending brought an archived chat back (the projection does that): the phone should know.
    async fn unarchived_by_sending(&self, conversation_id: &str, was_archived: bool) -> Result<(), CoreError> {
        if was_archived {
            self.db.set_archived(conversation_id, false).await?; // marks it for the sync
            self.request_storage_sync();
        }
        Ok(())
    }

    /// A chat setting changed here: the Storage Service sync writes it (debounced). If the core
    /// is closing, the dirty marks stay and the next start's sync writes them.
    fn request_storage_sync(&self) {
        #[cfg(test)]
        self.storage_sync_requests.fetch_add(1, Ordering::SeqCst);
        let _ = self.send(Command::StorageSync);
    }

    /// Queues a block or request job. If the core is closing it is lost: the storage record
    /// still carries a block or accept at the next start, but not a deletion or our profile key.
    fn queue(&self, job: Job) {
        #[cfg(test)]
        self.sent_jobs.lock().unwrap().push(match &job {
            Job::RequestResponse { response, .. } => format!("RequestResponse({response:?})"),
            Job::BlockedList => "BlockedList".into(),
            Job::ProfileKey { .. } => "ProfileKey".into(),
            Job::Receipts => "Receipts".into(),
            Job::ViewOnceOpen { .. } => "ViewOnceOpen".into(),
            _ => "other".into(),
        });
        if let Err(e) = self.send(Command::Send(job)) {
            tracing::warn!(error = %e, "a send job was dropped");
        }
    }

    /// Queues a download (if the core is closing it is lost: the next start's pass picks it up).
    fn download(&self, what: Download) -> Result<(), CoreError> {
        #[cfg(test)]
        self.sent_jobs.lock().unwrap().push(format!("{what:?}"));
        self.send(Command::Download(what))
    }

    /// A chat that can be blocked or deleted: known, and not Note to Self.
    async fn other_chat(&self, id: &str) -> Result<(), CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        self.known_conversation(id).await?;
        if id == format!("c:{me}") {
            return Err(CoreError::InvalidInput {
                message: "Note to Self can't be blocked or deleted".into(),
            });
        }
        Ok(())
    }

    fn send(&self, cmd: Command) -> Result<(), CoreError> {
        let commands = self.commands.lock().map_err(|_| CoreError::Closed)?;
        commands
            .as_ref()
            .ok_or(CoreError::Closed)?
            .send(cmd)
            .map_err(|_| CoreError::Closed)
    }
}

/// Writes the export of the chat `title` (see `Client::export_chat`) into a new folder in
/// `folder`; `files` are each message's attachments, `names` names ACIs. Returns its path.
/// Built in a hidden folder and named when done: a failure leaves nothing behind.
fn write_export(
    folder: &std::path::Path,
    title: &str,
    messages: &[Message],
    files: &[Vec<(crate::projection::Attachment, Option<Kept>)>],
    names: &std::collections::HashMap<String, String>,
) -> Result<String, CoreError> {
    let base = crate::export::file_name(title);
    let staging = folder.join(format!(".{base}.partial-{}", std::process::id()));
    remove(&staging, true).map_err(storage("can't clear an earlier attempt"))?;
    let built = fill_export(&staging, title, messages, files, names).and_then(|()| {
        // a new name, claimed atomically: an earlier export stays as it was
        for n in 1.. {
            let dir = folder.join(if n == 1 { base.clone() } else { format!("{base} {n}") });
            match std::fs::create_dir(&dir) {
                // (renaming over the empty folder just made is allowed)
                Ok(()) => {
                    return std::fs::rename(&staging, &dir)
                        .map(|()| dir.to_string_lossy().into_owned())
                        .map_err(storage("can't name the export folder"))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(storage("can't make the export folder")(e)),
            }
        }
        unreachable!("some name is free")
    });
    if built.is_err() {
        if let Err(e) = remove(&staging, true) {
            tracing::warn!(error = %e, "a half-written export stayed");
        }
    }
    built
}

/// The export's page and files, in `dir` (made).
fn fill_export(
    dir: &std::path::Path,
    title: &str,
    messages: &[Message],
    files: &[Vec<(crate::projection::Attachment, Option<Kept>)>],
    names: &std::collections::HashMap<String, String>,
) -> Result<(), CoreError> {
    std::fs::create_dir_all(dir.join("files")).map_err(storage("can't make the export folder"))?;
    let name = |aci: &str| names.get(aci).cloned().unwrap_or_else(|| aci.chars().take(8).collect());
    let mut exported = vec![];
    for (m, attachments) in messages.iter().zip(files) {
        let mut out = vec![];
        for (a, kept) in attachments {
            let shown = a.file_name.clone().unwrap_or_else(|| format!("file {}", a.id));
            let (mut path, mut missing) = (None, false);
            if let Some(source) = kept {
                let to = format!("files/{}-{}", a.id, crate::export::file_name(&shown));
                // decrypted: the export is for reading anywhere
                match source.copy_to(&dir.join(&to)) {
                    Ok(_) => path = Some(to),
                    // gone from disk since, or damaged: the page says so, and the rest still exports
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData) => {
                        tracing::warn!(attachment = a.id, error = %e, "an exported file is missing or damaged");
                        missing = true;
                    }
                    Err(e) => return Err(storage(&format!("can't copy file {}", a.id))(e)),
                }
            }
            out.push(crate::export::ExportedFile {
                path,
                missing,
                content_type: a.content_type.clone(),
                name: shown,
            });
        }
        exported.push(crate::export::Exported {
            message: m,
            author: name(&m.author),
            files: out,
        });
    }
    let html = crate::export::page(title, &exported, &chrono::Local, name);
    std::fs::write(dir.join("chat.html"), html).map_err(storage("can't write the transcript"))
}

/// Work folders in the data directory while backing up and restoring. In the latter, `RESTORED`
/// is the restored projection under this Mac's key and `READY` marks a backup read and the core
/// stopped: an open finishes that swap, and removes the folders otherwise.
const BACKING_UP: &str = "backup.tmp";
const RESTORING: &str = "restore.tmp";
const RESTORED: &str = "restored.db";
const READY: &str = "ready";

impl From<backup::BackupError> for CoreError {
    fn from(e: backup::BackupError) -> Self {
        match e {
            backup::BackupError::Io(message) => Self::Storage { message },
            e => Self::InvalidInput { message: e.to_string() },
        }
    }
}

/// A path's file name, for the log (names are ids, never what a file holds or who sent it).
fn logged_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn storage(what: &str) -> impl Fn(std::io::Error) -> CoreError + '_ {
    move |e| CoreError::Storage {
        message: format!("{what}: {e}"),
    }
}

/// Removes `path` (a file, or a folder with `dir`); already gone is fine.
fn remove(path: &std::path::Path, dir: bool) -> std::io::Result<()> {
    match if dir {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    } {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The backup at `out`: `manifest`, the exported projection in `work` and every file in `files`.
fn write_backup(
    out: &std::path::Path,
    passphrase: &str,
    manifest: &serde_json::Value,
    work: &std::path::Path,
    files: &std::path::Path,
) -> Result<(), CoreError> {
    let file = std::fs::File::create(out).map_err(storage("can't create the backup file"))?;
    let mut w = backup::Writer::new(std::io::BufWriter::new(file), passphrase)?;
    w.add_bytes(backup::MANIFEST, manifest.to_string().as_bytes())?;
    let db = std::fs::File::open(work.join(backup::DATABASE)).map_err(storage("can't read the database copy"))?;
    w.add_file(backup::DATABASE, db)?;
    let entries = match std::fs::read_dir(files) {
        Ok(entries) => entries.collect::<Result<Vec<_>, _>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e),
    }
    .map_err(storage("can't list the files"))?;
    for entry in entries {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // half-written copies (`.part`) and anything hidden aren't the chats' files
        if name.starts_with('.') || name.ends_with(".part") || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        match std::fs::File::open(entry.path()) {
            Ok(file) => w.add_file(&format!("{}/{name}", backup::FILES), file)?,
            // deleted since the database was copied: it shows as missing after a restore
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(file = %name, "a file went while it was backed up");
            }
            Err(e) => return Err(storage("can't read a file")(e)),
        }
    }
    let file = w
        .finish()?
        .into_inner()
        .map_err(|e| storage("can't write the backup file")(e.into_error()))?;
    file.sync_all().map_err(storage("can't write the backup file"))
}

/// Swaps a read backup in `RESTORING` in for the projection and files in `data_dir` (the core
/// stopped). Each step can run again, so a swap cut short finishes at the next open.
fn swap_in_restore(data_dir: &std::path::Path) -> std::io::Result<()> {
    let work = data_dir.join(RESTORING);
    let restored = work.join(RESTORED);
    if restored.exists() {
        // the old database's journal must not be replayed into the new one
        for suffix in ["-wal", "-shm"] {
            remove(&data_dir.join(format!("projection.db{suffix}")), false)?;
        }
        std::fs::rename(&restored, data_dir.join("projection.db"))?;
    }
    let files = work.join(backup::FILES);
    if files.exists() {
        remove(&data_dir.join(backup::FILES), true)?;
        std::fs::rename(&files, data_dir.join(backup::FILES))?;
    }
    std::fs::remove_dir_all(&work)
}

impl Client {
    /// Decrypts the backup at `path` into `work` and leaves its projection there as `RESTORED`,
    /// migrated and under this Mac's key, without the old link's pending history import.
    /// The backup isn't trusted: its database must have exactly the schema Hush makes, and its
    /// files plain names.
    async fn read_backup(&self, path: &str, passphrase: String, work: &std::path::Path) -> Result<(), CoreError> {
        let input = std::fs::File::open(path).map_err(storage("can't open the backup file"))?;
        let dest = work.to_path_buf();
        let manifest =
            tokio::task::spawn_blocking(move || backup::extract(std::io::BufReader::new(input), &passphrase, &dest))
                .await
                .map_err(|e| CoreError::Storage { message: e.to_string() })??;
        let damaged = |what: &str| CoreError::InvalidInput {
            message: format!("the backup is damaged: {what}"),
        };
        let manifest: serde_json::Value =
            serde_json::from_slice(&manifest).map_err(|_| damaged("its manifest is unreadable"))?;
        match manifest["format"].as_u64() {
            Some(1) => {}
            Some(_) => {
                return Err(CoreError::InvalidInput {
                    message: "the backup is from a newer Hush".into(),
                })
            }
            None => return Err(damaged("its manifest is unreadable")),
        }
        let key = manifest["key"]
            .as_str()
            .ok_or_else(|| damaged("its manifest is unreadable"))?;
        let url = format!("sqlite://{}", work.join(backup::DATABASE).display());
        let db = match ProjectionDb::open(&url, Some(key)).await {
            Ok(db) => db,
            Err(sqlx::Error::Migrate(e)) if matches!(*e, sqlx::migrate::MigrateError::VersionMissing(_)) => {
                return Err(CoreError::InvalidInput {
                    message: "the backup is from a newer Hush".into(),
                })
            }
            Err(e) => {
                tracing::error!(error = %e, "a restored database didn't open");
                return Err(damaged("its database doesn't open"));
            }
        };
        let ready = async {
            let fresh = ProjectionDb::open("sqlite::memory:", None).await?;
            let same = db.schema().await? == fresh.schema().await?;
            fresh.close().await;
            if !same || !db.restored_files_are_plain(&work.join(backup::FILES)).await? {
                return Ok(false);
            }
            db.clear_history_state().await?;
            db.export_to(&work.join(RESTORED), &self.db_key).await?;
            Ok::<_, sqlx::Error>(true)
        }
        .await;
        db.close().await;
        if !ready? {
            return Err(damaged("its database isn't one Hush made"));
        }
        Ok(())
    }

    /// Waits for the core thread to end, so nothing writes the files again, and takes back the
    /// data folder's lock it held (none if it panicked, or another call joined it).
    async fn join_core(&self, why: &str) -> Option<actor::FolderLock> {
        drop(self.commands.lock().ok().and_then(|mut c| c.take()));
        let thread = self.thread.lock().ok().and_then(|mut t| t.take())?;
        match tokio::task::spawn_blocking(move || thread.join()).await {
            Ok(Ok(lock)) => Some(lock),
            _ => {
                tracing::error!(why, "the core thread ended abnormally");
                None
            }
        }
    }

    /// `join_core`, keeping the lock: no other Hush opens the data while the caller changes the
    /// folder. The caller drops it before it returns: the app opens a new `Client` next, which
    /// the lock would refuse.
    async fn join_core_locked(&self, why: &str) -> Result<actor::FolderLock, CoreError> {
        let lock = match self.join_core(why).await {
            Some(lock) => lock,
            // none handed back (a panic dropped it, or another call such as `stop` joined the
            // thread): taken again; `AlreadyOpen` while it's still held, here or by another Hush
            None => actor::lock(&self.data_dir)
                .inspect_err(|e| tracing::error!(why, error = %e, "the data folder's lock couldn't be taken back"))?,
        };
        #[cfg(test)]
        self.run_folder_hook();
        Ok(lock)
    }

    #[cfg(test)]
    fn run_folder_hook(&self) {
        if let Some(hook) = self.folder_hook.lock().unwrap().as_ref() {
            hook();
        }
    }

    /// Removes presage's store (the core stopped): this Mac links as a new device.
    fn drop_presage(&self) -> Result<(), CoreError> {
        let removing = storage("can't remove the old link");
        for suffix in ["", "-wal", "-shm"] {
            remove(&self.data_dir.join(format!("presage.db{suffix}")), false).map_err(&removing)?;
        }
        // presage's packs go with its store: so do our copies of their images
        remove(&self.data_dir.join(crate::files::STICKERS), true).map_err(&removing)?;
        remove(&self.data_dir.join("history.tmp"), false).map_err(&removing)
    }

    /// Stops the core and drops presage's store if still unlinked (true); false: it was linked
    /// meanwhile, and runs on. Once the core is joined its lock is in `lock`, even if an error
    /// follows: the caller holds it until it's done with the folder.
    async fn stop_unlinked(&self, lock: &mut Option<actor::FolderLock>) -> Result<bool, CoreError> {
        let (done, stopped) = tokio::sync::oneshot::channel();
        self.send(Command::StopUnlinked { done })?;
        if !stopped.await.map_err(|_| CoreError::Closed)? {
            return Ok(false);
        }
        *lock = Some(self.join_core_locked("restoring").await?);
        self.db.close().await;
        self.drop_presage()?;
        Ok(true)
    }

    /// The restore after the backup is read in `work`: stop the core (its lock in `lock`), mark,
    /// swap.
    async fn swap_restore(
        &self,
        work: &std::path::Path,
        lock: &mut Option<actor::FolderLock>,
    ) -> Result<(), CoreError> {
        if !self.stop_unlinked(lock).await? {
            return Err(CoreError::InvalidInput {
                message: "this computer was linked meanwhile: nothing was restored".into(),
            });
        }
        let swapping = storage("can't put the backup in place");
        let ready = std::fs::File::create(work.join(READY)).map_err(&swapping)?;
        ready.sync_all().map_err(&swapping)?;
        swap_in_restore(&self.data_dir).map_err(&swapping)
    }
}

impl Client {
    /// Opens (creating if needed) the data in `data_dir` with the 64-hex-char `db_key_hex`.
    pub fn open(
        data_dir: String,
        db_key_hex: String,
        listener: Arc<dyn EventListener>,
    ) -> Result<Arc<Self>, CoreError> {
        crate::logging::init();
        let linked = Arc::new(AtomicBool::new(false));
        let own_aci = Arc::new(Mutex::new(None));
        let data_dir = PathBuf::from(data_dir);
        // first: a second Hush, refused the data, must leave the running one's folders alone
        let lock = actor::lock(&data_dir)?;
        // preview images of drafts from before (never sent) don't stay, nor a backup's leftovers,
        // nor sticker images from before they were encrypted (copies of presage's, written again
        // encrypted); a restore stopped while it swapped finishes
        if data_dir.join(RESTORING).join(READY).exists() {
            swap_in_restore(&data_dir).map_err(storage("can't finish restoring the backup"))?;
        }
        for left in [crate::files::PREVIEWS, "stickers", BACKING_UP, RESTORING] {
            if let Err(e) = remove(&data_dir.join(left), true) {
                tracing::warn!(folder = left, error = %e, "a folder left from before couldn't be removed");
            }
        }
        let h = actor::spawn(
            lock,
            data_dir.clone(),
            db_key_hex.clone(),
            listener.clone(),
            linked.clone(),
            own_aci.clone(),
        )?;
        let client = Arc::new(Self {
            commands: Mutex::new(Some(h.commands)),
            thread: Mutex::new(Some(h.thread)),
            db: h.projection,
            linked,
            own_aci,
            listener,
            data_dir,
            db_key: db_key_hex,
            last_sent_at: Mutex::new(0),
            vote_counts: Default::default(),
            #[cfg(test)]
            storage_sync_requests: Default::default(),
            #[cfg(test)]
            sent_jobs: Default::default(),
            #[cfg(test)]
            folder_hook: Default::default(),
        });
        #[cfg(any(test, feature = "test-exit"))]
        crate::test_exit::opened(&client);
        Ok(client)
    }

    /// Our own ACI once linked; own messages carry it as their author.
    pub fn own_aci(&self) -> Option<String> {
        self.own_aci.lock().ok().and_then(|a| a.clone())
    }

    pub fn is_linked(&self) -> bool {
        self.linked.load(Ordering::SeqCst)
    }

    /// A chat's id (or anyone's) as notifications and logs may show it: its keyed hash, the
    /// same for as long as this Mac stays linked, naming no one to whoever reads it.
    pub fn opaque_id(&self, id: String) -> String {
        self.db.opaque_id(&id)
    }

    /// Starts linking as a secondary device: emits `LinkUrl`, then `Linked`, or `Error` and
    /// `Connection(Unlinked)` (the code expires after 5 minutes). Call `start` after `Linked`.
    pub fn link(&self, device_name: String) -> Result<(), CoreError> {
        self.send(Command::Link { device_name })
    }

    /// Starts receiving (idempotent). Emits `Connection`, `MessageChanged`, `Ready`, …
    pub fn start(&self) -> Result<(), CoreError> {
        self.send(Command::Start)
    }

    /// Reconnects now: when the network comes back, or the user taps "Retry".
    pub fn reconnect(&self) -> Result<(), CoreError> {
        self.send(Command::Reconnect)
    }

    /// Starts a new secure session with the contact of a 1:1 chat (after messages from them
    /// couldn't be decrypted).
    pub fn reset_session(&self, conversation_id: String) -> Result<(), CoreError> {
        // presage resets sessions with an ACI only
        let aci = |id: &str| id.strip_prefix("c:").is_some_and(|rest| !rest.starts_with("PNI:"));
        if !matches!(send::recipient(&conversation_id), Some(send::Recipient::Direct(_))) || !aci(&conversation_id) {
            return Err(CoreError::InvalidInput {
                message: format!(
                    "not a 1:1 chat with a known contact: {}",
                    self.db.opaque_id(&conversation_id)
                ),
            });
        }
        self.send(Command::ResetSession { conversation_id })
    }

    /// Starts a voice call in a 1:1 chat (`CallChanged` events follow; the call window opens
    /// on `Outgoing`).
    pub fn start_call(&self, conversation_id: String) -> Result<(), CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        let aci = conversation_id
            .strip_prefix("c:")
            .filter(|rest| !rest.starts_with("PNI:") && !rest.is_empty());
        let Some(peer_aci) = aci else {
            return Err(CoreError::InvalidInput {
                message: format!(
                    "not a 1:1 chat with a known contact: {}",
                    self.db.opaque_id(&conversation_id)
                ),
            });
        };
        self.send(Command::Call(crate::calls::actor::CallCommand::Start {
            peer_aci: peer_aci.to_owned(),
        }))
    }

    /// Who's in a group chat's call, as Signal's call server says: no one joined, no call going.
    pub async fn peek_group_call(&self, conversation_id: String) -> Result<crate::calls::GroupCallPeek, CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        if crate::projection::ids::group_key(&conversation_id).is_none() {
            return Err(CoreError::InvalidInput {
                message: "only a group's call can be looked into".into(),
            });
        }
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::PeekGroupCall { conversation_id, done })?;
        // the group's credentials, its token and the call server, each a request: not forever
        let answered = tokio::time::timeout(PEEK_WITHIN, answer)
            .await
            .map_err(|_| CoreError::Network {
                message: "the call server didn't answer in time".into(),
            })?;
        answered
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })
    }

    /// Joins a group chat's call, starting it if none is going; `ring`: the group's phones ring
    /// (Signal's apps ring groups under 16 members). `GroupCallChanged` events follow.
    pub fn join_group_call(&self, conversation_id: String, ring: bool) -> Result<(), CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        let Some(group_id) = crate::projection::ids::group_identifier(&conversation_id) else {
            return Err(CoreError::InvalidInput {
                message: "only a group's call can be joined".into(),
            });
        };
        self.send(Command::Call(crate::calls::actor::CallCommand::JoinGroup {
            conversation_id,
            group_id,
            ring,
        }))
    }

    /// Declines a group call's ring (`CoreEvent::GroupRing`); joining the call answers it.
    pub fn decline_group_ring(&self, conversation_id: String, ring_id: i64) -> Result<(), CoreError> {
        let Some(group_id) = crate::projection::ids::group_identifier(&conversation_id) else {
            return Err(CoreError::InvalidInput {
                message: "only a group's call rings like this".into(),
            });
        };
        self.send(Command::Call(crate::calls::actor::CallCommand::CancelRing {
            group_id,
            ring_id,
            declined: true,
        }))
    }

    /// A group call's ring stopped here unanswered (`GroupRingState::Missed` while it rang): its
    /// chat shows a missed group call from `sender_aci`, now (`ChatEventAdded` follows).
    pub fn missed_group_ring(&self, conversation_id: String, sender_aci: String) -> Result<(), CoreError> {
        if ConversationKind::from_id(&conversation_id) != Some(ConversationKind::Group) {
            return Err(CoreError::InvalidInput {
                message: "only a group's call rings like this".into(),
            });
        }
        self.send(Command::MissedGroupRing {
            conversation_id,
            sender_aci,
        })
    }

    /// Leaves the group call joined.
    pub fn leave_group_call(&self) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::LeaveGroup))
    }

    /// Accepts the ringing incoming call.
    pub fn accept_call(&self) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::Accept))
    }

    /// Hangs up the active call (or declines the ringing one).
    pub fn hangup_call(&self) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::Hangup))
    }

    /// Mutes or unmutes our microphone in the active call.
    pub fn set_call_muted(&self, muted: bool) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::SetMuted(muted)))
    }

    /// Switches the call microphone (an id from `call_audio_devices`).
    pub fn set_call_audio_input(&self, id: String) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::SetAudioInput(id)))
    }

    /// Switches the call speaker (an id from `call_audio_devices`).
    pub fn set_call_audio_output(&self, id: String) -> Result<(), CoreError> {
        self.send(Command::Call(crate::calls::actor::CallCommand::SetAudioOutput(id)))
    }

    /// "Continue without history": stops the history import (or clears a failed one), deletes
    /// the archive and its state, and starts receiving.
    pub fn cancel_history(&self) -> Result<(), CoreError> {
        self.send(Command::CancelHistory)
    }

    /// After a failed history transfer: picks the import up from where it stopped.
    pub fn retry_history(&self) -> Result<(), CoreError> {
        self.send(Command::Start)
    }

    /// Downloads an attachment that didn't download by itself (or failed). Reported through
    /// `AttachmentChanged`.
    pub fn download_attachment(&self, id: i64) -> Result<(), CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        self.download(Download::One(id))
    }

    /// The user is typing in a conversation (`started`), or stopped (sent, cleared the field, left
    /// the chat). Call it on every change of the field; typing stops by itself after `TYPING_IDLE`
    /// (10 s) without one. Nothing is sent in Note to Self, or unless the account's typing indicators
    /// setting is on.
    pub fn set_typing(&self, conversation_id: String, started: bool) -> Result<(), CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        if send::recipient(&conversation_id).is_none() {
            return Err(CoreError::InvalidInput {
                message: format!("not a conversation: {conversation_id}"),
            });
        }
        if self.own_aci().is_some_and(|me| conversation_id == format!("c:{me}")) {
            return Ok(());
        }
        self.send(Command::Typing {
            conversation_id,
            started,
        })
    }
}

/// The ranges that fit `text` (counted in UTF-16 units, as Signal counts them); a sender's app
/// could otherwise send ranges the recipients can't place.
fn fitting(text: &str, mut ranges: Vec<BodyRange>) -> Vec<BodyRange> {
    let units = text.encode_utf16().count() as u64;
    ranges.retain(|r| r.length > 0 && u64::from(r.start) + u64::from(r.length) <= units);
    ranges
}

/// `text` without surrounding whitespace, its ranges moved and cut to match (a range only on
/// the whitespace goes).
fn trimmed(text: &str, ranges: Vec<BodyRange>) -> (String, Vec<BodyRange>) {
    let lead = text.len() - text.trim_start().len();
    let shift = text[..lead].encode_utf16().count() as u64;
    let kept = text.trim().to_string();
    let units = kept.encode_utf16().count() as u64;
    let ranges = ranges
        .into_iter()
        .filter_map(|r| {
            let start = u64::from(r.start).max(shift) - shift;
            let end = (u64::from(r.start) + u64::from(r.length))
                .saturating_sub(shift)
                .min(units);
            (end > start).then(|| BodyRange {
                start: start as u32,
                length: (end - start) as u32,
                ..r
            })
        })
        .collect();
    (kept, ranges)
}

impl Client {
    /// Shows `body` at once as a pending message and queues it for sending (it moves to Sent or
    /// Failed, reported through `MessageChanged`). Returns the new message's key. `ranges` are
    /// its styles and mentions; ones that don't fit the text are dropped. `preview` goes with it
    /// when its link is in the text (recipients drop it otherwise).
    pub async fn send_text(
        &self,
        conversation_id: String,
        body: String,
        ranges: Vec<BodyRange>,
        quote: Option<Quote>,
        preview: Option<PreviewDraft>,
    ) -> Result<MessageKey, CoreError> {
        let preview = preview.filter(|p| body.contains(&p.url));
        if body.trim().is_empty() {
            return Err(CoreError::InvalidInput {
                message: "empty message".into(),
            });
        }
        if crate::send::recipient(&conversation_id).is_none() {
            return Err(CoreError::InvalidInput {
                message: format!("not a conversation: {conversation_id}"),
            });
        }
        let author = self.own_aci().ok_or(CoreError::NotLinked)?;
        // the chat's timer; ours start disappearing when sent
        let expires_in = self.db.expire_timer(&conversation_id).await?;
        let mut message = Message {
            conversation_id: conversation_id.clone(),
            author,
            sent_at: self.next_sent_at(),
            received_at: 0,
            ranges: fitting(&body, ranges),
            body: Some(body.clone()),
            is_outgoing: true,
            status: MessageStatus::Pending,
            edited: false,
            deleted: false,
            quote: quote.clone(),
            kind: MessageKind::Normal,
            expires_in,
            expires_at: None,
            story: None,
        };
        let was_archived = self.is_archived(&conversation_id).await?;
        // (author, sent_at) is the identity: on a collision (a phone-sent message in the same ms,
        // a clock that went back) take the next timestamp rather than dropping the message.
        for _ in 0..1000 {
            message.received_at = message.sent_at;
            message.expires_at = (expires_in > 0).then(|| message.sent_at + i64::from(expires_in) * 1000);
            if self.db.insert_outgoing(&message, &[], preview.as_ref(), None).await? {
                break;
            }
            message.sent_at = self.next_sent_at();
        }
        // the fetched image was copied: it isn't kept twice (and not past the message)
        if let Some(image) = preview.as_ref().and_then(|p| p.image.as_ref()) {
            if std::path::Path::new(&image.path).starts_with(self.previews_dir()) {
                let _ = std::fs::remove_file(&image.path);
            }
        }
        self.unarchived_by_sending(&conversation_id, was_archived).await?;
        let key = message.key();
        let preview = self.send_preview(&key).await?;
        self.listener.on_event(CoreEvent::MessageChanged {
            conversation_id: conversation_id.clone(),
            key: key.clone(),
        });
        let queued = self.send(Command::Send(Job::Text(SendJob {
            sticker: None,
            preview,
            key: key.clone(),
            conversation_id,
            body: Some(body),
            ranges: message.ranges.clone(),
            quote,
            attachments: vec![],
        })));
        if let Err(e) = queued {
            self.db.set_failed(&key).await?;
            return Err(e);
        }
        Ok(key)
    }

    /// A preview for the first https link in `text`, from its page: None when there's no link,
    /// the page says nothing, or the phone hasn't allowed link previews ("Generate link
    /// previews"; until it says, no page is fetched). Its image is saved to a file to send.
    pub async fn link_preview_for(&self, text: String) -> Result<Option<PreviewDraft>, CoreError> {
        if self.db.settings().await?.link_previews != Some(true) {
            return Ok(None);
        }
        let Some((typed, url)) = crate::link_preview::first_link(&text) else {
            return Ok(None);
        };
        let fetched = crate::link_preview::fetch(&url)
            .await
            .map_err(|message| CoreError::Network { message })?;
        let info = fetched.info;
        if info.title.is_none() && fetched.image.is_none() {
            return Ok(None);
        }
        let image = match fetched.image {
            Some((bytes, content_type)) => {
                // one draft at a time: an earlier one (dismissed, edited away) goes
                let dir = self.previews_dir();
                let _ = std::fs::remove_dir_all(&dir);
                // named by a timestamp nothing else takes (the one a message would get)
                let path = dir.join(self.next_sent_at().to_string());
                let key = self.db.derived_key(&path).ok_or_else(|| CoreError::Storage {
                    message: "no folder for preview images".into(),
                })?;
                let saved = std::fs::create_dir_all(&dir)
                    .and_then(|_| crate::files::seal(bytes.as_slice(), &path, &key))
                    .inspect_err(|e| tracing::warn!(error = %e, "a link preview's image couldn't be kept"));
                // without the image the preview still says what the link is
                saved.ok().map(|_| OutgoingFile {
                    path: path.to_string_lossy().into_owned(),
                    content_type,
                    width: None,
                    height: None,
                    is_voice_note: false,
                })
            }
            None => None,
        };
        Ok(Some(PreviewDraft {
            url: typed,
            title: info.title,
            description: info.description,
            image,
        }))
    }

    /// Re-queues a Failed message. Returns false if it isn't Failed.
    pub async fn retry(&self, key: MessageKey) -> Result<bool, CoreError> {
        if !self.db.set_pending(&key).await? {
            return Ok(false);
        }
        let m = self.db.message(&key).await?.ok_or(CoreError::InvalidInput {
            message: "unknown message".into(),
        })?;
        self.listener.on_event(CoreEvent::MessageChanged {
            conversation_id: m.conversation_id.clone(),
            key: key.clone(),
        });
        let attachments = self.db.attachments(&key).await?.iter().map(|a| a.id).collect();
        let preview = self.send_preview(&key).await?;
        let sticker = self.db.outgoing_sticker(&key).await?.map(Box::new);
        self.send(Command::Send(Job::Text(SendJob {
            sticker,
            preview,
            key,
            conversation_id: m.conversation_id,
            body: m.body,
            ranges: m.ranges,
            quote: m.quote,
            attachments,
        })))?;
        Ok(true)
    }

    /// Sends files (with an optional caption) like `send_text`: shown at once as a pending
    /// message, with a copy of each file kept by Hush; uploaded, then sent.
    pub async fn send_attachments(
        &self,
        conversation_id: String,
        files: Vec<OutgoingFile>,
        caption: Option<String>,
        ranges: Vec<BodyRange>,
        quote: Option<Quote>,
    ) -> Result<MessageKey, CoreError> {
        self.queue_files(conversation_id, files, caption, ranges, quote, None)
            .await
    }

    /// The installed sticker packs, by title, for the picker: each sticker we have the image of.
    pub async fn sticker_packs(&self) -> Result<Vec<StickerPackInfo>, CoreError> {
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::StickerPacks { done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Storage { message })
    }

    /// Adds the sticker pack a sticker link names (signal.art's "add stickers" link); our other
    /// devices are told, as when the phone adds one.
    pub async fn add_sticker_pack(&self, link: String) -> Result<(), CoreError> {
        let (id, key) = crate::stickers::parse_link(&link).ok_or(CoreError::InvalidInput {
            message: "not a sticker pack link".into(),
        })?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::InstallStickerPack { id, key, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })
    }

    /// Sends sticker `sticker_id` of the installed pack `pack_id` (hex, as listed): shown at once
    /// as a pending message, like files.
    pub async fn send_sticker(
        &self,
        conversation_id: String,
        pack_id: String,
        sticker_id: u32,
        quote: Option<Quote>,
    ) -> Result<MessageKey, CoreError> {
        let invalid = |message: &str| CoreError::InvalidInput {
            message: message.into(),
        };
        let id = hex::decode(&pack_id).map_err(|_| invalid("that sticker pack isn't installed"))?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::Sticker {
            pack_id: id.clone(),
            sticker_id,
            done,
        })?;
        let chosen = answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Storage { message })?
            .ok_or(invalid("that sticker isn't installed"))?;
        let content_type = match chosen.content_type {
            t if !t.is_empty() => t,
            _ => "image/webp".into(),
        };
        let file = OutgoingFile {
            path: chosen.info.path.clone(),
            content_type,
            width: None,
            height: None,
            is_voice_note: false,
        };
        let sticker = crate::send::SendSticker {
            pack_id: id,
            pack_key: chosen.pack_key,
            sticker_id,
            emoji: chosen.info.emoji,
        };
        self.queue_files(conversation_id, vec![file], None, vec![], quote, Some(sticker))
            .await
    }

    /// Unlinks this Mac and removes all its Signal data (databases and files): after telling the
    /// server (`tell_server`; a `Network` error if it can't be reached, and nothing is removed),
    /// or only here (the phone already removed it). The core stops; open a new `Client` to link
    /// again. The app removes the database key.
    pub async fn unlink(&self, tell_server: bool) -> Result<(), CoreError> {
        let (done, stopped) = tokio::sync::oneshot::channel();
        self.send(Command::Unlink { tell_server, done })?;
        stopped
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        // the core thread is ending: wait for it, so nothing writes the files again
        let _lock = self.join_core_locked("unlinking").await?;
        // this handle's own connection to the projection too, before its file goes
        self.db.close().await;
        let storage = |e: std::io::Error| CoreError::Storage { message: e.to_string() };
        // the projection first: a half-done wipe must not leave old messages next to a new link
        for db in ["projection.db", "presage.db"] {
            for suffix in ["", "-wal", "-shm"] {
                match std::fs::remove_file(self.data_dir.join(format!("{db}{suffix}"))) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(storage(e)),
                    _ => {}
                }
            }
        }
        // sticker images are copies out of presage's store
        for dir in ["attachments", crate::files::STICKERS] {
            match std::fs::remove_dir_all(self.data_dir.join(dir)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(storage(e)),
                _ => {}
            }
        }
        #[cfg(test)]
        self.run_folder_hook();
        Ok(())
    }

    /// The microphones and speakers a call can use. Starts the audio engine if needed.
    pub async fn call_audio_devices(&self) -> Result<crate::calls::AudioDevices, CoreError> {
        if !self.is_linked() {
            return Err(CoreError::NotLinked);
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.send(Command::Call(crate::calls::actor::CallCommand::ListAudioDevices {
            reply,
        }))?;
        rx.await.map_err(|_| CoreError::Closed)
    }

    /// A history import is waiting, downloading or importing: set right after linking when the
    /// phone offered history, cleared when it finishes or is abandoned. While it is, the app
    /// shows the progress screen (`HistoryProgress` events follow).
    pub async fn history_pending(&self) -> Result<bool, CoreError> {
        Ok(self.db.history_state().await?.is_some())
    }

    /// Relink to transfer history: stops the core and removes presage's store (this Mac becomes
    /// a new linked device) but keeps every shown conversation and file. Open a new `Client`
    /// and `link` afterwards; the import then merges the phone's history in.
    pub async fn relink(&self) -> Result<(), CoreError> {
        let (done, stopped) = tokio::sync::oneshot::channel();
        self.send(Command::Relink { done })?;
        stopped.await.map_err(|_| CoreError::Closed)?;
        let _lock = self.join_core_locked("relinking").await?;
        // a stale import (its key belongs to the old link) must not resume against the new one
        self.db.clear_history_state().await?;
        self.db.close().await;
        self.drop_presage()?;
        #[cfg(test)]
        self.run_folder_hook();
        Ok(())
    }

    /// Stops the core as the app quits, within `STOP_WITHIN`: what the open connection has read
    /// is handled first (the server counts it as delivered, so it never comes again). Nothing
    /// works after.
    pub async fn stop(&self) {
        let stopping = async {
            let (done, stopped) = tokio::sync::oneshot::channel();
            if self.send(Command::Stop { done }).is_ok() {
                let _ = stopped.await;
            }
            self.join_core("stopping").await;
        };
        // the core may be busy with a long command first (an unlink waits up to 15 s)
        if tokio::time::timeout(STOP_WITHIN, stopping).await.is_err() {
            tracing::error!("the core didn't stop in time: quitting anyway");
        }
    }

    /// Writes a backup of every chat and file here to `path` (replaced), encrypted with
    /// `passphrase` (at least 8 characters). Linked or not.
    pub async fn back_up(&self, path: String, passphrase: String) -> Result<(), CoreError> {
        if passphrase.chars().count() < backup::MIN_PASSPHRASE {
            return Err(CoreError::InvalidInput {
                message: format!("the passphrase needs at least {} characters", backup::MIN_PASSPHRASE),
            });
        }
        let work = self.data_dir.join(BACKING_UP);
        remove(&work, true).map_err(storage("can't clear the work folder"))?;
        std::fs::create_dir_all(&work).map_err(storage("can't make the work folder"))?;
        // written next to `path` and moved over it when done: a failure keeps what was there
        let (out, part) = (PathBuf::from(&path), PathBuf::from(format!("{path}.part")));
        // the database is copied under a key of its own, which the manifest carries inside
        let key = hex::encode(rand::random::<[u8; 32]>());
        let written = match self.db.export_to(&work.join(backup::DATABASE), &key).await {
            Ok(()) => {
                let manifest =
                    serde_json::json!({ "format": 1, "key": key, "createdAt": chrono::Utc::now().timestamp_millis() });
                let (work, files, to) = (work.clone(), self.data_dir.join(backup::FILES), part.clone());
                tokio::task::spawn_blocking(move || write_backup(&to, &passphrase, &manifest, &work, &files))
                    .await
                    .unwrap_or_else(|e| Err(CoreError::Storage { message: e.to_string() }))
                    .and_then(|()| std::fs::rename(&part, &out).map_err(storage("can't save the backup file")))
            }
            Err(e) => Err(CoreError::Storage {
                message: format!("can't copy the database: {e}"),
            }),
        };
        if let Err(e) = remove(&work, true) {
            tracing::warn!(error = %e, "the backup's work folder stayed");
        }
        if let Err(e) = &written {
            tracing::error!(error = %e, "backing up failed");
            if let Err(e) = remove(&part, false) {
                tracing::warn!(error = %e, "a half-written backup stayed");
            }
        }
        written
    }

    /// Replaces every chat and file here with the backup at `path`, before linking: open a new
    /// `Client` and `link` afterwards (the phone's history merges in, as when relinking).
    /// `InvalidInput`: nothing changed and the core runs on (a wrong passphrase, a damaged
    /// backup, a file that can't be read, or this Mac linked meanwhile). Otherwise the core has
    /// stopped (`Closed` from then on); a swap cut short finishes at the next open.
    pub async fn restore_backup(&self, path: String, passphrase: String) -> Result<(), CoreError> {
        if self.is_linked() {
            return Err(CoreError::InvalidInput {
                message: "a backup can only be restored before linking".into(),
            });
        }
        let work = self.data_dir.join(RESTORING);
        // the core's lock once it stopped, held until the restore is over (cleaning up included)
        let mut lock = None;
        let restored = async {
            let read = match remove(&work, true) {
                Ok(()) => self.read_backup(&path, passphrase, &work).await,
                Err(e) => Err(storage("can't clear the work folder")(e)),
            };
            read.map_err(|e| match e {
                CoreError::Storage { message } => CoreError::InvalidInput {
                    message: format!("couldn't read the backup: {message}"),
                },
                e => e,
            })?;
            self.swap_restore(&work, &mut lock).await
        }
        .await;
        if let Err(e) = &restored {
            tracing::error!(error = %e, "restoring a backup failed");
            // only a backup that is in place but not yet swapped in (READY) is kept; and none
            // once the lock went to another core (`AlreadyOpen`): the folder is that one's
            if !matches!(e, CoreError::AlreadyOpen) && !work.join(READY).exists() {
                let _ = std::fs::remove_dir_all(&work);
            }
        }
        #[cfg(test)]
        self.run_folder_hook();
        restored
    }

    /// Exports the chat `conversation_id` into a new folder in `folder`, named after it: a
    /// `chat.html` transcript anyone can open and its downloaded files in `files/`. Returns the
    /// new folder's path.
    pub async fn export_chat(&self, conversation_id: String, folder: String) -> Result<String, CoreError> {
        self.known_conversation(&conversation_id).await?;
        // newest page first, each oldest first
        let mut pages: Vec<Vec<Message>> = vec![];
        loop {
            let before = pages.last().and_then(|p| p.first()).map(Message::key);
            let page = self.db.messages(&conversation_id, before, 500).await?;
            if page.is_empty() {
                break;
            }
            pages.push(page);
        }
        let messages: Vec<Message> = pages.into_iter().rev().flatten().collect();
        // everyone the page names: authors, quoted authors, mentions
        let me = self.own_aci();
        let mut named = std::collections::BTreeSet::new();
        let mut files = vec![];
        for m in &messages {
            named.insert(m.author.clone());
            named.extend(m.quote.iter().map(|q| q.author.clone()));
            for r in m.ranges.iter().chain(m.quote.iter().flat_map(|q| q.ranges.iter())) {
                if let crate::projection::TextStyle::Mention { aci } = &r.style {
                    named.insert(aci.clone());
                }
            }
            // a deleted message's files are gone; view-once media is never kept
            let kept = !m.deleted && !matches!(m.kind, crate::projection::MessageKind::ViewOnce { .. });
            let mut with_files = vec![];
            if kept {
                for a in self.db.attachments(&m.key()).await? {
                    let file = match &a.path {
                        Some(path) => Some(self.db.kept(std::path::Path::new(path)).await?),
                        None => None,
                    };
                    with_files.push((a, file));
                }
            }
            files.push(with_files);
        }
        let mut names = std::collections::HashMap::new();
        for aci in named {
            let name = match me.as_deref() == Some(aci.as_str()) {
                true => Some("You".to_string()),
                false => self.db.title(&format!("c:{aci}")).await?,
            };
            if let Some(name) = name {
                names.insert(aci, name);
            }
        }
        let title = self.db.title(&conversation_id).await?.unwrap_or_else(|| "Chat".into());
        tokio::task::spawn_blocking(move || write_export(&PathBuf::from(folder), &title, &messages, &files, &names))
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "the export stopped");
                Err(CoreError::Storage {
                    message: "the export stopped unexpectedly".into(),
                })
            })
    }

    /// A chat's events (e.g. undecryptable messages) from `since` (ms) on.
    pub async fn chat_events(&self, conversation_id: String, since: i64) -> Result<Vec<ChatEvent>, CoreError> {
        Ok(self.db.chat_events(&conversation_id, since).await?)
    }

    /// A message's files, in order.
    pub async fn attachments(&self, key: MessageKey) -> Result<Vec<Attachment>, CoreError> {
        Ok(self.db.attachments(&key).await?)
    }

    pub async fn attachment(&self, id: i64) -> Result<Option<Attachment>, CoreError> {
        Ok(self.db.attachment(id).await?)
    }

    /// A file Hush keeps (an attachment, a chat's picture, a sticker, a draft's preview image),
    /// decrypted in memory: they are encrypted on disk. Any other file as it is.
    pub async fn file_bytes(&self, path: String) -> Result<Vec<u8>, CoreError> {
        let read = async {
            let kept = self.db.kept(std::path::Path::new(&path)).await?;
            tokio::task::spawn_blocking(move || kept.read())
                .await
                .map_err(|e| CoreError::Storage { message: e.to_string() })?
                .map_err(storage("can't read the file"))
        };
        read.await
            .inspect_err(|e| tracing::warn!(file = %logged_name(&path), error = %e, "a file didn't read"))
    }

    /// Copies a file Hush keeps, decrypted, to a new file at `to` (one there is an error), as
    /// `file_bytes` reads it: for Quick Look, opening and playing it.
    pub async fn copy_file(&self, path: String, to: String) -> Result<(), CoreError> {
        let copied = async {
            let kept = self.db.kept(std::path::Path::new(&path)).await?;
            tokio::task::spawn_blocking(move || kept.copy_to(std::path::Path::new(&to)))
                .await
                .map_err(|e| CoreError::Storage { message: e.to_string() })?
                .map(|_| ())
                .map_err(storage("can't copy the file"))
        };
        copied
            .await
            .inspect_err(|e| tracing::warn!(file = %logged_name(&path), error = %e, "a file didn't copy out"))
    }

    /// Reacts to a message with `emoji`, or takes back our reaction `emoji` (`remove`). It shows
    /// here once sent (`MessageChanged`); a failed send is reported as `Error`.
    pub async fn react(&self, target: MessageKey, emoji: String, remove: bool) -> Result<(), CoreError> {
        self.own_aci().ok_or(CoreError::NotLinked)?;
        if emoji.is_empty() {
            return Err(CoreError::InvalidInput {
                message: "no emoji".into(),
            });
        }
        let m = self.stored(&target).await?;
        if m.deleted {
            return Err(CoreError::InvalidInput {
                message: "the message was deleted".into(),
            });
        }
        let at = self.next_sent_at() as u64;
        let body = send::reaction(&m.conversation_id, &target, emoji, remove, at);
        self.send_mutation(m.conversation_id, body, at)
    }

    /// Replaces the text of our own message (sent, under 24 hours old). It shows here once sent.
    pub async fn edit(&self, key: MessageKey, new_body: String, ranges: Vec<BodyRange>) -> Result<(), CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        if new_body.trim().is_empty() {
            return Err(CoreError::InvalidInput {
                message: "empty message".into(),
            });
        }
        let m = self.stored(&key).await?;
        let at = self.next_sent_at();
        send::check_own_change(&m, &me, at).map_err(|message| CoreError::InvalidInput { message })?;
        let ranges = fitting(&new_body, ranges);
        let body = send::edit(&m, new_body, ranges, at as u64);
        self.send_mutation(m.conversation_id, body, at as u64)
    }

    /// Sets a direct chat's disappearing-message timer in seconds (0: off), for both sides. It
    /// shows here once sent. A group's timer changes with the group, which only the phone can
    /// change.
    pub async fn set_disappearing_timer(&self, conversation_id: String, seconds: u32) -> Result<(), CoreError> {
        self.own_aci().ok_or(CoreError::NotLinked)?;
        if !matches!(
            crate::send::recipient(&conversation_id),
            Some(crate::send::Recipient::Direct(_))
        ) {
            return Err(CoreError::InvalidInput {
                message: "the timer can be set here in direct chats only".into(),
            });
        }
        let at = self.next_sent_at() as u64;
        self.send(Command::Send(Job::Timer {
            conversation_id,
            seconds,
            at,
        }))
    }

    /// Votes on a poll (indexes into its options; none takes our vote back). It shows here once
    /// sent.
    pub async fn vote(&self, key: MessageKey, options: Vec<u32>) -> Result<(), CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        let invalid = |message: &str| CoreError::InvalidInput {
            message: message.into(),
        };
        let m = self.stored(&key).await?;
        let poll = self.db.poll(&key).await?.ok_or_else(|| invalid("not a poll"))?;
        if poll.ended {
            return Err(invalid("the poll has ended"));
        }
        if options.iter().any(|&i| i as usize >= poll.options.len()) {
            return Err(invalid("not one of the poll's options"));
        }
        if !poll.allow_multiple && options.len() > 1 {
            return Err(invalid("this poll takes one choice"));
        }
        let count = self.next_vote_count(&key, &me).await?;
        let at = self.next_sent_at() as u64;
        let body = send::poll_vote(&m.conversation_id, &key, options, count, at)
            .ok_or_else(|| invalid("the poll's author isn't known"))?;
        self.send_mutation(m.conversation_id, body, at)
    }

    /// Ends our own poll: no more votes. It shows here once sent.
    pub async fn end_poll(&self, key: MessageKey) -> Result<(), CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        let invalid = |message: &str| CoreError::InvalidInput {
            message: message.into(),
        };
        let m = self.stored(&key).await?;
        let poll = self.db.poll(&key).await?.ok_or_else(|| invalid("not a poll"))?;
        if m.author != me {
            return Err(invalid("only its author can end a poll"));
        }
        if poll.ended {
            return Err(invalid("the poll has ended"));
        }
        let at = self.next_sent_at() as u64;
        let body = send::poll_end(&m.conversation_id, m.sent_at, at);
        self.send_mutation(m.conversation_id, body, at)
    }

    /// View-once media was opened here: it's dropped (its files too) and our phone is told.
    /// The app shows it from its own link to the file, made before calling this.
    pub async fn view_once_opened(&self, key: MessageKey) -> Result<(), CoreError> {
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let m = self.stored(&key).await?;
        if m.kind != (MessageKind::ViewOnce { viewed: false }) {
            return Err(CoreError::InvalidInput {
                message: "not view-once media that can still be opened".into(),
            });
        }
        for applied in self
            .db
            .apply(&crate::projection::Op::ViewOnceOpened { target: key.clone() })
            .await?
        {
            self.listener.on_event(crate::events::from_applied(applied));
        }
        self.queue(Job::ViewOnceOpen { key });
        Ok(())
    }

    /// Deletes our own message (sent, under 24 hours old) for everyone. It shows here once sent.
    pub async fn delete_for_everyone(&self, key: MessageKey) -> Result<(), CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        let m = self.stored(&key).await?;
        let at = self.next_sent_at();
        send::check_own_change(&m, &me, at).map_err(|message| CoreError::InvalidInput { message })?;
        let body = send::delete(&m.conversation_id, m.sent_at, at as u64);
        self.send_mutation(m.conversation_id, body, at as u64)
    }

    /// Marks the conversation's unread messages read here at once, then sends read receipts to
    /// their senders (only if the account's read receipts setting is on) and tells our phone. The receipts are stored first and go out as soon as
    /// sending runs (retried until sent). Returns how many were unread.
    pub async fn mark_read(&self, conversation_id: String) -> Result<u32, CoreError> {
        let me = self.own_aci().ok_or(CoreError::NotLinked)?;
        if self.db.clear_marked_unread(&conversation_id).await? {
            self.listener.on_event(CoreEvent::ConversationsChanged);
            self.request_storage_sync();
        }
        let targets = self.db.unread(&conversation_id).await?;
        if targets.is_empty() {
            return Ok(0);
        }
        self.db.queue_receipts(&targets).await?;
        for op in send::own_ops(&me, &conversation_id, send::read_sync(&targets).into()) {
            for applied in self.db.apply(&op).await? {
                self.listener.on_event(from_applied(applied));
            }
        }
        // if the core is closing, the stored receipts go out on the next start
        let _ = self.send(Command::Send(Job::Receipts));
        Ok(targets.len() as u32)
    }

    /// Sets our bubbles' colour in a chat (None: the default). Kept on this Mac only.
    pub async fn set_chat_color(&self, conversation_id: String, color: Option<ChatColor>) -> Result<(), CoreError> {
        if color.as_ref().is_some_and(|c| c.colors.is_empty()) {
            return Err(CoreError::InvalidInput {
                message: "a chat colour needs a colour".into(),
            });
        }
        self.known_conversation(&conversation_id).await?;
        self.db.set_chat_color(&conversation_id, color.as_ref()).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        Ok(())
    }

    /// Sets a chat's wallpaper (None: the default). Kept on this Mac only.
    pub async fn set_wallpaper(&self, conversation_id: String, wallpaper: Option<ChatColor>) -> Result<(), CoreError> {
        if wallpaper.as_ref().is_some_and(|c| c.colors.is_empty()) {
            return Err(CoreError::InvalidInput {
                message: "a wallpaper needs a colour".into(),
            });
        }
        self.known_conversation(&conversation_id).await?;
        self.db.set_wallpaper(&conversation_id, wallpaper.as_ref()).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        Ok(())
    }

    /// Archives a chat (out of the list, behind "Archived") or brings it back.
    pub async fn set_archived(&self, conversation_id: String, archived: bool) -> Result<(), CoreError> {
        self.known_conversation(&conversation_id).await?;
        self.db.set_archived(&conversation_id, archived).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        Ok(())
    }

    /// Pins a chat at the top of the list (after the pinned ones, at most four, like the phone),
    /// or unpins it.
    pub async fn set_pinned(&self, conversation_id: String, pinned: bool) -> Result<(), CoreError> {
        self.known_conversation(&conversation_id).await?;
        if !self.db.set_pinned(&conversation_id, pinned).await? {
            return Err(CoreError::InvalidInput {
                message: format!("up to {} chats can be pinned", ProjectionDb::MAX_PINNED),
            });
        }
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        Ok(())
    }

    /// Mutes a chat's notifications until `until_ms` (ms since the epoch; `i64::MAX` for good),
    /// or unmutes it (0).
    pub async fn set_mute_until(&self, conversation_id: String, until_ms: i64) -> Result<(), CoreError> {
        self.known_conversation(&conversation_id).await?;
        if until_ms < 0 {
            return Err(CoreError::InvalidInput {
                message: "a mute ends at a time, or never".into(),
            });
        }
        self.db.set_mute_until(&conversation_id, until_ms).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        Ok(())
    }

    /// Shows a chat as unread although its messages are read (until it is opened), or not.
    pub async fn set_marked_unread(&self, conversation_id: String, marked: bool) -> Result<(), CoreError> {
        self.known_conversation(&conversation_id).await?;
        self.db.set_marked_unread(&conversation_id, marked).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        Ok(())
    }

    /// Blocks a person or group: nothing they send shows from now on (a group is not left).
    /// Our other devices and the storage record follow.
    pub async fn block(&self, conversation_id: String) -> Result<(), CoreError> {
        self.other_chat(&conversation_id).await?;
        self.db.block(&conversation_id).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        self.queue(Job::RequestResponse {
            conversation_id,
            response: RequestResponse::Block,
        });
        self.queue(Job::BlockedList);
        Ok(())
    }

    /// Accepts a message request, or unblocks (the same on Signal): a contact gets our profile
    /// key, read receipts held back go out, and our other devices and the storage record follow.
    pub async fn accept_request(&self, conversation_id: String) -> Result<(), CoreError> {
        self.other_chat(&conversation_id).await?;
        let was_blocked = self.db.accept(&conversation_id).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        self.queue(Job::RequestResponse {
            conversation_id: conversation_id.clone(),
            response: RequestResponse::Accept,
        });
        if was_blocked {
            self.queue(Job::BlockedList);
        }
        if ConversationKind::from_id(&conversation_id) == Some(ConversationKind::Direct) {
            self.queue(Job::ProfileKey { conversation_id });
        }
        self.queue(Job::Receipts);
        // its pictures and voice notes waited while it was a request
        let _ = self.download(Download::Auto);
        Ok(())
    }

    /// Deletes a chat here (messages, files, and presage's copies); a contact's is deleted on our
    /// other devices too. It comes back with the next message, as a request.
    pub async fn delete_chat(&self, conversation_id: String) -> Result<(), CoreError> {
        self.other_chat(&conversation_id).await?;
        self.db.delete_chat(&conversation_id).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        self.request_storage_sync();
        self.queue(Job::RequestResponse {
            conversation_id,
            response: RequestResponse::Delete,
        });
        Ok(())
    }

    /// Whether chat settings changed here are written to the Storage Service (the phone sees
    /// them). On unless turned off; the phone's changes are read either way.
    pub async fn storage_writes(&self) -> Result<bool, CoreError> {
        Ok(self.db.storage_writes().await?)
    }

    /// Turns writing chat settings to the Storage Service on or off. Turning it on writes what
    /// changed meanwhile.
    pub async fn set_storage_writes(&self, on: bool) -> Result<(), CoreError> {
        self.db.set_storage_writes(on).await?;
        if on {
            self.request_storage_sync();
        }
        Ok(())
    }

    /// Whether the chat's notifications are off right now. Asked by the app for each
    /// notification, so a mute set a moment ago counts even before the app's list caught up.
    pub async fn is_muted(&self, conversation_id: String) -> Result<bool, CoreError> {
        Ok(self.db.is_muted(&conversation_id, now_ms()).await?)
    }

    /// What was typed in a chat and not sent; blank text clears it. It goes with the chat.
    pub async fn set_draft(&self, conversation_id: String, text: String) -> Result<(), CoreError> {
        Ok(self.db.set_draft(&conversation_id, &text).await?)
    }

    /// Every chat's draft, by chat id.
    pub async fn drafts(&self) -> Result<std::collections::HashMap<String, String>, CoreError> {
        Ok(self.db.drafts().await?)
    }

    /// The stored name of any conversation or contact (e.g. a group member's `c:<aci>`).
    pub async fn title(&self, conversation_id: String) -> Result<Option<String>, CoreError> {
        Ok(self.db.title(&conversation_id).await?)
    }

    /// The stories of the last day to show (from chats that aren't blocked or message requests,
    /// and ours), oldest first.
    pub async fn stories(&self) -> Result<Vec<crate::projection::Story>, CoreError> {
        Ok(self.db.stories(now_ms()).await?)
    }

    /// A story was seen here.
    pub async fn story_viewed(&self, key: MessageKey) -> Result<(), CoreError> {
        Ok(self.db.story_viewed(&key).await?)
    }

    /// Finds who has `username` ("name.42", as Signal shows it) and opens a chat with them:
    /// returns its id, or None if no one has it.
    pub async fn find_username(&self, username: String) -> Result<Option<String>, CoreError> {
        let username = username.trim().trim_start_matches('@').to_string();
        // Signal's own rules (a name, a dot, a number; lengths, characters, zeros): a username
        // that breaks them isn't asked about
        if presage::libsignal_service::protocol::Username::new(&username).is_err() {
            return Err(CoreError::InvalidInput {
                message: "a username looks like name.42".into(),
            });
        }
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::LookupUsername {
            username: username.clone(),
            done,
        })?;
        let found = answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        let Some(aci) = found else { return Ok(None) };
        let id = format!("c:{aci}");
        self.db.open_found(&id, &username, now_ms()).await?;
        self.listener.on_event(CoreEvent::ConversationsChanged);
        Ok(Some(id))
    }

    /// A group as its info panel shows it; None if it isn't known yet (or not a group).
    pub async fn group_info(&self, conversation_id: String) -> Result<Option<GroupInfo>, CoreError> {
        let Some(key) = crate::projection::ids::group_key(&conversation_id) else {
            return Ok(None);
        };
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::GroupInfo { key, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Storage { message })
    }

    /// Our safety number with a contact (their ACI), to compare with theirs; None before any
    /// session with them (no key of theirs yet).
    pub async fn safety_number(&self, aci: String) -> Result<Option<SafetyNumber>, CoreError> {
        let aci = presage::libsignal_service::prelude::Uuid::parse_str(&aci).map_err(|_| CoreError::InvalidInput {
            message: "not an ACI".into(),
        })?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::SafetyNumber { aci, done })?;
        answer.await.map_err(|_| CoreError::Closed)?
    }

    /// Changes a group, as its access control allows us; its members are told. Answers once the
    /// server has it, the chat updated to presage's group (also after a failure, which may come
    /// after the server took the change).
    pub async fn change_group(&self, conversation_id: String, change: GroupChange) -> Result<(), CoreError> {
        let invalid = |message: String| CoreError::InvalidInput { message };
        let key = crate::projection::ids::group_key(&conversation_id).ok_or(invalid("not a group".into()))?;
        let joining = change == GroupChange::AcceptInvitation;
        let edit = crate::groups::edit(change).map_err(invalid)?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::ChangeGroup { key, edit, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        // joining accepts the chat, as Signal's apps do: it isn't asked about again
        if joining {
            self.accept_request(conversation_id).await?;
        }
        Ok(())
    }

    /// Makes a group with `members` (ACIs): those we have a profile key for join, the others are
    /// invited. Answers its chat's id, listed once the server has the group; a failure past
    /// that point (telling the members) goes out as an error event, the chat answered all the same.
    pub async fn create_group(&self, title: String, members: Vec<String>) -> Result<String, CoreError> {
        let (title, members) =
            crate::groups::new_group(&title, &members).map_err(|message| CoreError::InvalidInput { message })?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::CreateGroup { title, members, done })?;
        let key = answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        Ok(crate::projection::ids::group_id(&key))
    }

    /// What a group's invite link (`https://signal.group/#…`) shows: the group, and whether
    /// we're in it or asked to join already. The link holds the group's key: never logged.
    pub async fn group_link_preview(&self, link: String) -> Result<GroupPreview, CoreError> {
        let link = group_link(&link)?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::PreviewGroupLink { link, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })
    }

    /// Lists the chat of a link's group we're in but have no chat with here (no messages since
    /// linking, or deleted), so its Open Chat has a chat to open, and accepts it as a join does
    /// (we chose it). An error if we're not in it. The link holds the group's key: never logged.
    pub async fn list_group(&self, link: String) -> Result<(), CoreError> {
        let link = group_link(&link)?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let conversation_id = crate::projection::ids::group_id(&link.master_key);
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::ListGroup {
            key: link.master_key,
            done,
        })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::InvalidInput { message })?;
        // listed whatever happens next: a failure here is said, not the opening's; its error may
        // name the chat, whose id is the group's key: not for the log
        if self.accept_request(conversation_id).await.is_err() {
            tracing::warn!("an opened group's chat couldn't be accepted");
            self.listener.on_event(CoreEvent::Error {
                message: "The group's chat couldn't be accepted; accept it in the chat.".into(),
            });
        }
        Ok(())
    }

    /// Joins a group through its invite link, or asks to where admins approve; its chat is
    /// listed and accepted (as Signal's apps do: we chose it).
    pub async fn join_group(&self, link: String) -> Result<GroupJoined, CoreError> {
        let link = group_link(&link)?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let conversation_id = crate::projection::ids::group_id(&link.master_key);
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::JoinGroup { link, done })?;
        let requested = answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        // in or asking whatever happens next: a failure here is said, not the join's
        // its error may name the chat, whose id is the group's key: not for the log
        if self.accept_request(conversation_id.clone()).await.is_err() {
            tracing::warn!("a joined group's chat couldn't be accepted");
            self.listener.on_event(CoreEvent::Error {
                message: "The group's chat couldn't be accepted; accept it in the chat.".into(),
            });
        }
        Ok(GroupJoined {
            conversation_id,
            requested,
        })
    }

    /// Withdraws our request to join a group; the chat stays (the app deletes it).
    pub async fn cancel_join_request(&self, conversation_id: String) -> Result<(), CoreError> {
        let key = crate::projection::ids::group_key(&conversation_id).ok_or(CoreError::InvalidInput {
            message: "not a group".into(),
        })?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::CancelJoinRequest { key, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })
    }

    /// Our name and about, as the server has them now.
    pub async fn own_profile(&self) -> Result<crate::profile::OwnProfile, CoreError> {
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::OwnProfile { done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })
    }

    /// Saves our name and about (the picture stays the phone's); answers them as saved, trimmed.
    /// Our other devices are told; failing that goes out as an error event.
    pub async fn set_profile(
        &self,
        given_name: String,
        family_name: String,
        about: String,
    ) -> Result<crate::profile::OwnProfile, CoreError> {
        let (name, about) = crate::profile::edit(&given_name, &family_name, &about)
            .map_err(|message| CoreError::InvalidInput { message })?;
        self.own_aci().ok_or(CoreError::NotLinked)?;
        let saved = crate::profile::saved(&name, &about);
        let (done, answer) = tokio::sync::oneshot::channel();
        self.send(Command::SetProfile { name, about, done })?;
        answer
            .await
            .map_err(|_| CoreError::Closed)?
            .map_err(|message| CoreError::Network { message })?;
        Ok(saved)
    }

    /// A group's members (ACIs) as last synced, for the mention picker; empty for a direct chat.
    pub async fn group_members(&self, conversation_id: String) -> Result<Vec<String>, CoreError> {
        Ok(self.db.group_members(&conversation_id).await?)
    }

    pub async fn conversations(&self) -> Result<Vec<Conversation>, CoreError> {
        Ok(self.db.conversations().await?)
    }

    pub async fn messages(
        &self,
        conversation_id: String,
        before: Option<MessageKey>,
        limit: u32,
    ) -> Result<Vec<Message>, CoreError> {
        Ok(self.db.messages(&conversation_id, before, limit).await?)
    }

    /// Messages matching `query` (see `ProjectionDb::search`), in one conversation or all.
    pub async fn search(
        &self,
        query: String,
        conversation_id: Option<String>,
        limit: u32,
    ) -> Result<Vec<SearchHit>, CoreError> {
        Ok(self.db.search(&query, conversation_id.as_deref(), limit).await?)
    }

    /// How many messages of a conversation are newer than `key`.
    pub async fn count_newer(&self, conversation_id: String, key: MessageKey) -> Result<u32, CoreError> {
        Ok(self.db.count_newer(&conversation_id, &key).await?)
    }

    pub async fn message(&self, key: MessageKey) -> Result<Option<Message>, CoreError> {
        Ok(self.db.message(&key).await?)
    }

    /// The details of messages (reactions, files, link preview, poll), in the order of `keys`.
    pub async fn details(&self, keys: Vec<MessageKey>) -> Vec<MessageDetails> {
        self.db.details(&keys).await
    }
}

/// Milliseconds since the epoch (the unit of chat mutes).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Rejects anything that isn't a conversation id (`c:<aci>` or `g:<master key>`).
fn check_conversation(id: &str) -> Result<(), CoreError> {
    if send::recipient(id).is_none() {
        return Err(CoreError::InvalidInput {
            message: format!("not a conversation: {id}"),
        });
    }
    Ok(())
}

/// A group invite link, as pasted or clicked.
fn group_link(link: &str) -> Result<presage::libsignal_service::groups_v2::GroupInviteLink, CoreError> {
    presage::libsignal_service::groups_v2::GroupInviteLink::parse(link).ok_or(CoreError::InvalidInput {
        message: "that isn't a group link".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ConnectionState, CoreEvent};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct Sink(Mutex<Vec<CoreEvent>>);
    impl EventListener for Sink {
        fn on_event(&self, e: CoreEvent) {
            self.0.lock().unwrap().push(e);
        }
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("hush-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        TempDir(d)
    }

    fn wait_for(sink: &Sink, pred: impl Fn(&CoreEvent) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sink.0.lock().unwrap().iter().any(&pred) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn fresh_dir_is_unlinked_and_queries_work_from_another_runtime() {
        let dir = temp_dir("client-fresh");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        assert!(!client.is_linked());
        // the app polls these inside async-compat's tokio runtime, not the core thread's
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(client.conversations().await.unwrap().is_empty());
            assert!(client.messages("c:x".into(), None, 10).await.unwrap().is_empty());
            assert!(client.search("hi".into(), None, 10).await.unwrap().is_empty());
        });
        assert!(dir.0.join("presage.db").exists() && dir.0.join("projection.db").exists());
    }

    /// Quitting waits until presage's connections have closed, or the process can exit with one
    /// still closing in SQLCipher. SQLite removes the WAL file as the last connection closes.
    #[test]
    fn stop_returns_once_presages_connections_have_closed() {
        let dir = temp_dir("client-stop-closes");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let wal = dir.0.join("presage.db-wal");
        assert!(wal.exists(), "presage's store is open");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(client.stop());
        assert!(!wal.exists(), "a presage connection was still open when stop returned");
    }

    #[test]
    fn a_group_call_isnt_joined_while_unlinked() {
        let dir = temp_dir("client-join");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let joined = client.join_group_call(format!("g:{}", "07".repeat(32)), true);
        assert!(matches!(joined, Err(CoreError::NotLinked)), "{joined:?}");
    }

    /// A group call's ring that stopped unanswered shows in its chat, from whoever rang.
    #[test]
    fn a_missed_group_ring_shows_in_its_chat() {
        use crate::projection::ChatEventKind;
        let dir = temp_dir("client-missed-ring");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let group = format!("g:{}", "07".repeat(32));
        client.missed_group_ring(group.clone(), "ana".into()).unwrap();
        let added = CoreEvent::ChatEventAdded {
            conversation_id: group.clone(),
            kind: ChatEventKind::MissedGroupCall,
        };
        assert!(wait_for(&sink, |e| *e == added));
        let events = rt.block_on(client.chat_events(group, 0)).unwrap();
        assert_eq!(
            events.iter().map(|e| (e.kind, e.author.as_str())).collect::<Vec<_>>(),
            [(ChatEventKind::MissedGroupCall, "ana")]
        );
        let direct = client.missed_group_ring("c:ana".into(), "ana".into());
        assert!(matches!(direct, Err(CoreError::InvalidInput { .. })), "{direct:?}");
    }

    #[test]
    fn a_group_call_isnt_looked_into_while_unlinked() {
        let dir = temp_dir("client-peek");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let peek = rt.block_on(client.peek_group_call(format!("g:{}", "07".repeat(32))));
        assert!(matches!(peek, Err(CoreError::NotLinked)), "{peek:?}");
    }

    #[test]
    fn start_while_unlinked_reports_unlinked() {
        let dir = temp_dir("client-start");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        client.start().unwrap();
        assert!(wait_for(&sink, |e| *e
            == CoreEvent::Connection {
                state: ConnectionState::Unlinked
            }));
    }

    /// Relinking makes this Mac a new device but keeps what it shows: presage's store goes, the
    /// projection stays, and the client is closed (the app opens a fresh one to link).
    #[test]
    fn relink_keeps_the_projection_and_drops_presage() {
        let dir = temp_dir("client-relink");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        std::fs::write(dir.0.join("history.tmp"), b"stale").unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            client.relink().await.unwrap();
            assert!(matches!(client.relink().await, Err(CoreError::Closed)), "closed");
        });
        assert!(!dir.0.join("presage.db").exists(), "presage's store is gone");
        assert!(!dir.0.join("history.tmp").exists(), "stale archive gone");
        assert!(dir.0.join("projection.db").exists(), "conversations stay");
        // the data directory is free again: a fresh client can link anew
        drop(client);
        assert!(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).is_ok());
    }

    /// A backup made on one Mac restores on another (another key), before linking: the chats
    /// and files come back, the old link's pending import doesn't.
    #[test]
    fn a_backup_moves_the_chats_to_another_mac() {
        let (from, _sink, client, rt) = as_me("client-backup-from");
        let file = from.0.join("backup.hushbackup");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client
                .db
                .set_history_state(&crate::projection::HistoryImportState {
                    stage: crate::projection::HistoryDbStage::Waiting,
                    key: vec![1; 32],
                    aci: ME.into(),
                    cdn: None,
                    cdn_key: None,
                    bytes_done: 0,
                    total_bytes: None,
                })
                .await
                .unwrap();
            // a file of ours, encrypted: its key travels in the database
            let photo = file_in(&from.0.join("src"), "beach.heic", b"photo");
            client
                .send_attachments(
                    format!("c:{ALICE}"),
                    vec![outgoing(photo, "image/heic")],
                    None,
                    vec![],
                    None,
                )
                .await
                .unwrap();
            std::fs::write(from.0.join("attachments").join("2.part"), b"half").unwrap();
            client
                .back_up(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
        });
        assert!(!from.0.join(BACKING_UP).exists(), "the work folder goes");

        let to = temp_dir("client-backup-to");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let fresh = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink.clone()).unwrap();
        rt.block_on(async {
            fresh
                .restore_backup(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
            assert!(fresh.conversations().await.is_err(), "the core stopped");
        });
        drop(fresh);
        assert!(!to.0.join(RESTORING).exists() && !to.0.join("presage.db").exists());
        let restored = to.0.join("attachments").join("1");
        assert_ne!(std::fs::read(&restored).unwrap(), b"photo", "as it was: encrypted");
        assert!(!to.0.join("attachments").join("2.part").exists());
        let reopened = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        rt.block_on(async {
            assert_eq!(reopened.conversations().await.unwrap().len(), 1);
            assert!(!reopened.history_pending().await.unwrap());
            let path = reopened.attachment(1).await.unwrap().unwrap().path.unwrap();
            assert_eq!(path, restored.to_string_lossy());
            assert_eq!(reopened.file_bytes(path).await.unwrap(), b"photo");
        });
    }

    /// A backup from before files were encrypted: plain files, rows without keys, a plain chat
    /// picture. Restored on another Mac, they are encrypted at its next open.
    #[test]
    fn files_of_a_backup_from_before_are_encrypted_once_restored() {
        let (from, _sink, client, rt) = as_me("client-backup-plain-from");
        let file = from.0.join("backup.hushbackup");
        let conv = format!("c:{ALICE}");
        let picture = format!("avatar-{}-1", client.db.opaque_id(&conv));
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            let files = from.0.join("attachments");
            std::fs::create_dir_all(&files).unwrap();
            std::fs::write(files.join("1"), b"a photo from before").unwrap();
            std::fs::write(files.join(&picture), b"alice's face").unwrap();
            sqlx::query(
                "INSERT INTO attachments(id, message_author, message_sent_at, position, content_type, size, state, file)
                 VALUES (1, ?1, 1, 0, 'image/jpeg', 19, ?2, '1')",
            )
            .bind(ALICE)
            .bind(AttachmentState::Ready.to_i64())
            .execute(client.db.pool())
            .await
            .unwrap();
            sqlx::query("UPDATE conversations SET avatar = ?2 WHERE id = ?1")
                .bind(&conv)
                .bind(files.join(&picture).to_string_lossy().into_owned())
                .execute(client.db.pool())
                .await
                .unwrap();
            client
                .back_up(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
        });
        let to = temp_dir("client-backup-plain-to");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let fresh = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink.clone()).unwrap();
        rt.block_on(async {
            fresh
                .restore_backup(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
        });
        drop(fresh);
        let reopened = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        let files = to.0.join("attachments");
        rt.block_on(async {
            let path = reopened.attachment(1).await.unwrap().unwrap().path.unwrap();
            assert_eq!(path, files.join("1.enc").to_string_lossy());
            assert_eq!(reopened.file_bytes(path.clone()).await.unwrap(), b"a photo from before");
            assert_ne!(std::fs::read(&path).unwrap(), b"a photo from before");
            let avatar = reopened.conversations().await.unwrap()[0].avatar.clone().unwrap();
            assert_eq!(
                avatar,
                files.join(format!("{picture}.enc")).to_string_lossy(),
                "moved in, then encrypted"
            );
            assert_eq!(reopened.file_bytes(avatar).await.unwrap(), b"alice's face");
        });
        assert!(
            !files.join("1").exists() && !files.join(&picture).exists(),
            "no plain copy stays"
        );
    }

    #[test]
    fn a_stored_file_copies_out_decrypted_and_never_over_another() {
        let (dir, _sink, client, rt) = as_me("client-copy-file");
        let photo = file_in(&dir.0.join("src"), "beach.heic", b"heic");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            let key = client
                .send_attachments(
                    format!("c:{ALICE}"),
                    vec![outgoing(photo, "image/heic")],
                    None,
                    vec![],
                    None,
                )
                .await
                .unwrap();
            let stored = client.attachments(key).await.unwrap()[0].path.clone().unwrap();
            let out = dir.0.join("out.heic");
            client
                .copy_file(stored.clone(), out.to_string_lossy().into())
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), b"heic");
            assert!(client.copy_file(stored, out.to_string_lossy().into()).await.is_err());
            assert_eq!(std::fs::read(&out).unwrap(), b"heic", "the one there stays");
        });
    }

    #[test]
    fn sticker_images_from_before_go_at_open() {
        let dir = temp_dir("client-old-stickers");
        std::fs::create_dir_all(dir.0.join("stickers").join("ab")).unwrap();
        std::fs::write(dir.0.join("stickers").join("ab").join("1"), b"fox").unwrap();
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let _client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        assert!(
            !dir.0.join("stickers").exists(),
            "plain copies of presage's, written again encrypted"
        );
    }

    #[test]
    fn a_wrong_passphrase_restores_nothing() {
        let (from, _sink, client, rt) = as_me("client-backup-wrong");
        let file = from.0.join("backup.hushbackup");
        let to = temp_dir("client-backup-wrong-to");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let fresh = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client
                .back_up(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
            fresh.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            fresh.db.insert_message(&stored(ALICE, 2)).await.unwrap();
            let e = fresh
                .restore_backup(file.to_string_lossy().into(), "battery staple".into())
                .await;
            assert!(matches!(e, Err(CoreError::InvalidInput { .. })), "{e:?}");
            // still running, with what it had
            assert_eq!(fresh.conversations().await.unwrap()[0].last_message_at, 2);
        });
        assert!(!to.0.join(RESTORING).exists());
    }

    /// A backup of `dir/crafted.db` with `manifest` and `files`.
    fn crafted_backup(
        dir: &std::path::Path,
        manifest: serde_json::Value,
        files: &[(&str, &[u8])],
    ) -> std::path::PathBuf {
        let out = dir.join("crafted.hushbackup");
        let mut w = backup::Writer::new(std::fs::File::create(&out).unwrap(), "correct horse").unwrap();
        w.add_bytes(backup::MANIFEST, manifest.to_string().as_bytes()).unwrap();
        w.add_file(backup::DATABASE, std::fs::File::open(dir.join("crafted.db")).unwrap())
            .unwrap();
        for (name, bytes) in files {
            w.add_bytes(&format!("attachments/{name}"), bytes).unwrap();
        }
        w.finish().unwrap();
        out
    }

    /// A projection at `dir/crafted.db` under "ef"×32 with one message, changed by `sql`.
    async fn crafted_db(dir: &std::path::Path, sql: &[&'static str]) {
        std::fs::create_dir_all(dir).unwrap();
        let url = format!("sqlite://{}", dir.join("crafted.db").display());
        let db = ProjectionDb::open(&url, Some(&"ef".repeat(32))).await.unwrap();
        db.insert_message(&stored(ALICE, 1)).await.unwrap();
        db.close().await;
        use sqlx::ConnectOptions;
        let mut conn = crate::actor::sqlite_options(&dir.join("crafted.db"), &"ef".repeat(32))
            .unwrap()
            .connect()
            .await
            .unwrap();
        for q in sql {
            sqlx::query(*q).execute(&mut conn).await.unwrap();
        }
    }

    #[test]
    fn a_backup_hush_didnt_make_is_refused_and_changes_nothing() {
        let (dir, _sink, _me, rt) = as_me("client-backup-crafted");
        let key = serde_json::json!({ "format": 1, "key": "ef".repeat(32) });
        let cases: Vec<(&str, Vec<&'static str>, serde_json::Value)> = vec![
            ("a trigger", vec!["CREATE TRIGGER evil AFTER INSERT ON messages BEGIN DELETE FROM messages; END"], key.clone()),
            ("an escaping file", vec!["INSERT INTO attachments(message_author, message_sent_at, position, content_type, size, file, state) VALUES ('a', 1, 0, 'image/png', 1, '../../escape', 2)"], key.clone()),
            ("a newer format", vec![], serde_json::json!({ "format": 2, "key": "ef".repeat(32) })),
            ("no key", vec![], serde_json::json!({ "format": 1 })),
            ("a wrong key", vec![], serde_json::json!({ "format": 1, "key": "01".repeat(32) })),
        ];
        for (case, sql, manifest) in cases {
            let src = dir.0.join(format!("src-{}", case.replace(' ', "-")));
            rt.block_on(crafted_db(&src, &sql));
            let file = crafted_backup(&src, manifest, &[]);
            let to = temp_dir(&format!("client-backup-crafted-to-{}", case.replace(' ', "-")));
            let sink = Arc::new(Sink(Mutex::new(vec![])));
            let fresh = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
            rt.block_on(async {
                fresh.db.insert_message(&stored(ALICE, 5)).await.unwrap();
                let e = fresh
                    .restore_backup(file.to_string_lossy().into(), "correct horse".into())
                    .await;
                let why = match e {
                    Err(CoreError::InvalidInput { message }) => message,
                    e => panic!("{case}: {e:?}"),
                };
                let expected = match case {
                    "a trigger" | "an escaping file" => "isn't one Hush made",
                    "a newer format" => "from a newer Hush",
                    "no key" => "manifest is unreadable",
                    _ => "database doesn't open",
                };
                assert!(why.contains(expected), "{case}: {why}");
                assert_eq!(
                    fresh.conversations().await.unwrap()[0].last_message_at,
                    5,
                    "{case}: still running, unchanged"
                );
            });
            assert!(!to.0.join(RESTORING).exists(), "{case}");
        }
    }

    #[test]
    fn a_restore_replaces_what_was_here() {
        let (from, _sink, client, rt) = as_me("client-backup-over-from");
        let file = from.0.join("backup.hushbackup");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client
                .back_up(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
        });
        let to = temp_dir("client-backup-over-to");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let here = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink.clone()).unwrap();
        let bob = "c:00000000-0000-4000-8000-0000000000b0";
        rt.block_on(async {
            let mut other = stored(ALICE, 9);
            other.conversation_id = bob.into();
            here.db.insert_message(&other).await.unwrap(); // in the live journal, not checkpointed
            std::fs::create_dir_all(to.0.join("attachments")).unwrap();
            std::fs::write(to.0.join("attachments").join("old"), b"old").unwrap();
            // sealed under this Mac's install key, which the restored database doesn't have
            std::fs::create_dir_all(to.0.join(crate::files::STICKERS).join("ab")).unwrap();
            std::fs::write(to.0.join(crate::files::STICKERS).join("ab").join("1"), b"fox").unwrap();
            here.restore_backup(file.to_string_lossy().into(), "correct horse".into())
                .await
                .unwrap();
        });
        drop(here);
        assert!(!to.0.join("attachments").join("old").exists());
        assert!(
            !to.0.join(crate::files::STICKERS).exists(),
            "sticker images go with presage's store"
        );
        let reopened = Client::open(to.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        rt.block_on(async {
            let ids: Vec<_> = reopened
                .conversations()
                .await
                .unwrap()
                .into_iter()
                .map(|c| c.id)
                .collect();
            assert_eq!(ids, vec![format!("c:{ALICE}")]);
        });
    }

    #[test]
    fn a_swap_cut_short_finishes_at_the_next_open() {
        let dir = temp_dir("client-backup-rollforward");
        let work = dir.0.join(RESTORING);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            std::fs::create_dir_all(work.join("attachments")).unwrap();
            let url = format!("sqlite://{}", work.join(RESTORED).display());
            let db = ProjectionDb::open(&url, Some(&"cd".repeat(32))).await.unwrap();
            db.insert_message(&stored(ALICE, 1)).await.unwrap();
            db.close().await;
        });
        std::fs::write(work.join("attachments").join("1"), b"photo").unwrap();
        std::fs::write(work.join(READY), b"").unwrap();
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        rt.block_on(async { assert_eq!(client.conversations().await.unwrap().len(), 1) });
        assert_eq!(std::fs::read(dir.0.join("attachments").join("1")).unwrap(), b"photo");
        assert!(!work.exists());
    }

    #[test]
    fn leftovers_without_the_mark_are_removed_at_the_next_open() {
        let dir = temp_dir("client-backup-leftovers");
        for left in [BACKING_UP, RESTORING] {
            std::fs::create_dir_all(dir.0.join(left)).unwrap();
            std::fs::write(dir.0.join(left).join("projection.db"), b"x").unwrap();
        }
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let _client = Client::open(dir.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        assert!(!dir.0.join(BACKING_UP).exists() && !dir.0.join(RESTORING).exists());
    }

    #[test]
    fn a_failed_backup_keeps_the_one_it_was_replacing() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _sink, client, rt) = as_me("client-backup-keep");
        let file = dir.0.join("backup.hushbackup");
        std::fs::write(&file, b"last week's backup").unwrap();
        let unreadable = dir.0.join("attachments").join("1");
        std::fs::create_dir_all(unreadable.parent().unwrap()).unwrap();
        std::fs::write(&unreadable, b"photo").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        rt.block_on(async {
            let e = client
                .back_up(file.to_string_lossy().into(), "correct horse".into())
                .await;
            assert!(matches!(e, Err(CoreError::Storage { .. })), "{e:?}");
        });
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"last week's backup");
        assert!(!dir.0.join("backup.hushbackup.part").exists() && !dir.0.join(BACKING_UP).exists());
    }

    #[test]
    fn a_short_passphrase_or_a_linked_mac_is_refused() {
        let (dir, _sink, client, rt) = as_me("client-backup-refused");
        let file = dir.0.join("backup.hushbackup").to_string_lossy().into_owned();
        rt.block_on(async {
            let short = client.back_up(file.clone(), "1234567".into()).await;
            assert!(matches!(short, Err(CoreError::InvalidInput { .. })));
            assert!(!std::path::Path::new(&file).exists());
            client.back_up(file.clone(), "12345678".into()).await.unwrap();
            let linked = client.restore_backup(file, "12345678".into()).await;
            assert!(matches!(linked, Err(CoreError::InvalidInput { .. })));
        });
    }

    #[test]
    fn history_pending_only_with_a_state_row() {
        let dir = temp_dir("client-pending");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(!client.history_pending().await.unwrap());
            client
                .db
                .set_history_state(&crate::projection::HistoryImportState {
                    stage: crate::projection::HistoryDbStage::Waiting,
                    key: vec![1; 32],
                    aci: "22222222-2222-2222-2222-222222222222".into(),
                    cdn: None,
                    cdn_key: None,
                    bytes_done: 0,
                    total_bytes: None,
                })
                .await
                .unwrap();
            assert!(client.history_pending().await.unwrap());
            client.cancel_history().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while client.history_pending().await.unwrap() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!client.history_pending().await.unwrap(), "cancel clears it");
        });
    }

    /// Calls need a link and a real 1:1 chat; the engine (and the audio stack) never starts
    /// for an invalid ask.
    #[test]
    fn calls_need_a_link_and_a_direct_chat() {
        let dir = temp_dir("client-calls");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        assert!(matches!(client.start_call("c:alice".into()), Err(CoreError::NotLinked)));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(matches!(client.call_audio_devices().await, Err(CoreError::NotLinked)));
        });
    }

    #[test]
    fn start_call_rejects_groups_and_pni_chats() {
        let dir = temp_dir("client-call-ids");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        // linked-only guard comes first, so force the id checks by faking the link bit
        client.linked.store(true, std::sync::atomic::Ordering::SeqCst);
        for bad in ["g:0011", "c:PNI:22222222-2222-2222-2222-222222222222", "c:", "alice"] {
            assert!(
                matches!(client.start_call(bad.into()), Err(CoreError::InvalidInput { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn wrong_key_fails_to_open() {
        let dir = temp_dir("client-key");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        // dropping the client waits for the core thread, so the files are free right away
        drop(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap());
        assert!(Client::open(dir.0.to_string_lossy().into(), "cd".repeat(32), sink.clone()).is_err());
        assert!(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).is_ok());
    }

    /// Quitting stops the core: its thread ends and the data folder is free, even while the app
    /// still holds the client.
    #[test]
    fn stopping_ends_the_core() {
        let dir = temp_dir("client-stop");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(client.stop());
        let again = std::time::Instant::now();
        rt.block_on(client.stop());
        assert!(
            again.elapsed() < Duration::from_secs(1),
            "a second stop returns at once"
        );
        assert!(matches!(client.start(), Err(CoreError::Closed)));
        assert!(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).is_ok());
    }

    #[test]
    fn a_second_client_on_the_same_data_is_refused() {
        let dir = temp_dir("client-lock");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let first = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        let second = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone());
        assert!(matches!(second, Err(CoreError::AlreadyOpen)));
        drop(first);
        assert!(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).is_ok());
    }

    /// A second Hush, refused the data, leaves the running one's work folders as they are: its
    /// drafts' preview images, an older Hush's plain sticker images, a backup or a restore being
    /// read. A restore ready to swap in stays for the Hush holding the lock to finish.
    #[test]
    fn a_refused_client_leaves_the_work_folders_alone() {
        let dir = temp_dir("client-lock-untouched");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let _first = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        let work = [
            dir.0.join(crate::files::PREVIEWS).join("1"),
            dir.0.join("stickers").join("1"),
            dir.0.join(BACKING_UP).join("1"),
            dir.0.join(RESTORING).join(READY),
            // with READY, an unlocked open would move this over the running one's projection.db
            dir.0.join(RESTORING).join(RESTORED),
        ];
        for file in &work {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"x").unwrap();
        }
        let second = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink);
        assert!(matches!(second, Err(CoreError::AlreadyOpen)));
        for file in &work {
            assert!(file.exists(), "{} stays", file.display());
        }
    }

    /// A second Hush is refused the data (`AlreadyOpen`) while a restore, an unlink or a relink
    /// changes it, even after the core thread has ended: as the folder work starts and as it ends.
    /// Then the data is free, while the app still holds the old handle.
    #[test]
    fn the_data_stays_locked_until_a_restore_unlink_or_relink_is_done() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        for case in ["restore", "unlink", "relink"] {
            let dir = temp_dir(&format!("client-lock-{case}"));
            let path = dir.0.to_string_lossy().into_owned();
            let sink = Arc::new(Sink(Mutex::new(vec![])));
            let client = Client::open(path.clone(), "ab".repeat(32), sink.clone()).unwrap();
            let backup = dir.0.join("backup.hushbackup").to_string_lossy().into_owned();
            rt.block_on(client.back_up(backup.clone(), "correct horse".into()))
                .unwrap();
            let seen = Arc::new(Mutex::new(vec![]));
            *client.folder_hook.lock().unwrap() = Some(Box::new({
                let (seen, path, sink) = (seen.clone(), path.clone(), sink.clone());
                move || {
                    let (path, sink) = (path.clone(), sink.clone());
                    // on a thread of its own: `open` blocks until its core is ready, which tokio
                    // forbids on a runtime's thread
                    let open = std::thread::spawn(move || Client::open(path, "ab".repeat(32), sink).map(drop));
                    seen.lock().unwrap().push(open.join().unwrap());
                }
            }));
            let done = rt.block_on(async {
                match case {
                    "restore" => client.restore_backup(backup, "correct horse".into()).await,
                    "unlink" => client.unlink(false).await,
                    _ => client.relink().await,
                }
            });
            let seen = seen.lock().unwrap();
            assert!(
                seen.len() == 2 && seen.iter().all(|r| matches!(r, Err(CoreError::AlreadyOpen))),
                "{case}: a second Hush is refused as the folder work starts and as it ends: {seen:?}"
            );
            done.unwrap();
            assert!(
                Client::open(path, "ab".repeat(32), sink).is_ok(),
                "{case}: free once done"
            );
        }
    }

    /// Other users of the computer can't read the chats: the data folder is ours alone, made so
    /// and tightened when an older one is opened.
    #[cfg(unix)]
    #[test]
    fn the_data_folder_is_ours_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("client-mode");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let mode = || std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777;
        drop(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap());
        assert_eq!(mode(), 0o700, "made so");
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap());
        assert_eq!(mode(), 0o700, "tightened");
    }

    #[test]
    fn unreadable_registration_fails_open_instead_of_looking_unlinked() {
        let dir = temp_dir("client-corrupt");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        drop(Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap());
        // corrupt the stored registration the way a bad presage upgrade or disk error could
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let opts = crate::actor::sqlite_options(&dir.0.join("presage.db"), &"ab".repeat(32)).unwrap();
            let mut conn = sqlx::ConnectOptions::connect(&opts).await.unwrap();
            sqlx::query("INSERT INTO kv(key, value) VALUES ('registration', x'00')")
                .execute(&mut conn)
                .await
                .unwrap();
        });
        let err = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink)
            .err()
            .expect("must fail");
        assert!(matches!(err, CoreError::Storage { .. }), "{err}");
    }

    #[test]
    fn group_changes_need_a_group_a_valid_change_and_a_link() {
        let dir = temp_dir("client-group");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let direct = "c:22222222-2222-2222-2222-222222222222".to_string();
            let group = format!("g:{}", "ab".repeat(32));
            assert_eq!(client.group_info(direct.clone()).await.unwrap(), None);
            assert!(matches!(
                client.group_info(group.clone()).await,
                Err(CoreError::NotLinked)
            ));
            assert!(matches!(
                client.change_group(direct, GroupChange::Leave).await,
                Err(CoreError::InvalidInput { .. })
            ));
            assert!(matches!(
                client
                    .change_group(group.clone(), GroupChange::Title { title: " ".into() })
                    .await,
                Err(CoreError::InvalidInput { .. })
            ));
            assert!(matches!(
                client.change_group(group, GroupChange::Leave).await,
                Err(CoreError::NotLinked)
            ));
            assert!(matches!(
                client.create_group(" ".into(), vec![]).await,
                Err(CoreError::InvalidInput { .. })
            ));
            assert!(matches!(
                client.create_group("Hikers".into(), vec![]).await,
                Err(CoreError::NotLinked)
            ));
            let link = presage::libsignal_service::groups_v2::GroupInviteLink {
                master_key: [3; 32],
                password: vec![1; 16],
            }
            .to_url();
            for bad in ["https://signal.org/#abc", "hello"] {
                assert!(matches!(
                    client.group_link_preview(bad.into()).await,
                    Err(CoreError::InvalidInput { .. })
                ));
                assert!(matches!(
                    client.join_group(bad.into()).await,
                    Err(CoreError::InvalidInput { .. })
                ));
            }
            assert!(matches!(
                client.group_link_preview(link.clone()).await,
                Err(CoreError::NotLinked)
            ));
            assert!(matches!(client.join_group(link).await, Err(CoreError::NotLinked)));
            assert!(matches!(
                client.cancel_join_request("c:x".into()).await,
                Err(CoreError::InvalidInput { .. })
            ));
        });
    }

    #[test]
    fn sending_needs_a_link_and_valid_input() {
        let dir = temp_dir("client-send");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let to = "c:22222222-2222-2222-2222-222222222222".to_string();
            assert!(matches!(
                client.send_text(to.clone(), "  ".into(), vec![], None, None).await,
                Err(CoreError::InvalidInput { .. })
            ));
            assert!(matches!(
                client.send_text("c:nope".into(), "hi".into(), vec![], None, None).await,
                Err(CoreError::InvalidInput { .. })
            ));
            assert!(matches!(
                client.send_text(to, "hi".into(), vec![], None, None).await,
                Err(CoreError::NotLinked)
            ));
        });
        assert_eq!(client.own_aci(), None);
    }

    #[test]
    fn own_message_timestamps_are_unique_and_increasing() {
        let dir = temp_dir("client-ts");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let stamps: Vec<i64> = (0..100).map(|_| client.next_sent_at()).collect();
        assert!(stamps.windows(2).all(|w| w[1] > w[0]));
    }

    const ME: &str = "11111111-1111-1111-1111-111111111111";
    const ALICE: &str = "22222222-2222-2222-2222-222222222222";

    /// A client that believes it is linked as `ME` (nothing is sent: receiving never starts).
    fn as_me(tag: &str) -> (TempDir, Arc<Sink>, Arc<Client>, tokio::runtime::Runtime) {
        let dir = temp_dir(tag);
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink.clone()).unwrap();
        *client.own_aci.lock().unwrap() = Some(ME.into());
        client.linked.store(true, Ordering::SeqCst);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        (dir, sink, client, rt)
    }

    fn stored(author: &str, sent_at: i64) -> Message {
        Message {
            conversation_id: format!("c:{ALICE}"),
            author: author.into(),
            sent_at,
            received_at: sent_at,
            ranges: vec![],
            body: Some("x".into()),
            is_outgoing: author == ME,
            status: if author == ME {
                MessageStatus::Sent
            } else {
                MessageStatus::Delivered
            },
            edited: false,
            deleted: false,
            quote: None,
            kind: crate::projection::MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        }
    }

    fn invalid<T: std::fmt::Debug>(r: Result<T, CoreError>) -> bool {
        matches!(r, Err(CoreError::InvalidInput { .. }))
    }

    #[test]
    fn changes_need_a_link() {
        let dir = temp_dir("client-changes-unlinked");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let k = MessageKey {
            author: ALICE.into(),
            sent_at: 1,
        };
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            let not_linked = |r: Result<(), CoreError>| matches!(r, Err(CoreError::NotLinked));
            assert!(not_linked(client.react(k.clone(), "👍".into(), false).await));
            assert!(not_linked(client.edit(k.clone(), "new".into(), vec![]).await));
            assert!(not_linked(client.delete_for_everyone(k).await));
            assert!(matches!(
                client.mark_read(conv.clone()).await,
                Err(CoreError::NotLinked)
            ));
        });
        assert!(matches!(client.set_typing(conv, true), Err(CoreError::NotLinked)));
    }

    #[test]
    fn the_disappearing_timer_is_set_in_direct_chats_only() {
        let (_dir, _sink, client, rt) = as_me("client-timer-set");
        rt.block_on(async {
            // a group's timer changes with the group (the phone does that)
            assert!(invalid(
                client
                    .set_disappearing_timer(format!("g:{}", "ab".repeat(32)), 60)
                    .await
            ));
            assert!(invalid(client.set_disappearing_timer("c:nope".into(), 60).await));
            client.set_disappearing_timer(format!("c:{ALICE}"), 3600).await.unwrap();
        });
    }

    #[test]
    fn votes_count_up_and_only_open_polls_and_their_options_take_them() {
        let (_dir, _sink, client, rt) = as_me("client-polls");
        let g = format!("g:{}", "ab".repeat(32));
        let poll_key = |author: &str| MessageKey {
            author: author.into(),
            sent_at: 5,
        };
        rt.block_on(async {
            let mut poll = stored(ALICE, 5);
            poll.conversation_id = g.clone();
            poll.kind = MessageKind::Poll {
                question: Some("Lunch?".into()),
            };
            client.db.insert_message(&poll).await.unwrap();
            client
                .db
                .apply(&crate::projection::Op::PollCreated {
                    message: poll_key(ALICE),
                    options: vec!["A".into(), "B".into()],
                    allow_multiple: false,
                })
                .await
                .unwrap();
            client.vote(poll_key(ALICE), vec![1]).await.unwrap();
            client.vote(poll_key(ALICE), vec![]).await.unwrap(); // taken back
                                                                 // both went out before either was stored here: each still got its own count
            assert_eq!(client.next_vote_count(&poll_key(ALICE), ME).await.unwrap(), 3);
            // not one of its options; two picks on a single-choice poll; not a poll
            assert!(invalid(client.vote(poll_key(ALICE), vec![2]).await));
            assert!(invalid(client.vote(poll_key(ALICE), vec![0, 1]).await));
            client.db.insert_message(&stored(ALICE, 6)).await.unwrap();
            let normal = MessageKey {
                author: ALICE.into(),
                sent_at: 6,
            };
            assert!(invalid(client.vote(normal, vec![0]).await));
            // only its author ends it, and an ended poll takes no votes
            assert!(invalid(client.end_poll(poll_key(ALICE)).await));
            client
                .db
                .apply(&crate::projection::Op::PollEnded {
                    conversation_id: g.clone(),
                    target: poll_key(ALICE),
                })
                .await
                .unwrap();
            assert!(invalid(client.vote(poll_key(ALICE), vec![0]).await));
        });
    }

    #[test]
    fn edit_and_delete_only_own_recent_messages() {
        let (_dir, _sink, client, rt) = as_me("client-edit-rules");
        let now = client.next_sent_at();
        rt.block_on(async {
            for m in [
                stored(ME, now - 1000),
                stored(ALICE, now - 900),
                stored(ME, now - 25 * 3600 * 1000),
            ] {
                client.db.insert_message(&m).await.unwrap();
            }
            let key = |author: &str, sent_at| MessageKey {
                author: author.into(),
                sent_at,
            };
            // someone else's, too old, unknown, or no text
            assert!(invalid(client.edit(key(ALICE, now - 900), "new".into(), vec![]).await));
            assert!(invalid(client.delete_for_everyone(key(ALICE, now - 900)).await));
            let old = key(ME, now - 25 * 3600 * 1000);
            assert!(invalid(client.edit(old.clone(), "new".into(), vec![]).await));
            assert!(invalid(client.delete_for_everyone(old).await));
            assert!(invalid(client.edit(key(ME, now - 500), "new".into(), vec![]).await));
            assert!(invalid(client.edit(key(ME, now - 1000), " ".into(), vec![]).await));
            // own and recent: queued (shown once sent)
            client.edit(key(ME, now - 1000), "new".into(), vec![]).await.unwrap();
            client.delete_for_everyone(key(ME, now - 1000)).await.unwrap();
            assert_eq!(
                client
                    .message(key(ME, now - 1000))
                    .await
                    .unwrap()
                    .unwrap()
                    .body
                    .as_deref(),
                Some("x")
            );
        });
    }

    #[test]
    fn reactions_need_an_emoji_and_a_message_that_is_still_there() {
        let (_dir, _sink, client, rt) = as_me("client-react");
        rt.block_on(async {
            let m = stored(ALICE, 10);
            client.db.insert_message(&m).await.unwrap();
            assert!(invalid(client.react(m.key(), "".into(), false).await));
            assert!(invalid(
                client
                    .react(
                        MessageKey {
                            author: ALICE.into(),
                            sent_at: 11
                        },
                        "👍".into(),
                        false
                    )
                    .await
            ));
            client.react(m.key(), "👍".into(), false).await.unwrap();
            client
                .db
                .apply(&crate::projection::Op::Delete { target: m.key() })
                .await
                .unwrap();
            assert!(invalid(client.react(m.key(), "👍".into(), false).await));
        });
    }

    #[test]
    fn mark_read_clears_unread_at_once() {
        let (_dir, sink, client, rt) = as_me("client-mark-read");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            for m in [stored(ALICE, 1), stored(ME, 2), stored(ALICE, 3)] {
                client.db.insert_message(&m).await.unwrap();
            }
            assert_eq!(client.conversations().await.unwrap()[0].unread_count, 2);
            assert_eq!(client.mark_read(conv.clone()).await.unwrap(), 2);
            // stored until sent, so a quit or a failed send can't lose them
            assert_eq!(
                client.db.unsynced_reads().await.unwrap(),
                vec![
                    MessageKey {
                        author: ALICE.into(),
                        sent_at: 1
                    },
                    MessageKey {
                        author: ALICE.into(),
                        sent_at: 3
                    }
                ]
            );
            assert_eq!(client.conversations().await.unwrap()[0].unread_count, 0);
            for t in [1, 3] {
                let key = MessageKey {
                    author: ALICE.into(),
                    sent_at: t,
                };
                assert_eq!(client.message(key).await.unwrap().unwrap().status, MessageStatus::Read);
            }
            assert_eq!(client.mark_read(conv.clone()).await.unwrap(), 0);
        });
        let changed = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, CoreEvent::MessageChanged { conversation_id, .. } if *conversation_id == conv))
            .count();
        assert_eq!(changed, 2);
    }

    fn announced(sink: &Sink, e: fn(&CoreEvent) -> bool) -> usize {
        sink.0.lock().unwrap().iter().filter(|x| e(x)).count()
    }

    #[test]
    fn chat_flags_announce_the_list_and_refuse_bad_ids() {
        let (_dir, sink, client, rt) = as_me("client-flags");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client.set_archived(conv.clone(), true).await.unwrap();
            client.set_pinned(conv.clone(), true).await.unwrap();
            client.set_mute_until(conv.clone(), i64::MAX).await.unwrap();
            client.set_marked_unread(conv.clone(), true).await.unwrap();
            let c = &client.conversations().await.unwrap()[0];
            assert_eq!(
                (c.archived, c.pinned_order, c.mute_until, c.marked_unread),
                (false, Some(1), i64::MAX, true)
            );
            assert!(invalid(client.set_archived("nope".into(), true).await));
            assert!(invalid(client.set_mute_until(conv.clone(), -1).await));
        });
        assert_eq!(announced(&sink, |e| matches!(e, CoreEvent::ConversationsChanged)), 4);
    }

    fn jobs(client: &Client) -> Vec<String> {
        std::mem::take(&mut *client.sent_jobs.lock().unwrap())
    }

    #[test]
    fn opening_view_once_media_drops_it_here_and_tells_the_phone() {
        let (_dir, sink, client, rt) = as_me("client-view-once");
        let key = MessageKey {
            author: ALICE.into(),
            sent_at: 5,
        };
        rt.block_on(async {
            let mut m = stored(ALICE, 5);
            m.kind = MessageKind::ViewOnce { viewed: false };
            client.db.insert_message(&m).await.unwrap();
            client.db.insert_message(&stored(ALICE, 6)).await.unwrap();
            client.view_once_opened(key.clone()).await.unwrap();
            let opened = client.message(key.clone()).await.unwrap().unwrap();
            assert_eq!(opened.kind, MessageKind::ViewOnce { viewed: true });
            assert_eq!(jobs(&client), vec!["ViewOnceOpen"]);
            assert_eq!(announced(&sink, |e| matches!(e, CoreEvent::MessageChanged { .. })), 1);
            // once only, and only view-once media
            assert!(invalid(client.view_once_opened(key).await));
            let normal = MessageKey {
                author: ALICE.into(),
                sent_at: 6,
            };
            assert!(invalid(client.view_once_opened(normal).await));
            assert!(jobs(&client).is_empty());
        });
    }

    #[test]
    fn blocking_and_answering_requests_tell_the_phone_and_the_contact() {
        let (_dir, sink, client, rt) = as_me("client-block");
        let conv = format!("c:{ALICE}");
        let requests = || client.storage_sync_requests.load(Ordering::SeqCst);
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client.block(conv.clone()).await.unwrap();
            assert!(client.conversations().await.unwrap()[0].blocked);
            assert_eq!(jobs(&client), ["RequestResponse(Block)", "BlockedList"]);
            client.accept_request(conv.clone()).await.unwrap();
            let c = &client.conversations().await.unwrap()[0];
            assert!(!c.blocked && c.whitelisted);
            assert_eq!(
                jobs(&client),
                [
                    "RequestResponse(Accept)",
                    "BlockedList",
                    "ProfileKey",
                    "Receipts",
                    "Auto"
                ],
                "unblocking is accepting; the block list changed too; held-back media comes now"
            );
            client.accept_request(conv.clone()).await.unwrap();
            assert_eq!(
                jobs(&client),
                ["RequestResponse(Accept)", "ProfileKey", "Receipts", "Auto"],
                "the block list didn't change"
            );
            client.delete_chat(conv.clone()).await.unwrap();
            assert!(client.conversations().await.unwrap().is_empty());
            assert_eq!(jobs(&client), ["RequestResponse(Delete)"]);
            assert_eq!(requests(), 4, "each one goes to the storage record too");
            // Note to Self and unknown chats can't be blocked or deleted
            client
                .db
                .insert_message(&Message {
                    conversation_id: format!("c:{ME}"),
                    ..stored(ME, 2)
                })
                .await
                .unwrap();
            assert!(invalid(client.block(format!("c:{ME}")).await));
            assert!(invalid(client.delete_chat(format!("c:{ME}")).await));
            assert!(invalid(client.block("c:nope".into()).await));
            assert!(jobs(&client).is_empty());
        });
        assert_eq!(announced(&sink, |e| matches!(e, CoreEvent::ConversationsChanged)), 4);
    }

    #[test]
    fn a_groups_request_answers_go_without_a_profile_key() {
        let (_dir, _sink, client, rt) = as_me("client-block-group");
        let group = format!("g:{}", "ab".repeat(32));
        rt.block_on(async {
            client
                .db
                .insert_message(&Message {
                    conversation_id: group.clone(),
                    ..stored(ALICE, 1)
                })
                .await
                .unwrap();
            client.accept_request(group.clone()).await.unwrap();
            assert_eq!(jobs(&client), ["RequestResponse(Accept)", "Receipts", "Auto"]);
            client.block(group.clone()).await.unwrap();
            assert_eq!(jobs(&client), ["RequestResponse(Block)", "BlockedList"]);
        });
    }

    #[test]
    fn a_fifth_pin_is_refused() {
        let (_dir, _sink, client, rt) = as_me("client-pins");
        let chat = |n: u8| format!("c:00000000-0000-4000-8000-00000000000{n}");
        rt.block_on(async {
            for n in 1..=5 {
                let m = Message {
                    conversation_id: chat(n),
                    ..stored(ALICE, i64::from(n))
                };
                client.db.insert_message(&m).await.unwrap();
            }
            for n in 1..=4 {
                client.set_pinned(chat(n), true).await.unwrap();
            }
            assert!(invalid(client.set_pinned(chat(5), true).await));
        });
    }

    #[test]
    fn mark_read_clears_marked_unread_even_without_unread_messages() {
        let (_dir, sink, client, rt) = as_me("client-marked-unread");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            let seen = Message {
                status: MessageStatus::Read,
                ..stored(ALICE, 1)
            };
            client.db.insert_message(&seen).await.unwrap();
            client.set_marked_unread(conv.clone(), true).await.unwrap();
            assert_eq!(client.mark_read(conv.clone()).await.unwrap(), 0);
            assert!(!client.conversations().await.unwrap()[0].marked_unread);
            // already clear: nothing to announce
            assert_eq!(client.mark_read(conv.clone()).await.unwrap(), 0);
        });
        assert_eq!(announced(&sink, |e| matches!(e, CoreEvent::ConversationsChanged)), 2);
    }

    #[test]
    fn mark_read_clears_the_mark_and_the_messages_together() {
        let (_dir, _sink, client, rt) = as_me("client-marked-and-unread");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client.set_marked_unread(conv.clone(), true).await.unwrap();
            assert_eq!(client.mark_read(conv.clone()).await.unwrap(), 1);
            let c = &client.conversations().await.unwrap()[0];
            assert_eq!((c.unread_count, c.marked_unread), (0, false));
        });
    }

    #[test]
    fn a_chat_that_is_not_there_cannot_be_flagged() {
        let (_dir, sink, client, rt) = as_me("client-unknown-chat");
        let nobody = "c:00000000-0000-4000-8000-000000000009".to_string();
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            let refused = client.set_pinned(nobody.clone(), true).await;
            assert!(invalid(refused), "an unknown chat is not the pin limit");
            assert!(invalid(client.set_archived(nobody.clone(), true).await));
            assert!(invalid(client.set_mute_until(nobody.clone(), 1).await));
            assert!(invalid(client.set_marked_unread(nobody.clone(), true).await));
        });
        assert_eq!(announced(&sink, |e| matches!(e, CoreEvent::ConversationsChanged)), 0);
    }

    #[test]
    fn the_app_can_ask_whether_a_chat_is_muted_now() {
        let (_dir, _sink, client, rt) = as_me("client-is-muted");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            assert!(!client.is_muted(conv.clone()).await.unwrap());
            client.set_mute_until(conv.clone(), i64::MAX).await.unwrap();
            assert!(client.is_muted(conv.clone()).await.unwrap());
            client.set_mute_until(conv.clone(), 1).await.unwrap(); // long over
            assert!(!client.is_muted(conv.clone()).await.unwrap());
        });
    }

    #[test]
    fn flag_changes_ask_for_a_storage_sync() {
        let (_dir, _sink, client, rt) = as_me("client-storage-sync");
        let conv = format!("c:{ALICE}");
        let requests = || client.storage_sync_requests.load(Ordering::SeqCst);
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client.set_archived(conv.clone(), true).await.unwrap();
            client.set_pinned(conv.clone(), true).await.unwrap();
            client.set_mute_until(conv.clone(), 1).await.unwrap();
            client.set_marked_unread(conv.clone(), true).await.unwrap();
            assert_eq!(requests(), 4);
            // opening the chat clears the mark: the phone should know that too
            client.mark_read(conv.clone()).await.unwrap();
            assert_eq!(requests(), 5);
            client.mark_read(conv.clone()).await.unwrap(); // nothing to clear this time
            assert_eq!(requests(), 5);
            // a refused change asks for nothing
            assert!(invalid(client.set_pinned("c:nope".into(), true).await));
            assert_eq!(requests(), 5);
        });
    }

    #[test]
    fn sending_in_an_archived_chat_unarchives_it_on_the_phone_too() {
        let (_dir, _sink, client, rt) = as_me("client-send-unarchives");
        let conv = format!("c:{ALICE}");
        let requests = || client.storage_sync_requests.load(Ordering::SeqCst);
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client
                .send_text(conv.clone(), "hi".into(), vec![], None, None)
                .await
                .unwrap();
            assert_eq!(requests(), 0, "not archived: nothing for the phone");
            client.set_archived(conv.clone(), true).await.unwrap();
            client
                .db
                .clear_dirty(&client.db.dirty_chats().await.unwrap())
                .await
                .unwrap();
            client
                .send_text(conv.clone(), "back".into(), vec![], None, None)
                .await
                .unwrap();
            assert_eq!(requests(), 2);
            let dirty = client.db.dirty_chats().await.unwrap();
            assert_eq!(dirty.len(), 1);
            assert!(!dirty[0].1.archived);
        });
    }

    #[test]
    fn the_storage_writes_switch_round_trips_and_asks_for_a_sync_when_turned_on() {
        let (_dir, _sink, client, rt) = as_me("client-storage-writes");
        let requests = || client.storage_sync_requests.load(Ordering::SeqCst);
        rt.block_on(async {
            assert!(client.storage_writes().await.unwrap());
            client.set_storage_writes(false).await.unwrap();
            assert!(!client.storage_writes().await.unwrap());
            assert_eq!(requests(), 0);
            client.set_storage_writes(true).await.unwrap();
            assert!(client.storage_writes().await.unwrap());
            assert_eq!(requests(), 1);
        });
    }

    #[test]
    fn typing_needs_a_conversation() {
        let (_dir, _sink, client, _rt) = as_me("client-typing");
        assert!(invalid(client.set_typing("c:nope".into(), true)));
        client.set_typing(format!("c:{ALICE}"), true).unwrap();
        client.set_typing(format!("c:{ALICE}"), false).unwrap();
    }

    use crate::projection::AttachmentState;

    fn file_in(dir: &std::path::Path, name: &str, bytes: &[u8]) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn outgoing(path: String, content_type: &str) -> OutgoingFile {
        OutgoingFile {
            path,
            content_type: content_type.into(),
            width: Some(4),
            height: Some(3),
            is_voice_note: false,
        }
    }

    #[test]
    fn a_chat_exports_to_a_page_with_its_files_and_a_second_export_keeps_the_first() {
        let (dir, _sink, client, rt) = as_me("client-export");
        let src = dir.0.join("src");
        let photo = file_in(&src, "beach.heic", b"heic");
        let conv = format!("c:{ALICE}");
        let out = dir.0.join("exports");
        std::fs::create_dir_all(&out).unwrap();
        rt.block_on(async {
            client.db.insert_message(&stored(ALICE, 1)).await.unwrap();
            client
                .send_attachments(
                    conv.clone(),
                    vec![outgoing(photo, "image/heic")],
                    Some("sunset".into()),
                    vec![],
                    None,
                )
                .await
                .unwrap();
            let first = client
                .export_chat(conv.clone(), out.to_string_lossy().into())
                .await
                .unwrap();
            let html = std::fs::read_to_string(std::path::Path::new(&first).join("chat.html")).unwrap();
            assert!(html.contains("sunset") && html.contains(">You<"), "ours, named");
            let files: Vec<_> = std::fs::read_dir(std::path::Path::new(&first).join("files"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(files.len(), 1);
            assert!(files[0].ends_with("-beach.heic"));
            assert!(html.contains(&format!("files/{}", files[0])), "the page links its copy");
            assert_eq!(
                std::fs::read(std::path::Path::new(&first).join("files").join(&files[0])).unwrap(),
                b"heic"
            );
            let second = client
                .export_chat(conv.clone(), out.to_string_lossy().into())
                .await
                .unwrap();
            assert_ne!(first, second);
            assert!(std::path::Path::new(&first).join("chat.html").exists());
            let nobody = "c:00000000-0000-4000-8000-000000000009".to_string();
            assert!(invalid(client.export_chat(nobody, out.to_string_lossy().into()).await));
        });
    }

    /// The only folder `export_chat` made in `out`, and its page.
    fn exported(out: &std::path::Path) -> (std::path::PathBuf, String) {
        let dirs: Vec<_> = std::fs::read_dir(out).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        let html = std::fs::read_to_string(dirs[0].join("chat.html")).unwrap();
        (dirs[0].clone(), html)
    }

    #[test]
    fn an_export_leaves_out_view_once_media_and_survives_a_missing_file() {
        let (dir, _sink, client, rt) = as_me("client-export-files");
        let src = dir.0.join("src");
        let conv = format!("c:{ALICE}");
        let out = dir.0.join("exports");
        std::fs::create_dir_all(&out).unwrap();
        rt.block_on(async {
            let gone = file_in(&src, "gone.pdf", b"pdf");
            let once = file_in(&src, "once.jpg", b"jpg");
            client
                .send_attachments(
                    conv.clone(),
                    vec![outgoing(gone.clone(), "application/pdf")],
                    None,
                    vec![],
                    None,
                )
                .await
                .unwrap();
            let key = client
                .send_attachments(conv.clone(), vec![outgoing(once, "image/jpeg")], None, vec![], None)
                .await
                .unwrap();
            sqlx::query("UPDATE messages SET kind = 6 WHERE sent_at = ?1")
                .bind(key.sent_at)
                .execute(client.db.pool())
                .await
                .unwrap();
            // the sent copy of the pdf is gone from disk
            let first = &client
                .attachments(client.messages(conv.clone(), None, 10).await.unwrap()[0].key())
                .await
                .unwrap()[0];
            std::fs::remove_file(first.path.as_ref().unwrap()).unwrap();
            client
                .export_chat(conv.clone(), out.to_string_lossy().into())
                .await
                .unwrap();
        });
        let (made, html) = exported(&out);
        assert!(html.contains("gone.pdf (file missing)"));
        assert!(html.contains("View-once media") && !html.contains("once.jpg"));
        assert_eq!(std::fs::read_dir(made.join("files")).unwrap().count(), 0);
    }

    #[test]
    fn a_failed_export_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _sink, client, rt) = as_me("client-export-failed");
        let src = dir.0.join("src");
        let conv = format!("c:{ALICE}");
        let out = dir.0.join("exports");
        std::fs::create_dir_all(&out).unwrap();
        rt.block_on(async {
            let photo = file_in(&src, "beach.heic", b"heic");
            let key = client
                .send_attachments(conv.clone(), vec![outgoing(photo, "image/heic")], None, vec![], None)
                .await
                .unwrap();
            let copy = client.attachments(key).await.unwrap()[0].path.clone().unwrap();
            std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o000)).unwrap();
            let e = client.export_chat(conv.clone(), out.to_string_lossy().into()).await;
            std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(e, Err(CoreError::Storage { .. })), "{e:?}");
        });
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            0,
            "no folder, not even a hidden one"
        );
    }

    #[test]
    fn a_long_chat_exports_whole() {
        let (dir, _sink, client, rt) = as_me("client-export-long");
        let out = dir.0.join("exports");
        std::fs::create_dir_all(&out).unwrap();
        rt.block_on(async {
            for i in 1..=1203 {
                client.db.insert_message(&stored(ALICE, i)).await.unwrap();
            }
            client
                .export_chat(format!("c:{ALICE}"), out.to_string_lossy().into())
                .await
                .unwrap();
        });
        let (_, html) = exported(&out);
        assert_eq!(html.matches("<div class=\"m\">").count(), 1203);
    }

    #[test]
    fn sent_files_show_at_once_with_their_caption_and_a_copy_of_each_file() {
        let (dir, sink, client, rt) = as_me("client-send-files");
        let src = dir.0.join("src");
        let photo = file_in(&src, "beach.heic", b"heic");
        let pdf = file_in(&src, "plan.pdf", b"pdf");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            let key = client
                .send_attachments(
                    conv.clone(),
                    vec![outgoing(photo.clone(), "image/heic"), outgoing(pdf, "application/pdf")],
                    Some(" sunset ".into()),
                    vec![],
                    None,
                )
                .await
                .unwrap();
            let m = client.message(key.clone()).await.unwrap().unwrap();
            assert_eq!(
                (m.body.as_deref(), m.status, m.is_outgoing),
                (Some("sunset"), MessageStatus::Pending, true)
            );
            let files = client.attachments(key.clone()).await.unwrap();
            assert_eq!(files.len(), 2);
            assert_eq!(
                (
                    files[0].content_type.as_str(),
                    files[0].file_name.as_deref(),
                    files[0].size
                ),
                ("image/heic", Some("beach.heic"), 4)
            );
            assert_eq!((files[0].width, files[0].state), (Some(4), AttachmentState::Ready));
            // a copy in Hush's own folder: the original can go away
            let copy = files[0].path.clone().unwrap();
            assert_ne!(copy, photo);
            std::fs::remove_file(&photo).unwrap();
            assert_eq!(client.db.plain(&copy).await, b"heic");
            // no caption is fine too
            let key = client
                .send_attachments(
                    conv.clone(),
                    vec![outgoing(copy, "image/heic")],
                    Some("  ".into()),
                    vec![],
                    None,
                )
                .await
                .unwrap();
            assert_eq!(client.message(key).await.unwrap().unwrap().body, None);
        });
        assert!(wait_for(
            &sink,
            |e| matches!(e, CoreEvent::MessageChanged { conversation_id, .. } if *conversation_id == conv)
        ));
    }

    #[test]
    fn sending_files_needs_files_that_exist_and_arent_too_big() {
        let (dir, _sink, client, rt) = as_me("client-send-files-bad");
        let conv = format!("c:{ALICE}");
        let big = dir.0.join("big.bin");
        std::fs::create_dir_all(&dir.0).unwrap();
        // sparse: no 100 MB actually written
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_ATTACHMENT + 1)
            .unwrap();
        rt.block_on(async {
            let send = |files: Vec<OutgoingFile>| client.send_attachments(conv.clone(), files, None, vec![], None);
            assert!(invalid(send(vec![]).await));
            assert!(invalid(
                send(vec![outgoing("/nope/missing.jpg".into(), "image/jpeg")]).await
            ));
            assert!(invalid(
                send(vec![outgoing(big.to_string_lossy().into(), "application/zip")]).await
            ));
            assert!(client.conversations().await.unwrap().is_empty(), "nothing was stored");
        });
    }

    #[test]
    fn downloads_need_a_link() {
        let dir = temp_dir("client-download-unlinked");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        assert!(matches!(client.download_attachment(1), Err(CoreError::NotLinked)));
    }

    #[test]
    fn unlinking_wipes_this_macs_data_and_closes_the_core() {
        let dir = temp_dir("client-unlink");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        std::fs::create_dir_all(dir.0.join("attachments")).unwrap();
        std::fs::write(dir.0.join("attachments").join("1"), b"photo").unwrap();
        let stickers = dir.0.join(crate::files::STICKERS);
        std::fs::create_dir_all(stickers.join("ab")).unwrap();
        std::fs::write(stickers.join("ab").join("1"), b"fox").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async { client.unlink(false).await.unwrap() });
        for gone in ["presage.db", "projection.db", "attachments", crate::files::STICKERS] {
            assert!(!dir.0.join(gone).exists(), "{gone} is still there");
        }
        assert!(matches!(client.start(), Err(CoreError::Closed)));
        // the data folder is free again: a new core starts from nothing
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let fresh = Client::open(dir.0.to_string_lossy().into(), "cd".repeat(32), sink).unwrap();
        assert!(!fresh.is_linked());
    }

    #[test]
    fn sessions_are_reset_only_with_known_contacts() {
        let (_dir, _sink, client, _rt) = as_me("client-reset");
        assert!(invalid(client.reset_session(format!("c:PNI:{ALICE}"))));
        assert!(invalid(client.reset_session(format!("g:{}", "ab".repeat(32)))));
        client.reset_session(format!("c:{ALICE}")).unwrap();
    }

    #[test]
    fn after_unlinking_this_handle_reads_nothing_more() {
        let dir = temp_dir("client-unlink-closed");
        let sink = Arc::new(Sink(Mutex::new(vec![])));
        let client = Client::open(dir.0.to_string_lossy().into(), "ab".repeat(32), sink).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            client.unlink(false).await.unwrap();
            assert!(client.chat_events(format!("c:{ALICE}"), 0).await.is_err());
        });
    }

    #[test]
    fn styles_go_with_what_we_send_and_ones_that_dont_fit_are_dropped() {
        let (dir, _sink, client, rt) = as_me("client-send-ranges");
        let photo = file_in(&dir.0.join("src"), "a.heic", b"x");
        let conv = format!("c:{ALICE}");
        let range = |start, length| BodyRange {
            start,
            length,
            style: crate::projection::TextStyle::Bold,
        };
        rt.block_on(async {
            // "👋 hi": the wave is two UTF-16 units, so "hi" is 3..5
            let key = client
                .send_text(
                    conv.clone(),
                    "👋 hi".into(),
                    vec![range(3, 2), range(4, 2), range(0, 0)],
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(client.message(key).await.unwrap().unwrap().ranges, vec![range(3, 2)]);
            // a caption's ranges follow its trimming
            let key = client
                .send_attachments(
                    conv.clone(),
                    vec![outgoing(photo.clone(), "image/heic")],
                    Some("  sunset ".into()),
                    // inside, only on the spaces, and running into them on both sides
                    vec![range(2, 6), range(0, 1), range(1, 3), range(6, 3)],
                    None,
                )
                .await
                .unwrap();
            let m = client.message(key).await.unwrap().unwrap();
            assert_eq!(
                (m.body.as_deref(), m.ranges),
                (Some("sunset"), vec![range(0, 6), range(0, 2), range(4, 2)])
            );
        });
    }

    #[test]
    fn a_link_preview_is_sent_only_with_its_link_and_fetched_only_when_allowed() {
        let (_dir, _sink, client, rt) = as_me("client-previews");
        let conv = format!("c:{ALICE}");
        let draft = || PreviewDraft {
            url: "https://example.com/a".into(),
            title: Some("A page".into()),
            description: None,
            image: None,
        };
        rt.block_on(async {
            let key = client
                .send_text(
                    conv.clone(),
                    "see https://example.com/a".into(),
                    vec![],
                    None,
                    Some(draft()),
                )
                .await
                .unwrap();
            let p = client.details(vec![key.clone()]).await[0].preview.clone().unwrap();
            assert_eq!(
                (p.url.as_str(), p.title.as_deref()),
                ("https://example.com/a", Some("A page"))
            );
            // a preview of a link the text doesn't have isn't sent (recipients drop it)
            let key = client
                .send_text(conv.clone(), "no link".into(), vec![], None, Some(draft()))
                .await
                .unwrap();
            assert_eq!(client.details(vec![key.clone()]).await[0].preview, None);
            // the fetched image is the message's own copy once sent: the fetched file goes
            let fetched = client.data_dir.join("previews").join("1");
            std::fs::create_dir_all(fetched.parent().unwrap()).unwrap();
            // as `link_preview_for` writes it
            crate::files::seal(&b"jpg"[..], &fetched, &client.db.derived_key(&fetched).unwrap()).unwrap();
            assert_eq!(
                client.file_bytes(fetched.to_string_lossy().into()).await.unwrap(),
                b"jpg"
            );
            let with_image = PreviewDraft {
                image: Some(OutgoingFile {
                    path: fetched.to_string_lossy().into_owned(),
                    content_type: "image/jpeg".into(),
                    width: None,
                    height: None,
                    is_voice_note: false,
                }),
                ..draft()
            };
            let key = client
                .send_text(
                    conv.clone(),
                    "again https://example.com/a".into(),
                    vec![],
                    None,
                    Some(with_image),
                )
                .await
                .unwrap();
            assert!(!fetched.exists());
            let image = client.details(vec![key.clone()]).await[0]
                .preview
                .clone()
                .unwrap()
                .image
                .unwrap();
            assert_eq!(client.db.plain(image.path.unwrap()).await, b"jpg");
            // no page is fetched while the phone hasn't allowed link previews
            assert_eq!(
                client
                    .link_preview_for("see https://example.com/a".into())
                    .await
                    .unwrap(),
                None
            );
            client
                .db
                .apply(&crate::projection::Op::Settings {
                    read_receipts: None,
                    typing_indicators: None,
                    link_previews: Some(false),
                })
                .await
                .unwrap();
            assert_eq!(
                client
                    .link_preview_for("see https://example.com/a".into())
                    .await
                    .unwrap(),
                None
            );
        });
    }

    #[test]
    fn a_username_must_look_like_one_before_its_asked_about() {
        let (_dir, _sink, client, rt) = as_me("client-username");
        rt.block_on(async {
            for bad in [
                "", "alice", "alice.", "alice.4", ".42", "alice.4x", "abc.00", "abc.007", "1abc.42", "ab-c.42",
            ] {
                assert!(invalid(client.find_username(bad.into()).await), "{bad:?}");
            }
        });
    }

    #[test]
    fn a_profile_without_a_first_name_isnt_saved() {
        let (_dir, _sink, client, rt) = as_me("client-profile");
        rt.block_on(async {
            assert!(invalid(
                client.set_profile(" ".into(), "Lovelace".into(), "".into()).await
            ));
        });
    }

    #[test]
    fn a_safety_number_that_cant_be_read_keeps_the_cores_reason() {
        let (_dir, _sink, client, rt) = as_me("client-safety-number");
        rt.block_on(async {
            assert!(invalid(client.safety_number("nope".into()).await));
            // the core has no link behind the client: not linked, not a storage failure
            let read = client.safety_number(ALICE.into()).await;
            assert!(matches!(read, Err(CoreError::NotLinked)), "{read:?}");
        });
    }

    #[test]
    fn our_messages_take_the_chats_timer_and_start_it_at_once() {
        let (_dir, _sink, client, rt) = as_me("client-timer");
        let conv = format!("c:{ALICE}");
        rt.block_on(async {
            client
                .db
                .apply(&crate::projection::Op::SetTimer {
                    conversation_id: conv.clone(),
                    author: ALICE.into(),
                    seconds: 60,
                    at: 1,
                })
                .await
                .unwrap();
            let key = client.send_text(conv, "brb".into(), vec![], None, None).await.unwrap();
            let m = client.message(key.clone()).await.unwrap().unwrap();
            assert_eq!((m.expires_in, m.expires_at), (60, Some(key.sent_at + 60_000)));
        });
    }
}
