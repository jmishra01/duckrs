# pintail for Python: design draft

Status, 2026-12-06: phases 1 and 2 (§7) are built, as phases 282 and 283 of the work:
`crates/pintail-python`, with its tests in `crates/pintail-python/tests`. §8 item 1 is decided
(`pyo3-arrow`). Two parts of phase 2 are simpler than §6 describes; §6 says which.

## 1. Goal

Let Python developers use PintailDB in-process, the way they use DuckDB or SQLite: `pip install`,
`import pintail`, run SQL against files and dataframes, and get results back as pandas, Polars or
pyarrow without copying.

Out of scope: the remote case. A Python client of `pintail-server` uses Arrow Flight SQL
(`adbc_driver_flightsql`) and needs no code from this package (`PINTAIL_SERVER_DESIGN.md` §4).

## 2. Requirements

**Must have**
- Wheels on PyPI for macOS (arm64, x86_64), Linux (manylinux x86_64, aarch64) and Windows x86_64.
  No Rust toolchain needed to install.
- A DB-API 2.0 (PEP 249) connection and cursor: `execute`, parameters, `fetchone`/`fetchmany`/`fetchall`,
  `description`, transactions.
- Results to pyarrow, pandas and Polars without per-cell Python objects.
- Query pandas, Polars and pyarrow objects by their Python variable name.
- Ctrl-C stops a running query. Other Python threads keep running while a query runs.

**Should have**
- A lazy `Relation` API (`filter`, `project`, `aggregate`, `order`, `limit`, `join`, ...).
- Streaming results larger than memory, a record batch at a time.
- Python scalar UDFs, called once per vector on Arrow arrays.
- An appender for bulk inserts from Python.

**Not in this version**
- Being a drop-in replacement for the `duckdb` module. The API follows its shape where it can
  (§5), but the module is `pintail` and nothing pretends to be DuckDB.
- Python table functions, filesystem hooks, extensions written in Python.

## 3. Why not the existing `duckdb` package on `libpintail_capi`

`pintail-capi` implements `duckdb.h` (C API v1), but the `duckdb` Python package is built on
DuckDB's C++ API (`DuckDB`, `Connection`, `Relation` classes, pybind11), not on `duckdb.h`.
It can't load our library. A native binding over the Rust API is less work than a C++ shim.

## 4. Where it sits in the crate graph

```
common → parser → core (catalog … execution) → main → pintail → python
                                                              ↘ cli, capi, server
```

- New crate **`crates/pintail-python`**, `crate-type = ["cdylib"]`, built with **maturin**.
  The Python distribution is `pintaildb`; the import name is `pintail`.
- It depends on `pintail` (the public `Database` / `Connection` / `Relation` API) and never on
  `pintail-core` internals, like `pintail-server`. Missing API goes into `pintail` first. The
  planned crate split (`CLAUDE.md` §1) then doesn't touch this crate.
- `pyo3` (with the `abi3-py39` feature, so one wheel per platform covers every CPython ≥ 3.9)
  is allowed only in this crate. Arrow interchange uses `arrow::ffi_stream` (the `ffi` feature
  `pintail-capi` already turns on) or the `pyo3-arrow` crate (§8).
- Layout: Rust in `crates/pintail-python/src`, a thin pure-Python layer in
  `crates/pintail-python/python/pintail/` (`__init__.py`, type stubs `__init__.pyi`, `py.typed`,
  the pandas/Polars helpers), and `pyproject.toml` beside `Cargo.toml`.

## 5. Python API

