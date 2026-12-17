//! Phase 0: a JSON-lines log of speech lines and decoder voices, written by
//! a thread of its own so the audio threads never wait on the disk.
//!
//! `<dir>/trace/trace-<unix seconds>.jsonl`, one object per line:
//!
//! | `ev` | when | fields |
//! |------|------|--------|
//! | `line` | the game plays a speech line | `context`, `other` |
//! | `start` | a voice (re)starts | `codec`, `owner`, `index` |
//! | `first` | its first decoded packet | `rate`, `channels`, `bytes`, `frames` |
//! | `onset` | its first sounding packet | `ms` since start |
//! | `match` | a voice and a line were paired | `context`, `other`, `delay_ms`, `order` |
//! | `end` | a voice stops or restarts | `packets`, `frames`, `ms`, `peak`, `prints`, `outcome` |
//!
//! `scripts/dub/dubtool.py trace` summarizes it.

use std::fmt::{Display, Write as _};
use std::io::Write as _;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static TX: OnceLock<Sender<String>> = OnceLock::new();
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Opens the log and starts its writer.
pub fn start(dir: &Path) {
    let folder = dir.join("trace");
    if let Err(e) = std::fs::create_dir_all(&folder) {
        tracing::warn!("dubbing: trace folder {}: {e}", folder.display());
        return;
    }
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let path = folder.join(format!("trace-{unix}.jsonl"));
    let file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("dubbing: trace log {}: {e}", path.display());
            return;
        }
    };
    EPOCH.get_or_init(Instant::now);
    let (tx, rx) = channel::<String>();
    if TX.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("larp dub trace".into()).spawn(move || {
        let mut out = std::io::BufWriter::new(file);
        while let Ok(line) = rx.recv() {
            let _ = writeln!(out, "{line}");
            while let Ok(more) = rx.try_recv() {
                let _ = writeln!(out, "{more}");
            }
            let _ = out.flush();
        }
    });
    match spawned {
        Ok(_) => tracing::info!("dubbing: trace log {}", path.display()),
        Err(e) => tracing::warn!("dubbing: trace writer not started: {e}"),
    }
}

pub fn enabled() -> bool {
    TX.get().is_some()
}

/// One log line, built field by field.
pub struct Event {
    text: String,
}

impl Event {
    pub fn new(kind: &str) -> Self {
        let t = EPOCH.get().map_or(0, |e| e.elapsed().as_micros() as u64);
        let mut text = String::with_capacity(192);
        let _ = write!(text, "{{\"t_us\":{t},\"ev\":");
        push_str(&mut text, kind);
        Self { text }
    }

    pub fn num(mut self, key: &str, value: impl Display) -> Self {
        self.key(key);
        let _ = write!(self.text, "{value}");
        self
    }

    pub fn float(mut self, key: &str, value: f64) -> Self {
        self.key(key);
        if value.is_finite() {
            let _ = write!(self.text, "{value:.6}");
        } else {
            self.text.push_str("null");
        }
        self
    }

    pub fn str(mut self, key: &str, value: &str) -> Self {
        self.key(key);
        push_str(&mut self.text, value);
        self
    }

    pub fn send(mut self) {
        self.text.push('}');
        if let Some(tx) = TX.get() {
            let _ = tx.send(self.text);
        }
    }

    fn key(&mut self, key: &str) {
        self.text.push(',');
        push_str(&mut self.text, key);
        self.text.push(':');
    }
}

/// A JSON string literal.
fn push_str(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        let mut s = String::new();
        push_str(&mut s, "a\"b\\c\n\u{1}");
        assert_eq!(s, "\"a\\\"b\\\\c\\n\\u0001\"");
    }

    #[test]
    fn builds_an_object() {
        let e = Event::new("start").str("codec", "opus").num("index", 3).float("peak", 0.5);
        let mut text = e.text;
        text.push('}');
        assert!(text.starts_with("{\"t_us\":"));
        assert!(text.ends_with(",\"codec\":\"opus\",\"index\":3,\"peak\":0.500000}"));
    }
}
