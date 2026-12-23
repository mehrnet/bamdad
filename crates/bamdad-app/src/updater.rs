//! Desktop update installer handoff.
//!
//! The download layer writes a checksum-verified asset. This module stages and
//! validates it, then spawns a small detached helper that waits for this
//! process to exit, swaps the files with rollback support, and relaunches the
//! new version. Windows uses the Inno Setup installer for installed copies and
//! a transactional PowerShell file swap for portable copies; Linux and macOS
//! use the bundled shell helpers.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use bamdad_core::paths;

#[cfg(target_os = "linux")]
const LINUX_APPLY: &str = include_str!("../update/linux-apply.sh");
#[cfg(target_os = "macos")]
const MACOS_APPLY: &str = include_str!("../update/macos-apply.sh");
#[cfg(target_os = "macos")]
const MACOS_ADMIN_WRAPPER: &str = include_str!("../update/macos-admin-wrapper.sh");
#[cfg(target_os = "windows")]
const WINDOWS_APPLY: &str = include_str!("../update/windows-apply.ps1");
#[cfg(target_os = "windows")]
const WINDOWS_INSTALL: &str = include_str!("../update/windows-install.ps1");

fn updates_dir() -> PathBuf {
    paths::data_dir().join("updates")
}

fn result_path() -> PathBuf {
    updates_dir().join("last-result")
}

fn log_path() -> PathBuf {
    updates_dir().join("update-apply.log")
}

