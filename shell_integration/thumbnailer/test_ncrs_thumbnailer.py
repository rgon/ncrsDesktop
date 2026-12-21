"""
Tests for the ncrs-thumbnailer script.

Run with:  python3 -m pytest shell_integration/thumbnailer/test_ncrs_thumbnailer.py -v
       or: python3 -m unittest shell_integration/thumbnailer/test_ncrs_thumbnailer.py

Requires: python3-gi, gir1.2-gdkpixbuf-2.0  (same deps as the thumbnailer itself)
"""
import hashlib
import importlib.util
import importlib.machinery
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

# ── Import thumbnailer as a module ────────────────────────────────────────────
_SCRIPT = os.path.join(os.path.dirname(__file__), 'ncrs-thumbnailer')
_spec = importlib.util.spec_from_loader(
    'ncrs_thumbnailer',
    importlib.machinery.SourceFileLoader('ncrs_thumbnailer', _SCRIPT),
)
_mod = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_mod)
ipc  = _mod.ipc
main = _mod.main


# ── Helpers ───────────────────────────────────────────────────────────────────

def _make_png(path, width=100, height=80):
    pb = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, width, height)
    pb.fill(0xaabbccff)
    pb.savev(path, 'png', [], [])


def _ipc_server(sock_path, responses, extra_action=None):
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
    with patch.object(sys, 'argv', argv), \
         patch.dict(os.environ, env_overrides or {}, clear=False):
        try:
            main()
            return 0
        except SystemExit as e:
            return int(e.code) if e.code is not None else 0


# ── Tests ─────────────────────────────────────────────────────────────────────

