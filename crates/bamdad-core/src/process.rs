//! Child-process helpers shared by the app and the core supervisors.
//!
//! The Windows build is a GUI-subsystem binary, so every console child (cores,
//! sidecars, `netsh`, probes) would otherwise get its own console window. The
//! flag is harmless on every other platform.

/// `CREATE_NO_WINDOW` from `winbase.h`. Applies to console-subsystem children
/// only; GUI children ignore it.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Hide the console window a console child would otherwise create on Windows.
pub fn hide_console(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// `tokio::process::Command` variant of [`hide_console`].
pub fn hide_console_tokio(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn accepts_a_command() {
        let mut command = std::process::Command::new("true");
        super::hide_console(&mut command);
    }
}
