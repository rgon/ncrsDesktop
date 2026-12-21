//! Account selection shared by the command-line tools (`ncrs-ctl`, `ncrs-open`,
//! `probe_preview`). Included into each of them with `#[path]`; this directory has
//! no `main.rs`, so cargo does not build it as a binary of its own.
//!
//! Rules (docs/plans/2026-12-21-multi-account.md):
//! - `--account <id>` / `-a <id>` (or `$NCRS_ACCOUNT`) names the account and always wins.
//! - Without it, a command that takes a file path goes to the account whose mount
//!   point contains the path. The match is lexical: nothing under a mount is ever
//!   stat'ed or listed to decide it.
//! - A path under no configured mount, and a command with no path, act for the
//!   primary account, exactly as before accounts existed.

#![allow(dead_code)]

use ncrs_core::account::{self, AccountId, AccountInfo};
use std::path::{Component, Path, PathBuf};

/// The account the user asked for: the flag, else `$NCRS_ACCOUNT`. `None` means they
/// did not name one (so a path may pick it). Pure, so tests need no environment.
pub fn explicit_account(flag: Option<&str>, env: Option<&str>) -> Result<Option<AccountId>, String> {
    match flag.or(env.filter(|e| !e.is_empty())) {
        Some(s) => AccountId::parse(s).map(Some),
        None => Ok(None),
    }
}

/// [`explicit_account`] reading the real environment.
pub fn explicit_account_from_env(flag: Option<&str>) -> Result<Option<AccountId>, String> {
    explicit_account(flag, std::env::var(account::ENV_VAR).ok().as_deref())
}

/// Absolute form of a user-supplied path, without resolving symlinks (a
/// canonicalize would stat through the mount and could trigger work there).
pub fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Folds `.` and `..` away lexically. Used only to decide which account a path
/// belongs to, so that `/mnt/other/../nc/x` is not mistaken for another mount.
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

/// The configured account whose mount point contains `path`; the deepest mount
/// wins when mounts nest. Same rule as `account::resolve_for_path`, over a given
/// list so it can be tested.
pub fn resolve_in<'a>(path: &Path, accounts: &'a [AccountInfo]) -> Option<&'a AccountInfo> {
    accounts
        .iter()
        .filter(|a| a.mount_point.as_deref().is_some_and(|m| !m.as_os_str().is_empty() && path.starts_with(m)))
        .max_by_key(|a| a.mount_point.as_deref().map(|m| m.components().count()).unwrap_or(0))
}

/// Which account's daemon to talk to, and where its socket is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub id: AccountId,
    pub socket: PathBuf,
}

/// The route for a named account.
pub fn route_for_id(id: &AccountId, accounts: &[AccountInfo]) -> Route {
    let socket = accounts
        .iter()
        .find(|a| a.id == *id)
        .map(|a| a.socket_path.clone())
        .unwrap_or_else(|| account::socket_path_for(id));
    Route { id: id.clone(), socket }
}

/// Route for a command about `path`: an explicit account wins; else the account
/// mounting the path; else the primary.
pub fn route_path(explicit: Option<&AccountId>, path: &Path, accounts: &[AccountInfo]) -> Route {
    if let Some(id) = explicit {
        return route_for_id(id, accounts);
    }
    match resolve_in(&normalize(&absolute(path)), accounts) {
        Some(a) => Route { id: a.id.clone(), socket: a.socket_path.clone() },
        None => route_for_id(&AccountId::primary(), accounts),
    }
}

