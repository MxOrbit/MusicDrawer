use std::{
    collections::BTreeMap,
    io::{Cursor, ErrorKind},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::{Decompress, FlushDecompress, Status};
use image::{ImageError, ImageFormat, ImageReader, Limits};
use zune_jpeg::{
    JpegDecoder,
    errors::DecodeErrors,
    zune_core::{bytestream::ZCursor, options::DecoderOptions},
};

pub(super) const MAX_INPUT: usize = 16 * 1024 * 1024;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_SEGMENTS: usize = 4096;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// A successful decode supplies the score. Only established corruption supplies
/// a negative result; an unavailable or inconclusive check must preserve both files.
pub(super) fn pixels(bytes: &[u8], extension: &str) -> Result<Option<u64>> {
    ensure!(
        bytes.len() <= MAX_INPUT,
        "Image exceeds the input byte limit"
    );
    // Some image decoders can recover a partial frame from malformed data.
    // Require a complete, bounded single-image container before scoring it.
    let (format, size) = if bytes.starts_with(PNG_SIGNATURE) {
        (ImageFormat::Png, png_size(bytes)?)
    } else if bytes.starts_with(b"\xff\xd8") {
        return jpeg_pixels(bytes);
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        (ImageFormat::Gif, gif_size(bytes)?)
    } else if bytes.starts_with(b"BM") {
        (ImageFormat::Bmp, bmp_size(bytes)?)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        (ImageFormat::WebP, webp_size(bytes)?)
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        (ImageFormat::Tiff, tiff_size(bytes)?)
    } else {
        // Empty/zero-filled files and plain alphabetic placeholder text cannot be
        // any of the supported raster containers. Unknown binary and structured
        // text (including recognizable unsupported formats) remain inconclusive.
        if !unsupported_signature(bytes)
            && (bytes.iter().all(|&byte| byte == 0)
                || bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphabetic() || byte.is_ascii_whitespace()))
        {
            return Ok(None);
        }
        bail!("Unrecognized or unsupported image format for extension {extension:?}");
    };
    let Some(size) = size else {
        return Ok(None);
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_PIXELS * 8);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = match reader.decode() {
        Ok(decoded) => decoded,
        Err(ImageError::Decoding(_)) => return Ok(None),
        Err(ImageError::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
            return Ok(None);
        }
        Err(error) => return Err(error).context("Cannot establish image quality"),
    };
    ensure!(
        decoded.width() == size.width && decoded.height() == size.height,
        "Decoded image dimensions differ from its header"
    );
    Ok(Some(size.pixels()))
}

fn unsupported_signature(bytes: &[u8]) -> bool {
    [
        b"GIF".as_slice(),
        b"RIFF",
        b"8BPS",
        b"DDS ",
        b"qoif",
        b"farbfeld",
        b"%PDF-",
        b"II+\0",
        b"MM\0+",
        b"\x00\x00\x01\x00",
        b"\x00\x00\x02\x00",
        b"\xff\x0a",
        b"\xff\x4f\xff\x51",
        b"\x76\x2f\x31\x01",
        b"\x00\x00\x00\x0cJXL \r\n\x87\n",
        b"\x00\x00\x00\x0cjP  \r\n\x87\n",
    ]
    .iter()
    .any(|signature| bytes.starts_with(signature))
        || bytes.get(4..8) == Some(b"ftyp")
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    width: u32,
    height: u32,
}

impl Size {
    fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    fn check_limit(self) -> Result<()> {
        ensure!(
            self.pixels() > 0
                && self.width <= MAX_SIDE
                && self.height <= MAX_SIDE
                && self.pixels() <= MAX_PIXELS,
            "Image exceeds the decoded dimension limit"
        );
        Ok(())
    }
}

fn png_size(bytes: &[u8]) -> Result<Option<Size>> {
    let mut remaining = &bytes[PNG_SIGNATURE.len()..];
    let Some((kind, header, rest)) = png_chunk(remaining) else {
        return Ok(None);
    };
    ensure!(kind == b"IHDR", "PNG uses an unsupported header layout");
    let [
        w0,
        w1,
        w2,
        w3,
        h0,
        h1,
        h2,
        h3,
        depth,
        color,
        0,
        0,
        interlace,
    ] = *header
    else {
        return Ok(None);
    };
    let size = Size {
        width: u32::from_be_bytes([w0, w1, w2, w3]),
        height: u32::from_be_bytes([h0, h1, h2, h3]),
    };
    if size.pixels() == 0 {
        return Ok(None);
    }
    size.check_limit()?;
    ensure!(
        interlace == 0,
        "Interlaced PNG is outside the quality decoder profile"
    );
    let channels = match (color, depth) {
        (0, 1 | 2 | 4 | 8 | 16) | (3, 1 | 2 | 4 | 8) => 1,
        (2, 8 | 16) => 3,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return Ok(None),
    };
    let row_bytes = (size.width as usize * usize::from(depth) * channels).div_ceil(8) + 1;
    let mut compressed = Vec::new();
    compressed.try_reserve_exact(bytes.len())?;
    let mut saw_data = false;
    let mut closed_data = false;
    let mut palette_entries = 0;
    let mut saw_transparency = false;
    let mut saw_background = false;
    remaining = rest;
    for _ in 0..MAX_SEGMENTS {
        let Some((kind, data, rest)) = png_chunk(remaining) else {
            return Ok(None);
        };
        if saw_data && kind != b"IDAT" {
            closed_data = true;
        }
        match kind {
            b"IDAT" if !closed_data => {
                if color == 3 && palette_entries == 0 {
                    return Ok(None);
                }
                saw_data = true;
                compressed.extend_from_slice(data);
            }
            b"IEND" if data.is_empty() && !compressed.is_empty() => {
                ensure!(rest.is_empty(), "PNG contains data after the image");
                let Some(mut raw) = inflate_exact(&compressed, row_bytes * size.height as usize)?
                else {
                    return Ok(None);
                };
                let valid = if color == 3 {
                    indexed_png_rows(&mut raw, size.width as usize, depth, palette_entries)
                } else {
                    raw.chunks_exact(row_bytes).all(|row| row[0] <= 4)
                };
                return Ok(valid.then_some(size));
            }
            b"IHDR" | b"IDAT" | b"IEND" => return Ok(None),
            b"acTL" | b"fcTL" | b"fdAT" => {
                bail!("Animated PNG is outside the quality decoder profile")
            }
            // These ancillary chunks allow decompressing data independently of image dimensions.
            b"iCCP" | b"zTXt" | b"iTXt" => {
                bail!("PNG text or color profile needs a separate decode limit")
            }
            b"PLTE" => {
                let maximum = match color {
                    2 | 6 => 256,
                    3 => 1 << depth,
                    _ => return Ok(None),
                };
                if saw_data
                    || palette_entries != 0
                    || saw_transparency
                    || saw_background
                    || data.is_empty()
                    || !data.len().is_multiple_of(3)
                    || data.len() / 3 > maximum
                {
                    return Ok(None);
                }
                palette_entries = data.len() / 3;
            }
            b"tRNS" => {
                if saw_data
                    || saw_transparency
                    || !png_transparency_valid(data, color, depth, palette_entries)
                {
                    return Ok(None);
                }
                if color == 3 {
                    ensure!(
                        !data.is_empty(),
                        "Empty indexed PNG transparency is unsupported"
                    );
                }
                saw_transparency = true;
            }
            // These chunks precede PLTE when it is present. bKGD follows it,
            // and indexed bKGD and any hIST require an existing palette.
            b"cHRM" | b"gAMA" | b"sBIT" | b"sRGB" | b"cICP" if palette_entries != 0 => {
                return Ok(None);
            }
            b"bKGD" => {
                if color == 3 && palette_entries == 0 {
                    return Ok(None);
                }
                saw_background = true;
            }
            b"hIST" if palette_entries == 0 => return Ok(None),
            _ if !kind[0].is_ascii_lowercase() => bail!("Unsupported critical PNG chunk"),
            _ => {}
        }
        remaining = rest;
    }
    bail!("PNG exceeds the chunk count limit")
}

