// SPDX-License-Identifier: GPL-3.0-or-later
#include "fakencrsserver.h"
#include "ncrsaccounts.h"
#include "ncrsclient.h"
#include "ncrsoverlayplugin.h"

#include <QDir>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QTest>
#include <QUrl>

namespace {
const QString kMount = QStringLiteral("/home/u/Nextcloud");
const QString kDir = kMount + QStringLiteral("/Photos");
}

class NcrsOverlayPluginTest : public QObject
{
    Q_OBJECT

private:
    QTemporaryDir m_tmp;

    // Each test gets its own socket directory holding the primary's `ncrs.sock`.
    NcrsAccounts::Options options() const
    {
        const QString dir = m_tmp.filePath(QLatin1String(QTest::currentTestFunction()));
        QDir().mkpath(dir);
        NcrsAccounts::Options o;
        o.socketDir = dir;
        o.rescanMinMs = 20;
        o.client.clientId = QStringLiteral("dolphin-test");
        o.client.minBackoffMs = 20;
        o.client.maxBackoffMs = 80;
        o.client.refetchDelayMs = 10;
        return o;
    }
    static QString primarySocket(const NcrsAccounts::Options &o) { return o.socketDir + QStringLiteral("/ncrs.sock"); }

private Q_SLOTS:
    void missReturnsEmptyThenEmitsOverlays()
    {
        const NcrsAccounts::Options opt = options();
        FakeNcrsServer server(kMount);
        QVERIFY(server.listen(primarySocket(opt)));
        server.setDir(kDir, {
                                {QStringLiteral("kept.jpg"), QStringLiteral("kept"), {}},
                                {QStringLiteral("shared.jpg"), QStringLiteral("cached"), QStringLiteral("Shared by you")},
                                {QStringLiteral("online.jpg"), QStringLiteral("remote"), {}},
                            });
        NcrsAccounts accounts(opt);
        NcrsOverlayPlugin plugin(&accounts);
        QSignalSpy spy(&plugin, &KOverlayIconPlugin::overlaysChanged);

        const QUrl kept = QUrl::fromLocalFile(kDir + QStringLiteral("/kept.jpg"));
        QVERIFY(plugin.getOverlays(kept).isEmpty()); // cold: nothing yet, no blocking
        QTRY_COMPARE_WITH_TIMEOUT(spy.count(), 2, 2000);
        QTest::qWait(30);
        QCOMPARE(spy.count(), 2); // the emblem-less remote file is not re-announced

        QHash<QUrl, QStringList> emitted;
        for (const QList<QVariant> &args : std::as_const(spy))
            emitted.insert(args.at(0).toUrl(), args.at(1).toStringList());
        QCOMPARE(emitted.value(kept), QStringList{QStringLiteral("emblem-checked")});
        QCOMPARE(emitted.value(QUrl::fromLocalFile(kDir + QStringLiteral("/shared.jpg"))),
                 (QStringList{QStringLiteral("vcs-normal"), QStringLiteral("emblem-shared")}));

        QCOMPARE(plugin.getOverlays(kept), QStringList{QStringLiteral("emblem-checked")});
        QVERIFY(plugin.getOverlays(QUrl::fromLocalFile(kDir + QStringLiteral("/online.jpg"))).isEmpty());
        QVERIFY(plugin.getOverlays(QUrl(QStringLiteral("smb://host/share/kept.jpg"))).isEmpty());
        QVERIFY(plugin.getOverlays(QUrl::fromLocalFile(QStringLiteral("/etc/hosts"))).isEmpty());
    }

    void watchRecordRepaintsItem()
    {
        const NcrsAccounts::Options opt = options();
        FakeNcrsServer server(kMount);
        QVERIFY(server.listen(primarySocket(opt)));
        server.setDir(kDir, {{QStringLiteral("a.raw"), QStringLiteral("remote"), {}}});
        NcrsAccounts accounts(opt);
        NcrsOverlayPlugin plugin(&accounts);
        const QUrl url = QUrl::fromLocalFile(kDir + QStringLiteral("/a.raw"));
        plugin.getOverlays(url);
        QSignalSpy fetched(accounts.client(QStringLiteral("default")), &NcrsClient::directoryFetched);
        QVERIFY(fetched.wait(2000));
        QTRY_VERIFY_WITH_TIMEOUT(server.watcherCount() == 1, 2000);

        QSignalSpy spy(&plugin, &KOverlayIconPlugin::overlaysChanged);
        // "Keep" on the file: downloading, then kept.
        server.setDir(kDir, {{QStringLiteral("a.raw"), QStringLiteral("downloading"), {}}});
        server.pushEvents({QStringLiteral("S:") + url.toLocalFile()});
        QVERIFY(spy.wait(2000));
        QCOMPARE(spy.last().at(0).toUrl(), url);
        QCOMPARE(spy.last().at(1).toStringList(), QStringList{QStringLiteral("vcs-update-required")});

        server.setDir(kDir, {{QStringLiteral("a.raw"), QStringLiteral("kept"), {}}});
        server.pushEvents({QStringLiteral("S:") + url.toLocalFile()});
        QVERIFY(spy.wait(2000));
        QCOMPARE(spy.last().at(1).toStringList(), QStringList{QStringLiteral("emblem-checked")});

        // "Free up space": back to online-only clears the emblem.
        server.setDir(kDir, {{QStringLiteral("a.raw"), QStringLiteral("remote"), {}}});
        server.pushEvents({QStringLiteral("S:") + url.toLocalFile()});
        QVERIFY(spy.wait(2000));
        QVERIFY(spy.last().at(1).toStringList().isEmpty());
        QVERIFY(plugin.getOverlays(url).isEmpty());
    }

