# Object storage: design (pintail-server phase 4, "Level 2")

Status: designed in phase 268; 4a done in phase 269, 4b in phase 273 (§6). `PINTAIL_SERVER_DESIGN.md` §9 points here.

## 1. Goal

PintailDB reads and writes data on object storage the way DuckDB does with its `httpfs` extension:

- `read_parquet`, `read_csv`, `read_json`, `read_text`/`read_blob` and `glob` take `https://` and `s3://` paths
  (and `r2://`, `gcs://`/`gs://`, which C++ serves as S3 with other endpoints);
- `COPY ... TO 's3://...'` writes, by multipart upload;
- `ATTACH 's3://bucket/x.duckdb' (READ_ONLY)` opens a database file on object storage, read-only;
- credentials come from `CREATE SECRET (TYPE s3, ...)` and the `s3_*` settings, as in C++.

And for the server: a `[[databases]]` entry may name a remote database file, opened read-only, so a server
can start on any machine and serve data it does not hold (the first step to "stateless compute").

Out of scope: writable database files on object storage (C++ does not do it either: a remote database is
read-only), Azure (C++ has it in a separate extension), `hf://`, the `aws` extension's `credential_chain` provider
(a later phase), distributed queries.

## 2. What C++ does (the baseline)

- **`FileSystem` and `FileHandle`** (`common/file_system.hpp`): open with flags, positional `Read`/`Write`,
  `GetFileSize`, `GetLastModifiedTime`, `GetVersionTag` (the ETag, for the cache), `Glob`, `ListFiles`,
  `FileExists`, `RemoveFile`, `CreateDirectory`, `FileSync`, `Truncate`.
- **`VirtualFileSystem`** (`common/virtual_file_system.cpp`): the instance's file system. It holds sub-systems
  and gives each path to the first whose `CanHandleFile` takes it, else to the local one. Compressed files
  (`gzip`, `zstd`) are wrapped around whichever handle is opened.
- **`FileOpener`** (`common/file_opener.hpp`): what the file system is given at each open: the current
  settings (`TryGetCurrentSetting`), the client context, hence the secret manager, the HTTP utility and the
  logger. The file system knows nothing of the client; the opener brings the client's state down to it.
- **`httpfs`** (a separate repository, `duckdb/duckdb-httpfs`, autoloaded): `HTTPFileSystem` (HEAD for the
  size and ETag, range GETs, a per-query metadata cache) and `S3FileSystem` on top of it (SigV4 signing,
  `ListObjectsV2` for globs, multipart upload for writes, path or virtual-host URL style, endpoints for R2
  and GCS). Settings: `s3_region`, `s3_access_key_id`, `s3_secret_access_key`, `s3_session_token`,
  `s3_endpoint`, `s3_url_style`, `s3_use_ssl`, `s3_uploader_*`, `http_timeout`, `http_retries`,
  `http_keep_alive`, ... A secret whose scope is the longest prefix of the path wins over the settings.
- **The external file cache** (`storage/external_file_cache`) keeps blocks of remote files in memory, checked
  against the ETag.

## 3. What PintailDB has today

- File access is free functions in `pintail-core/src/execution/file_system.rs` (`read_range`, `read_file`,
  `glob`, `plain_file_size`, path expansion, `FileAccess`), and about 70 direct `std::fs` calls besides: the
  Parquet reader and its prefetch and page index, CSV, JSON, `COPY`, the block manager, the WAL, the log
  writer, temporary files, checksums and encryption.
- `pintail-capi/src/file_system.rs` (`duckdb_file_system`) is the local file system only.
- The secret manager (`pintail-main/src/secret`) knows the `s3`, `r2` and `gcs` secret types by name, and
  answers that they need the `httpfs` extension.
- `pintail-main/src/settings.rs` knows the `s3_*` and `http_*` setting names as settings of an extension that
  is not loaded; `LOAD` and `INSTALL` succeed for the built-in `parquet`, `json`, `tpch` and `tpcds` only.
