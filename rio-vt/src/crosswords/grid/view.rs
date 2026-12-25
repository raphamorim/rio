//! What the grid hands out for a row: its cells (`RowCells`), a read view
//! with the row's header and marks (`RowRef`), or a write view (`RowMut`)
//! that keeps the header (`occ`, the dirty bit, the hints) in step with
//! what's written. A row's header and its cells are kept apart by the
//! storage, so no `&Row` exists for a row in the grid.

use super::marks::{Marks, MarksTable, NO_MARKS};
use super::row::{RowFlags, RowHeader, SemanticPrompt};
use crate::crosswords::{Column, GridSquare};
use std::cmp::{max, min};
use std::ops::{
    Deref, DerefMut, Index, IndexMut, Range, RangeFrom, RangeFull, RangeTo,
    RangeToInclusive,
};
use std::slice;

/// The cells of a row, as a slice indexed by [`Column`]. Writing through it
/// leaves the header alone: take a [`RowMut`] for writes that keep `occ`
/// precise (the storage's `IndexMut<Line>` marks the whole row written).
#[repr(transparent)]
pub struct RowCells<T>([T]);

impl<T> RowCells<T> {
    #[inline]
    pub(crate) fn new(cells: &[T]) -> &RowCells<T> {
        // SAFETY: `RowCells<T>` is `repr(transparent)` over `[T]`.
        unsafe { &*(cells as *const [T] as *const RowCells<T>) }
    }

    #[inline]
    pub(crate) fn new_mut(cells: &mut [T]) -> &mut RowCells<T> {
        // SAFETY: as above.
        unsafe { &mut *(cells as *mut [T] as *mut RowCells<T>) }
    }
}

impl<T> RowCells<T> {
    /// Whether every cell is empty.
    #[inline]
    pub fn is_clear(&self) -> bool
    where
        T: GridSquare,
    {
        self.0.iter().all(GridSquare::is_empty)
    }
}

impl<T: PartialEq> PartialEq for RowCells<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for RowCells<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T> Deref for RowCells<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> DerefMut for RowCells<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<'a, T> IntoIterator for &'a RowCells<T> {
    type IntoIter = slice::Iter<'a, T>;
    type Item = &'a T;

    #[inline]
    fn into_iter(self) -> slice::Iter<'a, T> {
        self.0.iter()
    }
}

// The cells alone: writes leave no trace in a header.
impl<T> Index<Column> for RowCells<T> {
    type Output = T;

    #[inline]
    fn index(&self, index: Column) -> &T {
        &self.0[index.0]
    }
}

impl<T> IndexMut<Column> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, index: Column) -> &mut T {
        &mut self.0[index.0]
    }
}

impl<T> Index<Range<Column>> for RowCells<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: Range<Column>) -> &[T] {
        &self.0[(index.start.0)..(index.end.0)]
    }
}

impl<T> IndexMut<Range<Column>> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, index: Range<Column>) -> &mut [T] {
        &mut self.0[(index.start.0)..(index.end.0)]
    }
}

impl<T> Index<RangeTo<Column>> for RowCells<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeTo<Column>) -> &[T] {
        &self.0[..(index.end.0)]
    }
}

impl<T> IndexMut<RangeTo<Column>> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeTo<Column>) -> &mut [T] {
        &mut self.0[..(index.end.0)]
    }
}

impl<T> Index<RangeFrom<Column>> for RowCells<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeFrom<Column>) -> &[T] {
        &self.0[(index.start.0)..]
    }
}

impl<T> IndexMut<RangeFrom<Column>> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeFrom<Column>) -> &mut [T] {
        &mut self.0[(index.start.0)..]
    }
}

impl<T> Index<RangeFull> for RowCells<T> {
    type Output = [T];

    #[inline]
    fn index(&self, _: RangeFull) -> &[T] {
        &self.0[..]
    }
}

impl<T> IndexMut<RangeFull> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, _: RangeFull) -> &mut [T] {
        &mut self.0[..]
    }
}

impl<T> Index<RangeToInclusive<Column>> for RowCells<T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeToInclusive<Column>) -> &[T] {
        &self.0[..=(index.end.0)]
    }
}

impl<T> IndexMut<RangeToInclusive<Column>> for RowCells<T> {
    #[inline]
    fn index_mut(&mut self, index: RangeToInclusive<Column>) -> &mut [T] {
        &mut self.0[..=(index.end.0)]
    }
}

/// A row for reading: its header (a copy), its cells and its marks.
pub struct RowRef<'a, T> {
    pub(crate) header: RowHeader,
    pub(crate) cells: &'a [T],
    pub(crate) marks: &'a Marks,
}

impl<T> Clone for RowRef<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for RowRef<'_, T> {}

