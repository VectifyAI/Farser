//! The input: every page's spans, in paint order.

/// `[left, right, top, bottom]` in PDF points, y growing upward.
pub type RectInput = [f64; 4];

#[derive(Debug, Clone)]
pub struct SpanInput {
    pub bbox: RectInput,
    pub text: String,
    /// Already normalized: subset prefix dropped, aliases applied.
    pub font_name: String,
    pub font_size: f64,
    /// Final: the reader's flag or the font name says bold.
    pub bold: bool,
    pub italic: bool,
    pub skew: f64,
    pub font_family: String,
}

#[derive(Debug, Clone)]
pub struct PageInput {
    /// The unrotated view box `[x0, y0, x1, y1]`, if the reader gave one.
    pub viewport: Option<[f64; 4]>,
    /// The page's /Rotate, in degrees.
    pub rot: i64,
    pub spans: Vec<SpanInput>,
}

#[derive(Debug, Clone)]
pub struct DocInput {
    pub pages: Vec<PageInput>,
}
