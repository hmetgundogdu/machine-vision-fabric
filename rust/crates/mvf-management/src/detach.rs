//! Starting a process that outlives the command that started it.

use std::process::{Child, Command};

/// Spawns `command` in the background: a Ctrl+C or a closed terminal does not reach it, and it
/// holds none of the caller's standard handles, so a script reading this process's output is not
/// kept waiting by it. Set the child's own `stdin`, `stdout` and `stderr` before.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP. A hidden console, not none: with none
        // (DETACHED_PROCESS) every console program below it, each node, opens a window of its own.
        std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000 | 0x0000_0200);
        // Windows hands every inheritable handle to a child, whatever its own streams are.
        for handle in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            // SAFETY: a standard handle of this process (or null, which the call refuses); only
            // its inherit flag changes.
            unsafe { SetHandleInformation(handle.cast(), HANDLE_FLAG_INHERIT, 0) };
        }
    }
    command.spawn()
}
