//! Public contracts between rendering, OCR, and orchestration.

use std::error::Error;
use std::path::PathBuf;

use super::{RenderOptions, RenderedPage};

/// Selects when OCR may run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OcrMode {
    /// Never run OCR. This is the default and preserves existing behavior.
    #[default]
    Off,
    /// Run OCR on every selected page, including pages with native text.
    Force,
}

/// Controls whether missing model artifacts may be fetched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelDownloadPolicy {
    /// Fetch a pinned artifact only after OCR has actually been selected.
    #[default]
    IfMissing,
    /// Never access the network; require an override or a warm model cache.
    Offline,
}

/// OCR engine configuration independent of a particular runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrOptions {
    /// Page-level routing behavior.
    pub mode: OcrMode,
    /// Drop recognition spans below this confidence threshold.
    pub minimum_confidence: f32,
    /// Optional directory containing an offline model set.
    pub model_directory: Option<PathBuf>,
    /// Whether a missing pinned artifact may be downloaded.
    pub model_downloads: ModelDownloadPolicy,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            mode: OcrMode::Off,
            minimum_confidence: 0.0,
            model_directory: None,
            model_downloads: ModelDownloadPolicy::IfMissing,
        }
    }
}

impl OcrOptions {
    /// Creates OCR options with OCR disabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets page-level OCR routing.
    pub fn mode(mut self, mode: OcrMode) -> Self {
        self.mode = mode;
        self
    }
}

/// A point in bitmap space, measured from the top-left in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImagePoint {
    /// Horizontal pixel coordinate.
    pub x: f32,
    /// Vertical pixel coordinate, increasing downward.
    pub y: f32,
}

impl ImagePoint {
    /// Creates a bitmap-space point.
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// Four-point polygon in bitmap coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImageQuad {
    /// Polygon points in engine-provided order.
    pub points: [ImagePoint; 4],
}

impl ImageQuad {
    /// Creates a four-point bitmap polygon.
    pub fn new(points: [ImagePoint; 4]) -> Self {
        Self { points }
    }
}

/// Stable identity for an inference model used in output provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelIdentity {
    /// Model family/name, for example `pp-ocrv6-small`.
    pub name: String,
    /// Immutable model or artifact-set revision.
    pub revision: String,
}

impl ModelIdentity {
    /// Creates a model identity.
    pub fn new(name: impl Into<String>, revision: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            revision: revision.into(),
        }
    }
}

/// One positioned OCR recognition result in bitmap coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrSpan {
    /// Recognized text.
    pub text: String,
    /// Detection polygon in the original rendered page's pixel space.
    pub polygon: ImageQuad,
    /// Recognition confidence in the inclusive range 0–1.
    pub confidence: f32,
    /// Optional text-line orientation in clockwise degrees.
    pub orientation_degrees: Option<f32>,
}

/// OCR output for one 1-indexed page.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrPage {
    /// 1-indexed PDF page number.
    pub page_number: u32,
    /// Positioned recognition spans.
    pub spans: Vec<OcrSpan>,
    /// Mean confidence across accepted spans, when available.
    pub mean_confidence: Option<f32>,
    /// Exact model identity used for this result.
    pub model: ModelIdentity,
    /// OCR wall time for this page.
    pub processing_time_ms: u64,
    /// Non-fatal engine warnings.
    pub warnings: Vec<String>,
}

/// Converts selected PDF pages into renderer-neutral owned bitmaps.
pub trait PageRenderer: Send + Sync {
    /// Renderer-specific failure type.
    type Error: Error + Send + Sync + 'static;

    /// Renders selected 1-indexed pages in the same order as `pages`.
    fn render_pages(
        &self,
        pdf_bytes: &[u8],
        pages: &[u32],
        password: Option<&str>,
        options: &RenderOptions,
    ) -> Result<Vec<RenderedPage>, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_defaults_never_enable_recognition() {
        let options = OcrOptions::default();
        assert_eq!(options.mode, OcrMode::Off);
    }
}
