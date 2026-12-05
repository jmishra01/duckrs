//! What the page needs around a cell's result: the catalog for the schema tree and autocomplete, a cell's plan, and
//! its whole result written to a file to download.
//!
//! The catalog is read on a connection of its own, so reading it never closes the result a cell has open; it shows
//! what every connection sees (not the kernel's temporary tables). The plan and the export run on the kernel, in the
//! notebook's session, and take the cell's last statement: the cell has run, so the statements before it have done
//! their work.

use crate::kernel::{Failure, Kernel};
use pintail::arrow::array::{Array, RecordBatch, StringArray};
use pintail::{Database, Error, ErrorKind};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Serialize, Debug)]
pub struct Schema {
    pub tables: Vec<Table>,
    /// the names of the functions, for autocomplete
    pub functions: Vec<String>,
}

#[derive(Serialize, Debug)]
pub struct Table {
    pub database: String,
    pub schema: String,
    pub name: String,
    pub view: bool,
    pub columns: Vec<Column>,
}

#[derive(Serialize, Debug)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

/// The tables and views of every attached database, with their columns, and the function names.
pub fn schema(database: &Database) -> pintail::Result<Schema> {
    let mut connection = database.connect()?;
    let text = |result: &pintail::QueryResult, column: usize, row: usize| {
        result.value(column, row).try_to_string().unwrap_or_default()
    };
    let views =
        connection.query("SELECT database_name, schema_name, view_name FROM duckdb_views() WHERE NOT internal")?;
    let view_names: std::collections::HashSet<(String, String, String)> = (0..views.row_count())
        .map(|r| (text(&views, 0, r), text(&views, 1, r), text(&views, 2, r)))
        .collect();
    let columns = connection.query(
        "SELECT database_name, schema_name, table_name, column_name, data_type FROM duckdb_columns() \
         WHERE NOT internal ORDER BY database_name, schema_name, table_name, column_index",
    )?;
    let mut tables: Vec<Table> = Vec::new();
    for r in 0..columns.row_count() {
        let (database, schema, name) = (text(&columns, 0, r), text(&columns, 1, r), text(&columns, 2, r));
        let column = Column {
            name: text(&columns, 3, r),
            ty: text(&columns, 4, r),
        };
        match tables.last_mut() {
            Some(t) if t.database == database && t.schema == schema && t.name == name => t.columns.push(column),
            _ => {
                let view = view_names.contains(&(database.clone(), schema.clone(), name.clone()));
                tables.push(Table {
                    database,
                    schema,
                    name,
                    view,
                    columns: vec![column],
                });
            }
        }
    }
    let functions = connection.query("SELECT DISTINCT function_name FROM duckdb_functions() ORDER BY 1")?;
    let functions = (0..functions.row_count())
        .map(|r| text(&functions, 0, r))
        // operators (+, ~~) and the hidden helpers (__internal) are no names to complete
        .filter(|f| !f.starts_with("__") && f.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
        .collect();
    Ok(Schema { tables, functions })
}

/// The last statement of `sql`, which the plan and the export are of.
pub fn last_statement(database: &Database, sql: &str) -> pintail::Result<String> {
    let mut connection = database.connect()?;
    connection
        .extract_statements(sql)?
        .pop()
        .ok_or_else(|| Error::new(ErrorKind::Parser, "there is no statement in the cell"))
}

/// Runs `sql` on the kernel and reads its whole result.
pub fn run_to_end(kernel: &Kernel, sql: &str) -> Result<Vec<RecordBatch>, Failure> {
    let mut page = kernel.run(sql, crate::kernel::MAX_PAGE_ROWS)?;
    let mut batches = std::mem::take(&mut page.batches);
    while !page.done {
        page = kernel.page(page.id, crate::kernel::MAX_PAGE_ROWS)?;
        batches.append(&mut page.batches);
    }
    Ok(batches)
}

/// The plan of `statement` (`EXPLAIN`, or `EXPLAIN ANALYZE`, which runs it) as the text tree the shell prints.
pub fn explain(kernel: &Kernel, statement: &str, analyze: bool) -> Result<String, Failure> {
    let sql = format!("EXPLAIN {}{statement}", if analyze { "ANALYZE " } else { "" });
    let batches = run_to_end(kernel, &sql)?;
    let mut text = String::new();
    for batch in &batches {
        // explain_key, explain_value: the trees are in the values
        let Some(values) = batch
            .columns()
            .get(1)
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
        else {
            continue;
        };
        for i in 0..values.len() {
            if !values.is_null(i) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(values.value(i));
            }
        }
    }
    Ok(text)
}

