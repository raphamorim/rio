pub mod components;
pub mod context;
pub mod font;
mod font_cache;
pub mod grid;
pub mod layout;
mod premul;
pub mod renderer;
pub mod sprite;
mod sugarloaf;
pub mod text;

/// Single public entry point for the Glyph Protocol — registry types,
/// rasteriser, and atlas-key helpers. Wraps the relevant pieces from
/// `font::glyph_registry` and `renderer::image_cache::colr_raster` so
/// downstream crates have one stable place to import from.
pub mod glyph_protocol {
    pub use crate::font::glyph_registry::{
        in_registration_block, GlyphRegistry, RegisterRejection, RegisteredGlyph,
        StoredPayload, CUSTOM_GLYPH_FONT_ID, CUSTOM_GLYPH_FONT_ID_U32, GLOSSARY_CAPACITY,
        REGISTRATION_BLOCK_END, REGISTRATION_BLOCK_START,
    };
    pub use crate::renderer::image_cache::colr_raster::{
        payload_uses_foreground, rasterize_payload, RasterizedPayload,
    };
    /// `fmt=vg` payloads: parsing and validation.
    pub use rio_graphics::glyph_vector;
}

// Re-export upstream swash so call sites can use `sugarloaf::swash::*`.
// This path was used by the in-tree fork; preserve it for stability.
pub use swash;

// Expose WGPU when the `wgpu` feature is enabled. Downstream code
// that needs `wgpu::Color` etc. picks it up via `sugarloaf::wgpu::…`.
#[cfg(feature = "wgpu")]
pub use wgpu;

pub use swash::{Attributes, Stretch, Style, Weight};

/// Frames of a [`Sugarloaf::new_offscreen_gpu`], shared as dmabufs.
#[cfg(target_os = "linux")]
pub use crate::context::vulkan::{
    DmabufFrame, DmabufHold, DmabufPlane, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR,
};
pub use crate::font_cache::ResolvedGlyph;
pub use crate::sugarloaf::{
    graphics::{
        atlas_image_key, image_key_route, kitty_image_key, route_image_key, ColorType,
        Graphic, GraphicData, GraphicDataEntry, GraphicId, GraphicOverlay, Graphics,
        ResizeCommand, ResizeParameter, MAX_GRAPHIC_DIMENSIONS,
    },
    primitives::{
        is_private_user_area, Corners, CursorKind, ImageProperties, Quad, Rect,
        SugarCursor,
    },
    Color, Colorspace, Sugarloaf, SugarloafBackend, SugarloafErrors, SugarloafRenderer,
    SugarloafWindow, SugarloafWindowSize, SugarloafWithErrors,
};
// `Filter` is the librashader CRT/scanline-filter wrapper — wgpu-only.
#[cfg(feature = "wgpu")]
pub use components::filters::Filter;
pub use layout::{
    SpanStyle, SpanStyleDecoration, TextDimensions, UnderlineInfo, UnderlineShape,
};
