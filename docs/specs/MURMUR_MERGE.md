# One app: Murmur

Status: **draft spec, audited once (rev 2: fresh-eyes read and 51 seams)**, not built. Owner: Nolan.
Scoped 2026-12-03.

Today there are two apps to install. **FlyOnTheWall** records and transcribes
meetings. **Murmur** is hold-Control voice dictation, and its command-line
program also gives agent sessions a voice (`murmur mcp`). Murmur is already
built on FlyOnTheWall's audio and transcription crates. This spec merges them
into **one app called Murmur**, in one repository, with dictation running
inside the recorder's process.

Constraints: KISS and TDD. Each stage starts with failing tests wherever the
change can be tested without a window server, and names its manual QA where
it can't.

In this document a bare `#N` means an issue or PR in **this** repository.
Old Murmur's issues are always written `nolanmak/murmur-deprecated#N`.
`SHARE_AND_TALK.md Dn` means decision *n* of
[docs/specs/SHARE_AND_TALK.md](SHARE_AND_TALK.md).

---

## Glossary

| Term | Meaning |
|---|---|
| **The app** | The merged macOS application. Display name **Murmur**, bundle directory `Murmur.app` (both from stage 5; `FlyOnTheWall` before). |
| **App identity** | Bundle identifier `com.flyonthewall.fotw` plus the signing certificate (`FlyOnTheWall Dev` for dev builds). macOS ties permissions and keychain access to this. It never changes (D2). |
| **Recorder** | What FlyOnTheWall does today: capture, transcription, library, web UI, Share, Talk, release. Code in `crates/fotwd` and the `fotw-*` crates. Called **Meetings** in user-facing text. |
| **Dictation** | What the Murmur menu-bar app does today: the Control hotkey, the indicator pill, text insertion, vocabulary, cleanup, and its menus. Code in `crates/murmur`, mostly `src/platform/macos.rs`. |
| **Agent voice** | The `murmur` CLI's `speak`, `mcp` and `audiobook` commands, which agent sessions run as their own processes. Not part of dictation: the dictation setting (D8) does not affect it, and the app never runs it. |
| **`murmur` CLI** | The command-line program (`murmur mcp`, `speak`, `audiobook`, `doctor`, `speech …`, `vocabulary …`, `cleanup …`). Today it is old Murmur's app executable, reached through the symlink `~/.local/bin/murmur`. |
| **Dictation shell** | Murmur's `Shell` struct: the main-thread object that owns the event tap, menus and pill. Ticked every 20 ms. |
| **Recorder shell** | `fotw-shell`'s `MacShell`. Ticked every 50 ms from `run_bootstrapped`, which calls the daemon's `SurfaceHost::tick` on the main thread. |
| **Host** | The daemon's `SurfaceHost` implementation (`fotwd::native_host::NativeHost`). It lives on the main thread and is where this spec puts the dictation mount (D6). |
| **Old Murmur app** | The standalone app with bundle identifier `com.shipsystems.texttospeech`. |
| **Old Murmur repo** | `nolanmak/Murmur` as it is today; renamed `nolanmak/murmur-deprecated` in stage 1. |
| **Daemon** | The `fotwd serve` process. After stage 3 it is also the process dictation runs in. |

"Shell" always means one of the two named shells, never a Unix shell.

**Dictation states.** One value, derived by the host, never stored:

| State | Meaning |
|---|---|
| `off` | The setting is disabled (D8). No event tap exists. |
| `waiting` | Enabled, but the old Murmur app is running (D13). Not mounted. |
| `on` | Mounted and working. |
| `paused` | Mounted, but refusing to start a dictation because the recorder is not idle. Only exists if Q1 fails. |
| `failed` | `mount()` returned an error, or the shell panicked (D11). Not mounted until the user turns the setting off and on. |

---

## Decisions

### Identity and naming

