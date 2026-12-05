//! Fragmented MP4 segment index and virtual input for remote seeks.
//!
//! For Bilibili's DASH audio, the initialization boxes can precede a later fragment
//! as long as the fragment addresses its media data relative to its own moof.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use symphonia::core::io::MediaSource;

/// Maximum header prefix (`ftyp + moov + sidx`) scanned when building the index (512 KiB covers
/// >10 hours of 4-second DASH segments).
const MAX_HEADER_SCAN_BYTES: usize = 512 * 1024;
/// Maximum size of the first `moof` inspected to verify `base_data_offset` is unset.
const MAX_MOOF_CHECK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct SidxEntry {
    pub byte_offset: u64,
    pub start_secs: f64,
}

#[derive(Debug)]
pub struct SidxIndex {
    /// Raw top-level header bytes from byte 0 up to (not including) the first `moof`.
    /// Contains `ftyp`, `moov`, and `sidx` so Symphonia knows codec params and full duration.
    pub header_bytes: Arc<[u8]>,
    entries: Vec<SidxEntry>,
    pub total_duration_secs: f64,
}

impl SidxIndex {
    /// Find the segment whose time range covers `secs` (clamped to `[0, last]`).
    pub fn find_segment(&self, secs: f64) -> Option<SidxEntry> {
        if self.entries.is_empty() {
            return None;
        }
        let target = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        let idx = self
            .entries
            .partition_point(|e| e.start_secs <= target)
            .saturating_sub(1);
        self.entries.get(idx).copied()
    }

    /// Parse `ftyp + moov + sidx` from the start of `reader`. Returns `None` if the stream is
    /// not a DASH fragmented MP4 with a usable `sidx` index or if `moof` uses absolute
    /// `base_data_offset` addressing.
    pub fn parse_from_reader(reader: &mut (impl Read + Seek), total_bytes: u64) -> Option<Self> {
        reader.seek(SeekFrom::Start(0)).ok()?;
        let mut raw = Vec::new();
        let mut offset = 0usize;
        let mut has_ftyp = false;
        let mut has_moov = false;
        let mut index: Option<(Vec<SidxEntry>, f64)> = None;

        loop {
            read_to(
                reader,
                &mut raw,
                offset.checked_add(8)?,
                MAX_HEADER_SCAN_BYTES,
            )?;
            if raw[offset..offset + 4] == 1u32.to_be_bytes() {
                read_to(
                    reader,
                    &mut raw,
                    offset.checked_add(16)?,
                    MAX_HEADER_SCAN_BYTES,
                )?;
            }
            let (kind, size, header) = box_header(&raw[offset..])?;
            let end = offset.checked_add(size)?;
            if &kind == b"moof" {
                if size > MAX_MOOF_CHECK_BYTES || !has_ftyp || !has_moov {
                    return None;
                }
                let (entries, total_duration_secs) = index?;
                let first = entries.first()?;
                if first.byte_offset != offset as u64 {
                    return None;
                }
                read_to(
                    reader,
                    &mut raw,
                    end,
                    MAX_HEADER_SCAN_BYTES + MAX_MOOF_CHECK_BYTES,
                )?;
                moof_is_relative(&raw[offset..end], header)?;
                raw.truncate(offset);
                return Some(Self {
                    header_bytes: Arc::from(raw),
                    entries,
                    total_duration_secs,
                });
            }
            if end > MAX_HEADER_SCAN_BYTES || &kind == b"mdat" {
                return None;
            }
            read_to(reader, &mut raw, end, MAX_HEADER_SCAN_BYTES)?;
            match &kind {
                b"ftyp" => has_ftyp = true,
                b"moov" => has_moov = true,
                b"sidx" if index.is_none() => {
                    index = Some(parse_sidx_box(
                        &raw[offset + header..end],
                        end as u64,
                        total_bytes,
                    )?);
                }
                b"sidx" => return None,
                _ => {}
            }
            offset = end;
        }
    }