class TestNcrsThumbnailer(unittest.TestCase):

    def setUp(self):
        self.tmpdir  = tempfile.mkdtemp(prefix='ncrs_doc_thumb_test_')
        self.sock    = os.path.join(self.tmpdir, 'ncrs.sock')
        self.xdg_dir = os.path.join(self.tmpdir, 'thumbnails', 'normal')
        self.dst     = os.path.join(self.tmpdir, 'out.png')
        self.src     = os.path.join(self.tmpdir, 'document.pdf')
        open(self.src, 'wb').close()
        self.src_uri = 'file://' + self.src
        self.xdg_path = os.path.join(
            self.xdg_dir,
            hashlib.md5(self.src_uri.encode()).hexdigest() + '.png',
        )
        os.makedirs(self.xdg_dir, exist_ok=True)
        # Treat the temp dir as the ncrs mount so the IPC (server-preview) path
        # is exercised for these files; individual tests override as needed.
        self._orig_mount = _mod._mount_point
        _mod._mount_point = lambda: self.tmpdir

    def tearDown(self):
        _mod._mount_point = self._orig_mount
        import shutil
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def _argv(self, size=256):
        return ['ncrs-thumbnailer', str(size), self.src_uri, self.dst]

    def _env(self):
        return {'XDG_RUNTIME_DIR': self.tmpdir, 'XDG_CACHE_HOME': self.tmpdir,
                'XDG_CONFIG_HOME': self.tmpdir}

    # ── 1. XDG cache hit ──────────────────────────────────────────────────────

    def test_xdg_hit_exits_0(self):
        _make_png(self.xdg_path)
        self.assertEqual(_run_main(self._argv(), self._env()), 0)

    def test_xdg_hit_writes_output(self):
        _make_png(self.xdg_path)
        _run_main(self._argv(), self._env())
        self.assertTrue(os.path.exists(self.dst))

    def test_xdg_hit_writes_uri_metadata(self):
        _make_png(self.xdg_path)
        _run_main(self._argv(), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertEqual(pb.get_option('tEXt::Thumb::URI'), self.src_uri)

    def test_xdg_hit_scales_down_large_image(self):
        _make_png(self.xdg_path, width=800, height=600)
        _run_main(self._argv(size=256), self._env())
        pb = GdkPixbuf.Pixbuf.new_from_file(self.dst)
        self.assertLessEqual(max(pb.get_width(), pb.get_height()), 256)

    def test_corrupted_xdg_cache_falls_through(self):
        with open(self.xdg_path, 'wb') as f:
            f.write(b'not a png')
        # No socket → STATUS None → local path → evince-thumbnailer → OSError → 1
        result = subprocess.CompletedProcess([], 1, stdout=b'', stderr=b'')
        with patch('subprocess.run', return_value=result):
            self.assertEqual(_run_main(self._argv(), self._env()), 1)

    # ── 2a. Remote routing ────────────────────────────────────────────────────

    def test_remote_sends_thumbnail_command(self):
        received = []
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'error',
        }, extra_action=received.append)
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
        self.assertEqual(_run_main(self._argv(), self._env()), 0)

    def test_remote_thumbnail_error_exits_1(self):
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'remote',
            f'THUMBNAIL {self.src}': 'error',
        })
        self.assertEqual(_run_main(self._argv(), self._env()), 1)

    def test_downloading_treated_as_remote(self):
        _ipc_server(self.sock, {
            f'STATUS {self.src}': 'downloading',
            f'THUMBNAIL {self.src}': 'error',
        })
        self.assertEqual(_run_main(self._argv(), self._env()), 1)

    # ── 2b. Local routing: evince delegation ─────────────────────────────────

    def test_local_delegates_to_evince(self):
        called_with = []
        result = subprocess.CompletedProcess([], 0)
        def capture(*args, **kwargs):
            called_with.extend(args[0])
            return result
        _ipc_server(self.sock, {f'STATUS {self.src}': 'kept'})
        with patch('subprocess.run', side_effect=capture):
            _run_main(self._argv(size=128), self._env())
        self.assertIn('evince-thumbnailer', called_with)
        self.assertIn(self.src_uri, called_with)
        self.assertIn(self.dst, called_with)
        self.assertIn('128', called_with)

    def test_local_evince_success_exits_0(self):
        result = subprocess.CompletedProcess([], 0)
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', return_value=result):
            self.assertEqual(_run_main(self._argv(), self._env()), 0)

    def test_local_evince_failure_exits_1(self):
        result = subprocess.CompletedProcess([], 1)
        _ipc_server(self.sock, {f'STATUS {self.src}': 'cached'})
        with patch('subprocess.run', return_value=result):
            self.assertEqual(_run_main(self._argv(), self._env()), 1)

    def test_local_evince_not_installed_exits_1(self):
        _ipc_server(self.sock, {f'STATUS {self.src}': 'kept'})
        with patch('subprocess.run', side_effect=OSError('not found')):
            self.assertEqual(_run_main(self._argv(), self._env()), 1)

    def test_local_evince_timeout_exits_1(self):
        _ipc_server(self.sock, {f'STATUS {self.src}': 'synced'})
        with patch('subprocess.run', side_effect=subprocess.TimeoutExpired('evince-thumbnailer', 60)):
            self.assertEqual(_run_main(self._argv(), self._env()), 1)

    def test_no_daemon_falls_through_to_evince(self):
        # No socket → STATUS returns None → treated as non-remote → evince path.
        result = subprocess.CompletedProcess([], 0)
        with patch('subprocess.run', return_value=result):
            code = _run_main(self._argv(), self._env())
        self.assertEqual(code, 0)

    # ── Mount scoping: non-ncrs files must not touch the daemon ────────────────

    def test_off_mount_file_renders_locally_without_ipc(self):
        # A file outside the ncrs mount must never issue a STATUS/THUMBNAIL IPC
        # (so registering these MIME types system-wide can't slow down or hang
        # thumbnails of ordinary files when the daemon is busy or absent).
        _mod._mount_point = lambda: '/some/other/ncrs/mount'
        received = []
        _ipc_server(self.sock, {}, extra_action=received.append)
        result = subprocess.CompletedProcess([], 0)
        with patch('subprocess.run', return_value=result):
            self.assertEqual(_run_main(self._argv(), self._env()), 0)
        self.assertEqual(received, [], "off-mount file must not hit the daemon socket")

    def test_no_mount_configured_renders_locally_without_ipc(self):
        _mod._mount_point = lambda: None
        received = []
        _ipc_server(self.sock, {}, extra_action=received.append)
        result = subprocess.CompletedProcess([], 0)
        with patch('subprocess.run', return_value=result):
            self.assertEqual(_run_main(self._argv(), self._env()), 0)
        self.assertEqual(received, [])

    # ── Local image rendering (in-process, no external thumbnailer) ────────────

    def test_local_image_rendered_in_process(self):
        # A local (kept) image on the mount is decoded by GdkPixbuf directly —
        # no evince, no external process.
        img = os.path.join(self.tmpdir, 'photo.png')
        _make_png(img, width=300, height=200)
        img_uri = 'file://' + img
        dst = os.path.join(self.tmpdir, 'photo_thumb.png')
        _ipc_server(self.sock, {f'STATUS {img}': 'kept'})
        ran_external = []
        with patch('subprocess.run', side_effect=lambda *a, **k: ran_external.append(a)):
            code = _run_main(['ncrs-thumbnailer', '128', img_uri, dst], self._env())
        self.assertEqual(code, 0)
        self.assertTrue(os.path.exists(dst))
        self.assertEqual(ran_external, [], "images must render in-process, not via a subprocess")
        pb = GdkPixbuf.Pixbuf.new_from_file(dst)
        self.assertLessEqual(max(pb.get_width(), pb.get_height()), 128)

    # ── URI decoding ──────────────────────────────────────────────────────────

    def test_percent_encoded_uri_decoded_for_ipc(self):
        src = os.path.join(self.tmpdir, 'my report.pdf')
        open(src, 'wb').close()
        uri = 'file://' + src.replace(' ', '%20')
        received = []
        _ipc_server(self.sock, {
            f'STATUS {src}': 'remote',
            f'THUMBNAIL {src}': 'error',
        }, extra_action=received.append)
        _run_main(['ncrs-thumbnailer', '256', uri,
                   os.path.join(self.tmpdir, 'out2.png')], self._env())
        self.assertIn(f'STATUS {src}', received)


