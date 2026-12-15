//! The real side of [`crate::dictation`]: the dictation shell mounted in
//! this process, the old Murmur app, and the rows in the tray's Dictation
//! submenu (docs/specs/MURMUR_MERGE.md D6, D7, D13).
//!
//! Everything here lives on the AppKit main thread. The native host is built
//! on another thread and sent over, so it carries only the [`Config`]; the
//! state itself is in a thread-local created on the first tick.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use fotw_shell::platform::macos::NativeContext;
use muda::{MenuId, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu};
use murmur::platform::macos::{Embed, Mounted};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_foundation::NSString;

use crate::dictation::{Controller, Mount, OLD_BUNDLE_ID, OLD_LOGIN_AGENT, Platform, State};
use crate::quiescence::Quiescence;

/// Ids of the rows the host owns. Like dictation's own, they start
/// `dictation:` so the recorder shell forwards their clicks.
const TOGGLE: &str = "dictation:host:toggle";
const QUIT_OLD: &str = "dictation:host:quit-old";
const SHOW_OLD: &str = "dictation:host:show-old";
const STATUS: &str = "dictation:host:status";
const OLD_NOTE: &str = "dictation:host:old-note";
const HOST_PREFIX: &str = "dictation:host:";

/// What the native host is given at daemon start.
#[derive(Clone)]
pub struct Config {
    /// The `dictation` setting as read (or first decided) at start.
    pub enabled: bool,
    /// The daemon's answer to "may the process restart now?".
    pub gate: Arc<Quiescence>,
    /// The library root, for storing the setting.
    pub root: PathBuf,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

thread_local! {
    static SURFACE: RefCell<Option<Surface>> = const { RefCell::new(None) };
    /// Dictation was permitted a restart and asks the app to quit.
    static QUIT: Cell<bool> = const { Cell::new(false) };
}

/// The mounted shell and the channel its menu clicks go down.
struct Shell {
    mounted: Mounted,
    clicks: Sender<MenuId>,
}

impl Mount for Shell {
    fn poisoned(&self) -> bool {
        self.mounted.poisoned()
    }
}

struct Mac {
    mtm: MainThreadMarker,
    gate: Arc<Quiescence>,
    root: PathBuf,
}

fn old_apps() -> Vec<objc2::rc::Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
        OLD_BUNDLE_ID,
    ))
    .to_vec()
}

/// Where the old app is installed, unless that is this very bundle (the
/// user installed the new app over the old one by name).
fn old_bundle_elsewhere() -> Option<PathBuf> {
    let url = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(OLD_BUNDLE_ID))?;
    let path = PathBuf::from(url.path()?.to_string());
    let own = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.ancestors().nth(3).map(std::path::Path::to_path_buf));
    (own.as_deref() != Some(path.as_path())).then_some(path)
}

/// Whether the old Murmur app has been used on this Mac: its login agent is
/// there, or the system knows an app with its bundle identifier (D8).
#[must_use]
pub fn old_murmur() -> crate::dictation::OldMurmur {
    crate::dictation::OldMurmur {
        login_agent: launch_agents()
            .is_some_and(|dir| dir.join(format!("{OLD_LOGIN_AGENT}.plist")).exists()),
        app_resolves: NSWorkspace::sharedWorkspace()
            .URLForApplicationWithBundleIdentifier(&NSString::from_str(OLD_BUNDLE_ID))
            .is_some(),
    }
}

fn launch_agents() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/LaunchAgents"))
}

impl Platform for Mac {
    type Mount = Shell;

    fn old_app_running(&mut self) -> bool {
        !old_apps().is_empty()
    }

    fn remove_login_agent(&mut self) {
        let Some(dir) = launch_agents() else {
            return;
        };
        crate::dictation::remove_login_agent(&dir, |label| {
            // SAFETY: getuid has no preconditions and cannot fail.
            let uid = unsafe { libc::getuid() };
            // Not waited for: "not loaded" is fine, and the tick must not block.
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &format!("gui/{uid}/{label}")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        });
    }

    fn remote_session(&mut self) -> bool {
        murmur::remote_session::current().is_some()
    }

    fn quit_old_app(&mut self) {
        for app in old_apps() {
            app.terminate();
        }
    }

    fn mount(&mut self) -> Result<Shell, String> {
        let (clicks, menu_events) = std::sync::mpsc::channel();
        let gate = Arc::clone(&self.gate);
        let embed = Embed {
            may_relaunch: Box::new(move || gate.permit_restart()),
            menu_events,
            request_quit: Box::new(request_quit),
        };
        let mtm = self.mtm;
        // A panic while mounting is handled like an error (D11).
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            murmur::platform::macos::mount(mtm, embed)
        }))
        .unwrap_or_else(|_| Err("the dictation shell panicked while starting".into()))
        .map(|mounted| Shell { mounted, clicks })
    }

    fn save(&mut self, enabled: bool) {
        let root = self.root.clone();
        // Opening the encrypted library is too slow for the main thread.
        let spawned = std::thread::Builder::new()
            .name("fotw-dictation-setting".into())
            .spawn(move || {
                let stored = crate::open_library(&root).and_then(|mut db| {
                    db.put_setting(
                        crate::dictation::SETTING_KEY,
                        &crate::dictation::setting_json(enabled),
                    )
                    .map_err(|e| e.to_string())
                });
                if stored.is_err() {
                    crate::journal::record("dictation: the setting was not stored");
                }
            });
        if spawned.is_err() {
            crate::journal::record("dictation: the setting was not stored");
        }
    }

    fn journal(&mut self, line: &str) {
        crate::journal::record(line);
    }
}

