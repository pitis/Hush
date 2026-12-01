//! The core thread. presage's `Manager` and store are `!Send`, so everything that touches them runs
//! here: one OS thread with a current-thread tokio runtime and a `LocalSet`. The rest of the core
//! talks to it through `Command`s; results flow back as `CoreEvent`s.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use futures::{channel::oneshot as fut_oneshot, StreamExt};
use presage::libsignal_service::configuration::SignalServers;
use presage::libsignal_service::content::Content;
use presage::libsignal_service::groups_v2::GroupInviteLink;
use presage::libsignal_service::protocol::{Aci, ServiceId, SignalProtocolError};
use presage::libsignal_service::push_service::ServiceIds;
use presage::manager::Registered;
use presage::model::identity::OnNewIdentity;
use presage::model::messages::Received;
use presage::store::{ContentsStore, Store as _, Thread};
use presage::Manager;
use presage_store_sqlite::SqliteStore;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use tokio::sync::{mpsc, oneshot, watch};

use crate::download::{downloader, Download, Downloads};
use crate::error::CoreError;
use crate::events::{alert, from_applied, ConnectionState, CoreEvent, EventListener};
use crate::projection::ids::{direct_id, group_id};
use crate::projection::{project, ChatEventKind, GroupStanding, Op, ProjectionDb};
use crate::send::{sender, Job, Jobs};
use crate::storage;
use crate::typing::{Typing, TYPING_IDLE};

/// libsignal's post-quantum crypto (libcrux ML-KEM key generation, also run by presage's pre-key
/// refresh while receiving, and session decryption) uses very large stack frames in debug builds;
/// the default 2 MB thread stack overflowed both while linking and while receiving. This is the fix.
const CORE_THREAD_STACK: usize = 64 * 1024 * 1024;

/// The builder for the core thread (shared with tests so they exercise the same stack size).
pub(crate) fn core_thread() -> std::thread::Builder {
    std::thread::Builder::new()
        .name("sig-core".into())
        .stack_size(CORE_THREAD_STACK)
}

/// How long a linking QR code stays valid before the app has to ask for a new one.
const LINK_TIMEOUT: Duration = Duration::from_secs(300);
/// A connection must stay up this long before the reconnect backoff resets.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

pub enum Command {
    Link {
        device_name: String,
    },
    Start,
    Send(Job),
    /// Download one attachment (the user asked for it), or what downloads by itself.
    Download(Download),
    /// The user is typing in a conversation (`started`), or stopped.
    Typing {
        conversation_id: String,
        started: bool,
    },
    /// Reconnect now (the network came back, or the user asked): skips the wait, and drops a
    /// connection that may have died with the old network.
    Reconnect,
    /// Starts a new secure session with a contact whose messages couldn't be decrypted.
    ResetSession {
        conversation_id: String,
    },
    /// Stops the core for good, after telling the server this device is unlinked if
    /// `tell_server` (an error if that fails: nothing is stopped then). The caller removes the
    /// data once the thread has ended.
    Unlink {
        tell_server: bool,
        done: oneshot::Sender<Result<(), String>>,
    },
    /// A call action from the app, forwarded to the call engine (spawned on first use).
    Call(crate::calls::actor::CallCommand),
    /// The call engine asks for a group's call token or members (`CallOutput::GroupNeeds`): only
    /// this loop has presage's manager.
    GroupCallNeeds {
        client_id: u32,
        conversation_id: String,
        need: crate::calls::actor::GroupNeed,
    },
    /// A group call's ring stopped unanswered here (`Client::missed_group_ring`).
    MissedGroupRing {
        conversation_id: String,
        sender_aci: String,
    },
    /// Who's in a group chat's call (`Client::peek_group_call`).
    PeekGroupCall {
        conversation_id: String,
        done: crate::calls::group::PeekReply,
    },
    /// Stops the history import (or clears a failed one) and continues without it; receiving
    /// starts.
    CancelHistory,
    /// Stops the core so the app can delete presage's store and link again for history. Tells
    /// the server to drop the old registration, best effort.
    Relink {
        done: oneshot::Sender<()>,
    },
    /// Stops the core if it isn't linked (true), for restoring a backup; a linked one (the code
    /// was scanned meanwhile) keeps running (false).
    StopUnlinked {
        done: oneshot::Sender<bool>,
    },
    /// Stops the core for good, as the app quits: receiving ends once what the open connection
    /// has read is handled (the server counts it as delivered), within `STOPPING`.
    Stop {
        done: oneshot::Sender<()>,
    },
    /// A chat setting changed here (or Storage Service writes were turned on): sync soon.
    StorageSync,
    /// Who has `username` ("name.42"): their ACI, None if no one, an error if it can't be asked.
    LookupUsername {
        username: String,
        done: oneshot::Sender<Result<Option<String>, String>>,
    },
    /// The installed sticker packs (images written under `stickers/`), each with its key and its
    /// stickers' content types.
    StickerPacks {
        done: oneshot::Sender<Result<Vec<crate::projection::model::StickerPackInfo>, String>>,
    },
    /// One installed sticker, to send: None if its pack isn't installed or it has no image.
    Sticker {
        pack_id: Vec<u8>,
        sticker_id: u32,
        done: oneshot::Sender<Result<Option<ChosenSticker>, String>>,
    },
    /// Download and install a sticker pack (our other devices are told), then answer.
    InstallStickerPack {
        id: Vec<u8>,
        key: Vec<u8>,
        done: oneshot::Sender<Result<(), String>>,
    },
    /// A group as its info panel shows it, as presage has it; None if presage hasn't it.
    GroupInfo {
        key: [u8; 32],
        done: oneshot::Sender<Result<Option<crate::groups::GroupInfo>, String>>,
    },
    /// Our safety number with a contact (their ACI): None before any session with them.
    SafetyNumber {
        aci: presage::libsignal_service::prelude::Uuid,
        done: oneshot::Sender<Result<Option<crate::safety::SafetyNumber>, CoreError>>,
    },
    /// Changes a group (its members are told), then stores it in its chat.
    ChangeGroup {
        key: [u8; 32],
        edit: presage::manager::GroupEdit,
        done: oneshot::Sender<Result<(), String>>,
    },
    /// Makes a group (its members are told), then lists its chat; answers its master key.
    CreateGroup {
        title: String,
        members: Vec<Aci>,
        done: oneshot::Sender<Result<[u8; 32], String>>,
    },
    /// What a group's invite link shows (our own copy if we're in it).
    PreviewGroupLink {
        link: GroupInviteLink,
        done: oneshot::Sender<Result<crate::groups::GroupPreview, String>>,
    },
    /// Lists the chat of a group we're in that has none here (no messages since linking).
    ListGroup {
        key: [u8; 32],
        done: oneshot::Sender<Result<(), String>>,
    },
    /// Joins a group through its link, or asks to, then lists its chat; answers whether we asked.
    JoinGroup {
        link: GroupInviteLink,
        done: oneshot::Sender<Result<bool, String>>,
    },
    /// Withdraws our request to join a group, then stores it in its chat.
    CancelJoinRequest {
        key: [u8; 32],
        done: oneshot::Sender<Result<(), String>>,
    },
    /// Our profile as the server has it now (the phone changes it too).
    OwnProfile {
        done: oneshot::Sender<Result<crate::profile::OwnProfile, String>>,
    },
    /// Writes our name and about (the picture, the about's emoji, the payment address and the
    /// phone number setting kept), then tells our other devices.
    SetProfile {
        name: presage::libsignal_service::profile_name::ProfileName<String>,
        about: Option<String>,
        done: oneshot::Sender<Result<(), String>>,
    },
}

/// A sticker as the client needs it to send it.
pub(crate) struct ChosenSticker {
    pub pack_key: Vec<u8>,
    pub info: crate::projection::model::StickerInfo,
    /// presage's, else empty.
    pub content_type: String,
}

/// Downloading a pack's manifest and every sticker in it.
const STICKER_INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Handles {
    pub commands: mpsc::UnboundedSender<Command>,
    pub projection: ProjectionDb,
    /// Joined, it hands back the data folder's lock.
    pub thread: JoinHandle<FolderLock>,
}

/// The data folder's lock, held until this is dropped. Dropped, it unlocks the file before closing
/// it: on Unix a program another thread is starting holds a copy of every descriptor until it runs
/// (close-on-exec closes them only then), and that copy alone would keep the folder locked, so a
/// launch or core opened meanwhile would find it `AlreadyOpen`. Unlocking frees it for every copy
/// at once.
pub struct FolderLock(File);

impl Drop for FolderLock {
    fn drop(&mut self) {
        // failing, the lock still goes once every copy of its descriptor is closed
        let _ = self.0.unlock();
    }
}

/// Makes `data_dir` if needed and takes its lock, before anything else in it changes (`AlreadyOpen`
/// if another core has it), then makes it ours alone. Two cores on one presage store would fight
/// over the websocket and corrupt sessions. Hand the lock to `spawn`, or hold it while changing
/// the folder with no core running.
pub fn lock(data_dir: &Path) -> Result<FolderLock, CoreError> {
    std::fs::create_dir_all(data_dir).map_err(|e| CoreError::Storage {
        message: format!("can't make the data folder: {e}"),
    })?;
    // not truncated: a refused open leaves even the lock file as it was
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(".lock"))
        .map_err(|e| CoreError::Storage {
            message: format!("can't open the data folder's lock: {e}"),
        })?;
    lock.try_lock().map_err(lock_failed)?;
    // Ours alone, so other users can't reach the files inside, whatever their own modes (a home
    // folder is often 0755 on Linux). On Windows the per-user app data folder's ACL already does.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700)) {
            // a file system without modes: refusing to open wouldn't make the folder private
            tracing::warn!(error = %e, "the data folder couldn't be made private");
        }
    }
    Ok(FolderLock(lock))
}

/// Only a lock another core holds is `AlreadyOpen` (std reports Windows' lock violation as
/// `WouldBlock` too); a file system that can't lock says so.
fn lock_failed(e: std::fs::TryLockError) -> CoreError {
    match e {
        std::fs::TryLockError::WouldBlock => CoreError::AlreadyOpen,
        std::fs::TryLockError::Error(e) => CoreError::Storage {
            message: format!("can't lock the data folder: {e}"),
        },
    }
}

/// Starts the core thread, opens both databases and waits until they are ready. `linked` is kept
/// up to date by the thread, which holds `lock` (from `lock(&data_dir)`) as long as it runs and
/// hands it back when joined (unless it panicked), so whoever changes the folder after the core
/// can keep it locked.
pub fn spawn(
    lock: FolderLock,
    data_dir: PathBuf,
    key: String,
    listener: Arc<dyn EventListener>,
    linked: Arc<AtomicBool>,
    own_aci: Arc<Mutex<Option<String>>>,
) -> Result<Handles, CoreError> {
    let (commands, rx) = mpsc::unbounded_channel();
    // The thread sends itself Start when a history import ends. Weak, or the thread would hold
    // its own channel open and never see it close (the Client's drop would join forever).
    let self_commands = commands.downgrade();
    let (ready_tx, ready_rx) = oneshot::channel();
    let thread = core_thread()
        .spawn(move || {
            let _guard = PanicReporter(listener.clone());
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(CoreError::Storage { message: e.to_string() }));
                    return lock;
                }
            };
            let presage = Rc::new(Cell::new(None));
            let local = tokio::task::LocalSet::new();
            local.block_on(
                &rt,
                Box::pin(run(
                    data_dir,
                    key,
                    listener,
                    linked,
                    own_aci,
                    rx,
                    self_commands,
                    ready_tx,
                    presage.clone(),
                )),
            );
            {
                // inside the runtime: a task dropped with a connection hands it back to its pool on tokio
                let _runtime = rt.enter();
                drop(local);
            }
            // sqlx closes the connections on its own threads after a drop: waited for, or the
            // process can exit with one still closing inside SQLCipher
            if let Some(store) = presage.take() {
                if rt
                    .block_on(async { tokio::time::timeout(CLOSING, store.close()).await })
                    .is_err()
                {
                    tracing::warn!("presage's database connections didn't close in time");
                }
            }
            lock
        })
        .map_err(|e| CoreError::Storage { message: e.to_string() })?;
    match ready_rx.blocking_recv() {
        Ok(Ok(projection)) => Ok(Handles {
            commands,
            projection,
            thread,
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(CoreError::Closed)
        }
    }
}

/// Tells the app if the core thread dies from a panic, instead of going silent.
struct PanicReporter(Arc<dyn EventListener>);

impl Drop for PanicReporter {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.on_event(CoreEvent::Error {
                message: "the core stopped unexpectedly; restart Hush".into(),
            });
            self.0.on_event(CoreEvent::Connection {
                state: ConnectionState::Offline,
            });
        }
    }
}

