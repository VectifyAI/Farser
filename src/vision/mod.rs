//! Optional native vision primitives used by OCR pipelines.
//!
//! The existing lopdf extractor remains the default path. Native page
//! rendering is available only with the `render-pdfium` feature. Engine
//! contracts are available with `vision`, while checksum-verified model
//! resolution is a separate `model-cache` feature. The `ocr-oar` feature adds
//! a CPU PP-OCRv6 Small implementation of [`OcrEngine`]. These remain separate
//! so browser WASM, text-only consumers, and renderer-only users take on no
//! model-management or inference dependencies.

#[cfg(all(feature = "vision", not(target_arch = "wasm32")))]
mod contracts;
#[cfg(all(feature = "model-download", not(target_arch = "wasm32")))]
mod download;
#[cfg(all(feature = "ocr", not(target_arch = "wasm32")))]
#[cfg(all(feature = "model-cache", not(target_arch = "wasm32")))]
mod models;
#[cfg(all(feature = "ocr-oar", not(target_arch = "wasm32")))]
mod oar;
#[cfg(all(feature = "ocr", not(target_arch = "wasm32")))]
pub(crate) mod pipeline;
#[cfg(all(feature = "vision", not(target_arch = "wasm32")))]
mod render;

#[cfg(all(feature = "render-pdfium", not(target_arch = "wasm32")))]
mod pdfium;

#[cfg(all(feature = "vision", not(target_arch = "wasm32")))]
pub use contracts::{
    ImagePoint, ImageQuad, ModelDownloadPolicy, ModelIdentity, OcrMode, OcrOptions, OcrPage,
    OcrSpan, PageRenderer,
};
#[cfg(all(feature = "model-download", not(target_arch = "wasm32")))]
pub use download::{HttpModelDownloadError, HttpModelDownloader};
#[cfg(all(feature = "model-cache", not(target_arch = "wasm32")))]
pub use models::{
    ModelAcquireError, ModelArtifact, ModelArtifactKind, ModelDownloader, ModelPaths, ModelStore,
    ModelStoreError, PP_OCR_V6_SMALL, PP_OCR_V6_TINY,
};
#[cfg(all(feature = "ocr-oar", not(target_arch = "wasm32")))]
pub use oar::{OarOcrEngine, OarOcrError};
#[cfg(all(feature = "vision", not(target_arch = "wasm32")))]
pub use render::{
    PageTransform, RenderBufferError, RenderOptions, RenderPixelFormat, RenderedPage,
};

#[cfg(all(feature = "render-pdfium", not(target_arch = "wasm32")))]
pub use pdfium::PdfiumRenderer;
