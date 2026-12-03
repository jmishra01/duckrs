// Ported from `ColumnData::Scan` and `ColumnScanState` of duckdb/src/storage/table/column_data.cpp, and the
// `ScanPartial` / `Skip` functions of the compressions it reads (duckdb/src/storage/compression/) @ rust-port-baseline
//
//! A column of a row group read a vector at a time. The reader keeps where it is: the segment it is in, that
//! segment's pinned block and what was read of it once (a DICT_FSST dictionary's lengths and symbol table), and
//! decodes only the rows of each vector. So a scan holds a vector of each column, not the row group.
//!
//! Bit-packed, uncompressed and constant numbers, and DICT_FSST strings, are read this way, which is what files of
//! the default compression have. Other columns (other compressions, nested types, VARIANT, spatial GEOMETRY) are
//! decoded whole the first time, as before, and handed out a vector at a time.

use super::buffer_manager::BufferManager;
use super::compression::{
    COMPRESSION_BITPACKING, COMPRESSION_CONSTANT, COMPRESSION_UNCOMPRESSED, DictFsstSegment, StringRows,
    bitpacking_rows, scan_bitpacking_rows,
};
use super::table_data::{
    PersistentColumn, check_rows, dictionary_column, fixed_width, numbers_as_in_file, scan_table_column,
    scan_validity_column, segment,
};
use crate::catalog::{ColumnVectors, GroupVectors};
use pintail_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintail_common::vector::{DataChunk, SelectionVector, Vector, VectorCache};
use pintail_common::{Result, STANDARD_VECTOR_SIZE};
use std::ops::Range;
use std::sync::Arc;

use super::block_manager::{corrupt, corrupted};

/// `ColumnScanState` of a persistent column of a row group.
pub(super) struct ColumnReader {
    buffer: Arc<BufferManager>,
    column: Arc<PersistentColumn>,
    ty: LogicalType,
    rows: usize,
    /// the next row of the group to read
    next: usize,
    /// per row whether it has a value; `None` when the statistics say no row is NULL
    validity: Option<Vec<bool>>,
    data: Data,
    /// the buffer of the numbers it read last, for the next ones once the scan is done with them
    cache: VectorCache,
}

enum Data {
    /// numbers whose bytes are those of the file, from bit-packed, uncompressed and constant segments
    Fixed {
        width: usize,
        at: SegmentAt,
        current: Option<FixedSegment>,
        /// groups of the bit-packed segment decoded, those the last rows read were in
        scratch: Vec<u8>,
        /// which groups `scratch` has
        decoded: Range<usize>,
    },
    /// strings of DICT_FSST segments, as a dictionary vector per vector
    Dictionary {
        at: SegmentAt,
        current: Option<Box<DictFsstSegment>>,
        /// the strings of the current segment's dictionary, once a vector read most of a vector's rows
        entries: Option<Vector>,
    },
    /// the column decoded at once, the first time it is read
    Whole(Option<Vector>),
}

/// The segment a reader is in, and the row of the group it starts at.
#[derive(Debug, Default)]
struct SegmentAt {
    segment: usize,
    start: usize,
}

enum FixedSegment {
    BitPacked(Arc<Vec<u8>>, usize),
    Uncompressed(Arc<Vec<u8>>, usize),
    Constant([u8; 16]),
}

impl FixedSegment {
    /// The segment of `pointer`, its block pinned.
    fn open(buffer: &BufferManager, pointer: &super::table_data::DataPointer) -> Result<Self> {
        Ok(match pointer.compression {
            COMPRESSION_CONSTANT => Self::Constant(pointer.statistics.min.map_or([0u8; 16], |min| min)),
            COMPRESSION_UNCOMPRESSED => Self::Uncompressed(segment(buffer, pointer)?, pointer.offset),
            _ => Self::BitPacked(segment(buffer, pointer)?, pointer.offset),
        })
    }
}

impl SegmentAt {
    /// Moves on to the segment that has row `row`; whether that is another one than before.
    fn seek(&mut self, column: &PersistentColumn, row: usize) -> Result<bool> {
        let mut moved = false;
        loop {
            let pointer = column
                .pointers
                .get(self.segment)
                .ok_or_else(|| corrupt("a row past the segments of a column"))?;
            if row < self.start + pointer.tuple_count {
                return Ok(moved);
            }
            self.start += pointer.tuple_count;
            self.segment += 1;
            moved = true;
        }
    }

