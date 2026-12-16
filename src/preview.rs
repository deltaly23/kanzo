//! Local preview policy lives here, independently of HTTP and browser rendering.
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, OpenOptions};
use serde::Serialize;

/// Limit memory, JSON expansion and DOM work. Don't read a partial Unicode document.
const MAX_TEXT: usize = 1024 * 1024;

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preview {
    Text { name: String, text: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    NotShared,
    Unavailable,
    Unsupported,
    TooLarge,
}

/// Request paths only look up a configured entry; nothing supplied by the browser reaches
/// the filesystem. Pin the parent directory, then open the configured leaf without following
/// symlinks. Replacements by normal editor saves are visible without reopening the directory.
pub struct Catalog(HashMap<PathBuf, Entry>);

struct Entry {
    dir: Dir,
    leaf: OsString,
}

impl Catalog {
    pub fn new(paths: &[PathBuf]) -> Result<Self> {
        let mut entries = HashMap::new();
        for path in paths {
            ensure!(local_absolute(path), "preview_files expects a local absolute file path: {}", path.display());
            let name = path
                .file_name()
                .filter(|name| valid_leaf(name.to_str().unwrap_or_default()))
                .with_context(|| format!("invalid file name in preview_files: {}", path.display()))?;
            let parent = path.parent().context("preview_files entry has no parent")?;
            let dir = Dir::open_ambient_dir(parent, ambient_authority())
                .with_context(|| format!("cannot open preview_files directory {}", parent.display()))?;
            entries.insert(path.clone(), Entry { dir, leaf: name.to_os_string() });
        }
        Ok(Self(entries))
    }

    pub fn read(&self, path: &Path) -> Result<Preview, Error> {
        let entry = self.0.get(path).ok_or(Error::NotShared)?;
        let path = Path::new(&entry.leaf);
        let format = Format::for_path(path).ok_or(Error::Unsupported)?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            // If a local process replaces the entry with a pipe, opening it must not block.
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = entry.dir.open_with(path, &options).map_err(|_| Error::Unavailable)?;
        let metadata = file.metadata().map_err(|_| Error::Unavailable)?;
        if !metadata.is_file() {
            return Err(Error::Unavailable);
        }
        format.render(entry.leaf.to_string_lossy().into_owned(), file, metadata.len())
    }
}

fn local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return false;
    }
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

fn valid_leaf(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.chars().any(char::is_control) {
        return false;
    }
    #[cfg(windows)]
    {
        // No NTFS streams, trailing-dot aliases or DOS device names (even with an extension).
        if name.contains(':') || name.ends_with(['.', ' ']) {
            return false;
        }
        let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"].iter().any(|p| {
                stem.strip_prefix(p)
                    .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
            })
        {
            return false;
        }
    }
    true
}

enum Format {
    Text,
}

impl Format {
    fn for_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "txt" | "md" | "markdown" | "csv" | "tsv" | "log" | "json" | "yaml" | "yml" | "toml" => Some(Self::Text),
            _ => None,
        }
    }

    fn render(self, name: String, file: File, len: u64) -> Result<Preview, Error> {
        match self {
            Self::Text => {
                if len > MAX_TEXT as u64 {
                    return Err(Error::TooLarge);
                }
                let mut bytes = Vec::new();
                file.take(MAX_TEXT as u64 + 1).read_to_end(&mut bytes).map_err(|_| Error::Unavailable)?;
                if bytes.len() > MAX_TEXT {
                    return Err(Error::TooLarge);
                }
                let text = String::from_utf8(bytes).map_err(|_| Error::Unsupported)?;
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
                    return Err(Error::Unsupported);
                }
                Ok(Preview::Text { name, text: text.to_owned() })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn disabled_by_default_and_requires_the_exact_shared_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed = tmp.path().join("shared note.TXT");
        let not_allowed = tmp.path().join("private.txt");
        fs::write(&allowed, "shared").unwrap();
        fs::write(&not_allowed, "private").unwrap();
        assert_eq!(Catalog::new(&[]).unwrap().read(&allowed).unwrap_err(), Error::NotShared);
        let catalog = Catalog::new(std::slice::from_ref(&allowed)).unwrap();
        assert_eq!(catalog.read(&not_allowed).unwrap_err(), Error::NotShared);
        let Preview::Text { name, text } = catalog.read(&allowed).unwrap();
        assert_eq!(name, "shared note.TXT");
        assert_eq!(text, "shared");
        fs::write(&allowed, "updated").unwrap();
        let Preview::Text { text, .. } = catalog.read(&allowed).unwrap();
        assert_eq!(text, "updated");
    }

    #[test]
    fn limits_and_utf8_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.txt");
        let unsupported = tmp.path().join("notes.pdf");
        let catalog = Catalog::new(&[path.clone(), unsupported.clone()]).unwrap();
        fs::write(&path, "\u{feff}Café\n<script>plain</script>").unwrap();
        let Preview::Text { text, .. } = catalog.read(&path).unwrap();
        assert_eq!(text, "Café\n<script>plain</script>");
        fs::write(&path, []).unwrap();
        let Preview::Text { text, .. } = catalog.read(&path).unwrap();
        assert!(text.is_empty());
        for bytes in [&[0, 65][..], &[0xff, 0xfe][..]] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(catalog.read(&path).unwrap_err(), Error::Unsupported);
        }
        fs::write(&path, vec![b'x'; MAX_TEXT + 1]).unwrap();
        assert_eq!(catalog.read(&path).unwrap_err(), Error::TooLarge);
        assert_eq!(catalog.read(&unsupported).unwrap_err(), Error::Unsupported);
    }

    #[cfg(unix)]
    #[test]
    fn configured_entry_cannot_follow_a_symlink_or_open_a_directory() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.txt");
        let private = tmp.path().join("private.txt");
        fs::write(&private, "private").unwrap();
        let catalog = Catalog::new(std::slice::from_ref(&path)).unwrap();
        symlink(&private, &path).unwrap();
        assert_eq!(catalog.read(&path).unwrap_err(), Error::Unavailable);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(catalog.read(&path).unwrap_err(), Error::Unavailable);
    }
}
