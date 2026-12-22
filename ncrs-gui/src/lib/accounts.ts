// Types and small helpers for the multi-account UI. The backend's contract:
//   commands take an optional `account` id (default "default", the primary);
//   per-account events arrive as { account, payload }; `accounts-changed` carries
//   the whole AccountView[] (see ncrs-gui/src-tauri/src/accounts.rs).

export const PRIMARY = "default";

/** One account, as list_accounts / accounts-changed report it. */
export interface AccountView {
    id: string;
    is_primary: boolean;
    /** `username@host` when known, else the id. */
    display_name: string;
    username: string | null;
    server_url: string | null;
    mount_point: string | null;
    /** A sync-state word: idle, syncing, paused, unmounted, wiped, offline, error:…, degraded:… */
    state: string;
    /** False for the primary before its first sign-in. */
    configured: boolean;
    unit: string;
}

export interface AccountEvent<T> {
    account: string;
    payload: T;
}

/** The nc-dot-* class for a state word (same mapping as the status strip). */
export function dotClass(state: string): string {
    if (state === "offline") return "nc-dot nc-dot-error";
    if (state === "syncing") return "nc-dot nc-dot-syncing";
    if (state === "paused") return "nc-dot nc-dot-paused";
    if (state === "unmounted" || state === "wiped" || state.startsWith("error:")) return "nc-dot nc-dot-error";
    if (state.startsWith("degraded:")) return "nc-dot nc-dot-degraded";
    return "nc-dot nc-dot-idle";
}

/** True for a state that wants the user's eye: offline, stopped, wiped, failing or degraded. */
export function needsAttention(state: string): boolean {
    return state === "offline" || state === "unmounted" || state === "wiped"
        || state.startsWith("error:") || state.startsWith("degraded:");
}

/** A short human label for a state word. */
export function stateLabel(state: string): string {
    switch (state) {
        case "idle": return "Up to date";
        case "syncing": return "Syncing";
        case "paused": return "Paused";
        case "unmounted": return "Stopped";
        case "wiped": return "Wiped by server";
        case "offline": return "Offline";
    }
    if (state.startsWith("error:")) return state.slice(6);
    if (state.startsWith("degraded:")) return "Degraded";
    return state;
}

/** Where an account's avatar is cached: the primary keeps the key it always had. */
export function avatarKey(id: string): string {
    return id === PRIMARY ? "ncrs.avatar" : `ncrs.avatar.${id}`;
}

/** The account to show: the remembered one if it still exists, else the primary. */
export function pickAccount(accounts: AccountView[], remembered: string | null): string {
    if (remembered && accounts.some(a => a.id === remembered)) return remembered;
    return PRIMARY;
}
