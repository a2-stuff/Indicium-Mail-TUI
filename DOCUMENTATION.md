# Indicium Mail TUI - Documentation

## Architecture

```
+--------------------------------------------------+
|                      imt (bin)                   |
|        clap subcommands, logging, bootstrap      |
+----+--------------------------+------------------+
     |                          |
+----v---------+   +------------v------+
|   imt-tui    |   |  Snapshot adapter |
|  (Ratatui)   |<->|  + command_worker |
+--------------+   +-----+-------------+
                         |
                +--------v---------+
                |    imt-sync      |
                |  per-account     |
                |   workers + IDLE |
                +--+---------+-----+
                   |         |
          +--------v--+   +--v---------+
          | imt-net   |   |  imt-store |
          | IMAP/SMTP |   |  SQLite    |
          | OAuth2    |   |  + FTS5    |
          +-----------+   +------------+

                 imt-core (shared types)
```

## Crates

### `imt-core`
Pure data types: `Account`, `Folder`, `Message`, `Thread`, `Draft`, `Address`, `Flag`, `SyncEvent`, `NewAccountForm`, `OAuthProvider`. No I/O. No async. Every other crate depends on this.

`OAuthProvider` variants: `Google`, `Microsoft { tenant }`, `Yahoo`, `Custom { auth_url, token_url, scope }`.

- `IncomingProtocol` enum (`Imap` default / `Pop3`) selects the receiving protocol. It lives on `ImapConfig` (`protocol`, `#[serde(default)]`) so it round-trips through the serialized `imap_json` column with **no DB migration** - old rows deserialize as `Imap`. `NewAccountForm` carries a matching `incoming_protocol`. `IncomingProtocol::default_tls_port()` returns 993 (IMAP) / 995 (POP3). SMTP is always used for sending regardless of the incoming protocol.
- `Account` / `NewAccountForm` carry `keep_on_server: bool` (default `true`, `#[serde(default)]`). When `false`, a message is removed from the server once its body has been downloaded locally ("do not leave a copy"); the local copy is kept. This pairs naturally with a POP3 account but works for IMAP too.
- `Message` carries `has_attachments: bool` (`#[serde(default)]`), set at envelope-sync from the server `BODYSTRUCTURE` (or a Content-Type header heuristic) so the list can show a 📎 marker without downloading the body, and corrected to the exact value once the full body is fetched.

### `imt-store`
SQLite persistence layer (sqlx + migrations).

- WAL journal mode, foreign keys on, 5s busy timeout
- Tables: `accounts`, `folders`, `messages`, `threads`, `drafts`, `folder_attachment_scan` + FTS5 `messages_fts`
- Repos: `AccountRepo`, `FolderRepo`, `MessageRepo`, `DraftRepo`, `SearchRepo`
- Migrations (applied in lexical order, recorded idempotently): `idx_messages_folder_date` on `(folder_id, internal_date DESC)` + FTS5 triggers (0001-0003), `messages.has_attachments` column (0004), `folder_attachment_scan` table tracking the one-time per-folder attachment rescan (0005), `accounts.keep_on_server` column defaulting to 1 (0006)
- `secrets` module: file storage at `~/.local/share/indicium-mail-tui/secrets/<id>:<kind>` (0600). Set `IMT_USE_KEYRING=1` to route through the OS keyring instead. Keys stored per account: `imap_password`, `smtp_password`, `oauth_access_token`, `oauth_access_expiry`, `oauth_refresh_token`, `oauth_client_secret`.

### `imt-net`
Protocol adapters behind the `MailBackend` async trait.

