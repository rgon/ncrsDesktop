//! KDE Baloo file indexer.
//!
//! Baloo is on by default in Plasma, crawls `$HOME` — mount included — and
//! extracts content, which on ncrs means downloading every file. It ignores
//! `.trackerignore`, so the mount is added to Baloo's own `exclude folders`.
//!
//! Ownership rule: the service records the folder it added (in the profile
//! store, keyed by mount point) and only ever removes that entry. An exclusion
//! the user already had is left alone and never recorded, so disabling the
//! profile cannot drop it.
//!
//! Several daemons (one per account) share the one machine-wide exclusion list.
//! Each adds and removes only its own mount point's entry. Callers run
//! `activate`/`deactivate` inside [`crate::desktop::store::Store::transact`],
//! whose lock also serializes the read-modify-write of `baloofilerc` between
//! daemons, and the file is re-read right before every direct write so an edit
//! made while a tool call was running is never overwritten with a stale copy.
//!
//! `balooctl6 config add|rm excludeFolders` is preferred because it also tells
//! the running `baloo_file` to reconfigure; editing `baloofilerc` directly is
//! the fallback when the tool is missing or fails.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::desktop::detect::DetectEnv;
use crate::desktop::store::{applied_key, Store};
use crate::desktop::{Component, ComponentCtx, ComponentId, DesktopPolicy};

pub struct Baloo;

const APPLIED_KEY: &str = "baloo.exclude";
const EXCLUDE_KEY: &str = "exclude folders";
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);

impl Component for Baloo {
    fn id(&self) -> ComponentId {
        ComponentId::Baloo
    }

    fn contribute(&self, _p: &mut DesktopPolicy) {}

    fn activate(&self, ctx: &mut ComponentCtx) -> Result<(), String> {
        let tool = balooctl(ctx.env);
        let rc_path = baloofilerc_path(ctx.env);
        if tool.is_none() && !ctx.env.find_binary("baloo_file").is_some() && !rc_path.exists() {
            return Ok(()); // Baloo is not installed: nothing crawls the mount.
        }
        let folder = folder_entry(ctx.mount_point);
        let key = applied_key(APPLIED_KEY, &folder);
        claim_legacy(ctx.store, &key, &folder, false);
        let rc = std::fs::read_to_string(&rc_path).unwrap_or_default();
        if excludes(&rc).iter().any(|e| same_folder(e, &folder)) {
            return Ok(()); // Already excluded (by us earlier, or by the user).
        }
        let via_tool = tool
            .as_deref()
            .is_some_and(|t| run(t, &["config", "add", "excludeFolders", &folder]).is_ok());
        if !via_tool {
            let rc = std::fs::read_to_string(&rc_path).unwrap_or_default();
            write_rc(&rc_path, &with_exclude(&rc, &folder, true))?;
        }
        log::info!("Baloo: excluded {} from indexing{}", folder, if via_tool { "" } else { " (baloofilerc)" });
        ctx.store.applied.insert(key, folder);
        Ok(())
    }

    fn deactivate(&self, ctx: &mut ComponentCtx) -> Result<(), String> {
        let own = folder_entry(ctx.mount_point);
        let key = applied_key(APPLIED_KEY, &own);
        // An entry from before exclusions were recorded per mount can only have
        // been written by the one daemon that existed then: the primary account's.
        claim_legacy(ctx.store, &key, &own, crate::account::current().is_primary());
        let Some(folder) = ctx.store.applied.get(&key).cloned() else {
            return Ok(()); // We never added one for this mount.
        };
        let rc_path = baloofilerc_path(ctx.env);
        let via_tool = balooctl(ctx.env)
            .as_deref()
            .is_some_and(|t| run(t, &["config", "rm", "excludeFolders", &folder]).is_ok());
        let rc = std::fs::read_to_string(&rc_path).unwrap_or_default();
        if excludes(&rc).iter().any(|e| same_folder(e, &folder)) {
            if via_tool {
                log::debug!("Baloo: balooctl left {} in baloofilerc; editing it directly", folder);
            }
            write_rc(&rc_path, &with_exclude(&rc, &folder, false))?;
        }
        log::info!("Baloo: removed the {} exclusion ncrs had added", folder);
        ctx.store.applied.remove(&key);
        Ok(())
    }
}

