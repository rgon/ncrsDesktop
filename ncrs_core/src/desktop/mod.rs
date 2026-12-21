//! Desktop / file-browser integration profiles.
//!
//! Every file browser brings its own expectations about a mount: an indexer
//! that crawls it (Tracker, Baloo), a MIME sniffer that reads file heads
//! (GLib), a thumbnail cache layout, temp files it writes next to documents.
//! On a remote mount each of those can turn into a download storm, so ncrs
//! answers them locally, and *how* it does so depends on the browser.
//!
//! Rather than scattering per-browser special cases through the FUSE layer,
//! "support X" is expressed as a [`profiles::Profile`]: a *toolkit* profile
//! (GIO, KIO) bundles reusable [`Component`]s — sniffing, thumbnails, the
//! desktop's indexer — and a *browser* profile (Nautilus, Dolphin, …) adds its
//! shell adapter and requires its toolkit. The [`Manager`] resolves which
//! profiles are enabled (by default: what is installed; a toolkit is also kept
//! on while an enabled browser requires it), activates their components, and
//! publishes one immutable [`DesktopPolicy`] that the FUSE hot paths read via
//! [`policy()`].
//!
//! One daemon runs per Nextcloud account, but profiles, indexer exclusions and
//! the profile store are machine-wide. Every write to them is therefore a
//! locked read-modify-write ([`store::Store::transact`]) that touches only this
//! daemon's own mount point, and the in-memory copy is refreshed from disk so a
//! choice made through one daemon is seen by the others.
//!
//! The service owns all of this. The GUI and `ncrs-ctl` only list and toggle
//! whole profiles over IPC (`INTEGRATIONS`, `INTEGRATION_SET`); components are
//! never exposed individually.

pub mod detect;
pub mod indexer;
pub mod process;
pub mod profiles;
pub mod sniff;
pub mod store;
pub mod thumbguard;
pub mod toolkit;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::{MutexExt, RwLockExt};
use profiles::{Profile, ProfileKind};
use detect::DetectEnv;
use store::{Mode, Store};

/// Reusable building blocks shared between browser profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentId {
    /// GLib/GIO: magic-byte MIME sniffing, GIO atomic-write temps, freedesktop thumbnails.
    Gio,
    /// KDE Frameworks KIO: thumbnail sizes used by Dolphin.
    Kio,
    /// GNOME Tracker indexer.
    Tracker,
    /// KDE Baloo indexer.
    Baloo,
}

/// Which freedesktop thumbnail sizes the service pre-fills from server previews.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThumbnailSizes {
    /// `~/.cache/thumbnails/normal` (128 px).
    pub normal: bool,
    /// `~/.cache/thumbnails/large` (256 px), used by KIO at larger zoom or HiDPI.
    pub large: bool,
}

/// The merged, immutable view of every active component, read by the FUSE layer.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopPolicy {
    /// Overlay a synthetic `/.trackerignore` onto the mount root (Tracker).
    pub tracker_ignore: bool,
    /// File-type probes answered from cached metadata so MIME detection never
    /// downloads a file (see [`sniff`]).
    pub sniff_probes: Vec<sniff::SniffProbe>,
    /// Name prefixes of toolkit atomic-write temps: hidden from listings and,
    /// if configured, purged from the server when found orphaned.
    pub hidden_temp_prefixes: Vec<&'static str>,
    pub thumbnails: ThumbnailSizes,
    /// Processes refused when they open an uncached file, so the server
    /// preview is the only thumbnail source (see [`thumbguard`]).
    pub thumbnailer_guard: Vec<process::ProcessMatch>,
    /// Components this policy was built from (diagnostics).
    pub components: BTreeSet<ComponentId>,
}

impl DesktopPolicy {
    /// Nothing active.
    pub fn empty() -> Self {
        DesktopPolicy {
            tracker_ignore: false,
            sniff_probes: Vec::new(),
            hidden_temp_prefixes: Vec::new(),
            thumbnails: ThumbnailSizes::default(),
            thumbnailer_guard: Vec::new(),
            components: BTreeSet::new(),
        }
    }

    /// Built from a set of components.
    pub fn from_components<I: IntoIterator<Item = ComponentId>>(ids: I) -> Self {
        let mut p = DesktopPolicy::empty();
        for id in ids {
            component(id).contribute(&mut p);
            p.components.insert(id);
        }
        p
    }

