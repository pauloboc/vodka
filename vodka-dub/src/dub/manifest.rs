//! `manifest.tsv`: one row per spoken line the dump saved, which the
//! translation system reads and the pack loads.
//!
//! ```text
//! id  codec  rate  channels  frames  context  other  prints
//! ```
//!
//! `frames` is the English line's length at `rate`; the Portuguese file
//! `ptbr/<id>.wav` is fitted to it. `context` and `other` are the two names
//! of the game's speech line (`-` when the voice had none). `prints` are the
//! hashes of its first sounding packets ([`super::fingerprint`]). Rows are
//! only appended: when an id appears more than once, its longest row wins
//! (a line cut short by the game is saved again when heard whole).

use std::io::Write as _;
use std::path::Path;

use super::fingerprint;

pub const FILE: &str = "manifest.tsv";
pub const HEADER: &str = "id\tcodec\trate\tchannels\tframes\tcontext\tother\tprints";

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub codec: String,
    pub rate: u32,
    pub channels: usize,
    pub frames: u64,
    pub context: String,
    pub other: String,
    pub prints: Vec<u64>,
}

impl Entry {
    pub fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            clean(&self.id),
            clean(&self.codec),
            self.rate,
            self.channels,
            self.frames,
            clean(&self.context),
            clean(&self.other),
            fingerprint::to_text(&self.prints),
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 8 {
            return None;
        }
        Some(Self {
            id: f[0].trim().to_string(),
            codec: f[1].trim().to_string(),
            rate: f[2].trim().parse::<u32>().ok().filter(|&r| r > 0)?,
            channels: f[3].trim().parse::<usize>().ok().filter(|&c| c > 0 && c <= 8)?,
            frames: f[4].trim().parse::<u64>().ok()?,
            context: f[5].trim().to_string(),
            other: f[6].trim().to_string(),
            prints: fingerprint::from_text(f[7])?,
        })
        .filter(|e| !e.id.is_empty())
    }
}

/// A field without the separators; `-` for empty.
pub fn clean(text: &str) -> String {
    let text: String = text.chars().map(|c| if c == '\t' || c.is_control() { ' ' } else { c }).collect();
    let text = text.trim();
    if text.is_empty() { "-".into() } else { text.into() }
}

/// The rows, longest per id, in first-seen order.
pub fn parse(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut at = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') || line == HEADER {
            continue;
        }
        let Some(entry) = Entry::parse(line) else {
            tracing::warn!(line, "dubbing: manifest row not understood, skipped");
            continue;
        };
        match at.get(&entry.id) {
            Some(&i) => {
                let old: &mut Entry = &mut out[i];
                if entry.frames > old.frames {
                    *old = entry;
                }
            }
            None => {
                at.insert(entry.id.clone(), out.len());
                out.push(entry);
            }
        }
    }
    out
}

/// The folder's manifest; empty when there is none.
pub fn read(dir: &Path) -> Vec<Entry> {
    match std::fs::read_to_string(dir.join(FILE)) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            tracing::warn!("dubbing: {}: {e}", dir.join(FILE).display());
            Vec::new()
        }
    }
}

pub fn append(dir: &Path, entry: &Entry) -> std::io::Result<()> {
    let path = dir.join(FILE);
    let new = !path.exists();
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    if new {
        writeln!(file, "{HEADER}")?;
    }
    writeln!(file, "{}", entry.line())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, frames: u64) -> Entry {
        Entry {
            id: id.into(),
            codec: "opus".into(),
            rate: 48_000,
            channels: 1,
            frames,
            context: "CONV\tA".into(),
            other: String::new(),
            prints: vec![1, 0xabc],
        }
    }

    #[test]
    fn round_trip_and_longest_wins() {
        let text = format!("{HEADER}\n{}\n{}\n{}\n", entry("a", 10).line(), entry("b", 5).line(), entry("a", 20).line());
        let rows = parse(&text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "a");
        assert_eq!(rows[0].frames, 20);
        assert_eq!(rows[0].context, "CONV A");
        assert_eq!(rows[0].other, "-");
        assert_eq!(rows[0].prints, vec![1, 0xabc]);
        assert_eq!(rows[1].frames, 5);
    }

    #[test]
    fn bad_rows_are_skipped() {
        assert!(parse("x\t1\n# comment\n").is_empty());
    }
}
