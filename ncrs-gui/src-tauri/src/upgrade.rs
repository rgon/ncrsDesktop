//! What the package's maintainer scripts cannot do for a running session
//! (docs/restart-survival.md, "Package upgrades"): catch a daemon they could not
//! reach, and tell the user that this GUI itself still runs the old version.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

const PACKAGED_GUI: &str = "/usr/bin/ncrs-gui";
/// Moves this user's daemons still running a replaced binary onto the installed one.
const RESTART_SCRIPT: &str = "/usr/libexec/ncrs/ncrs-restart-daemons";
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// Whether `/proc/self/exe` says the packaged GUI this process runs was replaced.
fn replaced(exe: &Path) -> bool {
    exe.to_str().and_then(|e| e.strip_suffix(" (deleted)")) == Some(PACKAGED_GUI)
}

fn restart_stale_daemons() {
    let run = Command::new(RESTART_SCRIPT).stdin(Stdio::null()).output();
    match run {
        Ok(o) if !o.stderr.is_empty() => {
            log::info!("{}", String::from_utf8_lossy(&o.stderr).trim_end())
        }
        Ok(_) => {}
        Err(e) => log::debug!("{}: {}", RESTART_SCRIPT, e),
    }
}

/// Does nothing for a GUI that is not the packaged one (a dev build).
pub fn watch(app: AppHandle) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if exe != Path::new(PACKAGED_GUI) && !replaced(&exe) {
        return;
    }
    std::thread::spawn(move || {
        restart_stale_daemons();
        loop {
            std::thread::sleep(CHECK_EVERY);
            if std::env::current_exe().is_ok_and(|e| replaced(&e)) {
                break;
            }
        }
        // The script again: by now the package's own run is over.
        restart_stale_daemons();
        // Not relaunched from here: that would have to go through quitting, which
        // unmounts the daemons this process spawned itself.
        app.notification()
            .builder()
            .title("ncRS was updated")
            .body("Quit ncRS from the tray and open it again to use the new version.")
            .show()
            .ok();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_replaced_packaged_gui_counts() {
        assert!(replaced(Path::new("/usr/bin/ncrs-gui (deleted)")));
        assert!(!replaced(Path::new("/usr/bin/ncrs-gui")));
        assert!(!replaced(Path::new(
            "/home/u/target/debug/ncrs-gui (deleted)"
        )));
    }
}
