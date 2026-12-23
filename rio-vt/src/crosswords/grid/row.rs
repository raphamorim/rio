// grid/row.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/row.rs
// which is licensed under Apache 2.0 license.

use crate::crosswords::grid::cells::{Cells, SlabCursor};
use crate::crosswords::grid::compress::Block;
use crate::crosswords::grid::marks::Marks;
use crate::crosswords::grid::GridSquare;
use crate::crosswords::Column;
use core::cmp::min;
use std::cmp::max;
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

/// A row in the grid.
#[derive(Clone, Debug)]
pub struct Row<T> {
    /// The cells: a `Vec` of their own, or a slot of a slab the storage's
    /// rows share ([`Cells`]).
    pub inner: Cells<T>,

    /// Maximum number of occupied entries.
    ///
    /// Upper bound on the cells that may differ from the row's tail. Cells at
    /// and after `occ` hold one `GridSquare::is_fill` value followed only by
    /// default cells. Writes raise it; erases that leave such a tail may
    /// lower it.
    pub(crate) occ: u16,

    /// Conservative "some cell in this row may carry an extras id"
    /// hint. Load-bearing for correctness, not just a fast path: the
    /// extras mark-and-sweep skips rows where this is `false`, so a
    /// write path that stamps an extras id without setting it lets the
    /// sweep free a live slot.
    pub has_extras: bool,

    /// Conservative "some cell in this row may carry a non-default
    /// style id" hint, maintained the same way as `has_extras` and
    /// load-bearing for the style mark-and-sweep's row skip.
    pub has_styles: bool,

    /// OSC 133 semantic prompt mark. Travels with the row into
    /// scrollback; cleared when the row is recycled.
    pub semantic_prompt: SemanticPrompt,

    /// Conservative "the last cell may be a non-default fill" hint, so
    /// `grow` reads cell memory only for rows that can need extending.
    pub(crate) fill_tail: bool,

    /// Per-row dirty bit set on every write through `IndexMut` /
    /// `last_mut` / `iter_mut` / `reset` / `append*` / `front_split_off`.
    /// Read + cleared by the renderer's snapshot path so it can copy
    /// only the rows that changed since the last snapshot. Defaults
    /// to `true` on `new()` and `default()` so a freshly-constructed
    /// row triggers its first snapshot.
    pub dirty: bool,

    /// Which of `packed`'s rows this one is.
    pub(crate) packed_at: u16,

    /// A compressed history row (`grid::compress`): its cells are in this
    /// block, `inner` is empty, and the flags above stay as they were.
    /// Read through [`Row::resolved`] (the storage's `Index` does).
    pub(crate) packed: Option<Arc<Block<T>>>,
    pub marks: Marks,

    pub flags: RowFlags,
}

impl<T> Default for Row<T> {
    fn default() -> Self {
        Self {
            inner: Cells::new(),
            occ: 0,
            flags: RowFlags::empty(),
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            fill_tail: false,
            dirty: true,
            packed_at: 0,
            packed: None,
            marks: Marks::default(),
        }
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

    /// A blank row on `cells` (all default).
    #[inline]
    pub(crate) fn with_cells(inner: Cells<T>) -> Row<T> {
        Row {
            inner,
            occ: 0,
            flags: RowFlags::empty(),
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            fill_tail: false,
            dirty: true,
            packed_at: 0,
            packed: None,
            marks: Marks::default(),
        }
    }

    /// Copy `src` into `self` in place, reusing the existing `inner` Vec
    /// allocation. Equivalent to `*self = src.clone()` but skips the
    /// per-call `Vec` allocation when `self.inner.capacity() >=
    /// src.inner.len()` (the common case for renderer frame buffers).
    /// Does not touch `self.dirty` — the snapshot path manages that
    /// flag on the source row, not on the destination buffer.
    #[inline]
    pub fn copy_from(&mut self, src: &Self) {
        let src = src.resolved();
        self.packed = None;
        self.inner.clone_from(&src.inner);
        self.occ = src.occ;
        self.flags = src.flags;
        self.has_extras = src.has_extras;
        self.has_styles = src.has_styles;
        self.semantic_prompt = src.semantic_prompt;
        self.fill_tail = src.fill_tail;
        self.marks.copy_from(&src.marks);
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
        self.occ = 0;
        self.flags = RowFlags::empty();
        self.has_extras = false;
        self.has_styles = false;
        self.semantic_prompt = SemanticPrompt::None;
        self.fill_tail = false;
        self.dirty = true;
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
            self.fill_tail |= self.occ() >= columns;
            self.set_occ(min(self.occ(), columns));
            self.dirty = true;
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
        if self.fill_tail && old > 0 && ends_with_fill(&self.inner[..old]) {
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

        self.fill_tail |= self.occ() >= columns;
        self.set_occ(min(self.occ(), columns));
        self.dirty = true;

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
        debug_assert!(!self.inner.is_empty());

        // The tail beyond `occ` holds at most two fill values: the last
        // reset's fill, then defaults appended by `grow`. If both tail
        // ends match what this reset writes, only the prefix needs work.
        let len = self.inner.len();
        let mut occ = self.occ();
        if occ < len {
            let mut probe = self.inner[occ].clone();
            probe.reset(template);
            if probe != self.inner[occ] || probe != self.inner[len - 1] {
                occ = len;
            }
        }
        if occ == len {
            let mut proto = T::default();
            proto.reset(template);
            self.inner.fill(proto);
        } else {
            for item in &mut self.inner[0..occ] {
                item.reset(template);
            }
        }
        self.occ = 0;
        self.flags = RowFlags::empty();
        self.has_extras = false;
        self.has_styles = template.carries_style();
        self.semantic_prompt = SemanticPrompt::None;
        let mut proto = T::default();
        proto.reset(template);
        self.fill_tail = ends_with_fill(std::slice::from_ref(&proto));
        self.dirty = true;
        self.marks.clear();
    }
}

#[inline]
fn ends_with_fill<T: GridSquare + Default + PartialEq>(cells: &[T]) -> bool {
    cells
        .last()
        .is_some_and(|cell| cell.is_fill() && *cell != T::default())
}

#[allow(clippy::len_without_is_empty)]
impl<T> Row<T> {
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
            self.dirty = true;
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
            self.dirty = true;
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
            self.dirty = true;
        }
    }

