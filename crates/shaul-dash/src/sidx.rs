//! Segment Index Box (`sidx`) parsing for single-file DASH representations.

use shaul_core::{Error, Result};

/// One `sidx` reference.
pub(crate) struct SidxReference {
    /// 0 for media, 1 for another index segment.
    pub(crate) reference_type: u8,
    /// Referenced size in bytes.
    pub(crate) size: u64,
}

/// Parsed `sidx` box.
pub(crate) struct Sidx {
    /// Offset of the end of the `sidx` box within the fetched index bytes.
    pub(crate) box_end: u64,
    /// Offset from the end of the `sidx` box to the first referenced byte.
    pub(crate) first_offset: u64,
    /// References in index order.
    pub(crate) references: Vec<SidxReference>,
}

/// Finds the first `sidx` box in `bytes` and parses its references.
pub(crate) fn parse_sidx(bytes: &[u8]) -> Result<Sidx> {
    let mut offset = 0usize;
    while offset + 8 <= bytes.len() {
        let size32 = u32::from_be_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .expect("four-byte box size"),
        );
        let name = &bytes[offset + 4..offset + 8];
        let (header, size) = if size32 == 1 {
            if offset + 16 > bytes.len() {
                return Err(Error::Backend(
                    "DASH sidx box has a truncated large size".to_string(),
                ));
            }
            let size = u64::from_be_bytes(
                bytes[offset + 8..offset + 16]
                    .try_into()
                    .expect("eight-byte box size"),
            );
            (16usize, size)
        } else if size32 == 0 {
            (8usize, (bytes.len() - offset) as u64)
        } else {
            (8usize, u64::from(size32))
        };
        if size < header as u64 {
            return Err(Error::Backend(format!(
                "DASH sidx box has an invalid size {size}"
            )));
        }
        let size = usize::try_from(size)
            .map_err(|_| Error::Backend("DASH sidx box size does not fit in memory".to_string()))?;
        let end = offset.checked_add(size).ok_or_else(|| {
            Error::Backend("DASH sidx box size overflows the index range".to_string())
        })?;
        if end > bytes.len() {
            return Err(Error::Backend(
                "DASH sidx box extends past the index range".to_string(),
            ));
        }
        if name == b"sidx" {
            let mut sidx = parse_sidx_box(&bytes[offset + header..end])?;
            sidx.box_end = end as u64;
            return Ok(sidx);
        }
        offset = end;
    }
    Err(Error::Backend(
        "DASH SegmentBase index does not contain a sidx box".to_string(),
    ))
}

fn parse_sidx_box(payload: &[u8]) -> Result<Sidx> {
    let mut cursor = Cursor::new(payload);
    let version = cursor.u8("version")?;
    cursor.skip(3, "flags")?;
    cursor.skip(4, "reference_ID")?;
    cursor.skip(4, "timescale")?;
    let first_offset = match version {
        0 => {
            cursor.skip(4, "earliest_presentation_time")?;
            u64::from(cursor.u32("first_offset")?)
        }
        1 => {
            cursor.skip(8, "earliest_presentation_time")?;
            cursor.u64("first_offset")?
        }
        other => {
            return Err(Error::Backend(format!(
                "DASH sidx version {other} is not supported"
            )));
        }
    };
    cursor.skip(2, "reserved")?;
    let count = cursor.u16("reference_count")?;
    let mut references = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let word = cursor.u32("reference")?;
        let reference_type = (word >> 31) as u8;
        let size = u64::from(word & 0x7FFF_FFFF);
        cursor.skip(4, "subsegment_duration")?;
        cursor.skip(4, "SAP")?;
        references.push(SidxReference {
            reference_type,
            size,
        });
    }
    if !cursor.is_empty() {
        return Err(Error::Backend(
            "DASH sidx box has trailing bytes".to_string(),
        ));
    }
    Ok(Sidx {
        box_end: 0,
        first_offset,
        references,
    })
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, len: usize, name: &str) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| Error::Backend(format!("DASH sidx {name} overflows the index range")))?;
        let value = self.bytes.get(self.offset..end).ok_or_else(|| {
            Error::Backend(format!("DASH sidx is truncated while reading {name}"))
        })?;
        self.offset = end;
        Ok(value)
    }

    fn skip(&mut self, len: usize, name: &str) -> Result<()> {
        self.take(len, name).map(|_| ())
    }

    fn u8(&mut self, name: &str) -> Result<u8> {
        Ok(self.take(1, name)?[0])
    }

    fn u16(&mut self, name: &str) -> Result<u16> {
        Ok(u16::from_be_bytes(
            self.take(2, name)?.try_into().expect("two bytes"),
        ))
    }

    fn u32(&mut self, name: &str) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4, name)?.try_into().expect("four bytes"),
        ))
    }

    fn u64(&mut self, name: &str) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8, name)?.try_into().expect("eight bytes"),
        ))
    }

    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }
}

