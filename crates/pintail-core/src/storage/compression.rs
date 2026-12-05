//! The scans of duckdb/src/storage/compression/*.cpp @ rust-port-baseline: how a column segment's
//! bytes become values. Everything here comes from a file, so it is bounds-checked and reports a
//! damaged file as an error, as C++ does since `CompressionSegmentReader`.
//!
//! These decode a whole segment. Scanning part of one, and doing so vectorized, comes with
//! scanning tables in place.

use super::block_manager::{corrupt, corrupted};
use super::statistics::BaseStatistics;
use pintail_common::serializer::StorageVersion;
use pintail_common::types::PhysicalType;
use pintail_common::{Error, ErrorKind, Result};

/// `CompressionType`.
pub const COMPRESSION_UNCOMPRESSED: u8 = 1;
pub const COMPRESSION_CONSTANT: u8 = 2;
pub const COMPRESSION_RLE: u8 = 3;
pub const COMPRESSION_DICTIONARY: u8 = 4;
pub const COMPRESSION_PFOR_DELTA: u8 = 5;
pub const COMPRESSION_BITPACKING: u8 = 6;
pub const COMPRESSION_FSST: u8 = 7;
pub const COMPRESSION_CHIMP: u8 = 8;
pub const COMPRESSION_PATAS: u8 = 9;
pub const COMPRESSION_ALP: u8 = 10;
pub const COMPRESSION_ALPRD: u8 = 11;
pub const COMPRESSION_ROARING: u8 = 13;
pub const COMPRESSION_ZSTD: u8 = 12;
pub const COMPRESSION_EMPTY: u8 = 14;
pub const COMPRESSION_DICT_FSST: u8 = 15;

/// `BITPACKING_ALGORITHM_GROUP_SIZE`.
const ALGORITHM_GROUP_SIZE: usize = 32;
/// A selection of fewer rows than one in this many of a range reads each row's packed value where it
/// is, rather than unpacking the whole range.
const SPARSE_KEEP_RATIO: usize = 8;
/// `BITPACKING_METADATA_GROUP_SIZE`.
const METADATA_GROUP_SIZE: usize = 2048;

pub fn compression_name(compression: u8) -> &'static str {
    match compression {
        COMPRESSION_CHIMP => "Chimp",
        COMPRESSION_PATAS => "Patas",
        12 => "ZSTD",
        _ => "this",
    }
}

/// `CompressionTypeToString`.
pub fn storage_name(compression: u8) -> &'static str {
    match compression {
        COMPRESSION_UNCOMPRESSED => "Uncompressed",
        COMPRESSION_CONSTANT => "Constant",
        COMPRESSION_RLE => "RLE",
        COMPRESSION_DICTIONARY => "Dictionary",
        COMPRESSION_PFOR_DELTA => "PFOR",
        COMPRESSION_BITPACKING => "BitPacking",
        COMPRESSION_FSST => "FSST",
        COMPRESSION_CHIMP => "Chimp",
        COMPRESSION_PATAS => "Patas",
        COMPRESSION_ALP => "ALP",
        COMPRESSION_ALPRD => "ALPRD",
        12 => "ZSTD",
        COMPRESSION_ROARING => "Roaring",
        COMPRESSION_EMPTY => "Empty Validity",
        COMPRESSION_DICT_FSST => "DICT_FSST",
        _ => "Unknown",
    }
}

/// The `CompressionType` that `CompressionTypeToString` names `name`.
pub fn compression_of_name(name: &str) -> Option<u8> {
    (COMPRESSION_UNCOMPRESSED..=COMPRESSION_DICT_FSST).find(|compression| storage_name(*compression) == name)
}

/// `CompressionTypeIsAvailable` in a file of `version` (any, of none): `Err` with whether the method is
/// deprecated, else not available yet.
pub fn compression_availability(compression: u8, version: Option<StorageVersion>) -> std::result::Result<(), bool> {
    let (minimum, maximum) = match compression {
        COMPRESSION_PATAS | COMPRESSION_CHIMP => return Err(true),
        COMPRESSION_DICTIONARY | COMPRESSION_FSST => (StorageVersion::V0_10_2, Some(StorageVersion::V1_2_0)),
        COMPRESSION_ROARING | COMPRESSION_ZSTD => (StorageVersion::V1_2_0, None),
        COMPRESSION_DICT_FSST => (StorageVersion::V1_3_0, None),
        // not implemented: after every version
        COMPRESSION_PFOR_DELTA => return if version.is_some() { Err(false) } else { Ok(()) },
        _ => return Ok(()),
    };
    let Some(version) = version else { return Ok(()) };
    if minimum > version {
        return Err(false);
    }
    if maximum.is_some_and(|maximum| maximum < version) {
        return Err(true);
    }
    Ok(())
}

/// `DBConfig::TryGetCompressionFunction`: whether a method can store a physical type (`TypeIsSupported` of
/// each in `internal_compression_methods`).
pub fn compression_supports(compression: u8, physical: PhysicalType) -> bool {
    use PhysicalType::*;
    let integer = matches!(
        physical,
        Bool | Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64 | Int128 | UInt128
    );
    let float = matches!(physical, Float | Double);
    match compression {
        COMPRESSION_CONSTANT => integer || float || physical == Bit,
        COMPRESSION_UNCOMPRESSED => integer || float || matches!(physical, List | Interval | Bit | Varchar),
        COMPRESSION_RLE => integer || float || physical == List,
        COMPRESSION_BITPACKING => integer || physical == List,
        COMPRESSION_DICTIONARY | COMPRESSION_FSST | COMPRESSION_ZSTD | COMPRESSION_DICT_FSST => physical == Varchar,
        COMPRESSION_CHIMP | COMPRESSION_PATAS | COMPRESSION_ALP | COMPRESSION_ALPRD => float,
        COMPRESSION_ROARING => matches!(physical, Bit | Bool),
        COMPRESSION_EMPTY => physical == Bit,
        _ => false,
    }
}

pub fn not_ported(compression: u8) -> Error {
    Error::not_implemented(format!(
        "reading {} compression from a database file is not yet ported to pintail",
        compression_name(compression)
    ))
}

fn out_of_bounds(what: &str) -> Error {
    corrupt(format!("{what} is out of bounds"))
}

/// A sub-slice, which fails rather than panics if the file is damaged.
pub(super) fn bytes<'a>(data: &'a [u8], offset: usize, size: usize, what: &str) -> Result<&'a [u8]> {
    offset
        .checked_add(size)
        .and_then(|end| data.get(offset..end))
        .ok_or_else(|| out_of_bounds(what))
}

fn u32_at(data: &[u8], offset: usize, what: &str) -> Result<u32> {
    let b = bytes(data, offset, 4, what)?;
    Ok(u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

fn u64_at(data: &[u8], offset: usize, what: &str) -> Result<u64> {
    let b = bytes(data, offset, 8, what)?;
    Ok(u64::from_le_bytes(b.try_into().expect("8 bytes")))
}

/// `FixedSizeScan`.
pub fn scan_uncompressed(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    let past_the_end = || corrupted("Corrupted fixed-size segment: array count extends past the end of the segment");
    let size = count.checked_mul(width).ok_or_else(past_the_end)?;
    out.extend_from_slice(segment.get(..size).ok_or_else(past_the_end)?);
    Ok(())
}

/// `ConstantScanFunction`: the value of the segment is in its statistics. A segment of NULLs only
/// has none there, and its rows are NULL by the validity column whatever they hold.
pub fn scan_constant(stats: &BaseStatistics, count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    let value = stats.min.map_or([0u8; 16], |min| min);
    for _ in 0..count {
        out.extend_from_slice(&value[..width]);
    }
    Ok(())
}

/// `ValidityScan`: a set bit means a value.
pub fn scan_validity(segment: &[u8], count: usize, out: &mut Vec<bool>) -> Result<()> {
    let words = segment
        .get(..count.div_ceil(64) * 8)
        .ok_or_else(|| corrupted("Corrupted validity segment: array count extends past the end of the segment"))?;
    for i in 0..count {
        out.push(words[i / 8] >> (i % 8) & 1 != 0);
    }
    Ok(())
}

/// `RLEScan`: a table of values and one of how often each repeats.
pub fn scan_rle(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    const RLE_HEADER_SIZE: usize = 8;
    let counts_at = u64_at(segment, 0, "the header of an RLE segment")? as usize;
    if counts_at < RLE_HEADER_SIZE || counts_at > segment.len() {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            "Corrupted RLE segment: rle_count_offset is corrupted",
        ));
    }
    let entries = ((counts_at - RLE_HEADER_SIZE) / width).min((segment.len() - counts_at) / 2);
    let mut remaining = count;
    let mut entry = 0;
    while remaining > 0 {
        if entry >= entries {
            return Err(corrupted(
                "Corrupted RLE segment: run counts do not cover the segment row count",
            ));
        }
        let run = bytes(segment, counts_at + entry * 2, 2, "an RLE run count")?;
        let run = usize::from(u16::from_le_bytes(run.try_into().expect("2 bytes")));
        if run > remaining {
            return Err(corrupt("an RLE run exceeds the rows of the segment"));
        }
        let value = bytes(segment, RLE_HEADER_SIZE + entry * width, width, "an RLE value")?;
        for _ in 0..run {
            out.extend_from_slice(value);
        }
        remaining -= run;
        entry += 1;
    }
    Ok(())
}

/// The `width`-bit value at bit `position`. The packed layouts are one stream of bits, least
/// significant first, whatever the integer type.
fn read_bits(data: &[u8], position: usize, width: usize) -> u128 {
    let mut result = 0u128;
    let mut read = 0;
    while read < width {
        let bit = position + read;
        let take = (8 - bit % 8).min(width - read);
        let byte = u128::from(data[bit / 8] >> (bit % 8)) & ((1 << take) - 1);
        result |= byte << read;
        read += take;
    }
    result
}

/// The number of bytes the groups of `count` values at `width` bits take.
fn packed_size(count: usize, width: usize) -> usize {
    count.div_ceil(ALGORITHM_GROUP_SIZE) * (ALGORITHM_GROUP_SIZE * width / 8)
}

/// `count` packed values.
fn unpack(data: &[u8], count: usize, width: usize, what: &str) -> Result<Vec<u128>> {
    bytes(data, 0, packed_size(count, width), what)?;
    if width <= 57 {
        let mut values = Vec::with_capacity(count);
        unpack_groups(data, count, width, |group| {
            values.extend(group.iter().map(|&value| u128::from(value)))
        });
        return Ok(values);
    }
    Ok((0..count).map(|i| read_bits(data, i * width, width)).collect())
}

/// [`unpack`] of values of at most 32 bits, as `u32`s.
fn unpack_u32(data: &[u8], count: usize, width: usize, what: &str) -> Result<Vec<u32>> {
    debug_assert!(width <= 32);
    bytes(data, 0, packed_size(count, width), what)?;
    let mut values = Vec::with_capacity(count);
    unpack_groups(data, count, width, |group| {
        values.extend(group.iter().map(|&value| value as u32))
    });
    Ok(values)
}

