//! Zero-width marks (combining marks, variation selectors, ZWJ
//! continuations) of a row's cells, keyed by column. A cell's marks
//! apply only while it carries `CellFlags::GRAPHEME`; an entry left
//! behind by an overwrite is never read and is replaced by the next
//! cell that starts a cluster in that column.

use smallvec::SmallVec;

pub type MarkList = SmallVec<[char; 4]>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::box_collection)]
pub struct Marks(Option<Box<Vec<(u16, MarkList)>>>);

/// The marks of the rows that have some, by cells location (`loc`): a
/// table per page, found by the page's index, then the slot in it: no
/// hashing, and a page without marks has no table.
#[derive(Clone, Debug, Default)]
pub(crate) struct MarksTable(Vec<Option<Box<[Marks]>>>);

impl MarksTable {
    #[inline]
    fn split(loc: u32) -> (usize, usize) {
        (
            loc as usize / super::pages::PAGE_ROWS,
            loc as usize % super::pages::PAGE_ROWS,
        )
    }

    #[inline]
    pub(crate) fn get(&self, loc: u32) -> Option<&Marks> {
        let (p, slot) = Self::split(loc);
        self.0.get(p)?.as_ref().map(|t| &t[slot])
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, loc: u32) -> Option<&mut Marks> {
        let (p, slot) = Self::split(loc);
        self.0.get_mut(p)?.as_mut().map(|t| &mut t[slot])
    }

    /// The row's marks to change: its table is made if it had none.
    #[inline]
    pub(crate) fn entry(&mut self, loc: u32) -> &mut Marks {
        let (p, slot) = Self::split(loc);
        if !self.0.get(p).is_some_and(Option::is_some) {
            self.make_table(p);
        }
        match &mut self.0[p] {
            Some(table) => &mut table[slot],
            None => unreachable!("the table was just made"),
        }
    }

    /// The table of page `p`, made (the rows of one page share it).
    #[cold]
    #[inline(never)]
    fn make_table(&mut self, p: usize) {
        if p >= self.0.len() {
            self.0.resize_with(p + 1, || None);
        }
        self.0[p].get_or_insert_with(|| {
            (0..super::pages::PAGE_ROWS)
                .map(|_| Marks::default())
                .collect()
        });
    }

    /// Take the row's marks (none left behind).
    #[inline]
    pub(crate) fn remove(&mut self, loc: u32) -> Option<Marks> {
        self.get_mut(loc).map(std::mem::take)
    }

    pub(crate) fn insert(&mut self, loc: u32, marks: Marks) {
        *self.entry(loc) = marks;
    }
}

/// What a row without marks reads as.
pub(crate) static NO_MARKS: Marks = Marks::EMPTY;

