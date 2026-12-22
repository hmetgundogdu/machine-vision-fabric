//! `mvf new`: a project that already runs, with a simulated camera.

use std::path::Path;

const PROJECT: &str = include_str!("template/mvf.yaml");
const PYPROJECT: &str = include_str!("template/pyproject.toml");
const IGNORE: &str = include_str!("template/gitignore");
const NODES: [(&str, &str, &str); 3] = [
    ("camera", include_str!("template/camera.py"), ""),
    ("inspect", include_str!("template/inspect.py"), "\"numpy\""),
    ("plc", include_str!("template/plc.py"), ""),
];

/// Creates the project `dir`; its directory name is the project's name.
pub fn create(dir: &Path) -> Result<(), String> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| mvf_contract::validate::is_valid_id(n))
        .ok_or_else(|| {
            format!(
                "`{}`: name a project with lower-case letters, digits and `-`, starting with a letter",
                dir.display()
            )
        })?;
    if dir.exists() && std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "{} exists and is not empty; choose another name",
            dir.display()
        ));
    }
    let write = |path: &Path, text: &str| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    write(&dir.join("mvf.yaml"), &PROJECT.replace("NAME", name))?;
    write(&dir.join(".gitignore"), IGNORE)?;
    for (node, code, dependencies) in NODES {
        let home = dir.join("nodes").join(node);
        write(&home.join("main.py"), code)?;
        write(
            &home.join("pyproject.toml"),
            &PYPROJECT
                .replace("NODE", node)
                .replace("DEPENDENCIES", dependencies),
        )?;
    }
    Ok(())
}
