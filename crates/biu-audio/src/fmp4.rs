//! Fragmented MP4 (`sidx`) index parser and spliced virtual `MediaSource` for O(1) instant
//! seeking over multi-hour DASH `.m4s` streams (including >1 GiB Hi-Res FLAC over HTTP Range).
//!
//! Bilibili DASH audio streams use the layout:
//!   `ftyp + [free...] + moov + sidx + moof_0 + mdat_0 + moof_1 + mdat_1 + ...`
//! where every `moof_k` has `default-base-is-moof` set (`base_data_offset` absent), so each
//! fragment's `trun` data offsets are purely relative to its own `moof` header.
//!
//! Concatenating `header_bytes` (`ftyp .. first_moof`) with the stream starting at
//! `seg_k.byte_offset` produces a valid self-contained fragmented MP4 stream starting directly
//! at segment `k`, allowing Symphonia to seek to 1:30:00 of a 2 GB file in **one** HTTP Range
//! request instead of scanning hundreds of `moof` boxes sequentially.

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
    pub duration_secs: f64,
}

#[derive(Debug, Clone)]
pub struct SidxIndex {
    /// Raw top-level header bytes from byte 0 up to (not including) the first `moof`.
    /// Contains `ftyp`, `moov`, and `sidx` so Symphonia knows codec params and full duration.
    pub header_bytes: Arc<[u8]>,
    pub entries: Vec<SidxEntry>,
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
    pub fn parse_from_reader<R: Read + Seek>(reader: &mut R) -> Option<Self> {
        reader.seek(SeekFrom::Start(0)).ok()?;
        let mut raw = Vec::with_capacity(64 * 1024);
        let mut buf = [0u8; 16 * 1024];

        let mut offset = 0usize;
        let mut has_ftyp = false;
        let mut has_moov = false;
        let mut entries = Vec::new();
        let first_moof_offset: Option<usize>;
        let first_moof_size: usize;

        // Helper closure to ensure at least `need` bytes are loaded into `raw`.
        let mut ensure_bytes = |reader: &mut R, raw: &mut Vec<u8>, need: usize| -> bool {
            if need > MAX_HEADER_SCAN_BYTES {
                return false;
            }
            while raw.len() < need {
                let want = (need - raw.len()).min(buf.len());
                match reader.read(&mut buf[..want]) {
                    Ok(0) => return false,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                    Err(_) => return false,
                }
            }
            true
        };

        loop {
            if !ensure_bytes(reader, &mut raw, offset + 8) {
                return None;
            }
            let size32 = u32::from_be_bytes(raw[offset..offset + 4].try_into().ok()?);
            let box_type: [u8; 4] = raw[offset + 4..offset + 8].try_into().ok()?;
            let (box_size, header_len) = if size32 == 1 {
                if !ensure_bytes(reader, &mut raw, offset + 16) {
                    return None;
                }
                let size64 = u64::from_be_bytes(raw[offset + 8..offset + 16].try_into().ok()?);
                (usize::try_from(size64).ok()?, 16usize)
            } else if size32 == 0 {
                return None;
            } else {
                (size32 as usize, 8usize)
            };
            if box_size < header_len {
                return None;
            }

            match &box_type {
                b"ftyp" => {
                    has_ftyp = true;
                    if !ensure_bytes(reader, &mut raw, offset + box_size) {
                        return None;
                    }
                }
                b"moov" => {
                    has_moov = true;
                    if !ensure_bytes(reader, &mut raw, offset + box_size) {
                        return None;
                    }
                }
                b"sidx" => {
                    if !ensure_bytes(reader, &mut raw, offset + box_size) {
                        return None;
                    }
                    parse_sidx_box(&raw[offset + header_len..offset + box_size], (offset + box_size) as u64, &mut entries)?;
                }
                b"free" | b"skip" | b"meta" | b"styp" => {
                    if !ensure_bytes(reader, &mut raw, offset + box_size) {
                        return None;
                    }
                }
                b"moof" => {
                    first_moof_offset = Some(offset);
                    first_moof_size = box_size;
                    break;
                }
                b"mdat" => {
                    // Non-fragmented or missing moof before mdat.
                    return None;
                }
                _ => {
                    if !ensure_bytes(reader, &mut raw, offset + box_size) {
                        return None;
                    }
                }
            }
            offset += box_size;
        }

        let moof_off = first_moof_offset?;
        if !has_ftyp || !has_moov || entries.is_empty() {
            return None;
        }
        // Verify the first `moof` does NOT use absolute `base_data_offset` addressing.
        if first_moof_size <= MAX_MOOF_CHECK_BYTES
            && ensure_bytes(reader, &mut raw, moof_off + first_moof_size)
            && moof_uses_base_data_offset(&raw[moof_off..moof_off + first_moof_size])
        {
            return None;
        }

        let total_duration_secs = entries
            .last()
            .map(|e| e.start_secs + e.duration_secs)
            .unwrap_or(0.0);
        let header_bytes: Arc<[u8]> = raw[..moof_off].to_vec().into();
        Some(Self {
            header_bytes,
            entries,
            total_duration_secs,
        })
    }
}