/// What the submenu was last built from.
#[derive(PartialEq, Eq)]
struct Shown {
    state: State,
    old_bundle: bool,
    shell_items: Vec<MenuId>,
}

struct Surface {
    controller: Controller<Mac>,
    origin: Instant,
    status: MenuItem,
    toggle: MenuItem,
    quit_old: MenuItem,
    old_note: MenuItem,
    show_old: MenuItem,
    old_bundle: Option<PathBuf>,
    next_bundle_check: Duration,
    shown: Option<Shown>,
    ticks: u32,
}

impl Surface {
    fn new(config: &Config, mtm: MainThreadMarker) -> Self {
        let platform = Mac {
            mtm,
            gate: Arc::clone(&config.gate),
            root: config.root.clone(),
        };
        Self {
            controller: Controller::new(platform, config.enabled),
            origin: Instant::now(),
            status: MenuItem::with_id(STATUS, "", false, None),
            toggle: MenuItem::with_id(TOGGLE, "", true, None),
            quit_old: MenuItem::with_id(QUIT_OLD, "Quit old Murmur", true, None),
            old_note: MenuItem::with_id(OLD_NOTE, "The old Murmur app can be deleted", false, None),
            show_old: MenuItem::with_id(SHOW_OLD, "Show in Finder", true, None),
            old_bundle: None,
            next_bundle_check: Duration::ZERO,
            shown: None,
            ticks: 0,
        }
    }

    fn tick(&mut self, menu: &Submenu) {
        let now = self.origin.elapsed();
        self.controller.tick(now);
        if now >= self.next_bundle_check {
            self.old_bundle = old_bundle_elsewhere();
            self.next_bundle_check = now + crate::dictation::OLD_APP_POLL;
        }
        // The shell moves its own rows now and then (the restart row). Its
        // list is compared a couple of times a second, not on every tick.
        self.ticks = self.ticks.wrapping_add(1);
        let state = self.controller.state();
        let stale = self.shown.as_ref().is_none_or(|shown| {
            shown.state != state || shown.old_bundle != self.old_bundle.is_some()
        });
        if stale || self.ticks.is_multiple_of(10) {
            self.render(menu, state);
        }
    }

    fn render(&mut self, menu: &Submenu, state: State) {
        let shell = self
            .controller
            .mount()
            .map(|shell| shell.mounted.submenu().items())
            .unwrap_or_default();
        let wanted = Shown {
            state,
            old_bundle: self.old_bundle.is_some(),
            shell_items: shell.iter().map(|item| item.id().clone()).collect(),
        };
        if self.shown.as_ref() == Some(&wanted) {
            return;
        }
        menu.set_text("Dictation");
        while menu.remove_at(0).is_some() {}
        if let Some(line) = state.status_line() {
            self.status.set_text(line);
            let _ = menu.append(&self.status);
        }
        self.toggle.set_text(if state == State::Off {
            "Turn dictation on"
        } else {
            "Turn dictation off"
        });
        let _ = menu.append(&self.toggle);
        if state == State::Waiting {
            let _ = menu.append(&self.quit_old);
        }
        if wanted.old_bundle {
            let _ = menu.append(&self.old_note);
            let _ = menu.append(&self.show_old);
        }
        if !shell.is_empty() {
            let _ = menu.append(&PredefinedMenuItem::separator());
            for item in &shell {
                let _ = match item {
                    MenuItemKind::MenuItem(item) => menu.append(item),
                    MenuItemKind::Submenu(item) => menu.append(item),
                    MenuItemKind::Predefined(item) => menu.append(item),
                    MenuItemKind::Check(item) => menu.append(item),
                    MenuItemKind::Icon(item) => menu.append(item),
                };
            }
        }
        self.shown = Some(wanted);
    }

    fn click(&mut self, id: &str) {
        match id {
            TOGGLE => self.controller.toggle(),
            QUIT_OLD => self.controller.quit_old_app(self.origin.elapsed()),
            SHOW_OLD => {
                if let Some(path) = &self.old_bundle {
                    let _ = std::process::Command::new("/usr/bin/open")
                        .arg("-R")
                        .arg(path)
                        .spawn();
                }
            }
            _ if id.starts_with(HOST_PREFIX) => {}
            // One of the shell's own rows: only the shell hears of it.
            _ => {
                if let Some(shell) = self.controller.mount() {
                    let _ = shell.clicks.send(MenuId::new(id));
                }
            }
        }
    }
}

/// The host's turn on the main thread: mount, unmount, and keep the
/// Dictation submenu current.
pub fn tick(config: &Config, native: &NativeContext<'_>) {
    SURFACE.with_borrow_mut(|surface| {
        surface
            .get_or_insert_with(|| Surface::new(config, native.mtm))
            .tick(native.extension);
    });
}

/// A click the recorder shell forwarded.
pub fn click(id: &str) {
    SURFACE.with_borrow_mut(|surface| {
        if let Some(surface) = surface {
            surface.click(id);
        }
    });
}

/// The app is quitting: unmount before the recorder shell is torn down.
pub fn shutdown() {
    SURFACE.with_borrow_mut(|surface| {
        if let Some(surface) = surface {
            surface.controller.shutdown();
        }
    });
}

/// Ask the app to quit: dictation was permitted a restart and its
/// relauncher is already waiting for this process to go. Main thread only.
pub fn request_quit() {
    QUIT.with(|quit| quit.set(true));
}

/// Whether dictation asked the app to quit for a permitted restart. Reads
/// once.
#[must_use]
pub fn take_quit() -> bool {
    QUIT.with(|quit| quit.replace(false))
}
