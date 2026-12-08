use clap::Parser;
use colored::{Colorize, control};
use lc::{CountHandle, CountOptions, Counts, DirNode, Report};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

/// Count lines in text files. Binary files are detected and skipped.
#[derive(Parser, Debug)]
struct Args {
    /// Folder or file to count
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Only count these comma-separated extensions (e.g. "rs,ts,json")
    #[arg(short = 'e', long = "ext", value_delimiter = ',')]
    ext: Vec<String>,

    /// Never count these comma-separated extensions (e.g. "lock,svg")
    #[arg(short = 'E', long = "exclude-ext", value_delimiter = ',')]
    exclude_ext: Vec<String>,

    /// Skip files and folders with these exact names (comma-delimited)
    #[arg(short = 'x', long, value_delimiter = ',')]
    hide_name: Vec<String>,

    /// Include hidden (dot) files and folders
    #[arg(short = 'a', long)]
    all: bool,

    /// Don't respect .gitignore / .ignore files
    #[arg(long)]
    no_ignore: bool,

    /// Skip files bigger than this (e.g. 500K, 10M)
    #[arg(long, value_parser = parse_size)]
    max_size: Option<u64>,

    /// Don't count blank lines (slightly faster)
    #[arg(long)]
    no_blank: bool,

    /// Show a tree with line totals per folder, this many levels deep
    #[arg(short = 'd', long)]
    depth: Option<usize>,

    /// List files sorted by line count
    #[arg(short = 'f', long, conflicts_with = "depth")]
    files: bool,

    /// Show at most this many files with -f
    #[arg(short = 't', long, requires = "files")]
    top: Option<usize>,

    /// Remove colors from output
    #[arg(short = 'c', long)]
    clean: bool,

    /// Print the result as JSON (with -f: per-file results, with -d: the tree)
    #[arg(long)]
    json: bool,

    /// Worker threads (default: all cores)
    #[arg(short = 'j', long)]
    threads: Option<usize>,
}

