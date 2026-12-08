//! Fast parallel line counter behind the `lc` CLI, usable as a library.
//!
//! ```no_run
//! use std::path::Path;
//!
//! // Every text file under a folder, .gitignore respected.
//! let report = lc::count(Path::new("C:/some/dir"), &lc::CountOptions::default()).unwrap();
//! println!("{} lines in {} files", report.total.lines, report.total.files);
//! for ext in &report.by_ext {
//!     println!("{:>8} {}", ext.counts.lines, ext.extension);
//! }
//!
//! // Only .rs and .ts files, with per-file results and a folder tree.
//! let opts = lc::CountOptions {
//!     include_ext: vec!["rs".into(), "ts".into()],
//!     keep_files: true,
//!     ..Default::default()
//! };
//! let report = lc::count(Path::new("C:/some/dir"), &opts).unwrap();
//! let tree = report.tree(2);
//! # let _ = tree;
//! ```
//!
//! # Which files are counted
//!
//! * The walk respects `.gitignore`, `.ignore` and git exclude files
//!   ([`CountOptions::gitignore`]), skips dot-files unless
//!   [`CountOptions::all`], never follows symlinks, and never enters `.git`.
//! * Files with a well-known binary extension (`exe`, `png`, `zip`, …) are
//!   skipped without being opened. Every other file is read, and skipped as
//!   binary if its first chunk contains a NUL byte. UTF-16 files (with a BOM)
//!   count as text.
//! * [`CountOptions::exclude_ext`] always wins; with
//!   [`CountOptions::include_ext`] set, only those extensions are read.
//!
//! # What a "line" is
//!
//! The number of `\n`, plus one if the file doesn't end with `\n`, so `CRLF`
//! and `LF` files count the same and an empty file has 0 lines. A blank line
//! contains only spaces, tabs or `\r`.

use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Read buffer per worker thread.
const BUF_SIZE: usize = 256 * 1024;

/// Shared handle to a running [`count`]: read progress or cancel it from
/// another thread. Pass it in via [`CountOptions::handle`].
#[derive(Debug, Default)]
pub struct CountHandle {
    current_file: Mutex<PathBuf>,
    files_done: AtomicU64,
    lines: AtomicU64,
    cancelled: AtomicBool,
}

impl CountHandle {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// The file most recently counted by any thread.
    pub fn current_file(&self) -> PathBuf {
        self.current_file
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    /// Number of text files counted so far.
    pub fn files_done(&self) -> u64 {
        self.files_done.load(Ordering::Relaxed)
    }

    /// Lines counted so far.
    pub fn lines_so_far(&self) -> u64 {
        self.lines.load(Ordering::Relaxed)
    }

    /// Stops the count as soon as possible; [`count`] then returns an
    /// [`io::ErrorKind::Interrupted`] error.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn record(&self, path: &Path, lines: u64) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
        self.lines.fetch_add(lines, Ordering::Relaxed);
        // Skip the update if another thread holds the lock; it's only a display hint.
        if let Ok(mut current) = self.current_file.try_lock() {
            current.clear();
            current.push(path);
        }
    }
}

/// What to count.
#[derive(Debug, Clone)]
pub struct CountOptions {
    /// Only read files with these extensions (dot optional, case-insensitive).
    /// Empty: every text file.
    pub include_ext: Vec<String>,
    /// Never read files with these extensions. Wins over `include_ext`.
    pub exclude_ext: Vec<String>,
    /// Skip files and folders with these exact names (case-insensitive),
    /// e.g. `node_modules`. `.git` is always skipped.
    pub exclude: Vec<String>,
    /// Include dot-files and dot-folders.
    pub all: bool,
    /// Respect `.gitignore`, `.ignore` and git exclude files (also outside
    /// a git repository).
    pub gitignore: bool,
    /// Skip files bigger than this many bytes.
    pub max_file_size: Option<u64>,
    /// Also count blank lines (a little slower).
    pub blank_lines: bool,
    /// Return per-file results in [`Report::files`]; needed for [`Report::tree`].
    pub keep_files: bool,
    /// Worker threads; `None` uses all cores.
    pub threads: Option<usize>,
    /// Progress and cancellation.
    pub handle: Option<Arc<CountHandle>>,
}

