//! Accounts: which Nextcloud account a daemon, a CLI or a GUI is about.
//!
//! ncrs runs one daemon process per account (docs/plans/2026-12-21-multi-account.md).
//! The *primary* account is the one that always existed; it keeps every name it
//! ever had (config, socket, systemd unit), so a single-account install is
//! unchanged. A *secondary* account has an id and its names are derived from it.
//!
//! This module is the one place that knows those names. Everything else asks it:
//! `config::config_path()` and `ipc::socket_path()` answer for the process's current
//! account; code that handles several accounts at once (the GUI, the file-manager
//! adapters) uses the `*_for` functions with an explicit [`AccountId`].

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;

use yaml_rust2::YamlLoader;

/// Id of the primary account.
pub const PRIMARY: &str = "default";

/// Environment variable naming the account a process acts for (the `--account` flag wins).
pub const ENV_VAR: &str = "NCRS_ACCOUNT";

/// Longest account id. Ids end up in file names, a socket path (limited to ~100
/// bytes) and a systemd instance name.
const MAX_LEN: usize = 32;

/// A validated account id: `[a-z0-9][a-z0-9_-]{0,31}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(String);

impl AccountId {
    pub fn primary() -> Self {
        AccountId(PRIMARY.to_string())
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let ok_first = s.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let ok_rest = s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if s.is_empty() || s.len() > MAX_LEN || !ok_first || !ok_rest {
            return Err(format!(
                "invalid account id {:?}: use 1-{} characters from a-z, 0-9, '_' and '-', starting with a letter or digit",
                s, MAX_LEN
            ));
        }
        Ok(AccountId(s.to_string()))
    }

    pub fn is_primary(&self) -> bool {
        self.0 == PRIMARY
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for AccountId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        AccountId::parse(s)
    }
}

// ── The process's own account ────────────────────────────────────────────────

static CURRENT: OnceLock<AccountId> = OnceLock::new();

/// Picks the account from the `--account` flag, else `$NCRS_ACCOUNT`, else the
/// primary. Pure, so it can be tested without touching the environment.
pub fn resolve(flag: Option<&str>, env: Option<&str>) -> Result<AccountId, String> {
    match flag.or(env.filter(|e| !e.is_empty())) {
        Some(s) => AccountId::parse(s),
        None => Ok(AccountId::primary()),
    }
}

/// Fixes this process's account for good. Call once, first thing in `main`, before
/// anything asks for a config or socket path. A second call naming a different
/// account is an error rather than a silent switch.
pub fn init(flag: Option<&str>) -> Result<AccountId, String> {
    let id = resolve(flag, std::env::var(ENV_VAR).ok().as_deref())?;
    let set = CURRENT.get_or_init(|| id.clone());
    if *set != id {
        return Err(format!("account already fixed to {} for this process; cannot switch to {}", set, id));
    }
    Ok(id)
}

/// The account this process acts for: what [`init`] fixed, or the primary when
/// nothing did (so tools that never opted in behave exactly as before).
pub fn current() -> AccountId {
    CURRENT.get().cloned().unwrap_or_else(AccountId::primary)
}

// ── Names derived from an id ─────────────────────────────────────────────────

/// `~/.config/ncrs/accounts`: one `<id>.yaml` per secondary account.
pub fn accounts_dir() -> PathBuf {
    crate::config::config_dir().join("accounts")
}

pub(crate) fn config_path_in(config_dir: &Path, id: &AccountId) -> PathBuf {
    if id.is_primary() {
        config_dir.join("config.yaml")
    } else {
        config_dir.join("accounts").join(format!("{}.yaml", id))
    }
}

pub(crate) fn socket_name(id: &AccountId) -> String {
    if id.is_primary() {
        "ncrs.sock".to_string()
    } else {
        format!("ncrs-{}.sock", id)
    }
}

/// The id a socket file name belongs to, if it is one of ours.
pub(crate) fn id_from_socket_name(name: &str) -> Option<AccountId> {
    if name == "ncrs.sock" {
        return Some(AccountId::primary());
    }
    let id = name.strip_prefix("ncrs-")?.strip_suffix(".sock")?;
    // `default` always means the unsuffixed socket; refuse a second spelling of it.
    AccountId::parse(id).ok().filter(|i| !i.is_primary())
}