fn parse_sidx_box(payload: &[u8], anchor: u64, out: &mut Vec<SidxEntry>) -> Option<()> {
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
    if cursor + 4 > payload.len() {
        return None;
    }
    // 2 bytes reserved, 2 bytes reference_count
    let ref_count = u16::from_be_bytes(payload[cursor + 2..cursor + 4].try_into().ok()?) as usize;
    cursor += 4;
    if cursor + ref_count * 12 > payload.len() {
        return None;
    }

    let mut cur_off = anchor.checked_add(first_offset)?;
    let mut cur_pts = earliest_pts;
    let ts_f = timescale as f64;
    out.reserve(ref_count);
    for _ in 0..ref_count {
        let ref_word = u32::from_be_bytes(payload[cursor..cursor + 4].try_into().ok()?);
        let subseg_dur = u32::from_be_bytes(payload[cursor + 4..cursor + 8].try_into().ok()?);
        cursor += 12; // skip 4-byte SAP word
        // Top bit 1 means nested segment index (hierarchical sidx), not direct media.
        if (ref_word & 0x8000_0000) != 0 {
            return None;
        }
        let ref_size = ref_word & 0x7FFF_FFFF;
        out.push(SidxEntry {
            byte_offset: cur_off,
            start_secs: cur_pts as f64 / ts_f,
            duration_secs: subseg_dur as f64 / ts_f,
        });
        cur_off = cur_off.checked_add(u64::from(ref_size))?;
        cur_pts = cur_pts.checked_add(u64::from(subseg_dur))?;
    }
    Some(())
}

/// Inspect child `traf -> tfhd` boxes inside a `moof` to check whether the `base-data-offset`
/// flag (`0x000001`) is set.
fn moof_uses_base_data_offset(moof: &[u8]) -> bool {
    let mut off = 8usize;
    while off + 8 <= moof.len() {
        let sz = u32::from_be_bytes(moof[off..off + 4].try_into().unwrap()) as usize;
        if sz < 8 || off + sz > moof.len() {
            break;
        }
        if &moof[off + 4..off + 8] == b"traf" {
            let mut inner = off + 8;
            let traf_end = off + sz;
            while inner + 8 <= traf_end {
                let isz = u32::from_be_bytes(moof[inner..inner + 4].try_into().unwrap()) as usize;
                if isz < 8 || inner + isz > traf_end {
                    break;
                }
                if &moof[inner + 4..inner + 8] == b"tfhd" && inner + 12 <= traf_end {
                    let flags = ((moof[inner + 9] as u32) << 16)
                        | ((moof[inner + 10] as u32) << 8)
                        | (moof[inner + 11] as u32);
                    if (flags & 0x000001) != 0 {
                        return true;
                    }
                }
                inner += isz;
            }
        }
        off += sz;
    }
    false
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
            let target = self.inner_start + (self.pos - prefix_len);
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
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        self.pos = target as u64;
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

        let mut cursor = Cursor::new(data);
        let idx = SidxIndex::parse_from_reader(&mut cursor).expect("sidx parsed");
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
