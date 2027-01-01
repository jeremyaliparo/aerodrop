//! Pure safe Rust LZ4 raw block codec with 8 KiB entropy probing and
//! extension fast-skip for already-compressed media.

use anyhow::{bail, Result};

const HASH_BITS: usize = 10;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MFLIMIT: usize = 12;
const MAX_OFFSET: usize = 65_535;
const PROBE_BYTES: usize = 4 * 1024;
const MIN_COMPRESS_BYTES: usize = 4 * 1024;

/// Fast skip for file types that are already entropy-coded / compressed.
pub fn is_likely_incompressible_ext(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "heic"
            | "heif"
            | "avif"
            | "gif"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "m4v"
            | "avi"
            | "zip"
            | "7z"
            | "rar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "zst"
            | "lz4"
            | "apk"
            | "aab"
            | "jar"
            | "mp3"
            | "aac"
            | "m4a"
            | "ogg"
            | "opus"
            | "flac"
            | "pdf"
            | "woff2"
            | "woff"
            | "docx"
            | "xlsx"
            | "pptx"
    )
}

#[inline]
fn read_u32_le(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
}

#[inline]
fn read_u64_le(data: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes([
        data[pos],
        data[pos + 1],
        data[pos + 2],
        data[pos + 3],
        data[pos + 4],
        data[pos + 5],
        data[pos + 6],
        data[pos + 7],
    ])
}

#[inline]
fn match_len_fast(input: &[u8], cand: usize, ip: usize, match_end: usize) -> usize {
    let mut ml = MIN_MATCH;
    while ip + ml + 8 <= match_end {
        let diff = read_u64_le(input, cand + ml) ^ read_u64_le(input, ip + ml);
        if diff != 0 {
            return ml + (diff.trailing_zeros() as usize >> 3);
        }
        ml += 8;
    }
    while ip + ml < match_end && input[cand + ml] == input[ip + ml] {
        ml += 1;
    }
    ml
}