impl Default for CountOptions {
    fn default() -> Self {
        Self {
            include_ext: Vec::new(),
            exclude_ext: Vec::new(),
            exclude: Vec::new(),
            all: false,
            gitignore: true,
            max_file_size: None,
            blank_lines: true,
            keep_files: false,
            threads: None,
            handle: None,
        }
    }
}

/// Line statistics for one file or a group of files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Counts {
    pub files: u64,
    pub lines: u64,
    /// Blank lines (0 unless [`CountOptions::blank_lines`]).
    pub blank: u64,
    pub bytes: u64,
}

impl Counts {
    /// Lines that aren't blank.
    pub fn non_blank(&self) -> u64 {
        self.lines - self.blank
    }
}

impl AddAssign for Counts {
    fn add_assign(&mut self, o: Self) {
        self.files += o.files;
        self.lines += o.lines;
        self.blank += o.blank;
        self.bytes += o.bytes;
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct FileCount {
    pub path: PathBuf,
    /// Lowercase, without the dot.
    pub extension: Option<String>,
    pub counts: Counts,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ExtCount {
    /// Lowercase, without the dot; empty for files without an extension.
    pub extension: String,
    pub counts: Counts,
}

/// Result of [`count`].
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Report {
    /// Canonical root path, without the `\\?\` prefix on Windows.
    pub root: PathBuf,
    pub total: Counts,
    /// Sorted by lines, most first.
    pub by_ext: Vec<ExtCount>,
    /// Sorted by path; empty unless [`CountOptions::keep_files`].
    pub files: Vec<FileCount>,
    /// Files skipped as binary.
    pub skipped_binary: u64,
    /// Files or folders that couldn't be read.
    pub errors: u64,
}

/// A file or folder with its line totals, from [`Report::tree`].
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct DirNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// For folders, the sum over everything below them.
    pub counts: Counts,
    /// Sorted by lines, most first, then by name.
    pub children: Vec<DirNode>,
}

impl Report {
    /// Folder totals as a tree down to `depth` levels below the root (1 =
    /// the root's direct children). Files deeper than that roll up into their
    /// folder. Needs [`CountOptions::keep_files`]; otherwise the root has no
    /// children.
    pub fn tree(&self, depth: usize) -> DirNode {
        let mut root = NodeBuilder {
            is_dir: true,
            ..Default::default()
        };
        for file in &self.files {
            root.counts += file.counts;
            let Ok(rel) = file.path.strip_prefix(&self.root) else {
                continue;
            };
            let parts: Vec<_> = rel.components().collect();
            let mut node = &mut root;
            for (i, part) in parts.iter().take(depth).enumerate() {
                let name = part.as_os_str().to_string_lossy().into_owned();
                node = node.children.entry(name).or_default();
                node.is_dir = i + 1 < parts.len();
                node.counts += file.counts;
            }
        }
        let name = self
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string());
        root.finish(name, self.root.clone())
    }
}

#[derive(Default)]
struct NodeBuilder {
    is_dir: bool,
    counts: Counts,
    children: HashMap<String, NodeBuilder>,
}

impl NodeBuilder {
    fn finish(self, name: String, path: PathBuf) -> DirNode {
        let mut children: Vec<DirNode> = self
            .children
            .into_iter()
            .map(|(name, child)| {
                let path = path.join(&name);
                child.finish(name, path)
            })
            .collect();
        children.sort_by(|a, b| {
            b.counts
                .lines
                .cmp(&a.counts.lines)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        DirNode {
            name,
            path,
            is_dir: self.is_dir,
            counts: self.counts,
            children,
        }
    }
}

/// Counts lines in every text file under `root` (a folder or a single file).
///
/// Unreadable files and folders are counted in [`Report::errors`].
/// Returns an [`io::ErrorKind::Interrupted`] error if cancelled.
pub fn count(root: &Path, opts: &CountOptions) -> io::Result<Report> {
    fs::metadata(root)?;
    let root = strip_verbatim(root.canonicalize()?);

    let mut exclude: Vec<String> = opts.exclude.iter().map(|x| x.to_lowercase()).collect();
    exclude.push(".git".into());

    let mut walk = WalkBuilder::new(&root);
    walk.hidden(!opts.all)
        .ignore(opts.gitignore)
        .git_ignore(opts.gitignore)
        .git_global(opts.gitignore)
        .git_exclude(opts.gitignore)
        .parents(opts.gitignore)
        .require_git(false)
        .follow_links(false)
        .max_filesize(opts.max_file_size)
        .threads(opts.threads.unwrap_or(0))
        .filter_entry(move |e| {
            let name = e.file_name().to_string_lossy();
            !exclude.iter().any(|x| eq_folded(&name, x))
        });

    let shared = Shared {
        opts,
        filter: ExtFilter::new(opts),
        acc: Mutex::new(Acc::default()),
    };
    walk.build_parallel().visit(&mut VisitorBuilder { shared: &shared });

    if opts.handle.as_ref().is_some_and(|h| h.is_cancelled()) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "count cancelled"));
    }