#[cfg(test)]
pub(crate) fn test_sidx_box(
    version: u8,
    first_offset: u64,
    references: &[(u8, u32, u32)],
) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.push(version);
    payload.extend_from_slice(&[0, 0, 0]);
    payload.extend_from_slice(&1u32.to_be_bytes());
    payload.extend_from_slice(&1000u32.to_be_bytes());
    if version == 0 {
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&(first_offset as u32).to_be_bytes());
    } else {
        payload.extend_from_slice(&0u64.to_be_bytes());
        payload.extend_from_slice(&first_offset.to_be_bytes());
    }
    payload.extend_from_slice(&0u16.to_be_bytes());
    payload.extend_from_slice(&(references.len() as u16).to_be_bytes());
    for (reference_type, size, duration) in references {
        let word = (u32::from(*reference_type) << 31) | (size & 0x7FFF_FFFF);
        payload.extend_from_slice(&word.to_be_bytes());
        payload.extend_from_slice(&duration.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
    }
    let mut output = Vec::with_capacity(payload.len() + 8);
    output.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    output.extend_from_slice(b"sidx");
    output.extend_from_slice(&payload);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_0_references_and_first_offset() {
        let bytes = test_sidx_box(0, 7, &[(0, 100, 2000), (0, 50, 1000)]);
        let sidx = parse_sidx(&bytes).unwrap();
        assert_eq!(sidx.box_end, bytes.len() as u64);
        assert_eq!(sidx.first_offset, 7);
        assert_eq!(sidx.references.len(), 2);
        assert_eq!(sidx.references[0].reference_type, 0);
        assert_eq!(sidx.references[0].size, 100);
        assert_eq!(sidx.references[1].size, 50);
    }

    #[test]
    fn parses_version_1_after_a_free_box() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&12u32.to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&test_sidx_box(1, 1 << 33, &[(0, 10, 1)]));
        let sidx = parse_sidx(&bytes).unwrap();
        assert_eq!(sidx.box_end, bytes.len() as u64);
        assert_eq!(sidx.first_offset, 1 << 33);
        assert_eq!(sidx.references[0].size, 10);
    }

    #[test]
    fn keeps_hierarchical_reference_types() {
        let bytes = test_sidx_box(0, 0, &[(1, 42, 100), (0, 10, 100)]);
        let sidx = parse_sidx(&bytes).unwrap();
        assert_eq!(sidx.references[0].reference_type, 1);
        assert_eq!(sidx.references[0].size, 42);
        assert_eq!(sidx.references[1].reference_type, 0);
    }

    #[test]
    fn rejects_truncated_or_missing_boxes() {
        let bytes = test_sidx_box(0, 0, &[(0, 10, 100)]);
        assert!(parse_sidx(&bytes[..bytes.len() - 1]).is_err());
        assert!(parse_sidx(b"not a box").is_err());
        let mut free = Vec::new();
        free.extend_from_slice(&12u32.to_be_bytes());
        free.extend_from_slice(b"free");
        free.extend_from_slice(&0u32.to_be_bytes());
        assert!(parse_sidx(&free).is_err());
    }
}
