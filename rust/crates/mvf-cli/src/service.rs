//! `mvf-agent` as a service: a Windows service under `LocalService`, or a systemd unit.
//!
//! The service keeps its lines, keys and runtime registrations in one machine-wide directory.
//! Stopping or updating it leaves the lines running.

use std::path::{Path, PathBuf};

use super::agent;

pub const NAME: &str = "mvf-agent";

/// Where the service keeps everything.
fn home() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| r"C:\ProgramData".into())
            .join("mvf")
    } else {
        "/var/lib/mvf".into()
    }
}

fn write_trust(dir: &Path, trusted: &[String]) -> Result<(), String> {
    let lines = dir.join("lines");
    std::fs::create_dir_all(&lines).map_err(|e| format!("{}: {e}", lines.display()))?;
    write_keys(&lines, trusted)
}

/// The signers every bundle added in `lines` must be signed by one of. Installing again without
/// naming any keeps the ones there are.
fn write_keys(lines: &Path, trusted: &[String]) -> Result<(), String> {
    if trusted.is_empty() {
        return Ok(());
    }
    let mut keys = String::new();
    for t in trusted {
        let key = if t.starts_with("ed25519:") {
            t.clone()
        } else {
            std::fs::read_to_string(t).map_err(|e| format!("--trust-signer {t}: {e}"))?
        };
        keys.push_str(key.trim());
        keys.push('\n');
    }
    let file = lines.join("trusted-signers");
    std::fs::write(&file, keys).map_err(|e| format!("{}: {e}", file.display()))
}

fn command(program: &str, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} {}: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// The unit that runs the agent. `KillMode=process`: stopping the agent stops no line.
#[cfg(unix)]
fn unit(exe: &Path) -> String {
    format!(
        "[Unit]\nDescription=MVF agent\nAfter=network.target\n\n[Service]\nExecStart={} agent run\nUser=mvf\nDelegate=yes\nKillMode=process\nRestart=always\nRestartSec=2\nRuntimeDirectory=mvf\nRuntimeDirectoryPreserve=yes\nStateDirectory=mvf\nEnvironment=MVF_DEPLOY_DIR=/var/lib/mvf/lines MVF_RUNTIME_DIR=/run/mvf/lines MVF_STORAGE_DIR=/var/lib/mvf/storage MVF_CACHE_DIR=/var/lib/mvf/cache\n\n[Install]\nWantedBy=multi-user.target\n",
        exe.display()
    )
}

#[cfg(unix)]
pub fn install(trusted: &[String]) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let file = format!("/etc/systemd/system/{NAME}.service");
    std::fs::write(&file, unit(&exe)).map_err(|e| format!("{file}: {e} (run as root)"))?;
    if command("id", &["mvf"]).is_err() {
        command(
            "useradd",
            &[
                "--system",
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                "mvf",
            ],
        )?;
    }
    write_trust(&home(), trusted)?;
    command("chown", &["-R", "mvf:mvf", &home().display().to_string()])?;
    command("systemctl", &["daemon-reload"])?;
    command("systemctl", &["enable", "--now", NAME])?;
    Ok(format!("{NAME} installed and started ({file})"))
}

#[cfg(unix)]
pub fn uninstall() -> Result<String, String> {
    command("systemctl", &["disable", "--now", NAME])?;
    let file = format!("/etc/systemd/system/{NAME}.service");
    std::fs::remove_file(&file).map_err(|e| format!("{file}: {e}"))?;
    command("systemctl", &["daemon-reload"])?;
    Ok(format!(
        "{NAME} removed; lines in {} are kept",
        home().display()
    ))
}

#[cfg(unix)]
pub fn run() -> Result<(), String> {
    agent::serve()
}