    /// Check the destination fragment's addressing before exposing it at a different offset.
    pub fn validate_fragment(reader: &mut (impl Read + Seek), offset: u64) -> Option<()> {
        reader.seek(SeekFrom::Start(offset)).ok()?;
        let mut raw = Vec::new();
        read_to(reader, &mut raw, 8, MAX_MOOF_CHECK_BYTES)?;
        if raw[..4] == 1u32.to_be_bytes() {
            read_to(reader, &mut raw, 16, MAX_MOOF_CHECK_BYTES)?;
        }
        let (kind, size, header) = box_header(&raw)?;
        if &kind != b"moof" {
            return None;
        }
        read_to(reader, &mut raw, size, MAX_MOOF_CHECK_BYTES)?;
        moof_is_relative(&raw, header)
    }
}

fn read_to(reader: &mut impl Read, raw: &mut Vec<u8>, end: usize, limit: usize) -> Option<()> {
    if end > limit {
        return None;
    }
    let start = raw.len();
    raw.resize(end, 0);
    reader.read_exact(&mut raw[start..]).ok()
}

fn box_header(raw: &[u8]) -> Option<([u8; 4], usize, usize)> {
    let size32 = u32::from_be_bytes(raw.get(..4)?.try_into().ok()?);
    let kind = raw.get(4..8)?.try_into().ok()?;
    let (size, header) = if size32 == 1 {
        let size64 = u64::from_be_bytes(raw.get(8..16)?.try_into().ok()?);
        (usize::try_from(size64).ok()?, 16)
    } else {
        (size32 as usize, 8)
    };
    (size >= header).then_some((kind, size, header))
}

fn parse_sidx_box(payload: &[u8], anchor: u64, total_bytes: u64) -> Option<(Vec<SidxEntry>, f64)> {
    if payload.len() < 12 {
        return None;
    }
    let version = payload[0];
    let timescale = u32::from_be_bytes(payload[8..12].try_into().ok()?);
    if timescale == 0 {
        return None;
    }
    let (earliest_pts, first_offset, mut cursor) = match version {
        0 => {
            if payload.len() < 24 {
                return None;
            }
            let ep = u64::from(u32::from_be_bytes(payload[12..16].try_into().ok()?));
            let fo = u64::from(u32::from_be_bytes(payload[16..20].try_into().ok()?));
            (ep, fo, 20usize)
        }
        1 => {
            if payload.len() < 32 {
                return None;
            }
            let ep = u64::from_be_bytes(payload[12..20].try_into().ok()?);
            let fo = u64::from_be_bytes(payload[20..28].try_into().ok()?);
            (ep, fo, 28usize)
        }
        _ => return None,
    };
    // 2 bytes reserved, 2 bytes reference_count
    let ref_count = u16::from_be_bytes(payload[cursor + 2..cursor + 4].try_into().ok()?) as usize;
    cursor += 4;
    if ref_count == 0 || cursor + ref_count * 12 > payload.len() {
        return None;
    }

    let mut cur_off = anchor.checked_add(first_offset)?;
    let mut cur_pts = earliest_pts;
    let ts_f = timescale as f64;
    let mut entries = Vec::with_capacity(ref_count);
    for _ in 0..ref_count {
        let ref_word = u32::from_be_bytes(payload[cursor..cursor + 4].try_into().ok()?);
        let subseg_dur = u32::from_be_bytes(payload[cursor + 4..cursor + 8].try_into().ok()?);
        cursor += 12; // skip 4-byte SAP word
        // Top bit 1 means nested segment index (hierarchical sidx), not direct media.
        if (ref_word & 0x8000_0000) != 0 {
            return None;
        }
        let ref_size = ref_word & 0x7FFF_FFFF;
        if ref_size == 0 || subseg_dur == 0 {
            return None;
        }
        entries.push(SidxEntry {
            byte_offset: cur_off,
            start_secs: cur_pts as f64 / ts_f,
        });
        cur_off = cur_off.checked_add(u64::from(ref_size))?;
        cur_pts = cur_pts.checked_add(u64::from(subseg_dur))?;
    }
    (cur_off <= total_bytes).then_some((entries, cur_pts as f64 / ts_f))
}

