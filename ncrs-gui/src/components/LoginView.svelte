<script lang="ts">
    import { invoke } from "@tauri-apps/api/core";
    import { listen } from "@tauri-apps/api/event";
    import { onMount } from "svelte";

    // `account`: the existing account being (re-)signed in; the primary by default.
    // `addMode`: a new secondary account, which also asks for its name and gets its
    // own suggested folder. `onback` leaves the add form.
    let { initialServerUrl = "", account = "default", addMode = false, onback }: {
        initialServerUrl?: string;
        account?: string;
        addMode?: boolean;
        onback?: () => void;
    } = $props();
    let serverUrl = $state(initialServerUrl);
    let accountName = $state("");
    let status = $state<"idle" | "waiting" | "error">("idle");
    let errorMsg = $state("");
    let loginUrl = $state("");
    // null = a mount point is already configured (re-login keeps it), so the
    // folder field is hidden.
    let mountPoint = $state<string | null>(null);
    let mountTouched = $state(false);
    let mountExists = $state(false);
    // Until setup_mount_point answers, null would read as "keep the configured
    // folder" and a fresh install would sign in with none.
    let mountLoaded = $state(false);
    // Same rule as ncrs_core::account::AccountId; the backend validates again.
    const ID_RE = /^[a-z0-9][a-z0-9_-]{0,31}$/;
    const idValid = $derived(!addMode || (ID_RE.test(accountName) && accountName !== "default"));
    const canConnect = $derived(mountLoaded && idValid && (mountPoint === null || (!mountExists && mountPoint.trim().startsWith("/"))));

    // An existing folder may belong to another sync client (the official
    // client also defaults to ~/Nextcloud), so sign-in needs a new one.
    $effect(() => {
        if (mountPoint === null) return;
        const path = mountPoint.trim();
        invoke<boolean>("path_exists", { path }).then(exists => {
            if (path === mountPoint?.trim()) mountExists = exists;
        });
    });

    // A new account's folder follows its name (~/Nextcloud-<name>) until the user edits it.
    $effect(() => {
        if (!addMode || mountTouched) return;
        const name = accountName;
        if (!ID_RE.test(name)) return;
        invoke<string>("suggest_mount_point", { id: name }).then(mp => {
            if (name === accountName && !mountTouched) mountPoint = mp;
        }, () => {});
    });

    let unlisten: (() => void) | null = null;

    async function connect() {
        if (!canConnect) return;
        const trimmed = serverUrl.trim().replace(/\/+$/, "");
        if (!trimmed) { errorMsg = "Enter a server URL first."; status = "error"; return; }

        status = "waiting";
        errorMsg = "";
        loginUrl = "";

        try {
            loginUrl = addMode
                ? await invoke<string>("add_account", { id: accountName, serverUrl: trimmed, mountPoint: mountPoint?.trim() ?? null })
                : await invoke<string>("start_login_flow", { account, serverUrl: trimmed, mountPoint: mountPoint?.trim() ?? null });
        } catch (e: unknown) {
            errorMsg = String(e);
            status = "error";
        }
    }

    function cancelWaiting() {
        invoke("cancel_login_flow").catch(() => {});
        status = "idle";
        errorMsg = "";
    }

    onMount(() => {
        if (addMode) {
            mountPoint = "";
            mountLoaded = true;
        } else {
            invoke<string | null>("setup_mount_point", { account })
                .then(mp => { mountPoint = mp; }, () => { mountPoint = ""; })
                .finally(() => { mountLoaded = true; });
        }
        const errP = listen<{ account: string; payload: string }>("login-error", (e) => {
            // Only the account this form is signing in.
            if (e.payload.account !== (addMode ? accountName : account)) return;
            errorMsg = e.payload.payload;
            status = "error";
        });
        errP.then(fn => { unlisten = fn; });

        return () => {
            unlisten?.();
        };
    });
</script>

