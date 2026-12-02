// Ported from duckdb/extension/parquet/column_reader.cpp (`ColumnReader::Plain` into the result vector) and
// duckdb/src/function/table/arrow_conversion.cpp (`ColumnArrowToDuckDB`) @ rust-port-baseline
//
//! Whole columns of an Arrow batch into vectors, for the types whose values are the same in both: the numbers,
//! BOOLEAN, DATE, TIMESTAMP in microseconds, DECIMAL and VARCHAR. C++ decodes the pages of a Parquet file into
//! its vectors directly; here the `parquet` crate decodes them into Arrow arrays, and these copy an array's
//! values at once where `parquet::array_value` would make a `Value` of each row. What is not here (nested
//! types, the other temporal units, strings that may not be UTF-8 and need repairing) stays with `array_value`.

use arrow::array::{Array, AsArray, GenericStringArray, OffsetSizeTrait};
use arrow::datatypes::{self as adt, DataType, TimeUnit};
use pintail_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintail_common::vector::Vector;

/// The first `count` rows of `array` as a flat vector of `ty`, or `None` for a column `array_value` has to read:
/// `ty` is the type the values of the array have as they are, which is the type `array_value` gives them.
pub(super) fn typed_vector(array: &dyn Array, ty: &LogicalType, count: usize) -> Option<Vector> {
    if array.len() != count {
        return None;
    }
    macro_rules! copy {
        ($arrow:ty, $native:ty) => {{
            let mut vector = Vector::new(ty.clone(), count);
            vector.data_mut::<$native>()[..count].copy_from_slice(&array.as_primitive::<$arrow>().values()[..count]);
            vector
        }};
    }
    macro_rules! unscaled {
        ($arrow:ty) => {{
            let values = &array.as_primitive::<$arrow>().values()[..count];
            let mut vector = Vector::new(ty.clone(), count);
            // `ParquetDecimalUtils::ReadDecimalValue`: a value with more digits than the column's precision is
            // kept as it is, in the column's physical type
            match ty.physical_type() {
                PhysicalType::Int16 => {
                    for (out, value) in vector.data_mut::<i16>().iter_mut().zip(values) {
                        *out = *value as i16;
                    }
                }
                PhysicalType::Int32 => {
                    for (out, value) in vector.data_mut::<i32>().iter_mut().zip(values) {
                        *out = *value as i32;
                    }
                }
                PhysicalType::Int64 => {
                    for (out, value) in vector.data_mut::<i64>().iter_mut().zip(values) {
                        *out = *value as i64;
                    }
                }
                PhysicalType::Int128 => {
                    for (out, value) in vector.data_mut::<i128>().iter_mut().zip(values) {
                        *out = i128::from(*value);
                    }
                }
                _ => return None,
            }
            vector
        }};
    }
    let id = ty.id();
    let mut vector = match array.data_type() {
        DataType::Boolean if id == LogicalTypeId::Boolean => {
            let mut vector = Vector::new(ty.clone(), count);
            for (out, value) in vector
                .data_mut::<bool>()
                .iter_mut()
                .zip(array.as_boolean().values().iter())
            {
                *out = value;
            }
            vector
        }
        DataType::Int8 if id == LogicalTypeId::TinyInt => copy!(adt::Int8Type, i8),
        DataType::Int16 if id == LogicalTypeId::SmallInt => copy!(adt::Int16Type, i16),
        DataType::Int32 if id == LogicalTypeId::Integer => copy!(adt::Int32Type, i32),
        DataType::Int64 if id == LogicalTypeId::BigInt => copy!(adt::Int64Type, i64),
        DataType::UInt8 if id == LogicalTypeId::UTinyInt => copy!(adt::UInt8Type, u8),
        DataType::UInt16 if id == LogicalTypeId::USmallInt => copy!(adt::UInt16Type, u16),
        DataType::UInt32 if id == LogicalTypeId::UInteger => copy!(adt::UInt32Type, u32),
        DataType::UInt64 if id == LogicalTypeId::UBigInt => copy!(adt::UInt64Type, u64),
        DataType::Float32 if id == LogicalTypeId::Float => copy!(adt::Float32Type, f32),
        DataType::Float64 if id == LogicalTypeId::Double => copy!(adt::Float64Type, f64),
        DataType::Date32 if id == LogicalTypeId::Date => copy!(adt::Date32Type, i32),
        // `timestamp_value` of microseconds: the value as it is, infinities included
        DataType::Timestamp(TimeUnit::Microsecond, _)
            if matches!(id, LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz) =>
        {
            copy!(adt::TimestampMicrosecondType, i64)
        }
        DataType::Decimal32(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal32Type),
        DataType::Decimal64(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal64Type),
        DataType::Decimal128(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal128Type),
        // a string read as bytes (to repair what is not UTF-8) stays with `array_value`, and so does a column with
        // a string that is not UTF-8, for its error: the reader does not check every encoding
        DataType::Utf8 if id == LogicalTypeId::Varchar => {
            let (bytes, ends) = offset_strings(array.as_string::<i32>(), count)?;
            let mut vector = Vector::new(ty.clone(), count);
            if count > 0 {
                vector.set_strs_owned(bytes, &ends);
            }
            vector
        }
        DataType::LargeUtf8 if id == LogicalTypeId::Varchar => {
            let (bytes, ends) = offset_strings(array.as_string::<i64>(), count)?;
            let mut vector = Vector::new(ty.clone(), count);
            if count > 0 {
                vector.set_strs_owned(bytes, &ends);
            }
            vector
        }
        DataType::Utf8View if id == LogicalTypeId::Varchar => {
            let views = array.as_string_view().clone().to_binary_view();
            let valid = |row: usize| views.is_null(row) || std::str::from_utf8(views.value(row)).is_ok();
            if !(0..count).all(valid) {
                return None;
            }
            let mut vector = Vector::new(ty.clone(), count);
            vector.set_strs((0..count).map(|row| views.value(row)));
            vector
        }
        _ => return None,
    };
    if let Some(nulls) = array.nulls().filter(|nulls| nulls.null_count() > 0) {
        let validity = vector.validity_mut();
        for row in (0..count).filter(|row| nulls.is_null(*row)) {
            validity.set_invalid(row);
        }
    }
    Some(vector)
}

