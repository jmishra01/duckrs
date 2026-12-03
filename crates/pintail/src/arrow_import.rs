// Ported from duckdb/src/function/table/arrow.cpp (`ArrowTableFunction::GetArrowLogicalType`) and
// duckdb/src/function/table/arrow_conversion.cpp (`ArrowToDuckDB`) @ rust-port-baseline
//
//! Arrow record batches as data chunks: what an Arrow stream a client sends (Flight SQL bulk ingest) is read as.
//! Each column is copied into a typed vector, with the types C++ gives Arrow's: a timestamp with a time zone as
//! TIMESTAMP WITH TIME ZONE, the other timestamps by their unit, a dictionary as its values. Nested types are not
//! read yet.

use crate::{DataChunk, Date, Interval, LogicalType, LogicalTypeId, Time, Timestamp};
use arrow::array::{Array, ArrayRef, ArrowPrimitiveType, AsArray};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Decimal128Type, Float16Type, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, IntervalDayTimeType, IntervalMonthDayNanoType, IntervalUnit, IntervalYearMonthType,
    Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType, TimeUnit,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type,
    UInt16Type, UInt32Type, UInt64Type,
};
use arrow::record_batch::RecordBatch;
use pintail_common::types::NativeType;
use pintail_common::vector::Vector;
use pintail_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};

fn unsupported(ty: &DataType) -> Error {
    Error::new(
        ErrorKind::NotImplemented,
        format!("Unsupported Internal Arrow Type: {ty} can not be read yet"),
    )
}

/// `ArrowTableFunction::GetArrowLogicalType`: the type a column of Arrow type `ty` is read as.
pub fn arrow_logical_type(ty: &DataType) -> Result<LogicalType> {
    Ok(match ty {
        DataType::Boolean => LogicalType::BOOLEAN,
        DataType::Int8 => LogicalType::TINYINT,
        DataType::Int16 => LogicalType::SMALLINT,
        DataType::Int32 => LogicalType::INTEGER,
        DataType::Int64 => LogicalType::BIGINT,
        DataType::UInt8 => LogicalType::UTINYINT,
        DataType::UInt16 => LogicalType::USMALLINT,
        DataType::UInt32 => LogicalType::UINTEGER,
        DataType::UInt64 => LogicalType::UBIGINT,
        DataType::Float16 | DataType::Float32 => LogicalType::FLOAT,
        DataType::Float64 => LogicalType::DOUBLE,
        DataType::Decimal128(width, scale) => {
            let scale = u8::try_from(*scale).map_err(|_| unsupported(ty))?;
            if !(1..=38).contains(width) || scale > *width {
                return Err(unsupported(ty));
            }
            LogicalType::decimal(*width, scale)
        }
        DataType::Date32 | DataType::Date64 => LogicalType::DATE,
        DataType::Time32(_) | DataType::Time64(_) => LogicalType::TIME,
        DataType::Timestamp(_, Some(_)) => LogicalType::new(LogicalTypeId::TimestampTz),
        DataType::Timestamp(TimeUnit::Second, None) => LogicalType::new(LogicalTypeId::TimestampSec),
        DataType::Timestamp(TimeUnit::Millisecond, None) => LogicalType::new(LogicalTypeId::TimestampMs),
        DataType::Timestamp(TimeUnit::Microsecond, None) => LogicalType::TIMESTAMP,
        DataType::Timestamp(TimeUnit::Nanosecond, None) => LogicalType::new(LogicalTypeId::TimestampNs),
        DataType::Interval(_) => LogicalType::INTERVAL,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => LogicalType::VARCHAR,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView | DataType::FixedSizeBinary(_) => {
            LogicalType::BLOB
        }
        DataType::Dictionary(_, values) => arrow_logical_type(values)?,
        _ => return Err(unsupported(ty)),
    })
}

/// `ArrowToDuckDB`: the rows of `batch` as chunks of up to `STANDARD_VECTOR_SIZE` rows, each column of the type
/// [`arrow_logical_type`] gives it.
pub fn arrow_chunks(batch: &RecordBatch) -> Result<Vec<DataChunk>> {
    let types = batch
        .schema()
        .fields()
        .iter()
        .map(|field| arrow_logical_type(field.data_type()))
        .collect::<Result<Vec<_>>>()?;
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < batch.num_rows() {
        let rows = STANDARD_VECTOR_SIZE.min(batch.num_rows() - start);
        let columns = batch
            .columns()
            .iter()
            .zip(&types)
            .map(|(column, ty)| column_vector(&column.slice(start, rows), ty))
            .collect::<Result<Vec<_>>>()?;
        chunks.push(DataChunk::from_columns(columns, rows));
        start += rows;
    }
    Ok(chunks)
}

