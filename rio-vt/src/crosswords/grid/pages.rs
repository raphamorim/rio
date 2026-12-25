// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Pages: where the grid's cells live.
//!
//! A row is a header in the storage's ring ([`RowHeader`](super::row::RowHeader),
//! eight bytes) and a slot of a page: [`PAGE_ROWS`] rows' cells, one width,
//! in one mapping straight from the OS. Rows made one after another share
//! pages and leave them together, so a page goes back to the OS (or to the
//! per-terminal [`Pool`]) whole, once every row in it let go of its slot.
//! Output scrolling past the history limit recycles the oldest rows: a row
//! of a compressed page gives its slot up (the page dies with its last
//! row) and takes one of the page being filled, so nothing is decoded.
//!
//! A page is [`PageState::Live`] (its cells in the mapping) or
//! [`PageState::Packed`] (an `Arc<Block>`: the cells compressed, decoded
//! into the block's cache on the first read). Writing a packed page makes it
//! live again, all of it.
//!
//! Only types without drop glue go in pages (the cell types do): a slot's
//! values are never dropped, only unmapped.

use super::compress::{Block, BLOCK_ROWS};
use std::collections::VecDeque;
use std::fmt;
use std::mem;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::Arc;

/// Rows per page: a compressed block's worth.
pub(crate) const PAGE_ROWS: usize = BLOCK_ROWS;

/// The location of a row without cells (the ring's headroom).
pub(crate) const NO_LOC: u32 = u32::MAX;

/// A mapping the OS gave us: where, how big, and the alignment it was
/// made for. Unmapped when dropped.
struct Mapping {
    ptr: NonNull<u8>,
    bytes: usize,
    align: usize,
}

// Only memory; whoever holds the `Mapping` owns it.
unsafe impl Send for Mapping {}

impl Mapping {
    /// The address, leaving the mapping to the caller.
    fn into_ptr(self) -> *mut u8 {
        let ptr = self.ptr.as_ptr();
        mem::forget(self);
        ptr
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { unmap(self.ptr.as_ptr(), self.bytes, self.align) };
    }
}

/// Mappings let go of most recently, kept for the next slab of their
/// size: blocks decoded to be read, then dropped once compressed again,
/// would otherwise fault in fresh pages on every read.
///
/// On macOS a kept mapping's pages are marked reusable, which takes them
/// off the footprint at once and back, usually without faulting, when it's
/// used again (the two calls must pair); so some are kept there, at most
/// `max_bytes`: a wide terminal's slabs are big. Elsewhere a kept mapping
/// would stay resident, so none are (only the hot one, until the history is
/// next compressed): spare pages are only kept where an idle one costs no
/// memory.
struct MappingPool {
    /// The one let go of last, as it is: a block decoded to be read and
    /// dropped, again and again, takes the same mapping back with no
    /// syscall. It's advised away once another is let go or the pool is
    /// settled (`Pool::settle`, when the history is compressed: idle).
    hot: Option<Mapping>,
    kept: Vec<Mapping>,
    max_count: usize,
    max_bytes: usize,
}

impl Default for MappingPool {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            MappingPool {
                hot: None,
                kept: Vec::new(),
                max_count: 64,
                max_bytes: 64 << 20,
            }
        } else {
            MappingPool {
                hot: None,
                kept: Vec::new(),
                max_count: 0,
                max_bytes: 0,
            }
        }
    }
}

impl MappingPool {
    /// A kept mapping of exactly `bytes` and `align`, ready to use.
    fn take(&mut self, bytes: usize, align: usize) -> Option<Mapping> {
        if self
            .hot
            .as_ref()
            .is_some_and(|m| m.bytes == bytes && m.align == align)
        {
            return self.hot.take();
        }
        let i = self
            .kept
            .iter()
            .position(|m| m.bytes == bytes && m.align == align)?;
        let m = self.kept.swap_remove(i);
        #[cfg(target_os = "macos")]
        unsafe {
            libc::madvise(m.ptr.as_ptr().cast(), m.bytes, libc::MADV_FREE_REUSE);
        }
        Some(m)
    }

    /// Keep `m` for `take`: the hot one, the one before it going to the
    /// others (or unmapped, when they're full).
    fn put(&mut self, m: Mapping) {
        if let Some(old) = self.hot.replace(m) {
            self.keep(old);
        }
    }