impl<'a, T> RowRef<'a, T> {
    #[inline]
    pub fn header(&self) -> RowHeader {
        self.header
    }

    /// The cells, with the lifetime of the borrow of the grid.
    #[inline]
    pub fn cells(&self) -> &'a [T] {
        self.cells
    }

    #[inline]
    pub fn marks(&self) -> &'a Marks {
        self.marks
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    #[inline]
    pub fn last(&self) -> Option<&'a T> {
        self.cells.last()
    }

    #[inline]
    pub fn iter(&self) -> slice::Iter<'a, T> {
        self.cells.iter()
    }

    #[inline]
    pub fn dirty(&self) -> bool {
        self.header.dirty()
    }

    #[inline]
    pub fn has_extras(&self) -> bool {
        self.header.has_extras()
    }

    #[inline]
    pub fn has_styles(&self) -> bool {
        self.header.has_styles()
    }

    #[inline]
    pub fn semantic_prompt(&self) -> SemanticPrompt {
        self.header.prompt()
    }

    #[inline]
    pub fn flags(&self) -> RowFlags {
        self.header.flags()
    }

    #[inline]
    pub fn kitty_virtual_placeholder(&self) -> bool {
        self.header
            .flags()
            .contains(RowFlags::KITTY_VIRTUAL_PLACEHOLDER)
    }

    #[inline]
    pub fn command_start(&self) -> bool {
        self.header.flags().contains(RowFlags::COMMAND_START)
    }

    #[inline]
    pub fn is_clear(&self) -> bool
    where
        T: GridSquare,
    {
        self.cells.iter().all(GridSquare::is_empty)
    }
}

impl<T> Deref for RowRef<'_, T> {
    type Target = RowHeader;

    #[inline]
    fn deref(&self) -> &RowHeader {
        &self.header
    }
}

impl<'a, T> IntoIterator for RowRef<'a, T> {
    type IntoIter = slice::Iter<'a, T>;
    type Item = &'a T;

    #[inline]
    fn into_iter(self) -> slice::Iter<'a, T> {
        self.cells.iter()
    }
}

impl<T> Index<Column> for RowRef<'_, T> {
    type Output = T;

    #[inline]
    fn index(&self, index: Column) -> &T {
        &self.cells[index.0]
    }
}

impl<T> Index<Range<Column>> for RowRef<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: Range<Column>) -> &[T] {
        &self.cells[(index.start.0)..(index.end.0)]
    }
}

impl<T> Index<RangeTo<Column>> for RowRef<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeTo<Column>) -> &[T] {
        &self.cells[..(index.end.0)]
    }
}

impl<T> Index<RangeFrom<Column>> for RowRef<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeFrom<Column>) -> &[T] {
        &self.cells[(index.start.0)..]
    }
}

impl<T> Index<RangeFull> for RowRef<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, _: RangeFull) -> &[T] {
        self.cells
    }
}

impl<T> Index<RangeToInclusive<Column>> for RowRef<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeToInclusive<Column>) -> &[T] {
        &self.cells[..=(index.end.0)]
    }
}

/// Where a [`RowMut`]'s marks are: with a [`Row`](super::row::Row) of its
/// own, or in the storage's table, by the row's cells location (read only
/// when the header says there are some).
pub(crate) enum MarksMut<'a> {
    Row(&'a mut Marks),
    Table { map: &'a mut MarksTable, loc: u32 },
}

/// A row for writing: what's written through it keeps the header (`occ`,
/// `fill_tail`, the dirty bit) in step.
pub struct RowMut<'a, T> {
    pub(crate) header: &'a mut RowHeader,
    pub(crate) cells: &'a mut [T],
    pub(crate) marks: MarksMut<'a>,
}

impl<'a, T> RowMut<'a, T> {
    #[inline]
    pub fn header(&mut self) -> &mut RowHeader {
        self.header
    }

    /// The row's marks to change (the row gets an entry in the storage's
    /// table if it had none).
    #[inline]
    pub fn marks(&mut self) -> &mut Marks {
        match &mut self.marks {
            MarksMut::Row(marks) => marks,
            MarksMut::Table { map, loc } => {
                self.header.set_has_marks(true);
                map.entry(*loc)
            }
        }
    }

    /// The marks the row has, if it has any: nothing is created.
    #[inline]
    fn marks_existing(&mut self) -> Option<&mut Marks> {
        match &mut self.marks {
            MarksMut::Row(marks) => Some(marks),
            MarksMut::Table { map, loc } => {
                if self.header.has_marks() {
                    map.get_mut(*loc)
                } else {
                    None
                }
            }
        }
    }

