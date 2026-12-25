//! What a command that takes long says on stderr while it runs: how far the upload is, and then the
//! steps of the PC that installs.

use std::io::{IsTerminal, Write};
use std::time::Instant;

use serde_json::Value;

/// One line that is rewritten on a terminal; elsewhere a new one, only when `mark` changes.
#[derive(Default)]
struct Live {
    mark: String,
    width: usize,
}

/// A program reading `MVF_PROGRESS` wants whole lines.
fn rewrites() -> bool {
    std::io::stderr().is_terminal() && std::env::var_os("MVF_PROGRESS").is_none()
}

impl Live {
    fn show(&mut self, mark: String, text: &str) {
        if rewrites() {
            eprint!("\r{text:<width$}", width = self.width);
            let _ = std::io::stderr().flush();
            self.width = text.len();
        } else if mark != self.mark {
            eprintln!("{text}");
        }
        self.mark = mark;
    }

    /// Leaves what was shown last on its own line.
    fn end(&mut self) {
        if self.width > 0 {
            eprintln!();
        }
        *self = Self::default();
    }
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

/// The upload of a bundle: percent, speed and time left.
pub struct Upload {
    started: Instant,
    from: u64,
    all: u64,
    live: Live,
}

fn upload_text(sent: u64, from: u64, all: u64, seconds: f64) -> String {
    let mut text = format!(
        "sending: {}% of {:.1} MB",
        (sent * 100).checked_div(all).unwrap_or(100),
        megabytes(all)
    );
    let moved = sent.saturating_sub(from);
    if moved > 0 && seconds > 0.0 {
        let speed = moved as f64 / seconds;
        text += &format!(", {:.1} MB/s", speed / 1e6);
        if sent < all {
            text += &format!(", about {:.0} s left", (all - sent) as f64 / speed);
        }
    }
    text
}

impl Upload {
    /// `from` of `all` bytes are there already.
    pub fn new(from: u64, all: u64) -> Self {
        let mut upload = Self {
            started: Instant::now(),
            from,
            all,
            live: Live::default(),
        };
        upload.sent(from);
        upload
    }

    /// With `MVF_PROGRESS` set, also says `upload SENT ALL` in bytes, for a program that shows a
    /// progress bar.
    pub fn sent(&mut self, sent: u64) {
        if std::env::var_os("MVF_PROGRESS").is_some() {
            eprintln!("upload {sent} {}", self.all);
        }
        let text = upload_text(
            sent,
            self.from,
            self.all,
            self.started.elapsed().as_secs_f64(),
        );
        let tenth = (sent * 10).checked_div(self.all).unwrap_or(10);
        self.live.show(tenth.to_string(), &text);
        if sent >= self.all {
            self.live.end();
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.live.end();
    }
}

/// How far the running step of a report is, where it has something to count.
pub fn percent(view: &Value) -> Option<u64> {
    let ratio = |done: &str, all: &str| {
        let (done, all) = (view[done].as_u64()?, view[all].as_u64()?);
        (done * 100).checked_div(all)
    };
    // The bytes of the bundle tell best, until it is read and left-out files are still copied.
    ratio("read", "bytes")
        .filter(|p| *p < 100)
        .or_else(|| ratio("done", "all"))
        .or_else(|| ratio("read", "bytes"))
}

fn step_text(view: &Value) -> Option<String> {
    let step = view["step"].as_str()?;
    let mut text = format!(
        "{} {}: {step}",
        view["action"].as_str().unwrap_or("install"),
        view["version"].as_str().unwrap_or("")
    )
    .replace(" :", ":");
    let ms = view["stepMs"].as_u64().unwrap_or(0);
    if let Some(percent) = percent(view) {
        text += &format!(" {percent}%");
        if let (Some(done), Some(all)) = (view["done"].as_u64(), view["all"].as_u64()) {
            text += &format!(" ({done}/{all} files)");
        }
        if percent > 0 && percent < 100 && ms >= 1000 {
            let left = ms as f64 * (100 - percent) as f64 / percent as f64;
            text += &format!(", about {:.0} s left", left / 1000.0);
        }
    } else {
        text += &format!(", {} s", ms / 1000);
        if let Some(before) = view["before"][step].as_u64() {
            text += &format!(" (last time {} s)", before / 1000);
        }
    }
    Some(text)
}

/// The steps of the operation a PC is doing, from the report `status` carries.
#[derive(Default)]
pub struct Steps {
    said: usize,
    live: Live,
}

impl Steps {
    pub fn show(&mut self, view: &Value) {
        let finished = view["steps"].as_array().map_or(&[][..], Vec::as_slice);
        for step in finished.iter().skip(self.said) {
            self.live.end();
            eprintln!(
                "  {}: {:.1} s",
                step["step"].as_str().unwrap_or("?"),
                step["ms"].as_u64().unwrap_or(0) as f64 / 1000.0
            );
        }
        self.said = finished.len();
        if let Some(text) = step_text(view) {
            let step = view["step"].as_str().unwrap_or_default();
            let tenth = percent(view).map_or(0, |p| p / 10);
            self.live.show(format!("{step}{tenth}"), &text);
        }
    }

    pub fn end(&mut self) {
        self.live.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn says_percent_speed_and_time_left() {
        assert_eq!(
            upload_text(50_000_000, 0, 200_000_000, 5.0),
            "sending: 25% of 200.0 MB, 10.0 MB/s, about 15 s left"
        );
        assert_eq!(upload_text(0, 0, 1_000_000, 0.0), "sending: 0% of 1.0 MB");
        let unpack = json!({"action": "install", "version": "2.0.0", "step": "unpack",
            "stepMs": 10_000, "done": 5, "all": 10, "read": 25, "bytes": 100});
        assert_eq!(
            step_text(&unpack).unwrap(),
            "install 2.0.0: unpack 25% (5/10 files), about 30 s left"
        );
        // The reduced bundle is read; what is left is copied from this PC.
        assert_eq!(
            percent(&json!({"done": 4, "all": 8, "read": 9, "bytes": 9})),
            Some(50)
        );
        let start = json!({"action": "rollback", "step": "start", "stepMs": 3000,
            "before": {"start": 12_000}});
        assert_eq!(
            step_text(&start).unwrap(),
            "rollback: start, 3 s (last time 12 s)"
        );
    }
}