    let acc = shared.acc.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut total = Counts::default();
    let mut by_ext: Vec<ExtCount> = acc
        .by_ext
        .into_iter()
        .map(|(extension, counts)| {
            total += counts;
            ExtCount { extension, counts }
        })
        .collect();
    by_ext.sort_by(|a, b| {
        b.counts
            .lines
            .cmp(&a.counts.lines)
            .then_with(|| a.extension.cmp(&b.extension))
    });
    let mut files = acc.files;
    files.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(Report {
        root,
        total,
        by_ext,
        files,
        skipped_binary: acc.skipped_binary,
        errors: acc.errors,
    })
}

/// Counts one file. Returns `None` if it looks binary (NUL byte in the first
/// chunk); its extension isn't checked.
pub fn count_file(path: &Path, blank_lines: bool) -> io::Result<Option<Counts>> {
    let mut buf = vec![0; BUF_SIZE];
    count_reader(File::open(path)?, &mut buf, blank_lines)
}

/// `a` equals the already-lowercased `b`, ignoring case.
fn eq_folded(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!a.is_ascii() && a.to_lowercase() == b)
}

/// Removes `\\?\` that `canonicalize()` adds on Windows.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

enum Decision {
    Skip,
    SkipBinary,
    Read,
}

struct ExtFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl ExtFilter {
    fn new(opts: &CountOptions) -> Self {
        let norm = |list: &[String]| {
            list.iter()
                .map(|e| e.trim().trim_start_matches('.').to_lowercase())
                .filter(|e| !e.is_empty())
                .collect()
        };
        Self {
            include: norm(&opts.include_ext),
            exclude: norm(&opts.exclude_ext),
        }
    }

    /// `ext` is already lowercase.
    fn check(&self, ext: Option<&str>) -> Decision {
        let listed = |list: &[String]| ext.is_some_and(|e| list.iter().any(|x| x == e));
        if listed(&self.exclude) {
            return Decision::Skip;
        }
        if !self.include.is_empty() {
            // An explicitly wanted extension is read even if it's usually binary.
            return if listed(&self.include) {
                Decision::Read
            } else {
                Decision::Skip
            };
        }
        if ext.is_some_and(is_binary_ext) {
            Decision::SkipBinary
        } else {
            Decision::Read
        }
    }
}