#[cfg(windows)]
pub fn install(trusted: &[String]) -> Result<String, String> {
    use std::ffi::OsString;
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl,
        ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType,
        ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    let failed = |e: windows_service::Error| format!("{e:?} (run as administrator)");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let home = home();
    write_trust(&home, trusted)?;
    // The service account reads and writes its own directory; others do not write there.
    command(
        "icacls",
        &[
            &home.display().to_string(),
            "/inheritance:r",
            "/grant",
            "*S-1-5-32-544:(OI)(CI)F",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-19:(OI)(CI)M",
        ],
    )?;
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(failed)?;
    let service = manager
        .create_service(
            &ServiceInfo {
                name: NAME.into(),
                display_name: "MVF agent".into(),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::AutoStart,
                error_control: ServiceErrorControl::Normal,
                executable_path: exe,
                launch_arguments: vec!["agent".into(), "run".into(), "--service".into()],
                dependencies: vec![],
                account_name: Some(OsString::from(r"NT AUTHORITY\LocalService")),
                account_password: None,
            },
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::START,
        )
        .map_err(failed)?;
    let restart = ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: std::time::Duration::from_secs(2),
    };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(std::time::Duration::from_secs(3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart.clone(), restart.clone(), restart]),
        })
        .map_err(failed)?;
    service.start::<&str>(&[]).map_err(failed)?;
    Ok(format!(
        "{NAME} installed and started; lines in {}",
        home.display()
    ))
}

#[cfg(windows)]
pub fn uninstall() -> Result<String, String> {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    let failed = |e: windows_service::Error| format!("{e:?} (run as administrator)");
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(failed)?;
    let service = manager
        .open_service(NAME, ServiceAccess::STOP | ServiceAccess::DELETE)
        .map_err(failed)?;
    let _ = service.stop();
    service.delete().map_err(failed)?;
    Ok(format!(
        "{NAME} removed; lines in {} are kept",
        home().display()
    ))
}

#[cfg(windows)]
windows_service::define_windows_service!(service_entry, service_main);

#[cfg(windows)]
fn service_main(_: Vec<std::ffi::OsString>) {
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};

    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let Ok(handle) = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let report = |state| {
        let _ = handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: std::time::Duration::ZERO,
            process_id: None,
        });
    };
    std::thread::spawn(|| {
        if let Err(e) = agent::serve() {
            eprintln!("{e}");
            std::process::exit(1);
        }
    });
    report(ServiceState::Running);
    let _ = stopped.recv();
    report(ServiceState::Stopped);
}

/// Hands this process to the service manager.
#[cfg(windows)]
pub fn run() -> Result<(), String> {
    let home = home();
    // The service's own directory, not the account's profile.
    for (key, sub) in [
        ("MVF_DEPLOY_DIR", "lines"),
        ("MVF_RUNTIME_DIR", "run"),
        ("MVF_STORAGE_DIR", "storage"),
        ("MVF_CACHE_DIR", "cache"),
    ] {
        // SAFETY: before any other thread of this process exists.
        unsafe { std::env::set_var(key, home.join(sub)) };
    }
    windows_service::service_dispatcher::start(NAME, service_entry).map_err(|e| format!("{e:?}"))
}

