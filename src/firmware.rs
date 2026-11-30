//! Firmware images in Intel HEX and Motorola S-record (S19 / S28 / S37) text form:
//! parsed into address blocks, and laid out for the hex view with real addresses.

use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    IntelHex,
    SRecord,
}

impl Format {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Format::IntelHex => "Intel HEX",
            Format::SRecord => "Motorola S-record",
        }
    }
}

/// A run of consecutive bytes at an address.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub address: u64,
    pub data: Vec<u8>,
}

impl Block {
    pub(crate) fn end(&self) -> u64 {
        self.address + self.data.len() as u64
    }
}

#[derive(Debug)]
pub(crate) struct Image {
    pub format: Format,
    /// Sorted by address, not touching each other.
    pub blocks: Vec<Block>,
    /// Entry point (start address record), if the file has one.
    pub start: Option<u64>,
}

/// Which format `text` is in, from its first record (a cheap check; parsing validates the rest).
pub(crate) fn detect(text: &str) -> Option<Format> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let hex_tail = |s: &str| s.len() >= 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(rest) = line.strip_prefix(':')
        && hex_tail(rest)
    {
        return Some(Format::IntelHex);
    }
    let bytes = line.as_bytes();
    if bytes.len() >= 10 && matches!(bytes[0], b'S' | b's') && bytes[1].is_ascii_digit() && hex_tail(&line[2..]) {
        return Some(Format::SRecord);
    }
    None
}

/// File extensions of firmware images (the content must match too).
pub(crate) fn is_image_extension(lang: &str) -> bool {
    matches!(
        lang.to_ascii_lowercase().as_str(),
        "hex"
            | "ihex"
            | "ihx"
            | "h86"
            | "hxl"
            | "hxh"
            | "a43"
            | "a90"
            | "mcs"
            | "s19"
            | "s28"
            | "s37"
            | "srec"
            | "srecord"
            | "mot"
            | "mhx"
            | "sx"
            | "exo"
            | "s3"
    )
}

pub(crate) fn parse(text: &str) -> Result<Image, String> {
    let format = detect(text).ok_or("Not an Intel HEX or S-record file")?;
    let mut writer = Writer::default();
    let start = match format {
        Format::IntelHex => parse_intel(text, &mut writer)?,
        Format::SRecord => parse_srec(text, &mut writer)?,
    };
    Ok(Image {
        format,
        blocks: writer.finish(),
        start,
    })
}

/// Records in file order; later bytes at the same address win.
#[derive(Default)]
struct Writer {
    records: BTreeMap<u64, Vec<u8>>,
}

impl Writer {
    fn write(&mut self, address: u64, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        // Same start twice: keep the longer data under the newer bytes.
        if let Some(old) = self.records.get_mut(&address)
            && old.len() > data.len()
        {
            old[..data.len()].copy_from_slice(&data);
            return;
        }
        self.records.insert(address, data);
    }

    fn finish(self) -> Vec<Block> {
        let mut blocks: Vec<Block> = Vec::new();
        for (address, data) in self.records {
            match blocks.last_mut() {
                Some(last) if address <= last.end() => {
                    let at = (address - last.address) as usize;
                    let overlap = (last.data.len() - at).min(data.len());
                    last.data[at..at + overlap].copy_from_slice(&data[..overlap]);
                    last.data.extend_from_slice(&data[overlap..]);
                }
                _ => blocks.push(Block { address, data }),
            }
        }
        blocks
    }
}

fn hex_bytes(s: &str, line: usize) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("Line {line}: not hexadecimal"));
    }
    Ok((0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect())
}

