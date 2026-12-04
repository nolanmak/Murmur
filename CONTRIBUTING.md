# Contributing

Start from a GitHub issue with measurable acceptance criteria.

1. Add a failing behavioral test and record the command/failure (red).
2. Implement the smallest correct change (green).
3. Refactor without weakening assertions; run the relevant regression tests.
4. Run `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
   and `cargo test --locked --workspace` before a PR.
   Run `python3 scripts/check-repo.py` and
   `python3 -m unittest discover -s scripts -p 'test_repo_contract.py'`
   with Python 3.11 or later for repository foundation changes.
   Dependency updates also run `cargo deny check advisories` (install
   `cargo-deny`); CI audits this repository's own lockfile independently of
   the shared-core producer.
5. Link tests and manual evidence to the issue criteria. Never close an issue whose
   native acceptance checks have not been performed.

Use fixture audio, fake Keychain implementations, injected time and local WebSocket
servers. CI must not access microphones, user files or real provider keys. Avoid
snapshot-only tests or tests that simply repeat implementation details.

Keep native code in src/platform; no unsafe code in the application core. Preserve
upstream attribution when adapting vendor sources. Never commit .env, audio,
transcripts, signing material or build artifacts. Use synthetic examples and
keep personal data out of code, issues, and evidence.

For Linux indicator changes, run `python3 tests/linux_indicator_layout.py`
from a graphical session at 1× and 2× (`GDK_SCALE=1` and `GDK_SCALE=2`).
Set `MURMUR_SCREENSHOTS` to an existing output directory to save synthetic
renderer screenshots. In a debug build, also run repeated manual start, stop,
and cancel sessions with fixture input. Verify that rendering leaves the
destination focused after switching back to it and that moving and resizing
the window across displays keeps the indicator and diagnostics readable.
Renderer previews alone do not verify capture or focus.