/// SQLCipher options with a raw 256-bit key (no key derivation) and statement logging off, so the
/// key pragma never reaches a log. Each of presage's connections caches 512 KB instead of SQLite's
/// 2 MB: its hot pages are few, and a miss is a decrypt from the OS's file cache.
pub(crate) fn sqlite_options(path: &std::path::Path, key: &str) -> Result<SqliteConnectOptions, CoreError> {
    #[cfg(any(test, feature = "test-exit"))]
    crate::test_exit::wait_at_exit_for_closing_databases();
    Ok(SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .create_if_missing(true)
        .foreign_keys(true)
        .disable_statement_logging()
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cache_size", "-512"))
}

#[allow(clippy::too_many_arguments)]
async fn run(
    dir: PathBuf,
    key: String,
    listener: Arc<dyn EventListener>,
    linked: Arc<AtomicBool>,
    own_aci: Arc<Mutex<Option<String>>>,
    mut rx: mpsc::UnboundedReceiver<Command>,
    commands: mpsc::WeakUnboundedSender<Command>,
    ready: oneshot::Sender<Result<ProjectionDb, CoreError>>,
    // presage's store, for the thread to close once this returns
    presage: Rc<Cell<Option<SqliteStore>>>,
) {
    let opened = async {
        // ProjectionDb::open validates the key format before anything is interpolated.
        let projection = ProjectionDb::open(&format!("sqlite://{}", dir.join("projection.db").display()), Some(&key))
            .await?
            .with_files(dir.join("attachments"));
        match projection.rename_avatars().await {
            Ok((0, 0)) => {}
            Ok((moved, missing)) => {
                tracing::info!(moved, missing, "chat pictures renamed or moved into the data folder")
            }
            Err(e) => tracing::warn!(error = %e, "renaming chat pictures failed"),
        }
        // files from before they were encrypted, once (it holds up the open: nothing may read
        // or write them meanwhile)
        match projection.encrypt_files().await {
            Ok(c) if c == Default::default() => {}
            Ok(c) => tracing::info!(
                encrypted = c.encrypted,
                failed = c.failed,
                missing = c.missing,
                "files from before were encrypted"
            ),
            Err(e) => tracing::warn!(error = %e, "encrypting the files from before failed"),
        }
        let store =
            SqliteStore::open_with_options(sqlite_options(&dir.join("presage.db"), &key)?, OnNewIdentity::Trust)
                .await
                .map_err(|e| CoreError::Storage { message: e.to_string() })?;
        // Only "not registered" means unlinked. Any other error must fail loudly: linking starts by
        // clearing the registration, so mistaking a read error for "unlinked" would destroy it.
        let manager = match Manager::load_registered(store.clone()).await {
            Ok(m) => {
                // without it the server drops every story sent to us, unread
                m.set_receive_stories(true);
                Some(m)
            }
            Err(presage::Error::NotYetRegisteredError) => None,
            Err(e) => {
                return Err(CoreError::Storage {
                    message: format!("loading the registration failed: {e}"),
                })
            }
        };
        Ok::<_, CoreError>((store, projection, manager))
    };
    let (store, projection, mut manager) = match opened.await {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    presage.set(Some(store.clone()));
    linked.store(manager.is_some(), Ordering::SeqCst);
    let set_aci = |m: &Manager<SqliteStore, Registered>| {
        if let Ok(mut aci) = own_aci.lock() {
            *aci = Some(m.registration_data().service_ids.aci.to_string());
        }
    };
    if let Some(m) = &manager {
        set_aci(m);
    }
    // Sends queue here until receiving starts and the server queue is drained.
    let (send_tx, send_rx) = mpsc::unbounded_channel::<Job>();
    let jobs: Jobs = Rc::new(RefCell::new(send_rx));
    let typing = Rc::new(RefCell::new(Typing::default()));
    let mut sending = false;
    // Downloads queue here until receiving starts.
    let (download_tx, download_rx) = mpsc::unbounded_channel::<Download>();
    let downloads: Downloads = Rc::new(RefCell::new(download_rx));
    let mut downloading = false;
    // Received call messages route to the call router below.
    let (incoming_calls_tx, incoming_calls_rx) = mpsc::unbounded_channel::<crate::calls::IncomingEnvelope>();
    // Storage Service sync triggers go to the single sync task below.
    let (storage_tx, storage_rx) = mpsc::unbounded_channel::<storage::Trigger>();
    let queues = Queues {
        sends: send_tx.clone(),
        downloads: download_tx.clone(),
        calls: incoming_calls_tx,
        storage: storage_tx.clone(),
        pictures: Rc::default(),
    };
    // What the call engine needs from the link: our device id, ACI, and credentials.
    let registration: Rc<RefCell<Option<presage::manager::RegistrationData>>> =
        Rc::new(RefCell::new(manager.as_ref().map(|m| m.registration_data().clone())));
    let (call_out_tx, call_out_rx) = mpsc::unbounded_channel::<crate::calls::actor::CallOutput>();
    // each group's call token, fetched once in a while
    let call_tokens: Rc<RefCell<crate::calls::group::Tokens>> = Rc::default();
    let call_commands = spawn_call_router(
        registration.clone(),
        store.clone(),
        projection.clone(),
        listener.clone(),
        send_tx.clone(),
        call_out_tx,
        call_out_rx,
        incoming_calls_rx,
        commands.clone(),
    );
    spawn_storage_sync(
        registration.clone(),
        store.clone(),
        projection.clone(),
        listener.clone(),
        send_tx.clone(),
        download_tx.clone(),
        storage_rx,
        queues.pictures.clone(),
    );
    // Downloads cut off by the previous run start over.
    if let Err(e) = projection.reset_downloads().await {
        listener.on_event(CoreEvent::Error {
            message: format!("checking unfinished downloads failed: {e}"),
        });
    }
    // Sends queued by a previous run died with it.
    match projection.fail_all_pending().await {
        Ok(failed) => {
            for (conversation_id, key) in failed {
                listener.on_event(CoreEvent::MessageChanged { conversation_id, key });
            }
        }
        Err(e) => listener.on_event(CoreEvent::Error {
            message: format!("checking unsent messages failed: {e}"),
        }),
    }
    let (caught_up_tx, caught_up_rx) = watch::channel(false);
    let caught_up_tx = Rc::new(caught_up_tx);
    if ready.send(Ok(projection.clone())).is_err() {
        return;
    }

    // Disappearing messages go once their timer runs out, connected or not.
    tokio::task::spawn_local(expire(store.clone(), projection.clone(), listener.clone()));
    let receiving = Rc::new(Cell::new(false));
    // the receive loop's supervisor, while one runs
    let mut receiver = None;
    let wake = Rc::new(Wake::default());
    // The history import between linking and receiving, if the phone offered one.
    let history_running = Rc::new(Cell::new(false));
    let history_cancel: Rc<RefCell<watch::Sender<bool>>> = Rc::new(RefCell::new(watch::channel(false).0));
    // commands that came while a link code waited to be scanned
    let mut queued = std::collections::VecDeque::new();
    loop {
        let cmd = match queued.pop_front() {
            Some(cmd) => cmd,
            None => match rx.recv().await {
                Some(cmd) => cmd,
                None => break,
            },
        };
        match cmd {
            Command::Link { device_name } => {
                if manager.is_some() {
                    listener.on_event(CoreEvent::Error {
                        message: "already linked".into(),
                    });
                    continue;
                }
                // boxed to keep the large provisioning future off the stack (the stack size is the real fix)
                let linking = Box::pin(link(&store, device_name, listener.as_ref()));
                let linked_or = match race_link(linking, &mut rx, &mut queued).await {
                    Raced::Linked(r) => r,
                    Raced::Stopped | Raced::Closed => return,
                };
                match linked_or {
                    Ok(m) => {
                        // the key is one-time and lives only in memory: keep it (encrypted)
                        // before anything else, or a crash loses the offered history
                        if let Some(key) = m.registration_data().ephemeral_backup_key() {
                            let state = crate::projection::HistoryImportState {
                                stage: crate::projection::HistoryDbStage::Waiting,
                                key: key.to_vec(),
                                aci: m.registration_data().service_ids.aci.to_string(),
                                cdn: None,
                                cdn_key: None,
                                bytes_done: 0,
                                total_bytes: None,
                            };
                            if let Err(e) = projection.set_history_state(&state).await {
                                listener.on_event(CoreEvent::Error {
                                    message: format!("keeping the history key failed: {e}"),
                                });
                            }
                        }
                        set_aci(&m);
                        *registration.borrow_mut() = Some(m.registration_data().clone());
                        manager = Some(m);
                        linked.store(true, Ordering::SeqCst);
                        listener.on_event(CoreEvent::Linked);
                    }
                    Err(message) => {
                        listener.on_event(CoreEvent::Error { message });
                        listener.on_event(CoreEvent::Connection {
                            state: ConnectionState::Unlinked,
                        });
                    }
                }
            }
            Command::Start => match &manager {
                Some(_) if receiving.get() => {}
                Some(m) => {
                    // a pending history import goes first: the server queues new messages
                    // meanwhile, so they arrive after the history, in order
                    match projection.history_state().await {
                        Ok(Some(_)) => {
                            if !history_running.get() {
                                start_history(
                                    m,
                                    &projection,
                                    &listener,
                                    &dir,
                                    &commands,
                                    &history_running,
                                    &history_cancel,
                                );
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            // receiving must not start over a pending import: the user can
                            // Retry (Start) or Continue Without History
                            listener.on_event(CoreEvent::Error {
                                message: format!("checking the history import failed: {e}"),
                            });
                            listener.on_event(CoreEvent::HistoryProgress {
                                stage: crate::history::HistoryStage::Failed,
                                done: 0,
                                total: 0,
                            });
                            continue;
                        }
                    }
                    // before any message, so a key never noted yet is the one a change is told against
                    let me = m.registration_data().service_ids.aci.to_string();
                    crate::safety::notice_known(m.store(), &projection, listener.as_ref(), &me).await;
                    receiving.set(true);
                    if !sending {
                        sending = true;
                        tokio::task::spawn_local(supervise_sender(
                            m.clone(),
                            projection.clone(),
                            listener.clone(),
                            jobs.clone(),
                            caught_up_rx.clone(),
                        ));
                    }
                    if !downloading {
                        downloading = true;
                        tokio::task::spawn_local(supervise_downloader(
                            m.clone(),
                            projection.clone(),
                            listener.clone(),
                            downloads.clone(),
                        ));
                        let _ = download_tx.send(Download::Auto);
                    }
                    let task = tokio::task::spawn_local(Box::pin(receive_loop(
                        m.clone(),
                        projection.clone(),
                        listener.clone(),
                        caught_up_tx.clone(),
                        queues.clone(),
                        wake.clone(),
                        linked.clone(),
                    )));
                    let (receiving, l) = (receiving.clone(), listener.clone());
                    // Supervise: a panic in the loop must be reported and allow a restart.
                    receiver = Some(tokio::task::spawn_local(async move {
                        if let Err(e) = task.await {
                            l.on_event(CoreEvent::Error {
                                message: format!("receiving stopped: {e}"),
                            });
                            l.on_event(CoreEvent::Connection {
                                state: ConnectionState::Offline,
                            });
                        }
                        receiving.set(false);
                    }));
                }
                None => listener.on_event(CoreEvent::Connection {
                    state: ConnectionState::Unlinked,
                }),
            },
            Command::Send(job) => {
                if let Err(mpsc::error::SendError(job)) = send_tx.send(job) {
                    listener.on_event(CoreEvent::Error {
                        message: "the sender stopped".into(),
                    });
                    if let Job::Text(job) = job {
                        let _ = projection.set_failed(&job.key).await;
                        listener.on_event(CoreEvent::MessageChanged {
                            conversation_id: job.conversation_id,
                            key: job.key,
                        });
                    }
                }
            }
            Command::Reconnect => wake.reconnect(),
            Command::StorageSync => {
                let _ = storage_tx.send(storage::Trigger::Local);
            }
            // presage resets sessions by ACI only (it panics on a PNI)
            Command::ResetSession { conversation_id } => match (&manager, crate::send::recipient(&conversation_id)) {
                (Some(m), Some(crate::send::Recipient::Direct(to @ ServiceId::Aci(_)))) => {
                    let (mut m, l, db) = (m.clone(), listener.clone(), projection.clone());
                    tokio::task::spawn_local(async move {
                        let at = chrono::Utc::now().timestamp_millis();
                        if let Err(e) = Box::pin(m.send_session_reset(&to, at as u64)).await {
                            return l.on_event(CoreEvent::Error {
                                message: format!(
                                    "resetting the session in chat {} failed: {e}",
                                    db.opaque_id(&conversation_id)
                                ),
                            });
                        }
                        // the reset fetched their keys anew
                        let me = m.registration_data().service_ids.aci.to_string();
                        crate::safety::notice_chat(m.store(), &db, l.as_ref(), &me, &conversation_id, at - 1).await;
                        let author = to.raw_uuid().to_string();
                        match db
                            .add_chat_event(&conversation_id, at, ChatEventKind::SessionReset, &author, None)
                            .await
                        {
                            Ok(()) => l.on_event(CoreEvent::ChatEventAdded {
                                conversation_id,
                                kind: ChatEventKind::SessionReset,
                            }),
                            Err(e) => l.on_event(CoreEvent::Error {
                                message: format!("recording a session reset failed: {e}"),
                            }),
                        }
                    });
                }
                _ => listener.on_event(CoreEvent::Error {
                    message: format!(
                        "a session can't be reset in chat {}",
                        projection.opaque_id(&conversation_id)
                    ),
                }),
            },
            Command::Unlink { tell_server, done } => {
                if let (true, Some(m)) = (tell_server, &manager) {
                    match tokio::time::timeout(Duration::from_secs(15), Box::pin(m.unlink_self())).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            let _ = done.send(Err(e.to_string()));
                            continue;
                        }
                        Err(_) => {
                            let _ = done.send(Err("the server didn't answer".into()));
                            continue;
                        }
                    }
                }
                linked.store(false, Ordering::SeqCst);
                let _ = done.send(Ok(()));
                // everything on this thread (receiving, sending, downloads) ends with it
                return;
            }
            Command::GroupCallNeeds {
                client_id,
                conversation_id,
                need,
            } => {
                let key = crate::projection::ids::group_key(&conversation_id);
                if let (Some(m), Some(engine), Some(key)) = (&manager, call_commands(), key) {
                    let (mut m, db, tokens) = (m.clone(), projection.clone(), call_tokens.clone());
                    tokio::task::spawn_local(async move {
                        use crate::calls::actor::{CallCommand, GroupNeed};
                        let answer = match need {
                            GroupNeed::Proof => group_call_token(&mut m, &tokens, key)
                                .await
                                .map(|token| CallCommand::GroupProof { client_id, token }),
                            GroupNeed::Members => db
                                .group_members(&conversation_id)
                                .await
                                .map_err(|e| format!("the group's members didn't read: {e}"))
                                .map(|acis| CallCommand::GroupMembers {
                                    client_id,
                                    members: crate::calls::group::members(&key, &acis),
                                }),
                        };
                        match answer {
                            Ok(answer) => {
                                let _ = engine.send(answer);
                            }
                            // RingRTC would wait for it (a token's asked for once a day): the
                            // call ends, saying why
                            Err(why) => {
                                tracing::warn!(error = %why, "a group call's needs couldn't be had");
                                let _ = engine.send(CallCommand::GroupFailed { client_id, why });
                            }
                        }
                    });
                }
            }
            Command::MissedGroupRing {
                conversation_id,
                sender_aci,
            } => {
                let kind = ChatEventKind::MissedGroupCall;
                let at = chrono::Utc::now().timestamp_millis();
                match projection
                    .add_chat_event(&conversation_id, at, kind, &sender_aci, None)
                    .await
                {
                    Ok(()) => listener.on_event(CoreEvent::ChatEventAdded { conversation_id, kind }),
                    Err(e) => listener.on_event(CoreEvent::Error {
                        message: format!("recording a missed group call failed: {e}"),
                    }),
                }
            }
            Command::PeekGroupCall { conversation_id, done } => {
                let key = crate::projection::ids::group_key(&conversation_id);
                match (&manager, key) {
                    (Some(m), Some(key)) => {
                        let (mut m, db, tokens) = (m.clone(), projection.clone(), call_tokens.clone());
                        tokio::task::spawn_local(async move {
                            let peek = peek_group_call(&mut m, &db, &tokens, &conversation_id, key);
                            let _ = done.send(peek.await);
                        });
                    }
                    (None, _) => {
                        let _ = done.send(Err("calls need a linked phone".into()));
                    }
                    (_, None) => {
                        let _ = done.send(Err("only a group's call can be looked into".into()));
                    }
                }
            }
            Command::Call(cmd) => match call_commands() {
                Some(tx) => {
                    if tx.send(cmd).is_err() {
                        listener.on_event(CoreEvent::Error {
                            message: "the call engine stopped; restart Hush to call".into(),
                        });
                    }
                }
                None => listener.on_event(CoreEvent::Error {
                    message: "calls need a linked phone".into(),
                }),
            },
            Command::CancelHistory => {
                // a send fails exactly when the task died: fall through and clean up here;
                // a live task cleans up and starts receiving itself
                let task_listens = history_running.get() && history_cancel.borrow().send(true).is_ok();
                if !task_listens {
                    // a failed, dead, or never started import: clear it here
                    if let Err(e) = projection.clear_history_state().await {
                        listener.on_event(CoreEvent::Error {
                            message: format!("clearing the history import failed: {e}"),
                        });
                    }
                    let _ = std::fs::remove_file(dir.join("history.tmp"));
                    listener.on_event(CoreEvent::HistoryProgress {
                        stage: crate::history::HistoryStage::NoHistory,
                        done: 0,
                        total: 0,
                    });
                    if manager.is_some() {
                        if let Some(c) = commands.upgrade() {
                            let _ = c.send(Command::Start);
                        }
                    }
                }
            }
            Command::StickerPacks { done } => match &manager {
                Some(m) => {
                    let (store, db, dir) = (m.store().clone(), projection.clone(), dir.join(crate::files::STICKERS));
                    tokio::task::spawn_local(async move {
                        let packs = installed_packs(&store, &db, dir).await;
                        if let Err(e) = &packs {
                            tracing::warn!(error = %e, "listing the sticker packs failed");
                        }
                        let _ = done.send(packs);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::Sticker {
                pack_id,
                sticker_id,
                done,
            } => match &manager {
                Some(m) => {
                    let (store, db, dir) = (m.store().clone(), projection.clone(), dir.join(crate::files::STICKERS));
                    tokio::task::spawn_local(async move {
                        let _ = done.send(chosen_sticker(&store, &db, dir, pack_id, sticker_id).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::InstallStickerPack { id, key, done } => match &manager {
                Some(m) => {
                    // a pack can take a while: commands go on meanwhile
                    let mut m = m.clone();
                    tokio::task::spawn_local(async move {
                        let _ = done.send(install_pack(&mut m, &id, &key).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::LookupUsername { username, done } => {
                let found = match &mut manager {
                    Some(m) => {
                        match tokio::time::timeout(Duration::from_secs(15), Box::pin(m.lookup_username(&username)))
                            .await
                        {
                            Ok(Ok(aci)) => Ok(aci.map(|a| ServiceId::from(a).raw_uuid().to_string())),
                            Ok(Err(e)) => Err(e.to_string()),
                            Err(_) => Err("the server didn't answer".into()),
                        }
                    }
                    None => Err("not linked yet".into()),
                };
                let _ = done.send(found);
            }
            Command::GroupInfo { key, done } => {
                let info = match &manager {
                    Some(m) => {
                        let me = m.registration_data().service_ids.aci.to_string();
                        match m.store().group(key).await {
                            Ok(g) => Ok(g.map(|g| crate::groups::info(&g, key, &me))),
                            Err(e) => Err(e.to_string()),
                        }
                    }
                    None => Err("not linked yet".into()),
                };
                let _ = done.send(info);
            }
            Command::SafetyNumber { aci, done } => {
                let number = match &manager {
                    Some(m) => crate::safety::ours_with(m.store(), m.registration_data().service_ids.aci, aci).await,
                    None => Err(CoreError::NotLinked),
                };
                let _ = done.send(number);
            }
            Command::ChangeGroup { key, edit, done } => match &manager {
                Some(m) => {
                    // the server, then a message to every member: commands go on meanwhile
                    let (mut m, db, l) = (m.clone(), projection.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let _ = done.send(change_group(&mut m, &db, l.as_ref(), key, edit).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::CreateGroup { title, members, done } => match &manager {
                Some(m) => {
                    let (mut m, db, l) = (m.clone(), projection.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let _ = done.send(create_group(&mut m, &db, l.as_ref(), &title, &members).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::PreviewGroupLink { link, done } => match &manager {
                Some(m) => {
                    let mut m = m.clone();
                    tokio::task::spawn_local(async move {
                        let _ = done.send(preview_link(&mut m, &link).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::ListGroup { key, done } => match &manager {
                Some(m) => {
                    let (m, db, l) = (m.clone(), projection.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let own = m.registration_data().service_ids.clone();
                        let _ = done.send(list_group(m.store(), &own, &db, l.as_ref(), &key).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::JoinGroup { link, done } => match &manager {
                Some(m) => {
                    let (mut m, db, l) = (m.clone(), projection.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let _ = done.send(join_group(&mut m, &db, l.as_ref(), &link).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::CancelJoinRequest { key, done } => match &manager {
                Some(m) => {
                    let (mut m, db, l) = (m.clone(), projection.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let cancelled =
                            match tokio::time::timeout(Duration::from_secs(30), Box::pin(m.cancel_join_request(&key)))
                                .await
                            {
                                Ok(r) => r.map_err(|e| crate::groups::without_link(e.to_string())),
                                Err(_) => Err("the server didn't answer in time".into()),
                            };
                        let own = m.registration_data().service_ids.clone();
                        settle_group(m.store(), &own, &db, l.as_ref(), &key, None).await;
                        let _ = done.send(cancelled);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::OwnProfile { done } => match &manager {
                Some(m) => {
                    let m = m.clone();
                    tokio::task::spawn_local(async move {
                        let _ = done.send(fetch_own_profile(&m).await.map(|(p, _)| crate::profile::own(&p)));
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::SetProfile { name, about, done } => match &manager {
                Some(m) => {
                    let (mut m, l) = (m.clone(), listener.clone());
                    tokio::task::spawn_local(async move {
                        let _ = done.send(set_profile(&mut m, l.as_ref(), name, about).await);
                    });
                }
                None => {
                    let _ = done.send(Err("not linked yet".into()));
                }
            },
            Command::StopUnlinked { done } => {
                if manager.is_some() {
                    let _ = done.send(false);
                    continue;
                }
                let _ = done.send(true);
                return;
            }
            Command::Stop { done } => {
                let until = tokio::time::Instant::now() + STOPPING;
                wake.stop(until);
                if let Some(receiver) = receiver.take() {
                    // the message in hand when reading stops gets a moment to finish
                    if tokio::time::timeout_at(until + FINISHING + DRAIN / 2, receiver)
                        .await
                        .is_err()
                    {
                        tracing::warn!("receiving didn't stop in time: a message being handled may have been cut off");
                    }
                }
                tracing::info!("the core stopped");
                let _ = done.send(());
                return;
            }
            Command::Relink { done } => {
                if let Some(m) = &manager {
                    // Best effort: the new link works either way, but each failure leaves a
                    // ghost entry on the account (Signal caps linked devices), so say so.
                    if tokio::time::timeout(Duration::from_secs(10), Box::pin(m.unlink_self()))
                        .await
                        .map_or(true, |r| r.is_err())
                    {
                        tracing::warn!("the server couldn't be told about the relink");
                        listener.on_event(CoreEvent::Error {
                            message: "The old link couldn't be removed; if linking ever fails, remove this computer's old entry on your phone under Linked Devices."
                                .into(),
                        });
                    }
                }
                linked.store(false, Ordering::SeqCst);
                let _ = done.send(());
                // the thread ends; the Client deletes presage's store and the app relinks
                return;
            }
            Command::Download(what) => {
                let _ = download_tx.send(what);
            }
            Command::Typing {
                conversation_id,
                started,
            } => {
                let now = std::time::Instant::now();
                let send = if started {
                    typing.borrow_mut().started(&conversation_id, now)
                } else {
                    typing.borrow_mut().stopped(&conversation_id)
                };
                if send {
                    let _ = send_tx.send(Job::Typing {
                        conversation_id,
                        started,
                        queued: now,
                    });
                }
                if started {
                    // typing stops on its own once no keystroke came for TYPING_IDLE
                    let (typing, send_tx) = (typing.clone(), send_tx.clone());
                    tokio::task::spawn_local(async move {
                        tokio::time::sleep(TYPING_IDLE).await;
                        let now = std::time::Instant::now();
                        for conversation_id in typing.borrow_mut().expire(now) {
                            let _ = send_tx.send(Job::Typing {
                                conversation_id,
                                started: false,
                                queued: now,
                            });
                        }
                    });
                }
            }
        }
    }
}

/// Runs the history import on this thread; receiving waits for it. When it ends (imported, none
/// offered, or cancelled) it starts receiving by sending `Start`; a failure waits for the user
/// (Retry sends `Start` again, Continue Without History sends `CancelHistory`).
fn start_history(
    m: &Manager<SqliteStore, Registered>,
    projection: &ProjectionDb,
    listener: &Arc<dyn EventListener>,
    dir: &std::path::Path,
    commands: &mpsc::WeakUnboundedSender<Command>,
    running: &Rc<Cell<bool>>,
    cancel: &Rc<RefCell<watch::Sender<bool>>>,
) {
    running.set(true);
    let (tx, mut rx) = watch::channel(false);
    *cancel.borrow_mut() = tx;
    let running2 = running.clone();
    let (m, db, l, commands, running) = (
        m.clone(),
        projection.clone(),
        listener.clone(),
        commands.clone(),
        running.clone(),
    );
    let tmp = dir.join("history.tmp");
    // (A CancelHistory racing the task's end can emit NoHistory after Done and a second Start;
    // both are harmless: the app ignores stage order after a terminal one, Start is idempotent.)
    let task = tokio::task::spawn_local(async move {
        let mut store = m.store().clone();
        let outcome = async {
            let mut server = crate::history::fetch::SignalServer::from_registration(m.registration_data())?;
            crate::history::run(&db, &mut store, &mut server, &tmp, l.as_ref(), &mut rx).await
        }
        .await;
        running.set(false);
        match outcome {
            Ok(outcome) => {
                // imported, none offered, or cancelled: live messages may flow now
                if let Some(c) = commands.upgrade() {
                    let _ = c.send(Command::Start);
                }
                // then the phone's sticker packs, one at a time; a pack that fails is left out
                if let crate::history::Outcome::Done { sticker_packs } = outcome {
                    let mut m = m;
                    for (id, key) in sticker_packs {
                        if let Err(e) = install_pack(&mut m, &id, &key).await {
                            tracing::warn!(error = %e, "a sticker pack from the phone wasn't installed");
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("the history transfer failed: {e}");
                l.on_event(CoreEvent::Error {
                    message: format!("The history transfer failed: {e}"),
                });
                l.on_event(CoreEvent::HistoryProgress {
                    stage: crate::history::HistoryStage::Failed,
                    done: 0,
                    total: 0,
                });
            }
        }
    });
    // Supervise: a panic in the import must not leave the overlay stuck and receiving gated
    // forever with no way out.
    let (running, l) = (running2, listener.clone());
    tokio::task::spawn_local(async move {
        if task.await.is_err() {
            running.set(false);
            l.on_event(CoreEvent::Error {
                message: "the history import stopped unexpectedly".into(),
            });
            l.on_event(CoreEvent::HistoryProgress {
                stage: crate::history::HistoryStage::Failed,
                done: 0,
                total: 0,
            });
        }
    });
}

/// The installed packs with stickers we have images of, by title. presage keeps a pack with every
/// image in it as JSON, so its copy is read only while the projection doesn't keep the pack whole
/// (new, its images gone, or some missing): the projection keeps what the picker and sending
/// need, the images are files (written off this thread).
async fn installed_packs(
    store: &SqliteStore,
    db: &ProjectionDb,
    dir: PathBuf,
) -> Result<Vec<crate::projection::model::StickerPackInfo>, String> {
    let installed = store.sticker_pack_ids().await.map_err(|e| e.to_string())?;
    let mut kept = vec![];
    for pack in db.sticker_packs().await.map_err(|e| e.to_string())? {
        if installed.contains(&pack.id) {
            kept.push(pack);
        } else if let Err(e) = db.forget_sticker_pack(&pack.id).await {
            // removed on the phone, or presage's store was replaced (relinking, a restore)
            tracing::warn!(error = %e, pack = %crate::stickers::pack_tag(&pack.id), "a removed sticker pack couldn't be forgotten");
        }
    }
    let images = dir.clone();
    let (mut packs, _): (Vec<_>, Vec<_>) =
        tokio::task::spawn_blocking(move || kept.into_iter().partition(|p| crate::stickers::has_images(p, &images)))
            .await
            .map_err(|e| e.to_string())?;
    let unread: Vec<_> = installed
        .into_iter()
        .filter(|id| !packs.iter().any(|p| &p.id == id))
        .collect();
    for id in &unread {
        let pack = match store.sticker_pack(id).await {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(e) => {
                // one unreadable pack doesn't hide the others
                tracing::warn!(error = %e, pack = %crate::stickers::pack_tag(id), "a sticker pack couldn't be read");
                continue;
            }
        };
        let (images, keys) = (dir.clone(), db.clone());
        let (pack, whole) =
            tokio::task::spawn_blocking(move || crate::stickers::keep(&pack, &images, |p| keys.derived_key(p)))
                .await
                .map_err(|e| e.to_string())?;
        // one that isn't kept is read again next time, and sending from it reads presage's copy
        if whole {
            if let Err(e) = db.keep_sticker_pack(&pack).await {
                tracing::warn!(error = %e, pack = %crate::stickers::pack_tag(&pack.id), "a sticker pack couldn't be kept");
            }
        }
        packs.push(pack);
    }
    let mut infos: Vec<_> = packs
        .iter()
        .map(|p| crate::stickers::pack_info(p, &dir))
        .filter(|i| !i.stickers.is_empty())
        .collect();
    infos.sort_by_key(|i| i.title.to_lowercase());
    Ok(infos)
}

/// One sticker of an installed pack: from what the projection keeps of the pack, else (not kept
/// whole) from presage's copy, its image written if it isn't yet.
async fn chosen_sticker(
    store: &SqliteStore,
    db: &ProjectionDb,
    dir: PathBuf,
    pack_id: Vec<u8>,
    sticker_id: u32,
) -> Result<Option<ChosenSticker>, String> {
    if !store.has_sticker_pack(&pack_id).await.map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let kept = db.sticker_packs().await.map_err(|e| e.to_string())?;
    let pack = match kept.into_iter().find(|p| p.id == pack_id) {
        Some(pack) => pack,
        None => {
            let Some(pack) = store.sticker_pack(&pack_id).await.map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let (images, keys) = (dir.clone(), db.clone());
            tokio::task::spawn_blocking(move || crate::stickers::keep(&pack, &images, |p| keys.derived_key(p)).0)
                .await
                .map_err(|e| e.to_string())?
        }
    };
    Ok(pack
        .stickers
        .iter()
        .find(|s| s.id == sticker_id)
        .map(|s| ChosenSticker {
            info: crate::stickers::sticker_info(&pack, s, &dir),
            content_type: s.content_type.clone(),
            pack_key: pack.key.clone(),
        }))
}

/// Makes a group change, then stores the group in its chat.
async fn change_group(
    m: &mut Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    l: &dyn EventListener,
    key: [u8; 32],
    edit: presage::manager::GroupEdit,
) -> Result<(), String> {
    use presage::manager::GroupEdit;
    let me = m.registration_data().service_ids.aci.to_string();
    // removing ourselves would skip presage's handling of leaving
    if matches!(&edit, GroupEdit::RemoveMember(a) | GroupEdit::SetAdmin(a, _) if a.service_id_string() == me) {
        return Err("that change can't be made to yourself".into());
    }
    let picture = match &edit {
        GroupEdit::Avatar(bytes) => Some(bytes.clone()),
        _ => None,
    };
    let answer = match &edit {
        GroupEdit::AcceptInvitation => Some(true),
        GroupEdit::DeclineInvitation => Some(false),
        _ => None,
    };
    let changed = match tokio::time::timeout(Duration::from_secs(60), Box::pin(m.change_group(&key, edit))).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("the server didn't answer in time; the change may still have been made".into()),
    };
    // whatever the answer: the server may have taken the change before something after it failed
    // (telling the members, say), and presage then has the group as changed
    let picture = picture.filter(|_| changed.is_ok());
    let own = m.registration_data().service_ids.clone();
    settle_group(m.store(), &own, db, l, &key, picture.as_deref()).await;
    // an answer to an invitation that took is answered, though the members weren't told
    if let (Err(problem), Some(accept)) = (&changed, answer) {
        if let Ok(Some(g)) = m.store().group(key).await {
            if crate::groups::answered(&g, own.aci, own.pni, accept) {
                l.on_event(CoreEvent::Error {
                    message: format!(
                        "Your answer to the invitation went through, but the group may not know yet: {problem}"
                    ),
                });
                return Ok(());
            }
        }
    }
    changed
}

/// Stores presage's group in its chat after a change, and the picture we set (empty: removed),
/// which presage keeps to itself.
async fn settle_group(
    store: &SqliteStore,
    own: &ServiceIds,
    db: &ProjectionDb,
    l: &dyn EventListener,
    key: &[u8; 32],
    picture: Option<&[u8]>,
) {
    let mut changed = false;
    let mut problems = vec![];
    match store.group(*key).await {
        Ok(Some(g)) => match store_group(db, key, &g, own).await {
            Ok(c) => changed |= c,
            Err(e) => problems.push(format!("storing a changed group failed: {e}")),
        },
        Ok(None) => {}
        Err(e) => problems.push(format!("reading a changed group failed: {e}")),
    }
    if let Some(bytes) = picture {
        let now = chrono::Utc::now().timestamp_millis();
        match db
            .store_avatar(&group_id(key), (!bytes.is_empty()).then_some(bytes), now)
            .await
        {
            Ok(c) => changed |= c,
            Err(e) => problems.push(format!("storing a group's new picture failed: {e}")),
        }
    }
    for message in problems {
        l.on_event(CoreEvent::Error { message });
    }
    if changed {
        l.on_event(CoreEvent::ConversationsChanged);
    }
}

/// Makes a group, then lists its chat. A failure after the server made it (telling the
/// members, say) still lists and answers it, the failure going out as an error event.
async fn create_group(
    m: &mut Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    l: &dyn EventListener,
    title: &str,
    members: &[Aci],
) -> Result<[u8; 32], String> {
    let before = group_keys(m.store()).await?;
    match tokio::time::timeout(Duration::from_secs(60), Box::pin(m.create_group(title, members))).await {
        Ok(Ok((key, at))) => {
            let own = m.registration_data().service_ids.clone();
            list_new_group(m.store(), &own, db, l, &key, at as i64).await;
            Ok(key)
        }
        failed => {
            let problem = match failed {
                Ok(Err(e)) => e.to_string(),
                // dropped midway, perhaps after the server made it but before presage stored it
                _ => "the server didn't answer in time; the group may have been made, so look in your chats before trying again".into(),
            };
            let me = Aci::from(m.registration_data().service_ids.aci);
            match our_new_group(m.store(), &before, &me, title, members).await {
                Ok(Some(key)) => {
                    let own = m.registration_data().service_ids.clone();
                    let now = chrono::Utc::now().timestamp_millis();
                    list_new_group(m.store(), &own, db, l, &key, now).await;
                    l.on_event(CoreEvent::Error {
                        message: format!("The group was made, but its members may not know yet: {problem}"),
                    });
                    Ok(key)
                }
                Ok(None) => Err(problem),
                Err(e) => Err(format!(
                    "{problem}; the group may have been made, so look in your chats before trying again \
                     (reading the groups failed: {e})"
                )),
            }
        }
    }
}

/// The group we just made, if presage has it though making it failed: the one group it didn't
/// have `before`, at its first revision, under our `title`, with us (`me`) its only admin and
/// everyone else one of the `members` we asked for. A group someone else made and added us to
/// meanwhile has its maker for admin.
async fn our_new_group(
    store: &SqliteStore,
    before: &std::collections::HashSet<[u8; 32]>,
    me: &Aci,
    title: &str,
    members: &[Aci],
) -> Result<Option<[u8; 32]>, String> {
    use presage::libsignal_service::groups_v2::Role;
    use presage::libsignal_service::prelude::Uuid;
    let Some(key) = made_group(before, &group_keys(store).await?) else {
        return Ok(None);
    };
    let asked = |uuid: Uuid| members.iter().any(|a| ServiceId::from(*a).raw_uuid() == uuid);
    let ours = |g: &presage::model::groups::Group| {
        g.title == title
            && g.revision == 0
            && g.members.iter().any(|m| m.aci == *me)
            && g.members.iter().all(|m| match m.aci == *me {
                true => m.role == Role::Administrator,
                false => m.role != Role::Administrator && asked(ServiceId::from(m.aci).raw_uuid()),
            })
            && g.pending_members.iter().all(|p| asked(p.uuid))
    };
    let group = store.group(key).await.map_err(|e| e.to_string())?;
    Ok(group.filter(ours).map(|_| key))
}

/// One call on our profile over HTTPS, 20 s at most: the answer's body on a 200.
async fn profile_call(
    m: &Manager<SqliteStore, Registered>,
    method: reqwest::Method,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<Vec<u8>, String> {
    use presage::libsignal_service::configuration::Endpoint;
    use presage::libsignal_service::push_service::HttpAuthOverride;
    let push = crate::net::push_service(m.registration_data())?;
    let mut request = push
        .request(method, Endpoint::service(path), HttpAuthOverride::NoOverride)
        .map_err(|e| e.to_string())?;
    if let Some(body) = body {
        request = request.json(&body);
    }
    let call = async {
        // reqwest's error text carries the URL, our ACI in it: not for the log
        let response = request.send().await.map_err(|e| e.without_url().to_string())?;
        match response.status().as_u16() {
            200 => Ok(response
                .bytes()
                .await
                .map_err(|e| e.without_url().to_string())?
                .to_vec()),
            status => Err(format!("the server answered {status}")),
        }
    };
    tokio::time::timeout(Duration::from_secs(20), call)
        .await
        .map_err(|_| "the server didn't answer in time".to_string())?
}

/// Our profile as the server has it now, and what a write must send back. presage answers ours
/// from a copy nothing refreshes, and fetching it anew through presage's websocket isn't
/// offered (a second one would displace it): it's asked over HTTPS, and presage's copy replaced.
async fn fetch_own_profile(
    m: &Manager<SqliteStore, Registered>,
) -> Result<(presage::libsignal_service::Profile, crate::profile::Kept), String> {
    let data = m.registration_data();
    let (aci, key) = (data.service_ids.aci(), data.profile_key());
    let body = profile_call(m, reqwest::Method::GET, crate::profile::path(aci, key), None).await?;
    let (profile, kept) = (crate::profile::decrypt(&body, key)?, crate::profile::kept(&body)?);
    // what presage answers from its copy (Note to Self's picture) follows
    if let Err(e) = m.store().clone().save_profile(aci.into(), key, profile.clone()).await {
        tracing::warn!(error = %e, "our fetched profile wasn't stored");
    }
    Ok((profile, kept))
}

async fn set_profile(
    m: &mut Manager<SqliteStore, Registered>,
    l: &dyn EventListener,
    name: presage::libsignal_service::profile_name::ProfileName<String>,
    about: Option<String>,
) -> Result<(), String> {
    // the emoji and what we keep as they are now: the phone may have changed them since
    let (current, kept) = fetch_own_profile(m).await?;
    let emoji = crate::profile::kept_emoji(&about, current.about_emoji);
    let data = m.registration_data();
    let body = crate::profile::write(data.service_ids.aci(), data.profile_key(), &name, &about, &emoji, &kept)?;
    let written = profile_call(m, reqwest::Method::PUT, "/v1/profile".into(), Some(body)).await;
    // read back either way: presage's copy follows, and a write whose answer was lost may have taken
    match (written, fetch_own_profile(m).await) {
        (Ok(_), _) => {}
        (Err(e), Ok((p, _))) if crate::profile::took(&p, &name, &about) => {
            tracing::warn!(error = %e, "saving our profile answered an error, but it took");
        }
        (Err(e), _) => return Err(e),
    }
    // as Signal Desktop does, so the phone shows (and keeps) the new name
    let me = m.registration_data().service_ids.aci();
    let sync = crate::send::local_profile_changed_sync();
    let told = tokio::time::timeout(
        Duration::from_secs(30),
        Box::pin(m.send_message(me, sync, chrono::Utc::now().timestamp_millis() as u64)),
    )
    .await;
    let failed = match told {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some("timed out".to_string()),
    };
    if let Some(e) = failed {
        tracing::warn!(error = %e, "the phone wasn't told our profile changed");
        l.on_event(CoreEvent::Error {
            message: "Your profile is saved, but your phone wasn't told: it may show the old one for a while.".into(),
        });
    }
    Ok(())
}

/// What a group's link shows: the group as the server has it for us if we're in it (our copy
/// may say so though we were removed: it's fetched again), else the server's answer to
/// whoever has the link.
async fn preview_link(
    m: &mut Manager<SqliteStore, Registered>,
    link: &GroupInviteLink,
) -> Result<crate::groups::GroupPreview, String> {
    let id = group_id(&link.master_key);
    let me = m.registration_data().service_ids.aci;
    let ours = m.store().group(link.master_key).await.map_err(|e| e.to_string())?;
    // none here yet (relinked without history): the server says whether we're in it, and the
    // fetch stores it for `list_group`. A removed member, or one never in it, can't fetch it:
    // then they're asked as anyone with the link
    if ours.is_none_or(|g| crate::groups::is_member(&g, me)) {
        if let Ok(Ok(g)) =
            tokio::time::timeout(Duration::from_secs(20), Box::pin(m.fetch_group(&link.master_key))).await
        {
            if crate::groups::is_member(&g, me) {
                return Ok(crate::groups::member_preview(&g, id));
            }
        }
    }
    let info = match tokio::time::timeout(Duration::from_secs(20), Box::pin(m.group_join_info(link))).await {
        Ok(info) => info.map_err(|e| crate::groups::without_link(e.to_string()))?,
        Err(_) => return Err("the server didn't answer in time".into()),
    };
    crate::groups::preview(&info, id)
}

/// Joins a group through its link, or asks to, then lists its chat; answers whether we asked.
/// A failure after the server took it (telling the members, say) still lists the chat and
/// answers, the failure going out as an error event: presage then has us in the group or
/// asking.
async fn join_group(
    m: &mut Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    l: &dyn EventListener,
    link: &GroupInviteLink,
) -> Result<bool, String> {
    use presage::manager::GroupJoin;
    let own = m.registration_data().service_ids.clone();
    let key = link.master_key;
    // where we stood before: a failure counts as joined only if that moved
    let standing = |g: Option<presage::model::groups::Group>| {
        g.and_then(|g| match crate::groups::is_member(&g, own.aci) {
            true => Some(false),
            false => (crate::groups::standing(&g, own.aci, own.pni) == GroupStanding::Requesting).then_some(true),
        })
    };
    let before = standing(m.store().group(key).await.map_err(|e| e.to_string())?);
    let joined = match tokio::time::timeout(Duration::from_secs(60), Box::pin(m.join_group(link))).await {
        Ok(Ok(GroupJoin::Joined { .. })) => Ok(false),
        Ok(Ok(GroupJoin::Requested)) => Ok(true),
        Ok(Err(e)) => Err(crate::groups::without_link(e.to_string())),
        Err(_) => Err("the server didn't answer in time".into()),
    };
    let now = chrono::Utc::now().timestamp_millis();
    match joined {
        Ok(requested) => {
            list_new_group(m.store(), &own, db, l, &key, now).await;
            Ok(requested)
        }
        Err(problem) => {
            let after = match m.store().group(key).await {
                Ok(g) => standing(g),
                Err(e) => return Err(format!("{problem}; reading the group failed: {e}")),
            };
            // presage's copy from before this attempt (an old request) isn't this join
            let Some(requested) = after.filter(|_| after != before) else {
                return Err(problem);
            };
            list_new_group(m.store(), &own, db, l, &key, now).await;
            l.on_event(CoreEvent::Error {
                message: format!("You're in, or asked to be, but the group may not know yet: {problem}"),
            });
            Ok(requested)
        }
    }
}

/// The master keys of the groups presage has (an unreadable one is left out: it isn't ours).
async fn group_keys(store: &SqliteStore) -> Result<std::collections::HashSet<[u8; 32]>, String> {
    let groups = store.groups().await.map_err(|e| e.to_string())?;
    Ok(groups.filter_map(|g| g.ok().map(|(key, _)| key)).collect())
}

/// The group made between two reads of presage's groups, if exactly one appeared.
fn made_group(
    before: &std::collections::HashSet<[u8; 32]>,
    after: &std::collections::HashSet<[u8; 32]>,
) -> Option<[u8; 32]> {
    let mut new = after.difference(before);
    match (new.next(), new.next()) {
        (Some(key), None) => Some(*key),
        _ => None,
    }
}

/// Stores a group we just made in its chat, listed from `at` though it has no messages yet.
async fn list_new_group(
    store: &SqliteStore,
    own: &ServiceIds,
    db: &ProjectionDb,
    l: &dyn EventListener,
    key: &[u8; 32],
    at: i64,
) {
    let listed = match store.group(*key).await {
        Ok(Some(g)) => list_group_chat(db, key, &g, own, at).await,
        Ok(None) => Err("presage hasn't it".into()),
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = listed {
        l.on_event(CoreEvent::Error {
            message: format!("listing a new group failed: {e}"),
        });
    }
    l.on_event(CoreEvent::ConversationsChanged);
}

/// Lists the chat of a group we're in (as presage has it) that has none here: no messages
/// since linking. Opened from its link, it lists from now.
async fn list_group(
    store: &SqliteStore,
    own: &ServiceIds,
    db: &ProjectionDb,
    l: &dyn EventListener,
    key: &[u8; 32],
) -> Result<(), String> {
    let g = match store.group(*key).await.map_err(|e| e.to_string())? {
        Some(g) if crate::groups::is_member(&g, own.aci) => g,
        _ => return Err("You're not in this group.".into()),
    };
    list_group_chat(db, key, &g, own, chrono::Utc::now().timestamp_millis()).await?;
    l.on_event(CoreEvent::ConversationsChanged);
    Ok(())
}

/// Stores a group in its chat, listed from `at` if it wasn't.
async fn list_group_chat(
    db: &ProjectionDb,
    key: &[u8; 32],
    g: &presage::model::groups::Group,
    own: &ServiceIds,
    at: i64,
) -> Result<(), String> {
    store_group(db, key, g, own).await.map_err(|e| e.to_string())?;
    db.list_chat(&group_id(key), at).await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Installs a pack unless presage has it already.
async fn install_pack(m: &mut Manager<SqliteStore, Registered>, id: &[u8], key: &[u8]) -> Result<(), String> {
    if matches!(m.store().has_sticker_pack(id).await, Ok(true)) {
        return Ok(());
    }
    match tokio::time::timeout(STICKER_INSTALL_TIMEOUT, Box::pin(m.install_sticker_pack(id, key))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("the download took too long".into()),
    }
}

/// Local changes come in bursts (a few clicks): one sync after they settle.
#[cfg(not(test))]
const STORAGE_DEBOUNCE: Duration = Duration::from_millis(500);
#[cfg(test)]
const STORAGE_DEBOUNCE: Duration = Duration::ZERO;

/// The Storage Service sync, one at a time: each trigger (connected, the phone's request, a
/// local change) runs a pull then push; triggers that arrive meanwhile fold into the next run.
/// Runs only while linked; survives relinks like the call router (same `registration`).
#[allow(clippy::too_many_arguments)]
fn spawn_storage_sync(
    registration: Rc<RefCell<Option<presage::manager::RegistrationData>>>,
    store: SqliteStore,
    db: ProjectionDb,
    listener: Arc<dyn EventListener>,
    send_tx: mpsc::UnboundedSender<Job>,
    download_tx: mpsc::UnboundedSender<Download>,
    mut rx: mpsc::UnboundedReceiver<storage::Trigger>,
    pictures: Rc<tokio::sync::Notify>,
) {
    let l = listener.clone();
    let task = tokio::task::spawn_local(async move {
        while let Some(trigger) = rx.recv().await {
            if trigger == storage::Trigger::Local {
                tokio::time::sleep(STORAGE_DEBOUNCE).await;
            }
            while rx.try_recv().is_ok() {}
            let Some(data) = registration.borrow().clone() else {
                continue; // unlinked: the next connect syncs
            };
            let result = storage::sync_once(&store, &db, &data, &pictures).await;
            match &result {
                Ok(Some(out)) => tracing::info!(
                    ?trigger,
                    applied = out.pulled.applied,
                    version = out.pulled.version,
                    written = out.pushed.as_ref().map_or(0, |p| p.written),
                    "storage synced"
                ),
                Ok(None) => {}
                Err(e) => tracing::warn!(?trigger, error = %e, "storage sync failed"),
            }
            let (events, wrote) = storage::effects(&result);
            // a chat the phone accepted (made a contact, say) lets its held-back media come
            if events.contains(&CoreEvent::ConversationsChanged) {
                let _ = download_tx.send(Download::Auto);
            }
            for event in events {
                listener.on_event(event);
            }
            if wrote {
                let _ = send_tx.send(Job::StorageChanged);
            }
        }
    });
    // a panic must not end syncing unnoticed (the triggers' channel died with the task)
    tokio::task::spawn_local(async move {
        if let Err(e) = task.await {
            l.on_event(CoreEvent::Error {
                message: format!("Syncing chat settings with the phone stopped until Hush restarts: {e}"),
            });
        }
    });
}

/// Routes everything between the call engine's thread and the rest of the core: incoming
/// envelopes get identity keys and go in, outgoing envelopes go out through the sender with
/// acks, relay requests are fetched, chat events written. The engine thread starts on first
/// use (it opens the audio stack) and only while linked.
#[allow(clippy::too_many_arguments)]
fn spawn_call_router(
    registration: Rc<RefCell<Option<presage::manager::RegistrationData>>>,
    store: SqliteStore,
    db: ProjectionDb,
    listener: Arc<dyn EventListener>,
    send_tx: mpsc::UnboundedSender<Job>,
    call_out_tx: mpsc::UnboundedSender<crate::calls::actor::CallOutput>,
    mut call_out_rx: mpsc::UnboundedReceiver<crate::calls::actor::CallOutput>,
    mut incoming_rx: mpsc::UnboundedReceiver<crate::calls::IncomingEnvelope>,
    // the core's own commands (weak: the router mustn't keep the core's channel open)
    commands: mpsc::WeakUnboundedSender<Command>,
) -> Rc<dyn Fn() -> Option<crate::calls::actor::CallThread>> {
    use crate::calls::actor::{CallCommand, CallOutput, CallThread};
    let engine: Rc<RefCell<Option<CallThread>>> = Rc::new(RefCell::new(None));
    let ensure_engine = {
        let engine = engine.clone();
        let registration = registration.clone();
        let listener = listener.clone();
        move || -> Option<CallThread> {
            if let Some(tx) = engine.borrow().clone() {
                return Some(tx);
            }
            let reg = registration.borrow();
            let data = reg.as_ref()?;
            let device_id = data.device_id.unwrap_or(1);
            let aci = data.service_ids.aci.as_bytes().to_vec();
            let tx = crate::calls::actor::spawn(device_id, aci, listener.clone(), call_out_tx.clone());
            *engine.borrow_mut() = Some(tx.clone());
            Some(tx)
        }
    };
    // Incoming envelopes: attach identity keys (RingRTC's call fingerprint) and hand them in.
    {
        let ensure_engine = ensure_engine.clone();
        let engine_up = engine.clone();
        let (store, listener, registration) = (store.clone(), listener.clone(), registration.clone());
        let db = db.clone();
        tokio::task::spawn_local(async move {
            use presage::libsignal_service::protocol::{IdentityKeyStore, ProtocolAddress};
            while let Some(envelope) = incoming_rx.recv().await {
                let Some(sender_aci) = crate::calls::call_sender_aci(&envelope.sender) else {
                    tracing::warn!("a call message from a non-ACI sender was ignored");
                    continue;
                };
                // a group call's (rings, their answers, media keys): RingRTC reads it, no fingerprint
                if let Some(data) = envelope.message.opaque.as_ref().and_then(|o| o.data.clone()) {
                    // media keys only matter to a call joined, which has the engine up already:
                    // others' calls don't start it (it opens the audio stack)
                    if engine_up.borrow().is_none() && only_media_keys(&data) {
                        continue;
                    }
                    let Some(engine) = ensure_engine() else {
                        tracing::warn!("a group call message arrived while unlinked");
                        continue;
                    };
                    let now = chrono::Utc::now().timestamp_millis();
                    let age_secs = ((now - envelope.server_timestamp_ms).max(0) / 1000) as u64;
                    let _ = engine.send(CallCommand::Opaque {
                        sender_aci,
                        sender_device_id: envelope.sender_device,
                        age_secs,
                        data,
                    });
                    continue;
                }
                let our_device_id = registration.borrow().as_ref().and_then(|d| d.device_id).unwrap_or(1);
                let calls = crate::calls::wire::from_proto(&envelope.message, our_device_id);
                if calls.is_empty() {
                    continue; // not for this device, or nothing we handle: no audio stack for it
                }
                if hold_back_unaccepted_call(&db, listener.as_ref(), &sender_aci, &calls, envelope.sent_at_ms).await {
                    continue;
                }
                let Some(engine) = ensure_engine() else {
                    tracing::warn!("a call message arrived while unlinked");
                    continue;
                };
                let store = store.aci_protocol_store();
                // RingRTC derives media keys from both identity keys; phones use the bare
                // 32-byte key (no type byte), so we must too
                let ours = match store.get_identity_key_pair().await {
                    Ok(pair) => pair.identity_key().public_key().public_key_bytes().to_vec(),
                    Err(e) => {
                        listener.on_event(CoreEvent::Error {
                            message: format!("a call couldn't be checked against our identity: {e}"),
                        });
                        continue;
                    }
                };
                let Some(device_id) = u8::try_from(envelope.sender_device)
                    .ok()
                    .and_then(|d| presage::libsignal_service::protocol::DeviceId::new(d).ok())
                else {
                    continue;
                };
                let address = ProtocolAddress::new(envelope.sender.service_id_string(), device_id);
                let theirs = match store.get_identity(&address).await {
                    Ok(Some(identity)) => identity.public_key().public_key_bytes().to_vec(),
                    Ok(None) => {
                        // no session with this device: a call can't be verified, so it can't ring
                        tracing::warn!("a call from an unknown device was ignored");
                        continue;
                    }
                    Err(e) => {
                        listener.on_event(CoreEvent::Error {
                            message: format!("a call couldn't be checked against the sender's identity: {e}"),
                        });
                        continue;
                    }
                };
                let now = chrono::Utc::now().timestamp_millis();
                let age_secs = ((now - envelope.server_timestamp_ms).max(0) / 1000) as u64;
                let _ = engine.send(CallCommand::Incoming {
                    sender_aci,
                    sender_device_id: envelope.sender_device,
                    age_secs,
                    sent_at_ms: envelope.sent_at_ms,
                    sender_identity_key: theirs,
                    receiver_identity_key: ours,
                    calls,
                });
            }
        });
    }
    // The engine's outputs: sends (with acks), relay fetches, chat events.
    {
        let engine = engine.clone();
        tokio::task::spawn_local(async move {
            while let Some(output) = call_out_rx.recv().await {
                match output {
                    CallOutput::Send {
                        peer_aci,
                        call_id_u64,
                        proto,
                    } => {
                        let (done, outcome) = tokio::sync::oneshot::channel();
                        let job = Job::Call {
                            conversation_id: format!("c:{peer_aci}"),
                            body: Box::new(presage::libsignal_service::content::ContentBody::CallMessage(proto)),
                            at: chrono::Utc::now().timestamp_millis() as u64,
                            done,
                            quiet: false,
                        };
                        if send_tx.send(job).is_err() {
                            if let Some(tx) = engine.borrow().clone() {
                                let _ = tx.send(CallCommand::SendResult { call_id_u64, ok: false });
                            }
                            continue;
                        }
                        let engine = engine.clone();
                        tokio::task::spawn_local(async move {
                            let ok = outcome.await.unwrap_or(false);
                            if let Some(tx) = engine.borrow().clone() {
                                let _ = tx.send(CallCommand::SendResult { call_id_u64, ok });
                            }
                        });
                    }
                    CallOutput::NeedRelays { call_id_u64 } => {
                        let data = registration.borrow().clone();
                        let engine = engine.clone();
                        let listener = listener.clone();
                        tokio::task::spawn_local(async move {
                            let servers = match data.as_ref().map(crate::net::push_service) {
                                Some(Ok(push)) => crate::calls::relays::fetch(&push).await,
                                Some(Err(e)) => {
                                    tracing::warn!("no credentials for the relay fetch: {e}");
                                    Vec::new()
                                }
                                None => Vec::new(),
                            };
                            if servers.is_empty() {
                                listener.on_event(CoreEvent::Error {
                                    message:
                                        "calling relays unavailable (see the log); the call tries a direct connection"
                                            .into(),
                                });
                            }
                            if let Some(tx) = engine.borrow().clone() {
                                let _ = tx.send(CallCommand::Relays { call_id_u64, servers });
                            }
                        });
                    }
                    CallOutput::Http { request_id, request } => {
                        let data = registration.borrow().clone();
                        let engine = engine.clone();
                        tokio::task::spawn_local(async move {
                            let response = match data.as_ref().map(crate::net::push_service) {
                                Some(Ok(push)) => crate::calls::group::send(&push, request).await,
                                Some(Err(e)) => {
                                    tracing::warn!("no connection for the call server: {e}");
                                    None
                                }
                                None => None,
                            };
                            if let Some(tx) = engine.borrow().clone() {
                                let _ = tx.send(CallCommand::HttpAnswer { request_id, response });
                            }
                        });
                    }
                    CallOutput::SendOpaque { to, data, urgent } => {
                        use crate::calls::actor::OpaqueTo;
                        // our own ACI among them: for our other devices (a ring's answer, or our
                        // key or leaving when one of them is in the call); the send loop sends it
                        let chats = match to {
                            OpaqueTo::Members(acis) => acis.iter().map(|aci| format!("c:{aci}")).collect(),
                            OpaqueTo::Group(identifier) => match db.group_by_identifier(&identifier).await {
                                Ok(Some(chat)) => vec![chat],
                                Ok(None) => {
                                    tracing::warn!("a group call message for a group not here was dropped");
                                    vec![]
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "a group call message's group didn't read");
                                    vec![]
                                }
                            },
                        };
                        let message = crate::calls::wire::opaque(data, urgent);
                        for conversation_id in chats {
                            // RingRTC wants no ack for these: a failed send is said by the sender
                            let (done, _) = tokio::sync::oneshot::channel();
                            let _ = send_tx.send(Job::Call {
                                conversation_id,
                                body: Box::new(presage::libsignal_service::content::ContentBody::CallMessage(
                                    message.clone(),
                                )),
                                at: chrono::Utc::now().timestamp_millis() as u64,
                                done,
                                quiet: true,
                            });
                        }
                    }
                    CallOutput::GroupNeeds {
                        client_id,
                        conversation_id,
                        need,
                    } => {
                        if let Some(core) = commands.upgrade() {
                            let _ = core.send(Command::GroupCallNeeds {
                                client_id,
                                conversation_id,
                                need,
                            });
                        }
                    }
                    CallOutput::GroupCallUpdate {
                        conversation_id,
                        era_id,
                    } => {
                        use presage::proto::{data_message::GroupCallUpdate, DataMessage};
                        let at = chrono::Utc::now().timestamp_millis() as u64;
                        // ours shows as the group's do (it isn't sent as a message is): a call
                        // started here is ours
                        let me = registration.borrow().as_ref().map(|d| d.service_ids.aci.to_string());
                        if let Some(author) = me {
                            let ours = Op::GroupCall {
                                conversation_id: conversation_id.clone(),
                                author,
                                call: ringrtc::core::group_call::RingId::from_era_id(&era_id).into(),
                                at: at as i64,
                            };
                            match db.apply(&ours).await {
                                Ok(applied) => applied
                                    .into_iter()
                                    .for_each(|a| listener.on_event(crate::events::from_applied(a))),
                                Err(e) => listener.on_event(CoreEvent::Error {
                                    message: format!("recording a group call failed: {e}"),
                                }),
                            }
                        }
                        let update = DataMessage {
                            group_call_update: Some(GroupCallUpdate { era_id: Some(era_id) }),
                            group_v2: crate::send::group_context(&conversation_id),
                            timestamp: Some(at),
                            ..Default::default()
                        };
                        let (done, _) = tokio::sync::oneshot::channel();
                        let _ = send_tx.send(Job::Call {
                            conversation_id,
                            body: Box::new(presage::libsignal_service::content::ContentBody::DataMessage(update)),
                            at,
                            done,
                            quiet: true,
                        });
                    }
                    CallOutput::GroupRing {
                        group_id,
                        ring_id,
                        sender_aci,
                        update,
                    } => {
                        let state = group_ring_state(update);
                        let chat = db.group_by_identifier(&group_id).await.ok().flatten();
                        let own = registration.borrow().as_ref().map(|d| d.service_ids.aci.to_string());
                        let allowed = match &chat {
                            Some(chat) => group_ring_allowed(&db, chat, &sender_aci, own.as_deref()).await,
                            None => false,
                        };
                        let ring_id = i64::from(ring_id);
                        tracing::info!(
                            group = ?chat.as_ref().map(|g| db.opaque_id(g)),
                            ring = ring_id,
                            ?update,
                            allowed,
                            "a group call rang"
                        );
                        match chat.filter(|_| allowed) {
                            Some(conversation_id) => listener.on_event(CoreEvent::GroupRing {
                                conversation_id,
                                ring_id,
                                sender_aci,
                                state,
                            }),
                            // no ring for it here (as Signal's apps), and RingRTC forgets it
                            None if state == crate::calls::GroupRingState::Ringing => {
                                if let Some(tx) = engine.borrow().clone() {
                                    let (declined, group_id) = (false, group_id);
                                    let _ = tx.send(CallCommand::CancelRing {
                                        group_id,
                                        ring_id,
                                        declined,
                                    });
                                }
                            }
                            None => {}
                        }
                    }
                    CallOutput::ChatEvent {
                        peer_aci,
                        kind,
                        value,
                        at,
                    } => {
                        let conversation_id = format!("c:{peer_aci}");
                        match db.add_chat_event(&conversation_id, at, kind, &peer_aci, value).await {
                            Ok(()) => {
                                listener.on_event(CoreEvent::ChatEventAdded { conversation_id, kind });
                                listener.on_event(CoreEvent::ConversationsChanged);
                            }
                            Err(e) => listener.on_event(CoreEvent::Error {
                                message: format!("recording a call failed: {e}"),
                            }),
                        }
                    }
                }
            }
        });
    }
    // Commands from the app reach the engine through this: it spawns it on first use.
    Rc::new(ensure_engine)
}

/// Where a ring is, from RingRTC's word on it.
fn group_ring_state(update: ringrtc::core::group_call::RingUpdate) -> crate::calls::GroupRingState {
    use crate::calls::GroupRingState;
    use ringrtc::core::group_call::RingUpdate;
    match update {
        RingUpdate::Requested => GroupRingState::Ringing,
        RingUpdate::CancelledByRinger | RingUpdate::ExpiredRequest => GroupRingState::Missed,
        RingUpdate::AcceptedOnAnotherDevice
        | RingUpdate::DeclinedOnAnotherDevice
        | RingUpdate::BusyLocally
        | RingUpdate::BusyOnAnotherDevice => GroupRingState::Stopped,
    }
}

/// A group's call may ring here (Signal's apps' rules): a group not blocked nor a request, that
/// we're in, rung by one of its members (the ringer kept to small groups). A read failing rings
/// nothing.
async fn group_ring_allowed(db: &ProjectionDb, chat: &str, sender_aci: &str, own: Option<&str>) -> bool {
    if db.is_unaccepted(chat).await.unwrap_or(true) {
        return false;
    }
    let members = db.group_members(chat).await.unwrap_or_default();
    let has = |aci: &str| members.iter().any(|m| m == aci);
    own.is_some_and(has) && has(sender_aci)
}

/// A group-call message with only media keys in it (no ring, no ring answer).
fn only_media_keys(data: &[u8]) -> bool {
    use presage::libsignal_service::prelude::ProtobufMessage as _;
    ringrtc::protobuf::signaling::CallMessage::decode(data)
        .is_ok_and(|m| m.group_call_message.is_some() && m.ring_intention.is_none() && m.ring_response.is_none())
}

/// The group's call token: kept a while (`group::Tokens`), else fetched. Never logged.
async fn group_call_token(
    m: &mut Manager<SqliteStore, Registered>,
    tokens: &RefCell<crate::calls::group::Tokens>,
    key: [u8; 32],
) -> Result<String, String> {
    let now = std::time::SystemTime::now();
    let kept = tokens.borrow().get(&key, now);
    if let Some(token) = kept {
        return Ok(token);
    }
    let token = m
        .group_call_token(&key)
        .await
        .map_err(|e| format!("the group's call token didn't come: {e}"))?;
    tokens.borrow_mut().put(key, token.clone(), now);
    Ok(token)
}

/// Who's in a group's call: the group's call token (reused for a while: `group::Tokens`), its
/// members, and RingRTC's peek at the call server. The token is never logged.
async fn peek_group_call(
    m: &mut Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    tokens: &RefCell<crate::calls::group::Tokens>,
    conversation_id: &str,
    key: [u8; 32],
) -> Result<crate::calls::GroupCallPeek, String> {
    let token = group_call_token(m, tokens, key).await?;
    let acis = db
        .group_members(conversation_id)
        .await
        .map_err(|e| format!("the group's members didn't read: {e}"))?;
    let push = crate::net::push_service(m.registration_data())
        .map_err(|e| format!("no connection for the call server: {e}"))?;
    let members = crate::calls::group::members(&key, &acis);
    let peek = crate::calls::group::peek(push, &token, &members).await;
    if peek.is_err() {
        // refused (a token the server no longer takes), or the server unreachable: fetched anew
        tokens.borrow_mut().forget(&key);
    }
    peek
}

/// Links as a secondary device: emits `LinkUrl`, waits (bounded) for the phone to scan, then asks
/// the phone for contacts. Returns a message for the user on failure.
/// How waiting for a link to be scanned ended.
#[derive(Debug, PartialEq)]
enum Raced<T> {
    Linked(T),
    /// A command stopped the core (it was answered).
    Stopped,
    /// The Client is gone.
    Closed,
}

/// Waits for `linking`, meanwhile answering the commands that stop an unlinked core (to restore
/// a backup, relink, unlink or quit) and queuing the rest for after the link.
async fn race_link<T>(
    mut linking: std::pin::Pin<Box<impl std::future::Future<Output = T>>>,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    queued: &mut std::collections::VecDeque<Command>,
) -> Raced<T> {
    loop {
        tokio::select! {
            r = &mut linking => return Raced::Linked(r),
            cmd = rx.recv() => match cmd {
                Some(Command::Relink { done }) => {
                    let _ = done.send(());
                    return Raced::Stopped;
                }
                Some(Command::StopUnlinked { done }) => {
                    let _ = done.send(true);
                    return Raced::Stopped;
                }
                Some(Command::Unlink { done, .. }) => {
                    let _ = done.send(Ok(()));
                    return Raced::Stopped;
                }
                Some(Command::Stop { done }) => {
                    let _ = done.send(());
                    return Raced::Stopped;
                }
                Some(cmd) => queued.push_back(cmd),
                None => return Raced::Closed,
            },
        }
    }
}

async fn link(
    store: &SqliteStore,
    device_name: String,
    l: &dyn EventListener,
) -> Result<Manager<SqliteStore, Registered>, String> {
    let (url_tx, url_rx) = fut_oneshot::channel();
    let linking = futures::future::join(
        Manager::link_secondary_device(store.clone(), SignalServers::Production, device_name, url_tx),
        async move {
            if let Ok(url) = url_rx.await {
                l.on_event(CoreEvent::LinkUrl {
                    url: crate::history::with_backup_capability(url.as_str()),
                });
            }
        },
    );
    let (result, _) = tokio::time::timeout(LINK_TIMEOUT, linking)
        .await
        .map_err(|_| "the code expired before it was scanned".to_string())?;
    let mut m = result.map_err(|e| format!("linking failed: {e}"))?;
    // before the first connection: without it the server drops every story sent to us, unread
    m.set_receive_stories(true);
    if let Err(e) = m.request_contacts().await {
        l.on_event(CoreEvent::Error {
            message: format!("couldn't ask the phone for contacts: {e}"),
        });
    }
    Ok(m)
}

/// How often messages whose disappearing timer ran out are looked for.
const EXPIRY_SWEEP: Duration = Duration::from_secs(5);

/// Removes disappearing messages as their timers run out, for as long as the core runs.
async fn expire(mut store: SqliteStore, db: ProjectionDb, l: Arc<dyn EventListener>) {
    // an error is reported once until a sweep works again, not every 5 s
    let mut failing = false;
    loop {
        let swept = sweep(&mut store, &db, l.as_ref()).await;
        match swept {
            Ok(()) => failing = false,
            Err(e) if !failing => {
                failing = true;
                l.on_event(CoreEvent::Error {
                    message: format!("removing disappearing messages failed: {e}"),
                });
            }
            Err(_) => {}
        }
        tokio::time::sleep(EXPIRY_SWEEP).await;
    }
}

/// One expiry sweep: removes expired messages, then their copies in presage's store (queued
/// durably, so one that fails, or is cut short by a quit, is retried by the next sweep).
async fn sweep(store: &mut SqliteStore, db: &ProjectionDb, l: &dyn EventListener) -> Result<(), String> {
    let gone = db
        .delete_expired(chrono::Utc::now().timestamp_millis())
        .await
        .map_err(|e| e.to_string())?;
    if !gone.is_empty() {
        tracing::info!(count = gone.len(), "disappearing messages removed");
    }
    for e in &gone {
        l.on_event(CoreEvent::MessageExpired {
            conversation_id: e.conversation_id.clone(),
            key: e.key.clone(),
        });
    }
    if !gone.is_empty() {
        l.on_event(CoreEvent::ConversationsChanged);
    }
    // a day-old story leaves the list (and an open viewer)
    if db
        .expire_stories(chrono::Utc::now().timestamp_millis())
        .await
        .map_err(|e| e.to_string())?
    {
        l.on_event(CoreEvent::StoriesChanged);
    }
    let mut first_error = None;
    for (conversation_id, sent_at) in db.presage_forget_queue().await.map_err(|e| e.to_string())? {
        let done = match forget_in_presage(store, &conversation_id, sent_at).await {
            Ok(()) => db
                .presage_forgotten(&conversation_id, sent_at)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            first_error.get_or_insert(format!("deleting a stored copy: {e}"));
        }
    }
    for conversation_id in db.presage_forget_threads().await.map_err(|e| e.to_string())? {
        let done = match crate::send::thread(&conversation_id) {
            Some(thread) => store.clear_thread(&thread).await.map_err(|e| e.to_string()),
            // can never be cleared: dropped, or every sweep would fail on it
            None => Ok(()),
        };
        let done = match done {
            Ok(()) => db
                .presage_thread_forgotten(&conversation_id)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            first_error.get_or_insert(format!("deleting a stored chat: {e}"));
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Removes one message (or edit) from presage's store, which keeps its own copy of each.
async fn forget_in_presage(store: &mut SqliteStore, conversation_id: &str, sent_at: i64) -> Result<(), String> {
    let thread = crate::send::thread(conversation_id).ok_or("not a conversation id")?;
    store
        .delete_message(&thread, sent_at as u64)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Keeps a chat's timer as presage has it: presage orders timer changes by version (1:1) or
/// group state, which the projection doesn't see.
async fn sync_timer(store: &SqliteStore, db: &ProjectionDb, l: &dyn EventListener, content: &Content) {
    let Ok(thread) = Thread::try_from(content) else { return };
    let conversation_id = match &thread {
        Thread::Contact(sid) => direct_id(sid),
        Thread::Group(key) => group_id(key),
    };
    let timer = match store.expire_timer(&thread).await {
        Ok(t) => t.map_or(0, |(t, _)| t),
        Err(e) => {
            l.on_event(CoreEvent::Error {
                message: format!("reading a chat's timer failed: {e}"),
            });
            return;
        }
    };
    match db.set_chat_timer(&conversation_id, timer).await {
        Ok(true) => l.on_event(CoreEvent::ConversationsChanged),
        Ok(false) => {}
        Err(e) => l.on_event(CoreEvent::Error {
            message: format!("storing a chat's timer failed: {e}"),
        }),
    }
}

/// Runs the sender and restarts it if it panics. Jobs queued meanwhile stay queued; the one in
/// flight is lost, so every Pending row is marked Failed (retryable). Unsent read receipts are
/// stored and go out with the next flush; a lost reaction, edit or delete is not retried.
async fn supervise_sender(
    m: Manager<SqliteStore, Registered>,
    db: ProjectionDb,
    l: Arc<dyn EventListener>,
    jobs: Jobs,
    caught_up: watch::Receiver<bool>,
) {
    loop {
        let task = tokio::task::spawn_local(Box::pin(sender(
            m.clone(),
            db.clone(),
            l.clone(),
            jobs.clone(),
            caught_up.clone(),
        )));
        match task.await {
            Ok(()) => return,
            Err(e) => {
                l.on_event(CoreEvent::Error {
                    message: format!("sending stopped unexpectedly: {e}"),
                });
                if let Ok(failed) = db.fail_all_pending().await {
                    for (conversation_id, key) in failed {
                        l.on_event(CoreEvent::MessageChanged { conversation_id, key });
                    }
                }
            }
        }
    }
}

/// Runs the downloader and restarts it if it panics: queued downloads stay queued, and the one in
/// flight starts over.
async fn supervise_downloader(
    m: Manager<SqliteStore, Registered>,
    db: ProjectionDb,
    l: Arc<dyn EventListener>,
    downloads: Downloads,
) {
    loop {
        let task = tokio::task::spawn_local(Box::pin(downloader(
            m.clone(),
            db.clone(),
            l.clone(),
            downloads.clone(),
        )));
        match task.await {
            Ok(()) => return,
            Err(e) => {
                l.on_event(CoreEvent::Error {
                    message: format!("downloading stopped unexpectedly: {e}"),
                });
                if let Err(e) = db.reset_downloads().await {
                    l.on_event(CoreEvent::Error {
                        message: format!("checking unfinished downloads failed: {e}"),
                    });
                }
            }
        }
    }
}

/// Receives until stopped, reconnecting with exponential backoff (1 s → 60 s).
async fn receive_loop(
    mut m: Manager<SqliteStore, Registered>,
    db: ProjectionDb,
    l: Arc<dyn EventListener>,
    caught_up: Rc<watch::Sender<bool>>,
    queues: Queues,
    wake: Rc<Wake>,
    linked: Arc<AtomicBool>,
) {
    let me = m.registration_data().service_ids.aci.to_string();
    let mut backoff = Duration::from_secs(1);
    let mut progress = Progress::default();
    let avatar_pass = Rc::new(AvatarPass::default());
    // messages handled since quitting began
    let mut handled_quitting = 0;
    loop {
        if !wake.connect() {
            tracing::info!(handled = handled_quitting, "receiving stopped");
            return;
        }
        l.on_event(CoreEvent::Connection {
            state: ConnectionState::Connecting,
        });
        // a reconnect request also cuts short a connect that hangs (Wi-Fi without internet):
        // nothing has been read yet, so nothing is lost
        let connecting = tokio::select! {
            connected = Box::pin(m.receive_messages()) => Some(connected),
            _ = wake.notify.notified() => None,
        };
        let Some(connecting) = connecting else {
            backoff = Duration::from_secs(1);
            continue;
        };
        match connecting {
            Ok(stream) => {
                let connected = tokio::time::Instant::now();
                l.on_event(CoreEvent::Connection {
                    state: ConnectionState::Online,
                });
                futures::pin_mut!(stream);
                progress.connected();
                let mut woken = false;
                loop {
                    let received = tokio::select! {
                        received = stream.next() => received,
                        // asked to reconnect (this connection may be dead with the old network) or to stop
                        _ = wake.notify.notified() => {
                            woken = true;
                            None
                        }
                        // chats' pictures became due (a contact's new profile key)
                        _ = queues.pictures.notified() => {
                            start_avatar_pass(&avatar_pass, &m, &db, &me, &l);
                            continue;
                        }
                    };
                    let Some(received) = received else { break };
                    let pictures = matches!(received, Received::QueueEmpty | Received::Contacts);
                    handle(received, &m, &db, &me, &mut progress, l.as_ref(), &queues, &wake).await;
                    caught_up.send_if_modified(|ready| {
                        let first = !*ready && progress.titles_synced;
                        *ready |= progress.titles_synced;
                        first
                    });
                    if pictures {
                        start_avatar_pass(&avatar_pass, &m, &db, &me, &l);
                    }
                }
                if woken {
                    // The server already counts what this connection read as delivered: handle
                    // all of it before dropping the connection (it ends once nothing comes for
                    // a moment; a dead one has nothing more).
                    while let Some(received) = drained(&mut stream, wake.until()).await {
                        handle(received, &m, &db, &me, &mut progress, l.as_ref(), &queues, &wake).await;
                        handled_quitting += usize::from(wake.until().is_some());
                    }
                    backoff = Duration::from_secs(1);
                    continue;
                }
                if connected.elapsed() >= STABLE_CONNECTION {
                    backoff = Duration::from_secs(1);
                }
                l.on_event(CoreEvent::Error {
                    message: "the connection to the server closed".into(),
                });
            }
            Err(presage::Error::ServiceError(e)) if is_unlinked(&e) => {
                // removed on the phone: retrying can't help, the app offers to link again
                tracing::warn!("this device is no longer linked");
                linked.store(false, Ordering::SeqCst);
                l.on_event(CoreEvent::Connection {
                    state: ConnectionState::Unlinked,
                });
                return;
            }
            Err(e) => l.on_event(CoreEvent::Error {
                message: format!("connecting failed: {e}"),
            }),
        }
        l.on_event(CoreEvent::Connection {
            state: ConnectionState::Offline,
        });
        if pause(backoff, &wake).await {
            backoff = Duration::from_secs(1);
        } else {
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }
}

/// On a reconnect request or quitting, the old connection is read until it is quiet this long.
const DRAIN: Duration = Duration::from_secs(1);

/// Quitting: the open connection is read (`DRAIN`) for at most this long, so quitting never hangs.
const STOPPING: Duration = Duration::from_secs(2);

/// After the core stopped: presage's connections get this long to close (within the app's
/// `STOP_WITHIN`, after `STOPPING`, `FINISHING` and half a `DRAIN`).
const CLOSING: Duration = Duration::from_secs(1);

/// Quitting: a message still being handled when reading stops gets this long for a group fetch
/// (`sync_group`), and then half a `DRAIN` for the rest.
const FINISHING: Duration = Duration::from_secs(1);

/// While a connection is drained: its next message, or None once it is quiet for `DRAIN` or
/// `until` (quitting) has passed.
async fn drained<S: futures::Stream + Unpin>(stream: &mut S, until: Option<tokio::time::Instant>) -> Option<S::Item> {
    let quiet = tokio::time::Instant::now() + DRAIN;
    let by = match until {
        // checked first: a timeout lets a message that is ready through, however late
        Some(until) if until <= tokio::time::Instant::now() => return None,
        Some(until) => until.min(quiet),
        None => quiet,
    };
    tokio::time::timeout_at(by, stream.next()).await.ok().flatten()
}

/// How the receive loop is asked to reconnect now, or to stop.
#[derive(Default)]
struct Wake {
    notify: tokio::sync::Notify,
    /// Quitting: reading ends by then.
    stop: watch::Sender<Option<tokio::time::Instant>>,
}

impl Wake {
    /// Kept until the loop next waits for it: it may be handling a message now.
    fn reconnect(&self) {
        self.notify.notify_one();
    }

    fn stop(&self, until: tokio::time::Instant) {
        self.stop.send_replace(Some(until));
        self.notify.notify_one();
    }

    /// When reading ends, once quitting.
    fn until(&self) -> Option<tokio::time::Instant> {
        *self.stop.borrow()
    }

    /// Once quitting: when reading ends.
    async fn stopping(&self) -> tokio::time::Instant {
        // the sender lives in `self`, so the wait ends only once quitting
        let until = self
            .stop
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|u| *u);
        until.unwrap_or_else(tokio::time::Instant::now)
    }

    /// At each connect: false once quitting; otherwise a request made before is dropped (this
    /// connect answers it, so it mustn't cut it short).
    fn connect(&self) -> bool {
        if self.until().is_some() {
            return false;
        }
        let _ = futures::FutureExt::now_or_never(self.notify.notified());
        true
    }
}

/// Waits `backoff` before reconnecting, or less if woken. True if woken.
async fn pause(backoff: Duration, wake: &Wake) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(backoff) => false,
        _ = wake.notify.notified() => true,
    }
}

/// The server saying this device isn't linked any more: a 401/403, either as an answer or when
/// the websocket is set up (the phone removed it, or the account is gone).
fn is_unlinked(e: &presage::libsignal_service::prelude::ServiceError) -> bool {
    use presage::libsignal_service::prelude::ServiceError;
    match e {
        ServiceError::Unauthorized => true,
        ServiceError::WsError(ws) => matches!(
            ws.as_ref(),
            reqwest_websocket::Error::Handshake(reqwest_websocket::HandshakeError::UnexpectedStatusCode(status))
                if *status == http::StatusCode::UNAUTHORIZED || *status == http::StatusCode::FORBIDDEN
        ),
        _ => false,
    }
}

/// How far receiving has got.
#[derive(Default)]
struct Progress {
    /// Contact and group names were copied once (after the first drained queue).
    titles_synced: bool,
    /// This connection has drained the server queue: what arrives now is new.
    live: bool,
    /// Groups fetched again for messages claiming a newer revision or from a non-member (`sync_group`).
    refetches: Refetches,
    /// Sender-key failures per sender, for the retry receipt limit (`ask_to_resend`).
    asked: Asked,
}

impl Progress {
    /// A new connection: what the server queued while we were away is history, not news.
    fn connected(&mut self) {
        self.live = false;
    }

    /// The server queue is drained. True the first time ever: names need syncing then.
    fn drained(&mut self) -> bool {
        self.live = true;
        !std::mem::replace(&mut self.titles_synced, true)
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    received: Received,
    m: &Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    me: &str,
    progress: &mut Progress,
    l: &dyn EventListener,
    queues: &Queues,
    wake: &Wake,
) {
    // Kinds, counts and ids only: never message content.
    match &received {
        Received::QueueEmpty => tracing::info!("caught up with the server queue"),
        Received::Contacts => tracing::info!("contacts synced from the phone"),
        Received::DecryptionError { sender, error, .. } => {
            tracing::warn!(chat = %db.opaque_id(&direct_id(sender)), %error, "a message couldn't be decrypted")
        }
        Received::RetryReceipt { sender, .. } => {
            tracing::info!(chat = %db.opaque_id(&direct_id(sender)), "a message of ours couldn't be decrypted there")
        }
        Received::Content(c) => tracing::info!(kind = content_kind(&c.body), "received"),
    }
    let now = chrono::Utc::now().timestamp_millis();
    if let Some(job) = ask_to_resend(db, me, &mut progress.asked, &received, now).await {
        let _ = queues.sends.send(job);
    }
    match received {
        Received::QueueEmpty => {
            if progress.drained() {
                sync_titles(m, db, l).await;
            }
            l.on_event(CoreEvent::Ready);
            let _ = queues.storage.send(storage::Trigger::Connected);
        }
        Received::Contacts => sync_titles(m, db, l).await,
        Received::DecryptionError {
            sender, error, story, ..
        } => decryption_failed(db, l, sender, Some(&error), story).await,
        // their device asks us to resend or restart the session; Hush doesn't, so a reset is offered
        Received::RetryReceipt { sender, .. } => decryption_failed(db, l, sender, None, false).await,
        Received::Content(content) => {
            if let Some(check) = key_check(&content.metadata, chrono::Utc::now().timestamp_millis()) {
                let store = match check.to_pni {
                    true => m.store().pni_protocol_store(),
                    false => m.store().aci_protocol_store(),
                };
                crate::safety::notice(&store, db, l, me, vec![check.aci], check.at).await;
            }
            let unconfirmed = sync_group(m, db, l, &mut progress.refetches, wake, &content).await;
            match drop_blocked(db, &content, me, unconfirmed).await {
                Ok(true) => return,
                Ok(false) => {}
                // shown rather than dropped: losing a message is worse than showing a blocked one
                Err(e) => l.on_event(CoreEvent::Error {
                    message: format!("checking whether a sender is blocked failed: {e}"),
                }),
            }
            if let presage::libsignal_service::content::ContentBody::CallMessage(cm) = &content.body {
                let _ = queues.calls.send(crate::calls::IncomingEnvelope {
                    sender: content.metadata.sender,
                    sender_device: content.metadata.sender_device.into(),
                    sent_at_ms: call_sent_at(&content.metadata),
                    server_timestamp_ms: content.metadata.server_timestamp.timestamp_millis(),
                    message: cm.clone(),
                });
                return;
            }
            if storage::is_storage_fetch_latest(&content.body) {
                let _ = queues.storage.send(storage::Trigger::Phone);
            } else if storage::is_keys_sync(&content.body) {
                // presage stores the new master key as it receives it; a new key starts over
                let _ = queues.storage.send(storage::Trigger::Connected);
            }
            let ops = project(&content, me);
            tracing::info!(ops = ops.len(), "projected");
            let sender = content.metadata.sender.service_id_string();
            let outcome = apply_received(db, l, &ops, &sender, me, progress.live).await;
            sync_timer(m.store(), db, l, &content).await;
            if outcome.settings_changed {
                // receipts held back while the read receipts setting was unknown; queued only
                // now that the new setting is stored, so they can't go out under the old one
                let _ = queues.sends.send(Job::Receipts);
            }
            if outcome.attachments_added || outcome.requests_answered {
                let _ = queues.downloads.send(Download::Auto);
            }
        }
    }
}

/// Whether content comes from a blocked person, or belongs to a blocked group or to a group
/// the sender isn't a member of (messages, edits, typing, stories), so nothing should see it.
/// A dropped message's copy in presage's store (saved before we see it) is queued for the
/// sweep to delete. Our own devices are never blocked, and a sender whose membership a failed
/// fetch left `unconfirmed` (`sync_group`) isn't judged a non-member.
async fn drop_blocked(db: &ProjectionDb, content: &Content, me: &str, unconfirmed: bool) -> Result<bool, sqlx::Error> {
    use presage::libsignal_service::content::ContentBody;
    let sender = &content.metadata.sender;
    if sender.raw_uuid().to_string() == me {
        return Ok(false);
    }
    let group = match &content.body {
        ContentBody::DataMessage(dm) => group_chat(dm.group_v2.as_ref()),
        ContentBody::EditMessage(em) => group_chat(em.data_message.as_ref().and_then(|dm| dm.group_v2.as_ref())),
        ContentBody::TypingMessage(tm) => match &tm.group_id {
            Some(identifier) => db.group_by_identifier(identifier).await?,
            None => None,
        },
        ContentBody::StoryMessage(sm) => group_chat(sm.group.as_ref()),
        _ => None,
    };
    let kind = content_kind(&content.body);
    let blocked = db.is_blocked(&direct_id(sender)).await?
        || match &group {
            Some(g) => db.is_blocked(g).await?,
            None => false,
        };
    // shown rather than dropped: losing a message is worse than showing a non-member's
    let outsider = match &group {
        Some(g) if !blocked && !unconfirmed => outsider(db, g, sender).await?,
        _ => false,
    };
    if blocked {
        tracing::info!(kind, "dropped: blocked");
    } else if outsider {
        tracing::warn!(kind, "dropped: its sender isn't a member of the group");
    }
    let blocked = blocked || outsider;
    if blocked && matches!(content.body, ContentBody::DataMessage(_) | ContentBody::EditMessage(_)) {
        // still dropped if this fails: the copy only stays in presage's store
        let queued = match Thread::try_from(content) {
            Ok(thread) => {
                let at = content.metadata.client_timestamp.timestamp_millis();
                db.queue_presage_forget(&crate::projection::conversation_id(&thread), at)
                    .await
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = queued {
            tracing::warn!(error = %e, "a dropped message's stored copy wasn't queued for deletion");
        }
    }
    Ok(blocked)
}

/// Whether `sender` isn't among a group's members (a removed member still holding the key,
/// say), as last stored (`sync_group`): the group's latest members, as Signal's apps judge, so a
/// message delayed past its sender's removal goes too, and so does the change telling of
/// someone leaving (nothing shows for it anyway). A group never stored says nothing: its
/// members aren't known. The revision a message claims plays no part: anyone can claim one.
async fn outsider(db: &ProjectionDb, group: &str, sender: &ServiceId) -> Result<bool, sqlx::Error> {
    Ok(db.group_revision(group).await?.is_some()
        && !db.group_members(group).await?.contains(&sender.raw_uuid().to_string()))
}

/// The chat (`g:<hex>`) of a message's group context.
fn group_chat(g: Option<&presage::proto::GroupContextV2>) -> Option<String> {
    g.and_then(|g| g.master_key.as_deref()).map(hex_group)
}

/// `g:<hex>` for a master key as messages carry it.
fn hex_group(key: &[u8]) -> String {
    format!("g:{}", hex::encode(key))
}

/// Where the receive loop hands work on to.
#[derive(Clone)]
struct Queues {
    sends: mpsc::UnboundedSender<Job>,
    downloads: mpsc::UnboundedSender<Download>,
    calls: mpsc::UnboundedSender<crate::calls::IncomingEnvelope>,
    storage: mpsc::UnboundedSender<storage::Trigger>,
    /// Asks for a pass fetching chats' pictures: some became due (a contact's new profile key).
    pictures: Rc<tokio::sync::Notify>,
}

/// What applying one received content changed beyond the projection.
#[derive(Default)]
struct Outcome {
    settings_changed: bool,
    attachments_added: bool,
    requests_answered: bool,
}

/// As on Signal, a call from a chat we haven't accepted (a message request, a stranger with no
/// chat yet, or a blocked chat) doesn't ring: none of its messages reach the call engine, so no
/// connection is set up and the caller can't learn our IP. Its offer (not a blocked chat's) is
/// recorded as a missed call at `at`, when it was sent, and lists the chat from then if it isn't
/// listed yet: a stranger's first contact may be this call.
/// Nothing is answered: the caller hears no answer, as receipts to requests wait too. True if it
/// was held back, which it also is when the check fails.
async fn hold_back_unaccepted_call(
    db: &ProjectionDb,
    l: &dyn EventListener,
    sender_aci: &str,
    calls: &[crate::calls::wire::IncomingCall],
    at: i64,
) -> bool {
    let id = format!("c:{sender_aci}");
    let held = async {
        if !db.is_unaccepted(&id).await? {
            return Ok(false);
        }
        tracing::info!(chat = %db.opaque_id(&id), "a call from a chat not accepted didn't ring");
        let offer = calls
            .iter()
            .any(|c| matches!(c.message, ringrtc::core::signaling::Message::Offer(_)));
        // a blocked sender's (past a failed `drop_blocked` lookup) leaves nothing, as it should
        if offer && !db.is_blocked(&id).await? {
            db.add_chat_event(&id, at, ChatEventKind::MissedCall, sender_aci, None)
                .await?;
            db.list_chat(&id, at).await?;
            l.on_event(CoreEvent::ChatEventAdded {
                conversation_id: id.clone(),
                kind: ChatEventKind::MissedCall,
            });
            l.on_event(CoreEvent::ConversationsChanged);
        }
        Ok::<_, sqlx::Error>(true)
    };
    held.await.unwrap_or_else(|e| {
        // held back anyway: a call that rings by mistake gives our IP away
        l.on_event(CoreEvent::Error {
            message: format!("a call was held back: checking or recording it failed: {e}"),
        });
        true
    })
}

/// Applies the ops of one received content and, when `live` (not catching up), announces what
/// is worth a notification.
async fn apply_received(
    db: &ProjectionDb,
    l: &dyn EventListener,
    ops: &[Op],
    sender: &str,
    me: &str,
    live: bool,
) -> Outcome {
    let mut outcome = Outcome::default();
    for op in ops {
        match db.apply(op).await {
            Ok(applied) => {
                outcome.settings_changed |= matches!(op, Op::Settings { .. });
                outcome.attachments_added |= matches!(op, Op::AddAttachments { .. }) && !applied.is_empty();
                // a block list or request answer changed chats: an accepted one's media may come
                outcome.requests_answered |= applied.contains(&crate::projection::db::Applied::ConversationsChanged);
                let new = if live { alert(op, &applied, me) } else { None };
                applied.into_iter().for_each(|a| l.on_event(from_applied(a)));
                if let Some(e) = new {
                    l.on_event(e);
                }
            }
            Err(e) => l.on_event(CoreEvent::Error {
                message: format!(
                    "storing a message in chat {} failed: {e}",
                    db.opaque_id(&format!("c:{sender}"))
                ),
            }),
        }
    }
    outcome
}

/// The safety-number check after content from someone (`safety::notice`).
#[derive(Debug, PartialEq)]
struct KeyCheck {
    /// Whose key: an ACI's (a PNI sender has no safety number).
    aci: String,
    /// Where a change goes in the chat: just before the message, but within the last minute of
    /// our clock, as its time is the sender's to choose.
    at: i64,
    /// In our PNI's store: presage decrypts what was sent to our PNI with it, and keeps the key
    /// the message brought there.
    to_pni: bool,
}

fn key_check(metadata: &presage::libsignal_service::content::Metadata, now: i64) -> Option<KeyCheck> {
    let ServiceId::Aci(aci) = metadata.sender else {
        return None;
    };
    Some(KeyCheck {
        aci: aci.service_id_string(),
        at: metadata.client_timestamp.timestamp_millis().clamp(now - 60_000, now) - 1,
        to_pni: matches!(metadata.destination, ServiceId::Pni(_)),
    })
}

/// When a call message was sent: the sender's clock, as a message's time is, but within the minute
/// before the server had it, as that time is the sender's to choose: a bad one can't hide a missed
/// call or pin its chat on top.
fn call_sent_at(metadata: &presage::libsignal_service::content::Metadata) -> i64 {
    let server = metadata.server_timestamp.timestamp_millis().max(1);
    metadata
        .client_timestamp
        .timestamp_millis()
        .clamp((server - 60_000).max(1), server)
}

/// Signal-Android's limit on retry receipts (its remote config's `android.retryReceipt.maxCount`
/// and `.maxCountResetAge` defaults): this many to one sender, counted until `ASK_QUIET_MS` pass
/// without a failure from them.
const ASK_LIMIT: u32 = 10;
const ASK_QUIET_MS: i64 = 3 * 60 * 60 * 1000;

/// Per sender's chat: the failures counted (asked about or not, `ASK_LIMIT`) and when the last came.
#[derive(Default)]
struct Asked(std::collections::HashMap<String, (u32, i64)>);

impl Asked {
    /// Counts a failure from `chat` at `now`: true while within the limit.
    fn count(&mut self, chat: &str, now: i64) -> bool {
        let (failures, last) = self.0.entry(chat.to_owned()).or_default();
        if now - *last > ASK_QUIET_MS {
            *failures = 0;
        }
        *failures = failures.saturating_add(1);
        *last = now;
        *failures <= ASK_LIMIT
    }
}

/// The retry receipt Signal's clients send for a message that couldn't be decrypted here: it
/// asks the device that sent it to resend it (named by its time), with their sender key.
/// Signal's clients send every receipt unencrypted; presage can only send it over our 1:1
/// session (receivers take that too), which a 1:1 failure may have broken. So only the failures
/// libsignal names as a missing or wrong sender key get one (a group message, or a story, whose
/// failure the chat doesn't show); for a 1:1 failure the chat offers a session reset. None for a
/// duplicate, our own devices (Signal resets that session instead), a blocked sender (Hush's
/// rule, not Signal's) or an unreadable block list, or past the limit.
async fn ask_to_resend(db: &ProjectionDb, me: &str, asked: &mut Asked, received: &Received, now: i64) -> Option<Job> {
    use presage::libsignal_service::protocol::CiphertextMessageType;
    let Received::DecryptionError {
        sender,
        sender_device,
        timestamp,
        error,
        ..
    } = received
    else {
        return None;
    };
    let sender_key = matches!(
        error,
        SignalProtocolError::NoSenderKeyState { .. }
            | SignalProtocolError::InvalidSenderKeySession { .. }
            | SignalProtocolError::InvalidMessage(CiphertextMessageType::SenderKey, _)
    );
    let chat = direct_id(sender);
    if !sender_key || sender.raw_uuid().to_string() == me {
        return None;
    }
    match db.is_blocked(&chat).await {
        Ok(false) => {}
        Ok(true) => return None,
        Err(e) => {
            tracing::warn!(chat = %db.opaque_id(&chat), error = %e, "the block list is unreadable: not asking for a resend");
            return None;
        }
    }
    if !asked.count(&chat, now) {
        tracing::warn!(chat = %db.opaque_id(&chat), "too many messages couldn't be decrypted: not asking until 3 quiet hours pass");
        return None;
    }
    tracing::info!(chat = %db.opaque_id(&chat), "asking for a message that couldn't be decrypted again");
    Some(Job::RetryReceipt {
        to: *sender,
        message: presage::proto::DecryptionErrorMessage {
            ratchet_key: None,
            timestamp: Some(*timestamp),
            device_id: Some((*sender_device).into()),
        },
    })
}

/// A message between us and `sender` that couldn't be decrypted, here (`error`) or on their
/// device (a retry receipt): shown in their chat (not as an error banner), with a way to reset
/// the session. A duplicate is skipped: its first copy was decrypted, then the server delivered it
/// again (it never got our ack; a run killed mid-message may not have shown that one). So is
/// anything in a blocked chat.
async fn decryption_failed(
    db: &ProjectionDb,
    l: &dyn EventListener,
    sender: ServiceId,
    error: Option<&SignalProtocolError>,
    story: bool,
) {
    let conversation_id = direct_id(&sender);
    if matches!(error, Some(SignalProtocolError::DuplicatedMessage(..))) {
        tracing::info!(chat = %db.opaque_id(&conversation_id), "dropped a message delivered again");
        return;
    }
    // Signal's clients show nothing for a story they can't decrypt. One whose sender key the
    // server dropped while stories weren't delivered to us fails until the poster renews it
    // (our retry receipt asks them to, `ask_to_resend`).
    if story {
        tracing::info!(chat = %db.opaque_id(&conversation_id), "dropped a story that couldn't be decrypted");
        return;
    }
    // shown rather than dropped if the lookup fails, as messages are
    if matches!(db.is_blocked(&conversation_id).await, Ok(true)) {
        return;
    }
    let at = chrono::Utc::now().timestamp_millis();
    let author = sender.raw_uuid().to_string();
    match db
        .add_chat_event(&conversation_id, at, ChatEventKind::DecryptionFailed, &author, None)
        .await
    {
        Ok(()) => l.on_event(CoreEvent::ChatEventAdded {
            conversation_id,
            kind: ChatEventKind::DecryptionFailed,
        }),
        Err(e) => l.on_event(CoreEvent::Error {
            message: format!("recording an undecryptable message failed: {e}"),
        }),
    }
}

fn content_kind(body: &presage::libsignal_service::content::ContentBody) -> &'static str {
    use presage::libsignal_service::content::ContentBody::*;
    match body {
        NullMessage(_) => "null",
        DataMessage(_) => "data",
        SynchronizeMessage(_) => "sync",
        CallMessage(_) => "call",
        ReceiptMessage(_) => "receipt",
        TypingMessage(_) => "typing",
        DecryptionErrorMessage(_) => "decryption-error",
        StoryMessage(_) => "story",
        EditMessage(_) => "edit",
    }
}

/// Passes fetching chats' pictures: one under way, and whether another is wanted after it (chats
/// became due meanwhile).
#[derive(Default)]
struct AvatarPass {
    running: std::cell::Cell<bool>,
    again: std::cell::Cell<bool>,
}

/// Starts a pass fetching chats' pictures beside the receiving (never holding it up), one at a
/// time: asked during one, another follows it.
fn start_avatar_pass(
    pass: &Rc<AvatarPass>,
    m: &Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    me: &str,
    l: &Arc<dyn EventListener>,
) {
    if pass.running.replace(true) {
        pass.again.set(true);
        return;
    }
    let (pass, m, db, me, l) = (pass.clone(), m.clone(), db.clone(), me.to_owned(), l.clone());
    tokio::task::spawn_local(async move {
        loop {
            fetch_avatars(&m, &db, &me, l.as_ref()).await;
            if !pass.again.replace(false) {
                break;
            }
        }
        pass.running.set(false);
    });
}

/// Fetches the pictures of the listed chats not looked at in the last day (a few per pass): a
/// contact's profile avatar (with their profile key, `profile_key_of`; ours for Note to Self), a
/// group's avatar (by the path presage holds, `group_avatar`). presage caches a contact's without
/// re-checking (a new picture shows once their profile key changes) and a group's until it
/// fetches the group again (a newer revision).
/// Runs beside the receiving, never holding it up.
async fn fetch_avatars(m: &Manager<SqliteStore, Registered>, db: &ProjectionDb, me: &str, l: &dyn EventListener) {
    let now = chrono::Utc::now().timestamp_millis();
    let ids = match db.avatars_to_fetch(now, 20).await {
        Ok(ids) => ids,
        Err(e) => return tracing::warn!(error = %e, "couldn't list the chats to fetch pictures for"),
    };
    let mut m = m.clone();
    let mut changed = false;
    for id in ids {
        let fetched: Result<Option<Vec<u8>>, String> = if let Some(aci) = id.strip_prefix("c:") {
            let key = match presage::libsignal_service::prelude::Uuid::parse_str(aci) {
                Ok(uuid) if aci == me => Ok(Some((uuid, m.registration_data().profile_key()))),
                Ok(uuid) => profile_key_of(m.store(), uuid).await.map(|k| k.map(|k| (uuid, k))),
                // a phone-number-only chat: no profile to ask
                Err(_) => Ok(None),
            };
            match key {
                Ok(Some((uuid, key))) => timed_avatar(Box::pin(m.retrieve_profile_avatar_by_uuid(uuid, key))).await,
                Ok(None) => {
                    // a phone-number-only chat has no profile: only a missing key is worth a line
                    if presage::libsignal_service::prelude::Uuid::parse_str(aci).is_ok() {
                        tracing::info!(chat = %db.opaque_id(&id), "no profile key to fetch a chat's picture with");
                    }
                    Ok(None)
                }
                Err(e) => Err(e),
            }
        } else if let Some(hex_key) = id.strip_prefix("g:") {
            match hex::decode(hex_key)
                .map_err(|e| e.to_string())
                .and_then(|k| <[u8; 32]>::try_from(k).map_err(|k| format!("a group key of {} bytes", k.len())))
            {
                Ok(key) => group_avatar(&mut m, db, &id, key).await,
                Err(e) => Err(e),
            }
        } else {
            Ok(None)
        };
        let stored = match fetched {
            Ok(bytes) => db.store_avatar(&id, bytes.as_deref(), now).await,
            Err(e) => {
                // opaque ids only; tried again in a day
                tracing::warn!(chat = %db.opaque_id(&id), error = %e, "a chat's picture couldn't be fetched");
                db.set_avatar_checked(&id, now).await.map(|_| false)
            }
        };
        match stored {
            Ok(c) => changed |= c,
            Err(e) => tracing::warn!(chat = %db.opaque_id(&id), error = %e, "a chat's picture couldn't be kept"),
        }
    }
    if changed {
        l.on_event(CoreEvent::ConversationsChanged);
    }
}

/// A contact's profile key: the one presage keeps for them (from their messages, and from their
/// storage record through `storage::keep_profile_keys`), else the one on their contact, which a
/// contact sync from the phone rewrites without it.
async fn profile_key_of(
    store: &SqliteStore,
    aci: presage::libsignal_service::prelude::Uuid,
) -> Result<Option<presage::libsignal_service::prelude::ProfileKey>, String> {
    use presage::libsignal_service::prelude::ProfileKey;
    let id = Aci::from(aci).into();
    if let Some(key) = store.profile_key(&id).await.map_err(|e| e.to_string())? {
        return Ok(Some(key));
    }
    let contact = store.contact_by_id(&id).await.map_err(|e| e.to_string())?;
    Ok(contact.and_then(|c| {
        <[u8; 32]>::try_from(c.profile_key.as_slice())
            .ok()
            .map(ProfileKey::create)
    }))
}

/// A group's picture, by the path presage holds for it (a group it doesn't hold, it fetches).
/// A group we're in held without a path is fetched afresh first, which keeps its picture if it
/// has one: a history import before paths were carried seeded groups without them. That costs a
/// group without a picture one fetch a day; a failed one is tried again in a day.
async fn group_avatar(
    m: &mut Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    id: &str,
    key: [u8; 32],
) -> Result<Option<Vec<u8>>, String> {
    let held = m.store().group(key).await.map_err(|e| e.to_string())?;
    if let Some(g) = held.filter(|g| g.avatar.is_empty()) {
        let own = m.registration_data().service_ids.aci;
        let path = if path_to_learn(&g, own) {
            tokio::time::timeout(Duration::from_secs(10), m.fetch_group(&key))
                .await
                .map_err(|_| "fetching the group timed out".to_string())?
                .map_err(|e| e.to_string())?
                .avatar
        } else {
            g.avatar
        };
        if path.is_empty() {
            tracing::info!(chat = %db.opaque_id(id), "no picture path for a group");
        }
    }
    let context = presage::proto::GroupContextV2 {
        master_key: Some(key.to_vec()),
        revision: Some(0),
        ..Default::default()
    };
    timed_avatar(Box::pin(m.retrieve_group_avatar(context))).await
}

/// Whether a group held without a picture path is one we're in, whose path a fetch can learn.
fn path_to_learn(g: &presage::model::groups::Group, own: presage::libsignal_service::prelude::Uuid) -> bool {
    g.avatar.is_empty() && crate::groups::is_member(g, own)
}

/// A picture fetch, given 10 s.
async fn timed_avatar<E: std::fmt::Display>(
    fetch: impl std::future::Future<Output = Result<Option<Vec<u8>>, E>>,
) -> Result<Option<Vec<u8>>, String> {
    match tokio::time::timeout(Duration::from_secs(10), fetch).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

/// Stores a group's title, members, timer and where we (`own`) stand, as presage has
/// them, unless that revision is stored already; returns whether it was stored.
async fn store_group(
    db: &ProjectionDb,
    key: &[u8; 32],
    g: &presage::model::groups::Group,
    own: &ServiceIds,
) -> Result<bool, sqlx::Error> {
    let members: Vec<String> = g
        .members
        .iter()
        .map(|m| ServiceId::from(m.aci).raw_uuid().to_string())
        .collect();
    let timer = g.disappearing_messages_timer.as_ref().map_or(0, |t| t.duration);
    let standing = crate::groups::standing(g, own.aci, own.pni);
    db.set_group(&group_id(key), g.revision, &g.title, &members, timer, standing)
        .await
}

/// Lists the chat of a group that invites us (`own`), from now, unless the group or whoever
/// invited us is blocked; returns whether it was listed just now. Its state decides, not
/// whether this revision was stored just now, so whatever stored it first, it shows.
async fn list_invitation(
    db: &ProjectionDb,
    key: &[u8; 32],
    g: &presage::model::groups::Group,
    own: &ServiceIds,
) -> Result<bool, sqlx::Error> {
    let Some(invitation) = crate::groups::invitation(g, own.aci, own.pni) else {
        return Ok(false);
    };
    let id = group_id(key);
    if db.is_blocked(&id).await? || db.is_blocked(&direct_id(&invitation.added_by_aci.into())).await? {
        return Ok(false);
    }
    db.list_chat(&id, chrono::Utc::now().timestamp_millis()).await
}

/// Brings a group message's chat up to presage's group, so its sender is checked against
/// current members. presage refreshes the group before handing us a message sent at a newer
/// revision; if that refresh failed, or the sender isn't among its members, a group presage
/// knows is fetched once more (`refetched`), though not for a blocked sender or group: the
/// revision is whatever the sender wrote. True if the sender isn't among the members and a
/// failed fetch left that unconfirmed: their message is shown then (`drop_blocked`).
async fn sync_group(
    m: &Manager<SqliteStore, Registered>,
    db: &ProjectionDb,
    l: &dyn EventListener,
    refetches: &mut Refetches,
    wake: &Wake,
    content: &Content,
) -> bool {
    let Ok(Thread::Group(key)) = Thread::try_from(content) else {
        return false;
    };
    let sent_at = sent_revision(&content.body);
    let sender = &content.metadata.sender;
    let own = &m.registration_data().service_ids;
    let mut unconfirmed = false;
    let group = match m.store().group(key).await {
        Ok(Some(g)) => {
            let why = match refetch_key(&g, key, sent_at, sender, own) {
                Some(why) if !blocked_group_message(db, sender, &key).await => Some(why),
                _ => None,
            };
            let fetch = async {
                let mut m = m.clone();
                tokio::select! {
                    fetched = tokio::time::timeout(Duration::from_secs(10), m.fetch_group(&key)) => {
                        match fetched {
                            Ok(fetched) => fetched.map_err(|e| e.to_string()),
                            Err(_) => Err("fetching it timed out".into()),
                        }
                    }
                    // quitting: the rest of this message needs a moment too before the core ends
                    _ = async { tokio::time::sleep_until(wake.stopping().await + FINISHING).await } => {
                        Err("quitting cut fetching it short".into())
                    }
                }
            };
            let (group, unsure) = refetched(g, why, refetches, std::time::Instant::now(), fetch).await;
            unconfirmed = unsure;
            group
        }
        // presage couldn't fetch it as the message came: not ours to try again
        Ok(None) => return false,
        Err(e) => Err(e.to_string()),
    };
    let stored = match group {
        Ok(g) => match store_group(db, &key, &g, own).await {
            Ok(stored) => list_invitation(db, &key, &g, own).await.map(|listed| stored || listed),
            Err(e) => Err(e),
        }
        .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    match stored {
        Ok(true) => l.on_event(CoreEvent::ConversationsChanged),
        Ok(false) => {}
        Err(e) => l.on_event(CoreEvent::Error {
            message: format!("syncing a group failed: {e}"),
        }),
    }
    unconfirmed
}

/// Whether a group message's sender or its group is blocked; a failed check counts as blocked.
async fn blocked_group_message(db: &ProjectionDb, sender: &ServiceId, key: &[u8; 32]) -> bool {
    for id in [direct_id(sender), group_id(key)] {
        match db.is_blocked(&id).await {
            Ok(false) => {}
            Ok(true) => return true,
            Err(e) => {
                tracing::warn!(error = %e, "checking whether a group message is blocked failed");
                return true;
            }
        }
    }
    false
}

/// presage's group `g` for a message, fetched again (`fetch`) if `refetch_key` asks for it
/// (`why`) and `Refetches` allows. Also whether the sender, missing from the group, may be a
/// member all the same: a failed fetch couldn't confirm it.
async fn refetched(
    g: presage::model::groups::Group,
    why: Option<RefetchKey>,
    refetches: &mut Refetches,
    now: std::time::Instant,
    fetch: impl std::future::Future<Output = Result<presage::model::groups::Group, String>>,
) -> (Result<presage::model::groups::Group, String>, bool) {
    let Some(why) = why else { return (Ok(g), false) };
    let stranger = why.1.is_some();
    if !refetches.allow(why, now) {
        return (Ok(g), stranger && refetches.failed_last(&why));
    }
    match fetch.await {
        Ok(fresh) => (Ok(fresh), false),
        Err(e) => {
            refetches.failed(why, now);
            (Err(e), stranger)
        }
    }
}

/// Why a group message calls for fetching its group (`g`, as presage has it) again, as the
/// `Refetches` key it counts against; None if it doesn't. Its sender, not us, isn't a member
/// (added since?): that sender's in the group, or the message would be dropped unseen
/// (`outsider`). It claims a newer revision: the group's.
fn refetch_key(
    g: &presage::model::groups::Group,
    key: [u8; 32],
    sent_at: Option<u32>,
    sender: &ServiceId,
    own: &ServiceIds,
) -> Option<RefetchKey> {
    let sender = sender.raw_uuid();
    if sender != own.aci && !g.members.iter().any(|m| ServiceId::from(m.aci).raw_uuid() == sender) {
        return Some((key, Some(sender)));
    }
    sent_at.is_some_and(|r| r > g.revision).then_some((key, None))
}

/// A group, or a sender in it.
type RefetchKey = ([u8; 32], Option<presage::libsignal_service::prelude::Uuid>);

/// When each group (or a sender in it) may next be fetched again by `sync_group`, and whether
/// its last fetch failed.
#[derive(Default)]
struct Refetches(std::collections::HashMap<RefetchKey, (std::time::Instant, bool)>);

impl Refetches {
    const EVERY: Duration = Duration::from_secs(5 * 60);
    /// After a failed fetch.
    const RETRY: Duration = Duration::from_secs(30);

    /// Whether the group may be fetched again at `now` for `key`; if so, counts it as fetched.
    fn allow(&mut self, key: RefetchKey, now: std::time::Instant) -> bool {
        if self.0.get(&key).is_some_and(|(next, _)| now < *next) {
            return false;
        }
        self.0.insert(key, (now + Self::EVERY, false));
        true
    }

    /// The fetch `allow` let through failed: it may be tried again after `RETRY`.
    fn failed(&mut self, key: RefetchKey, now: std::time::Instant) {
        self.0.insert(key, (now + Self::RETRY, true));
    }

    /// Whether the last fetch for `key` failed.
    fn failed_last(&self, key: &RefetchKey) -> bool {
        self.0.get(key).is_some_and(|(_, failed)| *failed)
    }
}

/// The revision of the group a group message says it was sent at.
fn sent_revision(body: &presage::libsignal_service::content::ContentBody) -> Option<u32> {
    use presage::libsignal_service::content::ContentBody;
    let dm = match body {
        ContentBody::DataMessage(dm) => Some(dm),
        ContentBody::EditMessage(em) => em.data_message.as_ref(),
        ContentBody::SynchronizeMessage(sm) => match &sm.content {
            Some(presage::proto::sync_message::Content::Sent(sent)) => sent.message.as_ref(),
            _ => None,
        },
        _ => None,
    };
    dm.and_then(|dm| dm.group_v2.as_ref()).and_then(|g| g.revision)
}

async fn sync_titles(m: &Manager<SqliteStore, Registered>, db: &ProjectionDb, l: &dyn EventListener) {
    let mut problems = sync_contacts(m.store(), db).await;
    match m.store().groups().await {
        Ok(groups) => {
            for group in groups {
                match group {
                    Ok((key, g)) => {
                        let own = &m.registration_data().service_ids;
                        let stored = match store_group(db, &key, &g, own).await {
                            Ok(_) => list_invitation(db, &key, &g, own).await,
                            Err(e) => Err(e),
                        };
                        if let Err(e) = stored {
                            problems.push(format!("storing a group: {e}"));
                        }
                    }
                    Err(e) => problems.push(format!("reading a group: {e}")),
                }
            }
        }
        Err(e) => problems.push(format!("reading groups: {e}")),
    }
    if let Some(first) = problems.first() {
        l.on_event(CoreEvent::Error {
            message: format!(
                "{} contacts or groups couldn't be synced (first: {first})",
                problems.len()
            ),
        });
    }
    l.on_event(CoreEvent::ConversationsChanged);
}

/// The contacts presage holds (the phone's contact sync's) into their chats: names, timers and
/// numbers. Returns what went wrong.
async fn sync_contacts(store: &SqliteStore, db: &ProjectionDb) -> Vec<String> {
    use presage::libsignal_service::prelude::phonenumber::Mode;
    let mut problems: Vec<String> = vec![];
    match store.contacts().await {
        Ok(contacts) => {
            for contact in contacts {
                match contact {
                    Ok(c) => {
                        let id = direct_id(&Aci::from(c.uuid).into());
                        if !c.name.is_empty() {
                            if let Err(e) = db.upsert_conversation_title(&id, &c.name).await {
                                problems.push(format!("storing a contact name: {e}"));
                            }
                        }
                        // chats that disappeared before we knew of timers, or changed while away
                        if let Err(e) = db.set_chat_timer(&id, c.expire_timer).await {
                            problems.push(format!("storing a chat's timer: {e}"));
                        }
                        let phone = c.phone_number.map(|p| p.format().mode(Mode::E164).to_string());
                        if let Err(e) = db.set_phone(&id, phone.as_deref()).await {
                            problems.push(format!("storing a contact's number: {e}"));
                        }
                    }
                    Err(e) => problems.push(format!("reading a contact: {e}")),
                }
            }
        }
        Err(e) => problems.push(format!("reading contacts: {e}")),
    }
    problems
}

#[cfg(test)]
mod tests {
    use presage::libsignal_service::protocol::kem::{KeyPair, KeyType};

    use super::{race_link, Command, Raced};
    use crate::events::{CoreEvent, EventListener};
    use crate::projection::{Op, ProjectionDb, Settings};
    use tokio::sync::{mpsc, oneshot};

    struct Quiet;
    impl EventListener for Quiet {
        fn on_event(&self, _: CoreEvent) {}
    }

    /// A lock let go is free at once, though a copy of its descriptor lives on (see `FolderLock`).
    #[test]
    fn a_lock_let_go_is_free_while_a_copy_of_it_lives_on() {
        let dir = std::env::temp_dir().join(format!("sig-core-lock-copy-{}", std::process::id()));
        let lock = super::lock(&dir).unwrap();
        let copy = lock.0.try_clone().unwrap();
        drop(lock);
        let again = super::lock(&dir).map(drop);
        drop(copy);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(again.is_ok(), "{again:?}");
    }

    /// Only a lock another core holds is `AlreadyOpen`; a file system that can't lock says so.
    #[test]
    fn only_a_held_lock_is_already_open() {
        use crate::error::CoreError;
        use std::fs::TryLockError;
        assert!(matches!(
            super::lock_failed(TryLockError::WouldBlock),
            CoreError::AlreadyOpen
        ));
        let unsupported = || std::io::Error::from(std::io::ErrorKind::Unsupported);
        assert!(matches!(
            super::lock_failed(TryLockError::Error(unsupported())),
            CoreError::Storage { message } if message == format!("can't lock the data folder: {}", unsupported())
        ));
    }

    #[tokio::test]
    async fn a_sticker_pack_is_read_from_presage_once() {
        use presage::model::identity::OnNewIdentity;
        use presage::store::{ContentsStore, Sticker, StickerPack, StickerPackManifest};
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-sticker-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap()
            .with_files(dir.join("attachments"));
        let read = |path: &str| {
            crate::files::Kept {
                path: path.into(),
                key: db.derived_key(std::path::Path::new(path)),
            }
            .read()
            .unwrap()
        };
        let pack = |title: &str| StickerPack {
            id: vec![1; 16],
            key: vec![2; 32],
            manifest: StickerPackManifest {
                title: title.into(),
                author: "Ana".into(),
                cover: None,
                stickers: vec![Sticker {
                    id: 0,
                    emoji: Some("🦊".into()),
                    content_type: Some("image/webp".into()),
                    bytes: Some(b"fox".to_vec()),
                }],
            },
        };
        let stickers = dir.join(crate::files::STICKERS);
        store.add_sticker_pack(&pack("Foxes")).await.unwrap();

        // an image that can't be written (a file where the pack's folder goes): not kept
        let folder = stickers.join(hex::encode([1u8; 16]));
        std::fs::create_dir_all(&stickers).unwrap();
        std::fs::write(&folder, b"").unwrap();
        assert!(super::installed_packs(&store, &db, stickers.clone())
            .await
            .unwrap()
            .is_empty());
        assert!(db.sticker_packs().await.unwrap().is_empty());
        std::fs::remove_file(&folder).unwrap();

        let listed = super::installed_packs(&store, &db, stickers.clone()).await.unwrap();
        assert_eq!(listed.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["Foxes"]);
        assert_eq!(read(&listed[0].stickers[0].path), b"fox");
        assert_ne!(std::fs::read(&listed[0].stickers[0].path).unwrap(), b"fox", "encrypted");
        // listed again from what Hush kept, not from presage's copy
        store.add_sticker_pack(&pack("Renamed")).await.unwrap();
        let again = super::installed_packs(&store, &db, stickers.clone()).await.unwrap();
        assert_eq!(again, listed);
        let chosen = super::chosen_sticker(&store, &db, stickers.clone(), vec![1; 16], 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (chosen.pack_key, chosen.content_type.as_str(), chosen.info),
            (vec![2; 32], "image/webp", listed[0].stickers[0].clone())
        );
        // its images gone (a restored backup): presage's copy is read again
        std::fs::remove_file(&listed[0].stickers[0].path).unwrap();
        let reread = super::installed_packs(&store, &db, stickers.clone()).await.unwrap();
        assert_eq!(reread[0].title, "Renamed");
        assert_eq!(read(&reread[0].stickers[0].path), b"fox");
        // a pack removed on the phone is gone
        store.remove_sticker_pack(&[1; 16]).await.unwrap();
        assert!(super::installed_packs(&store, &db, stickers.clone())
            .await
            .unwrap()
            .is_empty());
        assert!(super::chosen_sticker(&store, &db, stickers, vec![1; 16], 0)
            .await
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_sticker_pack_presage_has_part_of_is_listed_and_sent_but_not_kept() {
        use presage::model::identity::OnNewIdentity;
        use presage::store::{ContentsStore, Sticker, StickerPack, StickerPackManifest};
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-sticker-part-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap()
            .with_files(dir.join("attachments"));
        let sticker = |id, bytes: Option<&[u8]>| Sticker {
            id,
            emoji: None,
            content_type: Some("image/webp".into()),
            bytes: bytes.map(<[u8]>::to_vec),
        };
        // a pack presage stored before it kept only whole ones
        store
            .add_sticker_pack(&StickerPack {
                id: vec![1; 16],
                key: vec![2; 32],
                manifest: StickerPackManifest {
                    title: "Foxes".into(),
                    author: "Ana".into(),
                    cover: None,
                    stickers: vec![sticker(0, Some(b"fox")), sticker(1, None)],
                },
            })
            .await
            .unwrap();
        let stickers = dir.join(crate::files::STICKERS);

        let listed = super::installed_packs(&store, &db, stickers.clone()).await.unwrap();
        assert_eq!(listed[0].stickers.iter().map(|s| s.id).collect::<Vec<_>>(), [0]);
        assert!(
            db.sticker_packs().await.unwrap().is_empty(),
            "not kept: read again next time"
        );
        let chosen = super::chosen_sticker(&store, &db, stickers.clone(), vec![1; 16], 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (chosen.pack_key, chosen.info),
            (vec![2; 32], listed[0].stickers[0].clone())
        );
        assert!(super::chosen_sticker(&store, &db, stickers, vec![1; 16], 1)
            .await
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn presage_connections_keep_a_small_page_cache() {
        use sqlx::ConnectOptions;
        let dir = std::env::temp_dir().join(format!("sig-core-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut conn = super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let kib: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(kib, -512);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Sink(std::sync::Mutex<Vec<CoreEvent>>);
    impl EventListener for Sink {
        fn on_event(&self, e: CoreEvent) {
            self.0.lock().unwrap().push(e);
        }
    }

    /// Only "this device is no longer linked" stops receiving for good; anything else is retried.
    #[test]
    fn an_unlinked_device_is_told_apart_from_a_network_error() {
        use presage::libsignal_service::prelude::ServiceError;
        use reqwest_websocket::HandshakeError;
        let handshake = |status: u16| {
            ServiceError::WsError(Box::new(reqwest_websocket::Error::Handshake(
                HandshakeError::UnexpectedStatusCode(http::StatusCode::from_u16(status).unwrap()),
            )))
        };
        assert!(super::is_unlinked(&ServiceError::Unauthorized));
        assert!(super::is_unlinked(&handshake(401)));
        assert!(super::is_unlinked(&handshake(403)));
        assert!(!super::is_unlinked(&handshake(500)));
        assert!(!super::is_unlinked(&handshake(429)));
        assert!(!super::is_unlinked(&ServiceError::WsClosing { reason: "gone" }));
    }

    /// "Retry now" and the network coming back cut the wait before reconnecting short.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_request_ends_the_wait_at_once() {
        let wake = super::Wake::default();
        let started = tokio::time::Instant::now();
        assert!(
            !super::pause(std::time::Duration::from_secs(30), &wake).await,
            "waited it out"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(30));
        let started = tokio::time::Instant::now();
        let (woken, ()) = tokio::join!(super::pause(std::time::Duration::from_secs(30), &wake), async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            wake.reconnect();
        });
        assert!(woken);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// A request while the loop doesn't wait for one (it is handling a message) is kept for when
    /// it next waits; one from before a connect is answered by that connect, so it is dropped
    /// there and can't cut the fresh connection short.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_request_while_busy_is_kept_until_the_next_connect() {
        let wake = super::Wake::default();
        wake.reconnect();
        let started = tokio::time::Instant::now();
        assert!(super::pause(std::time::Duration::from_secs(5), &wake).await, "kept");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        wake.reconnect();
        assert!(wake.connect());
        assert!(
            !super::pause(std::time::Duration::from_secs(5), &wake).await,
            "dropped at a connect"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(5));
    }

    /// Quitting ends a wait at once, and no connect follows, however often the loop asks.
    #[tokio::test(start_paused = true)]
    async fn quitting_ends_the_wait_and_no_connect_follows() {
        let wake = super::Wake::default();
        let started = tokio::time::Instant::now();
        wake.stop(started + super::STOPPING);
        assert!(super::pause(std::time::Duration::from_secs(30), &wake).await);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(!wake.connect());
        assert!(!wake.connect(), "still quitting");
        assert_eq!(wake.stopping().await, started + super::STOPPING);
    }

    /// Stop is answered (not just dropped with the thread), and the core thread ends, while the
    /// commands channel is still open.
    #[test]
    fn stop_is_answered_and_ends_the_core_thread() {
        let dir = std::env::temp_dir().join(format!("sig-core-stop-{}", std::process::id()));
        let h = super::spawn(
            super::lock(&dir).unwrap(),
            dir.clone(),
            "ab".repeat(32),
            std::sync::Arc::new(Sink(std::sync::Mutex::new(vec![]))),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let (done, stopped) = oneshot::channel();
        h.commands.send(Command::Stop { done }).unwrap();
        assert!(stopped.blocking_recv().is_ok(), "answered");
        h.thread.join().unwrap();
        assert!(h.commands.send(Command::Start).is_err(), "nothing listens any more");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Quitting reads what the connection has already got (the server counts it as delivered)
    /// until it is quiet, but a server still sending can't hold quitting up past the deadline.
    #[tokio::test(start_paused = true)]
    async fn quitting_drains_the_connection_by_a_deadline() {
        use futures::StreamExt;
        use std::time::Duration;
        use tokio::time::Instant;
        let started = Instant::now();
        let mut read = futures::stream::iter([1, 2, 3]).chain(futures::stream::pending());
        let mut handled = vec![];
        while let Some(n) = super::drained(&mut read, Some(started + super::STOPPING)).await {
            handled.push(n);
        }
        assert_eq!(handled, [1, 2, 3]);
        assert_eq!(started.elapsed(), super::DRAIN, "ended once quiet");

        // a message always ready: only the deadline ends the drain
        let until = Instant::now() + super::STOPPING;
        let mut ready = futures::stream::repeat(());
        let mut handled = 0;
        while handled < 1000 && super::drained(&mut ready, Some(until)).await.is_some() {
            handled += 1;
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        assert_eq!(handled, 20, "read for two seconds");
    }

    /// Each connection starts by catching up; it is live only once the server queue is drained.
    #[test]
    fn a_connection_is_live_only_after_draining_the_queue() {
        let mut p = super::Progress::default();
        p.connected();
        assert!(!p.live);
        assert!(p.drained(), "the first drain syncs names");
        assert!(p.live);
        p.connected(); // reconnect: catching up again
        assert!(!p.live);
        assert!(!p.drained(), "names are synced once");
        assert!(p.live);
    }

    /// Catching up after being offline must not set off a notification per queued message.
    #[tokio::test]
    async fn only_live_messages_are_announced() {
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let msg = |sent_at| {
            Op::InsertMessage(crate::projection::Message {
                conversation_id: "c:alice".into(),
                author: "alice".into(),
                sent_at,
                received_at: sent_at,
                ranges: vec![],
                body: Some("hi".into()),
                is_outgoing: false,
                status: crate::projection::MessageStatus::Delivered,
                edited: false,
                deleted: false,
                quote: None,
                kind: crate::projection::MessageKind::Normal,
                expires_in: 0,
                expires_at: None,
                story: None,
            })
        };
        let sink = Sink(Default::default());
        let announced = |sink: &Sink| {
            sink.0
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, CoreEvent::NewMessage { .. }))
                .count()
        };
        super::apply_received(&db, &sink, &[msg(1)], "alice", "me", false).await;
        assert_eq!(announced(&sink), 0);
        super::apply_received(&db, &sink, &[msg(2)], "alice", "me", true).await;
        assert_eq!(announced(&sink), 1);
    }

    /// An ACI's key is checked, in the store of the identity the message was sent to, and a
    /// change goes just before the message, within the last minute of our clock.
    #[test]
    fn content_is_checked_for_its_senders_key() {
        use presage::libsignal_service::content::Metadata;
        use presage::libsignal_service::protocol::{Aci, DeviceId, Pni, ServiceId};
        let (alice, our_aci, our_pni) = (
            ServiceId::from(Aci::from_uuid_bytes([2; 16])),
            ServiceId::from(Aci::from_uuid_bytes([1; 16])),
            ServiceId::from(Pni::from_uuid_bytes([1; 16])),
        );
        let metadata = |sender: ServiceId, destination: ServiceId, ms: i64| Metadata {
            sender,
            destination,
            sender_device: DeviceId::new(1).unwrap(),
            pni_verified: None,
            client_timestamp: chrono::DateTime::from_timestamp_millis(ms).unwrap(),
            server_timestamp: chrono::DateTime::from_timestamp_millis(ms).unwrap(),
            needs_receipt: false,
            unidentified_sender: false,
            was_plaintext: false,
            server_guid: None,
        };
        let now = 1_700_000_000_000;
        let check = |aci: &ServiceId, at, to_pni| {
            Some(super::KeyCheck {
                aci: aci.service_id_string(),
                at,
                to_pni,
            })
        };
        assert_eq!(
            super::key_check(&metadata(alice, our_aci, now - 5_000), now),
            check(&alice, now - 5_001, false)
        );
        assert_eq!(
            super::key_check(&metadata(alice, our_pni, now - 5_000), now),
            check(&alice, now - 5_001, true)
        );
        // a sender's clock far off (or lying) doesn't put it out of sight
        assert_eq!(
            super::key_check(&metadata(alice, our_aci, 1), now),
            check(&alice, now - 60_001, false)
        );
        assert_eq!(
            super::key_check(&metadata(alice, our_aci, now + 3_600_000), now),
            check(&alice, now - 1, false)
        );
        let pni_sender = ServiceId::from(Pni::from_uuid_bytes([2; 16]));
        assert_eq!(super::key_check(&metadata(pni_sender, our_pni, now), now), None);
    }

    /// A call's time is the sender's, kept within the minute before the server had it.
    #[test]
    fn a_calls_time_is_the_senders_within_reason() {
        use presage::libsignal_service::content::Metadata;
        use presage::libsignal_service::protocol::{Aci, DeviceId, ServiceId};
        let sent_at = |client: i64, server: i64| {
            super::call_sent_at(&Metadata {
                sender: ServiceId::from(Aci::from_uuid_bytes([2; 16])),
                destination: ServiceId::from(Aci::from_uuid_bytes([1; 16])),
                sender_device: DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: chrono::DateTime::from_timestamp_millis(client).unwrap(),
                server_timestamp: chrono::DateTime::from_timestamp_millis(server).unwrap(),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            })
        };
        let server = 1_700_000_000_000;
        assert_eq!(sent_at(server - 300, server), server - 300);
        // none, or a lie: not out of sight before the epoch, nor on top for an hour
        assert_eq!(sent_at(0, server), server - 60_000);
        assert_eq!(sent_at(-5, server), server - 60_000);
        assert_eq!(sent_at(server + 3_600_000, server), server);
        assert_eq!(sent_at(0, 0), 1, "no server time either: still listed");
    }

    /// A duplicate is dropped like Signal's clients do (no chat event, nothing to reset), and so
    /// are a story and a failure in a blocked chat; a real failure, ours or theirs, is shown.
    #[tokio::test]
    async fn only_a_real_decryption_failure_is_shown() {
        use crate::projection::ChatEventKind;
        use presage::libsignal_service::protocol::{Aci, CiphertextMessageType, ServiceId, SignalProtocolError};
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let sink = Sink(Default::default());
        let alice: ServiceId = Aci::from_uuid_bytes([1; 16]).into();
        let chat = crate::projection::ids::direct_id(&alice);
        let duplicate = SignalProtocolError::DuplicatedMessage(61, 58);
        super::decryption_failed(&db, &sink, alice, Some(&duplicate), false).await;
        assert!(db.chat_events(&chat, 0).await.unwrap().is_empty());
        assert!(sink.0.lock().unwrap().is_empty());
        let broken = SignalProtocolError::InvalidMessage(CiphertextMessageType::Whisper, "decryption failed".into());
        // a story: its sender key was dropped while stories weren't delivered to us
        let no_key = SignalProtocolError::NoSenderKeyState {
            distribution_id: presage::libsignal_service::prelude::Uuid::nil(),
        };
        super::decryption_failed(&db, &sink, alice, Some(&no_key), true).await;
        assert!(db.chat_events(&chat, 0).await.unwrap().is_empty());
        assert!(sink.0.lock().unwrap().is_empty());
        super::decryption_failed(&db, &sink, alice, Some(&broken), false).await;
        // theirs: a retry receipt
        super::decryption_failed(&db, &sink, alice, None, false).await;
        let events = db.chat_events(&chat, 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|e| e.kind == ChatEventKind::DecryptionFailed && e.author == alice.raw_uuid().to_string()));
        assert!(matches!(
            &sink.0.lock().unwrap()[..],
            [CoreEvent::ChatEventAdded { conversation_id: a, .. }, CoreEvent::ChatEventAdded { conversation_id: b, .. }]
                if *a == chat && *b == chat
        ));
        db.block(&chat).await.unwrap();
        super::decryption_failed(&db, &sink, alice, Some(&broken), false).await;
        assert_eq!(db.chat_events(&chat, 0).await.unwrap().len(), 2);
    }

    /// A message `sender`'s device 3 sent at `at` that failed to decrypt here with `error`.
    fn undecryptable(
        sender: presage::libsignal_service::protocol::ServiceId,
        error: presage::libsignal_service::protocol::SignalProtocolError,
        at: u64,
    ) -> presage::model::messages::Received {
        presage::model::messages::Received::DecryptionError {
            sender,
            sender_device: presage::libsignal_service::protocol::DeviceId::new(3).unwrap(),
            timestamp: at,
            error,
            story: false,
        }
    }

    fn no_sender_key() -> presage::libsignal_service::protocol::SignalProtocolError {
        presage::libsignal_service::protocol::SignalProtocolError::NoSenderKeyState {
            distribution_id: presage::libsignal_service::prelude::Uuid::nil(),
        }
    }

    /// Whether `job` is a retry receipt asking `to`'s device 3 to resend its message sent at `at`
    /// (no ratchet key: a sender key's failure).
    fn asks(job: &Option<crate::send::Job>, to: presage::libsignal_service::protocol::ServiceId, at: u64) -> bool {
        use presage::proto::DecryptionErrorMessage;
        matches!(job, Some(crate::send::Job::RetryReceipt {
            to: t,
            message: DecryptionErrorMessage { ratchet_key: None, timestamp: Some(ts), device_id: Some(3) },
        }) if *t == to && *ts == at)
    }

    /// A message libsignal couldn't decrypt for a missing or wrong sender key (a group message, or
    /// a story, whose failure isn't shown) asks the device that sent it to resend it, naming it
    /// by its time, as Signal's clients do; once per failure.
    #[tokio::test]
    async fn a_sender_key_failure_asks_its_device_to_resend() {
        use presage::libsignal_service::protocol::{Aci, CiphertextMessageType, ServiceId, SignalProtocolError};
        use presage::model::messages::Received;
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let me = ServiceId::from(Aci::from_uuid_bytes([9; 16])).raw_uuid().to_string();
        let alice: ServiceId = Aci::from_uuid_bytes([1; 16]).into();
        let mut asked = super::Asked::default();
        let now = 1_700_000_000_000;
        let mut story = undecryptable(alice, no_sender_key(), 1_699_999_999_001);
        if let Received::DecryptionError { story, .. } = &mut story {
            *story = true;
        }
        let job = super::ask_to_resend(&db, &me, &mut asked, &story, now).await;
        assert!(asks(&job, alice, 1_699_999_999_001));
        let stale = SignalProtocolError::InvalidSenderKeySession {
            distribution_id: presage::libsignal_service::prelude::Uuid::nil(),
        };
        let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, stale, 2), now).await;
        assert!(asks(&job, alice, 2));
        let bad = SignalProtocolError::InvalidMessage(CiphertextMessageType::SenderKey, "decryption failed".into());
        let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, bad, 3), now).await;
        assert!(asks(&job, alice, 3));
    }

    /// No retry receipt for a 1:1 message (its session may be what's broken, and presage can't
    /// send one unencrypted), a message delivered again, our own devices, anything but a
    /// decryption error, a blocked sender, or when the block list can't be read.
    #[tokio::test]
    async fn no_retry_receipt_where_none_should_go() {
        use presage::libsignal_service::protocol::{Aci, CiphertextMessageType, ServiceId, SignalProtocolError};
        use presage::model::messages::Received;
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let own: ServiceId = Aci::from_uuid_bytes([9; 16]).into();
        let me = own.raw_uuid().to_string();
        let alice: ServiceId = Aci::from_uuid_bytes([1; 16]).into();
        let mut asked = super::Asked::default();
        let now = 1_700_000_000_000;
        let whisper = SignalProtocolError::InvalidMessage(CiphertextMessageType::Whisper, "decryption failed".into());
        for received in [
            undecryptable(alice, whisper, 1),
            undecryptable(alice, SignalProtocolError::DuplicatedMessage(61, 58), 1),
            undecryptable(own, no_sender_key(), 1),
            Received::QueueEmpty,
        ] {
            assert!(super::ask_to_resend(&db, &me, &mut asked, &received, now)
                .await
                .is_none());
        }
        let chat = crate::projection::ids::direct_id(&alice);
        let author = alice.raw_uuid().to_string();
        db.add_chat_event(
            &chat,
            1,
            crate::projection::ChatEventKind::DecryptionFailed,
            &author,
            None,
        )
        .await
        .unwrap();
        db.block(&chat).await.unwrap();
        let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, no_sender_key(), 1), now).await;
        assert!(job.is_none());
        let unreadable = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        unreadable.close().await;
        let job = super::ask_to_resend(
            &unreadable,
            &me,
            &mut asked,
            &undecryptable(alice, no_sender_key(), 1),
            now,
        )
        .await;
        assert!(job.is_none(), "an unreadable block list asks nothing");
    }

    /// As on Signal-Android, a sender is asked at most 10 times until 3 hours pass without a
    /// failure from them, so a key that stays broken can't make us flood them.
    #[tokio::test]
    async fn retry_receipts_to_a_sender_are_limited() {
        use presage::libsignal_service::protocol::{Aci, CiphertextMessageType, ServiceId, SignalProtocolError};
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let me = ServiceId::from(Aci::from_uuid_bytes([9; 16])).raw_uuid().to_string();
        let alice: ServiceId = Aci::from_uuid_bytes([1; 16]).into();
        let bob: ServiceId = Aci::from_uuid_bytes([2; 16]).into();
        let mut asked = super::Asked::default();
        let hour = 60 * 60 * 1000;
        let mut now = 1_700_000_000_000;
        // failures that ask nothing don't count
        for at in 1..=12 {
            let whisper =
                SignalProtocolError::InvalidMessage(CiphertextMessageType::Whisper, "decryption failed".into());
            let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, whisper, at), now).await;
            assert!(job.is_none());
        }
        for at in 1..=10 {
            now += 1000;
            let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, no_sender_key(), at), now).await;
            assert!(asks(&job, alice, at), "failure {at} asks");
        }
        // failures keep coming under 3 hours apart: still none, as each starts the 3 hours again
        for at in 11..=13 {
            now += 2 * hour;
            let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, no_sender_key(), at), now).await;
            assert!(job.is_none(), "failure {at} is over the limit");
        }
        // someone else is still asked
        let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(bob, no_sender_key(), 20), now).await;
        assert!(asks(&job, bob, 20));
        // 3 hours without a failure from alice start the count over
        now += 3 * hour + 1;
        let job = super::ask_to_resend(&db, &me, &mut asked, &undecryptable(alice, no_sender_key(), 21), now).await;
        assert!(asks(&job, alice, 21));
    }

    async fn phone_state_known(db: &ProjectionDb) {
        db.set_storage_state(&crate::projection::StorageState {
            version: 3,
            ..Default::default()
        })
        .await
        .unwrap();
    }

    /// A call from a message request, or a stranger's first contact, doesn't ring: nothing of it
    /// reaches the call engine (so no connection gives our IP away), and its offer shows as a
    /// missed call in the request, which is listed for it.
    #[tokio::test]
    async fn a_call_from_a_message_request_is_held_back_as_missed() {
        use crate::calls::wire::IncomingCall;
        use crate::projection::ChatEventKind;
        use ringrtc::common::{CallId, CallMediaType};
        use ringrtc::core::signaling::{Hangup, Ice, Message, Offer};
        const STRANGER: &str = "22222222-2222-2222-2222-222222222222";
        const BOB: &str = "33333333-3333-3333-3333-333333333333";
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        phone_state_known(&db).await;
        db.set_phone_contact(&format!("c:{BOB}"), true).await.unwrap();
        let sink = Sink(Default::default());
        let call = |message| IncomingCall {
            call_id: CallId::new(7),
            message,
        };
        let offer = || call(Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap()));
        let ice = || call(Message::Ice(Ice { candidates: vec![] }));
        let held = |sender: &'static str, calls: Vec<IncomingCall>| {
            let (db, sink) = (&db, &sink);
            async move { super::hold_back_unaccepted_call(db, sink, sender, &calls, 1_000).await }
        };
        let chat = format!("c:{STRANGER}");
        let missed = || {
            let (db, chat) = (&db, &chat);
            async move {
                db.chat_events(chat, 0)
                    .await
                    .unwrap()
                    .iter()
                    .filter(|e| e.kind == ChatEventKind::MissedCall && e.author == STRANGER)
                    .count()
            }
        };
        assert!(held(STRANGER, vec![offer(), ice()]).await);
        assert_eq!(missed().await, 1);
        let listed = db.conversations().await.unwrap();
        assert!(
            listed.iter().any(|c| c.id == chat && c.message_request),
            "the call alone makes the request"
        );
        assert!(sink.0.lock().unwrap().contains(&CoreEvent::ChatEventAdded {
            conversation_id: chat.clone(),
            kind: ChatEventKind::MissedCall,
        }));
        assert!(held(STRANGER, vec![ice()]).await, "its ICE stays out too");
        assert!(
            held(STRANGER, vec![call(Message::Hangup(Hangup::Normal))]).await,
            "and its hangup"
        );
        assert_eq!(missed().await, 1, "one missed call per offer");
        assert!(!held(BOB, vec![offer()]).await, "an accepted chat's call rings");
        assert!(db.chat_events(&format!("c:{BOB}"), 0).await.unwrap().is_empty());
        db.block(&format!("c:{BOB}")).await.unwrap();
        assert!(held(BOB, vec![offer()]).await, "nor does a blocked one's");
        assert!(
            db.chat_events(&format!("c:{BOB}"), 0).await.unwrap().is_empty(),
            "a blocked sender leaves nothing"
        );
    }

    /// A held-back call that reached us late is missed when it was made, and its request is
    /// listed then: below a chat that was active since, not on top as if it were new.
    #[tokio::test]
    async fn a_held_back_call_is_missed_when_it_was_made() {
        use crate::calls::wire::IncomingCall;
        use crate::projection::ChatEventKind;
        use ringrtc::common::{CallId, CallMediaType};
        use ringrtc::core::signaling::{Message, Offer};
        const STRANGER: &str = "22222222-2222-2222-2222-222222222222";
        let bob = "c:33333333-3333-3333-3333-333333333333";
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        phone_state_known(&db).await;
        let now = chrono::Utc::now().timestamp_millis();
        db.set_phone_contact(bob, true).await.unwrap();
        db.list_chat(bob, now - 3_600_000).await.unwrap();
        let offered = now - 86_400_000;
        let offer = IncomingCall {
            call_id: CallId::new(7),
            message: Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap()),
        };
        let sink = Sink(Default::default());
        assert!(super::hold_back_unaccepted_call(&db, &sink, STRANGER, &[offer], offered).await);
        let chat = format!("c:{STRANGER}");
        let events = db.chat_events(&chat, 0).await.unwrap();
        assert_eq!(
            events.iter().map(|e| (e.kind, e.at)).collect::<Vec<_>>(),
            [(ChatEventKind::MissedCall, offered)]
        );
        let listed: Vec<_> = db
            .conversations()
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.last_message_at))
            .collect();
        assert_eq!(listed, [(bob.to_owned(), now - 3_600_000), (chat, offered)]);
    }

    /// Others' group calls send us media keys whenever our phone is in one: those alone don't
    /// start the engine; a ring does. Our ring answers can't be sent to ourselves yet.
    #[test]
    fn media_keys_alone_dont_start_the_engine_and_our_answers_stay() {
        use presage::libsignal_service::prelude::ProtobufMessage as _;
        use ringrtc::protobuf::signaling::{call_message::RingIntention, CallMessage};
        let keys = CallMessage {
            group_call_message: Some(Default::default()),
            ..Default::default()
        };
        let ring = CallMessage {
            ring_intention: Some(RingIntention::default()),
            ..Default::default()
        };
        assert!(super::only_media_keys(&keys.encode_to_vec()));
        assert!(!super::only_media_keys(&ring.encode_to_vec()));
        assert!(
            !super::only_media_keys(&[0xff, 0xff]),
            "junk goes to RingRTC, which says so"
        );
    }

    /// A group's call rings here as on Signal's apps: from a member, in a group we're in that
    /// isn't blocked or a request.
    #[tokio::test]
    async fn a_group_call_rings_only_where_signals_apps_ring() {
        use crate::projection::db::GroupStanding;
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        phone_state_known(&db).await;
        let (me, ana, eve) = ("me", "ana", "eve");
        let family = format!("g:{}", "07".repeat(32));
        let members = [me.to_owned(), ana.to_owned()];
        db.set_group(&family, 1, "Family", &members, 0, GroupStanding::Other)
            .await
            .unwrap();
        db.set_phone_contact(&family, true).await.unwrap();
        let rings = |sender: &'static str, own: Option<&'static str>| {
            let (db, family) = (db.clone(), family.clone());
            async move { super::group_ring_allowed(&db, &family, sender, own).await }
        };
        assert!(rings(ana, Some(me)).await);
        assert!(!rings(eve, Some(me)).await, "the ringer isn't in it");
        assert!(!rings(ana, Some("someone else")).await, "we aren't in it");
        assert!(!rings(ana, None).await, "not linked");
        db.block(&family).await.unwrap();
        assert!(!rings(ana, Some(me)).await, "blocked");
    }

    #[test]
    fn a_rings_end_says_whether_the_caller_gave_up_or_a_device_took_it() {
        use crate::calls::GroupRingState;
        use ringrtc::core::group_call::RingUpdate;
        assert_eq!(super::group_ring_state(RingUpdate::Requested), GroupRingState::Ringing);
        assert_eq!(
            super::group_ring_state(RingUpdate::CancelledByRinger),
            GroupRingState::Missed
        );
        assert_eq!(
            super::group_ring_state(RingUpdate::ExpiredRequest),
            GroupRingState::Missed
        );
        for taken in [
            RingUpdate::AcceptedOnAnotherDevice,
            RingUpdate::DeclinedOnAnotherDevice,
            RingUpdate::BusyLocally,
            RingUpdate::BusyOnAnotherDevice,
        ] {
            assert_eq!(super::group_ring_state(taken), GroupRingState::Stopped);
        }
    }

    /// RingRTC's group-call messages become call jobs: to the group's own chat (found by its
    /// identifier), or to each member named; none for a group not here.
    #[tokio::test]
    async fn group_call_messages_are_sent_to_the_group_or_its_members() {
        use crate::calls::actor::{CallOutput, OpaqueTo};
        use presage::model::identity::OnNewIdentity;
        use presage_store_sqlite::SqliteStore;
        use std::{cell::RefCell, rc::Rc, sync::Arc};
        const BOB: &str = "33333333-3333-3333-3333-333333333333";
        let dir = std::env::temp_dir().join(format!("sig-core-call-opaque-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let family = format!("g:{}", "07".repeat(32));
        db.upsert_conversation_title(&family, "Family").await.unwrap();
        let identifier = crate::projection::ids::group_identifier(&family).unwrap();
        let (send_tx, mut send_rx) = mpsc::unbounded_channel();
        let (call_out_tx, call_out_rx) = mpsc::unbounded_channel();
        let (_incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let sent = tokio::task::LocalSet::new()
            .run_until(async {
                let _commands = super::spawn_call_router(
                    Rc::new(RefCell::new(None)),
                    store,
                    db.clone(),
                    Arc::new(Sink(Default::default())),
                    send_tx,
                    call_out_tx.clone(),
                    call_out_rx,
                    incoming_rx,
                    mpsc::unbounded_channel::<Command>().0.downgrade(),
                );
                for to in [
                    OpaqueTo::Group(identifier),
                    OpaqueTo::Group(vec![1; 32]),
                    OpaqueTo::Members(vec![BOB.into()]),
                ] {
                    let data = vec![7];
                    call_out_tx
                        .send(CallOutput::SendOpaque { to, data, urgent: true })
                        .unwrap();
                }
                let mut sent = vec![];
                while sent.len() < 2 {
                    let job = tokio::time::timeout(std::time::Duration::from_secs(5), send_rx.recv());
                    match job.await.expect("a call job in 5s") {
                        Some(crate::send::Job::Call {
                            conversation_id, body, ..
                        }) => sent.push((conversation_id, body)),
                        _ => panic!("not a call job"),
                    }
                }
                sent
            })
            .await;
        let chats: Vec<_> = sent.iter().map(|(chat, _)| chat.clone()).collect();
        assert_eq!(chats, [family, format!("c:{BOB}")], "the group not here sent nothing");
        match &*sent[0].1 {
            presage::libsignal_service::content::ContentBody::CallMessage(m) => {
                assert_eq!(m.opaque.as_ref().and_then(|o| o.data.clone()), Some(vec![7]))
            }
            other => panic!("not a call message: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group call's era goes to the group as a data message (as Signal's apps say "a call
    /// started"), and shows in its chat as ours; RingRTC's asks for the group's token or members
    /// reach the core's own loop.
    #[tokio::test]
    async fn a_group_calls_update_and_needs_go_where_they_belong() {
        use crate::calls::actor::{CallOutput, GroupNeed};
        use presage::model::identity::OnNewIdentity;
        use presage_store_sqlite::SqliteStore;
        use std::{cell::RefCell, rc::Rc, sync::Arc};
        let dir = std::env::temp_dir().join(format!("sig-core-call-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let family = format!("g:{}", "07".repeat(32));
        const ME: &str = "11111111-1111-1111-1111-111111111111";
        // linked as ME (what the router reads of it)
        let registration = serde_json::json!({
            "signal_servers": "Production",
            "device_name": null,
            "phone_number": presage::libsignal_service::prelude::phonenumber::parse(None, "+40700000000").unwrap(),
            "uuid": ME,
            "pni": "44444444-4444-4444-4444-444444444444",
            "password": "",
            "device_id": 2,
            "registration_id": 1,
            "profile_key": "A".repeat(43) + "=",
        });
        // from text: the profile key's is read borrowed
        let registration: presage::manager::RegistrationData = serde_json::from_str(&registration.to_string()).unwrap();
        let (send_tx, mut send_rx) = mpsc::unbounded_channel();
        let (call_out_tx, call_out_rx) = mpsc::unbounded_channel();
        let (_incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let (core_tx, mut core_rx) = mpsc::unbounded_channel::<Command>();
        let (job, asked) = tokio::task::LocalSet::new()
            .run_until(async {
                let _commands = super::spawn_call_router(
                    Rc::new(RefCell::new(Some(registration))),
                    store,
                    db.clone(),
                    Arc::new(Sink(Default::default())),
                    send_tx,
                    call_out_tx.clone(),
                    call_out_rx,
                    incoming_rx,
                    core_tx.downgrade(),
                );
                let era_id = "e1".to_owned();
                let conversation_id = family.clone();
                call_out_tx
                    .send(CallOutput::GroupCallUpdate {
                        conversation_id,
                        era_id,
                    })
                    .unwrap();
                let need = GroupNeed::Members;
                let (client_id, conversation_id) = (7, family.clone());
                call_out_tx
                    .send(CallOutput::GroupNeeds {
                        client_id,
                        conversation_id,
                        need,
                    })
                    .unwrap();
                let within = std::time::Duration::from_secs(5);
                let job = tokio::time::timeout(within, send_rx.recv()).await.expect("a job in 5s");
                let asked = tokio::time::timeout(within, core_rx.recv()).await.expect("asked in 5s");
                (job, asked)
            })
            .await;
        match job {
            Some(crate::send::Job::Call {
                conversation_id,
                body,
                quiet,
                ..
            }) => {
                assert_eq!((conversation_id, quiet), (family.clone(), true));
                match *body {
                    presage::libsignal_service::content::ContentBody::DataMessage(m) => {
                        let era = m.group_call_update.and_then(|u| u.era_id);
                        assert_eq!(era.as_deref(), Some("e1"));
                        assert!(m.group_v2.is_some(), "in the group");
                    }
                    other => panic!("not a data message: {other:?}"),
                }
            }
            _ => panic!("not a call job"),
        }
        // and the chat shows it as ours, a call started here being ours
        let events = db.chat_events(&family, 0).await.unwrap();
        let call = i64::from(ringrtc::core::group_call::RingId::from_era_id("e1"));
        assert_eq!(
            events
                .iter()
                .map(|e| (e.kind, e.author.as_str(), e.value))
                .collect::<Vec<_>>(),
            [(crate::projection::ChatEventKind::GroupCall, ME, Some(call))]
        );
        assert!(matches!(
            asked,
            Some(Command::GroupCallNeeds {
                client_id: 7,
                need: GroupNeed::Members,
                ..
            })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The call router records a held-back offer, and the engine's call events, at the times they
    /// carry.
    #[tokio::test]
    async fn the_call_router_records_calls_at_their_time() {
        use crate::calls::actor::CallOutput;
        use crate::projection::ChatEventKind;
        use presage::libsignal_service::prelude::Uuid;
        use presage::libsignal_service::protocol::{Aci, ServiceId};
        use presage::model::identity::OnNewIdentity;
        use presage_store_sqlite::SqliteStore;
        use ringrtc::common::{CallId, CallMediaType};
        use ringrtc::core::signaling::{Message, Offer};
        use std::{cell::RefCell, rc::Rc, sync::Arc};
        const STRANGER: &str = "22222222-2222-2222-2222-222222222222";
        const BOB: &str = "33333333-3333-3333-3333-333333333333";
        let dir = std::env::temp_dir().join(format!("sig-core-call-router-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        phone_state_known(&db).await;
        db.set_phone_contact(&format!("c:{BOB}"), true).await.unwrap();
        let (send_tx, _send_rx) = mpsc::unbounded_channel();
        let (call_out_tx, call_out_rx) = mpsc::unbounded_channel();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let times = |id: &'static str| {
            let db = &db;
            async move {
                let events = db.chat_events(&format!("c:{id}"), 0).await.unwrap();
                events.iter().map(|e| (e.kind, e.at)).collect::<Vec<_>>()
            }
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                let _commands = super::spawn_call_router(
                    Rc::new(RefCell::new(None)),
                    store,
                    db.clone(),
                    Arc::new(Sink(Default::default())),
                    send_tx,
                    call_out_tx.clone(),
                    call_out_rx,
                    incoming_rx,
                    mpsc::unbounded_channel::<Command>().0.downgrade(),
                );
                let offer = Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap());
                incoming_tx
                    .send(crate::calls::IncomingEnvelope {
                        sender: ServiceId::from(Aci::from(Uuid::parse_str(STRANGER).unwrap())),
                        sender_device: 1,
                        sent_at_ms: 1_000,
                        server_timestamp_ms: 1_000,
                        message: crate::calls::wire::to_proto(CallId::new(7), None, &offer),
                    })
                    .unwrap();
                call_out_tx
                    .send(CallOutput::ChatEvent {
                        peer_aci: BOB.into(),
                        kind: ChatEventKind::MissedCall,
                        value: None,
                        at: 2_000,
                    })
                    .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while times(STRANGER).await.is_empty() || times(BOB).await.is_empty() {
                    assert!(std::time::Instant::now() < deadline, "nothing recorded in 5s");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
        assert_eq!(times(STRANGER).await, [(ChatEventKind::MissedCall, 1_000)]);
        assert_eq!(times(BOB).await, [(ChatEventKind::MissedCall, 2_000)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A call that can't be checked is held back too (ringing by mistake gives our IP away), and
    /// says why once.
    #[tokio::test]
    async fn a_call_that_cant_be_checked_doesnt_ring() {
        use crate::calls::wire::IncomingCall;
        use ringrtc::common::{CallId, CallMediaType};
        use ringrtc::core::signaling::{Message, Offer};
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        db.close().await;
        let sink = Sink(Default::default());
        let offer = IncomingCall {
            call_id: CallId::new(7),
            message: Message::Offer(Offer::new(CallMediaType::Audio, vec![]).unwrap()),
        };
        assert!(
            super::hold_back_unaccepted_call(&db, &sink, "22222222-2222-2222-2222-222222222222", &[offer], 1_000).await
        );
        let events = sink.0.lock().unwrap();
        assert!(matches!(&events[..], [CoreEvent::Error { .. }]), "{events:?}");
    }

    /// The phone accepting a request, or unblocking a chat in its block list, lets the chat's
    /// held-back media download.
    #[tokio::test]
    async fn a_request_accepted_on_the_phone_lets_its_media_download() {
        use crate::projection::{MessageKey, NewAttachment, RequestResponse, RequestThread};
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        phone_state_known(&db).await;
        let from = |author: &str| crate::projection::Message {
            conversation_id: format!("c:{author}"),
            author: author.into(),
            sent_at: 1,
            received_at: 1,
            ranges: vec![],
            body: None,
            is_outgoing: false,
            status: crate::projection::MessageStatus::Delivered,
            edited: false,
            deleted: false,
            quote: None,
            kind: crate::projection::MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        };
        let image = |author: &str| Op::AddAttachments {
            message: MessageKey {
                author: author.into(),
                sent_at: 1,
            },
            attachments: vec![NewAttachment {
                pointer: vec![1],
                content_type: "image/jpeg".into(),
                file_name: None,
                size: 3,
                width: None,
                height: None,
                is_voice_note: false,
            }],
            preview: None,
        };
        for who in ["alice", "bob"] {
            db.insert_message(&from(who)).await.unwrap();
            db.apply(&image(who)).await.unwrap();
        }
        db.block("c:bob").await.unwrap();
        db.clear_dirty(&db.dirty_chats().await.unwrap()).await.unwrap(); // the phone has the block
        assert!(db.auto_downloads().await.unwrap().is_empty());
        let accept = Op::RequestResponse {
            thread: RequestThread::Aci("alice".into()),
            response: RequestResponse::Accept,
        };
        let answered = |op: Op| {
            let db = &db;
            async move {
                super::apply_received(db, &Quiet, &[op], "me", "me", true)
                    .await
                    .requests_answered
            }
        };
        assert!(answered(accept.clone()).await);
        let key = MessageKey {
            author: "alice".into(),
            sent_at: 1,
        };
        let alice = db.attachments(&key).await.unwrap()[0].id;
        assert_eq!(db.auto_downloads().await.unwrap(), [alice]);
        assert!(!answered(accept).await, "already accepted: nothing new to fetch");
        let unblock = Op::BlockedList {
            acis: vec![],
            groups: vec![],
        };
        assert!(answered(unblock).await, "bob is off the phone's block list");
        assert_eq!(db.auto_downloads().await.unwrap().len(), 2);
    }

    /// The receipts flush is queued after this returns, so the new setting must already be stored.
    #[tokio::test]
    async fn a_settings_change_is_stored_before_it_is_reported() {
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let off = Op::Settings {
            read_receipts: Some(false),
            typing_indicators: None,
            link_previews: None,
        };
        assert!(
            super::apply_received(&db, &Quiet, &[off], "me", "me", true)
                .await
                .settings_changed
        );
        assert_eq!(db.settings().await.unwrap().read_receipts, Some(false));
        let typing = Op::Typing {
            conversation_id: "c:a".into(),
            who: "a".into(),
            started: true,
        };
        assert!(
            !super::apply_received(&db, &Quiet, &[typing], "a", "me", true)
                .await
                .settings_changed
        );
        assert_eq!(
            db.settings().await.unwrap(),
            Settings {
                read_receipts: Some(false),
                typing_indicators: None,
                link_previews: None,
            }
        );
    }

    /// Linking generates Kyber keys on the core thread (on top of presage's linking future); the
    /// default 2 MB stack overflowed there in debug builds.
    #[test]
    fn core_thread_has_room_for_kyber_key_generation() {
        let generated = super::core_thread()
            .spawn(|| {
                let mut rng = rand::rng();
                KeyPair::generate(KeyType::Kyber1024, &mut rng)
                    .public_key
                    .serialize()
                    .len()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(generated > 1000);
    }

    /// presage keeps its own copy of every message (and edit): an expired one goes from there too,
    /// and one that fails to go there is retried rather than forgotten.
    #[tokio::test]
    async fn an_expired_message_leaves_presages_store_too() {
        use presage::libsignal_service::content::{Content, ContentBody, Metadata};
        use presage::libsignal_service::protocol::{Aci, DeviceId, ServiceId};
        use presage::model::identity::OnNewIdentity;
        use presage::proto::DataMessage;
        use presage::store::{ContentsStore, Thread};
        use presage_store_sqlite::SqliteStore;

        const ALICE: &str = "22222222-2222-2222-2222-222222222222";
        let dir = std::env::temp_dir().join(format!("sig-core-expire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = "00".repeat(32);
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &key).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let alice = ServiceId::from(Aci::from(
            presage::libsignal_service::prelude::Uuid::parse_str(ALICE).unwrap(),
        ));
        let thread = Thread::Contact(alice);
        let at = |ms: u64| Content {
            metadata: Metadata {
                sender: alice,
                destination: alice,
                sender_device: DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: chrono::DateTime::from_timestamp_millis(ms as i64).unwrap(),
                server_timestamp: chrono::DateTime::from_timestamp_millis(ms as i64).unwrap(),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body: ContentBody::DataMessage(DataMessage {
                timestamp: Some(ms),
                ..Default::default()
            }),
        };
        for ms in [100, 200] {
            store.save_message(&thread, at(ms)).await.unwrap();
        }
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let expired = |conversation_id: String, sent_at| crate::projection::Message {
            conversation_id,
            author: ALICE.into(),
            sent_at,
            received_at: sent_at,
            ranges: vec![],
            body: Some("x".into()),
            is_outgoing: false,
            status: crate::projection::MessageStatus::Read,
            edited: false,
            deleted: false,
            quote: None,
            kind: crate::projection::MessageKind::Normal,
            expires_in: 1,
            expires_at: Some(1),
            story: None,
        };
        db.insert_message(&expired(format!("c:{ALICE}"), 100)).await.unwrap();
        // a copy presage can't be asked to delete (a bad id) stays queued and fails the sweep
        db.insert_message(&expired("c:not-a-uuid".into(), 5)).await.unwrap();
        assert!(super::sweep(&mut store, &db, &Quiet).await.is_err());
        assert!(store.message(&thread, 100).await.unwrap().is_none());
        assert!(store.message(&thread, 200).await.unwrap().is_some(), "others stay");
        let left = vec![("c:not-a-uuid".to_string(), 5)];
        assert_eq!(
            db.presage_forget_queue().await.unwrap(),
            left,
            "kept, for the next sweep"
        );
        assert!(super::sweep(&mut store, &db, &Quiet).await.is_err(), "retried");
        assert_eq!(db.presage_forget_queue().await.unwrap(), left);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn content_from(
        sender: &str,
        ms: u64,
        body: presage::libsignal_service::content::ContentBody,
    ) -> presage::libsignal_service::content::Content {
        use presage::libsignal_service::content::{Content, Metadata};
        use presage::libsignal_service::protocol::{Aci, DeviceId, ServiceId};
        let sid = ServiceId::from(Aci::from(
            presage::libsignal_service::prelude::Uuid::parse_str(sender).unwrap(),
        ));
        let at = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap();
        Content {
            metadata: Metadata {
                sender: sid,
                destination: sid,
                sender_device: DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: at,
                server_timestamp: at,
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body,
        }
    }

    /// Whatever a blocked person sends, and what anyone sends in a blocked group, is dropped
    /// before it reaches the chat, the call UI or a notification; presage's copy is queued to go.
    #[tokio::test]
    async fn what_blocked_senders_and_groups_send_is_dropped() {
        use crate::projection::ProjectionDb;
        use presage::libsignal_service::content::ContentBody;
        use presage::proto::{typing_message, CallMessage, DataMessage, GroupContextV2, SyncMessage, TypingMessage};
        const ME: &str = "11111111-1111-1111-1111-111111111111";
        const ALICE: &str = "22222222-2222-2222-2222-222222222222";
        const BOB: &str = "33333333-3333-3333-3333-333333333333";
        let key = [7u8; 32];
        let group = crate::projection::ids::group_id(&key);
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        let text = |ms: u64, group: Option<Vec<u8>>| {
            ContentBody::DataMessage(DataMessage {
                body: Some("x".into()),
                timestamp: Some(ms),
                group_v2: group.map(|k| GroupContextV2 {
                    master_key: Some(k),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let typing = |group_id: Option<Vec<u8>>| {
            ContentBody::TypingMessage(TypingMessage {
                timestamp: Some(1),
                action: Some(typing_message::Action::Started as i32),
                group_id,
            })
        };
        for id in [format!("c:{ALICE}"), group.clone()] {
            db.set_phone_contact(&id, false).await.unwrap(); // makes the chat's row
            db.block(&id).await.unwrap();
        }
        let dropped = |c| {
            let db = &db;
            async move { super::drop_blocked(db, &c, ME, false).await.unwrap() }
        };
        assert!(dropped(content_from(ALICE, 100, text(100, None))).await);
        assert!(dropped(content_from(ALICE, 2, typing(None))).await);
        assert!(dropped(content_from(ALICE, 3, ContentBody::CallMessage(CallMessage::default()))).await);
        assert!(dropped(content_from(BOB, 200, text(200, Some(key.to_vec())))).await);
        let edit = |ms: u64, group: Option<Vec<u8>>| match text(ms, group) {
            ContentBody::DataMessage(dm) => ContentBody::EditMessage(presage::proto::EditMessage {
                target_sent_timestamp: Some(1),
                data_message: Some(dm),
            }),
            _ => unreachable!(),
        };
        assert!(dropped(content_from(ALICE, 101, edit(101, None))).await);
        assert!(dropped(content_from(BOB, 201, edit(201, Some(key.to_vec())))).await);
        let identifier = crate::projection::ids::group_identifier(&group);
        assert!(dropped(content_from(BOB, 4, typing(identifier))).await);
        // a story posted in a blocked group
        let story = ContentBody::StoryMessage(presage::proto::StoryMessage {
            group: Some(GroupContextV2 {
                master_key: Some(key.to_vec()),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(dropped(content_from(BOB, 6, story)).await);
        assert!(
            !dropped(content_from(BOB, 300, text(300, None))).await,
            "bob alone isn't blocked"
        );
        assert!(
            !dropped(content_from(
                ME,
                5,
                ContentBody::SynchronizeMessage(SyncMessage::default())
            ))
            .await,
            "our own devices are never blocked"
        );
        let mut queued = db.presage_forget_queue().await.unwrap();
        queued.sort();
        assert_eq!(
            queued,
            vec![
                (format!("c:{ALICE}"), 100),
                (format!("c:{ALICE}"), 101),
                (group.clone(), 200),
                (group, 201)
            ],
            "presage's copies of the dropped messages go too"
        );
    }

    /// In a group whose members are known, whatever someone outside it sends (a removed member,
    /// or anyone else holding the key) is dropped like a blocked sender's; members and our own
    /// devices get through, and a group whose members aren't known drops nothing.
    #[tokio::test]
    async fn what_non_members_send_in_a_group_is_dropped() {
        use crate::projection::ProjectionDb;
        use presage::libsignal_service::content::ContentBody;
        use presage::proto::{typing_message, DataMessage, GroupContextV2, TypingMessage};
        const ME: &str = "11111111-1111-1111-1111-111111111111";
        const ALICE: &str = "22222222-2222-2222-2222-222222222222";
        const MALLORY: &str = "44444444-4444-4444-4444-444444444444";
        let (known, unknown) = ([7u8; 32], [8u8; 32]);
        let group = crate::projection::ids::group_id(&known);
        let db = ProjectionDb::open("sqlite::memory:", None).await.unwrap();
        db.set_group(
            &group,
            1,
            "G",
            &[ME.into(), ALICE.into()],
            0,
            super::GroupStanding::Other,
        )
        .await
        .unwrap();
        let text = |ms: u64, key: [u8; 32]| {
            ContentBody::DataMessage(DataMessage {
                body: Some("x".into()),
                timestamp: Some(ms),
                group_v2: Some(GroupContextV2 {
                    master_key: Some(key.to_vec()),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let dropped = |c| {
            let db = &db;
            async move { super::drop_blocked(db, &c, ME, false).await.unwrap() }
        };
        assert!(dropped(content_from(MALLORY, 100, text(100, known))).await);
        let edit = ContentBody::EditMessage(presage::proto::EditMessage {
            target_sent_timestamp: Some(100),
            data_message: match text(101, known) {
                ContentBody::DataMessage(dm) => Some(dm),
                _ => unreachable!(),
            },
        });
        assert!(dropped(content_from(MALLORY, 101, edit)).await);
        let typing = ContentBody::TypingMessage(TypingMessage {
            timestamp: Some(1),
            action: Some(typing_message::Action::Started as i32),
            group_id: crate::projection::ids::group_identifier(&group),
        });
        assert!(dropped(content_from(MALLORY, 2, typing)).await);
        let story = ContentBody::StoryMessage(presage::proto::StoryMessage {
            group: Some(GroupContextV2 {
                master_key: Some(known.to_vec()),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(dropped(content_from(MALLORY, 3, story)).await);
        assert!(!dropped(content_from(ALICE, 200, text(200, known))).await, "a member");
        assert!(
            !dropped(content_from(ME, 300, text(300, known))).await,
            "our own devices"
        );
        assert!(
            !dropped(content_from(MALLORY, 400, text(400, unknown))).await,
            "members not known"
        );
        let mut newer = text(500, known);
        if let ContentBody::DataMessage(dm) = &mut newer {
            dm.group_v2.as_mut().unwrap().revision = Some(2);
        }
        assert!(
            dropped(content_from(MALLORY, 500, newer)).await,
            "a revision the sender claims doesn't turn the check off"
        );
        let unconfirmed = content_from(MALLORY, 600, text(600, known));
        assert!(
            !super::drop_blocked(&db, &unconfirmed, ME, true).await.unwrap(),
            "a failed fetch couldn't confirm it: shown"
        );
        assert_eq!(
            db.presage_forget_queue().await.unwrap(),
            vec![(group.clone(), 100), (group.clone(), 101), (group, 500)],
            "presage's copies of the dropped messages go too"
        );
    }

    /// A group is fetched again at most every five minutes, whatever its messages claim.
    #[test]
    fn a_group_is_refetched_at_most_every_five_minutes() {
        use std::time::{Duration, Instant};
        let mut refetches = super::Refetches::default();
        let t = Instant::now();
        assert!(refetches.allow(([1; 32], None), t));
        assert!(!refetches.allow(([1; 32], None), t + Duration::from_secs(60)));
        assert!(
            refetches.allow(([2; 32], None), t + Duration::from_secs(60)),
            "another group"
        );
        assert!(refetches.allow(([1; 32], None), t + Duration::from_secs(301)));
    }

    /// A fetch that fails (offline, a server error, cut short by quitting) doesn't confirm that a
    /// sender missing from a group isn't a member: their message is shown, and the group is
    /// tried again after half a minute, not five; a fetch that works settles it.
    #[tokio::test]
    async fn a_failed_fetch_leaves_a_missing_sender_unconfirmed() {
        use presage::libsignal_service::prelude::Uuid;
        use std::time::{Duration, Instant};
        let key = [7; 32];
        let bob = (key, Some(Uuid::from_u128(0xb0b)));
        let mut refetches = super::Refetches::default();
        let t = Instant::now();
        let failing = || async { Err("offline".to_string()) };
        let working = || async { Ok(hikers(4)) };
        let at = |secs| t + Duration::from_secs(secs);
        let (g, unsure) = super::refetched(hikers(3), Some(bob), &mut refetches, t, failing()).await;
        assert!(g.is_err() && unsure, "failed: unconfirmed");
        let (g, unsure) = super::refetched(hikers(3), Some(bob), &mut refetches, at(10), working()).await;
        assert_eq!(g.unwrap().revision, 3, "not fetched again at once");
        assert!(unsure, "still unconfirmed");
        let (g, unsure) = super::refetched(hikers(3), Some(bob), &mut refetches, at(31), working()).await;
        assert_eq!(g.unwrap().revision, 4, "tried again");
        assert!(!unsure);
        let (g, unsure) = super::refetched(hikers(3), Some(bob), &mut refetches, at(60), failing()).await;
        assert_eq!(g.unwrap().revision, 3, "not fetched again for five minutes");
        assert!(!unsure, "confirmed by the last fetch");
        let newer = (key, None);
        let (g, unsure) = super::refetched(hikers(3), Some(newer), &mut refetches, t, failing()).await;
        assert!(g.is_err() && !unsure, "a member's newer revision: nothing to confirm");
    }

    /// A sender the group doesn't list (added since presage last fetched it?) has it fetched
    /// again before their message is judged, on its own budget: once per sender in the group
    /// every five minutes, so a removed member can't make Hush fetch on every message, and the
    /// group's own refetches (a newer revision claimed) don't hold a new member back.
    #[test]
    fn a_sender_missing_from_the_members_has_the_group_fetched_again() {
        use super::{Aci, ServiceId};
        use presage::libsignal_service::prelude::Uuid;
        use std::time::{Duration, Instant};
        let (g, key) = (hikers(3), [7; 32]);
        let alice = ServiceId::Aci(Aci::from(Uuid::parse_str(ALICE).unwrap()));
        let bob = Uuid::from_u128(0xb0b);
        let why = |sent_at, sender: Uuid| super::refetch_key(&g, key, sent_at, &Aci::from(sender).into(), &own());
        assert_eq!(super::refetch_key(&g, key, Some(3), &alice, &own()), None, "a member");
        assert_eq!(super::refetch_key(&g, key, Some(4), &alice, &own()), Some((key, None)));
        assert_eq!(why(Some(3), bob), Some((key, Some(bob))));
        assert_eq!(why(None, bob), Some((key, Some(bob))));
        assert_eq!(why(Some(4), bob), Some((key, Some(bob))), "a newer revision too");
        assert_eq!(why(Some(3), own().aci), None, "our own devices");
        let mut refetches = super::Refetches::default();
        let t = Instant::now();
        assert!(refetches.allow((key, None), t));
        assert!(refetches.allow((key, Some(bob)), t), "the group's fetch doesn't count");
        assert!(!refetches.allow((key, Some(bob)), t + Duration::from_secs(60)));
        assert!(
            refetches.allow((key, Some(Uuid::from_u128(0xca7))), t),
            "another sender"
        );
    }

    const ALICE: &str = "22222222-2222-2222-2222-222222222222";

    /// Our ids in tests: an ACI and a PNI that no test group knows.
    fn own() -> super::ServiceIds {
        use presage::libsignal_service::prelude::Uuid;
        super::ServiceIds {
            aci: Uuid::from_u128(0xa),
            pni: Uuid::from_u128(0xb),
        }
    }

    /// "Hikers" at `revision`: Alice (an admin), a minute's timer.
    fn hikers(revision: u32) -> presage::model::groups::Group {
        use presage::libsignal_service::groups_v2::{Role, Timer};
        use presage::libsignal_service::prelude::{ProfileKey, Uuid};
        use presage::libsignal_service::protocol::Aci;
        use presage::model::groups::{Group, Member};
        Group {
            title: "Hikers".into(),
            avatar: String::new(),
            disappearing_messages_timer: Some(Timer { duration: 60 }),
            access_control: None,
            revision,
            members: vec![Member {
                aci: Aci::from(Uuid::parse_str(ALICE).unwrap()),
                role: Role::Administrator,
                profile_key: ProfileKey::create([0; 32]),
                joined_at_revision: 0,
                label: None,
                label_emoji: None,
            }],
            pending_members: vec![],
            requesting_members: vec![],
            invite_link_password: vec![],
            description: None,
        }
    }

    /// A contact's profile key from their storage record outlives a contact sync from the phone
    /// (which rewrites the contact without it): the picture fetch still finds it, and looks again
    /// for a picture already looked for without it.
    #[tokio::test]
    async fn a_profile_key_from_storage_survives_a_contact_sync() {
        use presage::libsignal_service::prelude::Uuid;
        use presage::model::contacts::Contact;
        use presage::model::identity::OnNewIdentity;
        use presage::store::ContentsStore;
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-profile-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let alice = Uuid::parse_str(ALICE).unwrap();
        let chat = format!("c:{ALICE}");
        let contact = |profile_key: Vec<u8>| Contact {
            uuid: alice,
            phone_number: None,
            name: "Alice".into(),
            verified: Default::default(),
            profile_key,
            expire_timer: 0,
            expire_timer_version: 1,
            inbox_position: 0,
            avatar: None,
        };
        // listed, and looked at for a picture just now (without a key: none)
        db.insert_message(&crate::projection::Message {
            conversation_id: chat.clone(),
            author: ALICE.into(),
            sent_at: 1,
            received_at: 1,
            ranges: vec![],
            body: Some("hi".into()),
            is_outgoing: false,
            status: crate::projection::MessageStatus::Read,
            edited: false,
            deleted: false,
            quote: None,
            kind: crate::projection::MessageKind::Normal,
            expires_in: 0,
            expires_at: None,
            story: None,
        })
        .await
        .unwrap();
        let day = 24 * 3600 * 1000;
        db.set_avatar_checked(&chat, 10 * day).await.unwrap();
        store.save_contact(&contact(vec![])).await.unwrap();

        let renewed = crate::storage::keep_profile_keys(&store, &db, vec![(chat.clone(), [9; 32])]).await;
        store.save_contact(&contact(vec![])).await.unwrap(); // the phone's contact sync
        let key = super::profile_key_of(&store, alice).await.unwrap();
        assert_eq!(key.map(|k| k.get_bytes()), Some([9; 32]));
        assert_eq!(renewed, 1, "a picture pass is asked for");
        assert_eq!(
            db.avatars_to_fetch(10 * day + 1, 10).await.unwrap(),
            vec![chat.clone()],
            "a new key: looked at again without waiting a day"
        );
        // the kept key wins over an older one on the contact (a history import's, say)
        store.save_contact(&contact(vec![1; 32])).await.unwrap();
        let key = super::profile_key_of(&store, alice).await.unwrap();
        assert_eq!(key.map(|k| k.get_bytes()), Some([9; 32]));

        // the same key again changes nothing; a key on the contact still counts without one kept
        db.set_avatar_checked(&chat, 10 * day).await.unwrap();
        let renewed = crate::storage::keep_profile_keys(&store, &db, vec![(chat.clone(), [9; 32])]).await;
        assert_eq!(renewed, 0);
        assert!(db.avatars_to_fetch(10 * day + 1, 10).await.unwrap().is_empty());
        let bob = Uuid::from_u128(0xb0b);
        store
            .save_contact(&Contact {
                uuid: bob,
                ..contact(vec![4; 32])
            })
            .await
            .unwrap();
        let key = super::profile_key_of(&store, bob).await.unwrap();
        assert_eq!(key.map(|k| k.get_bytes()), Some([4; 32]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The phone's contact sync gives a contact's chat their number, in E.164, and takes it away.
    #[tokio::test]
    async fn a_synced_contact_brings_their_number() {
        use presage::libsignal_service::prelude::{phonenumber, Uuid};
        use presage::model::contacts::Contact;
        use presage::model::identity::OnNewIdentity;
        use presage::store::ContentsStore;
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-contact-numbers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let contact = |uuid, phone_number| Contact {
            uuid,
            phone_number,
            name: String::new(),
            verified: Default::default(),
            profile_key: vec![],
            expire_timer: 0,
            expire_timer_version: 1,
            inbox_position: 0,
            avatar: None,
        };
        let alice = Uuid::parse_str(ALICE).unwrap();
        let number = phonenumber::parse(None, "+40 722 123 456").unwrap();
        let chat = format!("c:{ALICE}");
        let phone = || {
            let (db, chat) = (&db, &chat);
            async move {
                db.list_chat(chat, 1).await.unwrap();
                let listed = db.conversations().await.unwrap();
                listed.into_iter().find(|c| c.id == *chat).unwrap().phone
            }
        };
        store.save_contact(&contact(alice, Some(number))).await.unwrap();
        assert!(super::sync_contacts(&store, &db).await.is_empty());
        assert_eq!(phone().await.as_deref(), Some("+40722123456"));
        // taken away on the phone
        store.save_contact(&contact(alice, None)).await.unwrap();
        assert!(super::sync_contacts(&store, &db).await.is_empty());
        assert_eq!(phone().await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group held without its picture's path is fetched to learn it only if we're in it (one
    /// we left can't be fetched); a group with a path needs no fetch.
    #[test]
    fn only_a_group_were_in_is_fetched_for_its_picture_path() {
        use presage::libsignal_service::groups_v2::Role;
        use presage::libsignal_service::protocol::Aci;
        use presage::model::groups::Member;
        let mut ours = hikers(3);
        ours.members.push(Member {
            aci: Aci::from(own().aci),
            role: Role::Default,
            profile_key: presage::libsignal_service::prelude::ProfileKey::create([0; 32]),
            joined_at_revision: 1,
            label: None,
            label_emoji: None,
        });
        assert!(super::path_to_learn(&ours, own().aci));
        assert!(!super::path_to_learn(&hikers(3), own().aci), "not ours any more");
        ours.avatar = "groups/abc".into();
        assert!(!super::path_to_learn(&ours, own().aci), "known already");
    }

    /// A group we're in whose chat isn't listed here (no messages since linking) is listed when
    /// its link's Open Chat asks; a group we're not in, or presage hasn't, isn't.
    #[tokio::test]
    async fn a_group_were_in_is_listed_when_opened_from_its_link() {
        use presage::libsignal_service::groups_v2::Role;
        use presage::libsignal_service::protocol::Aci;
        use presage::model::groups::Member;
        use presage::model::identity::OnNewIdentity;
        use presage::store::ContentsStore;
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-open-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let sink = Sink(std::sync::Mutex::new(vec![]));
        let (ours, theirs) = ([5u8; 32], [6u8; 32]);
        let mut g = hikers(2);
        g.members.push(Member {
            aci: Aci::from(own().aci),
            role: Role::Default,
            profile_key: presage::libsignal_service::prelude::ProfileKey::create([0; 32]),
            joined_at_revision: 1,
            label: None,
            label_emoji: None,
        });
        store.save_group(ours, g).await.unwrap();
        store.save_group(theirs, hikers(2)).await.unwrap();

        let refused = Err("You're not in this group.".to_string());
        assert_eq!(super::list_group(&store, &own(), &db, &sink, &theirs).await, refused);
        assert_eq!(
            super::list_group(&store, &own(), &db, &sink, &[7; 32]).await,
            refused,
            "presage hasn't it"
        );
        assert!(sink.0.lock().unwrap().is_empty());
        assert!(db.conversations().await.unwrap().is_empty());

        super::list_group(&store, &own(), &db, &sink, &ours).await.unwrap();
        let chats = db.conversations().await.unwrap();
        let [chat] = chats.as_slice() else {
            panic!("one chat: {chats:?}")
        };
        assert_eq!(chat.id, crate::projection::ids::group_id(&ours));
        assert_eq!(chat.title, "Hikers");
        assert!(chat.last_message_at > 0, "listed");
        assert!(matches!(
            sink.0.lock().unwrap().as_slice(),
            [CoreEvent::ConversationsChanged]
        ));
        // listed already (the app's list was behind): it keeps its place
        let at = chat.last_message_at;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        super::list_group(&store, &own(), &db, &sink, &ours).await.unwrap();
        assert_eq!(db.conversations().await.unwrap()[0].last_message_at, at);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group that invites our number (or our account) is stored as an invitation; once
    /// we're in, it isn't.
    #[tokio::test]
    async fn a_group_inviting_us_is_stored_as_an_invitation() {
        use presage::libsignal_service::groups_v2::Role;
        use presage::model::groups::PendingMember;
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let key = [4u8; 32];
        let id = crate::projection::ids::group_id(&key);
        let mut g = hikers(1);
        g.pending_members = vec![PendingMember {
            uuid: own().pni,
            service_id_type: presage::model::ServiceIdType::PhoneNumberIdentity,
            role: Role::Default,
            added_by_aci: g.members[0].aci,
            timestamp: 0,
        }];
        assert!(super::store_group(&db, &key, &g, &own()).await.unwrap());
        let inviter = super::direct_id(&g.members[0].aci.into());
        db.upsert_conversation_title(&inviter, "Alice").await.unwrap();
        db.block(&inviter).await.unwrap();
        assert!(
            !super::list_invitation(&db, &key, &g, &own()).await.unwrap(),
            "a blocked inviter's invitation stays out"
        );
        db.accept(&inviter).await.unwrap();
        db.block(&id).await.unwrap();
        assert!(
            !super::list_invitation(&db, &key, &g, &own()).await.unwrap(),
            "so does a blocked group's"
        );
        db.accept(&id).await.unwrap();
        assert!(
            super::list_invitation(&db, &key, &g, &own()).await.unwrap(),
            "listed though its revision was stored before"
        );
        let invitation = |chats: Vec<crate::projection::model::Conversation>| {
            chats.iter().find(|c| c.id == id).map(|c| c.group_invitation)
        };
        assert_eq!(invitation(db.conversations().await.unwrap()), Some(true));
        g.pending_members.clear();
        g.revision = 2;
        assert!(super::store_group(&db, &key, &g, &own()).await.unwrap());
        assert_eq!(invitation(db.conversations().await.unwrap()), Some(false));
    }

    /// presage's group lands in the chat: its title, members' ACIs and timer, at its revision.
    #[tokio::test]
    async fn presages_group_is_stored_in_the_chat() {
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let key = [7u8; 32];
        assert!(super::store_group(&db, &key, &hikers(3), &own()).await.unwrap());
        let id = crate::projection::ids::group_id(&key);
        assert_eq!(db.group_members(&id).await.unwrap(), vec![ALICE]);
        assert_eq!(db.title(&id).await.unwrap().as_deref(), Some("Hikers"));
        assert_eq!(db.expire_timer(&id).await.unwrap(), 60);
        assert_eq!(db.group_revision(&id).await.unwrap(), Some(3));
    }

    /// After a change (whatever presage answered: it may have failed after the server took it),
    /// the chat takes presage's group, and a picture we just set or removed.
    #[tokio::test]
    async fn after_a_group_change_the_chat_takes_the_group_and_its_new_picture() {
        use presage::model::identity::OnNewIdentity;
        use presage::store::ContentsStore;
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-settle-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap()
            .with_files(dir.join("attachments"));
        let key = [7u8; 32];
        let id = crate::projection::ids::group_id(&key);
        store.save_group(key, hikers(4)).await.unwrap();
        let sink = Sink(std::sync::Mutex::new(vec![]));
        super::settle_group(&store, &own(), &db, &sink, &key, Some(b"jpeg")).await;
        assert_eq!(db.group_revision(&id).await.unwrap(), Some(4));
        assert!(
            !db.store_avatar(&id, Some(b"jpeg"), 1).await.unwrap(),
            "the chat has the picture already"
        );
        assert!(matches!(
            sink.0.lock().unwrap().as_slice(),
            [CoreEvent::ConversationsChanged]
        ));
        super::settle_group(&store, &own(), &db, &sink, &key, Some(b"")).await;
        assert!(!db.store_avatar(&id, None, 2).await.unwrap(), "removed already");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group we just made is listed at once under its name, though it has no messages.
    #[tokio::test]
    async fn a_new_group_is_listed_at_once() {
        use presage::libsignal_service::prelude::Uuid;
        use presage::libsignal_service::protocol::Aci;
        use presage::model::identity::OnNewIdentity;
        use presage::store::ContentsStore;
        use presage_store_sqlite::SqliteStore;
        let dir = std::env::temp_dir().join(format!("sig-core-new-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        let key = [9u8; 32];
        let before = super::group_keys(&store).await.unwrap();
        let alice = Aci::from(Uuid::parse_str(ALICE).unwrap());
        let bob = Aci::from(Uuid::parse_str("33333333-3333-3333-3333-333333333333").unwrap());
        store.save_group([8; 32], hikers(3)).await.unwrap();
        assert_eq!(
            super::our_new_group(&store, &before, &alice, "Hikers", &[])
                .await
                .unwrap(),
            None,
            "past its first revision"
        );
        let before = super::group_keys(&store).await.unwrap();
        // Hikers: Alice its only member and admin
        store.save_group(key, hikers(0)).await.unwrap();
        assert_eq!(
            super::our_new_group(&store, &before, &bob, "Hikers", &[alice])
                .await
                .unwrap(),
            None,
            "Alice made it and added Bob: not his, though he asked for her and the same name"
        );
        assert_eq!(
            super::our_new_group(&store, &before, &alice, "Climbers", &[])
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            super::our_new_group(&store, &before, &alice, "Hikers", &[])
                .await
                .unwrap(),
            Some(key)
        );
        let sink = Sink(std::sync::Mutex::new(vec![]));
        super::list_new_group(&store, &own(), &db, &sink, &[6; 32], 1234).await;
        assert!(
            matches!(
                sink.0.lock().unwrap().as_slice(),
                [CoreEvent::Error { .. }, CoreEvent::ConversationsChanged]
            ),
            "a group presage hasn't is said, and the list refreshed all the same"
        );
        sink.0.lock().unwrap().clear();
        super::list_new_group(&store, &own(), &db, &sink, &key, 1234).await;
        let chats = db.conversations().await.unwrap();
        let chat = chats
            .iter()
            .find(|c| c.id == crate::projection::ids::group_id(&key))
            .expect("listed");
        assert_eq!((chat.title.as_str(), chat.last_message_at), ("Hikers", 1234));
        assert!(matches!(
            sink.0.lock().unwrap().as_slice(),
            [CoreEvent::ConversationsChanged]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only one new group is taken for the one we made: two could be one that arrived meanwhile.
    #[test]
    fn the_group_made_is_the_only_new_one() {
        let set = |keys: &[u8]| keys.iter().map(|k| [*k; 32]).collect::<std::collections::HashSet<_>>();
        assert_eq!(super::made_group(&set(&[1]), &set(&[1, 2])), Some([2; 32]));
        assert_eq!(super::made_group(&set(&[1]), &set(&[1])), None);
        assert_eq!(super::made_group(&set(&[1]), &set(&[1, 2, 3])), None);
    }

    /// A deleted chat's messages leave presage's store too.
    #[tokio::test]
    async fn a_deleted_chat_leaves_presages_store_too() {
        use presage::libsignal_service::content::ContentBody;
        use presage::libsignal_service::protocol::{Aci, ServiceId};
        use presage::model::identity::OnNewIdentity;
        use presage::proto::DataMessage;
        use presage::store::{ContentsStore, Thread};
        use presage_store_sqlite::SqliteStore;

        const ALICE: &str = "22222222-2222-2222-2222-222222222222";
        let dir = std::env::temp_dir().join(format!("sig-core-delete-chat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open_with_options(
            super::sqlite_options(&dir.join("presage.db"), &"00".repeat(32)).unwrap(),
            OnNewIdentity::Trust,
        )
        .await
        .unwrap();
        let alice = ServiceId::from(Aci::from(
            presage::libsignal_service::prelude::Uuid::parse_str(ALICE).unwrap(),
        ));
        let thread = Thread::Contact(alice);
        for ms in [100, 200] {
            let body = ContentBody::DataMessage(DataMessage {
                timestamp: Some(ms),
                ..Default::default()
            });
            store
                .save_message(&thread, content_from(ALICE, ms, body))
                .await
                .unwrap();
        }
        let db = crate::projection::ProjectionDb::open("sqlite::memory:", None)
            .await
            .unwrap();
        db.set_phone_contact(&format!("c:{ALICE}"), false).await.unwrap();
        db.delete_chat(&format!("c:{ALICE}")).await.unwrap();
        super::sweep(&mut store, &db, &Quiet).await.unwrap();
        assert!(store.message(&thread, 100).await.unwrap().is_none());
        assert!(store.message(&thread, 200).await.unwrap().is_none());
        assert!(db.presage_forget_threads().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link that is never scanned, with the commands `send` puts in first.
    async fn race_pending(send: impl FnOnce(&mpsc::UnboundedSender<Command>)) -> (Raced<()>, Vec<Command>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        send(&tx);
        drop(tx);
        let mut queued = std::collections::VecDeque::new();
        let raced = race_link(Box::pin(futures::future::pending::<()>()), &mut rx, &mut queued).await;
        (raced, queued.into_iter().collect())
    }

    #[tokio::test]
    async fn a_code_waiting_for_a_scan_stops_for_a_restore_and_queues_the_rest() {
        let (done, stopped) = oneshot::channel();
        let (raced, queued) = race_pending(|tx| {
            tx.send(Command::Start).unwrap();
            tx.send(Command::StopUnlinked { done }).unwrap();
        })
        .await;
        assert_eq!(raced, Raced::Stopped);
        assert!(stopped.await.unwrap(), "stopped unlinked");
        assert!(matches!(queued[..], [Command::Start]));
    }

    #[tokio::test]
    async fn relinking_unlinking_or_quitting_stop_a_code_too() {
        let (done, stopped) = oneshot::channel();
        let (raced, _) = race_pending(|tx| tx.send(Command::Stop { done }).unwrap()).await;
        assert_eq!(raced, Raced::Stopped);
        stopped.await.unwrap();
        let (done, relinked) = oneshot::channel();
        let (raced, _) = race_pending(|tx| tx.send(Command::Relink { done }).unwrap()).await;
        assert_eq!(raced, Raced::Stopped);
        relinked.await.unwrap();
        let (done, unlinked) = oneshot::channel();
        let (raced, _) = race_pending(|tx| {
            tx.send(Command::Unlink {
                tell_server: true,
                done,
            })
            .unwrap()
        })
        .await;
        assert_eq!(raced, Raced::Stopped);
        assert_eq!(unlinked.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn a_closed_client_ends_the_wait() {
        let (raced, _) = race_pending(|_| {}).await;
        assert_eq!(raced, Raced::Closed);
    }

    #[tokio::test]
    async fn a_finished_link_keeps_what_was_queued() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(Command::Start).unwrap();
        let mut queued = std::collections::VecDeque::new();
        let link = Box::pin(async {
            tokio::task::yield_now().await;
            7
        });
        assert_eq!(race_link(link, &mut rx, &mut queued).await, Raced::Linked(7));
        // the queued Start is either taken in or still in the channel: never lost
        assert_eq!(queued.len() + usize::from(rx.try_recv().is_ok()), 1);
    }
}
