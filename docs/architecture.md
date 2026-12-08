# Architecture and trust boundary

## Data flow

```text
GaggiMate machines on the private LAN
  |  separate history indexes, shot logs, notes and profiles
  v
Shared account session and machine manager
  |  one SyncEngine per machine, shared OAuth and refresh lock
  |  private-host validation, independent parsing, SQLite state and retry queues
  |\
  | \-- Desktop adapter: Tauri UI, tray, deep links and OS keychain
  |\
  | \-- Headless adapter: mybrewfolio-syncd, local Unix socket and encrypted credentials
  |  HTTPS with OAuth access token
  v
MyBrewFolio Sync API
```

The desktop app and `mybrewfolio-syncd` use the same manager, engine, local data model, GaggiMate protocol
client, queue behaviour, and MyBrewFolio Sync API. The adapters only provide their runtime-specific
interfaces and credential storage; this prevents the headless variant from becoming a second sync
implementation.

The MyBrewFolio account owns durable machine IDs and names independently of local addresses and
connected computers. One installation can attach several account machines, and several
installations can attach the same machine. The previous `sync.sqlite` and its pending work remain
with the upgraded first machine; each additional machine has its own local SQLite database for
scan state, queue and actions. The common account session shares credentials across those engines.
An upgraded single-machine account retains its existing source ID, device ID and history. The
first machine is named **GaggiMate** by default. Historical content from previously mixed
machines cannot be split automatically without reliable origin information.

Machine IDs stay stable across renames, address changes and installations. Names are private
account metadata and are not embedded in shot, Notes or profile synchronization payloads. A
rename therefore does not change content hashes or trigger new shot analysis.

Neither runtime sends the local hostname, IP address, or a GaggiMate hardware identifier to
MyBrewFolio. Automatic synchronization never writes shots or profiles and never deletes anything on
the machine. Explicit user actions may write: two-way Notes synchronization for an exact mapped
shot, maintenance settings/completion from Home, and the Profile Store bridge for one confirmed profile. The latter may save, favorite and
select that profile but never deletes or reorders profiles.

The app can locally hide its normal application icon while retaining the tray entry point. macOS
uses Tauri's accessory activation policy and Dock visibility API; Windows and Linux use the main
window's skip-taskbar capability. The preference is stored in local SQLite, survives account
disconnect, and is applied before the background loop starts.

Autostart launches carry an internal `--autostart` argument. The initial window stays hidden until
the tray is ready for that launch mode, while manual starts and first-run setup explicitly show it.
The Store package uses a small startup launcher because MSIX startup tasks cannot pass arguments to
the main executable.

The desktop adapter stores OAuth tokens in the operating-system keychain. The headless adapter
stores them in an encrypted file in its data directory; its 32-byte encryption key is generated inside `/data` with owner-only permissions by default
or supplied through `MYBREWFOLIO_SYNC_CREDENTIAL_KEY_FILE` and is never sent to MyBrewFolio. SQLite stores
settings, cached server state, source hashes, and validated content waiting for an upload retry in
both runtimes. A running daemon accepts local CLI requests through a Unix socket only; it does not
open a network port.

## Synchronization schedule

- The account-wide automatic interval defaults to 30 seconds. Users can choose 30 seconds, 1, 2,
  5, 10, 20 or 60 minutes under Account → MyBrewFolio Sync. It applies to all machines and
  installations. Each machine runs its own timer so an unavailable machine cannot delay another
  machine's next cycle. The interval controls shot, profile and Notes scans; the five-minute due
  markers run only when that machine's cycle starts. At the start of an automatic or manual sync,
  a short WebSocket status check detects an active brew. Sync checks again every 30 seconds until
  that machine is free, while other machines can keep syncing.
- A failed whole cycle is retried immediately, then up to two more times at 30-second intervals.
  After both delayed retries fail, the selected interval resumes. Authentication and revoked-device
  errors stop the retry sequence; item-level failures that leave the cycle successful retain their
  existing handling.
