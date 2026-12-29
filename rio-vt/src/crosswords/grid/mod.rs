// grid/mod.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/mod.rs
// which is licensed under Apache 2.0 license.

pub(crate) mod buffer;
pub mod compress;
pub mod marks;
pub(crate) mod pages;
pub mod resize;
pub mod row;
pub mod storage;
pub mod view;

#[cfg(test)]
mod tests;

use crate::crosswords::pos::Pos;
use crate::crosswords::Cursor;
use crate::crosswords::{Column, Line};
use row::{Row, RowHeader};
use std::cmp::{max, min};
use std::ops::{Bound, Deref, Index, IndexMut, Range, RangeBounds};
use storage::Storage;
use view::{RowCells, RowMut, RowRef};

#[derive(Debug, Copy, Clone)]
pub enum Scroll {
    Delta(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

pub trait GridSquare: Sized {
    fn is_empty(&self) -> bool;
    fn reset(&mut self, template: &Self);
    /// True when the value carries a non-default style id; drives the
    /// per-row `has_styles` hint.
    fn carries_style(&self) -> bool {
        false
    }
    /// A character-less blank, possibly colored: trimmed from a row's tail
    /// on reflow and repeated to the new edge on grow.
    fn is_fill(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct Grid<T> {
    /// Current cursor for writing data.
    pub cursor: Cursor<T>,

    /// Last saved cursor.
    pub saved_cursor: Cursor<T>,

    /// Whether origin mode (DECOM) was set when `saved_cursor` was saved:
    /// DECSC saves it with the cursor and DECRC restores it. Per screen,
    /// like the saved cursor; off when nothing was saved.
    pub(crate) saved_origin: bool,

    /// The kind of character protection selected last on this screen
    /// (SPA, DECSCA). Per screen and kept when the pen stops protecting:
    /// after SPA, plain erases keep sparing protected cells until DECSCA
    /// or a reset.
    pub(crate) protected_mode: crate::ansi::ProtectedMode,

    /// Lines in the grid. Each row holds a list of cells corresponding to the
    /// columns in that row.
    pub raw: Storage<T>,

    /// Number of columns.
    columns: usize,

    /// Number of visible lines.
    lines: usize,

    /// Offset of displayed area.
    ///
    /// If the displayed region isn't at the bottom of the screen, it stays
    /// stationary while more text is emitted. The scrolling implementation
    /// updates this offset accordingly.
    display_offset: usize,

    /// Maximum number of lines in history.
    max_scroll_limit: usize,

    /// Total lines ever evicted off the scrollback ring (dropped from
    /// history at the cap, shrunk by a config change, or purged by
    /// `clear_history`). Together with `history_size` this defines a
    /// stable absolute row space: image placements anchor at
    /// `total_lines_scrolled + history_size + screen_row` and stay
    /// glued to their content even after the ring saturates.
    total_lines_scrolled: u64,

    /// Per-grid intern table for cell styles. Cells store only a `StyleId`;
    /// the actual fg/bg/underline_color/sgr-flags live here and are looked up
    /// at render/SGR-mutation time. The renderer snapshots a clone under the
    /// terminal lock so post-unlock reads don't race PTY writes.
    /// Private so interning must go through [`Self::intern_style`] /
    /// [`Self::sync_template_style`] and the mark-and-sweep cadence
    /// can't be bypassed; readers use [`Self::styles`] and
    /// [`Self::resolve_row_styles`].
    style_set: crate::crosswords::style::StyleSet,

    /// Per-grid storage for the rare per-cell data that used to live inside
    /// `CellExtra` (zero-width chars, hyperlinks, sixel/iterm graphics).
    pub extras_table: ExtrasTable,

    /// When set before `resize`, the column reflow records an exact
    /// old-row to new-row mapping into `reflow_remap` so the caller
    /// can re-anchor image placements to wherever their rows landed.
    /// Costs one Vec sized to the ring, so it is only requested when
    /// placements exist.
    pub track_reflow_remap: bool,

    /// Output of the last tracked column reflow; `None` when tracking
    /// was off or the column count did not change.
    pub reflow_remap: Option<ReflowRemap>,

    pub semantic: crate::crosswords::semantic::SemanticState,
}

/// Exact row mapping recorded during a column reflow, in oldest-first
/// ring positions. A row's absolute index is `base_abs + position`;
/// this holds on both sides of the reflow because cap truncation drops
/// oldest rows and advances the eviction base by the same amount.
#[derive(Debug, Clone)]
pub struct ReflowRemap {
    /// Absolute index of ring position 0 when the reflow started.
    pub base_abs: u64,
    /// For each old position, the position where that row's first
    /// cell landed, or `-1` if the row's content was dropped.
    pub new_pos: Vec<i64>,
}

impl ReflowRemap {
    /// Remap an absolute row through the reflow. `None` means the row
    /// was dropped. Rows already off the ring pass through unchanged;
    /// scrollback expiry owns those.
    pub fn remap_abs(&self, abs: i64) -> Option<i64> {
        let pos = abs - self.base_abs as i64;
        if pos < 0 {
            return Some(abs);
        }
        let new = *self.new_pos.get(pos as usize)?;
        if new < 0 {
            return None;
        }
        Some(self.base_abs as i64 + new)
    }
}

/// Words in a live-id bitset covering the full u16 id space, shared by
/// the styles and extras mark-and-sweeps.
pub(crate) const ID_BITSET_WORDS: usize = (u16::MAX as usize + 1).div_ceil(64);

/// Slot table for `square::Extras`. Index `0` is reserved as the "no extras"
/// sentinel — `Square::extras_id() == None` corresponds to id 0. Slots are
/// reused via a free list when cells are cleared.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtrasTable {
    slots: Vec<Option<crate::crosswords::square::Extras>>,
    free: Vec<u16>,
    /// Content-hash interning: identical extras share one slot.
    /// Emoji and combining sequences repeat constantly, and every
    /// entry here used to burn a fresh slot toward the `u16::MAX`
    /// cap (whose overflow silently drops extras). Invariant: every
    /// live slot's content maps back to its id, maintained by
    /// `alloc` and `sweep_unmarked`/`free`/`clear`. Interning also
    /// means slots are shared — mutating one in place would edit
    /// every referencing cell, so writers must copy-on-write
    /// (clone, modify, re-alloc).
    lookup: rustc_hash::FxHashMap<crate::crosswords::square::Extras, u16>,
    /// Allocations since the last mark-and-sweep. The table holds
    /// hyperlink, zero-width and Glyph Protocol binding data whose
    /// slots stay referenced by cells until their rows scroll off the
    /// ring (the binding sweep, `Crosswords::reclaim_glyphs`, reads the
    /// survivors); without a periodic
    /// sweep, hyperlink-heavy workloads exhaust the u16 id space and
    /// new hyperlinks silently drop. (Images no longer live here;
    /// placements own them with deterministic cleanup.)
    allocs_since_reclaim: usize,
    /// Glyph Protocol print cache, kitty's `bound_idx_plus_1`: for each
    /// registration block codepoint, the version last bound and the
    /// slot holding extras with only that binding. Printing a block
    /// codepoint with no other extras then skips building and hashing
    /// `Extras`. A changed registration is a different version, so a
    /// miss; ids only change hands in `sweep_unmarked`, which empties
    /// it. Allocated on the first binding.
    #[cfg(feature = "graphics")]
    glyph_only: GlyphOnlyCache,
}

/// A cache, so not part of what makes two tables equal.
#[cfg(feature = "graphics")]
#[derive(Clone, Debug, Default)]
struct GlyphOnlyCache(Vec<(u32, crate::crosswords::square::ExtrasId)>);

#[cfg(feature = "graphics")]
impl PartialEq for GlyphOnlyCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// One `reclaim_extras` mark-and-sweep per this many allocations. The
/// mark walks history rows gated by `has_extras`, so the amortized
/// cost per allocation stays sub-microsecond while dead slots are
/// recycled within a bounded drift window.
const EXTRAS_RECLAIM_CADENCE: usize = 4096;

impl ExtrasTable {
    pub fn new() -> Self {
        // Reserve slot 0 as the "none" sentinel so we can use a non-zero id
        // to mean "has extras".
        Self {
            slots: vec![None],
            free: Vec::new(),
            lookup: rustc_hash::FxHashMap::default(),
            allocs_since_reclaim: 0,
            #[cfg(feature = "graphics")]
            glyph_only: GlyphOnlyCache::default(),
        }
    }

    /// The slot of extras holding only a binding of block codepoint
    /// `cp` to `version`, if the print cache has it.
    #[cfg(feature = "graphics")]
    #[inline]
    pub fn glyph_only(
        &self,
        cp: u32,
        version: u32,
    ) -> Option<crate::crosswords::square::ExtrasId> {
        let slot =
            cp.checked_sub(rio_graphics::glyph_namespace::REGISTRATION_BLOCK_START)?;
        match self.glyph_only.0.get(slot as usize) {
            Some(&(v, id)) if id != 0 && v == version => Some(id),
            _ => None,
        }
    }

    /// Remember `id` as the slot of extras holding only a binding of
    /// block codepoint `cp` to `version`.
    #[cfg(feature = "graphics")]
    pub fn set_glyph_only(
        &mut self,
        cp: u32,
        version: u32,
        id: crate::crosswords::square::ExtrasId,
    ) {
        use rio_graphics::glyph_namespace::{
            GLOSSARY_CAPACITY, REGISTRATION_BLOCK_START,
        };
        let Some(slot) = cp.checked_sub(REGISTRATION_BLOCK_START) else {
            return;
        };
        if slot as usize >= GLOSSARY_CAPACITY {
            return;
        }
        let cache = &mut self.glyph_only.0;
        if cache.is_empty() {
            *cache = vec![(0, 0); GLOSSARY_CAPACITY];
        }
        cache[slot as usize] = (version, id);
    }

    pub fn get(
        &self,
        id: crate::crosswords::square::ExtrasId,
    ) -> Option<&crate::crosswords::square::Extras> {
        self.slots.get(id as usize)?.as_ref()
    }

    // NOTE: there is deliberately no `get_mut`. Slots are interned and
    // shared by every cell with equal content; handing out `&mut`
    // would let a writer edit all of them at once. Mutate by cloning,
    // changing, and re-`alloc`ing (copy-on-write).

    /// Return the slot holding `extras`, interning by content: repeat
    /// content reuses its existing slot, new content allocates one.
    /// The returned id is always non-zero (0 on slot exhaustion).
    pub fn alloc(
        &mut self,
        extras: crate::crosswords::square::Extras,
    ) -> crate::crosswords::square::ExtrasId {
        if let Some(&id) = self.lookup.get(&extras) {
            return id;
        }
        self.allocs_since_reclaim += 1;
        if let Some(id) = self.free.pop() {
            self.lookup.insert(extras.clone(), id);
            self.slots[id as usize] = Some(extras);
            return id;
        }
        if self.slots.len() >= u16::MAX as usize {
            log::warn!("ExtrasTable hit u16::MAX slots; dropping new extras");
            return 0;
        }
        let id = self.slots.len() as u16;
        self.lookup.insert(extras.clone(), id);
        self.slots.push(Some(extras));
        id
    }

    /// Nearly out of slot ids: time for `Grid::reclaim_extras`.
    pub fn under_pressure(&self) -> bool {
        self.slots.len() >= u16::MAX as usize && self.free.len() < 256
    }

    /// Whether the caller should run `reclaim_extras` now: either the
    /// allocation cadence elapsed, or the id space is nearly full.
    pub fn should_reclaim(&self) -> bool {
        self.allocs_since_reclaim >= EXTRAS_RECLAIM_CADENCE || self.under_pressure()
    }

    /// Free every allocated slot whose bit is not set in `live`.
    /// Resets the reclaim cadence, matching `StyleSet::sweep_unmarked`.
    pub fn sweep_unmarked(&mut self, live: &[u64]) {
        self.allocs_since_reclaim = 0;
        // Freed ids are reused for other extras.
        #[cfg(feature = "graphics")]
        self.glyph_only.0.fill((0, 0));
        for id in 1..self.slots.len() {
            let marked = live[id / 64] & (1 << (id % 64)) != 0;
            if !marked && self.slots[id].is_some() {
                if let Some(extras) = self.slots[id].take() {
                    self.lookup.remove(&extras);
                }
                self.free.push(id as u16);
            }
        }
    }

    /// The Glyph Protocol registrations live slots are bound to: after
    /// a sweep, exactly the ones some cell on this grid still shows.
    pub fn glyph_versions(&self) -> impl Iterator<Item = u32> + '_ {
        self.slots
            .iter()
            .filter_map(|slot| slot.as_ref().and_then(|extras| extras.glyph))
    }

    // NOTE: there is deliberately no per-slot `free()`. Slots are
    // interned and may be referenced by any number of cells; the only
    // safe reclamation is the mark-and-sweep (`sweep_unmarked`), which
    // proves a slot unreferenced before releasing it.
}

impl<T: GridSquare + Default + PartialEq + Clone> Grid<T> {
    pub fn new(lines: usize, columns: usize, max_scroll_limit: usize) -> Grid<T> {
        Grid {
            raw: Storage::with_capacity(lines, columns),
            max_scroll_limit,
            total_lines_scrolled: 0,
            track_reflow_remap: false,
            reflow_remap: None,
            semantic: Default::default(),
            display_offset: 0,
            saved_cursor: Cursor::default(),
            saved_origin: false,
            protected_mode: Default::default(),
            cursor: Cursor::default(),
            lines,
            columns,
            style_set: crate::crosswords::style::StyleSet::new(),
            extras_table: ExtrasTable::new(),
        }
    }

    /// Update the size of the scrollback history.
    pub fn update_history(&mut self, history_size: usize) {
        let current_history_size = self.history_size();
        if current_history_size > history_size {
            let dropped = current_history_size - history_size;
            self.total_lines_scrolled += dropped as u64;
            self.raw.shrink_lines(dropped);
        }
        self.display_offset = min(self.display_offset, history_size);
        self.max_scroll_limit = history_size;
    }

    pub fn scroll_display(&mut self, scroll: Scroll) {
        self.display_offset = match scroll {
            Scroll::Delta(count) => min(
                max((self.display_offset as i32) + count, 0) as usize,
                self.history_size(),
            ),
            Scroll::PageUp => min(self.display_offset + self.lines, self.history_size()),
            Scroll::PageDown => self.display_offset.saturating_sub(self.lines),
            Scroll::Top => self.history_size(),
            Scroll::Bottom => 0,
        };
    }

    fn increase_scroll_limit(&mut self, count: usize) {
        let count = min(count, self.max_scroll_limit - self.history_size());
        if count != 0 {
            self.raw.initialize(count, self.columns);
        }
    }

    fn decrease_scroll_limit(&mut self, count: usize) {
        // NOTE: not counted into `total_lines_scrolled`. The only
        // caller is `grow_lines`, which trims the surplus rows created
        // by growing the visible area; no content leaves the ring.
        let count = min(count, self.history_size());
        if count != 0 {
            self.raw.shrink_lines(min(count, self.history_size()));
            self.display_offset = min(self.display_offset, self.history_size());
        }
    }

    #[inline]
    pub fn scroll_down(&mut self, region: &Range<Line>, positions: usize) {
        if self.scroll_down_unmarked(region, positions) {
            self.mark_region_dirty(region);
        }
    }

    #[inline]
    pub fn mark_region_dirty(&mut self, region: &Range<Line>) {
        self.raw
            .mark_lines_dirty(region.start, (region.end.0 - region.start.0) as usize);
    }

    /// `scroll_down` leaving moved rows their own dirty bit. False when
    /// the whole region was cleared.
    pub fn scroll_down_unmarked(
        &mut self,
        region: &Range<Line>,
        positions: usize,
    ) -> bool {
        // When rotating the entire region, just reset everything.
        if region.end - region.start <= positions {
            for i in (region.start.0..region.end.0).map(Line::from) {
                self.raw.row_mut_discard(i).reset(&self.cursor.template);
            }

            return false;
        }

        // Which implementation we can use depends on the existence of a scrollback history.
        //
        // Since a scrollback history prevents us from rotating the entire buffer downwards, we
        // instead have to rely on a slower, swap-based implementation.
        if self.max_scroll_limit == 0 {
            // Swap the lines fixed at the bottom to their target positions after rotation.
            //
            // Since we've made sure that the rotation will never rotate away the entire region, we
            // know that the position of the fixed lines before the rotation must already be
            // visible.
            //
            // We need to start from the top, to make sure the fixed lines aren't swapped with each
            // other.
            let screen_lines = self.screen_lines() as i32;
            for i in (region.end.0..screen_lines).map(Line::from) {
                self.raw.swap(i, i - positions as i32);
            }

            // Rotate the entire line buffer downward.
            self.raw.rotate_down(positions);

            // Ensure all new lines are fully cleared.
            for i in (0..positions).map(Line::from) {
                self.raw.row_mut_discard(i).reset(&self.cursor.template);
            }

            // Swap the fixed lines at the top back into position.
            for i in (0..region.start.0).map(Line::from) {
                self.raw.swap(i, i + positions);
            }
        } else {
            // Subregion rotation.
            let range = (region.start + positions).0..region.end.0;
            for line in range.rev().map(Line::from) {
                self.raw.swap(line, line - positions);
            }

            let range = region.start.0..(region.start + positions).0;
            for line in range.rev().map(Line::from) {
                self.raw.row_mut_discard(line).reset(&self.cursor.template);
            }
        }

        true
    }

    pub fn cursor_square(&mut self) -> &mut T {
        let pos = self.cursor.pos;
        self.raw.cell_mut(pos.row, pos.col)
    }

    /// Move lines at the bottom toward the top.
    ///
    /// This is the performance-sensitive part of scrolling.
    pub fn scroll_up(&mut self, region: &Range<Line>, positions: usize) {
        // Storage-level shifts below (`raw.swap`, `raw.rotate`) move
        // row content between line indices without going through
        // `IndexMut`, so the moved Row's `dirty` bit travels with the
        // content rather than tracking the destination line. The region
        // is marked dirty after the move so the snapshot picks up the
        // post-scroll layout. Full-screen scrolls skip this; the caller
        // marks full damage, and the snapshot's full path copies rows
        // regardless of the bit.
        if self.scroll_up_unmarked(region, positions)
            && (region.start.0 != 0 || region.end.0 as usize != self.screen_lines())
        {
            self.mark_region_dirty(region);
        }
    }

    /// `scroll_up` leaving moved rows their own dirty bit. False when
    /// the whole region was cleared.
    pub fn scroll_up_unmarked(&mut self, region: &Range<Line>, positions: usize) -> bool {
        // When rotating the entire region with fixed lines at the top, just reset everything.
        if region.end - region.start <= positions && region.start != 0 {
            for i in (region.start.0..region.end.0).map(Line::from) {
                self.raw.row_mut_discard(i).reset(&self.cursor.template);
            }

            return false;
        }

        // Whether the rows entering at the bottom came round from the top
        // of the ring (the history's oldest, or its headroom): they need no
        // clearing, only blank rows.
        let mut rotated = false;

        // Only rotate the entire history if the active region starts at the top.
        if region.start == 0 {
            // A viewport scrolled into history stays pinned to the same
            // absolute rows by growing the offset alongside history.
            // This belongs to this branch only: a sub-region scroll
            // (region.start != 0, e.g. IL/DL) adds nothing to history,
            // and bumping the offset for it drifts the offset past the
            // rows that exist; `compute_index` then resolves visible
            // lines to the wrong storage slots.
            if self.display_offset != 0 {
                self.display_offset =
                    min(self.display_offset + positions, self.max_scroll_limit);
            }
            // Create scrollback for the new lines. Whatever the cap
            // refuses to grow is evicted off the ring instead.
            let grown = min(positions, self.max_scroll_limit - self.history_size());
            self.total_lines_scrolled += (positions - grown) as u64;
            self.increase_scroll_limit(positions);

            // Swap the lines fixed at the top to their target positions after rotation.
            //
            // Since we've made sure that the rotation will never rotate away the entire region, we
            // know that the position of the fixed lines before the rotation must already be
            // visible.
            //
            // We need to start from the bottom, to make sure the fixed lines aren't swapped with
            // each other.
            for i in (0..region.start.0).rev().map(Line::from) {
                self.raw.swap(i, i + positions);
            }

            // Rotate the entire line buffer upward. The rows that come
            // round to the bottom are given blank ones below.
            self.raw.rotate_unfilled(-(positions as isize));
            rotated = true;

            // Swap the fixed lines at the bottom back into position.
            let screen_lines = self.screen_lines() as i32;
            for i in (region.end.0..screen_lines).rev().map(Line::from) {
                self.raw.swap(i, i - positions);
            }
        } else {
            // Rotate lines without moving anything into history.
            for i in (region.start.0..region.end.0 - positions as i32).map(Line::from) {
                self.raw.swap(i, i + positions);
            }
        }

        // Ensure all new lines are fully cleared.
        for i in (region.end.0 - positions as i32..region.end.0).map(Line::from) {
            if rotated {
                self.raw.blank_line(i, &self.cursor.template);
            } else {
                self.raw.row_mut_discard(i).reset(&self.cursor.template);
            }
        }

        true
    }

    pub fn clear_viewport(&mut self) {
        // Determine how many lines to scroll up by.
        let end = Pos::new(Line(self.lines as i32 - 1), Column(self.columns()));
        let mut iter = self.iter_from(end);
        while let Some(square) = iter.prev() {
            if !square.is_empty() || square.pos.row < 0 {
                break;
            }
        }
        debug_assert!(iter.current.row >= -1);
        let positions = (iter.current.row.0 + 1) as usize;
        let region = Line(0)..Line(self.lines as i32);

        // Clear the viewport.
        self.scroll_up(&region, positions);

        // Reset rotated lines.
        for line in (0..(self.lines - positions)).map(Line::from) {
            self.raw.row_mut_discard(line).reset(&self.cursor.template);
        }
    }

    /// Completely reset the grid state.
    pub fn reset(&mut self) {
        self.clear_history();

        self.saved_cursor = Cursor::default();
        self.saved_origin = false;
        self.protected_mode = Default::default();
        self.cursor = Cursor::default();
        self.semantic = Default::default();
        self.display_offset = 0;

        // Reset all visible lines.
        let range = self.topmost_line().0..(self.screen_lines() as i32);
        for line in range.map(Line::from) {
            self.raw.row_mut_discard(line).reset(&self.cursor.template);
        }
    }
}

impl<T: Default> Grid<T> {
    /// Reset a visible region within the grid.
    pub fn reset_region<R: RangeBounds<Line>>(&mut self, bounds: R)
    where
        T: GridSquare + Clone + Default + PartialEq,
    {
        let start = match bounds.start_bound() {
            Bound::Included(line) => *line,
            Bound::Excluded(line) => *line + 1,
            Bound::Unbounded => Line(0),
        };

        let end = match bounds.end_bound() {
            Bound::Included(line) => *line + 1,
            Bound::Excluded(line) => *line,
            Bound::Unbounded => Line(self.screen_lines() as i32),
        };

        debug_assert!(start < self.screen_lines() as i32);
        debug_assert!(end <= self.screen_lines() as i32);

        for line in (start.0..end.0).map(Line::from) {
            self.raw.row_mut_discard(line).reset(&self.cursor.template);
        }
    }

    /// Absolute index of the oldest row still in the ring: the base
    /// of the stable absolute row space image placements anchor in.
    #[inline]
    pub fn lines_evicted(&self) -> u64 {
        self.total_lines_scrolled
    }

    pub fn clear_history(&mut self) {
        // Explicitly purge all lines from history.
        self.total_lines_scrolled += self.history_size() as u64;
        self.raw.shrink_lines(self.history_size());

        // Reset display offset.
        self.display_offset = 0;
    }

    /// This is used only for initializing after loading ref-tests.
    #[inline]
    #[allow(unused)]
    pub fn initialize_all(&mut self)
    where
        T: GridSquare + Clone + Default,
    {
        // Remove all cached lines to clear them of any content.
        self.truncate();

        // Initialize everything with empty new lines.
        self.raw
            .initialize(self.max_scroll_limit - self.history_size(), self.columns);
    }

    /// This is used only for truncating before saving ref-tests.
    #[inline]
    #[allow(unused)]
    pub fn truncate(&mut self) {
        self.raw.truncate();
    }

    /// Iterate over all cells in the grid starting at a specific pos.
    #[inline]
    pub fn iter_from(&self, current: Pos) -> GridIterator<'_, T> {
        let end = Pos::new(self.bottommost_line(), self.last_column());
        GridIterator {
            grid: self,
            current,
            end,
        }
    }

    /// Iterate over all visible cells.
    ///
    /// This is slightly more optimized than calling `Grid::iter_from` in combination with
    /// `Iterator::take_while`.
    #[inline]
    #[allow(unused)]
    pub fn display_iter(&self) -> GridIterator<'_, T> {
        let last_column = self.last_column();
        let start = Pos::new(Line(-(self.display_offset() as i32) - 1), last_column);
        let end_line = min(start.row + self.screen_lines(), self.bottommost_line());
        let end = Pos::new(end_line, last_column);

        GridIterator {
            grid: self,
            current: start,
            end,
        }
    }

