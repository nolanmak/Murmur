//! Dictation as part of the recorder app (docs/specs/MURMUR_MERGE.md D6–D8,
//! D13): the setting, and the decisions the native host makes on its tick.
//!
//! Everything here is plain logic over a [`Platform`], so it is tested
//! against a fake. The real platform (the dictation shell itself, AppKit and
//! `launchctl`) is in `dictation_macos`.

use std::time::Duration;

/// The `settings` key. Its value is `{"enabled":bool}`.
pub const SETTING_KEY: &str = "dictation";

/// The journal line for a mount that failed or stopped itself. No payload.
pub const STOPPED: &str = "dictation: stopped after an internal error";

/// How often the host looks for the old Murmur app while dictation is on.
pub const OLD_APP_POLL: Duration = Duration::from_secs(5);

/// How often the host looks for a remote-desktop session while dictation is
/// on. Dictation's own start gate also refuses in between.
pub const REMOTE_POLL: Duration = Duration::from_secs(2);

#[derive(serde::Serialize, serde::Deserialize)]
struct Setting {
    enabled: bool,
}

/// A stored setting: `None` when the key is absent, otherwise whether
/// dictation is enabled. A malformed value reads as disabled, and the next
/// toggle rewrites it.
#[must_use]
pub fn parse_setting(raw: Option<&str>) -> Option<bool> {
    let raw = raw?;
    Some(serde_json::from_str::<Setting>(raw).is_ok_and(|setting| setting.enabled))
}

/// The value to store.
#[must_use]
pub fn setting_json(enabled: bool) -> String {
    serde_json::json!({ "enabled": enabled }).to_string()
}

/// Traces of the old standalone Murmur app on this Mac.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OldMurmur {
    /// `~/Library/LaunchAgents/com.shipsystems.texttospeech.login.plist` exists.
    pub login_agent: bool,
    /// The system resolves an application for the old bundle identifier.
    pub app_resolves: bool,
}

/// Whether dictation starts enabled: only for someone who used the old app.
/// Everyone else never sees a new permission request (D15).
#[must_use]
pub const fn first_value(old: OldMurmur) -> bool {
    old.login_agent || old.app_resolves
}

/// Read the setting at daemon start, deciding and storing the first value
/// when the key is missing. `probe` runs only then, and before any dictation
/// code, so nothing the merged app writes can influence it. If the write
/// fails, dictation is off for this launch and the probe runs again next
/// launch.
pub fn load_setting(
    stored: Result<Option<String>, String>,
    probe: impl FnOnce() -> OldMurmur,
    store: impl FnOnce(&str) -> Result<(), String>,
) -> bool {
    match stored {
        Err(_) => false,
        Ok(Some(raw)) => parse_setting(Some(&raw)).unwrap_or(false),
        Ok(None) => {
            let enabled = first_value(probe());
            store(&setting_json(enabled)).is_ok() && enabled
        }
    }
}

/// The old standalone app's bundle identifier.
pub const OLD_BUNDLE_ID: &str = "com.shipsystems.texttospeech";

/// The old app's login agent label; its plist is `<label>.plist`.
pub const OLD_LOGIN_AGENT: &str = "com.shipsystems.texttospeech.login";

/// Unload and delete the old app's login agent, so it cannot reopen the old
/// app at the next login and take the hotkey back. `bootout` is given the
/// label and unloads it; that it was not loaded is not an error. Does
/// nothing when the plist is absent, so it is safe on every start. Returns
/// whether there was one.
pub fn remove_login_agent(launch_agents: &std::path::Path, bootout: impl FnOnce(&str)) -> bool {
    let plist = launch_agents.join(format!("{OLD_LOGIN_AGENT}.plist"));
    if !plist.exists() {
        return false;
    }
    // Unloaded before the file goes: launchd keeps a loaded job without it.
    bootout(OLD_LOGIN_AGENT);
    let _ = std::fs::remove_file(&plist);
    true
}

