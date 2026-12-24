//! How far an install, rollback or activation is, and how long each step took. Kept with the line
//! and read by `status`. Every time is measured on this PC.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::line::now_ms;

const FILE: &str = "installing.json";

/// The report of the operation that is running. Written by the holder of the line's lock only.
pub struct Report {
    file: PathBuf,
    doc: Value,
    written: Instant,
}

fn read(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()
}

/// How long each step took the last time it ran to its end, to set beside the running one.
fn times_before(last: Option<&Value>) -> Map<String, Value> {
    let Some(last) = last else {
        return Map::new();
    };
    let mut before = last["before"].as_object().cloned().unwrap_or_default();
    if last["error"].is_null() && !last["finishedMs"].is_null() {
        for step in last["steps"].as_array().into_iter().flatten() {
            if let Some(name) = step["step"].as_str() {
                before.insert(name.into(), step["ms"].clone());
            }
        }
    }
    before
}

impl Report {
    pub fn begin(dir: &Path, action: &str) -> Self {
        let before = times_before(read(dir).as_ref());
        let mut report = Self {
            file: dir.join(FILE),
            doc: json!({"action": action, "startedMs": now_ms(), "steps": [], "before": before}),
            written: Instant::now(),
        };
        report.write();
        report
    }

    pub fn version(&mut self, version: &str) {
        self.doc["version"] = json!(version);
        self.write();
    }

    fn close_step(&mut self) {
        let Some(name) = self.doc["step"].as_str().map(str::to_string) else {
            return;
        };
        let ms = now_ms().saturating_sub(self.doc["stepStartedMs"].as_u64().unwrap_or_else(now_ms));
        if let Some(steps) = self.doc["steps"].as_array_mut() {
            steps.push(json!({"step": name, "ms": ms}));
        }
        if let Some(doc) = self.doc.as_object_mut() {
            for key in ["step", "stepStartedMs", "done", "all", "read", "bytes"] {
                doc.remove(key);
            }
        }
    }

    /// Ends the step before and begins `name`.
    pub fn step(&mut self, name: &str) {
        self.close_step();
        self.doc["step"] = json!(name);
        self.doc["stepStartedMs"] = json!(now_ms());
        self.write();
    }

    /// Files and bytes of the bundle that are done in this step; written once a second.
    pub fn advance(&mut self, done: usize, all: usize, read: u64, bytes: u64) {
        // A download has bytes and no files.
        if all > 0 {
            self.doc["done"] = json!(done);
            self.doc["all"] = json!(all);
        }
        self.doc["read"] = json!(read);
        self.doc["bytes"] = json!(bytes);
        if self.written.elapsed() >= Duration::from_secs(1) {
            self.write();
        }
    }

    pub fn finish(mut self, error: Option<&str>) {
        if let Some(error) = error {
            self.doc["failedStep"] = self.doc["step"].clone();
            self.doc["error"] = json!(error.lines().next().unwrap_or_default());
        }
        self.close_step();
        self.doc["finishedMs"] = json!(now_ms());
        self.write();
    }

    fn write(&mut self) {
        self.written = Instant::now();
        let partial = self.file.with_extension("json.part");
        // Progress is not worth failing an install for.
        if std::fs::write(&partial, self.doc.to_string()).is_ok() {
            let _ = std::fs::rename(&partial, &self.file);
        }
    }
}

/// Whether somebody holds the line's lock, which every operation does while it runs.
fn locked(dir: &Path) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("lock"))
        .is_ok_and(|file| file.try_lock().is_err())
}

/// The last report, with how long it has been running: what `status --json` carries.
pub fn view(dir: &Path) -> Option<Value> {
    let mut doc = read(dir)?;
    let now = now_ms();
    let started = doc["startedMs"].as_u64()?;
    let finished = doc["finishedMs"].as_u64();
    let running = finished.is_none() && locked(dir);
    doc["running"] = json!(running);
    doc["ageMs"] = json!(now.saturating_sub(started));
    doc["elapsedMs"] = json!(finished.unwrap_or(now).saturating_sub(started));
    if running && let Some(since) = doc["stepStartedMs"].as_u64() {
        doc["stepMs"] = json!(now.saturating_sub(since));
    }
    // The agent ended in the middle: nothing is being done any more.
    if finished.is_none() && !running {
        doc["error"] = json!("the agent ended before this finished");
        doc["failedStep"] = doc["step"].clone();
    }
    Some(doc)
}

/// One line for `status`: an operation that runs, or one that failed.
pub fn summary(view: &Value) -> Option<String> {
    let action = view["action"].as_str()?;
    let version = view["version"].as_str().unwrap_or("?");
    if let Some(error) = view["error"].as_str() {
        return Some(format!("{action} of {version} failed: {error}"));
    }
    if view["running"] != true {
        return None;
    }
    let mut text = format!(
        "{action} of {version}: {}",
        view["step"].as_str().unwrap_or("starting")
    );
    if let (Some(done), Some(all)) = (view["done"].as_u64(), view["all"].as_u64()) {
        text += &format!(" {done}/{all} files");
    }
    Some(text + &format!(", {} s", view["elapsedMs"].as_u64()? / 1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_says_how_long_the_steps_took_and_keeps_them_for_the_next() {
        let dir = std::env::temp_dir().join(format!("mvf-report-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = std::fs::File::create(dir.join("lock")).unwrap();
        lock.lock().unwrap();

        let mut report = Report::begin(&dir, "install");
        report.version("2.0.0");
        report.step("unpack");
        report.advance(1, 2, 10, 20);
        report.step("start");
        let running = view(&dir).unwrap();
        assert_eq!(running["running"], true);
        assert_eq!(running["steps"][0]["step"], "unpack");
        assert!(running["done"].is_null(), "counts belong to their step");
        assert!(
            summary(&running)
                .unwrap()
                .starts_with("install of 2.0.0: start")
        );
        report.finish(None);
        assert_eq!(summary(&view(&dir).unwrap()), None);

        let mut report = Report::begin(&dir, "rollback");
        assert!(view(&dir).unwrap()["before"]["start"].is_u64());
        report.step("start");
        report.finish(Some("not ready\nmore"));
        assert_eq!(view(&dir).unwrap()["failedStep"], "start");

        let _unfinished = Report::begin(&dir, "install");
        assert!(
            view(&dir).unwrap()["before"]["unpack"].is_u64(),
            "a failure keeps the times of the last success"
        );
        lock.unlock().unwrap();
        assert!(view(&dir).unwrap()["error"].is_string());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
