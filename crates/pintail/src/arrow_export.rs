// Ported from duckdb/src/common/arrow/arrow_converter.cpp and arrow_appender.cpp @ rust-port-baseline
//
//! Results as Arrow record batches (`QueryResult::FetchArrowTable`), with the types C++ gives them by default:
//! HUGEINT as DECIMAL(38, 0), VARCHAR as `Utf8`, UUID and the types Arrow has no equivalent of as their text.

use crate::{DataChunk, LogicalType, LogicalTypeId, QueryResult, Value};
use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, IntervalMonthDayNanoArray, ListArray, MapArray, StringArray, StructArray,
    Time64MicrosecondArray, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::array::{ArrowPrimitiveType, BinaryBuilder, PrimitiveArray, StringBuilder};
use arrow::buffer::ScalarBuffer;
use arrow::buffer::{NullBuffer, OffsetBuffer};
use arrow::datatypes::{DataType, Field, Fields, IntervalMonthDayNano, Schema, TimeUnit};
use arrow::datatypes::{
    Date32Type, Decimal128Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type,
    IntervalMonthDayNanoType, SchemaRef, Time64MicrosecondType, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow::record_batch::RecordBatch;
use pintail_common::types::{ListEntry, NativeType, PhysicalType};
use pintail_common::value::ValueData;
use pintail_common::vector::{SelectionVector, Vector, VectorType};
use pintail_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// `ArrowConverter::ToArrowSchema`'s type of a column.
pub fn arrow_type(ty: &LogicalType) -> DataType {
    use LogicalTypeId::*;
    match ty.id() {
        Boolean => DataType::Boolean,
        TinyInt => DataType::Int8,
        SmallInt => DataType::Int16,
        Integer => DataType::Int32,
        BigInt => DataType::Int64,
        UTinyInt => DataType::UInt8,
        USmallInt => DataType::UInt16,
        UInteger => DataType::UInt32,
        UBigInt => DataType::UInt64,
        HugeInt => DataType::Decimal128(38, 0),
        Float => DataType::Float32,
        Double => DataType::Float64,
        Decimal => {
            let (width, scale) = ty.decimal_properties().unwrap_or((18, 3));
            DataType::Decimal128(width, scale as i8)
        }
        Date => DataType::Date32,
        Time => DataType::Time64(TimeUnit::Microsecond),
        Timestamp => DataType::Timestamp(TimeUnit::Microsecond, None),
        TimestampSec => DataType::Timestamp(TimeUnit::Second, None),
        TimestampMs => DataType::Timestamp(TimeUnit::Millisecond, None),
        TimestampNs => DataType::Timestamp(TimeUnit::Nanosecond, None),
        TimestampTz => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        Interval => DataType::Interval(arrow::datatypes::IntervalUnit::MonthDayNano),
        Blob => DataType::Binary,
        List | Array => DataType::List(Arc::new(Field::new(
            "l",
            arrow_type(ty.child_type().unwrap_or(&LogicalType::SQLNULL)),
            true,
        ))),
        Struct => DataType::Struct(struct_fields(ty)),
        Map => {
            let entry = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let fields = struct_fields(&entry);
            let fields = Fields::from(
                fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| f.as_ref().clone().with_nullable(i != 0))
                    .collect::<Vec<_>>(),
            );
            DataType::Map(Arc::new(Field::new("entries", DataType::Struct(fields), false)), false)
        }
        SqlNull => DataType::Null,
        _ => DataType::Utf8,
    }
}

fn struct_fields(ty: &LogicalType) -> Fields {
    ty.struct_children()
        .iter()
        .map(|(name, child)| Field::new(name, arrow_type(child), true))
        .collect()
}

/// The Arrow schema of a result (`ArrowConverter::ToArrowSchema`).
pub fn arrow_schema(result: &QueryResult) -> Schema {
    Schema::new(
        result
            .names
            .iter()
            .zip(&result.types)
            .map(|(name, ty)| Field::new(name, arrow_type(ty), true))
            .collect::<Vec<_>>(),
    )
}

fn nulls(values: &[&Value]) -> Option<NullBuffer> {
    let valid: Vec<bool> = values.iter().map(|v| !v.is_null()).collect();
    valid.iter().any(|v| !v).then(|| NullBuffer::from(valid))
}

