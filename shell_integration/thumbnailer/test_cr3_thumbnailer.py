"""
Tests for the cr3-thumbnailer script.

Run with:  python3 -m pytest shell_integration/thumbnailer/test_cr3_thumbnailer.py -v
       or: python3 -m unittest shell_integration/thumbnailer/test_cr3_thumbnailer.py

Requires: python3-gi, gir1.2-gdkpixbuf-2.0  (same deps as the thumbnailer itself)
"""
import hashlib
import importlib.util
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

import gi
gi.require_version('GdkPixbuf', '2.0')
from gi.repository import GdkPixbuf

# ── Import thumbnailer as a module (main() guard prevents execution) ──────────
# spec_from_file_location returns None for extension-less files; use loader directly.
_SCRIPT = os.path.join(os.path.dirname(__file__), 'cr3-thumbnailer')
_loader = importlib.util.spec_from_loader(
    'cr3_thumbnailer',
    importlib.machinery.SourceFileLoader('cr3_thumbnailer', _SCRIPT),
)
_mod = importlib.util.module_from_spec(_loader)
_loader.loader.exec_module(_mod)
ipc  = _mod.ipc
main = _mod.main


# ── Helpers ───────────────────────────────────────────────────────────────────

def _make_png(path, width=100, height=80):
    """Write a small RGB PNG to path."""
    pb = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, width, height)
    pb.fill(0xaabbccff)
    pb.savev(path, 'png', [], [])


def _make_jpeg_bytes(width=50, height=40):
    """Return minimal valid JPEG bytes."""
    pb = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, width, height)
    pb.fill(0x336699ff)
    _ok, buf = pb.save_to_bufferv('jpeg', [], [])
    return bytes(buf)


def _ipc_server(sock_path, responses, extra_action=None):
    """
    Start a Unix socket server in a daemon thread.

    *responses*: dict mapping IPC command strings (e.g. 'STATUS /a/b') to reply strings.
    *extra_action*: optional callable(cmd) called before replying (e.g. to write a file).
    Returns the server thread.
    """
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(8)
    srv.settimeout(2)

    def _serve():
        try:
            while True:
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    break
                with conn:
                    data = b''
                    while b'\n' not in data:
                        chunk = conn.recv(256)
                        if not chunk:
                            break
                        data += chunk
                    cmd = data.decode(errors='replace').strip()
                    if extra_action:
                        extra_action(cmd)
                    reply = responses.get(cmd, 'unknown')
                    conn.sendall((reply + '\n').encode())
        finally:
            srv.close()

    t = threading.Thread(target=_serve, daemon=True)
    t.start()
    return t


def _run_main(argv, env_overrides=None):
    """
    Call main() with the given argv and optional env overrides.
    Returns the integer exit code (0 if main() returned normally).
    """
    env = os.environ.copy()
    if env_overrides:
        env.update(env_overrides)

    with patch.object(sys, 'argv', argv), \
         patch.dict(os.environ, env_overrides or {}, clear=False):
        try:
            main()
            return 0
        except SystemExit as e:
            return int(e.code) if e.code is not None else 0


# ── Tests: ipc() ─────────────────────────────────────────────────────────────