    #[inline]
    pub fn display_offset(&self) -> usize {
        self.display_offset
    }

    #[inline]
    pub fn cursor_cell(&mut self) -> &mut T
    where
        T: Clone,
    {
        let point = self.cursor.pos;
        self.raw.cell_mut(point.row, point.col)
    }
}

use crate::crosswords::square::Square;

use crate::crosswords::style::{Style, StyleId, DEFAULT_STYLE_ID};

// A guard on a row's size in the ring (every row pays for it): one `u64`.
// Set it again, on purpose, when a field is added.
const _: () = assert!(std::mem::size_of::<RowHeader>() == 8);

impl Grid<Square> {
    /// Compress cold history (see `grid::compress`): the history rows not
    /// in the viewport (above it and, scrolled back, below it), and the
    /// rows the ring keeps past the history for a later grow, a block of
    /// rows at a time, oldest first, at most `max_blocks`
    /// new blocks (`None`: all of it). Also drops the decoded copies reads
    /// left. Returns whether there is more to do (`max_blocks` was hit).
    pub fn compress_history(&mut self, max_blocks: Option<usize>) -> bool {
        self.raw
            .compress_from(self.screen_lines(), self.display_offset, max_blocks)
    }

    /// How much of the history (and the rows the ring keeps past it) is
    /// compressed, and its memory.
    pub fn history_memory(&self) -> compress::HistoryMemory {
        self.raw.memory_from(self.screen_lines())
    }

