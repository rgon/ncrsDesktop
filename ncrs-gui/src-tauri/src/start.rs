//! Telling whether a daemon that was just started came to anything, and why not.
//!
//! The reason is the daemon's own (`ncrs_core::start_report`); systemd's unit
//! state, or the child's exit status, says whether there is one to report.

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

/// Why a daemon this GUI spawned ended, or None when it was meant to: a clean exit
/// (unmounted, or the server wiped the device) or being asked to stop.
pub fn child_failure(status: ExitStatus, reported: Option<String>) -> Option<String> {
    if status.success() || matches!(status.signal(), Some(libc::SIGTERM) | Some(libc::SIGINT)) {
        return None;
    }
    Some(reported.unwrap_or_else(|| format!("ncrs stopped ({}) — see the system journal", status)))
}

/// The `systemctl show` properties [`unit_failure`] reads.
pub const UNIT_PROPERTIES: &str = "--property=ActiveState,SubState,Result";

/// Why `unit` is not running its daemon, from `systemctl show` output: it failed, or
/// systemd is about to retry after a failure. None while it runs, starts, or was
/// stopped on purpose.
pub fn unit_failure(unit: &str, show: &str, reported: Option<String>) -> Option<String> {
    let get = |key: &str| show.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("");
    let failed = get("ActiveState") == "failed" || get("SubState").starts_with("auto-restart");
    failed.then(|| {
        reported.unwrap_or_else(|| {
            format!("{} failed ({}) — see journalctl --user -u {}", unit, get("Result"), unit)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn a_failing_child_reports_the_daemons_reason() {
        let why = "WebDAV connect failed: server unreachable";
        assert_eq!(child_failure(exited(1), Some(why.into())).as_deref(), Some(why));
        assert!(child_failure(exited(101), None).unwrap().contains("101"));
        assert!(child_failure(ExitStatus::from_raw(libc::SIGSEGV), None).is_some());
    }

    #[test]
    fn an_intentional_end_is_not_an_error() {
        assert_eq!(child_failure(exited(0), Some("stale".into())), None);
        assert_eq!(child_failure(ExitStatus::from_raw(libc::SIGTERM), None), None);
        assert_eq!(child_failure(ExitStatus::from_raw(libc::SIGINT), None), None);
    }

    #[test]
    fn a_failed_or_retrying_unit_is_a_failure() {
        for show in [
            "ActiveState=failed\nSubState=failed\nResult=exit-code",
            "ActiveState=activating\nSubState=auto-restart\nResult=exit-code",
        ] {
            assert_eq!(unit_failure("u.service", show, Some("why".into())).as_deref(), Some("why"));
            assert!(unit_failure("u.service", show, None).unwrap().contains("exit-code"));
        }
    }

    #[test]
    fn a_running_starting_or_stopped_unit_is_not() {
        for show in [
            "ActiveState=active\nSubState=running\nResult=success",
            "ActiveState=activating\nSubState=start\nResult=success",
            "ActiveState=deactivating\nSubState=stop-sigterm\nResult=success",
            "ActiveState=inactive\nSubState=dead\nResult=success",
            "",
        ] {
            assert_eq!(unit_failure("u.service", show, Some("stale".into())), None, "{}", show);
        }
    }
}
