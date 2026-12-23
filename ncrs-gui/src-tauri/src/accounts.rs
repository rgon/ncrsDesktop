//! The GUI's view of several Nextcloud accounts.
//!
//! ncrs runs one daemon per account (docs/plans/2026-12-21-multi-account.md) and this
//! process is a peer IPC client of all of them. Everything here is about *which
//! account*: the registry of per-account state, the names derived from an id, the
//! config files the GUI writes for an account, and the pure rules (display names,
//! free mount points, which paths removal may touch) that are unit-tested without a
//! daemon.
//!
//! The GUI serves several accounts in one process, so nothing in this file relies on
//! `ncrs_core::account::current()`: every path comes from the explicit `*_for(&id)`
//! functions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ncrs_core::account::{self, AccountId};
use ncrs_core::config::ConfigSettings;
use ncrs_core::mutation_journal::{self, SharedJournal};
use ncrs_core::notifications::NcNotification;
use ncrs_core::{ErrorLog, MountOptions, SyncState, TransferMap};

// ── Per-account state ────────────────────────────────────────────────────────

/// Everything the GUI mirrors about one account's daemon.
pub struct AccountState {
    pub id: AccountId,
    pub sync_state: Mutex<SyncState>,
    pub mount_options: Mutex<Option<MountOptions>>,
    pub notifications: Mutex<Vec<NcNotification>>,
    pub error_log: ErrorLog,
    pub transfer_map: TransferMap,
    pub journal: SharedJournal,
    pub paused: Arc<AtomicBool>,
    /// True when the daemon we're mirroring belongs to somebody else (found
    /// already running at attach time, or started as the account's systemd unit)
    /// rather than one we spawned as our own child, so quit/remount must leave its
    /// mount and process alone instead of tearing it down.
    pub attached: AtomicBool,
    /// Set when the GUI detects a server auth failure (e.g. 401 from notifications API).
    /// Survives attach loop state overwrites; cleared on successful auth.
    pub auth_error: Mutex<Option<String>>,
    /// Bumped on every (re)start, stop and removal. The attach loops of an earlier
    /// start see a different value and end, so a restart never leaves a second
    /// subscription (or notification poller) running for the same account.
    pub generation: AtomicU64,
    /// Set once the account has been removed from the registry: its loops must end.
    pub removed: AtomicBool,
    /// True while `start_ncfs_daemon` runs for this account, so two triggers (the
    /// tray, a button) do not start two daemons.
    pub starting: AtomicBool,
    /// Set by a user action that starts the daemon, until the start takes it: a
    /// failure is then notified, and an old systemd start limit is reset.
    pub user_start: AtomicBool,
    /// The last start failed: the error stays on screen instead of turning into
    /// Unmounted, and the tray keeps offering Remount.
    pub start_failed: AtomicBool,
}

impl AccountState {
    pub fn new(id: AccountId) -> Self {
        // The GUI only mirrors the daemon's journal, but the type wants a directory.
        // The primary keeps its historical name; a secondary gets its own so two
        // accounts never share a journal file.
        let name = if id.is_primary() {
            "ncrs_default_journal".to_string()
        } else {
            format!("ncrs_default_journal_{}", id)
        };
        let tmp_dir = std::env::temp_dir().join(name);
        let _ = std::fs::create_dir_all(&tmp_dir);
        AccountState {
            id,
            sync_state: Mutex::new(SyncState::Idle),
            mount_options: Mutex::new(None),
            notifications: Mutex::new(Vec::new()),
            error_log: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            transfer_map: Arc::new(Mutex::new(std::collections::HashMap::new())),
            journal: Arc::new(Mutex::new(mutation_journal::MutationJournal::load_or_create(&tmp_dir))),
            paused: Arc::new(AtomicBool::new(false)),
            attached: AtomicBool::new(false),
            auth_error: Mutex::new(None),
            generation: AtomicU64::new(0),
            removed: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            user_start: AtomicBool::new(false),
            start_failed: AtomicBool::new(false),
        }
    }