- `storage/external_file_cache.rs` is ported, with `is_remote` and the remote block sizes, so it is ready for
  remote reads.
- The workspace already has an HTTP client stack, in pintail-server: `hyper` 1 with `tokio-rustls` and the
  Mozilla roots (the JWKS fetch). `hmac` and `sha2` (for SigV4) are in `Cargo.lock`.

## 4. Design

### 4.1 The `FileSystem` trait, in `pintail-common`

A module `pintail-common/src/file_system/` with two traits, after C++'s, cut down to what the engine uses:

```rust
pub trait FileSystem: Send + Sync {
    fn name(&self) -> &str;
    fn can_handle(&self, path: &str) -> bool;
    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>>;
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>>;
    fn exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;
    fn remove(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
    // list, move, directory_exists: as call sites need them
}

pub trait FileHandle: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<()>;
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()>;
    fn size(&self) -> Result<u64>;
    fn last_modified(&self) -> Result<Option<Timestamp>>;
    fn version_tag(&self) -> Result<String>; // the ETag, or "" for local files
    fn sync(&self) -> Result<()>;
    fn truncate(&self, len: u64) -> Result<()>;
    fn on_disk(&self) -> bool;
}
```

- Reads and writes are positional only: no seek position in the handle, so one handle can be read from many
  threads, as the Parquet reader's row groups and prefetch already do. C++'s sequential `Read` is for pipes
  and compressed streams, which keep their own position in a wrapper.
- `VirtualFileSystem` (also in `pintail-common`) holds the sub-systems and the local one, and picks one per
  path as C++ does. The database instance owns one; `SET disabled_filesystems` works on it.
- `LocalFileSystem` (in `pintail-common`, safe code, `std::fs` and `FileExt::read_at`/`write_at`) moves the
  local code of `execution/file_system.rs` there; its error messages stay those of C++'s local file system.
- `FileOpener` is a trait too: `setting(name) -> Option<Value>`, `secret(path, type) -> Option<SecretEntry-like
  data>`, `http_settings()`, `logger()`. The client context in `pintail-main` implements it. This keeps the
  crate order of `CLAUDE.md` §1: the file system sits low (`pintail-common`) and the client's state comes
  down through the trait. Nothing low imports the client.

### 4.2 Remote file systems, in a new crate `pintail-httpfs`

`crates/pintail-httpfs` depends on `pintail-common` only, and ports `httpfs`:

- `HttpFileSystem`: `https://`, `http://`. HEAD for size, ETag and last-modified (kept per query, as C++'s
  `http_metadata_cache`), range GETs, retries with backoff (`http_retries`, `http_retry_wait_ms`,
  `http_retry_backoff`), `http_timeout`. Read-only.
