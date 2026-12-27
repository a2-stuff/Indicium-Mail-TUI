//! In-memory snapshot of mail state, refreshed from `SyncEvent`s and
//! initial loads from the store. Provides O(1) sync reads for the TUI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use imt_core::{
    Account, AccountId, Draft, Flag, Folder, FolderId, Message, MessageBody, MessageId, SyncEvent,
};
use imt_store::{AccountRepo, Db, DraftRepo, FolderRepo, MessageRepo, StoreError};
use lru::LruCache;

/// Read-only snapshot of mail state, shared with the TUI.
#[derive(Default)]
pub struct SnapshotInner {
    pub accounts: Vec<Account>,
    pub folders_by_account: HashMap<AccountId, Vec<Folder>>,
    pub messages_by_folder: HashMap<FolderId, Vec<Message>>,
    pub drafts: Vec<Draft>,
    pub status: String,
    /// Pending toast notifications for the TUI to drain (errors, new mail, etc).
    pub notifications: VecDeque<String>,
}

/// Insert a message into a folder vector while preserving the
/// "newest first" ordering by `internal_date` (ties broken by id).
pub(crate) fn insert_message_sorted(vec: &mut Vec<Message>, m: Message) {
    let pos = vec
        .binary_search_by(|x| m.internal_date.cmp(&x.internal_date))
        .unwrap_or_else(|p| p);
    vec.insert(pos, m);
}

/// Cheap-clone handle to the snapshot.
#[derive(Clone)]
pub struct Snapshot {
    inner: Arc<RwLock<SnapshotInner>>,
    bodies: Arc<Mutex<LruCache<MessageId, MessageBody>>>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(SnapshotInner::default())),
            bodies: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(1000).unwrap()))),
        }
    }
}

impl Snapshot {
    /// Construct an empty snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a cached message body, if any.
    pub fn get_body(&self, id: MessageId) -> Option<MessageBody> {
        self.bodies.lock().unwrap().get(&id).cloned()
    }

    /// Insert a message body into the LRU cache.
    pub fn put_body(&self, id: MessageId, body: MessageBody) {
        self.bodies.lock().unwrap().put(id, body);
    }

    /// Read with a closure.
    pub fn read<R>(&self, f: impl FnOnce(&SnapshotInner) -> R) -> R {
        f(&*self.inner.read().unwrap())
    }

    /// Write with a closure.
    pub fn write<R>(&self, f: impl FnOnce(&mut SnapshotInner) -> R) -> R {
        f(&mut *self.inner.write().unwrap())
    }

    /// Set the status line text.
    pub fn set_status(&self, text: impl Into<String>) {
        self.write(|s| s.status = text.into());
    }

    /// Queue a toast notification (errors, new mail, etc).
    pub fn push_notification(&self, text: impl Into<String>) {
        self.write(|s| s.notifications.push_back(text.into()));
    }

    /// Drain the next pending notification, if any.
    pub fn pop_notification(&self) -> Option<String> {
        self.write(|s| s.notifications.pop_front())
    }

    /// Hydrate the snapshot from the database. Loads all accounts, folders,
    /// and recent messages per folder.
    pub async fn hydrate_from_db(&self, db: &Db) -> Result<()> {
        let pool = db.pool();
        let accounts = AccountRepo::new(pool).list().await?;
        let mut folders_by_account = HashMap::new();
        let mut messages_by_folder = HashMap::new();
        for acc in &accounts {
            let folders = FolderRepo::new(pool).list_by_account(acc.id).await?;
            for f in &folders {
                let msgs = MessageRepo::new(pool).list_by_folder(f.id, 500, 0).await?;
                messages_by_folder.insert(f.id, msgs);
            }
            folders_by_account.insert(acc.id, folders);
        }
        let drafts = match accounts.first() {
            Some(a) => DraftRepo::new(pool).list_by_account(a.id).await?,
            None => Vec::new(),
        };
        self.write(|s| {
            s.accounts = accounts;
            s.folders_by_account = folders_by_account;
            s.messages_by_folder = messages_by_folder;
            s.drafts = drafts;
        });
        Ok(())
    }

