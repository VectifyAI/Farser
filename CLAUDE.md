# Farser

Search-first text extraction from PDFs: every word of every page, in reading order, for a
full-text (BM25) index, and which pages need OCR and why. CLI binary: `pdf2text`. Crate and library:
`farser`; PageDB depends on it by path.

There is no Markdown output and none is coming back: do not reintroduce layout, table or
heading reconstruction. Upstream pdf-inspector is not merged into this repository.

## Build & Test

```bash
cargo fmt
cargo clippy -- -D warnings
cargo clippy --features ocr -- -D warnings
cargo test                       # unit tests + tests/search.rs over tests/fixtures
cargo build --release --bin pdf2text
```

All must pass before committing.

## Layout

```
src/
  lib.rs            – detection API (detect_pdf, detect_pdf_mem), loading and repair, PdfError
  detector.rs       – PDF type classification and per-page OCR signals
  search/           – the search path
    mod.rs          – search_text_*, detect_and_search_pages_mem
    order.rs        – lines by nearest right neighbour, cut at column gutters
    ocr.rs          – selective OCR (feature `ocr`): PDFium render + PP-OCRv6
  extractor/        – content-stream walk → positioned TextItems (fonts, CMaps, Type 3, XObjects)
  tounicode.rs      – ToUnicode CMap parsing, CID decoding
  text_quality.rs   – garbled-text and encoding-issue checks
  vision/           – renderer, OCR engine and model cache behind the `ocr` feature
  bin/pdf2text.rs   – CLI
```

## Changing extraction

Search text must not lose words. Before and after a change to the extractor or `search/`,
compare `pdf2text --no-ocr` output over a corpus file by file, and run `cargo test`:
`tests/search.rs` checks word recall against the reference transcripts in `tests/snapshots`.

## Conventions

- Clippy: use `is_some_and(...)` not `map_or(false, ...)`
- lopdf quirk: `ParseError` is private — match by string for `InvalidFileHeader`
- Debug logging: `RUST_LOG=farser::detector=debug`
