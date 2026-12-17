//! Code memory for the Cranelift JITs (EE, IOP, VU) packed together.
//!
//! cranelift-jit's own memory starts a new page (its own allocation and `mprotect`) for
//! every finalized function, so with one block a function each block took at least a
//! 4 KB page of code (and pages of constants): ~50 K IOP blocks or ~20 K EE blocks spread
//! over 100-200 MB, an instruction-TLB and cache miss on almost every block entered. Here
//! code, constants and data go one after another into 16 MB chunks mapped read / write /
//! execute once, so `finalize` changes nothing. x86-64 only (its instruction caches follow
//! stores; a block is handed to the thread that runs it through a channel after it was
//! written); elsewhere, if the mapping is refused, or with `MIMESYS_JIT_PACK=0`, the
//! default provider is used.

use cranelift_jit::{BranchProtection, JITBuilder, JITMemoryKind, JITMemoryProvider};
use cranelift_module::ModuleResult;

/// Bytes mapped at a time
const CHUNK: usize = 16 << 20;

/// Bump allocator over read / write / execute chunks
pub struct Packed {
    chunks: Vec<region::Allocation>,
    pos: usize,
}

// SAFETY: the chunks are plain memory owned by this value alone (as cranelift-jit's own
// providers, which are Send)
unsafe impl Send for Packed {}

impl Packed {
    /// None when the host refuses read / write / execute memory
    pub fn new() -> Option<Self> {
        let first = region::alloc(CHUNK, region::Protection::READ_WRITE_EXECUTE).ok()?;
        Some(Self { chunks: vec![first], pos: 0 })
    }

    /// Bytes handed out in the last chunk, and chunks (tests)
    pub fn used(&self) -> (usize, usize) { (self.pos, self.chunks.len()) }
}

impl JITMemoryProvider for Packed {
    fn allocate(&mut self, size: usize, align: u64, _kind: JITMemoryKind) -> std::io::Result<*mut u8> {
        let align = (align as usize).max(16);
        let mut at = (self.pos + align - 1) & !(align - 1);
        if at + size > CHUNK {
            let len = size.max(CHUNK);
            let c = region::alloc(len, region::Protection::READ_WRITE_EXECUTE)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
            self.chunks.push(c);
            at = 0;
        }
        let base = self.chunks.last().unwrap().as_ptr::<u8>() as *mut u8;
        self.pos = at + size;
        // SAFETY: `at + size` is inside the last chunk
        Ok(unsafe { base.add(at) })
    }

    unsafe fn free_memory(&mut self) {
        self.chunks.clear();
        self.pos = 0;
    }

    fn finalize(&mut self, _bp: BranchProtection) -> ModuleResult<()> { Ok(()) }
}

/// Code memory packed (see the module notes) when it can be
pub fn use_packed(b: &mut JITBuilder) {
    if !cfg!(target_arch = "x86_64") || std::env::var("MIMESYS_JIT_PACK").is_ok_and(|v| v == "0") { return; }
    if let Some(p) = Packed::new() { b.memory_provider(Box::new(p)); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocations_follow_each_other_and_grow_new_chunks() {
        let Some(mut p) = Packed::new() else { return };
        let a = p.allocate(100, 16, JITMemoryKind::Executable).unwrap() as usize;
        let b = p.allocate(10, 8, JITMemoryKind::ReadOnly).unwrap() as usize;
        assert_eq!(b, a + 112, "packed after the first, 16-byte aligned");
        p.allocate(CHUNK - 200, 16, JITMemoryKind::Executable).unwrap();
        let d = p.allocate(4096, 16, JITMemoryKind::Executable).unwrap();
        assert_eq!(p.used().1, 2, "a new chunk when the first is full");
        unsafe { *d = 0xC3; }
    }
}