    /// The hot mapping goes to the others.
    fn settle(&mut self) {
        if let Some(m) = self.hot.take() {
            self.keep(m);
        }
    }

    fn keep(&mut self, m: Mapping) {
        let kept_bytes: usize = self.kept.iter().map(|k| k.bytes).sum();
        if self.kept.len() >= self.max_count || kept_bytes + m.bytes > self.max_bytes {
            return;
        }
        #[cfg(target_os = "macos")]
        unsafe {
            libc::madvise(m.ptr.as_ptr().cast(), m.bytes, libc::MADV_FREE_REUSABLE);
        }
        self.kept.push(m);
    }
}

/// One terminal's kept mappings, shared by its storage, its compressed
/// blocks and every slab made from it (a slab can outlive them all, in a
/// row a reader still holds, and gives its mapping back here: the last to
/// let go unmaps what's kept). Terminals don't share mappings, or a lock.
#[derive(Clone, Default)]
pub(crate) struct Pool(Arc<std::sync::Mutex<MappingPool>>);

impl Pool {
    /// Take the hot mapping off the footprint (see `MappingPool::hot`):
    /// the storage is idle.
    pub(crate) fn settle(&self) {
        if let Ok(mut pool) = self.0.lock() {
            pool.settle();
        }
    }

    /// A mapping of `bytes`: one kept, or a new one. The flag says it's
    /// new, so the OS zeroed it (a kept one holds what it held).
    fn take(&self, bytes: usize, align: usize) -> Option<(*mut u8, bool)> {
        if let Ok(mut pool) = self.0.lock() {
            if let Some(m) = pool.take(bytes, align) {
                return Some((m.into_ptr(), false));
            }
        }
        map(bytes, align).map(|p| (p, true))
    }

    /// Keep the mapping for `take`, or unmap it (when it drops).
    fn put(&self, m: Mapping) {
        if let Ok(mut pool) = self.0.lock() {
            pool.put(m);
        }
    }
}

#[cfg(unix)]
fn map(bytes: usize, _align: usize) -> Option<*mut u8> {
    // Anonymous pages: zeroed, page aligned, and given back whole.
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    (ptr != libc::MAP_FAILED).then_some(ptr.cast())
}

#[cfg(unix)]
unsafe fn unmap(ptr: *mut u8, bytes: usize, _align: usize) {
    libc::munmap(ptr.cast(), bytes);
}

#[cfg(windows)]
fn map(bytes: usize, _align: usize) -> Option<*mut u8> {
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE,
    };
    let ptr = unsafe {
        VirtualAlloc(ptr::null(), bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
    };
    (!ptr.is_null()).then_some(ptr.cast())
}

#[cfg(windows)]
unsafe fn unmap(ptr: *mut u8, _bytes: usize, _align: usize) {
    use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
    VirtualFree(ptr.cast(), 0, MEM_RELEASE);
}

#[cfg(not(any(unix, windows)))]
fn map(bytes: usize, align: usize) -> Option<*mut u8> {
    let layout = std::alloc::Layout::from_size_align(bytes, align).ok()?;
    let ptr = unsafe { std::alloc::alloc(layout) };
    (!ptr.is_null()).then_some(ptr)
}

#[cfg(not(any(unix, windows)))]
unsafe fn unmap(ptr: *mut u8, bytes: usize, align: usize) {
    let layout = std::alloc::Layout::from_size_align_unchecked(bytes, align);
    std::alloc::dealloc(ptr, layout);
}

/// Whether `T::default()` is zero bytes throughout. A cell is a plain
/// integer: there is no padding to read.
#[inline]
fn default_is_zeroed<T: Default>() -> bool {
    let d = T::default();
    // SAFETY: the `size_of::<T>()` bytes of a live value, which for the
    // cell types held here are all initialized.
    let bytes = unsafe {
        slice::from_raw_parts((&d as *const T).cast::<u8>(), mem::size_of::<T>())
    };
    bytes.iter().all(|&b| b == 0)
}

/// A page's cells: [`PAGE_ROWS`] slots of the pages' width, in one mapping.
pub(crate) struct PageBuf<T> {
    ptr: NonNull<T>,
    cells: usize,
    /// Where the mapping goes when the buffer does.
    pool: Pool,
}

// The buffer is only memory, owned by whoever holds it.
unsafe impl<T: Send> Send for PageBuf<T> {}
unsafe impl<T: Sync> Sync for PageBuf<T> {}