fn parse_intel(text: &str, out: &mut Writer) -> Result<Option<u64>, String> {
    let mut base = 0u64; // from type 02 (segment * 16) or 04 (upper 16 bits)
    let mut start = None;
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let rec = line.strip_prefix(':').ok_or(format!("Line {n}: a record starts with ':'"))?;
        let bytes = hex_bytes(rec, n)?;
        if bytes.len() < 5 || bytes.len() != 5 + bytes[0] as usize {
            return Err(format!("Line {n}: wrong record length"));
        }
        if bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
            return Err(format!("Line {n}: checksum mismatch"));
        }
        let data = &bytes[4..bytes.len() - 1];
        let offset = u16::from_be_bytes([bytes[1], bytes[2]]) as u64;
        let be = |d: &[u8]| d.iter().fold(0u64, |a, &b| a << 8 | b as u64);
        match bytes[3] {
            0x00 => {
                // Segment addressing wraps within the 64 KiB segment; linear doesn't matter here.
                out.write(base + offset, data.to_vec());
            }
            0x01 => break,
            0x02 if data.len() == 2 => base = be(data) << 4,
            0x04 if data.len() == 2 => base = be(data) << 16,
            0x03 if data.len() == 4 => start = Some((be(&data[..2]) << 4) + be(&data[2..])),
            0x05 if data.len() == 4 => start = Some(be(data)),
            kind => return Err(format!("Line {n}: unsupported record type {kind:02X}")),
        }
    }
    Ok(start)
}

fn parse_srec(text: &str, out: &mut Writer) -> Result<Option<u64>, String> {
    let mut start = None;
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let b = line.as_bytes();
        if b.len() < 4 || !matches!(b[0], b'S' | b's') {
            return Err(format!("Line {n}: a record starts with 'S'"));
        }
        let kind = b[1];
        let bytes = hex_bytes(&line[2..], n)?;
        if bytes.is_empty() || bytes.len() != 1 + bytes[0] as usize {
            return Err(format!("Line {n}: wrong record length"));
        }
        if bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0xFF {
            return Err(format!("Line {n}: checksum mismatch"));
        }
        let body = &bytes[1..bytes.len() - 1];
        let address_len = match kind {
            b'0' | b'1' | b'5' | b'9' => 2,
            b'2' | b'6' | b'8' => 3,
            b'3' | b'7' => 4,
            _ => return Err(format!("Line {n}: unsupported record type S{}", kind as char)),
        };
        if body.len() < address_len {
            return Err(format!("Line {n}: record too short"));
        }
        let address = body[..address_len].iter().fold(0u64, |a, &b| a << 8 | b as u64);
        match kind {
            b'1'..=b'3' => out.write(address, body[address_len..].to_vec()),
            b'7'..=b'9' => start = Some(address),
            _ => {} // S0 header, S5/S6 record count
        }
    }
    Ok(start)
}

/// An image laid out for the hex view: each block starts on its own row (row = 16 bytes,
/// aligned to its address), the bytes before and after it in those rows are absent.
pub(crate) struct Map {
    pub format: Format,
    pub start: Option<u64>,
    segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    /// Offset in the laid-out bytes where its first row starts.
    pub offset: u64,
    /// Address of that first row (block address rounded down to a row).
    pub row_address: u64,
    /// Offsets of the block's own bytes.
    pub data: Range<u64>,
}

impl Segment {
    pub(crate) fn address(&self) -> u64 {
        self.row_address + (self.data.start - self.offset)
    }

    pub(crate) fn len(&self) -> u64 {
        self.data.end - self.data.start
    }
}

/// The laid-out bytes (absent ones are 0xFF, as erased flash) and their map.
pub(crate) fn layout(image: Image, row: u64) -> (Vec<u8>, Map) {
    let mut bytes = Vec::new();
    let mut segments = Vec::new();
    for block in image.blocks {
        let offset = bytes.len() as u64;
        let row_address = block.address / row * row;
        let lead = (block.address - row_address) as usize;
        bytes.resize(bytes.len() + lead, 0xFF);
        let start = bytes.len() as u64;
        bytes.extend_from_slice(&block.data);
        let end = bytes.len() as u64;
        bytes.resize(bytes.len().div_ceil(row as usize) * row as usize, 0xFF);
        segments.push(Segment {
            offset,
            row_address,
            data: start..end,
        });
    }
    (
        bytes,
        Map {
            format: image.format,
            start: image.start,
            segments,
        },
    )
}

impl Map {
    pub(crate) fn segments(&self) -> &[Segment] {
        &self.segments
    }

    fn segment_at(&self, offset: u64) -> Option<&Segment> {
        let i = self.segments.partition_point(|s| s.offset <= offset).checked_sub(1)?;
        self.segments.get(i)
    }

    /// The address shown for a laid-out offset.
    pub(crate) fn address(&self, offset: u64) -> u64 {
        self.segment_at(offset).map_or(offset, |s| s.row_address + (offset - s.offset))
    }

