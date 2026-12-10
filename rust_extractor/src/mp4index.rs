//! Where in an MP4 file playback resumes after a seek, read from the file's `moov` box.
//!
//! A player that jumps to a time needs the video from the keyframe at or before that time,
//! so the byte offset of that keyframe is where the jump starts reading.

/// The video track's keyframes in decode order: their times and file offsets.
pub struct KeyframeIndex {
    times: Vec<f64>,
    offsets: Vec<u64>,
}

impl KeyframeIndex {
    /// Read the video track of a `moov` box's payload (the bytes after its 8-byte header).
    pub fn parse(moov: &[u8]) -> Option<Self> {
        boxes(moov)
            .filter(|(kind, _)| kind == b"trak")
            .find_map(|(_, trak)| video_keyframes(trak))
    }

    /// The offset of the last keyframe at or before `time` (the first one for earlier times).
    pub fn offset_at(&self, time: f64) -> u64 {
        let after = self.times.partition_point(|&t| t <= time);
        self.offsets[after.saturating_sub(1)]
    }
}

/// The offset and total size of the top-level `moov` box, reading box headers with `read_at`.
pub fn find_moov(file_size: u64, mut read_at: impl FnMut(u64, usize) -> Option<Vec<u8>>) -> Option<(u64, u64)> {
    let mut offset = 0_u64;
    // A file is a handful of top-level boxes; the index sits among the first few.
    for _ in 0..16 {
        if offset + 8 > file_size {
            return None;
        }
        let header = read_at(offset, 16.min((file_size - offset) as usize))?;
        let (kind, header_len, size) = box_header(&header, file_size - offset)?;
        if &kind == b"moov" {
            return (size > header_len).then_some((offset, size));
        }
        offset += size;
    }
    None
}

/// `(type, header length, total size)` of the box starting at `bytes`, with `left` bytes to the end.
fn box_header(bytes: &[u8], left: u64) -> Option<([u8; 4], u64, u64)> {
    let size32 = be32(bytes, 0)?;
    let kind: [u8; 4] = bytes.get(4..8)?.try_into().ok()?;
    let (header_len, size) = match size32 {
        0 => (8, left),
        1 => (16, be64(bytes, 8)?),
        size => (8, u64::from(size)),
    };
    (size >= header_len && size <= left).then_some((kind, header_len, size))
}

/// The child boxes of a container payload, as `(type, payload)`.
fn boxes(payload: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut offset = 0_usize;
    std::iter::from_fn(move || {
        let rest = payload.get(offset..)?;
        let (kind, header_len, size) = box_header(rest, rest.len() as u64)?;
        let body = &rest[header_len as usize..size as usize];
        offset += size as usize;
        Some((kind, body))
    })
}

fn child<'a>(payload: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(payload).find(|(k, _)| k == kind).map(|(_, body)| body)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn be64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// A full box's table: its entry count (after version and flags) and the entries' bytes,
/// checked to hold `count` entries of `width` bytes after `skip` more header bytes.
fn table(body: &[u8], skip: usize, width: usize) -> Option<(usize, &[u8])> {
    let count = be32(body, 4 + skip)? as usize;
    let entries = body.get(8 + skip..)?;
    (count.checked_mul(width)? <= entries.len()).then_some((count, entries))
}

