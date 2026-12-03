//! eD2K tag encoding and decoding.

use thiserror::Error;

/// Name of an eD2K tag: either a stock numeric ID or a textual name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagName {
    /// Stock tag identified by its numeric name ID.
    Id(u8),
    /// Custom tag identified by a textual name.
    Text(String),
}

/// Value carried by an eD2K tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagValue {
    /// UTF-8 string value.
    String(String),
    /// 32-bit unsigned integer.
    U32(u32),
    /// 16-bit unsigned integer.
    U16(u16),
    /// 8-bit unsigned integer.
    U8(u8),
    /// 64-bit unsigned integer.
    U64(u64),
    /// Opaque binary value.
    Blob(Vec<u8>),
}

/// One eD2K tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// Tag name.
    pub name: TagName,
    /// Tag value.
    pub value: TagValue,
}

/// Errors produced while encoding or decoding eD2K tags.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TagError {
    /// The tag ended before a field or value was complete.
    #[error("truncated tag while reading {0}")]
    Truncated(&'static str),
    /// The tag type cannot be skipped or decoded.
    #[error("unknown tag type: 0x{0:02X}")]
    UnknownType(u8),
    /// A string value exceeds the 16-bit wire length.
    #[error("tag string is too long: {0} bytes")]
    StringTooLong(usize),
    /// A tag name exceeds the 16-bit wire length.
    #[error("tag name is too long: {0} bytes")]
    NameTooLong(usize),
    /// A blob value exceeds the 32-bit wire length.
    #[error("tag blob is too long: {0} bytes")]
    BlobTooLong(usize),
}

/// Encodes a sequence of tags, without a tag count.
pub fn encode_tags(tags: &[Tag]) -> Result<Vec<u8>, TagError> {
    let mut encoded = Vec::new();
    for tag in tags {
        encode_tag(tag, &mut encoded)?;
    }
    Ok(encoded)
}

/// Decodes a complete sequence of tags.
pub fn parse_tags(bytes: &[u8]) -> Result<Vec<Tag>, TagError> {
    let mut reader = Reader::new(bytes);
    let mut tags = Vec::new();
    while !reader.is_empty() {
        tags.push(parse_tag(&mut reader)?);
    }
    Ok(tags)
}

fn encode_tag(tag: &Tag, encoded: &mut Vec<u8>) -> Result<(), TagError> {
    let (type_byte, value) = match &tag.value {
        TagValue::String(value) => {
            let bytes = value.as_bytes();
            if (1..=16).contains(&bytes.len()) {
                (0x10 + bytes.len() as u8, bytes.to_vec())
            } else {
                let length =
                    u16::try_from(bytes.len()).map_err(|_| TagError::StringTooLong(bytes.len()))?;
                let mut value = Vec::with_capacity(2 + bytes.len());
                value.extend_from_slice(&length.to_le_bytes());
                value.extend_from_slice(bytes);
                (0x02, value)
            }
        }
        TagValue::U32(value) => (0x03, value.to_le_bytes().to_vec()),
        TagValue::U16(value) => (0x08, value.to_le_bytes().to_vec()),
        TagValue::U8(value) => (0x09, vec![*value]),
        TagValue::U64(value) => (0x0B, value.to_le_bytes().to_vec()),
        TagValue::Blob(value) => {
            let length =
                u32::try_from(value.len()).map_err(|_| TagError::BlobTooLong(value.len()))?;
            let mut encoded_value = Vec::with_capacity(4 + value.len());
            encoded_value.extend_from_slice(&length.to_le_bytes());
            encoded_value.extend_from_slice(value);
            (0x07, encoded_value)
        }
    };

    match &tag.name {
        TagName::Id(id) => {
            encoded.push(type_byte | 0x80);
            encoded.push(*id);
        }
        TagName::Text(name) => {
            let length =
                u16::try_from(name.len()).map_err(|_| TagError::NameTooLong(name.len()))?;
            encoded.push(type_byte);
            encoded.extend_from_slice(&length.to_le_bytes());
            encoded.extend_from_slice(name.as_bytes());
        }
    }
    encoded.extend_from_slice(&value);
    Ok(())
}

fn parse_tag(reader: &mut Reader<'_>) -> Result<Tag, TagError> {
    let raw_type = reader.u8("tag type")?;
    let compact = raw_type & 0x80 != 0;
    let tag_type = raw_type & 0x7F;

    let name = if compact {
        TagName::Id(reader.u8("tag name")?)
    } else {
        let length = reader.u16("tag name")? as usize;
        if length == 1 {
            TagName::Id(reader.u8("tag name")?)
        } else {
            let bytes = reader.take(length, "tag name")?;
            TagName::Text(decode_ed2k_string(bytes))
        }
    };

    let value = match tag_type {
        0x01 => TagValue::Blob(reader.take(16, "tag value")?.to_vec()),
        0x02 => {
            let length = reader.u16("tag value")? as usize;
            let bytes = reader.take(length, "tag value")?;
            TagValue::String(decode_ed2k_string(bytes))
        }
        0x03 => TagValue::U32(reader.u32("tag value")?),
        0x04 => TagValue::Blob(reader.take(4, "tag value")?.to_vec()),
        0x05 => TagValue::U8(reader.u8("tag value")?),
        0x06 => {
            let bits = reader.u16("tag value")? as usize;
            TagValue::Blob(reader.take(bits / 8 + 1, "tag value")?.to_vec())
        }
        0x07 => {
            let length = reader.u32("tag value")? as usize;
            TagValue::Blob(reader.take(length, "tag value")?.to_vec())
        }
        0x08 => TagValue::U16(reader.u16("tag value")?),
        0x09 => TagValue::U8(reader.u8("tag value")?),
        0x0B => TagValue::U64(reader.u64("tag value")?),
        0x11..=0x26 => {
            let length = usize::from(tag_type - 0x10);
            let bytes = reader.take(length, "tag value")?;
            TagValue::String(decode_ed2k_string(bytes))
        }
        other => return Err(TagError::UnknownType(other)),
    };

    Ok(Tag { name, value })
}