/// `DOMAIN\name` of the account this process runs as, asked of Windows (not of the environment,
/// which a remote or elevated prompt may have changed).
#[cfg(windows)]
fn this_account() -> Result<String, String> {
    use windows_sys::Win32::Security::Authentication::Identity::{
        GetUserNameExW, NameSamCompatible,
    };
    let mut name = [0u16; 512];
    let mut length = name.len() as u32;
    // SAFETY: a buffer of the length passed in; the call writes at most that much.
    if !unsafe { GetUserNameExW(NameSamCompatible, name.as_mut_ptr(), &mut length) } {
        return Err(format!(
            "the account of this prompt: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(String::from_utf16_lossy(&name[..length as usize]))
}

/// The logon start of a user's agent: a scheduled task, so that it can be given administrator
/// rights without a prompt at every logon.
#[cfg(windows)]
fn task_xml(exe: &Path, user: &str, elevated: bool) -> String {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let (user, exe) = (escape(user), escape(&exe.display().to_string()));
    let level = if elevated {
        "HighestAvailable"
    } else {
        "LeastPrivilege"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>{level}</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>agent run --hidden</Arguments></Exec></Actions>
</Task>
"#
    )
}

#[cfg(windows)]
pub fn install_user(
    trusted: &[String],
    elevated: bool,
    account: Option<String>,
) -> Result<String, String> {
    if command("sc", &["query", NAME]).is_ok() {
        return Err(format!(
            "the {NAME} service is installed; remove it first (`mvf agent uninstall`), one agent per PC"
        ));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let user = match account {
        Some(user) => user,
        None => this_account()?,
    };
    if user.to_ascii_uppercase().ends_with("\\SYSTEM") {
        return Err(
            "this prompt runs as SYSTEM, which has no desktop; name the account that logs on with --account"
                .into(),
        );
    }
    let lines = super::line::root();
    std::fs::create_dir_all(&lines).map_err(|e| format!("{}: {e}", lines.display()))?;
    if !trusted.is_empty() {
        write_keys(&lines, trusted)?;
    }
    let file = std::env::temp_dir().join(format!("mvf-agent-{}.xml", std::process::id()));
    let mut bytes = vec![0xff, 0xfe];
    for unit in task_xml(&exe, &user, elevated).encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
    let path = file.display().to_string();
    let created = command("schtasks", &["/Create", "/TN", NAME, "/XML", &path, "/F"]);
    let _ = std::fs::remove_file(&file);
    created.map_err(|e| {
        if elevated {
            format!("{e}(--elevated needs an elevated prompt)")
        } else {
            e
        }
    })?;
    command("schtasks", &["/Run", "/TN", NAME])?;
    Ok(format!(
        "{NAME} starts at the logon of {user} and is running now; lines in {}",
        lines.display()
    ))
}

#[cfg(windows)]
pub fn uninstall_user() -> Result<String, String> {
    let _ = command("schtasks", &["/End", "/TN", NAME]);
    command("schtasks", &["/Delete", "/TN", NAME, "/F"])?;
    Ok(format!(
        "{NAME} no longer starts at logon; stop lines with `mvf agent stop --all`"
    ))
}

/// Starts the agent in a hidden console and keeps its notification-area icon, without a window.
#[cfg(windows)]
pub fn run_hidden() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(exe)
        .args(["agent", "run", "--attached"])
        // Held open for as long as this process lives, however it ends.
        .stdin(std::process::Stdio::piped())
        // CREATE_NO_WINDOW
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| e.to_string())?;
    // `Child::wait` would close it and end the agent: keep it apart.
    let _held = child.stdin.take();
    // SAFETY: detaches this process from its console; nothing is written to it afterwards.
    unsafe { windows_sys::Win32::System::Console::FreeConsole() };
    // Without an icon the agent still runs; wait for it then.
    if super::tray::run(&mut child).is_ok() && matches!(child.try_wait(), Ok(None)) {
        // "Exit agent" from the menu. The lines are their own processes and keep running.
        let _ = child.kill();
        let _ = child.wait();
        return Ok(());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        std::process::exit(status.code().unwrap_or(1))
    }
}

#[cfg(unix)]
const USER_AGENT_IS_WINDOWS_ONLY: &str = "--user is for Windows; on Linux use the service";

#[cfg(unix)]
pub fn install_user(_: &[String], _: bool, _: Option<String>) -> Result<String, String> {
    Err(USER_AGENT_IS_WINDOWS_ONLY.into())
}

#[cfg(unix)]
pub fn uninstall_user() -> Result<String, String> {
    Err(USER_AGENT_IS_WINDOWS_ONLY.into())
}

#[cfg(unix)]
pub fn run_hidden() -> Result<(), String> {
    agent::serve()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_again_without_signers_keeps_the_ones_there_are() {
        let dir = std::env::temp_dir().join(format!("mvf-signers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        write_keys(&dir, &["ed25519:aa".into()]).expect("write");
        write_keys(&dir, &[]).expect("again");
        let kept = std::fs::read_to_string(dir.join("trusted-signers")).expect("read");
        assert_eq!(kept.trim(), "ed25519:aa");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
