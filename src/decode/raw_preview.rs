use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::DecodeError;

const FUJI_RAF_MAGIC: &[u8] = b"FUJIFILMCCD-RAW";
const MAX_PREVIEW_BYTES: usize = 256 * 1024 * 1024;
const MAX_IFD_COUNT: usize = 64;
const MAX_IFD_ENTRIES: usize = 4096;
const MAX_TAG_ARRAY_COUNT: u32 = 4096;

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn read_u16(self, bytes: &[u8]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes([bytes[0], bytes[1]]),
            Self::Big => u16::from_be_bytes([bytes[0], bytes[1]]),
        }
    }

    fn read_u32(self, bytes: &[u8]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            Self::Big => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        }
    }
}

/// Extracts the largest valid embedded JPEG preview from a RAW photo file.
///
/// Supports Fuji `.raf`, TIFF/EXIF-based RAWs (`.dng`, `.nef`, `.arw`, `.cr2`, `.orf`, `.rw2`),
/// ISO-BMFF RAWs (`.cr3` `PRVW`/`THMB` boxes), and falls back to scanning valid embedded
/// `0xFF 0xD8 .. 0xFF 0xD9` JPEG streams while rejecting lossless `SOF3` sensor data.
pub fn extract_raw_embedded_jpeg(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);

    if file_len < 16 {
        return Err(DecodeError::NoEmbeddedPreview(path.display().to_string()));
    }

    let mut header = [0u8; 16];
    reader.read_exact(&mut header)?;

    if header.starts_with(FUJI_RAF_MAGIC)
        && let Some(jpeg) = try_fuji_raf(&mut reader, file_len)?
    {
        return Ok(jpeg);
    }

    if parse_tiff_header(&header).is_some()
        && let Some(jpeg) = try_tiff(&mut reader, &header, file_len)?
    {
        return Ok(jpeg);
    }

    if &header[4..8] == b"ftyp"
        && let Some(jpeg) = try_iso_bmff(&mut reader, file_len)?
    {
        return Ok(jpeg);
    }

    if let Some(jpeg) = fallback_scan_embedded_jpeg(&mut reader, file_len)? {
        return Ok(jpeg);
    }

    Err(DecodeError::NoEmbeddedPreview(path.display().to_string()))
}

pub(crate) fn read_isobmff_box_header<R: Read + Seek>(
    reader: &mut R,
    pos: u64,
    end: u64,
) -> Option<([u8; 4], u64, u64)> {
    if pos + 8 > end {
        return None;
    }
    reader.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let size32 = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload_start, box_end) = match size32 {
        0 => (pos + 8, end),
        1 => {
            if pos + 16 > end {
                return None;
            }
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (pos + 16, pos.saturating_add(size64).min(end))
        }
        n if n >= 8 => (pos + 8, pos.saturating_add(n).min(end)),
        _ => return None,
    };

    (payload_start <= box_end).then_some((box_type, payload_start, box_end))
}

fn try_fuji_raf<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    if file_len < 0x5C {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(0x54))?;
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    let offset = u64::from(u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]));
    let len = u64::from(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]));

    read_valid_jpeg_candidate(reader, offset, len, file_len)
}

fn parse_tiff_header(header: &[u8; 16]) -> Option<(Endian, u64)> {
    let endian = match &header[0..4] {
        b"II\x2A\x00" | b"II\x55\x00" | b"IIRO" | b"IIRS" => Endian::Little,
        b"MM\x00\x2A" => Endian::Big,
        _ => return None,
    };
    let ifd0_offset = u64::from(endian.read_u32(&header[4..8]));
    Some((endian, ifd0_offset))
}