/// Move the unscoped `baloo.exclude` entry an older version recorded onto this
/// mount's key when it is this mount's folder (or, with `any`, whatever it
/// was: the caller knows it was the only daemon that could have written it).
fn claim_legacy(store: &mut Store, key: &str, own_folder: &str, any: bool) {
    if store.applied.contains_key(key) {
        return;
    }
    if store.applied.get(APPLIED_KEY).is_some_and(|f| any || same_folder(f, own_folder)) {
        if let Some(f) = store.applied.remove(APPLIED_KEY) {
            store.applied.insert(key.to_string(), f);
        }
    }
}

fn balooctl(env: &DetectEnv) -> Option<PathBuf> {
    env.find_binary("balooctl6").or_else(|| env.find_binary("balooctl"))
}

fn baloofilerc_path(env: &DetectEnv) -> PathBuf {
    env.config_home
        .clone()
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("baloofilerc")
}

/// Baloo stores folders with a trailing slash.
fn folder_entry(mount: &Path) -> String {
    let s = mount.to_string_lossy();
    if s.ends_with('/') { s.into_owned() } else { format!("{}/", s) }
}

fn expand_home(s: &str) -> String {
    match (s.strip_prefix("$HOME"), dirs::home_dir()) {
        (Some(rest), Some(home)) => format!("{}{}", home.display(), rest),
        _ => s.to_string(),
    }
}

fn same_folder(a: &str, b: &str) -> bool {
    expand_home(a).trim_end_matches('/') == expand_home(b).trim_end_matches('/')
}

fn run(tool: &Path, args: &[&str]) -> Result<(), String> {
    let mut child = std::process::Command::new(tool)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {}", tool.display(), e))?;
    let deadline = Instant::now() + TOOL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{} exited with {}", tool.display(), status)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} timed out", tool.display()));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn write_rc(path: &Path, content: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("ncrs-tmp-{}", std::process::id()));
    std::fs::write(&tmp, content).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {}", path.display(), e)
    })
}

// ── baloofilerc (KConfig INI) editing ───────────────────────────────────────

