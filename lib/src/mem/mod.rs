//! Memory management.

mod frame;
mod heap;
mod paging;

use crate::{dtb, stack, sync::Spinlock};
use core::{
    alloc::{GlobalAlloc, Layout},
    fmt, iter,
    ops::Range,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use frame::FrameAlloc;
use heap::KernelHeap;
use paging::Access;

/// Size of a page in bytes.
pub const PAGE_SIZE: usize = 4096;

// Set by the linker script. All of them are page aligned.
unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_end: u8;
    static __kernel_end: u8;
}

/// An address in physical memory.
///
/// Pointers hold virtual addresses, so we figure out the relation between the two through this module. Kernel
/// memory that goes to the firmware or a device will get its address from [`phys_addr`] or
/// [`phys_buf`]. An address that comes from them, or from the device tree, gets turned into a
/// pointer with [`as_ptr`](Self::as_ptr).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysAddr(usize);

impl PhysAddr {
    pub const fn new(addr: usize) -> Self {
        Self(addr)
    }

    pub const fn get(self) -> usize {
        self.0
    }

    /// Returns the pointer that the kernel reaches this address through.
    ///
    /// Usable only if the address is in RAM, or in device registers that [`init`]
    /// maps. That holds before [`init`] too, i.e. when paging is off.
    pub fn as_ptr<T>(self) -> *mut T {
        // `init` maps every physical address at the same virtual address.
        self.0 as *mut T
    }
}

impl fmt::Debug for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PhysAddr({:#x})", self.0)
    }
}

/// Physical memory.
#[derive(Copy, Clone, Debug)]
pub struct PhysBuf {
    pub addr: PhysAddr,
    pub len: usize,
}

/// Returns the physical address that `ptr` is mapped to on the current hart, or `None` if it
/// isn't mapped.
pub fn phys_addr<T>(ptr: *const T) -> Option<PhysAddr> {
    paging::translate(ptr.addr()).map(|page| page.addr)
}

/// Returns the physical memory behind the start of the `len` bytes at `ptr`, or `None` if `ptr`
/// isn't mapped on the current hart.
///
/// Memory that is in one piece for the kernel can be spread across physical memory.
/// The result covers as much of the `len` bytes as the page of `ptr` holds. Call again to get
/// what is left.
pub fn phys_buf(ptr: *const u8, len: usize) -> Option<PhysBuf> {
    let page = paging::translate(ptr.addr())?;
    Some(PhysBuf {
        addr: page.addr,
        len: len.min(page.len),
    })
}

/// Free physical memory. `None` until [`init`] runs.
static FRAMES: Spinlock<Option<FrameAlloc>> = Spinlock::new(None);

/// `satp` value of the kernel page table. Zero until [`init`] runs.
static KERNEL_SATP: AtomicUsize = AtomicUsize::new(0);

