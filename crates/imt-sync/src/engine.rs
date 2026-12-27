//! Public sync engine: owns per-account workers and exposes commands.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::warn;

use chrono::Utc;
use imt_core::{
    Account, AccountId, Address, Attachment, Draft, Flag, Folder, FolderId, FolderRole,
    IncomingProtocol, Message, MessageBody, MessageHeaders, MessageId, SyncEvent, Uid,
};
use imt_net::smtp::{BuildDraft, DraftAttachmentRef};
use imt_net::{build_rfc822, SmtpSender};
use imt_store::{secrets, AccountRepo, Db, DraftRepo, FolderRepo, MessageRepo};

use crate::account_task::{
    fetch_and_persist_envelopes, refresh_folder_flags, run as run_account_task, AccountTaskCtx,
    EnvelopeSyncError,
};
use crate::error::{Result, SyncError};
use crate::password::{delete_all, imap_provider_for, smtp_provider_for, store_password};

/// OAuth2 code exchange info passed to `add_account` when setting up a new
/// OAuth2 account. The engine exchanges the authorization code for tokens and
/// stores them in the secrets store.
pub struct OAuthExchange {
    pub client_id: String,
    pub client_secret: String,
    pub code: String,
    pub verifier: String,
    pub redirect_uri: String,
}

/// Options controlling sync behaviour.
#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Case-insensitive folder paths excluded from sync. Useful for Gmail's
    /// virtual/duplicate folders such as `[Gmail]/All Mail`.
    pub skip_folders: Vec<String>,
}

/// Handle for a running per-account worker.
struct AccountTask {
    cancel: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl AccountTask {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // notify_one stores a permit if the worker is not currently waiting,
        // closing the check-then-wait race with the AtomicBool flag.
        self.cancel.notify_one();
    }
}

/// Sync engine: owns DB, event channel, and per-account worker tasks.
pub struct SyncEngine {
    db: Arc<Db>,
    tx: mpsc::UnboundedSender<SyncEvent>,
    tasks: Arc<Mutex<HashMap<AccountId, AccountTask>>>,
    skip_folders: Arc<Vec<String>>,
}

impl SyncEngine {
    /// Construct a new engine and return it together with the event receiver.
    pub fn new(db: Arc<Db>) -> (Self, mpsc::UnboundedReceiver<SyncEvent>) {
        Self::with_options(db, SyncOptions::default())
    }

    /// Construct an engine with explicit sync options.
    pub fn with_options(
        db: Arc<Db>,
        options: SyncOptions,
    ) -> (Self, mpsc::UnboundedReceiver<SyncEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let engine = Self {
            db,
            tx,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            skip_folders: Arc::new(options.skip_folders),
        };
        (engine, rx)
    }

    /// Persist a new account. For password accounts, stores the password in secrets.
    /// For OAuth2 accounts, exchanges the authorization code for tokens and stores them.
    pub async fn add_account(
        &self,
        account: Account,
        password: String,
        oauth_exchange: Option<OAuthExchange>,
    ) -> Result<()> {
        AccountRepo::new(self.db.pool()).upsert(&account).await?;
        if let Some(ex) = oauth_exchange {
            let provider = imt_net::OAuthProvider::from_imap_host(&account.imap.host)
                .unwrap_or(imt_net::OAuthProvider::Google);
            let client_secret = if ex.client_secret.is_empty() { None } else { Some(ex.client_secret.clone()) };
            let flow = imt_net::OAuthFlow::new(provider, ex.client_id.clone(), client_secret.clone());
            let verifier = imt_net::PkceVerifier(ex.verifier);
            let tokens = flow.exchange_code(&ex.code, verifier, &ex.redirect_uri).await
                .map_err(|e| crate::error::SyncError::Other(format!("OAuth2 code exchange: {e}")))?;
            secrets::store(account.id, "oauth_access_token", &tokens.access_token);
            secrets::store(account.id, "oauth_access_expiry", &tokens.expires_at.timestamp().to_string());
            if let Some(rt) = &tokens.refresh_token {
                secrets::store(account.id, "oauth_refresh_token", rt);
            }
            if let Some(cs) = &client_secret {
                secrets::store(account.id, "oauth_client_secret", cs);
            }
        } else {
            store_password(account.id, &password);
        }
        self.spawn_task(account).await;
        Ok(())
    }