/// The most bits [`unpack_groups`] takes: a value and the bits before it in its first byte fit one `u64`.
const MAX_GROUP_WIDTH: usize = 57;

/// Calls `each` with `count` packed values of `width` bits (at most [`MAX_GROUP_WIDTH`]), 32 at a time and
/// fewer the last time, each group unpacked by code for its width (`BitpackingPrimitives::UnPackBlock`).
/// `data` must hold the [`packed_size`] of `count` values.
fn unpack_groups(data: &[u8], count: usize, width: usize, mut each: impl FnMut(&[u64])) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => unpack_groups_of::<$width>(data, count, &mut each),)*
                _ => unreachable!("a bit width past {MAX_GROUP_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37
        38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57)
}

fn unpack_groups_of<const W: usize>(data: &[u8], count: usize, each: &mut impl FnMut(&[u64])) {
    // a group's values read 8 bytes from their first one, up to 8 bytes past the group: the last groups
    // read a copy with room for that
    let group_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let mut padded = [0u8; ALGORITHM_GROUP_SIZE * MAX_GROUP_WIDTH / 8 + 8];
    let mut values = [0u64; ALGORITHM_GROUP_SIZE];
    for start in (0..count).step_by(ALGORITHM_GROUP_SIZE) {
        let at = start / ALGORITHM_GROUP_SIZE * group_bytes;
        let group = match data.get(at..at + group_bytes + 8) {
            Some(group) => group,
            None => {
                let available = &data[at..at + group_bytes];
                padded[..group_bytes].copy_from_slice(available);
                &padded[..group_bytes + 8]
            }
        };
        unpack_32::<W>(group, &mut values);
        each(&values[..ALGORITHM_GROUP_SIZE.min(count - start)]);
    }
}

/// The 32 values of `W` bits at the start of `group`, which has 8 bytes past them.
#[inline(always)]
fn unpack_32<const W: usize>(group: &[u8], values: &mut [u64; ALGORITHM_GROUP_SIZE]) {
    // one check here, so that the constant offsets below need none
    assert!(group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + 8);
    let mask = if W == 0 { 0 } else { u64::MAX >> (64 - W) };
    for (i, value) in values.iter_mut().enumerate() {
        let bit = i * W;
        let word = u64::from_le_bytes(group[bit / 8..bit / 8 + 8].try_into().expect("8 bytes"));
        *value = (word >> (bit % 8)) & mask;
    }
}

/// The bits from `bit` on that `mask` keeps (at most 57 of them): one load of the 8 bytes there.
fn load_bits(data: &[u8], bit: usize, mask: u64) -> u64 {
    let at = bit / 8;
    let word = match data.get(at..at + 8) {
        Some(word) => u64::from_le_bytes(word.try_into().expect("8 bytes")),
        None => {
            let mut word = [0u8; 8];
            let available = data.len().saturating_sub(at).min(8);
            word[..available].copy_from_slice(&data[at..at + available]);
            u64::from_le_bytes(word)
        }
    };
    (word >> (bit % 8)) & mask
}

/// Where a decoder puts the bytes of its values, in order: a buffer that grows, or a vector's own memory.
pub trait ByteSink {
    fn push(&mut self, bytes: &[u8]);
}

impl ByteSink for Vec<u8> {
    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

/// A [`ByteSink`] of memory of a given size: what is pushed past its end is dropped, as a column's values past its
/// rows are.
pub struct SliceSink<'a> {
    target: &'a mut [u8],
    written: usize,
}

impl<'a> SliceSink<'a> {
    pub fn new(target: &'a mut [u8]) -> Self {
        Self { target, written: 0 }
    }
}

impl ByteSink for SliceSink<'_> {
    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        let fits = bytes.len().min(self.target.len() - self.written);
        self.target[self.written..self.written + fits].copy_from_slice(&bytes[..fits]);
        self.written += fits;
    }
}

/// [`unpack`] of values of at most 57 bits into values of at most 8 bytes, with the frame (and for
/// DELTA_FOR the running sum) added, written at their width 32 at a time.
#[allow(clippy::too_many_arguments, reason = "the parts of a FOR group")]
fn unpack_narrow(
    packed: &[u8],
    rows: usize,
    packed_width: usize,
    frame: u64,
    delta: bool,
    mut carry: u64,
    width: usize,
    out: &mut impl ByteSink,
) {
    macro_rules! write_all {
        ($ty:ty) => {{
            const SIZE: usize = std::mem::size_of::<$ty>();
            unpack_groups(packed, rows, packed_width, |values| {
                let mut group = [0 as $ty; ALGORITHM_GROUP_SIZE];
                let group = &mut group[..values.len()];
                if delta {
                    for (slot, &value) in group.iter_mut().zip(values) {
                        carry = value.wrapping_add(frame).wrapping_add(carry);
                        *slot = carry as $ty;
                    }
                } else {
                    for (slot, &value) in group.iter_mut().zip(values) {
                        *slot = value.wrapping_add(frame) as $ty;
                    }
                }
                if cfg!(target_endian = "little") {
                    // SAFETY: an integer has no padding, so its memory is `SIZE` initialized bytes, which on a
                    // little-endian machine are those of the file
                    let bytes = unsafe { std::slice::from_raw_parts(group.as_ptr().cast::<u8>(), group.len() * SIZE) };
                    out.push(bytes);
                } else {
                    for value in group.iter() {
                        out.push(&value.to_le_bytes());
                    }
                }
            });
        }};
    }
    match width {
        1 => write_all!(u8),
        2 => write_all!(u16),
        4 => write_all!(u32),
        _ => write_all!(u64),
    }
}

/// `BitpackingFetchRow` for many rows: the values of `rows` (ascending, from the segment's start) of a
/// bit-packed segment, read one by one where the mode allows (CONSTANT, CONSTANT_DELTA and FOR of up to
/// 57 bits); otherwise the segment is decoded once and the rows taken from it.
pub fn bitpacking_rows(segment: &[u8], count: usize, width: usize, rows: &[u32], out: &mut Vec<u8>) -> Result<()> {
    const HEADER_SIZE: usize = 8;
    const CONSTANT: u32 = 2;
    const CONSTANT_DELTA: u32 = 3;
    const FOR: u32 = 5;
    // a group whose values depend on those before them (DELTA_FOR, CONSTANT_DELTA's kin): that group decoded, once
    let mut decoded: Option<(usize, Vec<u8>)> = None;
    let mut take_decoded = |row: usize, out: &mut Vec<u8>| -> Result<()> {
        let group = row / METADATA_GROUP_SIZE;
        if decoded.as_ref().is_none_or(|(at, _)| *at != group) {
            let mut values = Vec::with_capacity(METADATA_GROUP_SIZE * width);
            scan_bitpacking_groups(segment, count, width, group..group + 1, &mut values)?;
            decoded = Some((group, values));
        }
        let (_, values) = decoded.as_ref().expect("just decoded");
        let at = (row % METADATA_GROUP_SIZE) * width;
        out.extend_from_slice(bytes(values, at, width, "a bitpacked value")?);
        Ok(())
    };
    let group_count = count.div_ceil(METADATA_GROUP_SIZE);
    let metadata_end = u64_at(segment, 0, "the header of a bitpacked segment")? as usize;
    let table_start = metadata_end
        .checked_sub(group_count * 4)
        .filter(|&start| start >= HEADER_SIZE)
        .ok_or_else(|| corrupted("Corrupted bitpacking segment: offset is outside the segment"))?;
    let bits = width * 8;
    let mask = if bits == 128 { u128::MAX } else { (1 << bits) - 1 };
    let number = |data: &[u8], at: usize| -> Result<u128> {
        let mut value = [0; 16];
        value[..width].copy_from_slice(bytes(data, at, width, "a value of a bitpacking group")?);
        Ok(u128::from_le_bytes(value))
    };
    // the FOR group of the last row: its index, frame, width, the mask of its values and its packed values
    let mut current: Option<(usize, u64, usize, u64, &[u8])> = None;
    out.reserve(rows.len() * width);
    for &row in rows {
        let row = row as usize;
        if row >= count {
            return Err(out_of_bounds("a bitpacked row"));
        }
        let index = row / METADATA_GROUP_SIZE;
        let local = row % METADATA_GROUP_SIZE;
        if let Some((group, frame, packed_width, packed_mask, packed)) = current
            && group == index
        {
            // a FOR group holds values of at most 8 bytes, which wrap as those of their width do
            let value = load_bits(packed, local * packed_width, packed_mask).wrapping_add(frame);
            push_le(out, value, width);
            continue;
        }
        let encoded = u32_at(
            segment,
            table_start + (group_count - 1 - index) * 4,
            "bitpacking metadata",
        )?;
        let (offset, mode) = ((encoded & 0xFFFFFF) as usize, encoded >> 24);
        let end = if index + 1 < group_count {
            (u32_at(
                segment,
                table_start + (group_count - 2 - index) * 4,
                "bitpacking metadata",
            )? & 0xFFFFFF) as usize
        } else {
            table_start
        };
        if offset < HEADER_SIZE || offset > end || end > table_start {
            return Err(corrupted(
                "Corrupted bitpacking segment: group offsets do not describe a range in the data region",
            ));
        }
        let data = &segment[offset..end];
        let value = match mode {
            CONSTANT => number(data, 0)?,
            CONSTANT_DELTA => {
                let (frame, delta) = (number(data, 0)?, number(data, width)?);
                delta.wrapping_mul(local as u128).wrapping_add(frame)
            }
            FOR if width <= 8 => {
                let frame = number(data, 0)?;
                let packed_width = number(data, width)? as usize;
                if packed_width > 57 {
                    take_decoded(row, out)?;
                    continue;
                }
                let packed = data
                    .get(width * 2..)
                    .ok_or_else(|| out_of_bounds("a bitpacking group"))?;
                let rows_here = METADATA_GROUP_SIZE.min(count - index * METADATA_GROUP_SIZE);
                bytes(packed, 0, packed_size(rows_here, packed_width), "a bitpacking group")?;
                let packed_mask = if packed_width == 0 {
                    0
                } else {
                    u64::MAX >> (64 - packed_width)
                };
                current = Some((index, frame as u64, packed_width, packed_mask, packed));
                u128::from(load_bits(packed, local * packed_width, packed_mask)).wrapping_add(frame)
            }
            _ => {
                take_decoded(row, out)?;
                continue;
            }
        };
        out.extend_from_slice(&(value & mask).to_le_bytes()[..width]);
    }
    Ok(())
}

/// Appends the low `width` bytes of `value`, little-endian: a store of the width's size for those of integers.
#[inline]
fn push_le(out: &mut Vec<u8>, value: u64, width: usize) {
    match width {
        1 => out.push(value as u8),
        2 => out.extend_from_slice(&(value as u16).to_le_bytes()),
        4 => out.extend_from_slice(&(value as u32).to_le_bytes()),
        8 => out.extend_from_slice(&value.to_le_bytes()),
        _ => out.extend_from_slice(&value.to_le_bytes()[..width]),
    }
}

