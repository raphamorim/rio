// grid/row.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/row.rs
// which is licensed under Apache 2.0 license.

use crate::crosswords::grid::cells::{Cells, SlabCursor};
use crate::crosswords::grid::compress::Block;
use crate::crosswords::grid::marks::Marks;
use crate::crosswords::grid::view::{column_index, RowMut, RowRef};
use crate::crosswords::grid::GridSquare;
use crate::crosswords::Column;
use core::cmp::min;
use std::ops::{Index, IndexMut, Range, RangeFrom, RangeFull, RangeTo, RangeToInclusive};
use std::sync::Arc;
use std::{ptr, slice};

/// Row-level semantic prompt mark from OSC 133 shell integration.
/// An index for prompt navigation, following the same model other
/// terminals use: a run of `Prompt`/`PromptContinuation` rows is one
/// prompt; everything else is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SemanticPrompt {
    #[default]
    None,
    Prompt,
    PromptContinuation,
}

bitflags::bitflags! {
    /// Rarely set per-row marks, packed into one byte (`Row` is guarded at
    /// 64 bytes in `grid/mod.rs`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RowFlags: u8 {
        /// Some cell holds a kitty Unicode placeholder (U+10EEEE); the
        /// renderer skips the placeholder scan on rows without it.
        const KITTY_VIRTUAL_PLACEHOLDER = 1 << 0;
        /// The command of this row's prompt started (OSC 133 `C`).
        const COMMAND_START = 1 << 1;
    }
}

/// A row's metadata in one `u64` (Ghostty's `Row` is the same shape: a
/// cells location and flag bits): what the grid keeps for a row beside its
/// cells. Bits 0..16 `occ`, 16.. the flags below, 32..64 the cells'
/// location (not used yet).
///
/// `has_extras`, `has_styles` and `fill_tail` are hints that never have
/// false negatives: sweeps and fast paths rely on them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowHdr(u64);

impl RowHdr {
    /// A blank row: nothing written, dirty so its first snapshot happens.
    pub(crate) const NEW: RowHdr = RowHdr(Self::DIRTY);

    const OCC: u64 = 0xffff;
    const DIRTY: u64 = 1 << 16;
    const HAS_EXTRAS: u64 = 1 << 17;
    const HAS_STYLES: u64 = 1 << 18;
    const FILL_TAIL: u64 = 1 << 19;
    const KITTY: u64 = 1 << 20;
    const COMMAND_START: u64 = 1 << 21;
    const PROMPT_SHIFT: u32 = 22;
    const PROMPT: u64 = 0b11 << Self::PROMPT_SHIFT;

    #[inline]
    fn get(self, bit: u64) -> bool {
        self.0 & bit != 0
    }

    #[inline]
    fn set(&mut self, bit: u64, on: bool) {
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    #[inline]
    pub fn semantic_prompt(self) -> SemanticPrompt {
        self.prompt()
    }

    #[inline]
    pub fn set_semantic_prompt(&mut self, prompt: SemanticPrompt) {
        self.set_prompt(prompt);
    }

    #[inline]
    pub fn kitty_virtual_placeholder(self) -> bool {
        self.get(Self::KITTY)
    }

    #[inline]
    pub fn command_start(self) -> bool {
        self.get(Self::COMMAND_START)
    }

    #[inline]
    pub fn insert_flags(&mut self, flags: RowFlags) {
        self.set_flags(self.flags() | flags);
    }

    #[inline]
    pub fn remove_flags(&mut self, flags: RowFlags) {
        self.set_flags(self.flags() - flags);
    }

    #[inline]
    pub fn prompt(self) -> SemanticPrompt {
        match (self.0 & Self::PROMPT) >> Self::PROMPT_SHIFT {
            1 => SemanticPrompt::Prompt,
            2 => SemanticPrompt::PromptContinuation,
            _ => SemanticPrompt::None,
        }
    }

    #[inline]
    pub fn set_prompt(&mut self, prompt: SemanticPrompt) {
        let bits = match prompt {
            SemanticPrompt::None => 0,
            SemanticPrompt::Prompt => 1,
            SemanticPrompt::PromptContinuation => 2,
        };
        self.0 = (self.0 & !Self::PROMPT) | bits << Self::PROMPT_SHIFT;
    }

    /// The rarely set marks ([`RowFlags`]).
    #[inline]
    pub fn flags(self) -> RowFlags {
        let mut flags = RowFlags::empty();
        flags.set(RowFlags::KITTY_VIRTUAL_PLACEHOLDER, self.get(Self::KITTY));
        flags.set(RowFlags::COMMAND_START, self.get(Self::COMMAND_START));
        flags
    }

    #[inline]
    pub fn set_flags(&mut self, flags: RowFlags) {
        self.set(
            Self::KITTY,
            flags.contains(RowFlags::KITTY_VIRTUAL_PLACEHOLDER),
        );
        self.set(Self::COMMAND_START, flags.contains(RowFlags::COMMAND_START));
    }

    #[inline]
    pub fn occ(self) -> usize {
        (self.0 & Self::OCC) as usize
    }

    #[inline]
    pub fn set_occ(&mut self, occ: usize) {
        debug_assert!(occ <= u16::MAX as usize);
        self.0 = (self.0 & !Self::OCC) | occ as u64;
    }
}

/// A row in the grid.
#[derive(Clone, Debug)]
pub struct Row<T> {
    /// The cells: a `Vec` of their own, or a slot of a slab the storage's
    /// rows share ([`Cells`]).
    pub inner: Cells<T>,