    /// What ncrs did before profiles existed (GIO + Tracker). Used until the
    /// manager has resolved the real set, and by code paths/tests that never
    /// start one, so behaviour is unchanged unless profiles say otherwise.
    pub fn legacy_default() -> Self {
        DesktopPolicy::from_components([ComponentId::Gio, ComponentId::Tracker])
    }

    pub fn add_sniff_probe(&mut self, probe: sniff::SniffProbe) {
        if !self.sniff_probes.contains(&probe) {
            self.sniff_probes.push(probe);
        }
    }

    /// The probe a read-only open of an uncached file with these flags, by
    /// process `pid`, is — if any. Both the read signature and the probe's
    /// process condition must hold.
    pub fn sniff_probe_for_open(&self, flags: i32, pid: u32) -> Option<&sniff::SniffProbe> {
        self.sniff_probes.iter().find(|p| p.matches_open(flags) && p.matches_process(pid))
    }

    /// Whether `name` is a MIME-type xattr some active probe's toolkit reads.
    pub fn serves_mime_xattr(&self, name: &[u8]) -> bool {
        self.sniff_probes.iter().any(|p| p.xattr.is_some_and(|x| x.as_bytes() == name))
    }

    pub fn add_thumbnailer(&mut self, m: process::ProcessMatch) {
        if !self.thumbnailer_guard.contains(&m) {
            self.thumbnailer_guard.push(m);
        }
    }

    pub fn is_hidden_temp(&self, name: &str) -> bool {
        self.hidden_temp_prefixes.iter().any(|p| name.starts_with(p))
    }
}

/// Context handed to components when they apply side effects.
pub struct ComponentCtx<'a> {
    pub mount_point: &'a Path,
    pub env: &'a DetectEnv,
    pub store: &'a mut Store,
}

/// One reusable integration building block.
pub trait Component: Send + Sync {
    fn id(&self) -> ComponentId;
    /// Fold this component's in-process behaviour into the policy.
    fn contribute(&self, policy: &mut DesktopPolicy);
    /// Apply out-of-process side effects when the component becomes active
    /// (e.g. register an indexer exclusion). Must be idempotent.
    fn activate(&self, _ctx: &mut ComponentCtx) -> Result<(), String> {
        Ok(())
    }
    /// Undo exactly what `activate` did (and nothing the user set themselves).
    fn deactivate(&self, _ctx: &mut ComponentCtx) -> Result<(), String> {
        Ok(())
    }
}

pub const ALL_COMPONENTS: &[ComponentId] = &[ComponentId::Gio, ComponentId::Kio, ComponentId::Tracker, ComponentId::Baloo];

pub fn component(id: ComponentId) -> &'static dyn Component {
    match id {
        ComponentId::Gio => &toolkit::gio::Gio,
        ComponentId::Kio => &toolkit::kio::Kio,
        ComponentId::Tracker => &indexer::tracker::Tracker,
        ComponentId::Baloo => &indexer::baloo::Baloo,
    }
}

// ── Published policy ─────────────────────────────────────────────────────────

fn policy_slot() -> &'static RwLock<Arc<DesktopPolicy>> {
    static SLOT: OnceLock<RwLock<Arc<DesktopPolicy>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(Arc::new(DesktopPolicy::legacy_default())))
}

/// The current policy. Cheap (a read lock and an `Arc` clone); take it once
/// per operation rather than per directory entry.
pub fn policy() -> Arc<DesktopPolicy> {
    policy_slot().safe_read().clone()
}

fn publish(p: DesktopPolicy) {
    let mut slot = policy_slot().safe_write();
    if **slot != p {
        log::info!("desktop policy: components {:?}", p.components);
        *slot = Arc::new(p);
    }
}

// ── Manager ──────────────────────────────────────────────────────────────────

/// One profile as reported over IPC (`INTEGRATIONS`).
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProfileStatus {
    pub id: &'static str,
    pub kind: ProfileKind,
    pub name: &'static str,
    pub summary: &'static str,
    pub installed: bool,
    pub mode: Mode,
    /// Effective state: own mode resolved, or kept on by `required_by`.
    pub enabled: bool,
    pub requires: &'static [&'static str],
    /// Enabled profiles that keep this one on.
    pub required_by: Vec<&'static str>,
    pub adapter_client_ids: &'static [&'static str],
    pub adapter_installed: bool,
    /// System package the adapter still needs before it can load.
    pub adapter_needs_package: Option<&'static str>,
    pub adapter_connected: bool,
}

