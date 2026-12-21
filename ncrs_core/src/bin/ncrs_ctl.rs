//! `ncrs-ctl` — a thin command-line client for the ncrs service's IPC socket.
//!
//! It is what file-manager context menus that cannot talk to a socket
//! themselves call into (Dolphin ServiceMenus, Nemo actions, Thunar custom
//! actions), and a handy scripting/debugging tool. It speaks the published
//! protocol (shell_integration/file-managers/PROTOCOL.md) and nothing else.

#[path = "account_cli/mod.rs"]
mod account_cli;

use account_cli::{absolute, explicit_account_from_env, normalize, route_for_id, route_path};
use clap::{Parser, Subcommand};
use ncrs_core::account::{self, AccountId, AccountInfo};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "ncrs-ctl",
    about = "Control a running ncrs service over its IPC socket",
    after_help = "With several accounts, a command about a file goes to the account whose mount point contains it. \
Use --account to pick one explicitly (it also applies to commands that take no path; the default is the primary account)."
)]
struct Cli {
    /// Act for this account (its daemon's socket) instead of choosing by path
    #[arg(short = 'a', long, global = true, value_name = "ID")]
    account: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Always keep these files on this device (downloads them)
    Keep { paths: Vec<PathBuf> },
    /// Free up space: drop the local copies of these files
    Evict { paths: Vec<PathBuf> },
    /// Print (or open with --open) the Nextcloud web URL of a file
    Weburl {
        path: PathBuf,
        #[arg(long)]
        open: bool,
    },
    /// Print the sync status of each path
    Status { paths: Vec<PathBuf> },
    /// List desktop / file-browser integration profiles
    Integrations,
    /// Enable, disable or reset (auto = on if installed) a profile
    IntegrationSet {
        profile: String,
        #[arg(value_parser = ["on", "off", "auto"])]
        mode: String,
    },
    /// List connected clients (file-manager adapters, GUI)
    Clients,
    /// Print the change feed as it happens (WATCH)
    Watch,
    /// Restart the service in place (e.g. after an upgrade), keeping the mount
    /// and every program's open files
    Restart,
    /// Send one raw protocol line and print the reply
    Raw { line: Vec<String> },
    /// List the configured accounts and whether each one's service answers
    Accounts {
        /// Tab-separated fields (id, state, mount point, url, unit), for scripts
        #[arg(long)]
        plain: bool,
    },
}

struct Conn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Conn {
    fn open(sock: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(sock)
            .map_err(|e| format!("cannot reach the ncrs service at {}: {}", sock.display(), e))?;
        stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut c = Conn { stream, reader };
        c.request(&format!("HELLO ncrs-ctl {}", ncrs_core::ipc::PROTOCOL_VERSION))?;
        Ok(c)
    }

