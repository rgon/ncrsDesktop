// SPDX-License-Identifier: GPL-3.0-or-later
//
// Routes local paths to the ncrs account that owns them.
//
// Every account runs its own daemon with its own socket and mount point:
// `ncrs.sock` for the primary account and `ncrs-<id>.sock` for a secondary one
// (see "Accounts" in shell_integration/file-managers/PROTOCOL.md). This class
// discovers those sockets lazily, keeps one NcrsClient per account and sends a
// lookup to the account whose HELLO mount point contains the path (the deepest
// mount wins). Paths outside every mount behave as they always did: no answer.
//
// The plugin loads into many KDE processes, so nothing happens until the first
// local-file lookup, discovery is one directory listing at most every
// rescanMinMs, and a dead or wedged account only ever delays itself.
#pragma once

#include "ncrsclient.h"

#include <QElapsedTimer>
#include <QHash>
#include <QList>
#include <QObject>
#include <QTimer>

class NcrsAccounts : public QObject
{
    Q_OBJECT
public:
    struct Options {
        QString socketDir;           // where the daemons' sockets live
        NcrsClient::Options client;  // template; socketPath and accountId are set per account
        int rescanMinMs = 5000;      // lookups re-list socketDir at most this often
        int maxPendingDirs = 256;    // unanswerable parents remembered for accounts that appear later
    };

    explicit NcrsAccounts(const Options &options, QObject *parent = nullptr);
    ~NcrsAccounts() override;

    // The process-wide router on the default socket directory.
    static NcrsAccounts *instance();
    // Mirrors socket_dir() in ncrs_core/src/ipc.rs.
    static QString defaultSocketDir();
    // `ncrs.sock` is "default", `ncrs-<id>.sock` is <id> when it is a valid id
    // other than "default"; anything else (including `ncrs-default.sock`) is
    // not ours and yields a null string.
    static QString accountIdFromSocketName(const QString &fileName);

    // Cached state of an absolute local path, answered by the account that owns
    // it. Returns false on a miss or when no connected account's mount contains
    // the path, after scheduling whatever is needed to answer later through
    // entryChanged(). Never blocks.
    bool lookup(const QString &path, NcrsEntry *out);

    // The connected account whose mount point is the deepest one containing
    // `path` (null when none).
    NcrsClient *clientForPath(const QString &path) const;
    NcrsClient *client(const QString &accountId) const;
    // Accounts discovered so far, primary first.
    QStringList accountIds() const;

Q_SIGNALS:
    // Forwarded from the owning account's client.
    void entryChanged(const QString &path, const NcrsEntry &before, const NcrsEntry &after);
    void accountAdded(const QString &accountId);
    void accountRemoved(const QString &accountId);

private:
    struct Account {
        QString id;
        NcrsClient *client;
    };

    void rescan();
    void maybeRescan();
    void addAccount(const QString &id, const QString &socketPath);
    void removeAccount(int index);
    void rememberPending(const QString &path);
    void armRescanTimer();
    bool anyConnected() const;

    Options m_opt;
    QList<Account> m_accounts;       // primary first, then by id
    QHash<QString, QString> m_pending; // parent dir -> a path in it, for accounts discovered later
    QElapsedTimer m_clock;
    qint64 m_lastScanMs = -1;
    QTimer m_rescanTimer;
    int m_rescanBackoffMs;
};
