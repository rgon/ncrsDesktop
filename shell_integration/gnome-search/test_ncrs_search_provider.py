"""
Tests for the ncrs GNOME Shell search provider.

Run with:  python3 -m unittest discover -s shell_integration/gnome-search
       or: python3 -m pytest shell_integration/gnome-search -v

Requires: python3-gi (same dependency as the provider itself). Fake daemons run
on temp sockets; nothing here touches the real runtime dir, config or any mount.
"""
import importlib.machinery
import importlib.util
import json
import os
import shutil
import socket
import tempfile
import threading
import types
import unittest
from unittest.mock import patch

_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'ncrs-search-provider')
_spec = importlib.util.spec_from_loader(
    'ncrs_search_provider',
    importlib.machinery.SourceFileLoader('ncrs_search_provider', _SCRIPT),
)
sp = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(sp)  # importing must not start the D-Bus loop


class _FakeDaemon:
    """Answers HELLO with its mount point and SEARCH through *groups*."""

    def __init__(self, sock_path, mount, acct_id='default', groups=None, hello=True):
        self.mount, self.acct_id, self.groups, self.hello = mount, acct_id, groups or [], hello
        self.requests = []
        self.connections = 0
        self.sock_path = sock_path
        self._stop = threading.Event()
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(sock_path)
        self._srv.listen(16)
        self._srv.settimeout(0.05)
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            self.connections += 1
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        conn.settimeout(0.2)
        buf = b''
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
                while b'\n' in buf:
                    line, buf = buf.split(b'\n', 1)
                    line = line.decode()
                    self.requests.append(line)
                    if line.startswith('HELLO '):
                        reply = ('OK\t3\t0.1.93\t%s\tsearch,accounts\t%s' % (self.mount, self.acct_id)
                                 if self.hello else 'unknown')
                    elif line.startswith('SEARCH '):
                        reply = json.dumps(self.groups)
                    else:
                        reply = 'unknown'
                    conn.sendall((reply + '\n').encode())

    def stop(self, unlink=True):
        self._stop.set()
        self._srv.close()
        if unlink:
            try:
                os.unlink(self.sock_path)
            except OSError:
                pass


def _group(title, url=None, provider='Files', subline=''):
    entry = {'title': title, 'subline': subline}
    if url:
        entry['resource_url'] = url
    return {'provider_id': 'files', 'provider_name': provider, 'entries': [entry]}


class _Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix='ncrs_sp_')
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.runtime = os.path.join(self.tmp, 'run')
        self.cfg = os.path.join(self.tmp, 'cfg')
        os.makedirs(self.runtime)
        os.makedirs(os.path.join(self.cfg, 'ncrs', 'accounts'))
        env = patch.dict(os.environ, {'XDG_RUNTIME_DIR': self.runtime, 'XDG_CONFIG_HOME': self.cfg})
        env.start()
        self.addCleanup(env.stop)
        self.daemons = []
        self.addCleanup(lambda: [d.stop() for d in self.daemons])

    def daemon(self, acct_id, mount, groups, **kw):
        name = 'ncrs.sock' if acct_id == 'default' else 'ncrs-%s.sock' % acct_id
        d = _FakeDaemon(os.path.join(self.runtime, name), mount, acct_id, groups, **kw)
        self.daemons.append(d)
        return d

    def write_config(self, acct_id, mount):
        base = os.path.join(self.cfg, 'ncrs')
        path = (os.path.join(base, 'config.yaml') if acct_id == 'default'
                else os.path.join(base, 'accounts', acct_id + '.yaml'))
        with open(path, 'w') as f:
            f.write('mount_point: "%s"\n' % mount)


class TestSocketNames(unittest.TestCase):
    def test_valid_names(self):
        f = sp._account_id_from_socket_name
        self.assertEqual(f('ncrs.sock'), 'default')
        self.assertEqual(f('ncrs-work.sock'), 'work')
        self.assertEqual(f('ncrs-' + 'a' * 32 + '.sock'), 'a' * 32)

    def test_invalid_names_are_ignored(self):
        f = sp._account_id_from_socket_name
        for name in ('ncrs-default.sock', 'ncrs-.sock', 'ncrs-Work.sock', 'ncrs--x.sock',
                     'ncrs-' + 'a' * 33 + '.sock', 'ncrs-a b.sock', 'ncrs-x.sock.bak',
                     'other.sock', ''):
            self.assertIsNone(f(name), name)


