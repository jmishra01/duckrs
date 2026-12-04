// Ported from duckdb/src/common/file_system.cpp and duckdb/src/common/local_file_system.cpp
// @ rust-port-baseline
//
//! The local file system: globbing and whole-file reads. Compressed files, pipes and remote file
//! systems are not here yet, and a compressed file fails instead of reading as garbage.

use pintail_common::{Error, ErrorKind, Result};
use std::path::Path;

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

thread_local! {
    static LOCAL_DELAY_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Runs `f` with `debug_local_file_system_delay_ms` the delay of the local files it opens and reads.
pub fn with_local_delay<T>(delay_ms: u64, f: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOCAL_DELAY_MS.with(|delay| delay.set(self.0));
        }
    }
    let _restore = Restore(LOCAL_DELAY_MS.with(|delay| delay.replace(delay_ms)));
    f()
}

/// `GetLocalFileSystemDelay`: of the statement running on this thread.
pub fn local_delay() -> std::time::Duration {
    std::time::Duration::from_millis(LOCAL_DELAY_MS.with(std::cell::Cell::get))
}

/// `ApplyLocalFileSystemDelay`
pub fn apply_local_delay(delay: std::time::Duration) {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

/// `FileSystem::HasGlob`.
pub fn has_glob(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

/// `Glob` of `file_system.cpp`: `*`, `?` and `[...]`, within one path segment.
/// `Glob`: whether `name` matches `pattern` of `*`, `?` and `[...]`.
pub fn glob_match(name: &[u8], pattern: &[u8]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return name.is_empty();
    };
    match first {
        b'*' => (0..=name.len()).any(|skip| glob_match(&name[skip..], rest)),
        b'?' => !name.is_empty() && glob_match(&name[1..], rest),
        b'[' => {
            let Some(end) = rest.iter().skip(1).position(|&c| c == b']').map(|p| p + 1) else {
                return name.first() == Some(&b'[') && glob_match(&name[1..], rest);
            };
            let Some((&c, tail)) = name.split_first() else {
                return false;
            };
            let (negated, set) = match rest[..end].split_first() {
                Some((b'!', set)) => (true, set),
                _ => (false, &rest[..end]),
            };
            let mut found = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == b'-' {
                    found |= (set[i]..=set[i + 2]).contains(&c);
                    i += 3;
                } else {
                    found |= set[i] == c;
                    i += 1;
                }
            }
            found != negated && glob_match(tail, &rest[end + 1..])
        }
        c => name.first() == Some(&c) && glob_match(&name[1..], rest),
    }
}

fn entries(directory: &str) -> Vec<(String, bool)> {
    let path = if directory.is_empty() { "." } else { directory };
    let Ok(listing) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    listing
        .flatten()
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.path().is_dir())
        })
        .collect()
}

fn join(directory: &str, name: &str) -> String {
    match directory {
        "" => name.to_string(),
        d if d.ends_with('/') => format!("{d}{name}"),
        d => format!("{d}/{name}"),
    }
}

fn walk(directory: &str, segments: &[&str], result: &mut Vec<String>) {
    let Some((&segment, rest)) = segments.split_first() else {
        return;
    };
    if segment == "**" {
        walk(directory, rest, result);
        for (name, is_directory) in entries(directory) {
            if is_directory {
                walk(&join(directory, &name), segments, result);
            }
        }
        return;
    }
    if !has_glob(segment) {
        let path = join(directory, segment);
        if rest.is_empty() {
            if Path::new(&path).is_file() {
                result.push(path);
            }
        } else {
            walk(&path, rest, result);
        }
        return;
    }
    for (name, is_directory) in entries(directory) {
        if !glob_match(name.as_bytes(), segment.as_bytes()) {
            continue;
        }
        if rest.is_empty() {
            if !is_directory {
                result.push(join(directory, &name));
            }
        } else if is_directory {
            walk(&join(directory, &name), rest, result);
        }
    }
}