/// Move `~/.local/bin/murmur` from the old app's CLI to this app's. Only a
/// symlink whose target lies in a bundle with the old identifier is touched;
/// a regular file, a symlink elsewhere, or nothing at all is left as it is.
/// `bundle_id` names the bundle a path sits in. Returns whether it changed.
#[cfg(unix)]
pub fn repoint_cli(
    link: &std::path::Path,
    own_cli: &std::path::Path,
    bundle_id: impl Fn(&std::path::Path) -> Option<String>,
) -> bool {
    let Ok(target) = std::fs::read_link(link) else {
        return false;
    };
    let target = if target.is_absolute() {
        target
    } else {
        link.parent().unwrap_or(link).join(target)
    };
    if bundle_id(&target).as_deref() != Some(OLD_BUNDLE_ID) || !own_cli.is_file() {
        return false;
    }
    // Swapped in by rename, so the command is never missing.
    let staged = link.with_extension("fotw-new");
    let _ = std::fs::remove_file(&staged);
    if std::os::unix::fs::symlink(own_cli, &staged).is_err() {
        return false;
    }
    if std::fs::rename(&staged, link).is_err() {
        let _ = std::fs::remove_file(&staged);
        return false;
    }
    true
}

/// What the Dictation submenu says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The setting is off. Nothing of dictation exists in the process.
    Off,
    /// On, but the old Murmur app is running and holds the hotkey.
    Waiting,
    /// Unloaded because this Mac is being controlled from another machine,
    /// whose Control key reaches it. Back when the session ends.
    Remote,
    /// Mounted and working.
    On,
    /// The mount failed or stopped itself. Off and on again retries.
    Failed,
}

impl State {
    /// The status line, or `None` when the dictation shell's own line shows.
    #[must_use]
    pub const fn status_line(self) -> Option<&'static str> {
        match self {
            Self::Off => Some("Dictation is off"),
            Self::Waiting => Some("Quit the old Murmur app to use dictation here"),
            Self::Remote => Some("Dictation is paused while this Mac is controlled remotely"),
            Self::On => None,
            Self::Failed => Some("Dictation stopped. Turn it off and on to retry."),
        }
    }
}

/// What became of the mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountState {
    /// Nothing mounted.
    None,
    /// Mounted and healthy.
    Mounted,
    /// Mounted, but a panic was caught inside it.
    Poisoned,
    /// `mount` returned an error or panicked.
    Failed,
}

/// The state for every combination of the setting, the old app and the mount.
#[must_use]
pub const fn state(enabled: bool, old_app_running: bool, mount: MountState) -> State {
    if !enabled {
        return State::Off;
    }
    match mount {
        MountState::Failed | MountState::Poisoned => State::Failed,
        _ if old_app_running => State::Waiting,
        MountState::Mounted => State::On,
        // Enabled with nothing mounted and nothing in the way lasts only
        // until the next tick mounts.
        MountState::None => State::Off,
    }
}

/// A mounted dictation shell.
pub trait Mount {
    /// A panic was caught inside it; it must be dropped.
    fn poisoned(&self) -> bool;
}

/// What the controller needs from the machine.
pub trait Platform {
    /// The mounted shell. Dropping it leaves nothing of dictation running.
    type Mount: Mount;
    /// Whether the old standalone Murmur app is running.
    fn old_app_running(&mut self) -> bool;
    /// Unload and delete the old app's login agent. Idempotent.
    fn remove_login_agent(&mut self);
    /// Whether a remote-desktop session is open on this Mac.
    fn remote_session(&mut self) -> bool;
    /// Ask the old app to quit. It may ignore that.
    fn quit_old_app(&mut self);
    /// Mount the dictation shell. A panic inside is reported as `Err`.
    fn mount(&mut self) -> Result<Self::Mount, String>;
    /// Store the setting. Must not block.
    fn save(&mut self, enabled: bool);
    /// Write one journal line.
    fn journal(&mut self, line: &str);
}