fn out_of_range(what: &str, ty: &LogicalType) -> Error {
    Error::new(ErrorKind::Conversion, format!("Arrow {what} out of range for {ty}"))
}

/// The NULLs of `array` in `vector`.
fn copy_nulls(vector: &mut Vector, array: &dyn Array) {
    if let Some(nulls) = array.logical_nulls().filter(|nulls| nulls.null_count() > 0) {
        let validity = vector.validity_mut();
        for row in nulls.iter().enumerate().filter(|(_, valid)| !valid).map(|(row, _)| row) {
            validity.set_invalid(row);
        }
    }
}

/// The values of a primitive `array` of `A` as a vector of `ty` stored as `T`, each converted by `convert`; a NULL's
/// value is not converted.
fn primitive<A: ArrowPrimitiveType, T: NativeType>(
    array: &dyn Array,
    ty: &LogicalType,
    convert: impl Fn(A::Native) -> Option<T>,
) -> Result<Vector> {
    let values = array.as_primitive::<A>();
    let mut vector = Vector::new(ty.clone(), values.len());
    let data = vector.data_mut::<T>();
    for (row, value) in values.values().iter().enumerate() {
        if values.is_valid(row) {
            data[row] = convert(*value).ok_or_else(|| out_of_range("value", ty))?;
        }
    }
    copy_nulls(&mut vector, array);
    Ok(vector)
}

fn same<A: ArrowPrimitiveType<Native = T>, T: NativeType>(array: &dyn Array, ty: &LogicalType) -> Result<Vector> {
    primitive::<A, T>(array, ty, Some)
}

/// Strings or blobs, from any of Arrow's layouts of them.
fn bytes_vector(array: &dyn Array, ty: &LogicalType) -> Result<Vector> {
    let mut vector = Vector::new(ty.clone(), array.len());
    let mut put = |row: usize, value: Option<&[u8]>| {
        if let Some(value) = value {
            vector.set_str(row, value);
        }
    };
    match array.data_type() {
        DataType::Utf8 => array
            .as_string::<i32>()
            .iter()
            .enumerate()
            .for_each(|(r, v)| put(r, v.map(str::as_bytes))),
        DataType::LargeUtf8 => array
            .as_string::<i64>()
            .iter()
            .enumerate()
            .for_each(|(r, v)| put(r, v.map(str::as_bytes))),
        DataType::Utf8View => array
            .as_string_view()
            .iter()
            .enumerate()
            .for_each(|(r, v)| put(r, v.map(str::as_bytes))),
        DataType::Binary => array.as_binary::<i32>().iter().enumerate().for_each(|(r, v)| put(r, v)),
        DataType::LargeBinary => array.as_binary::<i64>().iter().enumerate().for_each(|(r, v)| put(r, v)),
        DataType::BinaryView => array.as_binary_view().iter().enumerate().for_each(|(r, v)| put(r, v)),
        DataType::FixedSizeBinary(_) => array
            .as_fixed_size_binary()
            .iter()
            .enumerate()
            .for_each(|(r, v)| put(r, v)),
        other => return Err(unsupported(other)),
    }
    copy_nulls(&mut vector, array);
    Ok(vector)
}

/// Micros from a count of `unit`s.
fn micros(value: i64, unit: TimeUnit) -> Option<i64> {
    match unit {
        TimeUnit::Second => value.checked_mul(1_000_000),
        TimeUnit::Millisecond => value.checked_mul(1_000),
        TimeUnit::Microsecond => Some(value),
        TimeUnit::Nanosecond => Some(value.div_euclid(1_000)),
    }
}

