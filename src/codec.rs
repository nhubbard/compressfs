// SPDX-License-Identifier: GPL-2.0-only
use crate::{
    format::{CHUNK, MAX_STORED},
    invalid, zstd_frame,
};
use std::{
    ffi::{c_int, c_void},
    io,
    ptr::NonNull,
};

#[link(name = "zstd")]
extern "C" {
    fn ZSTD_createCCtx() -> *mut c_void;
    fn ZSTD_freeCCtx(context: *mut c_void) -> usize;
    fn ZSTD_compressCCtx(
        context: *mut c_void,
        dst: *mut c_void,
        cap: usize,
        src: *const c_void,
        len: usize,
        level: c_int,
    ) -> usize;
    fn ZSTD_createDCtx() -> *mut c_void;
    fn ZSTD_freeDCtx(context: *mut c_void) -> usize;
    fn ZSTD_decompressDCtx(
        context: *mut c_void,
        dst: *mut c_void,
        cap: usize,
        src: *const c_void,
        len: usize,
    ) -> usize;
}

#[derive(Default)]
pub(crate) struct Encoder(Option<NonNull<c_void>>);

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(context) = self.0 {
            // SAFETY: This encoder owns the context and no operation borrows it.
            unsafe { ZSTD_freeCCtx(context.as_ptr()) };
        }
    }
}

impl Encoder {
    pub(crate) fn encode_into(
        &mut self,
        src: &[u8],
        output: &mut [u8],
        level: i32,
    ) -> io::Result<usize> {
        if src.is_empty() || src.len() > CHUNK {
            return Err(invalid("Zstd input must fit in one chunk"));
        }
        let context = match self.0 {
            Some(context) => context,
            None => {
                // SAFETY: The constructor takes no arguments and returns an owned context or null.
                let context = NonNull::new(unsafe { ZSTD_createCCtx() })
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                self.0 = Some(context);
                context
            }
        };
        // SAFETY: The context is exclusively borrowed. Input and output are
        // live, disjoint, and sized as specified.
        let size = unsafe {
            ZSTD_compressCCtx(
                context.as_ptr(),
                output.as_mut_ptr().cast(),
                output.len(),
                src.as_ptr().cast(),
                src.len(),
                level,
            )
        };
        let frame = output
            .get(..size)
            .ok_or_else(|| invalid("Zstd encoding failed"))?;
        if !zstd_frame::valid(frame, src.len()) {
            return Err(invalid("Zstd encoder produced an unsupported frame"));
        }
        Ok(size)
    }
}

pub(crate) fn encode_into(src: &[u8], output: &mut [u8], level: i32) -> io::Result<usize> {
    Encoder::default().encode_into(src, output, level)
}

pub(crate) fn encode(src: &[u8], level: i32) -> io::Result<Vec<u8>> {
    let mut result = vec![0; MAX_STORED];
    let size = encode_into(src, &mut result, level)?;
    result.truncate(size);
    Ok(result)
}

#[derive(Default)]
pub(crate) struct Decoder(Option<NonNull<c_void>>);

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(context) = self.0 {
            // SAFETY: The decoder owns the context and no operation borrows it.
            unsafe { ZSTD_freeDCtx(context.as_ptr()) };
        }
    }
}

impl Decoder {
    pub(crate) fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> io::Result<()> {
        match zstd_frame::decode_simple_initialized(src, dst) {
            Some(true) => Ok(()),
            Some(false) => self.decode_platform(src, dst),
            None => Err(invalid_frame()),
        }
    }

    pub(crate) fn verify(&mut self, src: &[u8], scratch: &mut [u8]) -> io::Result<()> {
        match zstd_frame::verification_needs_decode(src, scratch.len()) {
            Some(false) => Ok(()),
            Some(true) => self.decode_platform(src, scratch),
            None => Err(invalid_frame()),
        }
    }

