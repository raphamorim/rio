// grid/storage.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/storage.rs
// which is licensed under Apache 2.0 license.

use std::cmp::{max, PartialEq};
use std::mem;
use std::ops::{Index, IndexMut};

use super::cells::{Cells, SlabCursor};
use super::compress::{self, Block, HistoryMemory, BLOCK_ROWS};
use super::row::RowHdr;
use super::view::{RowCells, RowMut, RowRef};
use super::{GridSquare, Row};
use crate::crosswords::square::Square;
use crate::crosswords::Column;
use crate::crosswords::Line;
use rustc_hash::FxHashMap;
use std::sync::Arc;

/// Maximum number of buffered lines outside of the grid for performance optimization.
const MAX_CACHE_SIZE: usize = 1_000;

/// A ring buffer for optimizing indexing and rotation.
///
/// The [`Storage::rotate`] and [`Storage::rotate_down`] functions are fast modular additions on
/// the internal [`zero`] field. As compared with [`slice::rotate_left`] which must rearrange items
/// in memory.
///
/// As a consequence, both [`Index`] and [`IndexMut`] are reimplemented for this type to account
/// for the zeroth element not always being at the start of the allocation.
///
/// Because certain [`Vec`] operations are no longer valid on this type, no [`Deref`]
/// implementation is provided. Anything from [`Vec`] that should be exposed must be done so
/// manually.
///
/// [`slice::rotate_left`]: https://doc.rust-lang.org/std/primitive.slice.html#method.rotate_left
/// [`Deref`]: std::ops::Deref
/// [`zero`]: #structfield.zero
#[derive(Clone, Debug)]
pub struct Storage<T> {
    inner: Vec<Row<T>>,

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
    /// having to truncate the raw `inner` buffer.
    /// As long as `len` is bigger than `inner`, it is also possible to grow the scrollback buffer
    /// without any additional insertions.
    len: usize,

    /// Recycle pool of freed row buffers.
    ///
    /// When `truncate` drops rows off the end of the ring it hands their
    /// allocations here instead of freeing them, and `initialize` refills from
    /// here before allocating. A column reflow does `take_all` then rebuilds,
    /// and scrollback growth reuses the same pool, so after the first cycle
    /// neither path allocates rows. Bounded by `MAX_CACHE_SIZE` so it cannot
    /// grow without bound.
    free: Vec<Row<T>>,

    /// Where the rows the storage makes get their cells: slots of slabs,
    /// which go back to the OS whole once their rows are compressed
    /// (`grid::cells`).
    slabs: SlabCursor<T>,

    /// Where a compression limited to a few blocks stopped, for the next
    /// call to go on from while the ring is as it was. Anything that
    /// makes compressed rows plain again forgets it, so the next call
    /// looks over the whole ring.
    resume: Option<compress::Resume>,
}

impl<T: PartialEq> PartialEq for Storage<T> {
    fn eq(&self, other: &Self) -> bool {
        // Equal when the rows in use are, oldest first: where the ring
        // starts and how much headroom follows don't matter.
        self.len == other.len
            && (0..self.len).all(|p| {
                self.inner[(self.zero + p) % self.inner.len()]
                    == other.inner[(other.zero + p) % other.inner.len()]
            })
    }
}

impl<T> Storage<T> {
    #[inline]
    pub fn with_capacity(visible_lines: usize, columns: usize) -> Storage<T>
    where
        T: Clone + Default,
    {
        // Initialize visible lines; the scrollback buffer is initialized dynamically.
        let mut slabs = SlabCursor::default();
        let mut inner = Vec::with_capacity(visible_lines);
        inner.resize_with(visible_lines, || Row::with_cells(slabs.cells(columns)));

        Storage {
            inner,
            zero: 0,
            visible_lines,
            len: visible_lines,
            free: Vec::new(),
            slabs,
            resume: None,
        }
    }

    /// Make the compressed row at raw `index` plain.
    #[cold]
    #[inline(never)]
    fn unpack_at(&mut self, index: usize)
    where
        T: Clone,
    {
        self.resume = None;
        self.inner[index].unpack();
    }

    /// Forget where the last limited compression stopped: the next one
    /// looks over the whole ring (and drops the decoded copies reads
    /// left).
    pub(crate) fn forget_compress_resume(&mut self) {
        self.resume = None;
    }

    /// Increase the number of lines in the buffer.
    #[inline]
    pub fn grow_visible_lines(&mut self, next: usize)
    where
        T: Clone + Default,
    {
        // Number of lines the buffer needs to grow.
        let growage = next - self.visible_lines;

        let columns = self.inner[self.compute_index(Line(0))].cell_count();

        // Grow by exactly what's needed. Unlike the scroll path, a resize
        // immediately follows this with a column reflow whose `take_all`
        // discards any spare rows, so the scrollback over-allocation that
        // `initialize` does would be pure waste here. Pooled rows are reused
        // first, so a repeated resize (a window drag) allocates nothing.
        let target = self.len + growage;
        if target > self.inner.len() {
            self.refill_to(target, columns, false);
        }
        let from = self.len;
        self.len += growage;
        self.ensure_cells(from, columns);

        // Update visible lines.
        self.visible_lines = next;
    }

