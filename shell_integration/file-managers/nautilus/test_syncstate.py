"""
Unit tests for the ncRS Nautilus extension helper functions.

Run with:  python3 -m pytest shell_integration/file-managers/nautilus/test_syncstate.py -v
       or: python3 -m unittest discover -s shell_integration/file-managers/nautilus
"""

import os
import socket
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

# Import only the pure-Python parts; skip the gi/Nautilus import.
# We do this by loading the module source directly after monkey-patching
# the import so tests can run without Nautilus installed.
import sys
import types

# ── Provide stub gi/Nautilus so the module can be imported in CI ──────────────
if "gi" not in sys.modules:
    gi_stub = types.ModuleType("gi")
    def require_version(ns, ver): pass
    gi_stub.require_version = require_version
    sys.modules["gi"] = gi_stub

repo = sys.modules.get("gi.repository")
if repo is None:
    repo = types.ModuleType("gi.repository")
    sys.modules["gi.repository"] = repo

class _GObjectBase:
    """Minimal GObject stand-in."""
    def __init__(self, *a, **kw): pass

class _InfoProvider:    pass
class _MenuProvider:    pass
class _ColumnProvider:  pass

_GLib_stub = types.SimpleNamespace(
    SOURCE_REMOVE=False,
    idle_add=lambda f, *a: None,
    timeout_add_seconds=lambda *a: None,
    markup_escape_text=lambda s: s,
)
_GObject_stub = types.SimpleNamespace(GObject=_GObjectBase)
_Nautilus_stub = types.SimpleNamespace(
    InfoProvider=_InfoProvider,
    MenuProvider=_MenuProvider,
    ColumnProvider=_ColumnProvider,
    OperationResult=types.SimpleNamespace(COMPLETE=0, IN_PROGRESS=1, FAILED=2),
    info_provider_update_complete_invoke=lambda *a: None,
    Column=lambda **kw: None,
    MenuItem=lambda **kw: types.SimpleNamespace(connect=lambda *a: None),
    FileInfo=types.SimpleNamespace(lookup=lambda *a: None),
)
_Gio_stub = types.SimpleNamespace(
    File=types.SimpleNamespace(new_for_path=lambda p: None),
)
_Gtk_stub = types.SimpleNamespace(
    Window=_GObjectBase,
    Box=_GObjectBase,
    Button=_GObjectBase,
    Entry=_GObjectBase,
    Label=_GObjectBase,
    ScrolledWindow=_GObjectBase,
    Spinner=_GObjectBase,
    Orientation=types.SimpleNamespace(VERTICAL=0, HORIZONTAL=1),
    Align=types.SimpleNamespace(START=0),
)

for _name, _stub in (
    ("GLib", _GLib_stub),
    ("GObject", _GObject_stub),
    ("Nautilus", _Nautilus_stub),
    ("Gio", _Gio_stub),
    ("Gtk", _Gtk_stub),
):
    if not hasattr(repo, _name):
        setattr(repo, _name, _stub)

# ── Now import the extension ──────────────────────────────────────────────────
sys.path.insert(0, os.path.dirname(__file__))
import importlib
syncstate = importlib.import_module("syncstate")
query_status = syncstate.query_status


# ── Helpers ───────────────────────────────────────────────────────────────────

def _start_mock_server(sock_path: str, responses: dict[str, str]) -> threading.Thread:
    """
    Minimal Unix socket server for testing.

    *responses* maps a path string to the status string the server should reply.
    Unknown paths get 'unknown'.
    """
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(5)
    srv.settimeout(2)

    def _serve():
        try:
            while True:
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    break
                with conn:
                    data = b""
                    while b"\n" not in data:
                        chunk = conn.recv(256)
                        if not chunk:
                            break
                        data += chunk
                    line = data.decode().strip()
                    if line.startswith("STATUS "):
                        path = line[len("STATUS "):]
                        reply = responses.get(path, "unknown")
                    else:
                        reply = "unknown"
                    conn.sendall((reply + "\n").encode())
        finally:
            srv.close()

    t = threading.Thread(target=_serve, daemon=True)
    t.start()
    return t


# ── Tests ─────────────────────────────────────────────────────────────────────

class TestQueryStatus(unittest.TestCase):

    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix="ncrs_test_")
        self.sock_path = os.path.join(self.tmpdir, "ncrs.sock")

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def test_returns_unknown_when_no_socket(self):
        """Returns 'unknown' when the daemon socket does not exist."""
        status = query_status("/any/path", sock_path=self.sock_path)
        self.assertEqual(status, "unknown")

    def test_local_status(self):
        """Returns 'local' for a file the daemon marks as cached."""
        _start_mock_server(self.sock_path, {"/mnt/ncrs/report.pdf": "local"})
        status = query_status("/mnt/ncrs/report.pdf", sock_path=self.sock_path)
        self.assertEqual(status, "local")

    def test_remote_status(self):
        """Returns 'remote' for a file not yet downloaded."""
        _start_mock_server(self.sock_path, {"/mnt/ncrs/big.iso": "remote"})
        status = query_status("/mnt/ncrs/big.iso", sock_path=self.sock_path)
        self.assertEqual(status, "remote")

    def test_synced_status(self):
        _start_mock_server(self.sock_path, {"/mnt/ncrs/doc.txt": "synced"})
        status = query_status("/mnt/ncrs/doc.txt", sock_path=self.sock_path)
        self.assertEqual(status, "synced")

    def test_unknown_path_returns_unknown(self):
        """Daemon replies 'unknown' for a path it hasn't seen."""
        _start_mock_server(self.sock_path, {})  # no known paths
        status = query_status("/not/in/mount", sock_path=self.sock_path)
        self.assertEqual(status, "unknown")

    def test_multiple_queries_same_server(self):
        """The server can answer multiple sequential queries."""
        _start_mock_server(self.sock_path, {
            "/mnt/a": "local",
            "/mnt/b": "remote",
        })
        self.assertEqual(query_status("/mnt/a", sock_path=self.sock_path), "local")
        self.assertEqual(query_status("/mnt/b", sock_path=self.sock_path), "remote")
        self.assertEqual(query_status("/mnt/c", sock_path=self.sock_path), "unknown")

    def test_timeout_returns_unknown(self):
        """Returns 'unknown' if the daemon accepts but never replies."""
        # Server that accepts but hangs.
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(self.sock_path)
        srv.listen(1)

        def _hang():
            try:
                conn, _ = srv.accept()
                # Intentionally never send a reply; hold connection open briefly.
                import time; time.sleep(2)
                conn.close()
            finally:
                srv.close()

        threading.Thread(target=_hang, daemon=True).start()
        status = query_status("/mnt/ncrs/file", sock_path=self.sock_path)
        self.assertEqual(status, "unknown")