/// Reads and clears the result written by the detached updater helper on the
/// previous launch.
pub(crate) fn take_result() -> Option<String> {
    let path = result_path();
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Asset suffix used by the in-app self-updater for this platform/install mode.
pub(crate) fn asset_name(version: &str) -> Option<String> {
    let arch = std::env::consts::ARCH;
    #[cfg(target_os = "windows")]
    let suffix = if windows_installed() {
        "windows-x86_64-setup.exe".to_string()
    } else {
        "windows-x86_64.zip".to_string()
    };
    #[cfg(target_os = "macos")]
    let suffix = if arch == "aarch64" {
        "macos-aarch64.tar.gz".to_string()
    } else {
        return None;
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let suffix = format!("linux-{arch}.tar.gz");
    Some(format!("bamdad-{version}-{suffix}"))
}

pub(crate) fn apply(asset: &Path, version: &str) -> Result<String, String> {
    let updates = updates_dir();
    fs::create_dir_all(&updates).map_err(|error| error.to_string())?;
    let status = result_path();
    let _ = fs::remove_file(&status);
    // Create the result path as the current user first so an elevated helper
    // can replace it without changing ownership of the containing directory.
    let _ = fs::write(&status, b"");

    #[cfg(target_os = "windows")]
    {
        if windows_installed() {
            return apply_windows_installer(asset, version, &updates, &status);
        }
        return apply_windows_portable(asset, version, &updates, &status);
    }

    #[cfg(target_os = "macos")]
    {
        return apply_macos(asset, version, &updates, &status);
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        apply_linux(asset, version, &updates, &status)
    }
}

fn verify_staged(binary: &Path, version: &str) -> Result<(), String> {
    let output = Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|error| format!("could not run the staged update: {error}"))?;
    if !output.status.success() {
        return Err("the staged update could not report its version".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if !text.contains(version) {
        return Err(format!(
            "the staged update reported '{}' instead of {version}",
            text.trim()
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn write_executable(path: &Path, contents: &str) -> Result<(), String> {
    fs::write(path, contents).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(unix)]
fn spawn_logged(mut command: Command, log: &Path) -> Result<(), String> {
    let out = File::create(log).map_err(|error| format!("open update log: {error}"))?;
    let err = out
        .try_clone()
        .map_err(|error| format!("clone update log: {error}"))?;
    bamdad_core::process::hide_console(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not start the updater: {error}"))
}

#[cfg(windows)]
fn spawn_logged(mut command: Command, log: &Path) -> Result<(), String> {
    let out = File::create(log).map_err(|error| format!("open update log: {error}"))?;
    let err = out
        .try_clone()
        .map_err(|error| format!("clone update log: {error}"))?;
    bamdad_core::process::hide_console(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not start the updater: {error}"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stage_tar(asset: &Path, updates: &Path, version: &str) -> Result<PathBuf, String> {
    let stage = updates.join(format!("extract-{version}"));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|error| error.to_string())?;
    let status = Command::new("tar")
        .args(["-xzf"])
        .arg(asset)
        .arg("-C")
        .arg(&stage)
        .status()
        .map_err(|error| format!("could not extract the update: {error}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&stage);
        return Err("could not extract the update archive".to_string());
    }
    Ok(stage)
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".bamdad-update-write-test-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
fn apply_linux(
    asset: &Path,
    version: &str,
    updates: &Path,
    status: &Path,
) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let target = exe
        .parent()
        .ok_or_else(|| "could not locate the installation directory".to_string())?;
    if !dir_writable(target) {
        let _ = Command::new("xdg-open").arg(asset).spawn();
        return Err(
            "the installation directory is read-only; opened the downloaded archive".to_string(),
        );
    }
    let stage = stage_tar(asset, updates, version)?;
    let launched = stage.join("bamdad");
    if let Err(error) = verify_staged(&launched, version) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    let script = updates.join("apply-linux-update.sh");
    write_executable(&script, LINUX_APPLY)?;
    let mut command = Command::new("/bin/sh");
    command
        .arg(&script)
        .arg(target)
        .arg(&stage)
        .arg("bamdad")
        .arg(version)
        .arg(status)
        .arg(std::process::id().to_string())
        .arg(&stage);
    spawn_logged(command, &log_path())?;
    Ok(format!(
        "Bamdad {version} verified; restarting to finish the update."
    ))
}

#[cfg(target_os = "macos")]
fn apply_macos(
    asset: &Path,
    version: &str,
    updates: &Path,
    status: &Path,
) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let macos = exe
        .parent()
        .ok_or_else(|| "could not locate the app bundle".to_string())?;
    let contents = macos
        .parent()
        .ok_or_else(|| "could not locate the app bundle".to_string())?;
    let target = contents
        .parent()
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| "Bamdad is not running from a .app bundle".to_string())?;
    let parent = target
        .parent()
        .ok_or_else(|| "could not locate the Applications folder".to_string())?;
    let stage = stage_tar(asset, updates, version)?;
    let staged_app = stage.join("Bamdad.app");
    let launched = staged_app.join("Contents/MacOS/bamdad");
    if let Err(error) = verify_staged(&launched, version) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    let apply_script = updates.join("apply-macos-update.sh");
    write_executable(&apply_script, MACOS_APPLY)?;
    let log = log_path();
    let pid = std::process::id().to_string();
    if dir_writable(parent) {
        let mut command = Command::new("/bin/sh");
        command
            .arg(&apply_script)
            .arg(target)
            .arg(&staged_app)
            .arg("Contents/MacOS/bamdad")
            .arg(version)
            .arg(status)
            .arg(&pid)
            .arg(&stage)
            .arg("1");
        spawn_logged(command, &log)?;
    } else {
        let wrapper = updates.join("apply-macos-admin.sh");
        write_executable(&wrapper, MACOS_ADMIN_WRAPPER)?;
        let mut command = Command::new("/bin/sh");
        command
            .arg(&wrapper)
            .arg(&pid)
            .arg(target)
            .arg("Contents/MacOS/bamdad")
            .arg(&apply_script)
            .arg(&staged_app)
            .arg(version)
            .arg(status)
            .arg(&stage);
        spawn_logged(command, &log)?;
    }
    Ok(format!(
        "Bamdad {version} verified; restarting to finish the update."
    ))
}

#[cfg(windows)]
fn windows_installed() -> bool {
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return false;
    };
    let expected = PathBuf::from(local).join("Programs").join("Bamdad");
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(parent) = exe.parent() else {
        return false;
    };
    let normalize = |path: &Path| {
        fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    normalize(parent) == normalize(&expected)
}

fn extract_zip_archive<R: io::Read + io::Seek>(reader: R, stage: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|error| format!("could not open the update archive: {error}"))?;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("could not read update archive: {error}"))?;
        let name = entry
            .name()
            .map_err(|error| format!("could not read update archive entry name: {error}"))?;
        let relative = Path::new(name.as_ref());
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err("the update archive contains an unsafe path".to_string());
        }
        let destination = stage.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&destination).map_err(|error| error.to_string())?;
        } else {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let mut output = File::create(&destination).map_err(|error| error.to_string())?;
            io::copy(&mut entry, &mut output).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn extract_zip(asset: &Path, updates: &Path, version: &str) -> Result<PathBuf, String> {
    let stage = updates.join(format!("extract-{version}"));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|error| error.to_string())?;
    let file = File::open(asset).map_err(|error| error.to_string())?;
    if let Err(error) = extract_zip_archive(BufReader::new(file), &stage) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    Ok(stage)
}

#[cfg(windows)]
fn run_powershell(script: &Path, args: &[String], log: &Path) -> Result<(), String> {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ]);
    command.arg(script);
    command.args(args);
    spawn_logged(command, log)
}

#[cfg(windows)]
fn apply_windows_installer(
    asset: &Path,
    version: &str,
    updates: &Path,
    status: &Path,
) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let script = updates.join("apply-windows-install.ps1");
    fs::write(&script, WINDOWS_INSTALL).map_err(|error| error.to_string())?;
    let args = vec![
        "-OldPid".to_string(),
        std::process::id().to_string(),
        "-Installer".to_string(),
        asset.display().to_string(),
        "-TargetExe".to_string(),
        exe.display().to_string(),
        "-Version".to_string(),
        version.to_string(),
        "-Status".to_string(),
        status.display().to_string(),
    ];
    run_powershell(&script, &args, &log_path())?;
    Ok(format!(
        "Bamdad {version} verified; restarting to finish the update."
    ))
}

