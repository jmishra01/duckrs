//! Notebook files (`.pnb`): JSON with the notebook's cells, kept in one folder (`--dir`, else the folder of the
//! notebook given on the command line, else the current one).
//!
//! The page names a notebook by its path inside that folder. A path must end in `.pnb`, may not go up (`..`), start
//! from a root, or pass through a hidden folder, and may not lead out of the folder through a link. A save names the
//! version it was made from (the SHA-256 of the file it read): when the file changed since, the save is refused, so
//! an edit made elsewhere is never overwritten without the page knowing.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// The `format` of the notebooks this version writes and reads.
pub const FORMAT: &str = "pintail-notebook/1";
/// The most notebooks the list gives.
const MAX_LISTED: usize = 500;
/// How deep the list looks into folders.
const MAX_DEPTH: usize = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Notebook {
    pub format: String,
    /// the database the notebook was last saved with: relative to the notebook's folder, absolute, or `:memory:`
    #[serde(default)]
    pub database: Option<String>,
    pub cells: Vec<Cell>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cell {
    pub id: String,
    pub kind: CellKind,
    pub source: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CellKind {
    Sql,
    Markdown,
}

#[derive(Serialize, Debug)]
pub struct Listed {
    pub path: String,
    /// seconds since 1970
    pub modified: u64,
    pub size: u64,
}

/// What went wrong with a notebook file, as the API answers it.
#[derive(Debug)]
pub enum Refusal {
    /// a path the page may not use (400)
    BadPath(String),
    /// no such notebook (404)
    Missing,
    /// the file changed since the page read it, or was made meanwhile (409)
    Changed {
        version: Option<String>,
    },
    /// the file isn't a notebook this version reads (422)
    Invalid(String),
    Io(std::io::Error),
}

/// The notebook folder.
pub struct Folder {
    root: PathBuf,
}

impl Folder {
    pub fn new(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        Ok(Folder {
            root: std::fs::canonicalize(root.into())?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The notebooks under the folder, newest first.
    pub fn list(&self) -> Vec<Listed> {
        let mut found = Vec::new();
        walk(&self.root, &self.root, 0, &mut found);
        found.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
        found.truncate(MAX_LISTED);
        found
    }

    /// Reads notebook `path`: the notebook and its version.
    pub fn read(&self, path: &str) -> Result<(Notebook, String), Refusal> {
        let file = self.resolve(path)?;
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refusal::Missing),
            Err(e) => return Err(Refusal::Io(e)),
        };
        let notebook = parse(&bytes)?;
        Ok((notebook, version(&bytes)))
    }

    /// Writes `notebook` to `path` if the file is still at `base` (`None`: if there is no file yet); returns the new
    /// version. The file is written beside its place and moved there, so a reader never sees half of it.
    pub fn write(&self, path: &str, notebook: &Notebook, base: Option<&str>) -> Result<String, Refusal> {
        let file = self.resolve(path)?;
        let current = match std::fs::read(&file) {
            Ok(bytes) => Some(version(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Refusal::Io(e)),
        };
        if current.as_deref() != base {
            return Err(Refusal::Changed { version: current });
        }
        let mut text = serde_json::to_string_pretty(notebook).map_err(|e| Refusal::Invalid(e.to_string()))?;
        text.push('\n');
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let temporary = file.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, text.as_bytes()).map_err(Refusal::Io)?;
        if let Err(e) = std::fs::rename(&temporary, &file) {
            let _ = std::fs::remove_file(&temporary);
            return Err(Refusal::Io(e));
        }
        Ok(version(text.as_bytes()))
    }

    /// The file of notebook `path`, checked to be inside the folder.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, Refusal> {
        let relative = Path::new(path);
        if !path.ends_with(".pnb") || path.len() <= ".pnb".len() {
            return Err(Refusal::BadPath(format!("{path}: a notebook's name ends in .pnb")));
        }
        for component in relative.components() {
            match component {
                Component::Normal(name) if !name.to_string_lossy().starts_with('.') => {}
                _ => {
                    return Err(Refusal::BadPath(format!(
                        "{path}: not a path inside the notebook folder"
                    )));
                }
            }
        }
        let file = self.root.join(relative);
        // the folder it is in must exist and be inside the root once links are followed
        let parent = file.parent().ok_or_else(|| Refusal::BadPath(path.to_string()))?;
        let real_parent =
            std::fs::canonicalize(parent).map_err(|_| Refusal::BadPath(format!("{path}: no such folder")))?;
        if !real_parent.starts_with(&self.root) {
            return Err(Refusal::BadPath(format!(
                "{path}: not a path inside the notebook folder"
            )));
        }
        let file = real_parent.join(file.file_name().unwrap_or_default());
        // a link in the notebook's own place may not lead out either
        if let Ok(real) = std::fs::canonicalize(&file)
            && !real.starts_with(&self.root)
        {
            return Err(Refusal::BadPath(format!(
                "{path}: not a path inside the notebook folder"
            )));
        }
        Ok(file)
    }

    /// `file` as a path inside the folder, if it is in it.
    pub fn relative(&self, file: &Path) -> Option<String> {
        let parent = std::fs::canonicalize(file.parent()?).ok()?;
        let inside = parent.strip_prefix(&self.root).ok()?.join(file.file_name()?);
        Some(
            inside
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
        )
    }
}

/// A notebook from the bytes of its file.
pub fn parse(bytes: &[u8]) -> Result<Notebook, Refusal> {
    let notebook: Notebook =
        serde_json::from_slice(bytes).map_err(|e| Refusal::Invalid(format!("not a notebook file: {e}")))?;
    if notebook.format != FORMAT {
        return Err(Refusal::Invalid(format!(
            "a notebook of format {:?}; this version reads {FORMAT}",
            notebook.format
        )));
    }
    Ok(notebook)
}

/// The version of a file: the SHA-256 of its bytes, in hex.
pub fn version(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<Listed>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth < MAX_DEPTH {
            walk(root, &path, depth + 1, found);
        } else if kind.is_file() && name.ends_with(".pnb") {
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let Ok(inside) = path.strip_prefix(root) else { continue };
            let path = inside
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            found.push(Listed {
                path,
                modified,
                size: meta.len(),
            });
        }
        if found.len() >= MAX_LISTED * 2 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (Folder, PathBuf) {
        let dir = std::env::temp_dir().join(format!("pintail-notebook-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        (Folder::new(&dir).unwrap(), dir)
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn notebook(source: &str) -> Notebook {
        Notebook {
            format: FORMAT.into(),
            database: None,
            cells: vec![Cell {
                id: "a".into(),
                kind: CellKind::Sql,
                source: source.into(),
            }],
        }
    }

    #[test]
    fn paths_stay_inside_the_folder() {
        let (folder, dir) = folder();
        for bad in [
            "../x.pnb",
            "/etc/x.pnb",
            "x.txt",
            ".pnb",
            ".hidden/x.pnb",
            "sub/../../x.pnb",
            "missing/x.pnb",
        ] {
            assert!(matches!(folder.resolve(bad), Err(Refusal::BadPath(_))), "{bad}");
        }
        assert!(folder.resolve("a.pnb").is_ok());
        assert!(folder.resolve("sub/b.pnb").is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("out")).unwrap();
            assert!(matches!(folder.resolve("out/x.pnb"), Err(Refusal::BadPath(_))));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_needs_the_version_it_was_made_from() {
        let (folder, dir) = folder();
        assert!(matches!(folder.read("a.pnb"), Err(Refusal::Missing)));
        let v1 = folder.write("a.pnb", &notebook("SELECT 1"), None).unwrap();
        // a second create of the same file is refused
        assert!(matches!(
            folder.write("a.pnb", &notebook("SELECT 2"), None),
            Err(Refusal::Changed { .. })
        ));
        let v2 = folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        assert!(
            matches!(folder.write("a.pnb", &notebook("SELECT 3"), Some(&v1)), Err(Refusal::Changed { version: Some(v) }) if v == v2)
        );
        let (read, version) = folder.read("a.pnb").unwrap();
        assert_eq!((read, version), (notebook("SELECT 2"), v2));
        folder.write("sub/b.pnb", &notebook("SELECT 4"), None).unwrap();
        let listed: Vec<String> = folder.list().into_iter().map(|l| l.path).collect();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&"a.pnb".to_string()) && listed.contains(&"sub/b.pnb".to_string()));
        // no temporary files are left behind
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn other_files_are_not_notebooks() {
        assert!(matches!(parse(b"{}"), Err(Refusal::Invalid(_))));
        assert!(matches!(
            parse(br#"{"format":"x/9","cells":[]}"#),
            Err(Refusal::Invalid(_))
        ));
        assert!(
            parse(br#"{"format":"pintail-notebook/1","cells":[{"id":"a","kind":"markdown","source":"hi"}]}"#).is_ok()
        );
    }
}