    /// Update an existing account. If `password` is `Some`, the new value
    /// is stored in the keyring/file. Restarts the per-account worker.
    pub async fn update_account(&self, account: Account, password: Option<String>) -> Result<()> {
        AccountRepo::new(self.db.pool()).upsert(&account).await?;
        if let Some(p) = password {
            secrets::store(account.id, "imap_password", &p);
            secrets::store(account.id, "smtp_password", &p);
        }
        if let Some(prev) = self.tasks.lock().await.remove(&account.id) {
            prev.cancel();
            let _ = prev.handle.await;
        }
        self.spawn_task(account).await;
        Ok(())
    }

    /// Cancel an account's worker (if any), delete its row from the store, and clear secrets.
    pub async fn remove_account(&self, id: AccountId) -> Result<()> {
        if let Some(task) = self.tasks.lock().await.remove(&id) {
            task.cancel();
            let _ = task.handle.await;
        }
        delete_all(id);
        AccountRepo::new(self.db.pool()).delete(id).await?;
        Ok(())
    }

    /// Trigger an explicit one-shot sync for `(account, folder)`.
    pub async fn sync_folder(&self, account: AccountId, folder_id: FolderId) -> Result<()> {
        let acc = AccountRepo::new(self.db.pool()).get(account).await?;
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        if crate::account_task::is_folder_skipped(&folder.path, &self.skip_folders) {
            return Ok(());
        }

        let provider = imap_provider_for(&acc);
        let mut backend = crate::backend::make_backend(&acc, provider);
        backend.connect().await?;

        let _ = self.tx.send(SyncEvent::SyncStarted {
            account_id: account,
            folder_id: Some(folder_id),
        });

        let state = backend.select_folder(&folder.path).await?;
        // One-time full rescan so existing messages (synced before attachment
        // detection) get their has_attachments flag set from BODYSTRUCTURE.
        let need_attachment_scan = !FolderRepo::new(self.db.pool())
            .attachments_scanned(folder_id)
            .await
            .unwrap_or(false);
        let needs_full_resync =
            folder.uid_validity != 0 && folder.uid_validity != state.uid_validity;
        let last_uid_next = folder.uid_next;
        let full_rescan = needs_full_resync || need_attachment_scan || last_uid_next == 0;
        let range = if full_rescan {
            if state.uid_next > 1 {
                imt_net::backend::UidRange::Range(1, state.uid_next.saturating_sub(1))
            } else {
                imt_net::backend::UidRange::All
            }
        } else if state.uid_next > last_uid_next {
            imt_net::backend::UidRange::Range(
                last_uid_next,
                state.uid_next.saturating_sub(1).max(last_uid_next),
            )
        } else {
            // Nothing new: refresh flags/counts of existing messages without
            // re-downloading headers or BODYSTRUCTURE.
            if last_uid_next > 1 {
                refresh_folder_flags(
                    self.db.as_ref(),
                    &self.tx,
                    backend.as_mut(),
                    folder_id,
                    &folder.path,
                    imt_net::backend::UidRange::Range(1, last_uid_next.saturating_sub(1)),
                )
                .await
                .map_err(SyncError::Other)?;
            }
            let folder_repo = FolderRepo::new(self.db.pool());
            let updated = imt_core::Folder {
                uid_validity: state.uid_validity,
                uid_next: state.uid_next,
                message_count: state.exists,
                unread_count: state.unseen,
                ..folder.clone()
            };
            folder_repo.upsert(&updated).await?;
            let _ = self.tx.send(SyncEvent::FolderCountsChanged {
                folder_id,
                total: state.exists,
                unread: state.unseen,
            });
            let _ = self.tx.send(SyncEvent::SyncFinished {
                account_id: account,
                folder_id: Some(folder_id),
            });
            let _ = backend.disconnect().await;
            return Ok(());
        };

        fetch_and_persist_envelopes(
            self.db.as_ref(),
            &self.tx,
            backend.as_mut(),
            account,
            folder_id,
            &folder.path,
            range,
            None,
        )
        .await
        .map_err(|e| match e {
            EnvelopeSyncError::Cancelled => SyncError::Cancelled,
            EnvelopeSyncError::Other(msg) => SyncError::Other(msg),
        })?;

        // New messages were fetched above; existing messages still need their
        // flags refreshed on an explicit/auto refresh.
        if !full_rescan && last_uid_next > 1 {
            refresh_folder_flags(
                self.db.as_ref(),
                &self.tx,
                backend.as_mut(),
                folder_id,
                &folder.path,
                imt_net::backend::UidRange::Range(1, last_uid_next.saturating_sub(1)),
            )
            .await
            .map_err(SyncError::Other)?;
        }

        let folder_repo = FolderRepo::new(self.db.pool());
        let updated = imt_core::Folder {
            uid_validity: state.uid_validity,
            uid_next: state.uid_next,
            message_count: state.exists,
            unread_count: state.unseen,
            ..folder
        };
        folder_repo.upsert(&updated).await?;
        if need_attachment_scan {
            let _ = folder_repo.mark_attachments_scanned(folder_id).await;
        }
        let _ = self.tx.send(SyncEvent::FolderCountsChanged {
            folder_id,
            total: state.exists,
            unread: state.unseen,
        });
        let _ = self.tx.send(SyncEvent::SyncFinished {
            account_id: account,
            folder_id: Some(folder_id),
        });
        let _ = backend.disconnect().await;
        Ok(())
    }