class TestLoadMountPoint(unittest.TestCase):

    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix="ncrs_test_cfg_")

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def test_parses_mount_point(self):
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('url: "https://cloud.example.com"\nmount_point: "/home/user/ncrs"\n')
        self.assertEqual(syncstate._load_mount_point(cfg), "/home/user/ncrs")

    def test_strips_trailing_slash(self):
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('mount_point: "/home/user/ncrs/"\n')
        self.assertEqual(syncstate._load_mount_point(cfg), "/home/user/ncrs")

    def test_quoted_value(self):
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('mount_point: "/home/user/my cloud"\n')
        self.assertEqual(syncstate._load_mount_point(cfg), "/home/user/my cloud")

    def test_missing_file_returns_none(self):
        self.assertIsNone(syncstate._load_mount_point("/nonexistent/config.yaml"))

    def test_empty_value_returns_none(self):
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('mount_point: ""\n')
        self.assertIsNone(syncstate._load_mount_point(cfg))

    def test_no_mount_point_key_returns_none(self):
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('url: "https://cloud.example.com"\nusername: alice\n')
        self.assertIsNone(syncstate._load_mount_point(cfg))

    def test_similar_key_not_matched(self):
        """mount_point_override: must NOT match the mount_point: parser."""
        cfg = os.path.join(self.tmpdir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('mount_point_override: "/other"\n')
        self.assertIsNone(syncstate._load_mount_point(cfg))

    def test_xdg_config_home_env_path(self):
        """Default path uses XDG_CONFIG_HOME when set."""
        cfg_dir = os.path.join(self.tmpdir, "ncrs")
        os.makedirs(cfg_dir)
        cfg = os.path.join(cfg_dir, "config.yaml")
        with open(cfg, "w") as f:
            f.write('mount_point: "/home/user/cloud"\n')
        old = os.environ.get("XDG_CONFIG_HOME")
        try:
            os.environ["XDG_CONFIG_HOME"] = self.tmpdir
            result = syncstate._load_mount_point()   # no explicit path → uses env
            self.assertEqual(result, "/home/user/cloud")
        finally:
            if old is None:
                os.environ.pop("XDG_CONFIG_HOME", None)
            else:
                os.environ["XDG_CONFIG_HOME"] = old


class TestHumanPerms(unittest.TestCase):

    def test_known_flags(self):
        result = syncstate._human_perms("RGWCD")
        labels = result.split(", ")
        self.assertIn("Read", labels)
        self.assertIn("Write", labels)
        self.assertIn("Create", labels)
        self.assertIn("Delete", labels)

    def test_empty_string(self):
        self.assertEqual(syncstate._human_perms(""), "")

    def test_unknown_flag_falls_through_to_raw(self):
        """A string of entirely unknown chars should return the raw string."""
        result = syncstate._human_perms("XYZ")
        self.assertEqual(result, "XYZ")

    def test_duplicate_flags_not_repeated(self):
        """Repeated flag chars must not produce duplicate labels."""
        result = syncstate._human_perms("GGW")
        labels = result.split(", ")
        self.assertEqual(labels.count("Read"), 1, "Read should appear only once")

    def test_shared_flag(self):
        result = syncstate._human_perms("S")
        self.assertIn("Shared", result)


class TestHumanSize(unittest.TestCase):

    def test_bytes(self):
        self.assertEqual(syncstate._human_size(0), "0 B")
        self.assertEqual(syncstate._human_size(1023), "1023 B")

    def test_kib_boundary(self):
        self.assertEqual(syncstate._human_size(1024), "1.0 KiB")

    def test_mib(self):
        self.assertEqual(syncstate._human_size(1024 * 1024), "1.0 MiB")

    def test_gib(self):
        self.assertEqual(syncstate._human_size(1024 ** 3), "1.0 GiB")

    def test_fractional(self):
        result = syncstate._human_size(1536)   # 1.5 KiB
        self.assertEqual(result, "1.5 KiB")


class TestPersistentConnRetry(unittest.TestCase):

    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix="ncrs_conn_test_")
        self.sock_path = os.path.join(self.tmpdir, "ncrs.sock")

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def test_reconnects_after_server_closes_connection(self):
        """
        _PersistentConn must reconnect and succeed if the server closes the
        connection after the first reply (e.g., daemon restart).
        """
        request_count = [0]

        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(self.sock_path)
        srv.listen(5)
        srv.settimeout(3)

        def _serve():
            try:
                while True:
                    try:
                        conn, _ = srv.accept()
                    except socket.timeout:
                        break
                    request_count[0] += 1
                    data = b""
                    while b"\n" not in data:
                        chunk = conn.recv(256)
                        if not chunk:
                            break
                        data += chunk
                    conn.sendall(b"synced\n")
                    conn.close()   # close after first reply → forces reconnect
            finally:
                srv.close()

        threading.Thread(target=_serve, daemon=True).start()

        # Monkey-patch the socket path so _PersistentConn connects to our server.
        original = syncstate._sock_path
        syncstate._sock_path = lambda: self.sock_path
        try:
            conn = syncstate._PersistentConn()
            first  = conn.send("STATUS /a")
            second = conn.send("STATUS /b")  # triggers reconnect
            self.assertEqual(first,  "synced")
            self.assertEqual(second, "synced")
            self.assertGreaterEqual(request_count[0], 2,
                "server should have received at least 2 connections")
        finally:
            syncstate._sock_path = original


class TestUploadingStatus(unittest.TestCase):
    """Verify the 'uploading' status string is wired up in syncstate."""

    def test_uploading_label_present(self):
        """'uploading' must appear in _SYNC_LABELS so Nautilus column shows text."""
        self.assertIn("uploading", syncstate._SYNC_LABELS,
                      "_SYNC_LABELS must contain 'uploading'")

    def test_uploading_label_value(self):
        self.assertEqual(syncstate._SYNC_LABELS.get("uploading"), "Uploading")

    def test_emblem_uploading_constant_defined(self):
        """_EMBLEM_UPLOADING must be defined (non-empty string)."""
        self.assertTrue(
            hasattr(syncstate, "_EMBLEM_UPLOADING"),
            "syncstate must export _EMBLEM_UPLOADING",
        )
        self.assertIsInstance(syncstate._EMBLEM_UPLOADING, str)
        self.assertTrue(syncstate._EMBLEM_UPLOADING,
                        "_EMBLEM_UPLOADING must not be empty")

    def test_uploading_emblem_same_family_as_remote(self):
        """_EMBLEM_REMOTE and _EMBLEM_UPLOADING must both be non-empty icon names."""
        self.assertTrue(hasattr(syncstate, "_EMBLEM_REMOTE"))
        self.assertIsInstance(syncstate._EMBLEM_REMOTE, str)
        self.assertTrue(syncstate._EMBLEM_REMOTE)


class _FakeFileInfo:
    """Records emblems and attributes set by the extension."""

    def __init__(self, path, scheme="file"):
        self._path = path
        self._scheme = scheme
        self.emblems = []
        self.attrs = {}

    def get_uri_scheme(self):
        return self._scheme

    def get_uri(self):
        from urllib.parse import quote
        if self._scheme == "file":
            return "file://" + quote(self._path)
        return self._scheme + "://" + self._path

    def get_location(self):
        return types.SimpleNamespace(get_path=lambda: self._path)

    def add_emblem(self, name):
        self.emblems.append(name)

    def add_string_attribute(self, key, value):
        self.attrs[key] = value


