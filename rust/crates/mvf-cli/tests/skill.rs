//! The skill's example is a real project: it is written out as it stands and checked, so it cannot
//! go stale. The error codes it documents are the ones `check --json` prints.

use std::path::{Path, PathBuf};
use std::process::Command;

fn mvf(dir: &Path, args: &[&str]) -> (bool, serde_json::Value) {
    let python = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(env!("CARGO_BIN_EXE_mvf"))
        .args(args)
        .current_dir(dir)
        .env(
            "MVF_PYTHON",
            std::env::var_os("MVF_PYTHON").unwrap_or_else(|| python.into()),
        )
        .output()
        .expect("mvf");
    let text = String::from_utf8_lossy(&out.stdout);
    (
        out.status.success(),
        serde_json::from_str(text.lines().last().unwrap_or_default()).unwrap_or_default(),
    )
}

fn write_example(dir: &Path) {
    let skill = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../skills/mvf/SKILL.md");
    let text = std::fs::read_to_string(skill)
        .expect("SKILL.md")
        .replace("\r\n", "\n");
    let mut files = 0;
    for block in text.split("\n```").skip(1).step_by(2) {
        let Some((_, body)) = block.split_once('\n') else {
            continue;
        };
        let Some((first, rest)) = body.split_once('\n') else {
            continue;
        };
        let Some(name) = first.strip_prefix("# ") else {
            continue;
        };
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, format!("{rest}\n")).expect("write");
        files += 1;
    }
    assert_eq!(files, 4, "the skill's three nodes and mvf.yaml");
}

#[test]
fn the_skills_example_checks_and_mistakes_have_codes() {
    let dir = std::env::temp_dir().join(format!("mvf-skill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    write_example(&dir);
    let (ok, report) = mvf(&dir, &["check", "--json"]);
    assert!(ok, "{report}");
    assert_eq!(report["ok"], true);

    let yaml = std::fs::read_to_string(dir.join("mvf.yaml")).expect("yaml");
    std::fs::write(
        dir.join("mvf.yaml"),
        yaml.replace("threshold: 0.5", "threshold: high"),
    )
    .expect("write");
    let (ok, report) = mvf(&dir, &["check", "--json"]);
    assert!(!ok);
    assert_eq!(report["errors"][0]["code"], "config.type", "{report}");
    assert!(report["errors"][0]["line"].as_u64().is_some_and(|l| l > 1));
    let _ = std::fs::remove_dir_all(dir);
}