    /// Drop the row's marks.
    #[inline]
    fn clear_marks(&mut self) {
        match &mut self.marks {
            MarksMut::Row(marks) => marks.clear(),
            MarksMut::Table { map, loc } => {
                if self.header.has_marks() {
                    // Emptied, not removed: the next marks this row gets
                    // (a recycled row printed to again) reuse its list.
                    if let Some(marks) = map.get_mut(*loc) {
                        marks.clear();
                    }
                    self.header.set_has_marks(false);
                }
            }
        }
    }

    #[inline]
    pub fn as_ref(&self) -> RowRef<'_, T> {
        let marks = match &self.marks {
            MarksMut::Row(marks) => &**marks,
            MarksMut::Table { map, loc } => {
                if self.header.has_marks() {
                    map.get(*loc).unwrap_or(&NO_MARKS)
                } else {
                    &NO_MARKS
                }
            }
        };
        RowRef {
            header: *self.header,
            cells: self.cells,
            marks,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The row's header and a view of its cells, for what writes cells
    /// itself and keeps the header right.
    #[inline]
    pub fn header_and_cells(&mut self) -> (&mut RowHeader, &mut [T]) {
        (self.header, self.cells)
    }

    /// The last cell, the whole row counted as written.
    #[inline]
    pub fn last_mut(&mut self) -> Option<&mut T> {
        self.touch(None);
        self.cells.last_mut()
    }

    /// `end`: the columns that were written, from the start up to there
    /// (`None`: all).
    #[inline]
    pub(crate) fn touch(&mut self, end: Option<usize>) {
        self.header.touch(self.cells.len(), end);
    }

    /// Write `blank` to `start..end`, lowering `occ` when the tail is fill.
    #[inline]
    pub fn fill_cells(&mut self, start: usize, end: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        let len = self.cells.len();
        debug_assert!(start <= end && end <= len);
        let occ = self.header.occ();
        let lowers =
            blank.is_fill() && (end == len || (end >= occ && self.cells[end] == blank));
        let tail_was_blank = occ < len && self.cells[occ] == blank;
        self.cells[start..end].fill(blank);
        if let Some(marks) = self.marks_existing() {
            marks.clear_range(start, end);
        }
        self.header.set_dirty(true);
        if end == len && end > start {
            self.header.set_fill_tail(ends_with_fill(&[blank]));
        }
        self.header.set_occ(if !lowers {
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
        let len = self.cells.len();
        debug_assert!(start <= end && end <= len);
        if end < len {
            let count = count.min(end - start);
            self.cells.copy_within(start + count..end, start);
            self.cells[end - count..end].fill(blank);
            if let Some(marks) = self.marks_existing() {
                marks.delete(start, count, end);
            }
            self.header.set_dirty(true);
            // The cells from `end` on are untouched, so they are still
            // the row's tail when they were before.
            self.header.set_occ(max(self.header.occ(), end));
            return;
        }
        let count = count.min(len - start);
        let occ = self.header.occ();
        let tail_was_blank = occ == len || self.cells[occ] == blank;
        self.cells.copy_within(start + count..len, start);
        self.cells[len - count..].fill(blank);
        if let Some(marks) = self.marks_existing() {
            marks.delete(start, count, len);
        }
        self.header.set_dirty(true);
        if count > 0 {
            self.header.set_fill_tail(ends_with_fill(&[blank]));
        }
        let shifted_end = if occ <= start {
            occ
        } else {
            max(start, occ.saturating_sub(count))
        };
        self.header.set_occ(if !blank.is_fill() {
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
        let len = self.cells.len();
        debug_assert!(start <= end && end <= len);
        if end < len {
            let count = count.min(end - start);
            self.cells.copy_within(start..end - count, start + count);
            self.cells[start..start + count].fill(blank);
            if let Some(marks) = self.marks_existing() {
                marks.insert(start, count, end);
            }
            self.header.set_dirty(true);
            self.header.set_occ(max(self.header.occ(), end));
            return;
        }
        let count = count.min(len - start);
        let occ = self.header.occ();
        let tail_was_blank = occ < len && self.cells[occ] == blank;
        self.cells.copy_within(start..len - count, start + count);
        self.cells[start..start + count].fill(blank);
        if let Some(marks) = self.marks_existing() {
            marks.insert(start, count, len);
        }
        self.header.set_fill_tail(true);
        self.header.set_dirty(true);
        self.header.set_occ(if occ > start {
            min(len, occ + count)
        } else if tail_was_blank {
            occ
        } else {
            min(len, start + count)
        });
    }

    /// Reset all cells in the row to the `template` cell.
    #[inline]
    pub fn reset(&mut self, template: &T)
    where
        T: Clone + GridSquare + PartialEq + Default,
    {
        debug_assert!(!self.cells.is_empty());

        // The tail beyond `occ` holds at most two fill values: the last
        // reset's fill, then defaults appended by `grow`. If both tail
        // ends match what this reset writes, only the prefix needs work.
        let len = self.cells.len();
        let mut occ = self.header.occ();
        let mut proto = T::default();
        proto.reset(template);
        if occ < len {
            if !self.header.fill_tail() && proto == T::default() {
                // The header says the last cell isn't a fill, so the tail is
                // defaults throughout (a fill value is followed by defaults
                // only where `grow` added them, which it does after a fill
                // only with the hint set): what this reset writes, with no
                // cell of the cold tail read.
                debug_assert!(
                    self.cells[occ..].iter().all(|c| *c == T::default()),
                    "a tail without the fill hint holds defaults"
                );
            } else {
                let mut probe = self.cells[occ].clone();
                probe.reset(template);
                if probe != self.cells[occ] || probe != self.cells[len - 1] {
                    occ = len;
                }
            }
        }
        if occ == len {
            self.cells.fill(proto.clone());
        } else {
            for item in &mut self.cells[0..occ] {
                item.reset(template);
            }
        }
        self.header.set_occ(0);
        self.header.set_flags(RowFlags::empty());
        self.header.set_has_extras(false);
        self.header.set_has_styles(template.carries_style());
        self.header.set_prompt(SemanticPrompt::None);
        self.header
            .set_fill_tail(ends_with_fill(std::slice::from_ref(&proto)));
        self.header.set_dirty(true);
        self.clear_marks();
    }
}

#[inline]
pub(crate) fn ends_with_fill<T: GridSquare + Default + PartialEq>(cells: &[T]) -> bool {
    cells
        .last()
        .is_some_and(|cell| cell.is_fill() && *cell != T::default())
}

impl<T> Deref for RowMut<'_, T> {
    type Target = RowHeader;

    #[inline]
    fn deref(&self) -> &RowHeader {
        self.header
    }
}

impl<T> DerefMut for RowMut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut RowHeader {
        self.header
    }
}

impl<'a, T> IntoIterator for RowMut<'a, T> {
    type IntoIter = slice::IterMut<'a, T>;
    type Item = &'a mut T;

    #[inline]
    fn into_iter(self) -> slice::IterMut<'a, T> {
        self.header.set_occ(self.cells.len());
        self.header.or_fill_tail(true);
        self.header.set_dirty(true);
        self.cells.iter_mut()
    }
}

impl<T> Index<Column> for RowMut<'_, T> {
    type Output = T;

    #[inline]
    fn index(&self, index: Column) -> &T {
        &self.cells[index.0]
    }
}

impl<T> IndexMut<Column> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, index: Column) -> &mut T {
        self.touch(Some(*index + 1));
        &mut self.cells[index.0]
    }
}

