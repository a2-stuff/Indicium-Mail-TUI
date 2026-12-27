//! Per-account async worker loop.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::select;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, info, warn};

use imt_core::{
    Account, AccountId, Address, Flag, Folder, FolderId, FolderRole, IncomingProtocol, Message,
    MessageHeaders, MessageId, SyncEvent, Uid,
};
use imt_net::backend::{EnvelopeFetch, FolderInfo, IdleEvent, MailBackend, UidRange};
use imt_store::{Db, FolderRepo, MessageRepo};

use crate::backend::make_backend;
use crate::password::{ensure_fresh_tokens, imap_provider_for};
use crate::snippet::make_snippet;

const SNIPPET_MAX: usize = 256;
const BACKOFF_INITIAL_SECS: u64 = 5;
const BACKOFF_MAX_SECS: u64 = 300;

/// Convert `imt_net::FolderInfo` into `imt_core::Folder`, preserving any
/// existing `uid_next` / counts so we don't blindly trust the LIST
/// response and skip a needed envelope fetch.
fn to_folder(
    account_id: AccountId,
    id: FolderId,
    info: &FolderInfo,
    existing: Option<&Folder>,
) -> Folder {
    let (uid_next, message_count, unread_count) = match existing {
        Some(f) => (f.uid_next, f.message_count, f.unread_count),
        None => (0, 0, 0),
    };
    Folder {
        id,
        account_id,
        path: info.path.clone(),
        name: info.name.clone(),
        role: info.role,
        uid_validity: info.uid_validity,
        uid_next,
        message_count,
        unread_count,
    }
}

/// Convert an envelope fetch into a `Message` with the given id.
fn to_message(id: MessageId, account_id: AccountId, folder_id: FolderId, env: EnvelopeFetch) -> Message {
    let snippet = if env.snippet.is_empty() {
        make_snippet(&env.headers.subject, SNIPPET_MAX)
    } else {
        make_snippet(&env.snippet, SNIPPET_MAX)
    };
    Message {
        id,
        account_id,
        folder_id,
        thread_id: None,
        uid: Uid(env.uid),
        headers: env.headers,
        flags: env.flags,
        size: env.size,
        body: None,
        has_attachments: env.has_attachments,
        snippet,
        internal_date: env.internal_date,
    }
}

/// Persist a batch of envelopes for one folder in a single transaction and
/// emit the corresponding `MessageAdded` events. Existing UIDs keep their
/// message id so snapshot identities remain stable across resyncs.
pub(crate) async fn persist_envelopes(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    account_id: AccountId,
    folder_id: FolderId,
    existing_ids: &mut HashMap<Uid, MessageId>,
    envelopes: Vec<EnvelopeFetch>,
) -> std::result::Result<(), String> {
    if envelopes.is_empty() {
        return Ok(());
    }
    let mut messages = Vec::with_capacity(envelopes.len());
    let mut ids = Vec::with_capacity(envelopes.len());
    for env in envelopes {
        let uid = Uid(env.uid);
        let id = match existing_ids.get(&uid) {
            Some(id) => *id,
            None => {
                let id = MessageId::new();
                existing_ids.insert(uid, id);
                id
            }
        };
        messages.push(to_message(id, account_id, folder_id, env));
        ids.push(id);
    }
    MessageRepo::new(db.pool())
        .upsert_envelopes(&messages)
        .await
        .map_err(|e| format!("upsert messages: {}", e))?;
    for message_id in ids {
        let _ = tx.send(SyncEvent::MessageAdded { folder_id, message_id });
    }
    Ok(())
}

/// Error from envelope sync; keeps cancellation distinct from real failures.
pub(crate) enum EnvelopeSyncError {
    Cancelled,
    Other(String),
}

/// Fetch `range` in bounded chunks and persist each chunk as soon as it
/// arrives. Returns the total number of envelopes processed. When `cancelled`
/// is set, the loop stops between chunks and returns `Cancelled`.
pub(crate) async fn fetch_and_persist_envelopes(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut dyn MailBackend,
    account_id: AccountId,
    folder_id: FolderId,
    folder_path: &str,
    range: UidRange,
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<usize, EnvelopeSyncError> {
    let mut existing_ids = MessageRepo::new(db.pool())
        .uid_ids_by_folder(folder_id)
        .await
        .map_err(|e| EnvelopeSyncError::Other(format!("load existing uids: {}", e)))?;
    let mut total = 0;
    for chunk in range.split() {
        if cancelled.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err(EnvelopeSyncError::Cancelled);
        }
        let envelopes = backend
            .fetch_envelopes(folder_path, chunk)
            .await
            .map_err(|e| EnvelopeSyncError::Other(format!("fetch envelopes: {}", e)))?;
        total += envelopes.len();
        persist_envelopes(db, tx, account_id, folder_id, &mut existing_ids, envelopes)
            .await
            .map_err(EnvelopeSyncError::Other)?;
    }
    Ok(total)
}

