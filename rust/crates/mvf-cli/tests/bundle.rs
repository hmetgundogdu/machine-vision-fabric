//! `mvf bundle` and `mvf agent`: install, update, failed update and rollback of a native line.
//!
//! The nodes are builtins, so no Python is downloaded; `python_bundle` covers a Python project.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

fn mvf(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_mvf"))
        .args(args)
        .current_dir(dir)
        .env_remove("MVF_PYTHON")
        .env("MVF_DEPLOY_DIR", dir.join("lines"))
        .env("MVF_RUNTIME_DIR", dir.join("run"))
        // No agent answers to this name, so the command does the work itself.
        .env(
            "MVF_AGENT_NAME",
            format!("mvf-agent-none-{}", std::process::id()),
        )
        .env("MVF_AGENT_DIR", dir.join("agent"))
        .output()
        .expect("mvf");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let (ok, text) = mvf(dir, args);
    assert!(ok, "mvf {args:?}:\n{text}");
    text
}

struct StopOnDrop<'a>(&'a Path);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if !self.0.is_dir() {
            return;
        }
        for name in ["line", "first", "second"] {
            let _ = mvf(self.0, &["agent", "stop", name]);
        }
    }
}

fn project(root: &Path, version: &str, extra: &str) -> PathBuf {
    let dir = root.join(format!("src-{version}"));
    std::fs::create_dir_all(&dir).expect("dir");
    let wired = if extra.is_empty() {
        ""
    } else {
        "  - cam -> bad\n"
    };
    std::fs::write(
        dir.join("mvf.yaml"),
        format!(
            "name: line\nversion: {version}\nnodes:\n  cam: {{ builtin: synthetic-source, config: {{ frames: 1000000, intervalMs: 5 }} }}\n  sink: {{ builtin: record }}\n{extra}flow:\n  - cam -> sink\n{wired}"
        ),
    )
    .expect("yaml");
    // The same in every version, so an update can leave it out.
    std::fs::write(dir.join("model.bin"), vec![7u8; 200_000]).expect("model");
    dir
}

/// The installed copies of `model.bin`, one for each kept version.
fn models(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root.join("lines/line/versions"))
        .expect("versions")
        .flatten()
        .map(|e| e.path().join("model.bin"))
        .filter(|p| p.is_file())
        .collect()
}

