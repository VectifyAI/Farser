__version__: str

class FarserError(Exception): ...

def parse(
    data: bytes,
    password: str | None = None,
    ocr: str | None = None,
    ocr_dpi: float = 150.0,
) -> dict: ...
def search_text(
    data: bytes,
    pages: list[int] | None = None,
    password: str | None = None,
    ocr: str | None = None,
    word_boxes: bool = False,
    ocr_dpi: float = 150.0,
) -> list[dict]: ...
def ocr_pages(
    data: bytes,
    pages: list[int],
    password: str | None = None,
    model: str = "tiny",
    dpi: float = 150.0,
    word_boxes: bool = False,
) -> list[dict]: ...
def detect(data: bytes) -> dict: ...
def detect_and_search(data: bytes) -> tuple[dict, list[dict]]: ...
