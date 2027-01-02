//! pdf2text: searchable text of PDFs for full-text (BM25) indexing, or their
//! Markdown.
//!
//!   pdf2text [OPTIONS] <FILE>...
//!
//! Text: each file's pages separated by a form feed. JSONL: one object per page,
//! {"file","page","width","height","text"[,"words"]}. Markdown (--format md):
//! the document with its headings and tables. With -o DIR, one output file per
//! input (<stem>.txt, .jsonl or .md); otherwise everything goes to stdout in
//! input order. Files are read in parallel, and so are a file's pages.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use farser::search::{search_text_file, OcrModel, PageText, SearchOptions};
use farser::{parse_file, ParseOptions, PdfError};
use rayon::prelude::*;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "usage: pdf2text [--format text|jsonl|md] [--boxes] [--pages 1,3-5] [--password PW] [--no-ocr] [--ocr-dpi N] [--ocr-model small|tiny] [-o DIR] <FILE>...";

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Text,
    Jsonl,
    Markdown,
}

struct Args {
    files: Vec<PathBuf>,
    format: Format,
    boxes: bool,
    pages: Option<Vec<u32>>,
    password: Option<String>,
    out_dir: Option<PathBuf>,
    no_ocr: bool,
    ocr_dpi: Option<f32>,
    ocr_model: Option<OcrModel>,
}

fn parse_pages(spec: &str) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let num = |s: &str| {
            s.trim()
                .parse::<u32>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or(format!("bad page {s:?}"))
        };
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (num(a)?, num(b)?);
                if a > b {
                    return Err(format!("bad range {part:?}"));
                }
                out.extend((a..=b).map(|p| p - 1));
            }
            None => out.push(num(part)? - 1),
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        files: Vec::new(),
        format: Format::Text,
        boxes: false,
        pages: None,
        password: None,
        out_dir: None,
        no_ocr: false,
        ocr_dpi: None,
        ocr_model: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--format" => match value("--format")?.as_str() {
                "text" => a.format = Format::Text,
                "jsonl" => a.format = Format::Jsonl,
                "md" => a.format = Format::Markdown,
                f => return Err(format!("unknown format {f:?}")),
            },
            "--boxes" => a.boxes = true,
            "--pages" => a.pages = Some(parse_pages(&value("--pages")?)?),
            "--password" => a.password = Some(value("--password")?),
            "--no-ocr" => a.no_ocr = true,
            "--ocr-dpi" => {
                a.ocr_dpi = Some(value("--ocr-dpi")?.parse().map_err(|_| "bad --ocr-dpi")?)
            }
            "--ocr-model" => a.ocr_model = Some(value("--ocr-model")?.parse()?),
            "-o" | "--output-dir" => a.out_dir = Some(PathBuf::from(value("-o")?)),
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ => a.files.push(PathBuf::from(arg)),
        }
    }
    if a.files.is_empty() {
        return Err("no input files".into());
    }
    if a.format == Format::Markdown && (a.boxes || a.pages.is_some()) {
        // Headings are told apart over the whole document.
        return Err("--format md takes whole documents, without --boxes or --pages".into());
    }
    if a.boxes {
        a.format = Format::Jsonl;
    }
    Ok(a)
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn render(file: &Path, pages: &[PageText], jsonl: bool) -> String {
    let mut out = String::with_capacity(pages.iter().map(|p| p.text.len() + 64).sum());
    if !jsonl {
        for (i, p) in pages.iter().enumerate() {
            if i > 0 {
                out.push('\u{c}');
            }
            out.push_str(&p.text);
        }
        out.push('\n');
        return out;
    }
    let name = file.to_string_lossy();
    for p in pages {
        out.push_str("{\"file\":");
        json_str(&mut out, &name);
        let _ = write!(
            out,
            ",\"page\":{},\"width\":{:.2},\"height\":{:.2},\"text\":",
            p.page, p.width, p.height
        );
        json_str(&mut out, &p.text);
        if !p.words.is_empty() {
            out.push_str(",\"words\":[");
            for (k, w) in p.words.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push_str("{\"text\":");
                json_str(&mut out, &w.text);
                let _ = write!(
                    out,
                    ",\"x\":{:.2},\"y\":{:.2},\"w\":{:.2},\"h\":{:.2}}}",
                    w.x, w.y, w.w, w.h
                );
            }
            out.push(']');
        }
        out.push_str("}\n");
    }
    out
}

/// The document's Markdown. Says on stderr which pages are left unread.
fn markdown(file: &Path, args: &Args) -> Result<String, PdfError> {
    let mut options = ParseOptions {
        ocr: !args.no_ocr && cfg!(feature = "ocr"),
        ..ParseOptions::default()
    };
    if let Some(dpi) = args.ocr_dpi {
        options.ocr_dpi = dpi;
    }
    if let Some(model) = args.ocr_model {
        options.ocr_model = model;
    }
    let doc = parse_file(file, args.password.as_deref(), &options)?;
    let unread: Vec<String> = doc
        .pages
        .iter()
        .filter(|page| page.needs_ocr)
        .map(|page| page.page.to_string())
        .collect();
    if !unread.is_empty() {
        eprintln!(
            "pdf2text: {}: pages that need OCR: {}",
            file.display(),
            unread.join(", ")
        );
    }
    Ok(doc.markdown())
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("pdf2text: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut options = SearchOptions {
        pages: args.pages.clone(),
        word_boxes: args.boxes,
        ..SearchOptions::default()
    };
    if args.no_ocr {
        options.ocr = false;
    }
    if let Some(dpi) = args.ocr_dpi {
        options.ocr_dpi = dpi;
    }
    if let Some(model) = args.ocr_model {
        options.ocr_model = model;
    }
    if let Some(dir) = &args.out_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("pdf2text: {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    }
    let ext = match args.format {
        Format::Text => "txt",
        Format::Jsonl => "jsonl",
        Format::Markdown => "md",
    };
    let mut failed = false;
    // Chunks bound the texts held at once when writing to stdout in order.
    for chunk in args.files.chunks(64) {
        let results: Vec<Result<String, String>> = chunk
            .par_iter()
            .map(|file| {
                let text = if args.format == Format::Markdown {
                    markdown(file, &args)
                } else {
                    search_text_file(file, args.password.as_deref(), &options)
                        .map(|pages| render(file, &pages, args.format == Format::Jsonl))
                }
                .map_err(|e| format!("{}: {e}", file.display()))?;
                match &args.out_dir {
                    Some(dir) => {
                        let stem = file.file_stem().unwrap_or_default();
                        // Append, not `with_extension`: a stem with a dot of its own
                        // ("2503.02004") would otherwise lose everything after it.
                        let mut name = stem.to_os_string();
                        name.push(".");
                        name.push(ext);
                        let path = dir.join(name);
                        std::fs::write(&path, text)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                        Ok(String::new())
                    }
                    None => Ok(text),
                }
            })
            .collect();
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        for r in results {
            match r {
                Ok(text) => {
                    if lock.write_all(text.as_bytes()).is_err() {
                        return ExitCode::FAILURE;
                    }
                }
                Err(e) => {
                    failed = true;
                    eprintln!("pdf2text: {e}");
                }
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
