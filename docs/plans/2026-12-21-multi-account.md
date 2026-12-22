# Multiple Nextcloud accounts (primary + secondary)

Status: implemented on branch `feat/multi-account` (2026-12-21); see "What landed" at the end.

## Story

As someone with more than one Nextcloud (personal, work), I want each one mounted
next to the others, each with its own mount point, cache, offline queue and status,
and one GUI that shows and controls all of them, so that I can use a second account
without losing the first or having the two interfere.

Acceptance criteria:

- [ ] The existing single-account install behaves exactly as before. No config
      migration, same socket, same `ncrs.service`.
- [ ] A secondary account can be added, started, stopped and removed without
      touching the primary (config, keyring, cache, socket, mount).
- [ ] A hung, crashed or wiped account does not affect any other one.
- [ ] Nautilus, Dolphin, search and thumbnails work for files on every account's mount.
- [ ] `ncrs-ctl` and `ncrs-open` act on the right account from a file path alone.
- [ ] The GUI lists the accounts, shows each one's state, and acts on the selected one.
- [ ] Remote wipe of one account clears only that account.

## Decision: one daemon process per account

Not one process serving several mounts.

- `ncrs_core` holds about 89 process-global statics (handoff and fd-store state,
  the state-snapshot log, `app_locks`, the passthrough broker, stream-upload flags,
  the desktop policy, health sources, mutation order). Making them per-account
  inside one process is a large refactor of an 11k-line `lib.rs` for no user-visible gain.
- Our worst incidents were a wedged mount (FUSE notifier deadlock, cache re-lock
  deadlock). A process boundary keeps one account's hang from freezing another's mount.
- Much of the plumbing is already per account: `--config` and `--mount-point` flags,
  cache dir keyed by URL (`ncrs_cache_dir`), keyring entries keyed by username and URL.
- systemd runs the same binary twice from a template unit; each instance gets its own
  fd store, watchdog and restart-survival.
- Cost: about 120 MB idle RSS per account (jemalloc, `narenas:4`).

The *primary* account is the one that exists today. It keeps every name it has now.
A *secondary* account is an additional instance with an id.

## Identity and naming

`AccountId`: `[a-z0-9][a-z0-9_-]{0,31}`. The primary is `default`.

| Thing | Primary (`default`) | Secondary `<id>` |
|---|---|---|
| Config | `~/.config/ncrs/config.yaml` | `~/.config/ncrs/accounts/<id>.yaml` |
| IPC socket | `$XDG_RUNTIME_DIR/ncrs.sock` | `$XDG_RUNTIME_DIR/ncrs-<id>.sock` |
| systemd unit | `ncrs.service` | `ncrs@<id>.service` |
| Daemon flag | (none) | `ncrs --account <id>`; env `NCRS_ACCOUNT` |
| Cache dir | `~/.cache/ncrs/<url-key>` | same scheme, different URL, so different dir |
| Keyring | `ncrs` / `<user>@<url>` | same |
| Mount point | `mount_point` in the config (default `~/Nextcloud`) | must differ; the daemon refuses a clash |
| Machine-wide state | `~/.config/ncrs/desktop-profiles.json` | the same file, never per account |

`~/.config/ncrs` is the config *directory* (`config::config_dir()`). Anything about
this desktop rather than one account derives from it, not from a config *file*.

## Hazards found while reading the code (fixed first, step 0)

1. **Remote wipe used the global `config::config_path()`.** With a second account, a
   wipe on the secondary would clear the primary's credentials and leave the wiped
   account's own in place. It now uses the file the daemon was configured from
   (`MountOptions::config_path`).
2. **Wipe left the keyring entry.** `load_config` falls back to the keyring when the file
   has no credentials, so the app password survived a wipe. The handler now also deletes
   that account's keyring entry.
3. **`desktop-profiles.json` was derived from the config *file*.** Once account configs
   live in a subdirectory it would have forked per account. It now comes from `config_dir()`.

Still open, handled in the steps below:

4. Machine-wide desktop integration (Tracker/Baloo indexer exclusions, thumbnail guard,
   `DesktopPolicy`) is written by every daemon, so two daemons can overwrite each other. (C)
5. `ncrs-ctl`, `ncrs-open`, the `.desktop` handlers, GUI, Nautilus, Dolphin, search and
   thumbnailer each hardcode the one socket. (B, D, E, F)
6. A second daemon on the same mount point or the same cache dir (same URL) must be refused
   before it touches anything. (Foundation)

## Steps

Every step ends in a commit with a single-line conventional message. Rust is built and
tested only on the build host: `scripts/remote-build.sh` (rsync + a bookworm container
with mold). Never run a built daemon against the real `~/Nextcloud`.

### 0. Fixes and tooling — done

- Remote wipe uses the daemon's own config, and clears its keyring entry.
- `desktop-profiles.json` follows `config_dir()`.
- `scripts/remote-build.sh`, `docker/build/Dockerfile`.

### 1. Foundation (sequential)

New `ncrs_core/src/account.rs`, the one place that knows about accounts:

- `AccountId` (parse and validate, `is_primary`), `current()` / `set_current()` (process-wide,
  set once from `--account` / `NCRS_ACCOUNT`, default primary).
- `config_path_for`, `socket_path_for`, `unit_name`, `accounts_dir`.
- `configured()` lists accounts by config file; `resolve_for_path(&Path)` returns the account
  whose `mount_point` contains a path (longest prefix).
- `config::config_path()` and `ipc::socket_path()` become `*_for(&current())`. Clients that
  deal with several accounts (GUI, adapters) use the explicit variants.