    /// The rows from `row` on that are in this segment.
    fn left(&self, column: &PersistentColumn, row: usize) -> usize {
        self.start + column.pointers[self.segment].tuple_count - row
    }
}

impl ColumnReader {
    pub(super) fn new(
        buffer: Arc<BufferManager>,
        column: Arc<PersistentColumn>,
        ty: &LogicalType,
        rows: usize,
    ) -> Result<Self> {
        let physical = ty.physical_type();
        let simple = !column.spatial && ty.id() != LogicalTypeId::Variant;
        let fixed = fixed_width(physical).filter(|_| {
            simple
                && numbers_as_in_file(physical)
                && column.pointers.iter().all(|p| {
                    matches!(
                        p.compression,
                        COMPRESSION_BITPACKING | COMPRESSION_UNCOMPRESSED | COMPRESSION_CONSTANT
                    )
                })
        });
        let dictionary = simple && physical == PhysicalType::Varchar && dictionary_column(&column);
        if fixed.is_none() && !dictionary {
            return Ok(Self {
                buffer,
                column,
                ty: ty.clone(),
                rows,
                next: 0,
                validity: None,
                data: Data::Whole(None),
                cache: VectorCache::default(),
            });
        }
        check_rows(&column, rows)?;
        let validity_column = column
            .validity
            .as_ref()
            .ok_or_else(|| corrupt("a column has no validity"))?;
        // the statistics of the validity segments say whether there are NULLs to read
        let validity = if validity_column.pointers.iter().all(|p| !p.statistics.has_null) {
            check_rows(validity_column, rows)?;
            None
        } else {
            Some(scan_validity_column(&buffer, validity_column, rows)?)
        };
        let data = match fixed {
            Some(width) => Data::Fixed {
                width,
                at: SegmentAt::default(),
                current: None,
                scratch: Vec::new(),
                decoded: 0..0,
            },
            None => Data::Dictionary {
                at: SegmentAt::default(),
                current: None,
                entries: None,
            },
        };
        Ok(Self {
            buffer,
            column,
            ty: ty.clone(),
            rows,
            next: 0,
            validity,
            data,
            cache: VectorCache::default(),
        })
    }

    /// `Scan`: the next `count` rows.
    pub(super) fn scan(&mut self, count: usize) -> Result<Vector> {
        self.read(count, None)
    }

