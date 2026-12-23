<p align="center"><img src="assets/banner.png" alt="Farser: a fast PDF parser for search" width="100%"></p>

### Farser: a fast PDF parser for search, written in Rust.

Unlike conventional parsers that reconstruct documents into Markdown, Farser optimizes for **high word recall and speed**. It extracts page-level text, preserves reading order across multi-column layouts, and applies OCR only when needed.

No Markdown generation, table reconstruction, or formula recognition.

## Why Farser?

Most document parsers aim to convert a PDF into a structured representation, such as Markdown. This requires reconstructing layouts, tables, equations, and other visual elements. The resulting representation can lose information and introduce errors that are difficult to recover downstream.

Farser takes a different approach: **parsed text is an index, not a source of truth.**

The purpose of parsing is to locate potentially relevant content, not to replace the original document. Once the relevant pages have been retrieved, a multimodal LLM can read the original page images directly, including tables, charts, diagrams, equations, and their spatial relationships.

Farser therefore optimizes for:

- **High word recall**: recover as much searchable text as possible, including text in tables, headers, footers, and image regions.
- **High extraction speed**: avoid expensive structure reconstruction and use native PDF text whenever possible.
- **Search-friendly reading order**: preserve words and phrases across complex layouts and multiple columns, without reconstructing the document's visual structure.
- **Selective OCR**: detect missing or unreliable native text and apply OCR only where needed.

## How to Use It

Farser is the first step of a parse, search, then read pipeline:

1. **Parse**: Farser extracts every page's text, OCR'ing only the pages that need it.
2. **Find**: locate the pages relevant to a query and its context, with BM25, embeddings, an LLM, or a decision model over the page text.
3. **Read**: render the relevant pages as images and give them to a multimodal LLM, which reads tables, charts, equations and layout from the page itself rather than from the parsed text.

## Benchmark

Measured on a 10-core Mac. Recall is word recall on synthetic PDFs and phrase recall on olmOCR-bench.

| | pdf-inspector | LiteParse | Farser |
|---|---:|---:|---:|
| Born-digital, word recall | 0.982 | 0.979 | **0.998** |
| Multi-column | 0.579 | 0.252 | **0.776** |
| Tables | 0.783 | 0.893 | **0.919** |
| Headers and footers | 0.442 | 0.815 | **0.825** |
| Born-digital speed | 5–14 ms/page | 5–10 ms/page | **0.3–0.9 ms/page** |

End-to-end: a 21-page born-digital technical report (1 MB), best of 5 CLI runs per parser, including process startup.

| 21-page paper | LiteParse | Farser |
|---|---:|---:|
| No OCR | 0.27 s (13 ms/page) | **0.08 s (4 ms/page)** |
| Auto OCR (OCR only the pages that need it; none here) | 0.47 s | **0.16 s** |
| Words read | 10,966 | 11,162 |

OCR time per scanned page, by model:

| | `small` (default) | `tiny` |
|---|---:|---:|
| Clean print, 49 pages | 0.99 s | 0.23 s |
| Old scans (olmOCR-bench `old_scans`), 40 pages | 0.76 s | 0.44 s |

## Usage

### Python

Wheels for Linux, macOS and Windows; see [python/README.md](python/README.md).

```bash
pip install farser            # native text
pip install "farser[ocr]"     # and OCR: ONNX Runtime and PDFium from PyPI, found by Farser
```

```python
import farser

pages = farser.search_text("paper.pdf")              # [{"page": 1, "text": ..., ...}, ...]
pages = farser.search_text("scan.pdf", ocr="tiny")   # OCR pages without trustworthy text
farser.detect("doc.pdf")                             # type, metadata, OCR requirements and reasons
```

### CLI

```bash
cargo build --release --bin pdf2text                  # native text only
cargo build --release --features ocr --bin pdf2text   # with selective OCR

pdf2text paper.pdf                  # text on stdout, pages separated by a form feed
pdf2text --format jsonl *.pdf       # one JSON object per page
pdf2text -o out/ corpus/*.pdf       # one .txt per input
pdf2text --pages 1,3-5 --no-ocr doc.pdf
pdf2text --ocr-model tiny scans/*.pdf # faster OCR, for clean print
```

OCR needs PDFium (`PDFIUM_LIB_PATH`) and ONNX Runtime (`ORT_DYLIB_PATH`). `--ocr-model` (`SearchOptions::ocr_model`) picks PP-OCRv6 `small` (31 MB) or `tiny` (6 MB); `tiny` misreads more of old and handwritten scans. The models are downloaded on first use, into `FARSER_MODEL_CACHE` if set. `FARSER_OCR_WORKERS` sets how many pages are OCR'd at once (a quarter of the cores, 1 to 3, by default; each takes about 0.5 GB).

### Rust

```rust
use farser::search::{detect_and_search_pages_mem, search_text_file, SearchOptions};

let pages = search_text_file("paper.pdf", None, &SearchOptions::default())?;

// Detection and text in one pass: page type, metadata, and OCR requirements.
let (info, pages) = detect_and_search_pages_mem(&bytes)?;
```

## Development

```bash
cargo fmt && cargo clippy -- -D warnings && cargo clippy --features ocr -- -D warnings && cargo test
```

## Acknowledgments

Built on [pdf-inspector](https://github.com/firecrawl/pdf-inspector) (MIT).

## License

MIT.