- New or changed shots are parsed from `.slog` files and queued with their notes.
- Profile comparisons become due every five minutes and run in a cycle through the GaggiMate
  profile WebSocket protocol.
- Profile Store operations are accepted only when addressed to the selected machine attachment's
  authenticated device ID. Capability `profileStoreBridge: 2` keeps a separate outgoing long poll for this
  Store-only work and is woken immediately by the API; it never starts the normal shot, profile or
  Notes synchronization. Capability 1 remains compatible through the regular 30-second cycle.
  Inventory, fetch, preview and install results use short-lived leases; installation reloads the
  profile before reporting success and persists its completion until the API acknowledges it.
  Capability `profileStoreImages: 1` adds cover installation: the companion removes the PNG data
  URL from `req:profiles:save`, converts its bounded 300×300 RGB PNG to the device's LVGL/RGB565
  binary format and posts it to `/api/profiles/image?id=…` using the firmware-assigned profile ID.
  The explicit `No SD card` response skips only the cover; other image failures are reported.
  A pending profile confirmation retains the frozen PNG locally and resumes the image upload
  after reloading the profile, without repeating the profile save. Desktop and headless use the
  same implementation; protocol fixtures live in `src-tauri/src/engine/tests/profile_images.rs`.
- Notes for recent shots become due every five minutes.
- A throttled full notes pass becomes due once per day.
- Notes are read through `req:history:notes:get` with the ordinary GaggiMate history ID. Empty
  objects, null/missing notes payloads and the machine's protocol-level “not found” response mean
  that no notes exist.
- Validated data remains in the local queue while the internet or MyBrewFolio is unavailable.
- A fair scheduler gives connected machines turns and runs at most two complete Sync cycles at
  once. A local machine failure does not block the others.

Shots and profiles are one-way. Deleting a synchronized object in MyBrewFolio suppresses its
automatic reimport but does not modify the GaggiMate. Shot and profile mappings, Notes writers,
backups, conflicts and resync decisions are scoped to the machine. Two machines can therefore
have the same local Shot ID and recording time without sharing a Brew mapping.

Removing a machine from Sync stops only this installation's work for it and detaches that
installation's server binding. If the network is unavailable, the detach is persisted and
retried. The account machine and its library history remain. A Notes writer bound to the removed
installation is disabled for that machine without selecting a replacement automatically. An
account disconnect or switch treats every local machine together and never transfers a queue or
cloud mapping to another account.

## Machine maintenance

Capability `machineMaintenance: 1` adds an optional `/api/settings` read in each normal sync cycle.
Only the eight firmware maintenance fields are normalized and uploaded to `PUT /v1/sync/maintenance`:
the Backflush days/shot limit, Descaling weeks/shot limit, both last-completed times and both shot
counters. Weeks normalize to days, and zero retains the firmware's disabled limit. No other settings,
credentials or local addresses enter the cloud snapshot. Missing fields mean unsupported firmware;
optional read/report failures do not block Library synchronization.

The hosted Home UI adopts existing firmware rules for synchronized tasks. Time and brew limits can
coexist. Brew-water targets remain local to MyBrewFolio for the affected task, preserving machine
settings; disabling water does not implicitly enable synchronization again.

`maintenance_settings` and `maintenance_complete` use the existing account control worker and machine
locks. The worker compares the current intervals/checkpoint with the expected snapshot before any
write. Settings POST only the affected task's two form fields to `/api/settings`; completion uses
`req:cleaning:backflush:complete` or `req:cleaning:descaling:complete`. Both read back the sanitized
state and report success only after verification. Durable acknowledgements are retried; writes are
never replayed after interruption. See `src-tauri/src/local/maintenance_tests.rs` for protocol fixtures.

Deploy the hosted migration/API before the web UI and updated companions. Source changes do not
update installed desktop apps or published Docker images.

## Two-way Notes synchronization