    pub fn socket(&self) -> PathBuf {
        account::socket_path_for(&self.id)
    }

    pub fn unit(&self) -> String {
        account::unit_name(&self.id)
    }

    pub fn current_state(&self) -> SyncState {
        self.sync_state.lock().unwrap().clone()
    }

    /// Whether the loop started at `generation` should keep running.
    pub fn is_current(&self, generation: u64) -> bool {
        !self.removed.load(Ordering::SeqCst) && self.generation.load(Ordering::SeqCst) == generation
    }

    /// Starts a new generation, ending every loop of the previous one.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// `username@host` once the config is loaded, else the id.
    pub fn display_name(&self) -> String {
        let opts = self.mount_options.lock().unwrap();
        match opts.as_ref() {
            Some(o) => display_name(&self.id, o.username.as_deref(), Some(&o.url)),
            None => self.id.to_string(),
        }
    }
}

// ── Registry ─────────────────────────────────────────────────────────────────

/// Which accounts the GUI knows, each with its own state. The primary is always
/// present (a fresh install has none configured yet, and signs in as the primary);
/// a secondary exists while it has a config file.
pub struct Registry {
    accounts: Mutex<BTreeMap<String, Arc<AccountState>>>,
    /// Cancels the login flow poll in progress. One at a time: the UI shows one
    /// sign-in form, and starting another supersedes the first.
    pub login_flow_cancel: Arc<AtomicBool>,
    pub tray_id: Mutex<Option<tauri::tray::TrayIconId>>,
}

/// What [`Registry::sync`] changed.
#[derive(Default)]
pub struct Reconciled {
    pub added: Vec<Arc<AccountState>>,
    pub removed: Vec<Arc<AccountState>>,
}

impl Reconciled {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Which ids to add and which to drop so the registry matches `configured`.
/// The primary is never dropped.
pub fn reconcile(existing: &[String], configured: &[AccountId]) -> (Vec<AccountId>, Vec<String>) {
    let add = configured.iter().filter(|c| !existing.iter().any(|e| e == c.as_str())).cloned().collect();
    let drop = existing
        .iter()
        .filter(|e| e.as_str() != account::PRIMARY && !configured.iter().any(|c| c.as_str() == e.as_str()))
        .cloned()
        .collect();
    (add, drop)
}

/// Parses the `account` argument every command takes. Absent or empty means the
/// primary, so a frontend (or script) that predates accounts keeps working.
pub fn account_arg(account: Option<&str>) -> Result<AccountId, String> {
    match account.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(AccountId::primary()),
        Some(s) => AccountId::parse(s),
    }
}

impl Registry {
    pub fn new() -> Self {
        let mut map = BTreeMap::new();
        let primary = AccountId::primary();
        map.insert(primary.to_string(), Arc::new(AccountState::new(primary)));
        Registry {
            accounts: Mutex::new(map),
            login_flow_cancel: Arc::new(AtomicBool::new(false)),
            tray_id: Mutex::new(None),
        }
    }

    /// The state of `account` (default: the primary). An id the registry does not
    /// know is an error rather than a silent fall back to the primary: acting on the
    /// wrong account is the one mistake this layer must not make.
    pub fn resolve(&self, account: Option<&str>) -> Result<Arc<AccountState>, String> {
        let id = account_arg(account)?;
        self.get(id.as_str()).ok_or_else(|| format!("unknown account '{}'", id))
    }

    pub fn get(&self, id: &str) -> Option<Arc<AccountState>> {
        self.accounts.lock().unwrap().get(id).cloned()
    }

    /// Every account, primary first, then secondaries by id.
    pub fn all(&self) -> Vec<Arc<AccountState>> {
        let map = self.accounts.lock().unwrap();
        let mut out: Vec<Arc<AccountState>> = Vec::with_capacity(map.len());
        if let Some(p) = map.get(account::PRIMARY) {
            out.push(p.clone());
        }
        out.extend(map.iter().filter(|(k, _)| k.as_str() != account::PRIMARY).map(|(_, v)| v.clone()));
        out
    }

