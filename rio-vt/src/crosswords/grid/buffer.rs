// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Page buffers: the memory pages' cells are in, one mapping straight from
//! the OS for each, and the per-terminal [`Pool`] that keeps a few of them
//! for the next page that needs one.

use std::fmt;
use std::mem;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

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
        let (max_count, max_bytes) = if cfg!(target_os = "macos") {
            (64, 64 << 20)
        } else {
            (0, 0)
        };
        MappingPool {
            hot: None,
            kept: Vec::new(),
            max_count,
            max_bytes,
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
pub(crate) struct Pool(Arc<Shared>);

#[derive(Default)]
struct Shared {
    mappings: std::sync::Mutex<MappingPool>,
    /// Blocks decoded by reads, ever (see [`Pool::decodes`]).
    decodes: AtomicU64,
}

impl Pool {
    /// A block was decoded for a read.
    pub(crate) fn note_decode(&self) {
        self.0.decodes.fetch_add(1, Ordering::Relaxed);
    }

    /// How many blocks reads decoded, ever: what changes when a read
    /// leaves decoded copies for the next compression pass to drop.
    pub(crate) fn decodes(&self) -> u64 {
        self.0.decodes.load(Ordering::Relaxed)
    }

    /// Take the hot mapping off the footprint (see `MappingPool::hot`):
    /// the storage is idle.
    pub(crate) fn settle(&self) {
        if let Ok(mut pool) = self.0.mappings.lock() {
            pool.settle();
        }
    }

    /// A mapping of `bytes`: one kept, or a new one. The flag says it's
    /// new, so the OS zeroed it (a kept one holds what it held).
    fn take(&self, bytes: usize, align: usize) -> Option<(*mut u8, bool)> {
        if let Ok(mut pool) = self.0.mappings.lock() {
            if let Some(m) = pool.take(bytes, align) {
                return Some((m.into_ptr(), false));
            }
        }
        map(bytes, align).map(|p| (p, true))
    }

    /// Keep the mapping for `take`, or unmap it (when it drops).
    fn put(&self, m: Mapping) {
        if let Ok(mut pool) = self.0.mappings.lock() {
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

    /// The first cell.
    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut T {
        self.ptr.as_ptr()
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

#[cfg(test)]
mod tests {
    use super::*;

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