    /// How many blocks of the history reads decoded, ever. It changes when a
    /// read leaves decoded copies for [`Self::compress_history`] to drop.
    pub fn history_decodes(&self) -> u64 {
        self.raw.decodes()
    }

    /// The full text of the cell at `pos`: its base character followed by any
    /// zero-width marks (combining accents, ZWJ joiners, variation selectors).
    ///
    /// Prefer this over [`Square::c`], which returns the base character alone
    /// and so drops the marks.
    pub fn cell_text(&self, pos: Pos) -> impl Iterator<Item = char> + '_ {
        let square = self[pos];
        let marks = if square.has_grapheme() {
            self.row(pos.row).marks().get(pos.col.0)
        } else {
            &[]
        };
        std::iter::once(square.c()).chain(marks.iter().copied())
    }

    /// The zero-width marks attached to the cell at `pos`.
    pub fn marks_at(&self, pos: Pos) -> &[char] {
        if self[pos].has_grapheme() {
            self.row(pos.row).marks().get(pos.col.0)
        } else {
            &[]
        }
    }

    /// Free extras slots no longer referenced by any cell.
    ///
    /// Cells are overwritten and rows drop off the scrollback ring without
    /// freeing their extras slot, so a session heavy on per-cell extras
    /// eventually exhausts the u16 id space.
    /// Mark every slot referenced by a live row (visible + history) or a
    /// cursor template, then free the rest. Swept graphic slots drop their
    /// slot contents (hyperlinks, zero-width overlays).
    /// Allocate an extras slot, transparently running the cadence
    /// mark-and-sweep when it is due. Callers never orchestrate
    /// reclamation; the table counts allocations internally and this
    /// is the only place that acts on the signal.
    pub fn alloc_extras(
        &mut self,
        extras: crate::crosswords::square::Extras,
    ) -> crate::crosswords::square::ExtrasId {
        if self.extras_table.should_reclaim() {
            self.reclaim_extras();
        }
        self.extras_table.alloc(extras)
    }

    pub fn reclaim_extras(&mut self) {
        let live = self.collect_live_ids(
            |sq| sq.extras_id_checked(),
            |header| !header.has_extras(),
            |b| &b.extras,
        );
        self.extras_table.sweep_unmarked(&live);
    }

    /// Bitset of every id yielded by `id_of` over this grid's live
    /// squares: the cells of every raw-storage row `skip_row` doesn't
    /// exclude, plus the cursor templates. A skipped row asserts that
    /// none of its cells can yield an id (the extras sweep skips on
    /// `Row::has_extras`); a stale skip flag makes the sweep free live
    /// ids. The walk covers the raw ring, not the Line-indexed window,
    /// because a scrollback shrink keeps up to `MAX_CACHE_SIZE` rows'
    /// content intact beyond `len` and a later grow re-exposes them
    /// verbatim, so their ids must stay live too. Shared by the styles
    /// and extras mark-and-sweeps so the live-root set is maintained in
    /// one place.
    fn collect_live_ids(
        &self,
        id_of: impl Fn(&Square) -> Option<u16>,
        skip_row: impl Fn(RowHeader) -> bool,
        packed_ids: impl Fn(&compress::Block<Square>) -> &[u16],
    ) -> Vec<u64> {
        let mut live = vec![0u64; ID_BITSET_WORDS];
        let mut set = |id: u16| live[id as usize / 64] |= 1u64 << (id % 64);
        self.raw.for_each_plain_row(|header, cells| {
            if skip_row(header) {
                debug_assert!(
                    cells.iter().all(|sq| id_of(sq).is_none()),
                    "skip_row excluded a row that still carries live ids",
                );
                return;
            }
            for id in cells.iter().filter_map(&id_of) {
                set(id);
            }
        });
        // A compressed page's ids are its block's, kept beside it: marked
        // once per block, nothing decoded.
        self.raw.for_each_packed(|block| {
            for &id in packed_ids(block) {
                set(id);
            }
        });
        for template in [&self.cursor.template, &self.saved_cursor.template] {
            if let Some(id) = id_of(template) {
                set(id);
            }
        }
        live
    }

    /// Read the cell's resolved style, safe on any cell: bg-only cells
    /// synthesize a style carrying their inline background instead of
    /// misreading the color bits as a style id.
    #[inline]
    pub fn style_of(&self, square: &Square) -> Style {
        use crate::config::colors::{AnsiColor, ColorRgb};
        use crate::crosswords::square::ContentTag;
        match square.content_tag() {
            ContentTag::Codepoint => self.style_set.get(square.style_id()),
            ContentTag::BgPalette => Style {
                bg: AnsiColor::Indexed(square.bg_palette_index()),
                ..Style::default()
            },
            ContentTag::BgRgb => {
                let (r, g, b) = square.bg_rgb();
                Style {
                    bg: AnsiColor::Spec(ColorRgb { r, g, b }),
                    ..Style::default()
                }
            }
        }
    }

    /// The interned styles slice; `StyleId`s index into it.
    #[inline]
    pub fn styles(&self) -> &[Style] {
        self.style_set.styles()
    }

    /// Resolve `src`'s style ids into per-cell `Style` values, index-
    /// parallel to the row's cells. Bg-only cells get the default
    /// style; their color travels inline in the cell itself. Snapshots
    /// carry these resolved values instead of ids, so id reuse by the
    /// sweep can never affect rows copied on earlier frames.
    pub fn resolve_row_styles(&self, src: RowRef<'_, Square>, out: &mut Vec<Style>) {
        out.clear();
        if !src.has_styles() {
            out.resize(src.len(), Style::default());
            return;
        }
        // One lookup per change of style id, one write per cell: a row
        // is a handful of runs, and the lookup costs more than the write.
        let mut last_id = None;
        let mut last_style = Style::default();
        out.extend(src.iter().map(|sq| {
            let id = sq.style_id_checked();
            if id != last_id {
                last_id = id;
                last_style = id.map(|id| self.style_set.get(id)).unwrap_or_default();
            }
            last_style
        }));
    }

    /// Read the style id of the current cursor template.
    #[inline]
    pub fn template_style_id(&self) -> StyleId {
        self.cursor.template.style_id()
    }

    /// Set the cursor template's style id directly.
    #[inline]
    pub fn set_template_style_id(&mut self, id: StyleId) {
        self.cursor.template.set_style_id(id);
        self.cursor.pending_style = self.style_set.get(id);
        self.cursor.style_dirty = false;
    }

    /// Mutate the cursor's SGR state. Deliberately does NOT touch the
    /// style table: a sequence like `CSI 1;38;2;r;g;b m` mutates the
    /// pending style twice and interns nothing; the id is refreshed once,
    /// lazily, by [`Self::sync_template_style`] when a cell is written.
    #[inline]
    pub fn update_template_style(&mut self, f: impl FnOnce(&mut Style)) {
        f(&mut self.cursor.pending_style);
        self.cursor.style_dirty = true;
    }

    /// Set the template style by passing a fully-formed `Style`.
    #[inline]
    pub fn set_template_style(&mut self, style: Style) {
        self.cursor.pending_style = style;
        self.cursor.style_dirty = true;
    }

    /// The cursor's current SGR state, without touching the intern table.
    #[inline]
    pub fn template_style(&self) -> Style {
        self.cursor.pending_style
    }

    /// Absorb pending SGR changes into the template's interned style id.
    /// Must run before `cursor.template` is used as a cell (prints, fills,
    /// scroll resets); a no-op when nothing changed.
    #[inline]
    pub fn sync_template_style(&mut self) {
        if self.cursor.style_dirty {
            let id = self.intern_style(self.cursor.pending_style);
            self.cursor.template.set_style_id(id);
            self.cursor.style_dirty = false;
        }
    }

    /// Intern a style, transparently running the mark-and-sweep when the
    /// id space is close to exhausted. Same contract as `alloc_extras`:
    /// callers never orchestrate reclamation.
    #[inline]
    fn intern_style(&mut self, style: Style) -> StyleId {
        if self.style_set.should_sweep() {
            self.reclaim_styles();
        }
        if style == Style::default() {
            return DEFAULT_STYLE_ID;
        }
        self.style_set.intern(style)
    }

    /// Free style ids no longer referenced by any cell.
    ///
    /// Cells are overwritten and rows drop off the scrollback ring without
    /// freeing their style id, so a session that keeps generating novel
    /// truecolor pairs (gradients, animations) eventually exhausts the
    /// u16 id space. Mark every id referenced by a live row (visible +
    /// history) or a cursor template, then free the rest for reuse.
    pub fn reclaim_styles(&mut self) {
        // Id 0 (the default style) is never swept, so it needs no
        // marking; filtering it also makes the skip contract exact: an
        // unstyled row yields no ids at all.
        let live = self.collect_live_ids(
            |sq| {
                sq.style_id_checked()
                    .filter(|&id| id != crate::crosswords::style::DEFAULT_STYLE_ID)
            },
            |header| !header.has_styles(),
            |b| &b.styles,
        );
        // Scale the post-sweep re-arm floor with the walk cost, so a big
        // ring cannot be re-walked more than once per ~256 cells of it.
        // Clamped well under the id space: a floor larger than the ids a
        // sweep can recover would strand novel styles on the default
        // fallback for the whole window. Counts styled rows only, since
        // the walk skips the rest.
        let walked_cells = self
            .raw
            .headers()
            .filter(|header| header.has_styles())
            .count()
            * self.raw.columns();
        let min_novel = (walked_cells / 256).min(u16::MAX as usize / 4);
        self.style_set.sweep_unmarked(&live, min_novel);
    }

    /// Build a "blank cell with this bg color" using the default style for
    /// every other field. Used by `erase_chars`/`delete_chars`/`insert_blank`
    /// which need to overwrite cells with a colored background but reset
    /// every other attribute.
    ///
    /// When the bg color can be encoded inline (palette index or RGB), this
    /// returns a bg-only cell that bypasses the style table entirely. The
    /// renderer's hot path detects bg-only cells and skips the lookup,
    /// which makes large filled regions (selection highlight, blank lines
    /// after `clear`, color block fills) essentially free to render.
    #[inline]
    pub fn blank_with_bg(&mut self, bg: crate::config::colors::AnsiColor) -> Square {
        use crate::config::colors::{AnsiColor, NamedColor};

        let mut cell = Square::default();
        match bg {
            // Default background → fully default cell, no encoding needed.
            AnsiColor::Named(NamedColor::Background) => return cell,

            // Palette index → bg-only cell, inline encoding.
            AnsiColor::Indexed(idx) => {
                cell.set_bg_palette(idx);
                return cell;
            }

            // RGB spec → bg-only cell, inline encoding.
            AnsiColor::Spec(rgb) => {
                cell.set_bg_rgb(rgb.r, rgb.g, rgb.b);
                return cell;
            }

            // Named palette colors 0..15 → encode as palette index.
            AnsiColor::Named(named) => {
                let n = named as u16;
                if n < 16 {
                    cell.set_bg_palette(n as u8);
                    return cell;
                }
                // Special named colors (Foreground, Cursor, Dim*, Light*)
                // fall through to the style table because their meaning
                // depends on the active palette and would require lookup
                // anyway.
            }
        }

        // Fallback: intern a regular style. Should be rare in practice.
        let style = Style {
            bg,
            ..Style::default()
        };
        let id = self.intern_style(style);
        Square::default().with_style_id(id)
    }
}