/// Split a KConfig list value on unescaped commas.
fn split_list(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ',' => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn join_list(items: &[String]) -> String {
    items.iter().map(|i| i.replace('\\', "\\\\").replace(',', "\\,")).collect::<Vec<_>>().join(",")
}

/// `exclude folders` key name, tolerating KConfig flags such as `[$e]`.
fn is_exclude_key(key: &str) -> bool {
    key.trim().split('[').next().unwrap_or("").trim() == EXCLUDE_KEY
}

/// The `exclude folders` entries of the `[General]` group.
pub fn excludes(rc: &str) -> Vec<String> {
    let mut in_general = false;
    for line in rc.lines() {
        let t = line.trim();
        if t.starts_with('[') && !t.contains('=') {
            in_general = t == "[General]";
            continue;
        }
        if in_general {
            if let Some((k, v)) = t.split_once('=') {
                if is_exclude_key(k) {
                    return split_list(v);
                }
            }
        }
    }
    Vec::new()
}

/// `rc` with `folder` added to (or removed from) `[General] exclude folders`,
/// every other line preserved.
pub fn with_exclude(rc: &str, folder: &str, add: bool) -> String {
    let mut lines: Vec<String> = rc.lines().map(str::to_string).collect();
    let mut general: Option<usize> = None;
    let mut in_general = false;
    for i in 0..lines.len() {
        let t = lines[i].trim().to_string();
        if t.starts_with('[') && !t.contains('=') {
            in_general = t == "[General]";
            if in_general {
                general = Some(i);
            }
            continue;
        }
        if !in_general {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            if is_exclude_key(k) {
                let current = split_list(v);
                if add && current.iter().any(|e| same_folder(e, folder)) {
                    return finish(lines);
                }
                let mut items: Vec<String> = current.into_iter().filter(|e| !same_folder(e, folder)).collect();
                if add {
                    items.push(folder.to_string());
                }
                lines[i] = format!("{}={}", k.trim(), join_list(&items));
                return finish(lines);
            }
        }
    }
    if add {
        let entry = format!("{}[$e]={}", EXCLUDE_KEY, join_list(&[folder.to_string()]));
        match general {
            Some(i) => lines.insert(i + 1, entry),
            None => {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push("[General]".into());
                lines.push(entry);
            }
        }
    }
    finish(lines)
}

fn finish(lines: Vec<String>) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon for `mount`, acting on the shared store at `store_path` the way
    /// the Manager does: inside one locked transaction.
    fn daemon(store_path: &Path, env: &DetectEnv, mount: &str, activate: bool) {
        Store::transact(store_path, |store| {
            let mut ctx = ComponentCtx { mount_point: Path::new(mount), env, store };
            let done = if activate { Baloo.activate(&mut ctx) } else { Baloo.deactivate(&mut ctx) };
            done.unwrap();
        })
        .unwrap();
    }

    fn setup() -> (tempfile::TempDir, DetectEnv, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let env = DetectEnv { config_home: Some(dir.path().join("cfg")), ..Default::default() };
        std::fs::create_dir_all(dir.path().join("cfg")).unwrap();
        let rc = dir.path().join("cfg/baloofilerc");
        std::fs::write(&rc, RC).unwrap();
        let store = dir.path().join("desktop-profiles.json");
        (dir, env, rc, store)
    }

    fn rc_excludes(rc: &Path) -> Vec<String> {
        excludes(&std::fs::read_to_string(rc).unwrap())
    }

    #[test]
    fn two_mounts_coexist_and_removing_one_keeps_the_other_and_the_users() {
        let (_d, env, rc, store) = setup();
        daemon(&store, &env, "/home/u/NC-a", true);
        daemon(&store, &env, "/home/u/NC-b", true);
        let both = rc_excludes(&rc);
        assert_eq!(both, vec!["$HOME/.cache/", "/data/tmp/", "/home/u/NC-a/", "/home/u/NC-b/"]);
        let s = Store::load(&store);
        assert_eq!(s.applied.len(), 2, "one record per mount: {:?}", s.applied);

        daemon(&store, &env, "/home/u/NC-a", false);
        assert_eq!(rc_excludes(&rc), vec!["$HOME/.cache/", "/data/tmp/", "/home/u/NC-b/"]);
        let s = Store::load(&store);
        assert_eq!(s.applied.values().collect::<Vec<_>>(), vec!["/home/u/NC-b/"]);

        daemon(&store, &env, "/home/u/NC-b", false);
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), RC, "back to exactly what the user had");
        assert!(Store::load(&store).applied.is_empty());
    }

    #[test]
    fn a_mount_never_removes_another_mounts_exclusion() {
        let (_d, env, rc, store) = setup();
        daemon(&store, &env, "/m/b", true);
        // A never activated: deactivating it must not touch B's entry or record.
        daemon(&store, &env, "/m/a", false);
        assert!(rc_excludes(&rc).contains(&"/m/b/".to_string()));
        assert_eq!(Store::load(&store).applied.len(), 1);
    }

    #[test]
    fn an_exclusion_the_user_already_had_is_neither_recorded_nor_removed() {
        let (_d, env, rc, store) = setup();
        daemon(&store, &env, "/data/tmp", true);
        assert!(Store::load(&store).applied.is_empty());
        daemon(&store, &env, "/data/tmp", false);
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), RC);
    }

    #[allow(clippy::disallowed_methods)] // test scaffolding, not daemon threads
    #[test]
    fn concurrent_daemons_all_get_their_exclusion() {
        let (_d, env, rc, store) = setup();
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let (env, store) = (env.clone(), store.clone());
                std::thread::spawn(move || daemon(&store, &env, &format!("/mnt/acct{}", i), true))
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let got = rc_excludes(&rc);
        for i in 0..6 {
            assert_eq!(got.iter().filter(|e| **e == format!("/mnt/acct{}/", i)).count(), 1, "{:?}", got);
        }
        assert!(got.contains(&"$HOME/.cache/".to_string()) && got.contains(&"/data/tmp/".to_string()));
        assert_eq!(Store::load(&store).applied.len(), 6);
    }

    #[test]
    fn an_unscoped_record_from_an_older_version_moves_to_its_mounts_key() {
        let (_d, env, rc, store) = setup();
        // Older version: exclusion added and recorded under the single key.
        std::fs::write(&rc, with_exclude(RC, "/home/u/NC/", true)).unwrap();
        Store::transact(&store, |s| {
            s.applied.insert(APPLIED_KEY.into(), "/home/u/NC/".into());
        })
        .unwrap();
        // Another mount's activation leaves it alone...
        daemon(&store, &env, "/home/u/other", true);
        assert_eq!(Store::load(&store).applied.get(APPLIED_KEY).map(String::as_str), Some("/home/u/NC/"));
        // ...the owning mount adopts it (even though the rc already has it) and can undo it.
        daemon(&store, &env, "/home/u/NC", true);
        let s = Store::load(&store);
        assert!(!s.applied.contains_key(APPLIED_KEY));
        assert_eq!(s.applied.get(&applied_key(APPLIED_KEY, "/home/u/NC/")).map(String::as_str), Some("/home/u/NC/"));
        daemon(&store, &env, "/home/u/NC", false);
        assert!(!rc_excludes(&rc).contains(&"/home/u/NC/".to_string()));
        assert!(rc_excludes(&rc).contains(&"/home/u/other/".to_string()));
    }

    #[test]
    fn claim_legacy_ignores_other_mounts_unless_told_it_owns_them() {
        let mut s = Store::default();
        s.applied.insert(APPLIED_KEY.into(), "/old/".into());
        claim_legacy(&mut s, "k", "/new/", false);
        assert!(s.applied.contains_key(APPLIED_KEY) && !s.applied.contains_key("k"));
        claim_legacy(&mut s, "k", "/new/", true);
        assert_eq!(s.applied.get("k").map(String::as_str), Some("/old/"));
    }

    const RC: &str = "[Basic Settings]\nIndexing-Enabled=true\n\n[General]\ndbVersion=2\nexclude filters=*~,*.part\nexclude folders[$e]=$HOME/.cache/,/data/tmp/\nfolders[$e]=$HOME/\n";

    #[test]
    fn reads_exclude_folders_only_from_general() {
        assert_eq!(excludes(RC), vec!["$HOME/.cache/", "/data/tmp/"]);
        assert!(excludes("[Other]\nexclude folders=/x/\n").is_empty());
    }

    #[test]
    fn add_then_remove_round_trips_and_keeps_user_entries() {
        let added = with_exclude(RC, "/home/u/Nextcloud/", true);
        assert_eq!(excludes(&added), vec!["$HOME/.cache/", "/data/tmp/", "/home/u/Nextcloud/"]);
        assert!(added.contains("exclude filters=*~,*.part"), "unrelated keys untouched");
        assert!(added.contains("folders[$e]=$HOME/"));
        let removed = with_exclude(&added, "/home/u/Nextcloud/", false);
        assert_eq!(removed, RC);
    }

    #[test]
    fn adding_twice_does_not_duplicate() {
        let once = with_exclude(RC, "/m/", true);
        assert_eq!(with_exclude(&once, "/m", true), once);
    }

    #[test]
    fn creates_the_key_and_group_when_missing() {
        let rc = with_exclude("[Basic Settings]\nIndexing-Enabled=true\n", "/m/", true);
        assert_eq!(excludes(&rc), vec!["/m/"]);
        assert!(rc.starts_with("[Basic Settings]\nIndexing-Enabled=true\n\n[General]\n"));
        let rc2 = with_exclude("", "/m/", true);
        assert_eq!(excludes(&rc2), vec!["/m/"]);
    }

    #[test]
    fn commas_in_paths_are_escaped() {
        let rc = with_exclude("", "/a,b/", true);
        assert_eq!(excludes(&rc), vec!["/a,b/"]);
    }

    #[test]
    fn folder_matching_ignores_trailing_slash() {
        assert!(same_folder("/m/", "/m"));
        assert!(!same_folder("/m/", "/mm/"));
    }
}
