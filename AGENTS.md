# Agent notes

## No local GUI, emulator, or caged sessions

Never launch Bamdad, Cage/niri, an Android emulator, `grim`, `wtype`,
`ydotool`, or any other GUI/session tool on this machine. The host
Wayland/niri session is read-only; do not focus, move, click, or type into live
windows. Do not run `scripts/caged-preview.sh` or any equivalent local nested
compositor.

All UI runs, screenshots, interaction checks, Android emulator smokes, and
TUN/network tests belong in GitHub Actions. Add or extend a workflow job, push
a branch, and run it with `gh workflow run`. Releases and release artifacts are
built by GitHub Actions (`.github/workflows/release.yml`); never build or
publish them locally.

## Local commands

Use the local shell for editing, `git`, `gh`, and read-only inspection. Local
`cargo` is limited to formatting and typechecking:

- allowed: `cargo fmt`, `cargo fmt --check`, `cargo check`
- not allowed: `cargo build`, `cargo run`, cross-builds, packaging, or any
  command that launches the app or an emulator
- run tests in GitHub Actions; only use a local pure-unit test when the user
  explicitly asks for it

If a new test, screenshot, or platform check is needed, add it to GitHub
Actions and report the workflow URL.