impl<T: PartialEq> PartialEq for Grid<T> {
    fn eq(&self, other: &Self) -> bool {
        // Compare struct fields and check result of grid comparison.
        self.raw.eq(&other.raw)
            && self.columns.eq(&other.columns)
            && self.lines.eq(&other.lines)
            && self.display_offset.eq(&other.display_offset)
    }
}

impl<T> Grid<T> {
    /// The row to read (see [`Storage::row`]).
    #[inline]
    pub fn row(&self, line: Line) -> RowRef<'_, T> {
        self.raw.row(line)
    }

    /// The row's header, its cells left alone (see [`Storage::header`]).
    #[inline]
    pub fn header(&self, line: Line) -> RowHeader {
        self.raw.header(line)
    }

    /// The row's header to change (see [`Storage::header_mut`]).
    #[inline]
    pub fn header_mut(&mut self, line: Line) -> &mut RowHeader {
        self.raw.header_mut(line)
    }
}

impl<T: Clone> Grid<T> {
    /// The row to write (see [`Storage::row_mut`]).
    #[inline]
    pub fn row_mut(&mut self, line: Line) -> RowMut<'_, T> {
        self.raw.row_mut(line)
    }

    /// The cell to write (see [`Storage::cell_mut`]).
    #[inline]
    pub fn cell_mut(&mut self, line: Line, column: Column) -> &mut T {
        self.raw.cell_mut(line, column)
    }
}

