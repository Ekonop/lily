//! Minimal protobuf wire reader/writer and base64url helper shared by API tokens,
//! SABR streaming, and Spotify canvas metadata.

use std::ops::Range;

use base64::{Engine as _, engine::general_purpose as gp};

/// Decoded wire value referencing the original input slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

/// Reads a protobuf base-128 varint, advancing `at`.
#[inline]
pub fn read_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let first = *bytes.get(*at)?;
    *at += 1;
    if first < 0x80 {
        return Some(u64::from(first));
    }
    let mut value = u64::from(first & 0x7f);
    for shift in (7..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Encoded byte length of a base-128 varint.
#[inline]
pub const fn varint_len(v: u64) -> usize {
    (63 - (v | 1).leading_zeros()) as usize / 7 + 1
}

/// Encoded byte length of a varint field `(field, value)`.
#[inline]
pub const fn varint_field_len(field: u64, value: u64) -> usize {
    varint_len(field << 3) + varint_len(value)
}

/// Encoded byte length of a length-delimited field `(field, data_len)`.
#[inline]
pub const fn bytes_field_len(field: u64, data_len: usize) -> usize {
    varint_len((field << 3) | 2) + varint_len(data_len as u64) + data_len
}

/// Zero-allocation iterator over protobuf wire fields, yielding `Err(())` on malformed input.
pub struct Fields<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<(u64, Value<'a>), ()>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.bytes.len() {
            return None;
        }
        let Some(tag) = read_varint(self.bytes, &mut self.at) else {
            self.at = self.bytes.len();
            return Some(Err(()));
        };
        let field = tag >> 3;
        if field == 0 {
            self.at = self.bytes.len();
            return Some(Err(()));
        }
        let val = match tag & 7 {
            0 => match read_varint(self.bytes, &mut self.at) {
                Some(v) => Value::Varint(v),
                None => {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                }
            },
            1 => {
                let Some(end) = self.at.checked_add(8) else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                let Some(raw) = self
                    .bytes
                    .get(self.at..end)
                    .and_then(|s| <[u8; 8]>::try_from(s).ok())
                else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                self.at = end;
                Value::Fixed64(u64::from_le_bytes(raw))
            }
            2 => {
                let Some(len) =
                    read_varint(self.bytes, &mut self.at).and_then(|n| usize::try_from(n).ok())
                else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                let Some(end) = self.at.checked_add(len) else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                let Some(slice) = self.bytes.get(self.at..end) else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                self.at = end;
                Value::Bytes(slice)
            }
            5 => {
                let Some(end) = self.at.checked_add(4) else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                let Some(raw) = self
                    .bytes
                    .get(self.at..end)
                    .and_then(|s| <[u8; 4]>::try_from(s).ok())
                else {
                    self.at = self.bytes.len();
                    return Some(Err(()));
                };
                self.at = end;
                Value::Fixed32(u32::from_le_bytes(raw))
            }
            _ => {
                self.at = self.bytes.len();
                return Some(Err(()));
            }
        };
        Some(Ok((field, val)))
    }
}

/// Iterates protobuf fields in `bytes` without allocating.
#[inline]
pub fn iter_fields(bytes: &[u8]) -> Fields<'_> {
    Fields { bytes, at: 0 }
}

/// Zero-allocation iterator over packed base-128 varints.
pub struct PackedVarints<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Iterator for PackedVarints<'_> {
    type Item = u64;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.bytes.len() {
            return None;
        }
        match read_varint(self.bytes, &mut self.at) {
            Some(v) => Some(v),
            None => {
                self.at = self.bytes.len();
                None
            }
        }
    }
}

/// Iterates packed varints in `bytes` without allocating.
#[inline]
pub fn iter_packed_varints(bytes: &[u8]) -> PackedVarints<'_> {
    PackedVarints { bytes, at: 0 }
}

/// Byte range of the first field matching `number`.
pub fn field_range(bytes: &[u8], number: u64) -> Option<Range<usize>> {
    let mut at = 0;
    while at < bytes.len() {
        let key = read_varint(bytes, &mut at)?;
        let start = at;
        let range = match key & 7 {
            0 => {
                read_varint(bytes, &mut at)?;
                start..at
            }
            1 => start..start.checked_add(8)?,
            2 => {
                let len = usize::try_from(read_varint(bytes, &mut at)?).ok()?;
                at..at.checked_add(len)?
            }
            5 => start..start.checked_add(4)?,
            _ => return None,
        };
        if range.end > bytes.len() {
            return None;
        }
        at = range.end;
        if key >> 3 == number {
            return Some(range);
        }
    }
    None
}

/// Parses every protobuf field in `bytes`, returning `None` on malformed input.
pub fn parse_fields(bytes: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    iter_fields(bytes).collect::<Result<Vec<_>, ()>>().ok()
}

pub fn push_varint(buf: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buf.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

pub fn push_varint_field(buf: &mut Vec<u8>, field: u64, value: u64) {
    push_varint(buf, field << 3);
    push_varint(buf, value);
}

pub fn push_bytes_field(buf: &mut Vec<u8>, field: u64, data: &[u8]) {
    push_varint(buf, (field << 3) | 2);
    push_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

/// Decodes base64url (or standard base64), tolerating optional trailing `=` padding.
pub fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim_end_matches('=');
    gp::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| gp::STANDARD_NO_PAD.decode(trimmed))
        .ok()
}

/// Decodes base64url (or standard base64) into `out` without allocating.
pub fn decode_base64url_into(text: &str, out: &mut [u8]) -> Option<usize> {
    let trimmed = text.trim_end_matches('=');
    gp::URL_SAFE_NO_PAD
        .decode_slice(trimmed, out)
        .or_else(|_| gp::STANDARD_NO_PAD.decode_slice(trimmed, out))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_len_matches_push_varint_at_all_boundaries() {
        for v in [
            0u64,
            1,
            127,
            128,
            (1 << 14) - 1,
            1 << 14,
            (1 << 21) - 1,
            1 << 21,
            (1 << 28) - 1,
            1 << 28,
            (1 << 35) - 1,
            1 << 35,
            (1 << 42) - 1,
            1 << 42,
            (1 << 49) - 1,
            1 << 49,
            (1 << 56) - 1,
            1 << 56,
            (1 << 63) - 1,
            1 << 63,
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            push_varint(&mut buf, v);
            assert_eq!(varint_len(v), buf.len(), "for {v}");
            let mut at = 0;
            assert_eq!(read_varint(&buf, &mut at), Some(v));
            assert_eq!(at, buf.len());
        }
    }

    #[test]
    fn iter_fields_packed_varints_and_base64url_into() {
        let mut msg = Vec::new();
        push_varint_field(&mut msg, 1, 42);
        push_bytes_field(&mut msg, 2, b"hello");
        let fields = parse_fields(&msg).unwrap();
        assert_eq!(
            fields,
            vec![(1, Value::Varint(42)), (2, Value::Bytes(b"hello"))]
        );
        // Field 0 is rejected.
        assert!(parse_fields(&[0x00, 0x01]).is_none());

        let mut packed = Vec::new();
        for v in [0, 1, 127, 128, 100_000] {
            push_varint(&mut packed, v);
        }
        let got: Vec<u64> = iter_packed_varints(&packed).collect();
        assert_eq!(got, vec![0, 1, 127, 128, 100_000]);

        let mut stack = [0u8; 16];
        let n = decode_base64url_into("AQID==", &mut stack).unwrap();
        assert_eq!(&stack[..n], &[1, 2, 3]);
        assert!(decode_base64url_into("AQID", &mut [0u8; 2]).is_none());
    }
}
