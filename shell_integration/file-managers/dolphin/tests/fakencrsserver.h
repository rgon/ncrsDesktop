// SPDX-License-Identifier: GPL-3.0-or-later
//
// A QLocalServer speaking just enough of ncrs IPC protocol v3 for the tests:
// HELLO, DETAILDIR (canned replies) and WATCH (records pushed by the test).
// One instance plays one account's daemon: its own socket, mount point and id.
#pragma once

#include <QHash>
#include <QList>
#include <QLocalServer>
#include <QLocalSocket>
#include <QObject>
#include <QStringList>

class FakeNcrsServer : public QObject
{
    Q_OBJECT
public:
    // With an `accountId` the HELLO reply carries the trailing account field
    // and the `accounts` capability, like a multi-account daemon; without one
    // it is the older reply, which clients must treat as the primary account.
    explicit FakeNcrsServer(const QString &mountPoint, const QString &accountId = QString(), QObject *parent = nullptr);
    ~FakeNcrsServer() override { close(); } // sockets outlive m_buf otherwise

    bool listen(const QString &socketPath);
    void close();                 // stop listening and drop every connection
    void dropWatchers();          // drop WATCH streams only

    // DETAILDIR reply builder: children as {basename, status, sharing}.
    struct Child {
        QString name, status, sharing;
    };
    void setDir(const QString &dir, const QList<Child> &children);
    void setRawDirReply(const QString &dir, const QString &reply);
    void setHelloReply(const QString &reply) { m_helloReply = reply; }
    // A wedged daemon: accepts connections and reads requests, never answers HELLO.
    void setMuteHello(bool mute) { m_muteHello = mute; }

    // Writes `EV\t<seq>\t<records…>` to every WATCH stream.
    void pushEvents(const QStringList &records);
    int watcherCount() const { return m_watchers.size(); }

    QStringList commands;         // every request line received, in order
    int count(const QString &prefix) const;
    quint64 seq = 0;

private:
    void onNewConnection();
    void onReadyRead(QLocalSocket *sock);

    QString m_mount;
    QString m_helloReply;
    bool m_muteHello = false;
    QLocalServer m_server;
    QHash<QString, QString> m_dirReplies;
    QList<QLocalSocket *> m_watchers;
    QHash<QLocalSocket *, QByteArray> m_buf;
};