    fn decode_platform(&mut self, src: &[u8], dst: &mut [u8]) -> io::Result<()> {
        let context = match self.0 {
            Some(context) => context,
            None => {
                // SAFETY: The constructor takes no arguments and returns an owned context or null.
                let context = NonNull::new(unsafe { ZSTD_createDCtx() })
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                self.0 = Some(context);
                context
            }
        };
        // SAFETY: The context is exclusive and the disjoint buffers have the stated lengths.
        let size = unsafe {
            ZSTD_decompressDCtx(
                context.as_ptr(),
                dst.as_mut_ptr().cast(),
                dst.len(),
                src.as_ptr().cast(),
                src.len(),
            )
        };
        if size != dst.len() {
            return Err(invalid_frame());
        }
        Ok(())
    }
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Zstd frame")
}

pub(crate) fn decode(src: &[u8], dst: &mut [u8]) -> io::Result<()> {
    Decoder::default().decode(src, dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_contexts_process_independent_frames_after_failure() {
        let mut encoder = Encoder::default();
        let mut decoder = Decoder::default();
        let mut frame = vec![0; MAX_STORED];
        for (byte, size, level) in [(1, CHUNK, 10), (2, 8192, 19), (3, CHUNK - 1, 10)] {
            let data = vec![byte; size];
            assert!(encoder.encode_into(&data, &mut frame[..1], level).is_err());
            let stored = encoder.encode_into(&data, &mut frame, level).unwrap();
            let mut output = vec![0; size];
            assert!(decoder.decode(&frame[..stored - 1], &mut output).is_err());
            decoder.decode(&frame[..stored], &mut output).unwrap();
            assert_eq!(output, data);
        }
    }

    #[test]
    fn round_trip_at_frame_size_boundaries() {
        for size in [1, 255, 256, 4096, 65_791, 65_792, CHUNK - 1, CHUNK] {
            let mut state = 19u64;
            let random: Vec<u8> = (0..size)
                .map(|_| {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (state >> 56) as u8
                })
                .collect();
            for input in [vec![0x91; size], random] {
                for level in [10, 19] {
                    let frame = encode(&input, level).unwrap();
                    let mut output = vec![0; size];
                    decode(&frame, &mut output).unwrap();
                    assert_eq!(output, input);
                    assert!(!zstd_frame::valid(&frame[..frame.len() - 1], size));
                }
            }
        }
    }

    #[test]
    fn native_literal_and_rle_frames_decode_with_libzstd() {
        let mut frame = [0; 4096];
        let mut roundtrip = |input: &[u8]| {
            let length = zstd_frame::encode_simple(input, &mut frame).unwrap();
            assert!(length < input.len());
            let mut output = vec![0; input.len()];
            Decoder::default().decode_platform(&frame[..length], &mut output).unwrap();
            assert_eq!(output, input);

            output.fill(0);
            let mut decoder = Decoder::default();
            decoder.decode(&frame[..length], &mut output).unwrap();
            assert_eq!(output, input);
            assert!(decoder.0.is_none());

            output.fill(0x89);
            decoder.verify(&frame[..length], &mut output).unwrap();
            assert!(decoder.0.is_none() && output.iter().all(|&byte| byte == 0x89));
            assert!(decoder.verify(&frame[..length - 1], &mut output).is_err());
            length
        };
        for size in [11, 255, 256, 65791, 65792, crate::format::CHUNK] {
            roundtrip(&vec![b'R'; size]);
        }
        let mut input: Vec<_> = (1..=5)
            .flat_map(|byte| std::iter::repeat_n(byte, 8192))
            .collect();
        assert_eq!(roundtrip(&input), 27);
        input[0] = 99;
        input[16382..16388].copy_from_slice(b"middle");
        input.extend_from_slice(b"tail");
        roundtrip(&input);

        assert!(zstd_frame::encode_simple(&[0; 10], &mut frame).is_none());
        assert!(zstd_frame::encode_simple(b"aaaaaaaaaaaaab", &mut frame).is_none());
        let literals: Vec<_> = (0..8192).map(|index| (index % 251) as u8).collect();
        assert!(zstd_frame::encode_simple(&literals, &mut frame).is_none());
        assert!(zstd_frame::encode_simple(&input, &mut frame[..10]).is_none());
    }

    #[test]
    fn verification_checks_content_checksum_when_present() {
        let input = [b'R'; 128];
        let mut frame = [0; 32];
        let length = zstd_frame::encode_simple(&input, &mut frame).unwrap();
        frame[4] |= 4;
        let frame = &frame[..length + 4];
        assert_eq!(zstd_frame::verification_needs_decode(frame, input.len()), Some(true));
        let mut decoder = Decoder::default();
        let error = decoder.verify(frame, &mut [0; 128]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(decoder.0.is_some());
    }

    #[test]
    fn simple_frames_accept_empty_literal_and_rle_blocks() {
        let mut frame = [
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 13, 0, 0, 0, 0x6a, 0, 0, b'x', 3, 0, 0, b'y',
        ];
        let mut reference = [0; 13];
        decode(&frame, &mut reference).unwrap();
        assert_eq!(reference, [b'x'; 13]);
        let mut native = [std::mem::MaybeUninit::uninit(); 13];
        assert!(matches!(
            zstd_frame::decode_simple(&frame, &mut native),
            Some(zstd_frame::SimpleDecode::Decoded { checksum: None })
        ));
        frame[9] = 0x62;
        assert!(!zstd_frame::valid(&frame, 13));
    }

    #[test]
    fn simple_decode_matches_libzstd_for_mixed_block_sequences() {
        use std::mem::MaybeUninit;

        let sizes = [0usize, 1, 31, 127, 1024, 0];
        let length: usize = sizes.iter().sum();
        for rle_mask in 0..1u32 << sizes.len() {
            for single_segment in [false, true] {
                let mut frame = vec![
                    0x28,
                    0xb5,
                    0x2f,
                    0xfd,
                    if single_segment { 0x60 } else { 0x40 },
                ];
                if !single_segment {
                    frame.push(0); // 1 KiB window.
                }
                frame.extend_from_slice(&((length - 256) as u16).to_le_bytes());
                for (index, &size) in sizes.iter().enumerate() {
                    let rle = (rle_mask >> index) & 1;
                    let last = u32::from(index + 1 == sizes.len());
                    let header = ((size as u32) << 3) | (rle << 1) | last;
                    frame.extend_from_slice(&header.to_le_bytes()[..3]);
                    if rle == 1 {
                        frame.push(index as u8);
                    } else {
                        frame.extend((0..size).map(|offset| (offset + index) as u8));
                    }
                }
                let mut reference = vec![0; length];
                Decoder::default().decode_platform(&frame, &mut reference).unwrap();
                let mut initialized = vec![0; length];
                assert_eq!(zstd_frame::decode_simple_initialized(&frame, &mut initialized), Some(true));
                assert_eq!(initialized, reference);
                let mut native = vec![MaybeUninit::uninit(); length];
                assert!(matches!(
                    zstd_frame::decode_simple(&frame, &mut native),
                    Some(zstd_frame::SimpleDecode::Decoded { checksum: None })
                ));
                // SAFETY: The successful decoder result guarantees every byte was initialized.
                let native: Vec<_> = native
                    .into_iter()
                    .map(|byte| unsafe { byte.assume_init() })
                    .collect();
                assert_eq!(native, reference);
                for end in 0..frame.len() {
                    assert!(
                        !zstd_frame::valid(&frame[..end], length),
                        "truncated at {end}"
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_malformed_envelopes() {
        let frame = encode(b"abc", 10).unwrap();
        let mut concatenated = frame.clone();
        concatenated.extend_from_slice(&frame);
        assert!(!zstd_frame::valid(&concatenated, 3));
        assert!(!zstd_frame::valid(&frame, 2));
        for descriptor in [0x28, 0x21, 0, 0x80, 0xe0] {
            let mut malformed = frame.clone();
            malformed[4] = descriptor;
            assert!(
                !zstd_frame::valid(&malformed, 3),
                "descriptor {descriptor:#x}"
            );
        }
    }
}
