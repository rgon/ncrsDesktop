use std::sync::Arc;
use std::thread;

use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, EventLoopMessage, Manager, State,
};
use tauri_plugin_opener::OpenerExt;
use tauri::async_runtime::spawn;
use tauri_plugin_notification::NotificationExt;
use tokio::time::{sleep, Duration};

use ncrs_core::account::{self, AccountId};
use ncrs_core::start_report;
use ncrs_core::{mutation_journal::{JournalEntry, ConflictRecord}, notifications::NcNotification, search::{SearchProvider, SearchResultGroup}, ipc::StorageStats, MountOptions, SyncError, SyncState, TransferProgress};

mod accounts;
mod daemon;
mod plugins;
mod start;
mod tray;
mod upgrade;

use accounts::{account_view, AccountState, AccountView, Registry};
use daemon::{ipc_request, ncrs_binary_path, spawn_ncrs_daemon, try_clean_unmount, DaemonStart};
use tray::{TrayAction, TrayIcon};

// ── Shared app state ─────────────────────────────────────────────────────────

/// One account's state. The GUI serves several accounts in one process; every
/// command names the account it acts on (default: the primary).
type Acct = Arc<AccountState>;
type Reg<'a> = State<'a, Arc<Registry>>;

/// Payload of every per-account event: which account, and what happened to it.
#[derive(serde::Serialize, Clone)]
pub struct AccountEvent<T> {
    pub account: String,
    pub payload: T,
}

fn emit_for<T: serde::Serialize + Clone>(app: &AppHandle, acct: &AccountState, event: &str, payload: T) {
    app.emit(event, AccountEvent { account: acct.id.to_string(), payload }).ok();
}

/// Announces an account's new state word and re-renders the aggregate tray.
fn emit_state(app: &AppHandle, acct: &AccountState, word: impl Into<String>) {
    emit_for(app, acct, "sync-state-changed", word.into());
    refresh_tray(app);
}

fn set_state(app: &AppHandle, acct: &AccountState, state: SyncState) {
    *acct.sync_state.lock().unwrap() = state.clone();
    emit_state(app, acct, state.to_string());
}

/// Puts a failed start on screen with its reason, and notifies it when the user
/// asked for the start (from the tray there may be no window to see it in).
fn report_start_failure(app: &AppHandle, acct: &AccountState, reason: String, by_user: bool) {
    log::error!("{}: {}", acct.id, reason);
    acct.start_failed.store(true, std::sync::atomic::Ordering::SeqCst);
    // A rejected login keeps its own message: it is what offers Log in.
    if acct.auth_error.lock().unwrap().is_none() {
        set_state(app, acct, SyncState::Error(reason.clone()));
    }
    if by_user {
        let many = app.state::<Arc<Registry>>().all().len() > 1;
        let title = if many { format!("ncRS: could not mount ({})", acct.display_name()) } else { "ncRS: could not mount".to_string() };
        app.notification().builder().title(title).body(reason).show().ok();
    }
}

/// How long a unit's start is watched, and how long its daemon must keep answering
/// to count as started (the mount itself follows the IPC socket).
const START_WATCH: Duration = Duration::from_secs(600);
const START_SETTLED: Duration = Duration::from_secs(5);