Two-way Notes synchronization is off by default and is bound to one active writer installation
per machine.
Activation starts with a complete, finalized machine-Notes backup, shown as **First Backup** in MyBrewFolio. The client then obtains an activation preview containing the differences and the
proposed decisions; existing MyBrewFolio Notes are preselected. A user must review those decisions
before writing is enabled. In the headless CLI, activation accepts only that reviewed JSON decision
file and an explicit `--confirm`; the shared web interface provides preview and confirmation for both runtimes.

When Notes Sync is active, the server issues short-lived, idempotent operations containing the
expected machine hash. Before `req:history:notes:save`, the client reads and compares the current
machine Notes object; it writes and verifies the target up to three times (immediately, then after
250 ms and 750 ms) and acknowledges only the verified target hash. A non-persisting or unreachable
machine remains a retryable English Sync issue rather than a false success or a conflict. A changed
precondition becomes a conflict rather than an overwrite. Empty objects and GaggiMate's untouched
default Notes object mean "no Notes": an initially empty machine stays retryable, while clearing a
previously verified non-empty machine Note becomes a conflict and never clears MyBrewFolio
automatically. Normal outbound writes do not replace **Latest Backup**; users create it manually
when desired, while the protected First Backup remains separate. Restore always creates a fresh
Latest Backup first, is preview-first, and only applies selected backup items after explicit
confirmation. Disabling Notes Sync immediately invalidates outstanding writer leases, so no further
machine writes are scheduled.

The Companion declares `canonicalNotesHash: 1` and `twoWayNotesProtocol: 2` in its device
capabilities. The API retains raw hashes, the existing backup gate, and existing missing-Notes
semantics for older Companions that do not declare the new protocol. Protocol-2 installs scan all
Notes once after upgrade and establish an empty baseline for newly synchronized Brews without
overwriting a later MyBrewFolio Note. When that same installation updates, an otherwise matching
empty default mapping is migrated to the canonical hash without a conflict.

Before the first import, the source stores whether exact GaggiMate-ID/recording-time matches reuse
existing MyBrewFolio shots. Complete resync builds a read-only preview from a fresh local inventory.
Only a confirmed apply can clear suppressions for still-present machine objects or merge an
unambiguous later Sync copy into the older MyBrewFolio shot. Differing notes require an explicit
choice; ambiguous matches remain untouched. After apply, the client discards the old scan state
and refreshes the authoritative server state before uploading the restored inventory.

## Shared controls in MyBrewFolio

`engine.rs` includes `control.rs` in every runtime. MyBrewFolio renders the common workflows;
Tauri retains local pairing, host configuration, status, disconnect, updates and OS preferences.
Advanced CLI commands delegate to the same engine. Capability `syncControl: 1` is announced on
registration and heartbeat, including upgrades that keep their existing device ID.
Capability `multiMachine: 1` identifies the machine-management protocol; older clients remain
bound to the account's default source.
Capability `syncSchedule: 1` advertises support for account-wide sync interval settings. The
companion receives the saved interval through the existing control long poll and sync-state response,
then persists it in each machine's local SQLite. MyBrewFolio disables interval changes while any
active installation does not advertise that capability.

The worker claims only enumerated actions for its authenticated account/device, using an outgoing
25-second long poll and separate wake keys on the existing bridge notification broker. It opens no
network listener and accepts no shell commands, paths or arbitrary URLs. Running actions hold a
renewable lease and serialize machine work with the ordinary sync and Profile Store workers.
A durable interruption record is saved before execution and replaced by the result after execution.
Only acknowledgements are retried: a crashed restore or resync is never automatically replayed.

Destructive actions require a completed preview no older than 15 minutes and explicit account
confirmation. The API binds the selected items to that device and preview and permits a single
apply. Restore takes an operation-specific copy of the selected backup items before the normal
Latest Backup is rotated. The worker rechecks machine hashes, takes a safety backup, verifies each
write, and checks the writer authorization again before each write. Disabling Notes or revoking
the device prevents further authorized writes. Web diagnostics include only counts and availability;
local diagnostics remain available through the CLI.