/// Sets up kernel memory and turns on paging for the boot hart.
///
/// All RAM gets identity mapped:
/// - kernel code is rx
/// - kernel constants are read only,
/// - the guard pages of the [`stack`]s aren't mapped at all
/// - everything else as rw
///
/// The registers of the PLIC get identity mapped as rw too. Nothing else is mapped, so other devices
/// will be memory faults. RAM that isn't the kernel image, the device tree, or reserved by the device tree
/// goes to the kernel's heap.
///
/// # Safety
/// - Must be called once, on the boot hart, after
///   [`init_current_cpu`](crate::cpu::init_current_cpu) and before any other hart runs Rust code
///   that uses memory outside the kernel image.
/// - `info` must describe the memory of this machine.
/// - Nothing may use RAM outside the kernel image, the device tree, and the ranges reserved by
///   the device tree.
///
/// # Panics
/// Panics if the device tree has no usable memory, mem/PLIC doesn't fit the lower
/// half of the Sv39 address space, if PLIC overlaps memory, or if the hart doesn't support
/// Sv39.
pub unsafe fn init(info: &dtb::Info<'_>) {
    // Paging is off until the end of this function, so the addresses of the kernel image, the
    // device tree and the guard pages are physical here.
    let kernel = (&raw const __kernel_start).addr()..(&raw const __kernel_end).addr();
    let text_end = (&raw const __text_end).addr();
    let rodata_end = (&raw const __rodata_end).addr();

    let dtb = info.blob.as_ptr_range();
    let reserved = [kernel.clone(), dtb.start.addr()..dtb.end.addr()]
        .into_iter()
        .chain(info.memreserve().iter().map(addr_range));
    // Partial pages at either end of a range are unusable.
    let ram = info
        .mem()
        .iter()
        .map(addr_range)
        .map(|range| range.start.next_multiple_of(PAGE_SIZE)..range.end / PAGE_SIZE * PAGE_SIZE)
        .filter(|range| !range.is_empty());

    let start = ram.clone().map(|range| range.start).min();
    let end = ram.clone().map(|range| range.end).max();
    let (Some(start), Some(end)) = (start, end) else {
        panic!("device tree has no usable memory");
    };
    let span = start..end;

    let bitmap_size = FrameAlloc::bitmap_size(&span).next_multiple_of(PAGE_SIZE);
    let bitmap = ram
        .clone()
        .find_map(|range| find_unreserved(range, bitmap_size, reserved.clone()))
        .expect("no free memory for the frame bitmap");

    // SAFETY: `bitmap` is page aligned RAM that is big enough and that nothing else claims.
    let mut frames = unsafe { FrameAlloc::new(&span, PhysAddr::new(bitmap)) };
    for range in ram.clone() {
        frames.release(range);
    }
    for range in reserved {
        frames.reserve(range);
    }
    frames.reserve(bitmap..bitmap + bitmap_size);
    // The heap can't hand out a null pointer.
    frames.reserve(0..PAGE_SIZE);

    let segments = [
        (0..kernel.start, Access::ReadWrite),
        (kernel.start..text_end, Access::ReadExec),
        (text_end..rodata_end, Access::Read),
        (rodata_end..usize::MAX, Access::ReadWrite),
    ];
    let root = paging::new_table(&mut frames);
    for range in ram {
        for (segment, access) in &segments {
            let part = range.start.max(segment.start)..range.end.min(segment.end);
            if part.is_empty() {
                continue;
            }
            for piece in without(part, stack::guards()) {
                // SAFETY: `root` is a new table that no hart uses yet, and paging is off.
                unsafe { paging::map(root, piece, *access, &mut frames) };
            }
        }
    }
    if let Some(plic) = &info.plic {
        let reg = addr_range(&plic.reg);
        let pages = reg.start / PAGE_SIZE * PAGE_SIZE..reg.end.next_multiple_of(PAGE_SIZE);
        // SAFETY: same as above
        unsafe { paging::map(root, pages, Access::ReadWrite, &mut frames) };
    }

    let satp = paging::satp(root);
    KERNEL_SATP.store(satp, Ordering::Release);
    // SAFETY: The kernel image, including the stacks, is in RAM, and all RAM is identity mapped
    // with the access the linker script lays out. Nothing uses the guard pages that are left
    // out.
    unsafe { paging::activate(satp) };

    *FRAMES.lock() = Some(frames);
    init_heap(&FRAMES);
}

/// Turns on paging for a secondary hart.
///
/// # Safety
/// Must be called after [`init`] has returned on the boot hart.
///
/// # Panics
/// Panics if the hart doesn't support Sv39.
pub unsafe fn init_hart() {
    let satp = KERNEL_SATP.load(Ordering::Acquire);
    assert_ne!(satp, 0, "mem::init hasn't run on the boot hart");
    // SAFETY: The kernel page table identity maps the kernel image, including the stacks.
    unsafe { paging::activate(satp) };
}

pub(crate) fn addr_range(range: &dtb::Range) -> Range<usize> {
    let base = usize::try_from(range.base).expect("physical addresses fit in usize on RV64");
    let size = usize::try_from(range.size).expect("physical sizes fit in usize on RV64");
    base..base.saturating_add(size)
}

/// Returns the parts of `range` that are outside every hole, lowest first.
///
/// `range` must not be empty. `holes` must go from the lowest to the highest without overlap.
fn without(
    range: Range<usize>,
    holes: impl Iterator<Item = Range<usize>>,
) -> impl Iterator<Item = Range<usize>> {
    let mut start = range.start;
    // The empty hole at the end brings out what is left after the last real one.
    holes
        .chain(iter::once(range.end..range.end))
        .filter_map(move |hole| {
            let part = start..hole.start.clamp(start, range.end);
            start = hole.end.clamp(start, range.end);
            (!part.is_empty()).then_some(part)
        })
}

