//! `mvf new`, `mvf check` and `mvf run` on a project, and the message for each common mistake.

use std::path::{Path, PathBuf};
use std::process::Command;

fn mvf(dir: &Path, args: &[&str]) -> (bool, String) {
    let python = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(env!("CARGO_BIN_EXE_mvf"))
        .args(args)
        .current_dir(dir)
        // The machine's Python instead of a download; `pyenv` covers the pinned one.
        .env(
            "MVF_PYTHON",
            std::env::var_os("MVF_PYTHON").unwrap_or_else(|| python.into()),
        )
        .env("MVF_RUNTIME_DIR", dir.join("runtime"))
        .output()
        .expect("mvf");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mvf-project-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// Needs the package index: the template's `inspect` node depends on numpy.
#[test]
fn a_new_project_checks_and_runs() {
    let root = temp("new");
    let (ok, text) = mvf(&root, &["new", "knob-line"]);
    assert!(ok, "{text}");
    let project = root.join("knob-line");
    let yaml = std::fs::read_to_string(project.join("mvf.yaml")).expect("yaml");
    assert!(yaml.lines().count() <= 15, "{yaml}");
    let (ok, text) = mvf(&project, &["check"]);
    assert!(ok, "{text}");
    assert!(text.contains("3 nodes, 2 data edges"), "{text}");
    let (ok, text) = mvf(&project, &["run", "--max-cycles", "4"]);
    assert!(ok, "{text}");
    assert!(
        text.contains("OK (score") && text.contains("REJECT (score"),
        "{text}"
    );
    let lock = std::fs::read_to_string(project.join("nodes/inspect/requirements.lock"));
    assert!(lock.expect("lock").contains("numpy=="));
    let (ok, _) = mvf(&root, &["new", "knob-line"]);
    assert!(!ok, "a second `new` does not overwrite");
    let _ = std::fs::remove_dir_all(root);
}

const CAMERA: &str = "from mvf_sdk import node, Image\n\n@node\ndef camera(width: int = 4):\n    while True:\n        yield Image(bytes(width), width=width, height=1)\n";
const INSPECT: &str = "from mvf_sdk import node, Image, Result\n\n@node\ndef inspect(image: Image, threshold: float = 0.8) -> Result:\n    return Result(ok=True)\n";
const JOIN: &str = "from mvf_sdk import node, Result\n\n@node\ndef join(left: Result, right: Result) -> None:\n    pass\n";

#[test]
fn every_common_mistake_names_the_file_the_line_and_the_way_out() {
    let dir = temp("errors");
    write(&dir, "nodes/camera/main.py", CAMERA);
    write(&dir, "nodes/inspect/main.py", INSPECT);
    write(&dir, "nodes/join/main.py", JOIN);
    let check = |body: &str| {
        write(
            &dir,
            "mvf.yaml",
            &format!("name: line\nversion: 1.0.0\n{body}"),
        );
        let (ok, text) = mvf(&dir, &["check"]);
        assert!(!ok, "{text}");
        text
    };
    let nodes = "nodes:\n  camera: { path: nodes/camera }\n  inspect: { path: nodes/inspect }\n  join: { path: nodes/join }\n";

    // Ambiguous: a Result fits both inputs of `join`.
    let text = check(&format!(
        "{nodes}flow:\n  - camera -> inspect\n  - inspect -> join\n"
    ));
    assert!(
        text.contains("mvf.yaml:9:") && text.contains("ambiguous"),
        "{text}"
    );
    assert!(text.contains("inspect.result -> join.left"), "{text}");
    assert!(text.contains("inspect.result -> join.right"), "{text}");

    // Wrong type: an image into a Result input.
    let text = check(&format!("{nodes}flow:\n  - camera -> join\n"));
    assert!(
        text.contains("mvf.yaml:8:") && text.contains("image (frame)"),
        "{text}"
    );
    assert!(text.contains("left (json)"), "{text}");

    // Bad config value.
    let text = check(
        "nodes:\n  camera: { path: nodes/camera }\n  inspect:\n    path: nodes/inspect\n    config: { threshold: high }\nflow:\n  - camera -> inspect\n",
    );
    assert!(text.contains("mvf.yaml:7:"), "{text}");
    assert!(text.contains("`threshold` must be a number"), "{text}");

    // Missing file.
    let text = check("nodes:\n  plc: { path: nodes/camera, run: plc.exe }\nflow: []\n");
    assert!(text.contains("mvf.yaml:4:"), "{text}");
    assert!(text.contains("no file `nodes/camera/plc.exe`"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
}