```python
import pintail

con = pintail.connect("analytics.db")          # in-memory: pintail.connect()
con = pintail.connect("analytics.db", read_only=True, config={"threads": 4})

# DB-API 2.0
con.execute("CREATE TABLE t AS SELECT * FROM read_parquet('events/*.parquet')")
con.execute("SELECT count(*) FROM t WHERE kind = ?", ["click"]).fetchone()
con.execute("SELECT * FROM t WHERE id = $id", {"id": 7}).fetchall()
cur = con.cursor()                              # a second connection to the same database

# Relation API: lazy until fetched
rel = con.sql("SELECT user_id, sum(amount) AS total FROM t GROUP BY ALL")
rel.filter("total > 100").order("total DESC").limit(10).show()
rel.create("top_users")                         # CREATE TABLE AS
rel.explain()

# Results
rel.fetchall()                                  # list of tuples
rel.arrow()                                     # pyarrow.Table
rel.df()                                        # pandas.DataFrame
rel.pl()                                        # polars.DataFrame
reader = con.execute("SELECT * FROM t").fetch_record_batch(100_000)   # pyarrow.RecordBatchReader

# Dataframes in scope are tables
import polars as pl
orders = pl.read_csv("orders.csv")
con.sql("SELECT * FROM orders JOIN t USING (user_id)").pl()
con.register("orders_view", orders)             # explicit name, outlives the local variable

# UDFs, vectorized
import pyarrow.compute as pc
con.create_function("first3", lambda s: pc.utf8_slice_codeunits(s, 0, 3), [str], str)

# Bulk insert
with con.appender("t") as app:
    app.append_rows(rows)                       # or app.append_arrow(table)
```

Every result object also implements the Arrow PyCapsule interface (`__arrow_c_stream__`), so any
library that accepts Arrow streams (Polars, pyarrow, DuckDB, DataFusion, ...) reads it directly.

### Type mapping (`fetchone` / `fetchall`)