**D1. One process for the recorder and dictation.** Dictation runs inside the
`fotwd` process, not as a helper program. The `murmur` CLI stays a separate
executable (D12). *Why (owner's decision):* one thing to install and one set
of permission grants. It is feasible without a rewrite because both apps are
built the same way: `objc2` 0.6, `objc2-app-kit` 0.3.2, `tray-icon` 0.24,
activation policy Accessory, and a main-thread object ticked by an
`NSTimer`. The dictation shell does not need to own `NSApplication::run()`.

There are still **two independent microphone captures**, one per feature, as
there are today across two apps. Dictating while a meeting is being recorded
is intended to work; whether it does in one process is Q1. If Q1 fails, D1
stands and dictation is `paused` while the recorder is not idle (Q1 gives the
mechanism). Revisiting D1 is the owner's call.

**D2. The app identity is FlyOnTheWall's and never changes.** These stay
exactly as they are: bundle identifier `com.flyonthewall.fotw`; executable
`Contents/MacOS/fotwd`; keychain service `com.flyonthewall.fotw`; data root
`~/Library/Application Support/com.flyonthewall.fotw/`; the dev certificate
name `FlyOnTheWall Dev` (`dev_ident` in the `justfile`) and the release
identity. *Why:* the encrypted library, its master key's keychain ACL and the
system-audio recording grant are bound to that identity, and the audio grant
is the hardest thing for a user to restore. During stages 1–4 the standalone
Murmur build keeps **its** old identity (`com.shipsystems.texttospeech`); D2
is about the merged app.

**D3. The display name is Murmur.** From stage 5, `CFBundleName` and
`CFBundleDisplayName` are `Murmur`, the bundle directory is `Murmur.app`,
and user-visible text names the product Murmur (D14). The name and the
identity are separate: renaming the bundle directory does not change the
designated requirement, which is the identifier plus the certificate.

**D4. Internal names stay.** (Amended after stage 6: the meeting MCP server,
the dev certificate for new setups and the templates folder for new installs
now use Murmur; existing setups keep their old names. See
`docs/RENAME_TO_MURMUR.md`.) Not renamed, now or later: crate names
(`fotw-*`, `fotwd`, `fotw`, `murmur`); the binaries `fotwd`, `fotw` and
`murmur`; `murmur mcp`'s server name; `fotwd.log`; environment variables (`FOTW_*`,
`MURMUR_*`); HTTP routes; the Core Audio tap and aggregate-device names in
`fotw-audio`; `dev_ident`. *Why:* other tools' configs point at them, the tap
names may be identity-bound, and renaming them buys users nothing.

### Repository

**D5. One repository, with Murmur's history.** Stage 1 does 1–6; stage 6
does 7.

1. **Import.** `git subtree add --prefix=crates/murmur <old Murmur repo> main`
   (a merge commit; no rebase, no squash), so `git log` and `git blame` keep
   its history. The stage 1 PR is merged with **"Create a merge commit"**,
   never squashed: a squash would silently discard that history.
   Old Murmur's commit messages contain `#N` references and may contain
   closing keywords ("Fixes #12"), which GitHub applies to **this**
   repository's issues when the commits reach `main`. Before merging, list
   this repository's open issues; after merging, reopen any the import
   closed, with a comment saying why.
2. **Manifest.** In `crates/murmur/Cargo.toml`: delete its `[workspace]`,
   `[workspace.package]`, `[workspace.dependencies]` and `[profile.*]`
   tables; point every `workspace = true` key at the root workspace; turn
   **all** its git dependencies on this repository into path dependencies,
   including the dev-dependencies that enable `features = ["conformance"]`.
   Delete `crates/murmur/Cargo.lock`, `rust-toolchain.toml` and `deny.toml`.
   Add `crates/murmur` to the root `members`.
3. **Versions.** Murmur moves to the root workspace's versions of shared
   third-party crates (`rtrb` 0.4, `reqwest` 0.13, and any other that
   `cargo tree -d` shows duplicated), with the code changes that needs. The
   one hard rule is a single `objc2` graph (`just tree-dup`). `cargo deny
   check` must pass with the root `deny.toml`, which is the first time
   Murmur's dependencies meet its licence allowlist.
4. **Files.**
   - `docs/` moves to `docs/dictation/`, except `docs/issue-map.json` and
     `docs/issues/`, which are deleted along with `scripts/scope.py` that
     generates them: they mirror a tracker that is being retired. Murmur's
     `CONTRIBUTING.md` moves there too; its `SECURITY.md` and `.github/`
     are deleted in favour of this repository's.
   - `scripts/` is already at `crates/murmur/scripts/` after the import.
     `build-speechd.sh` builds the helper from this workspace's
     `helpers/fotw-speechd`, not from a pinned checkout. Tests that read
     `Cargo.lock` for a git revision of `fotw-speechd-client`
     (`tests/speechd_backend.rs`, `tests/streaming_speechd.rs`) assert the
     path dependency instead. `build-app.sh` and
     `sign-app.sh` find the binary through `cargo metadata`'s
     `target_directory`, not `./target`, and keep writing a standalone
     `Murmur.app` with the old identity until stage 5 deletes them.
     `check-repo.py` has its paths updated to the new layout.
   - `LICENSE`, `NOTICE` and `THIRD_PARTY_NOTICES.md` stay in
     `crates/murmur/` (the build script copies them) until stage 5. The root
     `NOTICE` gains a section pointing at them. The root
     `THIRD_PARTY_NOTICES.md` lists what `fotwd` links, so it is regenerated
     with `just licenses` in stage 3, when `fotwd` starts linking dictation. `docs/PROVENANCE.md` becomes
     `docs/dictation/PROVENANCE.md`.
   - Source strings that name old script paths (`scripts/build-app.sh`,
     `scripts/local-whisper.py`) get the `crates/murmur/` prefix.