class TestIpc(unittest.TestCase):

    def setUp(self):
        self.tmpdir  = tempfile.mkdtemp(prefix='ncrs_thumb_test_')
        self.sock    = os.path.join(self.tmpdir, 'ncrs.sock')

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def _env(self):
        return {'XDG_RUNTIME_DIR': self.tmpdir, 'XDG_CONFIG_HOME': self.tmpdir}

    def test_returns_none_when_no_socket(self):
        with patch.dict(os.environ, self._env()):
            self.assertIsNone(ipc('STATUS /x/y'))

    def test_returns_server_response(self):
        _ipc_server(self.sock, {'STATUS /mnt/ncrs/file.cr3': 'synced'})
        with patch.dict(os.environ, self._env()):
            self.assertEqual(ipc('STATUS /mnt/ncrs/file.cr3'), 'synced')

    def test_never_sends_a_path_with_a_newline(self):
        # A file named "x\nRESOLVE_ALL_CONFLICTS\n.cr3" must not reach the
        # daemon at all: its newline would run the rest as a second command.
        attempted = []
        def capture_connect(self_s, addr):
            attempted.append(addr)
            raise ConnectionRefusedError
        with patch.dict(os.environ, self._env()), \
             patch.object(socket.socket, 'connect', capture_connect):
            self.assertIsNone(ipc('STATUS /m/x\nRESOLVE_ALL_CONFLICTS\n.cr3'))
            self.assertIsNone(ipc('STATUS /m/x\r.cr3'))
        self.assertEqual(attempted, [])

    def test_returns_none_on_timeout(self):
        # Server that accepts but never replies.
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(self.sock)
        srv.listen(1)
        def _hang():
            try:
                conn, _ = srv.accept()
                import time; time.sleep(5)
                conn.close()
            finally:
                srv.close()
        threading.Thread(target=_hang, daemon=True).start()
        with patch.dict(os.environ, self._env()):
            self.assertIsNone(ipc('STATUS /x', timeout=0.2))

    def test_empty_xdg_runtime_dir_falls_back_to_run_user(self):
        # With XDG_RUNTIME_DIR='', the `or` guard must use /run/user/<uid> rather
        # than '' (which would produce a relative path 'ncrs.sock' and fail silently).
        attempted = []
        def capture_connect(self_s, addr):
            attempted.append(addr)
            raise ConnectionRefusedError
        with patch.dict(os.environ, {'XDG_RUNTIME_DIR': ''}), \
             patch.object(socket.socket, 'connect', capture_connect):
            ipc('STATUS /x', timeout=0.1)
        expected = f'/run/user/{os.getuid()}/ncrs.sock'
        self.assertTrue(attempted, 'connect should have been called')
        self.assertEqual(attempted[0], expected)

    def test_multiple_sequential_queries(self):
        _ipc_server(self.sock, {
            'STATUS /a': 'local',
            'STATUS /b': 'remote',
        })
        with patch.dict(os.environ, self._env()):
            self.assertEqual(ipc('STATUS /a'), 'local')
            self.assertEqual(ipc('STATUS /b'), 'remote')
            self.assertEqual(ipc('STATUS /c'), 'unknown')


# ── Tests: main() routing ─────────────────────────────────────────────────────