fn try_tiff<R: Read + Seek>(
    reader: &mut R,
    header: &[u8; 16],
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    let Some((endian, ifd0_offset)) = parse_tiff_header(header) else {
        return Ok(None);
    };

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    let mut candidates: Vec<(u64, u64)> = Vec::new();

    if ifd0_offset != 0 && ifd0_offset < file_len {
        queue.push_back(ifd0_offset);
    }

    while let Some(ifd_offset) = queue.pop_front() {
        if visited.len() >= MAX_IFD_COUNT || !visited.insert(ifd_offset) {
            continue;
        }
        if ifd_offset + 2 > file_len {
            continue;
        }

        reader.seek(SeekFrom::Start(ifd_offset))?;
        let mut count_buf = [0u8; 2];
        if reader.read_exact(&mut count_buf).is_err() {
            continue;
        }
        let entry_count = usize::from(endian.read_u16(&count_buf));
        if entry_count == 0 || entry_count > MAX_IFD_ENTRIES {
            continue;
        }
        let body_len = entry_count * 12 + 4;
        if ifd_offset + 2 + body_len as u64 > file_len {
            continue;
        }

        let mut body = vec![0u8; body_len];
        if reader.read_exact(&mut body).is_err() {
            continue;
        }

        let mut jpeg_offset = None;
        let mut jpeg_len = None;
        let mut compression = None;
        let mut photometric = None;
        let mut strip_offsets = None;
        let mut strip_counts = None;
        let mut rw2_jpg_from_raw = None;

        for idx in 0..entry_count {
            let entry = &body[idx * 12..(idx + 1) * 12];
            let tag = endian.read_u16(&entry[0..2]);
            let typ = endian.read_u16(&entry[2..4]);
            let count = endian.read_u32(&entry[4..8]);
            let val_bytes = &entry[8..12];

            match tag {
                0x0103 => {
                    if let Some(vals) =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len)
                    {
                        compression = vals.first().copied();
                    }
                }
                0x0106 => {
                    if let Some(vals) =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len)
                    {
                        photometric = vals.first().copied();
                    }
                }
                0x0111 => {
                    strip_offsets =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len);
                }
                0x0117 => {
                    strip_counts = read_tiff_uints(reader, endian, typ, count, val_bytes, file_len);
                }
                0x014A | 0x8769 => {
                    if let Some(sub_offsets) =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len)
                    {
                        for off in sub_offsets {
                            if off != 0 && off < file_len {
                                queue.push_back(off);
                            }
                        }
                    }
                }
                0x0201 => {
                    if let Some(vals) =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len)
                    {
                        jpeg_offset = vals.first().copied();
                    }
                }
                0x0202 => {
                    if let Some(vals) =
                        read_tiff_uints(reader, endian, typ, count, val_bytes, file_len)
                    {
                        jpeg_len = vals.first().copied();
                    }
                }
                // Panasonic RW2 JpgFromRaw (stored as BYTE/UNDEFINED offset + byte count)
                0x002E if matches!(typ, 1 | 7) && count > 4 => {
                    let off = u64::from(endian.read_u32(val_bytes));
                    rw2_jpg_from_raw = Some((off, u64::from(count)));
                }
                _ => {}
            }
        }

        if let (Some(off), Some(len)) = (jpeg_offset, jpeg_len) {
            candidates.push((off, len));
        }

        // TIFF JPEG-compressed strips (old-style JPEG=6 or JPEG=7), excluding raw CFA / LinearRaw
        if matches!(compression, Some(6 | 7))
            && !matches!(photometric, Some(32803 | 34892))
            && let (Some(offs), Some(cnts)) = (strip_offsets, strip_counts)
            && offs.len() == cnts.len()
            && !offs.is_empty()
        {
            let contiguous = offs
                .windows(2)
                .zip(cnts.iter())
                .all(|(pair, &cnt)| pair[0].saturating_add(cnt) == pair[1]);
            if contiguous {
                let total_len: u64 = cnts.iter().copied().sum();
                candidates.push((offs[0], total_len));
            }
        }

        if let Some((off, len)) = rw2_jpg_from_raw {
            candidates.push((off, len));
        }

        let next_ifd = u64::from(endian.read_u32(&body[entry_count * 12..entry_count * 12 + 4]));
        if next_ifd != 0 && next_ifd < file_len {
            queue.push_back(next_ifd);
        }
    }

    pick_largest_valid_candidate(reader, &mut candidates, file_len)
}

