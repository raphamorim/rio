// grid/storage.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/storage.rs
// which is licensed under Apache 2.0 license.

use std::cmp::{max, PartialEq};
use std::mem;
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::ptr;
use std::slice;
use std::sync::Arc;

use super::buffer::Pool;
use super::compress::{self, Block, HistoryMemory, BLOCK_ROWS};
use super::marks::{Marks, MarksTable, NO_MARKS};
use super::pages::{
    PageState, Pages, INHERIT_DEPTH, INHERIT_MIN_PAGES, NO_LOC, PAGE_ROWS,
};
use super::row::RowHeader;
use super::view::{MarksMut, RowCells, RowMut, RowRef};
use super::{GridSquare, Row};
use crate::crosswords::square::Square;
use crate::crosswords::Column;
use crate::crosswords::Line;

/// Maximum number of buffered lines outside of the grid for performance optimization.
const MAX_CACHE_SIZE: usize = 1_000;

/// Where the cells of the row most recently reached for writing are: the
/// ring index it was found at and the address of its cells. Writing a line
/// is a run of accesses to one row (a cursor writing along a row, a row
/// recycled by a scroll then printed to), and each would otherwise walk
/// ring header, page table and page again; this keeps the walk to the
/// first, the way a cursor that keeps pointers to its row and cell does.
///
/// It's valid while the header at `index` keeps its cells location and the
/// page holding them keeps its buffer. Everything that can end that
/// (moving or replacing headers, freeing a slot, making a page packed or
/// replacing the pages) calls [`Storage::forget`]; in debug builds every
/// use is checked against the full walk.
struct RowMemo<T> {
    /// Ring index of the row, `usize::MAX` for none.
    index: usize,
    cells: *mut T,
}

impl<T> RowMemo<T> {
    const NONE: Self = RowMemo {
        index: usize::MAX,
        cells: std::ptr::null_mut(),
    };
}

// The pointer is into memory the storage owns and moves with it, and is
// only followed through `&mut Storage`.
unsafe impl<T: Send> Send for RowMemo<T> {}
unsafe impl<T: Sync> Sync for RowMemo<T> {}

// A copy has its own pages: it finds its rows again.
impl<T> Clone for RowMemo<T> {
    fn clone(&self) -> Self {
        Self::NONE
    }
}

impl<T> std::fmt::Debug for RowMemo<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RowMemo")
    }
}

