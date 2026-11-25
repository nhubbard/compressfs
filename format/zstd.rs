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

/// Encode a dictionary-free frame using literal and run-length blocks.
#[allow(dead_code, reason = "used by the native kernel encoder")]
pub(crate) fn encode_simple(input: &[u8], output: &mut [u8]) -> Option<usize> {
    let size = input.len();
    let (descriptor, size_len, encoded_size) = match size {
        11..=255 => (0x20, 1, size),
        256..=65791 => (0x60, 2, size - 256),
        65792..=CHUNK => (0xa0, 4, size),
        _ => return None,
    };
    // Limit the fast path to one allocation block, and require a size win.
    let limit = output.len().min(crate::disk_v2::BLOCK as usize).min(size - 1);
    let output = &mut output[..limit];
    let header = output.get_mut(..5 + size_len)?;
    header[..5].copy_from_slice(&[0x28, 0xb5, 0x2f, 0xfd, descriptor]);
    header[5..].copy_from_slice(&(encoded_size as u32).to_le_bytes()[..size_len]);

    let mut input_at = 0;
    let mut literal_at = 0;
    let mut block_at = header.len();
    for run in input.chunk_by(|a, b| a == b) {
        let end = input_at + run.len();
        if run.len() >= 32 || run.len() == size {
            if literal_at < input_at {
                block_at += put_simple_block(&mut output[block_at..], &input[literal_at..input_at], false, false)?;
            }
            block_at += put_simple_block(&mut output[block_at..], run, true, end == size)?;
            literal_at = end;
        } else if end - literal_at + 3 > output.len() - block_at {
            return None;
        }
        input_at = end;
    }
    if literal_at < size {
        block_at += put_simple_block(&mut output[block_at..], &input[literal_at..], false, true)?;
    }
    Some(block_at)
}

#[allow(dead_code, reason = "used by the native kernel encoder")]
fn put_simple_block(output: &mut [u8], data: &[u8], rle: bool, last: bool) -> Option<usize> {
    let physical = if rle { &data[..1] } else { data };
    let output = output.get_mut(..3 + physical.len())?;
    let header = ((data.len() as u32) << 3) | (u32::from(rle) << 1) | u32::from(last);
    output[..3].copy_from_slice(&header.to_le_bytes()[..3]);
    output[3..].copy_from_slice(physical);
    Some(output.len())
}

/// Check that the extent is exactly one dictionary-free frame with a known,
/// matching content size and a window bounded by a filesystem chunk.
pub(crate) fn valid(input: &[u8], decoded: usize) -> bool {
    frame(input, decoded).is_some()
}

/// Report whether verification also needs the platform decoder.
#[allow(dead_code, reason = "used by the offline checker")]
pub(crate) fn verification_needs_decode(input: &[u8], decoded: usize) -> Option<bool> {
    Some(frame(input, decoded)?.is_none_or(|frame| frame.checksum.is_some()))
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
    let Some(frame) = frame(input, output.len())? else {
        return Some(SimpleDecode::Fallback);
    };
    frame.decode(|range, block| match block {
        SimpleBlock::Literal(bytes) => {
            output[range].write_copy_of_slice(bytes);
        }
        SimpleBlock::Run(byte) => output[range].fill(MaybeUninit::new(byte)),
    })?;
    Some(SimpleDecode::Decoded { checksum: frame.checksum })
}

/// Decode into initialized storage. Entropy coding or a content checksum
/// requires the platform decoder and leaves the output untouched.
#[allow(dead_code, reason = "used by the offline checker")]
pub(crate) fn decode_simple_initialized(input: &[u8], output: &mut [u8]) -> Option<bool> {
    let Some(frame) = frame(input, output.len())?.filter(|frame| frame.checksum.is_none()) else {
        return Some(false);
    };
    frame.decode(|range, block| match block {
        SimpleBlock::Literal(bytes) => output[range].copy_from_slice(bytes),
        SimpleBlock::Run(byte) => output[range].fill(byte),
    })?;
    Some(true)
}

enum SimpleBlock<'a> {
    Literal(&'a [u8]),
    Run(u8),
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

impl SimpleFrame<'_> {
    fn decode(&self, mut write: impl FnMut(core::ops::Range<usize>, SimpleBlock<'_>)) -> Option<()> {
        let mut blocks = self.blocks;
        let mut start = 0;
        // The envelope parser already checked that the blocks fill the
        // destination exactly and contain only literal and RLE blocks.
        while !blocks.is_empty() {
            let (_, kind, size, data) = block(&mut blocks)?;
            let end = start + size;
            let block = match kind {
                0 => SimpleBlock::Literal(data),
                1 => SimpleBlock::Run(data[0]),
                _ => return None,
            };
            write(start..end, block);
            start = end;
        }
        Some(())
    }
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
        if kind == 2 {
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