impl<T> Index<Range<Column>> for RowMut<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: Range<Column>) -> &[T] {
        &self.cells[(index.start.0)..(index.end.0)]
    }
}

impl<T> IndexMut<Range<Column>> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, index: Range<Column>) -> &mut [T] {
        self.touch(Some(*index.end));
        &mut self.cells[(index.start.0)..(index.end.0)]
    }
}

impl<T> Index<RangeTo<Column>> for RowMut<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeTo<Column>) -> &[T] {
        &self.cells[..(index.end.0)]
    }
}

impl<T> IndexMut<RangeTo<Column>> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, index: RangeTo<Column>) -> &mut [T] {
        self.touch(Some(*index.end));
        &mut self.cells[..(index.end.0)]
    }
}

impl<T> Index<RangeFrom<Column>> for RowMut<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeFrom<Column>) -> &[T] {
        &self.cells[(index.start.0)..]
    }
}

impl<T> IndexMut<RangeFrom<Column>> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, index: RangeFrom<Column>) -> &mut [T] {
        self.touch(None);
        &mut self.cells[(index.start.0)..]
    }
}

impl<T> Index<RangeFull> for RowMut<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, _: RangeFull) -> &[T] {
        &self.cells[..]
    }
}

impl<T> IndexMut<RangeFull> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, _: RangeFull) -> &mut [T] {
        self.touch(None);
        &mut self.cells[..]
    }
}

impl<T> Index<RangeToInclusive<Column>> for RowMut<'_, T> {
    type Output = [T];

    #[inline]
    fn index(&self, index: RangeToInclusive<Column>) -> &[T] {
        &self.cells[..=(index.end.0)]
    }
}

impl<T> IndexMut<RangeToInclusive<Column>> for RowMut<'_, T> {
    #[inline]
    fn index_mut(&mut self, index: RangeToInclusive<Column>) -> &mut [T] {
        self.touch(Some(*index.end + 1));
        &mut self.cells[..=(index.end.0)]
    }
}