<div class="lv-root">
    <!-- Wordmark -->
    <div class="lv-brand">
        <p class="lv-product">ncRS Desktop</p>
        <p class="lv-tagline">Nextcloud sync client</p>
    </div>

    {#if status !== "waiting"}
        <!-- Form -->
        <div class="lv-form">
            {#if addMode}
                <label class="lv-label" for="account-name">Account name</label>
                <input
                    id="account-name"
                    class="nc-input"
                    type="text"
                    placeholder="work"
                    bind:value={accountName}
                    autocomplete="off"
                    spellcheck="false"
                />
                {#if accountName && !idValid}
                    <p class="lv-error">Use lowercase letters, digits, "-" and "_" (up to 32), starting with a letter or digit. "default" is taken by the primary account.</p>
                {/if}
            {/if}
            <label class="lv-label" for="server-url">Nextcloud server</label>
            <input
                id="server-url"
                class="nc-input"
                type="url"
                placeholder="https://cloud.example.com"
                bind:value={serverUrl}
                onkeydown={(e) => { if (e.key === "Enter") connect(); }}
                autocomplete="url"
                spellcheck="false"
            />

            {#if mountPoint !== null}
                <label class="lv-label" for="mount-point">Local folder</label>
                <input
                    id="mount-point"
                    class="nc-input"
                    type="text"
                    bind:value={mountPoint}
                    oninput={() => { mountTouched = true; }}
                    onkeydown={(e) => { if (e.key === "Enter") connect(); }}
                    spellcheck="false"
                />
                {#if mountExists}
                    <p class="lv-error">This folder already exists — another sync client may be using it. Choose a new folder.</p>
                {/if}
            {/if}

            {#if status === "error" && errorMsg}
                <p class="lv-error">{errorMsg}</p>
            {/if}

            <button class="nc-btn-primary lv-connect-btn" onclick={connect} disabled={!canConnect}>
                {addMode ? "Add account" : "Sign in with Nextcloud"}
            </button>
            {#if addMode && onback}
                <button class="nc-btn-ghost" onclick={onback}>Back</button>
            {/if}
        </div>

        <p class="lv-hint">
            Your browser will open to complete sign-in. Your password is never stored in the config file.
        </p>

    {:else}
        <!-- Waiting state -->
        <div class="lv-waiting">
            <div class="lv-spinner" aria-hidden="true"></div>
            <p class="lv-waiting-title">Waiting for authorization…</p>
            <p class="lv-waiting-sub">
                Your browser should have opened. Log in and approve the connection.
            </p>

            {#if loginUrl}
                <button
                    class="lv-manual-link"
                    onclick={() => invoke("open_link", { url: loginUrl })}
                >
                    Open login page manually →
                </button>
            {/if}

            <button
                class="nc-btn-ghost lv-cancel-btn"
                onclick={cancelWaiting}
            >
                Cancel
            </button>
        </div>
    {/if}
</div>

<style>
.lv-root {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    padding: 32px 28px;
    gap: 24px;
    background: var(--nc-bg);
}

/* ── Brand ─────────────────────────────────── */

.lv-brand {
    text-align: center;
}

.lv-product {
    font-size: 16px;
    font-weight: 700;
    color: var(--nc-text);
    line-height: 1.2;
    letter-spacing: -0.01em;
}

.lv-tagline {
    font-size: 11px;
    color: var(--nc-text-3);
    margin-top: 2px;
}

/* ── Form ──────────────────────────────────── */

.lv-form {
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 10px;
}

.lv-label {
    font-size: 11px;
    font-weight: 600;
    color: var(--nc-text-2);
    letter-spacing: 0.04em;
    text-transform: uppercase;
}

.lv-error {
    font-size: 12px;
    color: var(--nc-error);
    line-height: 1.4;
}

.lv-connect-btn {
    margin-top: 4px;
}

/* ── Hint ──────────────────────────────────── */

.lv-hint {
    font-size: 11px;
    color: var(--nc-text-3);
    text-align: center;
    line-height: 1.5;
    max-width: 280px;
}

/* ── Waiting ───────────────────────────────── */

.lv-waiting {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
    width: 100%;
}

@keyframes lv-rotate {
    to { transform: rotate(360deg); }
}

.lv-spinner {
    width: 28px;
    height: 28px;
    border-radius: 50%;
    border: 3px solid var(--nc-border);
    border-top-color: var(--nc-accent);
    flex-shrink: 0;
}

@media (prefers-reduced-motion: no-preference) {
    .lv-spinner { animation: lv-rotate 0.85s linear infinite; }
}

.lv-waiting-title {
    font-size: 14px;
    font-weight: 600;
    color: var(--nc-text);
}

.lv-waiting-sub {
    font-size: 12px;
    color: var(--nc-text-2);
    text-align: center;
    line-height: 1.5;
    max-width: 260px;
}

.lv-manual-link {
    font-size: 12px;
    color: var(--nc-accent);
    background: none;
    border: none;
    cursor: pointer;
    padding: 0;
    text-decoration: underline;
    text-underline-offset: 2px;
    transition: opacity 0.1s;
}
.lv-manual-link:hover { opacity: 0.75; }

.lv-cancel-btn {
    margin-top: 4px;
    width: auto;
}
</style>