5. **References.** Every bare `#N` and every
   `https://github.com/nolanmak/Murmur/(issues|pull)/N` under `crates/murmur/`
   and `docs/dictation/` is rewritten to the `nolanmak/murmur-deprecated`
   form (`nolanmak/murmur-deprecated#N`, or the full URL where a URL is
   needed). References already written `FlyOnTheWall #N` become bare `#N`.
6. **CI.** `.github/workflows/murmur-compatibility.yml` is deleted (it is not
   a required check), and `docs/shared-speech-core.md`'s Compatibility
   section is updated to say the workspace build replaced it. Every test
   step of old Murmur's `ci.yml` runs in this repository's existing `test`
   and `lint` jobs, so the required check names don't change: the
   `unshare --net` capture test and the X11, Wayland and local-Whisper Python
   tests on Ubuntu; the native-dialog examples on macOS; `cleanup_eval`;
   `check-repo.py`. Ubuntu jobs install `libssl-dev pkg-config libdbus-1-dev`.
   The "build installable preview" artifact step is not ported.
7. **Old repository, in this order (stage 1):**
   1. Triage old Murmur's open issues: close in place, with a comment, any
      that the merge makes moot.
   2. Create the label `dictation` here. Transfer the remaining open issues
      with `gh issue transfer` and add that label. Old labels and milestones
      are not carried over. Closed issues stay behind. Transferred issues get
      new numbers here; GitHub redirects the old URLs, and the docs rely on
      that redirect rather than a mapping table.
   3. Rename `nolanmak/Murmur` to `nolanmak/murmur-deprecated`. It stays
      public and **not archived**. Its README is replaced with a short notice:
      the project moved, with a link to this repository. GitHub redirects
      `nolanmak/Murmur` to it until step 8.
8. **This repository (stage 6):** rename `nolanmak/FlyOnTheWall` to
   `nolanmak/Murmur`. The name is free because of step 7.3. From then on
   `nolanmak/Murmur` URLs reach this repository, which is why step 5 must
   have removed every old-Murmur reference in that form. Update local
   remotes, and the README link in `murmur-deprecated`.

### One process

**D6. The dictation shell is mounted by the host.**
`murmur::platform::macos` gains:

```rust
pub fn mount(mtm: MainThreadMarker, embed: Embed) -> Result<Mounted, String>;
pub struct Embed {
    pub may_relaunch: Box<dyn Fn() -> bool>,          // D11
    pub menu_events: std::sync::mpsc::Receiver<MenuId>, // D7
}
pub struct Mounted { /* shell, its timer, its submenu, a poisoned flag */ }
impl Mounted {
    pub fn submenu(&self) -> &muda::Submenu;   // D7
    pub fn poisoned(&self) -> bool;            // D11
}
```

- `mount` does what `run()` does today before `app.run()`: builds the
  `Shell`, checks permissions, warms the local engine, shows the restarted
  notice, and schedules the 20 ms timer. It must **not** call
  `setActivationPolicy`, `finishLaunching` or `app.run()`. The recorder's
  `run_bootstrapped` sets the activation policy and never calls
  `finishLaunching`; stage 3 QA confirms the event tap, pill and menus work
  without it.
- **Unmounting** (dropping `Mounted`) must leave nothing of dictation
  running. Today only the event tap cleans up on drop, so `Mounted`'s `Drop`
  does all of this: cancel a dictation in progress without inserting
  anything; invalidate the timer; disable and drop the event tap; remove the
  `NSEvent` monitor and the sleep observers; close the pill; stop
  dictation's speech helper and release its loaded models (the process-wide
  `speechd`, `local_streaming` and `local_parakeet` services). It removes
  nothing from any menu (the host does that, D7). `Mounted` is `!Send`.
- The host calls `mount` under `catch_unwind` too; a panic there is handled
  like an `Err` (D11).