fn png_transparency_valid(data: &[u8], color: u8, depth: u8, palette_entries: usize) -> bool {
    let samples = match color {
        0 => 1,
        2 => 3,
        3 => return palette_entries > 0 && data.len() <= palette_entries,
        _ => return false, // Grayscale+alpha and RGBA already contain alpha.
    };
    let maximum = u16::MAX >> (16 - depth);
    data.len() == samples * 2
        && data
            .as_chunks::<2>()
            .0
            .iter()
            .all(|sample| u16::from_be_bytes(*sample) <= maximum)
}

fn indexed_png_rows(raw: &mut [u8], width: usize, depth: u8, palette_entries: usize) -> bool {
    let depth = usize::from(depth);
    let row_bytes = (width * depth).div_ceil(8) + 1;
    let mask = ((1_u16 << depth) - 1) as u8;
    let mut previous = &[][..];
    for row in raw.chunks_exact_mut(row_bytes) {
        let (filter, data) = row.split_at_mut(1);
        let filter = filter[0];
        if filter > 4 {
            return false;
        }
        let (mut left, mut above_left) = (0, 0);
        for (index, value) in data.iter_mut().enumerate() {
            let above = previous.get(index).copied().unwrap_or(0);
            // Indexed samples are packed into bytes. Even at depths below eight,
            // PNG filters predict the preceding byte, including any padding bits.
            let prediction = match filter {
                1 => left,
                2 => above,
                3 => ((u16::from(left) + u16::from(above)) / 2) as u8,
                4 => paeth(left, above, above_left),
                _ => 0,
            };
            *value = value.wrapping_add(prediction);
            left = *value;
            above_left = above;
        }
        for pixel in 0..width {
            let bit = pixel * depth;
            let index = (data[bit / 8] >> (8 - depth - bit % 8)) & mask;
            if usize::from(index) >= palette_entries {
                return false;
            }
        }
        previous = data;
    }
    true
}

fn paeth(left: u8, above: u8, above_left: u8) -> u8 {
    let estimate = i16::from(left) + i16::from(above) - i16::from(above_left);
    let left_error = (estimate - i16::from(left)).abs();
    let above_error = (estimate - i16::from(above)).abs();
    let corner_error = (estimate - i16::from(above_left)).abs();
    if left_error <= above_error && left_error <= corner_error {
        left
    } else if above_error <= corner_error {
        above
    } else {
        above_left
    }
}

fn png_chunk(bytes: &[u8]) -> Option<(&[u8; 4], &[u8], &[u8])> {
    let (length, bytes) = bytes.split_first_chunk::<4>()?;
    let (chunk, remainder) =
        bytes.split_at_checked(4_usize.checked_add(u32::from_be_bytes(*length) as usize)?)?;
    let (checksum, rest) = remainder.split_first_chunk::<4>()?;
    (crc32fast::hash(chunk) == u32::from_be_bytes(*checksum)).then_some(())?;
    let (kind, data) = chunk.split_first_chunk::<4>()?;
    Some((kind, data, rest))
}

// Check the checksum and require both the exact decoded byte count and the
// end of the zlib stream. One extra byte exposes oversized decoded output.
fn inflate_exact(compressed: &[u8], length: usize) -> Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    output.try_reserve_exact(length + 1)?;
    output.resize(length + 1, 0);
    let mut decoder = Decompress::new(true);
    let status = decoder.decompress(compressed, &mut output, FlushDecompress::Finish);
    if !matches!(status, Ok(Status::StreamEnd))
        || decoder.total_in() != compressed.len() as u64
        || decoder.total_out() != length as u64
    {
        return Ok(None);
    }
    output.truncate(length);
    Ok(Some(output))
}

// Enable the JPEG codec's strict mode for damaged entropy streams. Also
// check the scan boundaries, since even strict mode accepts an immediate EOI.
fn jpeg_pixels(bytes: &[u8]) -> Result<Option<u64>> {
    let Some(size) = jpeg_size(&bytes[2..])? else {
        return Ok(None);
    };
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize)
        .jpeg_set_max_scans(32);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    match decoder.decode() {
        Ok(_) => {
            let info = decoder.info().context("Missing decoded JPEG dimensions")?;
            ensure!(
                u32::from(info.width) == size.width && u32::from(info.height) == size.height,
                "Decoded JPEG dimensions differ from its header"
            );
            Ok(Some(size.pixels()))
        }
        Err(
            error @ (DecodeErrors::Unsupported(_)
            | DecodeErrors::LargeDimensions(_)
            | DecodeErrors::TooSmallOutput(..)),
        ) => Err(error.into()),
        Err(_) => Ok(None),
    }
}

