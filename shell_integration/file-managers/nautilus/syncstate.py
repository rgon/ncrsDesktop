"""
ncRS Nautilus extension — decorates files under the ncRS mount point with
sync-state emblems and custom columns showing Nextcloud metadata.

Requires:
  sudo apt install python3-nautilus

Install:
  ./install.sh
  nautilus -q   # restart Nautilus

The ncRS daemon must be running; it exposes a Unix socket at
$XDG_RUNTIME_DIR/ncrs.sock (usually /run/user/<UID>/ncrs.sock). With several
accounts there is one daemon (and one socket, ncrs-<id>.sock) per account; each
path is routed to the account whose mount point contains it. See PROTOCOL.md.

Protocol (line-oriented over Unix socket):
  STATUS   <abs-path>  → local | synced | remote | downloading | unknown[,shared]
  DETAIL   <abs-path>  → status\\tsharing\\tpermissions\\towner\\tsize  (tab-separated)
  WEBURL   <abs-path>  → https://…  (Nextcloud web link)
  KEEP     <abs-path>  → ok
  EVICT    <abs-path>  → ok  (remove local copy, set status to remote)
  PREFETCH <abs-path>  → ok  (background PROPFIND to warm the dir cache)
  CHANGES              → tab-separated abs-paths whose status changed (drains queue)
"""

import contextlib
import json
import os
import re
import socket
import stat
import subprocess
import sys
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from functools import lru_cache
from urllib.parse import unquote

import gi