/// `BitpackingScanPartial`. A segment is groups of 2048 values, each with its own mode, and a table
/// at the end of where they are, last group first.
pub fn scan_bitpacking(segment: &[u8], count: usize, width: usize, out: &mut impl ByteSink) -> Result<()> {
    scan_bitpacking_groups(segment, count, width, 0..count.div_ceil(METADATA_GROUP_SIZE), out)
}

/// [`scan_bitpacking`] of rows `rows` of the segment only (`BitpackingScanPartial` after `BitpackingSkip`): the groups
/// of [`METADATA_GROUP_SIZE`] rows they are in are decoded into `scratch`, and the rows copied to `out`.
pub fn scan_bitpacking_rows(
    segment: &[u8],
    count: usize,
    width: usize,
    rows: std::ops::Range<usize>,
    scratch: &mut Vec<u8>,
    decoded: &mut std::ops::Range<usize>,
    out: &mut [u8],
) -> Result<()> {
    const GROUP: usize = METADATA_GROUP_SIZE;
    if rows.end > count || out.len() < rows.len() * width {
        return Err(corrupt("rows past the rows of a bitpacked segment"));
    }
    let (mut row, mut written) = (rows.start, 0);
    while row < rows.end {
        let group = row / GROUP;
        let group_end = ((group + 1) * GROUP).min(count);
        let cached = decoded.start <= group && group < decoded.end;
        if !cached && row == group * GROUP && group_end <= rows.end {
            // groups all of whose rows are wanted are decoded where they go
            let mut last = group + 1;
            while last * GROUP < rows.end && ((last + 1) * GROUP).min(count) <= rows.end {
                last += 1;
            }
            let end = (last * GROUP).min(count);
            let target = &mut out[written..written + (end - row) * width];
            scan_bitpacking_groups(segment, count, width, group..last, &mut SliceSink::new(target))?;
            written += (end - row) * width;
            row = end;
            continue;
        }
        // a group of which only some rows are wanted: decoded once, as the rows after these go on in it
        if !cached {
            scratch.clear();
            scan_bitpacking_groups(segment, count, width, group..group + 1, scratch)?;
            *decoded = group..group + 1;
        }
        let to = group_end.min(rows.end);
        let skip = (row - group * GROUP) * width;
        let values = scratch
            .get(skip..skip + (to - row) * width)
            .ok_or_else(|| corrupted("Corrupted bitpacking segment: a group has fewer values than its rows"))?;
        out[written..written + values.len()].copy_from_slice(values);
        written += values.len();
        row = to;
    }
    Ok(())
}

/// The groups `groups` of a bitpacked segment of `count` rows.
fn scan_bitpacking_groups(
    segment: &[u8],
    count: usize,
    width: usize,
    groups: std::ops::Range<usize>,
    out: &mut impl ByteSink,
) -> Result<()> {
    const HEADER_SIZE: usize = 8;
    const CONSTANT: u32 = 2;
    const CONSTANT_DELTA: u32 = 3;
    const DELTA_FOR: u32 = 4;
    const FOR: u32 = 5;

    let group_count = count.div_ceil(METADATA_GROUP_SIZE);
    let metadata_end = u64_at(segment, 0, "the header of a bitpacked segment")? as usize;
    let table_start = metadata_end
        .checked_sub(group_count * 4)
        .filter(|&start| start >= HEADER_SIZE)
        .ok_or_else(|| corrupted("Corrupted bitpacking segment: offset is outside the segment"))?;
    bytes(
        segment,
        table_start,
        group_count * 4,
        "the metadata of a bitpacked segment",
    )?;
    let group = |index: usize| -> Result<(usize, u32)> {
        let encoded = u32_at(
            segment,
            table_start + (group_count - 1 - index) * 4,
            "bitpacking metadata",
        )?;
        Ok(((encoded & 0xFFFFFF) as usize, encoded >> 24))
    };

    let bits = width * 8;
    let mask = if bits == 128 { u128::MAX } else { (1 << bits) - 1 };
    let number = |data: &[u8], at: usize| -> Result<u128> {
        let mut value = [0; 16];
        value[..width].copy_from_slice(bytes(data, at, width, "a value of a bitpacking group")?);
        Ok(u128::from_le_bytes(value))
    };

    for index in groups {
        let (offset, mode) = group(index)?;
        let end = if index + 1 < group_count {
            group(index + 1)?.0
        } else {
            table_start
        };
        if offset < HEADER_SIZE || offset > end || end > table_start {
            return Err(corrupted(
                "Corrupted bitpacking segment: group offsets do not describe a range in the data region",
            ));
        }
        let data = &segment[offset..end];
        let rows = METADATA_GROUP_SIZE.min(count - index * METADATA_GROUP_SIZE);
        let mut push = |value: u128| out.push(&(value & mask).to_le_bytes()[..width]);
        match mode {
            CONSTANT => {
                let value = number(data, 0)?;
                for _ in 0..rows {
                    push(value);
                }
            }
            CONSTANT_DELTA => {
                let (frame, delta) = (number(data, 0)?, number(data, width)?);
                for row in 0..rows {
                    push(delta.wrapping_mul(row as u128).wrapping_add(frame));
                }
            }
            FOR | DELTA_FOR => {
                let frame = number(data, 0)?;
                let packed_width = number(data, width)? as usize;
                if packed_width > bits {
                    return Err(corrupted(
                        "Corrupted bitpacking segment: bit width exceeds the physical type width",
                    ));
                }
                let (mut carry, header) = if mode == DELTA_FOR {
                    (number(data, width * 2)?, width * 3)
                } else {
                    (0, width * 2)
                };
                let packed = data.get(header..).ok_or_else(|| out_of_bounds("a bitpacking group"))?;
                if packed_width <= 57 && width <= 8 {
                    // the common case: each value is in the 8 bytes at its first byte
                    bytes(packed, 0, packed_size(rows, packed_width), "a bitpacking group")?;
                    unpack_narrow(
                        packed,
                        rows,
                        packed_width,
                        frame as u64,
                        mode == DELTA_FOR,
                        carry as u64,
                        width,
                        out,
                    );
                    continue;
                }
                for value in unpack(packed, rows, packed_width, "a bitpacking group")? {
                    let value = value.wrapping_add(frame);
                    if mode == DELTA_FOR {
                        carry = value.wrapping_add(carry);
                        push(carry);
                    } else {
                        push(value);
                    }
                }
            }
            other => return Err(corrupt(format!("unknown bitpacking mode {other}"))),
        }
    }
    Ok(())
}

/// The strings a segment scan gives, in one buffer: their bytes one after another, and where each ends.
#[derive(Debug, Default)]
pub struct StringRows {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl StringRows {
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(rows * 8),
            ends: Vec::with_capacity(rows),
        }
    }

    pub fn push(&mut self, string: impl AsRef<[u8]>) {
        self.bytes.extend_from_slice(string.as_ref());
        self.ends.push(self.bytes.len());
    }

    /// A string that `write` puts at the end of the buffer.
    pub fn push_with(&mut self, write: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<()> {
        write(&mut self.bytes)?;
        self.ends.push(self.bytes.len());
        Ok(())
    }

    /// `count` empty strings (the rows of NULLs).
    pub fn push_empty(&mut self, count: usize) {
        let end = self.bytes.len();
        self.ends.extend(std::iter::repeat_n(end, count));
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn get(&self, row: usize) -> &[u8] {
        let start = if row == 0 { 0 } else { self.ends[row - 1] };
        &self.bytes[start..self.ends[row]]
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.len()).map(|row| self.get(row))
    }

    /// The bytes of the strings, and where each ends.
    pub fn into_parts(self) -> (Vec<u8>, Vec<usize>) {
        (self.bytes, self.ends)
    }
}

/// Reads the block of an overflow string.
pub type PinBlock<'a> = dyn Fn(u64) -> Result<std::sync::Arc<Vec<u8>>> + 'a;

/// `ReadOverflowString`: a length, and the string, over as many blocks as it takes. The last 8
/// bytes of such a block say which block is next.
fn read_overflow_string(pin: &PinBlock<'_>, block: i64, offset: i32) -> Result<Vec<u8>> {
    let (Ok(mut block_id), Ok(mut position)) = (u64::try_from(block), usize::try_from(offset)) else {
        return Err(out_of_bounds("an overflow string"));
    };
    let mut handle = pin(block_id)?;
    let space = handle.len() - 8;
    let length = u32_at(&handle[..space], position, "the length of an overflow string")? as usize;
    position += 4;
    let mut result = Vec::with_capacity(length.min(1 << 20));
    while result.len() < length {
        let take = (length - result.len()).min(space.saturating_sub(position));
        result.extend_from_slice(bytes(&handle[..space], position, take, "an overflow string")?);
        if result.len() < length {
            block_id = u64_at(&handle, space, "the next block of an overflow string")?;
            handle = pin(block_id)?;
            position = 0;
        }
    }
    Ok(result)
}

/// `ZSTD_VECTOR_SIZE`.
const ZSTD_VECTOR_ROWS: usize = 2048;

fn zstd_corrupt(message: &str) -> Error {
    corrupted(&format!("ZSTD Decompression failed: {message}"))
}