    #[inline]
    pub fn kitty_virtual_placeholder(&self) -> bool {
        self.flags.contains(RowFlags::KITTY_VIRTUAL_PLACEHOLDER)
    }

    #[inline]
    pub fn command_start(&self) -> bool {
        self.flags.contains(RowFlags::COMMAND_START)
    }

    #[inline]
    pub(crate) fn occ(&self) -> usize {
        self.occ as usize
    }

    #[inline]
    pub(crate) fn set_occ(&mut self, occ: usize) {
        debug_assert!(occ <= u16::MAX as usize);
        self.occ = occ as u16;
    }

    #[inline]
    pub fn from_vec(vec: Vec<T>, occ: usize) -> Row<T>
    where
        T: GridSquare + Default + PartialEq,
    {
        let has_styles = vec.iter().any(GridSquare::carries_style);
        let fill_tail = ends_with_fill(&vec);
        Row {
            inner: Cells::from(vec),
            occ: occ as u16,
            flags: RowFlags::empty(),
            has_extras: true,
            has_styles,
            semantic_prompt: SemanticPrompt::None,
            fill_tail,
            dirty: true,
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
        self.set_occ(self.inner.len());
        self.fill_tail = true;
        self.dirty = true;
        self.inner.last_mut()
    }

    #[inline]
    pub fn append(&mut self, vec: &mut Vec<T>)
    where
        T: GridSquare + Default + PartialEq,
    {
        if !vec.is_empty() {
            self.fill_tail = ends_with_fill(vec);
        }
        self.set_occ(self.occ() + vec.len());
        self.dirty = true;
        self.has_extras = true;
        // Exact recompute over the moved span, so splices don't leave
        // rows permanently pinned into the style sweep's walk.
        self.has_styles |= vec.iter().any(GridSquare::carries_style);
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
            self.fill_tail = ends_with_fill(&self.inner);
        }
        self.set_occ(self.occ() + count);
        self.dirty = true;
        self.has_extras = true;
        self.has_styles |= src.inner[..count].iter().any(GridSquare::carries_style);
        let offset = self.inner.len() - count;
        self.marks
            .append_shifted(src.marks.take_front(count), offset);

        src.inner.remove_front(count);
        src.set_occ(src.occ().saturating_sub(count));
        src.dirty = true;
    }

    #[inline]
    pub fn append_front(&mut self, mut vec: Vec<T>, marks: Marks)
    where
        T: GridSquare,
    {
        self.marks.prepend(marks, vec.len());
        self.set_occ(self.occ() + vec.len());
        self.dirty = true;
        self.has_extras = true;
        self.has_styles |= vec.iter().any(GridSquare::carries_style);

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
        let len = self.inner.len();
        debug_assert!(start <= end && end <= len);
        let occ = self.occ();
        let lowers =
            blank.is_fill() && (end == len || (end >= occ && self.inner[end] == blank));
        let tail_was_blank = occ < len && self.inner[occ] == blank;
        self.inner[start..end].fill(blank);
        self.marks.clear_range(start, end);
        self.dirty = true;
        if end == len && end > start {
            self.fill_tail = ends_with_fill(&[blank]);
        }
        self.set_occ(if !lowers {
            max(occ, end)
        } else if start <= occ || !tail_was_blank {
            start
        } else {
            occ
        });
    }