    /// The state for `id`, creating it when a new account has just been configured.
    pub fn ensure(&self, id: &AccountId) -> Arc<AccountState> {
        self.accounts
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(AccountState::new(id.clone())))
            .clone()
    }

    /// Brings the registry in line with the accounts that have a config file.
    pub fn sync(&self, configured: &[AccountId]) -> Reconciled {
        let mut map = self.accounts.lock().unwrap();
        let existing: Vec<String> = map.keys().cloned().collect();
        let (add, drop) = reconcile(&existing, configured);
        let mut out = Reconciled::default();
        for id in add {
            let st = Arc::new(AccountState::new(id.clone()));
            map.insert(id.to_string(), st.clone());
            out.added.push(st);
        }
        for id in drop {
            if let Some(st) = map.remove(&id) {
                st.removed.store(true, Ordering::SeqCst);
                out.removed.push(st);
            }
        }
        out
    }

    /// Forgets a secondary account (its config is gone or being deleted).
    pub fn remove(&self, id: &AccountId) -> Option<Arc<AccountState>> {
        if id.is_primary() {
            return None;
        }
        let st = self.accounts.lock().unwrap().remove(id.as_str())?;
        st.removed.store(true, Ordering::SeqCst);
        Some(st)
    }
}

// ── What the frontend sees ───────────────────────────────────────────────────

/// One account in `list_accounts` and the `accounts-changed` event.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct AccountView {
    pub id: String,
    pub is_primary: bool,
    /// `username@host` when known, else the id.
    pub display_name: String,
    pub username: Option<String>,
    pub server_url: Option<String>,
    pub mount_point: Option<String>,
    /// The sync state word (`idle`, `syncing`, `error:…`, …), as `sync-state-changed` sends it.
    pub state: String,
    /// False for the primary before its first sign-in.
    pub configured: bool,
    pub unit: String,
}

pub fn account_view(st: &AccountState, info: Option<&account::AccountInfo>) -> AccountView {
    let username = st
        .mount_options
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|o| o.username.clone())
        .filter(|u| !u.is_empty())
        .or_else(|| info.and_then(|i| config_scalar_from_file(&i.config_path, "username")));
    let url = info.and_then(|i| i.url.clone());
    AccountView {
        id: st.id.to_string(),
        is_primary: st.id.is_primary(),
        display_name: display_name(&st.id, username.as_deref(), url.as_deref()),
        username,
        server_url: url,
        mount_point: info.and_then(|i| i.mount_point.as_ref()).map(|p| p.to_string_lossy().into_owned()),
        state: st.current_state().to_string(),
        configured: info.is_some(),
        unit: st.unit(),
    }
}

/// `username@host` when both are known, otherwise the account id.
pub fn display_name(id: &AccountId, username: Option<&str>, url: Option<&str>) -> String {
    let host = url.and_then(host_of);
    match (username.filter(|u| !u.is_empty()), host) {
        (Some(u), Some(h)) => format!("{}@{}", u, h),
        _ => id.to_string(),
    }
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split('/').next()?;
    let host = host.rsplit('@').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

// ── Reading and writing an account's config file ─────────────────────────────

/// The value of a top-level `key: value` line (quoted or bare), without a YAML
/// parser: the GUI only needs a handful of scalars the daemon itself wrote.
pub fn config_scalar(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{}:", key);
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(prefix.as_str())?.trim();
        if rest.is_empty() {
            return None;
        }
        let val = if rest.starts_with('"') {
            serde_json::from_str::<String>(rest).unwrap_or_else(|_| rest.trim_matches('"').to_string())
        } else {
            rest.split(" #").next().unwrap_or(rest).trim().trim_matches('\'').to_string()
        };
        (!val.is_empty()).then_some(val)
    })
}