- `S3FileSystem`: `s3://`, `s3a://`, `s3n://`, `r2://`, `gcs://`, `gs://`. SigV4 signing (own code on `hmac` and
  `sha2`: a page of code, and it must sign exactly as C++ does for its tests' expected requests), path or
  virtual-host URL style, `s3_endpoint`, `s3_use_ssl`. `glob` lists with `ListObjectsV2` (XML) and matches with
  the engine's own `glob_match`, so `*`, `**` and `?` mean what they mean for local paths. Writes buffer
  `s3_uploader_max_part_size` parts and send them as a multipart upload; `sync` (end of `COPY`) completes it;
  a failed `COPY` aborts it.
- The HTTP client: `hyper` 1 and `tokio-rustls`, already used by the server. Engine threads are not async, so
  the crate holds a small tokio runtime of its own (two worker threads) and a pool of keep-alive connections,
  and a read blocks its engine thread on the request (`Runtime::block_on` from a non-runtime thread). This is
  the one place the engine waits on the network; the Parquet prefetch already reads ahead on its own threads.
- Not `object_store`: its credential chain, its listing and its retry and error behaviour are its own, not
  DuckDB's, and every setting and error message here has to match C++. Its crate is in the local registry, so
  it can be tried if porting `httpfs` turns out to be the slower road.

`pintail-main` registers the two file systems in each new instance's `VirtualFileSystem`, behind a cargo
feature `httpfs`, on by default. C++ autoloads `httpfs` on the first remote path; here it is built in, so
`LOAD httpfs` and `INSTALL httpfs` succeed and do nothing, as for the other built-in extensions. The secret
manager's `s3`, `r2` and `gcs` types (provider `config`) stop answering with the install hint.

### 4.3 The engine reads and writes through it

Every `std::fs` call outside `LocalFileSystem` becomes a call on the instance's `VirtualFileSystem`, in this order
(each its own phase, behaviour unchanged for local files, the corpus as the check):

1. `execution/file_system.rs`'s free functions take the file system and opener; `read_range`, `read_file`,
   `glob` call through them.
2. The readers: Parquet (through the external file cache, which then caches remote files as C++ does), CSV,
   JSON, `read_text`/`read_blob`, the binder's file checks.
3. Writes: `COPY TO` (CSV, Parquet, JSON), with `FILE_SIZE_BYTES` and partitioned writes making several files.
4. Database files: the block manager reads blocks with `read_at`. A remote file is opened read-only only;
   `ATTACH` of a remote path without `READ_ONLY` is C++'s error. The WAL, temporary files and the log writer
   stay local (C++ refuses them on remote paths).
5. `pintail-capi`'s `duckdb_file_system` becomes the instance's `VirtualFileSystem`.

`unsafe` is not needed anywhere in this; the code in `storage/` that changes keeps its existing `unsafe` as is.

### 4.4 The server

- `[[databases]] path` may be remote. Such a database must have `read_only = true`; the server refuses to start
  otherwise, naming the entry.
- Credentials: a `[s3]` table in the server's configuration (`region`, `endpoint`, `url_style`, `use_ssl`), with
  the keys taken from the environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) or a
  file of its own (0600, like the TLS key), never from the TOML itself. The server makes them a persistent
  secret of each instance at start, scoped to the bucket of each remote database.
- Users' own `CREATE SECRET` and remote reads in SQL: allowed, as `enable_external_access` decides today; a
  `[limits] allow_remote_paths` (default true) turns remote reads off for a server that should only serve its
  own databases.
- Metrics: remote bytes read and written, requests and retries, per database
  (`pintail_remote_bytes_total{database, direction}`, `pintail_remote_requests_total{database, outcome}`).

## 5. Testing

- **Unit and integration tests need no network.** `pintail-httpfs` gets a fake S3 server for its tests: a hyper
  server on localhost that serves HEAD, range GET, `ListObjectsV2` and the multipart calls from a directory,
  and checks each request's SigV4 signature. SigV4 is also checked against the AWS documentation's published
  example signatures.
- **SQL tests:** the `httpfs` repository's `test/sql` files that use S3 run against the fake server (or MinIO,
  below) through the corpus runner. They are not in `../duckdb`: `duckdb-httpfs` is its own repository, so a
  copy of it at the commit `../duckdb`'s extension config names is needed (a download: to be asked for).
- **Acceptance:** `tools/s3_acceptance/run.sh`, as `tools/oidc_acceptance/run.sh`: MinIO in Docker (the image
  must be local already; `--pull never`), PintailDB and the C++ build with `httpfs` both reading the same
  bucket, and the server serving a remote read-only database. A run against real S3 is for someone with an
  account, by hand.
- **Speed:** TPC-H SF1 from Parquet in MinIO against C++ with `httpfs`, as the TPC-H timings are taken today.

## 6. Phases

