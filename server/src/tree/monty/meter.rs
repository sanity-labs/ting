//! Monty's memory and checkpoint hooks are process-wide, but its execution
//! windows are synchronous. Charge allocations only inside such a window, on
//! its thread. Leave before awaiting any host work. The guard owns no pointers.
use bashkit::ExecutionBudget;
use monty_types::ResourceError;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    sync::OnceLock,
};

thread_local! {
    // No destructor, initialization, allocation or panicking arithmetic in
    // allocator callbacks. None outside Monty, even while awaiting a VFS call.
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
    static WORK: RefCell<Option<Work>> = const { RefCell::new(None) };
}

struct Metered;

#[global_allocator]
static ALLOC: Metered = Metered;

#[inline]
fn resize(old: usize, new: usize) {
    let _ = BYTES.try_with(|b| {
        if let Some(live) = b.get() {
            b.set(Some(live.saturating_sub(old).saturating_add(new)));
        }
    });
}

// SAFETY: This wrapper never accesses the allocation. Each operation delegates
// the caller's original pointer and layout unchanged to the same allocator.
unsafe impl GlobalAlloc for Metered {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            resize(0, layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            resize(0, layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        resize(layout.size(), 0);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new) };
        if !p.is_null() {
            resize(layout.size(), new);
        }
        p
    }
}

struct Work {
    budget: ExecutionBudget,
    ticks: u64,
    charged: u64,
}

fn used() -> usize {
    BYTES.get().unwrap_or_default()
}

// Match Bashkit's per-VM work tariff. Its shared budget also handles
// cancellation and wall-clock expiry during CPU-bound Python loops.
fn checkpoint() -> Result<(), ResourceError> {
    WORK.with_borrow_mut(|active| {
        if let Some(work) = active {
            work.ticks += 1;
            let units = (used().div_ceil(64) as u64).max(work.charged);
            let cost = units - work.charged + u64::from(work.ticks.is_multiple_of(64));
            work.charged = units;
            if work.budget.consume_work(cost).is_err() {
                return Err(ResourceError::Memory { limit: 0, used: 1 });
            }
        }
        Ok(())
    })
}

pub(super) struct Meter {
    pub live: usize,
    work: Option<Work>,
}

impl Meter {
    pub fn new(budget: Option<ExecutionBudget>) -> Result<Self, &'static str> {
        static HOOKS: OnceLock<Result<(), &'static str>> = OnceLock::new();
        (*HOOKS.get_or_init(|| {
            monty_types::set_memory_probe(used)?;
            monty_types::set_checkpoint_hook(checkpoint)
        }))?;
        Ok(Self {
            live: 0,
            work: budget.map(|budget| Work {
                budget,
                ticks: 0,
                charged: 0,
            }),
        })
    }

    pub fn run<T>(&mut self, body: impl FnOnce() -> T) -> T {
        struct Window<'a> {
            previous: Option<usize>,
            work: Option<Work>,
            meter: &'a mut Meter,
        }
        impl Drop for Window<'_> {
            fn drop(&mut self) {
                self.meter.live = BYTES.replace(self.previous).unwrap_or_default();
                self.meter.work = WORK.replace(self.work.take());
            }
        }
        // Same stack allowance as Bashkit's in-process evaluator.
        stacker::maybe_grow(32 << 20, 64 << 20, || {
            let _guard = Window {
                previous: BYTES.replace(Some(self.live)),
                work: WORK.replace(self.work.take()),
                meter: self,
            };
            body()
        })
    }
}
