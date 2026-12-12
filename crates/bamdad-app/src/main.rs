// The release app is a GUI application: without this, Windows opens a console
// window next to the UI (and every spawned console child would attach to it).
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    bamdad_app::run()
}
