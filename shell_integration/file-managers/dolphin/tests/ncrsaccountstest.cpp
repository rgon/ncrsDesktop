// SPDX-License-Identifier: GPL-3.0-or-later
//
// NcrsAccounts: socket discovery and routing a path to the account whose mount
// contains it, with one fake daemon per account on its own socket.
#include "fakencrsserver.h"
#include "ncrsaccounts.h"
#include "ncrsclient.h"

#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QTest>

#include <memory>

namespace {
const QString kMount = QStringLiteral("/home/u/Nextcloud");
const QString kDocs = kMount + QStringLiteral("/Docs");
const QString kWorkMount = QStringLiteral("/home/u/Work");
const QString kWorkDocs = kWorkMount + QStringLiteral("/Docs");
const QString kDocsA = kDocs + QStringLiteral("/a.txt");
const QString kWorkA = kWorkDocs + QStringLiteral("/a.txt");
}

class NcrsAccountsTest : public QObject
{
    Q_OBJECT

private:
    QTemporaryDir m_tmp;
    QString m_dir;

    NcrsAccounts::Options options() const
    {
        NcrsAccounts::Options o;
        o.socketDir = m_dir;
        o.rescanMinMs = 20;
        o.client.clientId = QStringLiteral("dolphin-test");
        o.client.minBackoffMs = 20;
        o.client.maxBackoffMs = 80;
        o.client.refetchDelayMs = 10;
        return o;
    }
    QString sock(const QString &name) const { return m_dir + QLatin1Char('/') + name; }

    // Looks `path` up until the owning account answered; returns the final hit.
    static bool answered(NcrsAccounts &a, const QString &path, NcrsEntry *out, int timeoutMs = 3000)
    {
        QElapsedTimer t;
        t.start();
        while (t.elapsed() < timeoutMs) {
            if (a.lookup(path, out))
                return true;
            QTest::qWait(10);
        }
        return a.lookup(path, out);
    }

private Q_SLOTS:
    void init()
    {
        m_dir = m_tmp.filePath(QLatin1String(QTest::currentTestFunction()));
        QVERIFY(QDir().mkpath(m_dir));
    }

    void socketNamesMapToAccountIds()
    {
        const auto id = &NcrsAccounts::accountIdFromSocketName;
        QCOMPARE(id(QStringLiteral("ncrs.sock")), QStringLiteral("default"));
        QCOMPARE(id(QStringLiteral("ncrs-work.sock")), QStringLiteral("work"));
        QCOMPARE(id(QStringLiteral("ncrs-a_b-1.sock")), QStringLiteral("a_b-1"));
        QCOMPARE(id(QStringLiteral("ncrs-%1.sock").arg(QString(32, QLatin1Char('x')))), QString(32, QLatin1Char('x')));
        // Not ours: the second spelling of the primary, bad ids, other files.
        for (const char *bad : {"ncrs-default.sock", "ncrs-.sock", "ncrs-Work.sock", "ncrs--x.sock", "ncrs-_x.sock",
                                "ncrs-a.b.sock", "ncrs-work.sock.lock", "other.sock", "ncrs.sock.bak", "xncrs-work.sock",
                                "ncrs-work", "ncrs-work.socket"}) {
            QVERIFY2(id(QLatin1String(bad)).isNull(), bad);
        }
        QVERIFY(id(QStringLiteral("ncrs-%1.sock").arg(QString(33, QLatin1Char('x')))).isNull());
    }