    /// Decrease the number of lines in the buffer.
    #[inline]
    pub fn shrink_visible_lines(&mut self, next: usize) {
        // Shrink the size without removing any lines.
        let shrinkage = self.visible_lines - next;
        self.shrink_lines(shrinkage);

        // Update visible lines.
        self.visible_lines = next;
    }

    /// Shrink the number of lines in the buffer.
    #[inline]
    pub fn shrink_lines(&mut self, shrinkage: usize) {
        self.len -= shrinkage;

        // Free memory.
        if self.inner.len() > self.len + MAX_CACHE_SIZE {
            self.truncate();
        }
    }

    /// Truncate the invisible elements from the raw buffer.
    #[inline]
    pub fn truncate(&mut self) {
        self.rezero();

        if self.inner.len() <= self.len {
            return;
        }

        // Recycle the removed rows instead of freeing them, so a later grow
        // (resize reflow or scrollback growth) can hand their allocations back
        // out. Cap retention so the pool cannot grow without bound; any excess
        // is dropped by the `drain`.
        let keep = MAX_CACHE_SIZE.saturating_sub(self.free.len());
        let mut kept = 0;
        for mut row in self.inner.drain(self.len..) {
            if kept < keep {
                // A pooled row comes back blank: it mustn't keep a
                // compressed block, or a slab its rows left, alive
                // meanwhile (it gets a slot again when it's used).
                row.packed = None;
                if row.inner.in_slab() {
                    row.inner = Cells::new();
                }
                self.free.push(row);
                kept += 1;
            }
        }
    }

    /// Dynamically grow the storage buffer at runtime.
    #[inline]
    pub fn initialize(&mut self, additional_rows: usize, columns: usize)
    where
        T: Clone + Default,
    {
        if self.len + additional_rows > self.inner.len() {
            // Keep the scrollback over-allocation headroom (amortizes the
            // per-line growth as content scrolls into history), sourcing rows
            // from the recycle pool before allocating new ones.
            let realloc_size = self.inner.len() + max(additional_rows, MAX_CACHE_SIZE);
            self.refill_to(realloc_size, columns, true);
        }

        let from = self.len;
        self.len += additional_rows;
        self.ensure_cells(from, columns);
    }

    /// Give the rows from the `from`th in ring order to `len` the cells
    /// the ring's headroom rows come without: a row only costs memory
    /// once it's in use.
    #[inline]
    fn ensure_cells(&mut self, from: usize, columns: usize)
    where
        T: Default,
    {
        self.ensure_range(from, self.len, columns);
    }

    /// The same for rows `from..to` in ring order.
    #[inline]
    fn ensure_range(&mut self, from: usize, to: usize, columns: usize)
    where
        T: Default,
    {
        let n = self.inner.len();
        for i in from..to {
            let row = &mut self.inner[(self.zero + i) % n];
            if row.inner.is_empty() && row.packed.is_none() && columns > 0 {
                if row.inner.capacity() >= columns {
                    // A pooled row's buffer.
                    row.inner.resize_with(columns, T::default);
                } else {
                    row.inner = self.slabs.cells(columns);
                }
            }
        }
    }

    /// After a rotation by `count`: the rows it brought into the lines in
    /// use may be headroom ones, still without cells.
    #[inline]
    fn ensure_entrants(&mut self, count: isize, columns: usize)
    where
        T: Default,
    {
        let n = count.unsigned_abs().min(self.len);
        if count < 0 {
            self.ensure_range(0, n, columns);
        } else {
            self.ensure_range(self.len - n, self.len, columns);
        }
    }

