// grid/row.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/row.rs
// which is licensed under Apache 2.0 license.

use crate::crosswords::grid::marks::Marks;
use crate::crosswords::grid::GridSquare;
use crate::crosswords::Column;
use core::cmp::min;
use std::cmp::max;
use std::ops::{Index, IndexMut, Range, RangeFrom, RangeFull, RangeTo, RangeToInclusive};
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
    /// Rarely set per-row marks, packed so `Row` stays five words.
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
    pub inner: Vec<T>,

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

    pub marks: Marks,

    pub flags: RowFlags,
}

impl<T> Default for Row<T> {
    fn default() -> Self {
        Self {
            inner: Vec::new(),
            occ: 0,
            flags: RowFlags::empty(),
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            fill_tail: false,
            dirty: true,
            marks: Marks::default(),
        }
    }
}

impl<T: PartialEq> PartialEq for Row<T> {
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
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

        Row {
            inner,
            occ: 0,
            flags: RowFlags::empty(),
            has_extras: false,
            has_styles: false,
            semantic_prompt: SemanticPrompt::None,
            fill_tail: false,
            dirty: true,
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
        self.inner.clear();
        self.inner.resize_with(columns, T::default);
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
            inner: vec,
            occ: occ as u16,
            flags: RowFlags::empty(),
            has_extras: true,
            has_styles,
            semantic_prompt: SemanticPrompt::None,
            fill_tail,
            dirty: true,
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

        src.inner.drain(..count);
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

        vec.append(&mut self.inner);
        self.inner = vec;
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

    /// Delete `count` cells at `start`, shifting the cells before `end`
    /// left and filling the gap this leaves before `end` with `blank`.
    /// The cells from `end` on (a right margin) stay as they are.
    #[inline]
    pub fn delete_cells(&mut self, start: usize, end: usize, count: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        let len = self.inner.len();
        debug_assert!(start <= end && end <= len);
        if end < len {
            let count = count.min(end - start);
            self.inner.copy_within(start + count..end, start);
            self.inner[end - count..end].fill(blank);
            self.marks.delete(start, count, end);
            self.dirty = true;
            // The cells from `end` on are untouched, so they are still
            // the row's tail when they were before.
            self.set_occ(max(self.occ(), end));
            return;
        }
        let count = count.min(len - start);
        let occ = self.occ();
        let tail_was_blank = occ == len || self.inner[occ] == blank;
        self.inner.copy_within(start + count..len, start);
        self.inner[len - count..].fill(blank);
        self.marks.delete(start, count, len);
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

    /// Insert `count` copies of `blank` at `start`, dropping the cells
    /// shifted to `end` or past it. The cells from `end` on (a right
    /// margin) stay as they are.
    #[inline]
    pub fn insert_cells(&mut self, start: usize, end: usize, count: usize, blank: T)
    where
        T: Copy + PartialEq,
    {
        let len = self.inner.len();
        debug_assert!(start <= end && end <= len);
        if end < len {
            let count = count.min(end - start);
            self.inner.copy_within(start..end - count, start + count);
            self.inner[start..start + count].fill(blank);
            self.marks.insert(start, count, end);
            self.dirty = true;
            self.set_occ(max(self.occ(), end));
            return;
        }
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

        let mut split = self.inner.split_off(at);
        std::mem::swap(&mut split, &mut self.inner);
        self.marks.take_front(at);
        split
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