impl<T> PageBuf<T> {
    /// A buffer of `cells` cells, NOT initialized: the caller writes every
    /// cell before anything reads one (`fill_with`, `copy_from`).
    pub(crate) fn new(cells: usize, pool: &Pool) -> PageBuf<T> {
        Self::new_fresh(cells, pool).0
    }

    /// As `new`, and whether the memory is zero bytes throughout (it came
    /// from the OS, which zeroes what it maps).
    fn new_fresh(cells: usize, pool: &Pool) -> (PageBuf<T>, bool) {
        const {
            assert!(!mem::needs_drop::<T>() && mem::size_of::<T>() != 0);
        }
        #[cfg(test)]
        LIVE.with(|n| n.set(n.get() + 1));
        if cells == 0 {
            let buf = PageBuf {
                ptr: NonNull::dangling(),
                cells: 0,
                pool: pool.clone(),
            };
            return (buf, true);
        }
        let bytes = cells
            .checked_mul(mem::size_of::<T>())
            .expect("a page's size");
        let (ptr, fresh) = pool
            .take(bytes, mem::align_of::<T>())
            .and_then(|(p, fresh)| NonNull::new(p).map(|p| (p, fresh)))
            .unwrap_or_else(|| {
                std::alloc::handle_alloc_error(
                    std::alloc::Layout::from_size_align(bytes, mem::align_of::<T>())
                        .expect("a page's layout"),
                )
            });
        let buf = PageBuf {
            ptr: ptr.cast(),
            cells,
            pool: pool.clone(),
        };
        (buf, fresh)
    }

    /// A buffer of default cells. Memory fresh from the OS is zero bytes,
    /// which is a default cell as it is (a zeroed cell is an empty one), so
    /// it's not written: the pages of a growing history cost their faults
    /// and nothing else.
    pub(crate) fn defaults(cells: usize, pool: &Pool) -> PageBuf<T>
    where
        T: Default,
    {
        let (buf, fresh) = Self::new_fresh(cells, pool);
        if !(fresh && default_is_zeroed::<T>()) {
            for i in 0..cells {
                // In bounds, and written once.
                unsafe { ptr::write(buf.ptr.as_ptr().add(i), T::default()) };
            }
        }
        buf
    }

    /// A buffer of `cells` cells, the `i`th `f(i)` (tests).
    #[cfg(test)]
    pub(crate) fn from_fn(
        cells: usize,
        pool: &Pool,
        mut f: impl FnMut(usize) -> T,
    ) -> PageBuf<T> {
        let buf = PageBuf::<T>::new(cells, pool);
        for i in 0..cells {
            // In bounds, and written once.
            unsafe { ptr::write(buf.ptr.as_ptr().add(i), f(i)) };
        }
        buf
    }

    /// A buffer of `cells` cells with every cell's 64 bits `init`, then
    /// changed by `fill` (a decoded block: its planes OR'd in, with no
    /// buffer of bits to copy from).
    ///
    /// # Safety
    ///
    /// Any 64 bits are a valid `T`.
    pub(crate) unsafe fn from_bits(
        cells: usize,
        pool: &Pool,
        init: u64,
        fill: impl FnOnce(&mut [u64]),
    ) -> PageBuf<T> {
        const {
            assert!(mem::size_of::<T>() == 8 && mem::align_of::<T>() == 8);
        }
        let buf = PageBuf::<T>::new(cells, pool);
        let bits = buf.ptr.as_ptr().cast::<u64>();
        for i in 0..cells {
            // In bounds, and written once.
            unsafe { ptr::write(bits.add(i), init) };
        }
        // SAFETY: `cells` initialized, aligned 64-bit words.
        fill(unsafe { slice::from_raw_parts_mut(bits, cells) });
        buf
    }

    /// A copy of `src` (a decoded block's cells, a live page).
    pub(crate) fn copy_of(src: &[T], pool: &Pool) -> PageBuf<T> {
        let buf = PageBuf::new(src.len(), pool);
        // SAFETY: both `src.len()` cells, apart; the cells have no drop
        // glue and are the plain values a clone would make.
        unsafe { ptr::copy_nonoverlapping(src.as_ptr(), buf.ptr.as_ptr(), src.len()) };
        buf
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.cells
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: initialized by whoever made it (see `new`).
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.cells) }
    }

    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: as above, and `&mut self`.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.cells) }
    }
}

