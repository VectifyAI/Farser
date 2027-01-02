import os
from importlib.util import find_spec
from pathlib import Path

import pytest

import farser

FIXTURES = Path(__file__).resolve().parents[2] / "tests" / "fixtures"
PAPER = FIXTURES / "author_block_superscripts.pdf"
SCAN = FIXTURES / "scan_with_native_header_text.pdf"


def test_search_text_reads_every_page():
    pages = farser.search_text(PAPER)
    assert [p["page"] for p in pages] == list(range(1, len(pages) + 1))
    assert sum(len(p["text"].split()) for p in pages) > 50
    assert all(p["ocr_chars"] == 0 for p in pages)
    assert "words" not in pages[0]


def test_path_and_bytes_read_the_same():
    assert farser.search_text(str(PAPER)) == farser.search_text(PAPER.read_bytes())


def test_pages_and_word_boxes():
    page = farser.search_text(PAPER, pages=[1], word_boxes=True)
    assert len(page) == 1 and page[0]["page"] == 1
    word = page[0]["words"][0]
    assert set(word) == {"text", "x", "y", "w", "h", "conf"} and word["conf"] is None


def test_parse():
    doc = farser.parse(FIXTURES / "firecrawl_docs_tagged.pdf")
    assert doc["title"] == "Firecrawl API Documentation"
    assert doc["headings"] and all(set(h) == {"page", "title"} for h in doc["headings"])
    assert all(f"\n## {h['title']}" in doc["markdown"] for h in doc["headings"])
    assert [p["page"] for p in doc["pages"]] == list(range(1, len(doc["pages"]) + 1))
    assert all(p["source"] == "native" and not p["needs_ocr"] for p in doc["pages"])
    assert any(p["needs_ocr"] and p["ocr_reasons"] for p in farser.parse(SCAN)["pages"])


def test_password():
    secret = FIXTURES / "encrypted-secret123.pdf"
    assert farser.search_text(secret, password="secret123")


def test_detect():
    found = farser.detect(PAPER)
    assert found["pdf_type"] == "text_based"
    assert found["page_count"] >= 1 and found["pages_needing_ocr"] == []
    detected, pages = farser.detect_and_search(PAPER)
    assert detected["page_count"] == len(pages)
    assert not any(p["needs_ocr"] for p in pages)


def test_a_scan_says_it_needs_ocr():
    detected, pages = farser.detect_and_search(SCAN)
    assert detected["pages_needing_ocr"]
    assert any(p["needs_ocr"] and p["ocr_reasons"] for p in pages)


def test_errors():
    with pytest.raises(farser.FarserError):
        farser.search_text(b"not a pdf")
    with pytest.raises(ValueError):
        farser.search_text(PAPER, pages=[0])
    with pytest.raises(ValueError):
        farser.search_text(PAPER, ocr="medium")


@pytest.mark.skipif(
    not (find_spec("onnxruntime") and find_spec("pypdfium2_raw")) and not os.environ.get("ORT_DYLIB_PATH"),
    reason="OCR runtimes not installed: pip install farser[ocr]",
)
def test_ocr():
    page = farser.search_text(SCAN, pages=[1], ocr="tiny")[0]
    assert page["ocr_chars"] > 0
    page = farser.parse(SCAN, ocr="tiny")["pages"][0]
    assert page["source"] in ("ocr", "both") and not page["needs_ocr"]
    read = farser.ocr_pages(SCAN, [1], model="tiny")
    assert read[0]["page"] == 1 and len(read[0]["text"]) > 20