/// `ZSTDStorage::StringScan`: per vector of 2048 strings their lengths and one zstd frame of them, on the page
/// of the segment or a page of its own, and on from there through pages whose last 8 bytes say which is next.
/// `segment` is the segment to the end of its block, and `packed` says whether others share that block. `memory` is
/// what the buffer manager holds and may hold: the strings of a vector are allocated within it.
pub fn scan_zstd(
    segment: &[u8],
    count: usize,
    packed: bool,
    pin: &PinBlock<'_>,
    memory: (usize, usize),
    out: &mut StringRows,
) -> Result<()> {
    const INVALID_BLOCK: i64 = -1;
    let vectors = count.div_ceil(ZSTD_VECTOR_ROWS);
    let what = "the metadata of a ZSTD segment";
    // `GetVectorMetadataSize`: the arrays, each aligned to its own width
    let ids_at = 0;
    let offsets_at = (ids_at + 8 * vectors).next_multiple_of(4);
    let uncompressed_at = (offsets_at + 4 * vectors).next_multiple_of(8);
    let compressed_at = uncompressed_at + 8 * vectors;
    for vector in 0..vectors {
        let rows = (count - vector * ZSTD_VECTOR_ROWS).min(ZSTD_VECTOR_ROWS);
        let block_id = u64_at(segment, ids_at + 8 * vector, what)? as i64;
        let offset = u32_at(segment, offsets_at + 4 * vector, what)? as usize;
        let uncompressed = u64_at(segment, uncompressed_at + 8 * vector, what)? as usize;
        let compressed = u64_at(segment, compressed_at + 8 * vector, what)? as usize;
        let mut visited = std::collections::HashSet::new();
        let first_page;
        let page: &[u8] = if block_id == INVALID_BLOCK {
            // `ZSTDScanState::LoadVector`: the data on the segment's page comes after the vectors' directory
            // (`ReadLayout`'s `data_offset`), and its offset is from there
            let data_offset = compressed_at + 8 * vectors;
            if offset < data_offset || offset > segment.len() {
                return Err(corrupted("Corrupted ZSTD segment data: offset is outside the segment"));
            }
            segment
        } else {
            first_page = pin(block_id as u64)?;
            visited.insert(block_id as u64);
            &first_page
        };
        let mut position = offset.next_multiple_of(4);
        let lengths: Vec<usize> = (0..rows)
            .map(|row| u32_at(page, position + 4 * row, "the string lengths of a ZSTD vector").map(|l| l as usize))
            .collect::<Result<_>>()?;
        position += 4 * rows;
        // what the first page holds of the frame: all but the id of the next page, unless others share it
        let chained = block_id != INVALID_BLOCK || !packed;
        let room = if chained {
            page.len().saturating_sub(position).saturating_sub(8)
        } else {
            page.len().saturating_sub(position)
        };
        if chained && room == 0 && compressed > 0 {
            return Err(zstd_corrupt("the page is too small for the vector"));
        }
        let mut frame = bytes(page, position, compressed.min(room), "a ZSTD frame")?.to_vec();
        let mut next_at = position + compressed.min(room);
        let mut current: Option<std::sync::Arc<Vec<u8>>> = None;
        while frame.len() < compressed {
            if !chained {
                return Err(zstd_corrupt("the compressed data was exhausted"));
            }
            let holder = current.as_deref().map_or(page, |p| p.as_slice());
            let next = u64_at(holder, next_at, "the next page of a ZSTD vector")?;
            if !visited.insert(next) {
                return Err(zstd_corrupt("the pages of a vector form a cycle"));
            }
            let next_page = pin(next)?;
            let room = next_page.len().saturating_sub(8);
            let take = (compressed - frame.len()).min(room);
            frame.extend_from_slice(bytes(&next_page, 0, take, "a ZSTD frame")?);
            next_at = take;
            current = Some(next_page);
        }
        // `DecompressString`: as many bytes as the strings take, streamed from the frame
        let wanted = lengths
            .iter()
            .fold(0usize, |total, &length| total.saturating_add(length));
        let _ = uncompressed;
        // `StringVector::AllocateShrinkableBuffer`: the strings' arena, whose blocks double until they hold
        // them (`ArenaAllocator::AllocateNewBlock`), asks the buffer manager for them within `memory_limit` (the
        // blocks it holds can be evicted)
        let (used, limit) = memory;
        let block = wanted.checked_next_power_of_two().unwrap_or(usize::MAX);
        if block > limit {
            use pintail_common::string_util::bytes_to_human_readable as human;
            return Err(Error::new(
                ErrorKind::OutOfMemory,
                format!(
                    "failed to allocate data of size {} ({}/{} used)",
                    human(block as u64),
                    human(used as u64),
                    human(limit as u64)
                ),
            ));
        }
        let mut data = vec![0u8; wanted];
        let mut decoder =
            zstd::stream::read::Decoder::with_buffer(frame.as_slice()).map_err(|e| zstd_corrupt(&e.to_string()))?;
        let mut filled = 0;
        while filled < wanted {
            match std::io::Read::read(&mut decoder, &mut data[filled..]) {
                Ok(0) => {
                    return Err(corrupted(
                        "Corrupted ZSTD vector: frame ended before producing the requested bytes",
                    ));
                }
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(corrupted(
                        "Corrupted ZSTD vector: compressed data ended before decompression finished",
                    ));
                }
                Err(error) => return Err(zstd_corrupt(&error.to_string())),
            }
        }
        let mut at = 0;
        for length in lengths {
            out.push(&data[at..at + length]);
            at += length;
        }
    }
    Ok(())
}

/// `StringScan`: offsets, counted back from the end of the dictionary. A negative one is a marker
/// of a string that didn't fit, or NULL.
pub fn scan_string_uncompressed(segment: &[u8], count: usize, pin: &PinBlock<'_>, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 8;
    const BIG_STRING_MARKER_SIZE: usize = 12;
    let dictionary_end = u32_at(segment, 4, "the header of a string segment")? as usize;
    let offsets = bytes(
        segment,
        HEADER_SIZE,
        count.checked_mul(4).ok_or_else(|| out_of_bounds("a segment"))?,
        "string offsets",
    )?;
    let dictionary_start = HEADER_SIZE + count * 4;
    if dictionary_end < dictionary_start || dictionary_end > segment.len() {
        return Err(out_of_bounds("a string dictionary"));
    }
    let dictionary = &segment[dictionary_start..dictionary_end];
    let mut previous = 0u32;
    for offset in offsets.chunks_exact(4) {
        let offset = i32::from_le_bytes(offset.try_into().expect("4 bytes"));
        let current = offset.unsigned_abs();
        let length = current
            .checked_sub(previous)
            .ok_or_else(|| corrupt("string offsets decrease"))? as usize;
        previous = current;
        let start = dictionary
            .len()
            .checked_sub(current as usize)
            .ok_or_else(|| out_of_bounds("a string offset"))?;
        let entry = bytes(dictionary, start, length, "a string")?;
        if offset >= 0 || length == 0 {
            out.push(entry);
        } else if length == BIG_STRING_MARKER_SIZE {
            let block = i64::from_le_bytes(entry[..8].try_into().expect("8 bytes"));
            let at = i32::from_le_bytes(entry[8..].try_into().expect("4 bytes"));
            out.push(read_overflow_string(pin, block, at)?);
        } else {
            return Err(corrupt("an invalid marker of an overflow string"));
        }
    }
    Ok(())
}

