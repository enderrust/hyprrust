//! Minimal PNG decoder for tray icons: non-interlaced 8/16-bit and
//! sub-byte gray/palette images, inflated with `miniz_oxide` under an
//! explicit output-size limit. Replaces the `png` crate (which pulled
//! flate2/crc32fast/fdeflate and a second miniz version).

/// Decodes PNG bytes to `(width, height, rgba8)`. Bounded: dimensions
/// and inflated size are checked against the caller's limits first.
pub(crate) fn decode_rgba(bytes: &[u8], max_edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    decode_rgba_limited(bytes, max_edge, 1 << 20, 4 << 20, u64::MAX)
}

/// [`decode_rgba`] with caller-chosen byte caps, for wallpaper-sized
/// images (the tray-icon caps reject full-screen photos).
/// `max_pixels` is enforced from the IHDR dimensions BEFORE any
/// inflate/expand allocation.
pub(crate) fn decode_rgba_limited(
    bytes: &[u8],
    max_edge: u32,
    max_idat: usize,
    max_raw: usize,
    max_pixels: u64,
) -> Option<(u32, u32, Vec<u8>)> {
    decode_png_inner(bytes, max_edge, max_idat, max_raw, max_pixels, None)
}

/// Cover-crop decode straight to target-sized BGRA (the wallpaper
/// path): rows are unfiltered and expanded one at a time, sampling
/// only the covered columns — no full-image intermediate copies
/// beyond the inflated raw buffer. Pixel selection matches
/// `wallpaper::fill_crop` exactly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_bgra_cover(
    bytes: &[u8],
    max_edge: u32,
    max_idat: usize,
    max_raw: usize,
    max_pixels: u64,
    target_w: u32,
    target_h: u32,
) -> Option<Vec<u8>> {
    if target_w == 0 || target_h == 0 {
        return None;
    }
    let (_, _, bgra) = decode_png_inner(
        bytes,
        max_edge,
        max_idat,
        max_raw,
        max_pixels,
        Some((target_w, target_h)),
    )?;
    Some(bgra)
}

