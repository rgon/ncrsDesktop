<script lang="ts">
    import Icon from "./Icon.svelte";
    import { mdiChevronDown, mdiPlus, mdiPlay, mdiStop, mdiRestart, mdiDelete } from "@mdi/js";
    import { dotClass, stateLabel, type AccountView } from "../lib/accounts";

    // Shown only when more than one account exists. One slim bar under the header:
    // the selected account (state dot, name) opens a list of every account with its
    // mount point and state, the actions for the selected one, and "Add account".
    let {
        accounts,
        selected,
        states,
        onselect,
        onadd,
        onstart,
        onstop,
        onrestart,
        onremove,
    }: {
        accounts: AccountView[];
        selected: string;
        /** Live state word per account id (from sync-state-changed); falls back to the list's. */
        states: Record<string, string>;
        onselect: (id: string) => void;
        onadd: () => void;
        onstart: (id: string) => Promise<void>;
        onstop: (id: string) => Promise<void>;
        onrestart: (id: string) => Promise<void>;
        onremove: (id: string, deleteCache: boolean) => Promise<void>;
    } = $props();

    let confirming = $state<string | null>(null);
    let deleteCache = $state(false);
    let busy = $state(false);
    let error = $state("");

    const current = $derived(accounts.find(a => a.id === selected) ?? accounts[0]);
    const stateOf = (a: AccountView) => states[a.id] ?? a.state;

    async function run(action: () => Promise<void>) {
        busy = true;
        error = "";
        try {
            await action();
        } catch (e) {
            error = String(e);
        } finally {
            busy = false;
        }
    }

    function pick(id: string) {
        error = "";
        confirming = null;
        onselect(id);
        // The list is focus-driven (daisyUI); drop focus to close it.
        (document.activeElement as HTMLElement | null)?.blur();
    }
</script>

