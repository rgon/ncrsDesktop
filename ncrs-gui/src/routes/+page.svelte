<script lang="ts">
    import '../app.css';

    import Icon from '../components/Icon.svelte';

    import { invoke } from "@tauri-apps/api/core";
    import { listen } from "@tauri-apps/api/event";
    import { attachConsole } from "@tauri-apps/plugin-log";
    attachConsole();

    import {
        mdiFolder, mdiAppsBox, mdiAccountCog, mdiLogout,
        mdiChevronDown, mdiClose, mdiMagnify, mdiBell,
        mdiBellOutline, mdiAlertCircleOutline, mdiCog, mdiPlus,
    } from '@mdi/js';

    import { onMount } from 'svelte';

    import SetStatusView from './SetStatusView.svelte';
    import SyncProgressView from './SyncProgressView.svelte';
    import SearchView from '../components/SearchView.svelte';
    import IssuesView from '../components/IssuesView.svelte';
    import PluginsView from '../components/PluginsView.svelte';
    import LoginView from '../components/LoginView.svelte';
    import SettingsView from '../components/SettingsView.svelte';
    import AccountSwitcher from '../components/AccountSwitcher.svelte';
    import { getPluginComponent } from '../plugins/registry';
    import { PRIMARY, avatarKey, needsAttention, pickAccount, type AccountEvent, type AccountView } from '../lib/accounts';

    // ── Types ─────────────────────────────────────────────────────────────────

    interface UserInfo {
        username: string;
        server_url: string;
        mount_point: string;
        avatar_url: string;
    }

    interface NcAction {
        label: string;
        link: string;
        action_type: string;
        primary: boolean;
    }

    interface NcNotification {
        notification_id: number;
        app: string;
        user: string;
        datetime: string;
        object_type: string;
        object_id: string;
        subject: string;
        message: string;
        link: string;
        icon: string;
        actions: NcAction[];
    }

    interface SyncError {
        path: string;
        kind: string | { ServerError: number };
        message: string;
        timestamp_ms: number;
    }

    interface TransferProgress {
        path: string;
        direction: "Download" | "Upload";
        bytes_done: number;
        total_bytes: number;
    }

    interface ConflictRecord {
        id: number;
        kind: Record<string, unknown>;
        timestamp_ms: number;
        resolved: boolean;
    }

    interface StorageStats {
        kept_bytes: number;
        cached_bytes: number;
        remote_used: number;
        remote_total: number;
    }

    // ── State ─────────────────────────────────────────────────────────────────

    type View = "login" | "add-account" | "notifications" | "search" | "issues" | "plugins" | "settings" | `plugin:${string}`;

    let userInfo = $state<UserInfo | null>(null);
    let syncState = $state<string>("idle");
    let notifications = $state<NcNotification[]>([]);
    let errors = $state<SyncError[]>([]);
    let transfers = $state<TransferProgress[]>([]);
    let conflicts = $state<ConflictRecord[]>([]);
    let storage = $state<StorageStats>({ kept_bytes: 0, cached_bytes: 0, remote_used: 0, remote_total: 0 });
    let pendingMutations = $state(0);
    let avatarError = $state(false);
    // Last session's avatar, shown until (or instead of) the freshly fetched one.
    // The backend has to make an HTTP request for it, so without this the
    // initials placeholder shows on every window open.
    function readCachedAvatar(id: string): string | null {
        try { return localStorage.getItem(avatarKey(id)); } catch (e) { return null; }
    }
    function rememberedAccount(): string | null {
        try { return localStorage.getItem("ncrs.account"); } catch (e) { return null; }
    }

    // ── Accounts ──────────────────────────────────────────────────────────────
    // Every command below acts on `selected` (passed as `account`); events for any
    // other account only update its dot in the switcher.
    let accounts = $state<AccountView[]>([]);
    let selected = $state<string>(rememberedAccount() ?? PRIMARY);
    let accountStates = $state<Record<string, string>>({});
    const isPrimary = $derived(selected === PRIMARY);
    const multi = $derived(accounts.length > 1);
    // Another account is offline, stopped or failing: the switcher is closed, so say so on its trigger.
    const othersNeedAttention = $derived(
        accounts.some(a => a.id !== selected && needsAttention(accountStates[a.id] ?? a.state)),
    );

    let cachedAvatar = $state<string | null>(readCachedAvatar(rememberedAccount() ?? PRIMARY));
    let activeView = $state<View>("notifications");
    let needsLogin = $state(false);
    let configServerUrl = $state("");

    // ── Helpers ───────────────────────────────────────────────────────────────

    function relativeTime(datetime: string): string {
        const diffMin = Math.floor((Date.now() - new Date(datetime).getTime()) / 60_000);
        if (diffMin < 1) return "just now";
        if (diffMin < 60) return `${diffMin}m ago`;
        const diffHr = Math.floor(diffMin / 60);
        if (diffHr < 24) return `${diffHr}h ago`;
        return `${Math.floor(diffHr / 24)}d ago`;
    }

    function primaryAction(n: NcNotification): NcAction | null {
        return n.actions.find(a => a.primary) ?? n.actions[0] ?? null;
    }

    function stripProtocol(url: string): string {
        return url.replace(/^https?:\/\//, "");
    }

    // ── Commands ──────────────────────────────────────────────────────────────

    async function close() {
        await invoke("close_window");
    }

    async function doLogout() {
        await invoke("logout", { account: selected });
        activeView = "login";
        userInfo = null;
    }

    async function openFolder() {
        await invoke("open_mount_folder", { account: selected });
    }

    async function dismiss(id: number) {
        await invoke("dismiss_notification", { account: selected, id });
        notifications = notifications.filter(n => n.notification_id !== id);
    }

    async function openLink(url: string) {
        if (url) await invoke("open_link", { url });
    }

    interface ConfigStatus { needs_login: boolean; server_url: string | null; }

    async function loadInfo() {
        // A switch while this runs must not let the old account's answers land on the new one.
        const account = selected;
        const stale = () => account !== selected;
        const status = await invoke<ConfigStatus>("get_config_status", { account });
        if (stale()) return;
        if (status.needs_login) {
            needsLogin = true;
            configServerUrl = status.server_url ?? "";
            activeView = "login";
            return;
        }
        needsLogin = false;
        // NB: userInfo must stay null until the backend really has it — the
        // retry below keys off `userInfo === null` to re-poll while the daemon
        // is still starting. The cached avatar is held separately (cachedAvatar)
        // so it can render immediately without suppressing that retry.
        const fetched = await invoke<UserInfo | null>("get_user_info", { account });
        if (stale()) return;
        if (fetched?.avatar_url) {
            try { localStorage.setItem(avatarKey(account), fetched.avatar_url); } catch (e) { /* ignore */ }
            cachedAvatar = fetched.avatar_url;
            avatarError = false;
        }
        userInfo = fetched;
        const st = await invoke<string>("get_sync_state", { account });
        const notifs = await invoke<NcNotification[]>("get_notifications", { account });
        const errs = await invoke<SyncError[]>("get_errors", { account });
        const trans = await invoke<TransferProgress[]>("get_transfers", { account });
        const confs = await invoke<ConflictRecord[]>("get_conflicts", { account });
        if (stale()) return;
        syncState = st;
        accountStates[account] = st;
        notifications = notifs;
        errors = errs;
        transfers = trans;
        conflicts = confs;
        invoke<StorageStats>("get_storage_stats", { account }).then(s => { if (!stale()) storage = s; }).catch(() => {});
        invoke<{ color: string; color_text: string } | null>("get_nc_theme", { account }).then(theme => {
            if (theme && !stale()) {
                document.documentElement.style.setProperty("--nc-accent", theme.color);
                // Cached so the inline script in app.html can apply it before
                // first paint next time, instead of flashing the default accent. Only
                // the primary's: that is the account shown first on every start.
                if (account === PRIMARY) {
                    try { localStorage.setItem("ncrs.accent", theme.color); } catch (e) { /* ignore */ }
                }
            }
        }).catch(() => {});
    }

    /** Shows another account: its own notifications, issues, search, settings. */
    async function selectAccount(id: string) {
        if (id === selected && userInfo !== null) { activeView = needsLogin ? "login" : (activeView === "add-account" ? "notifications" : activeView); return; }
        selected = id;
        try { localStorage.setItem("ncrs.account", id); } catch (e) { /* ignore */ }
        // Reset everything per-account, so nothing of the previous one shows meanwhile.
        userInfo = null;
        avatarError = false;
        cachedAvatar = readCachedAvatar(id);
        syncState = accountStates[id] ?? "idle";
        notifications = [];
        errors = [];
        transfers = [];
        conflicts = [];
        pendingMutations = 0;
        storage = { kept_bytes: 0, cached_bytes: 0, remote_used: 0, remote_total: 0 };
        needsLogin = false;
        activeView = "notifications";
        await loadInfo();
    }

    async function refreshAccounts() {
        const list = await invoke<AccountView[]>("list_accounts");
        applyAccounts(list);
    }

    function applyAccounts(list: AccountView[]) {
        accounts = list;
        for (const a of list) accountStates[a.id] = a.state;
        // The selected account was removed (here or behind our back): fall back to the primary.
        if (!list.some(a => a.id === selected)) selectAccount(pickAccount(list, null));
    }

    async function startAccount(id: string) { await invoke("start_account", { account: id }); }
    async function stopAccount(id: string) { await invoke("stop_account", { account: id }); }
    async function restartAccount(id: string) { await invoke("restart_account", { account: id }); }
    async function removeAccount(id: string, deleteCache: boolean) {
        await invoke("remove_account", { account: id, deleteCache });
        await refreshAccounts();
    }

    async function clearErrors() {
        await invoke("clear_errors", { account: selected });
        errors = [];
    }

    async function dismissError(timestampMs: number) {
        await invoke("dismiss_error", { account: selected, timestampMs });
        errors = errors.filter(e => e.timestamp_ms !== timestampMs);
    }

    async function resolveConflict(id: number) {
        await invoke("resolve_conflict", { account: selected, id });
        conflicts = conflicts.filter(c => c.id !== id);
    }

    async function clearConflicts() {
        await invoke("clear_conflicts", { account: selected });
        conflicts = [];
    }

    async function handleRemount() {
        // A failure shows as the account's error state (and a notification).
        await invoke("remount", { account: selected }).catch((e) => console.warn("remount:", e));
    }

    async function handleLogout() {
        await doLogout();
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────────

    onMount(() => {
        // Register all event listeners first, then load initial state once the backend
        // confirms registration. This prevents the race where the first notification-poll
        // event fires before our listener is set up and loadInfo()'s get_notifications
        // call races against an in-flight HTTP fetch.
        // Per-account events arrive as { account, payload }. Only the selected account's
        // feed the views; every account's state feeds its dot in the switcher.
        const unlistenSync = listen<AccountEvent<string>>("sync-state-changed", (e) => {
            accountStates[e.payload.account] = e.payload.payload;
            if (e.payload.account === selected) syncState = e.payload.payload;
        });

        const unlistenNotifs = listen<AccountEvent<NcNotification[]>>("notifications-updated", (e) => {
            if (e.payload.account === selected) notifications = e.payload.payload;
        });

        const unlistenErrors = listen<AccountEvent<SyncError[]>>("sync-errors-updated", (e) => {
            if (e.payload.account === selected) errors = e.payload.payload;
        });

        const unlistenTransfers = listen<AccountEvent<TransferProgress[]>>("transfers-updated", (e) => {
            if (e.payload.account === selected) transfers = e.payload.payload;
        });

        const unlistenJournal = listen<AccountEvent<number>>("journal-updated", (e) => {
            if (e.payload.account === selected) pendingMutations = e.payload.payload;
        });

        const unlistenConflicts = listen<AccountEvent<ConflictRecord[]>>("conflicts-updated", (e) => {
            if (e.payload.account === selected) conflicts = e.payload.payload;
        });

        // Plugins (Passwords, …) are per-user and belong to the primary account: a tray
        // item that opens one shows the primary.
        const unlistenPluginNav = listen<string>("navigate-plugin", async (e) => {
            if (selected !== PRIMARY) await selectAccount(PRIMARY);
            activeView = `plugin:${e.payload}`;
        });

        const unlistenAccounts = listen<AccountView[]>("accounts-changed", (e) => {
            applyAccounts(e.payload);
        });

        const unlistenLoginComplete = listen<AccountEvent<{ account: string }>>("login-complete", async (e) => {
            const id = e.payload.account;
            // A newly added account becomes the one on screen; a re-login refreshes the current.
            if (activeView === "add-account" || id === selected) {
                await refreshAccounts();
                if (id !== selected || activeView === "add-account") {
                    activeView = "notifications";
                    await selectAccount(id);
                } else {
                    needsLogin = false;
                    activeView = "notifications";
                    await loadInfo();
                }
            }
        });

        const unlistenAuthCleared = listen<AccountEvent<null>>("auth-cleared", (e) => {
            if (e.payload.account !== selected) return;
            userInfo = null;
            loadInfo();
        });

        // If the window was opened before start_ncfs_daemon set mount_options
        // (e.g. user clicked the tray icon within the first second of launch),
        // get_user_info and get_nc_theme return null. Retry loadInfo() once the
        // daemon signals it is ready.
        const unlistenMountReady = listen<AccountEvent<null>>("mount-ready", (e) => {
            if (e.payload.account === selected && userInfo === null && !needsLogin) loadInfo();
        });

        Promise.all([
            unlistenSync, unlistenNotifs, unlistenErrors, unlistenTransfers,
            unlistenJournal, unlistenConflicts, unlistenPluginNav, unlistenAccounts,
            unlistenLoginComplete, unlistenAuthCleared, unlistenMountReady,
        ]).then(async () => {
            try {
                const list = await invoke<AccountView[]>("list_accounts");
                accounts = list;
                for (const a of list) accountStates[a.id] = a.state;
                // The remembered account may be gone since last time.
                const pick = pickAccount(list, selected);
                if (pick !== selected) {
                    selected = pick;
                    cachedAvatar = readCachedAvatar(pick);
                }
            } catch (e) { /* older backend: single account */ }
            loadInfo();
        });

        const storageInterval = setInterval(() => {
            const account = selected;
            invoke<StorageStats>("get_storage_stats", { account }).then(s => { if (account === selected) storage = s; }).catch(() => {});
        }, 30_000);

        const clickOutListener = (event: PointerEvent) => {
            const container = document.querySelector(".window");
            if (container && !event.composedPath().includes(container)) close();
        };
        document.addEventListener("pointerdown", clickOutListener);

        const escKeyListener = (event: KeyboardEvent) => {
            if (event.key === "Escape" && activeView !== "search") close();
        };
        document.addEventListener("keydown", escKeyListener);

        return () => {
            unlistenSync.then(f => f());
            unlistenNotifs.then(f => f());
            unlistenErrors.then(f => f());
            unlistenTransfers.then(f => f());
            unlistenJournal.then(f => f());
            unlistenConflicts.then(f => f());
            unlistenPluginNav.then(f => f());
            unlistenAccounts.then(f => f());
            unlistenLoginComplete.then(f => f());
            unlistenAuthCleared.then(f => f());
            unlistenMountReady.then(f => f());
            clearInterval(storageInterval);
            document.removeEventListener("pointerdown", clickOutListener);
            document.removeEventListener("keydown", escKeyListener);
        };
    });
</script>

<main class="window select-none">
    <div class="nc-shell">

        <!-- ── Header ──────────────────────────────────────────────────── -->
        <header class="nc-header">

            <!-- Avatar + status dropdown -->
            <div class="dropdown dropdown-hover dropdown-start" title="Set status">
                <div tabindex="0" role="button" class="nc-avatar-wrap">
                    {#if (userInfo?.avatar_url || cachedAvatar) && !avatarError}
                        <img
                            src={userInfo?.avatar_url || cachedAvatar}
                            alt="Avatar"
                            class="nc-avatar"
                            onerror={() => { avatarError = true; }}
                        />
                    {:else}
                        <div class="nc-avatar nc-avatar-initials">
                            {(userInfo?.username ?? "?")[0].toUpperCase()}
                        </div>
                    {/if}
                    <span class="nc-status-orb"></span>
                </div>
                <SetStatusView class="dropdown-content z-[1] menu shadow bg-base-100 rounded-box" />
            </div>

            <!-- Username + server info -->
            <div class="nc-user-block">
                <div class="dropdown dropdown-start" class:nc-drop-static={multi}>
                    <!-- svelte-ignore a11y_no_noninteractive_element_to_interactive_role -->
                    <h1 tabindex="0" role="button" class="nc-username" title={multi ? "Switch account" : ""}>
                        {userInfo?.username ?? "—"}
                        <Icon class="nc-chevron-icon" path={mdiChevronDown} />
                        {#if othersNeedAttention}<span class="nc-dot nc-dot-error nc-attn" title="Another account needs attention"></span>{/if}
                    </h1>
                    {#if multi}
                        <AccountSwitcher
                            {accounts}
                            {selected}
                            states={accountStates}
                            onselect={selectAccount}
                            onadd={() => { activeView = "add-account"; (document.activeElement as HTMLElement | null)?.blur(); }}
                            onstart={startAccount}
                            onstop={stopAccount}
                            onrestart={restartAccount}
                            onremove={removeAccount}
                            onlogout={doLogout}
                        />
                    {:else}
                    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
                    <ul tabindex="0" class="dropdown-content menu bg-base-100 rounded-box z-1 min-w-[13rem] w-max max-w-xs p-2 shadow-sm">
                        <li><button onclick={() => false}>
                            <Icon class="w-4 h-4 mr-2" path={mdiAccountCog} /> {userInfo?.username ?? "—"}
                        </button></li>
                        <li class="text-xs text-gray-400 px-2 py-1 truncate">{userInfo?.server_url ?? ""}</li>
                        <li><button onclick={doLogout}>
                            <Icon class="w-4 h-4 mr-2" path={mdiLogout} /> Log out
                        </button></li>
                        <!-- With one account the switcher is not shown; this is the way to add another. -->
                        <li><button onclick={() => { activeView = "add-account"; (document.activeElement as HTMLElement | null)?.blur(); }}>
                            <Icon class="w-4 h-4 mr-2" path={mdiPlus} /> Add account…
                        </button></li>
                    </ul>
                    {/if}
                </div>
                {#if userInfo?.server_url}
                    <p class="nc-server-label">{stripProtocol(userInfo.server_url)}</p>
                {/if}
            </div>

            <!-- Spacer -->
            <div style="flex: 1;"></div>

            <!-- Toolbar -->
            <div class="nc-toolbar">
                <!-- Plugins are per-user (one set of credentials): primary account only. -->
                {#if isPrimary}
                <button
                    class="nc-icon-btn"
                    class:nc-active={activeView === "plugins" || activeView.startsWith("plugin:")}
                    aria-label="Apps"
                    onclick={() => { activeView = activeView === "plugins" || activeView.startsWith("plugin:") ? "notifications" : "plugins"; }}
                >
                    <Icon class="nc-icon" path={mdiAppsBox} />
                </button>
                {/if}
                <button
                    class="nc-icon-btn"
                    class:nc-active={activeView === "search"}
                    aria-label="Search"
                    onclick={() => { activeView = activeView === "search" ? "notifications" : "search"; }}
                >
                    <Icon class="nc-icon" path={mdiMagnify} />
                </button>
                <button class="nc-icon-btn" aria-label="Open sync folder" onclick={openFolder}>
                    <Icon class="nc-icon" path={mdiFolder} />
                </button>
                <button
                    class="nc-icon-btn"
                    class:nc-active={activeView === "issues"}
                    aria-label="Issues"
                    onclick={() => { activeView = activeView === "issues" ? "notifications" : "issues"; }}
                >
                    <Icon class="nc-icon" path={mdiAlertCircleOutline} />
                    {#if errors.length > 0}
                        <span class="nc-badge nc-badge-error">{errors.length + conflicts.length}</span>
                    {:else if conflicts.length > 0}
                        <span class="nc-badge nc-badge-warn">{conflicts.length}</span>
                    {/if}
                </button>
                <button
                    class="nc-icon-btn"
                    class:nc-active={activeView === "notifications"}
                    aria-label="Notifications"
                    onclick={() => { activeView = "notifications"; }}
                >
                    <Icon class="nc-icon" path={notifications.length > 0 ? mdiBell : mdiBellOutline} />
                    {#if notifications.length > 0}
                        <span class="nc-badge nc-badge-info">{notifications.length}</span>
                    {/if}
                </button>
                <button
                    class="nc-icon-btn"
                    class:nc-active={activeView === "settings"}
                    aria-label="Settings"
                    onclick={() => { activeView = activeView === "settings" ? "notifications" : "settings"; }}
                >
                    <Icon class="nc-icon" path={mdiCog} />
                </button>
            </div>

            <!-- Close -->
            <button class="nc-icon-btn nc-close" onclick={close} aria-label="Close" style="margin-left: 6px;">
                <Icon class="nc-icon" path={mdiClose} />
            </button>
        </header>

        <!-- ── Sync status strip ────────────────────────────────────────── -->
        <SyncProgressView {syncState} {transfers} {storage} onremount={handleRemount} onlogout={handleLogout} onsettings={() => { activeView = "settings"; }} />

        <!-- ── Content ─────────────────────────────────────────────────── -->
        <div class="nc-content">
            {#if activeView === "add-account"}
                <LoginView addMode onback={() => { activeView = needsLogin ? "login" : "notifications"; }} />

            {:else if activeView === "login"}
                {#key selected}
                    <LoginView account={selected} initialServerUrl={configServerUrl} />
                {/key}

            {:else if activeView === "settings"}
                {#key selected}
                    <SettingsView account={selected} {syncState} />
                {/key}

            {:else if activeView === "search"}
                {#key selected}
                    <SearchView
                        class="flex flex-col flex-grow overflow-hidden"
                        account={selected}
                        onclose={() => { activeView = "notifications"; }}
                    />
                {/key}

            {:else if activeView === "issues"}
                <IssuesView {errors} {conflicts} {pendingMutations} onclear={clearErrors} onclearconflicts={clearConflicts} ondismissone={dismissError} onresolve={resolveConflict} />

            {:else if activeView === "plugins"}
                <PluginsView onselect={(id) => { activeView = `plugin:${id}`; }} />

            {:else if activeView.startsWith("plugin:")}
                {@const pluginId = activeView.slice(7)}
                {@const entry = getPluginComponent(pluginId)}
                {#if entry}
                    {@const PluginComponent = entry.component}
                    <PluginComponent />
                {:else}
                    <div class="nc-empty-state">
                        <span style="font-size:13px;color:var(--nc-text-3)">Plugin view not available</span>
                    </div>
                {/if}

            {:else}
                <!-- Notifications list -->
                <div class="nc-notif-list">
                    {#if notifications.length === 0}
                        <div class="nc-empty-state">
                            <Icon style="width:30px;height:30px;opacity:0.25;color:var(--nc-text-3)" path={mdiBellOutline} />
                            <span style="font-size:13px;color:var(--nc-text-3)">No new notifications</span>
                        </div>
                    {:else}
                        {#each notifications as n (n.notification_id)}
                        {@const action = primaryAction(n)}
                        <div class="nc-notif">
                            {#if n.icon}
                                <img
                                    src={n.icon}
                                    alt={n.app}
                                    style="width:32px;height:32px;flex-shrink:0;object-fit:contain;border-radius:6px;"
                                    onerror={(e) => { (e.currentTarget as HTMLImageElement).style.display = 'none'; }}
                                />
                            {/if}
                            <div style="flex:1;min-width:0;">
                                <p style="font-weight:600;font-size:13px;line-height:1.3;color:var(--nc-text)">{n.subject}</p>
                                {#if n.message}
                                    <p style="font-size:12px;color:var(--nc-text-2);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;margin-top:1px">{n.message}</p>
                                {/if}
                                <div style="display:flex;align-items:center;gap:8px;margin-top:5px">
                                    <time style="font-size:11px;color:var(--nc-text-3)">{relativeTime(n.datetime)}</time>
                                    {#if action}
                                        <button class="nc-action-btn" onclick={() => openLink(action!.link)}>
                                            {action.label}
                                        </button>
                                    {:else if n.link}
                                        <button class="nc-action-btn" onclick={() => openLink(n.link)}>Open</button>
                                    {/if}
                                </div>
                            </div>
                            <button class="nc-dismiss-btn" onclick={() => dismiss(n.notification_id)} aria-label="Dismiss">
                                <Icon style="width:12px;height:12px" path={mdiClose} />
                            </button>
                        </div>
                        {/each}
                    {/if}
                </div>
            {/if}
        </div>

    </div>
</main>

<style>
.window {
    position: absolute;
    right: 20px;
    top: 20px;
    width: min(400px, 40vw);
    height: min(700px, calc(100vh - 80px));
    border-radius: 14px;
    overflow: hidden;
    background: var(--nc-bg);
    box-shadow: 0 8px 32px rgba(0,0,0,0.18), 0 2px 6px rgba(0,0,0,0.08);
    border: 1px solid var(--nc-border);
}

.nc-shell {
    display: flex;
    flex-direction: column;
    height: 100%;
    overflow: hidden;
}

/* ── Header ─────────────────────────────────────── */

.nc-header {
    display: flex;
    align-items: center;
    padding: 0 10px 0 12px;
    height: 56px;
    flex-shrink: 0;
    background: var(--nc-surface);
    border-bottom: 1px solid var(--nc-border);
    gap: 0;
    position: relative; /* the account panel is anchored to the header */
}

.nc-avatar-wrap {
    position: relative;
    flex-shrink: 0;
    cursor: pointer;
    margin-right: 10px;
}

.nc-avatar {
    width: 34px;
    height: 34px;
    border-radius: 50%;
    object-fit: cover;
    display: block;
}

.nc-avatar-initials {
    width: 34px;
    height: 34px;
    border-radius: 50%;
    background: var(--nc-accent);
    color: #fff;
    font-size: 15px;
    font-weight: 700;
    display: flex;
    align-items: center;
    justify-content: center;
}

.nc-status-orb {
    position: absolute;
    bottom: 0;
    right: 0;
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background: var(--nc-success);
    border: 2px solid var(--nc-surface);
}

.nc-user-block {
    flex: 1;
    min-width: 0;
}

.nc-username {
    font-size: 14px;
    font-weight: 600;
    color: var(--nc-text);
    cursor: pointer;
    display: flex;
    align-items: center;
    gap: 2px;
    background: none;
    border: none;
    padding: 0;
    line-height: 1.2;
    white-space: nowrap;
    transition: color 0.1s;
}
.nc-username:hover { color: var(--nc-accent); }
/* Lets the account panel span the header instead of hanging off the name. */
.nc-drop-static { position: static; }
.nc-attn { width: 7px; height: 7px; margin-left: 3px; }

:global(.nc-chevron-icon) { width: 12px; height: 12px; flex-shrink: 0; }

.nc-server-label {
    font-size: 10px;
    color: var(--nc-text-3);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    margin-top: 1px;
}

.nc-toolbar {
    display: flex;
    align-items: center;
    gap: 1px;
    flex-shrink: 0;
}

:global(.nc-icon) { width: 18px; height: 18px; }

/* ── Content area ────────────────────────────────── */

.nc-content {
    flex: 1;
    min-height: 0;
    overflow: hidden;
    display: flex;
    flex-direction: column;
    background: var(--nc-bg);
}

.nc-notif-list {
    overflow-y: auto;
    flex: 1;
}

.nc-notif {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--nc-border);
    overflow: hidden;
}
.nc-notif:last-child { border-bottom: none; }

.nc-dismiss-btn {
    flex-shrink: 0;
    background: none;
    border: none;
    color: var(--nc-text-3);
    cursor: pointer;
    padding: 3px;
    border-radius: 4px;
    opacity: 0.5;
    line-height: 0;
}
.nc-dismiss-btn:hover { opacity: 1; background: color-mix(in srgb, var(--nc-text-3) 12%, transparent); }

.nc-empty-state {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    height: 100%;
    gap: 10px;
    padding: 40px;
}
</style>
