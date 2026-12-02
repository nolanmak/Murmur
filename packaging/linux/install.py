"""Install or remove the Murmur Linux preview for the current user."""
import argparse
from pathlib import Path
import os
import shutil
import tempfile


def xdg(name, default):
    value = Path(os.environ.get(name, ""))
    return value if value.is_absolute() else default


def replace(path, contents, mode):
    """Replace individual installed files atomically, including on upgrade."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staging:
        temporary = Path(staging.name)
        try:
            with staging:
                staging.write(contents)
                os.fchmod(staging.fileno(), mode)
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def desktop_command(binary):
    path = str(binary)
    if any(ord(character) < 32 for character in path):
        raise ValueError("The install path contains a control character")
    # Escape the Exec argument first, then apply Desktop Entry string escaping.
    quoted = "".join("\\" + char if char in '\\"$`' else char for char in path)
    return '"' + quoted.replace("\\", "\\\\").replace("%", "%%") + '" doctor deepgram'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("install").add_argument("--autostart", action="store_true")
    actions.add_parser("uninstall").add_argument("--purge-config", action="store_true")
    args = parser.parse_args()

    home = Path.home()
    config = xdg("XDG_CONFIG_HOME", home / ".config")
    data = xdg("XDG_DATA_HOME", home / ".local/share")
    binary = home / ".local/bin/murmur"
    launcher = data / "applications/murmur.desktop"
    autostart = config / "autostart/murmur.desktop"
    notices = data / "murmur"
    documents = ("LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.md", "linux.md")
    if args.action == "uninstall":
        for path in (autostart, launcher, binary, *(notices / name for name in documents)):
            path.unlink(missing_ok=True)
        if args.purge_config and (config / "murmur").exists():
            shutil.rmtree(config / "murmur")
        return

    payload = Path(__file__).resolve().parent
    desktop = (payload / "murmur.desktop").read_text().replace(
        "Exec=murmur doctor deepgram", f"Exec={desktop_command(binary)}"
    )
    replace(binary, (payload / "murmur").read_bytes(), 0o755)
    for name in documents:
        replace(notices / name, (payload / name).read_bytes(), 0o644)
    replace(launcher, desktop.encode(), 0o644)
    if args.autostart or autostart.exists():
        replace(autostart, desktop.replace("Terminal=true", "Terminal=false").encode(), 0o644)


if __name__ == "__main__":
    main()