# ── Several accounts ──────────────────────────────────────────────────────────

class TestMultiAccountRouting(unittest.TestCase):
    """The file goes to the daemon of the account whose mount point contains it.
    Fake daemons on temp sockets; nothing here touches a real socket or mount."""

    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix='ncrs_thumb_ma_')
        self.runtime = os.path.join(self.tmpdir, 'run')
        self.cfg = os.path.join(self.tmpdir, 'cfg')
        self.mount_a = os.path.join(self.tmpdir, 'mount_a')
        self.mount_b = os.path.join(self.tmpdir, 'mount_b')
        for d in (self.runtime, os.path.join(self.cfg, 'ncrs', 'accounts'),
                  self.mount_a, self.mount_b):
            os.makedirs(d)
        os.makedirs(os.path.join(self.tmpdir, 'thumbnails', 'normal'))
        self._orig_mount = _mod._mount_point
        _mod._mount_point = lambda: self.mount_a
        self.write_account('work', self.mount_b)

    def tearDown(self):
        _mod._mount_point = self._orig_mount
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

    def src(self, mount, name='doc.pdf'):
        path = os.path.join(mount, name)
        open(path, 'wb').close()
        return path

    def run_thumb(self, src):
        dst = os.path.join(self.tmpdir, 'out.png')
        return _run_main(['ncrs-thumbnailer', '256', 'file://' + src, dst], self.env()), dst

    def test_a_file_on_the_secondary_mount_asks_the_secondary_daemon(self):
        src = self.src(self.mount_b)
        primary, secondary = [], []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-work.sock'), {
            f'STATUS {src}': 'remote', f'THUMBNAIL {src}': 'error',
        }, extra_action=secondary.append)
        self.assertEqual(self.run_thumb(src)[0], 1)
        self.assertEqual(secondary, [f'STATUS {src}', f'THUMBNAIL {src}'])
        self.assertEqual(primary, [])

    def test_a_file_on_the_primary_mount_asks_the_primary_daemon(self):
        src = self.src(self.mount_a)
        primary, secondary = [], []
        _ipc_server(self.sock('ncrs.sock'), {
            f'STATUS {src}': 'remote', f'THUMBNAIL {src}': 'error',
        }, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-work.sock'), {}, extra_action=secondary.append)
        self.assertEqual(self.run_thumb(src)[0], 1)
        self.assertEqual(primary, [f'STATUS {src}', f'THUMBNAIL {src}'])
        self.assertEqual(secondary, [])

    def test_the_secondary_preview_lands_in_the_cache_and_is_used(self):
        src = self.src(self.mount_b)
        uri = 'file://' + src
        xdg_path = os.path.join(self.tmpdir, 'thumbnails', 'normal',
                                hashlib.md5(uri.encode()).hexdigest() + '.png')
        _ipc_server(self.sock('ncrs-work.sock'), {
            f'STATUS {src}': 'remote', f'THUMBNAIL {src}': 'ok',
        }, extra_action=lambda c: _make_png(xdg_path) if c.startswith('THUMBNAIL') else None)
        code, dst = self.run_thumb(src)
        self.assertEqual(code, 0)
        self.assertTrue(os.path.exists(dst))

    def test_a_file_outside_every_mount_touches_no_socket(self):
        outside = os.path.join(self.tmpdir, 'elsewhere')
        os.makedirs(outside)
        src = self.src(outside)
        seen = []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=seen.append)
        _ipc_server(self.sock('ncrs-work.sock'), {}, extra_action=seen.append)
        with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)):
            self.assertEqual(self.run_thumb(src)[0], 0)
        self.assertEqual(seen, [])

    def test_the_deepest_mount_wins(self):
        nested = os.path.join(self.mount_a, 'work')
        os.makedirs(nested)
        self.write_account('inner', nested)
        src = self.src(nested)
        primary, inner = [], []
        _ipc_server(self.sock('ncrs.sock'), {}, extra_action=primary.append)
        _ipc_server(self.sock('ncrs-inner.sock'), {f'STATUS {src}': 'kept'},
                    extra_action=inner.append)
        with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)):
            self.run_thumb(src)
        self.assertEqual(inner, [f'STATUS {src}'])
        self.assertEqual(primary, [])

    def test_a_dead_secondary_does_not_affect_the_primary(self):
        dead = self.src(self.mount_b)
        live = self.src(self.mount_a, 'live.pdf')
        # A stale socket file nobody listens on.
        stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stale.bind(self.sock('ncrs-work.sock'))
        stale.close()
        received = []
        _ipc_server(self.sock('ncrs.sock'), {
            f'STATUS {live}': 'remote', f'THUMBNAIL {live}': 'error',
        }, extra_action=received.append)
        with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)):
            # The dead account's file falls back to local rendering...
            self.assertEqual(self.run_thumb(dead)[0], 0)
        # ...and the primary account's file is still served by its daemon.
        self.assertEqual(self.run_thumb(live)[0], 1)
        self.assertEqual(received, [f'STATUS {live}', f'THUMBNAIL {live}'])

    def test_no_secondary_daemon_means_no_ipc_for_its_files(self):
        src = self.src(self.mount_b)
        with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)), \
             patch.object(socket.socket, 'connect', side_effect=AssertionError('no socket expected')):
            self.assertEqual(self.run_thumb(src)[0], 0)

    def test_invalid_account_ids_and_ncrs_default_sock_are_ignored(self):
        self.write_account('BAD', self.mount_b)
        self.write_account('default', self.mount_b)
        src = self.src(self.mount_b)
        seen = []
        # Neither the config nor a `ncrs-default.sock` makes `default` own mount_b.
        _ipc_server(self.sock('ncrs-default.sock'), {}, extra_action=seen.append)
        _ipc_server(self.sock('ncrs-BAD.sock'), {}, extra_action=seen.append)
        _ipc_server(self.sock('ncrs-work.sock'), {f'STATUS {src}': 'kept'},
                    extra_action=seen.append)
        with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)):
            self.run_thumb(src)
        self.assertEqual(seen, [f'STATUS {src}'])

    def test_ipc_defaults_to_the_primary_socket(self):
        _ipc_server(self.sock('ncrs.sock'), {'STATUS /a': 'kept'})
        with patch.dict(os.environ, self.env()):
            self.assertEqual(ipc('STATUS /a'), 'kept')

    def test_ipc_refuses_control_characters(self):
        with patch.object(socket.socket, 'connect', side_effect=AssertionError('no socket expected')):
            self.assertIsNone(ipc('STATUS /m/x\nPURGE_CACHE'))


if __name__ == '__main__':
    unittest.main()