    /// Grow `inner` up to `target` rows, reusing pooled row buffers first and
    /// then bulk-allocating the remainder. The new rows come last in ring
    /// order. They go in at the ring's `zero` and `zero` moves up past them,
    /// which shifts the rows after it once, where rotating the whole ring
    /// to `zero == 0` first would move them all through a cycle.
    #[inline]
    fn refill_to(&mut self, target: usize, columns: usize, lazy: bool)
    where
        T: Clone + Default,
    {
        if self.inner.len() >= target {
            return;
        }
        let add = target - self.inner.len();

        let mut rows = Vec::with_capacity(add);
        while rows.len() < add {
            match self.free.pop() {
                Some(mut row) => {
                    if lazy {
                        // Headroom: cells when it's used (`ensure_range`),
                        // the pooled buffer, if any, then.
                        row.recycle_blank();
                    } else {
                        row.inner.move_into(&mut self.slabs, columns);
                        row.recycle(columns);
                    }
                    rows.push(row);
                }
                None => break,
            }
        }
        if lazy {
            // Headroom: no cells until a row is used (`ensure_cells`).
            rows.resize_with(add, Row::default);
        } else {
            let slabs = &mut self.slabs;
            rows.resize_with(add, || Row::with_cells(slabs.cells(columns)));
        }

        if self.zero == 0 {
            self.inner.append(&mut rows);
        } else {
            self.inner.splice(self.zero..self.zero, rows);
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
        let len = self.inner.len();
        for _ in 0..count {
            self.inner[idx].set_dirty(true);
            idx = if idx == 0 { len - 1 } else { idx - 1 };
        }
    }

    /// The dirty bit of the row at `line` as it is stored: a compressed
    /// row's own, read without decoding it.
    #[inline]
    pub fn is_dirty(&self, line: Line) -> bool {
        self.inner[self.compute_index(line)].dirty()
    }

    /// The OSC 133 mark of the row at `line`, read without decoding a
    /// compressed row (it keeps its mark).
    #[inline]
    pub fn semantic_prompt(&self, line: Line) -> super::row::SemanticPrompt {
        self.inner[self.compute_index(line)].semantic_prompt()
    }

    /// Set the dirty bit of the row at `line` as it is stored: a
    /// compressed row stays compressed.
    #[inline]
    pub fn set_dirty(&mut self, line: Line, dirty: bool) {
        let index = self.compute_index(line);
        self.inner[index].set_dirty(dirty);
    }

    /// Iterate every stored row. Order is the raw ring order, not logical line
    /// order, which is fine for whole-buffer predicates and per-row edits that
    /// don't depend on position (the resize in-place fast paths). Rows as
    /// stored: a compressed one's cells are in its block (see
    /// [`Row::resolved`]), so it is crate-internal.
    #[inline]
    pub(crate) fn rows(&self) -> std::slice::Iter<'_, Row<T>> {
        self.inner.iter()
    }

    /// Grow every stored row to `columns`, in place, reusing each row's
    /// existing allocation where it already has the capacity. Used by the
    /// no-reflow column grow fast path.
    #[inline]
    pub fn grow_all_rows(&mut self, columns: usize)
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        for row in &mut self.inner {
            if row.inner.is_empty() && row.packed.is_none() {
                // Headroom, still without cells.
                continue;
            }
            row.unpack_into(&mut self.slabs);
            // Into a slot that has the room, not a buffer of its own.
            row.inner.move_into(&mut self.slabs, columns);
            row.grow(columns);
        }
    }

    /// Truncate every stored row to `columns`, in place. Used by the no-reflow
    /// column shrink fast path, where the caller has verified no row has
    /// content beyond `columns`.
    #[inline]
    pub fn shrink_all_rows(&mut self, columns: usize)
    where
        T: Clone + Default,
    {
        for row in &mut self.inner {
            if row.inner.is_empty() && row.packed.is_none() {
                continue;
            }
            row.unpack_into(&mut self.slabs);
            row.truncate_columns(columns);
        }
    }

    /// Swap two lines' rows.
    ///
    /// A plain `slice::swap`: a hand-rolled word loop here used to assume
    /// `Row`'s size in words, which differs between 64- and 32-bit targets
    /// (wasm) and changes with its fields; the compiler makes the same word
    /// copies of this.
    #[inline]
    pub fn swap(&mut self, a: Line, b: Line) {
        let a = self.compute_index(a);
        let b = self.compute_index(b);
        self.inner.swap(a, b);
    }

    /// Rotate the grid, moving all lines up/down in history.
    #[inline]
    pub fn rotate(&mut self, count: isize)
    where
        T: Default,
    {
        debug_assert!(count.unsigned_abs() <= self.inner.len());

        let len = self.inner.len();
        let columns = self.inner[self.zero].cell_count();
        self.zero = (self.zero as isize + count + len as isize) as usize % len;
        self.ensure_entrants(count, columns);
    }

    /// Rotate all existing lines down in history.
    ///
    /// This is a faster, specialized version of [`rotate_left`].
    ///
    /// [`rotate_left`]: https://doc.rust-lang.org/std/vec/struct.Vec.html#method.rotate_left
    #[inline]
    pub fn rotate_down(&mut self, count: usize)
    where
        T: Default,
    {
        self.rotate(count as isize);
    }

    /// Update the raw storage buffer.
    #[inline]
    pub fn replace_inner(&mut self, vec: Vec<Row<T>>) {
        self.len = vec.len();
        self.inner = vec;
        self.zero = 0;
        self.resume = None;
    }

    /// Remove all rows from storage.
    #[inline]
    pub fn take_all(&mut self) -> Vec<Row<T>> {
        self.truncate();

        let mut buffer = Vec::new();

        mem::swap(&mut buffer, &mut self.inner);
        self.len = 0;
        self.resume = None;

        buffer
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
        // Requires `zeroed` to be smaller than `self.inner.len() * 2`,
        // but both `self.zero` and `requested` are always smaller than `self.inner.len()`.
        if zeroed >= self.inner.len() {
            zeroed - self.inner.len()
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

        self.inner.rotate_left(self.zero);
        self.zero = 0;
    }
}