/// Extensions that are skipped without opening the file.
fn is_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        // executables, libraries, build output
        "exe" | "dll" | "so" | "dylib" | "o" | "obj" | "a" | "lib" | "pdb" | "exp" | "ilk"
            | "rlib" | "rmeta" | "class" | "jar" | "war" | "pyc" | "pyo" | "pyd" | "wasm"
            | "node" | "bin" | "dat" | "sys" | "msi" | "apk" | "deb" | "rpm" | "dmg" | "iso"
            | "img" | "lockb"
            // databases
            | "db" | "sqlite" | "sqlite3" | "mdb" | "accdb"
            // images
            | "png" | "jpg" | "jpeg" | "gif" | "bmp" | "ico" | "icns" | "tif" | "tiff" | "webp"
            | "avif" | "heic" | "psd" | "raw" | "cr2" | "nef" | "dng" | "xcf"
            // audio / video
            | "mp3" | "mp4" | "m4a" | "m4v" | "wav" | "flac" | "ogg" | "opus" | "aac" | "wma"
            | "avi" | "mkv" | "mov" | "wmv" | "webm" | "flv"
            // archives
            | "zip" | "7z" | "rar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "tar" | "lz4" | "cab"
            // documents
            | "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            // fonts
            | "woff" | "woff2" | "ttf" | "otf" | "eot"
            // 3D / game assets
            | "blend" | "fbx" | "glb" | "3ds" | "pak" | "uasset" | "umap"
    )
}

#[derive(Default)]
struct Acc {
    by_ext: HashMap<String, Counts>,
    files: Vec<FileCount>,
    skipped_binary: u64,
    errors: u64,
}

impl Acc {
    fn merge(&mut self, other: Acc) {
        for (ext, counts) in other.by_ext {
            *self.by_ext.entry(ext).or_default() += counts;
        }
        self.files.extend(other.files);
        self.skipped_binary += other.skipped_binary;
        self.errors += other.errors;
    }
}

struct Shared<'a> {
    opts: &'a CountOptions,
    filter: ExtFilter,
    acc: Mutex<Acc>,
}

struct VisitorBuilder<'s> {
    shared: &'s Shared<'s>,
}

impl<'s> ParallelVisitorBuilder<'s> for VisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(Visitor {
            shared: self.shared,
            buf: vec![0; BUF_SIZE],
            acc: Acc::default(),
        })
    }
}

/// One per walker thread: counts into its own [`Acc`] and merges it into the
/// shared one once, when the thread finishes.
struct Visitor<'s> {
    shared: &'s Shared<'s>,
    buf: Vec<u8>,
    acc: Acc,
}

impl Drop for Visitor<'_> {
    fn drop(&mut self) {
        let acc = std::mem::take(&mut self.acc);
        if let Ok(mut shared) = self.shared.acc.lock() {
            shared.merge(acc);
        }
    }
}

impl ParallelVisitor for Visitor<'_> {
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        let opts = self.shared.opts;
        if opts.handle.as_ref().is_some_and(|h| h.is_cancelled()) {
            return WalkState::Quit;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                self.acc.errors += 1;
                return WalkState::Continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            return WalkState::Continue;
        }

        let path = entry.path();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase());
        match self.shared.filter.check(ext.as_deref()) {
            Decision::Skip => return WalkState::Continue,
            Decision::SkipBinary => {
                self.acc.skipped_binary += 1;
                return WalkState::Continue;
            }
            Decision::Read => {}
        }

        let counts = File::open(path)
            .and_then(|file| count_reader(file, &mut self.buf, opts.blank_lines));
        match counts {
            Ok(Some(counts)) => {
                if let Some(handle) = &opts.handle {
                    handle.record(path, counts.lines);
                }
                if opts.keep_files {
                    self.acc.files.push(FileCount {
                        path: path.to_path_buf(),
                        extension: ext.clone(),
                        counts,
                    });
                }
                *self.acc.by_ext.entry(ext.unwrap_or_default()).or_default() += counts;
            }
            Ok(None) => self.acc.skipped_binary += 1,
            Err(_) => self.acc.errors += 1,
        }
        WalkState::Continue
    }
}

