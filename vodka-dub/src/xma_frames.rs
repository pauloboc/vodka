//! Where XMA frames start in an input buffer, to know how many samples lie
//! between two read positions.
//!
//! A buffer is a run of 2048-byte packets. A packet starts with a 32-bit
//! header (MSB first): the frames that begin in it (6 bits), the bits that
//! finish the previous frame before the first new one (15), metadata (3) and
//! how many packets of other streams follow it (8). A frame starts with its
//! length in bits (15, the length field included), may run on into the next
//! packets of its stream, and decodes to 512 samples per channel.

const PACKET_BYTES: usize = 2048;
const PACKET_BITS: u32 = PACKET_BYTES as u32 * 8;
const HEADER_BITS: u32 = 32;
const LENGTH_BITS: u32 = 15;
/// More frames than any buffer the game gives one context.
const MAX_FRAMES: u32 = 1 << 16;

pub const FRAME_SAMPLES: u64 = 512;

struct Header {
    frames: u32,
    first: u32,
    skip: u32,
}

fn header(buf: &[u8], packet: u32) -> Option<Header> {
    let at = packet as usize * PACKET_BYTES;
    let b = buf.get(at..at + 4)?;
    let h = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    Some(Header { frames: h >> 26, first: (h >> 11) & 0x7fff, skip: h & 0xff })
}

/// The bit `n` payload bits after `pos`, past packet headers and other
/// streams' packets.
fn forward(buf: &[u8], mut pos: u32, mut n: u32) -> Option<u32> {
    loop {
        let left = PACKET_BITS - pos % PACKET_BITS;
        if n < left {
            return Some(pos + n);
        }
        n -= left;
        let packet = pos / PACKET_BITS;
        pos = (packet + 1 + header(buf, packet)?.skip) * PACKET_BITS + HEADER_BITS;
    }
}

fn read(buf: &[u8], mut pos: u32, n: u32) -> Option<u32> {
    let mut value = 0;
    for _ in 0..n {
        let byte = *buf.get((pos / 8) as usize)?;
        value = value << 1 | u32::from((byte >> (7 - pos % 8)) & 1);
        pos = forward(buf, pos, 1)?;
    }
    Some(value)
}

/// Where the frame starting at `start` ends.
fn end(buf: &[u8], start: u32) -> Option<u32> {
    let length = read(buf, start, LENGTH_BITS)?;
    if length <= LENGTH_BITS || length == 0x7fff {
        return None;
    }
    forward(buf, start, length)
}

/// Where the frame after the one at `start` begins.
pub fn next(buf: &[u8], start: u32) -> Option<u32> {
    let packet = start / PACKET_BITS;
    let h = header(buf, packet)?;
    // Which of the packet's frames this is.
    let mut at = packet * PACKET_BITS + HEADER_BITS + h.first;
    let mut number = 0;
    while at < start && at / PACKET_BITS == packet {
        at = end(buf, at)?;
        number += 1;
    }
    if at != start {
        return None;
    }
    let after = end(buf, start)?;
    if number + 1 < h.frames {
        return Some(after);
    }
    // The packet's last frame: the next begins where a later packet says.
    let mut q = if after / PACKET_BITS == packet { packet + 1 + h.skip } else { after / PACKET_BITS };
    loop {
        let h = header(buf, q)?;
        if h.frames > 0 {
            return Some(q * PACKET_BITS + HEADER_BITS + h.first);
        }
        q += 1 + h.skip;
    }
}

/// Frames from the one at `from` to the one at `to`.
pub fn between(buf: &[u8], from: u32, to: u32) -> Option<u64> {
    let (mut at, mut count) = (from, 0u64);
    while at < to {
        at = next(buf, at)?;
        count += 1;
        if count > u64::from(MAX_FRAMES) {
            return None;
        }
    }
    (at == to).then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packets of one stream holding frames of these lengths in bits.
    fn stream(lengths: &[u32], packets: usize) -> Vec<u8> {
        let mut bits = vec![0u8; packets * PACKET_BITS as usize];
        let mut starts = Vec::new();
        let mut pos = HEADER_BITS;
        for &length in lengths {
            starts.push(pos);
            for i in 0..LENGTH_BITS {
                bits[pos as usize] = ((length >> (LENGTH_BITS - 1 - i)) & 1) as u8;
                pos += 1;
                if pos.is_multiple_of(PACKET_BITS) {
                    pos += HEADER_BITS;
                }
            }
            for _ in LENGTH_BITS..length {
                pos += 1;
                if pos.is_multiple_of(PACKET_BITS) {
                    pos += HEADER_BITS;
                }
            }
        }
        let mut buf = vec![0u8; packets * PACKET_BYTES];
        for (i, &b) in bits.iter().enumerate() {
            buf[i / 8] |= b << (7 - i % 8);
        }
        for p in 0..packets as u32 {
            let begin = p * PACKET_BITS;
            let in_packet: Vec<u32> = starts.iter().copied().filter(|s| s / PACKET_BITS == p).collect();
            let first = in_packet.first().map_or(0, |s| s - begin - HEADER_BITS);
            let h = (in_packet.len() as u32) << 26 | first << 11;
            buf[begin as usize / 8..begin as usize / 8 + 4].copy_from_slice(&h.to_be_bytes());
        }
        buf
    }

    #[test]
    fn walks_frames_across_packets() {
        // 30 frames of 750 bits: 21 fit in the first packet, one spans two.
        let buf = stream(&[750; 30], 2);
        let first = HEADER_BITS;
        assert_eq!(next(&buf, first), Some(first + 750));
        assert_eq!(between(&buf, first, first + 750 * 5), Some(5));
        // The frame that runs into packet 1 ends past its header.
        let last = first + 750 * 21;
        assert_eq!(last / PACKET_BITS, 0);
        assert_eq!(next(&buf, last), Some(last + 750 + HEADER_BITS));
        assert_eq!(between(&buf, first, last + 750 + HEADER_BITS), Some(22));
        // A position that is not a frame start.
        assert_eq!(between(&buf, first, first + 700), None);
    }
}