struct State {
    store: Store,
    /// Components whose side effects are currently applied.
    active: BTreeSet<ComponentId>,
    /// Last detection result per profile id.
    installed: HashMap<&'static str, bool>,
    /// No reconcile has run yet in this process.
    first: bool,
}

pub struct Manager {
    mount_point: PathBuf,
    env: DetectEnv,
    store_path: Option<PathBuf>,
    profiles: &'static [Profile],
    state: Mutex<State>,
    /// Publish into the process-wide policy slot (off in unit tests, which
    /// inspect [`Manager::current_policy`] instead).
    publish_global: bool,
}

impl Manager {
    /// The service's manager: real environment, state in the machine-wide
    /// store shared with every other account's daemon.
    pub fn for_service(mount_point: PathBuf) -> Self {
        Self::new(mount_point, DetectEnv::from_env(), Some(store::default_path()), profiles::PROFILES, true)
    }

    pub fn new(
        mount_point: PathBuf,
        env: DetectEnv,
        store_path: Option<PathBuf>,
        profiles: &'static [Profile],
        publish_global: bool,
    ) -> Self {
        let store = store_path.as_deref().map(Store::load).unwrap_or_default();
        Manager {
            mount_point,
            env,
            store_path,
            profiles,
            state: Mutex::new(State { store, active: BTreeSet::new(), installed: HashMap::new(), first: true }),
            publish_global,
        }
    }

    /// Detect, resolve and apply. Called at service start and on every listing,
    /// so installing or removing a browser takes effect without a restart.
    pub fn refresh(&self) {
        let mut st = self.state.safe_lock();
        self.reload_locked(&mut st);
        self.detect_locked(&mut st);
        self.reconcile_locked(&mut st);
    }

    fn detect_locked(&self, st: &mut State) {
        for p in self.profiles {
            let installed = p.detect.is_installed(&self.env);
            if st.installed.insert(p.id, installed) != Some(installed) {
                log::info!("desktop profile {}: {}", p.id, if installed { "installed" } else { "not installed" });
            }
        }
    }

    /// The profile's own resolution: the user's choice, else installed-ness.
    fn own_enabled(&self, st: &State, p: &Profile) -> bool {
        match st.store.mode(p.id) {
            Mode::On => true,
            Mode::Off => false,
            Mode::Auto => st.installed.get(p.id).copied().unwrap_or(false),
        }
    }