For multi-machine rollout, apply the hosted database migrations and API before the updated
MyBrewFolio web interface, then release the new desktop and Docker companions. Existing v0.5.6
clients continue to register and sync against the account's legacy default machine through the
original device endpoint. Interval changes require `syncSchedule: 1` on every active installation.
Keep existing Docker `/data` volumes and optional external-key mounts
during the upgrade. Source changes do not update already published images or installed apps.

## Public server contract

The companion uses only authenticated endpoints below `/v1/sync`:

| Endpoint | Purpose |
|---|---|
| `POST /v1/sync/devices` | Register a legacy client against the account's default machine |
| `POST /v1/sync/installations` | Register the account installation used by several machine attachments |
| `GET /v1/sync/machines?installationId=…` | List account machines and this installation's attachments |
| `POST /v1/sync/machines` | Create a named machine and attach this installation |
| `POST /v1/sync/machines/:id/attach` | Attach this installation to an existing account machine |
| `PATCH /v1/sync/machines/:id` | Rename an account machine |
| `DELETE /v1/sync/machines/:id/attachments/:installationId` | Detach only this installation from one machine |
| `GET /v1/sync/state` | Read known mappings, conflicts, and suppressions |
| `PUT /v1/sync/settings` | Save duplicate policy and initialize first sync |
| `POST /v1/sync/resync/preview` | Preview recoverable items and duplicate candidates |
| `POST /v1/sync/resync/apply` | Apply selected restores and validated merges transactionally |
| `POST /v1/sync/batches` | Submit bounded, validated synchronization batches |
| `POST /v1/sync/notes/two-way/request`, `POST /activate`, `DELETE /v1/sync/notes/two-way` | Request, activate, or immediately disable the optional writer permission |
| `POST /v1/sync/notes/backups`, `POST /:id/items`, `POST /:id/finalize` | Create and finalize the First or Latest Notes backup in bounded chunks |
| `GET /v1/sync/notes/activation-preview/:id` | Return the activation differences and proposed user decisions |
| `POST /v1/sync/notes/outbound/claim`, `POST /:id/result` | Claim and acknowledge short-lived compare-before-write operations |
| `GET /v1/sync/notes/backups/:id/items`, `POST /:id/restore-results` | Read backup contents and report verified restore results |
| `POST /v1/sync/control/operations/claim`, `POST /:id/renew`, `POST /:id/complete` | Claim and acknowledge account-requested Sync actions |
| `POST /v1/sync/control/operations/:id/restore-items`, `POST /:id/restore-results` | Read the selected restore snapshot and report verified results |
| `POST /v1/sync/heartbeat` | Report app and machine availability without a local address |
| `PUT /v1/sync/maintenance` | Report only supported firmware's sanitized maintenance intervals/checkpoints |
| `POST /v1/sync/conflicts/:itemId/resolve` | Resolve a synchronization conflict |
| `DELETE /v1/sync/devices/:id` | Disconnect the installation and all its machine attachments |

The hosted API implementation, database schema, website, and infrastructure are intentionally not
part of this repository.

## Home Assistant adapter

The optional `headless-web` build serves an administrator-only Ingress UI from the same daemon and
MachineManager. Its setup/status adapter does not duplicate synchronization or machine-write logic.
[Home Assistant distribution](home-assistant.md) owns the local interface, packaging, release gate,
verification and catalog lifecycle.

## Releases

Pull requests and ordinary pushes run frontend fixtures and native Rust checks. A tag matching
`vMAJOR.MINOR.PATCH` builds draft installers for Windows, macOS, and Linux, plus a multi-architecture
headless image for `linux/amd64` and `linux/arm64` at
`ghcr.io/modsmthng/mybrewfolio-sync`. The release tag is published as the matching image tag and as
`latest`. Release update artifacts are signed with a protected key available only to the
owner-controlled release job. Each platform job also uploads a stable user-facing alias for the
current DMG, MSI, AppImage, or DEB package. The MyBrewFolio Support page links these aliases through
GitHub's `releases/latest/download` route, while updater-only `.sig` files remain outside the normal
installation flow.