/// `CompressedStringScanState`: per row a packed index of a table of offsets into a dictionary,
/// where index 0 is NULL.
pub fn scan_dictionary(segment: &[u8], count: usize, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 20;
    // `CompressionSegmentReader` of "dictionary segment"
    let range = || corrupted("Corrupted dictionary segment: requested range extends past the end of the segment");
    let read = |offset: usize| -> Result<usize> {
        segment
            .get(offset..offset + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
            .ok_or_else(|| corrupted("Corrupted dictionary segment: attempted to read past the end of the segment"))
    };
    let dict_size = read(0)?;
    let dict_end = read(4)?;
    let index_offset = read(8)?;
    let index_count = read(12)?;
    let width = read(16)?;
    // `CompressedStringScanState::ReadLayout`
    let dictionary_range = || {
        corrupted(
            "Failed to scan dictionary string - dictionary was out of range. Database file appears to be corrupted.",
        )
    };
    let selection_range = || {
        corrupted(
            "Failed to scan dictionary string - selection buffer was out of range. Database file appears to be \
             corrupted.",
        )
    };
    // index 0 is NULL, so even a segment of only NULLs has one offset
    if index_count == 0 {
        return Err(dictionary_range());
    }
    // selections refer to entries of the offset table, so its last index says how wide they are
    if width != (usize::BITS - (index_count - 1).leading_zeros()) as usize {
        return Err(corrupted(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        ));
    }
    if index_offset < HEADER_SIZE {
        return Err(selection_range());
    }
    let selection = segment.get(HEADER_SIZE..index_offset).ok_or_else(range)?;
    // exactly the whole groups of bits the rows need
    if selection.len() != packed_size(count, width) {
        return Err(selection_range());
    }
    let table = index_count
        .checked_mul(4)
        .and_then(|size| segment.get(index_offset..index_offset.checked_add(size)?))
        .ok_or_else(|| corrupted("Corrupted dictionary segment: array count extends past the end of the segment"))?;
    let table_end = index_offset + table.len();
    // the dictionary grows backwards from its end, and must not overlap the offset table
    if dict_size > dict_end || dict_end - dict_size < table_end {
        return Err(dictionary_range());
    }
    let dictionary = segment.get(dict_end - dict_size..dict_end).ok_or_else(range)?;
    let table: Vec<u32> = table
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
        .collect();
    // `ValidateIndexBuffer`: the offsets grow, and the last is within the dictionary
    if table.windows(2).any(|pair| pair[1] < pair[0]) || table[table.len() - 1] as usize > dictionary.len() {
        return Err(corrupted(
            "Failed to scan dictionary string - dictionary offset was out of range. Database file appears to be corrupted.",
        ));
    }
    for index in unpack(selection, count, width, "dictionary selections")? {
        let index = index as usize;
        if index == 0 {
            out.push_empty(1);
            continue;
        }
        let (&current, &previous) = table.get(index).zip(table.get(index - 1)).ok_or_else(|| {
            corrupted(
                "Failed to scan dictionary string - dictionary index was out of range. Database file appears to \
                     be corrupted.",
            )
        })?;
        let (from, length) = (dictionary.len() - current as usize, (current - previous) as usize);
        out.push(&dictionary[from..from + length]);
    }
    Ok(())
}

/// `duckdb_fsst_decoder_t`.
struct FsstDecoder {
    symbols: [[u8; 8]; 255],
    lengths: [u8; 255],
    /// `duckdb_fsst_import`'s result: the size of the table.
    size: usize,
}

/// `duckdb_fsst_import`: `None` if there is no table, which is how a segment of only empty strings
/// goes, as `FSST_VERSION` doesn't match then.
fn fsst_import(data: &[u8]) -> Result<Option<FsstDecoder>> {
    const FSST_VERSION: u64 = 20190218;
    let what = "an FSST symbol table";
    if data.len() < 17 {
        return Err(out_of_bounds(what));
    }
    if u64_at(data, 0, what)? >> 32 != FSST_VERSION {
        return Ok(None);
    }
    let zero_terminated = usize::from(data[8] & 1);
    let mut histogram: [u8; 8] = data[9..17].try_into().expect("8 bytes");
    let mut decoder = FsstDecoder {
        symbols: [*b"corrupt\0"; 255],
        lengths: [8; 255],
        size: 17,
    };
    decoder.symbols[0] = [0; 8];
    decoder.lengths[0] = 1;
    let mut code = zero_terminated;
    if zero_terminated == 1 {
        histogram[0] = histogram[0].wrapping_sub(1);
    }
    for l in 1..=8 {
        for _ in 0..histogram[l & 7] {
            if code >= 255 {
                return Err(out_of_bounds(what));
            }
            let length = (l & 7) + 1;
            let symbol = bytes(data, decoder.size, length, what)?;
            decoder.symbols[code] = [0; 8];
            decoder.symbols[code][..length].copy_from_slice(symbol);
            decoder.lengths[code] = length as u8;
            decoder.size += length;
            code += 1;
        }
    }
    Ok(Some(decoder))
}

impl FsstDecoder {
    /// `duckdb_fsst_decompress`.
    #[cfg(test)]
    fn decompress(&self, input: &[u8]) -> Result<Vec<u8>> {
        let mut result = Vec::with_capacity(input.len() * 2);
        self.decompress_into(input, &mut result)?;
        Ok(result)
    }

    /// [`Self::decompress`], onto the end of `result`.
    fn decompress_into(&self, input: &[u8], result: &mut Vec<u8>) -> Result<()> {
        const ESCAPE: u8 = 255;
        // every code gives at most 8 bytes: room for all of them, and whole symbols are written
        // (8 bytes at a time) with only their length kept
        result.reserve(input.len() * 8 + 8);
        let base = result.as_mut_ptr();
        let mut length = result.len();
        let mut bytes = input.iter();
        while let Some(&code) = bytes.next() {
            if code == ESCAPE {
                let &literal = bytes.next().ok_or_else(|| {
                    // SAFETY: the bytes up to `length` were written below, within the capacity.
                    unsafe { result.set_len(length) };
                    corrupted("Failed to decompress FSST string - escape code has no following byte")
                })?;
                // SAFETY: `length` + 1 is within the capacity reserved above (8 bytes per code).
                unsafe { base.add(length).write(literal) };
                length += 1;
            } else {
                let code = usize::from(code);
                // SAFETY: `length` + 8 is within the capacity reserved above (8 bytes per code, and
                // 8 more), and a symbol is 8 bytes, of which the first `lengths[code]` count.
                unsafe { std::ptr::copy_nonoverlapping(self.symbols[code].as_ptr(), base.add(length), 8) };
                length += usize::from(self.lengths[code]);
            }
        }
        // SAFETY: the bytes up to `length` were written above, within the capacity.
        unsafe { result.set_len(length) };
        Ok(())
    }
}

/// What `compressed` is, through a table that `export` wrote.
#[cfg(test)]
pub fn fsst_roundtrip(table: &[u8], compressed: &[u8]) -> Vec<u8> {
    let decoder = fsst_import(table).unwrap().unwrap();
    decoder.decompress(compressed).unwrap()
}

/// `DEFAULT_STRING_BLOCK_LIMIT`, the most `StringUncompressed::GetStringBlockLimit` gives.
const STRING_BLOCK_LIMIT: usize = 4096;

/// `ThrowInvalidFSSTSegment`.
fn invalid_fsst(message: &str) -> Error {
    Error::new(
        ErrorKind::DataCorruption,
        format!("Failed to read FSST string segment - {message}. Database file appears to be corrupted."),
    )
}

/// `FSSTStorage::StringScan`: packed lengths of strings compressed with a table of up to 255
/// symbols of up to 8 bytes. The strings are stored from the end of the segment down.
pub fn scan_fsst(segment: &[u8], count: usize, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 16;
    let what = "the header of an FSST segment";
    let dict_end = u32_at(segment, 4, what)? as usize;
    let width = u32_at(segment, 8, what)? as usize;
    let table_offset = u32_at(segment, 12, what)? as usize;
    if width > 32 {
        return Err(invalid_fsst("bitpacking width was invalid"));
    }
    if table_offset != HEADER_SIZE + packed_size(count, width) {
        return Err(invalid_fsst("bitpacking width did not match the stored layout"));
    }
    if dict_end < table_offset {
        return Err(invalid_fsst("dictionary was out of range"));
    }
    let packed = bytes(segment, HEADER_SIZE, packed_size(count, width), "FSST lengths")?;
    let lengths = unpack(packed, count, width, "FSST lengths")?;
    let table = bytes(segment, table_offset, dict_end - table_offset, "an FSST symbol table")?;
    let Some(decoder) = fsst_import(table)? else {
        if lengths.iter().any(|&length| length != 0) {
            return Err(corrupt("a nonempty FSST string has no symbol table"));
        }
        out.push_empty(count);
        return Ok(());
    };
    let dictionary = &table[decoder.size..];
    let mut offset = 0usize;
    for length in lengths {
        let length = length as usize;
        offset += length;
        let from = dictionary
            .len()
            .checked_sub(offset)
            .ok_or_else(|| out_of_bounds("an FSST string"))?;
        out.push_with(|bytes| {
            let start = bytes.len();
            decoder.decompress_into(&dictionary[from..from + length], bytes)?;
            // what's longer goes to overflow blocks, so no valid segment has one of these
            if bytes.len() - start > STRING_BLOCK_LIMIT {
                return Err(corrupted(
                    "Failed to decompress FSST string - decoded size exceeds the output buffer",
                ));
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// `get_segment_info`: `DictFSSTGetSegmentInfo` and `BitpackingGetSegmentInfo`.
pub fn segment_info(compression: u8, segment: &[u8], count: usize) -> Result<Option<String>> {
    match compression {
        COMPRESSION_DICT_FSST => {
            let mode = bytes(segment, 8, 1, "a DICT_FSST segment")?[0];
            let name = ["DICTIONARY", "DICT_FSST", "FSST_ONLY"]
                .get(usize::from(mode))
                .ok_or_else(|| corrupt(format!("unrecognized DICT_FSST compression mode {mode}")))?;
            Ok(Some(format!("{name}: {count}")))
        }
        COMPRESSION_BITPACKING => {
            let groups = count.div_ceil(METADATA_GROUP_SIZE);
            let what = "the metadata of a bitpacked segment";
            let end = u64_at(segment, 0, what)? as usize;
            let start = end.checked_sub(groups * 4).ok_or_else(|| out_of_bounds(what))?;
            let mut counts = [0usize; 6];
            for group in bytes(segment, start, groups * 4, what)?.chunks_exact(4) {
                if let Some(mode) = counts.get_mut(usize::from(group[3])) {
                    *mode += 1;
                }
            }
            let names = [(2, "CONSTANT"), (3, "CONSTANT_DELTA"), (4, "DELTA_FOR"), (5, "FOR")];
            let modes = names.iter().filter(|(mode, _)| counts[*mode] > 0);
            let info: Vec<String> = modes.map(|(mode, name)| format!("{name}: {}", counts[*mode])).collect();
            Ok(Some(info.join(", ")))
        }
        _ => Ok(None),
    }
}

/// `AlpConstants::ALP_VECTOR_SIZE`.
/// The fixed part of an ALPRD segment.
const ALPRD_HEADER: usize = 7;
const ALP_VECTOR_SIZE: usize = 1024;
/// `AlpConstants::MAX_BIT_WIDTH`: the encoded values are 64 bits wide.
const ALP_MAX_BIT_WIDTH: usize = 64;

/// The table at the end of an ALP or ALPRD segment: where each vector starts, last vector first.
/// Yields the bytes of each vector. `codec` names it in what's reported, as DuckDB does.
fn alp_vectors<'a>(
    segment: &'a [u8],
    count: usize,
    data_start: usize,
    codec: &'static str,
) -> Result<impl Iterator<Item = Result<(usize, &'a [u8])>> + 'a> {
    let metadata_end = alp_metadata_end(segment, data_start.min(ALPRD_HEADER), codec)?;
    let vector_count = count.div_ceil(ALP_VECTOR_SIZE);
    let metadata_start = metadata_end
        .checked_sub(vector_count * 4)
        .filter(|&start| start >= data_start)
        .ok_or_else(|| alp_corrupt(codec, "metadata offset table exceeds the segment"))?;
    let table = &segment[metadata_start..metadata_end];
    let offset = move |index: usize| {
        let at = (vector_count - 1 - index) * 4;
        u32::from_le_bytes(table[at..at + 4].try_into().expect("4 bytes")) as usize
    };
    Ok((0..vector_count).map(move |index| {
        let start = offset(index);
        let end = if index + 1 < vector_count {
            offset(index + 1)
        } else {
            metadata_start
        };
        if start < data_start || end < data_start {
            return Err(alp_corrupt(codec, "vector offset is outside the data region"));
        }
        if start > end || end > metadata_start {
            return Err(alp_corrupt(codec, "vector offsets do not describe a data range"));
        }
        let rows = ALP_VECTOR_SIZE.min(count - index * ALP_VECTOR_SIZE);
        Ok((rows, &segment[start..end]))
    }))
}

/// `CompressionSegmentReader::ThrowForwardReadOutOfBounds`.
fn read_past(context: &str) -> Error {
    corrupted(&format!(
        "Corrupted {context}: attempted to read past the end of the segment"
    ))
}

/// `Corrupted ALP segment: ...`, from the checks in alp.cpp and alprd.cpp.
fn alp_corrupt(codec: &str, message: &str) -> Error {
    corrupted(&format!("Corrupted {codec} segment: {message}"))
}

/// Where the metadata of a segment ends, which is the end of what's in it.
fn alp_metadata_end(segment: &[u8], header: usize, codec: &str) -> Result<usize> {
    const READ_PAST: &str = "attempted to read past the end of the segment";
    let end = segment
        .first_chunk::<4>()
        .ok_or_else(|| alp_corrupt(codec, READ_PAST))?;
    let end = u32::from_le_bytes(*end) as usize;
    if end < header {
        return Err(alp_corrupt(codec, "metadata ends before the segment header"));
    }
    if end > segment.len() {
        return Err(alp_corrupt(
            codec,
            "requested range extends past the end of the segment",
        ));
    }
    Ok(end)
}

/// Takes `size` bytes off the front of `data`, which `context` names as C++ does.
fn advance<'a>(data: &mut &'a [u8], size: usize, context: &str) -> Result<&'a [u8]> {
    let (head, tail) = data.split_at_checked(size).ok_or_else(|| read_past(context))?;
    *data = tail;
    Ok(head)
}

/// The exceptions at the end of a vector: their values and where they go.
fn alp_exceptions<'a>(
    vector: &mut &'a [u8],
    count: usize,
    width: usize,
    rows: usize,
    codec: &str,
) -> Result<(&'a [u8], Vec<usize>)> {
    if count > rows {
        return Err(alp_corrupt(
            codec,
            &format!("exception count {count} exceeds vector size {rows}"),
        ));
    }
    let context = format!("{codec} vector");
    let values = advance(vector, count * width, &context)?;
    let positions = advance(vector, count * 2, &context)?
        .chunks_exact(2)
        .map(|b| usize::from(u16::from_le_bytes(b.try_into().expect("2 bytes"))))
        .collect::<Vec<_>>();
    if let Some(position) = positions.iter().find(|&&position| position >= rows) {
        return Err(alp_corrupt(
            codec,
            &format!("exception position {position} is outside vector size {rows}"),
        ));
    }
    Ok((values, positions))
}

/// `AlpTypedConstants<double>::FRAC_ARR`.
pub const ALP_FRAC_F64: [f64; 21] = [
    1.0,
    0.1,
    0.01,
    0.001,
    0.0001,
    0.00001,
    0.000001,
    0.0000001,
    0.00000001,
    0.000000001,
    0.0000000001,
    0.00000000001,
    0.000000000001,
    0.0000000000001,
    0.00000000000001,
    0.000000000000001,
    0.0000000000000001,
    0.00000000000000001,
    0.000000000000000001,
    0.0000000000000000001,
    0.00000000000000000001,
];
/// `AlpTypedConstants<float>::FRAC_ARR`.
pub const ALP_FRAC_F32: [f32; 11] = [
    1.0,
    0.1,
    0.01,
    0.001,
    0.0001,
    0.00001,
    0.000001,
    0.0000001,
    0.00000001,
    0.000000001,
    0.0000000001,
];

/// `AlpScanState`: floats written as decimals. Each vector of 1024 has an exponent and a factor,
/// and packed integers with a frame of reference; what doesn't round trip is an exception.
pub fn scan_alp(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    const UNCOMPRESSED_MODE: u8 = 255;
    const CODEC: &str = "ALP";
    const VECTOR: &str = "ALP vector";
    let max_exponent = if width == 8 { 18 } else { 10 };
    for vector in alp_vectors(segment, count, 4, CODEC)? {
        let (rows, mut vector) = vector?;
        let exponent = advance(&mut vector, 1, VECTOR)?[0];
        if exponent == UNCOMPRESSED_MODE {
            out.extend_from_slice(advance(&mut vector, rows * width, VECTOR)?);
            continue;
        }
        if exponent > max_exponent {
            return Err(alp_corrupt(
                CODEC,
                &format!("exponent {exponent} exceeds the maximum {max_exponent}"),
            ));
        }
        let factor = advance(&mut vector, 1, VECTOR)?[0];
        let exceptions = u16::from_le_bytes(advance(&mut vector, 2, VECTOR)?.try_into().expect("2 bytes"));
        if usize::from(exceptions) > rows {
            return Err(alp_corrupt(
                CODEC,
                &format!("exception count {exceptions} exceeds vector size {rows}"),
            ));
        }
        if factor > exponent {
            return Err(alp_corrupt(
                CODEC,
                &format!("factor {factor} exceeds exponent {exponent}"),
            ));
        }
        let frame = u64::from_le_bytes(advance(&mut vector, 8, VECTOR)?.try_into().expect("8 bytes"));
        let bit_width = usize::from(advance(&mut vector, 1, VECTOR)?[0]);
        if bit_width > ALP_MAX_BIT_WIDTH {
            return Err(alp_corrupt(
                CODEC,
                &format!("bit width {bit_width} exceeds {ALP_MAX_BIT_WIDTH}"),
            ));
        }
        let packed = advance(&mut vector, packed_size(rows, bit_width), VECTOR)?;
        let (values, positions) = alp_exceptions(&mut vector, usize::from(exceptions), width, rows, CODEC)?;

        let start = out.len();
        let factor = 10i64.wrapping_pow(u32::from(factor));
        for encoded in unpack(packed, rows, bit_width, "an ALP vector")? {
            let encoded = (encoded as u64).wrapping_add(frame) as i64;
            // the order of the operations is part of the format, as they round
            if width == 8 {
                let value = encoded as f64 * factor as f64 * ALP_FRAC_F64[usize::from(exponent)];
                out.extend_from_slice(&value.to_le_bytes());
            } else {
                let value = encoded as f32 * factor as f32 * ALP_FRAC_F32[usize::from(exponent)];
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        for (value, position) in values.chunks_exact(width).zip(positions) {
            out[start + position * width..start + (position + 1) * width].copy_from_slice(value);
        }
    }
    Ok(())
}

/// `AlpRDScanState`: floats split in two, the left parts through a small dictionary.
pub fn scan_alprd(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    const UNCOMPRESSED_MODE: u16 = u16::MAX;
    const MAX_DICTIONARY_SIZE: usize = 8;
    const MAX_LEFT_WIDTH: usize = 3;
    const CODEC: &str = "ALPRD";
    const VECTOR: &str = "ALPRD vector";
    let what = "an ALPRD vector";
    alp_metadata_end(segment, ALPRD_HEADER, CODEC)?;
    let header = bytes(segment, 4, 3, "the header of an ALPRD segment")?;
    let (right_width, left_width, entries) = (usize::from(header[0]), usize::from(header[1]), usize::from(header[2]));
    let max_right_width = width * 8 - 1;
    if right_width > max_right_width {
        return Err(alp_corrupt(
            CODEC,
            &format!("right bit width {right_width} exceeds {max_right_width}"),
        ));
    }
    if left_width > MAX_LEFT_WIDTH {
        return Err(alp_corrupt(
            CODEC,
            &format!("left bit width {left_width} exceeds {MAX_LEFT_WIDTH}"),
        ));
    }
    if entries > MAX_DICTIONARY_SIZE {
        return Err(corrupted(
            "Corrupt database file: ALPRD dictionary size exceeds maximum",
        ));
    }
    let stored = bytes(segment, 7, entries * 2, "the dictionary of an ALPRD segment")?;
    // an index past the stored entries reads zero, which exceptions rely on
    let mut dictionary = [0u16; MAX_DICTIONARY_SIZE];
    for (entry, b) in dictionary.iter_mut().zip(stored.chunks_exact(2)) {
        *entry = u16::from_le_bytes(b.try_into().expect("2 bytes"));
    }
    for vector in alp_vectors(segment, count, 7 + entries * 2, CODEC)? {
        let (rows, mut vector) = vector?;
        let exceptions = u16::from_le_bytes(advance(&mut vector, 2, VECTOR)?.try_into().expect("2 bytes"));
        if exceptions == UNCOMPRESSED_MODE {
            out.extend_from_slice(advance(&mut vector, rows * width, VECTOR)?);
            continue;
        }
        if usize::from(exceptions) > rows {
            return Err(alp_corrupt(
                CODEC,
                &format!("exception count {exceptions} exceeds vector size {rows}"),
            ));
        }
        let left = advance(&mut vector, packed_size(rows, left_width), VECTOR)?;
        let left = unpack(left, rows, left_width, what)?;
        let right = advance(&mut vector, packed_size(rows, right_width), VECTOR)?;
        let right = unpack(right, rows, right_width, what)?;
        let (values, positions) = alp_exceptions(&mut vector, usize::from(exceptions), 2, rows, CODEC)?;

        let mut decoded: Vec<u64> = left
            .iter()
            .zip(&right)
            .map(|(&left, &right)| u64::from(dictionary[left as usize]) << right_width | right as u64)
            .collect();
        for (value, position) in values.chunks_exact(2).zip(positions) {
            let value = u64::from(u16::from_le_bytes(value.try_into().expect("2 bytes")));
            decoded[position] = value << right_width | right[position] as u64;
        }
        for value in decoded {
            out.extend_from_slice(&value.to_le_bytes()[..width]);
        }
    }
    Ok(())
}

/// `ROARING_CONTAINER_SIZE`, `COMPRESSED_SEGMENT_COUNT` and the rest of roaring.hpp.
const ROARING_CONTAINER_SIZE: usize = 2048;
const COMPRESSED_SEGMENT_COUNT: usize = 8;
const COMPRESSED_SEGMENT_SIZE: usize = 256;
const COMPRESSED_ARRAY_THRESHOLD: usize = 8;
const COMPRESSED_RUN_THRESHOLD: usize = 4;
const BITSET_CONTAINER_SENTINEL: usize = 249;

/// `ContainerSegmentScan`: positions kept as a byte, each 256 of them under a count of how many
/// are there.
struct ContainerSegments<'a> {
    counts: &'a [u8],
    index: usize,
    count: u8,
}

impl ContainerSegments<'_> {
    /// The base of the next position.
    fn next_base(&mut self) -> usize {
        while self.index < COMPRESSED_SEGMENT_COUNT && self.count >= self.counts[self.index] {
            self.count = 0;
            self.index += 1;
        }
        self.count = self.count.wrapping_add(1);
        self.index * COMPRESSED_SEGMENT_SIZE
    }
}

/// The positions of an array or run container, which are absolute or kept by 256 at a time.
fn compressed_positions(data: &[u8], stored: usize, compressed: bool, wide: usize) -> Result<Vec<usize>> {
    let what = "a Roaring container";
    if compressed {
        let counts = bytes(data, 0, COMPRESSED_SEGMENT_COUNT, what)?;
        let low = bytes(data, COMPRESSED_SEGMENT_COUNT, stored, what)?;
        let mut segments = ContainerSegments {
            counts,
            index: 0,
            count: 0,
        };
        Ok(low.iter().map(|&low| segments.next_base() + usize::from(low)).collect())
    } else {
        Ok(bytes(data, 0, stored * wide, what)?
            .chunks_exact(2)
            .map(|b| usize::from(u16::from_le_bytes(b.try_into().expect("2 bytes"))))
            .collect())
    }
}

/// Aligns `position`, an offset from the start of the data, to `to` bytes.
fn align(position: usize, to: usize) -> usize {
    position.div_ceil(to) * to
}

/// `RoaringScanState`: containers of 2048 bits, each a list of NULL runs, of positions that are
/// (or aren't) NULL, or a bitset, whichever is the smallest. A set bit is a value.
pub fn scan_roaring(segment: &[u8], count: usize, out: &mut Vec<bool>) -> Result<()> {
    const IS_RUN: u8 = 2;
    const IS_INVERTED: u8 = 1;
    const METADATA: &str = "Roaring metadata";
    const DATA: &str = "Roaring container data";
    let invalid_run = || corrupted("Corrupted Roaring segment: invalid run bounds or ordering");
    let what = "a Roaring segment";
    let metadata_offset = u64_at(segment, 0, what)? as usize;
    let body = segment.get(8..).ok_or_else(|| out_of_bounds(what))?;
    let mut metadata = body
        .get(metadata_offset..)
        .ok_or_else(|| corrupted("Corrupted Roaring segment body: offset is outside the segment"))?;
    // `RoaringScanState::ReadLayout`: the containers' data is what comes before the metadata
    let body = &body[..metadata_offset];
    // each container's data has to fit in it (`data.Skip` of the constructor)
    let fits = |position: usize, size: usize| {
        if position.checked_add(size).is_none_or(|end| end > body.len()) {
            return Err(read_past(DATA));
        }
        Ok(())
    };

    let containers = count.div_ceil(ROARING_CONTAINER_SIZE);
    let types = advance(&mut metadata, packed_size(containers, 2), METADATA)?;
    let types = unpack(types, containers, 2, what)?;
    let runs = types.iter().filter(|&&t| t as u8 & IS_RUN != 0).count();
    let run_counts = advance(&mut metadata, packed_size(runs, 7), METADATA)?;
    let mut run_counts = unpack(run_counts, runs, 7, what)?.into_iter();
    let mut cardinalities = advance(&mut metadata, containers - runs, METADATA)?.iter();

    let mut position = 0;
    for (index, &container_type) in types.iter().enumerate() {
        let container_type = container_type as u8;
        let size = ROARING_CONTAINER_SIZE.min(count - index * ROARING_CONTAINER_SIZE);
        let start = out.len();
        if container_type & IS_RUN != 0 {
            let number = run_counts.next().expect("one count per run container") as usize;
            let compressed = number >= COMPRESSED_RUN_THRESHOLD;
            if !compressed {
                position = align(position, 4);
            }
            let size_in_bytes = if compressed {
                COMPRESSED_SEGMENT_COUNT + number * 2
            } else {
                number * 4
            };
            fits(position, size_in_bytes)?;
            let values = compressed_positions(&body[position..], number * 2, compressed, 2)?;
            position += size_in_bytes;
            out.resize(start + size, true);
            let mut previous_end = 0;
            for pair in values.chunks_exact(2) {
                // compressed runs store their end, the others their length less one
                let end = if compressed { pair[1] } else { pair[0] + 1 + pair[1] };
                if pair[0] < previous_end || end <= pair[0] {
                    return Err(invalid_run());
                }
                previous_end = end;
                // finalizing can make the last run end one past the container
                let end = end.min(size);
                if pair[0] >= size {
                    return Err(invalid_run());
                }
                out[start + pair[0]..start + end].fill(false);
            }
            continue;
        }
        let cardinality = usize::from(*cardinalities.next().expect("one count per other container"));
        if cardinality == BITSET_CONTAINER_SENTINEL {
            position = align(position, 8);
            let stored = size.div_ceil(64) * 8;
            fits(position, stored)?;
            scan_validity(&body[position..], size, out)?;
            position += stored;
            continue;
        }
        let compressed = cardinality >= COMPRESSED_ARRAY_THRESHOLD;
        if !compressed {
            position = align(position, 2);
        }
        let size_in_bytes = if compressed {
            COMPRESSED_SEGMENT_COUNT + cardinality
        } else {
            cardinality * 2
        };
        fits(position, size_in_bytes)?;
        let values = compressed_positions(&body[position..], cardinality, compressed, 2)?;
        position += size_in_bytes;
        // inverted arrays list the NULLs, and the others the values
        let listed_valid = container_type & IS_INVERTED == 0;
        out.resize(start + size, !listed_valid);
        for &value in &values {
            *out.get_mut(start + value)
                .filter(|_| value < size)
                .ok_or_else(|| corrupted("Corrupted Roaring segment: invalid array position or ordering"))? =
                listed_valid;
        }
    }
    Ok(())
}

/// `dict_fsst::CompressedStringScanState`: a dictionary, whose strings can be compressed with FSST
/// as a whole, and per row an index of it. Index 0 is NULL, and the rows that have it go to `nulls`:
/// such a segment takes care of NULLs by itself, and its validity is an empty segment that says
/// nothing.
pub fn scan_dict_fsst(segment: &[u8], count: usize, out: &mut StringRows, nulls: &mut Vec<usize>) -> Result<()> {
    let (strings, indices) = decode_dict_fsst(segment, count)?;
    for index in indices {
        if index == 0 {
            nulls.push(out.len());
        }
        out.push(strings.get(index as usize));
    }
    Ok(())
}

/// The header, symbol table, lengths and indices of a DICT_FSST segment, checked as C++ checks them.
fn parse_dict_fsst(segment: &[u8], count: usize) -> Result<DictFsst<'_>> {
    parse_dict_fsst_as(segment, count, true)
}

/// [`parse_dict_fsst`], with the indices of the rows unpacked only if `unpack_indices`.
fn parse_dict_fsst_as(segment: &[u8], count: usize, unpack_indices: bool) -> Result<DictFsst<'_>> {
    const HEADER_SIZE: usize = 16;
    const DICTIONARY: u8 = 0;
    const DICT_FSST: u8 = 1;
    const FSST_ONLY: u8 = 2;
    let what = "a DICT_FSST segment";
    let dict_size = u32_at(segment, 0, what)? as usize;
    let dict_count = u32_at(segment, 4, what)? as usize;
    let header = bytes(segment, 8, 3, what)?;
    let (mode, lengths_width, indices_width) = (header[0], usize::from(header[1]), usize::from(header[2]));
    let table_size = u32_at(segment, 12, what)? as usize;
    if mode > FSST_ONLY {
        return Err(corrupt(format!("unrecognized DICT_FSST compression mode {mode}")));
    }
    if dict_count == 0 || (mode == FSST_ONLY && count > dict_count - 1) {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: dictionary index is out of range",
        ));
    }
    let invalid_width = || {
        corrupted(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        )
    };
    if indices_width > 32 || lengths_width > 32 || (lengths_width == 0 && mode != DICTIONARY) {
        return Err(invalid_width());
    }
    if lengths_width == 0 && dict_count > 2 {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: zero-width lengths allow at most two dictionary entries",
        ));
    }
    let mut position = HEADER_SIZE;
    let dictionary_at = position;
    let dictionary = bytes(segment, position, dict_size, what)?;
    position = align(position + dict_size, 8);
    let table = bytes(segment, position, table_size, what)?;
    position = align(position + table_size, 8);
    let packed = bytes(segment, position, packed_size(dict_count, lengths_width), what)?;
    let lengths = unpack_u32(packed, dict_count, lengths_width, what)?;
    position = align(position + packed.len(), 8);
    let packed = bytes(segment, position, packed_size(count, indices_width), what)?;
    let packed_indices = (mode != FSST_ONLY).then(|| (position..position + packed.len(), indices_width));
    let indices = (mode != FSST_ONLY && unpack_indices)
        .then(|| unpack_u32(packed, count, indices_width, what))
        .transpose()?;

    if lengths[0] != 0 {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: string lengths exceed the dictionary size",
        ));
    }
    let decoder = if mode == DICT_FSST || mode == FSST_ONLY {
        Some(fsst_import(table)?.ok_or_else(|| corrupted("Failed to scan DICT_FSST string segment: invalid FSST symbol table. Database file appears to be corrupted."))?)
    } else {
        None
    };
    // where each entry ends; one past the dictionary fails when it is read, as it does in C++
    let mut ends = Vec::with_capacity(lengths.len());
    let mut offset = 0usize;
    for &length in &lengths {
        offset = offset.saturating_add(length as usize);
        ends.push(offset);
    }
    Ok(DictFsst {
        dictionary,
        ends,
        decoder,
        indices,
        dictionary_at,
        packed_indices,
    })
}