- The standalone `run()` (used by stages 1–4's standalone build) becomes
  `setActivationPolicy`, `finishLaunching`, build the shell with its own
  tray, `app.run()`, sharing the construction code with `mount`.

**Who holds it.** The host owns an `Option<Mounted>`. It is created and
dropped only inside `SurfaceHost::tick`, which already runs on the main
thread. Requests to change dictation state arrive as flags the tick reads
(the pattern `take_quit` and `take_open` already use); nothing mounts from
another thread. On shutdown the host drops `Mounted` before the recorder
shell is torn down.

**Dependencies.** `fotwd` depends on `murmur` under
`[target.'cfg(target_os = "macos")'.dependencies]`, optional, enabled by a
cargo feature `dictation = ["dep:murmur"]` that is in `fotwd`'s `default`
features. On other targets the feature does nothing. `fotw-shell` does not
depend on `murmur` and gains no cargo features. `fotw-shell` exposes what the
host needs through `SurfaceHost::tick`'s context: a `MainThreadMarker`, and
the tray handle described in D7. The exact signatures are the implementer's
choice within those constraints.

**D7. One tray icon, one menu-event reader.**
- Both shells currently drain `muda`'s process-wide `MenuEvent::receiver()`
  in their pumps, so in one process each would swallow the other's clicks.
  **The recorder shell is the only reader.** Every menu item the dictation
  shell creates in embedded mode has an id starting `dictation:`. The
  recorder shell forwards any event with that prefix to the host, which
  sends it down `Embed::menu_events`; the dictation shell reads **that**
  channel instead of the global receiver, including its "discard stale
  clicks after a modal" flush. Standalone, it reads the global receiver as
  today.
- The app shows the recorder's tray icon only. In embedded mode the
  dictation shell creates no `TrayIcon`. It builds its menu as a
  `muda::Submenu` containing **every item its standalone menu has, in the
  same order, except "Open at login" and "Quit"**. That includes the status
  line, the Transcription, Language, Vocabulary and Cleanup submenus,
  Start/Stop/Cancel/Copy, the remote-review items, "Set up permissions", and
  "Restart Murmur". Code that positions "Restart Murmur" relative to Quit
  uses a fixed index 1 in embedded mode.
- The recorder's tray gets a **Dictation** submenu that the host owns. It
  always contains a status line and a "Turn dictation on" / "Turn dictation
  off" item, and "Quit old Murmur" while the state is `waiting` (D13). While
  mounted, the host appends `Mounted::submenu()`'s items below a separator;
  on unmount it removes them. `fotw-shell`'s tray keeps this submenu across
  its own re-renders.
- Status line text by state: `off` "Dictation is off"; `waiting` "Quit the
  old Murmur app to use dictation here"; `on` hidden (the dictation shell's
  own status line shows); `paused` "Dictation is paused while a meeting is
  recording"; `failed` "Dictation stopped. Turn it off and on to retry."

**D8. Dictation is a setting.** Stored in the library's `settings` table
under key `dictation` as JSON `{"enabled":bool}`. The host is its only
reader and writer.
- **First value.** If the key is missing at daemon start, the host sets
  `enabled` to true **iff** the old Murmur app has been used on this Mac:
  `~/Library/LaunchAgents/com.shipsystems.texttospeech.login.plist` exists,
  or `NSWorkspace` resolves an application for bundle identifier
  `com.shipsystems.texttospeech`. This runs before any dictation code, so
  nothing the merged app or the CLI writes can influence it. The value is
  written once; if the write fails, dictation is `off` for this launch and
  the probe runs again next launch.
- **Malformed value:** treated as disabled; the toggle rewrites it.
- **Disabled:** never mounted. No event tap exists, and the app never asks
  for Accessibility or Input Monitoring.
- **Toggle:** the tray's Dictation item only. It writes the setting and sets
  a flag; the next tick mounts or unmounts, with no restart.
- **One restart the first time.** macOS applies a new Input Monitoring grant
  only to a process started after it was given. So the first time a user
  enables dictation and grants it, the app has to restart once. Dictation's
  onboarding already says so and offers "Restart Murmur"; embedded, that
  restart is the gated one in D11, so it waits for a recording to finish.
  Onboarding text that points at "the Control menu" points at the Dictation
  submenu instead.

**D9. Dictation's files stay where they are.** The dictation code keeps
reading and writing `~/Library/Application Support/Murmur/` (`speech.json`,
`vocabulary.json`, `agent-voice.json`, `models/`, `microphone-restarts`) and
`~/Library/Application Support/murmur/` (local Whisper; on the default
case-insensitive volume this is the same directory). *Why:* the directory
already carries the new product name, and not moving files means no data
migration to get wrong. The recorder's data root is separate and unchanged
(D2).

The Deepgram key is one keychain item, `apikey:deepgram` in service
`com.flyonthewall.fotw`, written only by the recorder (`fotwd key set` or
its settings page). Dictation reads it through `fotw-secrets`. In one process
that read comes from the same principal as the recorder's, so it prompts
exactly when the recorder's would and not otherwise. **Embedded, the keychain
is dictation's only key source**: the `DEEPGRAM_API_KEY`, `FOTW_ENV_FILE` and
`.env` fallbacks are skipped, so the recorder and dictation can never use
different keys. The CLI keeps all its fallbacks.

