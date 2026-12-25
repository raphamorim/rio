// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.
//
// In rio it has been rewritten as a packed `u64`. The previous design held
// `c`, `fg`, `bg`, `flags`, and an `Option<Arc<CellExtra>>` inline (24 bytes
// per cell + per-cell heap allocations for "extras"). All variable-sized
// data now lives in per-grid side tables (`StyleSet`, `ExtrasTable`); the
// cell itself is 8 bytes.

use crate::crosswords::grid::GridSquare;
use crate::crosswords::style::{StyleId, DEFAULT_STYLE_ID};
use crate::crosswords::Column;
use crate::crosswords::Row;
use bitflags::bitflags;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Bit layout for Square(u64)
//
// bits 0..20 (21): codepoint (Unicode scalar value, max 0x10_FFFF)
// OR low bits of bg color when content_tag != Codepoint
// bits 21..22 (2): wide (Wide enum)
// bits 23..29 (7): per-cell flag bits (CellFlags), incl WRAPLINE at bit 0
// bits 30..31 (2): content_tag (NEW)
// 0 = Codepoint (text cell, use style_id below)
// 1 = BgPalette (bg-only cell, palette index in 32..39)
// 2 = BgRgb (bg-only cell, RGB packed in 32..55)
// 3 = reserved
// bits 32..47 (16): style_id (when tag == Codepoint)
// bg palette idx in low 8 (when tag == BgPalette)
// bg RGB.r:g in low 16 (when tag == BgRgb)
// bits 48..63 (16): extras_id (when tag == Codepoint)
// bg RGB.b in low 8 (when tag == BgRgb)
//
// The bg-only encoding (BgPalette / BgRgb) is the trick: cells that
// represent a colored background with no text don't need a style table
// lookup at all, which is the dominant cost for large filled regions
// (selection, padding, blank lines after `clear`, color blocks).
// ---------------------------------------------------------------------------

const CODEPOINT_SHIFT: u64 = 0;
const CODEPOINT_MASK: u64 = (1 << 21) - 1;

const WIDE_SHIFT: u64 = 21;
const WIDE_MASK: u64 = 0b11 << WIDE_SHIFT;

const CELL_FLAGS_SHIFT: u64 = 23;
const CELL_FLAGS_MASK: u64 = 0x7F << CELL_FLAGS_SHIFT; // 7 bits incl WRAPLINE

const CONTENT_TAG_SHIFT: u64 = 30;

const STYLE_ID_SHIFT: u64 = 32;
const STYLE_ID_MASK: u64 = 0xFFFF << STYLE_ID_SHIFT;

const EXTRAS_ID_SHIFT: u64 = 48;
const EXTRAS_ID_MASK: u64 = 0xFFFF << EXTRAS_ID_SHIFT;

// Bg-color slot reuse (only valid when content_tag != Codepoint).
const BG_PALETTE_SHIFT: u64 = 32;
const BG_PALETTE_MASK: u64 = 0xFF << BG_PALETTE_SHIFT;

const BG_RGB_R_SHIFT: u64 = 32;
const BG_RGB_G_SHIFT: u64 = 40;
const BG_RGB_B_SHIFT: u64 = 48;

/// Wide-character state for a cell. Encoded in 2 bits.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wide {
    /// Normal single-cell character.
    Narrow = 0,
    /// First cell of a double-wide character.
    Wide = 1,
    /// Second cell of a double-wide character.
    Spacer = 2,
    /// Trailing spacer at end of a soft-wrapped line indicating a wide
    /// character continues on the next line.
    LeadingSpacer = 3,
}

impl Wide {
    #[inline]
    fn from_bits(bits: u64) -> Wide {
        match (bits >> WIDE_SHIFT) & 0b11 {
            0 => Wide::Narrow,
            1 => Wide::Wide,
            2 => Wide::Spacer,
            _ => Wide::LeadingSpacer,
        }
    }
}

