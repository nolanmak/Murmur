#!/usr/bin/env python3
"""Check that a packaged app creates its own registration with an isolated HOME.

Run in a clean macOS graphical test account without using dictation shortcuts.
The check starts the bundle executable and terminates only its own child.
"""
import argparse
import hashlib
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile
import time


LABEL = "com.shipsystems.texttospeech.login"


def check(bundle):
    executable = bundle / "Contents/MacOS/murmur"
    assert bundle.suffix == ".app" and executable.is_file(), "expected a packaged Murmur.app"
    with executable.open("rb") as stream:
        checksum = hashlib.file_digest(stream, "sha256").hexdigest()

    with tempfile.TemporaryDirectory(prefix="murmur-login-qa-") as home:
        agent = Path(home) / "Library/LaunchAgents" / f"{LABEL}.plist"
        with tempfile.TemporaryFile() as log:
            started = time.monotonic()
            process = subprocess.Popen(
                [str(executable)], env={**os.environ, "HOME": home}, stdout=log, stderr=log
            )
            try:
                deadline = started + 10
                while True:
                    assert process.poll() is None, "app exited during first launch"
                    output = os.pread(log.fileno(), os.fstat(log.fileno()).st_size, 0)
                    healthy = b"permissions microphone=" in output
                    assert b"Starting microphone" not in output, "app attempted to start capture"
                    now = time.monotonic()
                    if healthy and agent.is_file() and now <= deadline:
                        break
                    if now >= deadline:
                        assert healthy, "native shell did not finish initialization within 10 seconds"
                        raise AssertionError(
                            "healthy app did not create its login registration within 10 seconds"
                        )
                    time.sleep(0.1)

                with agent.open("rb") as stream:
                    registration = plistlib.load(stream)
                assert registration["ProgramArguments"] == ["/usr/bin/open", str(bundle)]
                assert registration["RunAtLoad"] is True
                assert registration["ProcessType"] == "Interactive"
                assert registration["Label"] == LABEL
                assert list(agent.parent.glob("*.plist")) == [agent]

                time.sleep(1)
                assert process.poll() is None, "app exited after registering startup"
                output = os.pread(log.fileno(), os.fstat(log.fileno()).st_size, 0)
                assert b"Starting microphone" not in output, "app attempted to start capture"
                print(f"PASS: native shell initialized and created one valid registration in {now - started:.2f}s")
                print(f"Murmur executable SHA-256 {checksum}")
            finally:
                if process.poll() is None:
                    process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    args = parser.parse_args()
    check(args.bundle.resolve())
