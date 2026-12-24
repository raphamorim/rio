// grid/storage.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/storage.rs
// which is licensed under Apache 2.0 license.

use std::cmp::{max, PartialEq};
use std::mem;
use std::ops::{Index, IndexMut};
use std::sync::Arc;

use super::compress::{self, Block, HistoryMemory, BLOCK_ROWS};
use super::marks::{Marks, MarksTable, NO_MARKS};
use super::pages::{PageState, Pages, Pool, NO_LOC};
use super::row::RowHdr;
use super::view::{MarksMut, RowCells, RowMut, RowRef};
use super::{GridSquare, Row};
use crate::crosswords::square::Square;
use crate::crosswords::Column;
use crate::crosswords::Line;

/// Maximum number of buffered lines outside of the grid for performance optimization.
const MAX_CACHE_SIZE: usize = 1_000;

/// A ring buffer for optimizing indexing and rotation.
///
/// The ring holds one [`RowHdr`] (eight bytes) per row; a row's cells are
/// a slot of one of the storage's [`Pages`], found by the header. The
/// [`Storage::rotate`] and [`Storage::rotate_down`] functions are fast
/// modular additions on the internal [`zero`] field, and swapping two
/// lines swaps their headers: cells never move.
///
/// As a consequence, both [`Index`] and [`IndexMut`] are reimplemented for this type to account
/// for the zeroth element not always being at the start of the allocation.
///
/// Because certain [`Vec`] operations are no longer valid on this type, no [`Deref`]
/// implementation is provided. Anything from [`Vec`] that should be exposed must be done so
/// manually.
///
/// [`Deref`]: std::ops::Deref
/// [`zero`]: #structfield.zero
#[derive(Clone, Debug)]
pub struct Storage<T> {
    /// The rows' headers, in ring order. A header without cells
    /// (`NO_LOC`) is headroom: a row only costs memory once it's used.
    hdrs: Vec<RowHdr>,

    /// Starting point for the storage of rows.
    ///
    /// This value represents the starting line offset within the ring buffer. The value of this
    /// offset may be larger than the `len` itself, and will wrap around to the start to form the
    /// ring buffer. It represents the bottommost line of the terminal.
    zero: usize,

    /// Number of visible lines.
    visible_lines: usize,

    /// Total number of lines currently active in the terminal (scrollback + visible)
    ///
    /// Shrinking this length allows reducing the number of lines in the scrollback buffer without
    /// having to truncate the raw `hdrs` buffer.
    /// As long as `len` is bigger than `hdrs`, it is also possible to grow the scrollback buffer
    /// without any additional insertions.
    len: usize,

    /// The rows' cells.
    pages: Pages<T>,

    /// The marks of the rows that have some, by cells location (stable
    /// while a row lives, whatever its place in the ring); read only for
    /// rows whose header says `has_marks`.
    marks: MarksTable,
}

impl<T: PartialEq> PartialEq for Storage<T> {
    fn eq(&self, other: &Self) -> bool {
        // Equal when the rows in use are, oldest first: where the ring
        // starts and how much headroom follows don't matter.
        self.len == other.len
            && (0..self.len).all(|p| {
                let a = self.hdrs[(self.zero + p) % self.hdrs.len()];
                let b = other.hdrs[(other.zero + p) % other.hdrs.len()];
                self.cells_of(a) == other.cells_of(b)
            })
    }
}

impl<T> Storage<T> {
    #[inline]
    pub fn with_capacity(visible_lines: usize, columns: usize) -> Storage<T>
    where
        T: Clone + Default,
    {
        Self::with_pool(visible_lines, columns, Pool::default())
    }

    /// [`Self::with_capacity`], mapping its pages through `pool`.
    pub(crate) fn with_pool(
        visible_lines: usize,
        columns: usize,
        pool: Pool,
    ) -> Storage<T>
    where
        T: Default,
    {
        // Initialize visible lines; the scrollback buffer is initialized dynamically.
        let mut pages = Pages::new(columns, pool);
        let hdrs = (0..visible_lines)
            .map(|_| Self::hdr_at(pages.alloc()))
            .collect();

        Storage {
            hdrs,
            zero: 0,
            visible_lines,
            len: visible_lines,
            pages,
            marks: MarksTable::default(),
        }
    }

    /// A blank row's header, on the cells at `loc`.
    #[inline]
    fn hdr_at(loc: u32) -> RowHdr {
        let mut hdr = RowHdr::NEW;
        hdr.set_loc(loc);
        hdr
    }

    /// The cells a header points at (none for headroom).
    #[inline]
    fn cells_of(&self, hdr: RowHdr) -> &[T] {
        match hdr.loc() {
            NO_LOC => &[],
            loc => self.pages.cells(loc),
        }
    }

    /// The marks a header points at.
    #[inline]
    fn marks_of(&self, hdr: RowHdr) -> &Marks {
        if hdr.has_marks() {
            self.marks.get(hdr.loc()).unwrap_or(&NO_MARKS)
        } else {
            &NO_MARKS
        }
    }

    /// How many cells each row has.
    #[inline]
    pub(crate) fn columns(&self) -> usize {
        self.pages.width()
    }

    /// Give up the cells of the row with header `hdr` (and its marks).
    fn release(&mut self, hdr: RowHdr)
    where
        T: Default,
    {
        let loc = hdr.loc();
        if loc == NO_LOC {
            return;
        }
        if hdr.has_marks() {
            self.marks.remove(loc);
        }
        self.pages.free(loc);
    }

    /// Increase the number of lines in the buffer.
    #[inline]
    pub fn grow_visible_lines(&mut self, next: usize)
    where
        T: Clone + Default,
    {
        // Number of lines the buffer needs to grow.
        let growage = next - self.visible_lines;

        // Grow by exactly what's needed. Unlike the scroll path, a resize
        // immediately follows this with a column reflow whose `take_all`
        // discards any spare rows, so the scrollback over-allocation that
        // `initialize` does would be pure waste here.
        let target = self.len + growage;
        if target > self.hdrs.len() {
            self.refill_to(target);
        }
        let from = self.len;
        self.len += growage;
        self.ensure_cells(from);

        // Update visible lines.
        self.visible_lines = next;
    }

    /// Decrease the number of lines in the buffer.
    #[inline]
    pub fn shrink_visible_lines(&mut self, next: usize)
    where
        T: Default,
    {
        // Shrink the size without removing any lines.
        let shrinkage = self.visible_lines - next;
        self.shrink_lines(shrinkage);

        // Update visible lines.
        self.visible_lines = next;
    }

    /// Shrink the number of lines in the buffer.
    #[inline]
    pub fn shrink_lines(&mut self, shrinkage: usize)
    where
        T: Default,
    {
        self.len -= shrinkage;

        // Free memory.
        if self.hdrs.len() > self.len + MAX_CACHE_SIZE {
            self.truncate();
        }
    }