/// One column of a batch as a vector of `ty`, its type for [`arrow_logical_type`].
fn column_vector(array: &ArrayRef, ty: &LogicalType) -> Result<Vector> {
    let array = array.as_ref();
    Ok(match array.data_type() {
        DataType::Boolean => {
            let values = array.as_boolean();
            let mut vector = Vector::new(ty.clone(), values.len());
            for (slot, value) in vector.data_mut::<bool>().iter_mut().zip(values.values().iter()) {
                *slot = value;
            }
            copy_nulls(&mut vector, array);
            vector
        }
        DataType::Int8 => same::<Int8Type, i8>(array, ty)?,
        DataType::Int16 => same::<Int16Type, i16>(array, ty)?,
        DataType::Int32 => same::<Int32Type, i32>(array, ty)?,
        DataType::Int64 => same::<Int64Type, i64>(array, ty)?,
        DataType::UInt8 => same::<UInt8Type, u8>(array, ty)?,
        DataType::UInt16 => same::<UInt16Type, u16>(array, ty)?,
        DataType::UInt32 => same::<UInt32Type, u32>(array, ty)?,
        DataType::UInt64 => same::<UInt64Type, u64>(array, ty)?,
        DataType::Float16 => primitive::<Float16Type, f32>(array, ty, |v| Some(v.to_f32()))?,
        DataType::Float32 => same::<Float32Type, f32>(array, ty)?,
        DataType::Float64 => same::<Float64Type, f64>(array, ty)?,
        DataType::Decimal128(width, _) => match *width {
            ..=4 => primitive::<Decimal128Type, i16>(array, ty, |v| i16::try_from(v).ok())?,
            5..=9 => primitive::<Decimal128Type, i32>(array, ty, |v| i32::try_from(v).ok())?,
            10..=18 => primitive::<Decimal128Type, i64>(array, ty, |v| i64::try_from(v).ok())?,
            _ => same::<Decimal128Type, i128>(array, ty)?,
        },
        DataType::Date32 => primitive::<Date32Type, Date>(array, ty, |v| Some(Date(v)))?,
        DataType::Date64 => {
            primitive::<Date64Type, Date>(array, ty, |v| i32::try_from(v.div_euclid(86_400_000)).ok().map(Date))?
        }
        DataType::Time32(TimeUnit::Second) => {
            primitive::<Time32SecondType, Time>(array, ty, |v| micros(i64::from(v), TimeUnit::Second).map(Time))?
        }
        DataType::Time32(_) => primitive::<Time32MillisecondType, Time>(array, ty, |v| {
            micros(i64::from(v), TimeUnit::Millisecond).map(Time)
        })?,
        DataType::Time64(TimeUnit::Nanosecond) => {
            primitive::<Time64NanosecondType, Time>(array, ty, |v| micros(v, TimeUnit::Nanosecond).map(Time))?
        }
        DataType::Time64(_) => primitive::<Time64MicrosecondType, Time>(array, ty, |v| Some(Time(v)))?,
        DataType::Timestamp(unit, zone) => {
            // without a time zone the value keeps its unit; with one it is micros since the epoch
            let unit = *unit;
            let convert = move |v: i64| match zone {
                Some(_) => micros(v, unit).map(Timestamp),
                None => Some(Timestamp(v)),
            };
            match unit {
                TimeUnit::Second => primitive::<TimestampSecondType, Timestamp>(array, ty, convert)?,
                TimeUnit::Millisecond => primitive::<TimestampMillisecondType, Timestamp>(array, ty, convert)?,
                TimeUnit::Microsecond => primitive::<TimestampMicrosecondType, Timestamp>(array, ty, convert)?,
                TimeUnit::Nanosecond => primitive::<TimestampNanosecondType, Timestamp>(array, ty, convert)?,
            }
        }
        DataType::Interval(IntervalUnit::YearMonth) => {
            primitive::<IntervalYearMonthType, Interval>(array, ty, |months| {
                Some(Interval {
                    months,
                    days: 0,
                    micros: 0,
                })
            })?
        }
        DataType::Interval(IntervalUnit::DayTime) => primitive::<IntervalDayTimeType, Interval>(array, ty, |v| {
            Some(Interval {
                months: 0,
                days: v.days,
                micros: i64::from(v.milliseconds) * 1_000,
            })
        })?,
        DataType::Interval(IntervalUnit::MonthDayNano) => {
            primitive::<IntervalMonthDayNanoType, Interval>(array, ty, |v| {
                Some(Interval {
                    months: v.months,
                    days: v.days,
                    micros: v.nanoseconds.div_euclid(1_000),
                })
            })?
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => bytes_vector(array, ty)?,
        DataType::Dictionary(_, values) => {
            // the dictionary's values, one per row: `ArrowToDuckDB` of a dictionary column
            let plain = arrow::compute::cast(array, values)
                .map_err(|error| Error::new(ErrorKind::Conversion, error.to_string()))?;
            column_vector(&plain, ty)?
        }
        other => return Err(unsupported(other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, record_batches};
    use std::sync::Arc;

    /// What `query` gives back through Arrow and in again is what it gave: every type both ways read.
    #[test]
    fn batches_read_back_as_they_were_written() {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let query = "SELECT \
            CASE WHEN i % 7 = 0 THEN NULL ELSE i % 2 = 0 END AS b, (i % 100)::TINYINT AS ti, i::SMALLINT AS si, \
            CASE WHEN i % 5 = 0 THEN NULL ELSE i END::INTEGER AS ii, (i * 1000000007)::BIGINT AS bi, \
            (i % 200)::UTINYINT AS ut, i::USMALLINT AS us, i::UINTEGER AS ui, i::UBIGINT AS ub, \
            i / 3::FLOAT AS f, i / 7::DOUBLE AS d, (i / 100)::DECIMAL(4, 2) AS d4, (i / 100)::DECIMAL(9, 3) AS d9, \
            (i / 100)::DECIMAL(18, 4) AS d18, (i / 100)::DECIMAL(38, 10) AS d38, DATE '2020-01-01' + i::INTEGER AS dt, \
            TIME '00:00:00' + INTERVAL (i) SECOND AS tm, TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE AS ts, \
            (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_S AS tss, \
            (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_MS AS tsm, \
            (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMP_NS AS tsn, \
            (TIMESTAMP '2020-01-01' + INTERVAL (i) MINUTE)::TIMESTAMPTZ AS tz, \
            INTERVAL (i) DAY + INTERVAL (i % 13) MONTH + INTERVAL (i) MICROSECOND AS iv, \
            CASE WHEN i % 3 = 0 THEN NULL ELSE 'row ' || i || repeat('x', (i % 20)::INTEGER) END AS s, \
            ('\\x' || lpad(to_hex(i % 256), 2, '0'))::BLOB AS bl \
            FROM range(5000) t(i)";
        let result = connection.query(query).unwrap();
        let batches = record_batches(&result, 3000).unwrap();
        let mut chunks = Vec::new();
        for batch in &batches {
            chunks.extend(arrow_chunks(batch).unwrap());
        }
        let types = batches[0]
            .schema()
            .fields()
            .iter()
            .map(|field| arrow_logical_type(field.data_type()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(types, result.types);
        connection
            .query(&format!("CREATE TABLE back AS {query} LIMIT 0"))
            .unwrap();
        connection
            .append_query(
                "INSERT INTO back SELECT * FROM appended_data",
                "appended_data",
                result.names.clone(),
                types,
                chunks,
            )
            .unwrap();
        let differ = connection
            .query(&format!(
                "SELECT count(*) FROM (({query}) EXCEPT ALL (SELECT * FROM back))"
            ))
            .unwrap();
        assert_eq!(differ.value(0, 0).try_to_string().unwrap(), "0");
        let count = connection
            .query("SELECT count(*), count(s), count(ii) FROM back")
            .unwrap();
        assert_eq!(count.value(0, 0).try_to_string().unwrap(), "5000");
        assert_eq!(count.value(1, 0).try_to_string().unwrap(), "3333");
        assert_eq!(count.value(2, 0).try_to_string().unwrap(), "4000");
    }

    #[test]
    fn dictionaries_read_as_their_values_and_other_units_convert() {
        use arrow::array::{DictionaryArray, Int64Array, Time32MillisecondArray, TimestampNanosecondArray};
        use arrow::datatypes::{Field, Schema};
        let words: DictionaryArray<Int32Type> = vec![Some("a"), None, Some("b"), Some("a")].into_iter().collect();
        let zoned = TimestampNanosecondArray::from(vec![1_500_000_000_123_456_789, 0, -1, 7]).with_timezone("+02:00");
        let times = Time32MillisecondArray::from(vec![1_500, 0, 86_399_999, 1]);
        let ids = Int64Array::from(vec![1, 2, 3, 4]);
        let schema = Schema::new(vec![
            Field::new("w", words.data_type().clone(), true),
            Field::new("z", zoned.data_type().clone(), true),
            Field::new("t", times.data_type().clone(), true),
            Field::new("id", DataType::Int64, true),
        ]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(words), Arc::new(zoned), Arc::new(times), Arc::new(ids)],
        )
        .unwrap();
        let chunks = arrow_chunks(&batch).unwrap();
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t (w VARCHAR, z TIMESTAMPTZ, t TIME, id BIGINT)")
            .unwrap();
        let types = vec![
            LogicalType::VARCHAR,
            LogicalType::new(LogicalTypeId::TimestampTz),
            LogicalType::TIME,
            LogicalType::BIGINT,
        ];
        connection
            .append_query(
                "INSERT INTO t SELECT * FROM appended_data",
                "appended_data",
                vec!["w".into(), "z".into(), "t".into(), "id".into()],
                types,
                chunks,
            )
            .unwrap();
        let result = connection
            .query("SELECT coalesce(w, '-') || ' ' || z || ' ' || t FROM t ORDER BY id")
            .unwrap();
        let rows: Vec<String> = (0..4)
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        assert_eq!(
            rows,
            [
                "a 2017-07-14 02:40:00.123456+00 00:00:01.5",
                "- 1970-01-01 00:00:00+00 00:00:00",
                "b 1969-12-31 23:59:59.999999+00 23:59:59.999",
                "a 1970-01-01 00:00:00+00 00:00:00.001",
            ]
        );
    }

    #[test]
    fn nested_types_are_refused() {
        let ty = DataType::List(Arc::new(arrow::datatypes::Field::new("l", DataType::Int32, true)));
        let error = arrow_logical_type(&ty).unwrap_err();
        assert!(error.to_string().contains("can not be read yet"), "{error}");
    }
}