impl Marks {
    /// No marks, usable in a `static`.
    const EMPTY: Marks = Marks(None);

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(|v| v.is_empty())
    }

    #[inline]
    fn find(entries: &[(u16, MarkList)], col: usize) -> Result<usize, usize> {
        let col = col as u16;
        match entries.last() {
            Some(&(last, _)) if last == col => Ok(entries.len() - 1),
            Some(&(last, _)) if last < col => Err(entries.len()),
            _ => entries.binary_search_by_key(&col, |&(c, _)| c),
        }
    }

    /// The marks stored for `col`. Meaningful only when the cell at
    /// `col` carries `CellFlags::GRAPHEME`.
    #[inline]
    pub fn get(&self, col: usize) -> &[char] {
        match &self.0 {
            Some(v) => match Self::find(v, col) {
                Ok(i) => &v[i].1,
                Err(_) => &[],
            },
            None => &[],
        }
    }

    /// Append `c` to the marks of `col`. `fresh` starts a new list,
    /// dropping whatever an earlier cell in that column left behind.
    pub fn push(&mut self, col: usize, c: char, fresh: bool) {
        let v = self.0.get_or_insert_with(Default::default);
        match Self::find(v, col) {
            Ok(i) => {
                if fresh {
                    v[i].1.clear();
                }
                v[i].1.push(c);
            }
            Err(i) => {
                let mut list = MarkList::new();
                list.push(c);
                v.insert(i, (col as u16, list));
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        if let Some(v) = &mut self.0 {
            v.clear();
        }
    }

    #[inline]
    pub fn remove(&mut self, col: usize) -> MarkList {
        if let Some(v) = &mut self.0 {
            if let Ok(i) = Self::find(v, col) {
                return v.remove(i).1;
            }
        }
        MarkList::new()
    }

    #[inline]
    pub fn set(&mut self, col: usize, list: MarkList) {
        if list.is_empty() {
            self.remove(col);
            return;
        }
        let v = self.0.get_or_insert_with(Default::default);
        match Self::find(v, col) {
            Ok(i) => v[i].1 = list,
            Err(i) => v.insert(i, (col as u16, list)),
        }
    }

    /// Drop the entries for `start..end`.
    #[inline]
    pub fn clear_range(&mut self, start: usize, end: usize) {
        if let Some(v) = &mut self.0 {
            if !v.is_empty() {
                v.retain(|&(c, _)| (c as usize) < start || (c as usize) >= end);
            }
        }
    }

    /// Drop the entries at or after `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.clear_range(len, usize::MAX);
    }

    /// Cells `start..start + count` were deleted and the rest before
    /// `end` shifted left. Entries from `end` on stay.
    pub fn delete(&mut self, start: usize, count: usize, end: usize) {
        let Some(v) = &mut self.0 else { return };
        if v.is_empty() || count == 0 {
            return;
        }
        v.retain_mut(|(c, _)| {
            let col = *c as usize;
            if col < start || col >= end {
                true
            } else if col < start + count {
                false
            } else {
                *c = (col - count) as u16;
                true
            }
        });
    }

    /// `count` cells were inserted at `start`, shifting the rest before
    /// `end` right and dropping cells pushed to `end` or past it.
    /// Entries from `end` on stay.
    pub fn insert(&mut self, start: usize, count: usize, end: usize) {
        let Some(v) = &mut self.0 else { return };
        if v.is_empty() || count == 0 {
            return;
        }
        v.retain_mut(|(c, _)| {
            let col = *c as usize;
            if col < start || col >= end {
                true
            } else if col + count < end {
                *c = (col + count) as u16;
                true
            } else {
                false
            }
        });
    }

    /// Take the entries at or after `at`, rebased to column 0.
    pub fn split_off(&mut self, at: usize) -> Marks {
        let Some(v) = &mut self.0 else {
            return Marks::default();
        };
        let i = v.partition_point(|&(c, _)| (c as usize) < at);
        if i == v.len() {
            return Marks::default();
        }
        let mut tail = v.split_off(i);
        for (c, _) in &mut tail {
            *c -= at as u16;
        }
        Marks(Some(Box::new(tail)))
    }

    /// Take the entries before `count` and shift the rest left by it.
    pub fn take_front(&mut self, count: usize) -> Marks {
        let Some(v) = &mut self.0 else {
            return Marks::default();
        };
        if v.is_empty() {
            return Marks::default();
        }
        let i = v.partition_point(|&(c, _)| (c as usize) < count);
        let front: Vec<_> = v.drain(..i).collect();
        for (c, _) in v.iter_mut() {
            *c -= count as u16;
        }
        if front.is_empty() {
            Marks::default()
        } else {
            Marks(Some(Box::new(front)))
        }
    }

    /// Append `other`'s entries shifted right by `offset`. Every entry
    /// of `self` must lie before `offset`.
    pub fn append_shifted(&mut self, other: Marks, offset: usize) {
        let Some(other) = other.0 else { return };
        if other.is_empty() {
            return;
        }
        let v = self.0.get_or_insert_with(Default::default);
        debug_assert!(v.last().is_none_or(|&(c, _)| (c as usize) < offset));
        v.extend(
            other
                .into_iter()
                .map(|(c, list)| ((c as usize + offset) as u16, list)),
        );
    }

    /// Shift every entry right by `count` and put `front` before them.
    /// Every entry of `front` must lie before `count`.
    pub fn prepend(&mut self, front: Marks, count: usize) {
        if let Some(v) = &mut self.0 {
            for (c, _) in v.iter_mut() {
                *c += count as u16;
            }
        }
        let Some(mut front) = front.0 else { return };
        if front.is_empty() {
            return;
        }
        debug_assert!(front.last().is_none_or(|&(c, _)| (c as usize) < count));
        if let Some(v) = self.0.take() {
            front.extend(*v);
        }
        self.0 = Some(front);
    }

    /// Copy `src`, reusing this allocation.
    #[inline]
    pub fn copy_from(&mut self, src: &Marks) {
        match &src.0 {
            Some(s) if !s.is_empty() => match &mut self.0 {
                Some(d) => d.clone_from(s),
                None => self.0 = Some(s.clone()),
            },
            _ => self.clear(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &[char])> + '_ {
        self.0
            .iter()
            .flat_map(|v| v.iter().map(|(c, list)| (*c as usize, list.as_slice())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(m: &Marks) -> Vec<(usize, String)> {
        m.iter().map(|(c, l)| (c, l.iter().collect())).collect()
    }

    fn build(entries: &[(usize, &str)]) -> Marks {
        let mut m = Marks::default();
        for &(col, s) in entries {
            for (k, ch) in s.chars().enumerate() {
                m.push(col, ch, k == 0);
            }
        }
        m
    }

    #[test]
    fn push_get_fresh() {
        let mut m = Marks::default();
        assert!(m.is_empty());
        m.push(5, 'a', true);
        m.push(5, 'b', false);
        m.push(2, 'c', true);
        assert_eq!(m.get(5), &['a', 'b']);
        assert_eq!(m.get(2), &['c']);
        assert_eq!(m.get(3), &[] as &[char]);
        m.push(5, 'z', true);
        assert_eq!(m.get(5), &['z']);
        assert_eq!(cols(&m), vec![(2, "c".into()), (5, "z".into())]);
    }

    #[test]
    fn delete_insert_shift() {
        let mut m = build(&[(1, "a"), (3, "b"), (4, "c"), (8, "d")]);
        m.delete(3, 2, usize::MAX);
        assert_eq!(cols(&m), vec![(1, "a".into()), (6, "d".into())]);
        let mut m = build(&[(1, "a"), (3, "b"), (8, "d")]);
        m.insert(2, 2, 10);
        assert_eq!(cols(&m), vec![(1, "a".into()), (5, "b".into())]);
    }

    #[test]
    fn delete_insert_stop_at_end() {
        // Entries from `end` on (past a right margin) don't move.
        let mut m = build(&[(1, "a"), (2, "b"), (5, "c"), (6, "d")]);
        m.delete(1, 1, 6);
        assert_eq!(
            cols(&m),
            vec![(1, "b".into()), (4, "c".into()), (6, "d".into())]
        );
        let mut m = build(&[(1, "a"), (4, "b"), (5, "c"), (6, "d")]);
        m.insert(1, 1, 6);
        assert_eq!(
            cols(&m),
            vec![(2, "a".into()), (5, "b".into()), (6, "d".into())]
        );
    }

    #[test]
    fn split_take_append_prepend() {
        let mut m = build(&[(1, "a"), (4, "b"), (7, "c")]);
        let tail = m.split_off(4);
        assert_eq!(cols(&m), vec![(1, "a".into())]);
        assert_eq!(cols(&tail), vec![(0, "b".into()), (3, "c".into())]);

        let mut m = build(&[(1, "a"), (4, "b"), (7, "c")]);
        let front = m.take_front(4);
        assert_eq!(cols(&front), vec![(1, "a".into())]);
        assert_eq!(cols(&m), vec![(0, "b".into()), (3, "c".into())]);

        let mut dst = build(&[(0, "x")]);
        dst.append_shifted(front, 5);
        assert_eq!(cols(&dst), vec![(0, "x".into()), (6, "a".into())]);

        let mut row = build(&[(0, "p"), (2, "q")]);
        row.prepend(build(&[(1, "f")]), 3);
        assert_eq!(
            cols(&row),
            vec![(1, "f".into()), (3, "p".into()), (5, "q".into())]
        );
    }

    #[test]
    fn clear_range_truncate_copy() {
        let mut m = build(&[(1, "a"), (3, "b"), (5, "c")]);
        m.clear_range(2, 4);
        assert_eq!(cols(&m), vec![(1, "a".into()), (5, "c".into())]);
        m.truncate(5);
        assert_eq!(cols(&m), vec![(1, "a".into())]);
        let mut d = build(&[(9, "z")]);
        d.copy_from(&m);
        assert_eq!(d, m);
        d.copy_from(&Marks::default());
        assert!(d.is_empty());
    }
}