/// Decides, on the host's tick, whether dictation is mounted.
pub struct Controller<P: Platform> {
    platform: P,
    enabled: bool,
    mount: Option<P::Mount>,
    failed: bool,
    old_app_running: bool,
    next_poll: Duration,
    remote: bool,
    next_remote_poll: Duration,
    /// The login agent was dealt with since dictation was last enabled.
    agent_removed: bool,
}

impl<P: Platform> Controller<P> {
    /// Nothing happens until the first [`tick`](Self::tick).
    pub const fn new(platform: P, enabled: bool) -> Self {
        Self {
            platform,
            enabled,
            mount: None,
            failed: false,
            old_app_running: false,
            next_poll: Duration::ZERO,
            remote: false,
            next_remote_poll: Duration::ZERO,
            agent_removed: false,
        }
    }

    /// One turn on the main thread. Mounts, unmounts, or does nothing.
    pub fn tick(&mut self, now: Duration) {
        if !self.enabled {
            // Disabled: never mounted, and the old app is not even looked for.
            self.mount = None;
            return;
        }
        if !self.agent_removed {
            // Before anything else, so the old app cannot come back at the
            // next login and take the hotkey again.
            self.platform.remove_login_agent();
            self.agent_removed = true;
        }
        if now >= self.next_poll {
            self.old_app_running = self.platform.old_app_running();
            self.next_poll = now + OLD_APP_POLL;
        }
        if now >= self.next_remote_poll {
            self.remote = self.platform.remote_session();
            self.next_remote_poll = now + REMOTE_POLL;
        }
        if self.remote {
            // The other machine's Control key reaches this one.
            self.mount = None;
            return;
        }
        if self.old_app_running {
            // Two event taps would insert every dictation twice.
            self.mount = None;
            return;
        }
        if self.failed {
            return;
        }
        match &self.mount {
            Some(mount) if mount.poisoned() => self.fail(),
            Some(_) => {}
            None => match self.platform.mount() {
                Ok(mount) => self.mount = Some(mount),
                Err(_) => self.fail(),
            },
        }
    }

    fn fail(&mut self) {
        self.mount = None;
        self.failed = true;
        self.platform.journal(STOPPED);
    }

    /// The Dictation item was clicked: flip the setting. The next tick
    /// mounts or unmounts; nothing restarts.
    pub fn toggle(&mut self) {
        self.enabled = !self.enabled;
        self.platform.save(self.enabled);
        self.failed = false;
        self.agent_removed = false;
        self.next_poll = Duration::ZERO;
        self.next_remote_poll = Duration::ZERO;
        if !self.enabled {
            self.mount = None;
            self.old_app_running = false;
            self.remote = false;
        }
    }

    /// "Quit old Murmur" was clicked.
    pub fn quit_old_app(&mut self, now: Duration) {
        self.platform.remove_login_agent();
        self.platform.quit_old_app();
        // It needs a moment to go; look again soon rather than at once.
        self.next_poll = now + Duration::from_secs(1);
    }

    /// The app is quitting: unmount now, before the recorder shell goes.
    pub fn shutdown(&mut self) {
        self.mount = None;
        self.enabled = false;
    }

    /// Where things stand.
    pub fn state(&self) -> State {
        let mount = match &self.mount {
            _ if self.failed => MountState::Failed,
            Some(mount) if mount.poisoned() => MountState::Poisoned,
            Some(_) => MountState::Mounted,
            None => MountState::None,
        };
        if self.enabled && self.remote && !self.failed {
            return State::Remote;
        }
        state(self.enabled, self.old_app_running, mount)
    }

    /// The mounted shell, if any.
    pub const fn mount(&self) -> Option<&P::Mount> {
        self.mount.as_ref()
    }