/// A file format a result can be exported to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Parquet,
    Json,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Parquet => "parquet",
            Format::Json => "json",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Format::Csv => "text/csv; charset=utf-8",
            Format::Parquet => "application/vnd.apache.parquet",
            Format::Json => "application/x-ndjson; charset=utf-8",
        }
    }

    fn options(self) -> &'static str {
        match self {
            Format::Csv => "FORMAT csv, HEADER",
            Format::Parquet => "FORMAT parquet",
            Format::Json => "FORMAT json",
        }
    }
}

/// A written export, waiting for the browser to fetch it once with its ticket.
pub struct Download {
    pub path: PathBuf,
    pub filename: String,
    pub format: Format,
    made: Instant,
}

/// How long an export waits to be fetched.
const DOWNLOAD_TTL: Duration = Duration::from_secs(120);

/// Exports written and not fetched yet, in a folder of this process's own.
pub struct Exports {
    dir: PathBuf,
    waiting: Mutex<HashMap<String, Download>>,
}

impl Exports {
    pub fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "pintail-notebook-{}-{}",
            std::process::id(),
            crate::new_token().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Exports {
            dir,
            waiting: Mutex::new(HashMap::new()),
        })
    }

    /// Writes the result of `statement` to a file with `COPY`, in the kernel's session; answers with the ticket to
    /// fetch it with and its size.
    pub fn export(
        &self,
        kernel: &Kernel,
        statement: &str,
        format: Format,
        name: &str,
    ) -> Result<(String, u64), Failure> {
        self.forget_old();
        let ticket = crate::new_token().ok_or(Failure::Stopped)?;
        let path = self.dir.join(format!("{ticket}.{}", format.extension()));
        let quoted = path.display().to_string().replace('\'', "''");
        let sql = format!("COPY ({statement}) TO '{quoted}' ({})", format.options());
        if let Err(failure) = run_to_end(kernel, &sql) {
            // a COPY that failed or was stopped may have written part of the file
            let _ = std::fs::remove_file(&path);
            return Err(failure);
        }
        let bytes = std::fs::metadata(&path)
            .map_err(|e| Failure::Sql(Error::new(ErrorKind::Io, format!("the export wrote no file: {e}"))))?
            .len();
        let filename = format!("{}.{}", file_stem(name), format.extension());
        self.waiting.lock().unwrap_or_else(|p| p.into_inner()).insert(
            ticket.clone(),
            Download {
                path,
                filename,
                format,
                made: Instant::now(),
            },
        );
        Ok((ticket, bytes))
    }

    /// The export of `ticket`, once: a second fetch finds nothing.
    pub fn take(&self, ticket: &str) -> Option<Download> {
        self.forget_old();
        self.waiting.lock().unwrap_or_else(|p| p.into_inner()).remove(ticket)
    }

    /// Deletes the exports nobody fetched in time.
    fn forget_old(&self) {
        let mut waiting = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        waiting.retain(|_, d| {
            let keep = d.made.elapsed() < DOWNLOAD_TTL;
            if !keep {
                let _ = std::fs::remove_file(&d.path);
            }
            keep
        });
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Exports {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A name safe as a download's file name: letters, digits, `-`, `_` and `.`, at most 80 of them.
fn file_stem(name: &str) -> String {
    let stem: String = name
        .trim_end_matches(".pnb")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let stem = stem.trim_matches(['.', '_']);
    if stem.is_empty() {
        "result".into()
    } else {
        stem.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::file_stem;

    #[test]
    fn download_names_are_plain() {
        assert_eq!(file_stem("reports/q1.pnb-cell 2"), "reports_q1.pnb-cell_2");
        assert_eq!(file_stem("../../etc/passwd"), "etc_passwd");
        assert_eq!(file_stem("\"; rm -rf"), "rm_-rf");
        assert_eq!(file_stem(""), "result");
    }
}