fn video_keyframes(trak: &[u8]) -> Option<KeyframeIndex> {
    let mdia = child(trak, b"mdia")?;
    if child(mdia, b"hdlr")?.get(8..12)? != b"vide" {
        return None;
    }
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = if mdhd.first()? == &1 { be32(mdhd, 20)? } else { be32(mdhd, 12)? };
    if timescale == 0 {
        return None;
    }
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;

    let (stts_count, stts) = table(child(stbl, b"stts")?, 0, 8)?;
    let (stsc_count, stsc) = table(child(stbl, b"stsc")?, 0, 12)?;
    let stsz = child(stbl, b"stsz")?;
    let fixed_size = be32(stsz, 4)?;
    let (sample_count, sizes) = table(stsz, 4, if fixed_size == 0 { 4 } else { 0 })?;
    let (chunk_count, chunks, wide) = match child(stbl, b"stco") {
        Some(stco) => {
            let (count, entries) = table(stco, 0, 4)?;
            (count, entries, false)
        }
        None => {
            let (count, entries) = table(child(stbl, b"co64")?, 0, 8)?;
            (count, entries, true)
        }
    };
    // No sync-sample table means every sample is a keyframe.
    let sync = match child(stbl, b"stss") {
        Some(stss) => {
            let (count, entries) = table(stss, 0, 4)?;
            Some((0..count).map(|i| be32(entries, i * 4)).collect::<Option<Vec<u32>>>()?)
        }
        None => None,
    };

    let mut index = KeyframeIndex { times: Vec::new(), offsets: Vec::new() };
    let mut sample = 0_usize; // 0-based, in decode order
    let mut next_sync = 0_usize;
    let (mut stts_entry, mut stts_left, mut stts_delta) = (0_usize, 0_u32, 0_u32);
    let mut decode_time = 0_u64;
    let mut stsc_entry = 0_usize;
    for chunk in 0..chunk_count {
        // The samples-per-chunk run this chunk falls in (`first_chunk` is 1-based).
        while stsc_entry + 1 < stsc_count && (be32(stsc, (stsc_entry + 1) * 12)? as usize) <= chunk + 1 {
            stsc_entry += 1;
        }
        let per_chunk = be32(stsc, stsc_entry * 12 + 4)? as usize;
        let mut offset = if wide { be64(chunks, chunk * 8)? } else { u64::from(be32(chunks, chunk * 4)?) };
        for _ in 0..per_chunk {
            if sample >= sample_count {
                break;
            }
            while stts_left == 0 {
                if stts_entry >= stts_count {
                    return None;
                }
                stts_left = be32(stts, stts_entry * 8)?;
                stts_delta = be32(stts, stts_entry * 8 + 4)?;
                stts_entry += 1;
            }
            let keyframe = match &sync {
                None => true,
                Some(sync) => {
                    while next_sync < sync.len() && (sync[next_sync] as usize) < sample + 1 {
                        next_sync += 1;
                    }
                    next_sync < sync.len() && sync[next_sync] as usize == sample + 1
                }
            };
            if keyframe {
                index.times.push(decode_time as f64 / f64::from(timescale));
                index.offsets.push(offset);
            }
            let size = if fixed_size == 0 { be32(sizes, sample * 4)? } else { fixed_size };
            offset += u64::from(size);
            decode_time += u64::from(stts_delta);
            stts_left -= 1;
            sample += 1;
        }
    }
    (!index.times.is_empty()).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn full(kind: &[u8; 4], words: &[u32]) -> Vec<u8> {
        let mut body = vec![0_u8; 4]; // version and flags
        for word in words {
            body.extend_from_slice(&word.to_be_bytes());
        }
        mp4_box(kind, &body)
    }

    fn trak(handler: &[u8; 4], stbl: Vec<u8>) -> Vec<u8> {
        let mut hdlr = vec![0_u8; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 12]);
        let mdhd = full(b"mdhd", &[0, 0, 1000, 10_000, 0]);
        let minf = mp4_box(b"minf", &mp4_box(b"stbl", &stbl));
        let mdia = mp4_box(b"mdia", &[mdhd, mp4_box(b"hdlr", &hdlr), minf].concat());
        mp4_box(b"trak", &mdia)
    }

    /// Ten 1 s video samples of 100 bytes in two chunks of five (at 5000 and 9000),
    /// keyframes at samples 1, 4 and 8 (1-based), behind an audio track that must be skipped.
    fn sample_moov() -> Vec<u8> {
        let audio = trak(b"soun", [full(b"stts", &[1, 10, 1000])].concat());
        let stbl = [
            full(b"stts", &[1, 10, 1000]),
            full(b"stss", &[3, 1, 4, 8]),
            full(b"stsc", &[1, 1, 5, 1]),
            full(b"stsz", &[100, 10]),
            full(b"stco", &[2, 5000, 9000]),
        ]
        .concat();
        [audio, trak(b"vide", stbl)].concat()
    }

    #[test]
    fn seeking_reads_from_the_keyframe_at_or_before_the_time() {
        let index = KeyframeIndex::parse(&sample_moov()).expect("video track");
        assert_eq!(index.offset_at(0.0), 5000);
        assert_eq!(index.offset_at(2.9), 5000);
        // Sample 4 (3 s) is the fourth sample of chunk one: 5000 + 3 * 100.
        assert_eq!(index.offset_at(3.0), 5300);
        assert_eq!(index.offset_at(6.5), 5300);
        // Sample 8 (7 s) is the third sample of chunk two: 9000 + 2 * 100.
        assert_eq!(index.offset_at(7.0), 9200);
        assert_eq!(index.offset_at(500.0), 9200);
    }

    #[test]
    fn the_index_box_is_found_after_the_boxes_before_it() {
        let moov = mp4_box(b"moov", &sample_moov());
        let file = [mp4_box(b"ftyp", b"isomiso2"), mp4_box(b"free", &[]), moov.clone()].concat();
        let size = file.len() as u64;
        let read = |at: u64, len: usize| file.get(at as usize..at as usize + len).map(<[u8]>::to_vec);
        assert_eq!(find_moov(size, read), Some((24, moov.len() as u64)));
    }

    #[test]
    fn truncated_tables_are_rejected_instead_of_read_past() {
        let stbl = [
            full(b"stts", &[1, 10, 1000]),
            full(b"stsc", &[1, 1, 5, 1]),
            full(b"stsz", &[0, 10, 100]), // claims ten sizes, holds one
            full(b"stco", &[2, 5000, 9000]),
        ]
        .concat();
        assert!(KeyframeIndex::parse(&trak(b"vide", stbl)).is_none());
    }
}
