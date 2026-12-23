//! Talking to, starting and stopping one account's daemon.
//!
//! Every function takes the account (its id, socket or unit) explicitly: the GUI
//! manages several daemons in one process. The primary keeps the exact behaviour it
//! always had (`ncrs.service`, a bare `ncrs`); a secondary runs as `ncrs@<id>.service`
//! or, where systemd is not usable, as `ncrs --account <id>` spawned the same way.

use std::path::Path;
use std::thread;
use std::time::Duration;

use ncrs_core::account::{self, AccountId};
use ncrs_core::start_report;

use crate::accounts::{daemon_args, scope_unit_name};

/// Send line verbs to a running daemon's IPC socket; one reply line per verb.
/// Returns None when no daemon is listening (absent or stale socket).
pub fn ipc_request(sock: &Path, verbs: &[&str]) -> Option<Vec<String>> {
    use std::io::{BufRead, Write};
    let stream = std::os::unix::net::UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut writer = stream.try_clone().ok()?;
    let mut reader = std::io::BufReader::new(stream);
    let mut replies = Vec::with_capacity(verbs.len());
    for verb in verbs {
        writeln!(writer, "{}", verb).ok()?;
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        replies.push(line.trim().to_string());
    }
    Some(replies)
}

/// Resolve the `ncrs` daemon binary: prefer one next to our own executable
/// (dev builds, where both land in the same target/{debug,release} dir),
/// falling back to a bare `ncrs` resolved via PATH (the installed /usr/bin
/// case).
pub fn ncrs_binary_path() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("ncrs");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from("ncrs")
}

/// The binary the packaged systemd units run (packaging/ncrs.service and the
/// `ncrs@.service` template).
const NCRS_UNIT_EXEC: &str = "/usr/bin/ncrs";

/// How the daemon was started.
pub enum DaemonStart {
    /// As the account's systemd unit: systemd supervises it and keeps the mount alive
    /// across its restarts (docs/restart-survival.md).
    Service,
    /// As a child of this process (transient scope or plain spawn).
    Child(std::process::Child),
}

/// Runs `systemctl --user <args>`, giving up after `limit` (a wedged user bus
/// must not hang the GUI). None when systemctl is missing or timed out;
/// otherwise whether it succeeded and its trimmed stdout.
pub fn systemctl_user(args: &[&str], limit: Duration) -> Option<(bool, String)> {
    use std::io::Read;
    let mut child = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    Some((status.success(), out.trim().to_string()))
}

/// True while `unit` is running or on its way back (a restart after a crash shows
/// as `activating` during RestartSec): the mount is being kept for the next daemon,
/// so the GUI should wait rather than declare it gone.
pub fn service_coming_back(unit: &str) -> bool {
    matches!(
        systemctl_user(&["is-active", unit], Duration::from_secs(5)),
        Some((_, ref state)) if matches!(state.as_str(), "active" | "activating" | "reloading" | "deactivating")
    )
}

/// True while `unit` is up (not merely restarting): the daemon, if any, is systemd's.
pub fn service_active(unit: &str) -> bool {
    matches!(
        systemctl_user(&["is-active", unit], Duration::from_secs(5)),
        Some((_, ref state)) if matches!(state.as_str(), "active" | "reloading")
    )
}

/// Stops the account's unit if it is running. Ok(true) when a unit was stopped,
/// Ok(false) when none was running, Err when systemd refused.
pub fn stop_service(unit: &str) -> Result<bool, String> {
    if !service_coming_back(unit) {
        return Ok(false);
    }
    match systemctl_user(&["stop", unit], Duration::from_secs(60)) {
        Some((true, _)) => Ok(true),
        Some((false, _)) => Err(format!("systemctl --user stop {} failed", unit)),
        None => Err("systemctl --user did not answer".to_string()),
    }
}