- `ncrs --account <id>` in `main.rs`.
- Startup guard: refuse to start when another configured account has the same mount point or
  the same cache dir. The message names both.
- `HELLO` reply gets a trailing `account` field and the `accounts` capability (additive, so v3
  clients that ignore trailing fields keep working).
- Unit tests for all of it.

### 2. Parallel wave

Each agent works in its own git worktree, owns the files listed and edits nothing else
(a needed change elsewhere is reported back, not made). Each commits to its own branch;
the branches are cherry-picked onto `feat/multi-account` one at a time.

| | Scope | Owns |
|---|---|---|
| A | `ncrs@.service` template unit; packaging (deb, rpm, install tree, postinst/prerm/postrm: stop all instances, enable none by default); fd-store and watchdog behave per instance; systemd e2e for two instances | `packaging/**`, `scripts/build-deb.sh`, `scripts/build-rpm.sh`, `scripts/e2e-systemd.sh`, `docker/e2e/systemd/**` |
| B | `ncrs-ctl`, `ncrs-open`, `probe_preview` take `--account`; with a file path argument they route by `resolve_for_path`; `ncrs-ctl accounts` lists them | `ncrs_core/src/bin/**` |
| C | Machine-wide desktop state safe under N daemons: per-mount indexer exclusions with merge-on-write and file locking, profile store merge-on-write, thumbnail guard keyed per mount; no daemon removes another's entries on exit | `ncrs_core/src/desktop/**` |
| D | Nautilus plugin, GNOME search provider, thumbnailers: discover all sockets, route a path to the account owning its mount; `PROTOCOL.md` documents discovery and the `account` field | `shell_integration/file-managers/nautilus/**`, `shell_integration/gnome-search/**`, `shell_integration/thumbnailer/**`, `shell_integration/file-managers/PROTOCOL.md`, `shell_integration/file-managers/status-vocabulary.txt` |
| E | Dolphin plugin: same routing in C++ | `shell_integration/file-managers/dolphin/**`, `scripts/build-dolphin-plugin.sh` |
| F | GUI: account registry, one IPC connection per account, account switcher, per-account tray/state, add-account (reuses the login flow with a new id) and remove-account; secondary daemons started via `ncrs@<id>.service` | `ncrs-gui/**` |
| G | e2e: two daemons (primary and `--account second`) against the rclone WebDAV in Docker; isolation of mounts, sockets, caches; restart or kill one while the other keeps writing; wipe one; mount-point clash refused | `docker/e2e/ncrs/**`, `docker/e2e/docker-compose.yml`, `scripts/e2e.sh` |

### 3. Integration

- Whole workspace: `cargo test --workspace`, `cargo clippy --workspace`, `cargo check -p ncrs-gui`,
  `svelte-check`, Python tests for the adapters — all via `scripts/remote-build.sh`.
- Full e2e (single-account suite unchanged, plus the two-account scenarios) on the build host.
- `/code-review` of the branch, fixes, then a PR.

## Out of scope (for now)

- More than a handful of accounts (no supervisor process; the GUI manages units directly).
- Sharing a cache or a connection pool between accounts.
- A per-account tray icon (one tray icon, aggregate state).
- Migrating the primary into the `accounts/` layout.

## Open questions

- Should the GUI be able to promote a secondary to primary? (Today: no; it would mean renaming
  files and units.)
- Do secondaries get desktop integration (indexer exclusions, thumbnailers) on by default, or
  only when the user enables it per account? Default proposed: on, same as the primary, since
  an un-excluded mount is a crawl storm.

## What landed

Step 0, the foundation and wave 2 (A–G) are on this branch, plus:

- **Remote wipe now ends the session.** The e2e for two accounts exposed that the connectivity
  monitor only raised the shutdown flag after a wipe, while the main thread waits for the FUSE
  session to end: a wiped daemon (single-account too) kept running with the mount live.
  `handoff::end_session` now unmounts (`fusermount -u`, never lazy) and aborts the connection if
  a program still holds the mount; `ncrs` exits 0 on a wipe so `Restart=on-failure` does not loop.
- One routing function (`account::resolve_in`) and one cache-key function
  (`url_to_dir_name`) shared by the daemon, the CLI tools and the GUI, instead of copies.
- CI runs the Python adapter tests; `scripts/remote-build.sh` builds, lints, tests and runs both
  e2e suites on a Docker host without a local toolchain.

Behaviour changes worth knowing:

- A daemon the GUI starts as a systemd unit now counts as externally owned: quitting the GUI
  leaves its mount and process running (before, the GUI unmounted it). This also applies to the
  primary account. Decided as intended by the maintainer.
- `restart_account` on a unit-run daemon is `systemctl stop` + `start`, so a changed mount point
  takes effect.
- Plugins stay primary-only (one set of credentials); the Apps button is hidden for secondaries.

Follow-ups, not done:

- `config::rewrite_config_settings` and a `load_config_for(&AccountId)` that takes the account:
  the GUI edits a secondary's YAML itself (`accounts.rs`). Move it into core and delete the copy.
- A daemon `SHUTDOWN` IPC verb, so the GUI can stop a daemon it didn't start through systemd
  without `fusermount -u`. Adds protocol surface; not decided.
- A deterministic startup refusal (account clash, bad id, missing config) exits 1/2 and
  `Restart=on-failure` retries until the start limit trips. A distinct exit code with
  `RestartPreventExitStatus=` in both unit files would stop that at once; `mount_ncfs` returns a
  string error today, so it needs a typed refusal first. Rare now that the GUI checks isolation
  when settings change.
- KF5/Qt5 Dolphin build is only exercised by CI.
