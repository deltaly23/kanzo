//! Local preview policy lives here, independently of HTTP and browser rendering.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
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

/// Exact paths resolve only to configured entries. Recursive scopes open requested files
/// relative to pinned directory handles, with no symlinks at any requested component.
pub struct Catalog {
    files: HashMap<PathBuf, Entry>,
    dirs: Vec<(PathBuf, Dir)>,
}

struct Entry {
    dir: Dir,
    leaf: OsString,
}

impl Catalog {
    pub fn new(files: &[PathBuf], dirs: &[PathBuf]) -> Result<Self> {
        let files = files
            .iter()
            .map(|path| Ok((path.clone(), configured_entry(path, "preview_files")?)))
            .collect::<Result<_>>()?;
        let dirs = dirs
            .iter()
            .map(|path| {
                let entry = configured_entry(path, "preview_dirs")?;
                let root = open_subdir(&entry.dir, &entry.leaf)
                    .with_context(|| format!("cannot open preview_dirs folder {}", path.display()))?;
                Ok((path.clone(), root))
            })
            .collect::<Result<_>>()?;
        Ok(Self { files, dirs })
    }

    pub fn read(&self, path: &Path) -> Result<Preview, Error> {
        if !local_absolute(path) {
            return Err(Error::NotShared);
        }
        if let Some(entry) = self.files.get(path) {
            return read_file(&entry.dir, &entry.leaf);
        }

        // Match components, never string prefixes. A more specific approved scope wins.
        let (_, root, relative) = self
            .dirs
            .iter()
            .filter_map(|(scope, dir)| path.strip_prefix(scope).ok().map(|rel| (scope, dir, rel)))
            .max_by_key(|(scope, _, _)| scope.components().count())
            .ok_or(Error::NotShared)?;
        let leaf = relative.file_name().ok_or(Error::NotShared)?;
        if !relative.components().all(|c| {
            matches!(c, Component::Normal(name)
            if name.to_str().is_some_and(valid_component))
        }) {
            return Err(Error::NotShared);
        }

        // Walk without following symlinks. A rename between checking and opening cannot
        // substitute an unchecked component, since each open is relative to the last handle.
        let mut parent = None;
        for component in relative.parent().ok_or(Error::NotShared)?.components() {
            parent = Some(
                open_subdir(parent.as_ref().unwrap_or(root), component.as_os_str()).map_err(|_| Error::Unavailable)?,
            );
        }
        read_file(parent.as_ref().unwrap_or(root), leaf)
    }
}

fn configured_entry(path: &Path, setting: &str) -> Result<Entry> {
    ensure!(local_absolute(path), "{setting} expects a local absolute path: {}", path.display());
    let name = path
        .file_name()
        .filter(|name| name.to_str().is_some_and(valid_component))
        .with_context(|| format!("invalid path in {setting}: {}", path.display()))?;
    let parent = path.parent().context("preview entry has no parent")?;
    let dir = Dir::open_ambient_dir(parent, ambient_authority())
        .with_context(|| format!("cannot open {setting} parent folder {}", parent.display()))?;
    Ok(Entry { dir, leaf: name.to_os_string() })
}

fn open_subdir(dir: &Dir, name: &OsStr) -> std::io::Result<Dir> {
    let sub = dir.open_dir_nofollow(name)?;
    if !ordinary(&sub.dir_metadata()?) {
        return Err(std::io::Error::other("preview directories cannot be links"));
    }
    Ok(sub)
}

fn ordinary(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT also covers Windows junctions and mount points.
        !metadata.is_symlink() && metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.is_symlink()
    }
}

fn read_file(dir: &Dir, name: &OsStr) -> Result<Preview, Error> {
    let path = Path::new(name);
    let format = Format::for_path(path).ok_or(Error::Unsupported)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        // If a local process replaces the entry with a pipe, opening it must not block.
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(path, &options).map_err(|_| Error::Unavailable)?;
    let metadata = file.metadata().map_err(|_| Error::Unavailable)?;
    if !metadata.is_file() || !ordinary(&metadata) {
        return Err(Error::Unavailable);
    }
    format.render(name.to_string_lossy().into_owned(), file, metadata.len())
}

fn local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return false;
    }
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

fn valid_component(name: &str) -> bool {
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
        assert_eq!(Catalog::new(&[], &[]).unwrap().read(&allowed).unwrap_err(), Error::NotShared);
        let catalog = Catalog::new(std::slice::from_ref(&allowed), &[]).unwrap();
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
        let catalog = Catalog::new(&[path.clone(), unsupported.clone()], &[]).unwrap();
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

    #[test]
    fn a_folder_approves_new_text_files_at_any_depth_and_nothing_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shared");
        fs::create_dir(&root).unwrap();
        let exact = tmp.path().join("one.txt");
        let catalog = Catalog::new(std::slice::from_ref(&exact), std::slice::from_ref(&root)).unwrap();
        let nested = root.join("new").join("deep");
        fs::create_dir_all(&nested).unwrap();
        for folder in [&root, &nested] {
            let file = folder.join("café.txt");
            fs::write(&file, "Olá").unwrap();
            let Preview::Text { text, .. } = catalog.read(&file).unwrap();
            assert_eq!(text, "Olá");
        }
        let other = tmp.path().join("shared-private");
        fs::create_dir(&other).unwrap();
        let private = other.join("notes.txt");
        fs::write(&private, "private").unwrap();
        assert_eq!(catalog.read(&private).unwrap_err(), Error::NotShared);
        fs::write(&exact, "explicitly shared").unwrap();
        assert!(catalog.read(&exact).is_ok());

        let hidden = root.join(".internal");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("notes.txt"), "private").unwrap();
        assert_eq!(catalog.read(&hidden.join("notes.txt")).unwrap_err(), Error::NotShared);
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_folder_does_not_follow_linked_subfolders_or_files() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shared");
        let other = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        let file = other.join("notes.txt");
        fs::write(&file, "private").unwrap();
        symlink(&other, root.join("shortcut")).unwrap();
        symlink(&file, root.join("shortcut.txt")).unwrap();
        let catalog = Catalog::new(&[], std::slice::from_ref(&root)).unwrap();
        assert_eq!(catalog.read(&root.join("shortcut/notes.txt")).unwrap_err(), Error::Unavailable);
        assert_eq!(catalog.read(&root.join("shortcut.txt")).unwrap_err(), Error::Unavailable);
        assert!(Catalog::new(&[], &[root.join("shortcut")]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn configured_entry_cannot_follow_a_symlink_or_open_a_directory() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.txt");
        let private = tmp.path().join("private.txt");
        fs::write(&private, "private").unwrap();
        let catalog = Catalog::new(std::slice::from_ref(&path), &[]).unwrap();
        symlink(&private, &path).unwrap();
        assert_eq!(catalog.read(&path).unwrap_err(), Error::Unavailable);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(catalog.read(&path).unwrap_err(), Error::Unavailable);
    }
}