/// Refresh flags of existing messages in `range` via a lightweight
/// `UID FETCH (UID FLAGS)`, emit `MessageFlagsChanged` only for messages whose
/// flags actually changed, and prune local messages that vanished from the
/// server folder (e.g. moved/deleted from another client).
pub(crate) async fn refresh_folder_flags(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut dyn MailBackend,
    folder_id: FolderId,
    folder_path: &str,
    range: UidRange,
) -> std::result::Result<(), String> {
    let msg_repo = MessageRepo::new(db.pool());
    let mut existing = msg_repo
        .uid_id_and_flags_by_folder(folder_id)
        .await
        .map_err(|e| format!("load existing flags: {}", e))?;
    let fetched = backend
        .fetch_flags(folder_path, range.clone())
        .await
        .map_err(|e| format!("fetch flags: {}", e))?;
    let mut fetched_uids = HashSet::with_capacity(fetched.len());
    let mut updates = Vec::new();
    let mut events = Vec::new();
    for ff in fetched {
        let uid = Uid(ff.uid);
        fetched_uids.insert(uid);
        if let Some((message_id, previous)) = existing.get_mut(&uid) {
            if !same_flags(previous, &ff.flags) {
                *previous = ff.flags.clone();
                updates.push((*message_id, ff.flags.clone()));
                events.push((*message_id, ff.flags));
            }
        }
    }
    if !updates.is_empty() {
        msg_repo
            .update_flags_batch(&updates)
            .await
            .map_err(|e| format!("update flags: {}", e))?;
        for (message_id, flags) in events {
            let _ = tx.send(SyncEvent::MessageFlagsChanged { message_id, flags });
        }
    }

    // Only prune when the server actually returned flags data (POP3 has no
    // server-side flags and returns an empty list).
    if !fetched_uids.is_empty() {
        let missing: Vec<Uid> = existing
            .keys()
            .copied()
            .filter(|uid| uid_in_range(&range, *uid) && !fetched_uids.contains(uid))
            .collect();
        if !missing.is_empty() {
            msg_repo
                .delete_by_uids(folder_id, &missing)
                .await
                .map_err(|e| format!("delete stale messages: {}", e))?;
            for uid in missing {
                let _ = tx.send(SyncEvent::MessageRemoved { folder_id, uid });
            }
        }
    }
    Ok(())
}

/// Whether `uid` falls inside the requested range.
fn uid_in_range(range: &UidRange, uid: Uid) -> bool {
    match range {
        UidRange::Range(start, end) => uid.0 >= *start && uid.0 <= *end,
        UidRange::Set(uids) => uids.contains(&uid.0),
        UidRange::All => true,
    }
}

/// Compare flag sets ignoring server ordering.
fn same_flags(a: &[Flag], b: &[Flag]) -> bool {
    a.len() == b.len() && a.iter().all(|flag| b.contains(flag))
}

/// Whether a server folder is excluded by the configured skip list
/// (case-insensitive exact path match).
pub(crate) fn is_folder_skipped(path: &str, skip_folders: &[String]) -> bool {
    skip_folders.iter().any(|p| p.eq_ignore_ascii_case(path))
}

/// Configuration for a spawned account worker.
pub struct AccountTaskCtx {
    /// Database handle.
    pub db: Arc<Db>,
    /// Sink for `SyncEvent`s.
    pub tx: mpsc::UnboundedSender<SyncEvent>,
    /// Cancellation signal.
    pub cancel: Arc<Notify>,
    /// Account being synchronised.
    pub account: Account,
    /// Folder paths excluded from sync (and hidden from the folder list).
    pub skip_folders: Arc<Vec<String>>,
    /// Persistent cancellation flag checked between envelope chunks.
    pub cancelled: Arc<AtomicBool>,
}