    /// Fetch the body for `message_id`, persist it, and return it.
    pub async fn fetch_body(&self, message_id: MessageId) -> Result<MessageBody> {
        let msg_repo = MessageRepo::new(self.db.pool());
        let msg = msg_repo.get(message_id).await?;
        let folder = FolderRepo::new(self.db.pool()).get(msg.folder_id).await?;
        let acc = AccountRepo::new(self.db.pool()).get(msg.account_id).await?;

        let keep_on_server = acc.keep_on_server;
        let provider = imap_provider_for(&acc);
        let mut backend = crate::backend::make_backend(&acc, provider);
        backend.connect().await?;
        let body = match backend.fetch_body(&folder.path, msg.uid.0).await {
            Ok(body) => body,
            Err(imt_net::NetError::NotFound(_)) => {
                let _ = backend.disconnect().await;
                match msg_repo.delete_by_uid(msg.folder_id, msg.uid).await {
                    Ok(()) => {
                        let _ = self.tx.send(SyncEvent::MessageRemoved {
                            folder_id: msg.folder_id,
                            uid: msg.uid,
                        });
                        return Err(SyncError::Other(format!(
                            "message uid {} no longer exists on the server; removed from local cache",
                            msg.uid.0
                        )));
                    }
                    Err(e) => {
                        warn!(
                            target: "imt-sync::engine",
                            "removing stale message uid {} failed: {}",
                            msg.uid.0,
                            e
                        );
                        return Err(SyncError::Other(format!(
                            "message uid {} no longer exists on the server; failed to remove local copy: {}",
                            msg.uid.0, e
                        )));
                    }
                }
            }
            Err(e) => {
                let _ = backend.disconnect().await;
                return Err(e.into());
            }
        };
        msg_repo.set_body(message_id, &body).await?;
        let _ = self.tx.send(SyncEvent::MessageBodyFetched { message_id });

        // "Do not leave a copy on the server": now that the full body is stored
        // locally, remove the message from the server. The local copy (with its
        // body) is kept - neither sync path purges messages that vanish from the
        // server, so the user still sees it in the TUI.
        if !keep_on_server {
            if let Err(e) = backend.delete_uid(&folder.path, msg.uid.0).await {
                tracing::warn!(
                    target: "imt-sync::engine",
                    "delete-after-download failed for uid {}: {} - copy left on server",
                    msg.uid.0, e
                );
            } else {
                tracing::info!(
                    target: "imt-sync::engine",
                    "removed uid {} from server after download (keep_on_server=false)",
                    msg.uid.0
                );
            }
        }

        let _ = backend.disconnect().await;
        Ok(body)
    }