    /// Whether the file defines the byte at this offset.
    pub(crate) fn present(&self, offset: u64) -> bool {
        self.segment_at(offset).is_some_and(|s| s.data.contains(&offset))
    }

    /// A segment starts at this offset (and it isn't the first).
    pub(crate) fn starts_segment(&self, offset: u64) -> bool {
        offset != 0 && self.segments.binary_search_by_key(&offset, |s| s.offset).is_ok()
    }

    /// The laid-out offset of an address, or of the nearest data after it.
    pub(crate) fn offset_of(&self, address: u64) -> Option<u64> {
        self.segments.iter().find_map(|s| {
            let row_end = s.row_address + (s.data.end.div_ceil(16) * 16 - s.offset);
            (address < row_end).then(|| s.offset + address.saturating_sub(s.row_address).max(s.data.start - s.offset))
        })
    }

    pub(crate) fn data_bytes(&self) -> u64 {
        self.segments.iter().map(Segment::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_hex_with_extended_linear_address_blocks() {
        let text = ":020000040800F2\n:10000000000102030405060708090A0B0C0D0E0F78\n:0400100010111213A6\n:020000041000EA\n:02FFFE00AABB9C\n:0400000508000131BD\n:00000001FF\n";
        let image = parse(text).unwrap();
        assert_eq!(image.format, Format::IntelHex);
        assert_eq!(image.blocks.len(), 2);
        assert_eq!(image.blocks[0].address, 0x0800_0000);
        assert_eq!(image.blocks[0].data.len(), 20);
        assert_eq!(
            image.blocks[1],
            Block {
                address: 0x1000_FFFE,
                data: vec![0xAA, 0xBB]
            }
        );
        assert_eq!(image.start, Some(0x0800_0131));
        assert!(
            parse(":10000000000102030405060708090A0B0C0D0E0F00\n")
                .unwrap_err()
                .contains("checksum")
        );
    }

    #[test]
    fn s_records_16_24_32_bit() {
        let text = "S00600004844521B\nS1070100AABBCCDDE9\nS2090200000001020304EA\nS30900030000F0F1F2F32D\nS9030100FB\n";
        let image = parse(text).unwrap();
        assert_eq!(image.format, Format::SRecord);
        let addresses: Vec<u64> = image.blocks.iter().map(|b| b.address).collect();
        assert_eq!(addresses, [0x0100, 0x02_0000, 0x0003_0000]);
        assert_eq!(image.blocks[1].data, [0, 1, 2, 3, 4]);
        assert_eq!(image.start, Some(0x0100));
    }

    #[test]
    fn layout_maps_offsets_to_addresses() {
        let image = Image {
            format: Format::IntelHex,
            start: None,
            blocks: vec![
                Block {
                    address: 0x1003,
                    data: vec![1; 20],
                },
                Block {
                    address: 0x8000_0000,
                    data: vec![2; 4],
                },
            ],
        };
        let (bytes, map) = layout(image, 16);
        // Block 1: rows 0x1000 and 0x1010 (32 bytes); block 2: one row.
        assert_eq!(bytes.len(), 48);
        assert_eq!(map.address(0), 0x1000);
        assert_eq!(map.address(19), 0x1013);
        assert!(!map.present(2) && map.present(3) && map.present(22) && !map.present(23));
        assert_eq!(map.address(32), 0x8000_0000);
        assert!(map.starts_segment(32) && !map.starts_segment(0));
        assert_eq!(map.offset_of(0x1005), Some(5));
        assert_eq!(map.offset_of(0x0), Some(3));
        assert_eq!(map.offset_of(0x2000), Some(32));
        assert_eq!(map.offset_of(0x8000_0002), Some(34));
        assert_eq!(map.offset_of(0x9000_0000), None);
        assert_eq!(map.data_bytes(), 24);
    }

    #[test]
    fn detects_formats() {
        assert_eq!(detect("\n:020000040800F2\n"), Some(Format::IntelHex));
        assert_eq!(detect("S00600004844521B"), Some(Format::SRecord));
        assert_eq!(detect("Some text"), None);
        assert_eq!(detect(": not hex"), None);
    }
}