fn read_tiff_uints<R: Read + Seek>(
    reader: &mut R,
    endian: Endian,
    typ: u16,
    count: u32,
    val_bytes: &[u8],
    file_len: u64,
) -> Option<Vec<u64>> {
    if count == 0 || count > MAX_TAG_ARRAY_COUNT {
        return None;
    }
    let elem_size = match typ {
        1 | 7 => 1usize,  // BYTE / UNDEFINED
        3 => 2usize,      // SHORT
        4 | 13 => 4usize, // LONG / IFD
        _ => return None,
    };

    let count_usize = count as usize;
    let total_bytes = elem_size.checked_mul(count_usize)?;

    let mut owned;
    let raw: &[u8] = if total_bytes <= 4 {
        &val_bytes[..total_bytes]
    } else {
        let offset = u64::from(endian.read_u32(val_bytes));
        if offset.checked_add(total_bytes as u64)? > file_len {
            return None;
        }
        let saved = reader.stream_position().ok()?;
        reader.seek(SeekFrom::Start(offset)).ok()?;
        owned = vec![0u8; total_bytes];
        let read_res = reader.read_exact(&mut owned);
        let _ = reader.seek(SeekFrom::Start(saved));
        read_res.ok()?;
        &owned
    };

    let mut out = Vec::with_capacity(count_usize);
    for chunk in raw.chunks_exact(elem_size) {
        let val = match elem_size {
            1 => u64::from(chunk[0]),
            2 => u64::from(endian.read_u16(chunk)),
            4 => u64::from(endian.read_u32(chunk)),
            _ => unreachable!(),
        };
        out.push(val);
    }
    Some(out)
}

fn try_iso_bmff<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    let mut candidates = Vec::new();
    scan_isobmff_range(reader, 0, file_len, 0, &mut candidates)?;
    pick_largest_valid_candidate(reader, &mut candidates, file_len)
}

