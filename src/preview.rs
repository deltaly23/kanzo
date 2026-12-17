//! Local preview policy lives here, independently of HTTP and browser rendering.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use serde::Serialize;

/// Limit memory, JSON expansion and DOM work. Don't read a partial Unicode document.
const MAX_TEXT: usize = 1024 * 1024;
const MAX_IMAGE: usize = 8 * 1024 * 1024;
// Formatted previews are optional: large documents can still open as source.
const MAX_MARKDOWN_SOURCE: usize = 256 * 1024;
const MAX_MARKDOWN_HTML: usize = 512 * 1024;

#[derive(Debug, Serialize)]
pub struct Preview {
    kind: Format,
    name: String,
    text: String,
    utf8_bom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<PreviewImage>,
}

#[derive(Debug, Serialize)]
struct PreviewImage {
    mime: &'static str,
    base64: String,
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

pub struct SharedFile {
    pub name: String,
    pub file: File,
    pub len: u64,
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
        let SharedFile { name, file, len } = self.open(path)?;
        if let Some(format) = Renderer::for_path(path) {
            match format.render(name.clone(), file, len) {
                Ok(preview) => return Ok(preview),
                Err(Error::Unsupported | Error::TooLarge) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Preview { kind: Format::Download, name, text: String::new(), utf8_bom: false, html: None, image: None })
    }

    pub fn open(&self, path: &Path) -> Result<SharedFile, Error> {
        if !local_absolute(path) {
            return Err(Error::NotShared);
        }
        if let Some(entry) = self.files.get(path) {
            return open_file(&entry.dir, &entry.leaf);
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
        open_file(parent.as_ref().unwrap_or(root), leaf)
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

fn open_file(dir: &Dir, name: &OsStr) -> Result<SharedFile, Error> {
    let path = Path::new(name);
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
    Ok(SharedFile { name: name.to_string_lossy().into_owned(), file, len: metadata.len() })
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    Text,
    Markdown,
    Code,
    Image,
    Download,
}

enum Renderer {
    Text(Format),
    Image(Raster),
}

impl Renderer {
    fn for_path(path: &Path) -> Option<Self> {
        if matches!(path.file_name()?.to_str()?.to_ascii_lowercase().as_str(), "dockerfile" | "makefile") {
            return Some(Self::Text(Format::Code));
        }
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "md" | "markdown" => Some(Self::Text(Format::Markdown)),
            "txt" | "csv" | "tsv" | "log" | "json" | "yaml" | "yml" | "toml" => Some(Self::Text(Format::Text)),
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "py" | "pyw" | "rs" | "go" | "cs" | "fs"
            | "fsx" | "java" | "kt" | "kts" | "c" | "h" | "cpp" | "hpp" | "cc" | "cxx" | "rb" | "php" | "swift"
            | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "sql" | "lua" | "html" | "htm" | "xml"
            | "css" | "scss" | "sass" | "less" | "vue" | "svelte" | "dart" | "razor" | "xaml" => {
                Some(Self::Text(Format::Code))
            }
            "jpg" | "jpeg" => Some(Self::Image(Raster::Jpeg)),
            "png" => Some(Self::Image(Raster::Png)),
            "gif" => Some(Self::Image(Raster::Gif)),
            "webp" => Some(Self::Image(Raster::Webp)),
            "avif" => Some(Self::Image(Raster::Avif)),
            _ => None,
        }
    }

    fn render(self, name: String, file: File, len: u64) -> Result<Preview, Error> {
        let limit = match self {
            Self::Text(_) => MAX_TEXT,
            Self::Image(_) => MAX_IMAGE,
        };
        if len > limit as u64 {
            return Err(Error::TooLarge);
        }
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|_| Error::Unavailable)?;
        if bytes.len() > limit {
            return Err(Error::TooLarge);
        }
        match self {
            Self::Text(kind) => render_text(kind, name, bytes),
            Self::Image(raster) => {
                let mime = raster.mime(&bytes).ok_or(Error::Unsupported)?;
                Ok(Preview {
                    kind: Format::Image,
                    name,
                    text: String::new(),
                    utf8_bom: false,
                    html: None,
                    image: Some(PreviewImage { mime, base64: STANDARD.encode(bytes) }),
                })
            }
        }
    }
}

fn render_text(kind: Format, name: String, bytes: Vec<u8>) -> Result<Preview, Error> {
    let text = String::from_utf8(bytes).map_err(|_| Error::Unsupported)?;
    let utf8_bom = text.starts_with('\u{feff}');
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    // Form feed is valid in source files (for example, Python).
    if text
        .chars()
        .any(|c| c.is_control() && !(matches!(c, '\n' | '\r' | '\t') || kind == Format::Code && c == '\u{c}'))
    {
        return Err(Error::Unsupported);
    }
    let html = (kind == Format::Markdown).then(|| render_markdown(text)).flatten();
    Ok(Preview { kind, name, text: text.to_owned(), utf8_bom, html, image: None })
}

enum Raster {
    Jpeg,
    Png,
    Gif,
    Webp,
    Avif,
}

impl Raster {
    // Require the extension and signature to agree; never preview active types such as SVG.
    // The browser's raster decoder checks the rest of the file.
    fn mime(&self, bytes: &[u8]) -> Option<&'static str> {
        match self {
            Self::Jpeg if bytes.starts_with(&[0xff, 0xd8, 0xff]) => Some("image/jpeg"),
            Self::Png if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Some("image/png"),
            Self::Gif if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => Some("image/gif"),
            Self::Webp if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => Some("image/webp"),
            Self::Avif if bytes.get(4..8) == Some(b"ftyp") && matches!(bytes.get(8..12), Some(b"avif" | b"avis")) => {
                Some("image/avif")
            }
            _ => None,
        }
    }
}

fn render_markdown(text: &str) -> Option<String> {
    if text.len() > MAX_MARKDOWN_SOURCE || text.trim().is_empty() {
        return None;
    }

    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(text, options).filter_map(|event| match event {
        // Escape literal HTML. Keep the labels of links and images, without activating
        // navigation, loading remote images, or requesting other files from the host.
        Event::Html(raw) | Event::InlineHtml(raw) => Some(Event::Text(raw)),
        Event::Start(Tag::Link { .. } | Tag::Image { .. }) | Event::End(TagEnd::Link | TagEnd::Image) => None,
        _ => Some(event),
    });
    let mut output = String::new();
    html::push_html(&mut output, events);
    (!output.trim().is_empty() && output.len() <= MAX_MARKDOWN_HTML).then_some(output)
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
        let Preview { name, text, .. } = catalog.read(&allowed).unwrap();
        assert_eq!(name, "shared note.TXT");
        assert_eq!(text, "shared");
        fs::write(&allowed, "updated").unwrap();
        let Preview { text, .. } = catalog.read(&allowed).unwrap();
        assert_eq!(text, "updated");
    }