/// Require a well-formed traf with a tfhd and no absolute base-data-offset.
fn moof_is_relative(moof: &[u8], header: usize) -> Option<()> {
    let mut children = &moof[header..];
    let mut saw_traf = false;
    while !children.is_empty() {
        let (kind, size, header) = box_header(children)?;
        let child = children.get(header..size)?;
        if &kind == b"traf" {
            let mut boxes = child;
            let mut saw_tfhd = false;
            while !boxes.is_empty() {
                let (kind, size, header) = box_header(boxes)?;
                let payload = boxes.get(header..size)?;
                if &kind == b"tfhd" {
                    if saw_tfhd || payload.len() < 8 || payload[3] & 1 != 0 {
                        return None;
                    }
                    saw_tfhd = true;
                }
                boxes = &boxes[size..];
            }
            if !saw_tfhd {
                return None;
            }
            saw_traf = true;
        }
        children = &children[size..];
    }
    saw_traf.then_some(())
}

/// Virtual `MediaSource` that yields `prefix` (`ftyp + moov + sidx`) followed immediately by
/// `inner` starting at `inner_start` (`seg_k.byte_offset`).
///
/// Reports `is_seekable() == false` so Symphonia's `IsoMp4Reader` parses `ftyp + moov + sidx`
/// from `prefix` and stops right at the first `moof_k` without scanning the rest of the file.
pub struct SplicedMediaSource {
    prefix: Arc<[u8]>,
    inner: Box<dyn MediaSource>,
    inner_start: u64,
    pos: u64,
    inner_positioned: bool,
}

impl SplicedMediaSource {
    pub fn new(prefix: Arc<[u8]>, inner: Box<dyn MediaSource>, inner_start: u64) -> Self {
        Self {
            prefix,
            inner,
            inner_start,
            pos: 0,
            inner_positioned: false,
        }
    }
}

impl Read for SplicedMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let prefix_len = self.prefix.len() as u64;
        if self.pos < prefix_len {
            let start = self.pos as usize;
            let n = buf.len().min(self.prefix.len() - start);
            buf[..n].copy_from_slice(&self.prefix[start..start + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        if !self.inner_positioned {
            let target = self
                .inner_start
                .checked_add(self.pos - prefix_len)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "spliced offset overflow")
                })?;
            self.inner.seek(SeekFrom::Start(target))?;
            self.inner_positioned = true;
        }
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SplicedMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "spliced media source does not support SeekFrom::End",
                ));
            }
        };
        self.pos = u64::try_from(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid spliced offset"))?;
        self.inner_positioned = false;
        Ok(self.pos)
    }
}