/// `FileSystem::Glob`: the files that `pattern` names, sorted.
/// `LocalFileSystem::IsPipe`.
pub fn is_pipe(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

pub fn glob(pattern: &str) -> Vec<String> {
    let expanded = expand_path(pattern);
    let pattern = expanded.as_str();
    let absolute = pattern.starts_with('/');
    let search_path = if absolute { Vec::new() } else { file_search_path() };
    if !has_glob(pattern) {
        // `LocalFileSystem::Glob`: a file that exists, or a pipe (`IsPipe`, e.g. `/dev/stdin`)
        if Path::new(pattern).is_file() || is_pipe(pattern) {
            return vec![pattern.to_string()];
        }
        // `FetchFileWithoutGlob`: a relative path in each directory of `file_search_path`
        return search_path
            .iter()
            .map(|directory| join(directory, pattern))
            .filter(|path| Path::new(path).is_file() || is_pipe(path))
            .collect();
    }
    let (root, relative) = match pattern.strip_prefix('/') {
        Some(relative) => ("/", relative),
        None => ("", pattern),
    };
    // `Path`: a backslash separates as a slash does, and empty segments are dropped
    let segments: Vec<&str> = relative.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let mut result = Vec::new();
    // a relative pattern starts in the directories of `file_search_path`, if it names any
    if search_path.is_empty() {
        walk(root, &segments, &mut result);
    } else {
        for directory in &search_path {
            walk(directory, &segments, &mut result);
        }
    }
    result.sort();
    result.dedup();
    // a file whose name has glob characters in it (#4699)
    if result.is_empty() && Path::new(pattern).is_file() {
        result.push(pattern.to_string());
    }
    result
}

/// `FileSystem::GlobFileList` with `FALLBACK_GLOB`: a path that is no file and has no glob is read as
/// a directory of files with the reader's extension, as a partitioned COPY writes them.
pub fn glob_or_directory(pattern: &str, extension: &str) -> Vec<String> {
    let found = glob(pattern);
    if !found.is_empty() || has_glob(pattern) {
        return found;
    }
    glob(&join(&join(pattern, "**"), &format!("*.{extension}")))
}

/// `FileCompressionType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Auto,
    Uncompressed,
    Gzip,
    Zstd,
}

impl Compression {
    /// `FileCompressionTypeFromString`.
    pub fn parse(text: &str) -> Result<Self> {
        match text.to_lowercase().as_str() {
            "auto" | "auto_detect" | "infer" => Ok(Self::Auto),
            "none" | "uncompressed" | "" => Ok(Self::Uncompressed),
            "gzip" => Ok(Self::Gzip),
            "zstd" => Ok(Self::Zstd),
            other => Err(Error::new(
                ErrorKind::NotImplemented,
                format!("Unrecognized file compression type \"{other}\""),
            )),
        }
    }

    /// `Auto`, settled by the name of the file.
    pub fn for_path(self, path: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        let lower = path.to_lowercase();
        if lower.ends_with(".gz") {
            Self::Gzip
        } else if lower.ends_with(".zst") {
            Self::Zstd
        } else {
            Self::Uncompressed
        }
    }
}

/// `VirtualFileSystem::FindCompressionFileSystem`: a name that says the file is compressed in a
/// way no file system here reads (`CompressionFromExtension`) is an error, not plain text.
pub fn check_compression(path: &str, compression: Compression) -> Result<()> {
    if compression != Compression::Auto {
        return Ok(());
    }
    let lower = path.to_lowercase();
    let lower = lower.strip_suffix(".tmp").unwrap_or(&lower);
    let suffixes = [
        (".bz2", "bzip2"),
        (".xz", "xz"),
        (".lz4", "lz4"),
        (".br", "brotli"),
        (".lzma", "lzma"),
        (".zip", "zip"),
    ];
    match suffixes.iter().find(|(suffix, _)| lower.ends_with(suffix)) {
        Some((_, name)) => Err(Error::new(
            ErrorKind::NotImplemented,
            format!(
                "Attempting to open a compressed file, but the compression type is not supported (compression \
                 type \"{name}\")\nThe compression was detected from the name of \"{path}\"; set compression = \
                 'none' to treat it as uncompressed"
            ),
        )),
        None => Ok(()),
    }
}

/// All of a file, decompressed.
/// `CSVBuffer::CSV_BUFFER_SIZE` as the reader options size it: `ROWS_PER_BUFFER` lines of the longest size. A file
/// larger than this is read a buffer at a time where it can be.
pub const BUFFER_ROWS: usize = 16;

/// The size of the file at `path` if it is read as it is, with nothing to decompress: one that can be read a part
/// at a time.
pub fn plain_file_size(path: &str, compression: Compression) -> Option<u64> {
    if check_compression(path, compression).is_err() || compression.for_path(path) != Compression::Uncompressed {
        return None;
    }
    let metadata = std::fs::metadata(expand_path(path)).ok()?;
    metadata.is_file().then_some(metadata.len())
}