    void resyncRepaintsItems()
    {
        const NcrsAccounts::Options opt = options();
        FakeNcrsServer server(kMount);
        QVERIFY(server.listen(primarySocket(opt)));
        server.setDir(kDir, {{QStringLiteral("a"), QStringLiteral("remote"), {}}});
        NcrsAccounts accounts(opt);
        NcrsOverlayPlugin plugin(&accounts);
        plugin.getOverlays(QUrl::fromLocalFile(kDir + QStringLiteral("/a")));
        QSignalSpy fetched(accounts.client(QStringLiteral("default")), &NcrsClient::directoryFetched);
        QVERIFY(fetched.wait(2000));
        QTRY_VERIFY_WITH_TIMEOUT(server.watcherCount() == 1, 2000);

        QSignalSpy spy(&plugin, &KOverlayIconPlugin::overlaysChanged);
        server.setDir(kDir, {{QStringLiteral("a"), QStringLiteral("pending"), {}}});
        server.pushEvents({QStringLiteral("RESYNC")});
        QVERIFY(spy.wait(2000));
        QCOMPARE(spy.last().at(1).toStringList(), QStringList{QStringLiteral("vcs-update-required")});
    }

    void overlaysComeFromTheAccountOwningTheItem()
    {
        const NcrsAccounts::Options opt = options();
        const QString workMount = QStringLiteral("/home/u/Work");
        const QString workDir = workMount + QStringLiteral("/Plans");
        FakeNcrsServer primary(kMount, QStringLiteral("default"));
        FakeNcrsServer work(workMount, QStringLiteral("work"));
        QVERIFY(primary.listen(primarySocket(opt)));
        QVERIFY(work.listen(opt.socketDir + QStringLiteral("/ncrs-work.sock")));
        primary.setDir(kDir, {{QStringLiteral("a.jpg"), QStringLiteral("kept"), {}}});
        work.setDir(workDir, {{QStringLiteral("a.jpg"), QStringLiteral("pending"), QStringLiteral("Shared with you")}});

        NcrsAccounts accounts(opt);
        NcrsOverlayPlugin plugin(&accounts);
        QSignalSpy spy(&plugin, &KOverlayIconPlugin::overlaysChanged);
        const QUrl mine = QUrl::fromLocalFile(kDir + QStringLiteral("/a.jpg"));
        const QUrl theirs = QUrl::fromLocalFile(workDir + QStringLiteral("/a.jpg"));
        QVERIFY(plugin.getOverlays(mine).isEmpty());
        QVERIFY(plugin.getOverlays(theirs).isEmpty());
        QTRY_COMPARE_WITH_TIMEOUT(spy.count(), 2, 3000);

        QCOMPARE(plugin.getOverlays(mine), QStringList{QStringLiteral("emblem-checked")});
        QCOMPARE(plugin.getOverlays(theirs),
                 (QStringList{QStringLiteral("vcs-update-required"), QStringLiteral("emblem-shared")}));
        // Each daemon was asked only about its own directory.
        QCOMPARE(primary.commands.filter(QStringLiteral("DETAILDIR ")), QStringList{QStringLiteral("DETAILDIR ") + kDir});
        QCOMPARE(work.commands.filter(QStringLiteral("DETAILDIR ")), QStringList{QStringLiteral("DETAILDIR ") + workDir});

        // A change feed record from the secondary repaints its item only.
        QTRY_VERIFY_WITH_TIMEOUT(work.watcherCount() == 1, 2000);
        spy.clear();
        work.setDir(workDir, {{QStringLiteral("a.jpg"), QStringLiteral("kept"), {}}});
        work.pushEvents({QStringLiteral("S:") + theirs.toLocalFile()});
        QVERIFY(spy.wait(2000));
        QCOMPARE(spy.last().at(0).toUrl(), theirs);
        QCOMPARE(spy.last().at(1).toStringList(), QStringList{QStringLiteral("emblem-checked")});
    }
};

QTEST_GUILESS_MAIN(NcrsOverlayPluginTest)
#include "ncrsoverlayplugintest.moc"