impl<T: Clone + Default> Grid<T> {
    /// The row to overwrite whole (see [`Storage::row_mut_discard`]).
    #[inline]
    pub fn row_mut_discard(&mut self, line: Line) -> RowMut<'_, T> {
        self.raw.row_mut_discard(line)
    }
}

impl<T> Index<Line> for Grid<T> {
    type Output = RowCells<T>;

    #[inline]
    fn index(&self, index: Line) -> &RowCells<T> {
        &self.raw[index]
    }
}

impl<T: Clone> IndexMut<Line> for Grid<T> {
    #[inline]
    fn index_mut(&mut self, index: Line) -> &mut RowCells<T> {
        &mut self.raw[index]
    }
}

impl<T> Index<Pos> for Grid<T> {
    type Output = T;

    #[inline]
    fn index(&self, pos: Pos) -> &T {
        &self.raw[pos.row][pos.col]
    }
}

impl<T: Clone> IndexMut<Pos> for Grid<T> {
    #[inline]
    fn index_mut(&mut self, pos: Pos) -> &mut T {
        self.raw.cell_mut(pos.row, pos.col)
    }
}

pub trait Dimensions {
    /// Total number of lines in the buffer, this includes scrollback and visible lines.
    fn total_lines(&self) -> usize;

    /// Height of the viewport in lines.
    fn screen_lines(&self) -> usize;

