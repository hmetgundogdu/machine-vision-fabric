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
