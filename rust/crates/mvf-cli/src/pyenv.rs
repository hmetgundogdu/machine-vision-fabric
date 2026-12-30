//! Python for a project: one pinned interpreter and, for every node, its own `site-packages`.
//!
//! The same layout is what a bundle carries, so a line runs the same way on the edge PC:
//! `<project>/.mvf/python/` (or the per-user cache), `<project>/.mvf/env/<node>/site-packages` and
//! `<project>/.mvf/sdk/mvf_sdk`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use mvf_storage::Digest;

/// The CPython this release of `mvf` runs nodes with (python-build-standalone).
const VERSION: &str = "3.12.16";
const RELEASE: &str = "20261215";

/// Target triple and SHA-256 of the archive for this platform.
const BUILD: Option<(&str, &str)> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some((
        "x86_64-pc-windows-msvc",
        "51ce1061f62891598a63d3adefd55d4e6381ac82f2d2dbc7fe352511789831da",
    ))
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some((
        "x86_64-unknown-linux-gnu",
        "482ab7e324d42b0701f9ae88a8a86e9591b84a9a89d69e91d760796474609aad",
    ))
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some((
        "aarch64-apple-darwin",
        "608715a9847420a9928bdf8d2fb8138b85fdd688880a5f957c25513160597255",
    ))
} else {
    None
};

const SDK: [(&str, &str); 6] = [
    (
        "__init__.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/__init__.py"),
    ),
    (
        "_declare.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/_declare.py"),
    ),
    (
        "_types.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/_types.py"),
    ),
    (
        "host.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/host.py"),
    ),
    (
        "display.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/display.py"),
    ),
    (
        "storage.py",
        include_str!("../../../../src/sdk/python/mvf_sdk/storage.py"),
    ),
];

/// Where the interpreter is inside an unpacked archive (`<root>/python/…`).
fn executable(root: &Path) -> PathBuf {
    if cfg!(windows) {
        root.join("python").join("python.exe")
    } else {
        root.join("python").join("bin").join("python3")
    }
}

fn cache() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("MVF_CACHE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|h| PathBuf::from(h).join(".mvf"))
        .ok_or_else(|| "no home directory; set MVF_CACHE_DIR".into())
}