/// Discriminator for what the cell's payload represents. Default is
/// `Codepoint`, the standard text cell. The bg-only variants are an
/// optimization for cells that carry only a background color (selection,
/// padding, color rectangles, blank lines after `clear`) — they encode the
/// color directly in the cell, skipping the style table entirely.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentTag {
    /// Standard text cell. Codepoint in bits 0..20, style_id in bits 32..47.
    Codepoint = 0,
    /// Bg-only cell with a palette-indexed background.
    /// Palette index in bits 32..39.
    BgPalette = 1,
    /// Bg-only cell with an RGB background.
    /// RGB packed in bits 32..55 (R, G, B).
    BgRgb = 2,
}

impl ContentTag {
    /// Decode the content tag from a raw `Square` u64. Public so render
    /// hot loops can read the cell once and dispatch on the tag without
    /// going through the `Square::content_tag()` method (which reloads
    /// the cell from memory if the optimizer can't prove it aliases).
    #[inline(always)]
    pub fn from_bits(bits: u64) -> ContentTag {
        match (bits >> CONTENT_TAG_SHIFT) & 0b11 {
            0 => ContentTag::Codepoint,
            1 => ContentTag::BgPalette,
            _ => ContentTag::BgRgb,
        }
    }
}

bitflags! {
 /// Per-cell flags that DON'T live in the style table. SGR-related
 /// attributes (bold, italic, underline, etc.) live in `StyleFlags`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CellFlags: u8 {
 /// Soft-wrap continuation marker on the last cell of a wrapped line.
        const WRAPLINE         = 1 << 0;
        const SEMANTIC_INPUT   = 1 << 1;
 /// Cell carries hyperlink metadata. Lookup via extras_id.
        const HYPERLINK        = 1 << 2;
 /// Cell carries zero-width marks, stored in its row's `marks`.
        const GRAPHEME         = 1 << 3;
        const SEMANTIC_PROMPT  = 1 << 4;
 /// Written under DECSCA 1: selective erase (DECSED, DECSEL) skips it.
        const PROTECTED        = 1 << 5;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum SemanticContent {
    #[default]
    Output,
    Input,
    Prompt,
}

/// Counter for hyperlinks without explicit ID.
static HYPERLINK_ID_SUFFIX: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hyperlink {
    inner: Arc<HyperlinkInner>,
}

impl Hyperlink {
    pub fn new<T: ToString>(id: Option<T>, uri: T) -> Self {
        let inner = Arc::new(HyperlinkInner::new(id, uri));
        Self { inner }
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn uri(&self) -> &str {
        &self.inner.uri
    }

    /// The link came without an id (OSC 8's `id=`), and rio made one up.
    pub(crate) fn has_implicit_id(&self) -> bool {
        self.inner.implicit
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct HyperlinkInner {
    id: String,
    uri: String,
    implicit: bool,
}

impl HyperlinkInner {
    pub fn new<T: ToString>(id: Option<T>, uri: T) -> Self {
        let implicit = id.is_none();
        let id = match id {
            Some(id) => id.to_string(),
            None => {
                let mut id = HYPERLINK_ID_SUFFIX
                    .fetch_add(1, Ordering::Relaxed)
                    .to_string();
                id.push_str("_rio");
                id
            }
        };

        Self {
            id,
            uri: uri.to_string(),
            implicit,
        }
    }
}

/// Index into `Grid::extras_table`. `0` means "no extras".
pub type ExtrasId = u16;

/// Storage for the rare per-cell data that used to live inside `CellExtra`.
/// Allocated only for cells that need it; pooled in a `Vec` on the grid.
///
/// Zero-width marks are not here: they live in the row's `marks`,
/// keyed by column and gated by `CellFlags::GRAPHEME`.
///
/// TODO: move hyperlinks and glyph bindings out of the cell into a map
/// keyed by cell position as well and drop the 16-bit `extras_id`,
/// freeing 16 bits of the cell for new fields.
#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub struct Extras {
    pub hyperlink: Option<Hyperlink>,
    /// The Glyph Protocol registration this block codepoint was printed
    /// with, as its registry version (spec §6.3). The cell draws that
    /// registration whatever is registered at the codepoint later.
    pub glyph: Option<u32>,
}

impl Extras {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.hyperlink.is_none() && self.glyph.is_none()
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Square(u64);

impl Default for Square {
    #[inline]
    fn default() -> Square {
        Square(0)
    }
}

impl Square {
    /// Create a cell with the given codepoint and the default style/extras.
    #[inline]
    pub fn from_char(c: char) -> Self {
        let mut s = Square(0);
        s.set_c(c);
        s
    }

    /// Build a cell by OR-ing a codepoint into a `template` whose codepoint
    /// field is zero (i.e. style / extras / flags only). One store, no
    /// read-modify-write — used by the print-run fast path where the
    /// template is hoisted out of the per-cell loop. Because a codepoint is
    /// 21 bits at shift 0 and the template's codepoint bits are zero, the OR
    /// is exactly `default() + set_style_id + set_extras_id + set_cell_flags
    /// + set_c(c)`.
    #[inline]
    pub fn from_template(template: Square, c: char) -> Self {
        let cp = c as u32 as u64;
        debug_assert!(cp <= CODEPOINT_MASK, "codepoint exceeds 21 bits");
        debug_assert!(
            template.0 & CODEPOINT_MASK == 0,
            "template must have a zero codepoint field"
        );
        Square(template.0 | cp)
    }

    /// The cell's byte when it is plain ASCII text in style `style`: a
    /// narrow codepoint cell with no extras, no link, no grapheme (the
    /// soft-wrap marker aside), holding a printable ASCII character or
    /// nothing (a space). One mask and compare, for serializers whose
    /// cells mostly look like that.
    #[inline(always)]
    pub(crate) fn ascii_in_style(self, style: StyleId) -> Option<u8> {
        self.ascii_in(style, None)
    }

    /// [`Self::ascii_in_style`], for a cell in the link whose extras id is
    /// `link` (its extras holding that link and nothing else), or in none.
    #[inline(always)]
    pub(crate) fn ascii_in(self, style: StyleId, link: Option<ExtrasId>) -> Option<u8> {
        const WRAPLINE_BIT: u64 = (CellFlags::WRAPLINE.bits() as u64) << CELL_FLAGS_SHIFT;
        const LINK_BIT: u64 = (CellFlags::HYPERLINK.bits() as u64) << CELL_FLAGS_SHIFT;
        let rest = self.0 & !(CODEPOINT_MASK | WRAPLINE_BIT);
        let mut want = (style as u64) << STYLE_ID_SHIFT;
        if let Some(id) = link {
            want |= ((id as u64) << EXTRAS_ID_SHIFT) | LINK_BIT;
        }
        if rest != want {
            return None;
        }
        match self.0 & CODEPOINT_MASK {
            0 => Some(b' '),
            cp @ 0x20..=0x7e => Some(cp as u8),
            _ => None,
        }
    }

    /// Whether the cell is text in `style` and `link` as for
    /// [`Self::ascii_in`]: any character, with or without marks, of any
    /// width.
    #[inline(always)]
    pub(crate) fn is_text_in(self, style: StyleId, link: Option<ExtrasId>) -> bool {
        const MARKS_BIT: u64 = (CellFlags::GRAPHEME.bits() as u64) << CELL_FLAGS_SHIFT;
        Square(self.0 & !(CODEPOINT_MASK | WIDE_MASK | MARKS_BIT))
            .ascii_in(style, link)
            .is_some()
    }

    /// The cell's byte when it is plain ASCII text in any style: like
    /// [`Self::ascii_in_style`], for text without attributes.
    #[inline(always)]
    pub(crate) fn ascii(self) -> Option<u8> {
        self.ascii_in_style(self.style_id())
    }

    /// Read the underlying packed bits. Used by render hot loops that want
    /// to extract multiple fields from a single cell load — calling the
    /// individual accessors would otherwise reload the cell from memory
    /// each time the optimizer can't prove they alias.
    #[inline(always)]
    pub fn raw(self) -> u64 {
        self.0
    }

    /// The cell's base character only.
    ///
    /// This is **not** the cell's full text: combining marks, ZWJ joiners and
    /// variation selectors live in the row's `marks`, so reading only this
    /// silently drops them. Use `Grid::cell_text` when you want the text.
    #[inline]
    pub fn c(self) -> char {
        let cp = ((self.0 >> CODEPOINT_SHIFT) & CODEPOINT_MASK) as u32;
        // Safety: we only ever store valid Unicode scalar values via set_c.
        char::from_u32(cp).unwrap_or('\0')
    }

    #[inline]
    pub fn set_c(&mut self, c: char) {
        let cp = c as u32 as u64;
        debug_assert!(cp <= CODEPOINT_MASK, "codepoint exceeds 21 bits");
        self.0 = (self.0 & !CODEPOINT_MASK) | ((cp & CODEPOINT_MASK) << CODEPOINT_SHIFT);
    }

    /// True if overwriting this cell needs wide-char neighbour cleanup (it is
    /// a wide lead or its trailing spacer). A cheap bit test so a print run
    /// can bulk-classify its target cells before a vectorized fill.
    #[inline]
    pub fn needs_wide_cleanup(self) -> bool {
        matches!(self.wide(), Wide::Wide | Wide::Spacer)
    }

    #[inline]
    pub fn wide(self) -> Wide {
        Wide::from_bits(self.0)
    }

    #[inline]
    pub fn set_wide(&mut self, w: Wide) {
        self.0 = (self.0 & !WIDE_MASK) | ((w as u64) << WIDE_SHIFT);
    }

    #[inline]
    pub fn cell_flags(self) -> CellFlags {
        let bits = ((self.0 & CELL_FLAGS_MASK) >> CELL_FLAGS_SHIFT) as u8;
        CellFlags::from_bits_truncate(bits)
    }

    #[inline]
    pub fn set_cell_flags(&mut self, f: CellFlags) {
        self.0 = (self.0 & !CELL_FLAGS_MASK) | ((f.bits() as u64) << CELL_FLAGS_SHIFT);
    }

    #[inline]
    pub fn insert_cell_flag(&mut self, f: CellFlags) {
        let mut cur = self.cell_flags();
        cur.insert(f);
        self.set_cell_flags(cur);
    }

    #[inline]
    pub fn remove_cell_flag(&mut self, f: CellFlags) {
        let mut cur = self.cell_flags();
        cur.remove(f);
        self.set_cell_flags(cur);
    }

    #[inline]
    pub fn semantic_content(self) -> SemanticContent {
        let flags = self.cell_flags();
        if flags.contains(CellFlags::SEMANTIC_PROMPT) {
            SemanticContent::Prompt
        } else if flags.contains(CellFlags::SEMANTIC_INPUT) {
            SemanticContent::Input
        } else {
            SemanticContent::Output
        }
    }

    #[inline]
    pub fn set_semantic_content(&mut self, content: SemanticContent) {
        let mut flags = self.cell_flags();
        flags.remove(CellFlags::SEMANTIC_INPUT | CellFlags::SEMANTIC_PROMPT);
        match content {
            SemanticContent::Output => {}
            SemanticContent::Input => flags.insert(CellFlags::SEMANTIC_INPUT),
            SemanticContent::Prompt => flags.insert(CellFlags::SEMANTIC_PROMPT),
        }
        self.set_cell_flags(flags);
    }

    #[inline]
    pub fn contains_cell_flag(self, f: CellFlags) -> bool {
        self.cell_flags().contains(f)
    }

    /// Read the raw style id bits.
    ///
    /// **The caller must check `content_tag()` first.** For non-Codepoint
    /// cells the upper 32 bits hold the bg color encoding, not a style id.
    /// We deliberately do not branch on the tag here so the renderer hot
    /// loop stays branchless when it has already established the cell is
    /// a Codepoint cell.
    #[inline(always)]
    pub fn style_id(self) -> StyleId {
        ((self.0 & STYLE_ID_MASK) >> STYLE_ID_SHIFT) as StyleId
    }

    #[inline]
    pub fn set_style_id(&mut self, id: StyleId) {
        self.0 = (self.0 & !STYLE_ID_MASK) | ((id as u64) << STYLE_ID_SHIFT);
    }

    /// Tag-checked variant of [`Self::style_id`], safe on any cell:
    /// `None` for bg-only cells, whose upper bits hold color bits
    /// rather than a style id. Deliberately an exhaustive match so a
    /// new `ContentTag` variant forces a decision here.
    #[inline]
    pub fn style_id_checked(self) -> Option<StyleId> {
        match self.content_tag() {
            ContentTag::Codepoint => Some(self.style_id()),
            ContentTag::BgPalette | ContentTag::BgRgb => None,
        }
    }

    /// Tag-checked variant of [`Self::extras_id`], safe on any cell.
    /// Exhaustive for the same reason as [`Self::style_id_checked`].
    #[inline]
    pub fn extras_id_checked(self) -> Option<ExtrasId> {
        match self.content_tag() {
            ContentTag::Codepoint => self.extras_id(),
            ContentTag::BgPalette | ContentTag::BgRgb => None,
        }
    }

    /// Read the cell's extras id, if any.
    ///
    /// **The caller must check `content_tag()` first** if the cell might be
    /// a bg-only cell — those reuse the upper 32 bits for the bg color, so
    /// `extras_id()` would return garbage. For Codepoint cells (the
    /// overwhelming majority) this is a single bit extract.
    #[inline(always)]
    pub fn extras_id(self) -> Option<ExtrasId> {
        let id = ((self.0 & EXTRAS_ID_MASK) >> EXTRAS_ID_SHIFT) as ExtrasId;
        if id == 0 {
            None
        } else {
            Some(id)
        }
    }

    #[inline]
    pub fn set_extras_id(&mut self, id: Option<ExtrasId>) {
        let bits = id.unwrap_or(0) as u64;
        self.0 = (self.0 & !EXTRAS_ID_MASK) | (bits << EXTRAS_ID_SHIFT);
    }

    #[inline]
    pub fn content_tag(self) -> ContentTag {
        ContentTag::from_bits(self.0)
    }

    /// Convert this cell into a bg-only cell holding a palette-indexed
    /// background. Drops codepoint, wide, style_id, and extras_id; preserves
    /// per-cell flags (so e.g. `WRAPLINE` survives a clear-to-end-of-line).
    #[inline]
    pub fn set_bg_palette(&mut self, idx: u8) {
        let preserved = self.0 & CELL_FLAGS_MASK;
        self.0 = preserved
            | ((ContentTag::BgPalette as u64) << CONTENT_TAG_SHIFT)
            | ((idx as u64) << BG_PALETTE_SHIFT);
    }

    /// Convert this cell into a bg-only cell holding an RGB background.
    #[inline]
    pub fn set_bg_rgb(&mut self, r: u8, g: u8, b: u8) {
        let preserved = self.0 & CELL_FLAGS_MASK;
        self.0 = preserved
            | ((ContentTag::BgRgb as u64) << CONTENT_TAG_SHIFT)
            | ((r as u64) << BG_RGB_R_SHIFT)
            | ((g as u64) << BG_RGB_G_SHIFT)
            | ((b as u64) << BG_RGB_B_SHIFT);
    }

    /// Read the inline-encoded palette index. Only meaningful when
    /// `content_tag() == BgPalette` — call after the tag check.
    #[inline]
    pub fn bg_palette_index(self) -> u8 {
        ((self.0 & BG_PALETTE_MASK) >> BG_PALETTE_SHIFT) as u8
    }

    /// Read the inline-encoded RGB. Only meaningful when
    /// `content_tag() == BgRgb`.
    #[inline]
    pub fn bg_rgb(self) -> (u8, u8, u8) {
        (
            ((self.0 >> BG_RGB_R_SHIFT) & 0xFF) as u8,
            ((self.0 >> BG_RGB_G_SHIFT) & 0xFF) as u8,
            ((self.0 >> BG_RGB_B_SHIFT) & 0xFF) as u8,
        )
    }

    /// True if this cell encodes its background inline (no text content,
    /// no style table lookup needed). Used by the renderer hot loop.
    #[inline]
    pub fn is_bg_only(self) -> bool {
        !matches!(self.content_tag(), ContentTag::Codepoint)
    }

    /// Clear all per-cell state. Used by `clear_wide` and similar.
    #[inline]
    pub fn clear(&mut self) {
        *self = Square(0);
    }

    /// Reset the cell using a template. Preserves the template's style id;
    /// drops any extras the cell currently has (caller must free the slot).
    #[inline]
    pub fn reset(&mut self, template: Square) {
        let new = Square(0).with_style_id(template.style_id());
        *self = new;
    }

    /// Builder helper for tests.
    #[inline]
    pub fn with_style_id(mut self, id: StyleId) -> Self {
        self.set_style_id(id);
        self
    }

    #[inline]
    pub fn is_default(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub fn is_wide(self) -> bool {
        matches!(self.wide(), Wide::Wide)
    }

    #[inline]
    pub fn is_spacer(self) -> bool {
        matches!(self.wide(), Wide::Spacer)
    }

    #[inline]
    pub fn is_leading_spacer(self) -> bool {
        matches!(self.wide(), Wide::LeadingSpacer)
    }

    #[inline]
    pub fn wrapline(self) -> bool {
        self.contains_cell_flag(CellFlags::WRAPLINE)
    }

    #[inline]
    pub fn set_wrapline(&mut self, on: bool) {
        if on {
            self.insert_cell_flag(CellFlags::WRAPLINE);
        } else {
            self.remove_cell_flag(CellFlags::WRAPLINE);
        }
    }

    #[inline]
    pub fn has_extras(self) -> bool {
        self.extras_id_checked().is_some()
    }

    #[inline]
    pub fn has_grapheme(self) -> bool {
        self.contains_cell_flag(CellFlags::GRAPHEME) && !self.is_bg_only()
    }

    #[inline]
    pub fn has_hyperlink(self) -> bool {
        self.contains_cell_flag(CellFlags::HYPERLINK)
    }

    #[inline]
    pub fn is_protected(self) -> bool {
        self.contains_cell_flag(CellFlags::PROTECTED)
    }

    #[inline]
    pub fn set_protected(&mut self, on: bool) {
        if on {
            self.insert_cell_flag(CellFlags::PROTECTED);
        } else {
            self.remove_cell_flag(CellFlags::PROTECTED);
        }
    }
}

impl GridSquare for Square {
    #[inline]
    fn carries_style(&self) -> bool {
        matches!(self.style_id_checked(), Some(id) if id != DEFAULT_STYLE_ID)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        if self.0 == 0 {
            return true;
        }
        // A cell with an inline bg is NOT empty even if everything else
        // looks default.
        if self.is_bg_only() {
            return false;
        }
        (self.c() == '\0' || self.c() == '\t')
            && self.style_id() == DEFAULT_STYLE_ID
            && self.extras_id().is_none()
            && !self.contains_cell_flag(CellFlags::WRAPLINE)
            && !self.contains_cell_flag(CellFlags::GRAPHEME)
            && matches!(self.wide(), Wide::Narrow)
    }

    #[inline]
    fn is_fill(&self) -> bool {
        self.0 & (CELL_FLAGS_MASK | WIDE_MASK) == 0
            && (self.is_bg_only()
                || (self.c() == '\0' && self.extras_id_checked().is_none()))
    }

    #[inline]
    fn reset(&mut self, template: &Self) {
        let style_id = template.style_id();
        *self = Square(0).with_style_id(style_id);
    }
}

pub trait LineLength {
    /// Calculate the occupied TEXTUAL line length: up to the last cell
    /// carrying a character or extras. Deliberately narrower than
    /// `GridSquare::is_empty`, which also counts bg-only cells and
    /// styled blanks as occupied; this feeds selection/copy, where
    /// colored blanks contribute no text.
    fn line_length(&self) -> Column;
}

impl LineLength for [Square] {
    fn line_length(&self) -> Column {
        let mut length = Column(0);

        if self[self.len() - 1].wrapline() {
            return Column(self.len());
        }

        for (index, cell) in self.iter().rev().enumerate() {
            if cell.c() != '\0' || cell.has_extras() || cell.has_grapheme() {
                length = Column(self.len() - index);
                break;
            }
        }

        length
    }
}

impl LineLength for crate::crosswords::grid::view::RowRef<'_, Square> {
    fn line_length(&self) -> Column {
        self.cells().line_length()
    }
}

impl LineLength for Row<Square> {
    fn line_length(&self) -> Column {
        self.inner.line_length()
    }
}

pub trait ResetDiscriminant<T> {
    /// Value based on which equality for the reset will be determined.
    fn discriminant(&self) -> T;
}

impl<T: Copy> ResetDiscriminant<T> for T {
    fn discriminant(&self) -> T {
        *self
    }
}

impl ResetDiscriminant<StyleId> for Square {
    fn discriminant(&self) -> StyleId {
        self.style_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::mem;

    use crate::crosswords::grid::row::Row;
    use crate::crosswords::pos::Column;

    #[test]
    fn line_length_ignores_bg_only_cells_regardless_of_color() {
        // A bg-only cell's upper bits hold color channels where a
        // Codepoint cell keeps its extras id; line_length must not read
        // them as one (a nonzero blue channel used to count the cell as
        // text while zero dropped it). Bg-only cells carry no text, so
        // they never extend the textual line length.
        let mut row: Row<Square> = Row::new(4);
        row[Column(1)].set_bg_rgb(10, 20, 0);
        assert_eq!(row.line_length(), Column(0));

        let mut row: Row<Square> = Row::new(4);
        row[Column(1)].set_bg_rgb(10, 20, 30);
        assert_eq!(row.line_length(), Column(0));

        // Text after a bg-only cell still counts normally.
        let mut row: Row<Square> = Row::new(4);
        row[Column(0)].set_bg_rgb(10, 20, 30);
        row[Column(1)] = Square::from_char('x');
        assert_eq!(row.line_length(), Column(2));
    }

    #[test]
    fn checked_id_accessors_reject_bg_only_cells() {
        let mut sq = Square::default();
        sq.set_style_id(7);
        assert_eq!(sq.style_id_checked(), Some(7));

        let mut bg = Square::default();
        bg.set_bg_rgb(1, 2, 3);
        assert_eq!(bg.style_id_checked(), None);
        assert_eq!(bg.extras_id_checked(), None);
        assert!(!bg.has_extras());
    }

    #[test]
    fn square_is_eight_bytes() {
        // The whole point of this rewrite.
        assert_eq!(mem::size_of::<Square>(), 8);
    }

    #[test]
    fn codepoint_round_trip() {
        let mut s = Square(0);
        s.set_c('🦀');
        assert_eq!(s.c(), '🦀');
        s.set_c('a');
        assert_eq!(s.c(), 'a');
        s.set_c('\0');
        assert_eq!(s.c(), '\0');
    }

    #[test]
    fn style_id_round_trip() {
        let mut s = Square(0);
        s.set_style_id(42);
        assert_eq!(s.style_id(), 42);
        s.set_style_id(0xFFFF);
        assert_eq!(s.style_id(), 0xFFFF);
    }

    #[test]
    fn extras_id_round_trip() {
        let mut s = Square(0);
        assert_eq!(s.extras_id(), None);
        s.set_extras_id(Some(7));
        assert_eq!(s.extras_id(), Some(7));
        s.set_extras_id(None);
        assert_eq!(s.extras_id(), None);
    }

    #[test]
    fn wide_round_trip() {
        let mut s = Square(0);
        for w in [Wide::Narrow, Wide::Wide, Wide::Spacer, Wide::LeadingSpacer] {
            s.set_wide(w);
            assert_eq!(s.wide(), w);
        }
    }

    #[test]
    fn cell_flags_round_trip() {
        let mut s = Square(0);
        s.insert_cell_flag(CellFlags::WRAPLINE | CellFlags::GRAPHEME);
        assert!(s.wrapline());
        assert!(s.has_grapheme());
        assert!(!s.has_hyperlink());
        s.remove_cell_flag(CellFlags::WRAPLINE);
        assert!(!s.wrapline());
        assert!(s.has_grapheme());
    }

    #[test]
    fn fields_are_independent() {
        let mut s = Square(0);
        s.set_c('Z');
        s.set_style_id(0x1234);
        s.set_extras_id(Some(0x5678));
        s.set_wide(Wide::Wide);
        s.insert_cell_flag(CellFlags::WRAPLINE);
        assert_eq!(s.c(), 'Z');
        assert_eq!(s.style_id(), 0x1234);
        assert_eq!(s.extras_id(), Some(0x5678));
        assert_eq!(s.wide(), Wide::Wide);
        assert!(s.wrapline());
    }

    #[test]
    fn bg_palette_round_trip() {
        let mut s = Square(0);
        s.set_bg_palette(42);
        assert_eq!(s.content_tag(), ContentTag::BgPalette);
        assert!(s.is_bg_only());
        assert_eq!(s.bg_palette_index(), 42);
        // bg-only cells have no codepoint
        assert_eq!(s.c(), '\0');
        // NOTE: `style_id()` and `extras_id()` are intentionally
        // branchless on the bg-only/codepoint discriminant — they
        // read raw bits regardless of content_tag. For a bg-only
        // cell those bits hold the bg color encoding, not a style/
        // extras id. Production code (the renderer hot loop) checks
        // `content_tag()` first, so it never asks `style_id()` of a
        // bg-only cell. We don't assert `style_id() == DEFAULT_STYLE_ID`
        // here for that reason. (See comments on `Square::style_id`.)
    }

    #[test]
    fn bg_rgb_round_trip() {
        let mut s = Square(0);
        s.set_bg_rgb(0x12, 0x34, 0x56);
        assert_eq!(s.content_tag(), ContentTag::BgRgb);
        assert!(s.is_bg_only());
        assert_eq!(s.bg_rgb(), (0x12, 0x34, 0x56));
        assert_eq!(s.c(), '\0');
        // Same caveat as `bg_palette_round_trip`: branchless
        // accessors read raw bits, so `style_id()` of a BgRgb cell
        // returns garbage. The renderer always checks `content_tag()`
        // first.
    }

    #[test]
    fn bg_only_preserves_wrapline() {
        let mut s = Square(0);
        s.set_wrapline(true);
        s.set_bg_rgb(1, 2, 3);
        assert!(s.wrapline());
        assert_eq!(s.bg_rgb(), (1, 2, 3));
    }

    #[test]
    fn bg_only_cells_are_not_empty() {
        let mut s = Square(0);
        s.set_bg_palette(7);
        assert!(!<Square as crate::crosswords::grid::GridSquare>::is_empty(
            &s
        ));
    }

    #[test]
    fn line_length_works() {
        let mut row = Row::<Square>::new(10);
        row[Column(5)].set_c('a');
        assert_eq!(row.line_length(), Column(6));
    }

    #[test]
    fn line_length_works_with_wrapline() {
        let mut row = Row::<Square>::new(10);
        row[Column(9)].set_wrapline(true);
        assert_eq!(row.line_length(), Column(10));
    }
}