/// Bytes `start..start + len` of the file at `path`, or as many of them as it has.
pub fn read_range(path: &str, start: u64, len: usize) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(len);
    read_range_into(path, start, len, &mut data)?;
    Ok(data)
}

/// [`read_range`], after what `data` holds: with room for them reserved by the caller, no other buffer is needed.
pub fn read_range_into(path: &str, start: u64, len: usize, data: &mut Vec<u8>) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        std::fs::File::open(expand_path(path)).map_err(|e| io_error(format!("Cannot open file \"{path}\": {e}")))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| io_error(format!("Cannot read file \"{path}\": {e}")))?;
    let before = data.len();
    file.take(len as u64)
        .read_to_end(data)
        .map_err(|e| io_error(format!("Cannot read file \"{path}\": {e}")))?;
    crate::execution::profiler::track_read(data.len() - before);
    Ok(())
}

/// `GZIP_HEADER_MAXSIZE`: the largest member header the reader takes.
const GZIP_HEADER_MAXSIZE: usize = 1 << 15;

/// `GZipFile::ReadGZIPHeader`, state `EXTRA_LENGTH`: an extra field that makes a member's header
/// larger than `GZIP_HEADER_MAXSIZE` is corruption, for the member that `data` starts with.
fn check_gzip_extra_field(data: &[u8]) -> Result<()> {
    const GZIP_HEADER_MINSIZE: usize = 10;
    const GZIP_FLAG_EXTRA: u8 = 0x04;
    let (Some(&flags), Some(length)) = (data.get(3), data.get(GZIP_HEADER_MINSIZE..GZIP_HEADER_MINSIZE + 2)) else {
        return Ok(());
    };
    let extra = usize::from(u16::from_le_bytes([length[0], length[1]]));
    if flags & GZIP_FLAG_EXTRA != 0 && GZIP_HEADER_MINSIZE + 2 + extra >= GZIP_HEADER_MAXSIZE {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            format!("Extra field resulting in GZIP header larger than defined maximum ({GZIP_HEADER_MAXSIZE})"),
        ));
    }
    Ok(())
}

/// `GZipFileSystem::BUFFER_SIZE`, the input buffer of a GZIP file.
const GZIP_IN_BUFFER_SIZE: usize = 1 << 15;

/// `ZSTD_DStreamInSize`: a block and its header, the input buffer of a ZSTD file.
const ZSTD_IN_BUFFER_SIZE: usize = (1 << 17) + 3;

pub fn read_file(path: &str, compression: Compression) -> Result<Vec<u8>> {
    check_compression(path, compression)?;
    let expanded = expand_path(path);
    let data = std::fs::read(&expanded).map_err(|e| io_error(format!("Cannot open file \"{path}\": {e}")))?;
    let compression = compression.for_path(path);
    crate::logging::log_file_system(path, "OPEN", None);
    // `CompressedFile::ReadData`: a compressed file is read in the input buffers of its codec (`InBufferSize`),
    // a file of no compression at once
    let chunk = match compression {
        Compression::Gzip => GZIP_IN_BUFFER_SIZE,
        Compression::Zstd => ZSTD_IN_BUFFER_SIZE,
        _ => data.len().max(1),
    };
    let mut offset = 0;
    while offset < data.len() || offset == 0 {
        let size = chunk.min(data.len() - offset);
        crate::logging::log_file_system(path, "READ", Some((size as i64, offset as u64)));
        offset += size;
        if size == 0 {
            break;
        }
    }
    crate::execution::profiler::track_read(data.len());
    crate::logging::log_file_system(path, "CLOSE", None);
    match compression {
        Compression::Gzip => {
            if !data.starts_with(&[0x1f, 0x8b]) {
                return Err(io_error(format!("Input is not a GZIP stream: {path}")));
            }
            // member by member, as `GZipFile` reads them, so each member's header is checked
            let mut result = Vec::new();
            let mut rest: &[u8] = &data;
            while !rest.is_empty() {
                check_gzip_extra_field(rest)?;
                let mut member = flate2::bufread::GzDecoder::new(rest);
                std::io::Read::read_to_end(&mut member, &mut result)
                    .map_err(|e| io_error(format!("Failed to decompress GZIP file \"{path}\": {e}")))?;
                rest = member.into_inner();
            }
            Ok(result)
        }
        Compression::Zstd => zstd::stream::decode_all(data.as_slice())
            .map_err(|e| io_error(format!("Failed to decompress ZSTD file \"{path}\": {e}"))),
        _ => Ok(data),
    }
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn patterns() {
        assert!(glob_match(b"a.csv", b"*.csv"));
        assert!(glob_match(b"a1.csv", b"a?.csv"));
        assert!(glob_match(b"a1.csv", b"a[0-9].csv"));
        assert!(!glob_match(b"ab.csv", b"a[!a-z].csv"));
        assert!(!glob_match(b"a.tsv", b"*.csv"));
    }
}