/// A DICT_FSST segment, read as far as its entries: where each ends in the dictionary, and per row its entry
/// (`None` of `FSST_ONLY`, where row `i` has entry `i + 1`).
struct DictFsst<'a> {
    dictionary: &'a [u8],
    ends: Vec<usize>,
    decoder: Option<FsstDecoder>,
    indices: Option<Vec<u32>>,
    /// where in the segment the dictionary starts, and the packed indices with their width (none for FSST_ONLY)
    dictionary_at: usize,
    packed_indices: Option<(std::ops::Range<usize>, usize)>,
}

impl DictFsst<'_> {
    fn entry(&self, index: usize, out: &mut StringRows) -> Result<()> {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        let entry = self
            .dictionary
            .get(start..self.ends[index])
            .ok_or_else(|| corrupted("Corrupted DICT_FSST segment: string lengths exceed the dictionary size"))?;
        match &self.decoder {
            Some(decoder) => out.push_with(|out| decoder.decompress_into(entry, out)),
            None => {
                out.push(entry);
                Ok(())
            }
        }
    }

    /// The entry of row `row`, which must be one of the dictionary.
    fn index_of(&self, row: usize) -> Result<u32> {
        let index = match &self.indices {
            Some(indices) => indices[row],
            None => row as u32 + 1,
        };
        if index as usize >= self.ends.len() {
            return Err(corrupted(
                "Corrupted DICT_FSST segment: dictionary index is out of range",
            ));
        }
        Ok(index)
    }
}