impl MediaSource for SplicedMediaSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_box(btype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(btype);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn rejects_huge_extended_box_sizes_and_truncated_sidx() {
        let mut data = make_box(b"ftyp", b"isom\x00\x00\x02\x00");
        let extended_box = [
            1u32.to_be_bytes().as_slice(),
            b"sidx",
            u64::MAX.to_be_bytes().as_slice(),
        ]
        .concat();
        data.extend_from_slice(&extended_box);
        assert!(SidxIndex::parse_from_reader(&mut Cursor::new(data), u64::MAX).is_none());

        let mut data = make_box(b"ftyp", b"isom\x00\x00\x02\x00");
        let mut sidx = vec![0; 24];
        sidx[8..12].copy_from_slice(&8_000u32.to_be_bytes());
        sidx[22..24].copy_from_slice(&1u16.to_be_bytes());
        assert!(parse_sidx_box(&sidx, 0, u64::MAX).is_none());
        data.extend_from_slice(&make_box(b"sidx", &sidx));
        assert!(SidxIndex::parse_from_reader(&mut Cursor::new(data), u64::MAX).is_none());
    }

    #[test]
    fn rejects_oversized_first_moof_even_with_valid_relative_tfhd() {
        let mut data = make_box(b"ftyp", b"isom\x00\x00\x02\x00");
        data.extend_from_slice(&make_box(b"moov", &[]));
        let mut tfhd = [0, 2, 0, 0, 0, 0, 0, 1].to_vec();
        let mut traf = make_box(b"tfhd", &tfhd);
        traf.extend_from_slice(&make_box(b"free", &vec![0; MAX_MOOF_CHECK_BYTES]));
        let moof = make_box(b"moof", &make_box(b"traf", &traf));
        let mut sidx = vec![0; 24];
        sidx[8..12].copy_from_slice(&8_000u32.to_be_bytes());
        sidx[22..24].copy_from_slice(&1u16.to_be_bytes());
        sidx.extend_from_slice(&(moof.len() as u32).to_be_bytes());
        sidx.extend_from_slice(&1u32.to_be_bytes());
        sidx.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&make_box(b"sidx", &sidx));
        let moof_offset = data.len() as u64;
        data.extend_from_slice(&moof);
        let len = data.len() as u64;
        assert!(SidxIndex::parse_from_reader(&mut Cursor::new(data), len).is_none());

        // Shrinking the moof alone is insufficient if its tfhd uses an absolute offset.
        tfhd[3] = 1;
        tfhd.extend_from_slice(&0u64.to_be_bytes());
        let moof = make_box(b"moof", &make_box(b"traf", &make_box(b"tfhd", &tfhd)));
        let mut data = vec![0; moof_offset as usize];
        data.extend_from_slice(&moof);
        assert!(SidxIndex::validate_fragment(&mut Cursor::new(data), moof_offset).is_none());
    }

    #[test]
    fn parses_sidx_and_finds_segments_accurately() {
        let mut data = Vec::new();
        data.extend_from_slice(&make_box(b"ftyp", b"isom\x00\x00\x02\x00"));
        data.extend_from_slice(&make_box(b"moov", &[0u8; 32]));
        // Build a v0 sidx with 3 segments (each 5.0s @ timescale 48000 = 240_000)
        let mut sidx_payload = Vec::new();
        sidx_payload.extend_from_slice(&[0, 0, 0, 0]); // ver=0, flags=0
        sidx_payload.extend_from_slice(&1u32.to_be_bytes()); // ref_id
        sidx_payload.extend_from_slice(&48_000u32.to_be_bytes()); // timescale
        sidx_payload.extend_from_slice(&0u32.to_be_bytes()); // earliest_pts
        sidx_payload.extend_from_slice(&0u32.to_be_bytes()); // first_offset
        sidx_payload.extend_from_slice(&0u16.to_be_bytes()); // reserved
        sidx_payload.extend_from_slice(&3u16.to_be_bytes()); // ref_count
        for seg_size in [1000u32, 2000u32, 1500u32] {
            sidx_payload.extend_from_slice(&seg_size.to_be_bytes());
            sidx_payload.extend_from_slice(&240_000u32.to_be_bytes());
            sidx_payload.extend_from_slice(&0u32.to_be_bytes());
        }
        data.extend_from_slice(&make_box(b"sidx", &sidx_payload));
        let first_moof_off = data.len() as u64;
        // Minimal moof without base_data_offset
        let mut tfhd_payload = vec![0, 0x02, 0x00, 0x00]; // default_base_is_moof
        tfhd_payload.extend_from_slice(&1u32.to_be_bytes());
        let traf = make_box(b"traf", &make_box(b"tfhd", &tfhd_payload));
        data.extend_from_slice(&make_box(b"moof", &traf));

        let idx = SidxIndex::parse_from_reader(&mut Cursor::new(data), first_moof_off + 4500)
            .expect("sidx parsed");
        assert_eq!(idx.header_bytes.len() as u64, first_moof_off);
        assert_eq!(idx.entries.len(), 3);
        assert!((idx.total_duration_secs - 15.0).abs() < 1e-6);
        assert_eq!(idx.find_segment(0.0).unwrap().byte_offset, first_moof_off);
        assert_eq!(
            idx.find_segment(7.5).unwrap().byte_offset,
            first_moof_off + 1000
        );
        assert_eq!(
            idx.find_segment(12.0).unwrap().byte_offset,
            first_moof_off + 3000
        );
        assert_eq!(
            idx.find_segment(99.0).unwrap().byte_offset,
            first_moof_off + 3000
        );
    }
}
