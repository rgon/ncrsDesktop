//! The one tray icon, which stands for every account at once.
//!
//! The icon shows the *worst* state of all accounts (error > warning > syncing >
//! paused > idle) so a problem on the account nobody is looking at is still visible.
//! The menu gets per-account Pause/Remount entries once there is more than one account.
//! Pure logic only, so it is unit-tested; lib.rs turns the result into Tauri menu items.

use ncrs_core::account::AccountId;
use ncrs_core::SyncState;

/// Tray icon kinds, declared in increasing severity: the aggregate is the maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TrayIcon {
    Idle,
    Paused,
    Syncing,
    Warning,
    Error,
}

impl TrayIcon {
    pub fn for_state(state: &SyncState) -> Self {
        match state {
            SyncState::Idle => TrayIcon::Idle,
            SyncState::Paused | SyncState::Unmounted => TrayIcon::Paused,
            SyncState::Syncing => TrayIcon::Syncing,
            // A total outage is a failure, not a warning: WebDAV, notify_push and
            // every queued upload are down together. A wiped device needs the user.
            SyncState::Error(_) | SyncState::Offline | SyncState::Wiped => TrayIcon::Error,
            SyncState::Degraded(_) => TrayIcon::Warning,
        }
    }
}

/// The icon for all accounts together: the most severe one wins; no accounts is idle.
pub fn aggregate<'a>(states: impl IntoIterator<Item = &'a SyncState>) -> TrayIcon {
    states.into_iter().map(TrayIcon::for_state).max().unwrap_or(TrayIcon::Idle)
}

/// What the menu needs to know about one account.
#[derive(Clone, Debug)]
pub struct TrayAccount {
    pub id: AccountId,
    pub name: String,
    pub state: SyncState,
    /// The error is a start that failed: offer Remount again.
    pub start_failed: bool,
}

/// One actionable menu entry, before it becomes a Tauri item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub id: String,
    pub label: String,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Pause,
    Remount,
}

pub fn menu_id(action: TrayAction, id: &AccountId) -> String {
    match action {
        TrayAction::Pause => format!("pause:{}", id),
        TrayAction::Remount => format!("remount:{}", id),
    }
}

/// Inverse of [`menu_id`]. A bare `pause` / `remount` (the ids before accounts
/// existed) means the primary.
pub fn parse_menu_id(raw: &str) -> Option<(TrayAction, AccountId)> {
    let (verb, rest) = match raw.split_once(':') {
        Some((v, r)) => (v, Some(r)),
        None => (raw, None),
    };
    let action = match verb {
        "pause" => TrayAction::Pause,
        "remount" => TrayAction::Remount,
        _ => return None,
    };
    let id = match rest {
        Some(r) => AccountId::parse(r).ok()?,
        None => AccountId::primary(),
    };
    Some((action, id))
}