/// `DictFSSTCompressionState` read back: the entries of the dictionary, and per row its entry (0 the empty string
/// a NULL has).
pub fn decode_dict_fsst(segment: &[u8], count: usize) -> Result<(StringRows, Vec<u32>)> {
    let parsed = parse_dict_fsst(segment, count)?;
    let mut strings = StringRows::with_capacity(parsed.ends.len().min(1 << 16));
    for index in 0..parsed.ends.len() {
        parsed.entry(index, &mut strings)?;
    }
    let indices = match parsed.indices {
        Some(indices) => indices,
        None => return Ok((strings, (1..=count as u32).collect())),
    };
    if indices.iter().any(|&index| index as usize >= strings.len()) {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: dictionary index is out of range",
        ));
    }
    Ok((strings, indices))
}

/// [`decode_dict_fsst`] with the entries but entry 0 (the empty string a NULL has) onto `entries`: per row where in
/// `entries` its entry went, or 0 for a NULL (whose entry 0 of `entries` must stand for).
pub fn decode_dict_fsst_onto(segment: &[u8], count: usize, entries: &mut StringRows) -> Result<Vec<u32>> {
    let parsed = parse_dict_fsst(segment, count)?;
    let dict_count = parsed.ends.len();
    let base = entries.len() as u32;
    for index in 1..dict_count {
        parsed.entry(index, entries)?;
    }
    let shift = |index: u32| if index == 0 { 0 } else { base + index - 1 };
    match parsed.indices {
        Some(mut indices) => {
            if indices.iter().any(|&index| index as usize >= dict_count) {
                return Err(corrupted(
                    "Corrupted DICT_FSST segment: dictionary index is out of range",
                ));
            }
            for index in &mut indices {
                *index = shift(*index);
            }
            Ok(indices)
        }
        None => Ok((1..=count as u32).map(shift).collect()),
    }
}

/// The strings of rows `rows` (ascending) of a DICT_FSST segment of `count` rows, onto a dictionary: each entry the
/// rows use goes into `entries` once, the first time a row has it, and each row's place in `entries` goes into
/// `selection`. Entry 0 of the segment, which a NULL has, is `entries`' 0. A column of few strings so decodes each
/// of them once, rather than once for each row.
pub fn decode_dict_fsst_rows_onto(
    segment: &[u8],
    count: usize,
    rows: &[u32],
    entries: &mut StringRows,
    selection: &mut Vec<u32>,
) -> Result<()> {
    let parsed = parse_dict_fsst(segment, count)?;
    // by entry of the segment, where it is in `entries`; `u32::MAX` for one not decoded yet
    let mut position = vec![u32::MAX; parsed.ends.len()];
    position[0] = 0;
    selection.reserve(rows.len());
    for &row in rows {
        if row as usize >= count {
            return Err(corrupt("a row past the rows of a column"));
        }
        let index = parsed.index_of(row as usize)? as usize;
        if position[index] == u32::MAX {
            position[index] = entries.len() as u32;
            parsed.entry(index, entries)?;
        }
        selection.push(position[index]);
    }
    Ok(())
}

/// A DICT_FSST segment read a vector at a time (`DictFSSTCompressionStorage::StringScanPartial`): its block stays
/// pinned, its dictionary lengths and symbol table are read once, and for each range of rows only their indices are
/// unpacked and only the entries they use are decoded.
pub struct DictFsstSegment {
    block: std::sync::Arc<Vec<u8>>,
    /// the rows of the segment
    count: usize,
    dictionary: std::ops::Range<usize>,
    ends: Vec<usize>,
    decoder: Option<FsstDecoder>,
    packed_indices: Option<(std::ops::Range<usize>, usize)>,
    /// by entry, where it went in the entries of the current range, valid where `stamp` is `epoch`
    position: Vec<u32>,
    stamp: Vec<u32>,
    epoch: u32,
    indices: Vec<u32>,
}

impl std::fmt::Debug for DictFsstSegment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DictFsstSegment")
            .field("count", &self.count)
            .field("entries", &self.ends.len())
            .finish()
    }
}