gi.require_version("Nautilus", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, GObject, Gtk, Nautilus  # noqa: E402

# ── Emblem names (standard XDG / FreeDesktop icon names) ─────────────────────
# See: https://flying-sheep.github.io/freedesktop-icons/
_EMBLEM_KEPT = "emblem-default"  # green tick — user-pinned file
_EMBLEM_CACHED = "emblem-generic"  # auto-downloaded file (read cache)
_EMBLEM_REMOTE = "emblem-downloads"  # cloud / down-arrow
_EMBLEM_SYNCED = "emblem-default"  # green tick — reserved for future use (synced status emits no emblem)
_EMBLEM_SHARED = "emblem-shared"  # people / shared
_EMBLEM_PARTIAL = "emblem-downloads"  # partial download (some files local)
_EMBLEM_UPLOADING = "emblem-synchronizing"  # circular arrows — upload in progress

SOCKET_TIMEOUT = 2.0  # seconds

# IPC protocol version. Must match PROTOCOL_VERSION in ncrs_core/src/ipc.rs.
# Announced to the daemon on connect so a half-updated install (new daemon +
# old extension, or vice-versa) is reported instead of silently misbehaving.
PROTOCOL_VERSION = 3

# Client id announced with HELLO; the service reports this profile's adapter
# as connected while a client with this id is connected.
CLIENT_ID = "nautilus"

_POOL = ThreadPoolExecutor(max_workers=16, thread_name_prefix="ncrs-nautilus")


def _has_control_char(s: str) -> bool:
    """One command per line: a newline (or other control character) in a path
    would end the request and run the rest as a second command."""
    return any(ord(c) < 0x20 or c == "\x7f" for c in s)


def _inside_mount(path: str, mount_prefix: str | None) -> bool:
    """Whether a path the daemon told us to touch is a plain path under the
    mount: FILE_CHANGES drives unlink/rename/rmdir, so never act outside it."""
    if not mount_prefix or not path.startswith(mount_prefix):
        return False
    return all(part not in ("", ".", "..") for part in path[len(mount_prefix):].split("/"))

# Bind the InfoProvider result enums once so the per-file hot path does not
# re-resolve the Nautilus.OperationResult attribute chain on every call.
_COMPLETE = Nautilus.OperationResult.COMPLETE
_FAILED = Nautilus.OperationResult.FAILED

# Nextcloud oc:permissions flag letters → human labels.
# G = readable, W = writable, C = can create, D = can delete,
# N = can rename (within parent), V = can move (to different parent),
# R = can reshare with others, S = this item has been shared,
# M = mounted (external storage or federated share), K = can lock.
_PERM_FLAGS = {
    "G": "Read",
    "W": "Write",
    "C": "Create",
    "D": "Delete",
    "N": "Rename",
    "V": "Move",
    "R": "Reshare",
    "S": "Shared",
    "M": "Mounted",
    "K": "Lock",
}


def _log_error(context: str) -> None:
    print(f"[ncrs-nautilus] {context}:", file=sys.stderr)
    traceback.print_exc(file=sys.stderr)


# ── Accounts ─────────────────────────────────────────────────────────────────
# One daemon (and one socket, one mount point) per Nextcloud account. The
# primary account is `default` (ncrs.sock); a secondary one is `<id>`
# (ncrs-<id>.sock). A path is routed to the account whose mount point contains
# it (deepest wins), each account has its own connections and its own backoff,
# so a dead or wedged daemon never affects another account's emblems.
# See shell_integration/file-managers/PROTOCOL.md ("Accounts").

PRIMARY_ID = "default"
_ID_RE = re.compile(r"[a-z0-9][a-z0-9_-]{0,31}")
_RESCAN_INTERVAL = 5.0  # seconds between looks at the socket and config dirs
_BACKOFF_MIN = 1.0  # first pause after a failed connection to one account
_BACKOFF_MAX = 30.0
_CONN_FAILED = "error: connection failed"

# Commands whose argument is an absolute path, and so can be routed by it.
_PATH_VERBS = frozenset(
    ("STATUS", "DETAIL", "DETAILDIR", "WEBURL", "KEEP", "EVICT", "PREFETCH", "THUMBNAIL")
)


def _valid_account_id(ident: str) -> bool:
    return _ID_RE.fullmatch(ident) is not None


def _socket_name(acct_id: str) -> str:
    return "ncrs.sock" if acct_id == PRIMARY_ID else f"ncrs-{acct_id}.sock"


def _account_id_from_socket_name(name: str) -> str | None:
    """The account a socket file name belongs to, or None if it is not one of
    ours. ``default`` always means the unsuffixed socket, so ``ncrs-default.sock``
    is not a valid name."""
    if name == "ncrs.sock":
        return PRIMARY_ID
    if name.startswith("ncrs-") and name.endswith(".sock"):
        ident = name[len("ncrs-"):-len(".sock")]
        if ident != PRIMARY_ID and _valid_account_id(ident):
            return ident
    return None


def _socket_dirs() -> list[str]:
    """Directories the daemons may put their sockets in, as the daemon resolves
    it: $XDG_RUNTIME_DIR, else a private per-uid directory under the temp dir.
    (/run/user/<uid> is tried first when the variable is unset: it is where this
    extension always looked.)"""
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return [xdg]
    uid = os.getuid()
    return [
        f"/run/user/{uid}",
        os.path.join(os.environ.get("TMPDIR") or "/tmp", f"ncrs-{uid}"),
    ]


def _sock_path() -> str:
    """The primary account's socket."""
    return os.path.join(_socket_dirs()[0], "ncrs.sock")


def _discover_sockets() -> dict:
    """``{account-id: (socket path, file identity)}`` for every ncrs socket in the
    socket dirs. One listdir per directory, no connection is opened. The identity
    (inode, ctime) changes when a daemon restarts and re-creates its socket."""
    found: dict = {}
    uid = os.getuid()
    for d in _socket_dirs():
        try:
            if os.stat(d).st_uid != uid:
                continue  # never trust a socket in a directory we do not own
            names = os.listdir(d)
        except OSError:
            continue
        for name in names:
            ident = _account_id_from_socket_name(name)
            if ident is None or ident in found:
                continue
            path = os.path.join(d, name)
            try:
                st = os.lstat(path)
            except OSError:
                continue
            if stat.S_ISSOCK(st.st_mode):
                found[ident] = (path, (st.st_ino, st.st_ctime_ns))
    return found


def _config_dir() -> str:
    config_home = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return os.path.join(config_home, "ncrs")


def _discover_configs() -> dict:
    """``{account-id: config path}``: ``config.yaml`` is the primary account,
    ``accounts/<id>.yaml`` a secondary one."""
    found: dict = {}
    base = _config_dir()
    primary = os.path.join(base, "config.yaml")
    if os.path.isfile(primary):
        found[PRIMARY_ID] = primary
    try:
        names = os.listdir(os.path.join(base, "accounts"))
    except OSError:
        names = []
    for name in names:
        ident, ext = os.path.splitext(name)
        if ext == ".yaml" and ident != PRIMARY_ID and _valid_account_id(ident):
            found[ident] = os.path.join(base, "accounts", name)
    return found


def _load_mount_point(config_path: str | None = None) -> str | None:
    if config_path is None:
        config_path = os.path.join(_config_dir(), "config.yaml")
    try:
        with open(config_path, encoding="utf-8") as f:
            for line in f:
                key, sep, rest = line.strip().partition(":")
                if sep and key.strip() == "mount_point":
                    val = rest.strip().strip('"').strip("'")
                    if val:
                        return val.rstrip("/")
    except (OSError, ValueError):
        pass
    return None


class _PersistentConn:
    __slots__ = ("_sock", "_rfile", "sock_path")

    def __init__(self, sock_path: str | None = None):
        self._sock = None
        self._rfile = None
        self.sock_path = sock_path  # None: the primary account's socket

    def _ensure(self):
        if self._sock is not None:
            return
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.settimeout(SOCKET_TIMEOUT)
            s.connect(self.sock_path or _sock_path())
        except OSError:
            s.close()
            raise
        self._sock = s
        self._rfile = s.makefile("rb")

    def send(self, cmd: str) -> str:
        if _has_control_char(cmd):
            return "error: control character in request"
        for attempt in range(2):
            try:
                self._ensure()
                self._sock.sendall(f"{cmd}\n".encode())
                line = self._rfile.readline()
                if not line:
                    raise ConnectionError("closed")
                return line.decode(errors="replace").strip()
            except (OSError, ConnectionError):
                self._close()
                if attempt > 0:
                    return _CONN_FAILED
        return _CONN_FAILED

    def _close(self):
        for obj in (self._rfile, self._sock):
            if obj is not None:
                try:
                    obj.close()
                except OSError:
                    pass
        self._sock = None
        self._rfile = None


_local = threading.local()  # per thread: .conns {account id: _PersistentConn}, .account


def _conn_for(acct: "_Account") -> _PersistentConn:
    conns = getattr(_local, "conns", None)
    if conns is None:
        conns = _local.conns = {}
    conn = conns.get(acct.id)
    if conn is None or conn.sock_path != acct.sock_path:
        if conn is not None:
            conn._close()
        conn = conns[acct.id] = _PersistentConn(acct.sock_path)
    return conn


class _Account:
    """One daemon: its socket, the mount point it reported, and how healthy it is."""

    def __init__(self, acct_id: str, sock_path: str):
        self.id = acct_id
        self.sock_path = sock_path
        self.config_mount: str | None = None  # from the config file, until HELLO answers
        self.hello_mount: str | None = None  # as reported by the daemon's HELLO
        self.active = False  # a path under this mount has been looked up
        self.hello_pending = False  # connection was lost: say HELLO again
        self.socket_present = False
        self.socket_ident = None  # (inode, ctime) of the socket file last seen
        self._down_until = 0.0
        self._backoff = 0.0

    @property
    def mount(self) -> str | None:
        return self.hello_mount or self.config_mount

    def available(self) -> bool:
        return time.monotonic() >= self._down_until

    def send(self, cmd: str) -> str:
        """Send one command on this thread's connection to this account. After a
        failure the account is skipped (instantly) for a growing pause, so a
        dead or wedged daemon costs one timeout, not one per file."""
        if not self.available():
            return _CONN_FAILED
        resp = _conn_for(self).send(cmd)
        if resp == _CONN_FAILED:
            self._backoff = min(max(self._backoff * 2, _BACKOFF_MIN), _BACKOFF_MAX)
            self._down_until = time.monotonic() + self._backoff
            self.hello_pending = self.active
        elif not resp.startswith("error: control"):
            self._backoff = 0.0
            self._down_until = 0.0
        return resp

    def activate(self) -> None:
        """First lookup under this account's mount: handshake off the calling
        thread, so a slow or absent daemon never stalls the file manager."""
        if self.active:
            return
        self.active = True
        self.hello_pending = False
        try:
            _POOL.submit(_check_daemon_version, self)
        except Exception:
            _log_error("activate submit")


class _Accounts:
    """The accounts this process knows about, and the mount-point routing table."""

    def __init__(self):
        self._lock = threading.Lock()
        self._by_id: dict = {}
        self._table: tuple = ()  # ((mount, prefix, account), …), deepest mount first
        self._last_scan: float | None = None

    def rescan(self, force: bool = False) -> bool:
        """Look at the socket and config dirs (no connection is opened) and add
        or drop accounts. Throttled; returns whether anything changed."""
        now = time.monotonic()
        if not force and self._last_scan is not None and now - self._last_scan < _RESCAN_INTERVAL:
            return False
        self._last_scan = now
        socks = _discover_sockets()
        cfgs = _discover_configs()
        changed = False
        with self._lock:
            ids = set(socks) | set(cfgs)
            for gone in set(self._by_id) - ids:
                del self._by_id[gone]
                changed = True
            for ident in ids:
                sock, sock_ident = socks.get(ident) or (
                    os.path.join(_socket_dirs()[0], _socket_name(ident)), None)
                cfg_mount = _load_mount_point(cfgs[ident]) if ident in cfgs else None
                acct = self._by_id.get(ident)
                if acct is None:
                    acct = self._by_id[ident] = _Account(ident, sock)
                    changed = True
                if acct.sock_path != sock or acct.config_mount != cfg_mount:
                    acct.sock_path, acct.config_mount = sock, cfg_mount
                    changed = True
                present = ident in socks
                if present and (not acct.socket_present or acct.socket_ident != sock_ident):
                    # The daemon (re)started: forget the failure pause, and
                    # re-handshake since its mount point may have changed.
                    acct._down_until = acct._backoff = 0.0
                    acct.hello_pending = acct.active
                acct.socket_present = present
                acct.socket_ident = sock_ident
            if changed:
                self._rebuild_locked()
        return changed

    def _rebuild_locked(self) -> None:
        entries = []
        for acct in self._ordered_locked():
            mount = acct.mount
            if mount:
                prefix = mount if mount.endswith("/") else mount + "/"
                entries.append((mount, prefix, acct))
        entries.sort(key=lambda e: len(e[0]), reverse=True)  # stable: ties keep id order
        self._table = tuple(entries)

    def _ordered_locked(self) -> list:
        return sorted(self._by_id.values(), key=lambda a: (a.id != PRIMARY_ID, a.id))

    def route(self, path: str) -> "_Account | None":
        """The account whose mount point contains *path* (deepest wins), or None.
        Lexical and lock-free: this is the per-file hot path."""
        for mount, prefix, acct in self._table:
            if path == mount or path.startswith(prefix):
                return acct
        return None

    def adopt_mount(self, acct: _Account, mount: str) -> None:
        with self._lock:
            if acct.hello_mount != mount:
                acct.hello_mount = mount
                self._rebuild_locked()

    def accounts(self) -> list:
        with self._lock:
            return self._ordered_locked()

    def with_mount(self) -> list:
        return [a for a in self.accounts() if a.mount]

    def primary(self) -> _Account:
        with self._lock:
            acct = self._by_id.get(PRIMARY_ID)
        return acct if acct is not None else _Account(PRIMARY_ID, _sock_path())

    def register(self, acct_id: str, sock_path: str, mount: str | None = None,
                 active: bool = False, config_mount: str | None = None) -> _Account:
        """Add an account by hand (tests, and anything that already knows it)."""
        with self._lock:
            acct = self._by_id[acct_id] = _Account(acct_id, sock_path)
            acct.hello_mount = mount
            acct.config_mount = config_mount
            acct.active = active
            acct.socket_present = True
            self._rebuild_locked()
            return acct

    def clear(self) -> None:
        with self._lock:
            self._by_id.clear()
            self._table = ()
            self._last_scan = None


_ACCOUNTS = _Accounts()


@contextlib.contextmanager
def _account_ctx(acct: _Account):
    """Make this thread's non-path commands (FILE_CHANGES, SEARCH, HELLO, …) go
    to *acct* instead of the primary account."""
    prev = getattr(_local, "account", None)
    _local.account = acct
    try:
        yield acct
    finally:
        _local.account = prev


def query_status(path: str, sock_path: str | None = None) -> str:
    """Return the sync status for *path* by querying the owning daemon's socket.

    Accepts an optional *sock_path* override for use in tests.  Returns
    ``'unknown'`` on any connection or timeout error, and for a path outside
    every known mount (without touching a socket).
    """
    if _has_control_char(path):
        return "unknown"
    if sock_path is None:
        acct = _ACCOUNTS.route(path)
        if acct is None:
            return "unknown"
        sock_path = acct.sock_path
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(SOCKET_TIMEOUT)
        s.connect(sock_path)
        with s:
            s.sendall(f"STATUS {path}\n".encode())
            line = s.makefile("rb").readline()
            if not line:
                return "unknown"
            return line.decode(errors="replace").strip()
    except (OSError, ConnectionError):
        return "unknown"


def _send_command(cmd: str) -> str:
    """Send *cmd* to the account that owns it: a path command always goes to the
    account whose mount contains the path; anything else (HELLO, FILE_CHANGES,
    SEARCH, …) goes to the account set with :func:`_account_ctx`, else to the
    primary account."""
    verb, _, arg = cmd.partition(" ")
    if verb in _PATH_VERBS:
        acct = _ACCOUNTS.route(arg)
        if acct is None:
            return "error: path not under mount"
    else:
        acct = getattr(_local, "account", None) or _ACCOUNTS.primary()
    return acct.send(cmd)


def _check_daemon_version(acct: _Account) -> None:
    """Say HELLO (protocol v3) to *acct*'s daemon, falling back to the v2 VERSION
    handshake for an older one, warn on a mismatch, and adopt the daemon's mount
    point."""
    tag = "" if acct.id == PRIMARY_ID else f":{acct.id}"
    acct.hello_pending = False
    try:
        with _account_ctx(acct):
            resp = _send_command(f"HELLO {CLIENT_ID} {PROTOCOL_VERSION}")
            if resp.startswith("OK\t"):
                fields = resp.split("\t")
                daemon_proto = fields[1] if len(fields) > 1 else ""
                if len(fields) > 3 and fields[3]:
                    _ACCOUNTS.adopt_mount(acct, fields[3].rstrip("/") or "/")
            else:
                if resp == "unknown":
                    # A v2 daemon does not know HELLO but does know VERSION.
                    resp = _send_command(f"VERSION {PROTOCOL_VERSION}")
                daemon_proto = resp.split("\t")[0] if resp else ""
        if not resp or resp.startswith("error") or daemon_proto in ("", "unknown"):
            print(
                f"[ncrs-nautilus{tag}] warning: the ncRS daemon did not report a protocol "
                f"version (extension protocol v{PROTOCOL_VERSION}). It is likely an older "
                f"build without DETAILDIR support — update the daemon to match the extension.",
                file=sys.stderr,
            )
            return
        try:
            daemon_v = int(daemon_proto)
        except ValueError:
            print(
                f"[ncrs-nautilus{tag}] warning: unexpected handshake reply from daemon: {resp!r}",
                file=sys.stderr,
            )
            return
        if daemon_v != PROTOCOL_VERSION:
            print(
                f"[ncrs-nautilus{tag}] warning: daemon protocol v{daemon_v} does not match "
                f"extension protocol v{PROTOCOL_VERSION}. Update both to the same ncRS "
                f"release; metadata may be missing or stale until then.",
                file=sys.stderr,
            )
        else:
            print(
                f"[ncrs-nautilus{tag}] connected to ncRS daemon (protocol v{daemon_v})",
                file=sys.stderr,
            )
    except Exception:
        _log_error("_check_daemon_version")


def _rescan_accounts() -> None:
    """Pool thread: pick up accounts that appeared or vanished since the last
    look. An account with a socket but no config can only learn its mount point
    from HELLO, so that one handshake is not deferred to a lookup."""
    try:
        _ACCOUNTS.rescan()
        for acct in _ACCOUNTS.accounts():
            if acct.socket_present and not acct.mount and not acct.active:
                acct.active = True
                _check_daemon_version(acct)
    except Exception:
        _log_error("_rescan_accounts")


@lru_cache(maxsize=256)
def _human_perms(raw: str) -> str:
    # Memoised: a directory's files share only a handful of distinct permission
    # strings, so this turns the per-file format into a dict lookup on the
    # update_file_info hot path.
    if not raw:
        return ""
    seen = set()
    parts = []
    for ch in raw:
        label = _PERM_FLAGS.get(ch)
        if label and label not in seen:
            seen.add(label)
            parts.append(label)
    return ", ".join(parts) if parts else raw


def _human_size(n: int) -> str:
    if n < 1024:
        return f"{n} B"
    for unit in ("KiB", "MiB", "GiB", "TiB"):
        n /= 1024.0
        if n < 1024:
            return f"{n:.1f} {unit}"
    return f"{n:.1f} PiB"


# ── Per-directory detail cache ───────────────────────────────────────────────
# The InfoProvider answers Nautilus synchronously from this cache. Nautilus calls
# update_file_info_full on the GTK main thread and eagerly for *every* child of a
# directory (not just the visible window). The first call for a cold directory
# therefore fetches the whole directory's metadata with a single blocking
# DETAILDIR round-trip (~1 ms; a few ms for thousands of entries) and populates
# the cache; every sibling call that follows is a warm cache hit served on its
# first pass. This is what keeps a large directory fast: it avoids the O(N)
# "repaint storm" of painting all N files empty, then issuing N
# invalidate_extension_info calls to force Nautilus to re-query every file. A
# stale-but-present entry is served immediately and refreshed in the background,
# which then repaints only the children whose record actually changed.
_DIR_CACHE_TTL = 30.0  # seconds
# Cap the number of cached directories so a long-lived Nautilus process that
# browses thousands of folders cannot grow this without bound. When exceeded,
# the least-recently-fetched directories are evicted; revisiting one simply
# re-fetches it with a single DETAILDIR.
_DIR_CACHE_MAX = 512
_dir_cache: dict = {}  # dir path → {basename: (sync, sharing, perms, owner, size)}
_dir_cache_ts: dict = {}  # dir path → monotonic timestamp of last fetch
_dir_inflight: set = set()  # dirs with a fetch (sync or background) in progress
_cache_lock = threading.Lock()


def _evict_dir_cache_locked() -> None:
    """Trim the directory cache to _DIR_CACHE_MAX. Caller must hold _cache_lock."""
    over = len(_dir_cache) - _DIR_CACHE_MAX
    if over <= 0:
        return
    # Evict the oldest-fetched directories; ties broken arbitrarily.
    for old in sorted(_dir_cache_ts, key=_dir_cache_ts.get)[:over]:
        _dir_cache.pop(old, None)
        _dir_cache_ts.pop(old, None)


def _parse_detaildir(resp: str) -> dict:
    result = {}
    if not resp:
        return result
    for rec in resp.split("\x1e"):
        parts = rec.split("\t")
        if len(parts) < 6:
            continue
        result[parts[0]] = (parts[1], parts[2], parts[3], parts[4], parts[5])
    return result


def _fetch_detaildir(parent: str):
    """Blocking DETAILDIR → parsed ``{basename: record}`` dict, or ``None`` on
    error. Blocks on the socket, so on the GTK main thread it must be called at
    most once per directory (the cold-miss path), never once per file."""
    resp = _send_command(f"DETAILDIR {parent}")
    if not resp or resp.startswith("error"):
        return None
    return _parse_detaildir(resp)


def _invalidate_path(path: str) -> bool:
    try:
        # Force the parent directory to re-fetch on the next request so the
        # freshly-changed file picks up its new status/metadata.
        parent = os.path.dirname(path)
        with _cache_lock:
            _dir_cache_ts.pop(parent, None)
        fi = Nautilus.FileInfo.lookup(Gio.File.new_for_path(path))
        if fi is not None:
            fi.invalidate_extension_info()
    except Exception:
        pass
    return GLib.SOURCE_REMOVE


# When more than this many entries in one directory change at once, mark the
# whole directory stale (one DETAILDIR on next access) instead of issuing a
# DETAIL per entry — past this point the batch fetch is the cheaper option.
_CHANGE_PATCH_MAX = 16


def _patch_cache_entry(path: str) -> bool:
    """Refresh one path's cached record via a single DETAIL, leaving the rest of
    its directory's cache intact. No-op (returns False) when the directory is
    not cached or the query fails. Runs on a pool thread — it blocks on the
    socket, so must never be called from the GTK main thread."""
    parent = os.path.dirname(path)
    name = os.path.basename(path)
    with _cache_lock:
        if parent not in _dir_cache:
            return False  # directory not warm — nothing to patch
    detail = _send_command(f"DETAIL {path}")
    if not detail or detail.startswith("error"):
        return False
    parts = detail.split("\t")  # status \t sharing \t perms \t owner \t size
    if len(parts) < 5:
        return False
    rec = (parts[0], parts[1], parts[2], parts[3], parts[4])
    with _cache_lock:
        entry = _dir_cache.get(parent)
        if entry is None:
            return False
        entry[name] = rec
    return True


def _refresh_changed_paths(paths) -> None:
    """Refresh changed paths' cached records in place with targeted DETAIL
    queries so a single change never re-fetches a whole large directory. When
    many entries in the same directory change at once, fall back to marking that
    directory stale (a single DETAILDIR on the next access). Runs on a pool
    thread."""
    by_dir: dict = {}
    for p in paths:
        by_dir.setdefault(os.path.dirname(p), []).append(p)
    for parent, changed in by_dir.items():
        with _cache_lock:
            cached = parent in _dir_cache
        if not cached:
            continue  # directory not warm — the next open fetches it once
        if len(changed) > _CHANGE_PATCH_MAX:
            with _cache_lock:
                _dir_cache_ts.pop(parent, None)  # bulk change → one DETAILDIR
            continue
        for p in changed:
            _patch_cache_entry(p)


_POLL_KEEP_ATTEMPTS: dict = {}
_keep_poll_active: set = set()


def _do_check_keep_done(path: str) -> None:
    """Pool thread: send STATUS; stop polling when download finishes."""
    try:
        status = _send_command(f"STATUS {path}")
        if status.split(",")[0] != "downloading":
            _keep_poll_active.discard(path)
            _POLL_KEEP_ATTEMPTS.pop(path, None)
            GLib.idle_add(_invalidate_path, path)
    except Exception:
        _log_error(f"_do_check_keep_done({path})")
        _keep_poll_active.discard(path)
        _POLL_KEEP_ATTEMPTS.pop(path, None)


def _check_keep_done(path: str) -> bool:
    """GTK main-thread timer — submits blocking STATUS to the pool, no I/O here."""
    try:
        _POLL_KEEP_ATTEMPTS[path] = _POLL_KEEP_ATTEMPTS.get(path, 0) + 1
        if _POLL_KEEP_ATTEMPTS[path] > 240 or path not in _keep_poll_active:
            _keep_poll_active.discard(path)
            _POLL_KEEP_ATTEMPTS.pop(path, None)
            return GLib.SOURCE_REMOVE
        _POOL.submit(_do_check_keep_done, path)
    except Exception:
        _log_error(f"_check_keep_done({path})")
        _keep_poll_active.discard(path)
        _POLL_KEEP_ATTEMPTS.pop(path, None)
        return GLib.SOURCE_REMOVE
    return GLib.SOURCE_CONTINUE


def _poll_keep_done(path: str) -> None:
    try:
        if path in _keep_poll_active:
            return
        _keep_poll_active.add(path)
        _POLL_KEEP_ATTEMPTS[path] = 0
        GLib.timeout_add(500, _check_keep_done, path)
    except Exception:
        _log_error(f"_poll_keep_done({path})")


# ── Column provider ──────────────────────────────────────────────────────────


class NcrsColumnProvider(GObject.GObject, Nautilus.ColumnProvider):
    def get_columns(self):
        try:
            return [
                Nautilus.Column(
                    name="NcrsExtension::sync_status",
                    attribute="ncrs_sync",
                    label="Sync",
                    description="ncRS sync status",
                ),
                Nautilus.Column(
                    name="NcrsExtension::sharing",
                    attribute="ncrs_sharing",
                    label="Sharing",
                    description="Nextcloud sharing status",
                ),
                Nautilus.Column(
                    name="NcrsExtension::permissions",
                    attribute="ncrs_permissions",
                    label="NC Permissions",
                    description="Nextcloud permission flags",
                ),
                Nautilus.Column(
                    name="NcrsExtension::owner",
                    attribute="ncrs_owner",
                    label="NC Owner",
                    description="File owner on Nextcloud",
                ),
                Nautilus.Column(
                    name="NcrsExtension::nc_size",
                    attribute="ncrs_size",
                    label="NC Size",
                    description="Size on Nextcloud (includes folder contents)",
                ),
            ]
        except Exception:
            _log_error("get_columns")
            return []


# ── Info provider ─────────────────────────────────────────────────────────────

_SYNC_LABELS = {
    "kept": "Kept locally",
    "cached": "Cached",
    "local": "Local",
    "synced": "Synced",
    "remote": "Remote",
    "downloading": "Downloading",
    "uploading": "Uploading",
    "pending": "Pending sync",
    "partial": "Partial",
    "unknown": "",
}

# Sync status → emblem name. "remote"/"synced"/"unknown" intentionally absent
# (no emblem). A dict lookup replaces a per-file if/elif chain in the hot path.
_SYNC_EMBLEMS = {
    "kept": _EMBLEM_KEPT,
    "cached": _EMBLEM_CACHED,
    "local": _EMBLEM_KEPT,
    "downloading": _EMBLEM_REMOTE,
    "uploading": _EMBLEM_UPLOADING,
    "pending": _EMBLEM_UPLOADING,  # saved locally, queued for upload — same sync arrows
    "partial": _EMBLEM_PARTIAL,
}


class NcrsInfoProvider(GObject.GObject, Nautilus.InfoProvider):
    def __init__(self):
        super().__init__()
        # Which accounts exist is read from the socket and config dirs (no
        # connection yet): an account's daemon is only contacted once a path
        # under its mount is looked up. Handshakes run off the main thread so a
        # slow/absent daemon never stalls load.
        _ACCOUNTS.rescan(force=True)
        self._poll_running = False
        self._poll_skip = 0  # 2-second ticks to skip when idle (adaptive backoff)
        GLib.timeout_add_seconds(2, self._poll_changes)

    def _poll_changes(self) -> bool:
        # Accounts can come and go while the file manager runs (a daemon started
        # later, a secondary account added or removed): look again, off-thread.
        try:
            _POOL.submit(_rescan_accounts)
        except Exception:
            _log_error("_poll_changes rescan submit")
        if self._poll_skip > 0:
            self._poll_skip = max(0, self._poll_skip - 1)
            return True
        if self._poll_running:
            return True
        self._poll_running = True
        try:
            _POOL.submit(self._do_poll_changes)
        except Exception:
            self._poll_running = False
            _log_error("_poll_changes submit")
        return True

    def _do_poll_changes(self):
        had_changes = False
        try:
            # Only accounts whose mount has been looked at are polled; each one
            # on its own connection, so a dead account costs nothing here.
            for acct in _ACCOUNTS.accounts():
                if not acct.active or not acct.mount:
                    continue
                if acct.hello_pending and acct.available():
                    _check_daemon_version(acct)  # reconnected after a failure
                try:
                    with _account_ctx(acct):
                        if self._poll_account(acct):
                            had_changes = True
                except Exception:
                    _log_error(f"_poll_changes({acct.id})")
        except Exception:
            _log_error("_poll_changes")
        finally:
            # Set _poll_skip before clearing _poll_running so the GLib timer
            # cannot observe _poll_running=False with a stale _poll_skip value.
            self._poll_skip = 0 if had_changes else min(self._poll_skip + 1, 4)
            self._poll_running = False

    def _poll_account(self, acct: _Account) -> bool:
        """One poll of one account's change feeds; True when it had changes."""
        had_changes = False
        # Paths whose metadata/status changed in place — refreshed with a
        # targeted DETAIL per entry rather than a whole-directory re-fetch.
        refresh_paths = []

        # Structural changes → VFS ops that generate kernel inotify events.
        fc_resp = _send_command("FILE_CHANGES")
        if fc_resp and not fc_resp.startswith("error"):
            entries = [e for e in fc_resp.split("\t") if ":" in e]
            if entries:
                had_changes = True
            mount_prefix = (acct.mount or "").rstrip("/") + "/"
            for entry in entries:
                kind, path = entry.split(":", 1)
                targets = path.split("\x1e", 1) if kind == "R" else [path]
                # Inside this account's mount, and not inside a deeper one
                # that belongs to another account.
                if not all(
                    _inside_mount(t, mount_prefix) and _ACCOUNTS.route(t) is acct
                    for t in targets
                ):
                    _log_error(f"FILE_CHANGES entry outside the mount ignored: {entry!r}")
                    continue
                try:
                    if kind == "A":
                        fd = os.open(path, os.O_CREAT | os.O_WRONLY, 0o600)
                        os.close(fd)
                    elif kind == "D":
                        os.unlink(path)
                    elif kind == "M":
                        # Content/metadata changed in place; refresh just this
                        # entry instead of invalidating the whole directory.
                        refresh_paths.append(path)
                    elif kind == "DA":
                        os.mkdir(path, 0o755)
                    elif kind == "DD":
                        os.rmdir(path)
                    elif kind == "R":
                        old_path, new_path = path.split("\x1e", 1)
                        os.rename(old_path, new_path)
                except OSError:
                    pass
                except ValueError:
                    _log_error(f"malformed FILE_CHANGES entry: {entry!r}")

        # Directories/files the daemon flagged (e.g. from notify_push).
        resp = _send_command("CHANGES")
        if resp and not resp.startswith("error"):
            changed = [p for p in resp.split("\t") if p]
            if changed:
                had_changes = True
            refresh_paths.extend(changed)

        if refresh_paths:
            # De-duplicate while preserving order.
            seen = set()
            refresh_paths = [
                p for p in refresh_paths if not (p in seen or seen.add(p))
            ]
            # Patch the changed entries in place; only a directory with many
            # simultaneous changes falls back to a single DETAILDIR re-fetch.
            _refresh_changed_paths(refresh_paths)

            def _invalidate():
                for p in refresh_paths:
                    try:
                        fi = Nautilus.FileInfo.lookup(Gio.File.new_for_path(p))
                        if fi is not None:
                            fi.invalidate_extension_info()
                    except Exception:
                        pass
                return GLib.SOURCE_REMOVE

            GLib.idle_add(_invalidate)
        return had_changes

    def update_file_info_full(self, provider, handle, closure, file_info):
        # Answer synchronously (return COMPLETE, never call the async
        # update_complete_invoke — that is only for IN_PROGRESS results and
        # calling it on a synchronous return triggers Nautilus's "Unexpected
        # plugin response: handle=(nil)" and drops the completion).
        #
        # Hot path: runs once per file — thousands of times for a large folder —
        # so it minimises work. A single get_uri() replaces get_uri_scheme() +
        # get_location() + get_path() (three GObject round-trips → one), and the
        # common warm-cache read is done without the lock: dict.get is atomic
        # under the GIL and we keep the returned reference, so a concurrent
        # background refresh (which rebinds _dir_cache[parent]) cannot corrupt it.
        try:
            uri = file_info.get_uri()
            if not uri or not uri.startswith("file://"):
                return _COMPLETE
            path = unquote(uri[7:])  # "file://" + "/abs/path"; matches get_path()
            # Lexical, lock-free: which account (if any) mounts this path?
            acct = _ACCOUNTS.route(path)
            if acct is None:
                return _COMPLETE
            if not acct.active:
                acct.activate()  # first lookup under this mount: handshake off-thread

            parent, _, name = path.rpartition("/")

            # Warm hit — serve immediately, no lock.
            entry = _dir_cache.get(parent)
            if entry is not None:
                ent = entry.get(name)
                if ent is not None:
                    self._apply_detail(file_info, ent)
                if (time.monotonic() - _dir_cache_ts.get(parent, 0.0)) >= _DIR_CACHE_TTL:
                    self._ensure_dir_fetch(parent)  # stale → refresh in background
                return _COMPLETE

            # Cold directory: claim a single synchronous fetch. The claim touches
            # _dir_inflight, which pool threads also mutate, so it is guarded.
            claim_sync = False
            with _cache_lock:
                entry = _dir_cache.get(parent)
                if entry is None and parent not in _dir_inflight:
                    _dir_inflight.add(parent)
                    claim_sync = True

            if claim_sync:
                # One blocking DETAILDIR warms the whole directory so this file
                # and every sibling are served on their first pass — no
                # paint-empty-then-invalidate-all repaint storm across N files.
                parsed = _fetch_detaildir(parent)
                with _cache_lock:
                    _dir_inflight.discard(parent)
                    if parsed is not None:
                        _dir_cache[parent] = parsed
                        _dir_cache_ts[parent] = time.monotonic()
                        _evict_dir_cache_locked()
                if parsed is not None:
                    ent = parsed.get(name)
                    if ent is not None:
                        self._apply_detail(file_info, ent)
                else:
                    # Daemon slow/unavailable: hand off to the background path so
                    # we neither block again on the next sibling nor lose the retry.
                    self._ensure_dir_fetch(parent)
            elif entry is not None:
                # Another call filled the cache between the lock-free miss and the
                # claim; serve from it.
                ent = entry.get(name)
                if ent is not None:
                    self._apply_detail(file_info, ent)

            return _COMPLETE
        except Exception:
            _log_error("update_file_info_full")
            return _FAILED

    def cancel_update(self, provider, handle):
        # We answer synchronously, so there is never an outstanding async
        # operation to cancel. Present so nautilus-python does not warn.
        pass

    def _apply_detail(self, file_info, ent):
        # Hot path: called once per file in a directory (2000+ times for a large
        # folder). Every GObject call crosses into C, so we make as few as
        # possible — an unset extension attribute renders as a blank column and
        # Nautilus clears these before each update, so skipping empty values is
        # equivalent to setting "" but avoids the call. Most remote files have
        # empty sharing/perms/owner and size 0, i.e. one attribute instead of five.
        sync, sharing, perms, owner, size_str = ent
        try:
            emblem = _SYNC_EMBLEMS.get(sync)
            if emblem:
                file_info.add_emblem(emblem)
            if sharing:
                file_info.add_emblem(_EMBLEM_SHARED)
                file_info.add_string_attribute("ncrs_sharing", sharing)

            label = _SYNC_LABELS.get(sync, "")
            if label:
                file_info.add_string_attribute("ncrs_sync", label)
            if perms:
                file_info.add_string_attribute("ncrs_permissions", _human_perms(perms))
            if owner:
                file_info.add_string_attribute("ncrs_owner", owner)
            if size_str and size_str != "0":
                try:
                    size_val = int(size_str)
                    if size_val > 0:
                        file_info.add_string_attribute("ncrs_size", _human_size(size_val))
                except ValueError:
                    pass
        except Exception:
            _log_error("_apply_detail")

    def _ensure_dir_fetch(self, parent):
        with _cache_lock:
            if parent in _dir_inflight:
                return
            fresh = (time.monotonic() - _dir_cache_ts.get(parent, 0.0)) < _DIR_CACHE_TTL
            if fresh and parent in _dir_cache:
                return
            _dir_inflight.add(parent)
        try:
            _POOL.submit(self._do_dir_fetch, parent)
        except Exception:
            with _cache_lock:
                _dir_inflight.discard(parent)
            _log_error("_ensure_dir_fetch submit")

    def _do_dir_fetch(self, parent):
        # Background path: used to refresh a stale directory, or as the fallback
        # when a cold synchronous fetch could not reach the daemon. Repaints only
        # the children whose record actually changed since the last snapshot, so
        # a refresh never re-invalidates a whole large directory.
        try:
            with _cache_lock:
                old = dict(_dir_cache.get(parent) or {})
            parsed = _fetch_detaildir(parent)
            if parsed is None:
                return
            with _cache_lock:
                _dir_cache[parent] = parsed
                _dir_cache_ts[parent] = time.monotonic()
                _evict_dir_cache_locked()

            # Changed = every child when the directory was previously empty (a
            # degraded cold fetch), and none when a refresh finds no changes.
            changed = [n for n, rec in parsed.items() if old.get(n) != rec]
            if not changed:
                return

            def _invalidate_changed():
                for child_name in changed:
                    try:
                        child = os.path.join(parent, child_name)
                        fi = Nautilus.FileInfo.lookup(Gio.File.new_for_path(child))
                        if fi is not None:
                            fi.invalidate_extension_info()
                    except Exception:
                        pass
                return GLib.SOURCE_REMOVE

            GLib.idle_add(_invalidate_changed)
        except Exception:
            _log_error(f"_do_dir_fetch({parent})")
        finally:
            with _cache_lock:
                _dir_inflight.discard(parent)


# ── Menu provider ─────────────────────────────────────────────────────────────


class NcrsMenuProvider(GObject.GObject, Nautilus.MenuProvider):
    def __init__(self):
        super().__init__()
        _ACCOUNTS.rescan()  # throttled; the info provider usually did it already

    def get_file_items(self, *args):
        try:
            files = args[-1] if args else []
            if not _ACCOUNTS.with_mount():
                return []

            # Each action is sent per path, to the account that mounts it, so a
            # selection may even span accounts.
            paths = []
            for f in files:
                if f.get_uri_scheme() != "file":
                    continue
                path = f.get_location().get_path()
                if path and _ACCOUNTS.route(path) is not None:
                    paths.append(path)

            if not paths:
                return []

            # Both items are always shown — no per-file STATUS queries on the
            # main thread. Keep/Evict are idempotent on the daemon side.
            items = []
            keep = Nautilus.MenuItem(
                name="NcrsMenuProvider::KeepLocally",
                label="Keep Locally",
                tip="Download and keep a local copy of the selected files",
            )
            keep.connect("activate", self._on_keep_locally, paths)
            items.append(keep)

            evict = Nautilus.MenuItem(
                name="NcrsMenuProvider::EvictLocally",
                label="Don't Keep Locally",
                tip="Remove the local copy and free disk space",
            )
            evict.connect("activate", self._on_evict_locally, paths)
            items.append(evict)

            view_web = Nautilus.MenuItem(
                name="NcrsMenuProvider::ViewInWeb",
                label="View in Nextcloud Web",
                tip="Open this file in the Nextcloud web interface",
            )
            view_web.connect("activate", self._on_view_in_web, paths)
            items.append(view_web)

            return items
        except Exception:
            _log_error("get_file_items")
            return []

    def _on_view_in_web(self, _menu_item, paths):
        def _do():
            try:
                for path in paths:
                    url = _send_command(f"WEBURL {path}")
                    if url.startswith("http"):
                        subprocess.Popen(
                            ["xdg-open", url],
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                        )
            except Exception:
                _log_error("_on_view_in_web")

        _POOL.submit(_do)

    def _on_keep_locally(self, _menu_item, paths):
        def _do():
            try:
                for path in paths:
                    _send_command(f"KEEP {path}")
                for path in paths:
                    GLib.idle_add(_invalidate_path, path)
                for path in paths:
                    _POOL.submit(_poll_keep_done, path)
            except Exception:
                _log_error("_on_keep_locally")

        _POOL.submit(_do)

    def _on_evict_locally(self, _menu_item, paths):
        def _do():
            try:
                for path in paths:
                    _send_command(f"EVICT {path}")
                for path in paths:
                    GLib.idle_add(_invalidate_path, path)
            except Exception:
                _log_error("_on_evict_locally")

        _POOL.submit(_do)

    def get_background_items(self, *args):
        try:
            if not _ACCOUNTS.with_mount():
                return []
            search_item = Nautilus.MenuItem(
                name="NcrsMenuProvider::SearchNextcloud",
                label="Search Nextcloud...",
                tip="Search files across your Nextcloud instance",
            )
            search_item.connect("activate", self._on_search)
            return [search_item]
        except Exception:
            _log_error("get_background_items")
            return []

    def _on_search(self, _menu_item, *_args):
        GLib.idle_add(self._show_search_dialog)

    def _show_search_dialog(self):
        try:
            dialog = _SearchDialog()
            dialog.present()
        except Exception:
            _log_error("_show_search_dialog")
        return GLib.SOURCE_REMOVE


def _search_account(acct: _Account, term: str):
    """``(groups, None)`` or ``(None, error)`` for one account."""
    with _account_ctx(acct):
        resp = _send_command(f"SEARCH {term}")
    if resp.startswith("error"):
        return None, resp
    try:
        return json.loads(resp), None
    except ValueError:
        return None, "error: bad search reply"


def _search_all_accounts(term: str):
    """Search every account that has a mount, concurrently (a wedged daemon must
    not hold up the others), and merge the result groups. With one account the
    groups are returned as they came; with several answering, each group's
    heading is suffixed with its account id. ``(None, error)`` if none answered."""
    accts = [a for a in _ACCOUNTS.with_mount() if a.available()]
    if not accts:
        return None, _CONN_FAILED
    with ThreadPoolExecutor(max_workers=len(accts), thread_name_prefix="ncrs-search") as ex:
        outcomes = list(ex.map(lambda a: (a, *_search_account(a, term)), accts))
    answered = [(a, g) for a, g, _e in outcomes if g is not None]
    if not answered:
        return None, outcomes[0][2]
    if len(answered) == 1:
        return answered[0][1], None
    merged = []
    for acct, groups in answered:
        for group in groups:
            group = dict(group)
            group["provider_name"] = f"{group.get('provider_name', '')} ({acct.id})"
            merged.append(group)
    return merged, None


class _SearchDialog(Gtk.Window):
    def __init__(self):
        super().__init__(
            title="Search Nextcloud", default_width=600, default_height=450
        )

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        box.set_margin_top(12)
        box.set_margin_bottom(12)
        box.set_margin_start(12)
        box.set_margin_end(12)
        self.set_child(box)

        hbox = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        self._entry = Gtk.Entry()
        self._entry.set_hexpand(True)
        self._entry.set_placeholder_text("Search term...")
        self._entry.connect("activate", self._on_search)
        hbox.append(self._entry)

        btn = Gtk.Button(label="Search")
        btn.connect("clicked", self._on_search)
        hbox.append(btn)
        box.append(hbox)

        self._spinner = Gtk.Spinner()
        box.append(self._spinner)

        scroll = Gtk.ScrolledWindow()
        scroll.set_vexpand(True)
        self._results_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        scroll.set_child(self._results_box)
        box.append(scroll)

    def _on_search(self, _widget):
        term = self._entry.get_text().strip()
        if not term:
            return
        self._spinner.start()
        self._clear_results()
        _POOL.submit(self._do_search, term)

    def _clear_results(self):
        while True:
            child = self._results_box.get_first_child()
            if child is None:
                break
            self._results_box.remove(child)

    def _do_search(self, term):
        try:
            groups, error = _search_all_accounts(term)
            if groups is None:
                GLib.idle_add(self._show_error, error)
                return
            GLib.idle_add(self._show_results, groups)
        except Exception:
            _log_error(f"_do_search({term})")
            GLib.idle_add(self._show_error, "Search failed")

    def _show_error(self, msg):
        self._spinner.stop()
        label = Gtk.Label(label=msg)
        label.set_halign(Gtk.Align.START)
        self._results_box.append(label)
        return GLib.SOURCE_REMOVE

    def _show_results(self, groups):
        self._spinner.stop()
        self._clear_results()
        if not groups:
            label = Gtk.Label(label="No results found.")
            label.set_halign(Gtk.Align.START)
            self._results_box.append(label)
            return GLib.SOURCE_REMOVE
        for group in groups:
            header = Gtk.Label()
            header.set_markup(
                f"<b>{GLib.markup_escape_text(group.get('provider_name', ''))}</b>"
            )
            header.set_halign(Gtk.Align.START)
            self._results_box.append(header)
            for entry in group.get("entries", []):
                row = self._make_result_row(entry)
                self._results_box.append(row)
        return GLib.SOURCE_REMOVE

    def _make_result_row(self, entry):
        btn = Gtk.Button()
        btn.set_has_frame(False)
        hbox = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        vbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        title = Gtk.Label(label=entry.get("title", ""))
        title.set_halign(Gtk.Align.START)
        title.set_ellipsize(3)  # PANGO_ELLIPSIZE_END
        vbox.append(title)
        subline = entry.get("subline", "")
        if subline:
            sub = Gtk.Label(label=subline)
            sub.set_halign(Gtk.Align.START)
            sub.set_ellipsize(3)
            sub.add_css_class("dim-label")
            vbox.append(sub)
        hbox.append(vbox)
        btn.set_child(hbox)
        url = entry.get("resource_url", "")
        if url:
            btn.connect("clicked", self._on_open_url, url)
        return btn

    @staticmethod
    def _on_open_url(_btn, url):
        try:
            subprocess.Popen(
                ["xdg-open", url],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except Exception:
            _log_error(f"_on_open_url({url})")
