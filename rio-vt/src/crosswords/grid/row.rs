// grid/row.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/row.rs
// which is licensed under Apache 2.0 license.

use crate::crosswords::grid::cells::{Cells, SlabCursor};
use crate::crosswords::grid::compress::Block;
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

/// A row in the grid.
#[derive(Clone, Debug)]
pub struct Row<T> {
    /// The cells: a `Vec` of their own, or a slot of a slab the storage's
    /// rows share ([`Cells`]).
    pub inner: Cells<T>,

    /// Maximum number of occupied entries.
    ///
    /// This is the upper bound on the number of elements in the row, which have been modified
    /// since the last reset. All cells after this point are guaranteed to be equal.
    pub(crate) occ: usize,

    /// Set when at least one cell in the row contains a kitty Unicode
    /// graphics-protocol placeholder (U+10EEEE). The renderer skips the
    /// placeholder scan on rows where this is `false`.
    pub kitty_virtual_placeholder: bool,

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

    pub command_start: bool,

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
}

impl<T> Default for Row<T> {
    fn default() -> Self {
        Self {
            inner: Cells::new(),
            occ: 0,
            kitty_virtual_placeholder: false,
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            command_start: false,
            dirty: true,
            packed_at: 0,
            packed: None,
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
            kitty_virtual_placeholder: false,
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            command_start: false,
            dirty: true,
            packed_at: 0,
            packed: None,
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
        self.inner.clone_from(&src.inner);
        self.occ = src.occ;
        self.kitty_virtual_placeholder = src.kitty_virtual_placeholder;
        self.has_extras = src.has_extras;
        self.has_styles = src.has_styles;
        self.semantic_prompt = src.semantic_prompt;
        self.command_start = src.command_start;
    }

    /// Reset a recycled row back to a blank `columns`-wide row, reusing the
    /// existing `inner` allocation. Used by the storage recycle pool so a row
    /// freed on shrink can be handed back out on a later grow without
    /// reallocating its cell buffer. Produces the same state as
    /// [`Row::new`].
    #[inline]
    pub fn recycle(&mut self, columns: usize) {
        debug_assert!(columns >= 1);
        self.packed = None;
        self.inner.clear();
        self.inner.resize_with(columns, T::default);
        self.occ = 0;
        self.kitty_virtual_placeholder = false;
        self.has_extras = false;
        self.has_styles = false;
        self.semantic_prompt = SemanticPrompt::None;
        self.command_start = false;
        self.dirty = true;
    }

    /// Truncate the row to `columns` in place, dropping trailing cells without
    /// the `split_off` allocation `shrink` does. The caller guarantees no
    /// occupied content lies beyond `columns` (so only blank tail cells are
    /// removed); used by the no-reflow column shrink fast path.
    #[inline]
    pub fn truncate_columns(&mut self, columns: usize) {
        if self.inner.len() > columns {
            self.inner.truncate(columns);
            self.occ = min(self.occ, columns);
            self.dirty = true;
        }
    }

    /// Increase the number of columns in the row.
    #[inline]
    pub fn grow(&mut self, columns: usize) {
        if self.inner.len() >= columns {
            return;
        }

        self.inner.resize_with(columns, T::default);
    }

    pub fn shrink(&mut self, columns: usize) -> Option<Vec<T>>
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
            .rposition(|c| !c.is_empty())
            .map_or(0, |i| i + 1);
        new_row.truncate(index);

        self.occ = min(self.occ, columns);
        self.dirty = true;

        if new_row.is_empty() {
            None
        } else {
            Some(new_row)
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
        let mut occ = self.occ;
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
        self.kitty_virtual_placeholder = false;
        self.has_extras = false;
        self.has_styles = template.carries_style();
        self.semantic_prompt = SemanticPrompt::None;
        self.command_start = false;
        self.dirty = true;
    }
}

#[allow(clippy::len_without_is_empty)]
impl<T> Row<T> {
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
            self.inner = slabs.cells(row.inner.len());
            self.inner.clone_from_slice(&row.inner);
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
    pub fn from_vec(vec: Vec<T>, occ: usize) -> Row<T>
    where
        T: GridSquare,
    {
        let has_styles = vec.iter().any(GridSquare::carries_style);
        Row {
            inner: Cells::from(vec),
            occ,
            kitty_virtual_placeholder: false,
            has_extras: true,
            has_styles,
            semantic_prompt: SemanticPrompt::None,
            command_start: false,
            dirty: true,
            packed_at: 0,
            packed: None,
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
        self.occ = self.inner.len();
        self.dirty = true;
        self.inner.last_mut()
    }

    #[inline]
    pub fn append(&mut self, vec: &mut Vec<T>)
    where
        T: GridSquare,
    {
        self.occ += vec.len();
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
        T: Copy + GridSquare,
    {
        self.inner.extend_from_slice(&src.inner[..count]);
        self.occ += count;
        self.dirty = true;
        self.has_extras = true;
        self.has_styles |= src.inner[..count].iter().any(GridSquare::carries_style);

        src.inner.remove_front(count);
        src.occ = src.occ.saturating_sub(count);
        src.dirty = true;
    }

    #[inline]
    pub fn append_front(&mut self, mut vec: Vec<T>)
    where
        T: GridSquare,
    {
        self.occ += vec.len();
        self.dirty = true;
        self.has_extras = true;
        self.has_styles |= vec.iter().any(GridSquare::carries_style);

        let mut inner = std::mem::take(&mut self.inner).into_vec();
        vec.append(&mut inner);
        self.inner = Cells::from(vec);
    }

    #[inline]
    pub fn front_split_off(&mut self, at: usize) -> Vec<T> {
        self.occ = self.occ.saturating_sub(at);
        self.dirty = true;

        self.inner.split_front(at)
    }

    #[inline]
    pub fn is_clear(&self) -> bool
    where
        T: GridSquare,
    {
        self.inner.iter().all(GridSquare::is_empty)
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
        self.occ = self.len();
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
        self.occ = max(self.occ, *index + 1);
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
        self.occ = max(self.occ, *index.end);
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
        self.occ = max(self.occ, *index.end);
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
        self.occ = self.len();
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
        self.occ = self.len();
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
        self.occ = max(self.occ, *index.end);
        self.dirty = true;
        &mut self.inner[..=(index.end.0)]
    }
}