    /// Enabled browsers that require `p` (keeping it on regardless of its own mode).
    fn required_by(&self, st: &State, p: &Profile) -> Vec<&'static str> {
        self.profiles
            .iter()
            .filter(|q| q.requires.contains(&p.id) && self.own_enabled(st, q))
            .map(|q| q.id)
            .collect()
    }

    fn enabled_locked(&self, st: &State, p: &Profile) -> bool {
        self.own_enabled(st, p) || !self.required_by(st, p).is_empty()
    }

    fn wanted_components(&self, st: &State) -> BTreeSet<ComponentId> {
        self.profiles
            .iter()
            .filter(|p| self.enabled_locked(st, p))
            .flat_map(|p| p.components.iter().copied())
            .collect()
    }

    /// Adopt what other daemons (or the CLI) wrote since we last looked: a mode
    /// chosen through one account's daemon applies machine-wide.
    fn reload_locked(&self, st: &mut State) {
        if let Some(path) = &self.store_path {
            st.store = Store::load(path);
        }
    }

    fn reconcile_locked(&self, st: &mut State) {
        let wanted = self.wanted_components(st);
        // In-process behaviour first: it is instant, while side effects may
        // shell out (balooctl) for a few seconds.
        if self.publish_global {
            publish(DesktopPolicy::from_components(wanted.iter().copied()));
        }
        let to_start: Vec<ComponentId> = wanted.difference(&st.active).copied().collect();
        // On the first pass also stop every unwanted component, so a side
        // effect recorded by a previous run (e.g. a Baloo exclusion for a
        // profile that has since been disabled) is undone. Deactivation only
        // touches what the store says we applied for this mount point, so this
        // is a no-op otherwise.
        let to_stop: Vec<ComponentId> = if st.first {
            ALL_COMPONENTS.iter().copied().filter(|c| !wanted.contains(c)).collect()
        } else {
            st.active.difference(&wanted).copied().collect()
        };
        if to_stop.is_empty() && to_start.is_empty() {
            st.first = false;
            return;
        }
        let mount_point = &self.mount_point;
        let env = &self.env;
        let apply = |store: &mut Store| -> (Vec<ComponentId>, Vec<ComponentId>) {
            let mut stopped = Vec::new();
            let mut started = Vec::new();
            for &id in &to_stop {
                let mut ctx = ComponentCtx { mount_point, env, store: &mut *store };
                match component(id).deactivate(&mut ctx) {
                    Ok(()) => stopped.push(id),
                    Err(e) => log::warn!("desktop component {:?}: deactivate failed: {}", id, e),
                }
            }
            for &id in &to_start {
                let mut ctx = ComponentCtx { mount_point, env, store: &mut *store };
                if let Err(e) = component(id).activate(&mut ctx) {
                    // Still counts as active: its in-process behaviour applies, and
                    // the next refresh retries the side effect (activate is idempotent).
                    log::warn!("desktop component {:?}: activate failed: {}", id, e);
                }
                started.push(id);
            }
            (stopped, started)
        };
        // Side effects run under the store lock, on the freshest copy, so two
        // daemons never edit a shared indexer setting or the store at once.
        let result = match &self.store_path {
            Some(path) => Store::transact(path, apply).map(|(r, fresh)| {
                st.store = fresh;
                r
            }),
            None => Ok(apply(&mut st.store)),
        };
        match result {
            Ok((stopped, started)) => {
                st.first = false;
                for id in stopped {
                    st.active.remove(&id);
                }
                st.active.extend(started);
            }
            // Nothing was applied: stay as we were and retry on the next refresh.
            Err(e) => log::warn!("cannot update desktop profile state: {}", e),
        }
    }

    /// Re-detect and report every profile. `is_connected` answers whether an
    /// adapter with a given client-id is connected right now.
    pub fn list(&self, is_connected: &dyn Fn(&str) -> bool) -> Vec<ProfileStatus> {
        let mut st = self.state.safe_lock();
        self.reload_locked(&mut st);
        self.detect_locked(&mut st);
        self.reconcile_locked(&mut st);
        self.profiles
            .iter()
            .map(|p| ProfileStatus {
                id: p.id,
                kind: p.kind,
                name: p.name,
                summary: p.summary,
                installed: st.installed.get(p.id).copied().unwrap_or(false),
                mode: st.store.mode(p.id),
                enabled: self.enabled_locked(&st, p),
                requires: p.requires,
                required_by: self.required_by(&st, p),
                adapter_client_ids: p.adapter.client_ids,
                adapter_installed: p.adapter.is_installed(&self.env),
                adapter_needs_package: p.adapter.missing_package(&self.env),
                adapter_connected: p.adapter.client_ids.iter().any(|id| is_connected(id)),
            })
            .collect()
    }

    /// Store a user choice for one profile and apply it.
    pub fn set(&self, id: &str, mode: Mode) -> Result<(), String> {
        let Some(profile) = self.profiles.iter().find(|p| p.id == id) else {
            return Err(format!("unknown profile {:?}", id));
        };
        let mut st = self.state.safe_lock();
        match &self.store_path {
            Some(path) => {
                let (_, fresh) = Store::transact(path, |s| s.set_mode(profile.id, mode))
                    .map_err(|e| format!("cannot save desktop profile state to {}: {}", path.display(), e))?;
                st.store = fresh;
            }
            None => st.store.set_mode(profile.id, mode),
        }
        log::info!("desktop profile {} set to {:?}", profile.id, mode);
        self.detect_locked(&mut st);
        self.reconcile_locked(&mut st);
        Ok(())
    }

    /// Resolve now, then keep re-detecting in the background so installing or
    /// removing a browser takes effect without a restart even when no client
    /// ever asks for `INTEGRATIONS`.
    pub fn spawn_refresher(self: &Arc<Self>) {
        let m = self.clone();
        let started = crate::bg::spawn_service("desktop-refresh", move || loop {
            m.refresh();
            std::thread::sleep(std::time::Duration::from_secs(600));
        });
        if let Err(e) = started {
            log::error!("could not start the desktop-profile refresher: {} — profiles update on INTEGRATIONS only", e);
        }
    }

    /// The policy the current profile set resolves to.
    pub fn current_policy(&self) -> DesktopPolicy {
        let st = self.state.safe_lock();
        DesktopPolicy::from_components(self.wanted_components(&st))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use profiles::{AdapterDescriptor, Detect};

    const fn toolkit(id: &'static str, lib: &'static [&'static str], components: &'static [ComponentId]) -> Profile {
        Profile {
            id,
            kind: ProfileKind::Toolkit,
            name: id,
            summary: "",
            detect: Detect { binaries: &[], desktop_files: &[], libraries: lib },
            components,
            requires: &[],
            adapter: AdapterDescriptor::NONE,
        }
    }

    const fn browser(id: &'static str, bin: &'static [&'static str], desktop: &'static [&'static str], requires: &'static [&'static str]) -> Profile {
        Profile {
            id,
            kind: ProfileKind::Browser,
            name: id,
            summary: "",
            detect: Detect { binaries: bin, desktop_files: desktop, libraries: &[] },
            components: &[],
            requires,
            adapter: AdapterDescriptor::NONE,
        }
    }

    static TEST_PROFILES: &[Profile] = &[
        toolkit("gio", &["libgio-2.0.so.0"], &[ComponentId::Gio, ComponentId::Tracker]),
        toolkit("kio", &["libKF6KIOCore.so.6"], &[ComponentId::Kio]),
        browser("nautilus", &["nautilus"], &[], &["gio"]),
        browser("nemo", &["nemo"], &[], &["gio"]),
        browser("dolphin", &[], &["org.kde.dolphin.desktop"], &["kio"]),
    ];

    static MULTI_PROFILES: &[Profile] = &[
        toolkit("kio", &["libKF6KIOCore.so.6"], &[ComponentId::Kio, ComponentId::Baloo]),
        toolkit("gio", &["libgio-2.0.so.0"], &[ComponentId::Gio, ComponentId::Tracker]),
        browser("nautilus", &["nautilus"], &[], &["gio"]),
        browser("dolphin", &[], &["org.kde.dolphin.desktop"], &["kio"]),
    ];

    struct Fixture {
        _dir: tempfile::TempDir,
        bin: PathBuf,
        apps: PathBuf,
        lib: PathBuf,
        env: DetectEnv,
        store: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let share = dir.path().join("share");
        let apps = share.join("applications");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(lib.join("x86_64-linux-gnu")).unwrap();
        let config_home = dir.path().join("config");
        std::fs::create_dir_all(&config_home).unwrap();
        let env = DetectEnv { bin_dirs: vec![bin.clone()], data_dirs: vec![share], lib_dirs: vec![lib.clone()], config_home: Some(config_home) };
        let store = dir.path().join("desktop-profiles.json");
        Fixture { _dir: dir, bin, apps, lib, env, store }
    }

    fn install_bin(f: &Fixture, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = f.bin.join(name);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn install_lib(f: &Fixture, name: &str) {
        std::fs::write(f.lib.join("x86_64-linux-gnu").join(name), b"").unwrap();
    }

    fn manager(f: &Fixture) -> Manager {
        Manager::new(PathBuf::from("/mnt/nc"), f.env.clone(), Some(f.store.clone()), TEST_PROFILES, false)
    }

    /// One daemon of a multi-account setup: its own mount point, the machine's store.
    fn daemon_at(f: &Fixture, mount: &str) -> Manager {
        Manager::new(PathBuf::from(mount), f.env.clone(), Some(f.store.clone()), MULTI_PROFILES, false)
    }

    fn rc_path(f: &Fixture) -> PathBuf {
        f.env.config_home.clone().unwrap().join("baloofilerc")
    }

    fn rc_excludes(f: &Fixture) -> Vec<String> {
        indexer::baloo::excludes(&std::fs::read_to_string(rc_path(f)).unwrap())
    }

    fn enabled(m: &Manager) -> Vec<&'static str> {
        m.list(&|_| false).into_iter().filter(|p| p.enabled).map(|p| p.id).collect()
    }

    #[test]
    fn auto_follows_installation() {
        let f = fixture();
        install_bin(&f, "nautilus");
        let m = manager(&f);
        // Nautilus pulls its toolkit in even though libgio is not "installed" here.
        assert_eq!(enabled(&m), vec!["gio", "nautilus"]);
        // Installing Dolphin later flips its default (and its toolkit) without a restart.
        std::fs::write(f.apps.join("org.kde.dolphin.desktop"), "[Desktop Entry]\n").unwrap();
        assert_eq!(enabled(&m), vec!["gio", "kio", "nautilus", "dolphin"]);
        std::fs::remove_file(f.bin.join("nautilus")).unwrap();
        assert_eq!(enabled(&m), vec!["kio", "dolphin"]);
    }

    #[test]
    fn toolkit_profile_is_detected_independently_of_browsers() {
        // A KDE desktop with GTK apps: GLib is installed, Nautilus is not. The
        // GIO workarounds must still apply for those apps.
        let f = fixture();
        install_lib(&f, "libgio-2.0.so.0");
        std::fs::write(f.apps.join("org.kde.dolphin.desktop"), "[Desktop Entry]\n").unwrap();
        let m = manager(&f);
        assert_eq!(enabled(&m), vec!["gio", "kio", "dolphin"]);
        let p = m.current_policy();
        assert!(!p.sniff_probes.is_empty() && p.thumbnails.large);
    }

    #[test]
    fn non_executable_file_is_not_an_installed_binary() {
        let f = fixture();
        std::fs::write(f.bin.join("nautilus"), "").unwrap();
        assert!(enabled(&manager(&f)).is_empty());
    }

    #[test]
    fn explicit_choice_overrides_detection_and_persists() {
        let f = fixture();
        install_bin(&f, "nautilus");
        let m = manager(&f);
        m.set("nautilus", Mode::Off).unwrap();
        m.set("dolphin", Mode::On).unwrap();
        assert_eq!(enabled(&m), vec!["kio", "dolphin"]);
        // A fresh manager (service restart) reads the stored choices back.
        let m2 = manager(&f);
        assert_eq!(enabled(&m2), vec!["kio", "dolphin"]);
        // Reset to auto: back to detection.
        m2.set("nautilus", Mode::Auto).unwrap();
        m2.set("dolphin", Mode::Auto).unwrap();
        assert_eq!(enabled(&m2), vec!["gio", "nautilus"]);
    }

    #[test]
    fn a_required_toolkit_stays_on_and_reports_why() {
        let f = fixture();
        install_bin(&f, "nautilus");
        install_bin(&f, "nemo");
        let m = manager(&f);
        m.set("gio", Mode::Off).unwrap();
        let gio = m.list(&|_| false).into_iter().find(|p| p.id == "gio").unwrap();
        assert!(gio.enabled, "Nautilus and Nemo still need it");
        assert_eq!(gio.mode, Mode::Off);
        assert_eq!(gio.required_by, vec!["nautilus", "nemo"]);
        assert!(!m.current_policy().sniff_probes.is_empty());
        m.set("nautilus", Mode::Off).unwrap();
        assert!(!m.current_policy().sniff_probes.is_empty(), "Nemo alone still needs it");
        m.set("nemo", Mode::Off).unwrap();
        let p = m.current_policy();
        assert!(p.sniff_probes.is_empty() && !p.tracker_ignore);
    }

    #[test]
    fn unknown_profile_is_rejected() {
        let f = fixture();
        assert!(manager(&f).set("finder", Mode::On).is_err());
    }

    #[test]
    fn legacy_default_matches_pre_profile_behaviour() {
        let p = DesktopPolicy::legacy_default();
        assert!(p.tracker_ignore);
        // Our own test process has GLib? No — so even O_NOATIME is not a probe from us.
        let probe = &p.sniff_probes[0];
        assert!(probe.matches_open(libc::O_NOATIME));
        assert!(p.sniff_probe_for_open(libc::O_NOATIME, std::process::id()).is_none());
        assert!(p.serves_mime_xattr(b"user.xdg.mime.type"));
        assert!(p.is_hidden_temp(".goutputstream-ABC123"));
        assert!(p.is_hidden_temp(".xdp-foo"));
        assert!(!p.is_hidden_temp("report.odt"));
        assert!(p.thumbnails.normal && !p.thumbnails.large);
    }

    #[test]
    fn kio_adds_large_thumbnails() {
        let p = DesktopPolicy::from_components([ComponentId::Kio]);
        assert!(p.thumbnails.normal && p.thumbnails.large);
        assert!(p.sniff_probes.is_empty(), "KIO declares no probe until Qt's is measured");
        assert!(p.thumbnailer_guard.contains(&process::ProcessMatch::CmdlineContains("/kio/thumbnail.so")));
    }

    #[test]
    fn two_daemons_share_modes_but_keep_their_own_indexer_exclusions() {
        let f = fixture();
        // Baloo is installed and the user already excludes a folder.
        std::fs::write(rc_path(&f), "[General]\nexclude folders[$e]=/user/own/\n").unwrap();
        std::fs::write(f.apps.join("org.kde.dolphin.desktop"), "[Desktop Entry]\n").unwrap();
        let (a, b) = (daemon_at(&f, "/mnt/a"), daemon_at(&f, "/mnt/b"));
        assert_eq!(enabled(&a), vec!["kio", "dolphin"]);
        assert_eq!(enabled(&b), vec!["kio", "dolphin"]);
        assert_eq!(rc_excludes(&f), vec!["/user/own/", "/mnt/a/", "/mnt/b/"]);
        let applied = Store::load(&f.store).applied;
        assert_eq!(applied.len(), 2, "one record per mount: {:?}", applied);

        // The user turns Dolphin off through A: a machine-wide choice, which B adopts too.
        a.set("dolphin", Mode::Off).unwrap();
        assert!(enabled(&a).is_empty());
        assert_eq!(b.list(&|_| false).into_iter().find(|p| p.id == "dolphin").unwrap().mode, Mode::Off);
        assert!(enabled(&b).is_empty());
        assert_eq!(rc_excludes(&f), vec!["/user/own/"], "both mounts' entries removed by their own daemons, the user's kept");
        assert!(Store::load(&f.store).applied.is_empty());
        assert_eq!(Store::load(&f.store).mode("dolphin"), Mode::Off);

        // Back on through B; each daemon re-adds only its own.
        b.set("dolphin", Mode::Auto).unwrap();
        a.refresh();
        assert_eq!(rc_excludes(&f), vec!["/user/own/", "/mnt/b/", "/mnt/a/"]);
    }

    #[test]
    fn one_daemon_disabling_cannot_remove_the_other_mounts_exclusion() {
        let f = fixture();
        std::fs::write(rc_path(&f), "[General]\n").unwrap();
        std::fs::write(f.apps.join("org.kde.dolphin.desktop"), "[Desktop Entry]\n").unwrap();
        let (a, b) = (daemon_at(&f, "/mnt/a"), daemon_at(&f, "/mnt/b"));
        a.refresh();
        b.refresh();
        // Only A has seen the mode change; B has not refreshed since.
        a.set("dolphin", Mode::Off).unwrap();
        let s = Store::load(&f.store);
        assert_eq!(s.applied.len(), 1, "A removed exactly its own record");
        assert_eq!(rc_excludes(&f), vec!["/mnt/b/"]);
    }

    #[allow(clippy::disallowed_methods)] // test scaffolding, not daemon threads
    #[test]
    fn concurrent_daemons_lose_no_mode_change_and_leave_a_consistent_rc() {
        let f = fixture();
        std::fs::write(rc_path(&f), "[General]\nexclude folders[$e]=/user/own/\n").unwrap();
        std::fs::write(f.apps.join("org.kde.dolphin.desktop"), "[Desktop Entry]\n").unwrap();
        install_bin(&f, "nautilus");
        let (a, b) = (std::sync::Arc::new(daemon_at(&f, "/mnt/a")), std::sync::Arc::new(daemon_at(&f, "/mnt/b")));
        let (ta, tb) = (a.clone(), b.clone());
        // A flips the profile that owns the indexer exclusion while B flips an unrelated one.
        let h1 = std::thread::spawn(move || {
            for i in 0..21 {
                ta.set("dolphin", if i % 2 == 0 { Mode::On } else { Mode::Off }).unwrap();
            }
        });
        let h2 = std::thread::spawn(move || {
            for i in 0..21 {
                tb.set("nautilus", if i % 2 == 0 { Mode::Off } else { Mode::On }).unwrap();
                tb.refresh();
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();
        a.refresh();
        b.refresh();
        let s = Store::load(&f.store);
        assert_eq!((s.mode("dolphin"), s.mode("nautilus")), (Mode::On, Mode::Off), "neither daemon's last choice was lost");
        let mut got = rc_excludes(&f);
        got.sort();
        assert_eq!(got, vec!["/mnt/a/", "/mnt/b/", "/user/own/"]);
        assert_eq!(s.applied.len(), 2);
    }
}