fn config_scalar_from_file(path: &Path, key: &str) -> Option<String> {
    config_scalar(&std::fs::read_to_string(path).ok()?, key)
}

/// Loads an account's config like `ncrs_core::config::load_config`, but for an explicit
/// file, and without its side effect of creating a default config when none exists
/// (the GUI lists accounts; it must not invent one).
pub fn load_config_at(path: &Path) -> Result<MountOptions, String> {
    if !path.is_file() {
        return Err(format!("no config at {}", path.display()));
    }
    ncrs_core::config::secure_config_permissions(path);
    let yaml = std::fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {}", path.display(), e))?;
    let mut opts = ncrs_core::configuration_parser(&yaml)?;
    opts.config_path = Some(path.to_path_buf());
    if opts.url.is_empty() {
        return Err(format!("Config at {} is incomplete (url is empty). Please fill it in.", path.display()));
    }
    let has_file_creds = opts.password.as_deref().is_some_and(|p| !p.is_empty())
        || opts.bearer_token.as_deref().is_some_and(|t| !t.is_empty())
        || opts.auth_command.is_some();
    if !has_file_creds {
        if let Some(user) = opts.username.clone() {
            if let Some(pw) = ncrs_core::config::load_password_from_keyring(&user, &opts.url) {
                opts.password = Some(pw);
            }
        }
    }
    Ok(opts)
}

pub fn load_config_for(id: &AccountId) -> Result<MountOptions, String> {
    load_config_at(&account::config_path_for(id))
}

/// `ConfigSettings` as `(config key, rendered value)` pairs. Derived from the struct's
/// own serialisation (its field names are the config keys), so a setting added to core
/// is carried along without this file changing.
pub fn settings_pairs(settings: &ConfigSettings) -> Vec<(String, String)> {
    let serde_json::Value::Object(map) = serde_json::to_value(settings).unwrap_or_default() else {
        return Vec::new();
    };
    map.into_iter()
        .map(|(k, v)| {
            let rendered = match v {
                serde_json::Value::String(s) => format!("{:?}", s),
                other => other.to_string(),
            };
            (k, rendered)
        })
        .collect()
}