    /// Width of the terminal in columns.
    fn columns(&self) -> usize;

    /// Index for the last column.
    #[inline]
    fn last_column(&self) -> Column {
        Column(self.columns() - 1)
    }

    /// Line farthest up in the grid history.
    #[inline]
    fn topmost_line(&self) -> Line {
        Line(-(self.history_size() as i32))
    }

    /// Line farthest down in the grid history.
    #[inline]
    fn bottommost_line(&self) -> Line {
        Line(self.screen_lines() as i32 - 1)
    }

    /// Number of invisible lines part of the scrollback history.
    #[inline]
    fn history_size(&self) -> usize {
        self.total_lines().saturating_sub(self.screen_lines())
    }

    /// square height in pixels.
    #[inline]
    fn square_height(&self) -> f32 {
        0.0
    }

    /// square width in pixels.
    #[inline]
    fn square_width(&self) -> f32 {
        0.0
    }
}

impl<G> Dimensions for Grid<G> {
    #[inline]
    fn total_lines(&self) -> usize {
        self.raw.len()
    }

    #[inline]
    fn screen_lines(&self) -> usize {
        self.lines
    }

    #[inline]
    fn columns(&self) -> usize {
        self.columns
    }

    #[inline]
    fn square_width(&self) -> f32 {
        0.
    }
    #[inline]
    fn square_height(&self) -> f32 {
        0.
    }
}