    /// What else the row keeps: `occ`, the dirty bit, the hints and the
    /// prompt mark ([`RowHdr`]; see the accessors below).
    ///
    /// `occ` is an upper bound on the cells that may differ from the row's
    /// tail: cells at and after it hold one `GridSquare::is_fill` value
    /// followed only by default cells. Writes raise it; erases that leave
    /// such a tail may lower it.
    ///
    /// `has_extras` is a conservative "some cell in this row may carry an
    /// extras id" hint, load-bearing for correctness, not just a fast path:
    /// the extras mark-and-sweep skips rows where it is `false`, so a write
    /// path that stamps an extras id without setting it lets the sweep free
    /// a live slot. `has_styles` is the same for non-default style ids and
    /// the style sweep. `fill_tail`: the last cell may be a non-default
    /// fill, so `grow` reads cell memory only for rows that can need
    /// extending. The prompt mark (OSC 133) travels with the row into
    /// scrollback and is cleared when the row is recycled.
    ///
    /// `dirty` is set on every write through `IndexMut` / `last_mut` /
    /// `iter_mut` / `reset` / `append*` / `front_split_off`, read and
    /// cleared by the renderer's snapshot path so it copies only the rows
    /// that changed. A new row starts dirty, so its first snapshot happens.
    pub(crate) hdr: RowHdr,

    /// Which of `packed`'s rows this one is.
    pub(crate) packed_at: u16,

    /// A compressed history row (`grid::compress`): its cells are in this
    /// block, `inner` is empty, and the header stays as it was. Read
    /// through [`Row::resolved`] (the storage's `Index` does).
    pub(crate) packed: Option<Arc<Block<T>>>,
    marks: Marks,
}

impl<T> Default for Row<T> {
    fn default() -> Self {
        Self::with_cells(Cells::new())
    }
}

impl<T: PartialEq> PartialEq for Row<T> {
    fn eq(&self, other: &Self) -> bool {
        self.resolved().inner == other.resolved().inner
    }
}

impl<T: Clone + Default> Row<T> {
    /// Create a new terminal row.
    ///
    /// Ideally the `template` should be `Copy` in all performance sensitive scenarios.
    pub fn new(columns: usize) -> Row<T> {
        debug_assert!(columns >= 1);

        let mut inner: Vec<T> = Vec::with_capacity(columns);

        // This is a slightly optimized version of `std::vec::Vec::resize`.
        unsafe {
            let mut ptr = inner.as_mut_ptr();

            for _ in 1..columns {
                ptr::write(ptr, T::default());
                ptr = ptr.offset(1);
            }
            ptr::write(ptr, T::default());

            inner.set_len(columns);
        }

        Row::with_cells(Cells::from(inner))
    }

