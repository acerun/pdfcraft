//! pdfcraft-render — page rasterization and document inspection.
//!
//! **Bootstrap status (see ADR-0004):** rasterization uses the shared `craft-pdf` facade over `hayro`
//! (hayro-interpret + vello_cpu). Inspection uses the lazy `cos` reader with a read-only lopdf
//! object adapter and retains `lopdf` loading for compatibility repairs. The renderer and that
//! adapter are replaced by `model` and the DisplayList design in M1–M2. The public API is what the engine and UI rely on, so
//! the swap stays internal to this crate.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod backend;
mod inspect;
mod link_area;
pub mod parsed;
mod pixels;
mod raster;
mod reading;
mod structure;
mod system_font;
pub mod text;
pub mod transition;

pub use inspect::{
    Annotation, Attachment, AttachmentSource, DestView, DocInfo, Field, FieldKind, FontInfo, InspectOptions, Layer, LayerItem, LayerOp, LayerRow,
    Link, LinkTarget, MAX_GROUP_DEPTH, OutlineItem, PageInfo, PageTransition, Popup, Portfolio, PortfolioView, RemoteDestination, ReviewStates,
    TransitionStyle, Xfa, attachment_data, check_pages, fill_group_text, group_primaries, inspect, inspect_fonts_from_cos, inspect_structure_full,
    inspect_transitions_from_cos, inspect_with_cos, inspect_with_parsed, link_replies, looks_like_pdf, named_destination, page_count, pretty_date,
    thread_tops, upright_rect,
};
pub use link_area::{MAX_LINK_QUADS, MAX_URI_BASE_BYTES, link_quads, quad_contains, resolve_uri};
pub use parsed::{ParseOutcome, ParsedPdf, ParsedPdfHandle, PdfId, RenderCancel, StuckKey};
pub use pixels::Pixels;
pub use raster::runtime::{RenderJobHandle, RenderPriority, RenderRuntime};
pub use raster::{
    MAX_PIXELS, MAX_SIDE, PRINT_TAG, PageRenderer, RenderConfig, RenderPool, RenderRequest, RenderSession, RenderStats, RenderStatus, RenderWarning,
    RenderedPage, RequestKind, Retiring, Tile, device_pixels, effective_scale,
};
pub use reading::{ReadingColors, ReadingParams};
pub use text::{ExtractError, GlyphText, PageText, SearchPage, TextGlyph};

/// Errors surfaced to the user when a document cannot be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the file is not a readable PDF: {0}")]
    Invalid(String),
    #[error("the document is protected by a password")]
    NeedsPassword,
    #[error("the password is incorrect")]
    WrongPassword,
    #[error("{0}")]
    Unsupported(String),
    #[error("opening the document was cancelled")]
    Cancelled,
}

#[cfg(test)]
mod lab_bradford_tests;
