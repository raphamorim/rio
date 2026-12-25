// grid/row.rs was originally taken from Alacritty
// https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/grid/row.rs
// which is licensed under Apache 2.0 license.

use crate::crosswords::grid::marks::Marks;
use crate::crosswords::grid::view::{MarksMut, RowMut, RowRef};
use crate::crosswords::grid::GridSquare;
use crate::crosswords::Column;
use core::cmp::min;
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

impl SemanticPrompt {
    /// The mark of a row that holds cells of both: a prompt start wins
    /// over a continuation, which wins over none. A wrong start only adds
    /// a stop when jumping between prompts, but a wrong continuation
    /// would skip a prompt.
    #[inline]
    pub fn combine(self, other: SemanticPrompt) -> SemanticPrompt {
        use SemanticPrompt::*;
        match (self, other) {
            (Prompt, _) | (_, Prompt) => Prompt,
            (PromptContinuation, _) | (_, PromptContinuation) => PromptContinuation,
            _ => None,
        }
    }
}

bitflags::bitflags! {
    /// Rarely set per-row marks, packed into one byte.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RowFlags: u8 {
        /// Some cell holds a kitty Unicode placeholder (U+10EEEE); the
        /// renderer skips the placeholder scan on rows without it.
        const KITTY_VIRTUAL_PLACEHOLDER = 1 << 0;
        /// The command of this row's prompt started (OSC 133 `C`).
        const COMMAND_START = 1 << 1;
    }
}

/// A row's metadata in one `u64` (a cells location and flag bits): what
/// the grid keeps for a row beside its cells. Bits 0..16 `occ`, 16.. the flags below, 32..64 the cells'
/// location in the storage's pages (`NO_LOC` for a row that has none, and
/// for the rows of a [`Row`] of its own).
///
/// `has_extras`, `has_styles` and `fill_tail` are hints that never have
/// false negatives: sweeps and fast paths rely on them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowHeader(u64);

impl Default for RowHeader {
    /// Nothing set, no cells location.
    fn default() -> Self {
        RowHeader((super::pages::NO_LOC as u64) << Self::LOC_SHIFT)
    }
}

impl RowHeader {
    /// A blank row: nothing written, dirty so its first snapshot happens.
    pub(crate) const NEW: RowHeader =
        RowHeader(Self::DIRTY | (super::pages::NO_LOC as u64) << Self::LOC_SHIFT);

    const OCC: u64 = 0xffff;
    const DIRTY: u64 = 1 << 16;
    const HAS_EXTRAS: u64 = 1 << 17;
    const HAS_STYLES: u64 = 1 << 18;
    const FILL_TAIL: u64 = 1 << 19;
    const KITTY: u64 = 1 << 20;
    const COMMAND_START: u64 = 1 << 21;
    const PROMPT_SHIFT: u32 = 22;
    const PROMPT: u64 = 0b11 << Self::PROMPT_SHIFT;
    const HAS_MARKS: u64 = 1 << 24;
    const LOC_SHIFT: u32 = 32;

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

    /// A write to the first `end` cells of a row of `len` (`None`: all of
    /// them): `occ`, the fill hint and the dirty bit follow.
    #[inline]
    pub(crate) fn touch(&mut self, len: usize, end: Option<usize>) {
        match end {
            Some(end) => {
                self.set_occ(std::cmp::max(self.occ(), end));
                if end >= len {
                    self.or_fill_tail(true);
                }
            }
            None => {
                self.set_occ(len);
                self.or_fill_tail(true);
            }
        }
        self.set_dirty(true);
    }

    /// Where the row's cells are in the storage's pages.
    #[inline]
    pub(crate) fn loc(self) -> u32 {
        (self.0 >> Self::LOC_SHIFT) as u32
    }