**D10. No separate login item.** Embedded, the dictation shell never
installs, shows or reads its `login_item`. Launch at login for the app is
whatever the user has today; this spec adds none.

**D11. Dictation must not, by design, take a recording down.** Three rules,
then what they don't cover (R1).

- **Restarts are gated.** Dictation recovers from a stuck microphone by
  restarting the whole process. All three places that call
  `Shell::relaunch()` (the automatic self-heal, a click on the restart pill,
  and the "Restart Murmur" menu item) first call `Embed::may_relaunch`.
  - The host's gate returns true only when the daemon is quiescent, which
    the daemon exposes as one function, `quiescent()`. It is true when all
    of these hold: `RecordingState::Idle` (the recorder shell's `Faulted`
    display phase does not count against it, since a capture fault is
    exactly when a restart helps); no enrichment pass in flight; no Share
    send in flight; the post-meeting cleanup controller not busy; no GitHub
    push round and no release send in progress; no model download or
    install running. Talk and MCP sessions are separate processes and are
    not considered.
  - Self-heal asks twice: when it would announce a restart, and again at
    the moment it would restart.
  - When it returns true, the daemon also sets a `relaunching` flag that
    makes a new recording refuse to start, so nothing can begin between the
    check and the exit.
  - When it returns false: the automatic path must not call
    `SelfHeal::observe`'s recording step, so no restart is spent from the
    budget, nothing is written to `microphone-restarts`, and the next tick
    asks again. A manual click shows "A meeting is being recorded or saved.
    Murmur will restart when it finishes." and does nothing else.
  - An allowed restart starts the existing relaunch script with the app's
    bundle path and then asks the daemon to quit through its normal quit
    path, not `exit(0)`, so the library and runtime shut down cleanly. The
    script still force-kills after about 5 s if the quit hangs behind a
    blocked audio call.
- **Panics are contained.** In embedded mode every dictation entry point
  the OS calls into is wrapped in `std::panic::catch_unwind`: the timer
  block, the event-tap callback, `NSEvent` monitor blocks, and the menu-event
  handler. A caught panic sets `Mounted`'s poisoned flag and stops the timer
  from ticking the shell again. On its next tick the host sees
  `poisoned()`, drops `Mounted`, records
  `dictation: stopped after an internal error` in the journal (no payload),
  and the state becomes `failed`. The same journal line and state apply
  when `mount()` returns `Err`. There is no automatic retry. This depends on
  unwinding panics: the root `Cargo.toml` must not set `panic = "abort"` in
  any profile, enforced by a check in `just lint`.
- **The main thread is shared.** The recorder shell ticks every 50 ms and the
  dictation shell every 20 ms on the same thread, so a slow tick in one
  delays the other. No new blocking call may be added to either tick. This
  is a discipline (R3).

**D12. The `murmur` CLI ships in the bundle.**
- The `bundle` recipe copies `target/<profile>/murmur` to
  `Contents/MacOS/murmur`. `dev-sign` and `release-sign` sign it **before**
  sealing the bundle, with `-i com.flyonthewall.fotw` and the app's
  entitlements file, and the bundle verification step checks it like
  `fotwd`. (Today's recipes sign bare binaries only in `target/`, and
  `release-sign`'s `find … -mindepth 2` skips files directly in
  `Contents/MacOS`, so both need this added.)
- `murmur run`, when the executable's enclosing bundle has
  `CFBundleIdentifier` `com.flyonthewall.fotw`, prints "Dictation runs
  inside the app. Open it instead." and exits 0. It checks the identifier,
  not the path, so the standalone old-identity bundle of stages 1–4 still
  runs.
- Every other command is unchanged. Agent voice runs entirely inside each
  CLI process (its playback queue is in-memory, per process). The only state
  it shares with anything else is `agent-voice.json`, which is read on each
  use.

### Taking over from the old Murmur app

**D13. Only one dictation shell may hold the hotkey.** Two event taps would
insert every dictation twice. All of this is decided by the host on its
tick; the checks are cheap AppKit calls.

- **Login agent.** Whenever the setting is enabled, at daemon start and
  again when the user clicks "Quit old Murmur", if
  `~/Library/LaunchAgents/com.shipsystems.texttospeech.login.plist` exists
  the host runs `launchctl bootout gui/<uid>/com.shipsystems.texttospeech.login`
  (ignoring "not loaded") and deletes the file. It is idempotent, and it
  happens before any quit so the old app cannot come back at next login.