impl<T> Storage<T> {
    /// The row to read: its header, cells and marks (a compressed row's
    /// cells are read from its block).
    #[inline]
    pub fn row(&self, line: Line) -> RowRef<'_, T> {
        self.row_at(line).as_ref()
    }

    /// Replace the row at `line` (tests).
    #[cfg(test)]
    pub(crate) fn set_row(&mut self, line: Line, row: Row<T>) {
        let index = self.compute_index(line);
        self.inner[index] = row;
    }

    /// The row at `line`, a compressed one read from its block.
    #[inline]
    pub(crate) fn row_at(&self, line: Line) -> &Row<T> {
        self.inner[self.compute_index(line)].resolved()
    }

    /// The row's header, without touching its cells (a compressed row
    /// stays compressed).
    #[inline]
    pub fn hdr(&self, line: Line) -> RowHdr {
        self.inner[self.compute_index(line)].hdr
    }

    /// The row's header to change, without touching its cells.
    #[inline]
    pub fn hdr_mut(&mut self, line: Line) -> &mut RowHdr {
        let index = self.compute_index(line);
        &mut self.inner[index].hdr
    }
}

impl<T: Clone> Storage<T> {
    /// The row to write; a compressed one is made plain first.
    #[inline]
    pub fn row_mut(&mut self, line: Line) -> RowMut<'_, T> {
        self.row_at_mut(line).as_mut()
    }

    /// The row at `line` to change, a compressed one made plain first.
    #[inline]
    pub(crate) fn row_at_mut(&mut self, line: Line) -> &mut Row<T> {
        let index = self.compute_index(line);
        if self.inner[index].is_compressed() {
            self.unpack_at(index);
        }
        &mut self.inner[index]
    }

    /// The cell to write: the row's header follows (`occ`, the dirty bit).
    #[inline]
    pub fn cell_mut(&mut self, line: Line, column: Column) -> &mut T {
        &mut self.row_at_mut(line)[column]
    }
}

impl<T> Index<Line> for Storage<T> {
    type Output = RowCells<T>;

    /// The row's cells, a compressed row read from its block.
    #[inline]
    fn index(&self, index: Line) -> &RowCells<T> {
        RowCells::new(&self.row_at(index).inner)
    }
}

impl<T: Clone> IndexMut<Line> for Storage<T> {
    /// The row's cells to change, a compressed row made plain first. The
    /// header takes the whole row as written (`occ` the width, the dirty
    /// bit): a write that keeps `occ` precise goes through [`Self::row_mut`]
    /// or [`Self::cell_mut`].
    #[inline]
    fn index_mut(&mut self, index: Line) -> &mut RowCells<T> {
        let row = self.row_at_mut(index);
        row.hdr.set_occ(row.inner.len());
        row.hdr.or_fill_tail(true);
        row.hdr.set_dirty(true);
        RowCells::new_mut(&mut row.inner)
    }
}

impl<T: Clone + Default> Storage<T> {
    /// The row to overwrite whole: a compressed one comes back blank (its
    /// width kept) instead of decoded.
    #[inline]
    pub fn index_mut_discard(&mut self, index: Line) -> &mut Row<T> {
        let index = self.compute_index(index);
        let row = &mut self.inner[index];
        if row.is_compressed() {
            // Output recycling compressed history: cells from the slab
            // the rows before it took theirs from.
            self.resume = None;
            row.discard_packed_into(&mut self.slabs);
        }
        row
    }

    /// [`Self::row_mut`] for a row to overwrite whole: a compressed one
    /// comes back blank instead of decoded.
    #[inline]
    pub fn row_mut_discard(&mut self, line: Line) -> RowMut<'_, T> {
        self.index_mut_discard(line).as_mut()
    }

    /// Make every compressed row plain again (before a column resize,
    /// which rewrites every row).
    pub fn decompress_all(&mut self) {
        self.resume = None;
        // The spare rows past `len` go to the pool first (as `take_all`
        // would do): decoding them would be wasted.
        self.truncate();
        for row in &mut self.inner {
            row.unpack_into(&mut self.slabs);
        }
    }

    /// A blank row of `columns` cells, in a slab slot.
    pub(crate) fn new_row(&mut self, columns: usize) -> Row<T> {
        Row::with_cells(self.slabs.cells(columns))
    }
}