Desktop bundles have a persistent startup check and then check the signed updater metadata at most
once per 24 hours. When a new version is available, Sync opens its main window and presents an
English update dialog. Choosing `Later` suppresses only that dialog until the next daily check;
the Updates settings area continues to show the available version. Installation is confirmed before
Sync presents `Restart Sync`. A requested restart waits for synchronization, Profile Store work and web actions (including
their durable acknowledgements), then pauses new machine operations until the app exits, leaving unfinished queue entries in the persistent local queue for the next launch.

Windows has two deliberately separate update channels. The direct GitHub MSI build uses the signed
MyBrewFolio updater and `latest.json`. The manual `Microsoft Store package` workflow builds the
MSIX with `MYBREWFOLIO_SYNC_WINDOWS_STORE_BUILD=true`; that package delegates updates to Microsoft
Store, with no custom update dialog, download, or restart. Its Updates settings area says
`Updates are managed by Microsoft Store.` Docker and other headless runs do not perform update
checks or automatic restarts; their safe manual update procedure is documented in
[`docs/headless.md`](headless.md). A version input must match `package.json`, `tauri.conf.json` and `Cargo.toml`. The workflow is
limited to 30 minutes and uploads only to a separate `store-vX.Y.Z` draft release. This draft is
visible only to repository collaborators with push access and must never be published. The normal
`vX.Y.Z` release therefore contains only public direct-download and updater assets. The MSIX
manifest registers `mybrewfolio-sync://` so the OAuth return path works in the Store build.
The Store manifest declares `Microsoft.VCLibs.140.00.UWPDesktop`. Packaging verifies the Visual C++
dependency, Windows GUI subsystem, package identity and embedded payload before upload. The private
draft also contains an equivalent self-signed test MSIX, its short-lived public certificate, the
matching UWPDesktop VCLibs framework and install/removal scripts in a ZIP. The bundle builder reads
the framework Appx manifest and rejects generic or wrong-architecture VCLibs packages before upload.
The installer repeats that identity check, compares the bundled
certificate with the MSIX signer, requests elevation only to add it temporarily to Local Computer
→ Trusted People, verifies a valid signature and then registers the package for the original test
user. The removal script deletes both package and certificate. Only the unsigned MSIX is submitted
to Partner Center. Startup diagnostics record app, OS and WebView2 versions and frontend readiness
in the app data directory without recording tokens, machine addresses or synchronized content.
Support, privacy and account-management links are restricted to a fixed MyBrewFolio URL allowlist
and open in the operating system browser. Disconnect is local-first after explicit confirmation:
the app clears local account state even when the server cannot be reached, and then directs the
user to Account → Sync when server-side revocation still needs to be completed.

The desktop interface keeps connectivity separate from activity: its header reports only connected
or not connected, while one fixed status line carries operations, short-lived success messages and
persistent failures. Shot and Notes conflicts are resolved from the affected Brew in the hosted
Analyzer; profile conflicts and suppressed objects remain under Account → Sync → Not synchronized.

Required GitHub repository configuration:

| Type | Name |
|---|---|
| Variable | `MYBREWFOLIO_SYNC_OAUTH_CLIENT_ID` |
| Variable | `MYBREWFOLIO_SYNC_UPDATER_PUBLIC_KEY` |
| Environment secret in `sync-updater-signing` | `TAURI_SIGNING_PRIVATE_KEY` |
| Environment secret in `sync-updater-signing` | `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` |
| Variable | `MYBREWFOLIO_MSIX_IDENTITY_NAME` |
| Variable | `MYBREWFOLIO_MSIX_PUBLISHER` |

The `sync-updater-signing` environment accepts release tags and requires approval by the repository
owner. Keep both signing secrets in that environment and in the encrypted operator backup. After
moving the existing key and password, remove their repository-level copies. Manual dry runs build
without updater signing. Releases remain drafts until their installers and signed updater metadata
have been reviewed.