/// Run the per-account loop until cancelled.
pub async fn run(ctx: AccountTaskCtx) {
    let mut backoff = BACKOFF_INITIAL_SECS;
    loop {
        let result = run_once(&ctx).await;
        match result {
            Ok(()) => return,
            Err(SyncErrorReason::Cancelled) => return,
            Err(SyncErrorReason::Other(msg)) => {
                error!(target: "imt-sync::account_task", account = ?ctx.account.id, "{}", msg);
                let _ = ctx.tx.send(SyncEvent::Error {
                    account_id: Some(ctx.account.id),
                    message: msg.clone(),
                });
                let _ = ctx.tx.send(SyncEvent::AccountDisconnected {
                    account_id: ctx.account.id,
                    reason: msg,
                });
                if ctx.cancelled.load(Ordering::SeqCst) {
                    return;
                }
                let sleep = Duration::from_secs(backoff);
                select! {
                    _ = ctx.cancel.notified() => return,
                    _ = tokio::time::sleep(sleep) => {}
                }
                backoff = (backoff * 2).min(BACKOFF_MAX_SECS);
            }
        }
    }
}

enum SyncErrorReason {
    Cancelled,
    Other(String),
}

impl std::fmt::Display for SyncErrorReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncErrorReason::Cancelled => f.write_str("cancelled"),
            SyncErrorReason::Other(s) => f.write_str(s),
        }
    }
}

async fn run_once(ctx: &AccountTaskCtx) -> std::result::Result<(), SyncErrorReason> {
    let _ = ctx.tx.send(SyncEvent::AccountConnecting {
        account_id: ctx.account.id,
    });

    if let Err(e) = ensure_fresh_tokens(&ctx.account).await {
        return Err(SyncErrorReason::Other(format!("token refresh: {e}")));
    }
    // POP3 has no server folders; make sure the account's local Sent/Trash/Drafts
    // exist so sent mail has a home and deletes have somewhere to go. Runs before
    // connect so the folders show up even if the server is unreachable.
    if let Err(e) = crate::local::ensure_pop3_local_folders(ctx.db.as_ref(), &ctx.account).await {
        warn!(target: "imt-sync::account_task", "ensure local folders: {}", e);
    } else {
        let _ = ctx.tx.send(SyncEvent::FolderListUpdated { account_id: ctx.account.id });
    }
    let provider = imap_provider_for(&ctx.account);
    let mut backend = make_backend(&ctx.account, provider);
    backend
        .connect()
        .await
        .map_err(|e| SyncErrorReason::Other(format!("connect: {}", e)))?;

    let _ = ctx.tx.send(SyncEvent::AccountConnected {
        account_id: ctx.account.id,
    });

    let folders = sync_folder_list(ctx, backend.as_mut()).await?;

    for f in &folders {
        if ctx.cancelled.load(Ordering::SeqCst) {
            return Err(SyncErrorReason::Cancelled);
        }
        match sync_one_folder(ctx, backend.as_mut(), f).await {
            Ok(()) => {}
            Err(SyncErrorReason::Cancelled) => return Err(SyncErrorReason::Cancelled),
            Err(e) => {
                warn!(target: "imt-sync::account_task", "folder sync {}: {}", f.path, e);
                let _ = ctx.tx.send(SyncEvent::Error {
                    account_id: Some(ctx.account.id),
                    message: format!("folder {}: {}", f.path, e),
                });
                // A protocol/parse failure can leave unread data on the session
                // and poison later SELECT/IDLE calls. Start the next folder on a
                // fresh connection instead of cascading errors through the rest
                // of the list.
                reconnect_backend(backend.as_mut()).await?;
            }
        }
    }
    if ctx.cancelled.load(Ordering::SeqCst) {
        return Err(SyncErrorReason::Cancelled);
    }

    let inbox_path = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .map(|f| f.path.clone())
        .or_else(|| folders.first().map(|f| f.path.clone()));

    let inbox_path = match inbox_path {
        Some(p) => p,
        None => {
            select! {
                _ = ctx.cancel.notified() => return Err(SyncErrorReason::Cancelled),
                _ = tokio::time::sleep(Duration::from_secs(60)) => return Ok(()),
            }
        }
    };

    info!(target: "imt-sync::account_task", "entering idle on {}", inbox_path);
    let mut idle = backend
        .idle(&inbox_path)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("idle: {}", e)))?;

    loop {
        if ctx.cancelled.load(Ordering::SeqCst) {
            let _ = idle.done().await;
            return Err(SyncErrorReason::Cancelled);
        }
        select! {
            _ = ctx.cancel.notified() => {
                let _ = idle.done().await;
                return Err(SyncErrorReason::Cancelled);
            }
            ev = idle.next() => {
                match ev {
                    Ok(IdleEvent::Exists(_)) | Ok(IdleEvent::Expunge(_)) | Ok(IdleEvent::Flags(_)) => {
                        let _ = idle.done().await;
                        let folders = sync_folder_list(ctx, backend.as_mut()).await?;
                        if let Some(folder) = folders.iter().find(|f| f.path == inbox_path) {
                            match sync_one_folder(ctx, backend.as_mut(), folder).await {
                                Ok(()) => {}
                                Err(SyncErrorReason::Cancelled) => {
                                    return Err(SyncErrorReason::Cancelled);
                                }
                                Err(e) => {
                                    let _ = ctx.tx.send(SyncEvent::Error {
                                        account_id: Some(ctx.account.id),
                                        message: format!("re-sync {}: {}", folder.path, e),
                                    });
                                }
                            }
                        }
                        idle = backend
                            .idle(&inbox_path)
                            .await
                            .map_err(|e| SyncErrorReason::Other(format!("idle re-enter: {}", e)))?;
                    }
                    Err(e) => {
                        return Err(SyncErrorReason::Other(format!("idle: {}", e)));
                    }
                }
            }
        }
    }
}

