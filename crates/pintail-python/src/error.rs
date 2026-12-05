//! Engine errors as the Python exceptions of `pintail.exceptions` (PEP 249 classes and the engine's own, which
//! derive from them).

use pintail::{Error, ErrorKind};
use pyo3::prelude::*;

/// The class of `pintail.exceptions` that an error of `kind` raises.
fn class_name(kind: ErrorKind) -> &'static str {
    use ErrorKind::*;
    match kind {
        Catalog => "CatalogException",
        Binder => "BinderException",
        Parser | Syntax => "ParserException",
        Constraint | Index => "ConstraintException",
        Conversion | MismatchType | InvalidType | UnknownType => "ConversionException",
        OutOfRange | Decimal | ObjectSize => "OutOfRangeException",
        DivideByZero => "DivideByZeroException",
        InvalidInput | ParameterNotResolved | ParameterNotAllowed => "InvalidInputException",
        Transaction => "TransactionException",
        Io | Http => "IOException",
        Interrupt => "InterruptException",
        NotImplemented => "NotImplementedException",
        OutOfMemory => "OutOfMemoryException",
        Permission => "PermissionException",
        Dependency => "DependencyException",
        Sequence => "SequenceException",
        Settings | InvalidConfiguration => "InvalidInputException",
        Serialization | DataCorruption => "SerializationException",
        Internal | Fatal | NullPointer => "InternalException",
        _ => "DatabaseError",
    }
}

/// Raises the exception of `pintail.exceptions` named `class` with `message`.
pub fn raise(py: Python<'_>, class: &str, message: impl Into<String>) -> PyErr {
    let message = message.into();
    let made = (|| -> PyResult<PyErr> {
        let class = py.import("pintail.exceptions")?.getattr(class)?;
        Ok(PyErr::from_value(class.call1((message.clone(),))?))
    })();
    made.unwrap_or_else(|e| e)
}

/// An engine error as its Python exception. With the query, the message points at where in it the error is.
pub fn engine(py: Python<'_>, error: &Error, query: Option<&str>) -> PyErr {
    let message = match query {
        Some(query) => pintail::with_error_location(error, query).to_string(),
        None => error.to_string(),
    };
    raise(py, class_name(error.kind), message)
}

/// `ProgrammingError`: the API used wrongly (a closed connection, no result to fetch).
pub fn programming(py: Python<'_>, message: impl Into<String>) -> PyErr {
    raise(py, "ProgrammingError", message)
}

/// `NotSupportedError`: a Python value that has no SQL type.
pub fn not_supported(py: Python<'_>, message: impl Into<String>) -> PyErr {
    raise(py, "NotSupportedError", message)
}