    #[inline]
    pub(super) fn set_loc(&mut self, loc: u32) {
        self.0 = (self.0 & 0xffff_ffff) | (loc as u64) << Self::LOC_SHIFT;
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

/// A row of its own: cells, header and marks, as the renderer's buffers,
/// a reflow and the tests hold them. The grid's rows are not `Row`s: the
/// storage keeps each one's header in its ring and its cells in a page
/// ([`RowRef`], [`RowMut`]).
#[derive(Clone, Debug)]
pub struct Row<T> {
    /// The cells.
    pub inner: Vec<T>,

    /// What else the row keeps: `occ`, the dirty bit, the hints and the
    /// prompt mark ([`RowHeader`]; see the accessors below).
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
    pub(crate) header: RowHeader,
    marks: Marks,
}

impl<T> Default for Row<T> {
    fn default() -> Self {
        Self::with_cells(Vec::new())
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

        Row::with_cells(inner)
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
        self.inner.clear();
        self.inner.extend_from_slice(src.cells);
        self.header.set_occ(src.header.occ());
        self.header.set_flags(src.header.flags());
        self.header.set_has_extras(src.header.has_extras());
        self.header.set_has_styles(src.header.has_styles());
        self.header.set_prompt(src.header.prompt());
        self.header.set_fill_tail(src.header.fill_tail());
        self.marks.copy_from(src.marks);
    }

    /// A row of its own with a copy of `src`'s cells, header and marks.
    pub fn from_ref(src: RowRef<'_, T>) -> Row<T> {
        let mut row = Row::default();
        row.copy_from_ref(src);
        row.header.set_dirty(src.header.dirty());
        row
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

    /// [`Self::shrink_with_marks`] writing the cells it takes off into `out`
    /// (a buffer to reuse, cleared first). Nothing taken off gives `out`
    /// back.
    pub(crate) fn shrink_into(
        &mut self,
        columns: usize,
        mut out: Vec<T>,
    ) -> Result<(Vec<T>, Marks), Vec<T>>
    where
        T: Clone + GridSquare,
    {
        if self.inner.len() <= columns {
            return Err(out);
        }

        out.clear();
        out.extend_from_slice(&self.inner[columns..]);
        self.inner.truncate(columns);
        let index = out
            .iter()
            .rposition(|c| !c.is_empty() && !c.is_fill())
            .map_or(0, |i| i + 1);
        out.truncate(index);
        let mut marks = self.marks.split_off(columns);
        marks.truncate(index);

        self.or_fill_tail(self.occ() >= columns);
        self.set_occ(min(self.occ(), columns));
        self.set_dirty(true);

        if out.is_empty() {
            Err(out)
        } else {
            Ok((out, marks))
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

/// What a row's header says after `added` went on the end of its cells
/// (`cells` is the row's cells after that).
#[inline]
pub(super) fn after_append<T>(header: &mut RowHeader, cells: &[T], added: &[T])
where
    T: Default + PartialEq + GridSquare,
{
    if !added.is_empty() {
        header.set_fill_tail(ends_with_fill(cells));
    }
    header.set_occ(header.occ() + added.len());
    header.set_dirty(true);
    header.set_has_extras(true);
    header.or_has_styles(added.iter().any(GridSquare::carries_style));
}

impl RowHeader {
    /// Written since the renderer's snapshot last cleared it.
    #[inline]
    pub fn dirty(self) -> bool {
        self.get(RowHeader::DIRTY)
    }

    #[inline]
    pub fn set_dirty(&mut self, on: bool) {
        self.set(RowHeader::DIRTY, on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_dirty(&mut self, on: bool) {
        if on {
            self.set(RowHeader::DIRTY, true);
        }
    }

    /// Some cell may carry an extras id (a hint without false negatives).
    #[inline]
    pub fn has_extras(self) -> bool {
        self.get(RowHeader::HAS_EXTRAS)
    }

    #[inline]
    pub fn set_has_extras(&mut self, on: bool) {
        self.set(RowHeader::HAS_EXTRAS, on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_extras(&mut self, on: bool) {
        if on {
            self.set(RowHeader::HAS_EXTRAS, true);
        }
    }

    /// Some cell may carry a non-default style id (a hint without false
    /// negatives).
    #[inline]
    pub fn has_styles(self) -> bool {
        self.get(RowHeader::HAS_STYLES)
    }

    #[inline]
    pub fn set_has_styles(&mut self, on: bool) {
        self.set(RowHeader::HAS_STYLES, on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_styles(&mut self, on: bool) {
        if on {
            self.set(RowHeader::HAS_STYLES, true);
        }
    }

    /// The last cell may be a non-default fill.
    #[inline]
    pub fn fill_tail(self) -> bool {
        self.get(RowHeader::FILL_TAIL)
    }

    #[inline]
    pub fn set_fill_tail(&mut self, on: bool) {
        self.set(RowHeader::FILL_TAIL, on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_fill_tail(&mut self, on: bool) {
        if on {
            self.set(RowHeader::FILL_TAIL, true);
        }
    }

    /// The storage keeps marks for some cell of the row (a hint without
    /// false negatives: the lookup is skipped without it).
    #[inline]
    pub fn has_marks(self) -> bool {
        self.get(RowHeader::HAS_MARKS)
    }

    #[inline]
    pub fn set_has_marks(&mut self, on: bool) {
        self.set(RowHeader::HAS_MARKS, on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_marks(&mut self, on: bool) {
        if on {
            self.set(RowHeader::HAS_MARKS, true);
        }
    }
}

impl<T> Row<T> {
    #[inline]
    pub fn dirty(&self) -> bool {
        self.header.dirty()
    }

    #[inline]
    pub fn set_dirty(&mut self, on: bool) {
        self.header.set_dirty(on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_dirty(&mut self, on: bool) {
        self.header.or_dirty(on);
    }

    #[inline]
    pub fn has_extras(&self) -> bool {
        self.header.has_extras()
    }

    #[inline]
    pub fn set_has_extras(&mut self, on: bool) {
        self.header.set_has_extras(on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_extras(&mut self, on: bool) {
        self.header.or_has_extras(on);
    }

    #[inline]
    pub fn has_styles(&self) -> bool {
        self.header.has_styles()
    }

    #[inline]
    pub fn set_has_styles(&mut self, on: bool) {
        self.header.set_has_styles(on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_styles(&mut self, on: bool) {
        self.header.or_has_styles(on);
    }

    #[inline]
    pub fn fill_tail(&self) -> bool {
        self.header.fill_tail()
    }

    #[inline]
    pub fn set_fill_tail(&mut self, on: bool) {
        self.header.set_fill_tail(on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_fill_tail(&mut self, on: bool) {
        self.header.or_fill_tail(on);
    }

    #[inline]
    pub fn has_marks(&self) -> bool {
        self.header.has_marks()
    }

    #[inline]
    pub fn set_has_marks(&mut self, on: bool) {
        self.header.set_has_marks(on);
    }

    /// `|=`: sets it if `on`, never clears it.
    #[inline]
    pub fn or_has_marks(&mut self, on: bool) {
        self.header.or_has_marks(on);
    }
}

#[allow(clippy::len_without_is_empty)]
impl<T> Row<T> {
    /// A blank row on `cells` (all default).
    #[inline]
    pub(crate) fn with_cells(inner: Vec<T>) -> Row<T> {
        Row {
            inner,
            header: RowHeader::NEW,
            marks: Marks::default(),
        }
    }

    /// A view of the row for reading.
    #[inline]
    pub fn as_ref(&self) -> RowRef<'_, T> {
        RowRef {
            header: self.header,
            cells: &self.inner,
            marks: &self.marks,
        }
    }

    /// A view of the row for writing.
    #[inline]
    pub fn as_mut(&mut self) -> RowMut<'_, T> {
        RowMut {
            header: &mut self.header,
            cells: &mut self.inner,
            marks: MarksMut::Row(&mut self.marks),
        }
    }

    /// The OSC 133 prompt mark of the row.
    #[inline]
    pub fn semantic_prompt(&self) -> SemanticPrompt {
        self.header.prompt()
    }

    #[inline]
    pub fn set_semantic_prompt(&mut self, prompt: SemanticPrompt) {
        self.header.set_prompt(prompt);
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
        self.header.flags()
    }

    #[inline]
    pub fn set_flags(&mut self, flags: RowFlags) {
        self.header.set_flags(flags);
    }

    #[inline]
    pub fn remove_flags(&mut self, flags: RowFlags) {
        self.header.set_flags(self.header.flags() - flags);
    }

    #[inline]
    pub fn insert_flags(&mut self, flags: RowFlags) {
        self.header.set_flags(self.header.flags() | flags);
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
    pub(crate) fn occ(&self) -> usize {
        self.header.occ()
    }

    #[inline]
    pub(crate) fn set_occ(&mut self, occ: usize) {
        self.header.set_occ(occ);
    }

    #[inline]
    pub fn from_vec(vec: Vec<T>, occ: usize) -> Row<T>
    where
        T: GridSquare + Default + PartialEq,
    {
        let has_styles = vec.iter().any(GridSquare::carries_style);
        let fill_tail = ends_with_fill(&vec);
        let mut header = RowHeader::NEW;
        header.set_occ(occ);
        header.set(RowHeader::HAS_EXTRAS, true);
        header.set(RowHeader::HAS_STYLES, has_styles);
        header.set(RowHeader::FILL_TAIL, fill_tail);
        Row {
            inner: vec,
            header,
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
        self.header.set_occ(self.inner.len());
        self.header.set_fill_tail(true);
        self.header.set_dirty(true);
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
        T: Clone + Default + PartialEq + GridSquare,
    {
        let front = src.marks.take_front(count);
        self.append_cells(&src.inner[..count], front);

        src.inner.drain(..count);
        src.set_occ(src.occ().saturating_sub(count));
        src.set_dirty(true);
    }

    /// Add `cells` (with their `marks`, by column within them) to the end
    /// of the row.
    #[inline]
    pub fn append_cells(&mut self, cells: &[T], marks: Marks)
    where
        T: Clone + Default + PartialEq + GridSquare,
    {
        let count = cells.len();
        self.inner.extend_from_slice(cells);
        after_append(&mut self.header, &self.inner, cells);
        let offset = self.inner.len() - count;
        self.marks.append_shifted(marks, offset);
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

        vec.append(&mut self.inner);
        self.inner = vec;
    }

    /// Write `blank` to `start..end`, lowering `occ` when the tail is fill.
    #[inline]
    pub fn fill_cells(&mut self, start: usize, end: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        self.as_mut().fill_cells(start, end, blank);
    }

    /// Delete `count` cells at `start`, shifting the cells before `end`
    /// left and filling the gap this leaves before `end` with `blank`.
    /// The cells from `end` on (a right margin) stay as they are.
    #[inline]
    pub fn delete_cells(&mut self, start: usize, end: usize, count: usize, blank: T)
    where
        T: Copy + Default + PartialEq + GridSquare,
    {
        self.as_mut().delete_cells(start, end, count, blank);
    }

    /// Insert `count` copies of `blank` at `start`, dropping the cells
    /// shifted to `end` or past it. The cells from `end` on (a right
    /// margin) stay as they are.
    #[inline]
    pub fn insert_cells(&mut self, start: usize, end: usize, count: usize, blank: T)
    where
        T: Copy + PartialEq,
    {
        self.as_mut().insert_cells(start, end, count, blank);
    }

    #[inline]
    pub fn front_split_off(&mut self, at: usize) -> Vec<T> {
        self.set_occ(self.occ().saturating_sub(at));
        self.set_dirty(true);

        let tail = self.inner.split_off(at);
        let split = std::mem::replace(&mut self.inner, tail);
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
        self.as_mut().into_iter()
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
        self.as_mut().touch(Some(*index + 1));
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
        self.as_mut().touch(Some(*index.end));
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
        self.as_mut().touch(Some(*index.end));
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
        self.as_mut().touch(None);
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
        self.as_mut().touch(None);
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
        self.as_mut().touch(Some(*index.end + 1));
        &mut self.inner[..=(index.end.0)]
    }
}