class TestDiscovery(_Case):
    def test_finds_sockets_primary_first_and_skips_the_rest(self):
        self.daemon('work', '/m/w', [])
        self.daemon('default', '/m/a', [])
        self.daemon('another', '/m/o', [])
        bogus = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        bogus.bind(os.path.join(self.runtime, 'ncrs-default.sock'))
        self.addCleanup(bogus.close)
        open(os.path.join(self.runtime, 'ncrs-plain.sock'), 'w').close()
        self.assertEqual(list(sp._discover_sockets()), ['default', 'another', 'work'])

    def test_discovery_opens_no_connection(self):
        d = self.daemon('default', '/m/a', [])
        sp._discover_sockets()
        self.assertEqual(d.connections, 0)

    def test_without_xdg_runtime_dir_the_daemons_fallback_dir_is_searched(self):
        with patch.dict(os.environ, {'XDG_RUNTIME_DIR': ''}):
            dirs = sp._socket_dirs()
        self.assertEqual(dirs[0], '/run/user/%d' % os.getuid())
        self.assertEqual(os.path.basename(dirs[1]), 'ncrs-%d' % os.getuid())


class TestSearchOneAccount(_Case):
    """With a single account nothing observable changes."""

    def setUp(self):
        super().setUp()
        self.d = self.daemon('default', '/m/a', [_group('Report.odt', 'https://nc/f/1', subline='in docs')])

    def test_ids_names_and_descriptions_are_as_before(self):
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['rep', 'ort'])
        self.assertEqual(ids, ['https://nc/f/1'])
        meta = p.GetResultMetas(ids)[0]
        self.assertEqual(meta['id'].unpack(), 'https://nc/f/1')
        self.assertEqual(meta['name'].unpack(), 'Report.odt')
        self.assertEqual(meta['description'].unpack(), 'in docs — Files')

    def test_search_term_is_sent_and_short_or_unsafe_terms_are_not(self):
        p = sp.NcrsSearchProvider()
        p.GetInitialResultSet(['report'])
        self.assertIn('SEARCH report', self.d.requests)
        self.d.requests.clear()
        self.assertEqual(p.GetInitialResultSet(['ab']), [])
        self.assertEqual(p.GetInitialResultSet(['rep\nPURGE_CACHE']), [])
        self.assertEqual(self.d.requests, [])

    def test_hello_is_said_once_not_per_keystroke(self):
        p = sp.NcrsSearchProvider()
        for term in ('rep', 'repo', 'repor'):
            p.GetSubsearchResultSet([], [term])
        hellos = [r for r in self.d.requests if r.startswith('HELLO ')]
        self.assertEqual(hellos, ['HELLO ncrs-search 3'])

    def test_no_daemon_means_no_results(self):
        self.d.stop()
        self.assertEqual(sp.NcrsSearchProvider().GetInitialResultSet(['report']), [])