#[test]
fn an_update_sends_only_what_changed_and_says_how_far_it_is() {
    let root = std::env::temp_dir().join(format!("mvf-delta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("dir");
    let _stop = StopOnDrop(&root);
    ok(&root, &["keygen", "keys"]);
    let key = root.join("keys/signer.pk8");
    let sign = ["--sign", key.to_str().expect("path")];
    let files: Vec<PathBuf> = ["1.0.0", "2.0.0", "3.0.0"]
        .iter()
        .map(|v| bundle(&root, v, "", &sign))
        .collect();
    let add = |file: &Path| {
        let file = file.to_str().expect("path");
        ok(
            &root,
            &["agent", "add", file, "--trust-signer", "keys/signer.pub"],
        )
    };

    let text = add(&files[0]);
    assert!(!text.contains("the PC has"), "{text}");
    for said in ["sending: 100%", "check: ", "unpack: ", "start: "] {
        assert!(text.contains(said), "{said}: {text}");
    }

    // The signature over the whole manifest holds for the smaller bundle.
    let text = add(&files[1]);
    assert!(text.contains("the PC has 1 of the files"), "{text}");
    assert!(text.contains("2.0.0 running"), "{text}");
    for model in models(&root) {
        assert_eq!(std::fs::read(model).expect("model"), vec![7u8; 200_000]);
    }

    // A file changed on the PC is not taken: the whole bundle is sent instead.
    for model in models(&root) {
        std::fs::write(model, b"changed").expect("change");
    }
    let text = add(&files[2]);
    assert!(text.contains("sending the whole bundle"), "{text}");
    assert!(text.contains("3.0.0 running"), "{text}");

    let text = ok(&root, &["agent", "rollback", "line"]);
    assert!(
        text.contains("rollback 2.0.0") || text.contains("stop: "),
        "{text}"
    );
    assert!(text.contains("2.0.0 running"), "{text}");
    ok(&root, &["agent", "stop", "line"]);
    let _ = std::fs::remove_dir_all(&root);
}

fn bundle(root: &Path, version: &str, extra: &str, sign: &[&str]) -> PathBuf {
    let dir = project(root, version, extra);
    let file = root.join(format!("line-{version}.mvf"));
    let mut args = vec!["bundle", "--out", file.to_str().expect("path")];
    args.extend(sign);
    ok(&dir, &args);
    file
}

#[test]
fn a_line_is_installed_updated_and_rolled_back() {
    let root = std::env::temp_dir().join(format!("mvf-bundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("dir");
    let _stop = StopOnDrop(&root);
    let one = bundle(&root, "1.0.0", "", &[]);
    let two = bundle(&root, "2.0.0", "", &[]);
    let one = one.to_str().expect("path");
    let two = two.to_str().expect("path");

    ok(&root, &["agent", "add", one]);
    assert!(ok(&root, &["agent", "status"]).contains("line: running; version 1.0.0"));
    ok(&root, &["agent", "add", two]);
    let status = ok(&root, &["agent", "status", "line"]);
    assert!(status.contains("version 2.0.0; previous 1.0.0"), "{status}");

    // A version whose node never starts: the one before it runs again.
    let broken = bundle(
        &root,
        "3.0.0",
        "  bad: { builtin: fault, config: { failStart: true } }\n",
        &[],
    );
    let (failed, text) = mvf(&root, &["agent", "add", broken.to_str().expect("path")]);
    assert!(!failed, "{text}");
    assert!(
        text.contains("rolled back: 2.0.0 is running again"),
        "{text}"
    );
    assert!(ok(&root, &["agent", "status"]).contains("running; version 2.0.0"));

    // A site config that does not fit fails before the running version stops.
    std::fs::write(
        root.join("site.yaml"),
        "nodes: { nobody: { config: { a: 1 } } }\n",
    )
    .expect("site");
    let (failed, text) = mvf(&root, &["agent", "add", one, "--site", "site.yaml"]);
    assert!(!failed && text.contains("preflight failed"), "{text}");
    assert!(ok(&root, &["agent", "status"]).contains("running; version 2.0.0"));

    let text = ok(&root, &["agent", "rollback", "line"]);
    assert!(text.contains("1.0.0 running"), "{text}");
    ok(&root, &["agent", "stop", "line"]);
    assert!(ok(&root, &["agent", "status"]).contains("stopped; version 1.0.0"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_changed_byte_and_an_untrusted_signer_are_refused() {
    let root = std::env::temp_dir().join(format!("mvf-signed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("dir");
    ok(&root, &["keygen", "keys"]);
    ok(&root, &["keygen", "other"]);
    let key = root.join("keys/signer.pk8");
    let file = bundle(&root, "1.0.0", "", &["--sign", key.to_str().expect("path")]);
    let path = file.to_str().expect("path");
    ok(
        &root,
        &[
            "bundle",
            "verify",
            path,
            "--trust-signer",
            "keys/signer.pub",
        ],
    );
    assert!(ok(&root, &["bundle", "inspect", path]).contains("line 1.0.0"));
    let (accepted, text) = mvf(
        &root,
        &["agent", "add", path, "--trust-signer", "other/signer.pub"],
    );
    assert!(!accepted && text.contains("not a trusted signer"), "{text}");

    // Change one byte of a file inside the archive and pack it again.
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&file).expect("open"))
        .read_to_end(&mut tar)
        .expect("gunzip");
    let at = tar
        .windows(10)
        .rposition(|w| w == b"name: line")
        .expect("the project file");
    tar[at + 6] = b'L';
    let changed = root.join("changed.mvf");
    let mut gz = flate2::write::GzEncoder::new(
        std::fs::File::create(&changed).expect("create"),
        flate2::Compression::default(),
    );
    gz.write_all(&tar).expect("gzip");
    gz.finish().expect("finish");
    let (accepted, text) = mvf(&root, &["agent", "add", changed.to_str().expect("path")]);
    assert!(
        !accepted && text.contains("does not match its digest"),
        "{text}"
    );

    // A copy cut short, as by an interrupted download, installs nothing.
    let bytes = std::fs::read(&file).expect("read");
    std::fs::write(&changed, &bytes[..bytes.len() / 2]).expect("cut");
    let (accepted, text) = mvf(&root, &["agent", "add", changed.to_str().expect("path")]);
    assert!(!accepted && text.contains("damaged"), "{text}");
    assert!(ok(&root, &["agent", "status"]).contains("no lines"));
    let _ = std::fs::remove_dir_all(&root);
}

/// Downloads the pinned Python and two versions of a package, so it runs where that is allowed:
/// set `MVF_BUNDLE_PYTHON_E2E=1` (CI does).
#[test]
fn python_bundles_with_different_packages_run_side_by_side() {
    if std::env::var_os("MVF_BUNDLE_PYTHON_E2E").is_none() {
        eprintln!("skipped: set MVF_BUNDLE_PYTHON_E2E=1");
        return;
    }
    let root = std::env::temp_dir().join(format!("mvf-pybundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("dir");
    for (name, six) in [("first", "1.16.0"), ("second", "1.17.0")] {
        ok(&root, &["new", name]);
        let inspect = root.join(name).join("nodes/inspect");
        std::fs::write(
            inspect.join("pyproject.toml"),
            format!("[project]\nname = \"inspect\"\nversion = \"1.0.0\"\ndependencies = [\"numpy\", \"six=={six}\"]\n"),
        )
        .expect("pyproject");
        let code = std::fs::read_to_string(inspect.join("main.py")).expect("main");
        std::fs::write(
            inspect.join("main.py"),
            format!("import six\nassert six.__version__ == \"{six}\"\n{code}"),
        )
        .expect("main");
        let file = root.join(format!("{name}.mvf"));
        ok(
            &root.join(name),
            &["bundle", "--out", file.to_str().expect("path")],
        );
        // The source goes away: the bundle carries everything.
        std::fs::remove_dir_all(root.join(name)).expect("remove");
        ok(&root, &["agent", "add", file.to_str().expect("path")]);
    }
    let status = ok(&root, &["agent", "status"]);
    assert_eq!(
        status.matches("running; version 1.0.0").count(),
        2,
        "{status}"
    );
    for name in ["first", "second"] {
        ok(&root, &["agent", "stop", name]);
    }
    let _ = std::fs::remove_dir_all(&root);
}