- **Running old app.** While the setting is enabled, mounted or not, every
  5 s the host asks `NSRunningApplication` for bundle identifier
  `com.shipsystems.texttospeech`. Running: unmount if mounted, state
  `waiting`. Not running: mount. "Quit old Murmur" calls `terminate` on it;
  if it ignores that, the state simply stays `waiting`. The poll stops when
  the setting is disabled. The old app re-creates its login agent each time
  it is opened, which is why the login-agent rule above also runs at every
  daemon start.
- **Old bundle on disk.** The app never deletes it. If `NSWorkspace` resolves
  the old identifier to a path that is not the running app's own bundle, the
  Dictation submenu shows "The old Murmur app can be deleted" with a "Show in
  Finder" item, for as long as that is true (nothing is persisted). System
  Settings will list two "Murmur" rows under Accessibility and Input
  Monitoring until the old one is removed; the release note says which to
  keep. A user who installs the new `Murmur.app` over the old one by
  name has already replaced it, and then nothing is shown.
- **CLI symlink.** If `~/.local/bin/murmur` is a symlink whose target lies in
  a bundle whose `CFBundleIdentifier` is `com.shipsystems.texttospeech`, the
  host repoints it to its own `Contents/MacOS/murmur`. Anything else at that
  path is left alone. Checked at daemon start, whatever the setting, because
  agent voice does not depend on dictation.

### Rename

**D14. What gets renamed (stage 5).** Stages 3, 4 and 5 ship to users
together: no release is cut between them, because until stage 5 dictation's
own text says "Murmur" while System Settings lists the app as FlyOnTheWall.

- `packaging/Info.plist`: `CFBundleName` and `CFBundleDisplayName` become
  `Murmur`. The four usage strings (`NSAudioCaptureUsageDescription`,
  `NSMicrophoneUsageDescription`, `NSAppleEventsUsageDescription`,
  `NSCalendarsFullAccessUsageDescription`) name Murmur; the microphone one is
  reworded to cover meetings and dictation. No keys are added (D15).
- `justfile`: `app_name := "Murmur"`. `bundle_id` and `dev_ident` do not
  change (D2).
- Every user-visible "FlyOnTheWall" becomes "Murmur": the web UI
  (`crates/fotw-web/ui/`), tray tooltip and menus, onboarding and permission
  instructions (`crates/fotwd/src/onboard/`), the "could not start" dialog in
  `fotw-shell`, the duplicate-instance message, launch hints printed by
  `serve`, Talk's prompt and its Automation message, and README,
  CONTRIBUTING and docs. The README names FlyOnTheWall once, as the former
  name. The web UI's page title and header say "Murmur"; the meeting list's
  heading says "Meetings".