fn jpeg_size(mut bytes: &[u8]) -> Result<Option<Size>> {
    let mut size = None;
    let mut scans = 0;
    let mut scanning = false;
    let mut huffman = false;
    let mut quantization = false;
    for _ in 0..MAX_SEGMENTS {
        let Some((marker, rest)) = jpeg_marker(bytes, scanning) else {
            return Ok(None);
        };
        if marker == 0xd9 {
            ensure!(rest.is_empty(), "JPEG contains data after the image");
            return Ok(size.filter(|_| scans > 0));
        }
        let Some((segment, rest)) = jpeg_segment(rest) else {
            return Ok(None);
        };
        match marker {
            0xc0 | 0xc2 => {
                ensure!(size.is_none(), "JPEG has multiple image frames");
                let [depth, h0, h1, w0, w1, components, ref descriptors @ ..] = *segment else {
                    return Ok(None);
                };
                ensure!(
                    depth == 8 && matches!(components, 1 | 3),
                    "Unsupported JPEG sample depth or component count"
                );
                let frame = Size {
                    width: u32::from(u16::from_be_bytes([w0, w1])),
                    height: u32::from(u16::from_be_bytes([h0, h1])),
                };
                // A zero height can use a deferred line count (DNL).
                ensure!(frame.pixels() > 0, "JPEG lacks fixed dimensions");
                if descriptors.len() != usize::from(components) * 3 {
                    return Ok(None);
                }
                frame.check_limit()?;
                size = Some(frame);
            }
            0xc4 => huffman = true,
            0xdb => quantization = true,
            0xda => {
                ensure!(scans < 32, "JPEG exceeds the scan count limit");
                ensure!(huffman && quantization, "JPEG lacks explicit coding tables");
                if size.is_none() {
                    return Ok(None);
                }
                scans += 1;
            }
            0xe2 if segment.starts_with(b"MPF\0") => bail!("JPEG contains a multi-picture index"),
            0xdd | 0xe0..=0xef | 0xfe => {}
            _ => bail!("Unsupported JPEG marker 0x{marker:02x}"),
        }
        scanning = marker == 0xda;
        bytes = rest;
    }
    bail!("JPEG exceeds the marker count limit")
}

fn jpeg_marker(mut bytes: &[u8], scanning: bool) -> Option<(u8, &[u8])> {
    let mut has_scan_data = false;
    loop {
        let start = if scanning {
            bytes.iter().position(|&byte| byte == 0xff)?
        } else {
            0
        };
        let (0xff, rest) = bytes.get(start..)?.split_first()? else {
            return None;
        };
        let end = rest.iter().position(|&byte| byte != 0xff)?;
        let (&marker, rest) = rest[end..].split_first()?;
        has_scan_data |= start != 0 || marker == 0;
        if !scanning || !matches!(marker, 0 | 0xd0..=0xd7) {
            return (!scanning || has_scan_data).then_some((marker, rest));
        }
        bytes = rest;
    }
}

fn jpeg_segment(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (size, bytes) = bytes.split_first_chunk::<2>()?;
    bytes.split_at_checked(usize::from(u16::from_be_bytes(*size)).checked_sub(2)?)
}

fn bmp_size(bytes: &[u8]) -> Result<Option<Size>> {
    if bytes.len() < 18 {
        return Ok(None);
    }
    let header = le32(&bytes[14..]) as usize;
    ensure!(
        matches!(header, 40 | 52 | 56 | 108 | 124),
        "Unsupported BMP header"
    );
    if bytes.len() < 14 + header {
        return Ok(None);
    }
    let declared = le32(&bytes[2..]) as usize;
    ensure!(
        declared >= bytes.len(),
        "BMP contains data beyond its declared size"
    );
    if declared != bytes.len() || le16(&bytes[26..]) != 1 {
        return Ok(None);
    }
    let width = le32(&bytes[18..]) as i32;
    let height = le32(&bytes[22..]) as i32;
    if width <= 0 || height == 0 {
        return Ok(None);
    }
    let size = Size {
        width: width as u32,
        height: height.unsigned_abs(),
    };
    size.check_limit()?;
    let depth = le16(&bytes[28..]);
    ensure!(
        le32(&bytes[30..]) == 0 && matches!(depth, 1 | 4 | 8 | 16 | 24 | 32),
        "Unsupported BMP compression or pixel layout"
    );
    if header == 124 {
        ensure!(
            le32(&bytes[126..]) == 0 && le32(&bytes[130..]) == 0,
            "BMP contains a separate color profile"
        );
    }
    let offset = le32(&bytes[10..]) as usize;
    let colors = le32(&bytes[46..]) as usize;
    let palette = if depth <= 8 {
        let maximum = 1_usize << depth;
        if colors == 0 {
            maximum
        } else {
            colors.min(maximum)
        }
    } else {
        0
    };
    let row = (size.width as usize * usize::from(depth)).div_ceil(32) * 4;
    let length = row * size.height as usize;
    let data_size = le32(&bytes[34..]) as usize;
    if offset < 14 + header + 4 * palette
        || data_size != 0 && data_size != length
        || bytes.len().saturating_sub(offset) < length
    {
        return Ok(None);
    }
    ensure!(
        bytes.len() - offset == length,
        "BMP contains data after the pixel array"
    );
    // Reduced palettes need index validation before entrusting them to the decoder.
    ensure!(
        depth > 8 || palette == 1 << depth,
        "BMP uses a reduced color table"
    );
    Ok(Some(size))
}