    /// Copy `src` into `self` in place, reusing the existing `inner` Vec
    /// allocation. Equivalent to `*self = src.clone()` but skips the
    /// per-call `Vec` allocation when `self.inner.capacity() >=
    /// src.inner.len()` (the common case for renderer frame buffers).
    /// Does not touch `self.dirty` — the snapshot path manages that
    /// flag on the source row, not on the destination buffer.
    #[inline]
    pub fn copy_from(&mut self, src: &Self) {
        self.copy_from_ref(src.as_ref());
    }

    /// [`Self::copy_from`] a row of the grid.
    #[inline]
    pub fn copy_from_ref(&mut self, src: RowRef<'_, T>) {
        self.packed = None;
        self.inner.clone_from_slice_of(src.cells);
        self.hdr.set_occ(src.hdr.occ());
        self.hdr.set_flags(src.hdr.flags());
        self.hdr.set_has_extras(src.hdr.has_extras());
        self.hdr.set_has_styles(src.hdr.has_styles());
        self.hdr.set_prompt(src.hdr.prompt());
        self.hdr.set_fill_tail(src.hdr.fill_tail());
        self.marks.copy_from(src.marks);
    }

    /// A row of its own with a copy of `src`'s cells, header and marks.
    pub fn from_ref(src: RowRef<'_, T>) -> Row<T> {
        let mut row = Row::default();
        row.copy_from_ref(src);
        row.hdr.set_dirty(src.hdr.dirty());
        row
    }

    /// Reset a recycled row back to a blank `columns`-wide row, reusing the
    /// existing `inner` allocation. Used by the storage recycle pool so a row
    /// freed on shrink can be handed back out on a later grow without
    /// reallocating its cell buffer. Produces the same state as
    /// [`Row::new`].
    #[inline]
    pub fn recycle(&mut self, columns: usize) {
        debug_assert!(columns >= 1);
        self.recycle_blank();
        self.inner.resize_with(columns, T::default);
    }

    /// `recycle` without cells: a blank row for the storage's headroom, its
    /// buffer (if it kept one) left to the cells it gets when it's used.
    pub(crate) fn recycle_blank(&mut self) {
        self.packed = None;
        self.inner.clear();
        self.set_occ(0);
        self.set_flags(RowFlags::empty());
        self.set_has_extras(false);
        self.set_has_styles(false);
        self.set_semantic_prompt(SemanticPrompt::None);
        self.set_fill_tail(false);
        self.set_dirty(true);
        self.marks.clear();
    }

    /// Truncate the row to `columns` in place, dropping trailing cells without
    /// the `split_off` allocation `shrink` does. The caller guarantees no
    /// occupied content lies beyond `columns` (so only blank tail cells are
    /// removed); used by the no-reflow column shrink fast path.
    #[inline]
    pub fn truncate_columns(&mut self, columns: usize) {
        if self.inner.len() > columns {
            self.inner.truncate(columns);
            self.marks.truncate(columns);
            self.or_fill_tail(self.occ() >= columns);
            self.set_occ(min(self.occ(), columns));
            self.set_dirty(true);
        }
    }

    /// Increase the number of columns in the row, repeating a trailing fill cell.
    #[inline]
    pub fn grow(&mut self, columns: usize)
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        let old = self.inner.len();
        if old >= columns {
            return;
        }

        self.inner.resize_with(columns, T::default);
        if self.fill_tail() && old > 0 && ends_with_fill(&self.inner[..old]) {
            let fill = self.inner[old - 1].clone();
            self.inner[old..].fill(fill);
        }
    }

    pub fn shrink(&mut self, columns: usize) -> Option<Vec<T>>
    where
        T: GridSquare,
    {
        self.shrink_with_marks(columns).map(|(cells, _)| cells)
    }

    /// [`Self::shrink`], also returning the marks of the split-off cells
    /// rebased to their new columns.
    pub fn shrink_with_marks(&mut self, columns: usize) -> Option<(Vec<T>, Marks)>
    where
        T: GridSquare,
    {
        if self.inner.len() <= columns {
            return None;
        }

        // Split off cells for a new row.
        let mut new_row = self.inner.split_off(columns);
        let index = new_row
            .iter()
            .rposition(|c| !c.is_empty() && !c.is_fill())
            .map_or(0, |i| i + 1);
        new_row.truncate(index);
        let mut marks = self.marks.split_off(columns);
        marks.truncate(index);

        self.or_fill_tail(self.occ() >= columns);
        self.set_occ(min(self.occ(), columns));
        self.set_dirty(true);

        if new_row.is_empty() {
            None
        } else {
            Some((new_row, marks))
        }
    }