class TestSearchManyAccounts(_Case):
    def setUp(self):
        super().setUp()
        self.a = self.daemon('default', '/m/a', [_group('Budget.ods', 'https://nc/f/1')])
        self.b = self.daemon('work', '/m/w', [_group('Plan.odt', 'https://work/f/9')])

    def test_results_of_every_account_are_merged_in_account_order(self):
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['plan'])
        self.assertEqual(ids, ['https://nc/f/1', 'work\x1fhttps://work/f/9'])
        metas = p.GetResultMetas(ids)
        self.assertEqual([m['description'].unpack() for m in metas],
                         ['Files (default)', 'Files (work)'])
        self.assertEqual(self.a.requests[-1], 'SEARCH plan')
        self.assertEqual(self.b.requests[-1], 'SEARCH plan')

    def test_the_same_result_from_two_accounts_stays_distinct(self):
        self.b.groups = [_group('Budget.ods', 'https://nc/f/1')]
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['budget'])
        self.assertEqual(len(ids), 2)
        self.assertEqual(len(set(ids)), 2)
        self.assertEqual([p._results[i]['account'] for i in ids], ['default', 'work'])

    def test_a_dead_account_does_not_affect_the_others_results(self):
        self.b.stop(unlink=False)  # socket file remains, nobody listens
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['budget'])
        self.assertEqual(ids, ['https://nc/f/1'])
        # Only one account answered: its group is not suffixed.
        self.assertEqual(p.GetResultMetas(ids)[0]['description'].unpack(), 'Files')

    def test_a_dead_account_is_paused_not_retried_on_every_keystroke(self):
        self.b.stop(unlink=False)
        p = sp.NcrsSearchProvider()
        attempts = []
        orig = socket.socket.connect

        def counting(s, addr):
            attempts.append(addr)
            return orig(s, addr)

        with patch.object(socket.socket, 'connect', counting):
            for term in ('bud', 'budg', 'budge', 'budget'):
                p.GetSubsearchResultSet([], [term])
        dead = [a for a in attempts if a.endswith('ncrs-work.sock')]
        self.assertEqual(len(dead), 1)

    def test_an_account_appearing_later_is_included_without_a_restart(self):
        self.b.stop()
        p = sp.NcrsSearchProvider()
        self.assertEqual(p.GetInitialResultSet(['plan']), ['https://nc/f/1'])
        self.b = self.daemon('work', '/m/w', [_group('Plan.odt', 'https://work/f/9')])
        self.assertEqual(len(p.GetInitialResultSet(['plan'])), 2)

    def test_an_account_disappearing_is_dropped(self):
        p = sp.NcrsSearchProvider()
        self.assertEqual(len(p.GetInitialResultSet(['plan'])), 2)
        self.a.stop()
        self.assertEqual(p.GetInitialResultSet(['plan']), ['work\x1fhttps://work/f/9'])


class TestActivation(_Case):
    def setUp(self):
        super().setUp()
        self.mount_a = os.path.join(self.tmp, 'mount_a')
        self.mount_b = os.path.join(self.tmp, 'mount_b')
        for m in (self.mount_a, self.mount_b):
            os.makedirs(os.path.join(m, 'docs'))
            open(os.path.join(m, 'docs', 'r.odt'), 'w').close()
        self.daemon('default', self.mount_a, [_group('r.odt', 'https://nc/f/1', subline='in docs')])
        self.daemon('work', self.mount_b, [_group('r.odt', 'https://nc/f/2', subline='in docs')])
        self.shown = []
        bus = types.SimpleNamespace(call_sync=lambda *a: self.shown.append(a[4].unpack()))
        patcher = patch.object(sp.Gio, 'bus_get_sync', lambda *a: bus)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_a_result_opens_the_file_under_its_own_accounts_mount(self):
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['r.odt'])
        for rid in ids:
            p.ActivateResult(rid, ['r.odt'], 0)
        self.assertEqual(self.shown, [
            ([f'file://{self.mount_a}/docs/r.odt'], ''),
            ([f'file://{self.mount_b}/docs/r.odt'], ''),
        ])

    def test_the_hello_mount_wins_over_the_config_mount(self):
        self.write_config('work', '/stale/config/mount')
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['r.odt'])
        p.ActivateResult(ids[1], ['r.odt'], 0)
        self.assertEqual(self.shown, [([f'file://{self.mount_b}/docs/r.odt'], '')])

    def test_the_config_mount_is_the_fallback_for_a_daemon_without_hello(self):
        for d in self.daemons:
            d.stop()
        self.daemons.clear()
        self.daemon('work', self.mount_b, [_group('r.odt', 'https://nc/f/2', subline='in docs')], hello=False)
        self.write_config('work', self.mount_b)
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['r.odt'])
        p.ActivateResult(ids[0], ['r.odt'], 0)
        self.assertEqual(self.shown, [([f'file://{self.mount_b}/docs/r.odt'], '')])

    def test_a_missing_local_file_opens_the_web_url(self):
        os.unlink(os.path.join(self.mount_b, 'docs', 'r.odt'))
        p = sp.NcrsSearchProvider()
        ids = p.GetInitialResultSet(['r.odt'])
        with patch.object(sp.subprocess, 'Popen') as popen:
            p.ActivateResult(ids[1], ['r.odt'], 0)
        popen.assert_called_once()
        self.assertEqual(popen.call_args[0][0], ['xdg-open', 'https://nc/f/2'])


if __name__ == '__main__':
    unittest.main()