pub fn config_path_for(id: &AccountId) -> PathBuf {
    config_path_in(&crate::config::config_dir(), id)
}

pub fn socket_path_for(id: &AccountId) -> PathBuf {
    crate::ipc::socket_dir().join(socket_name(id))
}

/// The systemd user unit that runs this account's daemon.
pub fn unit_name(id: &AccountId) -> String {
    if id.is_primary() {
        "ncrs.service".to_string()
    } else {
        format!("ncrs@{}.service", id)
    }
}

// ── Discovering accounts ─────────────────────────────────────────────────────

/// What is known about a configured account without talking to its daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountInfo {
    pub id: AccountId,
    pub config_path: PathBuf,
    pub socket_path: PathBuf,
    pub unit: String,
    pub url: Option<String>,
    pub mount_point: Option<PathBuf>,
}

/// Reads just `url` and `mount_point` from a config file. Deliberately not
/// [`crate::config::configuration_parser`]: listing accounts must work for a config
/// that is half-filled in, and must never touch the keyring or run `auth_command`.
fn read_info(id: AccountId, config_path: PathBuf, socket_path: PathBuf) -> AccountInfo {
    let (mut url, mut mount_point) = (None, None);
    if let Ok(text) = std::fs::read_to_string(&config_path) {
        if let Some(doc) = YamlLoader::load_from_str(&text).ok().and_then(|d| d.into_iter().next()) {
            url = doc["url"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            mount_point = Some(PathBuf::from(doc["mount_point"].as_str().unwrap_or("/media/ncrs_mount")));
        }
    }
    let unit = unit_name(&id);
    AccountInfo { id, config_path, socket_path, unit, url, mount_point }
}

/// Every account that has a config file, primary first, then secondaries by id.
pub fn configured() -> Vec<AccountInfo> {
    configured_in(&crate::config::config_dir(), &crate::ipc::socket_dir())
}

pub(crate) fn configured_in(config_dir: &Path, socket_dir: &Path) -> Vec<AccountInfo> {
    let mut out = Vec::new();
    let primary = AccountId::primary();
    let primary_cfg = config_path_in(config_dir, &primary);
    if primary_cfg.is_file() {
        out.push(read_info(primary.clone(), primary_cfg, socket_dir.join(socket_name(&primary))));
    }
    let mut secondary: Vec<AccountInfo> = std::fs::read_dir(config_dir.join("accounts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let stem = path.file_stem()?.to_str()?;
            if path.extension()? != "yaml" || !path.is_file() {
                return None;
            }
            let id = AccountId::parse(stem).ok().filter(|i| !i.is_primary())?;
            let sock = socket_dir.join(socket_name(&id));
            Some(read_info(id, path, sock))
        })
        .collect();
    secondary.sort_by(|a, b| a.id.cmp(&b.id));
    out.extend(secondary);
    out
}

/// The account whose mount point contains `path` (the deepest one, should mounts nest).
/// Lexical: no filesystem access under the mount, which must never be stat'ed for this.
pub fn resolve_for_path(path: &Path) -> Option<AccountInfo> {
    resolve_in(path, &configured()).cloned()
}

/// Folds `.` and `..` away lexically, without touching the filesystem (a
/// canonicalize would stat through a mount). Mount points and paths are compared
/// in this form, so `/home/u/x/../Nextcloud` and `/home/u/Nextcloud` are the same place.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // `/..` is `/`; only a relative path keeps a leading `..`.
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// [`resolve_for_path`] over a given list, for callers that already hold one (and tests).
pub fn resolve_in<'a>(path: &Path, accounts: &'a [AccountInfo]) -> Option<&'a AccountInfo> {
    accounts
        .iter()
        .filter(|a| a.mount_point.as_deref().is_some_and(|m| !m.as_os_str().is_empty() && path.starts_with(normalize(m))))
        .max_by_key(|a| a.mount_point.as_deref().map(|m| normalize(m).components().count()).unwrap_or(0))
}

// ── Keeping accounts apart ───────────────────────────────────────────────────

/// Refuses a configuration that would make two accounts share state: the same
/// (or a nested) mount point, or the same cache directory (same server URL). Run
/// at daemon start, before anything is created or mounted, so the refused daemon
/// leaves the other account's state untouched.
pub fn ensure_isolated(me: &AccountId, mount_point: &Path, url: &str) -> Result<(), String> {
    ensure_isolated_among(me, mount_point, url, &configured())
}

