//! Host scratch has one owned allocation table. Foreign addresses are only
//! lookup keys: no slice or allocation is ever reconstructed from a raw pointer.

/// A valid encoded record plus its authority envelope must fit, not just a
/// transport fragment. Do not lower this to an arbitrary small JSON limit.
pub(super) const INPUT_BYTES: usize =
    lh_core::projection::ASSEMBLY_BYTES + lh_core::projection::FRAGMENT_BYTES;
const TOTAL_BYTES: usize = 32 * 1024 * 1024;
const ALLOCATIONS: usize = 128;

struct Buffer {
    bytes: Vec<u8>,
}

pub(super) struct Memory {
    buffers: [Option<Buffer>; ALLOCATIONS],
    used: usize,
}

impl Memory {
    pub(super) const fn new() -> Self {
        Self {
            buffers: [const { None }; ALLOCATIONS],
            used: 0,
        }
    }
    pub(super) fn alloc(&mut self, len: usize) -> *mut u8 {
        let size = len.max(1);
        if len > INPUT_BYTES || size > TOTAL_BYTES.saturating_sub(self.used) {
            return std::ptr::null_mut();
        }
        let Some(slot) = self.buffers.iter_mut().find(|slot| slot.is_none()) else {
            return std::ptr::null_mut();
        };
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(size).is_err()
            || bytes.capacity() > TOTAL_BYTES.saturating_sub(self.used)
        {
            return std::ptr::null_mut();
        }
        bytes.resize(size, 0);
        let ptr = bytes.as_mut_ptr();
        self.used += bytes.capacity();
        *slot = Some(Buffer { bytes });
        ptr
    }
    pub(super) fn free(&mut self, ptr: *mut u8, len: usize) -> bool {
        if ptr.is_null() || len > INPUT_BYTES {
            return false;
        }
        let Some(slot) = self.buffers.iter_mut().find(|slot| {
            slot.as_ref().is_some_and(|buffer| {
                buffer.bytes.as_ptr().addr() == ptr.addr() && buffer.bytes.len() == len.max(1)
            })
        }) else {
            return false;
        };
        let buffer = slot.take().expect("matched owned allocation");
        self.used -= buffer.bytes.capacity();
        true
    }
    pub(super) fn bytes(&self, ptr: *const u8, len: usize) -> Option<&[u8]> {
        if ptr.is_null() || len > INPUT_BYTES {
            return None;
        }
        let end = ptr.addr().checked_add(len)?;
        self.buffers.iter().flatten().find_map(|buffer| {
            let start = ptr.addr().checked_sub(buffer.bytes.as_ptr().addr())?;
            let stop = end.checked_sub(buffer.bytes.as_ptr().addr())?;
            buffer.bytes.get(start..stop)
        })
    }
    pub(super) fn bytes_mut(&mut self, ptr: *mut u8, len: usize) -> Option<&mut [u8]> {
        if ptr.is_null() || len > INPUT_BYTES {
            return None;
        }
        let end = ptr.addr().checked_add(len)?;
        self.buffers.iter_mut().flatten().find_map(|buffer| {
            let start = ptr.addr().checked_sub(buffer.bytes.as_ptr().addr())?;
            let stop = end.checked_sub(buffer.bytes.as_ptr().addr())?;
            buffer.bytes.get_mut(start..stop)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_ranges_and_exact_frees_never_dereference_foreign_addresses() {
        let mut memory = Memory::new();
        let ptr = memory.alloc(8);
        assert!(!ptr.is_null());
        assert_eq!(memory.bytes(ptr, 8).unwrap(), [0; 8]);
        memory
            .bytes_mut(ptr, 8)
            .unwrap()
            .copy_from_slice(b"abcdefgh");
        let inside = ptr.wrapping_add(2);
        assert_eq!(memory.bytes(inside, 3).unwrap(), b"cde");
        assert!(memory.bytes(inside, 7).is_none());
        assert!(memory.bytes(ptr.wrapping_add(8), 1).is_none());
        assert!(!memory.free(inside, 6));
        assert!(!memory.free(ptr, 7));
        assert_eq!(memory.bytes(ptr, 8).unwrap(), b"abcdefgh");
        let foreign = std::ptr::without_provenance_mut(1);
        assert!(memory.bytes(foreign, 1).is_none());
        assert!(!memory.free(foreign, 1));
        let overflow = std::ptr::without_provenance_mut(usize::MAX - 2);
        assert!(memory.bytes(overflow, 8).is_none());
        assert!(memory.bytes_mut(overflow, 8).is_none());
        assert!(memory.alloc(usize::MAX).is_null());
        assert!(memory.bytes(ptr, usize::MAX).is_none());
        assert!(memory.free(ptr, 8));
        assert!(!memory.free(ptr, 8));
        assert!(memory.bytes(ptr, 1).is_none());
        assert_eq!(memory.used, 0);
        let zero = memory.alloc(0);
        assert!(!zero.is_null());
        assert_eq!(memory.bytes(zero, 1).unwrap(), [0]);
        assert!(
            memory.free(zero, 1),
            "zero normalizes to one, as the loader does"
        );
        assert_eq!(memory.used, 0);
    }

    #[test]
    fn aggregate_and_slot_exhaustion_release_their_actual_capacity() {
        let mut memory = Memory::new();
        let first = memory.alloc(16 * 1024 * 1024);
        let second = memory.alloc(16 * 1024 * 1024);
        assert!(!first.is_null() && !second.is_null());
        assert_eq!(memory.used, TOTAL_BYTES);
        assert!(memory.alloc(1).is_null());
        assert!(memory.free(first, 16 * 1024 * 1024));
        let small = memory.alloc(1);
        assert!(!small.is_null());
        assert!(memory.free(small, 1));
        assert!(memory.free(second, 16 * 1024 * 1024));
        let slots: Vec<_> = (0..ALLOCATIONS).map(|_| memory.alloc(1)).collect();
        assert!(slots.iter().all(|ptr| !ptr.is_null()));
        assert!(memory.alloc(1).is_null());
        for ptr in slots {
            assert!(memory.free(ptr, 1));
        }
        assert_eq!(memory.used, 0);
    }
}