#[inline]
fn hash_u32(v: u32) -> usize {
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn push_len_ext(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

/// Standard LZ4 raw block encoder (no frame header, no checksum).
pub fn compress_block_into(input: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let len = input.len();
    if len == 0 {
        return;
    }
    if len < MFLIMIT + 1 {
        let token = if len >= 15 { 0xF0u8 } else { (len as u8) << 4 };
        out.push(token);
        if len >= 15 {
            push_len_ext(out, len - 15);
        }
        out.extend_from_slice(input);
        return;
    }

    let mut table = [u32::MAX; HASH_SIZE];
    let limit = len - MFLIMIT;
    let match_end = len - LAST_LITERALS;
    let mut anchor = 0usize;
    let mut ip = 0usize;

    while ip <= limit {
        let cur_val = read_u32_le(input, ip);
        let h = hash_u32(cur_val);
        let candidate = table[h];
        table[h] = ip as u32;

        if candidate != u32::MAX {
            let cand = candidate as usize;
            let offset = ip - cand;
            if offset > 0 && offset <= MAX_OFFSET && read_u32_le(input, cand) == cur_val {
                // Emit literals + match token
                let lit_len = ip - anchor;
                let ml = match_len_fast(input, cand, ip, match_end);
                let match_len_enc = ml - MIN_MATCH;

                let token_pos = out.len();
                let lit_nibble = lit_len.min(15) as u8;
                let match_nibble = match_len_enc.min(15) as u8;
                out.push((lit_nibble << 4) | match_nibble);
                if lit_len >= 15 {
                    push_len_ext(out, lit_len - 15);
                }
                out.extend_from_slice(&input[anchor..ip]);
                out.extend_from_slice(&(offset as u16).to_le_bytes());
                if match_len_enc >= 15 {
                    push_len_ext(out, match_len_enc - 15);
                }
                let _ = token_pos;

                ip += ml;
                anchor = ip;
                if ip <= limit {
                    // Seed hash table just behind anchor for better chain hits.
                    let back = ip - 2;
                    table[hash_u32(read_u32_le(input, back))] = back as u32;
                }
                continue;
            }
        }
        ip += 1;
    }

    // Trailing literals
    let rem = len - anchor;
    if rem > 0 {
        let lit_nibble = rem.min(15) as u8;
        out.push(lit_nibble << 4);
        if rem >= 15 {
            push_len_ext(out, rem - 15);
        }
        out.extend_from_slice(&input[anchor..len]);
    }
}

/// Entropy-probed LZ4 block compression. Returns `true` and fills `scratch`
/// only when net savings are >= 10%. Aborts quickly on incompressible inputs.
pub fn try_compress_block(rel_path: &str, input: &[u8], scratch: &mut Vec<u8>) -> bool {
    if input.len() < MIN_COMPRESS_BYTES || is_likely_incompressible_ext(rel_path) {
        return false;
    }
    if input.len() > PROBE_BYTES {
        compress_block_into(&input[..PROBE_BYTES], scratch);
        if scratch.len() >= (PROBE_BYTES * 9) / 10 {
            return false;
        }
    }
    compress_block_into(input, scratch);
    scratch.len() < (input.len() * 9) / 10
}

/// Strictly bounds-checked LZ4 raw block decoder writing exact `expected_len`
/// bytes into `out[..expected_len]`.
pub fn decompress_block_into(input: &[u8], expected_len: usize, out: &mut [u8]) -> Result<()> {
    if out.len() < expected_len {
        bail!("lz4 output buffer too small: {} < {expected_len}", out.len());
    }
    if expected_len == 0 {
        if input.is_empty() {
            return Ok(());
        }
        bail!("lz4 unexpected trailing bytes for empty block");
    }

    let mut ip = 0usize;
    let mut op = 0usize;

    while ip < input.len() {
        let token = input[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= input.len() {
                    bail!("lz4 truncated literal length");
                }
                let b = input[ip];
                ip += 1;
                lit_len = lit_len
                    .checked_add(b as usize)
                    .ok_or_else(|| anyhow::anyhow!("lz4 literal length overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }
        if ip.checked_add(lit_len).map_or(true, |end| end > input.len()) {
            bail!("lz4 truncated literals");
        }
        if op
            .checked_add(lit_len)
            .map_or(true, |end| end > expected_len)
        {
            bail!("lz4 literal output overflow");
        }
        out[op..op + lit_len].copy_from_slice(&input[ip..ip + lit_len]);
        ip += lit_len;
        op += lit_len;

        // End of block (final sequence contains only literals).
        if ip >= input.len() {
            break;
        }

        if ip + 2 > input.len() {
            bail!("lz4 truncated match offset");
        }
        let offset = u16::from_le_bytes([input[ip], input[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > op {
            bail!("lz4 invalid match offset {offset} at op={op}");
        }

        let mut match_len = (token & 0x0F) as usize + MIN_MATCH;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= input.len() {
                    bail!("lz4 truncated match length");
                }
                let b = input[ip];
                ip += 1;
                match_len = match_len
                    .checked_add(b as usize)
                    .ok_or_else(|| anyhow::anyhow!("lz4 match length overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }
        if op
            .checked_add(match_len)
            .map_or(true, |end| end > expected_len)
        {
            bail!("lz4 match output overflow");
        }

        let match_src = op - offset;
        if offset >= match_len {
            out.copy_within(match_src..match_src + match_len, op);
        } else {
            // Overlapping copy (e.g. RLE runs with offset 1, 2, 3).
            for i in 0..match_len {
                out[op + i] = out[match_src + i];
            }
        }
        op += match_len;
    }

    if op != expected_len {
        bail!("lz4 decoded size {op} != expected {expected_len}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(data: &[u8]) {
        let mut comp = Vec::new();
        compress_block_into(data, &mut comp);
        let mut out = vec![0u8; data.len()];
        decompress_block_into(&comp, data.len(), &mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn roundtrip_empty_small_and_repeated() {
        roundtrip(b"");
        roundtrip(b"hi");
        roundtrip(b"hello world!");
        roundtrip(&vec![0x42u8; 64 * 1024]);
        roundtrip(&vec![0xAAu8; 1024 * 1024]);
    }

    #[test]
    fn roundtrip_json_and_overlapping_offsets() {
        let mut json = Vec::new();
        for i in 0..1000 {
            json.extend_from_slice(
                format!("{{\"id\":{i},\"name\":\"aerodrop-hyper-drop\",\"ok\":true}},").as_bytes(),
            );
        }
        let mut scratch = Vec::new();
        assert!(try_compress_block("data.json", &json, &mut scratch));
        assert!(scratch.len() < json.len() / 3);
        let mut out = vec![0u8; json.len()];
        decompress_block_into(&scratch, json.len(), &mut out).unwrap();
        assert_eq!(out, json);

        // Offset-2 repeating pattern
        let mut pat = Vec::with_capacity(32 * 1024);
        for _ in 0..(16 * 1024) {
            pat.push(0x12);
            pat.push(0x34);
        }
        roundtrip(&pat);
    }

    #[test]
    fn entropy_probe_and_ext_skip_incompressible() {
        assert!(is_likely_incompressible_ext("photo.JPG"));
        assert!(is_likely_incompressible_ext("dir/clip.mp4"));
        assert!(is_likely_incompressible_ext("archive.zip"));
        assert!(!is_likely_incompressible_ext("src/main.rs"));
        assert!(!is_likely_incompressible_ext("README.md"));

        let mut prng = 0x1234_5678_9ABC_DEF0u64;
        let mut rand_data = vec![0u8; 64 * 1024];
        for b in &mut rand_data {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            *b = (prng & 0xFF) as u8;
        }
        let mut scratch = Vec::new();
        assert!(!try_compress_block("blob.bin", &rand_data, &mut scratch));
        assert!(!try_compress_block("photo.jpg", &vec![0u8; 64 * 1024], &mut scratch));
    }

    #[test]
    fn rejects_malformed_inputs() {
        let mut out = vec![0u8; 64];
        // Truncated literals
        assert!(decompress_block_into(&[0x50, 0x01, 0x02], 64, &mut out).is_err());
        // Zero offset
        assert!(decompress_block_into(&[0x10, 0xAA, 0x00, 0x00], 64, &mut out).is_err());
        // Offset before start
        assert!(decompress_block_into(&[0x10, 0xAA, 0x05, 0x00], 64, &mut out).is_err());
        // Output length mismatch
        assert!(decompress_block_into(&[0x10, 0xAA], 64, &mut out).is_err());
        // Buffer smaller than expected_len
        assert!(decompress_block_into(&[], 64, &mut out[..8]).is_err());
    }
}
