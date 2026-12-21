//! `ncrs-open` — handler for `nc://open/<user>@<server>/<token>` URIs ("Edit
//! locally" in the Nextcloud web UI), also usable with a plain path under a mount.
//!
//! With several accounts it first decides which account the request is for: the
//! `--account` flag (or `$NCRS_ACCOUNT`) wins; else, for a URI, the account whose
//! server and user match it; for a path, the account whose mount point contains it.
//! Anything that matches no account behaves as before accounts existed (the primary).

#[path = "account_cli/mod.rs"]
mod account_cli;

use account_cli::{absolute, explicit_account_from_env, normalize, require_configured, route_path};
use clap::Parser;
use ncrs_core::account::{self, AccountId, AccountInfo};
use ncrs_core::edit_locally::NcUri;
use std::io::{BufRead, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "ncrs-open",
    about = "Open a Nextcloud file locally: ncrs-open nc://open/<user>@<server>/<token>, or ncrs-open <path under a mount>"
)]
struct Cli {
    /// Act for this account instead of choosing by server/user (URI) or mount (path)
    #[arg(short = 'a', long, value_name = "ID")]
    account: Option<String>,

    /// An nc://open/... URI, or an absolute path under an account's mount point
    target: Option<String>,
}

/// An account as far as URI routing needs to know it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    id: AccountId,
    /// `host[:port][/subpath]` of the Nextcloud server, lowercased.
    server: String,
    username: Option<String>,
}

/// `host[:port][/subpath]` of a WebDAV URL: scheme and everything from
/// `/remote.php` on are dropped, so it compares with the `<server>` of an nc:// URI.
fn server_of_url(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let rest = rest.split_once("/remote.php").map(|(h, _)| h).unwrap_or(rest);
    rest.trim_end_matches('/').to_ascii_lowercase()
}

/// Reads what URI routing needs from an account's config. No keyring, no
/// `auth_command`: `configuration_parser` only parses. A config that does not parse
/// is skipped rather than failing the whole open.
fn candidate(info: &AccountInfo) -> Option<Candidate> {
    let text = std::fs::read_to_string(&info.config_path).ok()?;
    let opts = ncrs_core::config::configuration_parser(&text).ok()?;
    if opts.url.is_empty() {
        return None;
    }
    Some(Candidate {
        id: info.id.clone(),
        server: server_of_url(&opts.url),
        username: opts.username.filter(|u| !u.is_empty()),
    })
}

