// SPDX-License-Identifier: GPL-3.0-or-later
#include "ncrsaccounts.h"

#include <QDir>
#include <QLoggingCategory>
#include <QRegularExpression>

#include <unistd.h>

Q_DECLARE_LOGGING_CATEGORY(lcNcrs)

namespace {

const QLatin1String kPrimary("default");

QString parentOf(const QString &path)
{
    const int slash = path.lastIndexOf(QLatin1Char('/'));
    return slash <= 0 ? QStringLiteral("/") : path.left(slash);
}

} // namespace

NcrsAccounts::NcrsAccounts(const Options &options, QObject *parent)
    : QObject(parent)
    , m_opt(options)
    , m_rescanBackoffMs(options.client.minBackoffMs)
{
    qRegisterMetaType<NcrsEntry>(); // for signal spies and queued receivers
    m_clock.start();
    m_rescanTimer.setSingleShot(true);
    connect(&m_rescanTimer, &QTimer::timeout, this, [this] {
        rescan();
        armRescanTimer();
    });
}

NcrsAccounts::~NcrsAccounts() = default;

QString NcrsAccounts::defaultSocketDir()
{
    const QByteArray runtime = qgetenv("XDG_RUNTIME_DIR");
    if (!runtime.isEmpty())
        return QString::fromLocal8Bit(runtime);
    return QDir::tempPath() + QStringLiteral("/ncrs-%1").arg(::getuid());
}

NcrsAccounts *NcrsAccounts::instance()
{
    // Deliberately leaked: Dolphin never unloads overlay plugins, and tearing
    // sockets down after QCoreApplication is gone buys nothing.
    static NcrsAccounts *accounts = [] {
        Options opt;
        opt.socketDir = defaultSocketDir();
        opt.client.clientId = QStringLiteral("dolphin-kf%1").arg(QT_VERSION_MAJOR);
        return new NcrsAccounts(opt);
    }();
    return accounts;
}

QString NcrsAccounts::accountIdFromSocketName(const QString &fileName)
{
    if (fileName == QLatin1String("ncrs.sock"))
        return kPrimary;
    static const QRegularExpression re(QStringLiteral("^ncrs-([a-z0-9][a-z0-9_-]{0,31})\\.sock$"));
    const QRegularExpressionMatch m = re.match(fileName);
    if (!m.hasMatch() || m.captured(1) == kPrimary)
        return QString(); // `default` always means the unsuffixed socket
    return m.captured(1);
}

// ── Routing ──────────────────────────────────────────────────────────────────

NcrsClient *NcrsAccounts::clientForPath(const QString &path) const
{
    NcrsClient *best = nullptr;
    for (const Account &a : m_accounts) {
        // Strictly deeper wins, so a tie (which the daemons refuse to create)
        // goes to the account listed first, the primary.
        if (a.client->isConnected() && a.client->isUnderMount(path)
            && (!best || a.client->mountPoint().size() > best->mountPoint().size()))
            best = a.client;
    }
    return best;
}

NcrsClient *NcrsAccounts::client(const QString &accountId) const
{
    for (const Account &a : m_accounts) {
        if (a.id == accountId)
            return a.client;
    }
    return nullptr;
}

QStringList NcrsAccounts::accountIds() const
{
    QStringList ids;
    for (const Account &a : m_accounts)
        ids << a.id;
    return ids;
}

bool NcrsAccounts::anyConnected() const
{
    for (const Account &a : m_accounts) {
        if (a.client->isConnected())
            return true;
    }
    return false;
}

bool NcrsAccounts::lookup(const QString &path, NcrsEntry *out)
{
    if (!path.startsWith(QLatin1Char('/')))
        return false;
    maybeRescan();

    // An account still connecting does not know its mount point yet, so it may
    // own the path: let it queue the parent and (re)connect. This is what
    // answers the lookup later, once it says HELLO. Connected accounts that do
    // not own the path are not touched.
    for (const Account &a : std::as_const(m_accounts)) {
        if (!a.client->isConnected())
            a.client->lookup(path, nullptr);
    }

    NcrsClient *owner = clientForPath(path);
    if (!owner) {
        rememberPending(path);
        return false;
    }
    return owner->lookup(path, out);
}