#[cfg(test)]
impl Dimensions for (usize, usize) {
    fn total_lines(&self) -> usize {
        self.0
    }
    fn screen_lines(&self) -> usize {
        self.0
    }
    fn columns(&self) -> usize {
        self.1
    }
    fn square_width(&self) -> f32 {
        0.
    }
    fn square_height(&self) -> f32 {
        0.
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Indexed<T> {
    pub pos: Pos,
    pub square: T,
}

impl<T> Deref for Indexed<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.square
    }
}

pub struct GridIterator<'a, T> {
    /// Immutable grid reference.
    grid: &'a Grid<T>,

    /// Current position of the iterator within the grid.
    current: Pos,

    /// Last cell included in the iterator.
    end: Pos,
}

impl<'a, T> GridIterator<'a, T> {
    /// Current iterator position.
    #[allow(unused)]
    pub fn pos(&self) -> Pos {
        self.current
    }

    /// Cell at the current iterator position.
    #[allow(unused)]
    pub fn square(&self) -> &'a T {
        &self.grid[self.current]
    }
}

impl<'a, T> Iterator for GridIterator<'a, T> {
    type Item = Indexed<&'a T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        // Stop once we've reached the end of the grid.
        if self.current >= self.end {
            return None;
        }

        // One compare and one row lookup per cell: this walk is the
        // regex search's inner loop. A row ends at the grid's last
        // column; rows are never shorter than the width today, and a
        // position past a row's end ends the walk like any stale one.
        // The row above the grid, where `display_iter` starts, enters
        // it at its first cell.
        if self.current.col == self.grid.last_column() {
            self.current.col = Column(0);
            self.current.row += 1;
        } else {
            self.current.col += Column(1);
        }

