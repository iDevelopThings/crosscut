//! Counts what Tree-sitter holds on the heap, so the tree cache is bounded by measured bytes
//! rather than an estimate of a tree's size.
//!
//! Tree-sitter allocates through four functions it lets a host replace once per process,
//! before any other call. These wrap the C runtime's own, so a block allocated before the
//! wrappers were installed, or by a grammar's scanner that calls the runtime directly, is
//! still freed by the matching function. Trees share subtrees, so no single tree's size is
//! defined; the total is.

use std::ffi::c_void;
use std::sync::Once;
use std::sync::atomic::{AtomicIsize, Ordering};

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn realloc(block: *mut c_void, size: usize) -> *mut c_void;
    fn free(block: *mut c_void);
    /// The usable size of a block the C runtime allocated.
    fn _msize(block: *mut c_void) -> usize;
}

/// Signed, so a block freed here that was allocated before the wrappers took over cannot
/// wrap the count; it reads as zero at worst.
static LIVE: AtomicIsize = AtomicIsize::new(0);

fn add(bytes: usize) {
    LIVE.fetch_add(bytes as isize, Ordering::Relaxed);
}

fn sub(bytes: usize) {
    LIVE.fetch_sub(bytes as isize, Ordering::Relaxed);
}

/// Tree-sitter may not be handed null for a non-zero size: its default allocator aborts when
/// memory runs out, and its callers do not check.
fn or_abort(block: *mut c_void, size: usize) -> *mut c_void {
    if block.is_null() && size != 0 {
        std::process::abort();
    }
    block
}

unsafe extern "C" fn counted_malloc(size: usize) -> *mut c_void {
    let block = or_abort(unsafe { malloc(size) }, size);
    if !block.is_null() {
        add(unsafe { _msize(block) });
    }
    block
}

unsafe extern "C" fn counted_calloc(count: usize, size: usize) -> *mut c_void {
    let block = or_abort(unsafe { calloc(count, size) }, count.saturating_mul(size));
    if !block.is_null() {
        add(unsafe { _msize(block) });
    }
    block
}

unsafe extern "C" fn counted_realloc(block: *mut c_void, size: usize) -> *mut c_void {
    let before = if block.is_null() {
        0
    } else {
        unsafe { _msize(block) }
    };
    let moved = or_abort(unsafe { realloc(block, size) }, size);
    if !moved.is_null() {
        sub(before);
        add(unsafe { _msize(moved) });
    } else if size == 0 {
        // The runtime frees the block and returns null.
        sub(before);
    }
    moved
}

unsafe extern "C" fn counted_free(block: *mut c_void) {
    if !block.is_null() {
        sub(unsafe { _msize(block) });
        unsafe { free(block) };
    }
}

/// Installs the counting functions. Runs once per process, before this crate makes any other
/// Tree-sitter call; nothing else in the daemon calls Tree-sitter.
pub(crate) fn install() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        // SAFETY: the four wrap one allocator family, the C runtime's, which aligns as
        // `malloc` does; out of memory, they abort rather than return null.
        // `Once` runs this before any Tree-sitter object of this crate exists, and only once.
        unsafe {
            tree_sitter::set_allocator(Some(tree_sitter::Allocator {
                malloc: counted_malloc,
                calloc: counted_calloc,
                realloc: counted_realloc,
                free: counted_free,
            }));
        }
    });
}

/// Bytes Tree-sitter holds now, across every tree, parser and query in the process.
pub(crate) fn live_bytes() -> usize {
    usize::try_from(LIVE.load(Ordering::Relaxed)).unwrap_or(0)
}
