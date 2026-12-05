// Ported from duckdb/src/include/duckdb/common/file_system.hpp, duckdb/src/common/file_system.cpp,
// duckdb/src/include/duckdb/common/file_opener.hpp and duckdb/src/common/virtual_file_system.cpp
// @ rust-port-baseline
//
//! The file systems of a database instance (docs/OBJECT_STORAGE_DESIGN.md §4.1): [`FileSystem`] and its open
//! files, [`FileHandle`], the local one ([`LocalFileSystem`]), and [`VirtualFileSystem`], which holds them and
//! gives each path to the one that takes it, as C++'s `VirtualFileSystem` does.
//!
//! Differences from C++, by design: a handle reads and writes at an offset only, with no position of its own, so
//! that one handle can be read from many threads; pipes and compressed files, which C++ reads in sequence, are
//! read by their callers (`execution/file_system.rs`). The [`FileOpener`] is what C++'s is: the client's state
//! (its settings) brought down to the file system, which knows nothing of the client.

mod local;
mod virtual_fs;

pub use local::LocalFileSystem;
pub use virtual_fs::VirtualFileSystem;

use crate::value::Value;
use crate::{Error, ErrorKind, Result};

/// `FileOpenFlags`: what an open is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    /// `FILE_FLAGS_FILE_CREATE`: create the file if it is not there
    pub create: bool,
    /// `FILE_FLAGS_FILE_CREATE_NEW`: create it, emptied if it is there
    pub create_new: bool,
    /// `FILE_FLAGS_APPEND`
    pub append: bool,
}

impl OpenFlags {
    /// `FileFlags::FILE_FLAGS_READ`.
    pub const READ: Self = Self {
        read: true,
        write: false,
        create: false,
        create_new: false,
        append: false,
    };

    /// `FILE_FLAGS_WRITE | FILE_FLAGS_FILE_CREATE_NEW`: a file written from its start.
    pub const WRITE_NEW: Self = Self {
        read: false,
        write: true,
        create: false,
        create_new: true,
        append: false,
    };
}

/// `FileMetadata`: what `Stats` gives of a path without opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStats {
    pub size: u64,
    /// microseconds since the epoch, if the file system knows it
    pub last_modified: Option<i64>,
    pub is_directory: bool,
}

/// `FileOpener`: the state of the client whose statement opens a file.
pub trait FileOpener {
    /// `TryGetCurrentSetting`: the setting's value for the client, if it has one.
    fn setting(&self, _name: &str) -> Option<Value> {
        None
    }
}

/// An opener with no client: every setting at its default.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoOpener;

impl FileOpener for NoOpener {}

/// `FileHandle`: an open file, read and written at an offset.
pub trait FileHandle: Send + Sync {
    /// The path it was opened with.
    fn path(&self) -> &str;

    /// Reads into `buf` from `offset`, until `buf` is full or the file ends: the bytes read.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize>;

    /// Writes all of `buf` at `offset`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()>;

    /// `GetFileSize`.
    fn size(&self) -> Result<u64>;

    /// `GetLastModifiedTime`, in microseconds since the epoch, if the file system knows it.
    fn last_modified(&self) -> Result<Option<i64>>;

    /// `GetVersionTag`: what changes when the file does (the ETag of a remote file), or "" if there is none.
    fn version_tag(&self) -> Result<String> {
        Ok(String::new())
    }

    /// `FileSync`.
    fn sync(&self) -> Result<()>;

    /// `Truncate`.
    fn truncate(&self, len: u64) -> Result<()>;

    /// `OnDiskFile`: whether it is a file of the local disk.
    fn on_disk(&self) -> bool;
}

/// `FileSystem`.
pub trait FileSystem: Send + Sync {
    /// `GetName`, as `disabled_filesystems` names it.
    fn name(&self) -> &str;

    /// `CanHandleFile`: whether `path` is one of this file system's. The local one takes what no other does, and
    /// says no to every path here.
    fn can_handle(&self, path: &str) -> bool;

    /// `OpenFile`.
    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>>;

    /// `Glob`, of one pattern: the files it names, sorted. `*`, `?` and `[...]` match within one segment of the
    /// path and `**` any number of directories.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>>;

    /// `FileExists`: whether `path` is a file (a directory is not).
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;

    /// `DirectoryExists`.
    fn directory_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;

    /// `GetStatsIfExists`: the size and time of the file or directory at `path`, or `None` if there is none.
    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>>;

    /// `IsPipe`.
    fn is_pipe(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(false)
    }

    /// `RemoveFile`.
    fn remove_file(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;

    /// `CreateDirectory`.
    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
}

/// `FileSystem::HasGlob`.
pub fn has_glob(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

/// `Glob` of `file_system.cpp`: whether `name` matches `pattern` of `*`, `?` and `[...]`, within one path segment.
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

/// `FileSystem::IsRemoteFile`, by the scheme of the path.
pub fn is_remote(path: &str) -> bool {
    path.contains("://")
}

/// A time of the file system, in microseconds since the epoch.
pub(crate) fn epoch_micros(time: std::time::SystemTime) -> Option<i64> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_micros()).ok(),
        Err(before) => i64::try_from(before.duration().as_micros()).ok().map(|m| -m),
    }
}

fn io_error(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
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