    /// Reset all cells in the row to the `template` cell.
    #[inline]
    pub fn reset(&mut self, template: &T)
    where
        T: GridSquare + PartialEq,
    {
        self.as_mut().reset(template);
    }
}

use super::view::ends_with_fill;

macro_rules! hdr_bit {
    ($($(#[$doc:meta])* $get:ident, $set:ident, $or:ident, $bit:ident;)*) => {
        impl RowHdr {
            $(
                $(#[$doc])*
                #[inline]
                pub fn $get(self) -> bool {
                    self.get(RowHdr::$bit)
                }

                #[inline]
                pub fn $set(&mut self, on: bool) {
                    self.set(RowHdr::$bit, on);
                }

                /// `|=`: sets it if `on`, never clears it.
                #[inline]
                pub fn $or(&mut self, on: bool) {
                    if on {
                        self.set(RowHdr::$bit, true);
                    }
                }
            )*
        }

        impl<T> Row<T> {
            $(
                #[inline]
                pub fn $get(&self) -> bool {
                    self.hdr.$get()
                }

                #[inline]
                pub fn $set(&mut self, on: bool) {
                    self.hdr.$set(on);
                }

                /// `|=`: sets it if `on`, never clears it.
                #[inline]
                pub fn $or(&mut self, on: bool) {
                    self.hdr.$or(on);
                }
            )*
        }
    };
}

hdr_bit! {
    /// Written since the renderer's snapshot last cleared it.
    dirty, set_dirty, or_dirty, DIRTY;
    /// Some cell may carry an extras id (a hint without false negatives).
    has_extras, set_has_extras, or_has_extras, HAS_EXTRAS;
    /// Some cell may carry a non-default style id (a hint without false
    /// negatives).
    has_styles, set_has_styles, or_has_styles, HAS_STYLES;
    /// The last cell may be a non-default fill.
    fill_tail, set_fill_tail, or_fill_tail, FILL_TAIL;
}

#[allow(clippy::len_without_is_empty)]
impl<T> Row<T> {
    /// A blank row on `cells` (all default).
    #[inline]
    pub(crate) fn with_cells(inner: Cells<T>) -> Row<T> {
        Row {
            inner,
            hdr: RowHdr::NEW,
            packed_at: 0,
            packed: None,
            marks: Marks::default(),
        }
    }

    /// A view of the row for reading.
    #[inline]
    pub fn as_ref(&self) -> RowRef<'_, T> {
        let row = self.resolved();
        RowRef {
            hdr: self.hdr,
            cells: &row.inner,
            marks: &row.marks,
        }
    }

    /// A view of the row for writing (a compressed row is unpacked first
    /// by whoever hands out the `&mut Row`).
    #[inline]
    pub fn as_mut(&mut self) -> RowMut<'_, T> {
        debug_assert!(self.packed.is_none());
        RowMut {
            hdr: &mut self.hdr,
            cells: &mut self.inner,
            marks: &mut self.marks,
        }
    }

    /// The OSC 133 prompt mark of the row.
    #[inline]
    pub fn semantic_prompt(&self) -> SemanticPrompt {
        self.hdr.prompt()
    }

    #[inline]
    pub fn set_semantic_prompt(&mut self, prompt: SemanticPrompt) {
        self.hdr.set_prompt(prompt);
    }

    /// The marks (combining characters) attached to cells of this row.
    #[inline]
    pub fn marks(&self) -> &Marks {
        &self.marks
    }

    #[inline]
    pub fn marks_mut(&mut self) -> &mut Marks {
        &mut self.marks
    }

    #[inline]
    pub fn set_marks(&mut self, marks: Marks) {
        self.marks = marks;
    }

    /// The rarely set marks of the row.
    #[inline]
    pub fn flags(&self) -> RowFlags {
        self.hdr.flags()
    }

    #[inline]
    pub fn set_flags(&mut self, flags: RowFlags) {
        self.hdr.set_flags(flags);
    }

    #[inline]
    pub fn remove_flags(&mut self, flags: RowFlags) {
        self.hdr.set_flags(self.hdr.flags() - flags);
    }

    #[inline]
    pub fn insert_flags(&mut self, flags: RowFlags) {
        self.hdr.set_flags(self.hdr.flags() | flags);
    }

    /// How many cells the row has, a compressed one without decoding it.
    #[inline]
    pub(crate) fn cell_count(&self) -> usize {
        match &self.packed {
            Some(block) => block.data_len(self.packed_at as usize),
            None => self.inner.len(),
        }
    }

    /// The row as it reads: a compressed one's cells come from its block
    /// (decoding it the first time). Every `&Row` the storage's `Index`
    /// hands out is already resolved; this is for rows reached otherwise.
    #[inline(always)]
    pub fn resolved(&self) -> &Row<T> {
        if self.packed.is_none() {
            self
        } else {
            self.resolved_packed()
        }
    }

    #[cold]
    #[inline(never)]
    fn resolved_packed(&self) -> &Row<T> {
        match &self.packed {
            None => self,
            Some(block) => &block.rows()[self.packed_at as usize],
        }
    }

    /// Whether the row is compressed (see [`Row::resolved`]).
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.packed.is_some()
    }

    /// Make a compressed row a plain one again, with its cells. A test on
    /// every write: the work is out of line.
    #[inline(always)]
    pub(crate) fn unpack(&mut self)
    where
        T: Clone,
    {
        if self.packed.is_some() {
            self.unpack_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn unpack_slow(&mut self)
    where
        T: Clone,
    {
        if let Some(block) = self.packed.take() {
            let row = &block.rows()[self.packed_at as usize];
            self.inner.clone_from(&row.inner);
            self.set_dirty(true);
        }
    }

    /// `unpack`, the cells put in a slot of `slabs`.
    pub(crate) fn unpack_into(&mut self, slabs: &mut SlabCursor<T>)
    where
        T: Clone + Default,
    {
        if let Some(block) = self.packed.take() {
            let row = &block.rows()[self.packed_at as usize];
            // Written once: the slot isn't filled with defaults first.
            self.inner = slabs.cells_with(row.inner.len(), |i| row.inner[i].clone());
            self.set_dirty(true);
        }
    }

    /// Make a compressed row a plain one without decoding it, for a caller
    /// about to overwrite all of it: its cells (default) come from
    /// `slabs`.
    #[cold]
    #[inline(never)]
    pub(crate) fn discard_packed_into(&mut self, slabs: &mut SlabCursor<T>)
    where
        T: Default,
    {
        if let Some(block) = self.packed.take() {
            self.inner = slabs.cells(block.data_len(self.packed_at as usize));
            self.set_dirty(true);
        }
    }

    #[inline]
    pub fn kitty_virtual_placeholder(&self) -> bool {
        self.hdr
            .flags()
            .contains(RowFlags::KITTY_VIRTUAL_PLACEHOLDER)
    }

    #[inline]
    pub fn command_start(&self) -> bool {
        self.hdr.flags().contains(RowFlags::COMMAND_START)
    }

    #[inline]
    pub(crate) fn occ(&self) -> usize {
        self.hdr.occ()
    }

    #[inline]
    pub(crate) fn set_occ(&mut self, occ: usize) {
        self.hdr.set_occ(occ);
    }

    #[inline]
    pub fn from_vec(vec: Vec<T>, occ: usize) -> Row<T>
    where
        T: GridSquare + Default + PartialEq,
    {
        let has_styles = vec.iter().any(GridSquare::carries_style);
        let fill_tail = ends_with_fill(&vec);
        let mut hdr = RowHdr::NEW;
        hdr.set_occ(occ);
        hdr.set(RowHdr::HAS_EXTRAS, true);
        hdr.set(RowHdr::HAS_STYLES, has_styles);
        hdr.set(RowHdr::FILL_TAIL, fill_tail);
        Row {
            inner: Cells::from(vec),
            hdr,
            packed_at: 0,
            packed: None,
            marks: Marks::default(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    pub fn last(&self) -> Option<&T> {
        self.inner.last()
    }

    #[inline]
    pub fn last_mut(&mut self) -> Option<&mut T> {
        self.hdr.set_occ(self.inner.len());
        self.hdr.set_fill_tail(true);
        self.hdr.set_dirty(true);
        self.inner.last_mut()
    }

    #[inline]
    pub fn append(&mut self, vec: &mut Vec<T>)
    where
        T: GridSquare + Default + PartialEq,
    {
        if !vec.is_empty() {
            self.set_fill_tail(ends_with_fill(vec));
        }
        self.set_occ(self.occ() + vec.len());
        self.set_dirty(true);
        self.set_has_extras(true);
        // Exact recompute over the moved span, so splices don't leave
        // rows permanently pinned into the style sweep's walk.
        self.or_has_styles(vec.iter().any(GridSquare::carries_style));
        self.inner.append(vec);
    }

    /// Move the first `count` cells of `src` onto the end of `self`, in place:
    /// a memcpy of the span followed by a memmove that drops it from `src`, with
    /// no temporary allocation. Replaces `front_split_off` + `append` in the
    /// grow reflow, where allocating a `Vec` per wrapped row dominated.
    #[inline]
    pub fn append_front_of(&mut self, src: &mut Row<T>, count: usize)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        self.inner.extend_from_slice(&src.inner[..count]);
        if count > 0 {
            self.set_fill_tail(ends_with_fill(&self.inner));
        }
        self.set_occ(self.occ() + count);
        self.set_dirty(true);
        self.set_has_extras(true);
        self.or_has_styles(src.inner[..count].iter().any(GridSquare::carries_style));
        let offset = self.inner.len() - count;
        self.marks
            .append_shifted(src.marks.take_front(count), offset);

        src.inner.remove_front(count);
        src.set_occ(src.occ().saturating_sub(count));
        src.set_dirty(true);
    }

    #[inline]
    pub fn append_front(&mut self, mut vec: Vec<T>, marks: Marks)
    where
        T: GridSquare,
    {
        self.marks.prepend(marks, vec.len());
        self.set_occ(self.occ() + vec.len());
        self.set_dirty(true);
        self.set_has_extras(true);
        self.or_has_styles(vec.iter().any(GridSquare::carries_style));

        let mut inner = std::mem::take(&mut self.inner).into_vec();
        vec.append(&mut inner);
        self.inner = Cells::from(vec);
    }

    /// Write `blank` to `start..end`, lowering `occ` when the tail is fill.
    #[inline]
    pub fn fill_cells(&mut self, start: usize, end: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        self.as_mut().fill_cells(start, end, blank);
    }

    /// Delete `count` cells at `start`, filling the right edge with `blank`.
    #[inline]
    pub fn delete_cells(&mut self, start: usize, count: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        self.as_mut().delete_cells(start, count, blank);
    }

    /// Insert `count` copies of `blank` at `start`, dropping cells past the end.
    #[inline]
    pub fn insert_cells(&mut self, start: usize, count: usize, blank: T)
    where
        T: Copy + PartialEq,
    {
        self.as_mut().insert_cells(start, count, blank);
    }

    #[inline]
    pub fn front_split_off(&mut self, at: usize) -> Vec<T> {
        self.set_occ(self.occ().saturating_sub(at));
        self.set_dirty(true);

        let split = self.inner.split_front(at);
        self.marks.take_front(at);
        split
    }

    #[inline]
    pub fn is_clear(&self) -> bool
    where
        T: GridSquare,
    {
        // (A compressed row reads from its block, not its empty `inner`.)
        self.resolved().inner.iter().all(GridSquare::is_empty)
    }
}

impl<'a, T> IntoIterator for &'a Row<T> {
    type IntoIter = slice::Iter<'a, T>;
    type Item = &'a T;

    #[inline]
    fn into_iter(self) -> slice::Iter<'a, T> {
        self.inner.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Row<T> {
    type IntoIter = slice::IterMut<'a, T>;
    type Item = &'a mut T;

    #[inline]
    fn into_iter(self) -> slice::IterMut<'a, T> {
        self.as_mut().into_iter()
    }
}

column_index!(Row<T>, [T], self, self.inner, self.inner, |s, end| s
    .as_mut()
    .touch(end));