pub(crate) fn ensure_isolated_among(
    me: &AccountId,
    mount_point: &Path,
    url: &str,
    others: &[AccountInfo],
) -> Result<(), String> {
    let my_key = crate::url_to_dir_name(url);
    let mount_point = normalize(mount_point);
    let mount_point = mount_point.as_path();
    for other in others.iter().filter(|a| a.id != *me) {
        if let Some(m) = other.mount_point.as_deref().filter(|m| !m.as_os_str().is_empty()) {
            let m = normalize(m);
            let m = m.as_path();
            if mount_point.starts_with(m) || m.starts_with(mount_point) {
                return Err(format!(
                    "account '{}' cannot use mount point {}: account '{}' ({}) already uses {}",
                    me,
                    mount_point.display(),
                    other.id,
                    other.config_path.display(),
                    m.display()
                ));
            }
        }
        if let Some(u) = other.url.as_deref() {
            if !url.is_empty() && crate::url_to_dir_name(u) == my_key {
                return Err(format!(
                    "account '{}' cannot use {}: account '{}' ({}) is already configured for the same URL and would share its cache",
                    me,
                    url,
                    other.id,
                    other.config_path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> AccountId {
        AccountId::parse(s).unwrap()
    }

    #[test]
    fn ids_are_validated() {
        for ok in ["default", "work", "a", "work-2", "w_k", "0abc", &"a".repeat(32)] {
            assert!(AccountId::parse(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Work", "-work", "_work", "wo rk", "wo/rk", "wo.rk", "../x", "wörk", &"a".repeat(33)] {
            assert!(AccountId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_default_is_primary() {
        assert!(AccountId::primary().is_primary());
        assert!(id("default").is_primary());
        assert!(!id("work").is_primary());
    }

    #[test]
    fn flag_beats_env_beats_primary() {
        assert_eq!(resolve(Some("a"), Some("b")).unwrap(), id("a"));
        assert_eq!(resolve(None, Some("b")).unwrap(), id("b"));
        assert_eq!(resolve(None, Some("")).unwrap(), AccountId::primary());
        assert_eq!(resolve(None, None).unwrap(), AccountId::primary());
        assert!(resolve(Some("Bad Id"), None).is_err());
        assert!(resolve(None, Some("Bad Id")).is_err());
    }

    #[test]
    fn the_primary_keeps_every_name_it_always_had() {
        let p = AccountId::primary();
        let cfg = Path::new("/home/u/.config/ncrs");
        assert_eq!(config_path_in(cfg, &p), Path::new("/home/u/.config/ncrs/config.yaml"));
        assert_eq!(socket_name(&p), "ncrs.sock");
        assert_eq!(unit_name(&p), "ncrs.service");
    }

    #[test]
    fn a_secondary_derives_its_names_from_its_id() {
        let w = id("work");
        let cfg = Path::new("/home/u/.config/ncrs");
        assert_eq!(config_path_in(cfg, &w), Path::new("/home/u/.config/ncrs/accounts/work.yaml"));
        assert_eq!(socket_name(&w), "ncrs-work.sock");
        assert_eq!(unit_name(&w), "ncrs@work.service");
    }

    #[test]
    fn socket_names_round_trip() {
        for s in ["default", "work", "w-2"] {
            let a = id(s);
            assert_eq!(id_from_socket_name(&socket_name(&a)), Some(a));
        }
        assert_eq!(id_from_socket_name("ncrs-default.sock"), None);
        assert_eq!(id_from_socket_name("ncrs-.sock"), None);
        assert_eq!(id_from_socket_name("other.sock"), None);
        assert_eq!(id_from_socket_name("ncrs-Work.sock"), None);
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn setup() -> (tempfile::TempDir, Vec<AccountInfo>) {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "config.yaml", "url: \"https://a.example/remote.php/dav/files/me/\"\nmount_point: \"/home/u/Nextcloud\"\n");
        write(d.path(), "accounts/work.yaml", "url: \"https://b.example/remote.php/dav/files/me/\"\nmount_point: \"/home/u/Nextcloud-work\"\n");
        write(d.path(), "accounts/Bad Id.yaml", "url: \"x\"\n");
        write(d.path(), "accounts/notes.txt", "x");
        write(d.path(), "accounts/default.yaml", "url: \"x\"\n");
        let list = configured_in(d.path(), Path::new("/run/user/1000"));
        (d, list)
    }

    #[test]
    fn configured_lists_primary_first_and_ignores_strays() {
        let (_d, list) = setup();
        let ids: Vec<_> = list.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["default", "work"]);
        assert_eq!(list[1].socket_path, Path::new("/run/user/1000/ncrs-work.sock"));
        assert_eq!(list[1].mount_point.as_deref(), Some(Path::new("/home/u/Nextcloud-work")));
        assert_eq!(list[1].unit, "ncrs@work.service");
    }

    #[test]
    fn a_missing_primary_config_is_not_listed() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "accounts/work.yaml", "url: \"u\"\n");
        let list = configured_in(d.path(), Path::new("/run"));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id.as_str(), "work");
    }

    #[test]
    fn a_path_resolves_to_the_account_that_mounts_it() {
        let (_d, list) = setup();
        let at = |p: &str| resolve_in(Path::new(p), &list).map(|a| a.id.to_string());
        assert_eq!(at("/home/u/Nextcloud/docs/a.txt").as_deref(), Some("default"));
        assert_eq!(at("/home/u/Nextcloud-work/x").as_deref(), Some("work"));
        // A sibling that merely shares a name prefix is not under the mount.
        assert_eq!(at("/home/u/Nextcloud-other/x"), None);
        assert_eq!(at("/etc/passwd"), None);
    }

    #[test]
    fn the_deepest_mount_wins_when_mounts_nest() {
        let mut list = setup().1;
        list[1].mount_point = Some(PathBuf::from("/home/u/Nextcloud/work"));
        let a = resolve_in(Path::new("/home/u/Nextcloud/work/f"), &list).unwrap();
        assert_eq!(a.id.as_str(), "work");
    }

    #[test]
    fn a_clashing_mount_point_or_cache_is_refused() {
        let (_d, list) = setup();
        let me = id("third");
        let fresh = "https://c.example/remote.php/dav/files/me/";
        assert!(ensure_isolated_among(&me, Path::new("/home/u/Nextcloud-3"), fresh, &list).is_ok());
        let e = ensure_isolated_among(&me, Path::new("/home/u/Nextcloud"), fresh, &list).unwrap_err();
        assert!(e.contains("'default'") && e.contains("already uses"), "{e}");
        // Nested either way round.
        assert!(ensure_isolated_among(&me, Path::new("/home/u/Nextcloud/sub"), fresh, &list).is_err());
        assert!(ensure_isolated_among(&me, Path::new("/home/u"), fresh, &list).is_err());
        let e = ensure_isolated_among(&me, Path::new("/home/u/Nextcloud-3"), "https://b.example/remote.php/dav/files/me/", &list).unwrap_err();
        assert!(e.contains("same URL"), "{e}");
    }

    #[test]
    fn a_clash_is_found_through_dot_dot_and_dot_segments() {
        let (_d, list) = setup();
        let me = id("third");
        let fresh = "https://c.example/remote.php/dav/files/me/";
        for sneaky in ["/home/u/docs/../Nextcloud", "/home/u/./Nextcloud", "/home/u/Nextcloud/sub/.."] {
            assert!(ensure_isolated_among(&me, Path::new(sneaky), fresh, &list).is_err(), "{sneaky}");
        }
        // And the same for a mount point written with `..` in the other account's config.
        let mut list = list;
        list[0].mount_point = Some(PathBuf::from("/home/u/docs/../Nextcloud"));
        assert!(ensure_isolated_among(&me, Path::new("/home/u/Nextcloud/x"), fresh, &list).is_err());
        assert_eq!(resolve_in(Path::new("/home/u/Nextcloud/f"), &list).map(|a| a.id.as_str()), Some("default"));
    }

    #[test]
    fn normalize_folds_dots_without_leaving_the_root() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/..")), Path::new("/"));
        assert_eq!(normalize(Path::new("a/../../b")), Path::new("../b"));
    }

    #[test]
    fn an_account_does_not_clash_with_itself() {
        let (_d, list) = setup();
        let me = id("work");
        let b = list[1].url.clone().unwrap();
        assert!(ensure_isolated_among(&me, Path::new("/home/u/Nextcloud-work"), &b, &list).is_ok());
    }
}