fn main() {
    control::set_virtual_terminal(true).unwrap();

    if let Err(e) = run() {
        eprintln!("lc: {e}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    let args = Args::parse();
    if args.clean || args.json {
        control::set_override(false);
    }
    let opts = CountOptions {
        include_ext: args.ext.clone(),
        exclude_ext: args.exclude_ext.clone(),
        exclude: args.hide_name.clone(),
        all: args.all,
        gitignore: !args.no_ignore,
        max_file_size: args.max_size,
        blank_lines: !args.no_blank,
        keep_files: args.files || args.depth.is_some(),
        threads: args.threads,
        handle: Some(CountHandle::new()),
    };

    // Spinner while counting; only on a terminal so piped output stays clean.
    let start = Instant::now();
    let running = Arc::new(AtomicBool::new(true));
    let spinner = (io::stdout().is_terminal() && !args.json).then(|| {
        let running = running.clone();
        let progress = opts.handle.clone().unwrap_or_default();
        thread::spawn(move || {
            let frames = ['|', '/', '-', '\\'];
            let mut i: usize = 0;
            let stdout = io::stdout();
            let mut out = stdout.lock();
            while running.load(Ordering::Relaxed) {
                let elapsed = start.elapsed().as_secs_f64();
                let stats = format!(
                    "{} files · {} lines",
                    fmt_num(progress.files_done()),
                    fmt_num(progress.lines_so_far())
                );
                let file = shorten_middle(&progress.current_file().display().to_string(), 60);
                // Clear the line each frame: the text changes length.
                let _ = write!(
                    out,
                    "\r\x1b[2KCounting... {} {elapsed:.1}s {stats} {}",
                    frames[i % frames.len()],
                    file.dimmed()
                );
                let _ = out.flush();
                i = i.wrapping_add(1);
                thread::sleep(Duration::from_millis(80));
            }
            let _ = write!(out, "\r\x1b[2K");
            let _ = out.flush();
        })
    });

    let result = lc::count(&args.path, &opts);

    running.store(false, Ordering::Relaxed);
    if let Some(spinner) = spinner {
        let _ = spinner.join();
    }
    let report = result?;
    let elapsed = start.elapsed();

    if args.json {
        print_json(&report, &args)?;
        return Ok(());
    }

    if let Some(depth) = args.depth {
        print_tree(&report.tree(depth));
    } else if args.files {
        print_files(&report, &args);
    } else {
        print_table(&report, &args);
    }

    let mut done = format!(
        "\nDone in {:.2}s · {} files · {} lines",
        elapsed.as_secs_f64(),
        fmt_num(report.total.files),
        fmt_num(report.total.lines)
    );
    if !args.no_blank {
        done.push_str(&format!(" ({} blank)", fmt_num(report.total.blank)));
    }
    if report.skipped_binary > 0 {
        done.push_str(&format!(" · {} binary skipped", fmt_num(report.skipped_binary)));
    }
    if report.errors > 0 {
        let s = if report.errors == 1 { "" } else { "s" };
        done.push_str(&format!(" · {} error{s}", fmt_num(report.errors)));
    }
    println!("{}", done.dimmed());
    Ok(())
}

fn print_json(report: &Report, args: &Args) -> io::Result<()> {
    #[derive(serde::Serialize)]
    struct Output<'a> {
        #[serde(flatten)]
        report: &'a Report,
        #[serde(skip_serializing_if = "Option::is_none")]
        tree: Option<DirNode>,
    }
    let out = Output {
        report,
        tree: args.depth.map(|d| report.tree(d)),
    };
    let json = serde_json::to_string_pretty(&out).map_err(io::Error::other)?;
    println!("{json}");
    Ok(())
}

/// Per-extension table, sorted by lines.
fn print_table(report: &Report, args: &Args) {
    let blank = !args.no_blank;
    let rows: Vec<(String, &Counts)> = report
        .by_ext
        .iter()
        .map(|e| {
            let name = if e.extension.is_empty() {
                "(none)".to_string()
            } else {
                e.extension.clone()
            };
            (name, &e.counts)
        })
        .collect();

    let total = &report.total;
    let w_ext = rows.iter().map(|(n, _)| n.chars().count()).max().unwrap_or(0).max(9);
    let w_files = fmt_num(total.files).len().max(5);
    let w_lines = fmt_num(total.lines).len().max(5);
    let w_blank = fmt_num(total.blank).len().max(5);
    let w_size = 10;

    let line = |ext: &str, files: &str, lines: &str, blank_s: &str, size: &str| {
        let mut s = format!("{ext:<w_ext$}  {files:>w_files$}  {lines:>w_lines$}");
        if blank {
            s.push_str(&format!("  {blank_s:>w_blank$}"));
        }
        s.push_str(&format!("  {size:>w_size$}"));
        s
    };

    println!("{}", report.root.display().to_string().blue().bold());
    let header = line("Extension", "Files", "Lines", "Blank", "Size");
    println!("{}", header.bold());
    for (name, c) in &rows {
        let text = line(
            name,
            &fmt_num(c.files),
            &fmt_num(c.lines),
            &fmt_num(c.blank),
            &human_size(c.bytes),
        );
        println!("{text}");
    }
    println!("{}", "─".repeat(header.chars().count()).dimmed());
    let text = line(
        "Total",
        &fmt_num(total.files),
        &fmt_num(total.lines),
        &fmt_num(total.blank),
        &human_size(total.bytes),
    );
    println!("{}", text.bold());
}

/// Files sorted by lines, most first.
fn print_files(report: &Report, args: &Args) {
    let mut files: Vec<_> = report.files.iter().collect();
    files.sort_by(|a, b| {
        b.counts
            .lines
            .cmp(&a.counts.lines)
            .then_with(|| a.path.cmp(&b.path))
    });
    let shown = args.top.unwrap_or(usize::MAX).min(files.len());
    let width = fmt_num(files.first().map_or(0, |f| f.counts.lines)).len();

    println!("{}", report.root.display().to_string().blue().bold());
    for file in &files[..shown] {
        let rel = file.path.strip_prefix(&report.root).unwrap_or(&file.path);
        let lines = format!("{:>width$}", fmt_num(file.counts.lines));
        println!("{}  {}", lines.bright_green(), rel.display());
    }
    if shown < files.len() {
        let rest = files.len() - shown;
        println!("{}", format!("… and {} more", fmt_num(rest as u64)).dimmed());
    }
}

/// tr-style tree with line totals per folder.
fn print_tree(root: &DirNode) {
    let width = fmt_num(root.counts.lines).len();
    let lines = format!("{:>width$}", fmt_num(root.counts.lines));
    println!(
        "{} {}",
        lines.bright_green(),
        root.path.display().to_string().blue().bold()
    );
    render_tree(&root.children, " ", width);
}

fn render_tree(nodes: &[DirNode], prefix: &str, width: usize) {
    let last = nodes.len().saturating_sub(1);
    for (i, node) in nodes.iter().enumerate() {
        let is_last = i == last;
        let connector = if is_last { "└── " } else { "├── " };
        let lines = format!("{:>width$}", fmt_num(node.counts.lines));
        let name = if node.is_dir {
            format!("{}/", node.name).blue().bold().to_string()
        } else {
            node.name.clone()
        };
        let files = if node.is_dir {
            format!(" ({} files)", fmt_num(node.counts.files))
                .dimmed()
                .to_string()
        } else {
            String::new()
        };
        println!("{prefix}{connector}{} {name}{files}", lines.bright_green());

        if !node.children.is_empty() {
            let next = if is_last {
                format!("{prefix}    ")
            } else {
                format!("{prefix}│   ")
            };
            render_tree(&node.children, &next, width);
        }
    }
}

/// 1234567 -> "1,234,567".
fn fmt_num(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Parses sizes like `123`, `500K`, `10M`, `1.5G`, `2TB`, `4MiB` (1024-based).
fn parse_size(s: &str) -> Result<u64, String> {
    let err = || format!("invalid size '{s}' (e.g. 500K, 10M, 1.5G)");
    let lower = s.trim().to_ascii_lowercase();
    let lower = lower.trim_end_matches('b').trim_end_matches('i');
    let (num, mult) = match lower.chars().last() {
        Some('k') => (&lower[..lower.len() - 1], 1u64 << 10),
        Some('m') => (&lower[..lower.len() - 1], 1 << 20),
        Some('g') => (&lower[..lower.len() - 1], 1 << 30),
        Some('t') => (&lower[..lower.len() - 1], 1 << 40),
        _ => (lower, 1),
    };
    let n: f64 = num.trim().parse().map_err(|_| err())?;
    if !n.is_finite() || n < 0.0 {
        return Err(err());
    }
    Ok((n * mult as f64) as u64)
}

/// Fits `s` into `max` characters by replacing its middle with "…".
fn shorten_middle(s: &str, max: usize) -> String {
    let len = s.chars().count();
    if len <= max {
        return s.to_string();
    }
    let head_len = (max - 1) / 3;
    let tail_len = max - 1 - head_len;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s.chars().skip(len - tail_len).collect();
    format!("{head}…{tail}")
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{:.1} {}", size, UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(fmt_num(0), "0");
        assert_eq!(fmt_num(999), "999");
        assert_eq!(fmt_num(1000), "1,000");
        assert_eq!(fmt_num(1234567), "1,234,567");
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500K"), Ok(500 * 1024));
        assert_eq!(parse_size("1.5g"), Ok(1536 * 1024 * 1024));
        assert!(parse_size("abc").is_err());
    }
}