| Pintail | Python |
|---|---|
| BOOLEAN | `bool` |
| TINYINT … BIGINT, HUGEINT, UBIGINT, UHUGEINT | `int` |
| FLOAT, DOUBLE | `float` |
| DECIMAL | `decimal.Decimal` |
| VARCHAR | `str` |
| BLOB, BIT | `bytes` |
| DATE, TIME, TIMESTAMP (all precisions), TIMESTAMP WITH TIME ZONE | `datetime.date` / `time` / `datetime` (aware for TZ) |
| INTERVAL | `datetime.timedelta` (months as 30 days, as DuckDB's Python package does) |
| UUID | `uuid.UUID` |
| LIST, ARRAY | `list` |
| STRUCT | `dict` |
| MAP | `dict` |
| UNION | the value of its active member |
| ENUM | `str` |
| NULL | `None` |

The Arrow path uses the Arrow types `arrow_export.rs` already gives (`arrow_type`).

## 6. How it works inside

**Connections.** `pintail.connect` opens a `pintail::Database` and one `Connection`. The Python
object holds `Arc` handles, and is `Send` but used under a `Mutex` so two Python threads on one
connection take turns (as in DuckDB). `con.cursor()` makes another `Connection` on the same database.

**The GIL.** Every query runs inside `py.allow_threads`, so other Python threads run meanwhile.
Before releasing the GIL the binding takes the connection's `interrupt_handle()`; a Ctrl-C
(`PyErr_CheckSignals` polled from the waiting thread, or a `signal` handler set by the Python layer)
calls it, and the query stops with an `InterruptException`.

**Results out.** `execute` returns a result object without fetching. Then (as built in phase 283,
the result is gathered by `execute` and these export its rows not fetched yet; streaming while the
query runs, through `execute_arrow_stream`, is still to do):
- `arrow()` / `fetch_record_batch()` / `__arrow_c_stream__` use `Connection::execute_arrow_stream` /
  `query_arrow_stream`, which give one `RecordBatch` per chunk while the query runs. The batches are
  exported through the Arrow C stream interface (`FFI_ArrowArrayStream`) without copying.
- `df()` is `arrow().to_pandas()`, `pl()` is `polars.from_arrow(...)`, done in the Python layer.
- `fetchone` / `fetchall` convert from Arrow arrays in Rust, a column at a time, to Python objects.
  No per-row `Value` (`CLAUDE.md` §2): this path is cold, but it is the one people benchmark.

**Dataframes in.** Each connection gets a replacement scan (`Connection::add_replacement_scan`). Before
a statement runs, the connection keeps the Python frame that called it (`sys._getframe(0)`; a call
into Rust pushes no frame). For a table name the catalog doesn't have, the scan looks first at the
names `con.register` gave (in any case), then at the frame's locals, then its globals. The binder
runs on the thread that released the GIL, so the scan takes the GIL back to look. It reads anything
with `__arrow_c_stream__` or `__arrow_c_array__` (pyarrow tables, batches and readers, Polars and
pandas ≥ 2.2 frames), an older pandas frame through `pyarrow.Table.from_pandas`, and a Polars
LazyFrame after `collect()`, and turns its batches into chunks with `arrow_chunks`. Other objects
of that name are ignored, so the query fails as it would without them.

Today `Replacement::Rows` takes the rows as chunks at bind time, so a large dataframe is copied
once into Pintail's format before the scan. A later phase adds an `arrow_scan` table function that
reads the stream batch by batch during execution (`Replacement::TableFunction`) and pushes down
projections; that is when large dataframes stop being copied twice.

**UDFs.** `create_function` registers a `udf::ScalarUdfSet` whose kernel turns the input vectors into
Arrow arrays (`chunk_batch`), takes the GIL, calls the Python function once for the whole chunk,
and reads the Arrow array it returns back into the result vector. The GIL makes Python UDFs
single-threaded; the docs say so. A `side_effects=True` flag maps to a volatile function.

**Errors.** Each `ErrorKind` maps to a Python exception class, under the PEP 249 hierarchy
(`pintail.Error` → `DatabaseError` → `CatalogException`, `BinderException`, `ParserException`,
`ConstraintException`, `ConversionException`, `InterruptException`, ...). Messages are the engine's,
with `with_error_location`.

## 7. Phases

| Phase | Content | Done when |
|---|---|---|
| 1 | Crate, maturin, `pyproject.toml`, `connect`, `execute` with parameters, `fetch*`, `description`, DB-API cursor, errors, type mapping | `pip install -e` works; a PEP 249 compliance test and the type round-trip tests pass |
| 2 | Arrow out (`arrow`, `fetch_record_batch`, `__arrow_c_stream__`, `df`, `pl`); dataframes in by name and `register` | TPC-H SF1 Q1 result into Polars without per-row Python objects; a Polars frame joined in SQL |
| 3 | `Relation` API over `pintail::Relation`, prepared statements, appender, `read_csv` / `read_parquet` helpers | relation tests adapted from `duckdb/tools/pythonpkg/tests/fast/relational_api` pass |
| 4 | Python scalar UDFs, interrupt, progress callback | Ctrl-C stops a long query within 100 ms; UDF tests pass |
| 5 | Wheels in CI (`maturin-action`, abi3), type stubs, docs page, PyPI release | `pip install pintaildb` on a clean machine of each platform |
| 6 | `arrow_scan` streaming table function for dataframes, with projection pushdown | scanning a 10 GB Arrow dataset doesn't hold it twice in memory |

Each phase is its own branch, with the next free phase number.

## 8. Open decisions

1. **`unsafe`. Decided 2026-12-06: a, `pyo3-arrow` 0.21 (arrow 60, pyo3 0.30).** `CLAUDE.md` §3 allows new `unsafe` only in `pintail-common`,
   storage and `pintail-capi`. PyO3 code itself needs almost none, but exporting an Arrow C stream
   inside a PyCapsule and importing one from Python does. Options:
   - a. Use the `pyo3-arrow` crate, which wraps that `unsafe`; the binding stays safe Rust.
     Costs a dependency that must track our `arrow` version (60).
   - b. Add `pintail-python` to the allowed list for the FFI boundary only, worded like the
     `pintail-capi` entry of 2026-11-26.

   Recommended: a, with b as the fallback if `pyo3-arrow` lags our `arrow` version.
2. **Name on PyPI.** `pintaildb` (import `pintail`). Check that the name is free before phase 5.
3. **Lowest Python version.** 3.9 (abi3-py39) matches what pandas and Polars still support; 3.10
   drops one wheel tag and nothing else.
4. **Free-threaded CPython (3.13t).** Not in the first release; abi3 wheels don't cover it. Revisit
   once PyO3's support is stable.

## 9. Testing

- `pytest` suite in `crates/pintail-python/tests`, run in CI against the built wheel on each platform.
- A subset of DuckDB's own Python tests (`duckdb/tools/pythonpkg/tests/fast`), adapted to the
  `pintail` module, as a parity check, tracked like the SQL corpus.
- `cargo clippy --workspace --all-targets -- -D warnings` covers the Rust side; `ruff` and `mypy`
  (against the stubs) cover the Python layer.