#[allow(clippy::too_many_arguments)]
fn decode_png_inner(
    bytes: &[u8],
    max_edge: u32,
    max_idat: usize,
    max_raw: usize,
    max_pixels: u64,
    cover: Option<(u32, u32)>,
) -> Option<(u32, u32, Vec<u8>)> {
    const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 8 || bytes[..8] != SIGNATURE {
        return None;
    }
    let (mut width, mut height) = (0u32, 0u32);
    let (mut bit_depth, mut color_type, mut interlace) = (0u8, 0u8, 0u8);
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();
    let mut pos = 8usize;
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.checked_add(len)?;
        let data = bytes.get(start..end)?;
        match kind {
            b"IHDR" => {
                if data.len() < 13 {
                    return None;
                }
                width = u32::from_be_bytes(data[0..4].try_into().ok()?);
                height = u32::from_be_bytes(data[4..8].try_into().ok()?);
                bit_depth = data[8];
                color_type = data[9];
                interlace = data[12];
            }
            b"PLTE" => {
                for px in data.as_chunks::<3>().0 {
                    palette.push([px[0], px[1], px[2]]);
                }
            }
            b"tRNS" => trns = data.to_vec(),
            b"IDAT" => {
                if idat.len() + data.len() > max_idat {
                    return None;
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = end.checked_add(4)?;
    }
    if width == 0 || height == 0 || width > max_edge || height > max_edge || interlace != 0 {
        return None;
    }
    if u64::from(width) * u64::from(height) > max_pixels {
        return None;
    }
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    if ![1u8, 2, 4, 8, 16].contains(&bit_depth) {
        return None;
    }
    let bits_per_pixel = channels * bit_depth as usize;
    let row_bytes = (width as usize * bits_per_pixel).div_ceil(8);
    let raw_len = (row_bytes + 1).checked_mul(height as usize)?;
    if raw_len > max_raw {
        return None;
    }
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, raw_len).ok()?;
    if raw.len() != raw_len {
        return None;
    }
    // Unfilter row-by-row and expand each kept row straight into
    // the output (full size RGBA, or the cover-crop target in
    // BGRA): only the inflated raw buffer plus two row buffers
    // ever exist, never a second full-image copy.
    let bgra = cover.is_some();
    let (out_w, out_h) = cover.unwrap_or((width, height));
    let (scale, origin_x, origin_y) = match cover {
        Some((tw, th)) => {
            let (sw, sh) = (f64::from(width), f64::from(height));
            let scale = (f64::from(tw) / sw).max(f64::from(th) / sh);
            let visible_w = f64::from(tw) / scale;
            let visible_h = f64::from(th) / scale;
            (
                scale,
                ((sw - visible_w) / 2.0).max(0.0),
                ((sh - visible_h) / 2.0).max(0.0),
            )
        }
        None => (1.0, 0.0, 0.0),
    };
    let bpp = (bits_per_pixel.div_ceil(8)).max(1);
    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    let mut prev: Vec<u8> = vec![0; row_bytes];
    let mut cur: Vec<u8> = vec![0; row_bytes];
    let mut next_src = 0usize;
    for dy in 0..out_h as usize {
        let sy = if cover.is_some() {
            ((origin_y + (dy as f64 + 0.5) / scale) as usize).min((height - 1) as usize)
        } else {
            dy
        };
        while next_src <= sy {
            let row = &raw[next_src * (row_bytes + 1)..(next_src + 1) * (row_bytes + 1)];
            let (filter, data) = (row[0], &row[1..]);
            for i in 0..row_bytes {
                let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
                let b = prev[i] as i32;
                let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
                let pred = match filter {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => (a + b) / 2,
                    4 => paeth(a, b, c),
                    _ => return None,
                };
                cur[i] = data[i].wrapping_add(pred as u8);
            }
            std::mem::swap(&mut prev, &mut cur);
            next_src += 1;
        }
        // Expand samples from the current unfiltered row (`prev`).
        // 16-bit samples: bit/8 addressing is per-sample-byte for 8-bit;
        // for 16-bit each sample spans 2 bytes and the high byte is at
        // bit/8 when bit%8==0 (always true since channels*16/8 aligns).
        let sample = |row: &[u8], x: usize, channel: usize| -> u8 {
            let bit = (x * channels + channel) * bit_depth as usize;
            let byte = row[bit / 8];
            match bit_depth {
                8 => byte,
                16 => {
                    if bit.is_multiple_of(8) {
                        byte
                    } else {
                        0
                    }
                }
                1 | 2 | 4 => {
                    let shift = 8 - bit_depth as usize - (bit % 8);
                    let mask = (1u16 << bit_depth) - 1;
                    let v = ((byte >> shift) as u16 & mask) as u32;
                    ((v * 255) / mask as u32) as u8
                }
                _ => 0,
            }
        };
        for dx in 0..out_w as usize {
            let sx = if cover.is_some() {
                ((origin_x + (dx as f64 + 0.5) / scale) as usize).min((width - 1) as usize)
            } else {
                dx
            };
            let px: [u8; 4] = match color_type {
                6 => [
                    sample(&prev, sx, 0),
                    sample(&prev, sx, 1),
                    sample(&prev, sx, 2),
                    sample(&prev, sx, 3),
                ],
                2 => [
                    sample(&prev, sx, 0),
                    sample(&prev, sx, 1),
                    sample(&prev, sx, 2),
                    255,
                ],
                4 => {
                    let g = sample(&prev, sx, 0);
                    [g, g, g, sample(&prev, sx, 1)]
                }
                0 => {
                    let g = sample(&prev, sx, 0);
                    [g, g, g, 255]
                }
                3 => {
                    let idx = {
                        let bit = sx * bit_depth as usize;
                        let byte = prev[bit / 8];
                        if bit_depth == 8 {
                            byte as usize
                        } else {
                            let shift = 8 - bit_depth as usize - (bit % 8);
                            let mask = (1u16 << bit_depth) - 1;
                            ((byte >> shift) as u16 & mask) as usize
                        }
                    };
                    let rgb = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    [
                        rgb[0],
                        rgb[1],
                        rgb[2],
                        trns.get(idx).copied().unwrap_or(255),
                    ]
                }
                _ => return None,
            };
            let off = (dy * out_w as usize + dx) * 4;
            if bgra {
                out[off..off + 4].copy_from_slice(&[px[2], px[1], px[0], px[3]]);
            } else {
                out[off..off + 4].copy_from_slice(&px);
            }
        }
    }
    Some((out_w, out_h, out))
}

fn paeth(a: i32, b: i32, c: i32) -> i32 {
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Encodes RGBA8 pixels as a PNG (filter-0 rows, zlib via miniz_oxide).
pub(crate) fn encode_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(kind);
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    }
    let mut raw: Vec<u8> = Vec::with_capacity((width * 4 + 1) as usize * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let start = y * width as usize * 4;
        raw.extend_from_slice(&rgba[start..start + width as usize * 4]);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &compressed);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]); // CRC ignored by decoder
    }

    #[test]
    fn decodes_rgba8() {
        // 2x1 RGBA: red opaque, blue half-transparent. Filter byte 0.
        let raw = [0u8, 255, 0, 0, 255, 0, 0, 255, 128];
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &compressed);
        chunk(&mut png, b"IEND", &[]);
        let (w, h, rgba) = decode_rgba(&png, 512).expect("decodes");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 0, 255, 128]);
    }

    fn filter_bytes(filter: u8, cur: &[u8], prev: &[u8], bpp: usize) -> Vec<u8> {
        cur.iter()
            .enumerate()
            .map(|(i, &x)| {
                let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
                let b = prev.get(i).copied().unwrap_or(0) as i32;
                let c = if i >= bpp {
                    prev.get(i - bpp).copied().unwrap_or(0) as i32
                } else {
                    0
                };
                let pred = match filter {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => (a + b) / 2,
                    4 => paeth(a, b, c),
                    _ => unreachable!(),
                };
                x.wrapping_sub(pred as u8)
            })
            .collect()
    }

    fn png_with(
        width: u32,
        height: u32,
        depth: u8,
        color: u8,
        extra: &[u8],
        raw: &[u8],
    ) -> Vec<u8> {
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[depth, color, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        png.extend_from_slice(extra);
        chunk(&mut png, b"IDAT", &compressed);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn decodes_all_row_filters() {
        // 2x4 RGBA8; rows use Sub, Up, Average, Paeth respectively.
        let rows_data: [[u8; 8]; 4] = [
            [10, 20, 30, 255, 40, 50, 60, 128],
            [70, 80, 90, 255, 100, 110, 120, 200],
            [15, 25, 35, 255, 45, 55, 65, 90],
            [200, 150, 100, 50, 25, 75, 125, 175],
        ];
        let filters = [1u8, 2, 3, 4];
        let mut raw = Vec::new();
        let mut prev = [0u8; 8];
        for (y, row) in rows_data.iter().enumerate() {
            raw.push(filters[y]);
            raw.extend_from_slice(&filter_bytes(filters[y], row, &prev, 4));
            prev = *row;
        }
        let png = png_with(2, 4, 8, 6, &[], &raw);
        let (w, h, rgba) = decode_rgba(&png, 512).expect("filters decode");
        assert_eq!((w, h), (2, 4));
        assert_eq!(rgba, rows_data.concat());
    }

    #[test]
    fn decodes_palette_2bit_with_trns() {
        let mut extra = Vec::new();
        // PLTE: red, green, blue, white.
        let mut plte = Vec::new();
        for px in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]] {
            plte.extend_from_slice(&px);
        }
        chunk(&mut extra, b"PLTE", &plte);
        chunk(&mut extra, b"tRNS", &[255, 128]);
        // Indices 0,1,2,3 packed 2-bit: 00 01 10 11 = 0x1B.
        let raw = [0u8, 0x1B];
        let png = png_with(4, 1, 2, 3, &extra, &raw);
        let (_, _, rgba) = decode_rgba(&png, 512).expect("palette decodes");
        assert_eq!(
            rgba,
            vec![
                255, 0, 0, 255, // idx0 alpha 255
                0, 255, 0, 128, // idx1 alpha from tRNS
                0, 0, 255, 255, // idx2 default alpha
                255, 255, 255, 255,
            ]
        );
    }

    #[test]
    fn decodes_16bit_rgb_high_byte() {
        // R=0x1234 G=0xAB00 B=0x00FF -> high bytes 12 AB 00.
        let raw = [0u8, 0x12, 0x34, 0xAB, 0x00, 0x00, 0xFF];
        let png = png_with(1, 1, 16, 2, &[], &raw);
        let (_, _, rgba) = decode_rgba(&png, 512).expect("16-bit decodes");
        assert_eq!(rgba, vec![0x12, 0xAB, 0x00, 255]);
    }

    #[test]
    fn decodes_1bit_gray_scaled() {
        // Bits 1,0,1,1,0,0,1,0 -> gray 255/0 scaled.
        let raw = [0u8, 0b1011_0010];
        let png = png_with(8, 1, 1, 0, &[], &raw);
        let (_, _, rgba) = decode_rgba(&png, 512).expect("gray decodes");
        let grays: Vec<u8> = rgba.as_chunks::<4>().0.iter().map(|px| px[0]).collect();
        assert_eq!(grays, vec![255, 0, 255, 255, 0, 0, 255, 0]);
        assert!(
            rgba.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == px[1] && px[1] == px[2] && px[3] == 255)
        );
    }

    #[test]
    fn encode_roundtrips() {
        let data: Vec<u8> = (0..2 * 2 * 4).map(|i| (i * 37 % 251) as u8).collect();
        let png = encode_rgba(2, 2, &data);
        let (w, h, rgba) = decode_rgba(&png, 512).expect("roundtrip decodes");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba, data);
    }

    #[test]
    fn cover_decode_matches_fill_crop() {
        // 4x2 RGB8 columns R,G,B,W (both rows): cover to 2x2 keeps
        // the center two columns, output BGRA.
        let row: [u8; 13] = [0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let mut raw = Vec::new();
        raw.extend_from_slice(&row);
        raw.extend_from_slice(&row);
        let png = png_with(4, 2, 8, 2, &[], &raw);
        let bgra = decode_bgra_cover(&png, 512, 1 << 20, 4 << 20, u64::MAX, 2, 2).unwrap();
        assert_eq!(
            bgra,
            vec![
                0, 255, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255
            ]
        );
        // Upscale equivalence with decode + fill_crop on a gradient.
        let mut raw2 = Vec::new();
        let mut px: Vec<u8> = Vec::new();
        for i in 0..27u8 {
            px.push(i.wrapping_mul(37));
        }
        for y in 0..3 {
            raw2.push(0);
            raw2.extend_from_slice(&px[y * 9..(y + 1) * 9]);
        }
        let png2 = png_with(3, 3, 8, 2, &[], &raw2);
        let (w, h, rgba) = decode_rgba(&png2, 512).unwrap();
        let expected = crate::wallpaper::fill_crop(&rgba, w, h, 4, 4);
        let covered = decode_bgra_cover(&png2, 512, 1 << 20, 4 << 20, u64::MAX, 4, 4).unwrap();
        assert_eq!(covered, expected);
    }

    #[test]
    fn rejects_garbage_and_oversize() {
        assert!(decode_rgba(b"not a png", 512).is_none());
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&99999u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        assert!(decode_rgba(&png, 512).is_none());
    }
}