fn gif_size(bytes: &[u8]) -> Result<Option<Size>> {
    if bytes.len() < 13 {
        return Ok(None);
    }
    let canvas = Size {
        width: le16(&bytes[6..]).into(),
        height: le16(&bytes[8..]).into(),
    };
    if canvas.pixels() == 0 {
        return Ok(None);
    }
    canvas.check_limit()?;
    let global_colors = gif_colors(bytes[10]);
    let Some(mut rest) = bytes.get(13 + global_colors * 3..) else {
        return Ok(None);
    };
    let mut saw_image = false;
    for _ in 0..MAX_SEGMENTS {
        match rest {
            [0x3b, tail @ ..] => {
                ensure!(tail.is_empty(), "GIF contains data after the trailer");
                return Ok(saw_image.then_some(canvas));
            }
            [0x21, label, tail @ ..] => {
                ensure!(
                    matches!(label, 0xf9 | 0xfe | 0xff),
                    "GIF contains an unsupported extension"
                );
                if *label == 0xf9 && !matches!(tail, [4, _, _, _, _, 0, ..]) {
                    return Ok(None);
                }
                let Some(next) = gif_blocks(tail, None)? else {
                    return Ok(None);
                };
                rest = next;
            }
            [0x2c, tail @ ..] => {
                ensure!(
                    !saw_image,
                    "Animated GIF is outside the quality decoder profile"
                );
                if tail.len() < 9 {
                    return Ok(None);
                }
                let width = u32::from(le16(&tail[4..]));
                let height = u32::from(le16(&tail[6..]));
                if width == 0
                    || height == 0
                    || width + u32::from(le16(tail)) > canvas.width
                    || height + u32::from(le16(&tail[2..])) > canvas.height
                {
                    return Ok(None);
                }
                let local_colors = gif_colors(tail[8]);
                let colors = if local_colors == 0 {
                    global_colors
                } else {
                    local_colors
                };
                let Some((&code_size, blocks)) = tail
                    .get(9 + local_colors * 3..)
                    .and_then(<[u8]>::split_first)
                else {
                    return Ok(None);
                };
                if colors == 0 || !(2..=8).contains(&code_size) {
                    return Ok(None);
                }
                let mut compressed = Vec::new();
                compressed.try_reserve_exact(blocks.len())?;
                let Some(next) = gif_blocks(blocks, Some(&mut compressed))? else {
                    return Ok(None);
                };
                if !complete_lzw(
                    &compressed,
                    code_size,
                    colors,
                    (width * height) as usize,
                    false,
                ) {
                    return Ok(None);
                }
                saw_image = true;
                rest = next;
            }
            _ => return Ok(None),
        }
    }
    bail!("GIF exceeds the block count limit")
}

fn gif_colors(packed: u8) -> usize {
    if packed & 0x80 == 0 {
        0
    } else {
        2 << (packed & 7)
    }
}

fn gif_blocks<'a>(mut bytes: &'a [u8], mut data: Option<&mut Vec<u8>>) -> Result<Option<&'a [u8]>> {
    for _ in 0..MAX_SEGMENTS * 16 {
        let Some((&length, rest)) = bytes.split_first() else {
            return Ok(None);
        };
        if length == 0 {
            return Ok(Some(rest));
        }
        let Some((block, rest)) = rest.split_at_checked(usize::from(length)) else {
            return Ok(None);
        };
        if let Some(buffer) = &mut data {
            buffer.extend_from_slice(block);
        }
        bytes = rest;
    }
    bail!("GIF exceeds the sub-block count limit")
}

// Confirm the complete LZW stream and index count, including an explicit end code.
// The checked native decode still reconstructs the actual raster.
fn complete_lzw(
    mut bytes: &[u8],
    min_bits: u8,
    alphabet: usize,
    expected: usize,
    tiff: bool,
) -> bool {
    let clear = 1 << min_bits;
    let end = clear + 1;
    let mut next = end + 1;
    let mut width = min_bits + 1;
    let mut dictionary = [0_u16; 4096];
    let (mut previous, mut total) = (0_u16, 0);
    let (mut buffer, mut buffered) = (0_u32, 0);
    loop {
        while buffered < width {
            let Some((&byte, rest)) = bytes.split_first() else {
                return false;
            };
            if tiff {
                buffer = (buffer << 8) | u32::from(byte);
            } else {
                buffer |= u32::from(byte) << buffered;
            }
            buffered += 8;
            bytes = rest;
        }
        buffered -= width;
        let mask = (1 << width) - 1;
        let code = if tiff {
            ((buffer >> buffered) as usize) & mask
        } else {
            let code = buffer as usize & mask;
            buffer >>= width;
            code
        };
        if code == end {
            return total == expected && bytes.is_empty();
        }
        if code == clear {
            width = min_bits + 1;
            next = end + 1;
            previous = 0;
            continue;
        }
        let count = match code {
            literal if literal < clear && literal < alphabet => 1,
            index if index > end && index < next => dictionary[index],
            index if index == next && previous != 0 && next < dictionary.len() => previous + 1,
            _ => return false,
        };
        total += usize::from(count);
        if total > expected {
            return false;
        }
        if previous != 0 && next < dictionary.len() {
            dictionary[next] = previous + 1;
            next += 1;
            // TIFF uses most-significant-bit-first codes and switches one entry early.
            if next + usize::from(tiff) == 1 << width && width < 12 {
                width += 1;
            }
        }
        previous = count;
    }
}