    void singleAccountBehavesAsBefore()
    {
        FakeNcrsServer primary(kMount); // an older daemon: no account field
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});

        NcrsAccounts accounts(options());
        QVERIFY(accounts.accountIds().isEmpty()); // nothing happens before the first lookup
        QCOMPARE(primary.commands.size(), 0);

        NcrsEntry e;
        QVERIFY(!accounts.lookup(kDocsA, &e)); // cold miss, no blocking
        QCOMPARE(accounts.accountIds(), QStringList{QStringLiteral("default")});
        QVERIFY(answered(accounts, kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
        QCOMPARE(accounts.clientForPath(kDocsA), accounts.client(QStringLiteral("default")));
        QVERIFY(!accounts.lookup(QStringLiteral("/etc/passwd"), &e));
        QVERIFY(!accounts.lookup(QStringLiteral("relative/path"), &e));
        QVERIFY(!accounts.lookup(kMount, &e)); // the mount root has no parent listing
        QCOMPARE(accounts.clientForPath(QStringLiteral("/etc/passwd")), nullptr);
        QTest::qWait(50);
        QCOMPARE(primary.count(QStringLiteral("HELLO ")), 1);
        QCOMPARE(primary.count(QStringLiteral("DETAILDIR ")), 1);
    }

    void routesEachPathToTheAccountOwningItsMount()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        FakeNcrsServer work(kWorkMount, QStringLiteral("work"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        QVERIFY(work.listen(sock(QStringLiteral("ncrs-work.sock"))));
        // Same relative layout, different state, so a mis-route is visible.
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        work.setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("remote"), QStringLiteral("Shared by you")}});

        NcrsAccounts accounts(options());
        NcrsEntry e;
        QSignalSpy changed(&accounts, &NcrsAccounts::entryChanged);
        QVERIFY(!accounts.lookup(kDocsA, &e));
        QVERIFY(!accounts.lookup(kWorkA, &e));
        QCOMPARE(accounts.accountIds(), (QStringList{QStringLiteral("default"), QStringLiteral("work")}));

        QVERIFY(answered(accounts, kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
        QVERIFY(!e.isShared());
        QVERIFY(answered(accounts, kWorkA, &e));
        QCOMPARE(e.status, QStringLiteral("remote"));
        QCOMPARE(e.sharing, QStringLiteral("Shared by you"));

        QCOMPARE(accounts.clientForPath(kDocsA)->accountId(), QStringLiteral("default"));
        QCOMPARE(accounts.clientForPath(kWorkA)->accountId(), QStringLiteral("work"));
        // Each change was announced once, for the right path.
        QCOMPARE(changed.count(), 2);
        // Each daemon only heard about its own directory.
        QCOMPARE(primary.commands.filter(QStringLiteral("DETAILDIR ")), QStringList{QStringLiteral("DETAILDIR ") + kDocs});
        QCOMPARE(work.commands.filter(QStringLiteral("DETAILDIR ")), QStringList{QStringLiteral("DETAILDIR ") + kWorkDocs});

        // Outside every mount, and a sibling whose name merely starts like a mount.
        const int before = primary.commands.size() + work.commands.size();
        QVERIFY(!accounts.lookup(QStringLiteral("/home/u/Other/f"), &e));
        QVERIFY(!accounts.lookup(QStringLiteral("/home/u/Nextcloud2/Docs/f"), &e));
        QVERIFY(!accounts.lookup(QStringLiteral("/home/u/WorkShop/f"), &e));
        QVERIFY(!accounts.lookup(kMount, &e));
        QVERIFY(!accounts.lookup(kWorkMount, &e));
        QTest::qWait(50);
        QCOMPARE(primary.commands.size() + work.commands.size(), before);
    }

    void changeFeedOfOneAccountDoesNotTouchTheOther()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        FakeNcrsServer work(kWorkMount, QStringLiteral("work"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        QVERIFY(work.listen(sock(QStringLiteral("ncrs-work.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        work.setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("remote"), {}}});

        NcrsAccounts accounts(options());
        NcrsEntry e;
        accounts.lookup(kDocsA, &e);
        accounts.lookup(kWorkA, &e);
        QVERIFY(answered(accounts, kDocsA, &e));
        QVERIFY(answered(accounts, kWorkA, &e));
        QTRY_VERIFY_WITH_TIMEOUT(primary.watcherCount() == 1 && work.watcherCount() == 1, 3000);

        QList<std::pair<QString, QString>> changes;
        connect(&accounts, &NcrsAccounts::entryChanged, this,
                [&](const QString &p, const NcrsEntry &, const NcrsEntry &a) { changes.append({p, a.status}); });
        work.setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("downloading"), {}}});
        work.pushEvents({QStringLiteral("S:") + kWorkA});
        QTRY_COMPARE_WITH_TIMEOUT(changes.size(), 1, 2000);
        QCOMPARE(changes.first(), std::make_pair(kWorkA, QStringLiteral("downloading")));
        QTest::qWait(50);
        QCOMPARE(primary.count(QStringLiteral("DETAILDIR ")), 1); // untouched
        QVERIFY(accounts.lookup(kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
    }

    void deepestMountWins()
    {
        // The secondary's mount sits inside the primary's.
        const QString inner = kMount + QStringLiteral("/Work");
        const QString innerDocs = inner + QStringLiteral("/Docs");
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        FakeNcrsServer work(inner, QStringLiteral("work"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        QVERIFY(work.listen(sock(QStringLiteral("ncrs-work.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        primary.setDir(kMount + QStringLiteral("/Workshop"), {{QStringLiteral("a.txt"), QStringLiteral("cached"), {}}});
        work.setDir(innerDocs, {{QStringLiteral("a.txt"), QStringLiteral("pending"), {}}});

        NcrsAccounts accounts(options());
        NcrsEntry e;
        accounts.lookup(kDocsA, &e);
        QTRY_VERIFY_WITH_TIMEOUT(accounts.client(QStringLiteral("default")) && accounts.client(QStringLiteral("work"))
                                     && accounts.client(QStringLiteral("default"))->isConnected()
                                     && accounts.client(QStringLiteral("work"))->isConnected(),
                                 3000);

        QCOMPARE(accounts.clientForPath(innerDocs + QStringLiteral("/a.txt"))->accountId(), QStringLiteral("work"));
        QCOMPARE(accounts.clientForPath(kDocsA)->accountId(), QStringLiteral("default"));
        // "Workshop" starts like "Work" but is not inside its mount.
        QCOMPARE(accounts.clientForPath(kMount + QStringLiteral("/Workshop/a.txt"))->accountId(), QStringLiteral("default"));

        QVERIFY(answered(accounts, innerDocs + QStringLiteral("/a.txt"), &e));
        QCOMPARE(e.status, QStringLiteral("pending"));
        QVERIFY(answered(accounts, kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
        QVERIFY(answered(accounts, kMount + QStringLiteral("/Workshop/a.txt"), &e));
        QCOMPARE(e.status, QStringLiteral("cached"));
        // The outer account was never asked about the inner mount's folders.
        QVERIFY(!primary.commands.contains(QStringLiteral("DETAILDIR ") + innerDocs));
    }

    void accountAppearingLaterIsPickedUpByTheNextLookup()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});

        NcrsAccounts accounts(options());
        NcrsEntry e;
        QVERIFY(answered(accounts, kDocsA, &e));
        QVERIFY(!accounts.lookup(kWorkA, &e)); // no account owns it yet
        QCOMPARE(accounts.accountIds(), QStringList{QStringLiteral("default")});

        FakeNcrsServer work(kWorkMount, QStringLiteral("work"));
        work.setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("cached"), {}}});
        QSignalSpy added(&accounts, &NcrsAccounts::accountAdded);
        QVERIFY(work.listen(sock(QStringLiteral("ncrs-work.sock"))));
        QVERIFY(answered(accounts, kWorkA, &e));
        QCOMPARE(e.status, QStringLiteral("cached"));
        QCOMPARE(added.count(), 1);
        QCOMPARE(added.first().first().toString(), QStringLiteral("work"));
        // The primary kept its connection throughout.
        QCOMPARE(primary.count(QStringLiteral("HELLO ")), 1);
    }

    void accountAppearingWhileNothingIsConnectedAnswersTheWaitingLookup()
    {
        // No daemon at all: lookups fail fast; when one appears, the lookup that
        // was waiting is answered without being repeated.
        NcrsAccounts accounts(options());
        NcrsEntry e;
        QElapsedTimer t;
        t.start();
        for (int i = 0; i < 1000; ++i)
            QVERIFY(!accounts.lookup(kDocs + QStringLiteral("/f%1").arg(i), &e));
        QVERIFY2(t.elapsed() < 1000, "lookups must not block while no daemon runs");
        QVERIFY(accounts.accountIds().isEmpty());

        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        primary.setDir(kDocs, {{QStringLiteral("f1"), QStringLiteral("kept"), {}}});
        QSignalSpy changed(&accounts, &NcrsAccounts::entryChanged);
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        QTRY_VERIFY_WITH_TIMEOUT(!changed.isEmpty(), 3000);
        QCOMPARE(changed.first().at(0).toString(), kDocs + QStringLiteral("/f1"));
    }

    void oneAccountDeadWhileTheOtherWorks()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        // `work`: a stale socket file nobody listens on. `wedged`: accepts, never says HELLO.
        QFile stale(sock(QStringLiteral("ncrs-work.sock")));
        QVERIFY(stale.open(QIODevice::WriteOnly));
        stale.close();
        FakeNcrsServer wedged(QStringLiteral("/home/u/Wedged"), QStringLiteral("wedged"));
        wedged.setMuteHello(true);
        QVERIFY(wedged.listen(sock(QStringLiteral("ncrs-wedged.sock"))));

        NcrsAccounts accounts(options());
        NcrsEntry e;
        QVERIFY(answered(accounts, kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
        QCOMPARE(accounts.accountIds(), (QStringList{QStringLiteral("default"), QStringLiteral("wedged"), QStringLiteral("work")}));
        QVERIFY(!accounts.client(QStringLiteral("work"))->isConnected());
        QVERIFY(!accounts.client(QStringLiteral("wedged"))->isConnected());
        QTRY_COMPARE_WITH_TIMEOUT(wedged.count(QStringLiteral("HELLO ")), 1, 2000);

        // Thousands of lookups, answered from the live account's cache without waiting on the others.
        QElapsedTimer t;
        t.start();
        for (int i = 0; i < 2000; ++i) {
            QVERIFY(accounts.lookup(kDocsA, &e));
            QVERIFY(!accounts.lookup(QStringLiteral("/home/u/Wedged/Docs/f%1").arg(i), &e));
            QVERIFY(!accounts.lookup(kWorkA, &e));
        }
        QVERIFY2(t.elapsed() < 1000, "a dead account must not slow the others down");
        QTest::qWait(100);
        QCOMPARE(wedged.count(QStringLiteral("HELLO ")), 1); // not hammered either
        QCOMPARE(primary.count(QStringLiteral("HELLO ")), 1);
        QVERIFY(accounts.client(QStringLiteral("default"))->isConnected());
    }

    void deadAccountRecoversWhenItsDaemonStarts()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        QFile stale(sock(QStringLiteral("ncrs-work.sock")));
        QVERIFY(stale.open(QIODevice::WriteOnly));
        stale.close();

        NcrsAccounts accounts(options());
        NcrsEntry e;
        QVERIFY(answered(accounts, kDocsA, &e));
        QVERIFY(!accounts.lookup(kWorkA, &e)); // work is down; its client keeps the lookup queued

        FakeNcrsServer work(kWorkMount, QStringLiteral("work"));
        work.setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("cached"), {}}});
        QVERIFY(work.listen(sock(QStringLiteral("ncrs-work.sock")))); // replaces the stale file
        QVERIFY(answered(accounts, kWorkA, &e, 5000));
        QCOMPARE(e.status, QStringLiteral("cached"));
    }

    void accountThatGoesAwayIsForgottenAndTheOtherSurvives()
    {
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        auto work = std::make_unique<FakeNcrsServer>(kWorkMount, QStringLiteral("work"));
        QVERIFY(primary.listen(sock(QStringLiteral("ncrs.sock"))));
        QVERIFY(work->listen(sock(QStringLiteral("ncrs-work.sock"))));
        primary.setDir(kDocs, {{QStringLiteral("a.txt"), QStringLiteral("kept"), {}}});
        work->setDir(kWorkDocs, {{QStringLiteral("a.txt"), QStringLiteral("cached"), {}}});

        NcrsAccounts accounts(options());
        NcrsEntry e;
        accounts.lookup(kDocsA, &e);
        accounts.lookup(kWorkA, &e);
        QVERIFY(answered(accounts, kDocsA, &e));
        QVERIFY(answered(accounts, kWorkA, &e));
        QSignalSpy removed(&accounts, &NcrsAccounts::accountRemoved);

        work.reset(); // the daemon stops and removes its socket
        QTRY_VERIFY_WITH_TIMEOUT(!accounts.client(QStringLiteral("work")) || !accounts.client(QStringLiteral("work"))->isConnected(), 3000);
        QElapsedTimer t;
        t.start();
        while (removed.isEmpty() && t.elapsed() < 3000) {
            accounts.lookup(kDocsA, &e); // lookups drive the rescan
            QTest::qWait(10);
        }
        QCOMPARE(removed.count(), 1);
        QCOMPARE(removed.first().first().toString(), QStringLiteral("work"));
        QCOMPARE(accounts.accountIds(), QStringList{QStringLiteral("default")});
        QVERIFY(!accounts.lookup(kWorkA, &e));
        QVERIFY(accounts.lookup(kDocsA, &e));
        QCOMPARE(e.status, QStringLiteral("kept"));
        QVERIFY(accounts.client(QStringLiteral("default"))->isConnected());
    }

    void defaultSpelledAsASuffixedSocketIsIgnored()
    {
        FakeNcrsServer impostor(QStringLiteral("/home/u/Impostor"), QStringLiteral("default"));
        QVERIFY(impostor.listen(sock(QStringLiteral("ncrs-default.sock"))));
        FakeNcrsServer notOurs(QStringLiteral("/home/u/Other"), QStringLiteral("other"));
        QVERIFY(notOurs.listen(sock(QStringLiteral("something.sock"))));
        FakeNcrsServer upper(QStringLiteral("/home/u/Upper"), QStringLiteral("Upper"));
        QVERIFY(upper.listen(sock(QStringLiteral("ncrs-Upper.sock"))));

        NcrsAccounts accounts(options());
        NcrsEntry e;
        accounts.lookup(QStringLiteral("/home/u/Impostor/Docs/a"), &e);
        accounts.lookup(QStringLiteral("/home/u/Other/Docs/a"), &e);
        QTest::qWait(150);
        QVERIFY(accounts.accountIds().isEmpty());
        QCOMPARE(impostor.commands.size(), 0);
        QCOMPARE(notOurs.commands.size(), 0);
        QCOMPARE(upper.commands.size(), 0);
    }

    void socketDirectoryMissingFailsCheaply()
    {
        NcrsAccounts::Options o = options();
        o.socketDir = m_dir + QStringLiteral("/does-not-exist");
        NcrsAccounts accounts(o);
        NcrsEntry e;
        QElapsedTimer t;
        t.start();
        for (int i = 0; i < 1000; ++i)
            QVERIFY(!accounts.lookup(kDocs + QStringLiteral("/f%1").arg(i), &e));
        QVERIFY(t.elapsed() < 1000);
        QVERIFY(accounts.accountIds().isEmpty());
    }

    void defaultSocketDirFollowsTheRuntimeDir()
    {
        qputenv("XDG_RUNTIME_DIR", "/run/user/4242");
        QCOMPARE(NcrsAccounts::defaultSocketDir(), QStringLiteral("/run/user/4242"));
        qunsetenv("XDG_RUNTIME_DIR");
        QVERIFY(NcrsAccounts::defaultSocketDir().startsWith(QDir::tempPath() + QStringLiteral("/ncrs-")));
    }
};

QTEST_GUILESS_MAIN(NcrsAccountsTest)
#include "ncrsaccountstest.moc"
