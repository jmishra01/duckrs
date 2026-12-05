//! Arrow across the Python boundary, through `pyo3-arrow` (the Arrow C data and stream interfaces in PyCapsules):
//! results out to pyarrow, pandas and Polars, and Python dataframes in, read by name through a replacement scan.

use pintail::arrow::compute::concat_batches;
use pintail::arrow::datatypes::SchemaRef;
use pintail::arrow::error::ArrowError;
use pintail::arrow::record_batch::{RecordBatch, RecordBatchIterator, RecordBatchReader};
use pintail::{DataChunk, Error, ErrorKind, LogicalType};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_arrow::input::AnyRecordBatch;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::lock;

/// `batches`, of `schema`, joined into batches of `rows` rows (the last may have fewer). A result is kept in
/// batches of a chunk each; Arrow consumers do better with fewer, larger ones.
pub fn rechunk(schema: &SchemaRef, batches: Vec<RecordBatch>, rows: usize) -> Result<Vec<RecordBatch>, ArrowError> {
    let rows = rows.max(1);
    let mut out = Vec::new();
    let mut pending: Vec<RecordBatch> = Vec::new();
    let mut pending_rows = 0;
    for batch in batches {
        let mut start = 0;
        while start < batch.num_rows() {
            let take = (rows - pending_rows).min(batch.num_rows() - start);
            pending.push(batch.slice(start, take));
            pending_rows += take;
            start += take;
            if pending_rows == rows {
                out.push(concat_batches(schema, &pending)?);
                pending.clear();
                pending_rows = 0;
            }
        }
    }
    if pending_rows > 0 || out.is_empty() {
        out.push(concat_batches(schema, &pending)?);
    }
    Ok(out)
}

/// A reader over `batches`, for `pyo3-arrow` to export.
pub fn reader(schema: SchemaRef, batches: Vec<RecordBatch>) -> Box<dyn RecordBatchReader + Send> {
    Box::new(RecordBatchIterator::new(batches.into_iter().map(Ok), schema))
}

/// What a connection's replacement scan looks names up in: the objects `register` named, and the Python frame that
/// called `execute`, for the statement it runs.
#[derive(Default)]
pub struct ScanState {
    pub registered: Mutex<HashMap<String, Py<PyAny>>>,
    pub frame: Mutex<Option<Py<PyAny>>>,
}

/// The rows a replacement scan reads in place of a table: column names, types and chunks.
type Rows = (Vec<String>, Vec<LogicalType>, Arc<Vec<DataChunk>>);

impl ScanState {
    /// The replacement scan for `name`: the rows of the Arrow-compatible Python object of that name, if there is
    /// one. It runs while the binder runs, which is without the GIL, so it takes the GIL to look.
    pub fn scan(&self, name: &str) -> Option<pintail::Result<Rows>> {
        let batches = Python::attach(|py| -> Option<PyResult<(SchemaRef, Vec<RecordBatch>)>> {
            let object = self.lookup(py, name)?;
            Some(read(py, &object))
        })?;
        let (schema, batches) = match batches {
            Ok(read) => read,
            Err(e) => {
                let message = Python::attach(|py| e.value(py).to_string());
                return Some(Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("Could not read Python object \"{name}\" as Arrow: {message}"),
                )));
            }
        };
        Some(rows(&schema, &batches))
    }

    /// The Python object `name` stands for: one `register` named (in any case), else a local, then a global, of
    /// the calling frame, if it can be read as Arrow.
    fn lookup<'py>(&self, py: Python<'py>, name: &str) -> Option<Bound<'py, PyAny>> {
        if let Some(object) = lock(&self.registered).get(&name.to_lowercase()) {
            return Some(object.bind(py).clone());
        }
        let frame = lock(&self.frame).as_ref()?.bind(py).clone();
        for scope in ["f_locals", "f_globals"] {
            let Ok(variables) = frame.getattr(scope) else {
                continue;
            };
            if let Ok(object) = variables.get_item(name)
                && readable(&object)
            {
                return Some(object);
            }
        }
        None
    }
}

/// Whether `object` is something the scan reads: anything with an Arrow PyCapsule method (pyarrow tables, batches
/// and readers, Polars and recent pandas frames), a pandas DataFrame, or a Polars LazyFrame.
fn readable(object: &Bound<'_, PyAny>) -> bool {
    if object.hasattr("__arrow_c_stream__").unwrap_or(false) || object.hasattr("__arrow_c_array__").unwrap_or(false) {
        return true;
    }
    matches!(
        class_path(object).as_ref().map(|(p, n)| (p.as_str(), n.as_str())),
        Some(("pandas", "DataFrame") | ("polars", "LazyFrame"))
    )
}

/// The top-level package and the name of `object`'s class.
fn class_path(object: &Bound<'_, PyAny>) -> Option<(String, String)> {
    let class = object.get_type();
    let module: String = class.getattr("__module__").ok()?.extract().ok()?;
    let name: String = class.getattr("__name__").ok()?.extract().ok()?;
    let package = module.split('.').next().unwrap_or_default().to_owned();
    Some((package, name))
}

/// All the record batches of `object`.
pub fn read(py: Python<'_>, object: &Bound<'_, PyAny>) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
    let mut object = object.clone();
    match class_path(&object) {
        Some((package, name)) if package == "polars" && name == "LazyFrame" => {
            object = object.call_method0("collect")?;
        }
        Some((package, name))
            if package == "pandas" && name == "DataFrame" && !object.hasattr("__arrow_c_stream__")? =>
        {
            let kwargs = PyDict::new(py);
            kwargs.set_item("preserve_index", false)?;
            object = py
                .import("pyarrow")?
                .getattr("Table")?
                .call_method("from_pandas", (object,), Some(&kwargs))?;
        }
        _ => {}
    }
    let reader = object.extract::<AnyRecordBatch>()?.into_reader()?;
    let schema = reader.schema();
    let batches = reader
        .collect::<Result<Vec<_>, ArrowError>>()
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok((schema, batches))
}

/// Record batches as the rows a replacement scan gives.
fn rows(schema: &SchemaRef, batches: &[RecordBatch]) -> pintail::Result<Rows> {
    let names = schema.fields().iter().map(|f| f.name().clone()).collect();
    let types = schema
        .fields()
        .iter()
        .map(|f| pintail::arrow_logical_type(f.data_type()))
        .collect::<pintail::Result<Vec<_>>>()?;
    let mut chunks = Vec::new();
    for batch in batches {
        chunks.extend(pintail::arrow_chunks(batch)?);
    }
    Ok((names, types, Arc::new(chunks)))
}

#[cfg(test)]
mod tests {
    use super::rechunk;
    use pintail::arrow::array::{ArrayRef, Int32Array};
    use pintail::arrow::datatypes::{DataType, Field, Schema};
    use pintail::arrow::record_batch::RecordBatch;
    use std::sync::Arc;

    #[test]
    fn rechunks() {
        let schema = Arc::new(Schema::new(vec![Field::new("i", DataType::Int32, false)]));
        let batch = |range: std::ops::Range<i32>| {
            let column: ArrayRef = Arc::new(Int32Array::from_iter_values(range));
            RecordBatch::try_new(schema.clone(), vec![column]).unwrap()
        };
        let out = rechunk(&schema, vec![batch(0..3), batch(3..7), batch(7..8)], 3).unwrap();
        assert_eq!(out.iter().map(RecordBatch::num_rows).collect::<Vec<_>>(), [3, 3, 2]);
        let empty = rechunk(&schema, vec![], 3).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].num_rows(), 0);
    }
}