fn decode_ed2k_string(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_empty(&self) -> bool {
        self.offset >= self.bytes.len()
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], TagError> {
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(TagError::Truncated(what))?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, TagError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, TagError> {
        let bytes = self.take(2, what)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, TagError> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self, what: &'static str) -> Result<u64, TagError> {
        let bytes = self.take(8, what)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("fixed length")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_tag(id: u8, value: TagValue) -> Tag {
        Tag {
            name: TagName::Id(id),
            value,
        }
    }

    fn text_tag(name: &str, value: TagValue) -> Tag {
        Tag {
            name: TagName::Text(name.to_string()),
            value,
        }
    }

    #[test]
    fn encodes_a_compact_short_string_tag() {
        let tags = vec![id_tag(0x01, TagValue::String("shaul".to_string()))];
        assert_eq!(
            encode_tags(&tags).unwrap(),
            vec![0x95, 0x01, b's', b'h', b'a', b'u', b'l']
        );
    }

    #[test]
    fn encodes_a_long_string_with_a_u16_length() {
        let value = "abcdefghijklmnopq";
        let tags = vec![id_tag(0x01, TagValue::String(value.to_string()))];
        let mut expected = vec![0x82, 0x01, 0x11, 0x00];
        expected.extend_from_slice(value.as_bytes());
        assert_eq!(encode_tags(&tags).unwrap(), expected);
    }

    #[test]
    fn encodes_named_tags_with_a_u16_name_length() {
        let tags = vec![text_tag("offerfiles_v", TagValue::U32(1))];
        let mut expected = vec![0x03, 0x0C, 0x00];
        expected.extend_from_slice(b"offerfiles_v");
        expected.extend_from_slice(&1_u32.to_le_bytes());
        assert_eq!(encode_tags(&tags).unwrap(), expected);
    }

    #[test]
    fn round_trips_every_supported_value_type() {
        let tags = vec![
            id_tag(0x01, TagValue::String("short".to_string())),
            id_tag(0x02, TagValue::String("x".repeat(20))),
            id_tag(0x03, TagValue::U8(7)),
            id_tag(0x04, TagValue::U16(500)),
            id_tag(0x05, TagValue::U32(70_000)),
            id_tag(0x06, TagValue::U64(5_000_000_000)),
            id_tag(0x07, TagValue::Blob(vec![1, 2, 3])),
            text_tag("custom", TagValue::U32(9)),
        ];
        let encoded = encode_tags(&tags).unwrap();
        assert_eq!(parse_tags(&encoded).unwrap(), tags);
    }

    #[test]
    fn decodes_old_style_and_compact_stock_tags() {
        let old = [0x03, 0x01, 0x00, 0x0C, 0x2A, 0x00, 0x00, 0x00];
        assert_eq!(
            parse_tags(&old).unwrap(),
            vec![id_tag(0x0C, TagValue::U32(42))]
        );

        let compact = [0x83, 0x0C, 0x2A, 0x00, 0x00, 0x00];
        assert_eq!(
            parse_tags(&compact).unwrap(),
            vec![id_tag(0x0C, TagValue::U32(42))]
        );
    }

    #[test]
    fn decodes_compressed_string_types() {
        let bytes = [0x14, 0x01, 0x00, 0x0B, b'a', b'b', b'c', b'd'];
        assert_eq!(
            parse_tags(&bytes).unwrap(),
            vec![id_tag(0x0B, TagValue::String("abcd".to_string()))]
        );
    }

    #[test]
    fn decodes_named_string_tags() {
        let mut bytes = vec![0x02, 0x04, 0x00];
        bytes.extend_from_slice(b"name");
        bytes.extend_from_slice(&3_u16.to_le_bytes());
        bytes.extend_from_slice(b"foo");
        assert_eq!(
            parse_tags(&bytes).unwrap(),
            vec![text_tag("name", TagValue::String("foo".to_string()))]
        );
    }

    #[test]
    fn strips_a_utf8_bom_from_string_values() {
        let mut bytes = vec![0x02, 0x01, 0x00, 0x01];
        bytes.extend_from_slice(&6_u16.to_le_bytes());
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF, b'b', b'o', b'm']);
        assert_eq!(
            parse_tags(&bytes).unwrap(),
            vec![id_tag(0x01, TagValue::String("bom".to_string()))]
        );
    }

    #[test]
    fn rejects_truncated_unknown_and_oversized_tags() {
        assert!(parse_tags(&[0x83]).is_err());
        assert!(parse_tags(&[0x83, 0x01, 0x03, 0x00]).is_err());
        assert!(matches!(
            parse_tags(&[0x0C, 0x01, 0x00, 0x01]),
            Err(TagError::UnknownType(0x0C))
        ));
        assert!(matches!(
            encode_tags(&[id_tag(
                0x01,
                TagValue::String("a".repeat(u16::MAX as usize + 1))
            )]),
            Err(TagError::StringTooLong(_))
        ));
    }
}