// ── Discovery ────────────────────────────────────────────────────────────────

void NcrsAccounts::maybeRescan()
{
    if (m_lastScanMs < 0 || m_clock.elapsed() - m_lastScanMs >= m_opt.rescanMinMs)
        rescan();
}

void NcrsAccounts::rescan()
{
    m_lastScanMs = m_clock.elapsed();
    const QStringList names = QDir(m_opt.socketDir)
                                  .entryList({QStringLiteral("ncrs.sock"), QStringLiteral("ncrs-*.sock")},
                                             QDir::System | QDir::Files | QDir::NoDotAndDotDot, QDir::Name);
    QHash<QString, QString> found; // id -> socket path
    for (const QString &name : names) {
        const QString id = accountIdFromSocketName(name);
        if (!id.isEmpty())
            found.insert(id, m_opt.socketDir + QLatin1Char('/') + name);
    }

    // An account whose socket is gone and that we are not talking to has been
    // removed. One we are still connected to is left alone: its connection
    // dropping is what ends it.
    for (int i = m_accounts.size() - 1; i >= 0; --i) {
        if (!found.contains(m_accounts[i].id) && !m_accounts[i].client->isConnected())
            removeAccount(i);
    }
    QStringList added;
    for (auto it = found.cbegin(); it != found.cend(); ++it) {
        if (!client(it.key()))
            added << it.key();
    }
    for (const QString &id : std::as_const(added))
        addAccount(id, found.value(id));
}

void NcrsAccounts::addAccount(const QString &id, const QString &socketPath)
{
    NcrsClient::Options opt = m_opt.client;
    opt.socketPath = socketPath;
    opt.accountId = id;
    auto *c = new NcrsClient(opt, this);
    connect(c, &NcrsClient::entryChanged, this, &NcrsAccounts::entryChanged);

    // Primary first, then by id; ties in mount depth resolve in this order.
    int pos = 0;
    while (pos < m_accounts.size()
           && (m_accounts[pos].id == kPrimary || (id != kPrimary && m_accounts[pos].id < id)))
        ++pos;
    m_accounts.insert(pos, {id, c});
    qCDebug(lcNcrs) << "discovered account" << id << socketPath;
    Q_EMIT accountAdded(id);

    // Directories looked at before this account existed may be under its mount.
    for (const QString &path : std::as_const(m_pending))
        c->lookup(path, nullptr);
}

void NcrsAccounts::removeAccount(int index)
{
    const Account a = m_accounts.takeAt(index);
    qCDebug(lcNcrs) << "account gone" << a.id;
    a.client->disconnect(this);
    a.client->deleteLater();
    Q_EMIT accountRemoved(a.id);
}

// ── Accounts that appear later ───────────────────────────────────────────────

void NcrsAccounts::rememberPending(const QString &path)
{
    if (m_opt.maxPendingDirs <= 0)
        return;
    const QString parent = parentOf(path);
    if (!m_pending.contains(parent) && m_pending.size() >= m_opt.maxPendingDirs)
        m_pending.erase(m_pending.begin());
    m_pending.insert(parent, path);
    armRescanTimer();
}

void NcrsAccounts::armRescanTimer()
{
    // Poll the socket directory (a listing per tick, backing off) only while
    // something waits for an account and none is connected. With a connected
    // account, a newcomer is noticed by the next lookup's rescan instead.
    if (m_pending.isEmpty() || anyConnected()) {
        m_rescanBackoffMs = m_opt.client.minBackoffMs;
        return;
    }
    if (m_rescanTimer.isActive())
        return;
    m_rescanTimer.start(m_rescanBackoffMs);
    m_rescanBackoffMs = qMin(m_rescanBackoffMs * 2, m_opt.client.maxBackoffMs);
}