fn integer(value: &Value) -> Option<i128> {
    match value.data() {
        ValueData::Int8(v) => Some(i128::from(*v)),
        ValueData::Int16(v) => Some(i128::from(*v)),
        ValueData::Int32(v) => Some(i128::from(*v)),
        ValueData::Int64(v) => Some(i128::from(*v)),
        ValueData::Int128(v) => Some(*v),
        ValueData::UInt8(v) => Some(i128::from(*v)),
        ValueData::UInt16(v) => Some(i128::from(*v)),
        ValueData::UInt32(v) => Some(i128::from(*v)),
        ValueData::UInt64(v) => Some(i128::from(*v)),
        ValueData::UInt128(v) => i128::try_from(*v).ok(),
        ValueData::Bool(b) => Some(i128::from(*b)),
        _ => None,
    }
}

fn float(value: &Value) -> Option<f64> {
    match value.data() {
        ValueData::Float(v) => Some(f64::from(*v)),
        ValueData::Double(v) => Some(*v),
        _ => integer(value).map(|v| v as f64),
    }
}

/// The values of one column as an array of `arrow_type(ty)` (`ArrowAppender`).
pub fn arrow_array(ty: &LogicalType, values: &[&Value]) -> Result<ArrayRef> {
    use LogicalTypeId::*;
    let ints = || values.iter().map(|v| integer(v)).collect::<Vec<_>>();
    Ok(match ty.id() {
        Boolean => Arc::new(BooleanArray::from(
            values
                .iter()
                .map(|v| match v.data() {
                    ValueData::Bool(b) => Some(*b),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        TinyInt => Arc::new(Int8Array::from(
            ints().into_iter().map(|v| v.map(|v| v as i8)).collect::<Vec<_>>(),
        )),
        SmallInt => Arc::new(Int16Array::from(
            ints().into_iter().map(|v| v.map(|v| v as i16)).collect::<Vec<_>>(),
        )),
        Integer => Arc::new(Int32Array::from(
            ints().into_iter().map(|v| v.map(|v| v as i32)).collect::<Vec<_>>(),
        )),
        BigInt => Arc::new(Int64Array::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        UTinyInt => Arc::new(UInt8Array::from(
            ints().into_iter().map(|v| v.map(|v| v as u8)).collect::<Vec<_>>(),
        )),
        USmallInt => Arc::new(UInt16Array::from(
            ints().into_iter().map(|v| v.map(|v| v as u16)).collect::<Vec<_>>(),
        )),
        UInteger => Arc::new(UInt32Array::from(
            ints().into_iter().map(|v| v.map(|v| v as u32)).collect::<Vec<_>>(),
        )),
        UBigInt => Arc::new(UInt64Array::from(
            ints().into_iter().map(|v| v.map(|v| v as u64)).collect::<Vec<_>>(),
        )),
        HugeInt | Decimal => {
            let DataType::Decimal128(width, scale) = arrow_type(ty) else {
                unreachable!("a decimal")
            };
            Arc::new(
                Decimal128Array::from(ints())
                    .with_precision_and_scale(width, scale)
                    .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?,
            )
        }
        Float => Arc::new(Float32Array::from(
            values.iter().map(|v| float(v).map(|f| f as f32)).collect::<Vec<_>>(),
        )),
        Double => Arc::new(Float64Array::from(values.iter().map(|v| float(v)).collect::<Vec<_>>())),
        Date => Arc::new(Date32Array::from(
            ints().into_iter().map(|v| v.map(|v| v as i32)).collect::<Vec<_>>(),
        )),
        Time => Arc::new(Time64MicrosecondArray::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        Timestamp => Arc::new(TimestampMicrosecondArray::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        TimestampSec => Arc::new(TimestampSecondArray::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        TimestampMs => Arc::new(TimestampMillisecondArray::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        TimestampNs => Arc::new(TimestampNanosecondArray::from(
            ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>(),
        )),
        TimestampTz => Arc::new(
            TimestampMicrosecondArray::from(ints().into_iter().map(|v| v.map(|v| v as i64)).collect::<Vec<_>>())
                .with_timezone("UTC"),
        ),
        Interval => Arc::new(IntervalMonthDayNanoArray::from(
            values
                .iter()
                .map(|v| match v.data() {
                    ValueData::Interval(i) => Some(IntervalMonthDayNano::new(i.months, i.days, i.micros * 1000)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        Blob => Arc::new(BinaryArray::from(
            values
                .iter()
                .map(|v| match v.data() {
                    ValueData::Bytes(bytes) => Some(bytes.as_slice()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        List | Array => {
            let child_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let mut offsets = vec![0i32];
            let mut children: Vec<&Value> = Vec::new();
            for value in values {
                if let ValueData::List(items) = value.data() {
                    children.extend(items.iter());
                }
                offsets.push(children.len() as i32);
            }
            let child = arrow_array(&child_type, &children)?;
            let DataType::List(field) = arrow_type(ty) else {
                unreachable!("a list")
            };
            Arc::new(ListArray::new(
                field,
                OffsetBuffer::new(offsets.into()),
                child,
                nulls(values),
            ))
        }
        Struct => Arc::new(struct_array(ty, values)?),
        Map => {
            let entry_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let mut offsets = vec![0i32];
            let mut entries: Vec<&Value> = Vec::new();
            for value in values {
                if let ValueData::List(items) = value.data() {
                    entries.extend(items.iter());
                }
                offsets.push(entries.len() as i32);
            }
            let DataType::Map(field, sorted) = arrow_type(ty) else {
                unreachable!("a map")
            };
            let DataType::Struct(fields) = field.data_type().clone() else {
                unreachable!("map entries")
            };
            let entries = struct_array(&entry_type, &entries)?;
            let entries = StructArray::new(fields, entries.columns().to_vec(), None);
            Arc::new(
                MapArray::try_new(field, OffsetBuffer::new(offsets.into()), entries, nulls(values), sorted)
                    .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?,
            )
        }
        SqlNull => arrow::array::new_null_array(&DataType::Null, values.len()),
        _ => Arc::new(StringArray::from(
            values
                .iter()
                .map(|v| if v.is_null() { None } else { v.try_to_string().ok() })
                .collect::<Vec<_>>(),
        )),
    })
}

fn struct_array(ty: &LogicalType, values: &[&Value]) -> Result<StructArray> {
    let fields = struct_fields(ty);
    let mut columns = Vec::with_capacity(fields.len());
    for (index, (_, child_type)) in ty.struct_children().iter().enumerate() {
        let null = Value::null(child_type.clone());
        let children: Vec<&Value> = values
            .iter()
            .map(|v| match v.data() {
                ValueData::Struct(items) => items.get(index).unwrap_or(&null),
                _ => &null,
            })
            .collect();
        columns.push(arrow_array(child_type, &children)?);
    }
    if fields.is_empty() {
        return Ok(StructArray::new_empty_fields(values.len(), nulls(values)));
    }
    Ok(StructArray::new(fields, columns, nulls(values)))
}

/// The Arrow schema of columns `names` of `types` (`ArrowConverter::ToArrowSchema`).
pub fn arrow_schema_of(names: &[String], types: &[LogicalType]) -> Schema {
    Schema::new(
        names
            .iter()
            .zip(types)
            .map(|(name, ty)| Field::new(name, arrow_type(ty), true))
            .collect::<Vec<_>>(),
    )
}

/// `QueryResult::FetchArrowTable`: the rows of a result in record batches of up to `batch_rows` rows.
pub fn record_batches(result: &QueryResult, batch_rows: usize) -> Result<Vec<RecordBatch>> {
    let schema = Arc::new(arrow_schema(result));
    let batch_rows = batch_rows.max(1);
    let mut batches = Vec::new();
    for chunk in result.collection.chunks() {
        let batch = chunk_batch(&mut chunk.clone(), &schema, &result.types)?;
        let mut start = 0;
        while start < batch.num_rows() {
            let rows = batch_rows.min(batch.num_rows() - start);
            batches.push(batch.slice(start, rows));
            start += rows;
        }
    }
    if batches.is_empty() {
        batches.push(RecordBatch::new_empty(schema));
    }
    Ok(batches)
}

/// The rows of `chunk`, whose columns are of `types`, as a record batch of `schema`
/// (`ArrowConverter::ToArrowArray`). It flattens the chunk. Columns of the types C++ appends from
/// fixed-size data (numbers, dates and times, decimals, intervals), strings and blobs, and the nested
/// types built of them are copied from the typed vectors; only the text-only types go through their
/// values.
pub fn chunk_batch(chunk: &mut DataChunk, schema: &SchemaRef, types: &[LogicalType]) -> Result<RecordBatch> {
    chunk.flatten();
    let rows = chunk.len();
    let mut columns = Vec::with_capacity(types.len());
    for (index, ty) in types.iter().enumerate() {
        columns.push(column_array(chunk.column(index), ty, rows)?);
    }
    let options = arrow::record_batch::RecordBatchOptions::new().with_row_count(Some(rows));
    RecordBatch::try_new_with_options(schema.clone(), columns, &options)
        .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))
}

/// The first `rows` rows of `column` (of any vector type) as an array of [`arrow_type`]`(ty)`: from the typed
/// data where [`typed_array`] or [`nested_array`] covers the type, else from the values.
fn column_array(column: &Vector, ty: &LogicalType, rows: usize) -> Result<ArrayRef> {
    let flat;
    let column = if column.vector_type() == VectorType::Flat {
        column
    } else {
        flat = {
            let mut copy = column.clone();
            copy.flatten(rows);
            copy
        };
        &flat
    };
    if let Some(array) = nested_array(column, ty, rows)? {
        return Ok(array);
    }
    if let Some(array) = typed_array(column, ty, rows) {
        return Ok(array);
    }
    let values: Vec<Value> = (0..rows).map(|row| column.get_value(row)).collect();
    arrow_array(ty, &values.iter().collect::<Vec<_>>())
}

/// The child rows of the valid rows of a list (or fixed-size array), in row order, and the offsets of each row
/// into them: a NULL row has none, as Arrow's (and [`arrow_array`]'s) lists hold no items for one.
fn list_rows(column: &Vector, rows: usize, entry: impl Fn(usize) -> (usize, usize)) -> (Vec<u32>, Vec<i32>) {
    let mut selection = Vec::new();
    let mut offsets = Vec::with_capacity(rows + 1);
    offsets.push(0i32);
    for row in 0..rows {
        if column.is_valid(row) {
            let (offset, length) = entry(row);
            selection.extend((offset..offset + length).map(|child| child as u32));
        }
        offsets.push(selection.len() as i32);
    }
    (selection, offsets)
}

/// The rows `selection` of `child` as an array of `ty`; the child itself when they are its first rows in order,
/// as the lists a query builds have them.
fn child_array(child: &Vector, ty: &LogicalType, selection: Vec<u32>) -> Result<ArrayRef> {
    let count = selection.len();
    if selection.iter().enumerate().all(|(i, &row)| row as usize == i) {
        return column_array(child, ty, count);
    }
    let mut picked = child.clone();
    picked.slice(&SelectionVector::from_vec(selection), count);
    column_array(&picked, ty, count)
}

/// `array` with the rows where `parent` is NULL set NULL as well, as [`struct_array`] gives the children of a
/// NULL struct.
fn masked(array: ArrayRef, parent: Option<&NullBuffer>) -> Result<ArrayRef> {
    let Some(parent) = parent else {
        return Ok(array);
    };
    let nulls = NullBuffer::union(array.nulls(), Some(parent));
    let data = array
        .to_data()
        .into_builder()
        .nulls(nulls)
        .build()
        .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?;
    Ok(arrow::array::make_array(data))
}

/// [`arrow_array`] of the nested types (LIST, ARRAY, STRUCT, MAP), read from the typed child vectors of a flat
/// `column` (`ArrowListData`, `ArrowStructData`, `ArrowMapData`); `None` for the other types.
fn nested_array(column: &Vector, ty: &LogicalType, rows: usize) -> Result<Option<ArrayRef>> {
    use LogicalTypeId::*;
    let nulls = validity(column, rows);
    Ok(Some(match ty.id() {
        List | Map => {
            let entries = column.data::<ListEntry>();
            let (selection, offsets) = list_rows(column, rows, |row| {
                let entry = entries[row];
                (entry.offset as usize, entry.length as usize)
            });
            let child_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let offsets = OffsetBuffer::new(offsets.into());
            match arrow_type(ty) {
                DataType::List(field) => {
                    let child = child_array(column.list_child(), &child_type, selection)?;
                    Arc::new(ListArray::new(field, offsets, child, nulls))
                }
                DataType::Map(field, sorted) => {
                    let DataType::Struct(fields) = field.data_type().clone() else {
                        unreachable!("map entries")
                    };
                    let child = child_array(column.list_child(), &child_type, selection)?;
                    let columns = child
                        .as_any()
                        .downcast_ref::<StructArray>()
                        .map(|entries| entries.columns().to_vec());
                    let columns =
                        columns.ok_or_else(|| Error::new(ErrorKind::Conversion, "map entries are not a struct"))?;
                    let entries = StructArray::try_new(fields, columns, None)
                        .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?;
                    Arc::new(
                        MapArray::try_new(field, offsets, entries, nulls, sorted)
                            .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?,
                    )
                }
                _ => unreachable!("a list or a map"),
            }
        }
        Array => {
            let size = ty.array_size().unwrap_or(0) as usize;
            let (selection, offsets) = list_rows(column, rows, |row| (row * size, size));
            let child_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let child = child_array(column.array_child(), &child_type, selection)?;
            let DataType::List(field) = arrow_type(ty) else {
                unreachable!("a list")
            };
            Arc::new(ListArray::new(field, OffsetBuffer::new(offsets.into()), child, nulls))
        }
        Struct => {
            let fields = struct_fields(ty);
            if fields.is_empty() {
                return Ok(Some(Arc::new(StructArray::new_empty_fields(rows, nulls))));
            }
            let columns = column
                .struct_children()
                .iter()
                .zip(ty.struct_children())
                .map(|(child, (_, child_type))| masked(column_array(child, child_type, rows)?, nulls.as_ref()))
                .collect::<Result<Vec<_>>>()?;
            Arc::new(StructArray::new(fields, columns, nulls))
        }
        _ => return Ok(None),
    }))
}

/// The validity of the first `rows` rows of `column`; none when every one is valid.
fn validity(column: &Vector, rows: usize) -> Option<NullBuffer> {
    if column.validity().all_valid() {
        return None;
    }
    let buffer = NullBuffer::from_iter((0..rows).map(|row| column.is_valid(row)));
    (buffer.null_count() > 0).then_some(buffer)
}

/// The first `rows` values of `column` as a primitive array of `A`, converted by `convert`.
fn primitive<T: NativeType, A: ArrowPrimitiveType>(
    column: &Vector,
    rows: usize,
    convert: impl Fn(&T) -> A::Native,
) -> PrimitiveArray<A> {
    let values: ScalarBuffer<A::Native> = column.data::<T>()[..rows].iter().map(convert).collect();
    PrimitiveArray::new(values, validity(column, rows))
}

/// The unscaled values of a DECIMAL or HUGEINT column, whatever width they are stored in.
fn unscaled(column: &Vector, rows: usize) -> Option<PrimitiveArray<Decimal128Type>> {
    Some(match column.physical_type() {
        PhysicalType::Int16 => primitive::<i16, Decimal128Type>(column, rows, |v| i128::from(*v)),
        PhysicalType::Int32 => primitive::<i32, Decimal128Type>(column, rows, |v| i128::from(*v)),
        PhysicalType::Int64 => primitive::<i64, Decimal128Type>(column, rows, |v| i128::from(*v)),
        PhysicalType::Int128 => primitive::<i128, Decimal128Type>(column, rows, |v| *v),
        _ => return None,
    })
}

/// [`arrow_array`] read from the typed data of a flat `column`; `None` for the types it does not
/// cover, which take the values.
fn typed_array(column: &Vector, ty: &LogicalType, rows: usize) -> Option<ArrayRef> {
    use LogicalTypeId::*;
    fn copy<T: NativeType + Copy, A: ArrowPrimitiveType<Native = T>>(column: &Vector, rows: usize) -> ArrayRef {
        Arc::new(primitive::<T, A>(column, rows, |v| *v))
    }
    Some(match ty.id() {
        Boolean => {
            let values: Vec<bool> = column.data::<bool>()[..rows].to_vec();
            Arc::new(BooleanArray::new(values.into(), validity(column, rows)))
        }
        TinyInt => copy::<i8, Int8Type>(column, rows),
        SmallInt => copy::<i16, Int16Type>(column, rows),
        Integer => copy::<i32, Int32Type>(column, rows),
        BigInt => copy::<i64, Int64Type>(column, rows),
        UTinyInt => copy::<u8, UInt8Type>(column, rows),
        USmallInt => copy::<u16, UInt16Type>(column, rows),
        UInteger => copy::<u32, UInt32Type>(column, rows),
        UBigInt => copy::<u64, UInt64Type>(column, rows),
        Float => copy::<f32, Float32Type>(column, rows),
        Double => copy::<f64, Float64Type>(column, rows),
        HugeInt | Decimal => {
            let DataType::Decimal128(width, scale) = arrow_type(ty) else {
                return None;
            };
            Arc::new(unscaled(column, rows)?.with_precision_and_scale(width, scale).ok()?)
        }
        Date => Arc::new(primitive::<crate::Date, Date32Type>(column, rows, |d| d.0)),
        Time => Arc::new(primitive::<crate::Time, Time64MicrosecondType>(column, rows, |t| t.0)),
        Timestamp => copy::<i64, TimestampMicrosecondType>(column, rows),
        TimestampSec => copy::<i64, TimestampSecondType>(column, rows),
        TimestampMs => copy::<i64, TimestampMillisecondType>(column, rows),
        TimestampNs => copy::<i64, TimestampNanosecondType>(column, rows),
        TimestampTz => Arc::new(copy_tz(column, rows)),
        Interval => Arc::new(primitive::<crate::Interval, IntervalMonthDayNanoType>(
            column,
            rows,
            |i| IntervalMonthDayNano::new(i.months, i.days, i.micros.saturating_mul(1000)),
        )),
        Varchar => {
            let mut builder = StringBuilder::with_capacity(rows, rows * 16);
            for row in 0..rows {
                match column.str_at(row) {
                    Some(bytes) => match std::str::from_utf8(bytes) {
                        Ok(text) => builder.append_value(text),
                        Err(_) => builder.append_value(String::from_utf8_lossy(bytes)),
                    },
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        Blob => {
            let mut builder = BinaryBuilder::with_capacity(rows, rows * 16);
            for row in 0..rows {
                match column.str_at(row) {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        _ => return None,
    })
}

fn copy_tz(column: &Vector, rows: usize) -> TimestampMicrosecondArray {
    primitive::<crate::Timestamp, TimestampMicrosecondType>(column, rows, |t| t.0).with_timezone("UTC")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArrowStreamItem, Database};

    /// What the values of `result` give through [`arrow_array`], one batch per chunk: what the typed path must match.
    fn from_values(result: &QueryResult) -> Vec<RecordBatch> {
        let schema = Arc::new(arrow_schema(result));
        let mut batches = Vec::new();
        let mut start = 0;
        for chunk in result.collection.chunks() {
            let rows = start..start + chunk.len();
            let columns = result
                .types
                .iter()
                .enumerate()
                .map(|(column, ty)| {
                    let values: Vec<Value> = rows.clone().map(|row| result.value(column, row)).collect();
                    arrow_array(ty, &values.iter().collect::<Vec<_>>()).unwrap()
                })
                .collect();
            batches.push(RecordBatch::try_new(schema.clone(), columns).unwrap());
            start = rows.end;
        }
        batches
    }

    const EVERY_TYPE: &str = "SELECT \
        CASE WHEN i % 7 = 0 THEN NULL ELSE i % 2 = 0 END AS b, \
        (i % 100)::TINYINT AS ti, i::SMALLINT AS si, CASE WHEN i % 5 = 0 THEN NULL ELSE i END::INTEGER AS ii, \
        (i * 1000000007)::BIGINT AS bi, (i % 200)::UTINYINT AS ut, i::USMALLINT AS us, i::UINTEGER AS ui, \
        i::UBIGINT AS ub, (i::HUGEINT * 1000000000000000000000) AS hi, i / 3::FLOAT AS f, i / 7::DOUBLE AS d, \
        (i / 100)::DECIMAL(4, 2) AS d4, (i / 100)::DECIMAL(9, 3) AS d9, (i / 100)::DECIMAL(18, 4) AS d18, \
        (i / 100)::DECIMAL(38, 10) AS d38, DATE '2020-01-01' + i::INTEGER AS dt, \
        TIME '00:00:00' + INTERVAL (i) SECOND AS tm, TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE AS ts, \
        (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_S AS tss, \
        (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_MS AS tsm, \
        (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_NS AS tsn, \
        (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMPTZ AS tz, \
        INTERVAL (i) DAY + INTERVAL (i % 13) MONTH + INTERVAL (i) MICROSECOND AS iv, \
        CASE WHEN i % 3 = 0 THEN NULL ELSE 'row ' || i || repeat('x', (i % 20)::INTEGER) END AS s, \
        ('\\x' || lpad(to_hex(i % 256), 2, '0'))::BLOB AS bl, \
        [i, i + 1] AS l, {'a': i, 'b': 'x' || i} AS st, gen_random_uuid() IS NOT NULL AS u, \
        CASE WHEN i % 4 = 0 THEN NULL ELSE [CASE WHEN i % 3 = 0 THEN NULL ELSE i END, i * 2] END AS ln, \
        CASE WHEN i % 6 = 0 THEN [] ELSE ['a' || i, NULL] END AS ls, \
        [{'x': i, 'y': [i, NULL]}, NULL] AS lst, [[i], NULL, []] AS ll, \
        CASE WHEN i % 5 = 0 THEN NULL ELSE {'a': CASE WHEN i % 2 = 0 THEN NULL ELSE i END, 'b': [i]} END AS sn, \
        CASE WHEN i % 9 = 0 THEN NULL ELSE MAP([i, i + 1], ['v' || i, NULL]) END AS m, \
        CASE WHEN i % 7 = 0 THEN NULL ELSE [i, NULL, i + 2]::INTEGER[3] END AS a3, \
        [gen_random_uuid(), NULL] AS lu \
        FROM range(5000) t(i)";

    #[test]
    fn typed_batches_match_the_values() {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let result = connection.query(EVERY_TYPE).unwrap();
        assert!(result.collection.chunk_count() > 1);
        let expected = from_values(&result);
        let typed = record_batches(&result, usize::MAX).unwrap();
        assert_eq!(typed.len(), expected.len());
        for (typed, expected) in typed.iter().zip(&expected) {
            for (index, field) in expected.schema().fields().iter().enumerate() {
                assert_eq!(
                    typed.column(index).as_ref(),
                    expected.column(index).as_ref(),
                    "{}",
                    field.name()
                );
            }
            assert!(
                typed.column(1).logical_nulls().is_none(),
                "a column without NULLs has no null buffer"
            );
        }
    }

    #[test]
    fn nested_columns_of_rows_out_of_order_match_the_values() {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let result = connection.query(EVERY_TYPE).unwrap();
        let schema = Arc::new(arrow_schema(&result));
        let mut chunk = result.collection.chunks().next().unwrap().clone();
        let rows = chunk.len();
        // every third row, backwards: the children of the lists are gathered, not read in place
        let picked: Vec<u32> = (0..rows as u32).rev().step_by(3).collect();
        let expected: Vec<ArrayRef> = result
            .types
            .iter()
            .enumerate()
            .map(|(column, ty)| {
                let values: Vec<Value> = picked.iter().map(|&row| result.value(column, row as usize)).collect();
                arrow_array(ty, &values.iter().collect::<Vec<_>>()).unwrap()
            })
            .collect();
        let count = picked.len();
        chunk.slice(&SelectionVector::from_vec(picked), count);
        let batch = chunk_batch(&mut chunk, &schema, &result.types).unwrap();
        for (index, field) in schema.fields().iter().enumerate() {
            assert_eq!(
                batch.column(index).as_ref(),
                expected[index].as_ref(),
                "{}",
                field.name()
            );
        }
    }

    #[test]
    fn batches_split_at_batch_rows_and_an_empty_result_has_one() {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let batches = connection
            .query_arrow("SELECT range AS i FROM range(5000)", 1000)
            .unwrap();
        assert!(batches.iter().all(|batch| batch.num_rows() <= 1000));
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 5000);
        let empty = connection.query_arrow("SELECT 1 AS a WHERE false", 1000).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].num_rows(), 0);
        assert_eq!(empty[0].schema().field(0).name(), "a");
    }

    #[test]
    fn the_stream_gives_the_schema_then_the_rows() {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let mut schema = None;
        let mut rows = 0;
        let mut sum = 0i64;
        connection
            .query_arrow_stream("SELECT range AS i, 'x' AS s FROM range(10000)", |item| {
                match item {
                    ArrowStreamItem::Schema(s) => {
                        assert!(schema.is_none());
                        schema = Some(s);
                    }
                    ArrowStreamItem::Batch(batch) => {
                        assert_eq!(Some(batch.schema()), schema);
                        rows += batch.num_rows();
                        let column = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
                        sum += column.values().iter().sum::<i64>();
                    }
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, 10000);
        assert_eq!(sum, 49_995_000);
        assert_eq!(schema.unwrap().field(1).data_type(), &DataType::Utf8);
    }
}
