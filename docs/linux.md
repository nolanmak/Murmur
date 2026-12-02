# Linux command-line preview

The build target is **Ubuntu 24.04 LTS, amd64 (x86-64, GNU libc)**. This source
preview ships a CLI and an offline credential-check launcher. Desktop dictation
(`murmur run`), global hotkeys, microphone capture, text insertion, and the
bundled local speech helper require the macOS desktop path in this checkout.
A headless machine can build, install, and run the CLI credential check.
Any future Linux capture needs an input device available to the process on that
machine or in its remote desktop session. Connecting over SSH or opening a remote
desktop does not automatically make the client machine's microphone available.

## Build and verify

Use a clean Ubuntu target with the repository checked out. The native baseline
is glibc 2.39, GCC 13 / GNU binutils 2.42 (via `build-essential`), OpenSSL 3.0
(`libssl-dev` at build time, `libssl3t64` at runtime), D-Bus 1.14
(`libdbus-1-dev` at build time, `libdbus-1-3` at runtime), and Python 3.12.
Install the distribution's patched versions. TLS provider requests also need the
system CA certificates. Use rustup with the repository's Rust 1.95.0 pin.

```sh
sudo apt-get install build-essential git pkg-config libssl-dev libdbus-1-dev ca-certificates python3
python3 scripts/linux_package.py
cd target/linux-package
sha256sum -c Murmur-linux-x86_64-preview.tar.gz.sha256
mkdir murmur-preview
tar -xzf Murmur-linux-x86_64-preview.tar.gz -C murmur-preview
cd murmur-preview
python3 install.py install
```

Cargo builds from the checked-in lockfile. The packager has a fixed file list and
normalizes archive metadata. Its output includes Murmur's license and attribution
notices. Preserve those notices and distribute the generated SHA-256 sidecar with
the archive. This is the only package format and architecture targeted here.
The binary and installer require `libssl3t64`, `libdbus-1-3`,
`ca-certificates`, and `python3` on the destination.

## Bring your own Deepgram key

On Linux the application chooses the first applicable source in this order:

1. A nonblank `DEEPGRAM_API_KEY` in the process environment.
2. A nonempty `FOTW_ENV_FILE` path. A relative path resolves from the process
   working directory. A missing or invalid explicit file produces an error.
3. `$XDG_CONFIG_HOME/murmur/.env`. An unset, empty, or relative XDG config
   directory defaults to `$HOME/.config`. A missing default file is treated as
   unconfigured.

An explicit file replaces the default file. Linux reads neither a working-directory
`.env` by default nor a system config or desktop keyring. Quoted dotenv values are
parsed as data, with dotenv variable expansion for unquoted and double-quoted
values. A missing or blank key fails the offline check. Values containing spaces,
control characters, or non-ASCII bytes fail the local format check. The check does
not authenticate the key with Deepgram.

Create an owner-only configuration directory and file before adding the key. On a
new install with the default XDG directory:

```sh
(umask 077; mkdir -p "$HOME/.config/murmur"; touch "$HOME/.config/murmur/.env")
chmod 600 "$HOME/.config/murmur/.env"
```

Use a private editor to add the value to a `DEEPGRAM_API_KEY=` entry in that file.
Keep the key out of shell history and process arguments. Files containing keys
must be regular files owned by the current user, with mode `0600` or `0400`.
The same rules apply to explicit files. The app rejects symlinked credential
files and never writes these files.

```sh
"$HOME/.local/bin/murmur" doctor deepgram
```

## Launcher, upgrades, and removal

Installation writes `~/.local/bin/murmur`, an XDG application launcher named
**Murmur Credential Check**, and the documentation and notices under
`$XDG_DATA_HOME/murmur` (default `~/.local/share/murmur`). The launcher runs
the same offline check in a terminal. For optional login-time checking, use
`python3 install.py install --autostart` from the unpacked archive. XDG-aware
desktop sessions run the check once without opening a terminal. There is no
background service or microphone activation.

Keep the unpacked installer for removal. To upgrade, verify and unpack the new
archive and run its installer again. Reinstallation updates the installed files
and preserves existing autostart opt-in and user settings. Run
`python3 install.py uninstall` to remove the executable, launchers, and installed
documents. To also delete the Murmur settings directory and default credential
file, explicitly pass `--purge-config`. External env files remain under your control.

## Validation

| Area | Evidence |
| --- | --- |
| XDG selection, process precedence, missing and malformed keys, private file policy, and redaction | [Linux credential integration tests](../tests/linux_config.rs) |
| SHA-256, deterministic archive metadata, license manifest, synthetic install and upgrade, startup opt-in, and config preservation or purge | [Package lifecycle test](../scripts/test_linux_package.py) |
| Native release build, installed CLI launch, reinstall, and removal on Ubuntu 24.04 amd64 | [CI smoke test](../.github/workflows/ci.yml), pending execution on the target |
| Graphical launcher and desktop-session autostart | Manual validation pending on a Linux desktop |
| Linux desktop dictation and microphone capture | Open pending a Linux desktop backend |

Before the packager existed, `python3 -m unittest discover -s scripts -p test_linux_package.py`
failed with `ModuleNotFoundError: No module named 'linux_package'`. The same
command passes with the packager and installer using a synthetic executable.
The Linux credential behavior requires a native run of
`cargo test --locked --test linux_config`.
