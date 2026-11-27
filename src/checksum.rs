// SPDX-License-Identifier: GPL-2.0-only

//! Portable little-endian CRC32 for userspace tools.

const fn crc_tables() -> [[u32; 256]; 16] {
    let mut tables = [[0; 256]; 16];
    let mut n = 0;
    while n < tables[0].len() {
        let mut v = n as u32;
        let mut bit = 0;
        while bit < 8 {
            v = (v >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(v & 1));
            bit += 1;
        }
        tables[0][n] = v;
        n += 1;
    }
    let mut slice = 1;
    while slice < tables.len() {
        let mut n = 0;
        while n < tables[0].len() {
            let previous = tables[slice - 1][n];
            tables[slice][n] = (previous >> 8) ^ tables[0][(previous & 0xff) as usize];
            n += 1;
        }
        slice += 1;
    }
    tables
}

pub(crate) fn crc32_le(mut crc: u32, data: &[u8]) -> u32 {
    static TABLES: [[u32; 256]; 16] = crc_tables();
    let (blocks, tail) = data.as_chunks::<16>();
    for block in blocks {
        // The parallel lookups shorten the CRC dependency chain for long inputs.
        let bytes = (u128::from_le_bytes(*block) ^ u128::from(crc)).to_le_bytes();
        crc = TABLES[15][bytes[0] as usize]
            ^ TABLES[14][bytes[1] as usize]
            ^ TABLES[13][bytes[2] as usize]
            ^ TABLES[12][bytes[3] as usize]
            ^ TABLES[11][bytes[4] as usize]
            ^ TABLES[10][bytes[5] as usize]
            ^ TABLES[9][bytes[6] as usize]
            ^ TABLES[8][bytes[7] as usize]
            ^ TABLES[7][bytes[8] as usize]
            ^ TABLES[6][bytes[9] as usize]
            ^ TABLES[5][bytes[10] as usize]
            ^ TABLES[4][bytes[11] as usize]
            ^ TABLES[3][bytes[12] as usize]
            ^ TABLES[2][bytes[13] as usize]
            ^ TABLES[1][bytes[14] as usize]
            ^ TABLES[0][bytes[15] as usize];
    }
    let (words, tail) = tail.as_chunks::<8>();
    for word in words {
        // Fold eight input bytes into the IEEE CRC in parallel table lookups.
        let bytes = (u64::from_le_bytes(*word) ^ u64::from(crc)).to_le_bytes();
        crc = TABLES[7][bytes[0] as usize]
            ^ TABLES[6][bytes[1] as usize]
            ^ TABLES[5][bytes[2] as usize]
            ^ TABLES[4][bytes[3] as usize]
            ^ TABLES[3][bytes[4] as usize]
            ^ TABLES[2][bytes[5] as usize]
            ^ TABLES[1][bytes[6] as usize]
            ^ TABLES[0][bytes[7] as usize];
    }
    for &byte in tail {
        crc = (crc >> 8) ^ TABLES[0][((crc as u8) ^ byte) as usize];
    }
    crc
}