<div class="as-bar">
    <div class="dropdown dropdown-start as-drop">
        <div tabindex="0" role="button" class="as-trigger" title={current?.mount_point ?? ""}>
            <span class={dotClass(current ? stateOf(current) : "idle")}></span>
            <span class="as-name">{current?.display_name ?? "—"}</span>
            <Icon class="as-chev" path={mdiChevronDown} />
        </div>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div tabindex="0" class="dropdown-content as-panel">
            <ul class="as-list">
                {#each accounts as a (a.id)}
                    <li>
                        <button class="as-row" class:as-selected={a.id === selected} onclick={() => pick(a.id)}>
                            <span class={dotClass(stateOf(a))}></span>
                            <span class="as-row-text">
                                <span class="as-row-name">{a.display_name}{#if a.is_primary}<em class="as-tag">primary</em>{/if}</span>
                                <span class="as-row-sub">{a.mount_point ?? "not set up"} · {stateLabel(stateOf(a))}</span>
                            </span>
                        </button>
                    </li>
                {/each}
            </ul>

            {#if current}
                <div class="as-actions">
                    <button class="as-act" disabled={busy} onclick={() => run(() => onstart(current.id))} title="Start or reconnect this account">
                        <Icon class="as-act-icon" path={mdiPlay} /> Start
                    </button>
                    <button class="as-act" disabled={busy} onclick={() => run(() => onstop(current.id))} title="Stop this account and unmount its folder">
                        <Icon class="as-act-icon" path={mdiStop} /> Stop
                    </button>
                    <button class="as-act" disabled={busy} onclick={() => run(() => onrestart(current.id))} title="Restart this account's daemon">
                        <Icon class="as-act-icon" path={mdiRestart} /> Restart
                    </button>
                    {#if !current.is_primary}
                        <button class="as-act as-danger" disabled={busy} onclick={() => { confirming = current.id; deleteCache = false; error = ""; }}>
                            <Icon class="as-act-icon" path={mdiDelete} /> Remove
                        </button>
                    {/if}
                </div>
            {/if}

            {#if confirming}
                {@const target = accounts.find(a => a.id === confirming)}
                {#if target}
                    <div class="as-confirm">
                        <p>Remove <strong>{target.display_name}</strong>?</p>
                        <p class="as-note">Its folder is unmounted and its login is deleted. Files on the server are not touched.</p>
                        <label class="as-check">
                            <input type="checkbox" bind:checked={deleteCache} /> Also delete its cached files on this computer
                        </label>
                        <div class="as-confirm-btns">
                            <button class="nc-btn-ghost" onclick={() => { confirming = null; }}>Cancel</button>
                            <button
                                class="nc-btn-primary as-remove"
                                disabled={busy}
                                onclick={() => run(async () => { await onremove(target.id, deleteCache); confirming = null; })}
                            >Remove</button>
                        </div>
                    </div>
                {/if}
            {/if}

            {#if error}
                <p class="as-error">{error}</p>
            {/if}

            <button class="as-add" onclick={onadd}>
                <Icon class="as-act-icon" path={mdiPlus} /> Add account…
            </button>
        </div>
    </div>
</div>

<style>
.as-bar {
    display: flex;
    align-items: center;
    height: 32px;
    flex-shrink: 0;
    padding: 0 10px 0 12px;
    background: var(--nc-surface);
    border-bottom: 1px solid var(--nc-border);
}
.as-drop { min-width: 0; max-width: 100%; }
.as-trigger {
    display: flex;
    align-items: center;
    gap: 7px;
    cursor: pointer;
    font-size: 12px;
    font-weight: 600;
    color: var(--nc-text);
    min-width: 0;
}
.as-trigger:hover { color: var(--nc-accent); }
.as-name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
:global(.as-chev) { width: 12px; height: 12px; flex-shrink: 0; }

.as-panel {
    z-index: 20;
    width: min(360px, 92vw);
    margin-top: 4px;
    padding: 6px;
    background: var(--nc-bg);
    border: 1px solid var(--nc-border);
    border-radius: 10px;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.2);
}
.as-list { list-style: none; margin: 0; padding: 0; max-height: 220px; overflow-y: auto; }
.as-row {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 7px 8px;
    border-radius: 6px;
    background: none;
    border: none;
    text-align: left;
    cursor: pointer;
    color: var(--nc-text);
}
.as-row:hover { background: var(--nc-surface); }
.as-row.as-selected { background: color-mix(in srgb, var(--nc-accent) 10%, transparent); }
.as-row-text { display: flex; flex-direction: column; min-width: 0; }
.as-row-name { font-size: 12.5px; font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.as-row-sub { font-size: 10.5px; color: var(--nc-text-3); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.as-tag { margin-left: 6px; font-size: 9.5px; font-style: normal; font-weight: 500; color: var(--nc-text-3); text-transform: uppercase; letter-spacing: 0.04em; }

.as-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    padding: 6px 2px 2px;
    margin-top: 4px;
    border-top: 1px solid var(--nc-border);
}
.as-act {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 4px 8px;
    font-size: 11.5px;
    color: var(--nc-text-2);
    background: none;
    border: 1px solid var(--nc-border);
    border-radius: 6px;
    cursor: pointer;
}
.as-act:hover:not(:disabled) { color: var(--nc-text); background: var(--nc-surface); }
.as-act:disabled { opacity: 0.5; cursor: default; }
.as-danger:hover:not(:disabled) { color: #fff; background: var(--nc-error); border-color: var(--nc-error); }
:global(.as-act-icon) { width: 14px; height: 14px; }

.as-confirm {
    margin-top: 6px;
    padding: 8px;
    border: 1px solid var(--nc-border);
    border-radius: 8px;
    font-size: 12px;
    color: var(--nc-text);
}
.as-note { font-size: 11px; color: var(--nc-text-2); margin: 3px 0 6px; line-height: 1.4; }
.as-check { display: flex; align-items: center; gap: 6px; font-size: 11.5px; color: var(--nc-text-2); }
.as-confirm-btns { display: flex; justify-content: flex-end; gap: 6px; margin-top: 8px; }
.as-remove { background: var(--nc-error); }
.as-error { font-size: 11.5px; color: var(--nc-error); margin: 6px 4px 0; line-height: 1.4; }

.as-add {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    margin-top: 6px;
    padding: 7px 8px;
    font-size: 12px;
    color: var(--nc-accent);
    background: none;
    border: none;
    border-top: 1px solid var(--nc-border);
    cursor: pointer;
    text-align: left;
}
.as-add:hover { background: var(--nc-surface); }
</style>
