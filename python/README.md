# Farser

**A fast PDF parser for search, written in Rust.**

Farser turns PDFs into plain text for full-text (BM25) search: every word on every page, in an
order that keeps phrases together, at well under a millisecond a page. It also gives the document
as Markdown, with its headings and tables, at around a millisecond a page or less. It tells you
which pages need OCR, and can OCR them.

```bash
pip install farser          # native text
pip install "farser[ocr]"   # and OCR of scans: ONNX Runtime and PDFium, found by Farser
```

```python
import farser

pages = farser.search_text("paper.pdf")            # [{"page": 1, "text": ..., "width": ..., ...}]
pages = farser.search_text("scan.pdf", ocr="tiny") # OCR the pages without trustworthy text
pages = farser.search_text(data, pages=[1, 3], word_boxes=True)  # a path or bytes

doc = farser.parse("paper.pdf")       # Markdown; ocr="tiny" reads scans too
doc["markdown"], doc["title"]
doc["headings"]                       # [{"page": 1, "title": "Abstract"}, ...], without levels
doc["pages"]                          # [{"page": 1, "markdown": ..., "needs_ocr": False, ...}, ...]

farser.detect("doc.pdf")             # type, metadata, which pages need OCR and why
farser.detect_and_search("doc.pdf")  # both, from one read of the document
farser.ocr_pages("scan.pdf", [2], model="small")
```

OCR uses PP-OCRv6, downloaded on first use: `tiny` (6 MB) takes about 0.25 s a page of clean
print, `small` (31 MB) about 1 s and misreads less of old and handwritten scans. Set
`FARSER_OCR_WORKERS` for how many pages are read at once, and `PDFIUM_LIB_PATH` or
`ORT_DYLIB_PATH` to use other copies of the runtimes.

MIT licensed. Includes [pdf-inspector](https://github.com/firecrawl/pdf-inspector), © Firecrawl.
Source: [VectifyAI/Farser](https://github.com/VectifyAI/Farser).