    /// The next `count` rows, or with `keep` only those of them (ascending offsets), as a vector of only those.
    fn read(&mut self, count: usize, kept_rows: Option<Vec<u32>>) -> Result<Vector> {
        let keep = kept_rows.as_deref();
        if self.next + count > self.rows {
            return Err(corrupt("a scan past the rows of a row group"));
        }
        let first = self.next;
        if let (Some(keep), Data::Fixed { .. }) = (keep, &self.data)
            && keep.len() * 4 <= count
        {
            let vector = self.fixed_rows(first, keep)?;
            self.next += count;
            return Ok(vector);
        }
        let mut vector = match &mut self.data {
            Data::Whole(whole) => {
                let whole = match whole {
                    Some(whole) => whole,
                    None => whole.insert(scan_table_column(&self.buffer, &self.column, &self.ty, self.rows)?),
                };
                let mut vector = whole.clone();
                match keep {
                    Some(keep) => {
                        let rows = keep.iter().map(|&k| first as u32 + k).collect();
                        vector.slice(&SelectionVector::from_vec(rows), keep.len());
                    }
                    None => {
                        let rows = (first as u32..(first + count) as u32).collect();
                        vector.slice(&SelectionVector::from_vec(rows), count);
                    }
                }
                self.next += count;
                return Ok(vector);
            }
            Data::Fixed {
                width,
                at,
                current,
                scratch,
                decoded,
            } => {
                let width = *width;
                let mut vector = self.cache.take(&self.ty, count.max(STANDARD_VECTOR_SIZE));
                let target = vector.number_bytes_mut();
                let mut filled = 0;
                while filled < count {
                    let row = first + filled;
                    if at.seek(&self.column, row)? {
                        *current = None;
                        *decoded = 0..0;
                    }
                    let pointer = &self.column.pointers[at.segment];
                    let n = (count - filled).min(at.left(&self.column, row));
                    let local = row - at.start;
                    let out = &mut target[filled * width..(filled + n) * width];
                    let segment_now = match current {
                        Some(segment_now) => segment_now,
                        None => current.insert(FixedSegment::open(&self.buffer, pointer)?),
                    };
                    match segment_now {
                        FixedSegment::Constant(value) => {
                            for slot in out.chunks_exact_mut(width) {
                                slot.copy_from_slice(&value[..width]);
                            }
                        }
                        FixedSegment::Uncompressed(block, offset) => {
                            let bytes = block
                                .get(*offset + local * width..*offset + (local + n) * width)
                                .ok_or_else(|| {
                                    corrupted(
                                        "Corrupted fixed-size segment: array count extends past the end of the segment",
                                    )
                                })?;
                            out.copy_from_slice(bytes);
                        }
                        FixedSegment::BitPacked(block, offset) => scan_bitpacking_rows(
                            &block[*offset..],
                            pointer.tuple_count,
                            width,
                            local..local + n,
                            scratch,
                            decoded,
                            out,
                        )?,
                    }
                    filled += n;
                }
                vector
            }
            Data::Dictionary {
                at,
                current,
                entries: whole,
            } => {
                let kept = keep.map_or(count, <[u32]>::len);
                if at.seek(&self.column, first)? {
                    *current = None;
                    *whole = None;
                }
                // rows of one segment, most of them read: a slice of the segment's whole dictionary, as C++ scans
                // it, rather than a dictionary of their own
                if count <= at.left(&self.column, first) && kept * 2 >= count {
                    let local = first - at.start;
                    let reader = match current {
                        Some(reader) => reader,
                        None => {
                            let pointer = &self.column.pointers[at.segment];
                            current.insert(Box::new(DictFsstSegment::open(
                                segment(&self.buffer, pointer)?,
                                pointer.offset,
                                pointer.tuple_count,
                            )?))
                        }
                    };
                    let dictionary = match whole {
                        Some(dictionary) => dictionary,
                        None => {
                            let entries = reader.all_entries()?;
                            let mut dictionary = Vector::new(self.ty.clone(), entries.len());
                            let (bytes, ends) = entries.into_parts();
                            dictionary.set_strs_owned(bytes, &ends);
                            dictionary.set_null(0, true);
                            whole.insert(dictionary)
                        }
                    };
                    let indices = reader.indices(local..local + count)?;
                    let mut selection: Vec<u32> = match keep {
                        Some(keep) => keep.iter().map(|&k| indices[k as usize]).collect(),
                        None => indices.to_vec(),
                    };
                    if let Some(validity) = &self.validity {
                        for (position, slot) in selection.iter_mut().enumerate() {
                            let row = first + keep.map_or(position, |keep| keep[position] as usize);
                            if !validity[row] {
                                *slot = 0;
                            }
                        }
                    }
                    let mut vector = dictionary.clone();
                    vector.slice(&SelectionVector::from_vec(selection), kept);
                    self.next += count;
                    return Ok(vector);
                }
                let mut entries = StringRows::with_capacity(kept + 1);
                // entry 0 is the NULL
                entries.push_empty(1);
                let mut selection: Vec<u32> = Vec::with_capacity(kept);
                let mut piece: Vec<u32> = Vec::new();
                let mut kept_at = 0;
                let mut filled = 0;
                while filled < count {
                    let row = first + filled;
                    if at.seek(&self.column, row)? {
                        *current = None;
                        *whole = None;
                    }
                    let n = (count - filled).min(at.left(&self.column, row));
                    let local = row - at.start;
                    let reader = match current {
                        Some(reader) => reader,
                        None => {
                            let pointer = &self.column.pointers[at.segment];
                            current.insert(Box::new(DictFsstSegment::open(
                                segment(&self.buffer, pointer)?,
                                pointer.offset,
                                pointer.tuple_count,
                            )?))
                        }
                    };
                    match keep {
                        Some(keep) => {
                            piece.clear();
                            while kept_at < keep.len() && (keep[kept_at] as usize) < filled + n {
                                piece.push(keep[kept_at] - filled as u32);
                                kept_at += 1;
                            }
                            if !piece.is_empty() {
                                reader.rows_onto(local..local + n, Some(&piece), &mut entries, &mut selection)?;
                            }
                        }
                        None => reader.rows_onto(local..local + n, None, &mut entries, &mut selection)?,
                    }
                    filled += n;
                }
                if let Some(validity) = &self.validity {
                    for (position, slot) in selection.iter_mut().enumerate() {
                        let row = first + keep.map_or(position, |keep| keep[position] as usize);
                        if !validity[row] {
                            *slot = 0;
                        }
                    }
                }
                let mut dictionary = Vector::new(self.ty.clone(), entries.len());
                let (bytes, ends) = entries.into_parts();
                dictionary.set_strs_owned(bytes, &ends);
                dictionary.set_null(0, true);
                dictionary.slice(&SelectionVector::from_vec(selection), kept);
                self.next += count;
                return Ok(dictionary);
            }
        };
        if let Some(validity) = &self.validity {
            for (row, &valid) in validity[first..first + count].iter().enumerate() {
                if !valid {
                    vector.set_null(row, true);
                }
            }
        }
        self.cache.keep(&vector);
        if let Some(keep) = kept_rows {
            let kept = keep.len();
            vector.slice(&SelectionVector::from_vec(keep), kept);
            // of few rows kept, a vector of their own, so that what holds on to them doesn't keep all the rows
            if kept * 2 < count {
                vector.flatten(kept);
            }
        }
        self.next += count;
        Ok(vector)
    }
}

