"""A fast PDF parser, written in Rust: text for search, and Markdown with headings and tables.

Every function takes a path or the PDF's bytes. Pages are numbered from 1.
"""

from __future__ import annotations

import os
import sys
from importlib.util import find_spec
from pathlib import Path
from typing import Iterable, Literal, Optional, Union

from . import _farser
from ._farser import FarserError

__all__ = ["FarserError", "detect", "detect_and_search", "ocr_pages", "parse", "search_text"]
__version__: str = _farser.__version__

Source = Union[str, "os.PathLike[str]", bytes, bytearray, memoryview]
Model = Literal["tiny", "small"]


def _bytes(source: Source) -> bytes:
    if isinstance(source, (bytes, bytearray, memoryview)):
        return bytes(source)
    with open(os.fspath(source), "rb") as f:
        return f.read()


def _package_dir(name: str) -> Optional[Path]:
    spec = find_spec(name)
    if spec is None or not spec.submodule_search_locations:
        return None
    return Path(next(iter(spec.submodule_search_locations)))


def _find_runtimes() -> None:
    """Point Farser at the ONNX Runtime and PDFium of the `onnxruntime` and `pypdfium2`
    packages, when installed (`pip install farser[ocr]`) and not set already."""
    if not os.environ.get("ORT_DYLIB_PATH"):
        capi = _package_dir("onnxruntime")
        pattern = {"win32": "onnxruntime.dll", "darwin": "libonnxruntime*.dylib"}.get(
            sys.platform, "libonnxruntime.so*"
        )
        found = sorted((capi / "capi").glob(pattern)) if capi else []
        if found:
            os.environ["ORT_DYLIB_PATH"] = str(found[0])
    if not os.environ.get("PDFIUM_LIB_PATH"):
        raw = _package_dir("pypdfium2_raw")
        name = {"win32": "pdfium.dll", "darwin": "libpdfium.dylib"}.get(sys.platform, "libpdfium.so")
        if raw and (raw / name).is_file():
            os.environ["PDFIUM_LIB_PATH"] = str(raw / name)


def parse(
    source: Source,
    *,
    password: Optional[str] = None,
    ocr: Optional[Model] = None,
    ocr_dpi: float = 150.0,
) -> dict:
    """The document as Markdown, with tables and headings in place. With `ocr` ("tiny" or
    "small"), pages without trustworthy text, such as scans, are read by OCR with that model;
    the model is downloaded on first use.

    A dict: title (None when none is recognized), markdown (the whole document), headings (each
    page and title, in order, without levels), and pages (each page, markdown, needs_ocr when
    its text is missing or unreliable and was not OCR'd, ocr_reasons, and source: "native",
    "ocr" or "both")."""
    if ocr is not None:
        _find_runtimes()
    return _farser.parse(_bytes(source), password=password, ocr=ocr, ocr_dpi=ocr_dpi)


def search_text(
    source: Source,
    *,
    pages: Optional[Iterable[int]] = None,
    password: Optional[str] = None,
    ocr: Optional[Model] = None,
    word_boxes: bool = False,
    ocr_dpi: float = 150.0,
) -> list[dict]:
    """Every page's search text, in page order: every word, in an order that keeps phrases
    together. With `ocr` ("tiny" or "small"), pages without trustworthy text, such as scans,
    are read by OCR with that model; the model is downloaded on first use.

    Each page is a dict: page, width, height, text, ocr_chars, and words when `word_boxes`."""
    if ocr is not None:
        _find_runtimes()
    return _farser.search_text(
        _bytes(source),
        pages=None if pages is None else list(pages),
        password=password,
        ocr=ocr,
        word_boxes=word_boxes,
        ocr_dpi=ocr_dpi,
    )


def ocr_pages(
    source: Source,
    pages: Iterable[int],
    *,
    password: Optional[str] = None,
    model: Model = "tiny",
    dpi: float = 150.0,
    word_boxes: bool = False,
) -> list[dict]:
    """OCR the given pages, whatever text they have. "tiny" is three to four times faster;
    "small" misreads less of old and handwritten scans."""
    _find_runtimes()
    return _farser.ocr_pages(
        _bytes(source), list(pages), password=password, model=model, dpi=dpi, word_boxes=word_boxes
    )


def detect(source: Source) -> dict:
    """The document's type and metadata, and which pages need OCR and why."""
    return _farser.detect(_bytes(source))


def detect_and_search(source: Source) -> tuple[dict, list[dict]]:
    """`detect` and every page's native search text, from one read of the document. A page
    whose text cannot be trusted has none, `needs_ocr`, and `ocr_reasons` saying why."""
    return _farser.detect_and_search(_bytes(source))