/// The per-account entries: Remount for an unmounted or failed-to-start account, a note for a wiped one,
/// otherwise Pause/Resume. With several accounts each label names its account.
pub fn account_entries(accounts: &[TrayAccount]) -> Vec<MenuEntry> {
    let many = accounts.len() > 1;
    let label = |text: &str, a: &TrayAccount| if many { format!("{} — {}", text, a.name) } else { text.to_string() };
    accounts
        .iter()
        .map(|a| match &a.state {
            SyncState::Error(_) if a.start_failed => MenuEntry { id: menu_id(TrayAction::Remount, &a.id), label: label("Remount", a), enabled: true },
            SyncState::Unmounted => MenuEntry { id: menu_id(TrayAction::Remount, &a.id), label: label("Remount", a), enabled: true },
            SyncState::Wiped => MenuEntry {
                id: format!("wiped:{}", a.id),
                label: if many {
                    format!("{}: device wiped — reconfigure to reconnect", a.name)
                } else {
                    "Device wiped — reconfigure to reconnect".to_string()
                },
                enabled: false,
            },
            state => {
                let text = match state {
                    SyncState::Paused => "Resume Sync",
                    SyncState::Error(_) => "Sync Error",
                    _ => "Pause Sync",
                };
                MenuEntry { id: menu_id(TrayAction::Pause, &a.id), label: label(text, a), enabled: true }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: &str, state: SyncState) -> TrayAccount {
        TrayAccount { id: AccountId::parse(id).unwrap(), name: format!("{}@x", id), state, start_failed: false }
    }

    #[test]
    fn offline_reads_as_a_failure_icon() {
        assert_eq!(TrayIcon::for_state(&SyncState::Offline), TrayIcon::Error);
        assert_eq!(TrayIcon::for_state(&SyncState::Degraded("x".into())), TrayIcon::Warning);
        assert_eq!(TrayIcon::for_state(&SyncState::Wiped), TrayIcon::Error);
        assert_eq!(TrayIcon::for_state(&SyncState::Unmounted), TrayIcon::Paused);
    }

    #[test]
    fn the_worst_account_decides_the_icon() {
        use SyncState::*;
        assert_eq!(aggregate(&[]), TrayIcon::Idle);
        assert_eq!(aggregate(&[Idle, Idle]), TrayIcon::Idle);
        assert_eq!(aggregate(&[Idle, Paused]), TrayIcon::Paused);
        assert_eq!(aggregate(&[Paused, Syncing]), TrayIcon::Syncing);
        assert_eq!(aggregate(&[Syncing, Degraded("push".into())]), TrayIcon::Warning);
        assert_eq!(aggregate(&[Degraded("push".into()), Error("e".into())]), TrayIcon::Error);
        assert_eq!(aggregate(&[Idle, Idle, Offline]), TrayIcon::Error);
        // Order does not matter.
        assert_eq!(aggregate(&[Error("e".into()), Idle]), aggregate(&[Idle, Error("e".into())]));
    }

    #[test]
    fn severity_order_is_error_warning_syncing_paused_idle() {
        assert!(TrayIcon::Error > TrayIcon::Warning);
        assert!(TrayIcon::Warning > TrayIcon::Syncing);
        assert!(TrayIcon::Syncing > TrayIcon::Paused);
        assert!(TrayIcon::Paused > TrayIcon::Idle);
    }

    #[test]
    fn menu_ids_round_trip_and_the_legacy_ones_mean_the_primary() {
        let w = AccountId::parse("work").unwrap();
        for action in [TrayAction::Pause, TrayAction::Remount] {
            assert_eq!(parse_menu_id(&menu_id(action, &w)), Some((action, w.clone())));
            assert_eq!(parse_menu_id(&menu_id(action, &AccountId::primary())), Some((action, AccountId::primary())));
        }
        assert_eq!(parse_menu_id("pause"), Some((TrayAction::Pause, AccountId::primary())));
        assert_eq!(parse_menu_id("remount"), Some((TrayAction::Remount, AccountId::primary())));
        assert_eq!(parse_menu_id("close"), None);
        assert_eq!(parse_menu_id("disconnect"), None);
        assert_eq!(parse_menu_id("pause:Bad Id"), None);
        assert_eq!(parse_menu_id("nc_passwords:open"), None);
    }

    #[test]
    fn a_single_account_keeps_the_plain_labels() {
        let e = account_entries(&[acct("default", SyncState::Idle)]);
        assert_eq!(e, vec![MenuEntry { id: "pause:default".into(), label: "Pause Sync".into(), enabled: true }]);
        assert_eq!(account_entries(&[acct("default", SyncState::Paused)])[0].label, "Resume Sync");
        assert_eq!(account_entries(&[acct("default", SyncState::Unmounted)])[0].label, "Remount");
        let wiped = &account_entries(&[acct("default", SyncState::Wiped)])[0];
        assert!(!wiped.enabled);
        assert_eq!(wiped.label, "Device wiped — reconfigure to reconnect");
    }

    #[test]
    fn a_failed_start_keeps_offering_remount() {
        let mut a = acct("default", SyncState::Error("server unreachable".into()));
        assert_eq!(account_entries(std::slice::from_ref(&a))[0].label, "Sync Error");
        a.start_failed = true;
        let e = &account_entries(std::slice::from_ref(&a))[0];
        assert_eq!((e.id.as_str(), e.label.as_str()), ("remount:default", "Remount"));
    }

    #[test]
    fn several_accounts_get_one_named_entry_each() {
        let e = account_entries(&[acct("default", SyncState::Idle), acct("work", SyncState::Unmounted), acct("old", SyncState::Wiped)]);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].label, "Pause Sync — default@x");
        assert_eq!(e[0].id, "pause:default");
        assert_eq!(e[1].label, "Remount — work@x");
        assert_eq!(e[1].id, "remount:work");
        assert!(!e[2].enabled);
        assert!(e[2].label.contains("old@x"));
    }
}
