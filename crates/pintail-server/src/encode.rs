//! PintailDB types, rows and errors as the Postgres wire protocol carries them.
//!
//! Booleans, integers, floats, VARCHAR and BLOB go as their Postgres types, read straight from the chunk's typed
//! vectors. Every other type goes as `text`, the way PintailDB prints it; their own Postgres types come later.

use pgwire::api::Type;
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldInfo};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::data::DataRow;
use pintail::{DataChunk, ErrorKind, LogicalType, LogicalTypeId, Value};
use std::sync::Arc;

/// How a column's values are read and sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    F32,
    F64,
    Text,
    Bytes,
    /// any other type, as its text
    Other,
}

fn kind(ty: &LogicalType) -> Kind {
    use LogicalTypeId::*;
    match ty.id() {
        Boolean => Kind::Bool,
        TinyInt => Kind::I8,
        SmallInt => Kind::I16,
        Integer => Kind::I32,
        BigInt => Kind::I64,
        UTinyInt => Kind::U8,
        USmallInt => Kind::U16,
        UInteger => Kind::U32,
        Float => Kind::F32,
        Double => Kind::F64,
        Varchar => Kind::Text,
        Blob => Kind::Bytes,
        _ => Kind::Other,
    }
}

/// The Postgres type a column of `ty` is sent as.
pub fn pg_type(ty: &LogicalType) -> Type {
    match kind(ty) {
        Kind::Bool => Type::BOOL,
        Kind::I8 | Kind::I16 | Kind::U8 => Type::INT2,
        Kind::I32 | Kind::U16 => Type::INT4,
        Kind::I64 | Kind::U32 => Type::INT8,
        Kind::F32 => Type::FLOAT4,
        Kind::F64 => Type::FLOAT8,
        Kind::Text => Type::VARCHAR,
        Kind::Bytes => Type::BYTEA,
        Kind::Other => Type::TEXT,
    }
}

/// The row description of a result.
pub fn fields(names: &[String], types: &[LogicalType], format: &Format) -> Vec<FieldInfo> {
    names
        .iter()
        .zip(types)
        .enumerate()
        .map(|(index, (name, ty))| FieldInfo::new(name.clone(), None, None, pg_type(ty), format.format_for(index)))
        .collect()
}

/// The rows of `chunk` as `DataRow` messages of `schema`.
pub fn rows(chunk: &mut DataChunk, schema: &Arc<Vec<FieldInfo>>) -> PgWireResult<Vec<DataRow>> {
    chunk.flatten();
    let kinds: Vec<Kind> = chunk
        .columns()
        .iter()
        .map(|column| kind(column.logical_type()))
        .collect();
    let mut encoder = DataRowEncoder::new(schema.clone());
    let mut rows = Vec::with_capacity(chunk.len());
    for row in 0..chunk.len() {
        for (index, kind) in kinds.iter().enumerate() {
            let column = chunk.column(index);
            if !column.is_valid(row) {
                encoder.encode_field(&None::<i32>)?;
                continue;
            }
            match kind {
                Kind::Bool => encoder.encode_field(&column.data::<bool>()[row])?,
                Kind::I8 => encoder.encode_field(&i16::from(column.data::<i8>()[row]))?,
                Kind::I16 => encoder.encode_field(&column.data::<i16>()[row])?,
                Kind::I32 => encoder.encode_field(&column.data::<i32>()[row])?,
                Kind::I64 => encoder.encode_field(&column.data::<i64>()[row])?,
                Kind::U8 => encoder.encode_field(&i16::from(column.data::<u8>()[row]))?,
                Kind::U16 => encoder.encode_field(&i32::from(column.data::<u16>()[row]))?,
                Kind::U32 => encoder.encode_field(&i64::from(column.data::<u32>()[row]))?,
                Kind::F32 => encoder.encode_field(&column.data::<f32>()[row])?,
                Kind::F64 => encoder.encode_field(&column.data::<f64>()[row])?,
                Kind::Text => {
                    let bytes = column.str_at(row).unwrap_or_default();
                    encoder.encode_field(&String::from_utf8_lossy(bytes).as_ref())?;
                }
                Kind::Bytes => encoder.encode_field(&column.str_at(row).unwrap_or_default())?,
                // the types sent as text are read a value at a time, as their text needs the value
                Kind::Other => encoder.encode_field(&text_of(&chunk.get_value(index, row)).as_str())?,
            }
        }
        rows.push(encoder.take_row());
    }
    Ok(rows)
}

fn text_of(value: &Value) -> String {
    value.try_to_string().unwrap_or_default()
}