- `ImapBackend`: connect (implicit TLS / STARTTLS / plain), folder list, fetch envelopes (incl. `BODYSTRUCTURE` for attachment detection without downloading parts), fetch body, append, set flags, `move_uid`, `expunge_folder`, `delete_uid` (single-message removal: `UID STORE \Deleted` then a targeted `UID EXPUNGE` where the server advertises UIDPLUS, otherwise a folder `EXPUNGE`), RFC 2177 IDLE push (auto-renewed every 28 minutes; falls back to 30s STATUS poll on servers without IDLE). At connect time it probes capabilities once for `IDLE` / `MOVE` / `UIDPLUS`. XOAUTH2 SASL wired in for OAuth2 accounts. Logs a `WARN` when connecting in `Tls::None` plaintext mode.
- `Pop3Backend`: a hand-rolled POP3 (RFC 1939) adapter implementing the same `MailBackend` trait. Connect supports implicit TLS, STLS (STARTTLS), and plain; auth via `USER`/`PASS` or `AUTH XOAUTH2`. It models the maildrop as a single `INBOX` folder; message identity is the per-session sequence number; `STAT`/`LIST`/`UIDL`/`TOP`/`RETR`/`DELE`/`QUIT` map to the trait. `fetch_envelopes` uses `TOP n 0` for headers (RETR fallback) and reuses the IMAP header/body parsers. There are no server-side flags (`set_flags` is a no-op) and no folders (`append`/`move_uid` return errors). `delete_uid` issues `DELE` (committed by the `QUIT` on disconnect, driving the "do not leave a copy" path). POP3 has no IDLE, so `idle()` returns a polling handle that re-checks `STAT` every 60s and raises an `Exists` event when the count changes (this also keeps the connection's autologout timer from firing). Logs a `WARN` when connecting in `Tls::None` plaintext mode.
- `SmtpSender`: lettre-based SMTP with the same TLS modes. XOAUTH2 SASL for OAuth2 accounts. Logs a `WARN` when sending over `Tls::None`.
- `oauth`: Authorization Code + PKCE (RFC 7636) + Refresh flow with CSRF state.
  - Providers: Google (`accounts.google.com`), Microsoft 365 (`login.microsoftonline.com/<tenant>`), Yahoo (`api.login.yahoo.com`), Custom (arbitrary endpoints).
  - `OAuthFlow::authorize_url(redirect_uri, login_hint)` - returns `(Url, PkceVerifier, CsrfToken)`. The TUI delegates here instead of building auth URLs inline.
  - `OAuthFlow::exchange_code()` - trades authorization code + PKCE verifier for access/refresh tokens via HTTP POST.
  - `OAuthFlow::refresh()` - silently exchanges a refresh token for a new access token.
  - `xoauth2_token()` - builds the base64-encoded XOAUTH2 SASL string for IMAP/SMTP authentication.

### `imt-sync`
Event-driven sync engine.

- `backend.rs`: `make_backend(&account, provider) -> Box<dyn MailBackend>` selects `ImapBackend` or `Pop3Backend` from `account.imap.protocol`. The engine and per-account worker are protocol-agnostic - they hold a `Box<dyn MailBackend>` and the account_task helpers take `&mut dyn MailBackend`, so POP3 flows through the exact same sync/idle/fetch pipeline as IMAP (POP3 just exposes one `INBOX` folder and a polling `idle()`).
- `local.rs`: POP3 has no server folders, so `ensure_pop3_local_folders(db, account)` materialises local-only **Sent / Drafts / Trash** folders for POP3 accounts (idempotent; no-op for IMAP). The worker calls it before connect so they appear even if the server is unreachable, and `send` calls it before filing a Sent copy. These local folders are never returned by `Pop3Backend::list_folders`, so the sync loop never tries to fetch them from the server. The engine handles them specially for POP3: `send` files a local Sent copy (`store_local_sent`, persists the body) instead of an IMAP `APPEND`; `move_message`/delete is a purely local row move (`move_local` - copies into the destination with a fresh local uid, fetching the body first if needed since the maildrop sequence number stops being valid once the row leaves the Inbox); `empty_trash` just clears the local rows (never a server `DELE`/`EXPUNGE`).
- `SyncEngine` owns per-account async workers, each:
  1. calls `ensure_fresh_tokens()` to refresh OAuth2 access tokens if within 60 seconds of expiry
  2. connects (emits `AccountConnecting`/`AccountConnected`)
  3. lists folders, persists, emits `FolderListUpdated`
  4. for each folder: select, fetch envelopes for new UIDs, persist, emit `MessageAdded`. The first sync of each folder forces a full UID rescan (regardless of `last_uid_next`) so messages that pre-date attachment detection get `has_attachments` set from `BODYSTRUCTURE`; the folder is then marked scanned in `folder_attachment_scan`. Neither sync path deletes local rows for messages that have vanished from the server.
  5. enters IDLE on the inbox; on `EXISTS`/`EXPUNGE`/`FETCH` re-syncs and re-enters
- Exponential backoff (5s -> 5min) on connection errors
- `password.rs`: `imap_provider_for(&account)` and `smtp_provider_for(&account)` return auth-method-aware `PasswordProvider` closures (load `imap_password` for password accounts, `oauth_access_token` for OAuth2 accounts); `ensure_fresh_tokens()` handles silent token refresh - missing or malformed `oauth_access_expiry` is treated as expired (forces refresh); a missing refresh token returns an explicit `"please re-authenticate the account"` error.
- `move_message`: on server move success but DB delete failure, the error propagates to the caller and a `SyncFinished` event is emitted to schedule reconciliation. After a successful move, recomputes total/unread counts for both the source and destination folder from the local message table, persists them via `FolderRepo::update_counts`, and emits `FolderCountsChanged` for each so the sidebar reflects the move in every folder immediately (not only the one currently loaded).
- `empty_trash(folder_id)`: marks every UID in the folder `\Deleted` via the new `MailBackend::expunge_folder` method (IMAP `UID STORE 1:* +FLAGS \Deleted` + `EXPUNGE`), then calls `MessageRepo::delete_by_folder` and emits `FolderCountsChanged { total: 0, unread: 0 }`. The TUI binds this to `Shift+E` and refuses to run unless the current folder's role is `Trash`.
- `send`: relies on the next folder sync to fetch the canonical Sent envelope from IMAP rather than inserting a `UID(0)` stub locally - eliminates the duplicate-row bug after a transient DB error.
- `fetch_body`: downloads and persists the body, then - if the account has `keep_on_server == false` - calls `MailBackend::delete_uid` to remove the message from the server. The local copy is kept (the sync paths never purge vanished messages, so it still shows in the client); a deletion failure is logged and leaves the copy on the server.
- Public methods: `add_account(account, password, oauth_exchange)`, `update_account`, `remove_account`, `sync_folder`, `fetch_body`, `send`, `move_message`, `empty_trash`, `shutdown`

`OAuthExchange` (in `engine.rs`): `{ client_id, client_secret, code, verifier, redirect_uri }` - passed through from the TUI onboarding form when saving an OAuth2 account; the engine performs the async HTTP code exchange and stores resulting tokens in secrets.

### `imt-tui`
Ratatui application.

- `App` is the state machine; `run()` owns the terminal lifecycle
- `DataSource` trait is sync (zero-cost reads from a snapshot)
- `Mode` enum: `Normal`, `Compose`, `Help`, `Search`, `Onboarding`, `Settings`, `Accounts`, `Move`, `Info`, `FilePicker`, `AttachmentViewer`, `HtmlViewer`, `Thread`, `Menu`
- Components in `ui/`: `sidebar`, `list`, `reader`, `compose`, `onboarding`, `help`, `search`, `status`, `layout`, `attachment_viewer`, `menubar`, `thread`, `file_picker`, `move_modal`, `accounts`, `info`, `settings`, `toast`
- `App::tick()` runs every 250ms; pulls fresh state from the data source so background sync events become visible automatically

**Mouse**: the menu bar and all three panes are clickable. `App::handle_mouse` routes by the pane/menu rects stashed during `ui::draw` (`ui_menu` / `ui_sidebar` / `ui_list` / `ui_reader`). Clicking a top menu opens its dropdown or runs it; clicking a sidebar account toggles its expansion and a folder switches to it; clicking a message opens it in the reader; the scroll wheel scrolls the pane under the cursor. Pane dividers and the compose window remain drag-to-resize/move, and the layout persists.

**AI reply** (`ai.rs`): `Ctrl-G` in compose drafts/refines a reply via a local AI CLI (Claude/Gemini/Codex, chosen in Settings) in the background; `Ctrl-T` opens an instruction/context dialog first. The CLI runs in an isolated temp working directory with an `attachments/` subdir; any files the model writes there are auto-attached to the draft. For a brand-new compose (not a reply/forward) the background-selected message is ignored.

**Thread view** (`thread.rs`, `Mode::Thread`, key `t`): reconstructs the conversation on demand from RFC 822 references (`Message-ID` / `In-Reply-To` / `References`) across all loaded folders - grouping is by references only, never by subject. Messages with attachments are marked and openable in the attachment viewer.

**HTML viewer**: `App::open_html_viewer()` converts the selected HTML part to plain text using `html2text::from_read()` with a 120-character line width and stores it in `app.html_viewer: Option<(String, u16)>`. The `HtmlViewer` mode renders a scrollable modal; scroll offset is the `u16`.

**Attachment viewer**: `is_viewable(mime, filename)` returns true for text/*, common code and data file extensions (`.md`, `.txt`, `.rs`, `.py`, `.js`, `.ts`, `.json`, `.toml`, `.yaml`, `.csv`, `.log`, etc.) and false for binary MIME types regardless of filename. Text attachments are shown inline; binary files display their MIME type, size, and a save-to-disk prompt.

**Onboarding modal**: dynamically adapts its field layout based on the `use_oauth2` toggle on `OnboardingState`. Layout: Display name, Email, **Incoming protocol**, host/port/TLS, SMTP host/port/TLS, Username, Auth type, then either the OAuth2 fields (Client ID, Client Secret, auth URL display, Auth Code) or the Password field. The **Incoming protocol** field (`OnboardingField::Protocol`, toggled with `Space` or `←/→`) flips `OnboardingState::incoming_protocol` between IMAP and POP3; the host/port/TLS labels show the chosen protocol and, when the user hasn't manually edited the port, it snaps to that protocol's implicit-TLS default (993/995). All paths end with a **Keep copy on server** checkbox (`OnboardingField::KeepOnServer`, toggled with `Space` or `←/→`, default on) that maps to `Account::keep_on_server`. The modal is mouse-clickable: `render` records each field's rect into `App::ui_onboarding_fields`, and `App::mouse_onboarding_down` focuses the field under a click (text fields) or focuses-and-advances it (the protocol/auth-type/TLS/keep-on-server cyclers, which have no text cursor). The focused text field also shows a hardware cursor (`f.set_cursor_position`) so it is visibly active and clearly accepts typing. Tabbing to Auth Code triggers `ensure_oauth_url_generated()` which delegates to `imt_net::OAuthFlow::authorize_url(redirect_uri, login_hint)` - returning a (URL, PKCE verifier, CSRF state) triple - then spawns `xdg-open` to open the URL. The verifier and state are stored on `OnboardingState` and threaded through to `NewAccountForm` for code exchange. The same modal is reused for editing an existing account (prefilled from the stored `Account`).

### `imt`
Binary, integration layer.

- `Snapshot` (RwLock) caches accounts/folders/messages, hydrated from the DB at startup, kept fresh by a tokio task consuming `SyncEvent`s. `messages_by_folder` entries are kept pre-sorted by `internal_date DESC` at insert time via `insert_message_sorted`, so the TUI's per-tick reads avoid a sort.
- Message bodies live in a sibling `Arc<Mutex<lru::LruCache<MessageId, MessageBody>>>` capped at 1000 entries - prevents unbounded memory growth on long sessions.
- `SyncDataSource` implements `DataSource` against the snapshot for reads and a `Command` channel for writes. Optimistic snapshot mutations (move, toggle flag) only run *after* the engine command is successfully enqueued, so a closed channel never leaves the UI in an inconsistent state.
- `delete_message` returns an explicit error when no Trash folder is configured rather than silently dropping the local row.
- `command_worker` consumes `Command`s and dispatches to `SyncEngine`. `Command::AddAccount` carries an optional `OAuthExchange`; when present, the worker passes it to `engine.add_account()` for async token exchange.
- Account workers spawn in parallel at startup via `futures::future::join_all` (both `run_tui` and `run_mcp`).
- CLI subcommands handle account management without launching the TUI. `--imap-tls` / `--smtp-tls` reject invalid values at parse time (clap `value_parser`).

## Data flow

### Read path (TUI -> screen)
TUI calls a sync `DataSource` method -> `SyncDataSource` reads from `Snapshot` (RwLock, no I/O) -> returns to UI.

### Write path (TUI -> server)
TUI calls a write method (e.g. `send`) -> `SyncDataSource` posts a `Command` on an unbounded mpsc -> `command_worker` invokes `SyncEngine` -> engine talks to IMAP/SMTP -> emits `SyncEvent` on completion -> snapshot updater task writes back to snapshot -> next `App::tick()` picks it up -> UI re-renders.

### New mail (server -> TUI)
IMAP IDLE delivers `EXISTS` -> account_task ends IDLE, re-syncs the folder, emits `MessageAdded` -> snapshot updater inserts message rows -> next tick the TUI sees a new message in the snapshot and re-renders. No user interaction needed.

### OAuth2 add-account flow
1. User fills the onboarding form with Client ID, tabs to Auth Code
2. TUI generates PKCE verifier + challenge, builds auth URL, calls `xdg-open`
3. User approves in browser, copies `?code=` value from redirect URL
4. User pastes code, presses `Ctrl-S`
5. `OnboardingState::to_form()` produces a `NewAccountForm` with OAuth2 fields populated
6. `SyncDataSource::add_account()` posts `Command::AddAccount { account, password: "", oauth_exchange: Some(...) }`
7. `command_worker` calls `engine.add_account(account, "", Some(exchange))`
8. Engine calls `OAuthFlow::exchange_code()` over HTTPS, stores `oauth_access_token`, `oauth_access_expiry`, `oauth_refresh_token`, `oauth_client_secret` in secrets
9. Account worker starts; before each connection `ensure_fresh_tokens()` auto-refreshes if needed

## Configuration

`~/.config/indicium-mail-tui/config.toml` (loaded if present, ignored otherwise):

```toml
[general]
skip_folders = []               # exact folder paths excluded from sync (case-insensitive)
# Example for Gmail (avoids syncing virtual/duplicate views):
# skip_folders = ["[Gmail]/All Mail", "[Gmail]/Important", "[Gmail]/Starred"]

[settings]
auto_refresh_secs = 60          # 0 disables polling; IDLE remains active regardless
mark_read_on_open = true
show_preview_snippet = false
browser = ""                    # override browser for external links
```

Account credentials live in `~/.local/share/indicium-mail-tui/secrets/` (0600 files) or the OS keyring when `IMT_USE_KEYRING=1` is set.

## Building

```bash
cargo build --workspace --release
```

Release binary at `target/release/imt`. The release profile uses `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and `strip = "symbols"` for ~6 MB stripped. Tokio is configured with an explicit feature subset (no `"full"`) to keep dependency graph and binary size minimal.

## Testing manually

The TUI can be exercised against the in-memory mock with `imt run --mock`. The mock has 2 sample accounts with realistic inbox / sent / drafts / trash / archive folders and 12 sample messages including one HTML.

## Logging

All logs go through `tracing`. Default level is `info`. Override with `RUST_LOG`:

```bash
RUST_LOG=imt_sync=debug,imt_net=trace imt run
```

Logs are written to `~/.local/share/indicium-mail-tui/imt.log` (rotating is the responsibility of the user / journald / logrotate).

## Known limitations

- `APPENDUID` is not extracted from IMAP responses (async-imap 0.10 limitation). After a `send` we wait for the next folder sync to discover the canonical UID rather than inserting a stub.
- `thread_id` is not populated by the sync engine; the message list is flat. Conversations are reconstructed on demand for the thread view (`t`) from RFC 822 references only.
- Per-folder index in the sidebar updates on tick; very large mailboxes (>10000 messages) may want pagination beyond the current 500-row cap
- `xdg-open` is used to launch the OAuth2 authorization URL; on macOS use `open` (set via `$BROWSER` or a shell alias)
- IMAP connections are opened per-operation for `move`, `set_flag`, `fetch_body`, `sync_folder`. A connection-reuse refactor would reduce per-op TLS handshake overhead but is not yet wired in.
- POP3 message identity is the per-session sequence number, which is stable for an append-only maildrop - i.e. the default `keep_on_server = true`, where nothing is deleted. With `keep_on_server = false`, committing a `DELE` renumbers the remaining messages, so addressing an already-cached older message by its stored sequence number afterward can be off; POP3 + "do not leave a copy" is therefore best used as a periodic drain. POP3 also has no server-side read state, so a folder's unread count tracks the maildrop size (per-message read state is still kept locally). UIDL-based stable addressing would remove the renumbering caveat and is the natural future enhancement.