fn scan_isobmff_range<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: u8,
    candidates: &mut Vec<(u64, u64)>,
) -> Result<(), DecodeError> {
    if depth > 8 {
        return Ok(());
    }
    let mut pos = start;
    while let Some((box_type, payload_start, box_end)) = read_isobmff_box_header(reader, pos, end) {
        match &box_type {
            b"moov" | b"trak" | b"udta" => {
                scan_isobmff_range(reader, payload_start, box_end, depth + 1, candidates)?;
            }
            b"uuid" if payload_start + 24 <= box_end => {
                scan_isobmff_range(reader, payload_start + 16, box_end, depth + 1, candidates)?;
            }
            b"PRVW" | b"THMB" => {
                let payload_len = box_end - payload_start;
                let probe_len = payload_len.min(256) as usize;
                if probe_len >= 4 {
                    reader.seek(SeekFrom::Start(payload_start))?;
                    let mut probe = vec![0u8; probe_len];
                    reader.read_exact(&mut probe)?;
                    if let Some(rel) = probe.windows(2).position(|w| w == [0xFF, 0xD8]) {
                        let soi_off = payload_start + rel as u64;
                        candidates.push((soi_off, box_end - soi_off));
                    }
                }
            }
            _ => {}
        }

        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    Ok(())
}

fn pick_largest_valid_candidate<R: Read + Seek>(
    reader: &mut R,
    candidates: &mut Vec<(u64, u64)>,
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    candidates.sort_by_key(|&(_, len)| std::cmp::Reverse(len));
    candidates.dedup();
    for &(off, len) in candidates.iter() {
        if let Some(bytes) = read_valid_jpeg_candidate(reader, off, len, file_len)? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

fn read_valid_jpeg_candidate<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    len: u64,
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    if len < 4 || len > MAX_PREVIEW_BYTES as u64 {
        return Ok(None);
    }
    let Some(end) = offset.checked_add(len) else {
        return Ok(None);
    };
    if end > file_len {
        return Ok(None);
    }
    if !validate_jpeg_stream_at(reader, offset, len)? {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(offset))?;
    let mut out = vec![0u8; len as usize];
    reader.read_exact(&mut out)?;
    Ok(Some(out))
}

fn parse_valid_sof_segment_len(hdr: &[u8; 8]) -> Option<usize> {
    let seg_len = usize::from(u16::from_be_bytes([hdr[0], hdr[1]]));
    let precision = hdr[2];
    let height = u16::from_be_bytes([hdr[3], hdr[4]]);
    let width = u16::from_be_bytes([hdr[5], hdr[6]]);
    let components = hdr[7];
    (seg_len >= 8 && precision == 8 && width > 0 && height > 0 && matches!(components, 1 | 3 | 4))
        .then_some(seg_len)
}

/// Validates from the stream header alone (without reading the image payload) that the slice
/// begins with SOI `0xFF 0xD8` and contains an 8-bit baseline/extended/progressive SOF marker
/// (`SOF0`/`SOF1`/`SOF2`), rejecting `SOF3` lossless sensor streams and non-JPEG data.
fn validate_jpeg_stream_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    len: u64,
) -> Result<bool, DecodeError> {
    if len < 4 {
        return Ok(false);
    }
    reader.seek(SeekFrom::Start(offset))?;
    let mut soi = [0u8; 2];
    reader.read_exact(&mut soi)?;
    if soi != [0xFF, 0xD8] {
        return Ok(false);
    }

    let mut pos = 2u64;
    while pos + 2 <= len {
        let mut b = [0u8; 1];
        reader.read_exact(&mut b)?;
        pos += 1;
        if b[0] != 0xFF {
            return Ok(false);
        }

        let mut marker = 0xFFu8;
        while marker == 0xFF {
            if pos >= len {
                return Ok(false);
            }
            reader.read_exact(&mut b)?;
            pos += 1;
            marker = b[0];
        }

        match marker {
            0x00 | 0x01 | 0xD0..=0xD7 => continue,
            0xD8..=0xDA => return Ok(false),
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Ok(false),
            0xC0..=0xC2 => {
                if pos + 8 > len {
                    return Ok(false);
                }
                let mut hdr = [0u8; 8];
                reader.read_exact(&mut hdr)?;
                return Ok(parse_valid_sof_segment_len(&hdr)
                    .is_some_and(|seg_len| pos + seg_len as u64 <= len));
            }
            _ => {
                if pos + 2 > len {
                    return Ok(false);
                }
                let mut lb = [0u8; 2];
                reader.read_exact(&mut lb)?;
                let seg_len = u64::from(u16::from_be_bytes(lb));
                if seg_len < 2 || pos + seg_len > len {
                    return Ok(false);
                }
                let skip = seg_len - 2;
                reader.seek(SeekFrom::Current(skip as i64))?;
                pos += seg_len;
            }
        }
    }

    Ok(false)
}

fn fallback_scan_embedded_jpeg<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<Vec<u8>>, DecodeError> {
    if file_len > MAX_PREVIEW_BYTES as u64 {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(0))?;
    let mut data = Vec::with_capacity(file_len as usize);
    reader.read_to_end(&mut data)?;

    let mut best: Option<(usize, usize)> = None;
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let Some(rel) = data[i..].windows(2).position(|w| w == [0xFF, 0xD8]) else {
            break;
        };
        let start = i + rel;
        if let Some(end) = find_valid_jpeg_end(&data, start) {
            let best_len = best.map_or(0, |(s, e)| e - s);
            if end - start > best_len {
                best = Some((start, end));
            }
            i = end;
        } else {
            i = start + 2;
        }
    }

    Ok(best.map(|(s, e)| data[s..e].to_vec()))
}

