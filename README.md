# PintailDB

An analytical SQL database engine: a port of [DuckDB](https://github.com/duckdb/duckdb) to Rust.
It runs DuckDB's SQL, reads and writes DuckDB's database files, Parquet and CSV, and offers
DuckDB's C API (`duckdb.h`), so programs written against DuckDB can link against it instead.
(The crates are named `pintail-*`; the project was called duckrs while it was being ported.)

## Status (v1.0.0)

- **SQL:** 5,666 of the 6,090 test files that run pass (**93.0%**; 6,367 in all, 277 skipped), against DuckDB's test suite at commit `d4eea3f208d`. The v1 target was 90%.
- **C API:** all 548 functions of `duckdb.h` (v1); 167 of the 179 test cases of DuckDB's own
  C API tests pass. What is missing is in item 41 of [`docs/REMAINING_WORK.md`](docs/REMAINING_WORK.md).
- **Benchmarks:** TPC-H and TPC-DS data generation (`CALL dbgen(sf = 1)`, `CALL dsdgen(sf = 1)`,
  or the same in a FROM clause) and their queries and answers (`tpch_queries()`, `tpcds_answers()`, ...).
- **After v1:** extensions (`LOAD`, ICU, httpfs, ...), an event-driven executor and streaming
  CTEs. Per-directory numbers are in [`docs/STATUS.md`](docs/STATUS.md); what is left is in
  [`docs/REMAINING_WORK.md`](docs/REMAINING_WORK.md), and what changed in [`CHANGELOG.md`](CHANGELOG.md).

## Install

Build from source with Rust 1.95 or later (`rust-toolchain.toml` picks it):

```bash
cargo build --release -p pintail-cli -p pintail-capi
```

This gives the shell at `target/release/pintail` and the C library at
`target/release/libpintail_capi.{so,dylib,a}`. A tagged release (`v*`) also attaches both, built
for Linux and macOS, to the [GitHub release](https://github.com/jmishra01/duckrs/releases).

## Quick start

The shell works like DuckDB's:

```bash
target/release/pintail my.db "CREATE TABLE t AS SELECT range AS i FROM range(10); SELECT sum(i) FROM t"
target/release/pintail          # an in-memory database, interactively
```

`pintail notebook` opens a notebook in the browser instead: SQL in cells, results as tables, charts and plans,
saved to `.pnb` files ([docs/NOTEBOOK.md](docs/NOTEBOOK.md)):

```bash
target/release/pintail notebook my.db
```

From Rust, add the `pintail` crate (by path or git for now) and:

```rust
let db = pintail::Database::open_in_memory()?;
let mut connection = db.connect()?;
let result = connection.query("SELECT 42 AS answer")?;
assert_eq!(result.value(0, 0), pintail::Value::integer(42));
```

From C, include DuckDB's `duckdb.h` (from DuckDB's `src/include`, at the baseline below) and link
`-lpintail_capi` in place of `-lduckdb`; nothing else changes:

```c
duckdb_database db;
duckdb_connection con;
duckdb_open(NULL, &db);
duckdb_connect(db, &con);
duckdb_result result;
if (duckdb_query(con, "SELECT 42", &result) == DuckDBSuccess) {
    printf("%lld\n", (long long)duckdb_value_int64(&result, 0, 0));
}
duckdb_destroy_result(&result);
duckdb_disconnect(&con);
duckdb_close(&db);
```

What exists today:

- `crates/pintail-common`: the core building blocks every other crate uses:
  - the type system (`LogicalType`, `PhysicalType`, with DuckDB's ids and names), `string_t`
    (`StringT`, the 16-byte inline/prefix+pointer string) and its arena, `Interval`;
  - `Vector` (flat, constant, dictionary and sequence representations, nested LIST/STRUCT/
    ARRAY/MAP children, copy-on-write buffers), `ValidityMask`, `SelectionVector`,
    `UnifiedFormat`, and `DataChunk`;
  - the vectorized executors (unary/binary, nullable and fallible variants, string variants,
    and selection for filters);
  - temporal types (`Date`, `Time`, `TimeTz`, `Timestamp` and the `_S`/`_MS`/`_NS`/`TZ`
    variants), with DuckDB's parsing and formatting, plus interval formatting and UUIDs;
  - DuckDB's hash functions (bit-for-bit, checked against `hash()`), for scalars and vectors;
  - `Value` and the DuckDB-exact VARCHAR rendering of every scalar type;
  - vector copy, `ColumnDataCollection` (chunked columnar row buffer), and DuckDB's row format
    (`TupleDataLayout`, `TupleDataCollection`, `RowMatcher`) for hash tables and aggregation;
  - DuckDB's comparison semantics (NaN ordering, NULL-aware `DISTINCT FROM`);
  - the binary serializer (DuckDB's on-disk/WAL format) with `LogicalType` and `Value`
    serialization, interval parsing, and byte-comparable sort keys (`create_sort_key`) with an
    in-memory sort.
- `crates/pintail-parser`: a port of DuckDB's PEG parser engine: the tokenizer, keyword tables,
  grammar loader and a memoizing PEG matcher that runs DuckDB's own grammar (vendored from the
  baseline in `grammar/`, re-synced with `sync_grammar.sh`) and produces parse trees. It accepts
  99.99% of the statements the test corpus expects to parse (all except one extension's
  grammar); `cargo run --release -p pintail-parser --example corpus` measures this, and CI fails
  below 99.9%. The transformer turns parse trees into the AST in `ast.rs`, which renders SQL
  exactly like DuckDB's `ToString`. It covers every statement in DuckDB's grammar (SELECT with
  every expression form, DML, DDL, utility statements, PIVOT, MERGE, MATCH_RECOGNIZE, external
  resources, ...): all 94.8k corpus statements that parse also transform, and their renderings
  parse again (CI gate). It rejects 88.57% of the statements the corpus expects a parser error
  for (CI gate); the rest are raised by DuckDB's binder or at run time, so they arrive with
  later phases. Expression depth is limited like DuckDB (`max_expression_depth`). Parsing a
  corpus statement into the AST takes about 82 µs (`bench` example), with packrat memoization of
  the rules DuckDB memoizes and a pool of reused parser threads. Phase 2 is complete.
- `crates/pintail-main`: the client (`ClientContext`, `DatabaseInstance`, settings, EXPLAIN, triggers),
  split out of `pintail-core` as the first step of the crate split (see `../CLAUDE.md`).
- `crates/pintail-core`: the engine, one module per DuckDB `src/` directory until the boundaries
  settle: an in-memory catalog (`catalog`); scalar functions, the implicit cast cost rules, type
  unification (`MaxLogicalType`), overload resolution and vector casts (`function`); the binder,
  bound expressions, logical operators and column binding resolution (`planner`); the expression
  executor, physical operators and pipelines, on threads for large aggregates and joins (`execution`); and the client
  context and settings (`client`, DuckDB's `src/main`). It runs CREATE TABLE (with AS, NOT NULL and
  DEFAULT), CREATE VIEW, CREATE SEQUENCE (with `nextval`, `currval`, `setval`), CREATE MACRO (scalar and table, with overloads, defaults and named arguments), CREATE SCHEMA, DROP, INSERT (VALUES or a query) and SELECT over tables,
  views, VALUES lists, subqueries, `range`/`generate_series` and joins of those (CROSS, INNER, LEFT, RIGHT,
  FULL, SEMI, ANTI and their RIGHT forms, with ON, USING or NATURAL; hash joins for equality
  conditions and nested loops otherwise, in memory) with WHERE, GROUP BY (with aliases,
  positions, ALL, GROUPING SETS, ROLLUP and CUBE, and `GROUPING()`), HAVING, aggregates (`count`, `sum`, `avg`, `min`, `max`, `first`, `last`,
  `any_value`, with DISTINCT and FILTER), ORDER BY (positions, aliases, expressions, ORDER BY
  ALL, NULLS FIRST/LAST), LIMIT/OFFSET and DISTINCT; expressions with comparisons, AND/OR/NOT,
  IS [NOT] NULL, BETWEEN, IN, CASE, COALESCE, `+`, `-`, `*`, `/`, `//`, `%`, casts between the numeric types, DECIMAL, BOOLEAN, the temporal types, INTERVAL, UUID, BLOB and VARCHAR,
  and aliases of the select list; and SET/RESET/`PRAGMA x = y` for all 196
  of DuckDB's settings (generated from its `settings.json` by `tools/generate_settings.py`), with
  DuckDB's types and error messages. The optimizer turns a filter over a cross product
  (`FROM a, b WHERE a.x = b.x`) into a join, and Phase 7 reorders inner joins by estimated cost. BEGIN, COMMIT and ROLLBACK work: a transaction sees a snapshot of its own, and write-write conflicts on rows and catalog entries fail as in DuckDB. UNION, EXCEPT and INTERSECT (with ALL, and BY NAME) and non-recursive CTEs work, the CTEs inlined at each reference. Scalar, EXISTS, IN, ANY and ALL subqueries work, correlated too. Correlated ones in a filter or a projection are flattened into duplicate eliminated joins where possible; the others run as plans of their own, once if uncorrelated and otherwise once per combination of correlated values. Recursive CTEs run round by round, and LATERAL joins run their right side per combination of left values. UPDATE and DELETE work, with RETURNING, and rewrite the table at the end of the statement; until Phase 10 a statement that writes runs alone. SQL it does not
  run yet fails with an error saying it `is not yet ported to pintail`; the sqllogictest runner
  never counts that error as the one a test expects.
- `crates/pintail`: the public API (`Database`, `Connection`, `QueryResult`) over the engine.
  Phase 9 has started: `Database::open` reads files written by DuckDB and scans their tables in place: tables of scalar and
  nested types, with deleted rows, in all compression. Such a
  database takes no writes. Views, macros, sequences, types, defaults, generated columns, constraints and indexes come along, what a write-ahead log committed is replayed, and what isn't ported yet is an error. Files can be written too, in a format that DuckDB reads: commits go to a write-ahead log, and `CHECKPOINT` and closing the database write all of it, compressed with RLE, BitPacking, Roaring and dictionaries, apart from keys and indexes, which wait for Phase 10; see "Phase 9" in
  [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).
- `tools/sqllogictest`: a port of DuckDB's sqllogictest runner. It runs the DuckDB `.test` corpus
  against pintail, or against the C++ DuckDB library as a reference. pintail passes 3322 files so far
  (`tools/sqllogictest/known_passing.txt`, a CI gate), among them
  `test/sql/projection/test_simple_projection.test`.

ORDER BY, GROUP BY and hash joins spill to `temp_directory` past `memory_limit` (Phase 8); windows
and the other blocking operators are still in memory, and `ColumnDataCollection` and
`TupleDataCollection` are in-memory (spilling them comes with the buffer manager). The row format stores LIST/ARRAY values in a per-column side store
rather than C++'s row heap; it is never persisted, so only its behavior has to match.

The full roadmap is in [`../RUST_PORT_PLAN.md`](../RUST_PORT_PLAN.md).

## Layout

```
duckrs/  (the checkout)
├── crates/pintail/          # public API (facade crate)
├── crates/pintail-common/   # types, vectors, executors, values
├── crates/pintail-core/     # catalog, functions, binder/planner, optimizer, execution, storage
├── crates/pintail-main/     # Database, Connection and ClientContext, settings, EXPLAIN (DuckDB's src/main)
├── crates/pintail-parser/   # tokenizer, PEG grammar engine (+ vendored grammar), AST, transformer
├── crates/pintail-cli/      # the pintail shell binary
├── crates/pintail-notebook/ # `pintail notebook`: the notebook web app (server + Svelte page)
├── crates/pintail-capi/     # DuckDB's C API (duckdb.h) as libpintail_capi
├── crates/pintail-tpch/     # TPC-H dbgen, queries and answers
├── crates/pintail-tpcds/    # TPC-DS dsdgen, queries and answers
├── tools/sqllogictest/     # test runner + known_passing.txt
└── docs/                   # ARCHITECTURE, PORTING_GUIDE, UPSTREAM_SYNC
```

Each crate has a README with its modules, main types, how it works, what is missing and how to
test it, from the bottom of the stack up:
[`pintail-common`](crates/pintail-common/README.md),
[`pintail-parser`](crates/pintail-parser/README.md),
[`pintail-core`](crates/pintail-core/README.md),
[`pintail-main`](crates/pintail-main/README.md),
[`pintail`](crates/pintail/README.md),
[`pintail-cli`](crates/pintail-cli/README.md) and
[`pintail-notebook`](crates/pintail-notebook/README.md).

The runner expects the DuckDB checkout at `../duckdb` (override with `--duckdb-root`). The port
follows DuckDB commit `d4eea3f208d` (`DUCKDB_BASELINE` in `.github/workflows/ci.yml`; moves are
recorded in [`docs/UPSTREAM_SYNC.md`](docs/UPSTREAM_SYNC.md)).

## Running the test corpus

```bash
cargo build --release -p sqllogictest
./target/release/sqllogictest --allow-failures --isolate --timeout 60 --status-out docs/STATUS.md   # pintail, whole corpus
./target/release/sqllogictest test/sql/select -v                            # one directory, verbose
```

Against the C++ reference engine (the first build compiles DuckDB from source, which takes a
while):

```bash
cargo build --release -p sqllogictest --features reference
./target/release/sqllogictest --engine reference test/sql/select
```

Useful flags: `--slow` (include `.test_slow`), `-j N`, `--continue-on-failure` (count every
passing statement instead of stopping a file at its first failure), `--passing-out` / `--known-passing`
(the regression gate CI uses), `--diff-against unoptimized|reference` with `--diff-out FILE` (run every
statement on a second engine and record where they differ), and `--isolate` (run each file in a child process with a
`--timeout`, so an engine crash or hang fails one file instead of the whole run; use it for full
runs, since some files still build very large intermediate results).

### Reference engine notes

- It links the C++ DuckDB that `libduckdb-sys` bundles (currently v2.0.0), not the
  `rust-port-baseline` commit, so a few hundred files fail because of real version differences.
  [`docs/STATUS-reference.md`](docs/STATUS-reference.md) records the current numbers. To compare
  against the exact baseline, build `../duckdb` and point `libduckdb-sys` at it with
  `DUCKDB_LIB_DIR` / `DUCKDB_INCLUDE_DIR` instead of the `bundled` feature.
- Values are read through the C API's row-based result functions. Strings with embedded NUL
  bytes come back truncated (a known C API limit). Nested values (LIST, STRUCT, ...) are rendered
  by re-running the SELECT with a VARCHAR cast, so they show as NULL in non-SELECT statements
  such as `PRAGMA`.

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

MIT, like DuckDB ([`LICENSE`](LICENSE), which carries DuckDB's notice too); the TPC-H and TPC-DS generators come under the TPC's licenses. Ported files name their C++ source with a `// Ported from duckdb/<path> @ rust-port-baseline` header.