/// The Postgres type of a parameter of type `ty`: one the client can send. Types sent as text take their text.
pub fn parameter_type(ty: Option<&LogicalType>) -> Type {
    match ty {
        Some(ty) if kind(ty) != Kind::Other => pg_type(ty),
        _ => Type::TEXT,
    }
}

/// The values of a portal's parameters, decoded by the types of its statement.
pub fn parameters<S: Clone>(portal: &Portal<S>, types: &[Type]) -> PgWireResult<Vec<Value>> {
    (0..portal.parameter_len())
        .map(|index| {
            let ty = portal
                .statement
                .parameter_types
                .get(index)
                .cloned()
                .flatten()
                .or_else(|| types.get(index).cloned())
                .unwrap_or(Type::TEXT);
            parameter(portal, index, &ty)
        })
        .collect()
}

fn parameter<S: Clone>(portal: &Portal<S>, index: usize, ty: &Type) -> PgWireResult<Value> {
    let null = || Value::null(LogicalType::SQLNULL);
    Ok(match *ty {
        Type::BOOL => portal.parameter::<bool>(index, ty)?.map_or_else(null, Value::boolean),
        Type::INT2 => portal.parameter::<i16>(index, ty)?.map_or_else(null, Value::smallint),
        Type::INT4 => portal.parameter::<i32>(index, ty)?.map_or_else(null, Value::integer),
        Type::INT8 => portal.parameter::<i64>(index, ty)?.map_or_else(null, Value::bigint),
        Type::FLOAT4 => portal.parameter::<f32>(index, ty)?.map_or_else(null, Value::float),
        Type::FLOAT8 => portal.parameter::<f64>(index, ty)?.map_or_else(null, Value::double),
        Type::BYTEA => portal.parameter::<Vec<u8>>(index, ty)?.map_or_else(null, Value::blob),
        // text, and any type the client names that is not one of the above: its text, which PintailDB casts to the
        // parameter's type
        _ => portal
            .parameter::<String>(index, &Type::TEXT)?
            .map_or_else(null, Value::varchar),
    })
}

/// The SQLSTATE of a PintailDB error, as close as Postgres has one.
pub fn sqlstate(kind: ErrorKind) -> &'static str {
    use ErrorKind::*;
    match kind {
        Parser | Syntax => "42601",
        Catalog => "42P01",
        Binder => "42703",
        MismatchType | InvalidType | UnknownType => "42804",
        Conversion => "22P02",
        OutOfRange | Decimal => "22003",
        DivideByZero => "22012",
        Constraint => "23000",
        Transaction => "25000",
        Serialization => "40001",
        Interrupt => "57014",
        OutOfMemory => "53200",
        Permission => "42501",
        NotImplemented => "0A000",
        InvalidInput | Invalid | ParameterNotResolved | ParameterNotAllowed => "22023",
        Io => "58030",
        Settings | InvalidConfiguration => "F0000",
        _ => "XX000",
    }
}

/// A PintailDB error as the client sees it.
pub fn error(error: &pintail::Error) -> PgWireError {
    PgWireError::UserError(Box::new(error_info(error)))
}

pub fn error_info(error: &pintail::Error) -> ErrorInfo {
    ErrorInfo::new("ERROR".to_string(), sqlstate(error.kind).to_string(), error.to_string())
}

/// An error of the server, not of a query.
pub fn server_error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "FATAL".to_string(),
        code.to_string(),
        message.into(),
    )))
}

/// An error of one query that the server, not PintailDB, raises, such as waiting too long for its turn; the session
/// goes on.
pub fn query_error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".to_string(),
        code.to_string(),
        message.into(),
    )))
}

/// Text format for every column, as the simple query protocol sends.
pub fn text_format() -> Format {
    Format::UnifiedText
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_map_to_postgres() {
        assert_eq!(pg_type(&LogicalType::BIGINT), Type::INT8);
        assert_eq!(pg_type(&LogicalType::INTEGER), Type::INT4);
        assert_eq!(pg_type(&LogicalType::DATE), Type::TEXT);
        assert_eq!(parameter_type(Some(&LogicalType::DATE)), Type::TEXT);
        assert_eq!(parameter_type(None), Type::TEXT);
    }

    #[test]
    fn errors_get_their_sqlstate() {
        assert_eq!(sqlstate(ErrorKind::Interrupt), "57014");
        assert_eq!(sqlstate(ErrorKind::Catalog), "42P01");
        assert_eq!(sqlstate(ErrorKind::Fatal), "XX000");
    }
}