/// A ring buffer for optimizing indexing and rotation.
///
/// The ring holds one [`RowHeader`] (eight bytes) per row; a row's cells are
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
    headers: Vec<RowHeader>,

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
    /// having to truncate the raw `headers` buffer.
    /// As long as `len` is bigger than `headers`, it is also possible to grow the scrollback buffer
    /// without any additional insertions.
    len: usize,

    /// The rows' cells.
    pages: Pages<T>,

    /// The row last found for writing (see [`RowMemo`]).
    memo: RowMemo<T>,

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
                let a = self.headers[(self.zero + p) % self.headers.len()];
                let b = other.headers[(other.zero + p) % other.headers.len()];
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
        let headers = (0..visible_lines)
            .map(|_| Self::header_at(pages.alloc()))
            .collect();

        Storage {
            headers,
            zero: 0,
            visible_lines,
            len: visible_lines,
            pages,
            memo: RowMemo::NONE,
            marks: MarksTable::default(),
        }
    }

    /// Drop the memo of the row last written (see [`RowMemo`]): to be called
    /// before anything that moves or replaces headers, gives a slot up, or
    /// changes the state of a page.
    #[inline(always)]
    fn forget(&mut self) {
        self.memo.index = usize::MAX;
    }

    /// A blank row's header, on the cells at `loc`.
    #[inline]
    fn header_at(loc: u32) -> RowHeader {
        let mut header = RowHeader::NEW;
        header.set_loc(loc);
        header
    }

    /// The cells a header points at (none for headroom).
    #[inline]
    fn cells_of(&self, header: RowHeader) -> &[T] {
        match header.loc() {
            NO_LOC => &[],
            loc => self.pages.cells(loc),
        }
    }

    /// The marks a header points at.
    #[inline]
    fn marks_of(&self, header: RowHeader) -> &Marks {
        if header.has_marks() {
            self.marks.get(header.loc()).unwrap_or(&NO_MARKS)
        } else {
            &NO_MARKS
        }
    }

    /// How many cells each row has.
    #[inline]
    pub(crate) fn columns(&self) -> usize {
        self.pages.width()
    }

    /// Give up the cells of the row with header `header` (and its marks).
    fn release(&mut self, header: RowHeader)
    where
        T: Default,
    {
        self.forget();
        let loc = header.loc();
        if loc == NO_LOC {
            return;
        }
        if header.has_marks() {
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
        self.forget();
        // Number of lines the buffer needs to grow.
        let growage = next - self.visible_lines;

        // Grow by exactly what's needed. Unlike the scroll path, a resize
        // immediately follows this with a column reflow whose `take_all`
        // discards any spare rows, so the scrollback over-allocation that
        // `initialize` does would be pure waste here.
        let target = self.len + growage;
        if target > self.headers.len() {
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
        self.forget();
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
        self.forget();
        self.len -= shrinkage;

        // Free memory.
        if self.headers.len() > self.len + MAX_CACHE_SIZE {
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
        self.forget();
        self.rezero();

        if self.headers.len() <= self.len {
            return;
        }
        let gone = self.headers.split_off(self.len);
        for header in gone {
            self.release(header);
        }
    }

    /// Dynamically grow the storage buffer at runtime.
    #[inline]
    pub fn initialize(&mut self, additional_rows: usize, _columns: usize)
    where
        T: Clone + Default,
    {
        self.forget();
        if self.len + additional_rows > self.headers.len() {
            // Keep the scrollback over-allocation headroom (amortizes the
            // per-line growth as content scrolls into history).
            let realloc_size = self.headers.len() + max(additional_rows, MAX_CACHE_SIZE);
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
        let n = self.headers.len();
        for i in from..to {
            // `zero < n` and `i < n`: one wrap at most.
            let at = self.zero + i;
            let header = &mut self.headers[if at >= n { at - n } else { at }];
            if header.loc() == NO_LOC {
                header.set_loc(self.pages.alloc());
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
        self.forget();
        if self.headers.len() >= target {
            return;
        }
        let add = target - self.headers.len();
        let rows = std::iter::repeat_n(RowHeader::NEW, add);

        if self.zero == 0 {
            self.headers.extend(rows);
        } else {
            self.headers.splice(self.zero..self.zero, rows);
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
        let len = self.headers.len();
        for _ in 0..count {
            self.headers[idx].set_dirty(true);
            idx = if idx == 0 { len - 1 } else { idx - 1 };
        }
    }

    /// The dirty bit of the row at `line`: a compressed row's own, read
    /// without decoding it.
    #[inline]
    pub fn is_dirty(&self, line: Line) -> bool {
        self.headers[self.compute_index(line)].dirty()
    }

    /// The OSC 133 mark of the row at `line`, read without decoding a
    /// compressed row (it keeps its mark).
    #[inline]
    pub fn semantic_prompt(&self, line: Line) -> super::row::SemanticPrompt {
        self.headers[self.compute_index(line)].prompt()
    }

    /// Set the dirty bit of the row at `line`: a compressed row stays
    /// compressed.
    #[inline]
    pub fn set_dirty(&mut self, line: Line, dirty: bool) {
        let index = self.compute_index(line);
        self.headers[index].set_dirty(dirty);
    }

    /// Every stored row's header, in raw ring order (not logical line
    /// order): for whole-buffer predicates that don't depend on position.
    /// Nothing is decoded.
    #[inline]
    pub(crate) fn headers(&self) -> impl ExactSizeIterator<Item = RowHeader> + '_ {
        self.headers.iter().copied()
    }

    /// Every stored row, in raw ring order (a compressed row's page is
    /// decoded as it is read).
    #[cfg(test)]
    pub(crate) fn rows(&self) -> impl ExactSizeIterator<Item = RowRef<'_, T>> + '_ {
        self.headers.iter().map(|&header| RowRef {
            header,
            cells: self.cells_of(header),
            marks: self.marks_of(header),
        })
    }

    /// The stored rows whose header satisfies `wanted`, in raw ring order: a
    /// row's cells are only reached for those (a compressed row's page is
    /// decoded as it is read). For predicates the header rules most rows
    /// out of.
    pub(crate) fn rows_where<'a>(
        &'a self,
        mut wanted: impl FnMut(RowHeader) -> bool + 'a,
    ) -> impl Iterator<Item = RowRef<'a, T>> + 'a {
        self.headers
            .iter()
            .copied()
            .filter(move |&header| wanted(header))
            .map(|header| RowRef {
                header,
                cells: self.cells_of(header),
                marks: self.marks_of(header),
            })
    }

    /// Visit the header and cells of every stored row (the ring's spare
    /// rows too) that isn't in a compressed page, as the mark-and-sweeps
    /// do; the compressed ones are [`Self::for_each_packed`]'s.
    pub(crate) fn for_each_plain_row(&self, mut visit: impl FnMut(RowHeader, &[T])) {
        for &header in &self.headers {
            let loc = header.loc();
            if loc != NO_LOC && !self.pages.is_packed(loc) {
                visit(header, self.pages.cells(loc));
            }
        }
    }

    /// Visit each compressed page's block once (its cells aren't decoded).
    pub(crate) fn for_each_packed(&self, mut visit: impl FnMut(&Block<T>)) {
        for page in self.pages.pages() {
            if let PageState::Packed(block) = &page.state {
                visit(block);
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
        mut fill: impl FnMut(RowHeader, &[T], &mut [T], Option<&mut Marks>) -> RowHeader,
    ) where
        T: Default,
    {
        self.forget();
        let mut pages = Pages::with_stride(columns, stride, self.pages.pool().clone());
        let mut marks: MarksTable = MarksTable::default();
        for i in 0..self.headers.len() {
            let header = self.headers[i];
            let loc = header.loc();
            if loc == NO_LOC {
                continue;
            }
            let new_loc = pages.alloc();
            let mut row_marks = if header.has_marks() {
                self.marks.remove(loc)
            } else {
                None
            };
            let mut header = fill(
                header,
                self.pages.cells(loc),
                pages.cells_mut(new_loc),
                row_marks.as_mut(),
            );
            header.set_loc(new_loc);
            if let Some(m) = row_marks.filter(|m| !m.is_empty()) {
                marks.insert(new_loc, m);
            } else {
                header.set_has_marks(false);
            }
            self.headers[i] = header;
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
        self.forget();
        let old = self.columns();
        if columns <= old {
            return;
        }
        if columns > self.pages.stride() {
            self.rewidth(columns, columns + columns / 8, |header, old, new, _| {
                new[..old.len()].clone_from_slice(old);
                Self::grow_row(header, old.len(), new)
            });
            return;
        }
        self.pages.set_width(columns);
        for i in 0..self.headers.len() {
            let header = self.headers[i];
            if header.loc() != NO_LOC {
                let cells = self.pages.cells_mut(header.loc());
                Self::grow_row(header, old, cells);
            }
        }
    }

    /// Write the cells past `old` of a row grown: defaults, or the row's
    /// trailing fill repeated.
    #[inline]
    fn grow_row(header: RowHeader, old: usize, cells: &mut [T]) -> RowHeader
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        if header.fill_tail() && old > 0 && super::view::ends_with_fill(&cells[..old]) {
            let fill = cells[old - 1].clone();
            cells[old..].fill(fill);
        } else {
            cells[old..].fill_with(T::default);
        }
        header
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
        self.forget();
        if columns >= self.columns() {
            return;
        }
        let shrunk = |mut header: RowHeader| {
            header.or_fill_tail(header.occ() >= columns);
            header.set_occ(std::cmp::min(header.occ(), columns));
            header.set_dirty(true);
            header
        };
        if columns * 2 < self.pages.stride() {
            self.rewidth(columns, columns, |header, old, new, marks| {
                new.clone_from_slice(&old[..columns]);
                if let Some(marks) = marks {
                    marks.truncate(columns);
                }
                shrunk(header)
            });
            return;
        }
        self.pages.set_width(columns);
        // The headers are updated in one branch-free pass (a headroom row's
        // is as it should be after it: no cells, so nothing to cut); the few
        // rows with marks are visited after it.
        let mut any_marks = false;
        for header in &mut self.headers {
            any_marks |= header.has_marks();
            *header = shrunk(*header);
        }
        if any_marks {
            for header in &self.headers {
                if header.has_marks() {
                    if let Some(marks) = self.marks.get_mut(header.loc()) {
                        marks.truncate(columns);
                    }
                }
            }
        }
    }

    /// Swap two lines' rows: their headers (the cells stay where they are).
    #[inline]
    pub fn swap(&mut self, a: Line, b: Line) {
        self.forget();
        let a = self.compute_index(a);
        let b = self.compute_index(b);
        self.headers.swap(a, b);
    }

    /// Rotate the grid, moving all lines up/down in history.
    #[inline]
    pub fn rotate(&mut self, count: isize)
    where
        T: Default,
    {
        debug_assert!(count.unsigned_abs() <= self.headers.len());

        // A compare, not a remainder (`zero < len` and `|count| <= len`):
        // this runs for every line that scrolls.
        let len = self.headers.len() as isize;
        let mut zero = self.zero as isize + count;
        if zero < 0 {
            zero += len;
        } else if zero >= len {
            zero -= len;
        }
        self.zero = zero as usize;
        self.ensure_entrants(count);
    }

    /// [`Self::rotate`] without giving the rows it brings into use their
    /// cells, for a caller that gives each a blank row right after
    /// ([`Self::blank_line`]).
    #[inline]
    pub fn rotate_unfilled(&mut self, count: isize) {
        debug_assert!(count.unsigned_abs() <= self.headers.len());

        let len = self.headers.len() as isize;
        let mut zero = self.zero as isize + count;
        if zero < 0 {
            zero += len;
        } else if zero >= len {
            zero -= len;
        }
        self.zero = zero as usize;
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
        self.forget();
        let columns = rows.first().map_or(self.columns(), Row::len);
        let mut pages = Pages::new(columns, self.pages.pool().clone());
        let mut marks = MarksTable::default();
        let mut headers = Vec::with_capacity(rows.len());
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
            let mut header = row.header;
            header.set_loc(loc);
            let row_marks = row.marks().clone();
            header.set_has_marks(!row_marks.is_empty());
            if !row_marks.is_empty() {
                marks.insert(loc, row_marks);
            }
            headers.push(header);
        }
        pages.seal();
        self.len = headers.len();
        self.headers = headers;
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
        self.forget();
        self.truncate();

        let headers = mem::take(&mut self.headers);
        let mut marks = mem::take(&mut self.marks);
        let rows = headers
            .iter()
            .map(|&header| {
                let mut row = Row::with_cells(self.cells_of(header).to_vec());
                row.header = header;
                row.header.set_loc(NO_LOC);
                if header.has_marks() {
                    row.set_marks(marks.remove(header.loc()).unwrap_or_default());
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
        // Requires `zeroed` to be smaller than `self.headers.len() * 2`,
        // but both `self.zero` and `requested` are always smaller than `self.headers.len()`.
        if zeroed >= self.headers.len() {
            zeroed - self.headers.len()
        } else {
            zeroed
        }
    }

    /// Rotate the ringbuffer to reset `self.zero` back to index `0`.
    #[inline]
    fn rezero(&mut self) {
        self.forget();
        if self.zero == 0 {
            return;
        }

        self.headers.rotate_left(self.zero);
        self.zero = 0;
    }
}

/// A row of a reflow that lives in a slot of the new pages but isn't in
/// the header list yet: the newest row, which later rows may join, or a
/// remainder on its way to being pushed. Its cells are `cells[..len]` of
/// its slot; the slot's cells past `len` are filled in when it's
/// committed.
pub(crate) struct Slotted<T> {
    loc: u32,
    /// The slot's first cell (the new pages' buffers don't move while the
    /// reflow runs, so it's found once: every edit of the newest row would
    /// otherwise look its page up again).
    cells: *mut T,
    header: RowHeader,
    len: usize,
    marks: Marks,
}

impl<T> Slotted<T> {
    /// What the header says (prompt mark, flags).
    pub(crate) fn header_mut(&mut self) -> &mut RowHeader {
        &mut self.header
    }
}

/// The newest row of a reflow, to edit in place in its slot (see
/// [`Reflow::last_mut`]).
pub(crate) struct TailMut<'a, T> {
    row: &'a mut Slotted<T>,
    cells: &'a mut [T],
}

impl<T> Deref for TailMut<'_, T> {
    type Target = RowHeader;

    #[inline]
    fn deref(&self) -> &RowHeader {
        &self.row.header
    }
}

impl<T> DerefMut for TailMut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut RowHeader {
        &mut self.row.header
    }
}

impl<T: Default + PartialEq + GridSquare> TailMut<'_, T> {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.row.len
    }

    /// The cell at `col`.
    #[inline]
    pub(crate) fn cell(&self, col: usize) -> &T {
        &self.cells[..self.row.len][col]
    }

    /// The last cell, to change (the way `Row::last_mut` marks the row).
    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut T> {
        self.row.header.set_occ(self.row.len);
        self.row.header.set_fill_tail(true);
        self.row.header.set_dirty(true);
        self.cells[..self.row.len].last_mut()
    }

    /// Drop the cells from `columns` on (`Row::truncate_columns`).
    pub(crate) fn shrink(&mut self, columns: usize) {
        if self.row.len > columns {
            self.cells[columns..self.row.len].fill_with(T::default);
            self.row.len = columns;
            self.row.marks.truncate(columns);
            let header = &mut self.row.header;
            header.or_fill_tail(header.occ() >= columns);
            header.set_occ(std::cmp::min(header.occ(), columns));
            header.set_dirty(true);
        }
    }

    /// One more cell on the end.
    pub(crate) fn push_cell(&mut self, cell: T) {
        self.cells[self.row.len] = cell;
        self.row.len += 1;
        let header = &mut self.row.header;
        header.set_occ(header.occ() + 1);
    }
}

/// A column reflow in progress, streaming: rows come out of
/// the old pages one at a time (oldest first) and go into new pages as
/// they are finished, so a source page's mapping is back with the pool,
/// for a new page to take, as soon as its last row is read, and nothing
/// holds the whole history as owned rows. The newest row is already in its
/// slot of the new pages, where the rows that continue it are written
/// straight from the old pages (every cell is copied once).
pub(crate) struct Reflow<T> {
    src_headers: Vec<RowHeader>,
    src_marks: MarksTable,
    src_pages: Pages<T>,
    dst: Pages<T>,
    dst_marks: MarksTable,
    /// Finished rows' headers, in the order pushed (oldest first).
    dst_headers: Vec<RowHeader>,
    /// The newest row, still open to the rows that continue it.
    tail: Option<Slotted<T>>,
    /// Cell buffers of rows that are done with, for `take_src` to fill
    /// again: a reflow of a long history allocates a handful, not one a row.
    spare: Vec<Vec<T>>,
    /// How many of the newest rows [`Self::clear_newest`] looks at.
    window: usize,
    columns: usize,
    /// The rows are reflowed where they are: `dst` is the old pages (grown
    /// to `columns` within their stride), a row that stays keeps its slot,
    /// and the cells that move from one row to the previous one are the
    /// only ones copied (see [`Storage::begin_grow_reflow`]). `src_pages`
    /// is unused.
    in_place: bool,
    /// How many cells the rows being read have (the old width).
    src_width: usize,
    /// A slot of `dst` was given up during the reflow: a page's rows are
    /// the first slots of it again at the end (see [`Self::close_gaps`]).
    gaps: bool,
}

/// A grow reflowed in place may add at most `old / this` columns: rows
/// that join leave their slots empty (a page is given back only when all
/// of its slots are), so a growth of an eighth leaves pages at least
/// 8/9 full, the room a page's stride is made with.
const IN_PLACE_GROWTH_DIVISOR: usize = 8;

// Tests turn the in-place reflow off to compare it with the copying one.
#[cfg(test)]
thread_local! {
    pub(crate) static FORCE_COPYING_REFLOW: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// How many reflows ran in place.
    pub(crate) static IN_PLACE_REFLOWS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[inline]
fn force_copying_reflow() -> bool {
    #[cfg(test)]
    {
        FORCE_COPYING_REFLOW.with(|f| f.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Cell buffers a reflow keeps for reuse (more than the window of rows it
/// holds at once is never asked for).
const SPARE_ROWS: usize = 64;

/// How many of a row's `cells` hold anything: past the header's `occ` a row
/// is defaults, unless its tail may be a fill (then all of it is read).
#[inline]
fn used_cells<T>(header: RowHeader, cells: &[T]) -> usize {
    if header.fill_tail() {
        cells.len()
    } else {
        std::cmp::min(header.occ(), cells.len())
    }
}

impl<T> Reflow<T> {
    /// Rows left to take.
    pub(crate) fn src_len(&self) -> usize {
        self.src_headers.len()
    }

    /// The `i`th source row (0 is the bottom line), still there.
    pub(crate) fn src_row(&self, i: usize) -> RowRef<'_, T> {
        let header = self.src_headers[i];
        RowRef {
            header,
            cells: if self.in_place {
                &self.dst.cells(header.loc())[..self.src_width]
            } else {
                self.src_pages.cells(header.loc())
            },
            marks: if header.has_marks() {
                self.src_marks.get(header.loc()).unwrap_or(&NO_MARKS)
            } else {
                &NO_MARKS
            },
        }
    }

    /// Rows pushed so far.
    pub(crate) fn len(&self) -> usize {
        self.dst_headers.len() + self.tail.is_some() as usize
    }

    /// The newest row.
    pub(crate) fn last(&self) -> Option<RowRef<'_, T>> {
        match &self.tail {
            Some(row) => Some(self.slotted(row)),
            None => self.dst_headers.last().map(|&header| self.dst_row(header)),
        }
    }

    /// A row not committed yet.
    fn slotted<'a>(&'a self, row: &'a Slotted<T>) -> RowRef<'a, T> {
        // SAFETY: `row.cells` is its slot's first cell, the slot holds
        // `columns >= len` live cells, and nothing writes to it while `self`
        // is borrowed.
        let cells = unsafe { slice::from_raw_parts(row.cells, row.len) };
        RowRef {
            header: row.header,
            cells,
            marks: &row.marks,
        }
    }

    /// The newest row to edit: the one last pushed (none after rows were
    /// taken back).
    pub(crate) fn last_mut(&mut self) -> Option<TailMut<'_, T>> {
        let row = self.tail.as_mut()?;
        // SAFETY: as in `slotted`, for the `columns` cells of the slot, and
        // `self` is borrowed mutably for as long as they are.
        let cells = unsafe { slice::from_raw_parts_mut(row.cells, self.columns) };
        Some(TailMut { row, cells })
    }

    /// A row already in the new pages.
    fn dst_row(&self, header: RowHeader) -> RowRef<'_, T> {
        RowRef {
            header,
            cells: self.dst.cells(header.loc()),
            marks: if header.has_marks() {
                self.dst_marks.get(header.loc()).unwrap_or(&NO_MARKS)
            } else {
                &NO_MARKS
            },
        }
    }

    /// Whether a row from [`Self::append_front_to_last`] holds nothing.
    pub(crate) fn is_clear(&self, row: &Slotted<T>) -> bool
    where
        T: GridSquare,
    {
        self.slotted(row).is_clear()
    }

    fn free_slot(&mut self, loc: u32)
    where
        T: Default,
    {
        self.dst.free(loc);
        self.gaps = true;
    }

    /// Make each page's rows its first slots again: a row above the
    /// page's row count takes a slot freed below it.
    fn close_gaps(&mut self)
    where
        T: Default,
    {
        if !mem::take(&mut self.gaps) {
            return;
        }
        // Which slots hold a row, a bit each.
        let mut used = vec![[0u64; PAGE_ROWS.div_ceil(64)]; self.dst.pages().len()];
        for header in self.dst_headers.iter().filter(|h| h.loc() != NO_LOC) {
            let loc = header.loc() as usize;
            let slot = loc % PAGE_ROWS;
            used[loc / PAGE_ROWS][slot / 64] |= 1 << (slot % 64);
        }
        // The free slots below a page's row count, for the rows above it.
        let mut open: Vec<Vec<u16>> = vec![Vec::new(); used.len()];
        let mut movers = 0;
        for (p, bits) in used.iter().enumerate() {
            let live = self.dst.pages()[p].live as usize;
            if (live..PAGE_ROWS).all(|s| bits[s / 64] >> (s % 64) & 1 == 0) {
                continue;
            }
            for s in (0..live).filter(|s| bits[s / 64] >> (s % 64) & 1 == 0) {
                open[p].push(s as u16);
                movers += 1;
            }
        }
        for header in self.dst_headers.iter_mut() {
            if movers == 0 {
                break;
            }
            let loc = header.loc();
            if loc == NO_LOC {
                continue;
            }
            let p = Pages::<T>::page_of(loc);
            if open[p].is_empty()
                || (loc as usize % PAGE_ROWS) < self.dst.pages()[p].live as usize
            {
                continue;
            }
            let to = (p * PAGE_ROWS) as u32 + open[p].pop().expect("a gap") as u32;
            self.dst.move_slot(loc, to);
            if header.has_marks() {
                if let Some(marks) = self.dst_marks.remove(loc) {
                    self.dst_marks.insert(to, marks);
                }
            }
            header.set_loc(to);
            movers -= 1;
        }
        debug_assert_eq!(movers, 0);
        self.dst.settle();
    }

    /// Forget the newest row.
    pub(crate) fn pop(&mut self)
    where
        T: Default,
    {
        if let Some(row) = self.tail.take() {
            self.free_slot(row.loc);
            return;
        }
        if let Some(header) = self.dst_headers.pop() {
            if header.has_marks() {
                self.dst_marks.remove(header.loc());
            }
            self.free_slot(header.loc());
        }
    }

    /// Forget the newest `n` rows.
    pub(crate) fn drop_newest(&mut self, n: usize)
    where
        T: Default,
    {
        for _ in 0..n {
            self.pop();
        }
    }

    /// How many of the newest rows (of the last `window`) are clear, in a run.
    pub(crate) fn clear_newest(&self) -> usize
    where
        T: GridSquare,
    {
        let tail = self.tail.iter().map(|row| self.slotted(row).is_clear());
        let done = self
            .dst_headers
            .iter()
            .rev()
            .map(|&header| self.dst_row(header).is_clear());
        tail.chain(done)
            .take(self.window)
            .take_while(|&clear| clear)
            .count()
    }
}

impl<T: Clone + Default + PartialEq + GridSquare> Reflow<T> {
    /// Change the last cell of the newest row, if it has one.
    pub(crate) fn with_last_cell(&mut self, f: impl FnOnce(&mut T)) {
        if let Some(mut row) = self.last_mut() {
            if let Some(cell) = row.last_mut() {
                f(cell);
            }
        }
    }

    /// A cell buffer to fill, with room for `capacity` cells: one a done-with
    /// row left, or a new one.
    pub(crate) fn spare_vec(&mut self, capacity: usize) -> Vec<T> {
        match self.spare.pop() {
            Some(mut v) => {
                v.reserve(capacity);
                v
            }
            None => Vec::with_capacity(capacity),
        }
    }

    /// Hand a cell buffer back for [`Self::spare_vec`].
    pub(crate) fn give_back(&mut self, inner: Vec<T>) {
        self.keep(inner);
    }

    /// Take the `i`th source row (0 is the bottom line) out of its page.
    pub(crate) fn take_src(&mut self, i: usize) -> Row<T> {
        let header = self.src_headers[i];
        let loc = header.loc();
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
        row.header = header;
        row.header.set_loc(NO_LOC);
        if header.has_marks() {
            row.set_marks(self.src_marks.remove(loc).unwrap_or_default());
        }
        self.src_pages.release_unscrubbed_to(loc, &mut self.dst);
        row
    }

    /// Take the `i`th source row out of its page with `front` (cells and
    /// their `marks`, by column within them) before its cells: the two are
    /// copied once, into `front`'s buffer, where taking the row and then
    /// putting `front` before it (`Row::append_front`) copies the row out
    /// and then the whole of it again.
    pub(crate) fn take_src_behind(
        &mut self,
        i: usize,
        mut front: Vec<T>,
        front_marks: Marks,
    ) -> Row<T> {
        let header = self.src_headers[i];
        let loc = header.loc();
        let cells = self.src_pages.cells(loc);
        let added = front.len();
        let carries_style = front.iter().any(GridSquare::carries_style);
        front.reserve(cells.len().max(self.columns.saturating_sub(added)));
        front.extend_from_slice(cells);
        let mut row = Row::with_cells(front);
        row.header = header;
        row.header.set_loc(NO_LOC);
        let mut marks = front_marks;
        if header.has_marks() {
            let rest = self.src_marks.remove(loc).unwrap_or_default();
            marks.append_shifted(rest, added);
        }
        row.set_marks(marks);
        row.set_occ(row.occ() + added);
        row.set_dirty(true);
        row.set_has_extras(true);
        row.or_has_styles(carries_style);
        self.src_pages.release_unscrubbed_to(loc, &mut self.dst);
        row
    }

    /// Move the `i`th source row, whole, to be the newest row: its cells
    /// go from the old page into the new one without an owned copy.
    pub(crate) fn push_src(&mut self, i: usize) {
        let header = self.src_headers[i];
        let loc = header.loc();
        if self.in_place {
            // The row stays in its slot; the cells the wider row adds are
            // defaults (a trailing fill is repeated when it's committed).
            let slot = self.dst.slot_mut(loc, self.columns);
            slot[self.src_width..].fill_with(T::default);
            let cells = slot.as_mut_ptr();
            let marks = if header.has_marks() {
                self.src_marks.remove(loc).unwrap_or_default()
            } else {
                Marks::default()
            };
            self.open(Slotted {
                loc,
                cells,
                header,
                len: self.src_width,
                marks,
            });
            return;
        }
        let cells = self.src_pages.cells(loc);
        let len = cells.len().min(self.columns);
        // The cells after the used ones are the slot's defaults.
        let used = used_cells(header, &cells[..len]);
        let (new, slot) = self.dst.alloc_copy_at(&cells[..used]);
        let marks = if header.has_marks() {
            self.src_marks.remove(loc).unwrap_or_default()
        } else {
            Marks::default()
        };
        self.src_pages.release_unscrubbed_to(loc, &mut self.dst);
        let mut header = header;
        header.set_loc(new);
        self.open(Slotted {
            loc: new,
            cells: slot,
            header,
            len,
            marks,
        });
    }

    /// Move the first `count` cells of the `i`th source row onto the end of
    /// the newest row, and make what's left of it a row of its own (not
    /// pushed yet): the cells are read once, from the old page into where
    /// they go.
    pub(crate) fn append_front_to_last(&mut self, i: usize, count: usize) -> Slotted<T> {
        let header = self.src_headers[i];
        let loc = header.loc();
        if self.in_place {
            return self.append_front_in_place(i, count);
        }
        let cells = self.src_pages.cells(loc);
        let mut marks = if header.has_marks() {
            self.src_marks.remove(loc).unwrap_or_default()
        } else {
            Marks::default()
        };
        let front = marks.take_front(count);

        let tail = self.tail.as_mut().expect("a row to join");
        // SAFETY: the newest row's slot, `columns` live cells, which nothing
        // else refers to (see `slotted`).
        let room = unsafe { slice::from_raw_parts_mut(tail.cells, self.columns) };
        let at = tail.len;
        room[at..at + count].clone_from_slice(&cells[..count]);
        tail.len += count;
        super::row::after_append(&mut tail.header, &room[..tail.len], &cells[..count]);
        tail.marks.append_shifted(front, at);

        let rest = &cells[count..];
        let used = if header.fill_tail() {
            rest.len()
        } else {
            header.occ().saturating_sub(count).min(rest.len())
        };
        let (new, slot) = self.dst.alloc_copy_at(&rest[..used]);
        let mut header = header;
        header.set_loc(new);
        header.set_occ(header.occ().saturating_sub(count));
        header.set_dirty(true);
        let row = Slotted {
            loc: new,
            cells: slot,
            header,
            len: rest.len(),
            marks,
        };
        self.src_pages.release_unscrubbed_to(loc, &mut self.dst);
        row
    }

    /// [`Self::append_front_to_last`] for rows reflowed where they are: the
    /// cells go from the old row's slot onto the newest row's, and the
    /// ones left shift to the front of their own slot (which the row that
    /// is left keeps), so only the cells that move are written.
    fn append_front_in_place(&mut self, i: usize, count: usize) -> Slotted<T> {
        let header = self.src_headers[i];
        let loc = header.loc();
        let mut marks = if header.has_marks() {
            self.src_marks.remove(loc).unwrap_or_default()
        } else {
            Marks::default()
        };
        let front = marks.take_front(count);

        let columns = self.columns;
        let src = self.dst.slot_mut(loc, columns).as_mut_ptr();
        let tail = self.tail.as_mut().expect("a row to join");
        debug_assert_ne!(tail.loc, loc);
        // SAFETY: two different slots of the pages (the newest row's and
        // this old row's), `columns <= stride` live cells each, which
        // nothing else refers to; the pages' buffers don't move while the
        // reflow runs (see `Slotted`).
        let (room, old) = unsafe {
            (
                slice::from_raw_parts_mut(tail.cells, columns),
                slice::from_raw_parts_mut(src, columns),
            )
        };
        let at = tail.len;
        room[at..at + count].clone_from_slice(&old[..count]);
        tail.len += count;
        super::row::after_append(&mut tail.header, &room[..tail.len], &old[..count]);
        tail.marks.append_shifted(front, at);

        // What is left of the old row moves to the front of its slot, as
        // many cells as it has that aren't defaults; past them it is.
        let rest_len = self.src_width - count;
        let used = if header.fill_tail() {
            rest_len
        } else {
            header.occ().saturating_sub(count).min(rest_len)
        };
        // SAFETY: both ranges are in the slot (`count + used <= src_width
        // <= columns`); `ptr::copy` is a memmove. The cells have no drop
        // glue (the page's invariant), so the ones overwritten need none.
        unsafe { ptr::copy(src.add(count), src, used) };
        old[used..].fill_with(T::default);
        let mut header = header;
        header.set_occ(header.occ().saturating_sub(count));
        header.set_dirty(true);
        Slotted {
            loc,
            cells: src,
            header,
            len: rest_len,
            marks,
        }
    }

    /// Add a row at the newest end.
    pub(crate) fn push(&mut self, row: Row<T>) {
        let len = row.len().min(self.columns);
        let (loc, slot) = self.dst.alloc_copy_at(&row.inner[..len]);
        let mut header = row.header;
        header.set_loc(loc);
        let mut row = row;
        let marks = mem::take(row.marks_mut());
        self.keep(row.inner);
        self.open(Slotted {
            loc,
            cells: slot,
            header,
            len,
            marks,
        });
    }

    /// Add a row from [`Self::append_front_to_last`] at the newest end.
    pub(crate) fn push_slotted(&mut self, row: Slotted<T>) {
        self.open(row);
    }

    /// A row that's done with (merged into another): its slot is freed.
    pub(crate) fn discard(&mut self, row: Slotted<T>) {
        self.free_slot(row.loc);
    }

    fn keep(&mut self, mut inner: Vec<T>) {
        if self.spare.len() < SPARE_ROWS {
            inner.clear();
            self.spare.push(inner);
        }
    }

    /// `row` becomes the newest; the one before it is finished.
    fn open(&mut self, row: Slotted<T>) {
        if let Some(prev) = self.tail.replace(row) {
            self.commit(prev);
        }
    }

    /// Finish a row in the new pages: the cells after its own are filled in
    /// and its header and marks are filed.
    fn commit(&mut self, mut row: Slotted<T>) {
        // The slot past the row's cells holds defaults (it was made so, and
        // `TailMut::shrink` writes them back): only a trailing fill is
        // repeated into it.
        if row.len < self.columns && row.len > 0 && row.header.fill_tail() {
            // SAFETY: the row's slot, as in `slotted`.
            let cells = unsafe { slice::from_raw_parts_mut(row.cells, self.columns) };
            if super::view::ends_with_fill(&cells[..row.len]) {
                let fill = cells[row.len - 1].clone();
                cells[row.len..].fill(fill);
            }
        }
        row.header.set_has_marks(!row.marks.is_empty());
        if !row.marks.is_empty() {
            self.dst_marks.insert(row.loc, row.marks);
        }
        self.dst_headers.push(row.header);
    }
}

impl<T: Clone + Default + PartialEq + GridSquare> Storage<T> {
    /// Start reflowing every row to `columns` (see [`Reflow`]). The storage
    /// is empty until [`Self::finish_reflow`]. `window` is how many of the
    /// newest rows the reflow may still change.
    pub(crate) fn begin_reflow(&mut self, columns: usize, window: usize) -> Reflow<T> {
        self.forget();
        self.truncate();
        self.begin_copying_reflow(columns, window)
    }

    /// [`Self::begin_reflow`] for growing the columns: when the rows fit
    /// their slots at `columns` (within the pages' stride) and the growth
    /// is small (so the rows that join leave few slots empty), they are
    /// reflowed where they are, as a `Vec` of rows would be. A row that
    /// stays keeps its slot untouched, and a row that continues another
    /// gives its first cells to it and shifts the rest to the front of its
    /// own slot. Otherwise the rows are copied into new pages.
    pub(crate) fn begin_grow_reflow(
        &mut self,
        columns: usize,
        window: usize,
    ) -> Reflow<T> {
        self.forget();
        self.truncate();
        let old = self.pages.width();
        let in_place = columns > old
            && columns <= self.pages.stride()
            && columns - old <= old / IN_PLACE_GROWTH_DIVISOR
            && !self.pages.has_packed()
            && !force_copying_reflow();
        if !in_place {
            return self.begin_copying_reflow(columns, window);
        }
        #[cfg(test)]
        IN_PLACE_REFLOWS.with(|n| n.set(n.get() + 1));
        let pool = self.pages.pool().clone();
        let mut dst = mem::replace(&mut self.pages, Pages::new(0, pool.clone()));
        dst.set_width(columns);
        let src_headers = mem::take(&mut self.headers);
        let src_marks = mem::take(&mut self.marks);
        self.len = 0;
        self.zero = 0;
        Reflow {
            src_headers,
            src_marks,
            src_pages: Pages::new(0, pool),
            dst,
            dst_marks: MarksTable::default(),
            dst_headers: Vec::new(),
            tail: None,
            spare: Vec::new(),
            window,
            columns,
            in_place: true,
            src_width: old,
            gaps: false,
        }
    }

    fn begin_copying_reflow(&mut self, columns: usize, window: usize) -> Reflow<T> {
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
        let src_headers = mem::take(&mut self.headers);
        let src_marks = mem::take(&mut self.marks);
        self.len = 0;
        self.zero = 0;
        // A history of many pages (more than the caches hold) is read
        // through a few pages behind the one being written (see
        // `INHERIT_DEPTH`); a shorter one takes the pool's.
        let mut dst = Pages::with_stride(columns, stride, pool);
        let used = src_pages.in_use();
        if used > INHERIT_MIN_PAGES {
            dst.inherit_from(INHERIT_DEPTH);
        }
        Reflow {
            src_headers,
            src_marks,
            src_pages,
            dst,
            dst_marks: MarksTable::default(),
            dst_headers: Vec::new(),
            tail: None,
            spare: Vec::new(),
            window,
            columns,
            in_place: false,
            src_width: 0,
            gaps: false,
        }
    }

    /// The reflow's rows are the storage's: oldest rows past `cap` (if
    /// any) are dropped.
    pub(crate) fn finish_reflow(&mut self, mut r: Reflow<T>, cap: Option<usize>) {
        self.forget();
        if let Some(row) = r.tail.take() {
            r.commit(row);
        }
        r.close_gaps();
        r.dst.drop_inherited();
        r.dst.seal();
        // Raw order is the bottom line first: the newest row.
        r.dst_headers.reverse();
        self.len = r.dst_headers.len();
        self.headers = r.dst_headers;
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
    /// Every row sits in its page's first slots (as a reflow leaves them).
    #[cfg(test)]
    pub(crate) fn pages_are_dense(&self) -> bool {
        self.headers.iter().filter(|h| h.loc() != NO_LOC).all(|h| {
            let loc = h.loc() as usize;
            loc % PAGE_ROWS < self.pages.pages()[loc / PAGE_ROWS].live as usize
        })
    }

    /// The row to read: its header, cells and marks (a compressed row's
    /// cells are read from its block).
    #[inline]
    pub fn row(&self, line: Line) -> RowRef<'_, T> {
        let i = self.compute_index(line);
        let header = self.headers[i];
        RowRef {
            header,
            cells: self.cells_at(i),
            marks: self.marks_of(header),
        }
    }

    /// The cells of the row at ring `index` to read: the memo of the last
    /// row written answers for that row (see [`RowMemo`]).
    #[inline(always)]
    fn cells_at(&self, index: usize) -> &[T] {
        if self.memo.index == index {
            debug_assert!(
                std::ptr::eq(
                    self.memo.cells.cast_const(),
                    self.pages.cells(self.headers[index].loc()).as_ptr()
                ),
                "the row memo is stale"
            );
            // SAFETY: as in `live_cells`; `&self` keeps the storage as is.
            unsafe { slice::from_raw_parts(self.memo.cells, self.pages.width()) }
        } else {
            self.pages.cells(self.headers[index].loc())
        }
    }

    /// Replace the row at `line` (tests).
    #[cfg(test)]
    pub(crate) fn set_row(&mut self, line: Line, row: Row<T>)
    where
        T: Clone,
    {
        self.forget();
        let index = self.compute_index(line);
        let loc = self.headers[index].loc();
        self.pages.cells_mut(loc).clone_from_slice(&row.inner);
        let mut header = row.header;
        header.set_loc(loc);
        header.set_has_marks(!row.marks().is_empty());
        self.marks.remove(loc);
        if !row.marks().is_empty() {
            self.marks.insert(loc, row.marks().clone());
        }
        self.headers[index] = header;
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
    pub fn header(&self, line: Line) -> RowHeader {
        self.headers[self.compute_index(line)]
    }

    /// The row's header to change, without touching its cells.
    #[inline]
    pub fn header_mut(&mut self, line: Line) -> &mut RowHeader {
        let index = self.compute_index(line);
        &mut self.headers[index]
    }
}

impl<T> Storage<T> {
    /// The row to write; a compressed one's page is made live first.
    #[inline]
    pub fn row_mut(&mut self, line: Line) -> RowMut<'_, T> {
        let index = self.compute_index(line);
        self.row_mut_at(index)
    }

    /// The cells of the row at ring `index` (its header says `loc`) to
    /// write, through the memo of the last row reached.
    #[inline(always)]
    fn live_cells<'a>(
        memo: &mut RowMemo<T>,
        pages: &'a mut Pages<T>,
        index: usize,
        loc: u32,
    ) -> &'a mut [T] {
        if memo.index == index {
            debug_assert!(
                std::ptr::eq(memo.cells.cast_const(), pages.cells(loc).as_ptr()),
                "the row memo is stale"
            );
            // SAFETY: the memo is the cells of the row at `index` (see
            // `RowMemo`), `width` of them, and `pages` is borrowed
            // mutably for as long as the slice lives.
            unsafe { slice::from_raw_parts_mut(memo.cells, pages.width()) }
        } else {
            let cells = pages.cells_mut(loc);
            *memo = RowMemo {
                index,
                cells: cells.as_mut_ptr(),
            };
            cells
        }
    }

    #[inline(always)]
    fn row_mut_at(&mut self, index: usize) -> RowMut<'_, T> {
        let header = &mut self.headers[index];
        let loc = header.loc();
        RowMut {
            cells: Self::live_cells(&mut self.memo, &mut self.pages, index, loc),
            marks: MarksMut::Table {
                map: &mut self.marks,
                loc,
            },
            header,
        }
    }

    /// The cell to write: the row's header follows (`occ`, the dirty bit).
    #[inline]
    pub fn cell_mut(&mut self, line: Line, column: Column) -> &mut T {
        let index = self.compute_index(line);
        let header = &mut self.headers[index];
        let cells =
            Self::live_cells(&mut self.memo, &mut self.pages, index, header.loc());
        header.touch(cells.len(), Some(column.0 + 1));
        &mut cells[column.0]
    }
}

impl<T> Index<Line> for Storage<T> {
    type Output = RowCells<T>;

    /// The row's cells, a compressed row read from its block.
    #[inline(always)]
    fn index(&self, index: Line) -> &RowCells<T> {
        let i = self.compute_index(index);
        RowCells::new(self.cells_at(i))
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
        let header = &mut self.headers[index];
        let cells =
            Self::live_cells(&mut self.memo, &mut self.pages, index, header.loc());
        header.touch(cells.len(), None);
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
        let loc = self.headers[index].loc();
        if self.pages.is_packed(loc) {
            self.discard_packed(index);
        }
        self.row_mut_at(index)
    }

    /// Make the row of `line` a blank one by giving it a slot of the page
    /// being filled, and its own slot back to the page it was in (the
    /// oldest page takes the place of the newest rows): the cells
    /// of a new page are defaults (a recycled mapping is cleared whole, in
    /// one pass), so a line that scrolls in costs no write of its own, and
    /// the slot given up isn't scrubbed (nothing reads it, and its page is
    /// cleared when its last row is gone). For a row nothing refers to any
    /// more, the one that left the history. (A row that held little is
    /// reset in place.)
    #[inline]
    pub fn blank_line(&mut self, line: Line, template: &T)
    where
        T: PartialEq + GridSquare,
    {
        let index = self.compute_index(line);
        let old = self.headers[index];
        // A row that held little is cheaper reset where it is (only what it
        // held is written) than replaced (a row's width of fresh page is
        // cleared): the row that left stands for the lines coming.
        if old.loc() != NO_LOC && old.occ() * 2 <= self.pages.width() {
            if self.pages.is_packed(old.loc()) {
                self.discard_packed(index);
            }
            self.row_mut_at(index).reset(template);
            return;
        }
        self.forget();
        let loc = self.pages.alloc();
        if old.loc() != NO_LOC {
            if old.has_marks() {
                self.marks.remove(old.loc());
            }
            self.pages.release_unscrubbed(old.loc());
        }
        let mut header = RowHeader::NEW;
        header.set_loc(loc);
        self.headers[index] = header;
        // A template that isn't a default cell is written to the cells.
        let mut blank = T::default();
        blank.reset(template);
        if blank != T::default() {
            self.row_mut_at(index).reset(template);
        }
    }

    #[cold]
    #[inline(never)]
    fn discard_packed(&mut self, index: usize) {
        self.forget();
        let header = self.headers[index];
        self.release(header);
        let header = &mut self.headers[index];
        header.set_loc(self.pages.alloc());
        header.set_has_marks(false);
        header.set_dirty(true);
    }

    /// Make every compressed row plain again (before a column resize,
    /// which rewrites every row).
    pub fn decompress_all(&mut self) {
        self.forget();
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
        (self.zero + positive) % self.headers.len()
    }

    /// Compress the pages whose rows are all history: not on the screen
    /// (the `screen_lines` rows at the bottom) nor in the viewport (that
    /// many rows, `offset` up from the bottom), newest first, at most
    /// `max_blocks` new blocks (`None`: no limit). The spare rows the ring
    /// keeps past the history count. A page decoded by reads is encoded
    /// again, dropping its copy; the page rows are still being added to
    /// waits until it's full. Returns whether pages were left plain for
    /// the limit.
    pub(crate) fn compress_from(
        &mut self,
        screen_lines: usize,
        offset: usize,
        max_blocks: Option<usize>,
    ) -> bool {
        self.forget();
        let more = self.compress_pages(screen_lines, offset, max_blocks);
        // Idle (this is the embedder's pass): nothing decoded for a read is
        // kept resident for the next one.
        self.pages.pool().settle();
        more
    }

    fn compress_pages(
        &mut self,
        screen_lines: usize,
        offset: usize,
        max_blocks: Option<usize>,
    ) -> bool {
        let top = self.headers.len();
        if screen_lines >= top {
            return false;
        }
        // The row `b` rows up from the bottom.
        let loc_at = |b: usize| self.headers[(self.zero + b) % top].loc();
        // The pages with a row on screen or in the viewport stay as they
        // are; every other page holds history only, and is a candidate.
        let mut taken = vec![false; self.pages.pages().len()];
        for b in (0..screen_lines).chain(offset..offset + screen_lines) {
            if b < top && loc_at(b) != NO_LOC {
                taken[Pages::<Square>::page_of(loc_at(b))] = true;
            }
        }
        // A pass in steps (while someone may be looking) keeps the decoded
        // pages of the history just above the viewport: what's drawn reads
        // a little past its top (a search's matches running into it), and
        // dropped it would be decoded again by the next frame, and dropped
        // again.
        let mut protect = Vec::new();
        if max_blocks.is_some() {
            let above = offset + screen_lines;
            for b in above..(above + BLOCK_ROWS).min(top) {
                if loc_at(b) != NO_LOC {
                    protect.push(Pages::<Square>::page_of(loc_at(b)));
                }
            }
        }
        // Newest first: with output flowing, the oldest rows are the ones
        // about to be dropped from the history, and not worth the work.
        let mut pages: Vec<usize> = (0..taken.len())
            .filter(|&p| !taken[p] && self.pages.pages()[p].live > 0)
            .collect();
        pages.sort_unstable_by_key(|&p| std::cmp::Reverse(self.pages.pages()[p].seq));

        let filling = self.pages.filling();
        let mut made = 0;
        let mut scratch = compress::Scratch::default();
        for p in pages {
            let page = &self.pages.pages()[p];
            // Not the page still being filled.
            if Some(p) == filling {
                continue;
            }
            // A plain page, or one a read decoded (and that's not just above
            // the viewport).
            let eligible = match &page.state {
                PageState::Live(_) => true,
                PageState::Packed(block) => block.is_decoded() && !protect.contains(&p),
                PageState::Free => false,
            };
            if !eligible {
                continue;
            }
            // Before encoding: a block made and left would be work thrown away.
            if max_blocks.is_some_and(|max| made >= max) {
                return true;
            }
            let pool = self.pages.pool();
            let block = match &page.state {
                PageState::Live(buf) => {
                    compress::encode(buf.as_slice(), pool, &mut scratch)
                }
                PageState::Packed(block) => {
                    compress::encode(block.cells(), pool, &mut scratch)
                }
                PageState::Free => unreachable!("not eligible"),
            };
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
        for p in newest..self.headers.len() {
            let loc = self.headers[self.ring_index(p)].loc();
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

    /// Blocks decoded by reads, ever.
    pub(crate) fn decodes(&self) -> u64 {
        self.pages.pool().decodes()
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
        self.pages.is_packed(self.header(line).loc())
    }
}

#[cfg(test)]
mod tests {
    use crate::crosswords::grid::buffer::live_pages;
    use crate::crosswords::grid::pages::{PageState, NO_LOC, PAGE_ROWS};
    use crate::crosswords::grid::row::Row;
    use crate::crosswords::grid::storage::{Storage, MAX_CACHE_SIZE};
    use crate::crosswords::{Column, Line};

    #[test]
    fn with_capacity() {
        let storage = Storage::<char>::with_capacity(3, 1);

        assert_eq!(storage.headers.len(), 3);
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
        assert_eq!(storage.headers.len(), 3);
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
        assert!(storage.headers.len() >= storage.len);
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

        assert!(storage.zero < storage.headers.len());
    }

    /// The ring's headroom has no cells until its rows are in use, and a
    /// grid scrolling through all of it never meets one without.
    #[test]
    fn headroom_rows_get_cells_when_they_come_into_use() {
        let mut storage: Storage<crate::crosswords::square::Square> =
            Storage::with_capacity(3, 4);
        storage.initialize(1, 4);
        let empty = |s: &Storage<crate::crosswords::square::Square>| {
            s.headers.iter().filter(|h| h.loc() == NO_LOC).count()
        };
        assert_eq!(storage.len, 4);
        assert_eq!(empty(&storage), MAX_CACHE_SIZE - 1);
        // Scroll past all the headroom, one line at a time.
        for _ in 0..3 * MAX_CACHE_SIZE {
            storage.initialize(1, 4);
            storage.rotate(-1);
            let bottom = storage.compute_index(Line(2));
            assert_eq!(storage.cells_of(storage.headers[bottom]).len(), 4);
        }
        // The lines in use all have their cells.
        for i in 0..storage.len {
            let header = storage.headers[(storage.zero + i) % storage.headers.len()];
            assert_eq!(storage.cells_of(header).len(), 4, "row {i}");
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
        s.headers
            .iter()
            .map(|&header| {
                let mut row = Row::default();
                row.inner = s.cells_of(header).to_vec();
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
        assert_eq!(storage.headers.len(), 1503);
        let pages_for_1503 = live_pages() - before;
        assert_eq!(pages_for_1503, 1503usize.div_ceil(PAGE_ROWS));

        // Shrinking far enough past the cache headroom truncates the
        // ring: the rows past `len` give up their cells.
        storage.shrink_lines(1200);
        assert_eq!(storage.len, 303);
        assert_eq!(storage.headers.len(), 303);
        assert_eq!(live_pages() - before, 303usize.div_ceil(PAGE_ROWS));

        // Growing again: the row that comes into use gets blank cells;
        // the headroom rows get theirs when they come into use.
        storage.initialize(1, 2);
        assert_eq!(storage.len, 304);
        assert_eq!(storage.headers.len(), 303 + MAX_CACHE_SIZE);
        let used = storage.headers[303];
        assert_ne!(used.loc(), NO_LOC);
        assert_eq!(storage.cells_of(used), &[char::default(); 2]);
        assert_eq!(used.occ(), 0);
        for header in &storage.headers[304..] {
            assert_eq!(header.loc(), NO_LOC, "headroom has no cells yet");
            assert_eq!(header.occ(), 0);
        }
        drop(storage);
        assert_eq!(live_pages(), before, "every page went with its storage");
    }

    // The memo of the row last written (`RowMemo`) points into a page: every
    // operation that can move or free what it points at must drop it. Each
    // step writes a row (setting the memo), runs the operation, then reads
    // and writes rows through it; in a debug build every hit is checked
    // against the full walk, so a stale memo fails here.
    #[test]
    fn the_row_memo_never_outlives_what_it_points_at() {
        use crate::crosswords::square::Square;
        let mut s = Storage::<Square>::with_capacity(4, 5);
        s.initialize(PAGE_ROWS * 3, 5);
        let tag = |n: usize| Square::from_char((b'a' + (n % 26) as u8) as char);
        let at = |n: usize| Line(3 - n as i32);
        let history = PAGE_ROWS + 3;
        for n in 0..s.len {
            *s.cell_mut(at(n), Column(0)) = tag(n);
        }
        let check = |s: &mut Storage<Square>, n: usize, expected: Square| {
            assert_eq!(s[at(n)][Column(0)], expected, "row {n}");
            *s.cell_mut(at(n), Column(1)) = tag(n + 1);
            assert_eq!(s[at(n)][Column(1)], tag(n + 1));
            assert_eq!(s.row(at(n))[Column(0)], expected);
        };

        // A page compressed under the memo.
        *s.cell_mut(at(history), Column(2)) = tag(7);
        s.compress_from(2, 0, None);
        assert!(s.is_compressed(at(history)));
        check(&mut s, history, tag(history));
        *s.cell_mut(at(history), Column(2)) = tag(8);
        s.compress_from(2, 0, None);
        check(&mut s, history + 1, tag(history + 1));
        check(&mut s, history, tag(history));

        // Rows moved or discarded.
        *s.cell_mut(at(0), Column(2)) = tag(1);
        s.swap(at(0), at(1));
        check(&mut s, 0, tag(1));
        check(&mut s, 1, tag(0));
        *s.cell_mut(at(2), Column(2)) = tag(1);
        let before: Vec<Square> = (0..8).map(|n| s[at(n)][Column(0)]).collect();
        s.rotate(-1);
        for n in 0..7 {
            assert_eq!(s[at(n + 1)][Column(0)], before[n], "up one: row {n}");
        }
        *s.cell_mut(at(0), Column(2)) = tag(9);
        s.rotate(1);
        for n in 0..8 {
            assert_eq!(s[at(n)][Column(0)], before[n], "back: row {n}");
        }
        *s.cell_mut(at(3), Column(2)) = tag(1);
        s.row_mut_discard(at(3)).reset(&Square::default());
        assert_eq!(s[at(3)][Column(0)], Square::default());
        check(&mut s, 3, Square::default());

        // Rows given up, the lines changed.
        *s.cell_mut(at(5), Column(2)) = tag(1);
        s.shrink_lines(PAGE_ROWS);
        s.truncate();
        *s.cell_mut(at(5), Column(2)) = tag(2);
        s.grow_visible_lines(s.visible_lines + 2);
        *s.cell_mut(at(0), Column(2)) = tag(2);
        s.shrink_visible_lines(s.visible_lines - 2);

        // Widths changed.
        *s.cell_mut(at(1), Column(2)) = tag(1);
        s.grow_all_rows(9);
        assert_eq!(s[at(1)].len(), 9);
        *s.cell_mut(at(1), Column(8)) = tag(3);
        s.shrink_all_rows(2);
        assert_eq!(s[at(1)].len(), 2);
        *s.cell_mut(at(1), Column(1)) = tag(4);
        s.shrink_all_rows(1);
        *s.cell_mut(at(1), Column(0)) = tag(5);
        assert_eq!(s[at(1)][Column(0)], tag(5));

        // A copy has its own pages.
        let mut copy = s.clone();
        *copy.cell_mut(at(1), Column(0)) = tag(6);
        assert_eq!(s[at(1)][Column(0)], tag(5));
        assert_eq!(copy[at(1)][Column(0)], tag(6));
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
        storage.compress_from(2, 0, None);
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