/// The strings of rows `0..count` as their bytes one after the other and where each ends, if those that are not
/// NULL are UTF-8: what `Vector::set_strs_owned` takes, so that a column's strings are copied once, all together,
/// and not one at a time into the vector's string buffer.
fn offset_strings<O: OffsetSizeTrait>(strings: &GenericStringArray<O>, count: usize) -> Option<(Vec<u8>, Vec<usize>)> {
    let offsets = strings.value_offsets();
    let data = strings.value_data();
    let start = offsets[0].as_usize();
    let all = data.get(start..offsets[count].as_usize())?;
    let mut ends = Vec::with_capacity(count);
    let mut last = start;
    for offset in &offsets[1..=count] {
        let end = offset.as_usize();
        // an array is made with its offsets in order; one that is not goes to `array_value`
        if end < last || end - start > all.len() {
            return None;
        }
        ends.push(end - start);
        last = end;
    }
    // text of only ASCII, which most is, needs no look at each string
    let valid = all.is_ascii()
        || (0..count).all(|row| {
            let from = if row == 0 { 0 } else { ends[row - 1] };
            strings.is_null(row) || std::str::from_utf8(&all[from..ends[row]]).is_ok()
        });
    valid.then(|| (all.to_vec(), ends))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::parquet::field_value;
    use arrow::array::{
        ArrayRef, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array, Int8Array, Int16Array,
        Int32Array, Int64Array, LargeStringArray, StringArray, StringViewArray, TimestampMicrosecondArray,
        TimestampMillisecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };
    use std::sync::Arc;

    /// The typed vector of `array` has the values `array_value` gives its rows.
    fn same_as_values(array: ArrayRef, ty: LogicalType) {
        let count = array.len();
        let typed = typed_vector(&array, &ty, count).unwrap_or_else(|| panic!("{ty} is read typed"));
        assert_eq!(typed.logical_type(), &ty);
        for row in 0..count {
            let expected = field_value(&array, row, &ty).expect("the value of a row");
            assert_eq!(typed.get_value(row), expected, "row {row} of {ty}");
        }
    }

    #[test]
    fn numbers_and_booleans() {
        same_as_values(
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
            LogicalType::BOOLEAN,
        );
        same_as_values(
            Arc::new(Int8Array::from(vec![Some(i8::MIN), None, Some(7)])),
            LogicalType::TINYINT,
        );
        same_as_values(
            Arc::new(Int16Array::from(vec![Some(i16::MAX), None, Some(-7)])),
            LogicalType::SMALLINT,
        );
        same_as_values(
            Arc::new(Int32Array::from(vec![Some(i32::MIN), None, Some(7)])),
            LogicalType::INTEGER,
        );
        same_as_values(
            Arc::new(Int64Array::from(vec![Some(i64::MAX), None, Some(-7)])),
            LogicalType::BIGINT,
        );
        same_as_values(
            Arc::new(UInt8Array::from(vec![Some(u8::MAX), None, Some(7)])),
            LogicalType::UTINYINT,
        );
        same_as_values(
            Arc::new(UInt16Array::from(vec![Some(u16::MAX), None, Some(7)])),
            LogicalType::USMALLINT,
        );
        same_as_values(
            Arc::new(UInt32Array::from(vec![Some(u32::MAX), None, Some(7)])),
            LogicalType::UINTEGER,
        );
        same_as_values(
            Arc::new(UInt64Array::from(vec![Some(u64::MAX), None, Some(7)])),
            LogicalType::UBIGINT,
        );
        same_as_values(
            Arc::new(Float32Array::from(vec![Some(1.5), None, Some(f32::INFINITY)])),
            LogicalType::FLOAT,
        );
        same_as_values(
            Arc::new(Float64Array::from(vec![Some(-0.0), None, Some(2.25)])),
            LogicalType::DOUBLE,
        );
    }

    #[test]
    fn dates_and_timestamps() {
        same_as_values(
            Arc::new(Date32Array::from(vec![Some(0), None, Some(-719_162)])),
            LogicalType::DATE,
        );
        let micros = vec![Some(1_700_000_000_000_000), None, Some(i64::MAX), Some(-i64::MAX)];
        same_as_values(
            Arc::new(TimestampMicrosecondArray::from(micros.clone())),
            LogicalType::TIMESTAMP,
        );
        same_as_values(
            Arc::new(TimestampMicrosecondArray::from(micros).with_timezone("UTC")),
            LogicalType::new(LogicalTypeId::TimestampTz),
        );
    }

    #[test]
    fn decimals_of_every_width() {
        for (precision, scale) in [(4u8, 2i8), (9, 2), (15, 2), (18, 4), (38, 10)] {
            let array = Decimal128Array::from(vec![Some(12345), None, Some(-1), Some(0)])
                .with_precision_and_scale(precision, scale)
                .expect("a decimal type");
            same_as_values(Arc::new(array), LogicalType::decimal(precision, scale as u8));
        }
    }

    #[test]
    fn strings() {
        let values = vec![
            Some("short"),
            None,
            Some("a string longer than twelve bytes"),
            Some(""),
            Some("ünïcödé"),
        ];
        same_as_values(Arc::new(StringArray::from(values.clone())), LogicalType::VARCHAR);
        same_as_values(Arc::new(LargeStringArray::from(values.clone())), LogicalType::VARCHAR);
        same_as_values(Arc::new(StringViewArray::from(values)), LogicalType::VARCHAR);
    }

    #[test]
    fn a_slice_of_an_array() {
        let array: ArrayRef = Arc::new(Int64Array::from(vec![Some(1), None, Some(3), Some(4), None]));
        same_as_values(array.slice(1, 3), LogicalType::BIGINT);
        let strings: ArrayRef = Arc::new(StringArray::from(vec![Some("a"), None, Some("c"), Some("d")]));
        same_as_values(strings.slice(1, 2), LogicalType::VARCHAR);
        let flags: ArrayRef = Arc::new(BooleanArray::from(vec![Some(true), None, Some(false), Some(true)]));
        same_as_values(flags.slice(1, 3), LogicalType::BOOLEAN);
    }

    #[test]
    fn other_columns_stay_with_values() {
        // not the type the values have as they are
        let ints: ArrayRef = Arc::new(Int32Array::from(vec![1, 2]));
        assert!(typed_vector(&ints, &LogicalType::DATE, 2).is_none());
        // milliseconds are scaled, with a range check
        let millis: ArrayRef = Arc::new(TimestampMillisecondArray::from(vec![1, 2]));
        assert!(typed_vector(&millis, &LogicalType::TIMESTAMP, 2).is_none());
        // fewer rows than the array has
        assert!(typed_vector(&ints, &LogicalType::INTEGER, 1).is_none());
    }
}