fn find_valid_jpeg_end(data: &[u8], start: usize) -> Option<usize> {
    if !data
        .get(start..start + 2)
        .is_some_and(|s| s == [0xFF, 0xD8])
    {
        return None;
    }
    let mut pos = start + 2;
    let mut saw_valid_sof = false;
    let mut in_scan = false;

    while pos < data.len() {
        if !in_scan {
            if data[pos] != 0xFF {
                return None;
            }
            pos += 1;
            while pos < data.len() && data[pos] == 0xFF {
                pos += 1;
            }
            if pos >= data.len() {
                return None;
            }
            let marker = data[pos];
            pos += 1;
            match marker {
                0x00 | 0x01 | 0xD0..=0xD7 => continue,
                0xD8 => return None,
                0xD9 => return saw_valid_sof.then_some(pos),
                0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return None,
                0xC0..=0xC2 => {
                    let hdr: [u8; 8] = data.get(pos..pos + 8)?.try_into().ok()?;
                    let seg_len = parse_valid_sof_segment_len(&hdr)?;
                    if pos + seg_len > data.len() {
                        return None;
                    }
                    saw_valid_sof = true;
                    pos += seg_len;
                }
                0xDA => {
                    if !saw_valid_sof || pos + 2 > data.len() {
                        return None;
                    }
                    let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    if seg_len < 2 || pos + seg_len > data.len() {
                        return None;
                    }
                    pos += seg_len;
                    in_scan = true;
                }
                _ => {
                    if pos + 2 > data.len() {
                        return None;
                    }
                    let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    if seg_len < 2 || pos + seg_len > data.len() {
                        return None;
                    }
                    pos += seg_len;
                }
            }
        } else {
            let rel_ff = data[pos..].iter().position(|&b| b == 0xFF)?;
            pos += rel_ff + 1;
            while pos < data.len() && data[pos] == 0xFF {
                pos += 1;
            }
            if pos >= data.len() {
                return None;
            }
            let marker = data[pos];
            pos += 1;
            match marker {
                0x00 | 0xD0..=0xD7 => continue,
                0xD9 => return Some(pos),
                0xD8 => return None,
                0xDA => {
                    if pos + 2 > data.len() {
                        return None;
                    }
                    let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    if seg_len < 2 || pos + seg_len > data.len() {
                        return None;
                    }
                    pos += seg_len;
                }
                _ => {
                    // Progressive multi-scan marker (e.g. DHT/DRI before next SOS)
                    if pos + 2 > data.len() {
                        return None;
                    }
                    let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    if seg_len < 2 || pos + seg_len > data.len() {
                        return None;
                    }
                    pos += seg_len;
                    in_scan = false;
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode_jpeg_bytes_srgb;
    use img_parts::ImageEXIF;
    use img_parts::jpeg::Jpeg;
    use jpeg_encoder::{ColorType, Encoder};
    use tempfile::TempDir;

    fn encode_test_jpeg(w: u16, h: u16, rgb_fill: [u8; 3], quality: u8) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            pixels.extend_from_slice(&rgb_fill);
        }
        let mut out = Vec::new();
        let encoder = Encoder::new(&mut out, quality);
        encoder.encode(&pixels, w, h, ColorType::Rgb).unwrap();
        out
    }

    fn build_tiff_ifd_le(entries: &[(u16, u16, u32, u32)], next_ifd_offset: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, typ, count, val_or_off) in entries {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val_or_off.to_le_bytes());
        }
        buf.extend_from_slice(&next_ifd_offset.to_le_bytes());
        buf
    }

    #[test]
    fn extracts_embedded_jpeg_from_fuji_raf_fixture() {
        let dir = TempDir::new().unwrap();
        let raf_path = dir.path().join("DSCF0001.RAF");

        let jpeg_payload = encode_test_jpeg(16, 12, [40, 180, 90], 95);
        let jpeg_offset: u32 = 0x100;
        let jpeg_len = jpeg_payload.len() as u32;

        let mut raf = vec![0u8; jpeg_offset as usize];
        raf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        raf[0x54..0x58].copy_from_slice(&jpeg_offset.to_be_bytes());
        raf[0x58..0x5C].copy_from_slice(&jpeg_len.to_be_bytes());
        raf.extend_from_slice(&jpeg_payload);
        // Append trailing mock CFA sensor bytes that must not corrupt preview extraction
        raf.extend_from_slice(&[0xFF, 0xD8, 0x12, 0x34, 0xFF, 0xD9]);
        std::fs::write(&raf_path, &raf).unwrap();

        let extracted = extract_raw_embedded_jpeg(&raf_path).unwrap();
        assert!(extracted.starts_with(&[0xFF, 0xD8]));
        assert_eq!(extracted, jpeg_payload);

        let decoded = decode_jpeg_bytes_srgb(&extracted, 1).unwrap();
        assert_eq!((decoded.width, decoded.height), (16, 12));
    }

    #[test]
    fn extracts_largest_embedded_jpeg_from_tiff_dng_fixture() {
        let dir = TempDir::new().unwrap();
        let dng_path = dir.path().join("R0000001.DNG");

        let thumb_jpeg = encode_test_jpeg(8, 8, [20, 20, 20], 50);
        let full_jpeg = encode_test_jpeg(32, 24, [200, 120, 60], 95);
        assert!(full_jpeg.len() > thumb_jpeg.len());

        let ifd0_len = 2 + 3 * 12 + 4;
        let subifd_offset = 8 + ifd0_len as u32;
        let subifd_len = 2 + 2 * 12 + 4;
        let thumb_offset = subifd_offset + subifd_len as u32;
        let full_offset = thumb_offset + thumb_jpeg.len() as u32;

        let ifd0 = build_tiff_ifd_le(
            &[
                (0x014A, 13, 1, subifd_offset),
                (0x0201, 4, 1, thumb_offset),
                (0x0202, 4, 1, thumb_jpeg.len() as u32),
            ],
            0,
        );
        let subifd = build_tiff_ifd_le(
            &[
                (0x0201, 4, 1, full_offset),
                (0x0202, 4, 1, full_jpeg.len() as u32),
            ],
            0,
        );

        let mut dng = Vec::new();
        dng.extend_from_slice(b"II\x2A\x00");
        dng.extend_from_slice(&8u32.to_le_bytes());
        dng.extend_from_slice(&ifd0);
        dng.extend_from_slice(&subifd);
        dng.extend_from_slice(&thumb_jpeg);
        dng.extend_from_slice(&full_jpeg);
        std::fs::write(&dng_path, &dng).unwrap();

        let extracted = extract_raw_embedded_jpeg(&dng_path).unwrap();
        assert_eq!(extracted, full_jpeg);
    }

    #[test]
    fn extracts_tiff_strip_preview_while_ignoring_larger_lossless_sof3_cfa_stream() {
        let dir = TempDir::new().unwrap();
        let dng_path = dir.path().join("R0000002.DNG");

        let preview_jpeg = encode_test_jpeg(24, 16, [10, 90, 210], 92);
        let mut lossless_cfa = vec![
            0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 14, 0, 16, 0, 24, 1, 1, 0x11, 0,
        ];
        lossless_cfa.resize(preview_jpeg.len() + 4096, 0x55);
        lossless_cfa.extend_from_slice(&[0xFF, 0xD9]);

        let ifd0_len = 2 + 4 * 12 + 4;
        let subifd_offset = 8 + ifd0_len as u32;
        let subifd_len = 2 + 4 * 12 + 4;
        let preview_offset = subifd_offset + subifd_len as u32;
        let cfa_offset = preview_offset + preview_jpeg.len() as u32;

        let ifd0 = build_tiff_ifd_le(
            &[
                (0x0103, 3, 1, 6),
                (0x0111, 4, 1, preview_offset),
                (0x0117, 4, 1, preview_jpeg.len() as u32),
                (0x014A, 13, 1, subifd_offset),
            ],
            0,
        );
        let subifd = build_tiff_ifd_le(
            &[
                (0x0103, 3, 1, 7),
                (0x0106, 3, 1, 32803),
                (0x0111, 4, 1, cfa_offset),
                (0x0117, 4, 1, lossless_cfa.len() as u32),
            ],
            0,
        );

        let mut dng = Vec::new();
        dng.extend_from_slice(b"II\x2A\x00");
        dng.extend_from_slice(&8u32.to_le_bytes());
        dng.extend_from_slice(&ifd0);
        dng.extend_from_slice(&subifd);
        dng.extend_from_slice(&preview_jpeg);
        dng.extend_from_slice(&lossless_cfa);
        std::fs::write(&dng_path, &dng).unwrap();

        let extracted = extract_raw_embedded_jpeg(&dng_path).unwrap();
        assert_eq!(extracted, preview_jpeg);
    }

    #[test]
    fn extracts_embedded_jpeg_from_iso_bmff_prvw_box() {
        let dir = TempDir::new().unwrap();
        let cr3_path = dir.path().join("IMG_0001.CR3");

        let preview_jpeg = encode_test_jpeg(20, 14, [150, 75, 30], 90);

        let mut prvw_payload = Vec::new();
        prvw_payload.extend_from_slice(&[0u8; 16]);
        prvw_payload.extend_from_slice(&preview_jpeg);
        let prvw_size = (8 + prvw_payload.len()) as u32;

        let mut uuid_payload = Vec::new();
        uuid_payload.extend_from_slice(&[
            0xEA, 0xF4, 0x2B, 0x5E, 0x1C, 0x98, 0x4B, 0x88, 0xB9, 0xFB, 0xB7, 0xDC, 0x40, 0x6E,
            0x4D, 0x16,
        ]);
        uuid_payload.extend_from_slice(&prvw_size.to_be_bytes());
        uuid_payload.extend_from_slice(b"PRVW");
        uuid_payload.extend_from_slice(&prvw_payload);
        let uuid_size = (8 + uuid_payload.len()) as u32;

        let mut cr3 = Vec::new();
        cr3.extend_from_slice(&24u32.to_be_bytes());
        cr3.extend_from_slice(b"ftypcrx \x00\x00\x00\x00crx isom");
        cr3.extend_from_slice(&uuid_size.to_be_bytes());
        cr3.extend_from_slice(b"uuid");
        cr3.extend_from_slice(&uuid_payload);
        cr3.extend_from_slice(&16u32.to_be_bytes());
        cr3.extend_from_slice(b"mdat\x00\x01\x02\x03\x04\x05\x06\x07");

        std::fs::write(&cr3_path, &cr3).unwrap();

        let extracted = extract_raw_embedded_jpeg(&cr3_path).unwrap();
        assert_eq!(extracted, preview_jpeg);
    }

    #[test]
    fn fallback_scan_extracts_largest_jpeg_ignoring_nested_exif_thumbnail() {
        let dir = TempDir::new().unwrap();
        let raw_path = dir.path().join("UNKNOWN.RAW");

        let main_jpeg_raw = encode_test_jpeg(32, 24, [120, 200, 40], 95);
        let thumb_jpeg = encode_test_jpeg(8, 8, [10, 10, 10], 50);

        let mut writer = exif::experimental::Writer::new();
        let make_field = exif::Field {
            tag: exif::Tag::Make,
            ifd_num: exif::In::PRIMARY,
            value: exif::Value::Ascii(vec![b"TESTCAM".to_vec()]),
        };
        writer.push_field(&make_field);
        writer.set_jpeg(&thumb_jpeg, exif::In::THUMBNAIL);
        let mut exif_buf = std::io::Cursor::new(Vec::new());
        writer.write(&mut exif_buf, true).unwrap();

        let mut main_with_exif = Jpeg::from_bytes(main_jpeg_raw.into()).unwrap();
        main_with_exif.set_exif(Some(exif_buf.into_inner().into()));
        let mut final_jpeg = Vec::new();
        main_with_exif.encoder().write_to(&mut final_jpeg).unwrap();

        let mut container = b"PROPRIETARY_HDR".to_vec();
        container.extend_from_slice(&final_jpeg);
        container.extend_from_slice(&[0xFF, 0xD8, 0x00, 0xFF, 0xD9]);
        std::fs::write(&raw_path, &container).unwrap();

        let extracted = extract_raw_embedded_jpeg(&raw_path).unwrap();
        assert_eq!(extracted, final_jpeg);
    }

    #[test]
    fn fallback_scan_handles_progressive_jpeg_and_rejects_empty_file() {
        let dir = TempDir::new().unwrap();
        let prog_path = dir.path().join("PROG.RAW");

        let mut pixels = vec![0u8; 24 * 17 * 3];
        for (i, px) in pixels.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            px[0] = ((i * 11) % 255) as u8;
            px[1] = ((i * 5) % 255) as u8;
            px[2] = ((i * 3) % 255) as u8;
        }
        let mut prog_jpeg = Vec::new();
        let mut enc = Encoder::new(&mut prog_jpeg, 90);
        enc.set_progressive(true);
        enc.encode(&pixels, 24, 17, ColorType::Rgb).unwrap();

        let mut blob = b"WRAPPER".to_vec();
        blob.extend_from_slice(&prog_jpeg);
        std::fs::write(&prog_path, &blob).unwrap();

        let extracted = extract_raw_embedded_jpeg(&prog_path).unwrap();
        assert_eq!(extracted, prog_jpeg);

        let empty_path = dir.path().join("EMPTY.RAW");
        std::fs::write(&empty_path, b"no jpeg here").unwrap();
        assert!(matches!(
            extract_raw_embedded_jpeg(&empty_path),
            Err(DecodeError::NoEmbeddedPreview(_))
        ));
    }
}