| Phase | What | Done when |
|---|---|---|
| 4a | `FileSystem`, `FileHandle`, `FileOpener`, `VirtualFileSystem`, `LocalFileSystem` in `pintail-common`; the free functions of `execution/file_system.rs` go through them | the corpus and all tests pass unchanged |
| 4b | The readers (Parquet, CSV, JSON, text/blob) and the binder's file checks through the VFS | as 4a; no `std::fs` left in those files |
| 4c | `pintail-httpfs`: `HttpFileSystem`, the runtime and pool, `http_*` settings; `read_parquet('https://...')` | fake-server tests; C++'s results on the same files |
| 4d | `S3FileSystem` reads, SigV4, secrets `s3`/`r2`/`gcs` (`config`), `s3_*` settings, glob by listing | fake S3 and MinIO; `httpfs`'s S3 read tests |
| 4e | Writes: `COPY TO 's3://...'` by multipart upload, partitioned writes | as 4d, plus a failed `COPY` leaves no upload |
| 4f | `ATTACH` of a remote database file, read-only; the C API's file system | a database written by C++ read from MinIO |
| 4g | The server: remote `[[databases]]`, `[s3]`, metrics, `allow_remote_paths`; `tools/s3_acceptance` | the acceptance script passes |

**Done, 4a (phase 269):** `pintail-common/src/file_system/` has `FileSystem`, `FileHandle`, `OpenFlags`, `FileOpener`
(settings only so far, and `NoOpener`), `LocalFileSystem` and `VirtualFileSystem` (sub-systems by `can_handle`,
`set_disabled` with C++'s error). Each `DatabaseInstance` owns one, and the statement's thread is given it
(`execution::file_system::set_file_system`, next to `home_directory` and `file_search_path`); a thread that runs no
statement, such as a Parquet worker, gets a local-only one, which is the same while every file is local. Through it
go `read_range`, `read_file`, `plain_file_size`, `glob` and `is_pipe`; `glob_match` and `has_glob` moved to
`pintail-common`. Pipes and devices (`/dev/stdin`) are still read as streams, outside it. Left for 4b: the
remaining direct `std::fs` calls, the file system on worker threads (as `with_local_delay` is passed today), and
`disabled_filesystems` given to `set_disabled` (it is checked in a few places by hand today). One message changed:
"Cannot open file" names the path after `~` and `file:` are expanded, as C++'s does.

**Done, 4b (phase 273):** the readers open files through it: the Parquet scan (`ScanHandle`, its read heads and
direct reads), footers, bloom filters, page indexes and the metadata functions read a `FileReader`
(`execution/file_system.rs`: `Read` and `Seek` of its own position over a shared `FileHandle`, and the `parquet`
crate's `ChunkReader`); the sizes and times CSV, JSON and Parquet ask for come from `FileSystem::stats`
(`GetStatsIfExists`), which opens nothing, so a pipe is not opened to be measured. The pool's tasks
(`workers::carried`) and the Parquet scan's file-opening threads carry the statement's file system, as they carry its
time zone and file-system delay. `disabled_filesystems` is given to `set_disabled` at each statement, so a disabled
`LocalFileSystem` stops every reader with C++'s error (`crates/pintail/tests/file_systems.rs`). Left on `std::fs`,
for later steps: COPY's writes and its directory checks (4e), the database file, WAL and temporary files (4f, and
local-only), and the cache key of a Parquet footer (`canonicalize`, local paths only).

4a and 4b touch files under `execution/`, `planner/` and `storage/` in many places: they go in while no other
session holds those files, and other sessions merge main after each. The crate split of `CLAUDE.md` §1 is not
needed first: the trait sits in `pintail-common`, below every module that uses it.

## 7. Open questions

1. Port `httpfs` (recommended above) or wrap `object_store`? The cost of the first is SigV4, listing XML and
   multipart, about 2–3k lines; the cost of the second is matching DuckDB's settings and errors around a library
   that has its own.
2. The `duckdb-httpfs` source and tests: may it be fetched (a clone of a public GitHub repository) as the baseline
   for 4c–4e?
3. MinIO for the acceptance script: is its image already local, or may it be pulled?
4. Should the server allow `CREATE SECRET` by its users at all, or take credentials only from its own configuration?
5. A remote database's blocks: through the external file cache only (C++), or also a local disk cache, for a
   server that restarts often?