class TestParseDetailDir(unittest.TestCase):
    def test_parses_records(self):
        resp = "a.txt\tkept\tShared by you\tRGDNVW\tAlice\t100"
        resp += "\x1e" + "sub\tremote\t\t\t\t4096"
        parsed = syncstate._parse_detaildir(resp)
        self.assertEqual(parsed["a.txt"], ("kept", "Shared by you", "RGDNVW", "Alice", "100"))
        self.assertEqual(parsed["sub"], ("remote", "", "", "", "4096"))

    def test_empty_response(self):
        self.assertEqual(syncstate._parse_detaildir(""), {})

    def test_skips_malformed_records(self):
        parsed = syncstate._parse_detaildir("short\tonly\ttwo\x1ea\tkept\ts\tp\to\t5")
        self.assertNotIn("short", parsed)
        self.assertIn("a", parsed)


class TestInfoProviderSyncCache(unittest.TestCase):
    """The InfoProvider must answer synchronously (COMPLETE) and warm the whole
    directory with a single DETAILDIR call rather than one query per file."""

    def setUp(self):
        # Run pool tasks and idle callbacks inline so the test is deterministic.
        self._orig_submit = syncstate._POOL.submit
        self._orig_idle = syncstate.GLib.idle_add
        self._orig_send = syncstate._send_command
        syncstate._POOL.submit = lambda fn, *a: (fn(*a), None)[1]
        syncstate.GLib.idle_add = lambda fn, *a: (fn(*a), None)[1]
        # Reset module cache
        with syncstate._cache_lock:
            syncstate._dir_cache.clear()
            syncstate._dir_cache_ts.clear()
            syncstate._dir_inflight.clear()

    def tearDown(self):
        syncstate._POOL.submit = self._orig_submit
        syncstate.GLib.idle_add = self._orig_idle
        syncstate._send_command = self._orig_send
        syncstate._ACCOUNTS.clear()

    def _make_provider(self, mount="/mnt/ncrs"):
        prov = syncstate.NcrsInfoProvider.__new__(syncstate.NcrsInfoProvider)
        # The primary account, already handshaken (active), mounted at `mount`.
        syncstate._ACCOUNTS.clear()
        syncstate._ACCOUNTS.register(
            "default", "/nonexistent/ncrs.sock", mount=mount, active=True
        )
        prov._poll_running = False
        prov._poll_skip = 0
        return prov

    def test_one_detaildir_call_warms_all_children(self):
        calls = []

        def fake_send(cmd):
            calls.append(cmd)
            if cmd.startswith("DETAILDIR "):
                return (
                    "a.txt\tkept\t\tRGDNVW\tAlice\t100"
                    "\x1e" + "b.txt\tremote\t\t\t\t0"
                )
            return "error"

        syncstate._send_command = fake_send
        prov = self._make_provider()

        # First request for a.txt: cold dir → one synchronous DETAILDIR, and
        # a.txt is served on this first pass (no paint-empty-then-repaint).
        fi_a = _FakeFileInfo("/mnt/ncrs/dir/a.txt")
        res = prov.update_file_info_full(None, None, None, fi_a)
        self.assertEqual(res, syncstate.Nautilus.OperationResult.COMPLETE)
        self.assertEqual(calls, ["DETAILDIR /mnt/ncrs/dir"])
        self.assertEqual(fi_a.attrs.get("ncrs_sync"), "Kept locally",
                         "cold file served synchronously from the sync fetch")

        # A second file in the same dir must NOT trigger another socket call.
        fi_b = _FakeFileInfo("/mnt/ncrs/dir/b.txt")
        res = prov.update_file_info_full(None, None, None, fi_b)
        self.assertEqual(res, syncstate.Nautilus.OperationResult.COMPLETE)
        self.assertEqual(calls, ["DETAILDIR /mnt/ncrs/dir"], "cache hit: no extra query")

        # And b.txt was served synchronously from the warmed cache.
        self.assertEqual(fi_b.attrs.get("ncrs_sync"), "Remote")

    def test_cache_hit_applies_metadata(self):
        syncstate._send_command = lambda cmd: "f\tkept\tShared by you\tRGDNVW\tAlice\t2048"
        prov = self._make_provider()
        # First call is a cache miss: it paints nothing but warms the directory.
        prov.update_file_info_full(None, None, None, _FakeFileInfo("/mnt/ncrs/dir/f"))
        # Nautilus re-requests after the invalidation; now it is a cache hit.
        fi = _FakeFileInfo("/mnt/ncrs/dir/f")
        prov.update_file_info_full(None, None, None, fi)
        self.assertEqual(fi.attrs.get("ncrs_sync"), "Kept locally")
        self.assertEqual(fi.attrs.get("ncrs_owner"), "Alice")
        self.assertEqual(fi.attrs.get("ncrs_permissions"), syncstate._human_perms("RGDNVW"))
        self.assertIn(syncstate._EMBLEM_SHARED, fi.emblems)

    def test_outside_mount_returns_complete_without_query(self):
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "error"
        prov = self._make_provider()
        fi = _FakeFileInfo("/home/user/elsewhere/x.txt")
        res = prov.update_file_info_full(None, None, None, fi)
        self.assertEqual(res, syncstate.Nautilus.OperationResult.COMPLETE)
        self.assertEqual(calls, [], "files outside the mount must not hit the daemon")

    def test_non_file_scheme_ignored(self):
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "error"
        prov = self._make_provider()
        fi = _FakeFileInfo("/mnt/ncrs/dir/a.txt", scheme="recent")
        res = prov.update_file_info_full(None, None, None, fi)
        self.assertEqual(res, syncstate.Nautilus.OperationResult.COMPLETE)
        self.assertEqual(calls, [])

    def test_cold_open_is_synchronous_without_repaint_storm(self):
        # A large cold directory must be warmed by ONE synchronous DETAILDIR and
        # every child served on its first update_file_info call — never painted
        # empty and then repainted via a per-child invalidate_extension_info
        # storm (which is what made large folders slow).
        calls = []
        looked_up = []
        orig_lookup = syncstate.Nautilus.FileInfo.lookup
        orig_newpath = syncstate.Gio.File.new_for_path
        syncstate.Nautilus.FileInfo.lookup = lambda gfile: looked_up.append(gfile) or None
        syncstate.Gio.File.new_for_path = lambda p: p
        try:
            children = [f"f{i}" for i in range(1000)]

            def fake_send(cmd):
                calls.append(cmd)
                if cmd.startswith("DETAILDIR "):
                    return "\x1e".join(f"{n}\tremote\t\t\t\t0" for n in children)
                return "error"

            syncstate._send_command = fake_send
            prov = self._make_provider()

            # First child of the cold dir: exactly one synchronous DETAILDIR,
            # and it is served immediately.
            fi0 = _FakeFileInfo("/mnt/ncrs/dir/f0")
            prov.update_file_info_full(None, None, None, fi0)
            self.assertEqual(calls, ["DETAILDIR /mnt/ncrs/dir"])
            self.assertEqual(fi0.attrs.get("ncrs_sync"), "Remote")

            # Every other child is a warm cache hit: no extra DETAILDIR, and no
            # per-child invalidation for any of the 1000.
            for i in range(1, 1000):
                prov.update_file_info_full(
                    None, None, None, _FakeFileInfo(f"/mnt/ncrs/dir/f{i}")
                )
            self.assertEqual(calls, ["DETAILDIR /mnt/ncrs/dir"],
                             "one fetch warms the whole directory")
            self.assertEqual(looked_up, [],
                             "cold open must not invalidate any child (no repaint storm)")
        finally:
            syncstate.Nautilus.FileInfo.lookup = orig_lookup
            syncstate.Gio.File.new_for_path = orig_newpath

    def test_stale_refresh_repaints_only_changed_children(self):
        # A background refresh of a stale directory must repaint only the
        # children whose record changed, never the whole directory.
        looked_up = []
        orig_lookup = syncstate.Nautilus.FileInfo.lookup
        orig_newpath = syncstate.Gio.File.new_for_path
        syncstate.Nautilus.FileInfo.lookup = lambda gfile: looked_up.append(gfile) or None
        syncstate.Gio.File.new_for_path = lambda p: p
        try:
            prov = self._make_provider()
            # Warm the directory synchronously with two remote files.
            syncstate._send_command = (
                lambda cmd: "a\tremote\t\t\t\t0\x1eb\tremote\t\t\t\t0"
            )
            prov.update_file_info_full(None, None, None, _FakeFileInfo("/mnt/ncrs/dir/a"))
            # Force staleness; on the next request 'b' has changed, 'a' has not.
            with syncstate._cache_lock:
                syncstate._dir_cache_ts["/mnt/ncrs/dir"] = 0.0
            syncstate._send_command = (
                lambda cmd: "a\tremote\t\t\t\t0\x1eb\tkept\t\t\t\t0"
            )
            looked_up.clear()
            # A stale cache hit serves immediately and triggers the background
            # refresh (submit + idle_add run inline in this test).
            prov.update_file_info_full(None, None, None, _FakeFileInfo("/mnt/ncrs/dir/a"))
            self.assertEqual(looked_up, ["/mnt/ncrs/dir/b"],
                             "only the changed child is repainted on refresh")
        finally:
            syncstate.Nautilus.FileInfo.lookup = orig_lookup
            syncstate.Gio.File.new_for_path = orig_newpath

    def test_dir_cache_is_bounded(self):
        # Browsing many directories must not grow the cache without bound.
        orig_max = syncstate._DIR_CACHE_MAX
        syncstate._DIR_CACHE_MAX = 8
        try:
            # each DETAILDIR returns one child so every dir warms deterministically
            syncstate._send_command = lambda cmd: "child\tremote\t\t\t\t0"
            prov = self._make_provider()
            for i in range(50):
                prov.update_file_info_full(
                    None, None, None, _FakeFileInfo(f"/mnt/ncrs/dir{i}/child")
                )
            with syncstate._cache_lock:
                self.assertLessEqual(len(syncstate._dir_cache), syncstate._DIR_CACHE_MAX)
                # cache and timestamp maps stay consistent
                self.assertEqual(
                    set(syncstate._dir_cache), set(syncstate._dir_cache_ts)
                )
                # the most recently fetched directory is retained
                self.assertIn("/mnt/ncrs/dir49", syncstate._dir_cache)
        finally:
            syncstate._DIR_CACHE_MAX = orig_max