    /// Truncate the invisible elements from the raw buffer: their cells go
    /// back to the pages (a page goes with its last row).
    #[inline]
    pub fn truncate(&mut self)
    where
        T: Default,
    {
        self.rezero();

        if self.hdrs.len() <= self.len {
            return;
        }
        let gone = self.hdrs.split_off(self.len);
        for hdr in gone {
            self.release(hdr);
        }
    }

    /// Dynamically grow the storage buffer at runtime.
    #[inline]
    pub fn initialize(&mut self, additional_rows: usize, _columns: usize)
    where
        T: Clone + Default,
    {
        if self.len + additional_rows > self.hdrs.len() {
            // Keep the scrollback over-allocation headroom (amortizes the
            // per-line growth as content scrolls into history).
            let realloc_size = self.hdrs.len() + max(additional_rows, MAX_CACHE_SIZE);
            self.refill_to(realloc_size);
        }

        let from = self.len;
        self.len += additional_rows;
        self.ensure_cells(from);
    }

    /// Give the rows from the `from`th in ring order to `len` the cells
    /// the ring's headroom rows come without: a row only costs memory
    /// once it's in use.
    #[inline]
    fn ensure_cells(&mut self, from: usize)
    where
        T: Default,
    {
        self.ensure_range(from, self.len);
    }

    /// The same for rows `from..to` in ring order.
    #[inline]
    fn ensure_range(&mut self, from: usize, to: usize)
    where
        T: Default,
    {
        let n = self.hdrs.len();
        for i in from..to {
            let hdr = &mut self.hdrs[(self.zero + i) % n];
            if hdr.loc() == NO_LOC {
                hdr.set_loc(self.pages.alloc());
            }
        }
    }

    /// After a rotation by `count`: the rows it brought into the lines in
    /// use may be headroom ones, still without cells.
    #[inline]
    fn ensure_entrants(&mut self, count: isize)
    where
        T: Default,
    {
        let n = count.unsigned_abs().min(self.len);
        if count < 0 {
            self.ensure_range(0, n);
        } else {
            self.ensure_range(self.len - n, self.len);
        }
    }

    /// Grow the ring up to `target` rows of headroom (no cells yet). The
    /// new rows come last in ring order. They go in at the ring's `zero`
    /// and `zero` moves up past them, which shifts the rows after it once,
    /// where rotating the whole ring to `zero == 0` first would move them
    /// all through a cycle.
    #[inline]
    fn refill_to(&mut self, target: usize) {
        if self.hdrs.len() >= target {
            return;
        }
        let add = target - self.hdrs.len();
        let rows = std::iter::repeat_n(RowHdr::NEW, add);

        if self.zero == 0 {
            self.hdrs.extend(rows);
        } else {
            self.hdrs.splice(self.zero..self.zero, rows);
            self.zero += add;
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Set the dirty bit on `count` consecutive visible lines starting at
    /// `start`, resolving the ring index once and walking incrementally
    /// instead of paying `compute_index` per line.
    #[inline]
    pub fn mark_lines_dirty(&mut self, start: Line, count: usize) {
        if count == 0 {
            return;
        }
        let mut idx = self.compute_index(start);
        let len = self.hdrs.len();
        for _ in 0..count {
            self.hdrs[idx].set_dirty(true);
            idx = if idx == 0 { len - 1 } else { idx - 1 };
        }
    }

    /// The dirty bit of the row at `line`: a compressed row's own, read
    /// without decoding it.
    #[inline]
    pub fn is_dirty(&self, line: Line) -> bool {
        self.hdrs[self.compute_index(line)].dirty()
    }

    /// The OSC 133 mark of the row at `line`, read without decoding a
    /// compressed row (it keeps its mark).
    #[inline]
    pub fn semantic_prompt(&self, line: Line) -> super::row::SemanticPrompt {
        self.hdrs[self.compute_index(line)].prompt()
    }

    /// Set the dirty bit of the row at `line`: a compressed row stays
    /// compressed.
    #[inline]
    pub fn set_dirty(&mut self, line: Line, dirty: bool) {
        let index = self.compute_index(line);
        self.hdrs[index].set_dirty(dirty);
    }

    /// Every stored row's header, in raw ring order (not logical line
    /// order): for whole-buffer predicates that don't depend on position.
    /// Nothing is decoded.
    #[inline]
    pub(crate) fn hdrs(&self) -> impl ExactSizeIterator<Item = RowHdr> + '_ {
        self.hdrs.iter().copied()
    }

    /// Every stored row, in raw ring order (a compressed row's page is
    /// decoded as it is read).
    pub(crate) fn rows(&self) -> impl ExactSizeIterator<Item = RowRef<'_, T>> + '_ {
        self.hdrs.iter().map(|&hdr| RowRef {
            hdr,
            cells: self.cells_of(hdr),
            marks: self.marks_of(hdr),
        })
    }

    /// Visit the cells of every stored row (the ring's spare rows too),
    /// as the mark-and-sweeps do: `row` gets each plain row's header and
    /// cells, `packed` each compressed page once (its cells aren't
    /// decoded).
    pub(crate) fn walk_cells(
        &self,
        mut row: impl FnMut(RowHdr, &[T]),
        mut packed: impl FnMut(&Block<T>),
    ) {
        let mut seen = vec![false; self.pages.pages().len()];
        for &hdr in &self.hdrs {
            let loc = hdr.loc();
            if loc == NO_LOC {
                continue;
            }
            let p = Pages::<T>::page_of(loc);
            match &self.pages.pages()[p].state {
                PageState::Live(_) => row(hdr, self.pages.cells(loc)),
                PageState::Packed(block) => {
                    if !mem::replace(&mut seen[p], true) {
                        packed(block);
                    }
                }
                PageState::Free => {}
            }
        }
    }

    /// Move every row to pages of `columns` cells with room for `stride`
    /// (the same rows in the same ring places): `fill` writes each one's
    /// cells into the new ones from the old, and returns its header (it
    /// has the new location).
    fn rewidth(
        &mut self,
        columns: usize,
        stride: usize,
        mut fill: impl FnMut(RowHdr, &[T], &mut [T], Option<&mut Marks>) -> RowHdr,
    ) where
        T: Default,
    {
        let mut pages = Pages::with_stride(columns, stride, self.pages.pool().clone());
        let mut marks: MarksTable = MarksTable::default();
        for i in 0..self.hdrs.len() {
            let hdr = self.hdrs[i];
            let loc = hdr.loc();
            if loc == NO_LOC {
                continue;
            }
            let new_loc = pages.alloc();
            let mut row_marks = if hdr.has_marks() {
                self.marks.remove(loc)
            } else {
                None
            };
            let mut hdr = fill(
                hdr,
                self.pages.cells(loc),
                pages.cells_mut(new_loc),
                row_marks.as_mut(),
            );
            hdr.set_loc(new_loc);
            if let Some(m) = row_marks.filter(|m| !m.is_empty()) {
                marks.insert(new_loc, m);
            } else {
                hdr.set_has_marks(false);
            }
            self.hdrs[i] = hdr;
        }
        self.pages = pages;
        self.marks = marks;
    }

    /// Grow every stored row to `columns`. Used by the no-reflow column
    /// grow fast path. Within the pages' stride only the cells it adds are
    /// written; past it the rows move to pages with some room to spare, so a
    /// window dragged a column at a time doesn't move them every step.
    #[inline]
    pub fn grow_all_rows(&mut self, columns: usize)
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        let old = self.columns();
        if columns <= old {
            return;
        }
        if columns > self.pages.stride() {
            self.rewidth(columns, columns + columns / 8, |hdr, old, new, _| {
                new[..old.len()].clone_from_slice(old);
                Self::grow_row(hdr, old.len(), new)
            });
            return;
        }
        self.pages.set_width(columns);
        for i in 0..self.hdrs.len() {
            let hdr = self.hdrs[i];
            if hdr.loc() != NO_LOC {
                let cells = self.pages.cells_mut(hdr.loc());
                Self::grow_row(hdr, old, cells);
            }
        }
    }