/// Returns the first page aligned address in `within` where `size` bytes miss every reserved
/// range.
fn find_unreserved(
    within: Range<usize>,
    size: usize,
    reserved: impl Iterator<Item = Range<usize>> + Clone,
) -> Option<usize> {
    let mut start = within.start;
    'retry: loop {
        let end = start.checked_add(size)?;
        if end > within.end {
            return None;
        }

        for range in reserved.clone() {
            if range.start < end && start < range.end {
                start = range.end.next_multiple_of(PAGE_SIZE);
                continue 'retry;
            }
        }
        return Some(start);
    }
}

// SAFETY: `init` maps every frame as writable where `PhysAddr::as_ptr` points, with frames that
// follow each other in the same order, and the mappings stay forever. The lock makes calls safe
// from any hart, and the frame allocator won't alloc from the heap.
unsafe impl PageSource for Spinlock<Option<FrameAlloc>> {
    unsafe fn alloc_pages(&self, count: usize, align: usize) -> Option<NonNull<u8>> {
        let addr = self.lock().as_mut()?.alloc(count, align)?;
        NonNull::new(addr.as_ptr())
    }

    unsafe fn dealloc_pages(&self, base: NonNull<u8>, count: usize) {
        // The pages came from `alloc_pages` as one run of frames, so the first one is enough to
        // find all of them.
        let addr = phys_addr(base.as_ptr()).expect("pages from `alloc_pages` stay mapped");
        self.lock()
            .as_mut()
            .expect("pages can only come from an initialized frame allocator")
            .free(addr, count);
    }
}

/// Provides mapped kernel virtual memory to the heap.
///
/// # Safety
/// Implementations must:
/// - Return `count` contiguous, writable virtual pages.
/// - Align returned addresses to `align * PAGE_SIZE`.
/// - Keep all pages mapped until `dealloc_pages`.
/// - Support concurrent calls if used elsewhere.
/// - Not recursively allocate through the heap.
///
/// The physical frames do not need to be contiguous.
pub unsafe trait PageSource: Sync {
    /// Allocates `count` pages aligned to `align` pages.
    ///
    /// # Safety
    /// `count` must be nonzero. `align` must be a nonzero power of two.
    ///
    /// The caller must eventually return the allocation with the same base and page count.
    unsafe fn alloc_pages(&self, count: usize, align: usize) -> Option<NonNull<u8>>;

    /// Frees `count` pages starting at `base`.
    ///
    /// # Safety
    /// `base` must be a live allocation from `alloc_pages`, with `count` being the original count.
    ///
    /// No references into this allocation may remain in use.
    unsafe fn dealloc_pages(&self, base: NonNull<u8>, count: usize);
}

#[global_allocator]
static KERNEL_ALLOC: KernelAllocator = KernelAllocator {
    initialized: AtomicBool::new(false),
    heap: Spinlock::new(KernelHeap::empty()),
};

/// Gives the kernel heap its page source. Allocations fail until this is called.
///
/// # Panics
/// Panics if called more than once.
pub fn init_heap(page_source: &'static dyn PageSource) {
    KERNEL_ALLOC.heap.lock().init(page_source);
    KERNEL_ALLOC.initialized.store(true, Ordering::Release);
}

struct KernelAllocator {
    // Lets allocations before `init_heap` fail without touching the lock, which needs per-hart
    // state.
    initialized: AtomicBool,
    heap: Spinlock<KernelHeap>,
}

// SAFETY: Allocation and deallocation go through the heap lock.
unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == 0 {
            return ptr::null_mut();
        }

        if !self.initialized.load(Ordering::Acquire) {
            return ptr::null_mut();
        }

        let mut heap = self.heap.lock();

        // SAFETY: The lock gives exclusive access to the heap.
        unsafe { heap.alloc(layout).map_or(ptr::null_mut(), |p| p.as_ptr()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let Some(ptr) = NonNull::new(ptr) else {
            return;
        };
        if layout.size() == 0 {
            return;
        }

        // Valid allocations must originate from an initialized heap.
        let mut heap = self.heap.lock();

        // SAFETY: The caller guarantees `ptr` was allocated with `layout` by this allocator.
        unsafe { heap.dealloc(ptr, layout) };
    }
}