    /// Delete `count` cells at `start`, filling the right edge with `blank`.
    #[inline]
    pub fn delete_cells(&mut self, start: usize, count: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        let len = self.inner.len();
        debug_assert!(start <= len);
        let count = count.min(len - start);
        let occ = self.occ();
        let tail_was_blank = occ == len || self.inner[occ] == blank;
        self.inner.copy_within(start + count..len, start);
        self.inner[len - count..].fill(blank);
        self.marks.delete(start, count);
        self.dirty = true;
        if count > 0 {
            self.fill_tail = ends_with_fill(&[blank]);
        }
        let shifted_end = if occ <= start {
            occ
        } else {
            max(start, occ.saturating_sub(count))
        };
        self.set_occ(if !blank.is_fill() {
            len
        } else if tail_was_blank {
            shifted_end
        } else {
            len - count
        });
    }

    /// Insert `count` copies of `blank` at `start`, dropping cells past the end.
    #[inline]
    pub fn insert_cells(&mut self, start: usize, count: usize, blank: T)
    where
        T: Copy + PartialEq,
    {
        let len = self.inner.len();
        debug_assert!(start <= len);
        let count = count.min(len - start);
        let occ = self.occ();
        let tail_was_blank = occ < len && self.inner[occ] == blank;
        self.inner.copy_within(start..len - count, start + count);
        self.inner[start..start + count].fill(blank);
        self.marks.insert(start, count, len);
        self.fill_tail = true;
        self.dirty = true;
        self.set_occ(if occ > start {
            min(len, occ + count)
        } else if tail_was_blank {
            occ
        } else {
            min(len, start + count)
        });
    }

    #[inline]
    pub fn front_split_off(&mut self, at: usize) -> Vec<T> {
        self.set_occ(self.occ().saturating_sub(at));
        self.dirty = true;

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
        self.set_occ(self.len());
        self.fill_tail = true;
        self.dirty = true;
        self.inner.iter_mut()
    }
}

impl<T> Index<Column> for Row<T> {
    type Output = T;

    #[inline]
    fn index(&self, index: Column) -> &T {
        &self.inner[index.0]
    }
}

impl<T> IndexMut<Column> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: Column) -> &mut T {
        self.set_occ(max(self.occ(), *index + 1));
        self.fill_tail |= *index + 1 >= self.inner.len();
        self.dirty = true;
        &mut self.inner[index.0]
    }
}

impl<T> Index<Range<Column>> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: Range<Column>) -> &[T] {
        &self.inner[(index.start.0)..(index.end.0)]
    }
}

impl<T> IndexMut<Range<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: Range<Column>) -> &mut [T] {
        self.set_occ(max(self.occ(), *index.end));
        self.fill_tail |= *index.end >= self.inner.len();
        self.dirty = true;
        &mut self.inner[(index.start.0)..(index.end.0)]
    }
}

impl<T> Index<RangeTo<Column>> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeTo<Column>) -> &[T] {
        &self.inner[..(index.end.0)]
    }
}

impl<T> IndexMut<RangeTo<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeTo<Column>) -> &mut [T] {
        self.set_occ(max(self.occ(), *index.end));
        self.fill_tail |= *index.end >= self.inner.len();
        self.dirty = true;
        &mut self.inner[..(index.end.0)]
    }
}

impl<T> Index<RangeFrom<Column>> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeFrom<Column>) -> &[T] {
        &self.inner[(index.start.0)..]
    }
}

impl<T> IndexMut<RangeFrom<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeFrom<Column>) -> &mut [T] {
        self.set_occ(self.len());
        self.fill_tail = true;
        self.dirty = true;
        &mut self.inner[(index.start.0)..]
    }
}

impl<T> Index<RangeFull> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, _: RangeFull) -> &[T] {
        &self.inner[..]
    }
}

impl<T> IndexMut<RangeFull> for Row<T> {
    #[inline]
    fn index_mut(&mut self, _: RangeFull) -> &mut [T] {
        self.set_occ(self.len());
        self.fill_tail = true;
        self.dirty = true;
        &mut self.inner[..]
    }
}

impl<T> Index<RangeToInclusive<Column>> for Row<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeToInclusive<Column>) -> &[T] {
        &self.inner[..=(index.end.0)]
    }
}

impl<T> IndexMut<RangeToInclusive<Column>> for Row<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeToInclusive<Column>) -> &mut [T] {
        self.set_occ(max(self.occ(), *index.end));
        self.fill_tail |= *index.end + 1 >= self.inner.len();
        self.dirty = true;
        &mut self.inner[..=(index.end.0)]
    }
}