/// The account for an `nc://` URI. An explicit account wins. Otherwise the one whose
/// server (and, when its config names one, user) matches; exactly one must, or the
/// choice is refused as ambiguous. No match at all is `None`: the caller then acts
/// for the primary, as it always did.
fn route_uri(explicit: Option<&AccountId>, uri: &NcUri, candidates: &[Candidate]) -> Result<Option<AccountId>, String> {
    if let Some(id) = explicit {
        return Ok(Some(id.clone()));
    }
    let server = uri.server.trim_end_matches('/').to_ascii_lowercase();
    let hits: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.server == server && c.username.as_deref().is_none_or(|u| u == uri.user))
        .collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.id.clone())),
        many => Err(format!(
            "{}@{} matches several accounts ({}); say which with --account",
            uri.user,
            uri.server,
            many.iter().map(|c| c.id.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("ncrs-open: {}", e);
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let target = cli.target.ok_or("usage: ncrs-open [--account ID] nc://open/<user>@<server>/<token> | <path>")?;
    let explicit = explicit_account_from_env(cli.account.as_deref())?;
    let accounts = account::configured();

    if target.starts_with('/') {
        open_path(explicit, Path::new(&target), &accounts)
    } else {
        open_uri(explicit, &target, &accounts)
    }
}

/// Fixes the process's account (so `config::load_config()` and `ipc::socket_path()`
/// answer for it) after checking it exists.
fn select(id: &AccountId) -> Result<(), String> {
    require_configured(id)?;
    account::init(Some(id.as_str())).map(|_| ())
}

fn open_uri(explicit: Option<AccountId>, uri: &str, accounts: &[AccountInfo]) -> Result<(), String> {
    let parsed = ncrs_core::edit_locally::parse_nc_uri(uri)?;

    let candidates: Vec<Candidate> = accounts.iter().filter_map(candidate).collect();
    let id = route_uri(explicit.as_ref(), &parsed, &candidates)?.unwrap_or_else(AccountId::primary);
    select(&id)?;

    let config = ncrs_core::config::load_config().map_err(|e| format!("config error: {}", e))?;
    let base_url = ncrs_core::notifications::base_url(&config.url);
    let creds = config.credentials()?;

    let data = ncrs_core::edit_locally::resolve_token(&base_url, &creds, &parsed.token)
        .map_err(|e| format!("failed to resolve token: {}", e))?;

    let remote_path = &data.path_for_user;
    let local_path = ncrs_core::mount_local_path(&config.mount_point, remote_path)
        .ok_or_else(|| format!("refusing {:?} — not a path inside the mount", remote_path))?;

    keep_and_open(&local_path)
}

fn open_path(explicit: Option<AccountId>, path: &Path, accounts: &[AccountInfo]) -> Result<(), String> {
    // The path goes to the daemon as a `KEEP <path>` line: a newline would start a second command.
    if path.to_string_lossy().chars().any(char::is_control) {
        return Err(format!("refusing a path with a control character: {:?}", path));
    }
    let id = route_path(explicit.as_ref(), path, accounts).id;
    select(&id)?;
    keep_and_open(&normalize(&absolute(path)))
}

/// Asks the account's daemon to keep the file, waits for it to appear, opens it.
fn keep_and_open(local_path: &Path) -> Result<(), String> {
    let sock_path = ncrs_core::ipc::socket_path();
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
        let keep_cmd = format!("KEEP {}\n", local_path.display());
        if stream.write_all(keep_cmd.as_bytes()).is_ok() {
            let mut reader = std::io::BufReader::new(stream);
            let mut response = String::new();
            let _ = reader.read_line(&mut response);
        }
    }

    wait_for_file(local_path, Duration::from_secs(30));

    match std::process::Command::new("xdg-open").arg(local_path).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("xdg-open exited with {}", s)),
        Err(e) => Err(format!("failed to run xdg-open: {}", e)),
    }
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let start = std::time::Instant::now();
    loop {
        if path.exists() && std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
            return;
        }
        if start.elapsed() > timeout {
            eprintln!("ncrs-open: timed out waiting for {}", path.display());
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> AccountId {
        AccountId::parse(s).unwrap()
    }

    fn cand(i: &str, server: &str, user: Option<&str>) -> Candidate {
        Candidate { id: id(i), server: server.into(), username: user.map(str::to_string) }
    }

    fn uri(s: &str) -> NcUri {
        ncrs_core::edit_locally::parse_nc_uri(s).unwrap()
    }

    #[test]
    fn server_of_url_drops_scheme_and_the_dav_path() {
        assert_eq!(server_of_url("https://Cloud.Example.com/remote.php/dav/files/me/"), "cloud.example.com");
        assert_eq!(server_of_url("https://cloud.example.com:8443/remote.php/dav/files/me/"), "cloud.example.com:8443");
        assert_eq!(server_of_url("https://example.com/nextcloud/remote.php/dav/files/me/"), "example.com/nextcloud");
        assert_eq!(server_of_url("http://127.0.0.1:8080/"), "127.0.0.1:8080");
    }

    #[test]
    fn the_flag_and_the_arguments_parse_in_either_order() {
        let t = "nc://open/me@h/tok";
        for args in [&["-a", "work", t][..], &["--account", "work", t], &["--account=work", t], &[t, "-a", "work"], &[t, "--account", "work"]] {
            let cli = Cli::try_parse_from(std::iter::once("ncrs-open").chain(args.iter().copied())).unwrap();
            assert_eq!(cli.account.as_deref(), Some("work"), "{args:?}");
            assert_eq!(cli.target.as_deref(), Some(t), "{args:?}");
        }
        // Exactly how a .desktop file calls it.
        let cli = Cli::try_parse_from(["ncrs-open", t]).unwrap();
        assert_eq!((cli.account, cli.target.as_deref()), (None, Some(t)));
        let cli = Cli::try_parse_from(["ncrs-open"]).unwrap();
        assert!(cli.target.is_none());
    }

    #[test]
    fn a_uri_routes_to_the_account_with_that_server_and_user() {
        let cands = [cand("default", "cloud.a.example", Some("me")), cand("work", "cloud.b.example", Some("me"))];
        assert_eq!(route_uri(None, &uri("nc://open/me@cloud.b.example/t"), &cands).unwrap(), Some(id("work")));
        assert_eq!(route_uri(None, &uri("nc://open/me@CLOUD.A.example/t"), &cands).unwrap(), Some(id("default")));
    }

    #[test]
    fn two_users_on_one_server_are_told_apart_by_user() {
        let cands = [cand("default", "cloud.example", Some("alice")), cand("work", "cloud.example", Some("bob"))];
        assert_eq!(route_uri(None, &uri("nc://open/bob@cloud.example/t"), &cands).unwrap(), Some(id("work")));
        assert_eq!(route_uri(None, &uri("nc://open/alice@cloud.example/t"), &cands).unwrap(), Some(id("default")));
        assert_eq!(route_uri(None, &uri("nc://open/carol@cloud.example/t"), &cands).unwrap(), None);
    }

    #[test]
    fn an_account_without_a_username_matches_on_server_alone() {
        let cands = [cand("default", "cloud.example", None)];
        assert_eq!(route_uri(None, &uri("nc://open/anyone@cloud.example/t"), &cands).unwrap(), Some(id("default")));
    }

    #[test]
    fn an_ambiguous_uri_is_refused_naming_the_accounts() {
        let cands = [cand("default", "cloud.example", Some("me")), cand("work", "cloud.example", None)];
        let e = route_uri(None, &uri("nc://open/me@cloud.example/t"), &cands).unwrap_err();
        assert!(e.contains("default, work") && e.contains("--account"), "{e}");
    }

    #[test]
    fn an_unknown_server_matches_nothing_so_the_primary_acts_as_before() {
        let cands = [cand("work", "cloud.b.example", Some("me"))];
        assert_eq!(route_uri(None, &uri("nc://open/me@elsewhere.example/t"), &cands).unwrap(), None);
        assert_eq!(route_uri(None, &uri("nc://open/me@x/t"), &[]).unwrap(), None);
    }

    #[test]
    fn an_explicit_account_beats_the_uri() {
        let cands = [cand("default", "cloud.a.example", Some("me"))];
        let w = id("work");
        assert_eq!(route_uri(Some(&w), &uri("nc://open/me@cloud.a.example/t"), &cands).unwrap(), Some(w));
    }

    #[test]
    fn a_path_with_a_control_character_is_refused_before_anything_is_sent() {
        let e = open_path(None, Path::new("/m/a\nSTATUS /x"), &[]).unwrap_err();
        assert!(e.contains("control character"), "{e}");
    }
}