class TestMainRouting(unittest.TestCase):

    def setUp(self):
        self.tmpdir   = tempfile.mkdtemp(prefix='ncrs_thumb_test_')
        self.sock     = os.path.join(self.tmpdir, 'ncrs.sock')
        self.xdg_dir  = os.path.join(self.tmpdir, 'thumbnails', 'normal')
        self.dst      = os.path.join(self.tmpdir, 'out.png')
        # A real source file so os.stat() in write_thumbnail() succeeds.
        self.src      = os.path.join(self.tmpdir, 'photo.cr3')
        open(self.src, 'wb').close()
        self.src_uri  = 'file://' + self.src
        self.xdg_path = os.path.join(
            self.xdg_dir,
            hashlib.md5(self.src_uri.encode()).hexdigest() + '.png',
        )
        os.makedirs(self.xdg_dir, exist_ok=True)

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def _argv(self, size=256):
        return ['cr3-thumbnailer', str(size), self.src_uri, self.dst]

    def _env(self):
        return {
            'XDG_RUNTIME_DIR': self.tmpdir,
            'XDG_CACHE_HOME':  self.tmpdir,
            'XDG_CONFIG_HOME': self.tmpdir,  # no ncrs config: nothing real is read
        }

    # ── 1. XDG cache hit ──────────────────────────────────────────────────────

    def test_xdg_hit_exits_0(self):
        _make_png(self.xdg_path)
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    def test_xdg_hit_writes_output(self):
        _make_png(self.xdg_path)
        _run_main(self._argv(), self._env())
        self.assertTrue(os.path.exists(self.dst))

    def test_xdg_hit_writes_uri_metadata(self):
        _make_png(self.xdg_path)
        _run_main(self._argv(), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertEqual(pb.get_option('tEXt::Thumb::URI'), self.src_uri)

    def test_xdg_hit_writes_mtime_metadata(self):
        _make_png(self.xdg_path)
        _run_main(self._argv(), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertIsNotNone(pb.get_option('tEXt::Thumb::MTime'))

    def test_xdg_hit_scales_down_large_image(self):
        _make_png(self.xdg_path, width=800, height=600)
        _run_main(self._argv(size=256), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertLessEqual(max(pb.get_width(), pb.get_height()), 256)

    def test_xdg_hit_skips_small_image_scaling(self):
        _make_png(self.xdg_path, width=100, height=80)
        _run_main(self._argv(size=256), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertEqual(pb.get_width(), 100)
        self.assertEqual(pb.get_height(), 80)

    def test_corrupted_xdg_cache_falls_through(self):
        # Write garbage to the xdg cache path; should not exit 0 on this alone.
        with open(self.xdg_path, 'wb') as f:
            f.write(b'not a png')
        # No socket → STATUS returns None → falls through to exiftool → exits 1
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    # ── 2b. Remote routing ─────────────────────────────────────────────────────

    def test_remote_status_sends_thumbnail_command(self):
        received = []
        def record(cmd): received.append(cmd)
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'error',
        }, extra_action=record)
        _run_main(self._argv(), self._env())
        self.assertIn(f'THUMBNAIL {self.src}', received)

    def test_remote_thumbnail_ok_with_cache_exits_0(self):
        def write_cache(cmd):
            if cmd.startswith('THUMBNAIL '):
                _make_png(self.xdg_path)
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'ok',
        }, extra_action=write_cache)
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    def test_remote_thumbnail_ok_missing_cache_exits_1(self):
        # Daemon says 'ok' but doesn't write the cache file.
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'ok',
        })
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    def test_remote_thumbnail_error_exits_1(self):
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'error',
        })
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    def test_downloading_status_treated_as_remote(self):
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'downloading',
            f'THUMBNAIL {self.src}': 'error',
        })
        code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    # ── 2a. Local routing ─────────────────────────────────────────────────────

    def test_local_exiftool_success_exits_0(self):
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    def test_local_exiftool_writes_output(self):
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        _ipc_server(self.sock, {f'STATUS {self.src}': 'kept'})
        with patch('subprocess.run', return_value=result):
            _run_main(self._argv(), self._env())
        self.assertTrue(os.path.exists(self.dst))

    def test_local_exiftool_missing_exits_1(self):
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', side_effect=OSError('not found')):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    def test_local_exiftool_nonzero_exits_1(self):
        result = subprocess.CompletedProcess([], 1, stdout=b'', stderr=b'err')
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    def test_local_exiftool_empty_output_exits_1(self):
        result = subprocess.CompletedProcess([], 0, stdout=b'', stderr=b'')
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    def test_local_exiftool_timeout_exits_1(self):
        _ipc_server(self.sock, {f'STATUS {self.src}': 'cached'})
        with patch('subprocess.run', side_effect=subprocess.TimeoutExpired('exiftool', 30)):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 1)

    # ── None / daemon-down fallthrough ────────────────────────────────────────

    def test_none_status_falls_through_to_exiftool(self):
        # No socket → STATUS returns None → treated as non-remote → exiftool path.
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    def test_unknown_status_falls_through_to_exiftool(self):
        _ipc_server(self.sock, {f'STATUS {self.src}': 'unknown'})
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    # ── URI decoding ──────────────────────────────────────────────────────────

    def test_percent_encoded_uri_decoded_for_ipc(self):
        src_with_spaces = os.path.join(self.tmpdir, 'my photo.cr3')
        open(src_with_spaces, 'wb').close()
        encoded_uri = 'file://' + src_with_spaces.replace(' ', '%20')
        received = []
        def record(cmd): received.append(cmd)
        _ipc_server(self.sock, {
            f'STATUS {src_with_spaces}': 'remote',
            f'THUMBNAIL {src_with_spaces}': 'error',
        }, extra_action=record)
        xdg_path = os.path.join(
            self.xdg_dir,
            hashlib.md5(encoded_uri.encode()).hexdigest() + '.png',
        )
        _run_main(['cr3-thumbnailer', '256', encoded_uri,
                   os.path.join(self.tmpdir, 'out2.png')], self._env())
        self.assertIn(f'STATUS {src_with_spaces}', received)


# ── Several accounts ──────────────────────────────────────────────────────────

