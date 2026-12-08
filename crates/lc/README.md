# lc — line counter

Fast parallel line counter for text files. Binary files are detected and skipped, and `.gitignore` is respected.

## Usage

```
cargo run -p lc -- [PATH]
```

`PATH` can be a folder or a single file; it defaults to the current directory.

## Options (short)

- `-e`, `--ext`: Only count these comma-separated extensions (e.g. `rs,ts,json`).
- `-E`, `--exclude-ext`: Never count these extensions. This wins over `-e`.
- `-x`, `--hide-name`: Skip files and folders with these exact names (case-insensitive).
- `-a`, `--all`: Include hidden (dot) files and folders.
- `--no-ignore`: Don't respect `.gitignore` / `.ignore` / git exclude files.
- `--max-size`: Skip files bigger than this, e.g. `500K`, `10M`.
- `--no-blank`: Don't count blank lines (slightly faster).
- `-d`, `--depth`: Show a tree with line totals per folder, this many levels deep.
- `-f`, `--files`: List files sorted by line count; `-t`, `--top` limits the list.
- `--json`: Print the result as JSON. With `-f` it includes per-file results; with `-d`, the tree.
- `-c`, `--clean`: Disable colored output.
- `-j`, `--threads`: Number of worker threads (default: all cores).

## Behavior

- Without `-d` or `-f`, `lc` prints a table of files, lines, blank lines, and size per extension, sorted by lines.
- **Text detection:** files with a well-known binary extension (`exe`, `dll`, `png`, `zip`, `pdf`, `woff`, …) are skipped without being opened. Every other file is read, and it is skipped as binary if its first 256 KB contain a NUL byte. UTF-16 files with a BOM are counted as text. An extension you list with `-e` is always read, even one that is usually binary.
- **Lines:** a line is each `\n`, plus one if the file doesn't end with `\n`. So LF and CRLF files count the same, and an empty file has 0 lines. A blank line contains only spaces, tabs, or `\r`. Extensions are grouped case-insensitively, so `.RS` counts with `.rs`.
- `.git` is never entered, and symlinks are never followed.
- **Speed:** the folders are walked in parallel with the `ignore` crate (ripgrep's walker). Each thread reuses one 256 KB buffer and counts newlines with SIMD (`bytecount`/`memchr`). Each thread keeps its own totals and merges them once when it finishes.

## Library

`lc` is also a library. Disable the default `cli` feature so that `clap` and `colored` aren't pulled in:

```toml
[dependencies]
lc = { path = "../rust-utils/crates/lc", default-features = false, features = ["serde"] }
```

The `serde` feature derives `Serialize` on `Report`, `Counts`, `ExtCount`, `FileCount` and `DirNode`, so a Tauri command can return them directly.

```rust
use std::path::Path;

let opts = lc::CountOptions {
    exclude_ext: vec!["lock".into()],
    keep_files: true, // needed for report.files and report.tree()
    handle: Some(lc::CountHandle::new()),
    ..Default::default()
};
let report = lc::count(Path::new("C:/some/dir"), &opts)?;
println!("{} lines in {} files", report.total.lines, report.total.files);
let tree = report.tree(2); // folder totals, 2 levels deep
```

`CountHandle` reports progress (`files_done()`, `lines_so_far()`, `current_file()`) and can stop a running count from another thread with `cancel()`. A cancelled count returns an `io::ErrorKind::Interrupted` error. `lc::count_file(path, blank_lines)` counts a single file.