    fn request(&mut self, line: &str) -> Result<String, String> {
        // One command per line: a newline in a file name would end this request
        // and run the rest of the name as a second command.
        if line.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("refusing a path with a control character: {:?}", line));
        }
        writeln!(self.stream, "{}", line).map_err(|e| e.to_string())?;
        self.read_line()
    }

    fn read_line(&mut self) -> Result<String, String> {
        let mut reply = String::new();
        match self.reader.read_line(&mut reply) {
            Ok(0) => Err("the ncrs service closed the connection".into()),
            Ok(_) => Ok(reply.trim_end_matches(['\n', '\r']).to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn check(reply: String) -> Result<String, String> {
    match reply.strip_prefix("error: ") {
        Some(e) => Err(e.to_string()),
        None if reply == "unknown" => Err("the ncrs service does not know this command (update it)".into()),
        None => Ok(reply),
    }
}

/// Connections to the accounts' daemons, each opened on first use. A command about
/// several files can span accounts, so there is one per socket rather than one overall.
#[derive(Default)]
struct Conns {
    open: HashMap<PathBuf, Conn>,
}

impl Conns {
    fn to(&mut self, sock: &Path) -> Result<&mut Conn, String> {
        if !self.open.contains_key(sock) {
            self.open.insert(sock.to_path_buf(), Conn::open(sock)?);
        }
        Ok(self.open.get_mut(sock).expect("inserted above"))
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let explicit = explicit_account_from_env(cli.account.as_deref())?;
    let accounts = account::configured();
    let mut conns = Conns::default();
    // Commands about one file route by that file; the rest act for the named
    // account, or the primary.
    let fixed = route_for_id(explicit.as_ref().unwrap_or(&AccountId::primary()), &accounts).socket;
    let by_path = |p: &Path| route_path(explicit.as_ref(), p, &accounts).socket;
    match cli.cmd {
        Cmd::Keep { paths } | Cmd::Evict { paths } if paths.is_empty() => {
            return Err("no paths given".into());
        }
        Cmd::Keep { paths } => {
            for p in paths {
                check(conns.to(&by_path(&p))?.request(&format!("KEEP {}", normalize(&absolute(&p)).display()))?)?;
            }
        }
        Cmd::Evict { paths } => {
            for p in paths {
                check(conns.to(&by_path(&p))?.request(&format!("EVICT {}", normalize(&absolute(&p)).display()))?)?;
            }
        }
        Cmd::Weburl { path, open } => {
            let url = check(conns.to(&by_path(&path))?.request(&format!("WEBURL {}", normalize(&absolute(&path)).display()))?)?;
            if open {
                std::process::Command::new("xdg-open")
                    .arg(&url)
                    .spawn()
                    .map_err(|e| format!("xdg-open: {}", e))?;
            } else {
                println!("{}", url);
            }
        }
        Cmd::Status { paths } => {
            for p in paths {
                let abs = normalize(&absolute(&p));
                let status = conns.to(&by_path(&p))?.request(&format!("STATUS {}", abs.display()))?;
                println!("{}\t{}", status, abs.display());
            }
        }
        Cmd::Integrations => {
            let json = check(conns.to(&fixed)?.request("INTEGRATIONS")?)?;
            let v: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            for p in v.as_array().into_iter().flatten() {
                let s = |k: &str| p.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                let b = |k: &str| p.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
                let list = |k: &str| {
                    p.get(k)
                        .and_then(|x| x.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(","))
                        .unwrap_or_default()
                };
                let adapter = if p.get("adapter_client_ids").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()) {
                    format!(
                        " adapter={}{}{}",
                        if b("adapter_installed") { "installed" } else { "missing" },
                        if b("adapter_connected") { ",connected" } else { "" },
                        p.get("adapter_needs_package")
                            .and_then(|v| v.as_str())
                            .map(|pkg| format!(",needs:{pkg}"))
                            .unwrap_or_default()
                    )
                } else {
                    String::new()
                };
                let required_by = list("required_by");
                println!(
                    "{:<8} {:<9} {:<4} mode={:<4} installed={:<5}{}{}",
                    s("kind"),
                    s("id"),
                    if b("enabled") { "on" } else { "off" },
                    s("mode"),
                    b("installed"),
                    adapter,
                    if required_by.is_empty() { String::new() } else { format!(" required-by={}", required_by) },
                );
            }
        }
        Cmd::IntegrationSet { profile, mode } => {
            check(conns.to(&fixed)?.request(&format!("INTEGRATION_SET {} {}", profile, mode))?)?;
        }
        Cmd::Clients => println!("{}", check(conns.to(&fixed)?.request("CLIENTS")?)?),
        Cmd::Watch => {
            let c = conns.to(&fixed)?;
            c.stream.set_read_timeout(None).ok();
            println!("{}", c.request("WATCH")?);
            loop {
                let line = c.read_line()?;
                if line != "PING" {
                    println!("{}", line.replace('\t', "\n  "));
                }
            }
        }
        Cmd::Restart => {
            check(conns.to(&fixed)?.request("RESTART_HANDOFF")?)?;
        }
        Cmd::Raw { line } => println!("{}", conns.to(&fixed)?.request(&line.join(" "))?),
        Cmd::Accounts { plain } => {
            let listed: Vec<AccountInfo> = match &explicit {
                Some(id) => {
                    let one: Vec<_> = accounts.iter().filter(|a| a.id == *id).cloned().collect();
                    if one.is_empty() {
                        return Err(format!("no account '{}' is configured", id));
                    }
                    one
                }
                None => accounts.clone(),
            };
            for (info, probe) in probe_all(&listed, PROBE_TIMEOUT) {
                println!("{}", format_account(&info, &probe, plain));
            }
        }
    }
    Ok(())
}

// ── `ncrs-ctl accounts` ──────────────────────────────────────────────────────

/// A detached thread. `clippy.toml` sends daemon threads through `bg::` to bound
/// their number; this is a short-lived CLI that starts a handful, and a probe that
/// overruns has to be abandoned rather than joined, which `std::thread::scope` cannot do.
#[allow(clippy::disallowed_methods)]
fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
    std::thread::spawn(f)
}

/// How long one account's daemon gets to answer. Short on purpose: a wedged daemon
/// must make the listing slow by this much, not hang it.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// What a cheap connect + HELLO found at an account's socket.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// Answered HELLO.
    Running { version: String },
    /// No socket file: the daemon is not running.
    Stopped,
    /// A socket file nobody listens on (left behind by a daemon that died).
    Stale,
    /// Connected, or tried to, but no reply within the timeout.
    Unresponsive,
    /// Anything else: a refusal, a malformed reply, a permission problem.
    Error(String),
}

impl Probe {
    fn state(&self) -> &'static str {
        match self {
            Probe::Running { .. } => "running",
            Probe::Stopped => "stopped",
            Probe::Stale => "stale",
            Probe::Unresponsive => "unresponsive",
            Probe::Error(_) => "error",
        }
    }
}

