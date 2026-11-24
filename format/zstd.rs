// SPDX-License-Identifier: GPL-2.0-only

//! The CompressFS subset of the Zstandard frame envelope (RFC 8878).
//! The codec remains responsible for compressed block and checksum decoding.

use crate::format::{CHUNK, MAX_STORED};

fn take<'a>(input: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (front, rest) = input.split_at_checked(len)?;
    *input = rest;
    Some(front)
}

fn little_endian(field: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..field.len()].copy_from_slice(field);
    u64::from_le_bytes(bytes)
}

/// Check that the extent is exactly one dictionary-free frame with a known,
/// matching content size and a window bounded by a filesystem chunk.
pub(crate) fn valid(mut input: &[u8], decoded: usize) -> bool {
    if decoded == 0 || decoded > CHUNK || input.len() > MAX_STORED {
        return false;
    }
    envelope(&mut input, decoded as u64).is_some()
}

fn envelope(input: &mut &[u8], decoded: u64) -> Option<()> {
    if take(input, 4)? != [0x28, 0xb5, 0x2f, 0xfd] {
        return None;
    }
    let descriptor = take(input, 1)?[0];
    if descriptor & 0x08 != 0 {
        return None;
    }

    let single_segment = descriptor & 0x20 != 0;
    let window = if single_segment {
        decoded
    } else {
        let window_descriptor = take(input, 1)?[0];
        let base = 1u64 << (10 + (window_descriptor >> 3));
        base + (base / 8) * u64::from(window_descriptor & 7)
    };
    if window > CHUNK as u64 {
        return None;
    }

    let dictionary_len = match descriptor & 3 {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    if little_endian(take(input, dictionary_len)?) != 0 {
        return None;
    }

    let size_len = match descriptor >> 6 {
        0 if single_segment => 1,
        0 => return None,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let size = little_endian(take(input, size_len)?) + u64::from(size_len == 2) * 256;
    if size != decoded {
        return None;
    }

    loop {
        let header = little_endian(take(input, 3)?);
        let block_size = (header >> 3) as usize;
        if block_size as u64 > window {
            return None;
        }
        let physical = match (header >> 1) & 3 {
            0 | 2 => block_size,
            1 => 1,
            _ => return None,
        };
        take(input, physical)?;
        if header & 1 != 0 {
            break;
        }
    }
    if descriptor & 4 != 0 {
        take(input, 4)?;
    }
    input.is_empty().then_some(())
}
