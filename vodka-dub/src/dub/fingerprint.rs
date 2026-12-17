//! Recognizing a line by its English audio.
//!
//! The game's assets do not change, so a line's encoded packets are the
//! same bytes every time it plays. A line is known by the hashes of its
//! first sounding packets: silent packets are skipped, because nearly every
//! line starts with the same few packets of silence.

/// Peak below which a decoded packet counts as silence (about -66 dBFS).
pub const SILENCE: f32 = 1.0 / 2048.0;

const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a of one encoded packet.
pub fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(OFFSET, |h, &b| (h ^ u64::from(b)).wrapping_mul(PRIME))
}

/// One hash for a line's prints, used in its id.
pub fn combine(prints: &[u64]) -> u64 {
    prints
        .iter()
        .flat_map(|p| p.to_le_bytes())
        .fold(OFFSET, |h, b| (h ^ u64::from(b)).wrapping_mul(PRIME))
}

/// `a1b2...,c3d4...`: the manifest's form.
pub fn to_text(prints: &[u64]) -> String {
    prints.iter().map(|p| format!("{p:016x}")).collect::<Vec<_>>().join(",")
}

pub fn from_text(text: &str) -> Option<Vec<u64>> {
    let text = text.trim();
    if text.is_empty() || text == "-" {
        return Some(Vec::new());
    }
    text.split(',').map(|p| u64::from_str_radix(p.trim(), 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trip() {
        let prints = vec![hash(b"abc"), hash(b""), 7];
        assert_eq!(from_text(&to_text(&prints)), Some(prints));
        assert_eq!(from_text("-"), Some(Vec::new()));
        assert_eq!(from_text("zz"), None);
    }

    #[test]
    fn hashes_differ() {
        assert_ne!(hash(b"a"), hash(b"b"));
        assert_ne!(combine(&[1, 2]), combine(&[2, 1]));
    }
}