class TestMultiAccountRouting(unittest.TestCase):
    """STATUS/THUMBNAIL go to the daemon of the account whose mount contains the
    file. Fake daemons on temp sockets; no real socket, config or mount is used."""

    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix='ncrs_cr3_ma_')
        self.runtime = os.path.join(self.tmpdir, 'run')
        self.cfg = os.path.join(self.tmpdir, 'cfg')
        self.mount_a = os.path.join(self.tmpdir, 'mount_a')
        self.mount_b = os.path.join(self.tmpdir, 'mount_b')
        for d in (self.runtime, os.path.join(self.cfg, 'ncrs', 'accounts'),
                  self.mount_a, self.mount_b):
            os.makedirs(d)
        os.makedirs(os.path.join(self.tmpdir, 'thumbnails', 'normal'))
        with open(os.path.join(self.cfg, 'ncrs', 'config.yaml'), 'w') as f:
            f.write(f'mount_point: "{self.mount_a}"\n')
        self.write_account('work', self.mount_b)

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def write_account(self, ident, mount):
        with open(os.path.join(self.cfg, 'ncrs', 'accounts', ident + '.yaml'), 'w') as f:
            f.write(f'mount_point: "{mount}"\n')

    def sock(self, name):
        return os.path.join(self.runtime, name)

    def env(self):
        return {'XDG_RUNTIME_DIR': self.runtime, 'XDG_CACHE_HOME': self.tmpdir,
                'XDG_CONFIG_HOME': self.cfg}

    def src(self, mount, name='photo.cr3'):
        path = os.path.join(mount, name)
        open(path, 'wb').close()
        return path

    def run_thumb(self, src):
        dst = os.path.join(self.tmpdir, 'out.png')
        return _run_main(['cr3-thumbnailer', '256', 'file://' + src, dst], self.env())

    def test_a_secondary_file_asks_the_secondary_daemon_only(self):
        src = self.src(self.mount_b)
        primary, secondary = [], []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-work.sock'), {
            f'STATUS {src}': 'remote', f'THUMBNAIL {src}': 'error',
        }, extra_action=secondary.append)
        self.assertEqual(self.run_thumb(src), 1)
        self.assertEqual(secondary, [f'STATUS {src}', f'THUMBNAIL {src}'])
        self.assertEqual(primary, [])

    def test_a_primary_file_asks_the_primary_daemon_only(self):
        src = self.src(self.mount_a)
        primary, secondary = [], []
        _ipc_server(self.sock('ncrs.sock'), {
            f'STATUS {src}': 'remote', f'THUMBNAIL {src}': 'error',
        }, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-work.sock'), {}, extra_action=secondary.append)
        self.assertEqual(self.run_thumb(src), 1)
        self.assertEqual(primary, [f'STATUS {src}', f'THUMBNAIL {src}'])
        self.assertEqual(secondary, [])

    def test_a_file_under_no_mount_goes_to_the_primary_as_before(self):
        outside = os.path.join(self.tmpdir, 'elsewhere')
        os.makedirs(outside)
        src = self.src(outside)
        primary, secondary = [], []
        _ipc_server(self.sock('ncrs.sock'), {f'STATUS {src}': 'unknown'},
                    extra_action=primary.append)
        _ipc_server(self.sock('ncrs-work.sock'), {}, extra_action=secondary.append)
        result = subprocess.CompletedProcess([], 1, stdout=b'', stderr=b'')
        with patch('subprocess.run', return_value=result):
            self.assertEqual(self.run_thumb(src), 1)
        self.assertEqual(primary, [f'STATUS {src}'])
        self.assertEqual(secondary, [])

    def test_the_deepest_mount_wins(self):
        nested = os.path.join(self.mount_a, 'work')
        os.makedirs(nested)
        self.write_account('inner', nested)
        src = self.src(nested)
        primary, inner = [], []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-inner.sock'), {f'STATUS {src}': 'synced'},
                    extra_action=inner.append)
        result = subprocess.CompletedProcess([], 1, stdout=b'', stderr=b'')
        with patch('subprocess.run', return_value=result):
            self.run_thumb(src)
        self.assertEqual(inner, [f'STATUS {src}'])
        self.assertEqual(primary, [])

    def test_a_dead_secondary_does_not_affect_the_primary(self):
        dead = self.src(self.mount_b)
        live = self.src(self.mount_a, 'live.cr3')
        stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stale.bind(self.sock('ncrs-work.sock'))
        stale.close()  # a socket file nobody listens on
        received = []
        _ipc_server(self.sock('ncrs.sock'), {
            f'STATUS {live}': 'remote', f'THUMBNAIL {live}': 'error',
        }, extra_action=received.append)
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        with patch('subprocess.run', return_value=result):
            # Daemon unreachable: treated as non-remote, exiftool path.
            self.assertEqual(self.run_thumb(dead), 0)
        self.assertEqual(self.run_thumb(live), 1)
        self.assertEqual(received, [f'STATUS {live}', f'THUMBNAIL {live}'])

    def test_an_account_with_no_running_daemon_is_never_asked(self):
        src = self.src(self.mount_b)
        received = []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=received.append)
        jpeg = _make_jpeg_bytes()
        result = subprocess.CompletedProcess([], 0, stdout=jpeg, stderr=b'')
        with patch('subprocess.run', return_value=result):
            self.assertEqual(self.run_thumb(src), 0)
        self.assertEqual(received, [], "must not fall back to another account's daemon")

    def test_invalid_account_ids_and_ncrs_default_sock_are_ignored(self):
        self.write_account('BAD', self.mount_b)
        self.write_account('default', self.mount_b)
        src = self.src(self.mount_b)
        seen = []
        _ipc_server(self.sock('ncrs-default.sock'), {}, extra_action=seen.append)
        _ipc_server(self.sock('ncrs-BAD.sock'), {}, extra_action=seen.append)
        _ipc_server(self.sock('ncrs-work.sock'), {f'STATUS {src}': 'synced'},
                    extra_action=seen.append)
        result = subprocess.CompletedProcess([], 1, stdout=b'', stderr=b'')
        with patch('subprocess.run', return_value=result):
            self.run_thumb(src)
        self.assertEqual(seen, [f'STATUS {src}'])


if __name__ == '__main__':
    unittest.main()
