//! An MP4 file's boxes, walked for local tags and for the decoder's edit list.

use std::io::{Read, Seek, SeekFrom};

/// Most boxes looked through at one level, so a crafted file can't spin.
pub const MAX_BOXES: usize = 256;

/// Forward gaps up to this size are skipped via `Read` so `BufReader`'s 8 KiB
/// buffer stays warm instead of flushing on every sibling box.
const SKIP_BY_READ: u64 = 8 * 1024;

/// Advances `file` from `*cur_pos` to `offset`, skipping small forward gaps in
/// memory rather than calling `Seek::seek` (which flushes `BufReader`).
fn advance_to<R: Read + Seek>(file: &mut R, cur_pos: &mut u64, offset: u64) -> Option<()> {
    if offset == *cur_pos {
        return Some(());
    }
    if offset > *cur_pos {
        let mut remaining = offset - *cur_pos;
        if remaining <= SKIP_BY_READ {
            let mut scratch = [0u8; 1024];
            while remaining > 0 {
                let take = (remaining as usize).min(scratch.len());
                if file.read_exact(&mut scratch[..take]).is_err() {
                    *cur_pos = u64::MAX;
                    return None;
                }
                remaining -= take as u64;
                *cur_pos += take as u64;
            }
            return Some(());
        }
    }
    match file.seek(SeekFrom::Start(offset)) {
        Ok(_) => {
            *cur_pos = offset;
            Some(())
        }
        Err(_) => {
            *cur_pos = u64::MAX;
            None
        }
    }
}

/// Reads the box at `offset` ending by `limit` while tracking `cur_pos` so
/// sequential or nearby boxes avoid `BufReader`-flushing seeks.
pub fn next_box_at<R: Read + Seek>(
    file: &mut R,
    cur_pos: &mut u64,
    offset: u64,
    limit: u64,
) -> Option<([u8; 4], u64, u64)> {
    if offset.checked_add(8)? > limit {
        return None;
    }
    advance_to(file, cur_pos, offset)?;
    let mut head = [0u8; 8];
    if file.read_exact(&mut head).is_err() {
        *cur_pos = u64::MAX;
        return None;
    }
    *cur_pos += 8;
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    let (body, end) = match size32 {
        0 => (offset + 8, limit),
        1 => {
            if offset.checked_add(16)? > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            if file.read_exact(&mut ext).is_err() {
                *cur_pos = u64::MAX;
                return None;
            }
            *cur_pos += 8;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (offset + 16, offset.checked_add(size64)?)
        }
        n if n >= 8 => (offset + 8, offset.checked_add(u64::from(n))?),
        _ => return None,
    };
    (end <= limit && body <= end).then_some((kind, body, end))
}

/// Position-tracking wrapper around a seekable reader so walking nested MP4
/// boxes never flushes a `BufReader` between siblings.
pub struct Scanner<R> {
    inner: R,
    pos: u64,
}

impl<R: Read + Seek> Scanner<R> {
    pub fn at(inner: R, pos: u64) -> Self {
        Self { inner, pos }
    }

    pub fn next_box(&mut self, offset: u64, limit: u64) -> Option<([u8; 4], u64, u64)> {
        next_box_at(&mut self.inner, &mut self.pos, offset, limit)
    }

    pub fn find_child(&mut self, start: u64, end: u64, target: [u8; 4]) -> Option<(u64, u64)> {
        let mut offset = start;
        for _ in 0..MAX_BOXES {
            let (kind, body, next) = self.next_box(offset, end)?;
            if kind == target {
                return Some((body, next));
            }
            if next <= offset {
                return None;
            }
            offset = next;
        }
        None
    }
}

/// The box at `offset` ending by `limit`: its type, body and end, with the reader at its body.
pub fn next_box<R: Read + Seek>(
    file: &mut R,
    offset: u64,
    limit: u64,
) -> Option<([u8; 4], u64, u64)> {
    if offset.checked_add(8)? > limit {
        return None;
    }
    let mut cur_pos = file.stream_position().ok()?;
    next_box_at(file, &mut cur_pos, offset, limit)
}

/// The first `target` box from `start` to `end`: its body and end, with the reader at its body.
pub fn find_child<R: Read + Seek>(
    file: &mut R,
    start: u64,
    end: u64,
    target: [u8; 4],
) -> Option<(u64, u64)> {
    let cur_pos = file.stream_position().ok()?;
    Scanner::at(file, cur_pos).find_child(start, end, target)
}

