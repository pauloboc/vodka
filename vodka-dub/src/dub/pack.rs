//! Phase 2: the Portuguese pack, the manifest's rows that have a
//! `ptbr/<id>.wav`, indexed by their first print and by their line names.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::correlate::Names;
use super::manifest;

pub struct Entry {
    pub id: String,
    pub rate: u32,
    pub channels: usize,
    pub frames: u64,
    pub context: String,
    pub other: String,
    pub prints: Vec<u64>,
    pub path: PathBuf,
}

impl Entry {
    pub fn named(&self, names: &Names) -> bool {
        self.context == names.0 && self.other == names.1
    }

    /// Whether this line's print number `at` is `hash`; a line with fewer
    /// prints than that does not rule itself out.
    pub fn print_fits(&self, at: usize, hash: u64) -> bool {
        self.prints.get(at).is_none_or(|&p| p == hash)
    }
}

pub struct Pack {
    entries: Vec<Entry>,
    by_first: HashMap<u64, Vec<u32>>,
    by_names: HashMap<(String, String), Vec<u32>>,
}

pub const FOLDER: &str = "ptbr";

impl Pack {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let rows = manifest::read(dir);
        if rows.is_empty() {
            return Err(format!("no rows in {}", dir.join(manifest::FILE).display()));
        }
        let folder = dir.join(FOLDER);
        let files: HashSet<String> = std::fs::read_dir(&folder)
            .map_err(|e| format!("{}: {e}", folder.display()))?
            .filter_map(|f| f.ok())
            .filter_map(|f| {
                let path = f.path();
                let wav = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav"));
                wav.then(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())).flatten()
            })
            .collect();
        let entries: Vec<Entry> = rows
            .into_iter()
            .filter(|r| files.contains(&r.id) && !r.prints.is_empty())
            .map(|r| Entry {
                path: folder.join(format!("{}.wav", r.id)),
                id: r.id,
                rate: r.rate,
                channels: r.channels,
                frames: r.frames,
                context: r.context,
                other: r.other,
                prints: r.prints,
            })
            .collect();
        if entries.is_empty() {
            return Err(format!("none of the manifest's lines has a file in {}", folder.display()));
        }
        Ok(Self::new(entries))
    }

    pub fn new(entries: Vec<Entry>) -> Self {
        let mut by_first: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut by_names: HashMap<(String, String), Vec<u32>> = HashMap::new();
        for (i, e) in entries.iter().enumerate() {
            if let Some(&first) = e.prints.first() {
                by_first.entry(first).or_default().push(i as u32);
            }
            if e.context != "-" || e.other != "-" {
                by_names.entry((e.context.clone(), e.other.clone())).or_default().push(i as u32);
            }
        }
        Self { entries, by_first, by_names }
    }

    pub fn lines(&self) -> usize {
        self.entries.len()
    }

    pub fn entry(&self, index: u32) -> &Entry {
        &self.entries[index as usize]
    }

    /// Lines whose first sounding packet hashes to `hash`.
    pub fn first(&self, hash: u64) -> &[u32] {
        self.by_first.get(&hash).map_or(&[], Vec::as_slice)
    }

    /// Lines with these names (every variation of a line shares them).
    pub fn named(&self, names: &Names) -> &[u32] {
        self.by_names.get(&(names.0.clone(), names.1.clone())).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
pub(crate) fn test_entry(id: &str, prints: &[u64], frames: u64) -> Entry {
    Entry {
        id: id.into(),
        rate: 48_000,
        channels: 1,
        frames,
        context: "C".into(),
        other: id.into(),
        prints: prints.to_vec(),
        path: PathBuf::from(format!("{id}.wav")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn indexes() {
        let pack = Pack::new(vec![test_entry("a", &[1, 2], 10), test_entry("b", &[1, 3], 10), test_entry("c", &[9], 10)]);
        assert_eq!(pack.first(1), &[0, 1]);
        assert_eq!(pack.first(5), &[] as &[u32]);
        let names: Names = Arc::new(("C".into(), "b".into()));
        assert_eq!(pack.named(&names), &[1]);
        assert!(pack.entry(0).print_fits(1, 2));
        assert!(!pack.entry(1).print_fits(1, 2));
        assert!(pack.entry(2).print_fits(5, 2));
    }
}