    /// Send a draft via SMTP, append a copy to the account's Sent folder, and mark it sent.
    pub async fn send(&self, draft: &Draft) -> Result<()> {
        let acc = AccountRepo::new(self.db.pool())
            .get(draft.account_id)
            .await?;

        let attachments = load_attachments(&draft.attachments).await?;
        let in_reply_to_header = match draft.in_reply_to {
            Some(mid) => MessageRepo::new(self.db.pool())
                .get(mid)
                .await
                .ok()
                .and_then(|m| m.headers.rfc_message_id),
            None => None,
        };
        let references: Vec<String> = match draft.in_reply_to {
            Some(mid) => MessageRepo::new(self.db.pool())
                .get(mid)
                .await
                .ok()
                .map(|m| {
                    let mut r = m.headers.references.clone();
                    if let Some(rid) = m.headers.rfc_message_id.clone() {
                        if !r.contains(&rid) {
                            r.push(rid);
                        }
                    }
                    r
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };

        let build = BuildDraft {
            from: draft.from.clone(),
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            subject: draft.subject.clone(),
            body_text: draft.body_text.clone(),
            attachments,
            in_reply_to: in_reply_to_header,
            references,
        };
        let raw = build_rfc822(&build)?;

        let smtp = SmtpSender::new(acc.clone(), smtp_provider_for(&acc));
        smtp.send(&draft.from, &draft.to, &draft.cc, &draft.bcc, &raw)
            .await?;

        if acc.imap.protocol == IncomingProtocol::Pop3 {
            // POP3 has no server APPEND - file a local copy into the Sent folder.
            let _ = crate::local::ensure_pop3_local_folders(self.db.as_ref(), &acc).await;
            if let Some(sent) = find_sent_folder(&self.db, acc.id).await {
                if let Err(e) = self.store_local_sent(&acc, &sent, draft, &raw).await {
                    warn!(target: "imt-sync::engine", "store local Sent copy failed: {}", e);
                }
            }
        } else if let Some(sent) = find_sent_folder(&self.db, acc.id).await {
            let provider = imap_provider_for(&acc);
            let mut backend = crate::backend::make_backend(&acc, provider);
            match backend.connect().await {
                Ok(()) => {
                    if let Err(e) = backend.append(&sent.path, &raw, &[Flag::Seen]).await {
                        warn!(target: "imt-sync::engine", "append to Sent failed: {}", e);
                    }
                    // Trigger a sync so the new sent message appears.
                    let _ = self.tx.send(SyncEvent::SyncStarted {
                        account_id: acc.id,
                        folder_id: Some(sent.id),
                    });
                    let _ = backend.disconnect().await;
                }
                Err(e) => warn!(target: "imt-sync::engine", "append connect failed: {}", e),
            }
        }

        DraftRepo::new(self.db.pool()).delete(draft.id).await?;
        Ok(())
    }

    /// Move a message to another folder. Persists the move locally as well.
    pub async fn move_message(&self, message_id: MessageId, dest_folder_id: FolderId) -> Result<()> {
        let msg_repo = MessageRepo::new(self.db.pool());
        let folder_repo = FolderRepo::new(self.db.pool());
        let msg = msg_repo.get(message_id).await?;
        let src_folder = folder_repo.get(msg.folder_id).await?;
        let dst_folder = folder_repo.get(dest_folder_id).await?;
        let acc = AccountRepo::new(self.db.pool()).get(msg.account_id).await?;
        let was_unread = !msg.flags.contains(&Flag::Seen);

        // POP3 has no server-side folders, so a move (incl. delete-to-Trash) is a
        // purely local operation between local folders.
        if acc.imap.protocol == IncomingProtocol::Pop3 {
            return self.move_local(&acc, msg, src_folder, dst_folder).await;
        }

        let provider = imap_provider_for(&acc);
        let mut backend = crate::backend::make_backend(&acc, provider);
        backend.connect().await?;
        backend.move_uid(&src_folder.path, msg.uid.0, &dst_folder.path).await?;
        let _ = backend.disconnect().await;

        if let Err(e) = msg_repo.delete_by_uid(src_folder.id, msg.uid).await {
            tracing::warn!(target: "imt-sync::engine", "delete_by_uid after move failed: {} - scheduling resync", e);
            // Queue a background resync to reconcile state. We can't do it inline
            // without recursion concerns, so just log and let next IDLE/refresh handle it.
            let _ = self.tx.send(SyncEvent::SyncFinished { account_id: msg.account_id, folder_id: Some(src_folder.id) });
            return Err(e.into());
        }
        let _ = self.tx.send(SyncEvent::MessageRemoved {
            folder_id: src_folder.id,
            uid: msg.uid,
        });

        // Refresh stored counts so the sidebar reflects the move immediately,
        // even for folders the user hasn't opened yet.
        if let Ok((src_total, src_unread)) = count_folder(&msg_repo, src_folder.id).await {
            let _ = folder_repo.update_counts(src_folder.id, src_total, src_unread).await;
            let _ = self.tx.send(SyncEvent::FolderCountsChanged {
                folder_id: src_folder.id,
                total: src_total,
                unread: src_unread,
            });
        }
        if let Ok((dst_total_db, dst_unread_db)) = count_folder(&msg_repo, dst_folder.id).await {
            // The moved message isn't in the dst DB yet (IMAP MOVE happened
            // server-side; we resync the folder later). Add the in-flight one.
            let dst_total = dst_total_db.saturating_add(1);
            let dst_unread = if was_unread { dst_unread_db.saturating_add(1) } else { dst_unread_db };
            let _ = folder_repo.update_counts(dst_folder.id, dst_total, dst_unread).await;
            let _ = self.tx.send(SyncEvent::FolderCountsChanged {
                folder_id: dst_folder.id,
                total: dst_total,
                unread: dst_unread,
            });
        }
        Ok(())
    }

    /// File a local copy of a just-sent message into a POP3 account's local Sent
    /// folder (POP3 has no server APPEND). Persists the body so it is readable.
    async fn store_local_sent(
        &self,
        acc: &Account,
        sent: &Folder,
        draft: &Draft,
        raw: &[u8],
    ) -> Result<()> {
        let folder_repo = FolderRepo::new(self.db.pool());
        let msg_repo = MessageRepo::new(self.db.pool());
        let folder = folder_repo.get(sent.id).await.unwrap_or_else(|_| sent.clone());
        let uid = folder.uid_next.max(1);

        let attachments: Vec<Attachment> = draft
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                size: a.size,
                part_id: i.to_string(),
                content_id: None,
                inline: false,
                temp_path: Some(a.path.clone()),
            })
            .collect();
        let has_attachments = !attachments.is_empty();
        let body = MessageBody {
            text_plain: Some(draft.body_text.clone()),
            text_html: None,
            attachments,
        };
        let headers = MessageHeaders {
            rfc_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            from: vec![draft.from.clone()],
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            reply_to: Vec::new(),
            subject: draft.subject.clone(),
            date: Utc::now(),
        };
        let msg = Message {
            id: MessageId::new(),
            account_id: acc.id,
            folder_id: folder.id,
            thread_id: None,
            uid: Uid(uid),
            headers,
            flags: vec![Flag::Seen],
            size: raw.len() as u64,
            body: Some(body),
            has_attachments,
            snippet: crate::snippet::make_snippet(&draft.body_text, 256),
            internal_date: Utc::now(),
        };
        let mid = msg.id;
        // upsert_envelope persists the body fields too (has_body=1) since body is Some.
        msg_repo.upsert_envelope(&msg).await?;
        let updated = Folder {
            uid_next: uid + 1,
            message_count: folder.message_count.saturating_add(1),
            ..folder.clone()
        };
        folder_repo.upsert(&updated).await?;
        let _ = self.tx.send(SyncEvent::MessageAdded { folder_id: folder.id, message_id: mid });
        let _ = self.tx.send(SyncEvent::FolderCountsChanged {
            folder_id: folder.id,
            total: updated.message_count,
            unread: updated.unread_count,
        });
        Ok(())
    }