class TestDaemonVersionCheck(unittest.TestCase):
    """The extension announces its protocol version and warns on a mismatch or
    an old daemon that doesn't understand VERSION."""

    def setUp(self):
        self._orig_send = syncstate._send_command

    def tearDown(self):
        syncstate._send_command = self._orig_send

    def _account(self, config_mount="/from/config"):
        syncstate._ACCOUNTS.clear()
        return syncstate._ACCOUNTS.register(
            "default", "/nonexistent/ncrs.sock", config_mount=config_mount
        )

    def _run_check(self, reply):
        sent = []
        syncstate._send_command = lambda cmd: (sent.append(cmd), reply)[1]
        acct = self._account()
        import io
        import contextlib
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            syncstate._check_daemon_version(acct)
        return sent, buf.getvalue()

    def _hello_ok(self, proto=None, mount="/mnt/ncrs"):
        proto = syncstate.PROTOCOL_VERSION if proto is None else proto
        return f"OK\t{proto}\t0.1.73\t{mount}\tdetaildir,events"

    def _run_scripted(self, replies):
        """Like _run_check, but each command gets its own reply."""
        sent = []
        syncstate._send_command = lambda cmd: (sent.append(cmd), replies.get(cmd.split()[0], "unknown"))[1]
        acct = self._account()
        import io
        import contextlib
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            syncstate._check_daemon_version(acct)
        return acct, sent, buf.getvalue()

    def tearDown(self):
        syncstate._send_command = self._orig_send
        syncstate._ACCOUNTS.clear()

    def test_says_hello_with_client_id_and_protocol(self):
        _, sent, _ = self._run_scripted({"HELLO": self._hello_ok()})
        self.assertEqual(sent, [f"HELLO nautilus {syncstate.PROTOCOL_VERSION}"])

    def test_matching_version_no_warning(self):
        _, _, err = self._run_scripted({"HELLO": self._hello_ok()})
        self.assertNotIn("warning", err.lower())
        self.assertIn(f"protocol v{syncstate.PROTOCOL_VERSION}", err)

    def test_hello_mount_point_wins_over_config(self):
        acct, _, _ = self._run_scripted({"HELLO": self._hello_ok(mount="/home/u/Cloud")})
        self.assertEqual(acct.mount, "/home/u/Cloud")
        # Routing follows the daemon's mount point, not the config's.
        self.assertIs(syncstate._ACCOUNTS.route("/home/u/Cloud/a.txt"), acct)
        self.assertIsNone(syncstate._ACCOUNTS.route("/from/config/a.txt"))

    def test_mismatched_version_warns(self):
        _, _, err = self._run_scripted({"HELLO": self._hello_ok(proto=syncstate.PROTOCOL_VERSION + 1)})
        self.assertIn("warning", err.lower())
        self.assertIn("does not match", err)

    def test_v2_daemon_falls_back_to_version(self):
        acct, sent, err = self._run_scripted({"VERSION": "2\t0.1.72"})
        self.assertEqual(sent, [f"HELLO nautilus {syncstate.PROTOCOL_VERSION}", f"VERSION {syncstate.PROTOCOL_VERSION}"])
        self.assertIn("does not match", err)
        self.assertEqual(acct.mount, "/from/config")

    def test_old_daemon_without_version_command_warns(self):
        # Pre-VERSION daemons reply "unknown" to every handshake.
        _, _, err = self._run_scripted({})
        self.assertIn("warning", err.lower())
        self.assertIn("older build", err)

    def test_connection_error_warns(self):
        _, err = self._run_check("error: connection failed")
        self.assertIn("warning", err.lower())

    def test_every_published_status_is_handled(self):
        # Each word in the shared vocabulary either has an emblem or is one of
        # the statuses that deliberately show none.
        vocab_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "status-vocabulary.txt")
        with open(vocab_path, encoding="utf-8") as f:
            vocab = {l.strip() for l in f if l.strip() and not l.startswith("#")}
        no_emblem = {"synced", "remote", "unknown"}
        self.assertEqual(vocab - set(syncstate._SYNC_EMBLEMS) - no_emblem, set())