#[cfg(windows)]
fn apply_windows_portable(
    asset: &Path,
    version: &str,
    updates: &Path,
    status: &Path,
) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let target = exe
        .parent()
        .ok_or_else(|| "could not locate the portable installation directory".to_string())?;
    if !dir_writable(target) {
        return Err("the portable installation directory is read-only".to_string());
    }
    let stage = extract_zip(asset, updates, version)?;
    if let Err(error) = verify_staged(&stage.join("bamdad.exe"), version) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    let script = updates.join("apply-windows-update.ps1");
    fs::write(&script, WINDOWS_APPLY).map_err(|error| error.to_string())?;
    let args = vec![
        "-Target".to_string(),
        target.display().to_string(),
        "-Stage".to_string(),
        stage.display().to_string(),
        "-Launch".to_string(),
        "bamdad.exe".to_string(),
        "-Version".to_string(),
        version.to_string(),
        "-Status".to_string(),
        status.display().to_string(),
        "-OldPid".to_string(),
        std::process::id().to_string(),
        "-Cleanup".to_string(),
        stage.display().to_string(),
    ];
    run_powershell(&script, &args, &log_path())?;
    Ok(format!(
        "Bamdad {version} verified; restarting to finish the update."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    #[test]
    fn extracts_safe_update_archive() {
        let dir = std::env::temp_dir().join(format!(
            "bamdad-update-extract-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_directory("bin/", SimpleFileOptions::default())
            .unwrap();
        writer
            .start_file("bin/bamdad", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"#!/bin/sh\necho ok\n").unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        extract_zip_archive(Cursor::new(bytes), &dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("bin").join("bamdad")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unsafe_update_archive_path() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("../outside.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"escape").unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let dir = std::env::temp_dir().join(format!(
            "bamdad-update-unsafe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let error = extract_zip_archive(Cursor::new(bytes), &dir).unwrap_err();
        assert!(error.contains("unsafe path"));
        assert!(!dir.parent().unwrap().join("outside.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