impl Storage<Square> {
    /// The raw index of the row `positive` rows up from the bottom line,
    /// past the lines in use too (the ring's spare rows, which keep rows
    /// that left the history for a later grow to show again).
    #[inline]
    fn ring_index(&self, positive: usize) -> usize {
        (self.zero + positive) % self.inner.len()
    }

    /// Compress the plain rows from `newest` rows up from the bottom line
    /// to the top of the ring (the oldest history, then the spare rows),
    /// `BLOCK_ROWS` at a time, at most `max_blocks` new blocks (`None`: no
    /// limit). First drops the decoded copies reads made of blocks there.
    /// A run of plain rows is compressed when it fills a block or a
    /// compressed row follows it; the newest ones wait for a full block.
    /// Returns whether rows were left plain for the limit; then `resume`
    /// keeps where it stopped, and a call on the same ring goes on from
    /// there (with its first pass over the ring done), so a pass in steps
    /// costs about what one call does.
    pub(crate) fn compress_from(
        &mut self,
        newest: usize,
        max_blocks: Option<usize>,
    ) -> bool {
        let mut resume = self.resume.take();
        let more = self.compress_rows(newest, max_blocks, &mut resume);
        self.resume = resume;
        self.slabs.release_unused();
        // Idle (this is the embedder's pass): nothing decoded for a read is
        // kept resident for the next one.
        self.slabs.pool().settle();
        more
    }

    fn compress_rows(
        &mut self,
        newest: usize,
        max_blocks: Option<usize>,
        resume: &mut Option<compress::Resume>,
    ) -> bool {
        let top = self.inner.len();
        if newest >= top {
            *resume = None;
            return false;
        }
        // Oldest first: the k-th row's raw index.
        let count = top - newest;
        let zero = self.zero;
        let order = move |k: usize| (zero + top - 1 - k) % top;
        // (Not `newest`: scrolling the viewport doesn't change where the
        // pass is in the ring, counted from the oldest row.)
        let ring = (zero, top, self.len);
        if let Some(at) = resume.take().filter(|r| r.ring == ring) {
            return self.encode_from(order, count, at.k, max_blocks, ring, resume);
        }

        let live = self.live_counts();
        self.unpack_sparse(&order, count, max_blocks.is_some(), &live);

        self.encode_from(order, count, 0, max_blocks, ring, resume)
    }

    /// How many rows still point at each encoding (the viewport's too), and
    /// how many it holds: its key to `(rows, of)`. One whose rows were
    /// mostly written (and so made plain) is unpacked whole and compressed
    /// again with them, so a few rows don't keep all of it. A block's rows
    /// sit together, so the last one looked up is nearly always the one.
    fn live_counts(&self) -> FxHashMap<*const compress::Encoded, (usize, usize)> {
        let mut live: FxHashMap<*const compress::Encoded, (usize, usize)> =
            FxHashMap::default();
        let mut run: Option<(*const compress::Encoded, usize, usize)> = None;
        let mut flush = |done: (*const compress::Encoded, usize, usize)| {
            live.entry(done.0).or_insert((0, done.2)).0 += done.1;
        };
        for row in &self.inner {
            let Some(block) = &row.packed else { continue };
            let key = Arc::as_ptr(&block.data);
            match &mut run {
                Some((k, rows, _)) if *k == key => *rows += 1,
                _ => {
                    if let Some(done) = run.take() {
                        flush(done);
                    }
                    run = Some((key, 1, block.len()));
                }
            }
        }
        if let Some(done) = run {
            flush(done);
        }
        live
    }

    /// Where, counting rows oldest first, the decoded blocks stay decoded:
    /// a pass in steps (while someone may be looking) keeps the decoded
    /// block just above the viewport: what's drawn reads a little past its
    /// top (a search's matches running into it), and dropped it would be
    /// decoded again by the next frame, and dropped again.
    fn keep_decoded_from(count: usize, stepped: bool) -> usize {
        if stepped {
            count.saturating_sub(BLOCK_ROWS)
        } else {
            count
        }
    }