class TestTargetedChangeRefresh(unittest.TestCase):
    """A change refreshes just its own cache entry (one DETAIL), never a whole
    directory — unless many entries in one directory change at once."""

    def setUp(self):
        self._orig_send = syncstate._send_command
        with syncstate._cache_lock:
            syncstate._dir_cache.clear()
            syncstate._dir_cache_ts.clear()
            syncstate._dir_inflight.clear()

    def tearDown(self):
        syncstate._send_command = self._orig_send
        syncstate._ACCOUNTS.clear()
        with syncstate._cache_lock:
            syncstate._dir_cache.clear()
            syncstate._dir_cache_ts.clear()

    def test_patch_cache_entry_updates_single_record(self):
        syncstate._dir_cache["/d"] = {"f": ("remote", "", "", "", "0")}
        syncstate._dir_cache_ts["/d"] = 123.0
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "kept\t\tRGDNVW\tAlice\t100"
        self.assertTrue(syncstate._patch_cache_entry("/d/f"))
        self.assertEqual(
            syncstate._dir_cache["/d"]["f"], ("kept", "", "RGDNVW", "Alice", "100")
        )
        self.assertEqual(calls, ["DETAIL /d/f"])
        # The rest of the directory's cache — and its freshness — is untouched.
        self.assertEqual(syncstate._dir_cache_ts["/d"], 123.0)

    def test_patch_cache_entry_noop_when_dir_not_cached(self):
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "kept\t\t\t\t0"
        self.assertFalse(syncstate._patch_cache_entry("/x/y"))
        self.assertEqual(calls, [], "must not query the daemon for an uncached dir")

    def test_small_change_set_is_targeted(self):
        syncstate._dir_cache["/d"] = {
            "a": ("remote", "", "", "", "0"),
            "b": ("remote", "", "", "", "0"),
        }
        syncstate._dir_cache_ts["/d"] = 500.0
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "kept\t\tRG\tAlice\t7"
        syncstate._refresh_changed_paths(["/d/a", "/d/b"])
        self.assertEqual(sorted(calls), ["DETAIL /d/a", "DETAIL /d/b"])
        self.assertNotIn("DETAILDIR /d", calls)
        self.assertIn("/d", syncstate._dir_cache_ts, "dir stays fresh, not refetched")
        self.assertEqual(syncstate._dir_cache["/d"]["a"][0], "kept")

    def test_bulk_change_set_falls_back_to_whole_dir(self):
        syncstate._dir_cache["/d"] = {}
        syncstate._dir_cache_ts["/d"] = 500.0
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "kept\t\t\t\t0"
        many = [f"/d/f{i}" for i in range(syncstate._CHANGE_PATCH_MAX + 1)]
        syncstate._refresh_changed_paths(many)
        # Past the threshold: no per-file DETAIL; the dir is marked stale so the
        # next access does a single DETAILDIR.
        self.assertEqual(calls, [])
        self.assertNotIn("/d", syncstate._dir_cache_ts)

    def test_refresh_uncached_dir_is_noop(self):
        calls = []
        syncstate._send_command = lambda cmd: calls.append(cmd) or "kept\t\t\t\t0"
        syncstate._refresh_changed_paths(["/nope/a", "/nope/b"])
        self.assertEqual(calls, [])

    def test_poll_changes_patches_entry_without_refetching_dir(self):
        # End-to-end through the poll: a CHANGES entry refreshes just that entry
        # and the directory's cache timestamp is preserved (no DETAILDIR).
        parent = "/mnt/ncrs/dir"
        syncstate._dir_cache[parent] = {"f": ("remote", "", "", "", "0")}
        ts = 999.0
        syncstate._dir_cache_ts[parent] = ts
        calls = []

        def fake(cmd):
            calls.append(cmd)
            if cmd == "FILE_CHANGES":
                return ""
            if cmd == "CHANGES":
                return f"{parent}/f"
            if cmd.startswith("DETAIL "):
                return "kept\tShared by you\tRGDNVW\tAlice\t100"
            return "error"

        syncstate._send_command = fake
        prov = syncstate.NcrsInfoProvider.__new__(syncstate.NcrsInfoProvider)
        syncstate._ACCOUNTS.clear()
        syncstate._ACCOUNTS.register(
            "default", "/nonexistent/ncrs.sock", mount="/mnt/ncrs", active=True
        )
        prov._poll_running = True
        prov._poll_skip = 0
        prov._do_poll_changes()

        self.assertEqual(syncstate._dir_cache[parent]["f"][0], "kept")
        self.assertEqual(syncstate._dir_cache[parent]["f"][3], "Alice")
        self.assertEqual(syncstate._dir_cache_ts[parent], ts, "dir not marked stale")
        self.assertIn(f"DETAIL {parent}/f", calls)
        self.assertNotIn(f"DETAILDIR {parent}", calls)

    def test_file_changes_never_touch_paths_outside_the_mount(self):
        # A desynced reply (e.g. a server display name carrying a newline) must
        # not turn FILE_CHANGES into unlink/rename of the user's own files.
        with tempfile.TemporaryDirectory() as tmp:
            mount = os.path.join(tmp, "mnt")
            os.mkdir(mount)
            victim = os.path.join(tmp, "thesis.odt")
            open(victim, "w").close()
            inside = os.path.join(mount, "gone.txt")
            open(inside, "w").close()
            entries = "\t".join([
                f"D:{victim}",
                f"D:{mount}/../thesis.odt",
                f"R:{victim}\x1e{mount}/stolen.odt",
                f"D:{inside}",
            ])
            syncstate._send_command = lambda cmd: entries if cmd == "FILE_CHANGES" else ""
            prov = syncstate.NcrsInfoProvider.__new__(syncstate.NcrsInfoProvider)
            syncstate._ACCOUNTS.clear()
            syncstate._ACCOUNTS.register(
                "default", "/nonexistent/ncrs.sock", mount=mount, active=True
            )
            prov._poll_running = True
            prov._poll_skip = 0
            prov._do_poll_changes()

            self.assertTrue(os.path.exists(victim), "file outside the mount was touched")
            self.assertFalse(os.path.exists(os.path.join(mount, "stolen.odt")))
            self.assertFalse(os.path.exists(inside), "in-mount delete must still apply")


class TestControlCharacterRefusal(unittest.TestCase):
    def test_persistent_conn_never_sends_a_newline(self):
        conn = syncstate._PersistentConn()
        with patch.object(syncstate._PersistentConn, "_ensure", lambda _s: self.fail("must not connect")):
            self.assertTrue(conn.send("DETAIL /m/x\nPURGE_CACHE").startswith("error"))

    def test_query_status_never_sends_a_newline(self):
        self.assertEqual(
            syncstate.query_status("/m/x\nPURGE_CACHE", sock_path="/nonexistent"), "unknown"
        )


# ── Several accounts ──────────────────────────────────────────────────────────
# One daemon per account: the primary on ncrs.sock, a secondary on
# ncrs-<id>.sock. These tests run fake daemons on temp sockets; nothing here
# reads the real runtime dir, config dir or any mount.