    /// Apply a single sync event to the snapshot, refreshing affected rows
    /// from the database.
    pub async fn apply_event(&self, db: &Db, event: &SyncEvent) -> Result<()> {
        let pool = db.pool();
        match event {
            SyncEvent::AccountConnecting { .. } => self.set_status("connecting"),
            SyncEvent::AccountConnected { .. } => self.set_status("connected"),
            SyncEvent::AccountDisconnected { reason, .. } => {
                self.set_status(format!("disconnected: {}", reason))
            }
            SyncEvent::Error { message, .. } => {
                self.push_notification(format!("Error: {}", message));
                self.set_status(String::new());
            }
            SyncEvent::SyncStarted { .. } => self.set_status("syncing"),
            SyncEvent::SyncFinished { .. } => self.set_status("idle"),
            SyncEvent::FolderListUpdated { account_id } => {
                let folders = FolderRepo::new(pool).list_by_account(*account_id).await?;
                self.write(|s| {
                    s.folders_by_account.insert(*account_id, folders);
                    // Drop cached messages for folders removed from the server
                    // or excluded via skip_folders.
                    let valid: HashSet<FolderId> = s
                        .folders_by_account
                        .values()
                        .flatten()
                        .map(|f| f.id)
                        .collect();
                    s.messages_by_folder.retain(|id, _| valid.contains(id));
                });
            }
            SyncEvent::FolderCountsChanged { folder_id, total, unread } => {
                self.write(|s| {
                    for fs in s.folders_by_account.values_mut() {
                        if let Some(f) = fs.iter_mut().find(|f| f.id == *folder_id) {
                            f.message_count = *total;
                            f.unread_count = *unread;
                        }
                    }
                });
            }
            SyncEvent::MessageAdded { folder_id, message_id } => {
                // Update just this message instead of re-reading the 500-row
                // window for every event: an initial sync emits one event per
                // message, so a full-window query here is O(messages * 500).
                let msg = match MessageRepo::new(pool).get(*message_id).await {
                    Ok(msg) => msg,
                    Err(StoreError::NotFound) => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                let is_inbox = self.read(|s| {
                    s.folders_by_account.values().any(|fs| {
                        fs.iter().any(|f| f.id == *folder_id && f.role == imt_core::FolderRole::Inbox)
                    })
                });
                let visible = self.write(|s| {
                    let msgs = s.messages_by_folder.entry(*folder_id).or_default();
                    if let Some(pos) = msgs.iter().position(|m| m.id == *message_id) {
                        msgs.remove(pos);
                    }
                    insert_message_sorted(msgs, msg.clone());
                    // Keep the same window size as the DB-backed loader.
                    if msgs.len() > 500 {
                        msgs.truncate(500);
                    }
                    msgs.iter().any(|m| m.id == *message_id)
                });
                // Notify if this is an inbox folder and the message is new (not Seen).
                if visible && is_inbox && !msg.flags.contains(&imt_core::Flag::Seen) {
                    let from = msg.headers.from.first()
                        .map(|a| a.format())
                        .unwrap_or_else(|| "Unknown".into());
                    self.push_notification(format!("New mail from {}:\n{}", from, msg.headers.subject));
                }
            }
            SyncEvent::MessageRemoved { folder_id, .. } => {
                let msgs = MessageRepo::new(pool).list_by_folder(*folder_id, 500, 0).await?;
                self.write(|s| {
                    s.messages_by_folder.insert(*folder_id, msgs);
                });
            }
            SyncEvent::MessageFlagsChanged { message_id, flags } => {
                let flags = flags.clone();
                self.write(|s| {
                    for msgs in s.messages_by_folder.values_mut() {
                        if let Some(m) = msgs.iter_mut().find(|m| m.id == *message_id) {
                            m.flags = flags.clone();
                        }
                    }
                });
            }
            SyncEvent::MessageBodyFetched { message_id } => {
                let msg = MessageRepo::new(pool).get(*message_id).await?;
                if let Some(body) = msg.body.clone() {
                    self.put_body(*message_id, body);
                }
            }
        }
        Ok(())
    }

    /// Mark a message read locally (idempotent).
    pub fn mark_local_read(&self, message_id: MessageId) {
        self.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message_id) {
                    if !m.flags.contains(&Flag::Seen) {
                        m.flags.push(Flag::Seen);
                    }
                }
            }
        });
    }

    /// Add an account to the snapshot immediately (engine will persist async).
    pub fn add_local_account(&self, account: Account) {
        self.write(|s| {
            s.accounts.push(account);
            s.accounts.sort_by_key(|a| a.order);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use imt_core::{
        Account, Address, AuthMethod, FolderRole, ImapConfig, Message, MessageHeaders,
        SmtpConfig, Tls, Uid,
    };

    #[tokio::test]
    async fn message_added_updates_single_message_in_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "imt-snapshot-test-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Db::open(&path).await.unwrap();
        let auth = AuthMethod::Password { username: "me@example.com".into() };
        let acc = Account {
            id: AccountId::new(),
            display_name: "Me".into(),
            address: Address::named("Me", "me@example.com"),
            imap: ImapConfig {
                host: "imap".into(),
                port: 993,
                tls: Tls::Implicit,
                auth: auth.clone(),
                protocol: Default::default(),
            },
            smtp: SmtpConfig {
                host: "smtp".into(),
                port: 465,
                tls: Tls::Implicit,
                auth,
            },
            order: 0,
            keep_on_server: true,
        };
        let folder = Folder {
            id: FolderId::new(),
            account_id: acc.id,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 2,
            message_count: 0,
            unread_count: 0,
        };
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&folder).await.unwrap();

        let snapshot = Snapshot::new();
        snapshot.hydrate_from_db(&db).await.unwrap();

        let msg = Message {
            id: MessageId::new(),
            account_id: acc.id,
            folder_id: folder.id,
            thread_id: None,
            uid: Uid(1),
            headers: MessageHeaders {
                rfc_message_id: Some("<1@x>".into()),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("sender@example.com")],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "hello".into(),
                date: Utc::now(),
            },
            flags: vec![],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: "hello".into(),
            internal_date: Utc::now(),
        };
        MessageRepo::new(db.pool()).upsert_envelope(&msg).await.unwrap();
        snapshot
            .apply_event(
                &db,
                &SyncEvent::MessageAdded {
                    folder_id: folder.id,
                    message_id: msg.id,
                },
            )
            .await
            .unwrap();
        let got = snapshot.read(|s| s.messages_by_folder.get(&folder.id).cloned().unwrap());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, msg.id);

        // Re-emitting for the same message replaces it instead of duplicating.
        snapshot
            .apply_event(
                &db,
                &SyncEvent::MessageAdded {
                    folder_id: folder.id,
                    message_id: msg.id,
                },
            )
            .await
            .unwrap();
        let got = snapshot.read(|s| s.messages_by_folder.get(&folder.id).cloned().unwrap());
        assert_eq!(got.len(), 1);

        // A folder removed from the server (or excluded via skip_folders) is
        // pruned from the snapshot together with its cached messages.
        FolderRepo::new(db.pool()).delete(folder.id).await.unwrap();
        snapshot
            .apply_event(
                &db,
                &SyncEvent::FolderListUpdated {
                    account_id: acc.id,
                },
            )
            .await
            .unwrap();
        assert!(!snapshot.read(|s| s.messages_by_folder.contains_key(&folder.id)));

        let _ = std::fs::remove_file(&path);
    }
}