        self.cell_at(self.current)
    }
}

impl<'a, T> GridIterator<'a, T> {
    /// The cell at `pos`, or `None` when `pos` is past the live grid.
    /// Positions can be stale relative to the grid (#1713: a resize
    /// between capture and use), and the column guard also covers a
    /// row that is somehow shorter than the width, which no resize
    /// path leaves behind today. Ending the iteration beats panicking.
    #[inline]
    fn cell_at(&self, pos: Pos) -> Option<Indexed<&'a T>> {
        let screen_lines = self.grid.screen_lines() as i32;
        if pos.row.0 >= screen_lines || pos.row < self.grid.topmost_line() {
            return None;
        }
        let row = self.grid.row(pos.row);
        if pos.col.0 >= row.len() {
            return None;
        }
        Some(Indexed {
            square: &row.cells()[pos.col.0],
            pos,
        })
    }
}

/// Bidirectional iterator.
pub trait BidirectionalIterator: Iterator {
    fn prev(&mut self) -> Option<Self::Item>;
}

impl<T> BidirectionalIterator for GridIterator<'_, T> {
    #[inline]
    fn prev(&mut self) -> Option<Self::Item> {
        let topmost_line = self.grid.topmost_line();
        let last_column = self.grid.last_column();

        // Stop once we've reached the end of the grid.
        if self.current == Pos::new(topmost_line, Column(0)) {
            return None;
        }

        match self.current {
            Pos { col: Column(0), .. } => {
                self.current.row -= 1;
                // A shorter previous row is entered at its real end,
                // so a backwards walk does not stop at a row boundary.
                self.current.col = last_column;
                if self.current.row >= topmost_line
                    && self.current.row.0 < self.grid.screen_lines() as i32
                {
                    let len = self.grid[self.current.row].len();
                    self.current.col = min(last_column, Column(len.saturating_sub(1)));
                }
            }
            _ => self.current.col -= Column(1),
        }

        self.cell_at(self.current)
    }
}