/// Start the account's daemon. Prefers its systemd user unit (started on demand,
/// never enabled): systemd then supervises the daemon, keeps its FUSE descriptor in
/// the fd store and restarts it after a crash or a watchdog kill with the mount and
/// programs' open files intact.
///
/// The unit runs the packaged /usr/bin/ncrs, so it is only used when that is
/// the binary this GUI would run (a dev build next to the GUI spawns its own).
/// `user_initiated` (a click, never an automatic start) forgets the unit's earlier
/// failures first, so an old start limit does not refuse what the user just asked for.
///
/// Without a usable `systemctl --user` (no user manager, unit not installed)
/// it falls back to a systemd-managed transient scope, then a bare child:
/// both work, but a crash there ends the mount (ENOTCONN), as before.
///
/// `systemd-run --scope` execs directly into the target rather than forking a
/// wrapper that lingers, so the `Child` a fallback returns always *is* the
/// ncrs process itself. `systemd-run` exits almost immediately when the user
/// session bus is unreachable (well before ncrs could open its IPC socket),
/// which is detectable, unlike a spawn() failure — the D-Bus round-trip
/// happens after the fork, so `Command::spawn()` alone cannot tell the two
/// cases apart.
pub fn spawn_ncrs_daemon(ncrs_bin: &Path, id: &AccountId, user_initiated: bool) -> std::io::Result<DaemonStart> {
    let unit = account::unit_name(id);
    // Whatever is read after this belongs to this start.
    start_report::clear(id);
    if ncrs_bin == Path::new(NCRS_UNIT_EXEC) {
        if user_initiated {
            // Fails harmlessly for a unit systemd has nothing against.
            systemctl_user(&["reset-failed", &unit], Duration::from_secs(5));
        }
        match systemctl_user(&["start", &unit], Duration::from_secs(20)) {
            Some((true, _)) => {
                log::info!("started {} — systemd supervises the daemon (restart survival on)", unit);
                return Ok(DaemonStart::Service);
            }
            Some((false, _)) => log::warn!("systemctl --user start {} failed — restart survival is off for this session", unit),
            None => log::warn!("systemctl --user unavailable — restart survival is off for this session"),
        }
    } else {
        log::info!("{} is not the packaged daemon — spawning it directly (restart survival is off)", ncrs_bin.display());
    }
    let args = daemon_args(id);
    if let Ok(mut child) = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--collect"])
        .arg(format!("--unit={}", scope_unit_name(id)))
        .arg("--")
        .arg(ncrs_bin)
        .args(&args)
        .spawn()
    {
        thread::sleep(Duration::from_millis(300));
        match child.try_wait() {
            Ok(None) => return Ok(DaemonStart::Child(child)), // still running — handed off cleanly
            _ => log::warn!("systemd-run exited immediately — falling back to a plain spawn"),
        }
    } else {
        log::info!("systemd-run unavailable — falling back to a plain spawn");
    }
    std::process::Command::new(ncrs_bin).args(&args).spawn().map(DaemonStart::Child)
}

/// Grace while a supervised daemon restarts before the GUI shows Unmounted. A hung
/// daemon still answers `is-active` as active until the watchdog kills it, and the mount
/// survives that: up to ~45 s before its pings stop, WatchdogSec=90 after the last one,
/// RestartSec=3, then a takeover that may take up to sd_watchdog's 180 s. Only while
/// the unit is active or starting; a stopped or failed unit shows Unmounted at once.
pub const SERVICE_RESTART_GRACE: Duration = Duration::from_secs(360);

// A plain `fusermount -u` fails with EBUSY while some process still has a
// file open under the mount (e.g. LibreOffice keeping a document open). This
// retries a few times — most such busy states (a lock file mid-release, a
// save that just finished) clear within a second or two — but deliberately
// never falls back to a lazy `-uz` detach: a lazy unmount frees the path
// immediately even though it's still in use, so a *new* path-based write from
// whatever still has it open (e.g. a save-as-temp-then-rename) lands straight
// on the real underlying directory instead of erroring, bypassing ncrs
// entirely. Returns true once a clean unmount succeeds, false if it's still
// busy after retrying — callers must not force it silently.
pub fn try_clean_unmount(mp: &str) -> bool {
    const ATTEMPTS: u32 = 5;
    for attempt in 0..ATTEMPTS {
        let clean = std::process::Command::new("fusermount")
            .args(["-u", mp])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if clean {
            return true;
        }
        if attempt + 1 < ATTEMPTS {
            log::info!("unmount {} busy, retrying ({}/{})", mp, attempt + 1, ATTEMPTS);
            thread::sleep(Duration::from_millis(400));
        }
    }
    log::warn!(
        "unmount {} still busy after {} attempts — leaving it mounted rather than force-detaching",
        mp, ATTEMPTS
    );
    false
}

/// Whether `mp` is currently a FUSE mount, read from /proc/self/mounts rather than
/// by touching the path (a hung mount would hang a stat).
pub fn is_fuse_mounted(mp: &str) -> bool {
    let escaped = mp.replace('\\', "\\134").replace(' ', "\\040").replace('\t', "\\011").replace('\n', "\\012");
    std::fs::read_to_string("/proc/self/mounts")
        .map(|m| {
            m.lines().any(|l| {
                let mut f = l.split_whitespace();
                let _src = f.next();
                matches!((f.next(), f.next()), (Some(dir), Some(ty)) if dir == escaped && ty.starts_with("fuse"))
            })
        })
        .unwrap_or(false)
}