/// Drop the current session and reconnect. Bounded so a dead socket cannot
/// block the account worker indefinitely during logout.
async fn reconnect_backend(
    backend: &mut dyn MailBackend,
) -> std::result::Result<(), SyncErrorReason> {
    let _ = tokio::time::timeout(Duration::from_secs(10), backend.disconnect()).await;
    backend
        .connect()
        .await
        .map_err(|e| SyncErrorReason::Other(format!("reconnect: {}", e)))
}

async fn sync_folder_list(
    ctx: &AccountTaskCtx,
    backend: &mut dyn MailBackend,
) -> std::result::Result<Vec<Folder>, SyncErrorReason> {
    let infos = backend
        .list_folders()
        .await
        .map_err(|e| SyncErrorReason::Other(format!("list folders: {}", e)))?;

    let folder_repo = FolderRepo::new(ctx.db.pool());
    let existing = folder_repo
        .list_by_account(ctx.account.id)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("list folders (db): {}", e)))?;
    let by_path: HashMap<String, &Folder> =
        existing.iter().map(|f| (f.path.clone(), f)).collect();

    let mut out = Vec::with_capacity(infos.len());
    for info in &infos {
        if is_folder_skipped(&info.path, &ctx.skip_folders) {
            debug!(target: "imt-sync::account_task", folder = %info.path, "skipping folder (skip_folders)");
            continue;
        }
        let prev = by_path.get(&info.path).copied();
        let id = prev.map(|f| f.id).unwrap_or_else(FolderId::new);
        let folder = to_folder(ctx.account.id, id, info, prev);
        folder_repo
            .upsert(&folder)
            .await
            .map_err(|e| SyncErrorReason::Other(format!("upsert folder: {}", e)))?;
        out.push(folder);
    }

    // Drop local rows for folders the server no longer lists or that are now
    // excluded by `skip_folders` (e.g. Gmail's non-selectable `[Gmail]`
    // placeholder filtered out by list_folders). Only IMAP: POP3's local
    // Sent/Drafts/Trash folders are intentionally not returned by list_folders.
    if ctx.account.imap.protocol == IncomingProtocol::Imap {
        let server_paths: HashSet<&str> = out.iter().map(|f| f.path.as_str()).collect();
        for prev in &existing {
            if !server_paths.contains(prev.path.as_str()) {
                if let Err(e) = folder_repo.delete(prev.id).await {
                    warn!(target: "imt-sync::account_task", "delete stale folder {}: {}", prev.path, e);
                }
            }
        }
    }

    let _ = ctx.tx.send(SyncEvent::FolderListUpdated {
        account_id: ctx.account.id,
    });
    Ok(out)
}