thread_local! {
    /// The `home_directory` setting of the connection whose statement this thread runs.
    static HOME_DIRECTORY: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// The `file_search_path` setting, as its directories.
    static FILE_SEARCH_PATH: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Sets the directories of `file_search_path` on this thread, for the statement that starts.
pub fn set_file_search_path(setting: &str) {
    let paths = setting
        .split(',')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    FILE_SEARCH_PATH.with(|current| *current.borrow_mut() = paths);
}

fn file_search_path() -> Vec<String> {
    FILE_SEARCH_PATH.with(|current| current.borrow().clone())
}

/// Sets what [`home_directory`] gives on this thread, for the statement that starts.
pub fn set_home_directory(home: Option<String>) {
    HOME_DIRECTORY.with(|current| *current.borrow_mut() = home.filter(|home| !home.is_empty()));
}

/// `FileSystem::GetHomeDirectory`: the `home_directory` setting, else `HOME`.
pub fn home_directory() -> String {
    HOME_DIRECTORY
        .with(|current| current.borrow().clone())
        .unwrap_or_else(|| std::env::var("HOME").unwrap_or_default())
}

/// `GetFileUrlOffset`: where the path of a `file:` URL starts, or 0.
fn file_url_offset(path: &str) -> usize {
    let bytes = path.as_bytes();
    if !path.starts_with("file:/") {
        return 0;
    }
    if bytes.get(6) != Some(&b'/') {
        return 5;
    }
    if bytes.get(7) == Some(&b'/') {
        return 7;
    }
    if path.get(7..17) == Some("localhost/") {
        return 16;
    }
    0
}

/// `FileSystem::ExpandPath`: a leading `~` is the home directory, and a `file:` URL its path.
pub fn expand_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        return format!("{}{rest}", home_directory());
    }
    let offset = file_url_offset(path);
    if offset > 0 {
        return path[offset..].to_string();
    }
    path.to_string()
}

/// `FileSystem::IsRemoteFile`, by its scheme.
fn is_remote(path: &str) -> bool {
    path.contains("://")
}

/// `FileSystem::CanonicalizePath`: `.` and empty segments dropped, `..` resolved, without the file
/// system (symbolic links are not followed).
pub fn canonicalize_path(path: &str) -> String {
    if is_remote(path) {
        return path.to_string();
    }
    let mut stack: Vec<&str> = Vec::new();
    for element in path.split('/') {
        match element {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            _ => stack.push(element),
        }
    }
    let mut result = String::new();
    if path.starts_with('/') {
        result.push('/');
    }
    result += &stack.join("/");
    result
}

/// `DBConfig::SanitizeAllowedPath`.
pub fn sanitize_allowed_path(path: &str) -> String {
    canonicalize_path(&expand_path(path))
}

/// What a database with `enable_external_access` off may still read and write
/// (`allowed_paths` and `allowed_directories`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileAccess {
    pub paths: std::collections::BTreeSet<String>,
    /// each ending in `/`
    pub directories: std::collections::BTreeSet<String>,
}

impl FileAccess {
    /// `DBConfig::CanAccessFile`.
    pub fn can_access(&self, input: &str, directory: bool) -> bool {
        let mut path = sanitize_allowed_path(input);
        if self.paths.contains(&path) {
            return true;
        }
        if directory && !path.ends_with('/') {
            path.push('/');
        }
        self.directories
            .iter()
            .any(|allowed| path.starts_with(allowed.as_str()))
    }

    /// `OpenerFileSystem::VerifyCanAccessFile` and `VerifyCanAccessDirectory`.
    pub fn check(&self, path: &str, directory: bool) -> Result<()> {
        if self.can_access(path, directory) {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::Permission,
            format!(
                "Cannot access {} \"{path}\" - file system operations are disabled by configuration",
                if directory { "directory" } else { "file" }
            ),
        ))
    }
}