/// Refuses to act for a secondary account that has no config file. Without this a
/// mistyped id would make `config::load_config` create a default config for it.
pub fn require_configured(id: &AccountId) -> Result<(), String> {
    let path = account::config_path_for(id);
    if id.is_primary() || path.is_file() {
        Ok(())
    } else {
        Err(format!("no account '{}' (expected its config at {})", id, path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> AccountId {
        AccountId::parse(s).unwrap()
    }

    fn info(a: &str, mount: &str) -> AccountInfo {
        let aid = id(a);
        AccountInfo {
            config_path: PathBuf::from(format!("/cfg/{a}.yaml")),
            socket_path: PathBuf::from(if aid.is_primary() { "/run/ncrs.sock".into() } else { format!("/run/ncrs-{a}.sock") }),
            unit: account::unit_name(&aid),
            url: Some(format!("https://{a}.example/remote.php/dav/files/me/")),
            mount_point: Some(PathBuf::from(mount)),
            id: aid,
        }
    }

    fn two() -> Vec<AccountInfo> {
        vec![info("default", "/home/u/Nextcloud"), info("work", "/home/u/Nextcloud-work")]
    }

    #[test]
    fn explicit_account_prefers_the_flag_then_the_env_and_may_be_absent() {
        assert_eq!(explicit_account(Some("a"), Some("b")).unwrap(), Some(id("a")));
        assert_eq!(explicit_account(None, Some("b")).unwrap(), Some(id("b")));
        assert_eq!(explicit_account(None, Some("")).unwrap(), None);
        assert_eq!(explicit_account(None, None).unwrap(), None);
        assert!(explicit_account(Some("Bad Id"), None).is_err());
        assert!(explicit_account(Some(""), None).is_err());
        assert!(explicit_account(None, Some("no/slash")).is_err());
    }

    #[test]
    fn normalize_folds_dots_lexically() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), Path::new("/a/c"));
        assert_eq!(normalize(Path::new("/a/../../b")), Path::new("/b"));
        assert_eq!(normalize(Path::new("/a/b/")), Path::new("/a/b"));
    }

    #[test]
    fn a_path_routes_to_the_account_mounting_it() {
        let accts = two();
        let at = |p: &str| route_path(None, Path::new(p), &accts).id.to_string();
        assert_eq!(at("/home/u/Nextcloud/a.txt"), "default");
        assert_eq!(at("/home/u/Nextcloud-work/docs/b.txt"), "work");
        assert_eq!(at("/home/u/Nextcloud-work"), "work");
        // A name prefix is not containment.
        assert_eq!(at("/home/u/Nextcloud-other/x"), "default");
        // `..` cannot smuggle a path into the wrong account.
        assert_eq!(at("/home/u/Nextcloud/../Nextcloud-work/x"), "work");
        assert_eq!(at("/home/u/Nextcloud-work/../Nextcloud/x"), "default");
    }

    #[test]
    fn the_route_carries_the_accounts_socket() {
        let accts = two();
        let r = route_path(None, Path::new("/home/u/Nextcloud-work/x"), &accts);
        assert_eq!(r, Route { id: id("work"), socket: PathBuf::from("/run/ncrs-work.sock") });
    }

    #[test]
    fn a_path_under_no_mount_falls_back_to_the_primary() {
        let accts = two();
        let r = route_path(None, Path::new("/etc/passwd"), &accts);
        assert_eq!(r.id, AccountId::primary());
        assert_eq!(r.socket, Path::new("/run/ncrs.sock"));
        // Even with no accounts configured at all: today's primary socket.
        let r = route_path(None, Path::new("/etc/passwd"), &[]);
        assert_eq!(r.id, AccountId::primary());
        assert_eq!(r.socket, account::socket_path_for(&AccountId::primary()));
    }

    #[test]
    fn an_explicit_account_beats_the_path() {
        let accts = two();
        let w = id("work");
        let r = route_path(Some(&w), Path::new("/home/u/Nextcloud/a.txt"), &accts);
        assert_eq!(r.id, w);
        assert_eq!(r.socket, Path::new("/run/ncrs-work.sock"));
        // Not configured here: the id still names its socket.
        let ghost = id("ghost");
        let r = route_path(Some(&ghost), Path::new("/x"), &accts);
        assert_eq!(r.socket, account::socket_path_for(&ghost));
    }

    #[test]
    fn the_deepest_mount_wins_when_mounts_nest() {
        let accts = vec![info("default", "/home/u/Nextcloud"), info("work", "/home/u/Nextcloud/work")];
        assert_eq!(route_path(None, Path::new("/home/u/Nextcloud/work/f"), &accts).id, id("work"));
        assert_eq!(route_path(None, Path::new("/home/u/Nextcloud/f"), &accts).id, id("default"));
    }

    #[test]
    fn an_account_without_a_mount_point_never_matches_a_path() {
        let mut accts = two();
        accts[1].mount_point = None;
        assert_eq!(route_path(None, Path::new("/home/u/Nextcloud-work/x"), &accts).id, AccountId::primary());
        accts[1].mount_point = Some(PathBuf::new());
        assert_eq!(route_path(None, Path::new("/anything"), &accts).id, AccountId::primary());
    }

    #[test]
    fn a_relative_path_is_made_absolute_before_routing() {
        let accts = vec![info("work", &std::env::current_dir().unwrap().display().to_string())];
        assert_eq!(route_path(None, Path::new("some/file"), &accts).id, id("work"));
    }
}