fn classify_io(e: &std::io::Error) -> Probe {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => Probe::Stopped,
        ConnectionRefused => Probe::Stale,
        WouldBlock | TimedOut => Probe::Unresponsive,
        _ => Probe::Error(e.to_string()),
    }
}

/// The version in an `OK\t<proto>\t<version>\t<mount>\t<caps>[\t<account>]` reply.
fn parse_hello(reply: &str) -> Result<String, String> {
    let mut f = reply.split('\t');
    match (f.next(), f.next(), f.next()) {
        (Some("OK"), Some(_proto), Some(version)) => Ok(version.to_string()),
        _ => Err(format!("unexpected reply {:?}", reply)),
    }
}

/// Connect and say HELLO on `sock`, within `timeout` in total. The connect itself can
/// block when a daemon is wedged with a full accept queue, so the work runs on a
/// thread that is simply abandoned if it overruns.
fn probe_socket(sock: &Path, timeout: Duration) -> Probe {
    let (tx, rx) = std::sync::mpsc::channel();
    let sock = sock.to_path_buf();
    spawn(move || {
        let _ = tx.send(hello(&sock, timeout));
    });
    rx.recv_timeout(timeout).unwrap_or(Probe::Unresponsive)
}

fn hello(sock: &Path, timeout: Duration) -> Probe {
    let stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(e) => return classify_io(&e),
    };
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut w = &stream;
    if let Err(e) = writeln!(w, "HELLO ncrs-ctl {}", ncrs_core::ipc::PROTOCOL_VERSION) {
        return classify_io(&e);
    }
    let mut reply = String::new();
    match BufReader::new(&stream).read_line(&mut reply) {
        Ok(0) => Probe::Error("closed the connection".into()),
        Ok(_) => match parse_hello(reply.trim_end_matches(['\n', '\r'])) {
            Ok(version) => Probe::Running { version },
            Err(e) => Probe::Error(e),
        },
        Err(e) => classify_io(&e),
    }
}

/// Probes every account at once, so the whole listing takes about one timeout.
fn probe_all(accounts: &[AccountInfo], timeout: Duration) -> Vec<(AccountInfo, Probe)> {
    let handles: Vec<_> = accounts
        .iter()
        .map(|a| {
            let sock = a.socket_path.clone();
            spawn(move || probe_socket(&sock, timeout))
        })
        .collect();
    accounts
        .iter()
        .cloned()
        .zip(handles)
        .map(|(a, h)| (a, h.join().unwrap_or(Probe::Unresponsive)))
        .collect()
}