    /// Write the cells past `old` of a row grown: defaults, or the row's
    /// trailing fill repeated.
    #[inline]
    fn grow_row(hdr: RowHdr, old: usize, cells: &mut [T]) -> RowHdr
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        if hdr.fill_tail() && old > 0 && super::view::ends_with_fill(&cells[..old]) {
            let fill = cells[old - 1].clone();
            cells[old..].fill(fill);
        } else {
            cells[old..].fill_with(T::default);
        }
        hdr
    }

    /// Truncate every stored row to `columns`. Used by the no-reflow column
    /// shrink fast path, where the caller has verified no row has content
    /// beyond `columns`. The cells stay where they are (the pages' stride
    /// keeps its room for a grow), unless the rows would take less than half
    /// the pages' memory.
    #[inline]
    pub fn shrink_all_rows(&mut self, columns: usize)
    where
        T: Clone + Default,
    {
        if columns >= self.columns() {
            return;
        }
        let shrunk = |mut hdr: RowHdr| {
            hdr.or_fill_tail(hdr.occ() >= columns);
            hdr.set_occ(std::cmp::min(hdr.occ(), columns));
            hdr.set_dirty(true);
            hdr
        };
        if columns * 2 < self.pages.stride() {
            self.rewidth(columns, columns, |hdr, old, new, marks| {
                new.clone_from_slice(&old[..columns]);
                if let Some(marks) = marks {
                    marks.truncate(columns);
                }
                shrunk(hdr)
            });
            return;
        }
        self.pages.set_width(columns);
        for hdr in &mut self.hdrs {
            if hdr.loc() == NO_LOC {
                continue;
            }
            if hdr.has_marks() {
                if let Some(marks) = self.marks.get_mut(hdr.loc()) {
                    marks.truncate(columns);
                }
            }
            *hdr = shrunk(*hdr);
        }
    }

    /// Swap two lines' rows: their headers (the cells stay where they are).
    #[inline]
    pub fn swap(&mut self, a: Line, b: Line) {
        let a = self.compute_index(a);
        let b = self.compute_index(b);
        self.hdrs.swap(a, b);
    }

    /// Rotate the grid, moving all lines up/down in history.
    #[inline]
    pub fn rotate(&mut self, count: isize)
    where
        T: Default,
    {
        debug_assert!(count.unsigned_abs() <= self.hdrs.len());

        let len = self.hdrs.len();
        self.zero = (self.zero as isize + count + len as isize) as usize % len;
        self.ensure_entrants(count);
    }

    /// Rotate all existing lines down in history.
    #[inline]
    pub fn rotate_down(&mut self, count: usize)
    where
        T: Default,
    {
        self.rotate(count as isize);
    }

    /// Replace every row: `rows` (all `columns` wide, as the first is) are
    /// the storage's, oldest first.
    #[inline]
    pub fn replace_inner(&mut self, rows: Vec<Row<T>>)
    where
        T: Clone + Default,
    {
        let columns = rows.first().map_or(self.columns(), Row::len);
        let mut pages = Pages::new(columns, self.pages.pool().clone());
        let mut marks = MarksTable::default();
        let mut hdrs = Vec::with_capacity(rows.len());
        for row in rows {
            debug_assert_eq!(row.inner.len(), columns, "rows of one width");
            let loc = if row.inner.len() == columns {
                pages.alloc_copy(&row.inner)
            } else {
                // Not the width of the others: padded or cut to it.
                let mut cells = row.inner.clone();
                cells.resize_with(columns, T::default);
                pages.alloc_copy(&cells)
            };
            let mut hdr = row.hdr;
            hdr.set_loc(loc);
            let row_marks = row.marks().clone();
            hdr.set_has_marks(!row_marks.is_empty());
            if !row_marks.is_empty() {
                marks.insert(loc, row_marks);
            }
            hdrs.push(hdr);
        }
        pages.seal();
        self.len = hdrs.len();
        self.hdrs = hdrs;
        self.pages = pages;
        self.marks = marks;
        self.zero = 0;
    }

    /// Remove all rows from storage, oldest first.
    #[inline]
    pub fn take_all(&mut self) -> Vec<Row<T>>
    where
        T: Clone + Default,
    {
        self.truncate();

        let hdrs = mem::take(&mut self.hdrs);
        let mut marks = mem::take(&mut self.marks);
        let rows = hdrs
            .iter()
            .map(|&hdr| {
                let mut row = Row::with_cells(self.cells_of(hdr).to_vec());
                row.hdr = hdr;
                row.hdr.set_loc(NO_LOC);
                if hdr.has_marks() {
                    row.set_marks(marks.remove(hdr.loc()).unwrap_or_default());
                }
                row
            })
            .collect();
        self.len = 0;
        self.pages = Pages::new(self.pages.width(), self.pages.pool().clone());
        rows
    }

    /// Compute actual index in underlying storage given the requested index.
    #[inline]
    fn compute_index(&self, requested: Line) -> usize {
        debug_assert!(requested.0 < self.visible_lines as i32);

        let positive = -(requested - self.visible_lines).0 as usize - 1;

        debug_assert!(positive < self.len);

        let zeroed = self.zero + positive;

        // Use if/else instead of remainder here to improve performance.
        //
        // Requires `zeroed` to be smaller than `self.hdrs.len() * 2`,
        // but both `self.zero` and `requested` are always smaller than `self.hdrs.len()`.
        if zeroed >= self.hdrs.len() {
            zeroed - self.hdrs.len()
        } else {
            zeroed
        }
    }

    /// Rotate the ringbuffer to reset `self.zero` back to index `0`.
    #[inline]
    fn rezero(&mut self) {
        if self.zero == 0 {
            return;
        }

        self.hdrs.rotate_left(self.zero);
        self.zero = 0;
    }
}

