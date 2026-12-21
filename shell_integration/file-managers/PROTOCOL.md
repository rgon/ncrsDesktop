# ncrs file-manager IPC protocol (v3)

This is the published interface between the `ncrs` service and every client:
file-manager adapters (Nautilus, Dolphin, …), `ncrs-gui` and `ncrs-ctl`. The
service owns the mount and all desktop integration. Clients never link to each
other, and nothing here requires the GUI.

## Transport

- Unix stream socket at `$XDG_RUNTIME_DIR/ncrs.sock` (mode 0600). Without
  `XDG_RUNTIME_DIR` the service uses a private per-uid directory
  (`<tmp>/ncrs-<uid>`); see `socket_dir()` in `ncrs_core/src/ipc.rs`. That is
  the *primary* account's socket; further accounts have their own, see
  [Accounts](#accounts).
- Request: one line, `VERB[ args]\n`, at most 16 KiB.
- Reply: exactly one line per request, except for the streaming verbs `WATCH`
  and `SUBSCRIBE`, which take over the connection.
- Separators: fields `\t`, records `\x1e` (DETAILDIR) or `\t` (change feeds).
- Paths are absolute local paths under the mount point. A path outside the
  mount gets `unknown`, an empty reply or `error: path not under mount`. Each
  daemon only knows its own account's mount point.
- Errors start with `error: `. An unrecognised verb replies `unknown`.
- Paths are sent raw: no escaping is defined, so a path containing `\t`,
  `\x1e` or `\n` cannot be represented (such names are not supported).
- Up to 64 concurrent connections. Adapters that load into many processes
  (KDE file dialogs) must connect lazily. The mount point is only known from
  `HELLO`, so "lazily" means on the first *local-file* lookup, with a cheap
  failure (a missing socket is one stat) and a backoff. Streaming connections
  (`WATCH`) should open only once a path under the mount has been seen. With
  several accounts this applies per account: see [Accounts](#accounts).

## Handshake

```
HELLO <client-id> <proto>
→ OK\t<proto>\t<package-version>\t<mount-point>\t<capabilities>\t<account-id>
```

`client-id` is `[A-Za-z0-9._/-]{1,64}`, e.g. `nautilus`, `dolphin-kf6`,
`ncrs-gui`, `ncrs-ctl`. Adapters take the mount point from this reply rather than
parsing `config.yaml` (which can differ from what the service mounted, e.g. with
a `--mount-point` override). The capabilities field is comma-separated; current
set: `detaildir,events,watch,search,thumbnail,weburl,keep,evict,integrations,accounts`.
A protocol mismatch is logged on both sides, and the connection keeps working
for every verb both sides know.

`account-id` is the account this daemon serves: `default` for the primary one,
else the secondary account's id. It is an additive trailing field, so a client
must ignore fields it does not know and tolerate a reply without it (a daemon
from before accounts, which has the primary account only). The `accounts`
capability says the daemon sends it. Every daemon reports *its own* mount point:
with several accounts there is one `HELLO` per daemon, and the mount points
differ.

`VERSION <n>` → `<proto>\t<package-version>` is the v2 handshake, kept as an alias.
It carries no mount point, so v3-only adapters (Dolphin) do not support v2 daemons.

`HELLO` is per connection and optional. A `WATCH`-only connection does not
need it, but it then does not appear in `CLIENTS`: say `HELLO` on the query
connection so the adapter shows as connected.

## Accounts

Each Nextcloud account is served by its own daemon process, with its own socket,
mount point, cache and state. The *primary* account (id `default`) is the one
that has always existed and keeps every name it had; a *secondary* account has an
id.

An account id is `[a-z0-9][a-z0-9_-]{0,31}`.

| | Primary (`default`) | Secondary `<id>` |
|---|---|---|
| Socket | `$XDG_RUNTIME_DIR/ncrs.sock` | `$XDG_RUNTIME_DIR/ncrs-<id>.sock` |
| Config | `~/.config/ncrs/config.yaml` | `~/.config/ncrs/accounts/<id>.yaml` |

`ncrs-default.sock` is **not** a valid socket name: `default` always means the
unsuffixed socket. A name that does not match the id rule is not ours and must be
ignored, as must anything that is not a socket.

### Discovery

An adapter finds the accounts by listing the socket directory (the same one the
daemon resolves: `$XDG_RUNTIME_DIR`, else `<tmp>/ncrs-<uid>`, which must be owned
by the user) for `ncrs.sock` and `ncrs-*.sock`, and validating each name with the
id rule above. Listing a directory opens no connection. Repeat the listing every
few seconds, off the UI thread, so accounts that appear (a daemon started later, a
secondary account added) or disappear are picked up without restarting the file
manager. The config files (`config.yaml`, `accounts/*.yaml`) may be read for their
`mount_point` as a hint of what is mounted before any daemon has been contacted.

### Routing

An adapter keeps one connection, one state machine and one backoff **per
account**:

- A path belongs to the account whose mount point contains it (the mount point
  itself, or anything below it). The mount point is the one the daemon's `HELLO`
  reported, falling back to the config's `mount_point` only until `HELLO` has
  answered. The comparison is lexical (never stat the path, it is on a FUSE
  mount). If mounts nest, the deepest one wins.
- Every request that carries a path (`STATUS`, `DETAIL`, `DETAILDIR`, `WEBURL`,
  `KEEP`, `EVICT`, `THUMBNAIL`, …) goes to that account's daemon, and so do its
  change feeds (`EVENTS`, `WATCH`, `CHANGES`, `FILE_CHANGES`). A path under no
  account's mount is `unknown`: no emblem, no menu, no request.
- A path in a change record is only acted on if it is inside the mount of the
  account that sent it (and not inside a deeper mount of another account).
- `SEARCH <term>` has no path: ask every live account and merge the result
  groups. Result identifiers must stay unambiguous across accounts (prefix them
  with the account id; the primary account's may stay as they are), and the
  group headings should name the account when more than one answered.
- Open a connection to an account only once a path under *some* known mount has
  been looked up. A daemon that is gone, refuses connections or is wedged costs
  one timeout, after which the adapter skips that account for a growing pause
  (for example 1 s doubling up to 30 s) instead of failing every lookup; a new
  socket file means the daemon restarted, so forget the pause and say `HELLO`
  again. A dead account must never delay or alter the answers for the others.

A short-lived process that handles one file and exits (a thumbnailer) should not
say `HELLO` per file: it may route by the config files' `mount_point` alone, then
connect to the owning account's socket (found by name, one stat), and treats an
account whose socket is missing as not running.

Adapters that only ever see one account behave exactly as before: the socket is
`ncrs.sock`, the account is `default`, and a daemon that predates accounts needs
no change on the adapter's side.

## Status vocabulary

The machine-readable list is `status-vocabulary.txt`:

| Word | Meaning |
|---|---|
| `kept` | pinned locally ("always keep on this device") |
| `cached` | a local copy exists but may be evicted |
| `synced` | uploaded, and the local copy matches the server |
| `remote` | online only |
| `downloading` / `uploading` | a transfer is in flight |
| `pending` | written locally, upload queued (offline or retrying) |
| `partial` | directories only: some but not all children are local |
| `unknown` | outside the mount or not yet known |

`STATUS` may append `,shared`. `DETAIL`/`DETAILDIR` carry sharing in their own field.

## Queries

| Request | Reply |
|---|---|
| `STATUS <path>` | `<status>[,shared]` |
| `DETAIL <path>` | `status\tsharing\tperms\towner\tsize` |
| `DETAILDIR <dir>` | children joined by `\x1e`, each `basename\tstatus\tsharing\tperms\towner\tsize` |
| `WEBURL <path>` | Nextcloud web URL |
| `SEARCH <term>` | JSON array of result groups |
| `THUMBNAIL <path>` | `ok` or `error: …` (fetch the server preview into the freedesktop cache) |

`sharing` is `""`, `Shared by you`, `Shared with you` or `Shared`.

The mount root has no parent listing: use `DETAIL <mount>` for its own status.

## Actions

The menu action ids every adapter offers, and their verbs:

| Action id | Request | Reply |
|---|---|---|
| `KEEP` | `KEEP <path>` | `ok` (asynchronous; status goes `downloading` → `kept`) |
| `EVICT` | `EVICT <path>` | `ok` |
| `WEBURL` | `WEBURL <path>` | URL (the adapter opens it) |
| `SEARCH` | `SEARCH <term>` | JSON |

Menus are built by the client from its cached status and never with a
synchronous round-trip on the UI thread.

## Change feed

The service keeps a bounded, sequence-numbered log of changes. Record syntax:

| Record | Meaning |
|---|---|
| `S:<path>` | status or metadata changed in place (re-query it) |
| `A:<path>` / `D:<path>` | file added / removed |
| `M:<path>` | file content changed |
| `DA:<path>` / `DD:<path>` | directory added / removed |
| `R:<from>\x1e<to>` | renamed |

**Polling:** `EVENTS` → `<head>`; then `EVENTS <since>` →
`<next>\t<record>\t<record>…` with at most 1000 records per reply (repeat with
`next` until a reply has none). If `since` is older than the retained log, the
reply is `<next>\tRESYNC`: drop every cached status and re-fetch.

**Push:** `WATCH [since]` → `WATCHING\t<seq>`, then `EV\t<next>\t<records…>`
(or `EV\t<next>\tRESYNC`) whenever the log moves, and `PING` after 20 s of
silence. The connection serves nothing else afterwards, so use a second
connection for queries.

**Legacy (v2):** `CHANGES` returns tab-separated status paths (at most 500) and
`FILE_CHANGES` returns the structural records above. Each keeps one cursor per
client *process*. Connections from one pid (and, after `HELLO`, the same
client-id) share it, so a multi-threaded client sees each change once. A new
process starts at "now".

## Integrations (desktop / file-browser profiles)

| Request | Reply |
|---|---|
| `INTEGRATIONS` | JSON array, one object per browser profile (see below) |
| `INTEGRATION_SET <profile> on\|off\|auto` | `ok` or `error: …` |

```json
{"id":"kio","kind":"toolkit","name":"KDE apps (KIO)","summary":"…",
 "installed":true,"mode":"off","enabled":true,"requires":[],"required_by":["dolphin"],
 "adapter_client_ids":[],"adapter_installed":false,"adapter_needs_package":null,"adapter_connected":false}
{"id":"dolphin","kind":"browser","name":"Dolphin (KDE)","summary":"…",
 "installed":true,"mode":"auto","enabled":true,"requires":["kio"],"required_by":[],
 "adapter_client_ids":["dolphin-kf6","dolphin-kf5"],
 "adapter_installed":false,"adapter_needs_package":null,"adapter_connected":false}
```

`adapter_needs_package` names a system package the adapter needs before it can
load (for Nautilus, `python3-nautilus`). The `.deb` only Suggests it, so the
GUI offers the install command instead.

There are two kinds of profile. **Toolkit** profiles (`gio`, `kio`) own what a
desktop's libraries and services do to the mount: MIME sniffing, thumbnail sizes
and the indexer. **Browser** profiles (`nautilus`, `dolphin`, `nemo`) add a shell
adapter and `requires` their toolkit.

`mode` is the stored user choice. `auto` means enabled if and only if the
software is installed (toolkits: their libraries; browsers: the application).
Detection re-runs on every `INTEGRATIONS`. `enabled` is the effective state: a
toolkit stays enabled while any enabled browser requires it (`required_by`),
whatever its own mode. Profiles are the only unit a client can toggle; their
components are internal to the service.

## Daemon state (GUI)

`ERRORS`, `TRANSFERS`, `JOURNAL`, `CONFLICTS`, `STORAGE`, `STATE`, `PAUSE`,
`RESUME`, `PASSTHROUGH_ON|OFF|STATUS`, `PURGE_CACHE`, `SUBSCRIBE`, `CLIENTS`
(JSON list of `HELLO`ed clients), `LOG <msg>`. See `ncrs_core/src/ipc.rs`.

`RESTART_HANDOFF` → `ok` | `error: <reason>`: the service re-executes itself in
place (same PID, picking up an upgraded binary) and takes its live FUSE
connection over, so programs keep their open files. The reply comes first;
the socket then closes and reappears within a few seconds — reconnect and
`HELLO` again. See `docs/restart-survival.md` and `ncrs_core/src/handoff.rs`.