- Not renamed: everything in D4, email subjects and attachment contents
  (they don't name the product), and GitHub export paths and contents.
- **The test:** a repository-wide search for `FlyOnTheWall` (case-sensitive)
  must match only paths listed in `docs/rename-allowlist.txt`, each with a
  reason: D4's names, `docs/specs/`, the changelog, the one "formerly" line.
- **Standalone macOS dictation is removed here:** `build-app.sh`,
  `sign-app.sh`, `packaging/Info.plist` under `crates/murmur`, the
  `login_item` module's macOS use, and the standalone `run()` path on macOS.
  From then on `murmur run` on macOS outside the app prints the D12 message.
  Linux `murmur run` is untouched (D16).
- **Existing installs.** The bundle directory name changes. Grants are
  expected to follow the identity and survive (Q2 verifies this before
  stage 5). Things that launch the app **by path** break until updated: the
  README's launch commands and `just run` are updated in this stage; Talk's
  `flyonthewall.mcp.json` is rewritten on every Talk
  (`SHARE_AND_TALK.md` D13) and corrects itself; a user's own aliases,
  LaunchAgents and MCP configs pointing into `FlyOnTheWall.app` are theirs
  to fix, and the release note says so.
- **Deliverable:** a release note naming the old and new bundle paths, what
  breaks, and that permissions should carry over.

### Permissions

**D15. New permissions are asked for only when dictation is enabled.**
Dictation needs Accessibility and Input Monitoring on top of the microphone
grant the recorder already has. A non-sandboxed hardened-runtime app needs
no entitlement for an event tap, and neither grant needs an `Info.plist`
key. Dictation's existing onboarding asks for them. Its text names the app
"Murmur", which matches System Settings from stage 5 on.

### Platforms

**D16. Linux and Windows.** The merged app is macOS only. `crates/murmur`
keeps building and passing its tests on Linux, where `murmur run` remains
the standalone X11/Wayland dictation window. The recorder is not ported to
Linux. `crates/murmur` is not built for Windows: the workspace's Windows
check excludes it (`--exclude murmur`), so it does not block the Windows
port of the recorder.

---

## Non-goals

- Renaming anything in D4.
- Sharing one microphone capture between a recording and a dictation.
- Sharing one `fotw-speechd` helper process. The bundle ships the helper
  once, at `Contents/Helpers/fotw-speechd`, and each feature starts its own
  instance over its own pipes, as each does today.
- Moving `~/Library/Application Support/Murmur/` into the library (D9).
- Any dictation control in the web UI, including the on/off switch. The tray
  is the only place.
- A switch that turns Meetings off.
- Porting the recorder to Linux, or dictation to Windows.
- Archiving or deleting the old Murmur repository, or deleting the old app
  bundle from disk.
- Launch at login owned by the app. Notarized distribution.

## Deferrals

| Deferral | Trigger | Carrying cost |
|---|---|---|
| One shared `fotw-speechd` helper | Users report memory pressure with both features on local models | None now. Later it needs one owner for the helper's lifecycle. |
| Dictation on/off and settings in the web UI | Asked for | None. The host already owns the setting; a route would call it. |
| Launch at login (`SMAppService`) | Notarized distribution | None. |
| A release-build watchdog for slow main-thread ticks | A report of the tray or pill freezing | None. |

## Accepted risks

- **R1. A dictation bug can still stop a recording.** One process is one
  crash domain. *Controls:* D11's gate and panic containment; recordings are
  written through a WAL, and an interrupted capture is recovered at next
  start. *Not covered:* an abort or a hang inside a native call made by
  dictation (Core Audio, Accessibility), and any dictation code path that
  runs outside the wrapped entry points. *Ends:* never; it is the cost of D1.
- **R2. Two captures on one microphone in one process** is unverified on
  macOS 26.3, where an input start has been seen to block behind a process
  tap that was created but not yet started (#268). Dictation starts its
  input off the main thread, so a block would stall that dictation, not the
  app; its stuck-microphone recovery would then ask to restart and be
  refused while recording (D11). See Q1 and Q4.
- **R3. Main-thread coupling is a discipline.** Nothing stops a future
  change from blocking one tick and freezing the other shell's UI. No
  control beyond review; see Deferrals.
- **R4. Memory.** Dictation's streaming model (about 1.1 GB) and the
  recorder's speech helper (about 1.7 GB) can both be loaded, as they can
  today across two apps. Now it shows as one app in Activity Monitor.
- **R5. Renaming the bundle breaks a user's own path-based launchers.**
  *Control:* the release note (D14).
- **R6. Between stages 1 and 5, two different apps are both called
  `Murmur.app`**: the standalone old-identity build and, from stage 5, the
  merged app. Only the owner builds the former. Every check in this spec
  that tells them apart uses the bundle identifier, never the name.

---

## Build order

Each stage is its own PR, green before it is opened. A stage is done when
its exit is met and `just ci` passes. Manual QA results are recorded in the
PR.

1. **Import and retire the old repository.** D5.1–D5.7.
   *Tests:* Murmur's whole existing suite passes from `crates/murmur` on
   macOS and Linux inside this repository's `test` job, including the ported
   steps of D5.6; `just tree-dup` shows one `objc2` graph; `cargo deny check`
   passes; a test fails if any `nolanmak/Murmur` issue or pull-request URL, or
   any `Murmur #N` reference, remains under `crates/murmur/` or
   `docs/dictation/`. (A bare `#N` there now means this repository, so the
   test cannot and does not flag those.)
   *Exit:* old Murmur's last commit is an ancestor of `main`
   (`git merge-base --is-ancestor`), and `git blame` on a file under
   `crates/murmur` names pre-import commits; no issue here was left closed by the import;
   `crates/murmur/scripts/build-app.sh` produces a working standalone
   Murmur.app (old identity) from the new location, so the owner keeps
   dictation through stage 4; the old repository is renamed, with its
   notice README and its surviving issues transferred here.
2. **Mountable shell.** D6's `mount`, the embedded menu of D7 (prefixed ids,
   `Embed::menu_events`, no tray, no login or quit items), with no change to
   standalone behaviour.
   *Tests:* the embedded item list equals the standalone list minus exactly
   "Open at login" and "Quit", and every id starts `dictation:`; in embedded
   mode the shell reads only its channel (a click sent on the global
   receiver is not consumed).
   *Manual QA:* the standalone app behaves as before.
   *Exit:* tests pass and the QA is recorded.
3. **Embed.** The `dictation` feature and dependency (D6); the host's
   `Option<Mounted>` and tick logic; `fotw-shell`'s single menu-event reader
   with forwarding and its persistent Dictation submenu (D7); the setting
   and its first-value probe (D8); the gate, `quiescent()`, the
   `relaunching` flag and panic containment (D11); the old-app checks of D13
   except the symlink.
   *Tests, all against fakes:* the state function for every combination of
   setting, old-app-running, mount result and poisoned flag; the first-value
   probe (plist present, app resolvable, neither) and its write-once and
   write-failure behaviour; a malformed setting reads as disabled;
   `quiescent()` is false for each non-idle `RecordingState` and for an
   in-flight enrichment, Share send and cleanup; a refused automatic restart
   spends nothing from `SelfHeal`'s budget and is asked again; a refused
   manual restart shows the message; a panic in each wrapped entry point
   poisons the mount, the host drops it, the journal line appears, and a
   fake recording in progress is untouched; `relaunching` refuses a new
   recording; `quiescent()` is also false during a GitHub push, a release send and a
   model install, and true in the `Faulted` display phase with the recorder
   idle; self-heal asks the gate at announce and at restart; an allowed
   restart goes through the daemon's quit path; unmounting cancels an
   in-progress dictation without inserting and releases the model services;
   the old app appearing while mounted unmounts; embedded key lookup ignores
   the environment and `.env`; the login-agent action is idempotent; forwarded menu events
   reach only the dictation channel and recorder events only the recorder;
   the `just lint` panic-strategy check fails on `panic = "abort"`.
   *Manual QA:* with the old app quit, turn dictation on and dictate into
   three different apps; **Q1 in both orders**; confirm the pill, event tap
   and menus work although `finishLaunching` is never called; turn dictation
   off and confirm the hotkey is dead; confirm the keychain prompts match the
   recorder's alone; enable dictation on a Mac that never granted Input
   Monitoring and confirm one gated restart completes onboarding; **Q2**; with the old app running, see `waiting`, click
   "Quit old Murmur", and see it mount.
   *Exit:* tests pass, QA recorded, Q1, Q2 and Q4 answered in the PR. If Q1
   fails, the `paused` behaviour is implemented in this stage.
4. **CLI in the bundle.** D12 and D13's symlink.
   *Tests:* `murmur run` prints the message and exits 0 when the enclosing
   bundle's identifier is the app's, and runs when it is the old identity or
   there is no bundle; the symlink rule for old-bundle target, other target,
   regular file and missing file; the bundle verification step fails if
   `Contents/MacOS/murmur` is unsigned or signed with another identifier.
   *Manual QA:* an agent session's `murmur mcp` speaks through the bundled
   CLI with no keychain prompt.
   *Exit:* tests pass and QA recorded.
5. **Rename and remove standalone macOS dictation.** D14, D15.
   *Tests:* the allowlisted repository-wide search; `Info.plist` names and
   usage strings; UI title and header assertions; `murmur run` on macOS
   outside the app prints the message.
   *Manual QA:* upgrade an existing install in place: the library opens with
   no new keychain prompt, system-audio recording works, dictation works
   without re-granting (per Q2's answer), and System Settings lists Murmur.
   *Exit:* tests pass, QA recorded, release note written.
6. **Rename this repository.** D5.8.
   *Exit:* the rename is done; a fresh clone by the new URL builds; the
   `murmur-deprecated` README links to it; local remotes updated.

---

## Open threads

| # | Question | Blocks | Owner / trigger |
|---|---|---|---|
| **Q1** ⚑ | In one process on macOS 26.3, does a dictation work (a) started while a meeting recording is running, and (b) when a recording is started while a dictation is in progress? "Works" means text is inserted and the recording's audio has no gap. | D1's intent; stage 3 exit | Stage 3 manual QA, first. If either order fails: while `RecordingState` is not `Idle` the dictation shell ignores the hotkey (the event tap stays installed), shows the `paused` status and pill text, and a dictation already in progress when a recording starts is cancelled without inserting. The state is derived from the recorder's, never stored. |
| Q2 | Do the Accessibility and Input Monitoring grants survive renaming the bundle directory with the identity unchanged? | D14's "existing installs" promise; stage 5 QA and release note | Stage 3 manual QA: grant both to a dev build, rename its bundle directory, relaunch. If they don't survive, the release note says to re-grant. |
| Q4 | `fotw-audio` has a process-wide microphone fence (`MIC_FAILURE` in `platform/macos/capture_assets.rs`) that blocks the microphone "for the whole process until restart" after a failed cleanup. Does dictation's capture go through it? | D11: a dictation cleanup failure would then block the next meeting's microphone with no crash at all | Stage 3, by reading the capture path before writing code. If yes: the fence becomes per-feature, or the recorder's Start shows "Restart Murmur to use the microphone" and offers the gated restart. |
| Q3 | Does Murmur's suite fit in the existing required jobs without pushing them past their current duration by more than a few minutes? | Stage 1 | Measure on stage 1's PR. If not, move Murmur's steps to a separate non-required job with a path filter on `crates/murmur/**` and the shared crates. |

⚑ = load-bearing.