async fn sync_one_folder(
    ctx: &AccountTaskCtx,
    backend: &mut dyn MailBackend,
    folder: &Folder,
) -> std::result::Result<(), SyncErrorReason> {
    let _ = ctx.tx.send(SyncEvent::SyncStarted {
        account_id: ctx.account.id,
        folder_id: Some(folder.id),
    });

    let folder_repo = FolderRepo::new(ctx.db.pool());
    let stored = folder_repo
        .get(folder.id)
        .await
        .ok();
    let last_uid_next = stored.as_ref().map(|f| f.uid_next).unwrap_or(0);

    let state = backend
        .select_folder(&folder.path)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("select {}: {}", folder.path, e)))?;

    let needs_full_resync = stored
        .as_ref()
        .map(|s| s.uid_validity != 0 && s.uid_validity != state.uid_validity)
        .unwrap_or(false);

    // One-time full rescan so messages synced before attachment detection get
    // their has_attachments flag set from BODYSTRUCTURE.
    let need_attachment_scan = !folder_repo
        .attachments_scanned(folder.id)
        .await
        .unwrap_or(false);

    let range = if needs_full_resync || last_uid_next == 0 || need_attachment_scan {
        if state.uid_next > 1 {
            UidRange::Range(1, state.uid_next.saturating_sub(1).max(1))
        } else {
            UidRange::All
        }
    } else if state.uid_next > last_uid_next {
        UidRange::Range(last_uid_next, state.uid_next.saturating_sub(1).max(last_uid_next))
    } else {
        let _ = ctx.tx.send(SyncEvent::SyncFinished {
            account_id: ctx.account.id,
            folder_id: Some(folder.id),
        });
        return Ok(());
    };

    let range_dbg = format!("{:?}", range);
    info!(
        target: "imt-sync::account_task",
        folder = %folder.path,
        range = %range_dbg,
        last_uid_next = last_uid_next,
        server_uid_next = state.uid_next,
        server_exists = state.exists,
        "fetching envelopes"
    );
    let count = fetch_and_persist_envelopes(
        ctx.db.as_ref(),
        &ctx.tx,
        backend,
        ctx.account.id,
        folder.id,
        &folder.path,
        range,
        Some(ctx.cancelled.as_ref()),
    )
    .await
    .map_err(|e| match e {
        EnvelopeSyncError::Cancelled => SyncErrorReason::Cancelled,
        EnvelopeSyncError::Other(msg) => SyncErrorReason::Other(msg),
    })?;
    info!(
        target: "imt-sync::account_task",
        folder = %folder.path,
        count,
        "envelopes fetched"
    );

    let updated = Folder {
        uid_validity: state.uid_validity,
        uid_next: state.uid_next,
        message_count: state.exists,
        unread_count: state.unseen,
        ..folder.clone()
    };
    folder_repo
        .upsert(&updated)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("update folder counts: {}", e)))?;
    if need_attachment_scan {
        let _ = folder_repo.mark_attachments_scanned(folder.id).await;
    }
    let _ = ctx.tx.send(SyncEvent::FolderCountsChanged {
        folder_id: folder.id,
        total: state.exists,
        unread: state.unseen,
    });
    let _ = ctx.tx.send(SyncEvent::SyncFinished {
        account_id: ctx.account.id,
        folder_id: Some(folder.id),
    });
    Ok(())
}

#[allow(dead_code)]
fn _force_use_unused_imports(
    _: &Address,
    _: &MessageHeaders,
    _: &Flag,
    _: &AccountId,
    _: &MessageId,
) {
    debug!("noop");
}

#[cfg(test)]
mod skip_tests {
    use super::{is_folder_skipped, same_flags, uid_in_range};
    use imt_core::{Flag, Uid};
    use imt_net::backend::UidRange;

    #[test]
    fn skip_folder_is_case_insensitive_exact_match() {
        let skip = vec!["[Gmail]/All Mail".to_string()];
        assert!(is_folder_skipped("[Gmail]/All Mail", &skip));
        assert!(is_folder_skipped("[gmail]/all mail", &skip));
        assert!(!is_folder_skipped("[Gmail]/All Mail/sub", &skip));
        assert!(!is_folder_skipped("INBOX", &skip));
        assert!(!is_folder_skipped("INBOX", &[]));
    }

    #[test]
    fn flag_comparison_ignores_order() {
        assert!(same_flags(&[Flag::Seen, Flag::Flagged], &[Flag::Flagged, Flag::Seen]));
        assert!(!same_flags(&[Flag::Seen], &[Flag::Seen, Flag::Flagged]));
        assert!(!same_flags(&[Flag::Seen], &[Flag::Flagged]));
    }

    #[test]
    fn uid_range_membership() {
        let range = UidRange::Range(10, 20);
        assert!(uid_in_range(&range, Uid(10)));
        assert!(uid_in_range(&range, Uid(20)));
        assert!(!uid_in_range(&range, Uid(9)));
        let set = UidRange::Set(vec![5, 7]);
        assert!(uid_in_range(&set, Uid(7)));
        assert!(!uid_in_range(&set, Uid(6)));
        assert!(uid_in_range(&UidRange::All, Uid(1)));
    }
}