    #[test]
    fn limits_and_utf8_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.txt");
        let catalog = Catalog::new(std::slice::from_ref(&path), &[]).unwrap();
        fs::write(&path, "\u{feff}Café\r\n<b>plain</b>").unwrap();
        let Preview { text, utf8_bom, .. } = catalog.read(&path).unwrap();
        assert_eq!(text, "Café\r\n<b>plain</b>");
        assert!(utf8_bom);
        fs::write(&path, []).unwrap();
        let Preview { text, .. } = catalog.read(&path).unwrap();
        assert!(text.is_empty());
        for bytes in [&[0, 65][..], &[0xff, 0xfe][..]] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(catalog.read(&path).unwrap().kind, Format::Download);
        }
        fs::write(&path, vec![b'x'; MAX_TEXT + 1]).unwrap();
        assert_eq!(catalog.read(&path).unwrap().kind, Format::Download);
    }

    #[test]
    fn code_preview_preserves_source_without_rendering_markup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shared");
        fs::create_dir(&root).unwrap();
        let catalog = Catalog::new(&[], std::slice::from_ref(&root)).unwrap();
        let source = "<script>example()</script>\r\n\tprint('Olá')\n";
        for name in ["example.JS", "example.py", "example.rs", "example.html", "Dockerfile"] {
            let path = root.join(name);
            fs::write(&path, format!("\u{feff}{source}")).unwrap();
            let preview = catalog.read(&path).unwrap();
            assert_eq!(preview.kind, Format::Code);
            assert_eq!(preview.text, source);
            assert!(preview.utf8_bom);
            assert!(preview.html.is_none());
            assert!(preview.image.is_none());
        }
        let path = root.join("binary.py");
        fs::write(&path, [0, 240, 16]).unwrap();
        assert_eq!(catalog.read(&path).unwrap().kind, Format::Download);
    }

    #[test]
    fn raster_previews_preserve_original_bytes_and_fall_back_to_download() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shared");
        fs::create_dir(&root).unwrap();
        let catalog = Catalog::new(&[], std::slice::from_ref(&root)).unwrap();
        let bytes = STANDARD.decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7").unwrap();
        let gif = root.join("photo.GIF");
        fs::write(&gif, &bytes).unwrap();
        let preview = catalog.read(&gif).unwrap();
        assert_eq!(preview.kind, Format::Image);
        let image = preview.image.unwrap();
        assert_eq!(image.mime, "image/gif");
        assert_eq!(STANDARD.decode(image.base64).unwrap(), bytes);
        let png = root.join("not-a-photo.png");
        fs::write(&png, &bytes).unwrap();
        assert_eq!(catalog.read(&png).unwrap().kind, Format::Download);
        let svg = root.join("picture.svg");
        fs::write(&svg, "<svg/>").unwrap();
        assert_eq!(catalog.read(&svg).unwrap().kind, Format::Download);
        fs::OpenOptions::new().write(true).open(&gif).unwrap().set_len(MAX_IMAGE as u64 + 1).unwrap();
        assert_eq!(catalog.read(&gif).unwrap().kind, Format::Download);
        let hidden = root.join(".hidden.gif");
        fs::write(&hidden, &bytes).unwrap();
        assert_eq!(catalog.read(&hidden).unwrap_err(), Error::NotShared);
        let outside = tmp.path().join("not-shared.gif");
        fs::write(&outside, bytes).unwrap();
        assert_eq!(catalog.read(&outside).unwrap_err(), Error::NotShared);
    }

    #[test]
    fn markdown_keeps_the_source_and_formats_common_elements_without_loading_resources() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("notes.MARKDOWN");
        let text = "# Café\n\n- **one**\n- ~~two~~\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n\
                    ```rs\nlet x = 1;\n```\n\n<b>literal</b> [linked text](other.md) ![cover image](cover.png)";
        fs::write(&path, text).unwrap();
        let preview = Catalog::new(std::slice::from_ref(&path), &[]).unwrap().read(&path).unwrap();
        assert_eq!(preview.kind, Format::Markdown);
        assert_eq!(preview.text, text);
        let output = preview.html.unwrap();
        for expected in [
            "<h1>Café</h1>",
            "<ul>",
            "<strong>one</strong>",
            "<del>two</del>",
            "<table>",
            "<pre><code",
            "&lt;b&gt;literal&lt;/b&gt;",
            "linked text",
            "cover image",
        ] {
            assert!(output.contains(expected), "{expected} missing from {output}");
        }
        for disallowed in ["<b>", "<a ", "<img ", "other.md", "cover.png"] {
            assert!(!output.contains(disallowed), "{disallowed} in {output}");
        }
    }

    #[test]
    fn large_markdown_falls_back_to_the_complete_source() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("large.md");
        let content = "# Keep the source\n".repeat(MAX_MARKDOWN_SOURCE / 10);
        fs::write(&path, &content).unwrap();
        let preview = Catalog::new(std::slice::from_ref(&path), &[]).unwrap().read(&path).unwrap();
        let response = serde_json::to_value(preview).unwrap();
        assert_eq!(response["kind"], "markdown");
        assert_eq!(response["text"], content);
        assert!(response.get("html").is_none());
        assert!(render_markdown(" \n").is_none());
    }

    #[test]
    fn an_unpreviewable_regular_file_is_download_only_inside_an_approved_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shared");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let public = nested.join("archive.zip");
        let outside = tmp.path().join("outside.zip");
        fs::write(&public, [0, 16, 255]).unwrap();
        fs::write(&outside, [0, 32, 255]).unwrap();
        let catalog = Catalog::new(&[], &[root]).unwrap();
        let preview = serde_json::to_value(catalog.read(&public).unwrap()).unwrap();
        assert_eq!(preview["kind"], "download");
        assert_eq!(preview["name"], "archive.zip");
        assert_eq!(preview["text"], "");
        let mut bytes = Vec::new();
        let mut download = catalog.open(&public).unwrap();
        assert_eq!(download.len, 3);
        download.file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [0, 16, 255]);
        assert!(matches!(catalog.open(&outside), Err(Error::NotShared)));
        assert_eq!(catalog.read(&nested).unwrap_err(), Error::Unavailable);
        fs::remove_file(&public).unwrap();
        assert!(matches!(catalog.open(&public), Err(Error::Unavailable)));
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
            let Preview { text, .. } = catalog.read(&file).unwrap();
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