    /// The first part of a compression pass, over the rows oldest first
    /// (`order`, `count` of them): rows of a sparse block (per `live`) are
    /// unpacked, to be compressed again with the rows around them. (The
    /// blocks reads decoded are unpacked as the encoding goes over them:
    /// a decoded block doesn't keep its encoding, like Ghostty's decoded
    /// pages, so it's encoded again, a block at a time, within the limit.)
    fn unpack_sparse(
        &mut self,
        order: &impl Fn(usize) -> usize,
        count: usize,
        stepped: bool,
        live: &FxHashMap<*const compress::Encoded, (usize, usize)>,
    ) {
        let sparse = |data: *const compress::Encoded| {
            live.get(&data).is_some_and(|&(rows, of)| rows * 2 < of)
        };
        // The last block looked up, and whether its rows are unpacked.
        let mut prev: Option<(*const Block<Square>, bool)> = None;
        let keep = Self::keep_decoded_from(count, stepped);
        for k in 0..count {
            let index = order(k);
            let row = &mut self.inner[index];
            let Some(block) = &row.packed else { continue };
            if k >= keep && block.is_decoded() {
                continue;
            }
            let key = Arc::as_ptr(block);
            let unpack = match prev {
                Some((p, unpack)) if p == key => unpack,
                _ => {
                    let unpack = sparse(Arc::as_ptr(&block.data));
                    prev = Some((key, unpack));
                    unpack
                }
            };
            if unpack {
                row.unpack_into(&mut self.slabs);
            }
        }
    }

    /// The run of plain rows starting at the `k`-th (oldest first), at most
    /// a block of them, as their raw indices; `k` moves past them. The rows
    /// of a decoded block before `keep` (see [`Self::keep_decoded_from`])
    /// are unpacked into it. Empty when the row at `k` is compressed, or
    /// has no cells (headroom).
    fn next_run(
        &mut self,
        order: &impl Fn(usize) -> usize,
        count: usize,
        keep: usize,
        k: &mut usize,
        run: &mut Vec<usize>,
    ) {
        run.clear();
        while *k < count && run.len() < BLOCK_ROWS {
            let index = order(*k);
            let row = &mut self.inner[index];
            match &row.packed {
                Some(block) if block.is_decoded() && *k < keep => {
                    row.unpack_into(&mut self.slabs);
                }
                Some(_) => break,
                None if row.inner.is_empty() => break,
                None => {}
            }
            run.push(index);
            *k += 1;
        }
    }

    /// The encoding part of [`Self::compress_from`], from the `k`-th row.
    fn encode_from(
        &mut self,
        order: impl Fn(usize) -> usize,
        count: usize,
        mut k: usize,
        max_blocks: Option<usize>,
        ring: (usize, usize, usize),
        resume: &mut Option<compress::Resume>,
    ) -> bool {
        let keep = Self::keep_decoded_from(count, max_blocks.is_some());
        let mut made = 0;
        let mut run = Vec::with_capacity(BLOCK_ROWS);
        while k < count {
            self.next_run(&order, count, keep, &mut k, &mut run);
            let full = run.len() == BLOCK_ROWS;
            let before_packed = k < count;
            if run.is_empty() || !(full || before_packed) {
                // A compressed row, or the newest rows short of a block.
                k += 1;
                continue;
            }
            if max_blocks.is_some_and(|max| made >= max) {
                *resume = Some(compress::Resume {
                    ring,
                    k: k - run.len(),
                });
                return true;
            }
            let rows: Vec<&Row<Square>> = run.iter().map(|&j| &self.inner[j]).collect();
            let block = Arc::new(compress::encode(&rows, self.slabs.pool()));
            for (at, &j) in run.iter().enumerate() {
                let row = &mut self.inner[j];
                row.inner = super::cells::Cells::new();
                row.packed_at = at as u16;
                row.packed = Some(block.clone());
            }
            made += 1;
        }
        false
    }