/// Sets each `key: value` in an existing config text: replaces the key's line, or
/// appends it. Comments, credentials and keys we do not know stay as they are, which
/// is what the core rewriter promises too (this is its per-account stand-in, because
/// `config::rewrite_config_settings` only writes the process's current account).
pub fn apply_settings(existing: &str, pairs: &[(String, String)]) -> String {
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (key, value) in pairs {
        let prefix = format!("{}:", key);
        let new_line = format!("{}: {}", key, value);
        match lines.iter().position(|l| l.starts_with(prefix.as_str())) {
            Some(i) => lines[i] = new_line,
            None => lines.push(new_line),
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Writes new settings into an account's config file (0600, via `write_private`).
pub fn save_settings_at(path: &Path, settings: &ConfigSettings) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let text = apply_settings(&existing, &settings_pairs(settings));
    write_account_config(path, &text)
}

/// The config a fresh login produces: no password (it is in the keyring).
pub fn login_config_text(webdav_url: &str, login_name: &str, mount_point: &str) -> String {
    format!(
        "# ncRS Desktop configuration\n\
         url: {:?}\n\
         username: {:?}\n\
         mount_point: {:?}\n\
         user: {:?}\n",
        webdav_url, login_name, mount_point, login_name,
    )
}

/// Creates the config directory and writes the file owner-only. Always through
/// `config::write_private`: a plain `fs::write` would leave it world-readable.
pub fn write_account_config(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create config dir: {}", e))?;
    }
    ncrs_core::config::write_private(path, text.as_bytes()).map_err(|e| format!("write config: {}", e))
}

// ── Mount points ─────────────────────────────────────────────────────────────

/// `~/Nextcloud-<id>`, or `-2`, `-3`, … when that is taken by an existing path or by
/// another account's mount point. The primary suggests plain `~/Nextcloud`.
pub fn suggest_mount_point(
    id: &AccountId,
    home: &Path,
    taken: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let base = if id.is_primary() { "Nextcloud".to_string() } else { format!("Nextcloud-{}", id) };
    let free = |p: &Path| !exists(p) && !taken.iter().any(|t| p.starts_with(t) || t.starts_with(p));
    let first = home.join(&base);
    if free(&first) {
        return first;
    }
    (2..)
        .map(|n| home.join(format!("{}-{}", base, n)))
        .find(|p| free(p))
        .expect("an unbounded range always yields a free name")
}

// ── Removing an account ──────────────────────────────────────────────────────

/// The config file removing `id` deletes, refusing anything that is not exactly a
/// secondary account's own file: removing must never be able to reach the primary's
/// config or another account's.
pub fn removable_config_path(id: &AccountId) -> Result<PathBuf, String> {
    removable_config_path_in(&account::accounts_dir(), id, &account::config_path_for(id))
}

pub(crate) fn removable_config_path_in(accounts_dir: &Path, id: &AccountId, path: &Path) -> Result<PathBuf, String> {
    if id.is_primary() {
        return Err("the primary account cannot be removed here".into());
    }
    let expected = accounts_dir.join(format!("{}.yaml", id));
    if path != expected {
        return Err(format!("refusing to delete {}: not the config of account '{}'", path.display(), id));
    }
    Ok(expected)
}

/// The cache directory the daemon keeps for a server URL: `<cache>/ncrs/<url key>`.
/// ncrs_core does not export its own (`ncrs_cache_dir` is private), so the scheme is
/// repeated here; proposed core change: make it `pub`.
pub fn cache_dir_for_url(cache_root: &Path, url: &str) -> Option<PathBuf> {
    let key = ncrs_core::url_to_dir_name(url);
    // An empty or all-dots key would make this the cache root itself (or its parent).
    if key.trim_matches('.').is_empty() {
        return None;
    }
    Some(cache_root.join("ncrs").join(key))
}

// ── Daemon naming ────────────────────────────────────────────────────────────

/// Extra arguments the daemon binary needs to run as `id`: none for the primary
/// (it keeps its bare invocation), `--account <id>` for a secondary.
pub fn daemon_args(id: &AccountId) -> Vec<String> {
    if id.is_primary() {
        Vec::new()
    } else {
        vec!["--account".to_string(), id.to_string()]
    }
}

/// Name for the transient systemd scope the fallback spawn uses.
pub fn scope_unit_name(id: &AccountId) -> String {
    if id.is_primary() {
        "ncrs".to_string()
    } else {
        format!("ncrs-{}", id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_name_with_quotes_cannot_break_or_extend_the_config() {
        let nasty = "bob\"\npassword: \"x";
        let text = login_config_text("https://c.example/remote.php/dav/files/bob/", nasty, "/home/u/Nextcloud-w");
        let opts = ncrs_core::configuration_parser(&text).expect("still a valid config");
        assert_eq!(opts.username.as_deref(), Some(nasty));
        assert_eq!(opts.log_user, nasty);
        assert!(opts.password.is_none(), "no key may be injected through a name");
    }
    use std::sync::atomic::AtomicUsize;

    fn id(s: &str) -> AccountId {
        AccountId::parse(s).unwrap()
    }

    fn tmp() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!("ncrs-gui-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_missing_account_argument_means_the_primary() {
        assert_eq!(account_arg(None).unwrap(), AccountId::primary());
        assert_eq!(account_arg(Some("")).unwrap(), AccountId::primary());
        assert_eq!(account_arg(Some("  ")).unwrap(), AccountId::primary());
        assert_eq!(account_arg(Some("work")).unwrap(), id("work"));
        assert!(account_arg(Some("Bad Id")).is_err());
        assert!(account_arg(Some("../x")).is_err());
    }

    #[test]
    fn commands_are_routed_to_the_account_they_name() {
        let reg = Registry::new();
        let work = reg.ensure(&id("work"));
        reg.ensure(&id("home"));
        assert_eq!(reg.resolve(None).unwrap().id, AccountId::primary());
        assert_eq!(reg.resolve(Some("default")).unwrap().id, AccountId::primary());
        let r = reg.resolve(Some("work")).unwrap();
        assert!(Arc::ptr_eq(&r, &work));
        // Never a silent fall back to the primary for an unknown account.
        assert!(reg.resolve(Some("nope")).err().unwrap().contains("unknown account"));
        assert!(reg.resolve(Some("Bad Id")).is_err());
    }

    #[test]
    fn accounts_keep_separate_state() {
        let reg = Registry::new();
        let work = reg.ensure(&id("work"));
        *work.sync_state.lock().unwrap() = SyncState::Syncing;
        assert_eq!(reg.resolve(None).unwrap().current_state(), SyncState::Idle);
        assert_eq!(reg.resolve(Some("work")).unwrap().current_state(), SyncState::Syncing);
    }

    #[test]
    fn the_primary_is_first_then_secondaries_by_id() {
        let reg = Registry::new();
        reg.ensure(&id("zed"));
        reg.ensure(&id("alpha"));
        let ids: Vec<String> = reg.all().iter().map(|a| a.id.to_string()).collect();
        assert_eq!(ids, ["default", "alpha", "zed"]);
    }

    #[test]
    fn reconcile_adds_new_accounts_and_drops_vanished_ones_but_never_the_primary() {
        let existing = vec!["default".to_string(), "old".to_string(), "kept".to_string()];
        let configured = vec![id("kept"), id("new")];
        let (add, drop) = reconcile(&existing, &configured);
        assert_eq!(add, vec![id("new")]);
        assert_eq!(drop, vec!["old".to_string()]);
        // The primary has no config yet on a fresh install, yet stays.
        let (_, drop) = reconcile(&["default".to_string()], &[]);
        assert!(drop.is_empty());
    }

    #[test]
    fn sync_creates_and_retires_state_and_marks_the_dropped_removed() {
        let reg = Registry::new();
        let old = reg.ensure(&id("old"));
        let r = reg.sync(&[id("fresh")]);
        assert_eq!(r.added.len(), 1);
        assert_eq!(r.added[0].id, id("fresh"));
        assert_eq!(r.removed.len(), 1);
        assert!(old.removed.load(Ordering::SeqCst));
        assert!(reg.get("old").is_none());
        assert!(reg.get("default").is_some());
        assert!(reg.sync(&[id("fresh")]).is_empty());
    }

    #[test]
    fn the_primary_cannot_be_dropped_from_the_registry() {
        let reg = Registry::new();
        assert!(reg.remove(&AccountId::primary()).is_none());
        assert!(reg.get("default").is_some());
        reg.ensure(&id("x"));
        assert!(reg.remove(&id("x")).is_some());
        assert!(reg.get("x").is_none());
    }

    #[test]
    fn a_new_generation_retires_the_old_loops() {
        let st = AccountState::new(id("gen"));
        let g1 = st.next_generation();
        assert!(st.is_current(g1));
        let g2 = st.next_generation();
        assert!(!st.is_current(g1));
        assert!(st.is_current(g2));
        st.removed.store(true, Ordering::SeqCst);
        assert!(!st.is_current(g2));
    }

    #[test]
    fn display_names_prefer_user_at_host() {
        let w = id("work");
        assert_eq!(display_name(&w, Some("anna"), Some("https://cloud.acme.example/remote.php/dav/files/anna/")), "anna@cloud.acme.example");
        assert_eq!(display_name(&w, Some("anna"), Some("https://cloud.acme.example:8443/x")), "anna@cloud.acme.example:8443");
        assert_eq!(display_name(&w, None, Some("https://c.example/")), "work");
        assert_eq!(display_name(&w, Some(""), Some("https://c.example/")), "work");
        assert_eq!(display_name(&w, Some("anna"), None), "work");
    }

    #[test]
    fn config_scalars_are_read_quoted_or_bare() {
        let text = "# c\nurl: \"https://a.example/dav/\"\nusername: \"me\"\nmount_point: \"/home/u/N c\"\nuser: bob  # why\nempty:\n";
        assert_eq!(config_scalar(text, "url").as_deref(), Some("https://a.example/dav/"));
        assert_eq!(config_scalar(text, "username").as_deref(), Some("me"));
        assert_eq!(config_scalar(text, "mount_point").as_deref(), Some("/home/u/N c"));
        assert_eq!(config_scalar(text, "user").as_deref(), Some("bob"));
        assert_eq!(config_scalar(text, "empty"), None);
        assert_eq!(config_scalar(text, "missing"), None);
        // A key is not matched as the tail of a longer one.
        assert_eq!(config_scalar("xurl: \"no\"\n", "url"), None);
    }

    #[test]
    fn settings_edit_keeps_credentials_comments_and_other_keys() {
        let existing = "# ncRS\nurl: \"https://a/\"\nusername: \"me\"\npassword: \"s3cret\"\nmount_point: \"/old\"\n# note\nhttp3: true\nsomething_new: 1\n";
        let mut s = ConfigSettings::default();
        s.mount_point = "/new/place".into();
        s.http3 = false;
        let out = apply_settings(existing, &settings_pairs(&s));
        assert!(out.contains("password: \"s3cret\"\n"));
        assert!(out.contains("url: \"https://a/\"\n"));
        assert!(out.contains("# note\n"));
        assert!(out.contains("something_new: 1\n"));
        assert!(out.contains("mount_point: \"/new/place\"\n"));
        assert!(out.contains("http3: false\n"));
        assert!(!out.contains("/old"));
        assert_eq!(out.matches("mount_point:").count(), 1);
        assert_eq!(out.matches("http3:").count(), 1);
        // Idempotent.
        assert_eq!(apply_settings(&out, &settings_pairs(&s)), out);
    }

    #[test]
    fn every_setting_has_a_config_key() {
        let keys: Vec<String> = settings_pairs(&ConfigSettings::default()).into_iter().map(|(k, _)| k).collect();
        for k in ["mount_point", "http3", "fuse_passthrough", "stream_uploads", "honor_server_locks", "app_lock_files", "walker_listings_per_sec"] {
            assert!(keys.iter().any(|x| x == k), "{k} missing from {keys:?}");
        }
        // And the rendered text parses back into the same settings.
        let s = ConfigSettings::default();
        let out = apply_settings("url: \"https://a.example/remote.php/dav/files/me/\"\nusername: \"me\"\n", &settings_pairs(&s));
        let opts = ncrs_core::configuration_parser(&out).unwrap();
        assert_eq!(ncrs_core::config::config_settings_from_opts(&opts).mount_point, s.mount_point);
        assert_eq!(ncrs_core::config::config_settings_from_opts(&opts).walker_listings_per_sec, s.walker_listings_per_sec);
    }

    #[cfg(unix)]
    #[test]
    fn an_account_config_is_written_owner_only_and_loads() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let path = d.join("accounts").join("work.yaml");
        // A password line keeps the loader off the keyring (no secret service in CI).
        let text = login_config_text("https://c.example/remote.php/dav/files/me/", "me", "/home/u/Nextcloud-work");
        write_account_config(&path, &format!("{text}password: \"pw\"\n")).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let opts = load_config_at(&path).unwrap();
        assert_eq!(opts.mount_point, PathBuf::from("/home/u/Nextcloud-work"));
        assert_eq!(opts.config_path.as_deref(), Some(path.as_path()));
        // Settings saved into it stay owner-only and leave the login fields.
        let mut s = ncrs_core::config::config_settings_from_opts(&opts);
        s.http3 = false;
        save_settings_at(&path, &s).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let again = load_config_at(&path).unwrap();
        assert!(!again.http3);
        assert_eq!(again.username.as_deref(), Some("me"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn loading_a_missing_config_creates_nothing() {
        let d = tmp();
        let path = d.join("accounts").join("ghost.yaml");
        assert!(load_config_at(&path).is_err());
        assert!(!path.exists());
        assert!(!d.join("accounts").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn suggested_mount_points_avoid_existing_paths_and_other_accounts() {
        let home = Path::new("/home/u");
        let none = |_: &Path| false;
        assert_eq!(suggest_mount_point(&AccountId::primary(), home, &[], none), Path::new("/home/u/Nextcloud"));
        assert_eq!(suggest_mount_point(&id("work"), home, &[], none), Path::new("/home/u/Nextcloud-work"));
        // Taken by another account's mount.
        let taken = vec![PathBuf::from("/home/u/Nextcloud-work")];
        assert_eq!(suggest_mount_point(&id("work"), home, &taken, none), Path::new("/home/u/Nextcloud-work-2"));
        // Taken on disk (another sync client's folder).
        let exists = |p: &Path| p == Path::new("/home/u/Nextcloud-work") || p == Path::new("/home/u/Nextcloud-work-2");
        assert_eq!(suggest_mount_point(&id("work"), home, &[], exists), Path::new("/home/u/Nextcloud-work-3"));
        // A mount nested under a candidate counts as taken too.
        let nested = vec![PathBuf::from("/home/u/Nextcloud-work/sub")];
        assert_eq!(suggest_mount_point(&id("work"), home, &nested, none), Path::new("/home/u/Nextcloud-work-2"));
    }

    #[test]
    fn removal_can_only_reach_a_secondarys_own_config() {
        let dir = Path::new("/home/u/.config/ncrs/accounts");
        let ok = Path::new("/home/u/.config/ncrs/accounts/work.yaml");
        assert_eq!(removable_config_path_in(dir, &id("work"), ok).unwrap(), ok);
        assert!(removable_config_path_in(dir, &AccountId::primary(), Path::new("/home/u/.config/ncrs/config.yaml")).is_err());
        // Another account's file, or anything outside the accounts directory.
        assert!(removable_config_path_in(dir, &id("work"), Path::new("/home/u/.config/ncrs/accounts/home.yaml")).is_err());
        assert!(removable_config_path_in(dir, &id("work"), Path::new("/home/u/.config/ncrs/config.yaml")).is_err());
        assert!(removable_config_path_in(dir, &id("work"), Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn the_cache_dir_follows_core_scheme_and_never_the_root() {
        let root = Path::new("/home/u/.cache");
        assert_eq!(
            cache_dir_for_url(root, "https://c.example/remote.php/dav/files/me/").unwrap(),
            Path::new("/home/u/.cache/ncrs/https___c.example_remote.php_dav_files_me_")
        );
        assert_eq!(cache_dir_for_url(root, ""), None);
        assert_eq!(cache_dir_for_url(root, ".."), None);
    }

    #[test]
    fn daemon_invocation_per_account() {
        assert!(daemon_args(&AccountId::primary()).is_empty());
        assert_eq!(daemon_args(&id("work")), ["--account", "work"]);
        assert_eq!(scope_unit_name(&AccountId::primary()), "ncrs");
        assert_eq!(scope_unit_name(&id("work")), "ncrs-work");
    }

    #[test]
    fn view_of_an_unconfigured_primary() {
        let st = AccountState::new(AccountId::primary());
        let v = account_view(&st, None);
        assert_eq!(v.id, "default");
        assert!(v.is_primary && !v.configured);
        assert_eq!(v.display_name, "default");
        assert_eq!(v.state, "idle");
        assert_eq!(v.unit, "ncrs.service");
    }
}