fn run(command: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let out = command.output().map_err(|e| format!("{what}: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = text.lines().collect();
    Err(format!(
        "{what} failed ({}):\n{}",
        out.status,
        lines[lines.len().saturating_sub(15)..].join("\n")
    ))
}

/// The interpreter a bundled project carries.
pub fn carried(project: &Path) -> Option<PathBuf> {
    Some(executable(&project.join(".mvf"))).filter(|p| p.is_file())
}

/// The interpreter for `project`: the one it carries, `MVF_PYTHON`, or the pinned build in the
/// user's cache, downloaded and verified once.
pub fn interpreter(project: &Path) -> Result<OsString, String> {
    if let Some(python) = carried(project) {
        return Ok(python.into());
    }
    if let Some(python) = std::env::var_os("MVF_PYTHON") {
        return Ok(python);
    }
    let (target, sha256) = BUILD.ok_or(
        "no Python build is pinned for this platform; set MVF_PYTHON to a Python 3.11 or newer",
    )?;
    let home = cache()?.join("python").join(format!("{VERSION}-{target}"));
    if executable(&home).is_file() {
        return Ok(executable(&home).into());
    }
    let url = format!(
        "https://github.com/astral-sh/python-build-standalone/releases/download/{RELEASE}/cpython-{VERSION}+{RELEASE}-{target}-install_only_stripped.tar.gz"
    );
    let file = format!("cpython-{VERSION}+{RELEASE}-{target}-install_only_stripped.tar.gz");
    // An archive copied here by hand is taken instead of a download, after the same check.
    let placed = home.with_file_name(&file);
    let staging = home.with_extension(format!("part{}", std::process::id()));
    std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    let archive = staging.join("python.tar.gz");
    let result = (|| {
        if placed.is_file() {
            std::fs::copy(&placed, &archive).map_err(|e| format!("{}: {e}", placed.display()))?;
        } else {
            eprintln!("downloading Python {VERSION} once: {url}");
            run(
                Command::new("curl")
                    .args(["-fsSL", "--retry", "3", "-o"])
                    .arg(&archive)
                    .arg(&url),
                "curl",
            )
            .map_err(|e| {
                format!(
                    "{e}\nwithout a download: save {url} as {}, or set MVF_PYTHON to a Python 3.11 or newer",
                    placed.display()
                )
            })?;
        }
        let bytes = std::fs::read(&archive).map_err(|e| e.to_string())?;
        let found = Digest::of(&bytes).to_string();
        if found != format!("sha256:{sha256}") {
            return Err(format!(
                "{url}: digest is {found}, expected sha256:{sha256}"
            ));
        }
        run(
            Command::new("tar")
                .args(["-xzf", "python.tar.gz"])
                .current_dir(&staging),
            "tar",
        )?;
        std::fs::remove_file(&archive).map_err(|e| e.to_string())?;
        match std::fs::rename(&staging, &home) {
            Err(e) if !executable(&home).is_file() => Err(format!("{}: {e}", home.display())),
            _ => Ok(()),
        }
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result?;
    Ok(executable(&home).into())
}

/// Writes the SDK this `mvf` was built with into the project and returns its `PYTHONPATH` entry.
pub fn sdk(project: &Path) -> Result<PathBuf, String> {
    let root = project.join(".mvf").join("sdk");
    let package = root.join("mvf_sdk");
    std::fs::create_dir_all(&package).map_err(|e| format!("{}: {e}", package.display()))?;
    for (name, text) in SDK {
        let file = package.join(name);
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text) {
            std::fs::write(&file, text).map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok(root)
}

const READ_DEPENDENCIES: &str = "import json,sys,tomllib\nprint(json.dumps(tomllib.load(open(sys.argv[1],'rb')).get('project',{}).get('dependencies',[])))";

/// The dependencies of a node's `pyproject.toml`, without the SDK `mvf` brings itself.
fn dependencies(python: &OsString, node: &Path) -> Result<Vec<String>, String> {
    let file = node.join("pyproject.toml");
    if !file.is_file() {
        return Ok(Vec::new());
    }
    let out = run(
        Command::new(python)
            .args(["-c", READ_DEPENDENCIES])
            .arg(&file),
        &format!("reading {}", file.display()),
    )?;
    let all: Vec<String> = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
    Ok(all
        .into_iter()
        .filter(|d| !d.replace('_', "-").starts_with("mvf-sdk"))
        .collect())
}

/// Makes the `site-packages` of the node in `node`, at `env`, match its lock file, writing the lock
/// first when `pyproject.toml` changed. Returns the directory, if the node needs one.
pub fn prepare(python: &OsString, node: &Path, env: &Path) -> Result<Option<PathBuf>, String> {
    let site = env.join("site-packages");
    let lock_file = node.join("requirements.lock");
    // A bundle carries the installed packages and no way to reach an index.
    if env.join("sealed").is_file() {
        return Ok(site.is_dir().then_some(site));
    }
    let wanted = dependencies(python, node)?;
    if wanted.is_empty() {
        return Ok(None);
    }
    let header = format!(
        "# mvf lock of {}",
        serde_json::to_string(&wanted).map_err(|e| e.to_string())?
    );
    let lock = std::fs::read_to_string(&lock_file)
        .ok()
        .filter(|l| l.lines().next() == Some(header.as_str()));
    let marker = env.join("installed");
    let installed = |lock: &str| format!("{lock}# for {}\n", python.to_string_lossy());
    if let Some(lock) = &lock
        && std::fs::read_to_string(&marker).ok() == Some(installed(lock))
        && site.is_dir()
    {
        return Ok(Some(site));
    }
    let _ = std::fs::remove_file(&marker);
    if site.is_dir() {
        std::fs::remove_dir_all(&site).map_err(|e| format!("{}: {e}", site.display()))?;
    }
    std::fs::create_dir_all(&site).map_err(|e| format!("{}: {e}", site.display()))?;
    eprintln!("installing Python packages for {}", node.display());
    let mut install = Command::new(python);
    install
        .args(["-m", "pip", "install", "--disable-pip-version-check"])
        .args(["--no-input", "--target"])
        .arg(&site);
    match &lock {
        Some(_) => {
            install.arg("-r").arg(&lock_file);
        }
        None => {
            install.args(&wanted);
        }
    }
    run(&mut install, "pip install")?;
    let lock = match lock {
        Some(lock) => lock,
        None => {
            let frozen = run(
                Command::new(python)
                    .args([
                        "-m",
                        "pip",
                        "freeze",
                        "--disable-pip-version-check",
                        "--path",
                    ])
                    .arg(&site),
                "pip freeze",
            )?;
            let lock = format!(
                "{header}\n{}",
                String::from_utf8_lossy(&frozen).replace("\r\n", "\n")
            );
            std::fs::write(&lock_file, &lock)
                .map_err(|e| format!("{}: {e}", lock_file.display()))?;
            lock
        }
    };
    std::fs::write(&marker, installed(&lock)).map_err(|e| format!("{}: {e}", marker.display()))?;
    Ok(Some(site))
}