impl<T> Drop for PageBuf<T> {
    fn drop(&mut self) {
        #[cfg(test)]
        LIVE.with(|n| n.set(n.get().wrapping_sub(1)));
        if self.cells == 0 {
            return;
        }
        // The cells have no drop glue; the mapping is pooled or unmapped.
        self.pool.put(Mapping {
            ptr: self.ptr.cast(),
            bytes: self.cells * mem::size_of::<T>(),
            align: mem::align_of::<T>(),
        });
    }
}

impl<T> fmt::Debug for PageBuf<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageBuf")
            .field("cells", &self.cells)
            .finish()
    }
}

#[cfg(test)]
thread_local! {
    /// Page buffers made on this thread and not yet dropped, for tests.
    static LIVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Page buffers this thread made that are still alive.
#[cfg(test)]
pub(crate) fn live_pages() -> usize {
    LIVE.with(|n| n.get())
}

/// A page's cells, plain or compressed.
pub(crate) enum PageState<T> {
    /// Not in use.
    Free,
    Live(PageBuf<T>),
    Packed(Arc<Block<T>>),
}

pub(crate) struct Page<T> {
    pub(crate) state: PageState<T>,
    /// Slots in use.
    pub(crate) live: u16,
}

/// The pages of one storage, all of one width.
pub(crate) struct Pages<T> {
    pages: Vec<Page<T>>,
    /// Ids of `Free` pages.
    free: Vec<u32>,
    /// Cells in a row.
    width: usize,
    /// Cells a row's slot has room for (at least `width`): a column resize
    /// that stays within it changes no cell but the ones it adds.
    stride: usize,
    /// The page being filled and its next slot: rows made together share
    /// pages. (Never compressed while it's being filled.)
    cur: Option<(u32, u16)>,
    /// The page being filled has slots from here on that nothing wrote
    /// yet (`alloc_copy`): `seal` writes them.
    unsealed: Option<(u32, u16)>,
    pool: Pool,
    /// Buffers of the old pages a reflow has read, in the order they went
    /// (see [`Self::inherit_from`]).
    inherited: VecDeque<PageBuf<T>>,
    /// How many of `inherited` are held back from the next new page: 0
    /// when nothing is inherited.
    inherit_depth: usize,
}

/// How many pages a big reflow holds back before writing into the oldest
/// buffer of the ones it has read. Writing a page into the mapping just
/// read (the pool's most recent) is slower than into one read a while ago:
/// 100k fully wrapped lines grow in 2.7 ms against 4.8.
pub(crate) const INHERIT_DEPTH: usize = 16;

/// Pages a reflow has to read for that to pay: a smaller history stays in
/// the caches, and takes the pool's mapping as soon as it's free.
pub(crate) const INHERIT_MIN_PAGES: usize = 128;

impl<T> Pages<T> {
    pub(crate) fn new(width: usize, pool: Pool) -> Pages<T> {
        Pages::with_stride(width, width, pool)
    }

    pub(crate) fn with_stride(width: usize, stride: usize, pool: Pool) -> Pages<T> {
        debug_assert!(width <= stride);
        Pages {
            pages: Vec::new(),
            free: Vec::new(),
            width,
            stride,
            cur: None,
            unsealed: None,
            pool,
            inherited: VecDeque::new(),
            inherit_depth: 0,
        }
    }

    /// Take over the buffers of pages that `old` gives up through
    /// [`Self::release_unscrubbed_to`], `depth` of them held back (`0`:
    /// they go back to the pool as soon as they're free).
    pub(crate) fn inherit_from(&mut self, depth: usize) {
        self.inherit_depth = depth;
    }

    /// Let the inherited buffers go (to the pool).
    pub(crate) fn drop_inherited(&mut self) {
        self.inherited.clear();
    }

    #[inline]
    pub(crate) fn width(&self) -> usize {
        self.width
    }

    #[inline]
    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    /// Change the width of every row, within the stride. The cells it
    /// adds are the caller's to write.
    pub(crate) fn set_width(&mut self, width: usize) {
        assert!(width <= self.stride);
        self.width = width;
    }

    /// Whether any page is compressed.
    pub(crate) fn has_packed(&self) -> bool {
        self.pages
            .iter()
            .any(|p| matches!(p.state, PageState::Packed(_)))
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    #[inline]
    fn split(loc: u32) -> (usize, usize) {
        debug_assert_ne!(loc, NO_LOC);
        (loc as usize / PAGE_ROWS, loc as usize % PAGE_ROWS)
    }

    /// The cells of the row at `loc` (a packed page is read from its block,
    /// decoding it the first time).
    #[inline]
    pub(crate) fn cells(&self, loc: u32) -> &[T] {
        let (p, slot) = Self::split(loc);
        let (w, stride) = (self.width, self.stride);
        match &self.pages[p].state {
            // SAFETY: slots `0..PAGE_ROWS` of `stride` cells are in the buffer.
            PageState::Live(buf) => unsafe {
                slice::from_raw_parts(buf.ptr.as_ptr().add(slot * stride), w)
            },
            PageState::Packed(block) => &block.cells()[slot * stride..slot * stride + w],
            PageState::Free => unreachable!("a row's page is in use"),
        }
    }

    /// The cells of the row at `loc` to change: a packed page is made live
    /// first.
    #[inline]
    pub(crate) fn cells_mut(&mut self, loc: u32) -> &mut [T] {
        let w = self.width;
        self.slot_mut(loc, w)
    }

    /// The whole slot of the row at `loc` (`stride` cells), made live.
    #[inline(always)]
    pub(crate) fn slot_mut(&mut self, loc: u32, len: usize) -> &mut [T] {
        let (p, slot) = Self::split(loc);
        if !matches!(self.pages[p].state, PageState::Live(_)) {
            self.restore(p);
        }
        let stride = self.stride;
        debug_assert!(len <= stride);
        match &mut self.pages[p].state {
            // SAFETY: as in `cells`; `&mut self`.
            PageState::Live(buf) => unsafe {
                slice::from_raw_parts_mut(buf.ptr.as_ptr().add(slot * stride), len)
            },
            _ => unreachable!("restored"),
        }
    }

    /// Make page `p` live again, with the cells it holds.
    #[cold]
    #[inline(never)]
    fn restore(&mut self, p: usize) {
        if let PageState::Packed(block) = &self.pages[p].state {
            let buf = PageBuf::copy_of(block.cells(), &self.pool);
            self.pages[p].state = PageState::Live(buf);
        }
    }

    /// Make every packed page live.
    pub(crate) fn restore_all(&mut self) {
        for p in 0..self.pages.len() {
            self.restore(p);
        }
    }

    /// Whether the row at `loc` is in a packed page.
    #[inline]
    pub(crate) fn is_packed(&self, loc: u32) -> bool {
        matches!(self.pages[Self::split(loc).0].state, PageState::Packed(_))
    }

    pub(crate) fn pages(&self) -> &[Page<T>] {
        &self.pages
    }

    pub(crate) fn page_mut(&mut self, p: usize) -> &mut Page<T> {
        &mut self.pages[p]
    }

    /// The page slots are being handed out from, if any.
    pub(crate) fn filling(&self) -> Option<usize> {
        self.cur.map(|(p, _)| p as usize)
    }

    /// The page of `loc`.
    #[inline]
    pub(crate) fn page_of(loc: u32) -> usize {
        loc as usize / PAGE_ROWS
    }
}

impl<T: Default> Pages<T> {
    /// A slot of the page being filled (a new page when it is full): its
    /// cells are defaults.
    pub(crate) fn alloc(&mut self) -> u32 {
        self.seal();
        let (p, slot) = match self.cur {
            Some((p, next)) if (next as usize) < PAGE_ROWS => (p, next),
            _ => (self.new_page(), 0),
        };
        self.cur = ((slot as usize) + 1 < PAGE_ROWS).then_some((p, slot + 1));
        self.pages[p as usize].live += 1;
        p * PAGE_ROWS as u32 + slot as u32
    }

    /// A slot holding a copy of `src` (at most `width` cells, defaults
    /// after them), for loading many
    /// rows at once: a page made here isn't filled with defaults first,
    /// so [`Self::seal`] must be called after the last. Nothing else is
    /// called between.
    pub(crate) fn alloc_copy(&mut self, src: &[T]) -> u32 {
        self.alloc_copy_at(src).0
    }

    /// [`Self::alloc_copy`], also giving the slot's first cell (it stays
    /// where it is until the page goes).
    pub(crate) fn alloc_copy_at(&mut self, src: &[T]) -> (u32, *mut T) {
        debug_assert!(src.len() <= self.width);
        let (p, slot) = match self.cur {
            Some((p, next)) if (next as usize) < PAGE_ROWS => (p, next),
            _ => {
                self.seal();
                let buf = match self.inherited.len() > self.inherit_depth {
                    true => self.inherited.pop_front().expect("one inherited"),
                    false => PageBuf::new(PAGE_ROWS * self.stride, &self.pool),
                };
                let p = self.insert_page(Page {
                    state: PageState::Live(buf),
                    live: 0,
                });
                self.unsealed = Some((p, 0));
                (p, 0)
            }
        };
        self.cur = ((slot as usize) + 1 < PAGE_ROWS).then_some((p, slot + 1));
        let stride = self.stride;
        let page = &mut self.pages[p as usize];
        page.live += 1;
        let mut first = ptr::null_mut();
        if let PageState::Live(buf) = &mut page.state {
            let base = slot as usize * stride;
            // SAFETY: the slot is in the buffer and unwritten; `src` is
            // `width <= stride` cells, apart from it, with no drop glue
            // (the page's invariant); the slack past them is written here.
            unsafe {
                let dst = buf.ptr.as_ptr().add(base);
                first = dst;
                ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                for i in src.len()..stride {
                    ptr::write(dst.add(i), T::default());
                }
            }
        }
        if let Some(u) = &mut self.unsealed {
            u.1 = slot + 1;
        }
        (p * PAGE_ROWS as u32 + slot as u32, first)
    }

    /// Write the defaults the page `alloc_copy` was filling is still
    /// without.
    pub(crate) fn seal(&mut self) {
        if let Some((p, from)) = self.unsealed.take() {
            let stride = self.stride;
            if let PageState::Live(buf) = &mut self.pages[p as usize].state {
                let base = from as usize * stride;
                for i in base..PAGE_ROWS * stride {
                    // SAFETY: in the buffer, not written yet.
                    unsafe { ptr::write(buf.ptr.as_ptr().add(i), T::default()) };
                }
            }
        }
    }

    fn insert_page(&mut self, page: Page<T>) -> u32 {
        match self.free.pop() {
            Some(p) => {
                self.pages[p as usize] = page;
                p
            }
            None => {
                self.pages.push(page);
                (self.pages.len() - 1) as u32
            }
        }
    }

    /// A live page of default cells (taking a free page's place if any).
    fn new_page(&mut self) -> u32 {
        let buf = PageBuf::defaults(PAGE_ROWS * self.stride, &self.pool);
        self.insert_page(Page {
            state: PageState::Live(buf),
            live: 0,
        })
    }

    /// Give `loc`'s slot up without clearing it: for rows whose cells were
    /// just read out and whose page goes soon (a reflow consuming them).
    pub(crate) fn release_unscrubbed(&mut self, loc: u32) {
        let (p, _) = Self::split(loc);
        let page = &mut self.pages[p];
        page.live -= 1;
        if page.live == 0 {
            self.drop_page(p);
        }
    }

    /// [`Self::release_unscrubbed`], the buffer of a page that goes handed to
    /// `heir` (when it holds pages back, see [`Self::inherit_from`]).
    pub(crate) fn release_unscrubbed_to(&mut self, loc: u32, heir: &mut Pages<T>) {
        let (p, _) = Self::split(loc);
        let page = &mut self.pages[p];
        page.live -= 1;
        if page.live != 0 {
            return;
        }
        if heir.inherit_depth > 0 {
            if let PageState::Live(buf) = &page.state {
                if buf.len() == PAGE_ROWS * heir.stride {
                    if let PageState::Live(buf) =
                        mem::replace(&mut page.state, PageState::Free)
                    {
                        heir.inherited.push_back(buf);
                    }
                }
            }
        }
        self.drop_page(p);
    }

    /// Page `p` has no row left: it's free, and not the one being filled.
    fn drop_page(&mut self, p: usize) {
        self.pages[p].state = PageState::Free;
        self.free.push(p as u32);
        if self.cur.is_some_and(|(c, _)| c as usize == p) {
            self.cur = None;
        }
        if self.unsealed.is_some_and(|(u, _)| u as usize == p) {
            self.unsealed = None;
        }
    }

    /// Give `loc`'s slot up: its page goes with the last of them.
    pub(crate) fn free(&mut self, loc: u32) {
        let (p, slot) = Self::split(loc);
        let stride = self.stride;
        let page = &mut self.pages[p];
        if let PageState::Live(buf) = &mut page.state {
            // Nothing stale in it for the page's cells to carry on.
            buf.as_mut_slice()[slot * stride..(slot + 1) * stride].fill_with(T::default);
        }
        page.live -= 1;
        if page.live == 0 {
            self.drop_page(p);
        }
    }
}

// A copy of the pages: live ones copied, packed ones shared.
impl<T> Clone for Pages<T> {
    fn clone(&self) -> Self {
        Pages {
            pages: self
                .pages
                .iter()
                .map(|page| Page {
                    state: match &page.state {
                        PageState::Free => PageState::Free,
                        PageState::Live(buf) => {
                            PageState::Live(PageBuf::copy_of(buf.as_slice(), &self.pool))
                        }
                        PageState::Packed(block) => PageState::Packed(block.clone()),
                    },
                    live: page.live,
                })
                .collect(),
            inherited: VecDeque::new(),
            inherit_depth: 0,
            free: self.free.clone(),
            width: self.width,
            stride: self.stride,
            cur: self.cur,
            unsealed: None,
            pool: self.pool.clone(),
        }
    }
}

impl<T> fmt::Debug for Pages<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pages")
            .field("pages", &self.pages.len())
            .field("width", &self.width)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_handed_out_in_order_and_a_page_goes_with_its_last_row() {
        let before = live_pages();
        let mut pages = Pages::<u64>::new(3, Pool::default());
        let locs: Vec<u32> = (0..PAGE_ROWS + 2).map(|_| pages.alloc()).collect();
        assert_eq!(locs[0], 0);
        assert_eq!(locs[PAGE_ROWS], PAGE_ROWS as u32);
        assert_eq!(live_pages(), before + 2);
        for &loc in &locs[..PAGE_ROWS] {
            assert_eq!(pages.cells(loc), &[0, 0, 0]);
            pages.free(loc);
        }
        assert_eq!(live_pages(), before + 1, "the first page is gone");
        // The second page's rows are still there.
        pages.cells_mut(locs[PAGE_ROWS])[1] = 7;
        assert_eq!(pages.cells(locs[PAGE_ROWS]), &[0, 7, 0]);
        pages.free(locs[PAGE_ROWS]);
        pages.free(locs[PAGE_ROWS + 1]);
        assert_eq!(live_pages(), before);
        // A freed page's id is used again.
        pages.alloc();
        assert_eq!(pages.pages().len(), 2);
    }

    #[test]
    fn a_freed_slot_is_blank_for_the_page_that_stays() {
        let mut pages = Pages::<u64>::new(2, Pool::default());
        let a = pages.alloc();
        let _b = pages.alloc();
        pages.cells_mut(a).fill(9);
        pages.free(a);
        assert_eq!(pages.cells(a), &[0, 0]);
    }

    #[test]
    fn pages_clone_apart() {
        let mut pages = Pages::<u64>::new(2, Pool::default());
        let a = pages.alloc();
        pages.cells_mut(a)[0] = 1;
        let copy = pages.clone();
        pages.cells_mut(a)[0] = 2;
        assert_eq!(copy.cells(a)[0], 1);
        assert_eq!(pages.cells(a)[0], 2);
    }

    #[test]
    fn a_zero_width_page_has_no_mapping() {
        let mut pages = Pages::<u64>::new(0, Pool::default());
        let a = pages.alloc();
        assert!(pages.cells(a).is_empty());
        pages.free(a);
    }

    #[test]
    fn a_pool_keeps_its_own_mappings() {
        let pool = Pool::default();
        let a = PageBuf::<u64>::from_fn(64, &pool, |_| 1);
        let p = a.as_slice().as_ptr();
        drop(a);
        let b = PageBuf::<u64>::from_fn(64, &pool, |_| 2);
        assert_eq!(b.as_slice().as_ptr(), p, "the hot mapping is taken again");
        assert!(b.as_slice().iter().all(|&x| x == 2));
        let other = Pool::default();
        drop(b);
        let c = PageBuf::<u64>::from_fn(64, &other, |_| 3);
        assert_ne!(c.as_slice().as_ptr(), p);
    }
}