/// A column reflow in progress, streaming like Ghostty's: rows come out of
/// the old pages one at a time (`take_src`, oldest first) and go into new
/// pages as they are finished (`push`), so a source page's mapping is back
/// with the pool, for a new page to take, as soon as its last row is read,
/// and nothing holds the whole history as owned rows. The newest `window`
/// rows stay owned until the end, for the reflow's edits to the bottom of
/// the buffer.
pub(crate) struct Reflow<T> {
    src_hdrs: Vec<RowHdr>,
    src_marks: MarksTable,
    src_pages: Pages<T>,
    dst: Pages<T>,
    dst_marks: MarksTable,
    /// Finished rows' headers, in the order pushed (oldest first).
    dst_hdrs: Vec<RowHdr>,
    pending: std::collections::VecDeque<Row<T>>,
    /// Cell buffers of rows that are done with, for `take_src` to fill
    /// again: a reflow of a long history allocates a handful, not one a row.
    spare: Vec<Vec<T>>,
    window: usize,
    columns: usize,
}

/// Cell buffers a reflow keeps for reuse (more than the window of rows it
/// holds at once is never asked for).
const SPARE_ROWS: usize = 64;

impl<T> Reflow<T> {
    /// Rows left to take.
    pub(crate) fn src_len(&self) -> usize {
        self.src_hdrs.len()
    }

    /// The `i`th source row (0 is the bottom line), still there.
    pub(crate) fn src_row(&self, i: usize) -> RowRef<'_, T> {
        let hdr = self.src_hdrs[i];
        RowRef {
            hdr,
            cells: self.src_pages.cells(hdr.loc()),
            marks: if hdr.has_marks() {
                self.src_marks.get(hdr.loc()).unwrap_or(&NO_MARKS)
            } else {
                &NO_MARKS
            },
        }
    }

    /// Rows pushed so far.
    pub(crate) fn len(&self) -> usize {
        self.dst_hdrs.len() + self.pending.len()
    }

    pub(crate) fn last(&self) -> Option<&Row<T>> {
        self.pending.back()
    }

    pub(crate) fn last_mut(&mut self) -> Option<&mut Row<T>> {
        self.pending.back_mut()
    }

    /// Take the newest row back (of those within the window).
    pub(crate) fn pop(&mut self) -> Option<Row<T>> {
        self.pending.pop_back()
    }

    /// Forget the newest `n` rows (within the window).
    pub(crate) fn drop_newest(&mut self, n: usize) {
        let keep = self.pending.len().saturating_sub(n);
        self.pending.truncate(keep);
    }

    /// How many of the newest rows (within the window) are clear, in a run.
    pub(crate) fn clear_newest(&self) -> usize
    where
        T: GridSquare,
    {
        self.pending
            .iter()
            .rev()
            .take_while(|row| row.is_clear())
            .count()
    }
}

impl<T: Clone + Default + PartialEq + GridSquare> Reflow<T> {
    /// Take the `i`th source row (0 is the bottom line) out of its page.
    pub(crate) fn take_src(&mut self, i: usize) -> Row<T> {
        let hdr = self.src_hdrs[i];
        let loc = hdr.loc();
        let cells = self.src_pages.cells(loc);
        // Room for the cells a merge brings, so appending doesn't move them.
        let want = self.columns.max(cells.len());
        let mut inner = match self.spare.pop() {
            Some(mut v) => {
                v.reserve(want);
                v
            }
            None => Vec::with_capacity(want),
        };
        inner.extend_from_slice(cells);
        let mut row = Row::with_cells(inner);
        row.hdr = hdr;
        row.hdr.set_loc(NO_LOC);
        if hdr.has_marks() {
            row.set_marks(self.src_marks.remove(loc).unwrap_or_default());
        }
        self.src_pages.release_unscrubbed(loc);
        row
    }

    /// Add a row at the newest end.
    pub(crate) fn push(&mut self, row: Row<T>) {
        self.pending.push_back(row);
        if self.pending.len() > self.window {
            if let Some(row) = self.pending.pop_front() {
                self.commit(row);
            }
        }
    }

    /// A row that's done with (merged into another): its buffer is reused.
    pub(crate) fn recycle(&mut self, row: Row<T>) {
        self.keep(row.inner);
    }

    fn keep(&mut self, mut inner: Vec<T>) {
        if self.spare.len() < SPARE_ROWS {
            inner.clear();
            self.spare.push(inner);
        }
    }

    /// Write a finished row into the new pages.
    fn commit(&mut self, mut row: Row<T>) {
        if row.len() < self.columns {
            row.grow(self.columns);
        }
        row.inner.truncate(self.columns);
        let loc = self.dst.alloc_copy(&row.inner);
        let mut hdr = row.hdr;
        hdr.set_loc(loc);
        let marks = mem::take(row.marks_mut());
        hdr.set_has_marks(!marks.is_empty());
        if !marks.is_empty() {
            self.dst_marks.insert(loc, marks);
        }
        self.dst_hdrs.push(hdr);
        self.keep(row.inner);
    }
}

impl<T: Clone + Default + PartialEq + GridSquare> Storage<T> {
    /// Start reflowing every row to `columns` (see [`Reflow`]). The storage
    /// is empty until [`Self::finish_reflow`]. `window` is how many of the
    /// newest rows the reflow may still change.
    pub(crate) fn begin_reflow(&mut self, columns: usize, window: usize) -> Reflow<T> {
        self.truncate();
        let stride = {
            let old = self.pages.stride();
            // The same size as the pages being read, if the rows fit: their
            // mappings are the new pages' as they free up.
            if columns > old {
                columns + columns / 8
            } else if columns * 2 >= old {
                old
            } else {
                columns
            }
        };
        let pool = self.pages.pool().clone();
        let src_pages = mem::replace(&mut self.pages, Pages::new(columns, pool.clone()));
        let src_hdrs = mem::take(&mut self.hdrs);
        let src_marks = mem::take(&mut self.marks);
        self.len = 0;
        self.zero = 0;
        Reflow {
            src_hdrs,
            src_marks,
            src_pages,
            dst: Pages::with_stride(columns, stride, pool),
            dst_marks: MarksTable::default(),
            dst_hdrs: Vec::new(),
            pending: std::collections::VecDeque::new(),
            spare: Vec::new(),
            window,
            columns,
        }
    }

    /// The reflow's rows are the storage's: oldest rows past `cap` (if
    /// any) are dropped.
    pub(crate) fn finish_reflow(&mut self, mut r: Reflow<T>, cap: Option<usize>) {
        while let Some(row) = r.pending.pop_front() {
            r.commit(row);
        }
        r.dst.seal();
        // Raw order is the bottom line first: the newest row.
        r.dst_hdrs.reverse();
        self.len = r.dst_hdrs.len();
        self.hdrs = r.dst_hdrs;
        self.pages = r.dst;
        self.marks = r.dst_marks;
        self.zero = 0;
        if let Some(cap) = cap {
            self.len = self.len.min(cap);
            self.truncate();
        }
    }
}