impl ColumnReader {
    /// Of numbers, rows `keep` (offsets from row `first` of the group, ascending) taken one by one, as few of them are
    /// wanted (`ColumnData::Select` of a `FetchRow` per row): a bit-packed row is read from its group, not the group
    /// decoded.
    fn fixed_rows(&mut self, first: usize, keep: &[u32]) -> Result<Vector> {
        let Data::Fixed { width, at, current, .. } = &mut self.data else {
            unreachable!("a column of numbers");
        };
        let width = *width;
        let mut data: Vec<u8> = Vec::with_capacity(keep.len() * width);
        let mut local: Vec<u32> = Vec::new();
        let mut kept_at = 0;
        while kept_at < keep.len() {
            let row = first + keep[kept_at] as usize;
            if at.seek(&self.column, row)? {
                *current = None;
            }
            let pointer = &self.column.pointers[at.segment];
            let end = at.start + pointer.tuple_count;
            local.clear();
            while kept_at < keep.len() && first + (keep[kept_at] as usize) < end {
                local.push((first + keep[kept_at] as usize - at.start) as u32);
                kept_at += 1;
            }
            let segment_now = match current {
                Some(segment_now) => segment_now,
                None => current.insert(FixedSegment::open(&self.buffer, pointer)?),
            };
            match segment_now {
                FixedSegment::Constant(value) => {
                    for _ in 0..local.len() {
                        data.extend_from_slice(&value[..width]);
                    }
                }
                FixedSegment::Uncompressed(block, offset) => {
                    let values = &block[*offset..];
                    for &row in &local {
                        let at = row as usize * width;
                        data.extend_from_slice(values.get(at..at + width).ok_or_else(|| {
                            corrupted("Corrupted fixed-size segment: array count extends past the end of the segment")
                        })?);
                    }
                }
                FixedSegment::BitPacked(block, offset) => {
                    bitpacking_rows(&block[*offset..], pointer.tuple_count, width, &local, &mut data)?
                }
            }
        }
        let mut vector = Vector::new(self.ty.clone(), keep.len().max(1));
        vector.number_bytes_mut()[..data.len()].copy_from_slice(&data);
        if let Some(validity) = &self.validity {
            for (position, &offset) in keep.iter().enumerate() {
                if !validity[first + offset as usize] {
                    vector.set_null(position, true);
                }
            }
        }
        Ok(vector)
    }
}

impl ColumnVectors for ColumnReader {
    fn select(&mut self, window: Range<usize>, rows: &[u32]) -> Result<Vector> {
        if window.start < self.next {
            return Err(corrupt("a column read backwards"));
        }
        // `Skip`: the rows before the window aren't decoded
        self.next = window.start;
        if rows.len() == window.len() {
            return self.read(window.len(), None);
        }
        let keep: Vec<u32> = rows.iter().map(|&row| row - window.start as u32).collect();
        self.read(window.len(), Some(keep))
    }
}

/// The rows of a row group with no deleted rows, a vector of each column at a time.
pub(super) struct GroupReader {
    pub(super) readers: Vec<ColumnReader>,
    pub(super) rows: usize,
    pub(super) next: usize,
}

impl GroupVectors for GroupReader {
    fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        if self.next >= self.rows {
            return Ok(None);
        }
        let count = STANDARD_VECTOR_SIZE.min(self.rows - self.next);
        let columns = self
            .readers
            .iter_mut()
            .map(|reader| reader.scan(count))
            .collect::<Result<Vec<_>>>()?;
        self.next += count;
        Ok(Some(DataChunk::from_columns(columns, count)))
    }

    fn rows(&self) -> usize {
        self.rows
    }
}