    /// Move a message between a POP3 account's local folders (e.g. Inbox ->
    /// Trash on delete). No server traffic: the row is copied into the
    /// destination with a fresh local uid and removed from the source. If the
    /// body has not been downloaded yet it is fetched first so the moved copy is
    /// self-contained (the maildrop sequence number stops being valid once the
    /// row leaves the Inbox).
    async fn move_local(
        &self,
        acc: &Account,
        msg: Message,
        src_folder: Folder,
        dst_folder: Folder,
    ) -> Result<()> {
        let msg_repo = MessageRepo::new(self.db.pool());
        let folder_repo = FolderRepo::new(self.db.pool());

        let mut moved = msg.clone();
        if moved.body.is_none() {
            let provider = imap_provider_for(acc);
            let mut backend = crate::backend::make_backend(acc, provider);
            if backend.connect().await.is_ok() {
                if let Ok(body) = backend.fetch_body(&src_folder.path, moved.uid.0).await {
                    moved.body = Some(body);
                }
                let _ = backend.disconnect().await;
            }
        }

        let dst = folder_repo.get(dst_folder.id).await.unwrap_or_else(|_| dst_folder.clone());
        let new_uid = dst.uid_next.max(1);
        moved.id = MessageId::new();
        moved.folder_id = dst.id;
        moved.uid = Uid(new_uid);
        msg_repo.upsert_envelope(&moved).await?;
        msg_repo.delete_by_uid(src_folder.id, msg.uid).await?;

        let dst_updated = Folder { uid_next: new_uid + 1, ..dst.clone() };
        folder_repo.upsert(&dst_updated).await?;

        let _ = self.tx.send(SyncEvent::MessageRemoved { folder_id: src_folder.id, uid: msg.uid });
        let _ = self.tx.send(SyncEvent::MessageAdded { folder_id: dst.id, message_id: moved.id });
        if let Ok((t, u)) = count_folder(&msg_repo, src_folder.id).await {
            let _ = folder_repo.update_counts(src_folder.id, t, u).await;
            let _ = self.tx.send(SyncEvent::FolderCountsChanged { folder_id: src_folder.id, total: t, unread: u });
        }
        if let Ok((t, u)) = count_folder(&msg_repo, dst.id).await {
            let _ = folder_repo.update_counts(dst.id, t, u).await;
            let _ = self.tx.send(SyncEvent::FolderCountsChanged { folder_id: dst.id, total: t, unread: u });
        }
        Ok(())
    }