fn webp_size(bytes: &[u8]) -> Result<Option<Size>> {
    let declared = u64::from(le32(&bytes[4..])) + 8;
    ensure!(
        declared >= bytes.len() as u64,
        "WebP contains data outside its RIFF container"
    );
    if declared != bytes.len() as u64 {
        return Ok(None);
    }
    let mut canvas = None;
    let mut frame = None;
    let mut alpha = false;
    let mut chunks = &bytes[12..];
    for _ in 0..MAX_SEGMENTS {
        if chunks.is_empty() {
            ensure!(
                canvas.is_none() || canvas == frame,
                "WebP canvas and image sizes differ"
            );
            return Ok(frame);
        }
        let Some((header, rest)) = chunks.split_first_chunk::<8>() else {
            return Ok(None);
        };
        let length = le32(&header[4..]) as usize;
        let Some((payload, tail)) = rest.split_at_checked(length) else {
            return Ok(None);
        };
        let Some(tail) = tail.get(length % 2..) else {
            return Ok(None);
        };
        match &header[..4] {
            b"VP8X" => {
                let [flags, 0, 0, 0, w0, w1, w2, h0, h1, h2] = *payload else {
                    return Ok(None);
                };
                ensure!(
                    canvas.is_none() && frame.is_none() && flags & 0xc3 == 0,
                    "Unsupported WebP feature flags or layout"
                );
                let size = Size {
                    width: u32::from_le_bytes([w0, w1, w2, 0]) + 1,
                    height: u32::from_le_bytes([h0, h1, h2, 0]) + 1,
                };
                size.check_limit()?;
                canvas = Some(size);
            }
            b"VP8 " | b"VP8L" => {
                ensure!(frame.is_none(), "WebP contains multiple images");
                let size = if &header[..4] == b"VP8 " {
                    if payload.len() < 10 || payload[3..6] != [0x9d, 1, 0x2a] || payload[0] & 1 != 0
                    {
                        return Ok(None);
                    }
                    let tag = u32::from_le_bytes([payload[0], payload[1], payload[2], 0]);
                    if (tag >> 5) as usize > payload.len() - 10 {
                        return Ok(None);
                    }
                    let (width, height) = (le16(&payload[6..]), le16(&payload[8..]));
                    ensure!((width | height) & 0xc000 == 0, "WebP requests VP8 scaling");
                    Size {
                        width: u32::from(width),
                        height: u32::from(height),
                    }
                } else {
                    ensure!(!alpha, "Unsupported WebP alpha layout");
                    if payload.len() < 6 || payload[0] != 0x2f {
                        return Ok(None);
                    }
                    let bits = le32(&payload[1..]);
                    ensure!(bits >> 29 == 0, "Unsupported VP8L version");
                    Size {
                        width: (bits & 0x3fff) + 1,
                        height: ((bits >> 14) & 0x3fff) + 1,
                    }
                };
                size.check_limit()?;
                frame = Some(size);
            }
            b"ALPH" => {
                // Alpha decode uses the declared canvas, already checked against the limits.
                let size = canvas.context("WebP alpha data has no extended canvas")?;
                if alpha || frame.is_some() || payload.is_empty() {
                    return Ok(None);
                }
                ensure!(payload[0] & 0xe3 <= 1, "Unsupported WebP alpha coding");
                if payload[0] & 3 == 0 && payload.len() as u64 != size.pixels() + 1 {
                    return Ok(None);
                }
                alpha = true;
            }
            b"ICCP" | b"EXIF" | b"XMP " => {}
            _ => bail!("Unsupported WebP chunk; image quality is inconclusive"),
        }
        chunks = tail;
    }
    bail!("WebP exceeds the chunk count limit")
}

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn tiff_size(bytes: &[u8]) -> Result<Option<Size>> {
    let Some(tiff) = Tiff::read(bytes)? else {
        return Ok(None);
    };
    let size = Size {
        width: tiff.scalar(256, 0)?,
        height: tiff.scalar(257, 0)?,
    };
    if size.pixels() == 0 {
        return Ok(None);
    }
    size.check_limit()?;
    let samples = tiff.scalar(277, 1)? as usize;
    let photometric = tiff.scalar(262, 1)?;
    let bits = tiff.values(258)?.unwrap_or_else(|| vec![1]);
    let depth = bits[0];
    let layout = match photometric {
        0 | 1 => samples == 1 && matches!(depth, 1 | 8 | 16),
        2 => matches!(samples, 3 | 4) && matches!(depth, 8 | 16),
        _ => false,
    };
    ensure!(
        layout
            && bits.len() == samples
            && bits.iter().all(|&bit| bit == depth)
            && tiff.scalar(266, 1)? == 1
            && tiff.scalar(284, 1)? == 1
            && tiff.values(339)?.is_none_or(
                |formats| formats.len() == samples && formats.iter().all(|&format| format == 1)
            ),
        "Unsupported TIFF pixel layout"
    );
    ensure!(
        tiff.scalar(254, 0)? == 0 && tiff.scalar(255, 1)? == 1,
        "TIFF contains a partial or reduced image"
    );
    let compression = tiff.scalar(259, 1)?;
    ensure!(
        matches!(compression, 1 | 5 | 8 | 32946 | 32773),
        "Unsupported TIFF compression"
    );
    let predictor = tiff.scalar(317, 1)?;
    ensure!(
        predictor == 1 || predictor == 2 && depth >= 8 && matches!(compression, 5 | 8 | 32946),
        "Unsupported TIFF predictor"
    );
    let rows = tiff.scalar(278, size.height)?.min(size.height);
    if rows == 0 {
        return Ok(None);
    }
    let row_bytes = (size.width as usize * samples * depth as usize).div_ceil(8);
    let count = size.height.div_ceil(rows) as usize;
    let (Some(offsets), Some(lengths)) = (tiff.values(273)?, tiff.values(279)?) else {
        return Ok(None);
    };
    if offsets.len() != count || lengths.len() != count {
        return Ok(None);
    }
    let mut ranges = Vec::with_capacity(count);
    for (offset, length) in offsets.into_iter().zip(lengths) {
        let range = u64::from(offset)..u64::from(offset) + u64::from(length);
        if offset < 8 || length == 0 || range.end > bytes.len() as u64 {
            return Ok(None);
        }
        let range = range.start as usize..range.end as usize;
        ensure!(
            range.end <= tiff.directory.start || range.start >= tiff.directory.end,
            "TIFF strip overlaps its directory"
        );
        ranges.push(range);
    }
    let mut ordered = ranges.clone();
    ordered.sort_unstable_by_key(|range| range.start);
    ensure!(
        ordered
            .windows(2)
            .all(|window| window[0].end <= window[1].start),
        "TIFF strips overlap"
    );
    for (index, range) in ranges.into_iter().enumerate() {
        let decoded_rows = rows.min(size.height - index as u32 * rows);
        let expected = row_bytes * decoded_rows as usize;
        let encoded = &bytes[range];
        let complete = match compression {
            1 => encoded.len() == expected,
            5 => {
                ensure!(encoded[0] == 0x80, "Unsupported TIFF LZW bit order");
                complete_lzw(encoded, 8, 256, expected, true)
            }
            32773 => packbits_complete(encoded, expected),
            _ => inflate_exact(encoded, expected)?.is_some(),
        };
        if !complete {
            return Ok(None);
        }
    }
    Ok(Some(size))
}

fn packbits_complete(mut bytes: &[u8], mut expected: usize) -> bool {
    while let Some((&control, rest)) = bytes.split_first() {
        let (input, output) = match control {
            0..=127 => (usize::from(control) + 1, usize::from(control) + 1),
            128 => (0, 0),
            _ => (1, 257 - usize::from(control)),
        };
        let (Some(rest), Some(remaining)) = (rest.get(input..), expected.checked_sub(output))
        else {
            return false;
        };
        bytes = rest;
        expected = remaining;
    }
    expected == 0
}

#[derive(Clone, Copy)]
struct TiffEndian(bool);