/// Reads until `buf` holds something or the reader is done.
fn read_some<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match r.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Counts lines from `r`, using `buf` (any size > 1) for reading.
/// Returns `None` if the first chunk contains a NUL byte.
fn count_reader<R: Read>(mut r: R, buf: &mut [u8], blank: bool) -> io::Result<Option<Counts>> {
    let n = read_some(&mut r, buf)?;
    let first = &buf[..n];
    if first.starts_with(&[0xFF, 0xFE]) || first.starts_with(&[0xFE, 0xFF]) {
        let mut data = first.to_vec();
        r.read_to_end(&mut data)?;
        return Ok(Some(count_utf16(&data, blank)));
    }
    if memchr::memchr(0, first).is_some() {
        return Ok(None);
    }

    let mut lines = LineCounter::new(blank);
    lines.feed(first);
    loop {
        let n = read_some(&mut r, buf)?;
        if n == 0 {
            break;
        }
        lines.feed(&buf[..n]);
    }
    Ok(Some(lines.finish()))
}

fn is_blank_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

/// Streaming line counter; state carries across chunk boundaries.
struct LineCounter {
    blank_mode: bool,
    counts: Counts,
    /// The current (unfinished) line has a non-blank byte.
    has_content: bool,
    last: Option<u8>,
}

