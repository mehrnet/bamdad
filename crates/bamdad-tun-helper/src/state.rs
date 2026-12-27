//! Updates to the helper's recovery state file.

use std::path::Path;

/// Replace every `{prefix}=...` line in the state file with `values`, keeping
/// all other lines. Writes through a temporary file and rename so the app
/// never reads a partially rewritten state while it is verifying routes.
pub fn replace_lines(path: &Path, prefix: &str, values: &[String]) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let needle = format!("{prefix}=");
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with(&needle))
        .map(ToOwned::to_owned)
        .collect();
    for value in values {
        lines.push(format!("{needle}{value}"));
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    if std::fs::write(&tmp, format!("{}\n", lines.join("\n"))).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