#[cfg(test)]
pub fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, BufReader, Cursor};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        reads: usize,
        seeks: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.inner.read(buf)
        }
    }

    impl Seek for CountingReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.seeks += 1;
            self.inner.seek(pos)
        }
    }

    #[test]
    fn scanner_walks_nested_boxes_with_single_read_and_zero_seeks() {
        let mut ilst_body = Vec::new();
        for i in 0..40u32 {
            let payload = format!("val {i:04}");
            let data = mp4_box(b"data", payload.as_bytes());
            let tag = if i == 39 { b"\xa9nam" } else { b"----" };
            ilst_body.extend_from_slice(&mp4_box(tag, &data));
        }
        let ilst = mp4_box(b"ilst", &ilst_body);
        let mut meta_body = vec![0u8; 4];
        meta_body.extend_from_slice(&ilst);
        let moov = mp4_box(b"moov", &mp4_box(b"udta", &mp4_box(b"meta", &meta_body)));
        let len = moov.len() as u64;

        let reader = BufReader::new(CountingReader {
            inner: Cursor::new(moov.clone()),
            reads: 0,
            seeks: 0,
        });
        let mut scanner = Scanner::at(reader, 0);
        let (m_body, m_end) = scanner.find_child(0, len, *b"moov").unwrap();
        let (u_body, u_end) = scanner.find_child(m_body, m_end, *b"udta").unwrap();
        let (me_body, me_end) = scanner.find_child(u_body, u_end, *b"meta").unwrap();
        let (i_body, i_end) = scanner.find_child(me_body + 4, me_end, *b"ilst").unwrap();
        let (nam_body, nam_end) = scanner.find_child(i_body, i_end, *b"\xa9nam").unwrap();
        assert!(nam_body < nam_end);
        let counting = scanner.inner.into_inner();
        assert_eq!(
            counting.reads, 1,
            "entire metadata tree read in one buffer fill"
        );
        assert_eq!(counting.seeks, 0, "no OS seeks during sequential box scan");

        // Free functions also avoid flushing BufReader on sibling walks.
        let mut buf = BufReader::new(CountingReader {
            inner: Cursor::new(moov),
            reads: 0,
            seeks: 0,
        });
        let (m_body, m_end) = find_child(&mut buf, 0, len, *b"moov").unwrap();
        let (u_body, u_end) = find_child(&mut buf, m_body, m_end, *b"udta").unwrap();
        let (me_body, me_end) = find_child(&mut buf, u_body, u_end, *b"meta").unwrap();
        let (i_body, i_end) = find_child(&mut buf, me_body + 4, me_end, *b"ilst").unwrap();
        let (nam_body, nam_end) = find_child(&mut buf, i_body, i_end, *b"\xa9nam").unwrap();
        assert!(nam_body < nam_end);
        assert_eq!(buf.into_inner().reads, 1);
    }

    #[test]
    fn handles_extended_64bit_and_unsized_boxes() {
        let mut raw = Vec::new();
        // 64-bit size box of 20 bytes: 16-byte header + 4-byte body "abcd".
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(b"wide");
        raw.extend_from_slice(&20u64.to_be_bytes());
        raw.extend_from_slice(b"abcd");
        // Size-0 box extending to EOF.
        raw.extend_from_slice(&0u32.to_be_bytes());
        raw.extend_from_slice(b"tail");
        raw.extend_from_slice(b"xyz");

        let len = raw.len() as u64;
        let mut cursor = Cursor::new(raw);
        let mut pos = 0;
        let (k1, b1, e1) = next_box_at(&mut cursor, &mut pos, 0, len).unwrap();
        assert_eq!((k1, b1, e1), (*b"wide", 16, 20));
        assert_eq!(pos, 16);
        let (k2, b2, e2) = next_box_at(&mut cursor, &mut pos, e1, len).unwrap();
        assert_eq!((k2, b2, e2), (*b"tail", 28, len));
        assert_eq!(pos, 28);
        // Backward seek works too.
        let (k1_again, _, _) = next_box_at(&mut cursor, &mut pos, 0, len).unwrap();
        assert_eq!(k1_again, *b"wide");
    }
}