impl<T> Storage<T> {
    /// The row to read: its header, cells and marks (a compressed row's
    /// cells are read from its block).
    #[inline]
    pub fn row(&self, line: Line) -> RowRef<'_, T> {
        let hdr = self.hdrs[self.compute_index(line)];
        RowRef {
            hdr,
            cells: self.pages.cells(hdr.loc()),
            marks: self.marks_of(hdr),
        }
    }

    /// Replace the row at `line` (tests).
    #[cfg(test)]
    pub(crate) fn set_row(&mut self, line: Line, row: Row<T>)
    where
        T: Clone,
    {
        let index = self.compute_index(line);
        let loc = self.hdrs[index].loc();
        self.pages.cells_mut(loc).clone_from_slice(&row.inner);
        let mut hdr = row.hdr;
        hdr.set_loc(loc);
        hdr.set_has_marks(!row.marks().is_empty());
        self.marks.remove(loc);
        if !row.marks().is_empty() {
            self.marks.insert(loc, row.marks().clone());
        }
        self.hdrs[index] = hdr;
    }

    /// A storage over `rows` in raw ring order (tests).
    #[cfg(test)]
    pub(crate) fn from_rows(
        rows: Vec<Row<T>>,
        zero: usize,
        visible_lines: usize,
        len: usize,
    ) -> Storage<T>
    where
        T: Clone + Default,
    {
        let mut storage =
            Storage::with_pool(0, rows.first().map_or(0, Row::len), Pool::default());
        storage.replace_inner(rows);
        storage.zero = zero;
        storage.visible_lines = visible_lines;
        storage.len = len;
        storage
    }

    /// The row at `line` as a `Row` of its own (tests).
    #[cfg(test)]
    pub(crate) fn row_owned(&self, line: Line) -> Row<T>
    where
        T: Clone + Default,
    {
        Row::from_ref(self.row(line))
    }

    /// The row's header, without touching its cells (a compressed row
    /// stays compressed).
    #[inline]
    pub fn hdr(&self, line: Line) -> RowHdr {
        self.hdrs[self.compute_index(line)]
    }

    /// The row's header to change, without touching its cells.
    #[inline]
    pub fn hdr_mut(&mut self, line: Line) -> &mut RowHdr {
        let index = self.compute_index(line);
        &mut self.hdrs[index]
    }
}

impl<T> Storage<T> {
    /// The row to write; a compressed one's page is made live first.
    #[inline]
    pub fn row_mut(&mut self, line: Line) -> RowMut<'_, T> {
        let index = self.compute_index(line);
        self.row_mut_at(index)
    }

    #[inline]
    fn row_mut_at(&mut self, index: usize) -> RowMut<'_, T> {
        let hdr = &mut self.hdrs[index];
        let loc = hdr.loc();
        RowMut {
            cells: self.pages.cells_mut(loc),
            marks: MarksMut::Table {
                map: &mut self.marks,
                loc,
            },
            hdr,
        }
    }

    /// The cell to write: the row's header follows (`occ`, the dirty bit).
    #[inline]
    pub fn cell_mut(&mut self, line: Line, column: Column) -> &mut T {
        let index = self.compute_index(line);
        let hdr = &mut self.hdrs[index];
        let cells = self.pages.cells_mut(hdr.loc());
        hdr.touch(cells.len(), Some(column.0 + 1));
        &mut cells[column.0]
    }
}

impl<T> Index<Line> for Storage<T> {
    type Output = RowCells<T>;

    /// The row's cells, a compressed row read from its block.
    #[inline]
    fn index(&self, index: Line) -> &RowCells<T> {
        let hdr = self.hdrs[self.compute_index(index)];
        RowCells::new(self.pages.cells(hdr.loc()))
    }
}

impl<T> IndexMut<Line> for Storage<T> {
    /// The row's cells to change, a compressed row's page made live first.
    /// The header takes the whole row as written (`occ` the width, the
    /// dirty bit): a write that keeps `occ` precise goes through
    /// [`Self::row_mut`] or [`Self::cell_mut`].
    #[inline]
    fn index_mut(&mut self, index: Line) -> &mut RowCells<T> {
        let index = self.compute_index(index);
        let hdr = &mut self.hdrs[index];
        let cells = self.pages.cells_mut(hdr.loc());
        hdr.touch(cells.len(), None);
        RowCells::new_mut(cells)
    }
}

impl<T: Clone + Default> Storage<T> {
    /// The row to overwrite whole: a compressed one comes back blank (its
    /// width kept) instead of decoded: it gives its slot up (its page dies
    /// with its last row) for one of the page being filled.
    #[inline]
    pub fn row_mut_discard(&mut self, line: Line) -> RowMut<'_, T> {
        let index = self.compute_index(line);
        let loc = self.hdrs[index].loc();
        if self.pages.is_packed(loc) {
            self.discard_packed(index);
        }
        self.row_mut_at(index)
    }

    #[cold]
    #[inline(never)]
    fn discard_packed(&mut self, index: usize) {
        let hdr = self.hdrs[index];
        self.release(hdr);
        let hdr = &mut self.hdrs[index];
        hdr.set_loc(self.pages.alloc());
        hdr.set_has_marks(false);
        hdr.set_dirty(true);
    }

    /// Make every compressed row plain again (before a column resize,
    /// which rewrites every row).
    pub fn decompress_all(&mut self) {
        // The spare rows past `len` are dropped first (as `take_all`
        // would do): decoding them would be wasted.
        self.truncate();
        self.pages.restore_all();
    }
}

impl Storage<Square> {
    /// The raw index of the row `positive` rows up from the bottom line,
    /// past the lines in use too (the ring's spare rows, which keep rows
    /// that left the history for a later grow to show again).
    #[inline]
    fn ring_index(&self, positive: usize) -> usize {
        (self.zero + positive) % self.hdrs.len()
    }

    /// Compress the pages whose rows are all in the history from `newest`
    /// rows up from the bottom line to the top of the ring (the oldest
    /// history, then the spare rows), oldest first, at most `max_blocks`
    /// new blocks (`None`: no limit); a page decoded by reads is encoded
    /// again, dropping its copy. The page rows are still being added to
    /// waits until it's full. Returns whether pages were left plain for
    /// the limit.
    pub(crate) fn compress_from(
        &mut self,
        newest: usize,
        max_blocks: Option<usize>,
    ) -> bool {
        let more = self.compress_pages(newest, max_blocks);
        // Idle (this is the embedder's pass): nothing decoded for a read is
        // kept resident for the next one.
        self.pages.pool().settle();
        more
    }