    /// What the rows from `newest` up to the top of the ring take,
    /// compressed and not.
    pub(crate) fn memory_from(&self, newest: usize) -> HistoryMemory {
        let mut m = HistoryMemory::default();
        // Rows of one encoding can be in two blocks (a copy without the
        // decoded rows, and the one rows below `newest` keep): each is
        // counted once.
        let mut blocks: rustc_hash::FxHashSet<*const Block<Square>> = Default::default();
        let mut encoded: rustc_hash::FxHashSet<*const compress::Encoded> =
            Default::default();
        let mut last: *const Block<Square> = std::ptr::null();
        for p in newest..self.inner.len() {
            let row = &self.inner[self.ring_index(p)];
            match &row.packed {
                // Headroom rows hold nothing yet.
                None if row.inner.is_empty() => {}
                None => m.plain_rows += 1,
                Some(block) => {
                    m.compressed_rows += 1;
                    let key = Arc::as_ptr(block);
                    if key == last || !blocks.insert(key) {
                        last = key;
                        continue;
                    }
                    last = key;
                    m.decoded_bytes += block.decoded_bytes();
                    let data = Arc::as_ptr(&block.data);
                    if encoded.insert(data) {
                        m.compressed_bytes += block.encoded_bytes();
                    }
                }
            }
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use crate::crosswords::grid::row::Row;
    use crate::crosswords::grid::storage::{Storage, MAX_CACHE_SIZE};
    use crate::crosswords::{Column, Line};

    #[test]
    fn with_capacity() {
        let storage = Storage::<char>::with_capacity(3, 1);

        assert_eq!(storage.inner.len(), 3);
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

        assert_eq!(*storage.row_at(Line(0)), filled_row('2'));
        assert_eq!(*storage.row_at(Line(1)), filled_row('0'));
        assert_eq!(*storage.row_at(Line(2)), filled_row('1'));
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
        assert_eq!(storage.inner.len(), 3);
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
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('-')],
            zero: 0,
            visible_lines: 3,
            len: 3,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Grow buffer.
        storage.grow_visible_lines(4);

        // Make sure the result is correct.
        let mut expected = Storage {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('-')],
            zero: 0,
            visible_lines: 4,
            len: 4,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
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
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('-'), filled_row('0'), filled_row('1')],
            zero: 1,
            visible_lines: 3,
            len: 3,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Grow buffer.
        storage.grow_visible_lines(4);

        // Make sure the result is correct.
        let mut expected = Storage {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('-')],
            zero: 0,
            visible_lines: 4,
            len: 4,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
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
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('2'), filled_row('0'), filled_row('1')],
            zero: 1,
            visible_lines: 3,
            len: 3,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Storage {
            inner: vec![filled_row('2'), filled_row('0'), filled_row('1')],
            zero: 1,
            visible_lines: 2,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(storage.inner, expected.inner);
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
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('2')],
            zero: 0,
            visible_lines: 3,
            len: 3,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Storage {
            inner: vec![filled_row('0'), filled_row('1'), filled_row('2')],
            zero: 0,
            visible_lines: 2,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(storage.inner, expected.inner);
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
        let mut storage: Storage<char> = Storage {
            inner: vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            zero: 2,
            visible_lines: 6,
            len: 6,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Shrink buffer.
        storage.shrink_visible_lines(2);

        // Make sure the result is correct.
        let expected = Storage {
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
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(storage.inner, expected.inner);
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
        let mut storage: Storage<char> = Storage {
            inner: vec![
                filled_row('4'),
                filled_row('5'),
                filled_row('0'),
                filled_row('1'),
                filled_row('2'),
                filled_row('3'),
            ],
            zero: 2,
            visible_lines: 1,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Truncate buffer.
        storage.truncate();

        // Make sure the result is correct.
        let expected = Storage {
            inner: vec![filled_row('0'), filled_row('1')],
            zero: 0,
            visible_lines: 1,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(storage.inner, expected.inner);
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
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('1'), filled_row('2'), filled_row('0')],
            zero: 2,
            visible_lines: 1,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Truncate buffer.
        storage.truncate();

        // Make sure the result is correct.
        let expected = Storage {
            inner: vec![filled_row('0'), filled_row('1')],
            zero: 0,
            visible_lines: 1,
            len: 2,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.visible_lines, expected.visible_lines);
        assert_eq!(storage.inner, expected.inner);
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
        let mut storage: Storage<char> = Storage {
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
            len: 6,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Shrink buffer.
        storage.shrink_lines(3);

        // Make sure the result after shrinking is correct.
        let shrinking_expected = Storage {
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
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };
        assert_eq!(storage.inner, shrinking_expected.inner);
        assert_eq!(storage.zero, shrinking_expected.zero);
        assert_eq!(storage.len, shrinking_expected.len);

        // Grow buffer.
        storage.initialize(1, 1);

        // Make sure the previously freed elements are reused.
        let growing_expected = Storage {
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
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        assert_eq!(storage.inner, growing_expected.inner);
        assert_eq!(storage.zero, growing_expected.zero);
        assert_eq!(storage.len, growing_expected.len);
    }

    #[test]
    fn initialize() {
        // Setup storage area.
        let mut storage: Storage<char> = Storage {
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
            len: 6,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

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
        let expected_storage = Storage {
            inner: expected_inner,
            zero: 0,
            visible_lines: 0,
            len: 9,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        assert_eq!(storage.len, expected_storage.len);
        assert_eq!(in_ring_order(&storage), expected_storage.inner);
    }

    #[test]
    fn initialize_with_square() {
        use crate::crosswords::Square;

        // Setup storage area.
        let mut storage: Storage<Square> = Storage {
            inner: vec![
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
                Row::default(),
            ],
            zero: 2,
            visible_lines: 25,
            len: 6,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        // Initialize additional lines.
        let init_size = 5;
        storage.initialize(init_size, 1);

        // Generate expected grid.
        let expected_inner = vec![
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
            Row::default(),
        ];
        let expected_storage: Storage<Square> = Storage {
            inner: expected_inner,
            zero: 0,
            visible_lines: 25,
            len: 11,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        assert_eq!(storage.len, expected_storage.len);
        assert_eq!(storage.visible_lines, expected_storage.visible_lines);
        assert!(storage.inner.len() >= storage.len);
    }

    #[test]
    fn rotate_wrap_zero() {
        let mut storage: Storage<char> = Storage {
            inner: vec![filled_row('-'), filled_row('-'), filled_row('-')],
            zero: 2,
            visible_lines: 0,
            len: 3,
            free: Vec::new(),
            slabs: Default::default(),
            resume: None,
        };

        storage.rotate(2);

        assert!(storage.zero < storage.inner.len());
    }

    /// The ring's headroom has no cells until its rows are in use, and a
    /// grid scrolling through all of it never meets one without.
    #[test]
    fn headroom_rows_get_cells_when_they_come_into_use() {
        let mut storage: Storage<crate::crosswords::square::Square> =
            Storage::with_capacity(3, 4);
        storage.initialize(1, 4);
        let empty = |s: &Storage<crate::crosswords::square::Square>| {
            s.inner.iter().filter(|r| r.inner.is_empty()).count()
        };
        assert_eq!(storage.len, 4);
        assert_eq!(empty(&storage), MAX_CACHE_SIZE - 1);
        // Scroll past all the headroom, one line at a time.
        for _ in 0..3 * MAX_CACHE_SIZE {
            storage.initialize(1, 4);
            storage.rotate(-1);
            let bottom = storage.compute_index(Line(2));
            assert_eq!(storage.inner[bottom].len(), 4);
        }
        // The lines in use all have their cells.
        for i in 0..storage.len {
            let row = &storage.inner[(storage.zero + i) % storage.inner.len()];
            assert_eq!(row.len(), 4, "row {i}");
        }
    }

    /// The rows in ring order, from `zero`: growing the ring may leave
    /// `zero` anywhere, the order is what matters.
    fn in_ring_order<T: Clone>(s: &Storage<T>) -> Vec<Row<T>> {
        let n = s.inner.len();
        (0..n).map(|i| s.inner[(s.zero + i) % n].clone()).collect()
    }

    fn filled_row(content: char) -> Row<char> {
        let mut row = Row::new(1);
        row[Column(0)] = content;
        row
    }

    // Rows truncated off the ring wait in the pool, up to MAX_CACHE_SIZE
    // of them, and a later growth takes them back blank at the current
    // width, in slab slots.
    #[test]
    fn truncated_rows_are_pooled_and_handed_back_blank() {
        let mut storage = Storage::<char>::with_capacity(3, 2);
        storage.initialize(1500, 2);
        assert_eq!(storage.len, 1503);
        assert_eq!(storage.inner.len(), 1503);
        for row in &mut storage.inner[400..1500] {
            row[Column(0)] = 'x';
            row[Column(1)] = 'y';
        }

        // Shrinking far enough past the cache headroom truncates the
        // ring: the rows past `len` go to the pool, the excess is freed.
        storage.shrink_lines(1200);
        assert_eq!(storage.len, 303);
        assert_eq!(storage.inner.len(), 303);
        assert_eq!(storage.free.len(), MAX_CACHE_SIZE);
        // Pooled rows let go of their slab slots (the slabs go once all
        // their rows did).
        assert!(storage.free.iter().all(|row| row.inner.is_empty()));

        // Growing again drains the pool: the row that comes into use gets
        // cells in a slab slot, blank; the headroom rows get theirs when
        // they come into use.
        storage.initialize(1, 2);
        assert_eq!(storage.len, 304);
        assert_eq!(storage.inner.len(), 303 + MAX_CACHE_SIZE);
        assert!(storage.free.is_empty());
        let used = &storage.inner[303];
        assert!(used.inner.in_slab());
        assert_eq!(used.inner.len(), 2);
        assert!(
            used.inner.iter().all(|c| *c == char::default()),
            "a recycled row is blank"
        );
        assert_eq!(used.occ(), 0);
        for row in &storage.inner[304..] {
            assert!(row.inner.is_empty(), "headroom has no cells yet");
            assert_eq!(row.occ(), 0);
        }
    }

    // The pool never grows past MAX_CACHE_SIZE: a second truncation
    // with the pool already full frees the rows instead.
    #[test]
    fn the_pool_is_capped() {
        let mut storage = Storage::<char>::with_capacity(3, 1);
        storage.initialize(4000, 1);
        storage.shrink_lines(1500);
        assert_eq!(storage.free.len(), MAX_CACHE_SIZE);
        let pooled: Vec<*const char> =
            storage.free.iter().map(|row| row.inner.as_ptr()).collect();
        storage.shrink_lines(1500);
        assert_eq!(storage.free.len(), MAX_CACHE_SIZE);
        let still: Vec<*const char> =
            storage.free.iter().map(|row| row.inner.as_ptr()).collect();
        assert_eq!(pooled, still, "a full pool keeps what it had");
    }
}