/// Watches the unit just started until its daemon answers or fails. systemd may
/// still retry afterwards; the attach loop picks the daemon up if it then succeeds.
async fn watch_unit_start(app: AppHandle, acct: Acct, generation: u64, by_user: bool) {
    let since = std::time::Instant::now();
    let mut up_since: Option<std::time::Instant> = None;
    while since.elapsed() < START_WATCH && acct.is_current(generation) {
        let (unit, sock, id) = (acct.unit(), acct.socket(), acct.id.clone());
        let (up, failure) = tokio::task::spawn_blocking(move || {
            let up = ipc_request(&sock, &["STATE"]).is_some();
            let show = daemon::systemctl_user(&["show", &unit, start::UNIT_PROPERTIES], Duration::from_secs(5));
            let failure = show.and_then(|(_, out)| start::unit_failure(&unit, &out, start_report::read(&id)));
            (up, failure)
        })
        .await
        .unwrap_or((false, None));
        if let Some(reason) = failure {
            if acct.is_current(generation) {
                acct.attached.store(false, std::sync::atomic::Ordering::Relaxed);
                let by_user = by_user || acct.user_start.swap(false, std::sync::atomic::Ordering::SeqCst);
                report_start_failure(&app, &acct, reason, by_user);
            }
            return;
        }
        if !up {
            up_since = None;
        } else if up_since.get_or_insert_with(std::time::Instant::now).elapsed() >= START_SETTLED {
            return;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

/// Waits for a daemon this GUI spawned to end, and reports it unless it was meant to.
async fn watch_child(
    app: AppHandle,
    acct: Acct,
    generation: u64,
    by_user: bool,
    exit: tokio::sync::oneshot::Receiver<std::process::ExitStatus>,
) {
    let Ok(status) = exit.await else { return };
    let Some(reason) = start::child_failure(status, start_report::read(&acct.id)) else { return };
    if acct.is_current(generation) {
        let by_user = by_user || acct.user_start.swap(false, std::sync::atomic::Ordering::SeqCst);
        report_start_failure(&app, &acct, reason, by_user);
    }
}

/// After the daemon is gone: Unmounted, unless a failed start's reason is showing.
fn detach(app: &AppHandle, acct: &AccountState) {
    log::warn!("ncrs daemon of {} stopped responding — detaching", acct.id);
    acct.attached.store(false, std::sync::atomic::Ordering::Relaxed);
    let showing_failure = acct.start_failed.load(std::sync::atomic::Ordering::SeqCst)
        && matches!(acct.current_state(), SyncState::Error(_));
    if !showing_failure {
        set_state(app, acct, SyncState::Unmounted);
    }
}

/// Re-announces the account list (added, removed, or its details changed).
fn emit_accounts(app: &AppHandle) {
    let views = collect_account_views(app.state::<Arc<Registry>>().inner());
    app.emit("accounts-changed", views).ok();
    refresh_tray(app);
}

fn collect_account_views(reg: &Registry) -> Vec<AccountView> {
    let infos = account::configured();
    reg.all()
        .iter()
        .map(|st| account_view(st, infos.iter().find(|i| i.id == st.id)))
        .collect()
}

/// The unit running `acct`'s daemon, for the log lines below.
fn unit_of(acct: &AccountState) -> String {
    acct.unit()
}

/// Called after ~6 s without the daemon: whether to keep waiting. Yes while the
/// account's unit is up or restarting, for up to [`daemon::SERVICE_RESTART_GRACE`]
/// counted from the first failed attempt.
async fn keep_waiting_for_service(acct: &Acct, since: std::time::Instant) -> bool {
    if since.elapsed() >= daemon::SERVICE_RESTART_GRACE {
        return false;
    }
    let unit = unit_of(acct);
    let coming_back = tokio::task::spawn_blocking({
        let unit = unit.clone();
        move || daemon::service_coming_back(&unit)
    })
    .await
    .unwrap_or(false);
    if coming_back {
        log::info!("ncrs daemon not answering, but {} is restarting — waiting", unit);
    }
    coming_back
}

// ── Tauri commands ────────────────────────────────────────────────────────────

#[tauri::command]
fn close_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        // Destroy (not hide) so the WebKitGTK webview process is torn down and
        // stops burning idle CPU/memory while we sit in the tray. open_main_window
        // rebuilds it on demand; ExitRequested keeps the process alive meanwhile.
        let _ = w.destroy();
    }
}

#[tauri::command]
fn get_sync_state(reg: Reg, account: Option<String>) -> Result<String, String> {
    Ok(reg.resolve(account.as_deref())?.current_state().to_string())
}

/// Restart `acct`'s daemon so a changed config (mount path, …) takes effect.
///
/// A daemon running as the account's systemd unit is stopped and started again
/// through systemd (a plain `restart` would keep the old mount in the fd store).
/// One this GUI spawned as its own child is unmounted cleanly and respawned. An
/// external daemon that is not a unit is only re-attached to, as before.
async fn restart_account_impl(app: AppHandle, acct: Acct) -> Result<(), String> {
    let unit = acct.unit();
    let supervised = tokio::task::spawn_blocking({
        let unit = unit.clone();
        move || daemon::service_active(&unit)
    })
    .await
    .unwrap_or(false);

    if supervised {
        log::info!("restart {}: stopping {}", acct.id, unit);
        let u = unit.clone();
        let stopped = tokio::task::spawn_blocking(move || daemon::stop_service(&u))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        if let Err(msg) = stopped {
            report_start_failure(&app, &acct, msg.clone(), true);
            return Err(msg);
        }
        acct.attached.store(false, std::sync::atomic::Ordering::Relaxed);
    } else {
        // If a FUSE mount is active, unmount it before restarting so a changed
        // mount path (or any other saved config change) takes effect cleanly.
        let needs_unmount = !acct.attached.load(std::sync::atomic::Ordering::Relaxed)
            && !matches!(
                *acct.sync_state.lock().unwrap(),
                SyncState::Unmounted | SyncState::Error(_) | SyncState::Wiped
            );

        if needs_unmount {
            let mp = acct
                .mount_options
                .lock()
                .unwrap()
                .as_ref()
                .map(|o| o.mount_point.to_string_lossy().into_owned());

            if let Some(mp) = mp {
                log::info!("restart {}: unmounting {} before restart", acct.id, mp);
                let mp2 = mp.clone();
                let clean = tokio::task::spawn_blocking(move || try_clean_unmount(&mp2))
                    .await
                    .unwrap_or(false);
                if !clean {
                    let msg = format!(
                        "{} is still in use by another program — close whatever has a file open there and try again",
                        mp
                    );
                    report_start_failure(&app, &acct, msg.clone(), true);
                    return Err(msg);
                }
                // Wait for the FUSE thread to register the unmount (up to 5 s).
                for _ in 0..50 {
                    if matches!(
                        *acct.sync_state.lock().unwrap(),
                        SyncState::Unmounted | SyncState::Error(_)
                    ) {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    begin_start(&app, &acct);
    Ok(())
}

/// Shows the account as starting and (re)attaches to its daemon, starting one if none runs.
/// Only for user actions: a failure is notified.
fn begin_start(app: &AppHandle, acct: &Acct) {
    acct.user_start.store(true, std::sync::atomic::Ordering::SeqCst);
    *acct.sync_state.lock().unwrap() = SyncState::Idle;
    acct.paused.store(false, std::sync::atomic::Ordering::Relaxed);
    emit_state(app, acct, "idle");
    spawn(start_ncfs_daemon(app.clone(), acct.clone()));
}

#[tauri::command]
async fn remount(app: AppHandle, reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    restart_account_impl(app, reg.resolve(account.as_deref())?).await
}

/// Restart one account's daemon (same as `remount`; the name the account UI uses).
#[tauri::command]
async fn restart_account(app: AppHandle, reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    restart_account_impl(app, reg.resolve(account.as_deref())?).await
}

/// Start one account's daemon, or attach to it when it already runs. Idempotent.
#[tauri::command]
async fn start_account(app: AppHandle, reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    let acct = reg.resolve(account.as_deref())?;
    begin_start(&app, &acct);
    Ok(())
}

/// Tray "Disconnect and exit": unmounts and stops every account, then quits. An account
/// that cannot be disconnected (a file still open) stays mounted, and the app stays up.
async fn disconnect_and_exit(app: AppHandle, reg: Arc<Registry>) {
    let mut failed = false;
    for acct in reg.all() {
        match stop_daemon(&acct).await {
            Ok(()) => {
                acct.next_generation(); // ends this account's attach loops
                acct.start_failed.store(false, std::sync::atomic::Ordering::SeqCst);
                set_state(&app, &acct, SyncState::Unmounted);
            }
            Err(msg) => {
                failed = true;
                log::warn!("disconnect {}: {}", acct.id, msg);
                app.notification()
                    .builder()
                    .title(format!("Could not disconnect {}", acct.display_name()))
                    .body(msg)
                    .show()
                    .ok();
            }
        }
    }
    if !failed {
        app.exit(0);
    }
}

/// Stop one account's daemon and unmount it cleanly; no other account is touched.
/// Refuses (and leaves it mounted) while a program still has files open there.
#[tauri::command]
async fn stop_account(app: AppHandle, reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    let acct = reg.resolve(account.as_deref())?;
    stop_daemon(&acct).await?;
    acct.next_generation(); // ends this account's attach loops
    acct.start_failed.store(false, std::sync::atomic::Ordering::SeqCst);
    set_state(&app, &acct, SyncState::Unmounted);
    Ok(())
}

/// Brings `acct`'s daemon down: a clean unmount first, then its systemd unit if it is
/// still running. Never a lazy detach, and a busy mount is refused before anything is
/// stopped: stopping the unit alone would cut off open files and leave a dead mount.
async fn stop_daemon(acct: &Acct) -> Result<(), String> {
    let loaded = acct.mount_options.lock().unwrap().as_ref().map(|o| o.mount_point.clone());
    let mp = loaded
        .or_else(|| accounts::load_config_for(&acct.id).ok().map(|o| o.mount_point))
        .map(|p| p.to_string_lossy().into_owned());
    if let Some(mp) = mp {
        let clean = tokio::task::spawn_blocking(move || !daemon::is_fuse_mounted(&mp) || try_clean_unmount(&mp))
            .await
            .unwrap_or(false);
        if !clean {
            return Err("The mount is still in use by another program — close whatever has a file open there and try again".into());
        }
    }
    let unit = acct.unit();
    tokio::task::spawn_blocking(move || daemon::stop_service(&unit))
        .await
        .map_err(|e| e.to_string())??;
    Ok(())
}

#[tauri::command]
async fn logout(app: AppHandle, reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    let state = reg.resolve(account.as_deref())?;
    // Remove stored credentials so the next startup shows the login view.
    if let Ok(opts) = accounts::load_config_for(&state.id) {
        // The GNOME-integration plugin holds one set of credentials (the primary's).
        if state.id.is_primary() {
            let base_url = ncrs_core::notifications::base_url(&opts.url);
            nc_gnome_integration::clear_credentials(&base_url);
        }
        if let Some(user) = opts.username.as_deref() {
            if let Err(e) = ncrs_core::config::delete_password_from_keyring(user, &opts.url) {
                log::warn!("logout: keyring delete: {}", e);
            }
        }
    }
    // Clear in-memory state so remount won't reuse stale options.
    *state.mount_options.lock().unwrap() = None;
    *state.sync_state.lock().unwrap() = SyncState::Unmounted;
    *state.auth_error.lock().unwrap() = None;
    refresh_tray(&app);
    emit_for(&app, &state, "auth-cleared", ());
    Ok(())
}

#[derive(serde::Serialize)]
pub struct UserInfo {
    pub username: String,
    pub server_url: String,
    pub mount_point: String,
    /// Kept for compatibility with the field name the frontend already binds;
    /// now a `data:` URI rather than a server URL, because the webview's CSP is
    /// `img-src 'self' data:` and cannot fetch from the server.
    pub avatar_url: String,
}

#[tauri::command]
async fn get_user_info(reg: Reg<'_>, account: Option<String>) -> Result<Option<UserInfo>, String> {
    let state = reg.resolve(account.as_deref())?;
    let Some((username, base, server_url, mount_point, creds)) = ({
        let opts = state.mount_options.lock().unwrap();
        opts.as_ref().map(|o| {
            let username = o.username.clone().unwrap_or_else(|| o.log_user.clone());
            (
                username,
                ncrs_core::notifications::base_url(&o.url),
                o.url.clone(),
                o.mount_point.to_string_lossy().into_owned(),
                o.credentials().ok(),
            )
        })
    }) else {
        return Ok(None);
    };

    // Fetched off-thread: it is one small HTTP request, cached in ncrs_core, but
    // it must not block the command thread. A failure just leaves the frontend
    // showing its initials placeholder.
    let avatar_url = match creds {
        Some(creds) => {
            let (b, u) = (base.clone(), username.clone());
            tokio::task::spawn_blocking(move || {
                ncrs_core::asset_url::avatar_data_uri(&b, &creds, &u, 64)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
        }
        None => String::new(),
    };

    Ok(Some(UserInfo { avatar_url, username, server_url, mount_point }))
}

#[tauri::command]
async fn get_nc_theme(reg: Reg<'_>, account: Option<String>) -> Result<Option<ncrs_core::login_flow::ThemeColors>, String> {
    let state = reg.resolve(account.as_deref())?;
    let url = state.mount_options.lock().unwrap().as_ref().map(|o| o.url.clone());
    let Some(url) = url else { return Ok(None) };
    Ok(tokio::task::spawn_blocking(move || ncrs_core::login_flow::fetch_server_theme(&url))
        .await
        .unwrap_or(None))
}

#[tauri::command]
fn open_mount_folder(reg: Reg, account: Option<String>, app: AppHandle) -> Result<(), String> {
    let state = reg.resolve(account.as_deref())?;
    let mount = {
        let opts = state.mount_options.lock().unwrap();
        opts.as_ref().map(|o| o.mount_point.clone())
    };
    if let Some(path) = mount {
        app.opener()
            .open_path(path.to_string_lossy().as_ref(), None::<&str>)
            .ok();
    }
    Ok(())
}

#[tauri::command]
fn get_notifications(reg: Reg, account: Option<String>) -> Result<Vec<NcNotification>, String> {
    Ok(reg.resolve(account.as_deref())?.notifications.lock().unwrap().clone())
}

#[tauri::command]
fn dismiss_notification(reg: Reg, account: Option<String>, id: u64) -> Result<(), String> {
    let state = reg.resolve(account.as_deref())?;
    let opts = {
        let g = state.mount_options.lock().unwrap();
        g.clone()
    };
    if let Some(opts) = opts {
        state.notifications.lock().unwrap().retain(|n| n.notification_id != id);
        let base = ncrs_core::notifications::base_url(&opts.url);
        let creds = match opts.credentials() {
            Ok(c) => c,
            Err(e) => { log::warn!("dismiss notification: {}", e); return Ok(()); }
        };
        let http3 = ncrs_core::http3_effective(&opts);
        thread::spawn(move || {
            if let Err(e) =
                ncrs_core::notifications::dismiss_notification(&base, &creds, id, http3)
            {
                log::warn!("dismiss notification {}: {}", id, e);
            }
        });
    }
    Ok(())
}

/// Schemes `open_link` will hand to the desktop's URL handler.
///
/// This command is reachable from the webview and is called with strings that
/// originate on the server (`resourceUrl` on a unified-search hit, the login
/// flow URL). `opener`'s Tauri scope does not apply here — that only gates the
/// plugin's own JS commands, not our Rust call — so the allowlist has to live
/// in this function. Without it a compromised server could get `file://`,
/// `smb://` or any registered handler opened by having the user click a search
/// result.
const OPENABLE_SCHEMES: &[&str] = &["http", "https", "mailto"];

#[tauri::command]
fn open_link(url: String, app: AppHandle) -> Result<(), String> {
    if !is_openable_url(&url) {
        log::warn!("open_link: refusing to open {:?}", url);
        return Err("That link cannot be opened.".into());
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| {
            log::warn!("open_link: {:?}: {}", url, e);
            "Could not open the link in a browser.".into()
        })
}

fn is_openable_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => OPENABLE_SCHEMES.contains(&u.scheme()),
        Err(_) => false,
    }
}

#[tauri::command]
fn reveal_in_file_manager(path: String, app: AppHandle) -> Result<(), String> {
    // Checked before handing it over because the file manager's reaction to a
    // path that is not there is to do nothing at all, and the two ways to get
    // here with one — the mount is not up, or the file was removed on the
    // server since the search ran — are the likeliest failures, not the rarest.
    if !std::path::Path::new(&path).exists() {
        log::warn!("reveal_in_file_manager: {:?} is not present", path);
        return Err("That file is not in the mount — is your Nextcloud folder mounted?".into());
    }
    app.opener().reveal_item_in_dir(&path).map_err(|e| {
        log::warn!("reveal_in_file_manager: {:?}: {}", path, e);
        "Could not open the file manager.".into()
    })
}

#[tauri::command]
fn get_errors(reg: Reg, account: Option<String>) -> Result<Vec<SyncError>, String> {
    Ok(reg.resolve(account.as_deref())?.error_log.lock().unwrap().iter().cloned().collect())
}

#[tauri::command]
fn clear_errors(reg: Reg, account: Option<String>) -> Result<(), String> {
    reg.resolve(account.as_deref())?.error_log.lock().unwrap().clear();
    Ok(())
}

#[tauri::command]
fn dismiss_error(reg: Reg, account: Option<String>, timestamp_ms: u64) -> Result<(), String> {
    reg.resolve(account.as_deref())?.error_log.lock().unwrap().retain(|e| e.timestamp_ms != timestamp_ms);
    Ok(())
}

#[tauri::command]
fn get_transfers(reg: Reg, account: Option<String>) -> Result<Vec<TransferProgress>, String> {
    Ok(reg.resolve(account.as_deref())?.transfer_map.lock().unwrap().values().cloned().collect())
}

#[tauri::command]
fn get_pending_mutations(reg: Reg, account: Option<String>) -> Result<Vec<JournalEntry>, String> {
    Ok(reg.resolve(account.as_deref())?.journal.lock().unwrap().entries().iter().cloned().collect())
}

#[tauri::command]
fn get_conflicts(reg: Reg, account: Option<String>) -> Result<Vec<ConflictRecord>, String> {
    Ok(reg.resolve(account.as_deref())?.journal.lock().unwrap().unresolved_conflicts().into_iter().cloned().collect())
}

// The daemon owns (and persists) the conflicts; this app only mirrors them over IPC, so
// resolving must reach the daemon or the next poll brings the conflict straight back.
#[tauri::command]
async fn resolve_conflict(reg: Reg<'_>, account: Option<String>, id: u64) -> Result<(), String> {
    let state = reg.resolve(account.as_deref())?;
    state.journal.lock().unwrap().resolve_conflict(id);
    let verb = format!("RESOLVE_CONFLICT {}", id);
    let sock = state.socket();
    let _ = tokio::task::spawn_blocking(move || ipc_request(&sock, &[&verb])).await;
    Ok(())
}

#[tauri::command]
async fn clear_conflicts(reg: Reg<'_>, account: Option<String>) -> Result<(), String> {
    let state = reg.resolve(account.as_deref())?;
    state.journal.lock().unwrap().resolve_all_conflicts();
    let sock = state.socket();
    let _ = tokio::task::spawn_blocking(move || ipc_request(&sock, &["RESOLVE_ALL_CONFLICTS"])).await;
    Ok(())
}

/// Drop every locally cached file copy (except files with a pending upload) so
/// reads re-download fresh content. Returns the number of files cleared.
#[tauri::command]
async fn purge_cache(reg: Reg<'_>, account: Option<String>) -> Result<u64, String> {
    let sock = reg.resolve(account.as_deref())?.socket();
    tokio::task::spawn_blocking(move || match ipc_request(&sock, &["PURGE_CACHE"]) {
        Some(replies) => {
            let r = replies.first().map(String::as_str).unwrap_or("");
            if let Some(n) = r.strip_prefix("ok:") {
                n.parse::<u64>().map_err(|_| format!("unexpected reply: {}", r))
            } else if let Some(e) = r.strip_prefix("error:") {
                Err(e.trim().to_string())
            } else {
                Err(format!("unexpected reply: {}", r))
            }
        }
        None => Err("daemon not reachable".to_string()),
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_storage_stats(reg: Reg<'_>, account: Option<String>) -> Result<StorageStats, String> {
    let sock = reg.resolve(account.as_deref())?.socket();
    tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(&sock)
            .map_err(|e| format!("ipc connect: {}", e))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
        use std::io::{BufRead, Write};
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        writeln!(writer, "STORAGE").map_err(|e| e.to_string())?;
        let mut reader = std::io::BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_str(line.trim()).map_err(|e| format!("parse: {}", e))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn fetch_search_providers(
    reg: Reg<'_>,
    account: Option<String>,
) -> Result<Vec<SearchProvider>, String> {
    let opts = reg
        .resolve(account.as_deref())?
        .mount_options
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "not connected".to_string())?;
    let base = ncrs_core::notifications::base_url(&opts.url);
    let creds = opts.credentials()?;
    let http3 = ncrs_core::http3_effective(&opts);

    tokio::task::spawn_blocking(move || {
        ncrs_core::search::fetch_providers(&base, &creds, http3)
    })
    .await
    .map_err(|e| format!("fetch providers failed: {}", e))?
}

#[tauri::command]
async fn search_nextcloud(
    reg: Reg<'_>,
    account: Option<String>,
    term: String,
    provider_ids: Vec<String>,
) -> Result<Vec<SearchResultGroup>, String> {
    let opts = reg
        .resolve(account.as_deref())?
        .mount_options
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "not connected".to_string())?;
    let base = ncrs_core::notifications::base_url(&opts.url);
    let creds = opts.credentials()?;
    let http3 = ncrs_core::http3_effective(&opts);
    let mount_point = opts.mount_point.clone();

    let dav_url = opts.url.clone();
    let search_creds = creds.clone();

    let mut groups = tokio::task::spawn_blocking(move || {
        ncrs_core::search::search_filtered(&base, &search_creds, &term, http3, &provider_ids)
    })
    .await
    .map_err(|e| format!("search task failed: {}", e))??;

    // Not gated on `provider_id == "files"`: the URL shape is the real
    // discriminator, and it is not only the Files provider that returns file
    // hits — a `comments` hit links to the commented-on file with the very same
    // `/f/<fileid>`. A provider with neither form (calendar, contacts, settings)
    // yields nothing here and keeps its web link, which is what it wants.
    //
    // Nextcloud ≤ 27 put the containing directory in the URL; since 28 only the
    // file id is there and the path has to come from the server. Read the free
    // one first and collect the rest across every group, so the round trip is
    // one SEARCH for the whole result set rather than one per provider.
    let mut unresolved: Vec<(usize, usize, u64)> = Vec::new();
    for (gi, group) in groups.iter_mut().enumerate() {
        for (ei, entry) in group.entries.iter_mut().enumerate() {
            if let Some(dir) = extract_dir_param(&entry.resource_url) {
                let file_path = if dir == "/" {
                    format!("/{}", entry.title)
                } else {
                    format!("{}/{}", dir, entry.title)
                };
                entry.local_path = local_path_for(&mount_point, &file_path);
                if entry.local_path.is_some() {
                    continue;
                }
            }
            match extract_fileid(&entry.resource_url) {
                Some(id) => unresolved.push((gi, ei, id)),
                // Only worth reporting for the Files provider, where a hit that
                // yields no path means every file result now opens in a browser
                // instead of the file manager. Elsewhere it is just a hit that
                // was never a file.
                None if group.provider_id == "files" => log::warn!(
                    "search: no dir or fileid in {:?} — {:?} cannot be opened locally",
                    entry.resource_url,
                    entry.title,
                ),
                None => {}
            }
        }
    }

    if !unresolved.is_empty() {
        let ids: Vec<u64> = unresolved.iter().map(|(_, _, id)| *id).collect();
        let resolve_creds = creds.clone();
        let paths = tokio::task::spawn_blocking(move || {
            ncrs_core::search::resolve_fileid_paths(&dav_url, &resolve_creds, http3, &ids)
        })
        .await
        .map_err(|e| format!("fileid resolve task failed: {}", e))?;

        match paths {
            Ok(paths) => {
                for (gi, ei, id) in unresolved {
                    let entry = &mut groups[gi].entries[ei];
                    match paths.get(&id) {
                        Some(remote) => {
                            entry.local_path =
                                local_path_for(&mount_point, &remote.to_string_lossy());
                        }
                        // A hit that is not a file after all (a provider whose
                        // URL merely looked like one), or one the account can no
                        // longer see. Either way the web link still works.
                        None => log::debug!(
                            "search: fileid {} ({:?}) has no path on the server",
                            id,
                            entry.title,
                        ),
                    }
                }
            }
            Err(e) => log::warn!(
                "search: resolving file ids failed: {} — those hits open in the web UI",
                e,
            ),
        }
    }

    Ok(groups)
}

/// The plugins (Passwords, GNOME integration) hold one set of credentials for one
/// user, so they are inherently per-user and stay primary-only: they are wired to the
/// primary account in `start_ncfs_daemon` and ignore the account switcher.
#[tauri::command]
fn get_plugin_metas() -> Vec<ncrs_plugin::PluginMeta> {
    let metas = plugins::all_metas();
    log::info!("get_plugin_metas: returning {} plugin(s): {:?}", metas.len(), metas.iter().map(|m| &m.id).collect::<Vec<_>>());
    metas
}

// ── Account commands ──────────────────────────────────────────────────────────

/// Every account the GUI knows, primary first, with its current state.
#[tauri::command]
async fn list_accounts(reg: Reg<'_>) -> Result<Vec<AccountView>, String> {
    let reg = reg.inner().clone();
    tokio::task::spawn_blocking(move || collect_account_views(&reg))
        .await
        .map_err(|e| e.to_string())
}

/// A free local folder for a new account: `~/Nextcloud-<id>` (or `-2`, …).
#[tauri::command]
async fn suggest_mount_point(id: String) -> Result<String, String> {
    let id = AccountId::parse(id.trim())?;
    tokio::task::spawn_blocking(move || suggest_mount_point_for(&id).to_string_lossy().into_owned())
        .await
        .map_err(|e| e.to_string())
}

fn suggest_mount_point_for(id: &AccountId) -> std::path::PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/home"));
    if id.is_primary() {
        // Not stat'ed: it may be a live mount, and a hung one would hang the stat.
        return home.join("Nextcloud");
    }
    let taken: Vec<std::path::PathBuf> = account::configured().into_iter().filter_map(|a| a.mount_point).collect();
    accounts::suggest_mount_point(id, &home, &taken, |p| p.exists())
}

/// Starts adding a secondary account: validates the id, folder and server, opens the
/// browser for the Nextcloud login flow and returns the login URL. When the user
/// approves, `accounts/<id>.yaml` is written (0600), the app password goes to the
/// keyring, `accounts-changed` and `login-complete` fire and the account's daemon starts.
#[tauri::command]
async fn add_account(
    id: String,
    server_url: String,
    mount_point: Option<String>,
    app: AppHandle,
    reg: Reg<'_>,
) -> Result<String, String> {
    let id = AccountId::parse(id.trim())?;
    if id.is_primary() {
        return Err("'default' is the primary account — choose another name".into());
    }
    if account::config_path_for(&id).exists() {
        return Err(format!("an account named '{}' already exists", id));
    }
    begin_login(app, reg.inner().clone(), id, true, server_url, mount_point).await
}

/// Removes a secondary account: stops its daemon, unmounts it cleanly, deletes its
/// config file and keyring entry. Touches nothing of any other account. Its cache
/// is kept unless `delete_cache` is true. Refuses (changing nothing) while a program
/// still has files open on its mount.
#[tauri::command]
async fn remove_account(
    app: AppHandle,
    reg: Reg<'_>,
    account: String,
    delete_cache: Option<bool>,
) -> Result<(), String> {
    let id = AccountId::parse(account.trim())?;
    if id.is_primary() {
        return Err("the primary account cannot be removed here".into());
    }
    let acct = reg.get(id.as_str()).ok_or_else(|| format!("unknown account '{}'", id))?;
    let cfg_path = accounts::removable_config_path(&id)?;

    // What the cleanup needs, read before the config goes away.
    let (url, username, mount_point) = tokio::task::spawn_blocking({
        let p = cfg_path.clone();
        move || {
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            (
                accounts::config_scalar(&text, "url"),
                accounts::config_scalar(&text, "username"),
                accounts::config_scalar(&text, "mount_point"),
            )
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    // Stop first: if the mount is busy nothing has been deleted and the account stays as it was.
    stop_daemon(&acct).await?;

    // The config file goes first, and only once it is gone is the account marked removed:
    // if the delete fails the account must stay whole (stopped, config and keyring intact,
    // its loops still running) so the user can start it again or retry.
    let doomed = cfg_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if doomed.exists() {
            std::fs::remove_file(&doomed).map_err(|e| format!("delete {}: {}", doomed.display(), e))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    acct.next_generation();
    acct.removed.store(true, std::sync::atomic::Ordering::SeqCst);

    let wipe_cache = delete_cache.unwrap_or(false);
    let removed_id = id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let (Some(user), Some(url)) = (username.as_deref(), url.as_deref()) {
            if let Err(e) = ncrs_core::config::delete_password_from_keyring(user, url) {
                log::warn!("remove {}: keyring delete: {}", removed_id, e);
            }
        }
        if wipe_cache {
            if let (Some(url), Some(root)) = (url.as_deref(), dirs::cache_dir()) {
                if let Some(dir) = accounts::cache_dir_for_url(&root, url) {
                    if let Err(e) = std::fs::remove_dir_all(&dir) {
                        log::warn!("remove {}: cache {}: {}", removed_id, dir.display(), e);
                    }
                }
            }
        }
        // Best effort, and only an empty, unmounted directory: refuses anything else.
        if let Some(mp) = mount_point.as_deref() {
            if !daemon::is_fuse_mounted(mp) {
                let _ = std::fs::remove_dir(mp);
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;

    reg.remove(&id);
    emit_accounts(&app);
    Ok(())
}

// ── Login flow commands ───────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct ConfigStatus {
    pub needs_login: bool,
    pub server_url: Option<String>,
}

#[tauri::command]
fn get_config_status(reg: Reg, account: Option<String>) -> Result<ConfigStatus, String> {
    let acct = reg.resolve(account.as_deref())?;
    Ok(match accounts::load_config_for(&acct.id) {
        Ok(opts) => {
            if opts.credentials().is_err() {
                let server = ncrs_core::notifications::base_url(&opts.url);
                ConfigStatus { needs_login: true, server_url: Some(server) }
            } else {
                ConfigStatus { needs_login: false, server_url: None }
            }
        }
        Err(_) => ConfigStatus { needs_login: true, server_url: None },
    })
}

#[tauri::command]
fn get_config_values(reg: Reg, account: Option<String>) -> Result<ncrs_core::config::ConfigSettings, String> {
    let acct = reg.resolve(account.as_deref())?;
    Ok(match accounts::load_config_for(&acct.id) {
        Ok(opts) => ncrs_core::config::config_settings_from_opts(&opts),
        Err(_) => ncrs_core::config::ConfigSettings::default(),
    })
}

/// Writes the settings panel's fields into the account's own config file. The primary
/// goes through core's rewriter exactly as before (it writes the process's own
/// account, which in the GUI is always the primary); a secondary uses
/// [`accounts::save_settings_at`], because core's has no way to name another file.
fn save_settings_for(id: &AccountId, values: &ncrs_core::config::ConfigSettings) -> Result<(), String> {
    if id.is_primary() {
        ncrs_core::config::rewrite_config_settings(values)
    } else {
        accounts::save_settings_at(&account::config_path_for(id), values)
    }
}

#[tauri::command]
fn save_config_values(reg: Reg, account: Option<String>, values: ncrs_core::config::ConfigSettings) -> Result<(), String> {
    let acct = reg.resolve(account.as_deref())?;
    // A new folder must not collide with another account's. Login checks this; a daemon
    // would only refuse it at its next start, and under systemd keep restarting.
    if !values.mount_point.trim().is_empty() {
        let url = account::configured().into_iter().find(|a| a.id == acct.id).and_then(|a| a.url).unwrap_or_default();
        account::ensure_isolated(&acct.id, std::path::Path::new(values.mount_point.trim()), &url)?;
    }
    save_settings_for(&acct.id, &values)?;
    let sock = acct.socket();
    // The walker limit, the streamed-upload settings and server locks apply live;
    // everything else takes effect on remount.
    let limit = format!(
        "WALKER_LIMIT {} {}",
        if values.walker_rate_limit { "on" } else { "off" },
        values.walker_listings_per_sec,
    );
    let stream = format!(
        "STREAM_UPLOADS {} {} {}",
        if values.stream_uploads { "on" } else { "off" },
        values.stream_upload_threshold_mb,
        values.stream_disk_reserve_mb,
    );
    let locks = format!("SERVER_LOCKS {}", if values.honor_server_locks { "on" } else { "off" });
    let app_locks = format!("APP_LOCKS {}", if values.app_lock_files { "on" } else { "off" });
    for verb in [limit, stream, locks, app_locks] {
        if ipc_request(&sock, &[verb.as_str()]).is_none() {
            log::debug!("{} saved; no daemon to forward it to right now", verb);
        }
    }
    Ok(())
}

/// Toggle kernel FUSE_PASSTHROUGH live, without a remount. Persists the choice
/// (so it's also the default next time ncrs mounts) and, if a daemon is
/// currently running — attached or embedded in this process, the IPC socket
/// exists either way — forwards it immediately over IPC.
#[tauri::command]
fn set_passthrough_enabled(reg: Reg, account: Option<String>, enabled: bool) -> Result<(), String> {
    let acct = reg.resolve(account.as_deref())?;
    let mut settings = accounts::load_config_for(&acct.id)
        .map(|opts| ncrs_core::config::config_settings_from_opts(&opts))
        .unwrap_or_default();
    settings.fuse_passthrough = enabled;
    save_settings_for(&acct.id, &settings)?;

    let verb = if enabled { "PASSTHROUGH_ON" } else { "PASSTHROUGH_OFF" };
    if ipc_request(&acct.socket(), &[verb]).is_none() {
        log::warn!("could not forward {} to the {} daemon (not running?)", verb, acct.id);
    }
    Ok(())
}

/// "on"/"off" (the live toggle) and "capable"/"unavailable" (whether a
/// passthrough open has actually succeeded this session), joined with ':'.
/// None when no daemon is currently reachable over IPC.
#[tauri::command]
fn get_passthrough_status(reg: Reg, account: Option<String>) -> Result<Option<String>, String> {
    let acct = reg.resolve(account.as_deref())?;
    Ok(ipc_request(&acct.socket(), &["PASSTHROUGH_STATUS"]).and_then(|r| r.into_iter().next()))
}

/// One file-browser profile as reported by the service's `INTEGRATIONS` verb.
/// The service owns detection and every side effect; the GUI only lists
/// profiles and flips their mode. (Desktop integration is machine-wide state, so
/// every account's daemon reports the same list.)
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug)]
pub struct Integration {
    pub id: String,
    /// "toolkit" (GIO, KIO) | "browser" (Nautilus, Dolphin, …)
    #[serde(default)]
    pub kind: String,
    pub name: String,
    pub summary: String,
    pub installed: bool,
    /// "auto" | "on" | "off"
    pub mode: String,
    pub enabled: bool,
    /// Toolkit profiles this browser keeps enabled.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Enabled browsers keeping this toolkit on regardless of its own mode.
    #[serde(default)]
    pub required_by: Vec<String>,
    #[serde(default)]
    pub adapter_client_ids: Vec<String>,
    pub adapter_installed: bool,
    #[serde(default)]
    pub adapter_needs_package: Option<String>,
    pub adapter_connected: bool,
}

/// List file-browser profiles. `Ok(None)` when the daemon predates the
/// `INTEGRATIONS` verb (it replies `unknown`), so the UI can ask for an update
/// instead of showing an error.
#[tauri::command]
async fn list_integrations(reg: Reg<'_>, account: Option<String>) -> Result<Option<Vec<Integration>>, String> {
    let sock = reg.resolve(account.as_deref())?.socket();
    tokio::task::spawn_blocking(move || match ipc_request(&sock, &["INTEGRATIONS"]) {
        Some(replies) => {
            let r = replies.first().map(String::as_str).unwrap_or("");
            if r == "unknown" {
                Ok(None)
            } else if let Some(e) = r.strip_prefix("error:") {
                Err(e.trim().to_string())
            } else {
                serde_json::from_str(r).map(Some).map_err(|e| format!("unexpected reply: {}", e))
            }
        }
        None => Err("daemon not reachable".to_string()),
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Set a profile's mode: "on"/"off" override detection, "auto" follows it.
#[tauri::command]
async fn set_integration(reg: Reg<'_>, account: Option<String>, id: String, mode: String) -> Result<(), String> {
    if !matches!(mode.as_str(), "on" | "off" | "auto") {
        return Err(format!("invalid mode: {}", mode));
    }
    // The verb is whitespace-delimited; an id with spaces would be misparsed.
    if id.is_empty() || id.contains(char::is_whitespace) {
        return Err(format!("invalid profile id: {:?}", id));
    }
    let sock = reg.resolve(account.as_deref())?.socket();
    tokio::task::spawn_blocking(move || {
        match ipc_request(&sock, &[&format!("INTEGRATION_SET {} {}", id, mode)]) {
            Some(replies) => {
                let r = replies.first().map(String::as_str).unwrap_or("");
                if r == "ok" {
                    Ok(())
                } else if r == "unknown" {
                    Err("Update the ncrs service to manage file browsers".to_string())
                } else if let Some(e) = r.strip_prefix("error:") {
                    Err(e.trim().to_string())
                } else {
                    Err(format!("unexpected reply: {}", r))
                }
            }
            None => Err("daemon not reachable".to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[derive(serde::Serialize, Clone)]
pub struct LoginComplete {
    pub account: String,
    pub server: String,
    pub login_name: String,
}

/// Initialise the Nextcloud Login Flow v2 for an existing account (the primary by
/// default), open the browser, and start a background poll loop. Returns the login
/// URL so the frontend can show a fallback link in case the browser didn't open.
#[tauri::command]
async fn start_login_flow(
    server_url: String,
    mount_point: Option<String>,
    account: Option<String>,
    app: AppHandle,
    reg: Reg<'_>,
) -> Result<String, String> {
    let id = accounts::account_arg(account.as_deref())?;
    begin_login(app, reg.inner().clone(), id, false, server_url, mount_point).await
}

/// Stops waiting for the browser to approve a login (the form's Cancel button).
#[tauri::command]
fn cancel_login_flow(reg: Reg) {
    reg.login_flow_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The shared login flow behind `start_login_flow` (sign in / re-login of `id`) and
/// `add_account` (`adding`: `id` is a new secondary account).
async fn begin_login(
    app: AppHandle,
    reg: Arc<Registry>,
    id: AccountId,
    adding: bool,
    server_url: String,
    mount_point: Option<String>,
) -> Result<String, String> {
    // Cancel any previous poll that might still be running.
    reg.login_flow_cancel.store(true, std::sync::atomic::Ordering::Relaxed);

    let server = server_url.trim().trim_end_matches('/').to_string();
    if server.is_empty() {
        return Err("Server URL must not be empty".into());
    }
    // A re-login (no folder field shown) keeps the configured mount point.
    let mount_point = match mount_point {
        Some(mp) => {
            let mp = mp.trim().to_string();
            if !mp.starts_with('/') {
                return Err("Enter an absolute path for the local folder, e.g. /home/user/ncrs".into());
            }
            if path_exists(mp.clone()).await {
                return Err(format!("{} already exists — choose a new folder", mp));
            }
            mp
        }
        None if adding => {
            let i = id.clone();
            tokio::task::spawn_blocking(move || suggest_mount_point_for(&i).to_string_lossy().into_owned())
                .await
                .map_err(|e| e.to_string())?
        }
        // No folder sent but none configured either (the form sent before it
        // learned it should show the field): refuse rather than write an
        // empty mount_point the daemon can't use.
        None => configured_mount_point(&id)
            .ok_or_else(|| "Choose a local folder for your files first".to_string())?,
    };

    // Before the browser opens: another account must not already use (or nest
    // with) this folder. The server URL is checked once the login names the user.
    tokio::task::spawn_blocking({
        let (i, mp) = (id.clone(), mount_point.clone());
        move || account::ensure_isolated(&i, std::path::Path::new(&mp), "")
    })
    .await
    .map_err(|e| format!("task error: {}", e))??;

    let init = tokio::task::spawn_blocking({
        let s = server.clone();
        move || ncrs_core::login_flow::init_login_flow(&s)
    })
    .await
    .map_err(|e| format!("task error: {}", e))??;

    // Open the browser so the user can authorise this app.
    if let Err(e) = app.opener().open_url(&init.login_url, None::<&str>) {
        log::warn!("could not open browser for login flow: {}", e);
    }

    let login_url = init.login_url.clone();
    let poll_endpoint = init.poll_endpoint.clone();
    let poll_token = init.poll_token.clone();

    // Reset cancel flag for the new loop.
    reg.login_flow_cancel.store(false, std::sync::atomic::Ordering::Relaxed);
    let cancel = reg.login_flow_cancel.clone();

    spawn(async move {
        const POLL_INTERVAL_SECS: u64 = 2;
        const TIMEOUT_SECS: u64 = 300; // 5 minutes
        let max_iters = TIMEOUT_SECS / POLL_INTERVAL_SECS;
        let fail = |app: &AppHandle, msg: String| {
            app.emit("login-error", AccountEvent { account: id.to_string(), payload: msg }).ok();
        };

        for _ in 0..max_iters {
            sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                log::info!("login flow poll cancelled");
                return;
            }

            let ep = poll_endpoint.clone();
            let tok = poll_token.clone();
            let result = tokio::task::spawn_blocking(move || {
                ncrs_core::login_flow::poll_login_flow(&ep, &tok)
            })
            .await;

            match result {
                Ok(Ok(Some(creds))) => {
                    log::info!("login flow succeeded for {} ({})", creds.login_name, id);

                    if let Err(e) = ncrs_core::login_flow::validate_login_server(&creds.server, &server) {
                        log::error!("refusing login: {}", e);
                        fail(&app, e);
                        return;
                    }

                    // The cache dir follows the server URL, so two accounts on the same
                    // URL would share one: refused here, before anything is stored.
                    let webdav = ncrs_core::login_flow::webdav_url(&creds.server, &creds.login_name);
                    let isolated = tokio::task::spawn_blocking({
                        let (i, mp) = (id.clone(), mount_point.clone());
                        move || account::ensure_isolated(&i, std::path::Path::new(&mp), &webdav)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    if let Err(e) = isolated {
                        log::error!("refusing login: {}", e);
                        fail(&app, e);
                        return;
                    }

                    if let Err(e) = write_config_from_login(&id, &creds, &mount_point) {
                        log::error!("failed to write config after login: {}", e);
                        fail(&app, e);
                        return;
                    }

                    let acct = reg.ensure(&id);
                    emit_accounts(&app);
                    app.emit(
                        "login-complete",
                        AccountEvent {
                            account: id.to_string(),
                            payload: LoginComplete {
                                account: id.to_string(),
                                server: creds.server.clone(),
                                login_name: creds.login_name.clone(),
                            },
                        },
                    )
                    .ok();

                    // Start the mount/daemon now that credentials are saved.
                    acct.user_start.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = spawn(start_ncfs_daemon(app.clone(), acct));
                    return;
                }
                Ok(Ok(None)) => {} // Not authorised yet, keep polling.
                Ok(Err(e)) => {
                    log::warn!("login flow poll error: {}", e);
                    // Non-fatal network hiccup — keep polling.
                }
                Err(e) => {
                    log::error!("login flow poll task panic: {}", e);
                    return;
                }
            }
        }

        log::warn!("login flow timed out after {} seconds", TIMEOUT_SECS);
        fail(&app, "Login timed out. Please try again.".into());
    });

    Ok(login_url)
}

/// Off the main thread: the form calls this per keystroke on a user-typed
/// path, which may lie under a slow or hung mount.
#[tauri::command]
async fn path_exists(path: String) -> bool {
    tokio::task::spawn_blocking(move || std::path::Path::new(&path).exists())
        .await
        .unwrap_or(false)
}

fn configured_mount_point(id: &AccountId) -> Option<String> {
    accounts::load_config_for(id)
        .ok()
        .map(|o| o.mount_point.to_string_lossy().into_owned())
        .filter(|mp| !mp.is_empty())
}

/// The folder field for the sign-in form: None when a mount point is already
/// configured (a re-login keeps it), else the suggested folder (`~/Nextcloud`, or
/// `~/Nextcloud-<id>` for a secondary). The form refuses a folder that already
/// exists — it may be another sync client's (the official Nextcloud client also
/// defaults to ~/Nextcloud).
#[tauri::command]
fn setup_mount_point(reg: Reg, account: Option<String>) -> Result<Option<String>, String> {
    let acct = reg.resolve(account.as_deref())?;
    Ok(match configured_mount_point(&acct.id) {
        Some(_) => None,
        None if acct.id.is_primary() => Some(ncrs_core::config::ConfigSettings::default().mount_point),
        None => Some(suggest_mount_point_for(&acct.id).to_string_lossy().into_owned()),
    })
}

fn write_config_from_login(
    id: &AccountId,
    creds: &ncrs_core::login_flow::LoginResult,
    mount_point: &str,
) -> Result<(), String> {
    let webdav_url = ncrs_core::login_flow::webdav_url(&creds.server, &creds.login_name);

    // Save the app password to the system keyring — not to the config file.
    ncrs_core::config::save_password_to_keyring(
        &creds.login_name,
        &webdav_url,
        &creds.app_password,
    )?;

    // No password field — credentials live in the keyring. Owner-only, via the shared
    // helper rather than a local `fs::write`: this file names the server and account.
    let path = account::config_path_for(id);
    accounts::write_account_config(&path, &accounts::login_config_text(&webdav_url, &creds.login_name, mount_point))?;
    log::info!("config written to {}", path.display());
    Ok(())
}

/// A search hit's path inside the mount, in the string form the webview and
/// `reveal_in_file_manager` use. See [`ncrs_core::mount_local_path`] for why
/// server-supplied paths are constrained rather than joined directly.
fn local_path_for(mount_point: &std::path::Path, remote_path: &str) -> Option<String> {
    ncrs_core::mount_local_path(mount_point, remote_path)
        .map(|p| p.to_string_lossy().into_owned())
}

/// The file id in a Nextcloud ≥ 28 file hit (`…/index.php/f/1234`), or in the
/// `?fileid=` form the Files app also emits.
///
/// The `f`/`files` segment is required: without it any hit whose URL happens to
/// end in a number would be read as a file id and resolved against the server.
fn extract_fileid(url: &str) -> Option<u64> {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    if let Some(query) = query {
        if let Some(id) = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("fileid="))
            .and_then(|v| v.parse().ok())
        {
            return Some(id);
        }
    }
    let mut segments = path.trim_end_matches('/').rsplit('/');
    let last = segments.next()?;
    match segments.next()? {
        "f" | "files" => last.parse().ok(),
        _ => None,
    }
}

fn extract_dir_param(url: &str) -> Option<String> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("dir=") {
            let decoded = val.replace("+", " ");
            let mut out = Vec::new();
            let bytes = decoded.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() {
                    if let Ok(byte) = u8::from_str_radix(
                        std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                        16,
                    ) {
                        out.push(byte);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            return Some(String::from_utf8_lossy(&out).into_owned());
        }
    }
    None
}

// ── Tray helpers ──────────────────────────────────────────────────────────────

type TrayMenu = tauri::menu::Menu<tauri_runtime_wry::Wry<EventLoopMessage>>;

/// The one tray menu: Open, one Pause/Remount entry per account, the plugins' items, and the
/// two ways out: close the icon only, or disconnect every account and exit.
fn build_tray_menu(app: &AppHandle, accounts: &[tray::TrayAccount]) -> Result<TrayMenu, tauri::Error> {
    let about_i = MenuItem::with_id(app, "about", "Open ncRS", true, None::<&str>)?;
    let close_i = MenuItem::with_id(app, "close", "Close tray icon (keep syncing)", true, None::<&str>)?;
    let disconnect_i = MenuItem::with_id(app, "disconnect", "Disconnect and exit", true, None::<&str>)?;

    let mut builder = MenuBuilder::new(app)
        .id("tray-menu")
        .item(&about_i);

    for entry in tray::account_entries(accounts) {
        let item = MenuItem::with_id(app, entry.id, entry.label, entry.enabled, None::<&str>)?;
        builder = builder.item(&item);
    }

    let plugin_items = plugins::all_tray_items(app)?;
    log::info!("tray menu: {} plugin item(s)", plugin_items.len());
    if !plugin_items.is_empty() {
        builder = builder.separator();
        for item in &plugin_items {
            builder = builder.item(item);
        }
    }

    builder
        .separator()
        .item(&close_i)
        .item(&disconnect_i)
        .build()
}

fn tray_accounts(reg: &Registry) -> Vec<tray::TrayAccount> {
    reg.all()
        .iter()
        .map(|a| tray::TrayAccount { id: a.id.clone(), name: a.display_name(), state: a.current_state(), start_failed: a.start_failed.load(std::sync::atomic::Ordering::SeqCst) })
        .collect()
}

/// Re-renders the single tray icon and menu from every account's state: the icon is
/// the worst state of all of them.
fn refresh_tray(app: &AppHandle) {
    let reg = app.state::<Arc<Registry>>();
    let Some(tray_id) = reg.tray_id.lock().unwrap().clone() else { return };
    let Some(tray) = app.tray_by_id(&tray_id) else { return };
    let accounts = tray_accounts(&reg);
    let icon = tray::aggregate(accounts.iter().map(|a| &a.state));
    let _ = tray.set_icon(Some(load_icon(icon)));
    if let Ok(menu) = build_tray_menu(app, &accounts) {
        let _ = tray.set_menu(Some(menu));
    }
}

// Icons are embedded at compile time; the installed binary must not depend
// on the build machine's checkout path (CARGO_MANIFEST_DIR).
fn load_icon(kind: TrayIcon) -> Image<'static> {
    static ICONS: [std::sync::OnceLock<Image<'static>>; 5] = [const { std::sync::OnceLock::new() }; 5];
    let (slot, bytes): (usize, &'static [u8]) = match kind {
        TrayIcon::Idle => (0, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/tray_icon.idle.png"))),
        TrayIcon::Paused => (1, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/tray_icon.paused.png"))),
        TrayIcon::Syncing => (2, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/tray_icon.syncing.png"))),
        TrayIcon::Error => (3, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/tray_icon.error.png"))),
        TrayIcon::Warning => (4, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/tray_icon.warning.png"))),
    };
    ICONS[slot]
        .get_or_init(|| Image::from_bytes(bytes).expect("embedded tray icon is valid PNG"))
        .clone()
}

fn open_main_window(app: &AppHandle) {
    ncrs_plugin::open_main_window(app);
}

/// Tray Pause/Resume for one account.
fn toggle_pause(app: &AppHandle, acct: &Acct) {
    let new_state = {
        let mut state = acct.sync_state.lock().unwrap();
        *state = if *state == SyncState::Paused {
            SyncState::Idle
        } else {
            SyncState::Paused
        };
        state.clone()
    };

    acct.paused.store(
        new_state == SyncState::Paused,
        std::sync::atomic::Ordering::Relaxed,
    );

    // The daemon always runs out-of-process now (spawned by us or
    // owned externally) — forward the toggle over IPC either way;
    // the subscribe/poll loop mirrors the confirmed state back.
    {
        let verb = if new_state == SyncState::Paused { "PAUSE" } else { "RESUME" };
        let sock = acct.socket();
        thread::spawn(move || {
            if ipc_request(&sock, &[verb]).is_none() {
                log::warn!("could not forward {} to ncrs daemon", verb);
            }
        });
    }

    let paused = new_state == SyncState::Paused;
    let body = match (acct.id.is_primary() && app.state::<Arc<Registry>>().all().len() == 1, paused) {
        (true, true) => "Sync paused".to_string(),
        (true, false) => "Sync resumed".to_string(),
        (false, true) => format!("{}: sync paused", acct.display_name()),
        (false, false) => format!("{}: sync resumed", acct.display_name()),
    };
    app.notification().builder().title("NCRS Sync Status").body(body).show().ok();

    emit_state(app, acct, new_state.to_string());
}

// ── Main entry point ──────────────────────────────────────────────────────────


// ── Shutdown and second-launch diagnostics ────────────────────────────────────

/// Set by the SIGTERM/SIGINT handler; polled by the shutdown watcher thread.
static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Async-signal-safe: stores a flag and nothing else.
extern "C" fn on_terminate(_sig: libc::c_int) {
    TERMINATE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Unmounts on SIGTERM/SIGINT instead of dying with the mount still attached.
///
/// Without this, `systemctl --user stop`, a logout, or a plain `kill` left
/// `~/Nextcloud` as a dead (ENOTCONN) mount until the next start — recoverable,
/// since `prepare_mount_point` detaches a stale mount when it comes back up, but
/// until then every `ls` in the user's home tree trips over it.
fn install_shutdown_handlers(reg: Arc<Registry>) {
    unsafe {
        libc::signal(libc::SIGTERM, on_terminate as *const () as usize);
        libc::signal(libc::SIGINT, on_terminate as *const () as usize);
    }
    thread::spawn(move || {
        while !TERMINATE.load(std::sync::atomic::Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200));
        }
        log::info!("received termination signal — unmounting before exit");
        for acct in reg.all() {
            graceful_unmount(&acct);
        }
        std::process::exit(0);
    });
}

/// The signal-shutdown unmount. One account at a time: a busy
/// mount of one never keeps another from being left in order.
fn graceful_unmount(acct: &AccountState) {
    // Attach mode (or the account's systemd unit): the mount belongs to a daemon
    // that is not ours to tear down, and it keeps running after the GUI quits.
    if acct.attached.load(std::sync::atomic::Ordering::Relaxed) {
        log::info!("shutdown: leaving {}'s daemon and mount untouched", acct.id);
        return;
    }
    let mount_point = acct
        .mount_options
        .lock()
        .ok()
        .and_then(|o| o.as_ref().map(|o| o.mount_point.to_string_lossy().to_string()));
    if let Some(mp) = mount_point {
        log::info!("shutdown: unmounting {} ({})", mp, acct.id);
        // Deliberately not a lazy detach — same reasoning as try_clean_unmount:
        // a busy mount is better left dying with the process (the next start
        // detaches it) than freed while still in use.
        if try_clean_unmount(&mp) {
            let _ = std::fs::remove_dir(&mp);
        }
    }
}

/// Whether another ncRS instance is already serving the primary IPC socket.
///
/// `tauri-plugin-single-instance` handles the handoff by calling
/// `std::process::exit(0)` in the *second* process — correct, but it prints
/// nothing, so a launch that appears to do nothing at all is impossible to
/// diagnose from a terminal. Detect the same condition ourselves first, purely
/// so we can say what happened.
fn running_instance_socket() -> Option<String> {
    let sock = account::socket_path_for(&AccountId::primary());
    // Existence alone is not enough: a killed instance can leave the path
    // behind. Only a socket that still accepts a connection means "running".
    match std::os::unix::net::UnixStream::connect(&sock) {
        Ok(_) => Some(sock.to_string_lossy().into_owned()),
        Err(_) => None,
    }
}

/// Notices accounts added or removed behind the GUI's back (a config file dropped
/// in, deleted, or written by `ncrs-ctl`/another tool) and keeps the registry, the
/// switcher and the tray in step. Cheap: a directory listing every 15 s.
fn spawn_account_watcher(app: AppHandle, reg: Arc<Registry>) {
    spawn(async move {
        loop {
            sleep(Duration::from_secs(15)).await;
            let r2 = reg.clone();
            let ids = tokio::task::spawn_blocking(move || {
                let mut ids: Vec<AccountId> = account::configured().into_iter().map(|a| a.id).collect();
                // A listing that failed (or raced a write) must not read as "account
                // gone": an existing account is only dropped when its file is.
                for a in r2.all() {
                    if !a.id.is_primary() && !ids.contains(&a.id) && account::config_path_for(&a.id).is_file() {
                        ids.push(a.id.clone());
                    }
                }
                ids
            })
            .await
            .unwrap_or_default();
            let changed = reg.sync(&ids);
            if changed.is_empty() {
                continue;
            }
            for gone in &changed.removed {
                gone.next_generation();
            }
            emit_accounts(&app);
            for added in changed.added {
                spawn(start_ncfs_daemon(app.clone(), added));
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Say something before the single-instance plugin exits this process, so a
    // second launch is not a silent no-op.
    if let Some(sock) = running_instance_socket() {
        eprintln!(
            "ncRS is already running (IPC socket {sock}) — focusing the existing \
             window instead of starting a second daemon."
        );
    }

    // Logging is handled by tauri-plugin-log (see plugin registration below).
    let registry = Arc::new(Registry::new());
    registry.sync(&account::configured().into_iter().map(|a| a.id).collect::<Vec<_>>());
    install_shutdown_handlers(registry.clone());
    let registry_setup = registry.clone();
    let registry_menu = registry.clone();

    tauri::Builder::default()
        // Serves the built-in "interface failed to load" page. Registered here
        // rather than shipped in the frontend bundle because the page has to be
        // reachable precisely when the frontend is not.
        .register_uri_scheme_protocol(ncrs_plugin::ERROR_SCHEME, |_ctx, _req| {
            tauri::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .body(ncrs_plugin::load_error_page().into_bytes())
                .unwrap_or_else(|_| {
                    tauri::http::Response::new(b"interface failed to load".to_vec())
                })
        })
        // Must be the first plugin: a second launch (e.g. the app-menu entry
        // while the autostarted instance runs) would spawn a second daemon
        // that steals the FUSE mount — surface the existing window instead.
        // One GUI process serves every account, so one guard covers them all.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main_window(app);
        }))
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        // The overlay is sized before it is shown, but on Wayland the monitor
        // (and its scale) is only knowable once the surface maps — re-fit when
        // the compositor reports the real scale factor.
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::ScaleFactorChanged { .. })
                && window.label() == "main"
            {
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    ncrs_plugin::fit_overlay_to_monitor(&w);
                }
            }
        })
        .manage(registry)
        .invoke_handler(tauri::generate_handler![
            close_window,
            get_config_status,
            start_login_flow,
            cancel_login_flow,
            path_exists,
            setup_mount_point,
            suggest_mount_point,
            list_accounts,
            add_account,
            remove_account,
            start_account,
            stop_account,
            restart_account,
            get_sync_state,
            get_user_info,
            get_nc_theme,
            open_mount_folder,
            get_notifications,
            dismiss_notification,
            open_link,
            reveal_in_file_manager,
            get_errors,
            clear_errors,
            dismiss_error,
            get_transfers,
            get_pending_mutations,
            get_conflicts,
            resolve_conflict,
            clear_conflicts,
            purge_cache,
            fetch_search_providers,
            search_nextcloud,
            get_storage_stats,
            get_plugin_metas,
            remount,
            logout,
            get_config_values,
            save_config_values,
            set_passthrough_enabled,
            get_passthrough_status,
            list_integrations,
            set_integration,
            get_app_version,
            nc_passwords::commands::nc_passwords_connect,
            nc_passwords::commands::nc_passwords_disconnect,
            nc_passwords::commands::nc_passwords_is_connected,
            nc_passwords::commands::nc_passwords_list,
            nc_passwords::commands::nc_passwords_show,
            nc_passwords::commands::nc_passwords_search,
            nc_passwords::commands::nc_passwords_create,
            nc_passwords::commands::nc_passwords_delete,
            nc_passwords::commands::nc_passwords_folders,
            nc_passwords::commands::nc_passwords_tags,
            nc_passwords::commands::nc_passwords_favicon_url,
        ])
        .setup(move |app| {
            nc_passwords::setup(app.handle());
            log::info!("plugin setup done: nc_passwords");
            nc_gnome_integration::setup(app.handle());
            log::info!("plugin setup done: nc_gnome_integration");
            // Every configured account (the primary always, configured or not: a
            // fresh install signs in as the primary) gets attached or started.
            for acct in registry_setup.all() {
                spawn(start_ncfs_daemon(app.handle().clone(), acct));
            }

            let accounts = tray_accounts(&registry_setup);
            let menu = build_tray_menu(app.handle(), &accounts)?;
            let icon = load_icon(tray::aggregate(accounts.iter().map(|a| &a.state)));

            let tray = TrayIconBuilder::new()
                .menu(&menu)
                .icon(icon)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        open_main_window(tray.app_handle());
                    }
                })
                .build(app)
                .unwrap();

            registry_setup.tray_id.lock().unwrap().replace(tray.id().clone());
            spawn_account_watcher(app.handle().clone(), registry_setup.clone());
            upgrade::watch(app.handle().clone());

            Ok(())
        })
        .on_window_event(|_app, _event| {
            // Let the window close normally when dismissed: closing destroys the
            // WebKitGTK webview and frees its idle CPU/memory. The ExitRequested
            // handler in `run` keeps the tray-only process alive with no windows,
            // and open_main_window rebuilds the webview when reopened.
        })
        .on_menu_event(move |app, event| {
            let id = event.id.as_ref();
            if id == "about" {
                open_main_window(app);
            } else if id == "close" {
                // Daemons and mounts are left as they are, ours or not; the next
                // start attaches to them.
                app.exit(0);
            } else if id == "disconnect" {
                spawn(disconnect_and_exit(app.clone(), registry_menu.clone()));
            } else if let Some((action, account_id)) = tray::parse_menu_id(id) {
                let Some(acct) = registry_menu.get(account_id.as_str()) else { return };
                match action {
                    TrayAction::Pause => toggle_pause(app, &acct),
                    TrayAction::Remount => {
                        if !matches!(acct.current_state(), SyncState::Unmounted | SyncState::Error(_)) {
                            return;
                        }
                        begin_start(app, &acct);
                    }
                }
            } else {
                plugins::handle_plugin_tray_event(app, id);
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| {
            // Closing the window to the tray destroys the last webview, which
            // would otherwise exit the app and kill the tray icon. Keep the
            // process alive on a window-driven exit (code == None); a real quit
            // comes from the tray "Exit" item via app.exit() (code == Some) and
            // is allowed through.
            if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}

/// Why the daemon can't mount `opts.mount_point`, if it can't. Each message
/// starts with "mount folder", which the status bar keys its Settings button on.
fn mount_folder_problem(opts: &MountOptions) -> Option<String> {
    if opts.mount_point.as_os_str().is_empty() {
        Some("mount folder not set — choose one in Settings".into())
    } else if ncrs_core::mount_point_occupied(&opts.mount_point, &opts.url) {
        Some(format!(
            "mount folder occupied: {} already has files in it — choose another folder in Settings",
            opts.mount_point.display()
        ))
    } else {
        None
    }
}

/// Clears `starting` however `start_ncfs_daemon` returns.
struct StartingGuard<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Attach to the account's daemon, starting one if none answers, then keep mirroring
/// its state. Runs per account and per (re)start; a second call while one is in
/// progress for the same account does nothing.
async fn start_ncfs_daemon(app: AppHandle, state: Acct) -> Result<(), ()> {
    if state.starting.swap(true, std::sync::atomic::Ordering::SeqCst) {
        log::info!("{}: start already in progress", state.id);
        return Ok(());
    }
    let _starting = StartingGuard(&state.starting);
    let generation = state.next_generation();
    let by_user = state.user_start.swap(false, std::sync::atomic::Ordering::SeqCst);
    state.start_failed.store(false, std::sync::atomic::Ordering::SeqCst);
    sleep(Duration::from_millis(500)).await;
    let sock = state.socket();

    let opts = match accounts::load_config_for(&state.id) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("ncrs config error ({}): {}", state.id, e);
            // A fresh install has no config yet and signs in from the UI: say nothing for
            // a missing file, only for one that exists but cannot be used.
            if by_user {
                report_start_failure(&app, &state, format!("configuration: {}", e), true);
            } else if account::config_path_for(&state.id).exists() {
                app.notification()
                    .builder()
                    .title("ncRS: configuration missing")
                    .body(&e)
                    .show()
                    .ok();
            }
            return Ok(());
        }
    };

    *state.mount_options.lock().unwrap() = Some(opts.clone());
    emit_for(&app, &state, "mount-ready", ());
    refresh_tray(&app);

    // The plugins hold one set of credentials, for the primary account only.
    if state.id.is_primary() {
        let base_url = ncrs_core::notifications::base_url(&opts.url);
        let user = opts.username.clone().unwrap_or_default();
        let pass = opts.password.clone().unwrap_or_default();
        nc_passwords::set_credentials(&app, &base_url, &user, &pass);
        nc_gnome_integration::set_credentials(&base_url, &user, &pass);
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    state.attached.store(false, std::sync::atomic::Ordering::Relaxed);
    let external_daemon = tokio::task::spawn_blocking({
        let sock = sock.clone();
        move || ipc_request(&sock, &["STATE"])
    })
    .await
    .ok()
    .flatten()
    .is_some();

    if external_daemon {
        // Another daemon (e.g. the ncrs systemd user service) already owns
        // the mount — mark it as not ours to tear down, then attach like any
        // other daemon below.
        log::info!("existing ncrs daemon for {} detected — attaching via IPC", state.id);
        state.attached.store(true, std::sync::atomic::Ordering::Relaxed);
    } else if let Some(msg) = {
        // Off the runtime and bounded: the check stats the mount point, which
        // blocks if a hung daemon still holds a FUSE mount there. On timeout
        // let the daemon start and report it. A clash with another account's
        // mount point or cache is reported the same way (the daemon would refuse
        // it too, with the reason only in its own log).
        let o = opts.clone();
        let id = state.id.clone();
        tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                account::ensure_isolated(&id, &o.mount_point, &o.url)
                    .err()
                    .map(|e| format!("mount folder: {}", e))
                    .or_else(|| mount_folder_problem(&o))
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
    } {
        // The daemon would refuse this folder and exit with the reason only in
        // its own log — say it here instead.
        report_start_failure(&app, &state, msg, by_user);
        let _ = shutdown_tx.send(true);
        return Ok(());
    } else {
        // No daemon owns the mount yet — spawn one and attach to it the same
        // way. The FUSE loop never runs in this process: the daemon owns the
        // mount and spawns the `ncrs-passthrough` helper — the only file the
        // packages grant CAP_SYS_ADMIN — for kernel FUSE_PASSTHROUGH, so
        // spawning `ncrs` here rather than calling mount_ncfs() in-process
        // keeps the GUI a peer IPC client of the service.
        let ncrs_bin = ncrs_binary_path();
        log::info!("no ncrs daemon found for {} — spawning {}", state.id, ncrs_bin.display());
        let spawn_id = state.id.clone();
        match tokio::task::spawn_blocking(move || spawn_ncrs_daemon(&ncrs_bin, &spawn_id, by_user))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        {
            // systemd owns it now: quitting the GUI must leave it (and its mount) running.
            Ok(DaemonStart::Service) => {
                state.attached.store(true, std::sync::atomic::Ordering::Relaxed);
                spawn(watch_unit_start(app.clone(), state.clone(), generation, by_user));
            }
            Ok(DaemonStart::Child(mut child)) => {
                // Reaped on its own thread so it never lingers as a zombie;
                // watch_child says why when it ends without being asked to.
                let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
                thread::spawn(move || match child.wait() {
                    Ok(status) => {
                        log::info!("ncrs daemon exited: {}", status);
                        let _ = exit_tx.send(status);
                    }
                    Err(e) => log::warn!("ncrs daemon wait() failed: {}", e),
                });
                spawn(watch_child(app.clone(), state.clone(), generation, by_user, exit_rx));
            }
            Err(e) => {
                report_start_failure(&app, &state, format!("failed to start ncrs: {}", e), by_user);
                let _ = shutdown_tx.send(true);
                return Ok(());
            }
        }
        // Give the daemon a moment to open its IPC socket before attaching —
        // attached_subscribe_loop already retries/backs off on its own, but a
        // short poll here avoids logging spurious "disconnected" noise on the
        // very first attempt.
        for _ in 0..50 {
            let s = sock.clone();
            let up = tokio::task::spawn_blocking(move || ipc_request(&s, &["STATE"]).is_some()).await.unwrap_or(false);
            if up {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    spawn(attached_subscribe_loop(app.clone(), state.clone(), generation, shutdown_tx));

    // Notification polling — async on Tokio runtime, no dedicated OS thread
    match opts.credentials() {
        Err(e) => log::warn!("notification polling disabled: credentials unavailable: {}", e),
        Ok(mut poll_creds) => {
            let poll_state = state.clone();
            let poll_app = app.clone();
            let poll_url = opts.url.clone();
            let poll_opts = opts.clone();
            let notif_shutdown = shutdown_rx.clone();
            log::info!("notification polling starting for {} ({})", ncrs_core::notifications::base_url(&poll_url), poll_state.id);
            spawn(async move {
                let base = ncrs_core::notifications::base_url(&poll_url);
                // Ids already on screen; None until the first fetch sets the
                // baseline, so startup doesn't pop every unread notification.
                let mut seen: Option<std::collections::HashSet<u64>> = None;
                loop {
                    if *notif_shutdown.borrow() || !poll_state.is_current(generation) { break; }
                    let b = base.clone();
                    let c = poll_creds.clone();
                    // Re-read per poll rather than captured once: this loop
                    // starts before the mount-time probe has decided, so a
                    // demotion would otherwise never reach it this session.
                    let poll_http3 = ncrs_core::http3_effective(&poll_opts);
                    match tokio::task::spawn_blocking(move || {
                        ncrs_core::notifications::fetch_notifications(&b, &c, poll_http3)
                    }).await {
                        Ok(Ok(notifs)) => {
                            log::info!("notifications fetched: {} item(s)", notifs.len());
                            *poll_state.auth_error.lock().unwrap() = None;
                            // Pop new ones from here, not the webview: closing the
                            // window destroys it, and the tray process polls alone.
                            if let Some(seen) = &seen {
                                notify_new_notifications(&poll_app, &notifs, seen);
                            }
                            seen = Some(notifs.iter().map(|n| n.notification_id).collect());
                            *poll_state.notifications.lock().unwrap() = notifs.clone();
                            emit_for(&poll_app, &poll_state, "notifications-updated", notifs);
                        }
                        Ok(Err(e)) if e.contains("401") || e.contains("Unauthorized") || e.contains("not logged in") => {
                            // Reload credentials from keyring — the password may have been
                            // updated by a new login without the polling loop restarting.
                            let id = poll_state.id.clone();
                            match tokio::task::spawn_blocking(move || accounts::load_config_for(&id)).await {
                                Ok(Ok(fresh)) => match fresh.credentials() {
                                    Ok(fresh_creds) if fresh_creds.secret() != poll_creds.secret() => {
                                        log::info!("notification poll: reloaded credentials after 401");
                                        poll_creds = fresh_creds;
                                        // Don't surface as error yet — retry next cycle with fresh creds.
                                    }
                                    _ => {
                                        log::warn!("fetch notifications ({}): {}", poll_state.id, e);
                                        *poll_state.auth_error.lock().unwrap() = Some(e.clone());
                                        emit_state(&poll_app, &poll_state, "error:authentication failed — re-login required");
                                    }
                                },
                                _ => {
                                    log::warn!("fetch notifications ({}): {}", poll_state.id, e);
                                    *poll_state.auth_error.lock().unwrap() = Some(e.clone());
                                    emit_state(&poll_app, &poll_state, "error:authentication failed — re-login required");
                                }
                            }
                        }
                        Ok(Err(e)) => log::warn!("fetch notifications: {}", e),
                        Err(e) => log::warn!("notification poll panicked: {}", e),
                    }
                    sleep(Duration::from_secs(30)).await;
                }
            });
        }
    }

    Ok(())
}

/// Raise a desktop notification for each Nextcloud notification not in `seen`,
/// collapsing a burst into a single summary.
fn notify_new_notifications(app: &AppHandle, notifs: &[NcNotification], seen: &std::collections::HashSet<u64>) {
    let fresh: Vec<&NcNotification> = notifs.iter().filter(|n| !seen.contains(&n.notification_id)).collect();
    if fresh.len() > 3 {
        app.notification()
            .builder()
            .title("Nextcloud")
            .body(format!("{} new notifications", fresh.len()))
            .show()
            .ok();
        return;
    }
    for n in fresh {
        app.notification()
            .builder()
            .title(&n.subject)
            .body(&n.message)
            .show()
            .ok();
    }
}

/// Outcome of a single [`run_subscription`] attempt.
enum SubscribeOutcome {
    /// The daemon does not understand SUBSCRIBE (older build) — poll instead.
    Unsupported,
    /// The subscription ended. `was_connected` is true if the handshake ever
    /// completed (a live daemon that then went away — likely a restart); false
    /// if we could not even connect (daemon absent).
    Disconnected { was_connected: bool },
}

/// Open one long-lived push subscription to the daemon and apply every pushed
/// snapshot until the connection drops. Blocking: runs on a spawn_blocking
/// thread that parks on the socket read while idle, so an idle attached GUI
/// burns no CPU (this is what replaces the old 2s poll cadence).
fn run_subscription(app: AppHandle, state: Acct, generation: u64) -> SubscribeOutcome {
    use std::io::{BufRead, BufReader, Write};
    let sock = state.socket();
    let stream = match std::os::unix::net::UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(_) => return SubscribeOutcome::Disconnected { was_connected: false },
    };
    // Just past twice the daemon's 20s keepalive, so a silent socket (dead
    // daemon) is detected without tripping on a normal idle gap.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(45)));
    let mut write_half = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return SubscribeOutcome::Disconnected { was_connected: false },
    };
    if writeln!(write_half, "SUBSCRIBE").is_err() {
        return SubscribeOutcome::Disconnected { was_connected: false };
    }
    let mut reader = BufReader::new(stream);
    let mut handshake = String::new();
    if reader.read_line(&mut handshake).unwrap_or(0) == 0 {
        return SubscribeOutcome::Disconnected { was_connected: false };
    }
    if handshake.trim() != "SUBSCRIBED" {
        // Old daemon replied "unknown" (or something else) — fall back to polling.
        return SubscribeOutcome::Unsupported;
    }
    log::info!("attached to {}'s daemon via push subscription", state.id);
    state.start_failed.store(false, std::sync::atomic::Ordering::SeqCst);

    // Baseline so only newly-appeared errors raise a desktop notification, and
    // each field's last raw JSON so an unchanged field is neither re-parsed nor
    // re-emitted (a snapshot arrives whenever *any* field changes).
    let mut cache = SnapshotCache {
        error_count: state.error_log.lock().unwrap().len(),
        ..SnapshotCache::default()
    };

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return SubscribeOutcome::Disconnected { was_connected: true }, // EOF
            Ok(_) => {}
            Err(_) => return SubscribeOutcome::Disconnected { was_connected: true }, // timeout/error
        }
        // A restart or removal started a newer generation: this subscription is stale.
        if !state.is_current(generation) {
            return SubscribeOutcome::Disconnected { was_connected: true };
        }
        let line = line.trim_end();
        if line == "PING" || line.is_empty() {
            continue;
        }
        if let Some(payload) = line.strip_prefix("SNAP\t") {
            apply_snapshot(&app, &state, payload, &mut cache);
        }
    }
}

/// Last-seen per-field snapshot state, so [`apply_snapshot`] only re-parses and
/// re-emits a field whose raw JSON actually changed.
#[derive(Default)]
struct SnapshotCache {
    error_count: usize,
    errors_json: String,
    transfers_json: String,
    journal_json: String,
    conflicts_json: String,
}

/// Map a daemon STATE word to a [`SyncState`] and store it, preserving a
/// GUI-detected auth error against a daemon "idle" (the daemon can serve from
/// cache and look healthy while creds are invalid). Returns the mapped state
/// when the stored state actually changed, so the caller emits sync-state-changed.
/// Shared by the push path ([`apply_snapshot`]) and the legacy [`attached_poll_loop`].
fn parse_state_word(word: &str) -> SyncState {
    match word {
        "paused" => SyncState::Paused,
        "syncing" => SyncState::Syncing,
        "unmounted" => SyncState::Unmounted,
        "wiped" => SyncState::Wiped,
        s if s.starts_with("error:") => SyncState::Error(s["error:".len()..].to_string()),
        s if s.starts_with("degraded:") => SyncState::Degraded(s["degraded:".len()..].to_string()),
        "offline" => SyncState::Offline,
        _ => SyncState::Idle,
    }
}

fn apply_state_word(state: &Acct, word: &str) -> Option<SyncState> {
    let new_state = parse_state_word(word);
    let mut ss = state.sync_state.lock().unwrap();
    let auth_err = state.auth_error.lock().unwrap().is_some();
    // A revoked token trips the daemon's own connectivity probe (its 401 calls
    // mark_offline), so the daemon reports "offline" for a server that is up and
    // answering. Relabelling an auth failure as "server unreachable" is both
    // wrong and a dead end — it hides the Log in button. Hold whatever the GUI
    // already knows instead; the auth error it emitted stays on screen.
    let hold = if auth_err && matches!(new_state, SyncState::Offline) {
        true
    } else {
        // Long-standing case: the daemon serves from cache and looks healthy
        // while the credentials are invalid.
        auth_err && matches!(*ss, SyncState::Error(_)) && matches!(new_state, SyncState::Idle)
    };
    let effective = if hold { ss.clone() } else { new_state.clone() };
    if *ss != effective {
        *ss = effective;
        Some(new_state)
    } else {
        None
    }
}

/// Apply one pushed snapshot — `<state>\x1e<errors>\x1e<transfers>\x1e<journal>\x1e<conflicts>` —
/// to shared state and emit the frontend events. Push-driven equivalent of the
/// old attach poll plus the error/transfer/journal pollers, minus the timers.
fn apply_snapshot(app: &AppHandle, state: &Acct, payload: &str, cache: &mut SnapshotCache) {
    let parts: Vec<&str> = payload.split('\x1e').collect();

    // 0: daemon sync state (change-gated inside apply_state_word).
    if let Some(s) = parts.first() {
        if let Some(new_state) = apply_state_word(state, s) {
            emit_state(app, state, new_state.to_string());
        }
    }

    // 1: errors — only when the list changed. Desktop-notify newly-added ones.
    if let Some(json) = parts.get(1) {
        if *json != cache.errors_json {
            if let Ok(errors) = serde_json::from_str::<Vec<SyncError>>(json) {
                let count = errors.len();
                if count > cache.error_count {
                    for err in errors.iter().skip(cache.error_count) {
                        // With several accounts, name the one the error is about.
                        let many = app.state::<Arc<Registry>>().all().len() > 1;
                        let title = if many { format!("ncRS: Sync Error ({})", state.display_name()) } else { "ncRS: Sync Error".to_string() };
                        app.notification()
                            .builder()
                            .title(title)
                            .body(format!("{}: {}", err.path.display(), err.message))
                            .show()
                            .ok();
                    }
                }
                {
                    let mut log = state.error_log.lock().unwrap();
                    log.clear();
                    log.extend(errors.iter().cloned());
                }
                emit_for(app, state, "sync-errors-updated", &errors);
                cache.error_count = count;
                cache.errors_json = json.to_string();
            }
        }
    }

    // 2: transfers — only when changed.
    if let Some(json) = parts.get(2) {
        if *json != cache.transfers_json {
            if let Ok(transfers) = serde_json::from_str::<Vec<TransferProgress>>(json) {
                {
                    let mut map = state.transfer_map.lock().unwrap();
                    map.clear();
                    map.extend(transfers.iter().cloned().map(|t| (ncrs_core::whole_file_transfer(&t.path), t)));
                }
                emit_for(app, state, "transfers-updated", &transfers);
                cache.transfers_json = json.to_string();
            }
        }
    }

    // 3 + 4: journal and conflicts. replace_from_remote needs both, so re-parse
    // when either changed, then emit only the event whose field actually moved.
    let journal_raw = parts.get(3).copied().unwrap_or("[]");
    let conflicts_raw = parts.get(4).copied().unwrap_or("[]");
    let jchanged = journal_raw != cache.journal_json;
    let cchanged = conflicts_raw != cache.conflicts_json;
    if jchanged || cchanged {
        if let Ok(entries) = serde_json::from_str::<Vec<JournalEntry>>(journal_raw) {
            let conflicts: Vec<ConflictRecord> =
                serde_json::from_str(conflicts_raw).unwrap_or_default();
            let pending = entries.len();
            state
                .journal
                .lock()
                .unwrap()
                .replace_from_remote(entries, conflicts.clone());
            if jchanged {
                emit_for(app, state, "journal-updated", pending);
                cache.journal_json = journal_raw.to_string();
            }
            if cchanged {
                emit_for(app, state, "conflicts-updated", &conflicts);
                cache.conflicts_json = conflicts_raw.to_string();
            }
        }
    }
}

/// Attach-mode driver: keep a push subscription open, reconnecting across daemon
/// restarts, and detach (Unmounted) once the daemon is gone for good. Falls back
/// to [`attached_poll_loop`] for a daemon too old to support SUBSCRIBE.
async fn attached_subscribe_loop(
    app: AppHandle,
    state: Acct,
    generation: u64,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) {
    let mut failures = 0u32;
    let mut failing_since: Option<std::time::Instant> = None;
    loop {
        if !state.is_current(generation) {
            let _ = shutdown_tx.send(true);
            return;
        }
        let outcome = tokio::task::spawn_blocking({
            let app = app.clone();
            let state = state.clone();
            move || run_subscription(app, state, generation)
        })
        .await
        .unwrap_or(SubscribeOutcome::Disconnected { was_connected: false });

        match outcome {
            SubscribeOutcome::Unsupported => {
                log::info!("daemon lacks SUBSCRIBE — using legacy poll loop");
                attached_poll_loop(app, state, generation, shutdown_tx).await;
                return;
            }
            SubscribeOutcome::Disconnected { was_connected } => {
                // A subscription that actually ran means the daemon was alive;
                // treat the drop as a transient restart and reset the strike count.
                if was_connected {
                    failures = 0;
                    failing_since = None;
                }
                failures += 1;
                let since = *failing_since.get_or_insert_with(std::time::Instant::now);
                // ~6s of failed reconnects: the daemon is gone, unless systemd is
                // restarting it (the mount waits for it). Show Unmounted; the
                // Remount menu re-probes and re-attaches or mounts embedded.
                if !state.is_current(generation) {
                    let _ = shutdown_tx.send(true);
                    return;
                }
                if failures >= 3 && !keep_waiting_for_service(&state, since).await {
                    detach(&app, &state);
                    let _ = shutdown_tx.send(true);
                    return;
                }
                sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

// Attach mode: mirror the external daemon's state over IPC into the same
// shared structures the embedded mount would fill, so the tray, events, and
// frontend commands behave identically in both modes.
async fn attached_poll_loop(
    app: AppHandle,
    state: Acct,
    generation: u64,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) {
    let mut failures = 0u32;
    let mut failing_since: Option<std::time::Instant> = None;
    loop {
        sleep(Duration::from_secs(2)).await;
        if !state.is_current(generation) {
            let _ = shutdown_tx.send(true);
            return;
        }

        let sock = state.socket();
        let replies = tokio::task::spawn_blocking(move || ipc_request(&sock, &["STATE", "ERRORS", "TRANSFERS", "JOURNAL", "CONFLICTS"]))
            .await
            .ok()
            .flatten();
        let Some(replies) = replies else {
            failures += 1;
            let since = *failing_since.get_or_insert_with(std::time::Instant::now);
            // ~6s of silence: the daemon is gone, unless systemd is restarting
            // it. Show Unmounted; the Remount menu re-probes and either
            // re-attaches (service restarted) or mounts embedded (mount point now free).
            if failures >= 3 && !keep_waiting_for_service(&state, since).await {
                detach(&app, &state);
                let _ = shutdown_tx.send(true);
                return;
            }
            continue;
        };
        failures = 0;
        failing_since = None;
        state.start_failed.store(false, std::sync::atomic::Ordering::SeqCst);

        let word = replies.first().map(String::as_str).unwrap_or("");
        if let Some(new_state) = apply_state_word(&state, word) {
            emit_state(&app, &state, new_state.to_string());
        }

        // The error/transfer pollers read these maps and emit the usual
        // events (and desktop notifications), same as in embedded mode.
        if let Some(json) = replies.get(1) {
            if let Ok(errors) = serde_json::from_str::<Vec<SyncError>>(json) {
                let mut log = state.error_log.lock().unwrap();
                log.clear();
                log.extend(errors);
            }
        }
        if let Some(json) = replies.get(2) {
            if let Ok(transfers) = serde_json::from_str::<Vec<TransferProgress>>(json) {
                let mut map = state.transfer_map.lock().unwrap();
                map.clear();
                map.extend(transfers.into_iter().map(|t| (ncrs_core::whole_file_transfer(&t.path), t)));
            }
        }

        // Mirror journal and conflicts from the daemon so get_pending_mutations,
        // get_conflicts, and the journal poller events work in attach mode.
        if let Some(json) = replies.get(3) {
            if let Ok(entries) = serde_json::from_str::<Vec<JournalEntry>>(json) {
                let conflicts: Vec<ConflictRecord> = replies
                    .get(4)
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                state.journal.lock().unwrap().replace_from_remote(entries, conflicts);
            }
        }
    }
}

#[cfg(test)]
mod open_link_tests {
    use super::is_openable_url;

    #[test]
    fn allows_web_and_mail_urls() {
        assert!(is_openable_url("https://cloud.example.com/apps/files"));
        assert!(is_openable_url("http://127.0.0.1:18087/index.php"));
        assert!(is_openable_url("mailto:someone@example.com"));
    }

    #[test]
    fn refuses_everything_else() {
        for hostile in [
            "file:///etc/passwd",
            "file:///home/victim/.config/autostart/x.desktop",
            "smb://attacker.example/share",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "",
            "not a url",
            "/etc/passwd",
        ] {
            assert!(!is_openable_url(hostile), "{} must be refused", hostile);
        }
    }
}

#[cfg(test)]
mod search_path_tests {
    use super::{extract_dir_param, extract_fileid, local_path_for};
    use std::path::Path;

    #[test]
    fn reads_the_dir_parameter_of_a_legacy_hit() {
        let url = "https://cloud.example.com/index.php/apps/files/?dir=/Deemix%20Downloads&scrollto=x.flac";
        assert_eq!(extract_dir_param(url).as_deref(), Some("/Deemix Downloads"));
    }

    #[test]
    fn reads_the_fileid_of_a_modern_hit() {
        // What Nextcloud ≥ 28 returns for a files hit — no dir anywhere.
        let url = "https://cloud.example.com/index.php/f/123456";
        assert_eq!(extract_dir_param(url), None);
        assert_eq!(extract_fileid(url), Some(123456));

        assert_eq!(extract_fileid("https://cloud.example.com/apps/files/files/42"), Some(42));
        assert_eq!(extract_fileid("https://cloud.example.com/index.php/f/42/"), Some(42));
        assert_eq!(
            extract_fileid("https://cloud.example.com/index.php/apps/files/?fileid=42&dir=/x"),
            Some(42),
        );
    }

    #[test]
    fn refuses_a_trailing_number_that_is_not_a_fileid() {
        for url in [
            "https://cloud.example.com/index.php/apps/deck/board/7",
            "https://cloud.example.com/index.php/f/not-a-number",
            "https://cloud.example.com/",
            "",
        ] {
            assert_eq!(extract_fileid(url), None, "{} must not yield a fileid", url);
        }
    }

    #[test]
    fn a_non_file_providers_hit_yields_no_path_at_all() {
        // What makes it safe to run the resolution over every provider rather
        // than only `files`: a hit that is not a file matches neither form, so
        // it keeps its web link and costs no lookup.
        for url in [
            "https://cloud.example.com/index.php/apps/calendar/dayGridMonth/now",
            "https://cloud.example.com/index.php/apps/contacts/All%20contacts/x~contacts",
            "https://cloud.example.com/index.php/call/abc123",
            "https://cloud.example.com/index.php/settings/user/security",
            "https://bookmarked.example.org/some/article",
        ] {
            assert_eq!(extract_fileid(url), None, "{} must not yield a fileid", url);
            assert_eq!(extract_dir_param(url), None, "{} must not yield a dir", url);
        }
    }

    #[test]
    fn joins_a_server_path_onto_the_mount() {
        let mount = Path::new("/home/u/Nextcloud");
        assert_eq!(
            local_path_for(mount, "/Deemix Downloads/a.flac").as_deref(),
            Some("/home/u/Nextcloud/Deemix Downloads/a.flac"),
        );
        assert_eq!(
            local_path_for(mount, "top.txt").as_deref(),
            Some("/home/u/Nextcloud/top.txt"),
        );
    }

    #[test]
    fn refuses_a_path_that_climbs_out_of_the_mount() {
        let mount = Path::new("/home/u/Nextcloud");
        for hostile in ["/../.bashrc", "/a/../../b", "..\\..\\x", "/", ""] {
            assert_eq!(local_path_for(mount, hostile), None, "{} must be refused", hostile);
        }
    }
}

#[cfg(test)]
mod sync_state_tests {
    use super::*;

    fn account_state() -> Acct {
        Arc::new(AccountState::new(AccountId::primary()))
    }

    #[test]
    fn a_revoked_token_keeps_its_auth_diagnosis() {
        // The connectivity probe's 401 flags the daemon offline too, so the
        // daemon's "offline" word must not bury the auth error — that error is
        // what renders the Log in button.
        let state = account_state();
        *state.auth_error.lock().unwrap() = Some("authentication failed".into());
        *state.sync_state.lock().unwrap() =
            SyncState::Error("authentication failed — re-login required".into());
        assert_eq!(apply_state_word(&state, "offline"), None);
        assert!(matches!(*state.sync_state.lock().unwrap(), SyncState::Error(_)));

        // The auth error is emitted as an event without ever being stored, so the
        // hold must not depend on the stored state already being an Error.
        let fresh = account_state();
        *fresh.auth_error.lock().unwrap() = Some("authentication failed".into());
        assert_eq!(apply_state_word(&fresh, "offline"), None);
        assert_eq!(*fresh.sync_state.lock().unwrap(), SyncState::Idle);
    }

    #[test]
    fn offline_survives_the_ipc_word_round_trip() {
        // Attach mode mirrors an external daemon: the state word it sends must
        // decode back to Offline, not fall through to the Idle default.
        let state = account_state();
        assert_eq!(
            apply_state_word(&state, &SyncState::Offline.to_string()),
            Some(SyncState::Offline)
        );
    }
}
