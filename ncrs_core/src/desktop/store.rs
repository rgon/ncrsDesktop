//! Persisted profile state: the user's explicit choices, and the out-of-process
//! side effects the service applied (so it only ever undoes its own).
//!
//! Kept in its own service-owned file (`~/.config/ncrs/desktop-profiles.json`)
//! rather than config.yaml, which the GUI rewrites wholesale.
//!
//! The file is machine-wide and shared by every account's daemon (and the CLI),
//! so it is never written from a stale in-memory copy: a change is a
//! [`Store::transact`] — take an exclusive advisory lock on a sibling lock file,
//! re-read the file, apply the change, write it back atomically. A profile mode
//! is the user's choice for the whole desktop; `applied` entries are keyed per
//! mount point (see [`applied_key`]) so each daemon only ever touches its own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Enabled iff the browser is installed.
    #[default]
    Auto,
    On,
    Off,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Mode::Auto),
            "on" => Ok(Mode::On),
            "off" => Ok(Mode::Off),
            other => Err(format!("mode must be on, off or auto (got {:?})", other)),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Store {
    /// Explicit per-profile choices; absent means `auto`.
    #[serde(default)]
    pub modes: BTreeMap<String, Mode>,
    /// Side effects applied by components, keyed by an id the component owns
    /// and the mount point it was applied for (see [`applied_key`]), e.g.
    /// `"baloo.exclude:/home/u/Nextcloud/"` → the folder it added. Older
    /// versions stored one unscoped entry (`"baloo.exclude"`).
    #[serde(default)]
    pub applied: BTreeMap<String, String>,
}

/// Key of a side effect a component applied for one mount point. Several
/// daemons (one per account) share the store, each with its own mount.
pub fn applied_key(component_key: &str, mount_entry: &str) -> String {
    format!("{}:{}", component_key, mount_entry)
}

/// How long a writer waits for the store lock before giving up (the caller
/// retries on its next refresh). Held only across a small read-modify-write,
/// plus a component's side effect (an indexer tool call, bounded to seconds).
const LOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// An exclusive advisory lock (`flock`) on a file, released on drop. It
/// excludes other open file descriptions, so it works between processes and
/// between threads of one process alike; the kernel drops it if the holder dies.
pub struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    pub fn exclusive(path: &Path) -> std::io::Result<FileLock> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            // SAFETY: plain syscall on a descriptor we own.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(FileLock { _file: file });
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EWOULDBLOCK) | Some(libc::EINTR) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Some(libc::EWOULDBLOCK) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out waiting for the lock on {}", path.display()),
                    ));
                }
                _ => return Err(err),
            }
        }
    }
}

/// The lock file guarding the store at `path`.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

/// Machine-wide, not per account: which file browsers ncrs supports on this desktop
/// does not depend on which Nextcloud account is mounted. Derived from the config
/// *directory*, so it stays put whichever account's config file a daemon runs on.
pub fn default_path() -> PathBuf {
    crate::config::config_dir().join("desktop-profiles.json")
}

impl Store {
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("ignoring unreadable {}: {}", path.display(), e);
                Store::default()
            }),
            Err(_) => Store::default(),
        }
    }

    /// Write the file atomically (owner-only temp file in the same directory,
    /// renamed into place), so a reader never sees a torn file. Does not lock:
    /// to change a store other daemons share, use [`Store::transact`].
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = path.with_file_name(format!(".{}.{}.{}.tmp", name, std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let written = crate::config::write_private(&tmp, &json).and_then(|()| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Load-modify-save under the store's exclusive lock: `f` sees the file as
    /// it is now (other daemons' changes included) and its edits are written
    /// back only if it changed something. Returns `f`'s result and the store as
    /// written, for the caller to adopt as its fresh copy. `f` may run slow side
    /// effects (they must stay bounded): other writers wait for it.
    pub fn transact<R>(path: &Path, f: impl FnOnce(&mut Store) -> R) -> std::io::Result<(R, Store)> {
        let _lock = FileLock::exclusive(&lock_path(path))?;
        let mut store = Store::load(path);
        let before = store.clone();
        let out = f(&mut store);
        if store != before || !path.exists() {
            store.save(path)?;
        }
        Ok((out, store))
    }

    pub fn mode(&self, profile: &str) -> Mode {
        self.modes.get(profile).copied().unwrap_or_default()
    }

    pub fn set_mode(&mut self, profile: &str, mode: Mode) {
        if mode == Mode::Auto {
            self.modes.remove(profile);
        } else {
            self.modes.insert(profile.to_string(), mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_omits_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        let mut s = Store::default();
        s.set_mode("dolphin", Mode::Off);
        s.set_mode("nautilus", Mode::Auto);
        s.applied.insert("baloo.exclude".into(), "/home/u/NC".into());
        s.save(&path).unwrap();
        let back = Store::load(&path);
        assert_eq!(back, s);
        assert!(!back.modes.contains_key("nautilus"));
        assert_eq!(back.mode("nautilus"), Mode::Auto);
    }

    #[test]
    fn save_is_atomic_private_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        let mut s = Store::default();
        s.set_mode("dolphin", Mode::On);
        s.save(&path).unwrap();
        s.set_mode("dolphin", Mode::Off);
        s.save(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Store::load(&path).mode("dolphin"), Mode::Off);
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["desktop-profiles.json"]);
    }

    #[test]
    fn transact_sees_changes_made_since_the_caller_last_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        let (_, a) = Store::transact(&path, |s| s.set_mode("dolphin", Mode::On)).unwrap();
        // A second daemon, holding no copy at all, adds its own entry.
        let (_, b) = Store::transact(&path, |s| s.set_mode("nautilus", Mode::Off)).unwrap();
        assert_eq!(a.mode("nautilus"), Mode::Auto, "the first copy is stale");
        assert_eq!((b.mode("dolphin"), b.mode("nautilus")), (Mode::On, Mode::Off));
        assert_eq!(Store::load(&path), b);
    }

    #[test]
    fn transact_does_not_rewrite_an_unchanged_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        Store::transact(&path, |s| s.set_mode("dolphin", Mode::On)).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        Store::transact(&path, |_| ()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
    }

    #[allow(clippy::disallowed_methods)] // test scaffolding, not daemon threads
    #[test]
    fn concurrent_transactions_lose_no_update() {
        const THREADS: usize = 8;
        const EACH: usize = 25;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..EACH {
                        Store::transact(&path, |s| {
                            s.set_mode(&format!("profile-{}-{}", t, i), Mode::On);
                            s.applied.insert(applied_key("c", &format!("/mnt/{}/", t)), format!("{}", i));
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let s = Store::load(&path);
        assert_eq!(s.modes.len(), THREADS * EACH, "every mode change survived");
        for t in 0..THREADS {
            assert_eq!(s.applied[&applied_key("c", &format!("/mnt/{}/", t))], format!("{}", EACH - 1));
        }
    }

    #[allow(clippy::disallowed_methods)] // test scaffolding, not daemon threads
    #[test]
    fn a_second_lock_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("x.lock");
        let held = FileLock::exclusive(&lock).unwrap();
        let l2 = lock.clone();
        let t = std::thread::spawn(move || {
            let start = Instant::now();
            let _g = FileLock::exclusive(&l2).unwrap();
            start.elapsed()
        });
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
        assert!(t.join().unwrap() >= Duration::from_millis(150));
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-profiles.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(Store::load(&path), Store::default());
    }
}