impl TiffEndian {
    fn short(self, bytes: &[u8]) -> u16 {
        if self.0 {
            le16(bytes)
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        }
    }

    fn long(self, bytes: &[u8]) -> u32 {
        if self.0 {
            le32(bytes)
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
    }
}

struct Tiff<'a> {
    endian: TiffEndian,
    directory: std::ops::Range<usize>,
    fields: BTreeMap<u16, (u16, &'a [u8])>,
}

impl<'a> Tiff<'a> {
    fn read(bytes: &'a [u8]) -> Result<Option<Self>> {
        if bytes.len() < 8 {
            return Ok(None);
        }
        let endian = TiffEndian(bytes[0] == b'I');
        let start = endian.long(&bytes[4..]) as usize;
        let Some((count, rest)) = bytes.get(start..).and_then(<[u8]>::split_first_chunk::<2>)
        else {
            return Ok(None);
        };
        let count = usize::from(endian.short(count));
        ensure!(
            start >= 8 && count <= 256,
            "Unsupported TIFF directory layout"
        );
        let Some((entries, next)) = rest.split_at_checked(count * 12) else {
            return Ok(None);
        };
        if next.len() < 4 {
            return Ok(None);
        }
        ensure!(
            endian.long(next) == 0,
            "Multipage TIFF is outside the quality decoder profile"
        );
        let mut fields = BTreeMap::new();
        for entry in entries.as_chunks::<12>().0 {
            let tag = endian.short(entry);
            // Keep the baseline strip-based layout and ordinary metadata only. In
            // particular we never dispatch SubIFDs, tiles, or embedded JPEGs.
            ensure!(
                matches!(tag, 254..=259 | 262 | 266 | 269..=274 | 277..=284 | 285..=297
                    | 305 | 306 | 315 | 316 | 317 | 338 | 339 | 33432),
                "Unsupported TIFF tag {tag}"
            );
            let format = endian.short(&entry[2..]);
            let unit = match format {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => bail!("Unsupported TIFF field type {format}"),
            };
            let length = u64::from(endian.long(&entry[4..])) * unit;
            if length == 0 || length > bytes.len() as u64 {
                return Ok(None);
            }
            let length = length as usize;
            let data = if length <= 4 {
                &entry[8..8 + length]
            } else {
                let offset = endian.long(&entry[8..]) as usize;
                let Some(data) = bytes.get(offset..).and_then(|tail| tail.get(..length)) else {
                    return Ok(None);
                };
                data
            };
            ensure!(
                fields.insert(tag, (format, data)).is_none(),
                "Duplicate TIFF field {tag}"
            );
        }
        let directory = start..start + 2 + count * 12 + 4;
        Ok(Some(Self {
            endian,
            directory,
            fields,
        }))
    }

    fn values(&self, tag: u16) -> Result<Option<Vec<u32>>> {
        let Some(&(format, data)) = self.fields.get(&tag) else {
            return Ok(None);
        };
        let unit = match format {
            3 => 2,
            4 => 4,
            _ => bail!("Unsupported TIFF numeric field {tag}"),
        };
        ensure!(
            data.len() / unit <= MAX_SEGMENTS,
            "TIFF field {tag} exceeds the entry limit"
        );
        let values = data
            .chunks_exact(unit)
            .map(|value| {
                if unit == 2 {
                    self.endian.short(value).into()
                } else {
                    self.endian.long(value)
                }
            })
            .collect();
        Ok(Some(values))
    }