    /// Hard-delete every message in `folder` by issuing IMAP `STORE \Deleted`
    /// for all UIDs and EXPUNGE-ing. Clears local state too. Intended for the
    /// Trash folder; the caller is responsible for that policy.
    pub async fn empty_trash(&self, folder_id: FolderId) -> Result<()> {
        let msg_repo = MessageRepo::new(self.db.pool());
        let folder_repo = FolderRepo::new(self.db.pool());
        let folder = folder_repo.get(folder_id).await?;
        let acc = AccountRepo::new(self.db.pool()).get(folder.account_id).await?;

        // POP3 Trash is a local-only folder; never issue server DELE/EXPUNGE
        // (that would wipe the maildrop). Just clear the local rows.
        if acc.imap.protocol != IncomingProtocol::Pop3 {
            let provider = imap_provider_for(&acc);
            let mut backend = crate::backend::make_backend(&acc, provider);
            backend.connect().await?;
            backend.expunge_folder(&folder.path).await?;
            let _ = backend.disconnect().await;
        }

        msg_repo.delete_by_folder(folder_id).await?;
        let _ = folder_repo.update_counts(folder_id, 0, 0).await;
        let _ = self.tx.send(SyncEvent::FolderCountsChanged {
            folder_id,
            total: 0,
            unread: 0,
        });
        Ok(())
    }

    /// Set or clear a flag on a message. Contacts the IMAP server, updates the
    /// DB, and emits `MessageFlagsChanged` so the snapshot reflects the change.
    pub async fn set_flag(&self, message_id: MessageId, flag: Flag, add: bool) -> Result<()> {
        let msg_repo = MessageRepo::new(self.db.pool());
        let msg = msg_repo.get(message_id).await?;
        let folder = FolderRepo::new(self.db.pool()).get(msg.folder_id).await?;
        let acc = AccountRepo::new(self.db.pool()).get(msg.account_id).await?;

        let provider = imap_provider_for(&acc);
        let mut backend = crate::backend::make_backend(&acc, provider);
        backend.connect().await?;

        let (add_v, rem_v): (Vec<Flag>, Vec<Flag>) = if add {
            (vec![flag.clone()], Vec::new())
        } else {
            (Vec::new(), vec![flag.clone()])
        };
        backend.set_flags(&folder.path, msg.uid.0, &add_v, &rem_v).await?;
        let _ = backend.disconnect().await;

        let mut updated_flags = msg.flags.clone();
        if add {
            if !updated_flags.contains(&flag) {
                updated_flags.push(flag);
            }
        } else {
            updated_flags.retain(|f| f != &flag);
        }
        let mut updated_msg = msg;
        updated_msg.flags = updated_flags.clone();
        msg_repo.upsert_envelope(&updated_msg).await?;

        let _ = self.tx.send(SyncEvent::MessageFlagsChanged {
            message_id,
            flags: updated_flags,
        });
        Ok(())
    }

