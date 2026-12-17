//! The game's executable on disk: its image size and where each imported
//! function's address is stored (import and delay-import tables).
//!
//! VODKA maps a copy of the executable without its import directory and
//! binds the imports itself, but the address slots stay where the original
//! file puts them, so their offsets are read from the original.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub dll: String,
    pub name: String,
    /// Offset of the address slot in the mapped image.
    pub slot_rva: u32,
}

#[derive(Debug)]
pub struct Image {
    pub size_of_image: u32,
    pub imports: Vec<Import>,
}

impl Image {
    /// The slot of `dll!name`, names compared without case.
    pub fn slot(&self, dll: &str, name: &str) -> Option<u32> {
        self.imports
            .iter()
            .find(|i| i.dll.eq_ignore_ascii_case(dll) && i.name == name)
            .map(|i| i.slot_rva)
    }
}

struct Section {
    va: u32,
    size: u32,
    raw: u32,
    raw_size: u32,
}

struct File<'a> {
    bytes: &'a [u8],
    sections: Vec<Section>,
    image_base: u64,
}

impl File<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes.get(at..at + 2)?.try_into().ok()?))
    }

    fn u32(&self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes.get(at..at + 4)?.try_into().ok()?))
    }

    fn u64(&self, at: usize) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes.get(at..at + 8)?.try_into().ok()?))
    }

    fn offset(&self, rva: u32) -> Option<usize> {
        let s = self.sections.iter().find(|s| rva >= s.va && rva < s.va + s.size.max(s.raw_size))?;
        let within = rva - s.va;
        (within < s.raw_size).then(|| (s.raw + within) as usize)
    }

    fn c_str(&self, rva: u32) -> Option<String> {
        let at = self.offset(rva)?;
        let tail = self.bytes.get(at..)?;
        let end = tail.iter().position(|&b| b == 0)?;
        Some(String::from_utf8_lossy(&tail[..end]).into_owned())
    }

    /// The names behind a name table, each with its slot in the address table.
    fn thunks(&self, dll: &str, names: u32, slots: u32, out: &mut Vec<Import>) -> Option<()> {
        for i in 0u32..65_536 {
            let entry = self.u64(self.offset(names + i * 8)?)?;
            if entry == 0 {
                break;
            }
            if entry & (1 << 63) != 0 {
                continue; // By ordinal: no name to match.
            }
            let name = self.c_str(entry as u32 + 2)?;
            out.push(Import { dll: dll.to_string(), name, slot_rva: slots + i * 8 });
        }
        Some(())
    }
}

pub fn parse(bytes: &[u8]) -> Result<Image, String> {
    let bad = |what: &str| format!("not a PE32+ image: {what}");
    if bytes.get(0..2) != Some(b"MZ") {
        return Err(bad("no MZ"));
    }
    let mut file = File { bytes, sections: Vec::new(), image_base: 0 };
    let pe = file.u32(0x3C).ok_or_else(|| bad("short"))? as usize;
    if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err(bad("no PE signature"));
    }
    let sections = file.u16(pe + 6).ok_or_else(|| bad("short"))? as usize;
    let optional_size = file.u16(pe + 20).ok_or_else(|| bad("short"))? as usize;
    let opt = pe + 24;
    if file.u16(opt) != Some(0x20B) {
        return Err(bad("not 64-bit"));
    }
    file.image_base = file.u64(opt + 24).ok_or_else(|| bad("short"))?;
    let size_of_image = file.u32(opt + 56).ok_or_else(|| bad("short"))?;
    let dirs = file.u32(opt + 108).unwrap_or(0) as usize;
    let dir = |i: usize| -> (u32, u32) {
        if i >= dirs {
            return (0, 0);
        }
        (file.u32(opt + 112 + i * 8).unwrap_or(0), file.u32(opt + 116 + i * 8).unwrap_or(0))
    };
    let (import_rva, _) = dir(1);
    let (delay_rva, _) = dir(13);
    let table = opt + optional_size;
    for i in 0..sections {
        let at = table + i * 40;
        file.sections.push(Section {
            size: file.u32(at + 8).ok_or_else(|| bad("short section table"))?,
            va: file.u32(at + 12).ok_or_else(|| bad("short section table"))?,
            raw_size: file.u32(at + 16).ok_or_else(|| bad("short section table"))?,
            raw: file.u32(at + 20).ok_or_else(|| bad("short section table"))?,
        });
    }
    let mut imports = Vec::new();
    if import_rva != 0 {
        for i in 0u32..4096 {
            let Some(at) = file.offset(import_rva + i * 20) else { break };
            let (names, name, slots) = (file.u32(at).unwrap_or(0), file.u32(at + 12).unwrap_or(0), file.u32(at + 16).unwrap_or(0));
            if name == 0 && slots == 0 {
                break;
            }
            let Some(dll) = file.c_str(name) else { continue };
            let _ = file.thunks(&dll, if names != 0 { names } else { slots }, slots, &mut imports);
        }
    }
    if delay_rva != 0 {
        for i in 0u32..4096 {
            let Some(at) = file.offset(delay_rva + i * 32) else { break };
            let attributes = file.u32(at).unwrap_or(0);
            let fields = [4, 12, 16].map(|f| file.u32(at + f).unwrap_or(0));
            if fields.iter().all(|&f| f == 0) {
                break;
            }
            // Old-style descriptors hold addresses, not offsets.
            let rva = |v: u32| if attributes & 1 != 0 { v } else { (u64::from(v)).wrapping_sub(file.image_base) as u32 };
            let [name, slots, names] = fields.map(rva);
            let Some(dll) = file.c_str(name) else { continue };
            let _ = file.thunks(&dll, names, slots, &mut imports);
        }
    }
    Ok(Image { size_of_image, imports })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_executable() {
        let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let image = parse(&bytes).unwrap();
        assert!(image.size_of_image > 0x1000);
        assert!(image.slot("KERNEL32.dll", "GetLastError").is_some(), "{:?}", &image.imports[..image.imports.len().min(8)]);
    }

    #[test]
    fn rejects_other_files() {
        assert!(parse(b"not a pe").is_err());
    }
}