/// One line per account, no header. `plain` is tab-separated for scripts
/// (`id state mount url unit`, `-` for an empty field); otherwise the aligned
/// `key=value` style `integrations` uses.
fn format_account(a: &AccountInfo, probe: &Probe, plain: bool) -> String {
    let dash = |s: String| if s.is_empty() { "-".to_string() } else { s };
    let mount = dash(a.mount_point.as_deref().map(|m| m.display().to_string()).unwrap_or_default());
    let url = dash(a.url.clone().unwrap_or_default());
    let detail = match probe {
        Probe::Running { version } => format!(" version={version}"),
        Probe::Error(e) => format!(" ({e})"),
        _ => String::new(),
    };
    if plain {
        format!("{}\t{}\t{}\t{}\t{}", a.id, probe.state(), mount, url, a.unit)
    } else {
        format!("{:<12} {:<12} unit={} mount={} url={}{}", a.id, probe.state(), a.unit, mount, url, detail)
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ncrs-ctl: {}", e);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("ncrs-ctl").chain(args.iter().copied())).unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    #[test]
    fn the_account_flag_works_before_or_after_every_subcommand() {
        for args in [
            &["-a", "work", "status", "/x"][..],
            &["--account", "work", "status", "/x"],
            &["--account=work", "status", "/x"],
            &["status", "/x", "-a", "work"],
            &["status", "-a", "work", "/x"],
            &["status", "/x", "--account", "work"],
            &["status", "/x", "-awork"],
        ] {
            let cli = parse(args);
            assert_eq!(cli.account.as_deref(), Some("work"), "{args:?}");
            assert!(matches!(cli.cmd, Cmd::Status { ref paths } if paths == &[PathBuf::from("/x")]), "{args:?}");
        }
    }

    #[test]
    fn without_the_flag_there_is_no_account() {
        for args in [&["status", "/x"][..], &["keep", "/a", "/b"], &["clients"], &["accounts"], &["raw", "HELLO", "x", "3"]] {
            assert_eq!(parse(args).account, None, "{args:?}");
        }
    }

    #[test]
    fn every_subcommand_accepts_the_flag() {
        for args in [
            &["keep", "/a", "-a", "w"][..],
            &["evict", "/a", "-a", "w"],
            &["weburl", "/a", "--open", "-a", "w"],
            &["integrations", "-a", "w"],
            &["integration-set", "x", "on", "-a", "w"],
            &["clients", "-a", "w"],
            &["watch", "-a", "w"],
            &["restart", "-a", "w"],
            &["raw", "STATUS", "/a", "-a", "w"],
            &["accounts", "--plain", "-a", "w"],
        ] {
            assert_eq!(parse(args).account.as_deref(), Some("w"), "{args:?}");
        }
    }

    #[test]
    fn raw_keeps_its_words_and_a_double_dash_keeps_dashed_paths() {
        let cli = parse(&["raw", "STATUS", "/a b"]);
        assert!(matches!(cli.cmd, Cmd::Raw { ref line } if line == &["STATUS", "/a b"]));
        let cli = parse(&["status", "--", "-a"]);
        assert_eq!(cli.account, None);
        assert!(matches!(cli.cmd, Cmd::Status { ref paths } if paths == &[PathBuf::from("-a")]));
    }

    #[test]
    fn accounts_takes_plain() {
        assert!(matches!(parse(&["accounts"]).cmd, Cmd::Accounts { plain: false }));
        assert!(matches!(parse(&["accounts", "--plain"]).cmd, Cmd::Accounts { plain: true }));
    }

    fn info(id: &str, mount: Option<&str>, url: Option<&str>) -> AccountInfo {
        let id = AccountId::parse(id).unwrap();
        AccountInfo {
            config_path: PathBuf::from("/c.yaml"),
            socket_path: PathBuf::from("/s.sock"),
            unit: account::unit_name(&id),
            url: url.map(str::to_string),
            mount_point: mount.map(PathBuf::from),
            id,
        }
    }

    #[test]
    fn hello_replies_are_parsed_with_or_without_the_account_field() {
        assert_eq!(parse_hello("OK\t3\t0.1.93\t/m\tkeep,accounts\twork").unwrap(), "0.1.93");
        assert_eq!(parse_hello("OK\t3\t0.1.80\t/m\tkeep").unwrap(), "0.1.80");
        assert!(parse_hello("error: usage").is_err());
        assert!(parse_hello("OK\t3").is_err());
        assert!(parse_hello("").is_err());
    }

    #[test]
    fn io_errors_map_to_states() {
        use std::io::{Error, ErrorKind};
        assert_eq!(classify_io(&Error::from(ErrorKind::NotFound)), Probe::Stopped);
        assert_eq!(classify_io(&Error::from(ErrorKind::ConnectionRefused)), Probe::Stale);
        assert_eq!(classify_io(&Error::from(ErrorKind::WouldBlock)), Probe::Unresponsive);
        assert_eq!(classify_io(&Error::from(ErrorKind::TimedOut)), Probe::Unresponsive);
        assert!(matches!(classify_io(&Error::from(ErrorKind::PermissionDenied)), Probe::Error(_)));
    }

    #[test]
    fn the_plain_format_is_tab_separated_with_dashes_for_gaps() {
        let a = info("work", Some("/home/u/NC-work"), Some("https://b.example/remote.php/dav/files/me/"));
        let running = Probe::Running { version: "0.1.93".into() };
        assert_eq!(
            format_account(&a, &running, true),
            "work\trunning\t/home/u/NC-work\thttps://b.example/remote.php/dav/files/me/\tncrs@work.service"
        );
        let bare = info("default", None, None);
        assert_eq!(format_account(&bare, &Probe::Stopped, true), "default\tstopped\t-\t-\tncrs.service");
    }

    #[test]
    fn the_human_format_has_no_header_and_names_the_unit_mount_and_url() {
        let a = info("work", Some("/m"), Some("https://x/"));
        let line = format_account(&a, &Probe::Unresponsive, false);
        assert!(line.starts_with("work "), "{line}");
        assert!(line.contains("unresponsive") && line.contains("unit=ncrs@work.service"), "{line}");
        assert!(line.contains("mount=/m") && line.contains("url=https://x/"), "{line}");
        assert!(format_account(&a, &Probe::Running { version: "1".into() }, false).ends_with("version=1"));
    }

    fn tmp_sock(name: &str) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(name);
        (d, p)
    }

    #[test]
    fn a_missing_socket_is_stopped() {
        let (_d, sock) = tmp_sock("none.sock");
        assert_eq!(probe_socket(&sock, Duration::from_millis(500)), Probe::Stopped);
    }

    #[test]
    fn a_socket_file_with_no_listener_is_stale() {
        let (_d, sock) = tmp_sock("stale.sock");
        drop(UnixListener::bind(&sock).unwrap()); // the file stays behind
        assert_eq!(probe_socket(&sock, Duration::from_millis(500)), Probe::Stale);
    }

    #[test]
    fn a_daemon_that_answers_hello_is_running() {
        let (_d, sock) = tmp_sock("ok.sock");
        let l = UnixListener::bind(&sock).unwrap();
        spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            assert!(line.starts_with("HELLO ncrs-ctl "), "{line}");
            writeln!(&s, "OK\t3\t9.9.9\t/m\tkeep\twork").unwrap();
        });
        assert_eq!(probe_socket(&sock, Duration::from_secs(5)), Probe::Running { version: "9.9.9".into() });
    }

    #[test]
    fn a_wedged_daemon_cannot_hang_the_listing() {
        let (_d, sock) = tmp_sock("wedged.sock");
        let l = UnixListener::bind(&sock).unwrap();
        // Accepts (the kernel does that for us) but never reads or answers.
        let started = std::time::Instant::now();
        assert_eq!(probe_socket(&sock, Duration::from_millis(300)), Probe::Unresponsive);
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(l);
    }

    #[test]
    fn probing_several_accounts_keeps_their_order() {
        let (_d, ok_sock) = tmp_sock("a.sock");
        let l = UnixListener::bind(&ok_sock).unwrap();
        spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            writeln!(&s, "OK\t3\t1.0\t/m\tkeep").unwrap();
        });
        let mut a = info("default", None, None);
        a.socket_path = ok_sock;
        let mut b = info("work", None, None);
        b.socket_path = PathBuf::from("/nonexistent-dir/ncrs-work.sock");
        let out = probe_all(&[a, b], Duration::from_secs(5));
        assert_eq!(out[0].0.id.as_str(), "default");
        assert_eq!(out[0].1, Probe::Running { version: "1.0".into() });
        assert_eq!(out[1].0.id.as_str(), "work");
        assert_eq!(out[1].1, Probe::Stopped);
    }
}