    /// Build the RFC 822 for a draft and APPEND it to the account's Drafts folder.
    pub async fn save_draft_to_imap(&self, draft: &Draft) -> Result<()> {
        let acc = AccountRepo::new(self.db.pool()).get(draft.account_id).await?;
        let attachments = load_attachments(&draft.attachments).await?;
        let build = BuildDraft {
            from: draft.from.clone(),
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            subject: draft.subject.clone(),
            body_text: draft.body_text.clone(),
            attachments,
            in_reply_to: None,
            references: Vec::new(),
        };
        let raw = build_rfc822(&build)?;

        let folders = FolderRepo::new(self.db.pool()).list_by_account(acc.id).await?;
        let drafts_folder = folders.iter()
            .find(|f| f.role == FolderRole::Drafts)
            .or_else(|| folders.iter().find(|f| f.path.eq_ignore_ascii_case("Drafts")));

        if let Some(folder) = drafts_folder {
            let provider = imap_provider_for(&acc);
            let mut backend = crate::backend::make_backend(&acc, provider);
            match backend.connect().await {
                Ok(()) => {
                    if let Err(e) = backend.append(&folder.path, &raw, &[Flag::Seen]).await {
                        warn!(target: "imt-sync::engine", "append to Drafts failed: {}", e);
                    }
                    let _ = backend.disconnect().await;
                    // Trigger a sync of the Drafts folder so it appears in the list.
                    let _ = self.tx.send(SyncEvent::SyncStarted { account_id: acc.id, folder_id: Some(folder.id) });
                }
                Err(e) => warn!(target: "imt-sync::engine", "draft append connect failed: {}", e),
            }
        }
        Ok(())
    }

    /// Cancel every running worker and wait for them to exit.
    pub async fn shutdown(&self) -> Result<()> {
        let mut tasks = self.tasks.lock().await;
        for (_, t) in tasks.drain() {
            t.cancel();
            let _ = t.handle.await;
        }
        Ok(())
    }

    async fn spawn_task(&self, account: Account) {
        let cancel = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        let ctx = AccountTaskCtx {
            db: Arc::clone(&self.db),
            tx: self.tx.clone(),
            cancel: Arc::clone(&cancel),
            account: account.clone(),
            skip_folders: Arc::clone(&self.skip_folders),
            cancelled: Arc::clone(&cancelled),
        };
        let id = account.id;
        let handle = tokio::spawn(async move { run_account_task(ctx).await });
        let mut tasks = self.tasks.lock().await;
        if let Some(prev) = tasks.insert(
            id,
            AccountTask {
                cancel: Arc::clone(&cancel),
                cancelled,
                handle,
            },
        ) {
            prev.cancel();
            let _ = prev.handle.await;
        }
    }
}

async fn load_attachments(
    drafts: &[imt_core::draft::DraftAttachment],
) -> Result<Vec<DraftAttachmentRef>> {
    let mut out = Vec::with_capacity(drafts.len());
    for a in drafts {
        let bytes = tokio::fs::read(&a.path)
            .await
            .map_err(|e| SyncError::Other(format!("read attachment {}: {}", a.filename, e)))?;
        out.push(DraftAttachmentRef {
            filename: a.filename.clone(),
            mime: a.mime_type.clone(),
            bytes,
        });
    }
    Ok(out)
}

async fn find_sent_folder(db: &Db, account_id: AccountId) -> Option<imt_core::Folder> {
    let repo = FolderRepo::new(db.pool());
    let folders = repo.list_by_account(account_id).await.ok()?;
    folders
        .iter()
        .find(|f| f.role == FolderRole::Sent)
        .or_else(|| {
            folders
                .iter()
                .find(|f| f.path.eq_ignore_ascii_case("Sent") || f.path.contains("Sent"))
        })
        .cloned()
}

/// Count total and unread messages currently stored locally for a folder.
async fn count_folder(repo: &MessageRepo<'_>, folder_id: FolderId) -> Result<(u32, u32)> {
    // 10_000 is well above any folder we expect to display; if it ever isn't,
    // the next full sync will reset counts authoritatively from the server.
    let msgs = repo.list_by_folder(folder_id, 10_000, 0).await?;
    let total = msgs.len() as u32;
    let unread = msgs.iter().filter(|m| !m.flags.contains(&Flag::Seen)).count() as u32;
    Ok((total, unread))
}

#[allow(dead_code)]
fn _unused_keep(_: &Address) {}