    /// The platform.
    pub const fn platform(&mut self) -> &mut P {
        &mut self.platform
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[derive(Default)]
    struct Shared {
        old_app_running: Cell<bool>,
        remote: Cell<bool>,
        old_app_ignores_quit: Cell<bool>,
        mount_fails: Cell<bool>,
        poisoned: Cell<bool>,
        alive: Cell<usize>,
        calls: RefCell<Vec<String>>,
    }
    impl Shared {
        fn count(&self, name: &str) -> usize {
            self.calls.borrow().iter().filter(|c| *c == name).count()
        }
    }

    struct FakeMount(Rc<Shared>);
    impl Mount for FakeMount {
        fn poisoned(&self) -> bool {
            self.0.poisoned.get()
        }
    }
    impl Drop for FakeMount {
        fn drop(&mut self) {
            self.0.alive.set(self.0.alive.get() - 1);
        }
    }

    struct Fake(Rc<Shared>);
    impl Platform for Fake {
        type Mount = FakeMount;
        fn old_app_running(&mut self) -> bool {
            self.0.calls.borrow_mut().push("poll".into());
            self.0.old_app_running.get()
        }
        fn remove_login_agent(&mut self) {
            self.0.calls.borrow_mut().push("remove_login_agent".into());
        }
        fn remote_session(&mut self) -> bool {
            self.0.calls.borrow_mut().push("remote".into());
            self.0.remote.get()
        }
        fn quit_old_app(&mut self) {
            self.0.calls.borrow_mut().push("quit_old_app".into());
            if !self.0.old_app_ignores_quit.get() {
                self.0.old_app_running.set(false);
            }
        }
        fn mount(&mut self) -> Result<FakeMount, String> {
            self.0.calls.borrow_mut().push("mount".into());
            if self.0.mount_fails.get() {
                return Err("no shell".into());
            }
            self.0.alive.set(self.0.alive.get() + 1);
            Ok(FakeMount(self.0.clone()))
        }
        fn save(&mut self, enabled: bool) {
            self.0.calls.borrow_mut().push(format!("save {enabled}"));
        }
        fn journal(&mut self, line: &str) {
            self.0.calls.borrow_mut().push(format!("journal {line}"));
        }
    }

    fn controller(enabled: bool) -> (Controller<Fake>, Rc<Shared>) {
        let shared = Rc::new(Shared::default());
        (Controller::new(Fake(shared.clone()), enabled), shared)
    }
    const fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// A remote desktop forwards its Control key, so a Mac being controlled
    /// would dictate whenever Control is held at the other end. Dictation is
    /// unloaded for the session and comes back when it ends.
    #[test]
    fn a_remote_session_unloads_dictation_until_it_ends() {
        let (mut c, shared) = controller(true);
        c.tick(s(0));
        assert_eq!(c.state(), State::On);
        assert_eq!(shared.alive.get(), 1);

        shared.remote.set(true);
        c.tick(s(1));
        assert_eq!(shared.alive.get(), 1, "looked at every 2 s, not every tick");
        c.tick(s(2));
        assert_eq!(c.state(), State::Remote);
        assert_eq!(shared.alive.get(), 0, "nothing of dictation stays loaded");
        for at in 3..30 {
            c.tick(s(at));
        }
        assert_eq!(shared.count("mount"), 1, "not mounted during the session");

        shared.remote.set(false);
        c.tick(s(30));
        assert_eq!(c.state(), State::On);
        assert_eq!(shared.count("mount"), 2, "back when the session ends");
    }

    #[test]
    fn a_session_already_open_at_start_never_mounts() {
        let (mut c, shared) = controller(true);
        shared.remote.set(true);
        c.tick(s(0));
        assert_eq!(c.state(), State::Remote);
        assert_eq!(shared.count("mount"), 0);
    }

    #[test]
    fn disabled_dictation_does_not_look_for_remote_sessions() {
        let (mut c, shared) = controller(false);
        shared.remote.set(true);
        c.tick(s(0));
        assert_eq!(c.state(), State::Off);
        assert_eq!(shared.count("remote"), 0);
    }

    #[test]
    fn the_remote_state_says_why() {
        assert_eq!(
            State::Remote.status_line(),
            Some("Dictation is paused while this Mac is controlled remotely")
        );
    }

    #[test]
    fn the_state_for_every_combination() {
        use MountState::{Failed, Mounted, None, Poisoned};
        for old in [false, true] {
            for mount in [None, Mounted, Poisoned, Failed] {
                assert_eq!(state(false, old, mount), State::Off, "{old} {mount:?}");
            }
            // A failed or poisoned mount stays failed whatever the old app does.
            assert_eq!(state(true, old, Failed), State::Failed);
            assert_eq!(state(true, old, Poisoned), State::Failed);
        }
        assert_eq!(state(true, true, None), State::Waiting);
        assert_eq!(state(true, true, Mounted), State::Waiting);
        assert_eq!(state(true, false, Mounted), State::On);
        assert_eq!(state(true, false, None), State::Off);
    }

    #[test]
    fn each_state_says_what_the_spec_says() {
        assert_eq!(State::Off.status_line(), Some("Dictation is off"));
        assert_eq!(
            State::Waiting.status_line(),
            Some("Quit the old Murmur app to use dictation here")
        );
        assert_eq!(State::On.status_line(), None, "the shell's own line shows");
        assert_eq!(
            State::Failed.status_line(),
            Some("Dictation stopped. Turn it off and on to retry.")
        );
    }

    #[test]
    fn the_setting_round_trips_and_a_malformed_one_is_disabled() {
        assert_eq!(parse_setting(None), None);
        assert_eq!(parse_setting(Some(&setting_json(true))), Some(true));
        assert_eq!(parse_setting(Some(&setting_json(false))), Some(false));
        assert_eq!(setting_json(true), r#"{"enabled":true}"#);
        for bad in ["", "true", "{}", r#"{"enabled":"yes"}"#, "{not json"] {
            assert_eq!(parse_setting(Some(bad)), Some(false), "{bad:?}");
        }
    }

    #[test]
    fn the_first_value_is_on_only_where_the_old_app_was_used() {
        let old = |login_agent, app_resolves| OldMurmur {
            login_agent,
            app_resolves,
        };
        assert!(!first_value(old(false, false)));
        assert!(first_value(old(true, false)), "its login agent is there");
        assert!(first_value(old(false, true)), "the app is installed");
        assert!(first_value(old(true, true)));
    }

    #[test]
    fn a_missing_setting_is_probed_and_written_once() {
        let written = RefCell::new(Vec::new());
        let store = |json: &str| {
            written.borrow_mut().push(json.to_owned());
            Ok(())
        };
        let used = || OldMurmur {
            login_agent: true,
            app_resolves: false,
        };
        assert!(load_setting(Ok(None), used, store));
        assert_eq!(*written.borrow(), [r#"{"enabled":true}"#]);

        // Once stored, the probe never runs again and nothing is rewritten,
        // even after the old app's traces are gone or have appeared.
        let never = || -> OldMurmur { panic!("the probe must not run") };
        let no_store = |_: &str| -> Result<(), String> { panic!("nothing is rewritten") };
        assert!(load_setting(
            Ok(Some(r#"{"enabled":true}"#.into())),
            never,
            no_store
        ));
        assert!(!load_setting(
            Ok(Some(r#"{"enabled":false}"#.into())),
            never,
            no_store
        ));
        assert!(!load_setting(Ok(Some("garbage".into())), never, no_store));

        // A Mac that never had the old app starts off, and that is stored too.
        let stored = Cell::new(false);
        assert!(!load_setting(Ok(None), OldMurmur::default, |json| {
            stored.set(json == r#"{"enabled":false}"#);
            Ok(())
        }));
        assert!(stored.get());
    }

    #[test]
    fn a_failed_first_write_leaves_dictation_off_for_this_launch() {
        let used = || OldMurmur {
            login_agent: true,
            app_resolves: true,
        };
        assert!(!load_setting(Ok(None), used, |_| Err("disk full".into())));
        assert!(!load_setting(
            Err("library locked".into()),
            used,
            |_| Ok(())
        ));
    }

    #[test]
    fn removing_the_login_agent_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.shipsystems.texttospeech.login.plist");
        std::fs::write(&plist, "<plist/>").unwrap();
        let other = dir.path().join("com.example.other.plist");
        std::fs::write(&other, "<plist/>").unwrap();

        let booted = RefCell::new(Vec::new());
        let bootout = |label: &str| booted.borrow_mut().push(label.to_owned());
        assert!(remove_login_agent(dir.path(), bootout));
        assert!(!plist.exists());
        assert_eq!(*booted.borrow(), ["com.shipsystems.texttospeech.login"]);

        // Every later start finds nothing and does nothing.
        assert!(!remove_login_agent(dir.path(), |_| panic!(
            "nothing to unload"
        )));
        assert!(other.exists(), "no other agent is touched");
    }

    /// D13's CLI symlink, for each thing that can be at `~/.local/bin/murmur`.
    #[cfg(unix)]
    #[test]
    fn only_a_symlink_into_the_old_app_is_repointed() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("New.app/Contents/MacOS/murmur");
        let old = dir.path().join("Old.app/Contents/MacOS/murmur");
        let other = dir.path().join("elsewhere/murmur");
        for file in [&own, &old, &other] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let id = |target: &std::path::Path| {
            target
                .starts_with(dir.path().join("Old.app"))
                .then(|| OLD_BUNDLE_ID.to_owned())
        };
        let link = dir.path().join("bin/murmur");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();

        // Nothing there: nothing is created.
        assert!(!repoint_cli(&link, &own, id));
        assert!(std::fs::symlink_metadata(&link).is_err());

        // A regular file is the user's own; left alone.
        std::fs::write(&link, "#!/bin/sh\n").unwrap();
        assert!(!repoint_cli(&link, &own, id));
        assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
        std::fs::remove_file(&link).unwrap();

        // A symlink somewhere else is left alone.
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(!repoint_cli(&link, &own, id));
        assert_eq!(std::fs::read_link(&link).unwrap(), other);
        std::fs::remove_file(&link).unwrap();

        // A symlink into the old app is moved to this app's CLI.
        std::os::unix::fs::symlink(&old, &link).unwrap();
        assert!(repoint_cli(&link, &own, id));
        assert_eq!(std::fs::read_link(&link).unwrap(), own);
        // And the next start finds nothing to do.
        assert!(!repoint_cli(&link, &own, id));

        // Without a CLI of its own to point at, the app changes nothing.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&old, &link).unwrap();
        assert!(!repoint_cli(&link, &dir.path().join("missing"), id));
        assert_eq!(std::fs::read_link(&link).unwrap(), old);
    }

    #[test]
    fn disabled_never_mounts_or_even_looks_for_the_old_app() {
        let (mut c, shared) = controller(false);
        for at in 0..20 {
            c.tick(s(at));
        }
        assert_eq!(c.state(), State::Off);
        assert!(shared.calls.borrow().is_empty(), "{:?}", shared.calls);
    }

    #[test]
    fn enabled_removes_the_login_agent_then_mounts() {
        let (mut c, shared) = controller(true);
        c.tick(s(0));
        assert_eq!(c.state(), State::On);
        assert_eq!(
            *shared.calls.borrow(),
            ["remove_login_agent", "poll", "remote", "mount"]
        );
        // Steady state: one mount, the agent handled once, a poll every 5 s.
        for at in 1..=20 {
            c.tick(s(at));
        }
        assert_eq!(shared.count("mount"), 1);
        assert_eq!(shared.count("remove_login_agent"), 1);
        assert_eq!(shared.count("poll"), 5, "at 0, 5, 10, 15 and 20 s");
        assert_eq!(shared.alive.get(), 1);
    }

    #[test]
    fn the_old_app_running_means_waiting_and_quitting_it_mounts() {
        let (mut c, shared) = controller(true);
        shared.old_app_running.set(true);
        c.tick(s(0));
        assert_eq!(c.state(), State::Waiting);
        assert_eq!(shared.count("mount"), 0, "never two hotkey taps");

        c.quit_old_app(s(1));
        assert_eq!(shared.count("quit_old_app"), 1);
        assert_eq!(
            shared.count("remove_login_agent"),
            2,
            "again before the quit, so it cannot come back at login"
        );
        c.tick(s(2));
        assert_eq!(c.state(), State::On);
    }

    #[test]
    fn an_old_app_that_ignores_quit_just_stays_waiting() {
        let (mut c, shared) = controller(true);
        shared.old_app_running.set(true);
        shared.old_app_ignores_quit.set(true);
        c.tick(s(0));
        c.quit_old_app(s(1));
        for at in 2..30 {
            c.tick(s(at));
        }
        assert_eq!(c.state(), State::Waiting);
        assert_eq!(shared.count("mount"), 0);
    }

    #[test]
    fn the_old_app_appearing_while_mounted_unmounts() {
        let (mut c, shared) = controller(true);
        c.tick(s(0));
        assert_eq!(shared.alive.get(), 1);
        shared.old_app_running.set(true);
        c.tick(s(4));
        assert_eq!(c.state(), State::On, "not polled yet");
        c.tick(s(5));
        assert_eq!(c.state(), State::Waiting);
        assert_eq!(shared.alive.get(), 0, "the mount was dropped");
        // It quits again: dictation comes back by itself.
        shared.old_app_running.set(false);
        c.tick(s(10));
        assert_eq!(c.state(), State::On);
    }

    #[test]
    fn a_failed_mount_is_journaled_once_and_not_retried() {
        let (mut c, shared) = controller(true);
        shared.mount_fails.set(true);
        for at in 0..20 {
            c.tick(s(at));
        }
        assert_eq!(c.state(), State::Failed);
        assert_eq!(shared.count("mount"), 1, "no automatic retry");
        assert_eq!(shared.count(&format!("journal {STOPPED}")), 1);

        // Off and on is the retry.
        shared.mount_fails.set(false);
        c.toggle();
        assert_eq!(c.state(), State::Off);
        c.toggle();
        c.tick(s(21));
        assert_eq!(c.state(), State::On);
    }

    #[test]
    fn a_poisoned_mount_is_dropped_and_journaled() {
        let (mut c, shared) = controller(true);
        c.tick(s(0));
        shared.poisoned.set(true);
        c.tick(s(1));
        assert_eq!(c.state(), State::Failed);
        assert_eq!(shared.alive.get(), 0, "the host dropped it");
        assert_eq!(shared.count(&format!("journal {STOPPED}")), 1);
        shared.poisoned.set(false);
        for at in 2..20 {
            c.tick(s(at));
        }
        assert_eq!(shared.count("mount"), 1, "and does not mount again");
    }

    #[test]
    fn the_toggle_saves_and_the_next_tick_follows_it() {
        let (mut c, shared) = controller(false);
        c.toggle();
        assert_eq!(shared.count("save true"), 1);
        assert_eq!(shared.count("mount"), 0, "only a tick mounts");
        c.tick(s(0));
        assert_eq!(c.state(), State::On);

        c.toggle();
        assert_eq!(shared.count("save false"), 1);
        assert_eq!(c.state(), State::Off);
        assert_eq!(
            shared.alive.get(),
            0,
            "off unmounts at once: the hotkey is dead"
        );
        let polls = shared.count("poll");
        c.tick(s(60));
        assert_eq!(shared.count("poll"), polls, "the poll stops when disabled");
    }

    #[test]
    fn shutdown_unmounts_and_stays_unmounted() {
        let (mut c, shared) = controller(true);
        c.tick(s(0));
        c.shutdown();
        assert_eq!(shared.alive.get(), 0);
        c.tick(s(1));
        assert_eq!(shared.count("mount"), 1, "no mount during quit");
        assert!(shared.calls.borrow().iter().all(|c| !c.starts_with("save")));
    }
}