impl LineCounter {
    fn new(blank_mode: bool) -> Self {
        Self {
            blank_mode,
            counts: Counts {
                files: 1,
                ..Default::default()
            },
            has_content: false,
            last: None,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        let Some(&last) = chunk.last() else {
            return;
        };
        self.counts.bytes += chunk.len() as u64;
        self.last = Some(last);
        if !self.blank_mode {
            self.counts.lines += bytecount::count(chunk, b'\n') as u64;
            return;
        }
        let mut start = 0;
        for nl in memchr::memchr_iter(b'\n', chunk) {
            if !self.has_content && chunk[start..nl].iter().all(|&b| is_blank_byte(b)) {
                self.counts.blank += 1;
            }
            self.counts.lines += 1;
            self.has_content = false;
            start = nl + 1;
        }
        if !self.has_content {
            self.has_content = chunk[start..].iter().any(|&b| !is_blank_byte(b));
        }
    }

    fn finish(mut self) -> Counts {
        if self.last.is_some_and(|b| b != b'\n') {
            self.counts.lines += 1;
            if self.blank_mode && !self.has_content {
                self.counts.blank += 1;
            }
        }
        self.counts
    }
}

/// Counts a whole UTF-16 file, `data` starting with its BOM.
fn count_utf16(data: &[u8], blank_mode: bool) -> Counts {
    let little = data.starts_with(&[0xFF, 0xFE]);
    let units = data[2..].chunks_exact(2).map(|p| {
        if little {
            u16::from_le_bytes([p[0], p[1]])
        } else {
            u16::from_be_bytes([p[0], p[1]])
        }
    });
    let mut counts = Counts {
        files: 1,
        bytes: data.len() as u64,
        ..Default::default()
    };
    let mut has_content = false;
    let mut last = None;
    for u in units {
        last = Some(u);
        if u == u16::from(b'\n') {
            counts.lines += 1;
            if blank_mode && !has_content {
                counts.blank += 1;
            }
            has_content = false;
        } else if !(u == 0x20 || u == 0x09 || u == 0x0D) {
            has_content = true;
        }
    }
    if last.is_some_and(|u| u != u16::from(b'\n')) {
        counts.lines += 1;
        if blank_mode && !has_content {
            counts.blank += 1;
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a fresh temp tree:
    /// root/a.txt (3 lines, 1 blank), root/B.RS (2 lines, no trailing \n),
    /// root/sub/c.rs (1 line), root/sub/deep/d.json (4 lines, CRLF, 2 blank),
    /// root/.hid (1 line), root/skip/e.rs (1 line), root/img.png (text, but
    /// skipped by extension), root/blob (binary, NUL byte),
    /// root/.gitignore ("ignored/"), root/ignored/x.txt (1 line)
    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("lc-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join("skip")).unwrap();
        fs::create_dir_all(root.join("ignored")).unwrap();
        fs::write(root.join("a.txt"), "one\n\ntwo\n").unwrap();
        fs::write(root.join("B.RS"), "fn x() {}\n}").unwrap();
        fs::write(root.join("sub/c.rs"), "c\n").unwrap();
        fs::write(root.join("sub/deep/d.json"), "{\r\n  \r\n\r\n}\r\n").unwrap();
        fs::write(root.join(".hid"), "h\n").unwrap();
        fs::write(root.join("skip/e.rs"), "e\n").unwrap();
        fs::write(root.join("img.png"), "not really\n").unwrap();
        fs::write(root.join("blob"), b"ab\0cd\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        fs::write(root.join("ignored/x.txt"), "x\n").unwrap();
        root
    }

    fn ext<'a>(report: &'a Report, e: &str) -> Option<&'a Counts> {
        report
            .by_ext
            .iter()
            .find(|x| x.extension == e)
            .map(|x| &x.counts)
    }

    fn lines(data: &[u8], buf_size: usize) -> Counts {
        let mut buf = vec![0; buf_size];
        count_reader(data, &mut buf, true).unwrap().unwrap()
    }

    #[test]
    fn line_rules() {
        assert_eq!(lines(b"", 64).lines, 0);
        assert_eq!(lines(b"a", 64).lines, 1);
        assert_eq!(lines(b"a\n", 64).lines, 1);
        assert_eq!(lines(b"a\nb", 64).lines, 2);
        assert_eq!(lines(b"\n\n", 64).lines, 2);
        assert_eq!(lines(b"\n\n", 64).blank, 2);
        assert_eq!(lines(b"a\r\nb\r\n", 64).lines, 2);
        let c = lines(b"  \t\r\nx\n   ", 64);
        assert_eq!((c.lines, c.blank, c.bytes), (3, 2, 10));
    }

    #[test]
    fn chunk_boundaries_match_one_chunk() {
        let data = b"fn main() {\n\n    let x = 1;\n   \n\t\n}\nlast  line   \n\n  ";
        let whole = lines(data, 4096);
        assert_eq!((whole.lines, whole.blank), (9, 5));
        for size in 2..20 {
            assert_eq!(lines(data, size), whole, "buffer size {size}");
        }
        let mut buf = vec![0; 3];
        let fast = count_reader(&data[..], &mut buf, false).unwrap().unwrap();
        assert_eq!((fast.lines, fast.blank), (9, 0));
    }

    #[test]
    fn binary_and_utf16() {
        let mut buf = vec![0; 64];
        assert!(count_reader(&b"ab\0c\n"[..], &mut buf, true).unwrap().is_none());

        let text = "a\n\nb";
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let c = count_reader(&le[..], &mut buf, true).unwrap().unwrap();
        assert_eq!((c.lines, c.blank), (3, 1));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        let c = count_reader(&be[..], &mut buf, true).unwrap().unwrap();
        assert_eq!((c.lines, c.blank), (3, 1));
    }

    #[test]
    fn counts_text_files_by_default() {
        let root = fixture("default");
        let report = count(&root, &CountOptions::default()).unwrap();
        // a.txt, B.RS, c.rs, d.json, e.rs. Not: .hid, .gitignore, ignored/, img.png, blob.
        assert_eq!(report.total.files, 5);
        assert_eq!(report.total.lines, 3 + 2 + 1 + 4 + 1);
        assert_eq!(report.total.blank, 1 + 2);
        assert_eq!(report.skipped_binary, 2);
        assert_eq!(ext(&report, "rs").unwrap().files, 3); // B.RS grouped with .rs
        assert_eq!(ext(&report, "json").unwrap().blank, 2);
        assert!(report.files.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gitignore_hidden_and_exclude() {
        let root = fixture("ignore");
        let opts = CountOptions {
            gitignore: false,
            ..Default::default()
        };
        assert_eq!(count(&root, &opts).unwrap().total.files, 6); // + ignored/x.txt

        let opts = CountOptions {
            all: true,
            ..Default::default()
        };
        assert_eq!(count(&root, &opts).unwrap().total.files, 7); // + .hid, .gitignore

        let opts = CountOptions {
            exclude: vec!["SKIP".into(), "a.txt".into()],
            ..Default::default()
        };
        assert_eq!(count(&root, &opts).unwrap().total.files, 3);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extension_filters() {
        let root = fixture("ext");
        let opts = CountOptions {
            include_ext: vec![".RS".into(), "png".into()],
            ..Default::default()
        };
        let report = count(&root, &opts).unwrap();
        // 3 .rs files plus img.png, read because it was asked for.
        assert_eq!(report.total.files, 4);
        assert_eq!(report.skipped_binary, 0);

        let opts = CountOptions {
            exclude_ext: vec!["rs".into(), "json".into()],
            ..Default::default()
        };
        let report = count(&root, &opts).unwrap();
        assert_eq!(report.total.files, 1); // a.txt

        let opts = CountOptions {
            include_ext: vec!["rs".into()],
            exclude_ext: vec!["rs".into()],
            ..Default::default()
        };
        assert_eq!(count(&root, &opts).unwrap().total.files, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_file_root() {
        let root = fixture("file");
        let report = count(&root.join("a.txt"), &CountOptions::default()).unwrap();
        assert_eq!((report.total.files, report.total.lines), (1, 3));
        assert_eq!(
            count_file(&root.join("blob"), true).unwrap(),
            None,
            "NUL byte means binary"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tree_rolls_up_totals() {
        let root = fixture("tree");
        let opts = CountOptions {
            keep_files: true,
            ..Default::default()
        };
        let report = count(&root, &opts).unwrap();
        assert_eq!(report.files.len(), 5);

        let tree = report.tree(1);
        assert_eq!(tree.counts, report.total);
        let sum: u64 = tree.children.iter().map(|c| c.counts.lines).sum();
        assert_eq!(sum, report.total.lines);
        let sub = tree.children.iter().find(|c| c.name == "sub").unwrap();
        assert!(sub.is_dir && sub.children.is_empty());
        assert_eq!(sub.counts.lines, 5); // c.rs + deep/d.json
        // Sorted by lines: sub (5) first.
        assert_eq!(tree.children[0].name, "sub");

        let tree = report.tree(3);
        let sub = tree.children.iter().find(|c| c.name == "sub").unwrap();
        let deep = sub.children.iter().find(|c| c.name == "deep").unwrap();
        assert_eq!(deep.children[0].name, "d.json");
        assert!(!deep.children[0].is_dir);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancel_returns_interrupted() {
        let root = fixture("cancel");
        let handle = CountHandle::new();
        handle.cancel();
        let opts = CountOptions {
            handle: Some(handle),
            ..Default::default()
        };
        let err = count(&root, &opts).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn handle_tracks_progress() {
        let root = fixture("progress");
        let handle = CountHandle::new();
        let opts = CountOptions {
            handle: Some(handle.clone()),
            ..Default::default()
        };
        let report = count(&root, &opts).unwrap();
        assert_eq!(handle.files_done(), report.total.files);
        assert_eq!(handle.lines_so_far(), report.total.lines);
        assert!(handle.current_file().starts_with(&report.root));
        fs::remove_dir_all(root).unwrap();
    }
}