impl DictFsstSegment {
    pub fn open(block: std::sync::Arc<Vec<u8>>, offset: usize, count: usize) -> Result<Self> {
        let segment = block
            .get(offset..)
            .ok_or_else(|| corrupted("Corrupted fixed-size segment: block offset exceeds the block size"))?;
        let parsed = parse_dict_fsst_as(segment, count, false)?;
        let dictionary = offset + parsed.dictionary_at..offset + parsed.dictionary_at + parsed.dictionary.len();
        let packed_indices = parsed
            .packed_indices
            .map(|(range, width)| (offset + range.start..offset + range.end, width));
        let entries = parsed.ends.len();
        Ok(Self {
            dictionary,
            ends: parsed.ends,
            decoder: parsed.decoder,
            packed_indices,
            block,
            count,
            position: vec![0; entries],
            stamp: vec![0; entries],
            epoch: 0,
            indices: Vec::new(),
        })
    }

    /// The rows of the segment.
    pub fn count(&self) -> usize {
        self.count
    }

    /// The strings of rows `rows` onto a dictionary, as [`decode_dict_fsst_rows_onto`]: each entry the rows use goes
    /// into `entries` once, and each row's place in `entries` into `selection`; entry 0 (a NULL's) is `entries`' 0.
    ///
    /// With `keep`, only those rows (ascending offsets in `rows`) go onto `selection`, and only their entries are
    /// decoded.
    pub fn rows_onto(
        &mut self,
        rows: std::ops::Range<usize>,
        keep: Option<&[u32]>,
        entries: &mut StringRows,
        selection: &mut Vec<u32>,
    ) -> Result<()> {
        if let (Some(keep), Some((packed, width))) = (keep, &self.packed_indices)
            && keep.len() * SPARSE_KEEP_RATIO < rows.len()
        {
            // few rows of many: each one's index read where it is, rather than unpacking them all
            let (packed, width) = (packed.clone(), *width);
            if rows.end > self.count {
                return Err(corrupt("a row past the rows of a column"));
            }
            let data = &self.block[packed];
            bytes(data, 0, packed_size(rows.end, width), "a DICT_FSST segment")?;
            let mask = if width == 0 { 0 } else { u64::MAX >> (64 - width) };
            let mut indices = std::mem::take(&mut self.indices);
            indices.clear();
            for &i in keep {
                if i as usize >= rows.len() {
                    self.indices = indices;
                    return Err(corrupt("a row past the rows of a column"));
                }
                indices.push(load_bits(data, (rows.start + i as usize) * width, mask) as u32);
            }
            if indices.iter().any(|&index| index as usize >= self.ends.len()) {
                self.indices = indices;
                return Err(corrupted(
                    "Corrupted DICT_FSST segment: dictionary index is out of range",
                ));
            }
            self.next_epoch();
            selection.reserve(indices.len());
            let result = indices.iter().try_for_each(|&index| {
                let position = self.position_of(index as usize, entries)?;
                selection.push(position);
                Ok(())
            });
            self.indices = indices;
            return result;
        }
        self.unpack_indices(rows.clone())?;
        self.next_epoch();
        let indices = std::mem::take(&mut self.indices);
        let result = match keep {
            Some(keep) => {
                selection.reserve(keep.len());
                keep.iter().try_for_each(|&i| {
                    let index = *indices
                        .get(i as usize)
                        .ok_or_else(|| corrupt("a row past the rows of a column"))?;
                    let position = self.position_of(index as usize, entries)?;
                    selection.push(position);
                    Ok(())
                })
            }
            None => {
                selection.reserve(indices.len());
                indices.iter().try_for_each(|&index| {
                    let position = self.position_of(index as usize, entries)?;
                    selection.push(position);
                    Ok(())
                })
            }
        };
        self.indices = indices;
        result
    }

    /// A new range: the entries decoded for the last one are not in `entries` any more.
    fn next_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.stamp.fill(0);
            self.epoch = 1;
        }
    }

    /// Where entry `index` is in `entries`, decoded there the first time in this range.
    fn position_of(&mut self, index: usize, entries: &mut StringRows) -> Result<u32> {
        if index == 0 {
            return Ok(0);
        }
        if self.stamp[index] != self.epoch {
            self.stamp[index] = self.epoch;
            self.position[index] = entries.len() as u32;
            self.entry(index, entries)?;
        }
        Ok(self.position[index])
    }

    /// The entries of the dictionary of rows `rows` (`BitpackingPrimitives::UnPackBuffer` of the selection buffer).
    pub fn indices(&mut self, rows: std::ops::Range<usize>) -> Result<&[u32]> {
        self.unpack_indices(rows)?;
        Ok(&self.indices)
    }

    fn unpack_indices(&mut self, rows: std::ops::Range<usize>) -> Result<()> {
        if rows.end > self.count {
            return Err(corrupt("a row past the rows of a column"));
        }
        self.indices.clear();
        match &self.packed_indices {
            Some((packed, width)) => {
                let first_group = rows.start / ALGORITHM_GROUP_SIZE;
                let skip = rows.start - first_group * ALGORITHM_GROUP_SIZE;
                let data = &self.block[packed.start + first_group * (ALGORITHM_GROUP_SIZE * width / 8)..packed.end];
                let unpacked = unpack_u32(data, skip + rows.len(), *width, "a DICT_FSST segment")?;
                self.indices.extend_from_slice(&unpacked[skip..]);
            }
            None => self.indices.extend((rows.start as u32 + 1)..(rows.end as u32 + 1)),
        }
        if self.indices.iter().any(|&index| index as usize >= self.ends.len()) {
            return Err(corrupted(
                "Corrupted DICT_FSST segment: dictionary index is out of range",
            ));
        }
        Ok(())
    }

    /// Every entry of the dictionary, the NULL's (0) first (`DictFSSTCompressionStorage::StringInitScan` decoding the
    /// dictionary): what the rows of a range point into when most of them are read.
    pub fn all_entries(&self) -> Result<StringRows> {
        let mut entries = StringRows::with_capacity(self.ends.len());
        entries.push_empty(1);
        for index in 1..self.ends.len() {
            self.entry(index, &mut entries)?;
        }
        Ok(entries)
    }

    fn entry(&self, index: usize, out: &mut StringRows) -> Result<()> {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        let dictionary = &self.block[self.dictionary.clone()];
        let entry = dictionary
            .get(start..self.ends[index])
            .ok_or_else(|| corrupted("Corrupted DICT_FSST segment: string lengths exceed the dictionary size"))?;
        match &self.decoder {
            Some(decoder) => out.push_with(|out| decoder.decompress_into(entry, out)),
            None => {
                out.push(entry);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_unpack_as_bits_read_one_by_one() {
        // bytes that aren't a pattern of any width, and counts that end inside a group and on one
        let data: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        for width in 0..=MAX_GROUP_WIDTH {
            for count in [0, 1, 31, 32, 33, 100] {
                let packed = &data[..packed_size(count, width)];
                let mut unpacked = Vec::new();
                unpack_groups(packed, count, width, |group| unpacked.extend_from_slice(group));
                let expected: Vec<u64> = (0..count).map(|i| read_bits(packed, i * width, width) as u64).collect();
                assert_eq!(unpacked, expected, "{count} values of {width} bits");
            }
        }
    }

    fn fsst_segment(dict_end: u32, width: u32, table_offset: u32) -> Vec<u8> {
        let mut segment = vec![0; 256];
        for (i, value) in [0, dict_end, width, table_offset].iter().enumerate() {
            segment[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        segment
    }

    #[test]
    fn fsst_layouts_must_add_up_exactly() {
        let error = |segment: &[u8]| {
            scan_fsst(segment, 32, &mut StringRows::default())
                .unwrap_err()
                .to_string()
        };
        // 32 lengths of 8 bits end at 48: a table anywhere else means the width is wrong
        for table_offset in [47, 49, 60] {
            assert_eq!(
                error(&fsst_segment(200, 8, table_offset)),
                "Data Corruption Error: Failed to read FSST string segment - bitpacking width did not match the \
                 stored layout. Database file appears to be corrupted."
            );
        }
        assert!(error(&fsst_segment(200, 33, 48)).contains("bitpacking width was invalid"));
        assert!(error(&fsst_segment(47, 8, 48)).contains("dictionary was out of range"));
    }

    fn dictionary_segment(dict_size: u32, dict_end: u32, index_offset: u32, index_count: u32, width: u32) -> Vec<u8> {
        let mut segment = vec![0; 256];
        for (i, value) in [dict_size, dict_end, index_offset, index_count, width]
            .iter()
            .enumerate()
        {
            segment[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        segment
    }

    #[test]
    fn dictionary_layouts_must_add_up_exactly() {
        let scan = |segment: Vec<u8>| scan_dictionary(&segment, 32, &mut StringRows::default());
        // two entries take one bit, and 32 selections of one bit take 4 bytes
        assert!(scan(dictionary_segment(0, 100, 24, 2, 1)).is_ok());
        assert!(scan(dictionary_segment(0, 100, 24, 2, 2)).is_err(), "too wide");
        assert!(
            scan(dictionary_segment(0, 100, 28, 2, 1)).is_err(),
            "selections too long"
        );
        assert!(
            scan(dictionary_segment(0, 28, 24, 2, 1)).is_err(),
            "table past the dictionary"
        );
        assert!(
            scan(dictionary_segment(90, 100, 24, 2, 1)).is_err(),
            "dictionary over the table"
        );
    }

    #[test]
    fn a_stream_of_bits_crosses_bytes() {
        assert_eq!(read_bits(&[0b1010_0000, 0b0000_0101], 5, 6), 0b101101);
        assert_eq!(read_bits(&[0xFF; 17], 3, 128), u128::MAX);
    }

    #[test]
    fn fsst_decodes_symbols_and_escapes() {
        let mut table = vec![0; 17];
        table[..8].copy_from_slice(&(20190218u64 << 32).to_le_bytes());
        // lengths 1, 2 and 1 again: the histogram has lengths 2..8 first and 1 last
        table[9] = 1;
        table[10] = 1;
        table.extend_from_slice(b"abc");
        let decoder = fsst_import(&table).unwrap().unwrap();
        assert_eq!(decoder.size, 20);
        assert_eq!(decoder.decompress(&[0, 1, 255, b'z']).unwrap(), b"abcz");
        assert!(decoder.decompress(&[255]).is_err());
    }

    #[test]
    fn rle_runs_must_cover_the_rows_exactly() {
        let mut segment = 12u64.to_le_bytes().to_vec();
        segment.extend_from_slice(&5i32.to_le_bytes());
        segment.extend_from_slice(&3u16.to_le_bytes());
        let mut out = Vec::new();
        scan_rle(&segment, 3, 4, &mut out).unwrap();
        assert_eq!(out, [5, 0, 0, 0].repeat(3));
        assert!(
            scan_rle(&segment, 2, 4, &mut Vec::new()).is_err(),
            "a run past the rows"
        );
        assert!(scan_rle(&segment, 4, 4, &mut Vec::new()).is_err(), "rows past the runs");
    }
}
