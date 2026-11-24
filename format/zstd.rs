// SPDX-License-Identifier: GPL-2.0-only

//! The CompressFS subset of the Zstandard frame envelope (RFC 8878).
//! Entropy-coded blocks use the platform codec.

use crate::format::{CHUNK, MAX_STORED};
use core::mem::MaybeUninit;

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
pub(crate) fn valid(input: &[u8], decoded: usize) -> bool {
    frame(input, decoded).is_some()
}

#[allow(dead_code, reason = "used by the native kernel decoder")]
pub(crate) enum SimpleDecode {
    Fallback,
    Decoded { checksum: Option<u32> },
}

/// Decode literal and run-length blocks after validating the complete envelope.
/// The caller must verify any returned checksum before exposing the output.
#[allow(dead_code, reason = "used by the native kernel decoder")]
pub(crate) fn decode_simple(input: &[u8], output: &mut [MaybeUninit<u8>]) -> Option<SimpleDecode> {
    let Some(SimpleFrame {
        mut blocks,
        checksum,
    }) = frame(input, output.len())?
    else {
        return Some(SimpleDecode::Fallback);
    };
    let mut output = output;
    while !blocks.is_empty() {
        let (_, kind, size, data) = block(&mut blocks)?;
        let (front, rest) = output.split_at_mut_checked(size)?;
        match kind {
            0 => {
                for (byte, &literal) in front.iter_mut().zip(data) {
                    byte.write(literal);
                }
            }
            1 => front.fill(MaybeUninit::new(data[0])),
            _ => return None,
        }
        output = rest;
    }
    output
        .is_empty()
        .then_some(SimpleDecode::Decoded { checksum })
}

fn block<'a>(input: &mut &'a [u8]) -> Option<(bool, u64, usize, &'a [u8])> {
    let header = little_endian(take(input, 3)?);
    let size = (header >> 3) as usize;
    let kind = (header >> 1) & 3;
    let physical = match kind {
        0 | 2 => size,
        1 => 1,
        _ => return None,
    };
    Some((header & 1 != 0, kind, size, take(input, physical)?))
}

struct SimpleFrame<'a> {
    blocks: &'a [u8],
    checksum: Option<u32>,
}

fn frame(mut input: &[u8], decoded: usize) -> Option<Option<SimpleFrame<'_>>> {
    if decoded == 0 || decoded > CHUNK || input.len() > MAX_STORED {
        return None;
    }
    let decoded = decoded as u64;
    let input = &mut input;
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

    let blocks = *input;
    let mut simple = true;
    let mut logical = 0u64;
    loop {
        let (last, kind, size, _) = block(input)?;
        if size as u64 > window {
            return None;
        }
        if kind == 2 || size == 0 {
            simple = false;
        } else {
            logical = logical.checked_add(size as u64)?;
        }
        if last {
            break;
        }
    }
    let blocks = &blocks[..blocks.len() - input.len()];
    let checksum = if descriptor & 4 != 0 {
        Some(u32::from_le_bytes(take(input, 4)?.try_into().ok()?))
    } else {
        None
    };
    (input.is_empty() && (!simple || logical == decoded))
        .then_some(simple.then_some(SimpleFrame { blocks, checksum }))
}
