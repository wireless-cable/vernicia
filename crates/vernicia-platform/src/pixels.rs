//! The pixels of the locked pictures in the memory of the window process (VLT-023). GTK keeps a texture of an old frame as
//! long as it wants, and a texture holds its pixels. Thus the close of the locked view erases the pixels themselves,
//! whoever still holds them.

use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use rustix::mm::{Advice, madvise};

/// The parts of a `Vec<u8>`. As raw parts, because [`Erase::erase`] changes the bytes while others have the address.
struct Memory {
    ptr: NonNull<u8>,
    len: usize,
    capacity: usize,
}

// SAFETY: the memory belongs to this value alone, and the only write to it before the drop follows the rule of
// `Erase::erase`.
#[expect(unsafe_code)]
unsafe impl Send for Memory {}
// SAFETY: as for `Send`.
#[expect(unsafe_code)]
unsafe impl Sync for Memory {}

impl Memory {
    fn new(bytes: Vec<u8>) -> Self {
        let mut bytes = ManuallyDrop::new(bytes);
        Self {
            len: bytes.len(),
            capacity: bytes.capacity(),
            // The pointer of a `Vec` is never null.
            ptr: NonNull::new(bytes.as_mut_ptr()).unwrap_or(NonNull::dangling()),
        }
    }

    /// All bytes are 0 after it. The full pages go back to the kernel, which is faster than a write and frees them.
    #[expect(unsafe_code)]
    fn erase(&self) {
        let (start, page) = (self.ptr.as_ptr(), rustix::param::page_size());
        let first = start.align_offset(page).min(self.capacity);
        let pages = (self.capacity - first) / page * page;
        // SAFETY: the range is in the allocation of this value, and only full pages of it. The allocator has private
        // anonymous memory, so the pages read as 0 after it.
        let gone = pages > 0
            && unsafe { madvise(start.add(first).cast(), pages, Advice::LinuxDontNeed) }.is_ok();
        let kept = if gone { first..first + pages } else { 0..0 };
        for i in (0..kept.start).chain(kept.end..self.capacity) {
            // SAFETY: `i` is below the capacity. Volatile: the compiler must not drop a write before the free.
            unsafe { start.add(i).write_volatile(0) };
        }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        self.erase();
        // SAFETY: the parts come from a `Vec<u8>` in `new`, and nothing else frees them.
        #[expect(unsafe_code)]
        drop(unsafe { Vec::from_raw_parts(self.ptr.as_ptr(), self.len, self.capacity) });
    }
}

/// Bytes that their [`Erase`] can erase. Their drop erases them too.
pub struct Pixels(Arc<Memory>);

impl AsRef<[u8]> for Pixels {
    #[expect(unsafe_code)]
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `len` bytes of the allocation have a value, and the allocation lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.0.ptr.as_ptr(), self.0.len) }
    }
}

/// The list of the [`Pixels`] of one locked view. It holds none of them.
#[derive(Default)]
pub struct Erase(Mutex<Vec<Weak<Memory>>>);

impl Erase {
    /// `hold` gives the bytes to their holder. They come into the list after it, so an [`Erase::erase`] on another thread
    /// never meets a reference that `hold` uses.
    pub fn keep<T>(&self, bytes: Vec<u8>, hold: impl FnOnce(Pixels) -> T) -> T {
        let new = Arc::new(Memory::new(bytes));
        let weak = Arc::downgrade(&new);
        let held = hold(Pixels(new));
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|m| m.strong_count() > 0);
        all.push(weak);
        held
    }

    /// Sets each byte of the list to 0. Its address stays valid: a later read gives 0.
    ///
    /// # Safety
    ///
    /// No thread has a Rust reference to bytes of the list or reads them during the call. A reference from before the call
    /// must not be used after it.
    #[expect(unsafe_code)]
    pub unsafe fn erase(&self) {
        let all = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        all.iter().filter_map(Weak::upgrade).for_each(|m| m.erase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each byte of a kept block is 0 after the erase, for sizes below, at and above a page. The holder can still read it.
    /// The blocks around it in the heap and the ones of another list stay.
    #[test]
    fn an_erase_clears_all_bytes_and_nothing_else() {
        let (list, other) = (Erase::default(), Erase::default());
        let sizes = [0, 1, 100, 4095, 4096, 4097, 70_001, 600_000, 5_000_000];
        let all: Vec<_> = sizes
            .iter()
            .map(|&n| {
                let around = [vec![7u8; n + 1], vec![8u8; n + 1]];
                let kept = list.keep(vec![9; n], |p| p);
                (n, around, kept, other.keep(vec![5; n], |p| p))
            })
            .collect();
        let is = |p: &[u8], n: usize, v: u8| p.len() == n && p.iter().all(|&b| b == v);
        assert!(all.iter().all(|(n, _, kept, _)| is(kept.as_ref(), *n, 9)));
        // SAFETY: only this thread has the bytes, and no reference to them is alive.
        #[expect(unsafe_code)]
        unsafe {
            list.erase()
        };
        for (n, [a, b], kept, others) in &all {
            assert!(is(kept.as_ref(), *n, 0), "{n}");
            assert!(is(a, n + 1, 7) && is(b, n + 1, 8), "around {n}");
            assert!(is(others.as_ref(), *n, 5), "another list, {n}");
        }
    }

    /// The list does not hold a block, and it forgets the ones that went.
    #[test]
    fn the_list_holds_nothing() {
        let list = Erase::default();
        let a = list.keep(vec![1; 10], |p| p);
        let weak = Arc::downgrade(&a.0);
        drop(a);
        assert!(weak.upgrade().is_none());
        let _b = list.keep(vec![1; 10], |p| p);
        assert_eq!(list.0.lock().unwrap().len(), 1);
    }
}