    fn compress_pages(&mut self, newest: usize, max_blocks: Option<usize>) -> bool {
        let top = self.hdrs.len();
        if newest >= top {
            return false;
        }
        // The history, oldest first: the k-th row's raw index.
        let count = top - newest;
        let order = |k: usize| (self.zero + top - 1 - k) % top;

        // Rows of the history in each page, and the pages as the oldest
        // row of each comes.
        let mut hist = vec![0u16; self.pages.pages().len()];
        let mut pages = Vec::new();
        for k in 0..count {
            let loc = self.hdrs[order(k)].loc();
            if loc == NO_LOC {
                continue;
            }
            let p = Pages::<Square>::page_of(loc);
            if hist[p] == 0 {
                pages.push(p);
            }
            hist[p] += 1;
        }
        // A pass in steps (while someone may be looking) keeps the decoded
        // pages of the history just above the viewport: what's drawn reads
        // a little past its top (a search's matches running into it), and
        // dropped it would be decoded again by the next frame, and dropped
        // again.
        let mut protect = Vec::new();
        if max_blocks.is_some() {
            for k in count.saturating_sub(BLOCK_ROWS)..count {
                let loc = self.hdrs[order(k)].loc();
                if loc != NO_LOC {
                    protect.push(Pages::<Square>::page_of(loc));
                }
            }
        }

        let filling = self.pages.filling();
        let mut made = 0;
        for p in pages {
            let page = &self.pages.pages()[p];
            // Only pages the history owns whole, and not the one still
            // being filled.
            if page.live != hist[p] || Some(p) == filling {
                continue;
            }
            let pool = self.pages.pool();
            let block = match &page.state {
                PageState::Live(buf) => compress::encode(buf.as_slice(), pool),
                PageState::Packed(block)
                    if block.is_decoded() && !protect.contains(&p) =>
                {
                    compress::encode(block.cells(), pool)
                }
                _ => continue,
            };
            if max_blocks.is_some_and(|max| made >= max) {
                return true;
            }
            self.pages.page_mut(p).state = PageState::Packed(Arc::new(block));
            made += 1;
        }
        false
    }

    /// What the rows from `newest` up to the top of the ring take,
    /// compressed and not.
    pub(crate) fn memory_from(&self, newest: usize) -> HistoryMemory {
        let mut m = HistoryMemory::default();
        let mut seen: rustc_hash::FxHashSet<usize> = Default::default();
        for p in newest..self.hdrs.len() {
            let loc = self.hdrs[self.ring_index(p)].loc();
            // Headroom rows hold nothing yet.
            if loc == NO_LOC {
                continue;
            }
            let page = Pages::<Square>::page_of(loc);
            match &self.pages.pages()[page].state {
                PageState::Live(_) => m.plain_rows += 1,
                PageState::Packed(block) => {
                    m.compressed_rows += 1;
                    if seen.insert(page) {
                        m.decoded_bytes += block.decoded_bytes();
                        m.compressed_bytes += block.encoded_bytes();
                    }
                }
                PageState::Free => {}
            }
        }
        m
    }

    /// Whether any page is compressed.
    #[cfg(test)]
    pub(crate) fn any_compressed(&self) -> bool {
        self.pages
            .pages()
            .iter()
            .any(|p| matches!(p.state, PageState::Packed(_)))
    }

    /// Whether the row at `line` is in a compressed page.
    #[cfg(test)]
    pub(crate) fn is_compressed(&self, line: Line) -> bool {
        self.pages.is_packed(self.hdr(line).loc())
    }
}

#[cfg(test)]
mod tests {
    use crate::crosswords::grid::pages::{live_pages, PageState, NO_LOC, PAGE_ROWS};
    use crate::crosswords::grid::row::Row;
    use crate::crosswords::grid::storage::{Storage, MAX_CACHE_SIZE};
    use crate::crosswords::{Column, Line};

    #[test]
    fn with_capacity() {
        let storage = Storage::<char>::with_capacity(3, 1);

        assert_eq!(storage.hdrs.len(), 3);
        assert_eq!(storage.len, 3);
        assert_eq!(storage.zero, 0);
        assert_eq!(storage.visible_lines, 3);
    }

    #[test]
    fn indexing() {
        let mut storage = Storage::<char>::with_capacity(3, 1);

        storage.set_row(Line(0), filled_row('0'));
        storage.set_row(Line(1), filled_row('1'));
        storage.set_row(Line(2), filled_row('2'));

        storage.zero += 1;

        assert_eq!(storage.row_owned(Line(0)), filled_row('2'));
        assert_eq!(storage.row_owned(Line(1)), filled_row('0'));
        assert_eq!(storage.row_owned(Line(2)), filled_row('1'));
    }

    #[test]
    #[should_panic]
    #[cfg(debug_assertions)]
    fn indexing_above_inner_len() {
        let storage = Storage::<char>::with_capacity(1, 1);
        let _ = &storage[Line(-1)];
    }

    #[test]
    fn rotate() {
        let mut storage = Storage::<char>::with_capacity(3, 1);
        storage.rotate(2);
        assert_eq!(storage.zero, 2);
        storage.shrink_lines(2);
        assert_eq!(storage.len, 1);
        assert_eq!(storage.hdrs.len(), 3);
        assert_eq!(storage.zero, 2);
    }