class _FakeDaemon:
    """A fake ncrs daemon: answers HELLO with its own mount point and account id,
    everything else through *handler* (a ``line -> reply`` function)."""

    def __init__(self, sock_path, mount, account_id="default", handler=None):
        self.sock_path = sock_path
        self.mount = mount
        self.account_id = account_id
        self.handler = handler or (lambda line: "unknown")
        self.requests = []
        self.connections = 0
        self._stop = threading.Event()
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(sock_path)
        self._srv.listen(16)
        self._srv.settimeout(0.05)
        self._thread = threading.Thread(target=self._accept, daemon=True)
        self._thread.start()

    def _accept(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.connections += 1
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        conn.settimeout(0.2)
        buf = b""
        with conn:
            while not self._stop.is_set():
                try:
                    chunk = conn.recv(4096)
                except socket.timeout:
                    continue
                except OSError:
                    return
                if not chunk:
                    return
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    line = line.decode()
                    self.requests.append(line)
                    if line.startswith("HELLO "):
                        reply = (f"OK\t3\t0.1.93\t{self.mount}\t"
                                 f"detaildir,events,accounts\t{self.account_id}")
                    else:
                        reply = self.handler(line)
                    try:
                        conn.sendall((reply + "\n").encode())
                    except OSError:
                        return

    def stop(self, unlink=True):
        self._stop.set()
        self._thread.join(2)
        self._srv.close()
        if unlink:
            try:
                os.unlink(self.sock_path)
            except OSError:
                pass


class _MultiAccountCase(unittest.TestCase):
    def setUp(self):
        import shutil
        self.tmp = tempfile.mkdtemp(prefix="ncrs_ma_")
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.runtime = os.path.join(self.tmp, "run")
        self.config_home = os.path.join(self.tmp, "cfg")
        os.makedirs(self.runtime)
        os.makedirs(os.path.join(self.config_home, "ncrs", "accounts"))
        env = patch.dict(os.environ, {
            "XDG_RUNTIME_DIR": self.runtime,
            "XDG_CONFIG_HOME": self.config_home,
        })
        env.start()
        self.addCleanup(env.stop)
        reg = patch.object(syncstate, "_ACCOUNTS", syncstate._Accounts())
        reg.start()
        self.addCleanup(reg.stop)
        self.accounts = syncstate._ACCOUNTS
        # Handshakes and idle callbacks run inline, so the tests are deterministic.
        for target, attr, repl in (
            (syncstate._POOL, "submit", lambda fn, *a: (fn(*a), None)[1]),
            (syncstate.GLib, "idle_add", lambda fn, *a: (fn(*a), None)[1]),
        ):
            p = patch.object(target, attr, repl)
            p.start()
            self.addCleanup(p.stop)
        self._daemons = []
        self.addCleanup(self._stop_daemons)
        with syncstate._cache_lock:
            syncstate._dir_cache.clear()
            syncstate._dir_cache_ts.clear()
            syncstate._dir_inflight.clear()

    def _stop_daemons(self):
        for conn in getattr(syncstate._local, "conns", {}).values():
            conn._close()
        syncstate._local.conns = {}
        for d in self._daemons:
            d.stop()

    def sock(self, acct_id="default"):
        return os.path.join(self.runtime, syncstate._socket_name(acct_id))

    def write_config(self, acct_id, mount):
        base = os.path.join(self.config_home, "ncrs")
        path = (os.path.join(base, "config.yaml") if acct_id == "default"
                else os.path.join(base, "accounts", f"{acct_id}.yaml"))
        with open(path, "w") as f:
            f.write(f'url: "https://{acct_id}.example"\nmount_point: "{mount}"\n')

    def start_daemon(self, mount, acct_id="default", handler=None):
        d = _FakeDaemon(self.sock(acct_id), mount, acct_id, handler)
        self._daemons.append(d)
        return d

    def provider(self):
        prov = syncstate.NcrsInfoProvider.__new__(syncstate.NcrsInfoProvider)
        prov._poll_running = False
        prov._poll_skip = 0
        return prov


class TestAccountSocketNames(unittest.TestCase):
    def test_primary_and_secondary_socket_names(self):
        f = syncstate._account_id_from_socket_name
        self.assertEqual(f("ncrs.sock"), "default")
        self.assertEqual(f("ncrs-work.sock"), "work")
        self.assertEqual(f("ncrs-a_b-1.sock"), "a_b-1")
        self.assertEqual(f("ncrs-" + "a" * 32 + ".sock"), "a" * 32)

    def test_invalid_ids_are_ignored(self):
        f = syncstate._account_id_from_socket_name
        for name in (
            "ncrs-default.sock",   # `default` always means the unsuffixed socket
            "ncrs-.sock",
            "ncrs-Work.sock",      # upper case
            "ncrs--x.sock",        # must start with a letter or digit
            "ncrs-_x.sock",
            "ncrs-" + "a" * 33 + ".sock",
            "ncrs-a b.sock",
            "ncrs-a.b.sock",
            "ncrs-../x.sock",
            "ncrs-x.sock.bak",
            "ncrs.sock.bak",
            "other.sock",
            "ncrs-x",
            "",
        ):
            self.assertIsNone(f(name), name)

    def test_socket_names_round_trip(self):
        for ident in ("default", "work", "a-b_c9"):
            self.assertEqual(
                syncstate._account_id_from_socket_name(syncstate._socket_name(ident)), ident
            )


class TestAccountDiscovery(_MultiAccountCase):
    def test_discovers_every_account_socket_without_connecting(self):
        a = self.start_daemon("/mnt/a")
        b = self.start_daemon("/mnt/b", "work")
        self.assertTrue(self.accounts.rescan(force=True))
        self.assertEqual([x.id for x in self.accounts.accounts()], ["default", "work"])
        self.assertEqual(a.connections + b.connections, 0, "discovery must not connect")

    def test_ncrs_default_sock_and_regular_files_are_ignored(self):
        self.start_daemon("/mnt/a")
        # A socket under the reserved spelling, and a plain file under a valid one.
        bogus = os.path.join(self.runtime, "ncrs-default.sock")
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.bind(bogus)
        self.addCleanup(s.close)
        open(os.path.join(self.runtime, "ncrs-plainfile.sock"), "w").close()
        self.accounts.rescan(force=True)
        self.assertEqual([x.id for x in self.accounts.accounts()], ["default"])

    def test_config_files_alone_make_an_account_known(self):
        self.write_config("default", "/mnt/a")
        self.write_config("work", "/mnt/b")
        open(os.path.join(self.config_home, "ncrs", "accounts", "BAD.yaml"), "w").close()
        open(os.path.join(self.config_home, "ncrs", "accounts", "default.yaml"), "w").close()
        self.accounts.rescan(force=True)
        self.assertEqual([x.id for x in self.accounts.accounts()], ["default", "work"])
        self.assertEqual(self.accounts.route("/mnt/b/x").id, "work")

    def test_runtime_dir_fallback_without_xdg(self):
        with patch.dict(os.environ, {"XDG_RUNTIME_DIR": ""}):
            dirs = syncstate._socket_dirs()
            self.assertEqual(dirs[0], f"/run/user/{os.getuid()}")
            self.assertEqual(os.path.basename(dirs[1]), f"ncrs-{os.getuid()}")
            self.assertEqual(syncstate._sock_path(), f"/run/user/{os.getuid()}/ncrs.sock")

    def test_an_account_appearing_later_is_picked_up(self):
        self.write_config("default", "/mnt/a")
        self.start_daemon("/mnt/a")
        self.accounts.rescan(force=True)
        self.assertIsNone(self.accounts.route("/mnt/b/file"))
        self.write_config("work", "/mnt/b")
        self.start_daemon("/mnt/b", "work")
        self.assertTrue(self.accounts.rescan(force=True))
        self.assertEqual(self.accounts.route("/mnt/b/file").id, "work")
        self.assertEqual(self.accounts.route("/mnt/a/file").id, "default")

    def test_an_account_disappearing_is_dropped(self):
        self.write_config("default", "/mnt/a")
        self.start_daemon("/mnt/a")
        work = self.start_daemon("/mnt/b", "work")
        self.write_config("work", "/mnt/b")
        self.accounts.rescan(force=True)
        self.assertIsNotNone(self.accounts.route("/mnt/b/x"))
        work.stop()
        os.unlink(os.path.join(self.config_home, "ncrs", "accounts", "work.yaml"))
        self.accounts.rescan(force=True)
        self.assertIsNone(self.accounts.route("/mnt/b/x"))
        self.assertEqual(self.accounts.route("/mnt/a/x").id, "default")

    def test_rescan_is_throttled(self):
        self.start_daemon("/mnt/a")
        self.accounts.rescan(force=True)
        self.start_daemon("/mnt/b", "work")
        self.assertFalse(self.accounts.rescan(), "within the interval: no new look")
        self.assertEqual(len(self.accounts.accounts()), 1)


class TestAccountRouting(_MultiAccountCase):
    def setUp(self):
        super().setUp()
        self.a = self.start_daemon("/mnt/ncrs", handler=lambda l: "synced")
        self.b = self.start_daemon("/mnt/work", "work", handler=lambda l: "kept")
        self.accounts.rescan(force=True)
        for acct in self.accounts.accounts():
            syncstate._check_daemon_version(acct)  # adopt the mount from HELLO
        self.a.requests.clear()
        self.b.requests.clear()

    def test_hello_mount_points_build_the_routing_table(self):
        self.assertEqual(self.accounts.route("/mnt/ncrs/a.txt").id, "default")
        self.assertEqual(self.accounts.route("/mnt/work/a.txt").id, "work")
        self.assertEqual(self.accounts.route("/mnt/work").id, "work")

    def test_paths_outside_every_mount_are_unrouted(self):
        for p in ("/home/u/x", "/mnt/ncrsx/a", "/mnt", "/mnt/work2/a"):
            self.assertIsNone(self.accounts.route(p), p)

    def test_commands_go_to_the_account_that_owns_the_path(self):
        self.assertEqual(syncstate._send_command("STATUS /mnt/ncrs/f"), "synced")
        self.assertEqual(syncstate._send_command("STATUS /mnt/work/f"), "kept")
        syncstate._send_command("KEEP /mnt/work/g")
        syncstate._send_command("EVICT /mnt/ncrs/g")
        syncstate._send_command("DETAIL /mnt/work/g")
        self.assertEqual(self.a.requests, ["STATUS /mnt/ncrs/f", "EVICT /mnt/ncrs/g"])
        self.assertEqual(self.b.requests,
                         ["STATUS /mnt/work/f", "KEEP /mnt/work/g", "DETAIL /mnt/work/g"])

    def test_outside_paths_never_reach_a_daemon(self):
        self.assertTrue(syncstate._send_command("STATUS /home/u/x").startswith("error"))
        self.assertEqual(syncstate.query_status("/home/u/x"), "unknown")
        self.assertEqual((self.a.requests, self.b.requests), ([], []))

    def test_query_status_uses_the_owning_socket(self):
        self.assertEqual(syncstate.query_status("/mnt/work/f"), "kept")
        self.assertEqual(syncstate.query_status("/mnt/ncrs/f"), "synced")

    def test_non_path_commands_follow_the_account_context(self):
        with syncstate._account_ctx(self.accounts.route("/mnt/work/x")):
            syncstate._send_command("FILE_CHANGES")
        syncstate._send_command("CHANGES")  # no context: the primary account
        self.assertEqual(self.b.requests, ["FILE_CHANGES"])
        self.assertEqual(self.a.requests, ["CHANGES"])

    def test_the_deepest_mount_wins(self):
        c = self.start_daemon("/mnt/ncrs/work", "inner", handler=lambda l: "cached")
        self.accounts.rescan(force=True)
        inner = [a for a in self.accounts.accounts() if a.id == "inner"][0]
        syncstate._check_daemon_version(inner)
        self.assertEqual(self.accounts.route("/mnt/ncrs/work/doc").id, "inner")
        self.assertEqual(self.accounts.route("/mnt/ncrs/other").id, "default")
        self.assertEqual(syncstate._send_command("STATUS /mnt/ncrs/work/doc"), "cached")
        self.assertEqual(c.requests[-1], "STATUS /mnt/ncrs/work/doc")


class TestLazyConnections(_MultiAccountCase):
    def test_no_connection_until_a_path_under_a_mount_is_looked_up(self):
        a = self.start_daemon("/mnt/ncrs", handler=lambda l: "")
        b = self.start_daemon("/mnt/work", "work", handler=lambda l: "")
        self.write_config("default", "/mnt/ncrs")
        self.write_config("work", "/mnt/work")
        self.accounts.rescan(force=True)
        prov = self.provider()
        # A file nowhere near any mount: nothing is contacted.
        prov.update_file_info_full(None, None, None, _FakeFileInfo("/home/u/x.txt"))
        self.assertEqual((a.connections, b.connections), (0, 0))
        # A file under the secondary mount: only that account is contacted.
        prov.update_file_info_full(None, None, None, _FakeFileInfo("/mnt/work/d/x.txt"))
        self.assertEqual(a.connections, 0)
        self.assertGreater(b.connections, 0)
        self.assertEqual(b.requests[0], f"HELLO nautilus {syncstate.PROTOCOL_VERSION}")
        self.assertIn("DETAILDIR /mnt/work/d", b.requests)

    def test_the_hello_mount_replaces_the_config_mount(self):
        self.write_config("work", "/from/config")
        self.start_daemon("/mnt/work", "work")
        self.accounts.rescan(force=True)
        self.assertEqual(self.accounts.route("/from/config/x").id, "work")
        syncstate._check_daemon_version(self.accounts.route("/from/config/x"))
        self.assertIsNone(self.accounts.route("/from/config/x"))
        self.assertEqual(self.accounts.route("/mnt/work/x").id, "work")

    def test_an_account_without_config_learns_its_mount_from_hello(self):
        self.start_daemon("/mnt/work", "work")
        syncstate._rescan_accounts()
        self.assertEqual(self.accounts.route("/mnt/work/x").id, "work")


class TestInfoProviderManyAccounts(_MultiAccountCase):
    def setUp(self):
        super().setUp()
        self.a = self.start_daemon(
            "/mnt/ncrs",
            handler=lambda l: "f.txt\tkept\t\tRGDNVW\tAlice\t100" if l.startswith("DETAILDIR") else "error")
        self.b = self.start_daemon(
            "/mnt/work", "work",
            handler=lambda l: "f.txt\tremote\tShared by you\t\tBob\t0" if l.startswith("DETAILDIR") else "error")
        self.write_config("default", "/mnt/ncrs")
        self.write_config("work", "/mnt/work")
        self.accounts.rescan(force=True)
        self.prov = self.provider()

    def test_emblems_come_from_the_right_account(self):
        fa = _FakeFileInfo("/mnt/ncrs/f.txt")
        fb = _FakeFileInfo("/mnt/work/f.txt")
        for fi in (fa, fb):
            self.assertEqual(self.prov.update_file_info_full(None, None, None, fi),
                             syncstate.Nautilus.OperationResult.COMPLETE)
        self.assertEqual(fa.attrs.get("ncrs_owner"), "Alice")
        self.assertEqual(fa.attrs.get("ncrs_sync"), "Kept locally")
        self.assertEqual(fb.attrs.get("ncrs_owner"), "Bob")
        self.assertIn(syncstate._EMBLEM_SHARED, fb.emblems)
        self.assertNotIn(syncstate._EMBLEM_SHARED, fa.emblems)

    def test_a_dead_account_does_not_affect_the_others(self):
        self.b.stop(unlink=False)  # socket file stays, nobody listens: ECONNREFUSED
        fa = _FakeFileInfo("/mnt/ncrs/f.txt")
        fb = _FakeFileInfo("/mnt/work/f.txt")
        self.prov.update_file_info_full(None, None, None, fb)
        self.prov.update_file_info_full(None, None, None, fa)
        self.assertEqual(fb.emblems, [])
        self.assertEqual(fb.attrs, {})
        self.assertEqual(fa.attrs.get("ncrs_owner"), "Alice")
        work = self.accounts.route("/mnt/work/f.txt")
        self.assertFalse(work.available(), "the dead account is paused, not retried per file")
        self.assertTrue(self.accounts.route("/mnt/ncrs/f.txt").available())

    def test_a_dead_account_costs_one_attempt_per_pause(self):
        self.b.stop(unlink=False)
        work = self.accounts.route("/mnt/work/x")
        attempts = []
        orig = socket.socket.connect

        def counting(self_s, addr):
            attempts.append(addr)
            return orig(self_s, addr)

        with patch.object(socket.socket, "connect", counting):
            for _ in range(20):
                syncstate._send_command("STATUS /mnt/work/x")
        # One failed send = two connect attempts (the retry); the pause covers the rest.
        self.assertLessEqual(len(attempts), 2)
        self.assertGreater(work._down_until, time.monotonic())

    def test_a_restarted_daemon_is_used_again(self):
        self.b.stop()
        work = self.accounts.route("/mnt/work/x")
        self.assertTrue(syncstate._send_command("STATUS /mnt/work/x").startswith("error"))
        self.assertFalse(work.available())
        self.b = self.start_daemon("/mnt/work", "work", handler=lambda l: "kept")
        self.accounts.rescan(force=True)  # sees a new socket file
        self.assertTrue(work.available(), "a new socket resets the pause")
        self.assertEqual(syncstate._send_command("STATUS /mnt/work/x"), "kept")

    def test_polling_runs_per_account_and_stays_inside_each_mount(self):
        mount_a = os.path.join(self.tmp, "ma")
        mount_b = os.path.join(self.tmp, "mb")
        os.makedirs(mount_a)
        os.makedirs(mount_b)
        self.a.stop()
        self.b.stop()
        a = self.start_daemon(mount_a, handler=lambda l: (
            f"A:{mount_a}/new_a.txt\tA:{mount_b}/stolen.txt" if l == "FILE_CHANGES" else ""))
        b = self.start_daemon(mount_b, "work", handler=lambda l: (
            f"A:{mount_b}/new_b.txt" if l == "FILE_CHANGES" else ""))
        self.accounts.rescan(force=True)
        for acct in self.accounts.accounts():
            acct.active = True
            syncstate._check_daemon_version(acct)
        self.prov._poll_running = True
        self.prov._do_poll_changes()
        self.assertTrue(os.path.exists(os.path.join(mount_a, "new_a.txt")))
        self.assertTrue(os.path.exists(os.path.join(mount_b, "new_b.txt")))
        self.assertFalse(os.path.exists(os.path.join(mount_b, "stolen.txt")),
                         "an account may only change files inside its own mount")
        self.assertIn("FILE_CHANGES", a.requests)
        self.assertIn("CHANGES", b.requests)

    def test_a_dead_account_is_skipped_by_the_poll(self):
        self.b.stop(unlink=False)
        for acct in self.accounts.accounts():
            acct.active = True
            syncstate._check_daemon_version(acct)
        self.prov._poll_running = True
        self.prov._do_poll_changes()  # must neither raise nor hang
        self.assertFalse(self.prov._poll_running)
        self.assertIn("FILE_CHANGES", self.a.requests)

    def test_menu_actions_follow_each_path_to_its_account(self):
        menu = syncstate.NcrsMenuProvider.__new__(syncstate.NcrsMenuProvider)
        files = [
            types.SimpleNamespace(
                get_uri_scheme=lambda: "file",
                get_location=lambda p=p: types.SimpleNamespace(get_path=lambda: p))
            for p in ("/mnt/ncrs/x", "/mnt/work/y", "/elsewhere/z")
        ]
        paths = []
        syncstate.Nautilus.MenuItem = lambda **kw: types.SimpleNamespace(
            connect=lambda sig, cb, p=None: paths.append(p) if p is not None else None)
        try:
            menu.get_file_items(None, files)
        finally:
            syncstate.Nautilus.MenuItem = lambda **kw: types.SimpleNamespace(connect=lambda *a: None)
        self.assertEqual(paths[0], ["/mnt/ncrs/x", "/mnt/work/y"])
        with patch.object(syncstate, "_poll_keep_done", lambda p: None):
            menu._on_keep_locally(None, paths[0])
        self.assertIn("KEEP /mnt/ncrs/x", self.a.requests)
        self.assertIn("KEEP /mnt/work/y", self.b.requests)
        self.assertNotIn("KEEP /mnt/work/y", self.a.requests)


class TestSearchAcrossAccounts(_MultiAccountCase):
    GROUP = '[{"provider_id":"files","provider_name":"Files","entries":[{"title":"%s"}]}]'

    def _setup(self, with_dead=False):
        self.start_daemon("/mnt/ncrs", handler=lambda l: self.GROUP % "one" if l.startswith("SEARCH") else "")
        w = self.start_daemon("/mnt/work", "work",
                              handler=lambda l: self.GROUP % "two" if l.startswith("SEARCH") else "")
        self.write_config("default", "/mnt/ncrs")
        self.write_config("work", "/mnt/work")
        self.accounts.rescan(force=True)
        if with_dead:
            w.stop(unlink=False)

    def test_results_of_every_account_are_merged(self):
        self._setup()
        groups, err = syncstate._search_all_accounts("report")
        self.assertIsNone(err)
        self.assertEqual([g["provider_name"] for g in groups], ["Files (default)", "Files (work)"])
        self.assertEqual([g["entries"][0]["title"] for g in groups], ["one", "two"])

    def test_one_dead_account_leaves_the_others_results_unlabelled(self):
        self._setup(with_dead=True)
        groups, err = syncstate._search_all_accounts("report")
        self.assertIsNone(err)
        self.assertEqual([g["provider_name"] for g in groups], ["Files"])

    def test_every_account_failing_reports_the_error(self):
        groups, err = syncstate._search_all_accounts("report")
        self.assertIsNone(groups)
        self.assertTrue(err.startswith("error"))


if __name__ == "__main__":
    unittest.main()