    fn scalar(&self, tag: u16, default: u32) -> Result<u32> {
        match self.values(tag)?.as_deref() {
            None => Ok(default),
            Some(&[value]) => Ok(value),
            _ => bail!("TIFF field {tag} is not scalar"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    fn png() -> Vec<u8> {
        STANDARD
            .decode(concat!(
                "iVBORw0KGgoAAAANSUhEUgAAABIAAAAaCAIAAAA1/5ttAAAACXBIWXMAAAABAAAAAQBPJcTW",
                "AAAAHElEQVR4nGP8w0AOYCFL16i2UW2j2ka1jWojAAChfgFiXdbFvAAAAABJRU5ErkJggg=="
            ))
            .unwrap()
    }

    fn jpeg() -> Vec<u8> {
        STANDARD
            .decode(concat!(
                "/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgEBAQEBAUFBQUF",
                "BQYGBgYGBgYGBgYGBgYHBwcICAgHBwcGBgcHCAgICAkJCQgICAgJCQoKCgwMCwsODg4RERT/",
                "xABNAAEBAAAAAAAAAAAAAAAAAAAABgEBAQEAAAAAAAAAAAAAAAAAAAYHEAEAAAAAAAAAAAAA",
                "AAAAAAAAEQEAAAAAAAAAAAAAAAAAAAAA/8AAEQgAFgAUAwEiAAIRAAMRAP/aAAwDAQACEQMR",
                "AD8AiwEm38AAAAAB/9k="
            ))
            .unwrap()
    }

    fn put_crc(chunk: &mut [u8]) {
        let (body, checksum) = chunk.split_at_mut(chunk.len() - 4);
        checksum.copy_from_slice(&crc32fast::hash(body).to_be_bytes());
    }

    type Chunk<'a> = (&'a [u8; 4], &'a [u8]);

    fn png_fixture(
        size: Size,
        depth: u8,
        color: u8,
        rows: &[u8],
        before_idat: &[Chunk<'_>],
        after_idat: &[Chunk<'_>],
    ) -> Vec<u8> {
        fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = output.len();
            output.extend_from_slice(kind);
            output.extend_from_slice(data);
            output.extend_from_slice(&crc32fast::hash(&output[start..]).to_be_bytes());
        }
        let mut png = PNG_SIGNATURE.to_vec();
        let mut header = size.width.to_be_bytes().to_vec();
        header.extend_from_slice(&size.height.to_be_bytes());
        header.extend_from_slice(&[depth, color, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &header);

        // A zlib stream containing a single stored block, with a real Adler-32.
        let length = u16::try_from(rows.len()).unwrap();
        let mut idat = vec![0x78, 0x01, 0x01];
        idat.extend_from_slice(&length.to_le_bytes());
        idat.extend_from_slice(&(!length).to_le_bytes());
        idat.extend_from_slice(rows);
        let (low, high) = rows.iter().fold((1_u32, 0_u32), |(low, high), &byte| {
            let low = (low + u32::from(byte)) % 65_521;
            (low, (high + low) % 65_521)
        });
        idat.extend_from_slice(&((high << 16) | low).to_be_bytes());
        for &(kind, data) in before_idat {
            chunk(&mut png, kind, data);
        }
        chunk(&mut png, b"IDAT", &idat);
        for &(kind, data) in after_idat {
            chunk(&mut png, kind, data);
        }
        chunk(&mut png, b"IEND", &[]);
        png
    }

    fn indexed_png(depth: u8, width: u32, rows: &[u8], palettes: &[&[u8]], late: bool) -> Vec<u8> {
        let row_bytes = (width as usize * usize::from(depth)).div_ceil(8) + 1;
        let size = Size {
            width,
            height: (rows.len() / row_bytes) as u32,
        };
        let palettes: Vec<Chunk<'_>> = palettes.iter().map(|&data| (b"PLTE", data)).collect();
        let (before, after) = if late {
            (&[][..], palettes.as_slice())
        } else {
            (palettes.as_slice(), &[][..])
        };
        png_fixture(size, depth, 3, rows, before, after)
    }

    #[test]
    fn png_validates_palette_and_transparency_for_all_color_types() {
        let check = |(color, depth, width): (u8, u8, u32),
                     before: &[Chunk<'_>],
                     after: &[Chunk<'_>],
                     expected| {
            let channels = [1, 0, 3, 1, 2, 0, 4][usize::from(color)];
            let row_bytes = (width as usize * usize::from(depth) * channels).div_ceil(8) + 1;
            let size = Size { width, height: 2 };
            let image = png_fixture(size, depth, color, &vec![0; row_bytes * 2], before, after);
            let result = pixels(&image, "png");
            assert_eq!(result.unwrap(), expected, "color {color} depth {depth}");
        };
        let palette: Chunk<'_> = (b"PLTE", &[0, 0, 0, 1, 2, 3]);
        let rgb_alpha: Chunk<'_> = (b"tRNS", &[0, 255, 0, 0, 0, 1]);
        let rgb = (2, 8, 4);
        check((2, 8, 2), &[], &[], Some(4));
        check(rgb, &[palette, rgb_alpha], &[], Some(8));
        check(rgb, &[(b"PLTE", &[1, 2])], &[], None);
        check(rgb, &[(b"PLTE", &[0; 257 * 3])], &[], None);
        check(rgb, &[palette, palette], &[], None);
        check(rgb, &[], &[palette], None);
        check(rgb, &[rgb_alpha, palette], &[], None);
        check(rgb, &[rgb_alpha, rgb_alpha], &[], None);
        check(rgb, &[], &[rgb_alpha], None);
        check(rgb, &[(b"tRNS", &[0; 5])], &[], None);
        check(rgb, &[(b"tRNS", &[1, 0, 0, 0, 0, 0])], &[], None);
        check((2, 16, 4), &[(b"tRNS", &[255; 6])], &[], Some(8));

        check((0, 2, 4), &[(b"tRNS", &[0, 3])], &[], Some(8));
        check((0, 2, 4), &[(b"tRNS", &[0, 4])], &[], None);
        check((0, 8, 4), &[palette], &[], None);
        check((4, 8, 4), &[], &[], Some(8));
        check((4, 8, 4), &[palette], &[], None);
        check((4, 8, 4), &[(b"tRNS", &[0, 0])], &[], None);
        check((6, 8, 4), &[palette], &[], Some(8));
        check((6, 8, 4), &[rgb_alpha], &[], None);

        let indexed = (3, 2, 4);
        let indexed_alpha: Chunk<'_> = (b"tRNS", &[100]);
        check(indexed, &[palette, indexed_alpha], &[], Some(8));
        check(indexed, &[indexed_alpha, palette], &[], None);
        check(indexed, &[palette, (b"tRNS", &[0, 1, 2])], &[], None);
    }

    #[test]
    fn indexed_png_requires_palette_and_valid_reconstructed_indices() {
        let palette = [0, 0, 0, 0, 9, 0, 0, 0, 9];
        let rows = [0, 0, 1, 2, 1, 1, 1, 0]; // Sub restores [1, 2, 2] on row two.
        let valid = indexed_png(8, 3, &rows, &[&palette], false);
        let invalid = [
            indexed_png(8, 3, &rows, &[], false),
            indexed_png(8, 3, &rows, &[&palette], true),
            indexed_png(8, 3, &rows, &[&palette, &palette], false),
            indexed_png(8, 3, &rows, &[&palette[..8]], false),
            // The stored values fit the palette. Sub and Up reconstruct index 3.
            indexed_png(8, 3, &[0, 0, 1, 2, 1, 1, 1, 1], &[&palette], false),
            indexed_png(8, 3, &[0, 0, 1, 2, 2, 1, 1, 1], &[&palette], false),
            indexed_png(2, 3, &[0, 0b00_11_10_00], &[&palette], false),
        ];
        assert_eq!(pixels(&valid, "png").unwrap(), Some(6));
        for bytes in invalid {
            assert_eq!(pixels(&bytes, "png").unwrap(), None);
        }
        // The unused two low bits of a packed row need not name a palette entry.
        let packed = indexed_png(2, 3, &[0, 0b00_01_10_11], &[&palette], false);
        assert_eq!(pixels(&packed, "png").unwrap(), Some(3));
        let all_filters = [
            0, 0, 1, 2, 1, 2, 254, 1, 2, 255, 2, 255, 3, 2, 255, 2, 4, 255, 1, 254,
        ];
        let all_filters = indexed_png(8, 3, &all_filters, &[&palette], false);
        assert_eq!(pixels(&all_filters, "png").unwrap(), Some(15));
    }

    #[test]
    fn compares_complete_png_and_jpeg_decodes() {
        let png = png();
        let jpeg = jpeg();
        assert_eq!(pixels(&png, "PNG").unwrap(), Some(18 * 26));
        assert_eq!(pixels(&jpeg, "jpeg").unwrap(), Some(20 * 22));
        assert_eq!(pixels(&jpeg, "png").unwrap(), Some(20 * 22));
        assert_eq!(pixels(&png, "jpg").unwrap(), Some(18 * 26));
        assert_eq!(pixels(b"not an image", "png").unwrap(), None);
        assert_eq!(pixels(&[0; 128], "png").unwrap(), None);

        let mut broken_crc = png.clone();
        broken_crc[24] ^= 1;
        assert_eq!(pixels(&broken_crc, "png").unwrap(), None);

        // Shorten IDAT and update its CRC without changing the image header or IEND.
        let idat = png.windows(4).position(|part| part == b"IDAT").unwrap();
        let length = 28;
        let mut broken_stream = png.clone();
        broken_stream.drain(idat + 4 + length - 2..idat + 4 + length);
        broken_stream[idat - 4..idat].copy_from_slice(&(length as u32 - 2).to_be_bytes());
        put_crc(&mut broken_stream[idat..idat + length + 6]);
        assert_eq!(pixels(&broken_stream, "png").unwrap(), None);

        // Leave a valid JPEG header and EOI marker but remove the entropy-coded scan.
        let scan = jpeg
            .windows(2)
            .position(|part| part == b"\xff\xda")
            .unwrap();
        let header = u16::from_be_bytes([jpeg[scan + 2], jpeg[scan + 3]]) as usize;
        let mut broken_jpeg = jpeg.clone();
        broken_jpeg.drain(scan + 2 + header..jpeg.len() - 2);
        assert_eq!(pixels(&broken_jpeg, "jpg").unwrap(), None);
        assert_eq!(pixels(&jpeg[..jpeg.len() - 2], "jpg").unwrap(), None);
    }

    #[test]
    fn verifies_static_gif_bmp_webp_and_tiff() {
        let fixtures = [
            (
                "gif",
                "R0lGODdhAwACAKIAAAAAAAAA//8AAAD/AP///wAAAAAAAAAAACH5BAQAAAAALAAAAAADAAIAAAMECDIbCQA7",
            ),
            (
                "bmp",
                concat!(
                    "Qk1OAAAAAAAAADYAAAAoAAAAAwAAAAIAAAABABgAAAAAABgAAAAAAAAAAAAAAAAAAAAAAAAAAAD/",
                    "AP8A/wAAAAAAAAAAAAD/AP8AAAAA",
                ),
            ),
            (
                "webp",
                concat!(
                    "UklGRlQAAABXRUJQVlA4IEgAAABwAgCdASoDAAIAAgA0JagCdEcAfoBlgALNov+wAP7zRC9+0P/u",
                    "D89X7daIEbJo4CfxqThjEfv/vPglGDf/28/N/LTsG/tYAAA=",
                ),
            ),
            (
                "webp",
                "UklGRiwAAABXRUJQVlA4TB8AAAAvAkAAAB8gEEjaH3qN+RcQFPk/2vwHsqXgGywR/Y8AAA==",
            ),
            (
                "tiff",
                concat!(
                    "SUkqAEAAAAD+AAD//gAB/wAA//4AAP/+AAD/AAgACAAIAEgAAAABAAAASAAAAAEAAABMYXZj",
                    "NjMuMjQuMTAwAA4A/gAEAAEAAAAAAAAAAAEEAAEAAAADAAAAAQEEAAEAAAACAAAAAgEDAAMA",
                    "AAAcAAAAAwEDAAEAAAAFgAAABgEDAAEAAAACAAAAEQEEAAEAAAAIAAAAFQEDAAEAAAADAAAA",
                    "FgEEAAEAAAAzAwAAFwEEAAEAAAATAAAAGgEFAAEAAAAiAAAAGwEFAAEAAAAqAAAAKAEDAAEA",
                    "AAACAAAAMQECAA4AAAAyAAAAAAAAAA==",
                ),
            ),
            (
                "tiff",
                concat!(
                    "SUkqABYAAACAACBP+BACCQSBwV/wEBAA/gAEAAEAAAAAAAAAAAEDAAEAAAADAAAAAQEDAAEA",
                    "AAACAAAAAgEDAAMAAADsAAAAAwEDAAEAAAAFAAAABgEDAAEAAAACAAAAEQEEAAEAAAAIAAAA",
                    "EgEDAAEAAAABAAAAFQEDAAEAAAADAAAAFgEDAAEAAAACAAAAFwEEAAEAAAAOAAAAGgEFAA",
                    "EAAADcAAAAGwEFAAEAAADkAAAAHAEDAAEAAAABAAAAKAEDAAEAAAACAAAAMQECAA4AAADy",
                    "AAAAAAAAAEgAAAABAAAASAAAAAEAAAAIAAgACABMYXZjNjMuMjQuMTAwAA==",
                ),
            ),
        ];
        for (extension, encoded) in fixtures {
            let bytes = STANDARD.decode(encoded).unwrap();
            let result = pixels(&bytes, "png");
            let truncated = pixels(&bytes[..bytes.len() - 1], extension);
            assert_eq!(result.unwrap(), Some(6), "{extension}");
            assert_eq!(truncated.unwrap(), None, "{extension}");
        }

        // Leave the lossy image's header and RIFF bounds valid after truncation.
        let mut lossy = STANDARD.decode(fixtures[2].1).unwrap();
        lossy.truncate(lossy.len() - 4);
        let riff_size = lossy.len() as u32 - 8;
        let data_size = lossy.len() as u32 - 20;
        lossy[4..8].copy_from_slice(&riff_size.to_le_bytes());
        lossy[16..20].copy_from_slice(&data_size.to_le_bytes());
        assert_eq!(pixels(&lossy, "webp").unwrap(), None);
    }

    #[test]
    fn leaves_unverified_images_to_the_caller() {
        let png = png();
        for unsupported in [
            b"qoif".as_slice(),
            b"farbfeld",
            b"<svg xmlns='urn:image'/>",
            b"\0\0\0\x18ftypavif",
            b"II+\0",
        ] {
            assert!(pixels(unsupported, "png").is_err());
        }
        assert!(pixels(&vec![0; MAX_INPUT + 1], "png").is_err());

        let mut oversized = png.clone();
        oversized[16..20].copy_from_slice(&(MAX_SIDE + 1).to_be_bytes());
        put_crc(&mut oversized[12..33]);
        assert!(pixels(&oversized, "png").is_err());

        let mut extra = jpeg();
        extra.push(0);
        assert!(pixels(&extra, "jpg").is_err());

        let mut interlaced = png;
        interlaced[28] = 1;
        put_crc(&mut interlaced[12..33]);
        assert!(pixels(&interlaced, "png").is_err());
    }
}