    /// Grow the buffer one line at the end of the buffer.
    ///
    /// Before:
    ///   0: 0 <- Zero
    ///   1: 1
    ///   2: -
    /// After:
    ///   0: 0 <- Zero
    ///   1: 1
    ///   2: -
    ///   3: \0
    ///   ...
    ///   MAX_CACHE_SIZE: \0
    #[test]
    fn grow_after_zero() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('0'), filled_row('1'), filled_row('-')],
            0,
            3,
            3,
        );

        // Grow buffer.
        storage.grow_visible_lines(4);

        // Make sure the result is correct.
        let mut expected = Expected {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('-')],
            zero: 0,
            visible_lines: 4,
            len: 4,
        };
        // Resize grows by exactly one line now (no scrollback over-alloc).
        expected.inner.push(filled_row('\0'));

        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(in_ring_order(&storage), expected.inner);
        assert_eq!(storage.len, expected.len);
    }

    /// Grow the buffer one line at the start of the buffer.
    ///
    /// Before:
    ///   0: -
    ///   1: 0 <- Zero
    ///   2: 1
    /// After:
    ///   0: 0 <- Zero
    ///   1: 1
    ///   2: -
    ///   3: \0
    ///   ...
    ///   MAX_CACHE_SIZE: \0
    #[test]
    fn grow_before_zero() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('-'), filled_row('0'), filled_row('1')],
            1,
            3,
            3,
        );

        // Grow buffer.
        storage.grow_visible_lines(4);

        // Make sure the result is correct.
        let mut expected = Expected {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('-')],
            zero: 0,
            visible_lines: 4,
            len: 4,
        };
        // Resize grows by exactly one line now (no scrollback over-alloc).
        expected.inner.push(filled_row('\0'));

        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(in_ring_order(&storage), expected.inner);
        assert_eq!(storage.len, expected.len);
    }

    /// Shrink the buffer one line at the start of the buffer.
    ///
    /// Before:
    ///   0: 2
    ///   1: 0 <- Zero
    ///   2: 1
    /// After:
    ///   0: 2 <- Hidden
    ///   0: 0 <- Zero
    ///   1: 1
    #[test]
    fn shrink_before_zero() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('2'), filled_row('0'), filled_row('1')],
            1,
            3,
            3,
        );

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Expected {
            inner: vec![filled_row('2'), filled_row('0'), filled_row('1')],
            zero: 1,
            visible_lines: 2,
            len: 2,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(raw_rows(&storage), expected.inner);
        assert_eq!(storage.zero, expected.zero);
        assert_eq!(storage.len, expected.len);
    }

    /// Shrink the buffer one line at the end of the buffer.
    ///
    /// Before:
    ///   0: 0 <- Zero
    ///   1: 1
    ///   2: 2
    /// After:
    ///   0: 0 <- Zero
    ///   1: 1
    ///   2: 2 <- Hidden
    #[test]
    fn shrink_after_zero() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('0'), filled_row('1'), filled_row('2')],
            0,
            3,
            3,
        );

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Expected {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('2')],
            zero: 0,
            visible_lines: 2,
            len: 2,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(raw_rows(&storage), expected.inner);
        assert_eq!(storage.zero, expected.zero);
        assert_eq!(storage.len, expected.len);
    }

    /// Shrink the buffer at the start and end of the buffer.
    ///
    /// Before:
    ///   0: 4
    ///   1: 5
    ///   2: 0 <- Zero
    ///   3: 1
    ///   4: 2
    ///   5: 3
    /// After:
    ///   0: 4 <- Hidden
    ///   1: 5 <- Hidden
    ///   2: 0 <- Zero
    ///   3: 1
    ///   4: 2 <- Hidden
    ///   5: 3 <- Hidden
    #[test]
    fn shrink_before_and_after_zero() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            2,
            6,
            6,
        );

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Expected {
            inner: vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            zero: 2,
            visible_lines: 2,
            len: 2,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(raw_rows(&storage), expected.inner);
        assert_eq!(storage.zero, expected.zero);
        assert_eq!(storage.len, expected.len);
    }

    /// Check that when truncating all hidden lines are removed from the raw buffer.
    ///
    /// Before:
    ///   0: 4 <- Hidden
    ///   1: 5 <- Hidden
    ///   2: 0 <- Zero
    ///   3: 1
    ///   4: 2 <- Hidden
    ///   5: 3 <- Hidden
    /// After:
    ///   0: 0 <- Zero
    ///   1: 1
    #[test]
    fn truncate_invisible_lines() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            2,
            1,
            2,
        );

        // Truncate buffer.
        storage.truncate();

        // Make sure the result is correct.
        let expected = Expected {
            inner: vec![filled_row('0'), filled_row('1')],
            zero: 0,
            visible_lines: 1,
            len: 2,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(raw_rows(&storage), expected.inner);
        assert_eq!(storage.zero, expected.zero);
        assert_eq!(storage.len, expected.len);
    }

    /// Truncate buffer only at the beginning.
    ///
    /// Before:
    ///   0: 1
    ///   1: 2 <- Hidden
    ///   2: 0 <- Zero
    /// After:
    ///   0: 1
    ///   0: 0 <- Zero
    #[test]
    fn truncate_invisible_lines_beginning() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('1'), filled_row('2'), filled_row('0')],
            2,
            1,
            2,
        );

        // Truncate buffer.
        storage.truncate();

        // Make sure the result is correct.
        let expected = Expected {
            inner: vec![filled_row('0'), filled_row('1')],
            zero: 0,
            visible_lines: 1,
            len: 2,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(raw_rows(&storage), expected.inner);
        assert_eq!(storage.zero, expected.zero);
        assert_eq!(storage.len, expected.len);
    }

    /// First shrink the buffer and then grow it again.
    ///
    /// Before:
    ///   0: 4
    ///   1: 5
    ///   2: 0 <- Zero
    ///   3: 1
    ///   4: 2
    ///   5: 3
    /// After Shrinking:
    ///   0: 4 <- Hidden
    ///   1: 5 <- Hidden
    ///   2: 0 <- Zero
    ///   3: 1
    ///   4: 2
    ///   5: 3 <- Hidden
    /// After Growing:
    ///   0: 4
    ///   1: 5
    ///   2: -
    ///   3: 0 <- Zero
    ///   4: 1
    ///   5: 2
    ///   6: 3
    #[test]
    fn shrink_then_grow() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            2,
            0,
            6,
        );

        // Shrink buffer.
        storage.shrink_lines(3);

        // Make sure the result after shrinking is correct.
        let shrinking_expected = Expected {
            inner: vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            zero: 2,
            visible_lines: 0,
            len: 3,
        };
        assert_eq!(raw_rows(&storage), shrinking_expected.inner);
        assert_eq!(storage.zero, shrinking_expected.zero);
        assert_eq!(storage.len, shrinking_expected.len);

        // Grow buffer.
        storage.initialize(1, 1);

        // Make sure the previously freed elements are reused.
        let growing_expected = Expected {
            inner: vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            zero: 2,
            visible_lines: 0,
            len: 4,
        };

        assert_eq!(raw_rows(&storage), growing_expected.inner);
        assert_eq!(storage.zero, growing_expected.zero);
        assert_eq!(storage.len, growing_expected.len);
    }

    #[test]
    fn initialize() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage::from_rows(
            vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            2,
            0,
            6,
        );

        // Initialize additional lines.
        let init_size = 3;
        storage.initialize(init_size, 1);

        // Generate expected grid.
        let mut expected_inner = vec![
            filled_row('0'),
            filled_row('1'),
            filled_row('2'),
            filled_row('3'),
            filled_row('4'),
            filled_row('5'),
        ];
        let expected_init_size = std::cmp::max(init_size, MAX_CACHE_SIZE);
        // The rows now in use have cells; the headroom has none.
        expected_inner.append(&mut vec![filled_row('\0'); init_size]);
        expected_inner.append(&mut vec![Row::default(); expected_init_size - init_size]);
        let expected_storage = Expected {
            inner: expected_inner,
            zero: 0,
            visible_lines: 0,
            len: 9,
        };

        assert_eq!(storage.len, expected_storage.len);
        assert_eq!(in_ring_order(&storage), expected_storage.inner);
    }

    #[test]
    fn initialize_with_square() {
        use crate::crosswords::Square;

        // Setup storage area.
        let mut storage: Storage<Square> = Storage::from_rows(
            vec![
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
            ],
            2,
            25,
            6,
        );

        // Initialize additional lines.
        let init_size = 5;
        storage.initialize(init_size, 1);

        // Generate expected grid.
        let expected_inner: Vec<Row<Square>> = vec![
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
        ];
        let expected_storage = Expected {
            inner: expected_inner,
            zero: 0,
            visible_lines: 25,
            len: 11,
        };

        assert_eq!(storage.len, expected_storage.len);
        assert_eq!(storage.visible_lines, expected_storage.visible_lines);
        assert!(storage.hdrs.len() >= storage.len);
    }

    #[test]
    fn rotate_wrap_zero() {
        let mut storage: Storage<char> = Storage::from_rows(
            vec![filled_row('-'), filled_row('-'), filled_row('-')],
            2,
            0,
            3,
        );

        storage.rotate(2);

        assert!(storage.zero < storage.hdrs.len());
    }

    /// The ring's headroom has no cells until its rows are in use, and a
    /// grid scrolling through all of it never meets one without.
    #[test]
    fn headroom_rows_get_cells_when_they_come_into_use() {
        let mut storage: Storage<crate::crosswords::square::Square> =
            Storage::with_capacity(3, 4);
        storage.initialize(1, 4);
        let empty = |s: &Storage<crate::crosswords::square::Square>| {
            s.hdrs.iter().filter(|h| h.loc() == NO_LOC).count()
        };
        assert_eq!(storage.len, 4);
        assert_eq!(empty(&storage), MAX_CACHE_SIZE - 1);
        // Scroll past all the headroom, one line at a time.
        for _ in 0..3 * MAX_CACHE_SIZE {
            storage.initialize(1, 4);
            storage.rotate(-1);
            let bottom = storage.compute_index(Line(2));
            assert_eq!(storage.cells_of(storage.hdrs[bottom]).len(), 4);
        }
        // The lines in use all have their cells.
        for i in 0..storage.len {
            let hdr = storage.hdrs[(storage.zero + i) % storage.hdrs.len()];
            assert_eq!(storage.cells_of(hdr).len(), 4, "row {i}");
        }
    }

    /// What a storage should come to (the parts the ring tests compare).
    struct Expected<T> {
        inner: Vec<Row<T>>,
        zero: usize,
        visible_lines: usize,
        len: usize,
    }

    /// The stored rows, in raw order: a headroom row has no cells.
    fn raw_rows<T: Clone + Default>(s: &Storage<T>) -> Vec<Row<T>> {
        s.hdrs
            .iter()
            .map(|&hdr| {
                let mut row = Row::default();
                row.inner = s.cells_of(hdr).to_vec();
                row
            })
            .collect()
    }

    /// The rows in ring order, from `zero`: growing the ring may leave
    /// `zero` anywhere, the order is what matters.
    fn in_ring_order<T: Clone + Default>(s: &Storage<T>) -> Vec<Row<T>> {
        let rows = raw_rows(s);
        let n = rows.len();
        (0..n).map(|i| rows[(s.zero + i) % n].clone()).collect()
    }

    fn filled_row(content: char) -> Row<char> {
        let mut row = Row::new(1);
        row[Column(0)] = content;
        row
    }

    // Rows truncated off the ring give their slots back: the pages they
    // filled go to the OS (or the pool) with the last of them, and a later
    // growth gets blank cells at the current width.
    #[test]
    fn truncated_rows_give_their_pages_back() {
        let before = live_pages();
        let mut storage = Storage::<char>::with_capacity(3, 2);
        storage.initialize(1500, 2);
        assert_eq!(storage.len, 1503);
        assert_eq!(storage.hdrs.len(), 1503);
        let pages_for_1503 = live_pages() - before;
        assert_eq!(pages_for_1503, 1503usize.div_ceil(PAGE_ROWS));

        // Shrinking far enough past the cache headroom truncates the
        // ring: the rows past `len` give up their cells.
        storage.shrink_lines(1200);
        assert_eq!(storage.len, 303);
        assert_eq!(storage.hdrs.len(), 303);
        assert_eq!(live_pages() - before, 303usize.div_ceil(PAGE_ROWS));

        // Growing again: the row that comes into use gets blank cells;
        // the headroom rows get theirs when they come into use.
        storage.initialize(1, 2);
        assert_eq!(storage.len, 304);
        assert_eq!(storage.hdrs.len(), 303 + MAX_CACHE_SIZE);
        let used = storage.hdrs[303];
        assert_ne!(used.loc(), NO_LOC);
        assert_eq!(storage.cells_of(used), &[char::default(); 2]);
        assert_eq!(used.occ(), 0);
        for hdr in &storage.hdrs[304..] {
            assert_eq!(hdr.loc(), NO_LOC, "headroom has no cells yet");
            assert_eq!(hdr.occ(), 0);
        }
        drop(storage);
        assert_eq!(live_pages(), before, "every page went with its storage");
    }

    // Writing a row of a compressed page makes the whole page live; a row
    // overwritten whole gives its slot up instead (the page goes with its
    // last row) and nothing is decoded. The other rows read as they were.
    #[test]
    fn discarding_a_row_of_a_compressed_page_decodes_nothing() {
        use crate::crosswords::grid::compress::DECODES;
        use crate::crosswords::square::Square;
        let mut storage = Storage::<Square>::with_capacity(2, 3);
        storage.initialize(PAGE_ROWS * 3, 3);
        let tag = |n: usize| Square::from_char((b'a' + (n % 26) as u8) as char);
        // The row `n` up from the bottom line: the first page has the
        // screen in it, the next two are all history, the last is filling.
        let at = |n: usize| Line(1 - n as i32);
        for n in 0..storage.len {
            *storage.cell_mut(at(n), Column(0)) = tag(n);
        }
        storage.compress_from(2, None);
        let packed = |s: &Storage<Square>| {
            s.pages
                .pages()
                .iter()
                .filter(|p| matches!(p.state, PageState::Packed(_)))
                .count()
        };
        assert_eq!(packed(&storage), 2, "the two history pages");
        assert!(!storage.is_compressed(at(0)), "the screen's page");
        assert!(
            !storage.is_compressed(at(3 * PAGE_ROWS)),
            "the page being filled"
        );

        // A row overwritten whole: no decode, a slot of its own.
        let first = PAGE_ROWS;
        let decodes = DECODES.with(|d| d.get());
        assert!(storage.is_compressed(at(first)));
        storage.row_mut_discard(at(first)).reset(&Square::default());
        assert_eq!(DECODES.with(|d| d.get()), decodes);
        assert!(!storage.is_compressed(at(first)), "it has a live slot now");
        assert_eq!(storage[at(first)][Column(0)], Square::default());
        assert_eq!(packed(&storage), 2, "the page stays compressed");

        // Its neighbour reads as it was (decoding the page), then is
        // written: the whole page is live again.
        assert_eq!(storage[at(first + 1)][Column(0)], tag(first + 1));
        assert!(DECODES.with(|d| d.get()) > decodes);
        *storage.cell_mut(at(first + 1), Column(1)) = tag(5);
        assert!(!storage.is_compressed(at(first + 1)));
        assert_eq!(packed(&storage), 1);
        assert_eq!(storage[at(first + 2)][Column(0)], tag(first + 2));
        assert_eq!(storage[at(first + 1)][Column(0)], tag(first + 1));

        // Discarding every row of the other page frees it, with no decode.
        let pages = live_pages();
        let second = 2 * PAGE_ROWS;
        let decodes = DECODES.with(|d| d.get());
        for n in second..second + PAGE_ROWS {
            storage.row_mut_discard(at(n)).reset(&Square::default());
        }
        assert_eq!(DECODES.with(|d| d.get()), decodes);
        assert_eq!(packed(&storage), 0);
        // (The discarded rows' new slots took a page of their own.)
        assert_eq!(live_pages(), pages + 1);
    }
}
