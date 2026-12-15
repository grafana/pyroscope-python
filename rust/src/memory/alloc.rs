use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use pyo3::prelude::*;

use super::gil_cell::GilCell;
use super::heap::{self, MAX_HEAP_SAMPLE_SIZE};
use super::traceback::TRACEBACK_MAX_NFRAME;

struct MemallocContext {
    domain: PyMemAllocatorDomain,
    hooks: Hooks,
    max_nframe: GilCell<u16>,
    saved_alloc: SavedAllocator,
    tracked_gil: AtomicPtr<c_void>,
    chained: GilCell<bool>,
}

struct Hooks {
    malloc: extern "C" fn(*mut c_void, usize) -> *mut c_void,
    calloc: extern "C" fn(*mut c_void, usize, usize) -> *mut c_void,
    realloc: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    free: extern "C" fn(*mut c_void, *mut c_void),
}

static GLOBAL_MEMALLOC_CTX: MemallocContext = MemallocContext::new(
    PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
    Hooks {
        malloc: memalloc_malloc,
        calloc: memalloc_calloc,
        realloc: memalloc_realloc,
        free: memalloc_free,
    },
);

#[cfg(Py_3_12)]
static GLOBAL_MEMALLOC_CTX_MEM: MemallocContext = MemallocContext::new(
    PyMemAllocatorDomain::PYMEM_DOMAIN_MEM,
    Hooks {
        malloc: memalloc_malloc_mem,
        calloc: memalloc_calloc_mem,
        realloc: memalloc_realloc_mem,
        free: memalloc_free_mem,
    },
);

static MEMALLOC_ENABLED: GilCell<bool> = GilCell::new(false);

const PROBE_SIZE: usize = 64;

impl MemallocContext {
    const fn new(domain: PyMemAllocatorDomain, hooks: Hooks) -> Self {
        Self {
            domain,
            hooks,
            max_nframe: GilCell::new(0),
            saved_alloc: SavedAllocator::new(),
            tracked_gil: AtomicPtr::new(ptr::null_mut()),
            chained: GilCell::new(false),
        }
    }

    fn as_ctx(&'static self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    #[inline(always)]
    fn tracks_calling_thread(&self) -> bool {
        let tracked_gil = self.tracked_gil.load(Ordering::Relaxed);
        #[cfg(Py_3_12)]
        {
            if tracked_gil.is_null() {
                return false;
            }
            let tstate = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
            !tstate.is_null() && unsafe { gil_of(tstate) } == tracked_gil
        }
        #[cfg(not(Py_3_12))]
        !tracked_gil.is_null()
    }

    #[inline(always)]
    unsafe fn track(&self, ptr: *mut c_void, size: usize) {
        let max_nframe = unsafe { self.max_nframe.with(|max_nframe| *max_nframe) };
        unsafe { heap::memalloc_heap_track(max_nframe, ptr, size, self.domain) };
    }

    fn hooks(&'static self) -> PyMemAllocatorEx {
        PyMemAllocatorEx {
            ctx: self.as_ctx(),
            malloc: Some(self.hooks.malloc),
            calloc: Some(self.hooks.calloc),
            realloc: Some(self.hooks.realloc),
            free: Some(self.hooks.free),
        }
    }

    fn is_hooks(&'static self, alloc: &PyMemAllocatorEx) -> bool {
        alloc.ctx == self.as_ctx()
    }

    fn install(&'static self, py: Python<'_>, gil: *mut c_void) {
        let current = current_allocator(py, self.domain);
        if self.is_hooks(&current) {
            debug_assert!(self.saved_alloc.load().is_some());
        } else if !self.chained.get(py) || !self.reaches_hooks(py, gil) {
            unsafe { self.saved_alloc.save(py, current) };
            let mut alloc = self.hooks();
            unsafe { PyMem_SetAllocator(self.domain, &mut alloc) };
        }
        self.chained.set(py, true);
    }

    fn enable(&self, gil: *mut c_void) {
        self.tracked_gil.store(gil, Ordering::Relaxed);
    }

    fn reaches_hooks(&self, py: Python<'_>, gil: *mut c_void) -> bool {
        let mut allocated = true;
        self.enable(gil);
        let seen = heap::memalloc_heap_count_bytes_no_sampling(py, || unsafe {
            let block = domain_malloc(self.domain, PROBE_SIZE);
            allocated = !block.is_null();
            domain_free(self.domain, block);
        });
        self.disable();
        !allocated || seen != 0
    }

    fn uninstall(&'static self, py: Python<'_>) {
        self.disable();
        if !self.chained.get(py) {
            return;
        }
        let current = current_allocator(py, self.domain);
        if !self.is_hooks(&current) {
            return;
        }
        if let Some(mut restore) = self.saved_alloc.load() {
            unsafe { PyMem_SetAllocator(self.domain, &mut restore) };
            self.chained.set(py, false);
        }
    }

    fn disable(&self) {
        self.tracked_gil.store(ptr::null_mut(), Ordering::Relaxed);
    }
}

#[cfg(Py_3_12)]
#[inline(always)]
unsafe fn gil_of(tstate: *mut pyo3::ffi::PyThreadState) -> *mut c_void {
    use pyroscope_python_offsets as layout;
    unsafe {
        let interp = tstate
            .cast::<u8>()
            .add(layout::THREAD_INTERP)
            .cast::<*const u8>()
            .read();
        interp
            .add(layout::INTERP_CEVAL_GIL)
            .cast::<*mut c_void>()
            .read()
    }
}

#[cfg(Py_3_12)]
fn calling_thread_gil(_py: Python<'_>) -> *mut c_void {
    unsafe { gil_of(pyo3::ffi::PyThreadState_Get()) }
}

#[cfg(not(Py_3_12))]
fn calling_thread_gil(_py: Python<'_>) -> *mut c_void {
    ptr::NonNull::dangling().as_ptr()
}

fn current_allocator(_py: Python<'_>, domain: PyMemAllocatorDomain) -> PyMemAllocatorEx {
    let mut alloc = NO_ALLOCATOR;
    unsafe { PyMem_GetAllocator(domain, &mut alloc) };
    alloc
}

unsafe fn domain_malloc(domain: PyMemAllocatorDomain, size: usize) -> *mut c_void {
    unsafe {
        match domain {
            PyMemAllocatorDomain::PYMEM_DOMAIN_MEM => pyo3::ffi::PyMem_Malloc(size),
            _ => pyo3::ffi::PyObject_Malloc(size),
        }
    }
}

unsafe fn domain_free(domain: PyMemAllocatorDomain, block: *mut c_void) {
    unsafe {
        match domain {
            PyMemAllocatorDomain::PYMEM_DOMAIN_MEM => pyo3::ffi::PyMem_Free(block),
            _ => pyo3::ffi::PyObject_Free(block),
        }
    }
}

struct SavedAllocator {
    buf: [UnsafeCell<PyMemAllocatorEx>; 2],
    slot: GilCell<usize>,
    published: AtomicPtr<PyMemAllocatorEx>,
}

const NO_ALLOCATOR: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: ptr::null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
};

unsafe impl Sync for SavedAllocator {}

impl SavedAllocator {
    const fn new() -> Self {
        Self {
            buf: [UnsafeCell::new(NO_ALLOCATOR), UnsafeCell::new(NO_ALLOCATOR)],
            slot: GilCell::new(0),
            published: AtomicPtr::new(ptr::null_mut()),
        }
    }

    unsafe fn save(&self, py: Python<'_>, alloc: PyMemAllocatorEx) {
        let slot = self.slot.get(py);
        self.slot.set(py, 1 - slot);
        let saved = self.buf[slot].get();
        unsafe { saved.write(alloc) };
        self.published.store(saved, Ordering::Release);
    }

    fn load(&self) -> Option<PyMemAllocatorEx> {
        let saved = self.published.load(Ordering::Acquire);
        (!saved.is_null()).then(|| unsafe { saved.read() })
    }
}

macro_rules! domain_hooks {
    ($context:ident: $malloc:ident, $calloc:ident, $realloc:ident, $free:ident) => {
        extern "C" fn $malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
            memalloc_alloc(&$context, false, 1, size)
        }

        extern "C" fn $calloc(_ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
            memalloc_alloc(&$context, true, nelem, elsize)
        }

        extern "C" fn $realloc(
            _ctx: *mut c_void,
            ptr: *mut c_void,
            new_size: usize,
        ) -> *mut c_void {
            memalloc_realloc_in(&$context, ptr, new_size)
        }

        extern "C" fn $free(_ctx: *mut c_void, ptr: *mut c_void) {
            memalloc_free_in(&$context, ptr)
        }
    };
}

domain_hooks!(GLOBAL_MEMALLOC_CTX: memalloc_malloc, memalloc_calloc, memalloc_realloc, memalloc_free);
#[cfg(Py_3_12)]
domain_hooks!(
    GLOBAL_MEMALLOC_CTX_MEM: memalloc_malloc_mem,
    memalloc_calloc_mem,
    memalloc_realloc_mem,
    memalloc_free_mem
);

#[inline(always)]
fn memalloc_free_in(memalloc_ctx: &'static MemallocContext, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }

    if memalloc_ctx.tracks_calling_thread() {
        unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };
    } else {
        note_untracked_free(memalloc_ctx);
    }

    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return;
    };
    let Some(free) = alloc.free else {
        return;
    };
    free(alloc.ctx, ptr);
}

#[inline(always)]
fn memalloc_alloc(
    memalloc_ctx: &'static MemallocContext,
    use_calloc: bool,
    nelem: usize,
    elsize: usize,
) -> *mut c_void {
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return ptr::null_mut();
    };

    let size = nelem.wrapping_mul(elsize);
    let ptr = if use_calloc {
        let Some(calloc) = alloc.calloc else {
            return ptr::null_mut();
        };
        calloc(alloc.ctx, nelem, elsize)
    } else {
        let Some(malloc) = alloc.malloc else {
            return ptr::null_mut();
        };
        malloc(alloc.ctx, size)
    };

    if !ptr.is_null() && memalloc_ctx.tracks_calling_thread() {
        unsafe { memalloc_ctx.track(ptr, size) };
    }

    ptr
}

#[inline(always)]
fn memalloc_realloc_in(
    memalloc_ctx: &'static MemallocContext,
    ptr: *mut c_void,
    new_size: usize,
) -> *mut c_void {
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return ptr::null_mut();
    };
    let Some(realloc) = alloc.realloc else {
        return ptr::null_mut();
    };
    let ptr2 = realloc(alloc.ctx, ptr, new_size);
    if !memalloc_ctx.tracks_calling_thread() {
        if !ptr.is_null() {
            note_untracked_free(memalloc_ctx);
        }
        return ptr2;
    }
    if !ptr2.is_null() {
        unsafe {
            heap::memalloc_heap_untrack_no_cpython(ptr);
            memalloc_ctx.track(ptr2, new_size);
        }
    } else if new_size == 0 && !ptr.is_null() {
        unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };
    }

    ptr2
}

#[inline(always)]
fn note_untracked_free(memalloc_ctx: &MemallocContext) {
    #[cfg(debug_assertions)]
    if !memalloc_ctx.tracked_gil.load(Ordering::Relaxed).is_null() {
        heap::note_untracked_free();
    }
    #[cfg(not(debug_assertions))]
    let _ = memalloc_ctx;
}

pub(crate) fn memalloc_start(
    py: Python<'_>,
    max_nframe: u16,
    heap_sample_size: u64,
    enable_mem_domain: bool,
) -> PyResult<()> {
    if MEMALLOC_ENABLED.get(py) {
        return Err(PyRuntimeError::new_err(
            "the memalloc module is already started",
        ));
    }

    if !(1..=TRACEBACK_MAX_NFRAME).contains(&max_nframe) {
        return Err(PyValueError::new_err(format!(
            "the number of frames must be in range [1; {TRACEBACK_MAX_NFRAME}]"
        )));
    }

    GLOBAL_MEMALLOC_CTX.max_nframe.set(py, max_nframe);

    if heap_sample_size > u64::from(MAX_HEAP_SAMPLE_SIZE) {
        return Err(PyValueError::new_err(format!(
            "the heap sample size must be in range [0; {MAX_HEAP_SAMPLE_SIZE}]"
        )));
    }

    if !heap::memalloc_heap_tracker_init_no_cpython(py, heap_sample_size as u32) {
        return Err(PyRuntimeError::new_err("failed to initialize heap tracker"));
    }

    let gil = calling_thread_gil(py);
    GLOBAL_MEMALLOC_CTX.install(py, gil);

    #[cfg(Py_3_12)]
    if enable_mem_domain {
        GLOBAL_MEMALLOC_CTX_MEM.max_nframe.set(py, max_nframe);
        GLOBAL_MEMALLOC_CTX_MEM.install(py, gil);
        GLOBAL_MEMALLOC_CTX_MEM.enable(gil);
    }
    #[cfg(not(Py_3_12))]
    let _ = enable_mem_domain;

    GLOBAL_MEMALLOC_CTX.enable(gil);

    MEMALLOC_ENABLED.set(py, true);

    Ok(())
}

pub(crate) fn memalloc_stop(py: Python<'_>) {
    GLOBAL_MEMALLOC_CTX.uninstall(py);
    #[cfg(Py_3_12)]
    GLOBAL_MEMALLOC_CTX_MEM.uninstall(py);

    if !MEMALLOC_ENABLED.get(py) {
        return;
    }

    heap::memalloc_heap_tracker_deinit_no_cpython(py);

    MEMALLOC_ENABLED.set(py, false);
}

pub(crate) fn memalloc_heap_py(py: Python<'_>) {
    if !MEMALLOC_ENABLED.get(py) {
        return;
    }

    heap::memalloc_heap_no_cpython(py);
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::cell::Cell;
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pyo3::ffi;
    use pyo3::types::{PyBytes, PyModule, PyTuple};

    use super::super::cpython_tests::{
        Frame, Sample, dropped, in_child_process, lock, take_samples,
    };
    use super::*;

    const OBJ: PyMemAllocatorDomain = PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ;
    const MEM: PyMemAllocatorDomain = PyMemAllocatorDomain::PYMEM_DOMAIN_MEM;

    type Allocator = [usize; 5];

    fn comparable(alloc: PyMemAllocatorEx) -> Allocator {
        [
            alloc.ctx as usize,
            alloc.malloc.map_or(0, |f| f as usize),
            alloc.calloc.map_or(0, |f| f as usize),
            alloc.realloc.map_or(0, |f| f as usize),
            alloc.free.map_or(0, |f| f as usize),
        ]
    }

    fn allocators() -> (Allocator, Allocator) {
        let get = |domain| {
            let mut alloc = NO_ALLOCATOR;
            unsafe { PyMem_GetAllocator(domain, &mut alloc) };
            comparable(alloc)
        };
        (get(OBJ), get(MEM))
    }

    fn hooks(memalloc_ctx: &'static MemallocContext) -> Allocator {
        comparable(memalloc_ctx.hooks())
    }

    fn hooked(original: (Allocator, Allocator)) -> (Allocator, Allocator) {
        let mem = if cfg!(Py_3_12) {
            mem_hooks()
        } else {
            original.1
        };
        (hooks(&GLOBAL_MEMALLOC_CTX), mem)
    }

    fn mem_hooks() -> Allocator {
        #[cfg(Py_3_12)]
        return hooks(&GLOBAL_MEMALLOC_CTX_MEM);
        #[cfg(not(Py_3_12))]
        unreachable!("no MEM-domain hooks before Python 3.12");
    }

    fn saved_allocators() -> (Option<Allocator>, Option<Allocator>) {
        #[cfg(Py_3_12)]
        let mem = GLOBAL_MEMALLOC_CTX_MEM.saved_alloc.load().map(comparable);
        #[cfg(not(Py_3_12))]
        let mem = None;
        (GLOBAL_MEMALLOC_CTX.saved_alloc.load().map(comparable), mem)
    }

    fn assert_error<E: pyo3::PyTypeInfo>(py: Python<'_>, result: PyResult<()>, message: &str) {
        let err = result.expect_err(message);
        assert!(err.is_instance_of::<E>(py), "{err}");
        assert_eq!(err.value(py).to_string(), message);
    }

    const FILENAME: &str = "memalloc_hooks.py";
    const SOURCE: &CStr = c"def obj_malloc_site(size):
    obj_malloc(size)
def obj_calloc_site(nelem, elsize):
    obj_calloc(nelem, elsize)
def obj_realloc_site(size):
    obj_realloc(size)
def obj_free_site():
    obj_free()
def mem_malloc_site(size):
    mem_malloc(size)
def mem_free_site():
    mem_free()
def nested_site(size):
    obj_malloc_site(size)
def track_site(size):
    track(size)
";

    fn site(name: &str, line: i64) -> Frame {
        (name.to_owned(), FILENAME.to_owned(), line)
    }

    static OBJ_PTR: AtomicUsize = AtomicUsize::new(0);
    static MEM_PTR: AtomicUsize = AtomicUsize::new(0);

    #[pyfunction]
    fn obj_malloc(size: usize) {
        OBJ_PTR.store(
            unsafe { ffi::PyObject_Malloc(size) } as usize,
            Ordering::Relaxed,
        );
    }

    #[pyfunction]
    fn obj_calloc(nelem: usize, elsize: usize) {
        let ptr = unsafe { ffi::PyObject_Calloc(nelem, elsize) };
        OBJ_PTR.store(ptr as usize, Ordering::Relaxed);
    }

    #[pyfunction]
    fn obj_realloc(size: usize) {
        let ptr = OBJ_PTR.load(Ordering::Relaxed) as *mut c_void;
        let ptr2 = unsafe { ffi::PyObject_Realloc(ptr, size) };
        if !ptr2.is_null() || size == 0 {
            OBJ_PTR.store(ptr2 as usize, Ordering::Relaxed);
        }
    }

    #[pyfunction]
    fn obj_free() {
        let ptr = OBJ_PTR.swap(0, Ordering::Relaxed);
        unsafe { ffi::PyObject_Free(ptr as *mut c_void) };
    }

    #[pyfunction]
    fn mem_malloc(size: usize) {
        MEM_PTR.store(
            unsafe { ffi::PyMem_Malloc(size) } as usize,
            Ordering::Relaxed,
        );
    }

    #[pyfunction]
    fn mem_free() {
        let ptr = MEM_PTR.swap(0, Ordering::Relaxed);
        unsafe { ffi::PyMem_Free(ptr as *mut c_void) };
    }

    #[pyfunction]
    fn track(size: usize) {
        unsafe { heap::memalloc_heap_track(128, ptr::dangling_mut(), size, OBJ) };
    }

    fn hooks_module(py: Python<'_>) -> Bound<'_, PyModule> {
        let module =
            PyModule::from_code(py, SOURCE, c"memalloc_hooks.py", c"memalloc_hooks").unwrap();
        for function in [
            wrap_pyfunction!(obj_malloc, &module),
            wrap_pyfunction!(obj_calloc, &module),
            wrap_pyfunction!(obj_realloc, &module),
            wrap_pyfunction!(obj_free, &module),
            wrap_pyfunction!(mem_malloc, &module),
            wrap_pyfunction!(mem_free, &module),
            wrap_pyfunction!(track, &module),
        ] {
            module.add_function(function.unwrap()).unwrap();
        }
        module
    }

    fn call(module: &Bound<'_, PyModule>, entry: &str, args: &[usize]) {
        let args = PyTuple::new(module.py(), args).unwrap();
        module.getattr(entry).unwrap().call1(args).unwrap();
    }

    fn site_samples() -> Vec<Sample> {
        take_samples()
            .into_iter()
            .filter(|(stack, _)| stack.last().is_some_and(|(_, file, _)| file == FILENAME))
            .collect()
    }

    static REAL_OBJ: SavedAllocator = SavedAllocator::new();
    static FAILING: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static LIBC: Cell<bool> = const { Cell::new(false) };
    }

    fn real_obj() -> PyMemAllocatorEx {
        REAL_OBJ.load().unwrap()
    }

    extern "C" fn fake_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
        if LIBC.get() {
            return unsafe { libc::malloc(size) };
        }
        let real = real_obj();
        real.malloc.unwrap()(real.ctx, size)
    }

    extern "C" fn fake_calloc(_ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
        let real = real_obj();
        real.calloc.unwrap()(real.ctx, nelem, elsize)
    }

    extern "C" fn fake_realloc(_ctx: *mut c_void, ptr: *mut c_void, size: usize) -> *mut c_void {
        let real = real_obj();
        if !ptr.is_null() && ptr as usize == FAILING.load(Ordering::Relaxed) {
            if size == 0 && FAILING.swap(0, Ordering::Relaxed) == ptr as usize {
                real.free.unwrap()(real.ctx, ptr);
            }
            return ptr::null_mut();
        }
        real.realloc.unwrap()(real.ctx, ptr, size)
    }

    extern "C" fn fake_free(_ctx: *mut c_void, ptr: *mut c_void) {
        if LIBC.get() {
            unsafe { libc::free(ptr) };
            return;
        }
        let real = real_obj();
        real.free.unwrap()(real.ctx, ptr);
    }

    struct Cleanup {
        fake_obj: bool,
    }

    impl Cleanup {
        fn new() -> Self {
            Self { fake_obj: false }
        }

        fn with_fake_obj_allocator(py: Python<'_>) -> Self {
            let mut fake = PyMemAllocatorEx {
                ctx: ptr::null_mut(),
                malloc: Some(fake_malloc),
                calloc: Some(fake_calloc),
                realloc: Some(fake_realloc),
                free: Some(fake_free),
            };
            unsafe {
                REAL_OBJ.save(py, current_allocator(py, OBJ));
                PyMem_SetAllocator(OBJ, &mut fake);
            }
            Self { fake_obj: true }
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            Python::attach(|py| {
                memalloc_stop(py);
                if self.fake_obj {
                    FAILING.store(0, Ordering::Relaxed);
                    let mut real = real_obj();
                    unsafe { PyMem_SetAllocator(OBJ, &mut real) };
                }
            });
        }
    }

    #[test]
    fn start_checks_its_arguments_and_installs_the_hooks_once() {
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let _cleanup = Cleanup::new();
            let original = allocators();
            let frames = "the number of frames must be in range [1; 600]";
            assert_error::<PyValueError>(py, memalloc_start(py, 0, 0, true), frames);
            assert_error::<PyValueError>(py, memalloc_start(py, 601, 0, true), frames);
            assert_error::<PyValueError>(
                py,
                memalloc_start(py, 600, u64::from(u32::MAX) + 1, true),
                "the heap sample size must be in range [0; 4294967295]",
            );
            assert_eq!(allocators(), original);

            assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 0));
            call(&module, "track_site", &[100]);
            let track_site = vec![site("track_site", 16)];
            assert_eq!(site_samples(), [(track_site.clone(), vec![1, 100, 0, 0])]);
            memalloc_heap_py(py);
            assert_eq!(site_samples(), []);
            heap::memalloc_heap_no_cpython(py);
            assert_eq!(site_samples(), [(track_site, vec![0, 0, 1, 100])]);
            assert_error::<PyRuntimeError>(
                py,
                memalloc_start(py, 128, 0, true),
                "failed to initialize heap tracker",
            );
            assert_eq!(allocators(), original);
            heap::memalloc_heap_tracker_deinit_no_cpython(py);

            memalloc_start(py, 600, u64::from(u32::MAX), false).unwrap();
            let obj_hooks = hooks(&GLOBAL_MEMALLOC_CTX);
            assert_eq!(allocators(), (obj_hooks, original.1));
            assert_error::<PyRuntimeError>(
                py,
                memalloc_start(py, 128, 0, true),
                "the memalloc module is already started",
            );
            assert_eq!(allocators(), (obj_hooks, original.1));
            assert!(!heap::memalloc_heap_tracker_init_no_cpython(py, 0));

            memalloc_stop(py);
            assert_eq!(allocators(), original);
            assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 0));
            heap::memalloc_heap_tracker_deinit_no_cpython(py);
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            #[cfg(Py_3_12)]
            let mem_hooks = hooks(&GLOBAL_MEMALLOC_CTX_MEM);
            #[cfg(not(Py_3_12))]
            let mem_hooks = original.1;
            for _ in 0..2 {
                memalloc_start(py, 1, 0, true).unwrap();
                assert_eq!(allocators(), (obj_hooks, mem_hooks));
                memalloc_stop(py);
                assert_eq!(allocators(), original);
            }
        });
    }

    #[test]
    fn hooks_report_allocations_reallocations_and_frees() {
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let call = |entry: &str, args: &[usize]| call(&module, entry, args);
            let _cleanup = Cleanup::with_fake_obj_allocator(py);

            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();

            let malloc_site = vec![site("obj_malloc_site", 2)];
            call("obj_malloc_site", &[1000]);
            assert_eq!(
                site_samples(),
                [(malloc_site.clone(), vec![1, 1000, 1, 1000])]
            );
            assert_eq!(site_samples(), [(malloc_site, vec![0, 0, 1, 1000])]);

            let realloc_site = vec![site("obj_realloc_site", 6)];
            call("obj_realloc_site", &[2000]);
            assert_eq!(
                site_samples(),
                [(realloc_site.clone(), vec![1, 2000, 1, 2000])]
            );
            FAILING.store(OBJ_PTR.load(Ordering::Relaxed), Ordering::Relaxed);
            call("obj_realloc_site", &[3000]);
            assert_ne!(OBJ_PTR.load(Ordering::Relaxed), 0);
            assert_eq!(
                site_samples(),
                [(realloc_site.clone(), vec![0, 0, 1, 2000])]
            );
            call("obj_realloc_site", &[0]);
            assert_eq!(OBJ_PTR.load(Ordering::Relaxed), 0);
            assert_eq!(site_samples(), []);
            call("obj_realloc_site", &[500]);
            assert_eq!(site_samples(), [(realloc_site, vec![1, 500, 1, 500])]);
            call("obj_free_site", &[]);
            assert_eq!(site_samples(), []);

            call("obj_calloc_site", &[10, 100]);
            let calloc_site = vec![site("obj_calloc_site", 4)];
            assert_eq!(site_samples(), [(calloc_site, vec![1, 1000, 1, 1000])]);
            call("obj_free_site", &[]);
            assert_eq!(site_samples(), []);

            call("mem_malloc_site", &[5000]);
            let mem_site = vec![site("mem_malloc_site", 10)];
            let expected = if cfg!(Py_3_12) {
                vec![(mem_site, vec![1, 5000, 1, 5000])]
            } else {
                vec![]
            };
            assert_eq!(site_samples(), expected);
            call("mem_free_site", &[]);
            assert_eq!(site_samples(), []);

            memalloc_stop(py);
            call("obj_malloc_site", &[1000]);
            call("mem_malloc_site", &[1000]);
            assert_eq!(site_samples(), []);
            call("obj_free_site", &[]);
            call("mem_free_site", &[]);

            memalloc_start(py, 1, 0, false).unwrap();
            take_samples();
            call("nested_site", &[1000]);
            let nested = vec![dropped("truncated")];
            let nested_samples = || -> Vec<Sample> {
                take_samples()
                    .into_iter()
                    .filter(|(stack, _)| *stack == nested)
                    .collect()
            };
            assert_eq!(nested_samples(), [(nested.clone(), vec![1, 1000, 0, 0])]);
            call("mem_malloc_site", &[1000]);
            assert_eq!(nested_samples(), []);
            call("obj_free_site", &[]);
            call("mem_free_site", &[]);
            assert_eq!(site_samples(), []);
        });
    }

    fn alloc_and_free(module: &Bound<'_, PyModule>) -> Vec<Sample> {
        call(module, "obj_malloc_site", &[1000]);
        call(module, "obj_free_site", &[]);
        call(module, "mem_malloc_site", &[2000]);
        call(module, "mem_free_site", &[]);
        site_samples()
    }

    fn tracked() -> Vec<Sample> {
        let mut samples = vec![(vec![site("obj_malloc_site", 2)], vec![1, 1000, 0, 0])];
        if cfg!(Py_3_12) {
            samples.push((vec![site("mem_malloc_site", 10)], vec![1, 2000, 0, 0]));
        }
        samples.sort();
        samples
    }

    fn saved_over(below: (Allocator, Allocator)) -> (Option<Allocator>, Option<Allocator>) {
        (Some(below.0), cfg!(Py_3_12).then_some(below.1))
    }

    fn tracemalloc_traces(py: Python<'_>) -> bool {
        let traced = || -> usize {
            let memory = py.import("tracemalloc").unwrap();
            let memory = memory.call_method0("get_traced_memory").unwrap();
            memory.get_item(0).unwrap().extract().unwrap()
        };
        let before = traced();
        let blocks: Vec<_> = (0..1000).map(|_| PyBytes::new(py, &[0; 64])).collect();
        let traces = traced() >= before + 64 * blocks.len();
        drop(blocks);
        traces
    }

    #[test]
    fn tracemalloc_started_after_the_profiler_keeps_both_layers() {
        if !in_child_process(
            "memory::alloc::tests::tracemalloc_started_after_the_profiler_keeps_both_layers",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let tracemalloc = |method: &str| {
                let module = py.import("tracemalloc").unwrap();
                module.call_method0(method).unwrap();
            };
            let _cleanup = Cleanup::new();
            let original = allocators();
            let hooked = hooked(original);

            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), tracked());

            tracemalloc("start");
            let traced = allocators();
            assert_ne!(traced.0, hooked.0);
            assert_ne!(traced.1, hooked.1);
            assert_eq!(alloc_and_free(&module), tracked());
            assert!(tracemalloc_traces(py));

            memalloc_stop(py);
            assert_eq!(allocators(), traced);
            assert_eq!(alloc_and_free(&module), []);
            assert!(tracemalloc_traces(py));
            memalloc_stop(py);
            assert_eq!(allocators(), traced);

            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), traced);
            assert_eq!(saved_allocators(), saved_over(original));
            assert_eq!(alloc_and_free(&module), tracked());

            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            memalloc_start(py, 128, 0, true).unwrap();
            tracemalloc("start");
            memalloc_stop(py);
            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), []);
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked);
            assert_eq!(saved_allocators(), saved_over(original));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            memalloc_start(py, 128, 0, true).unwrap();
            tracemalloc("start");
            memalloc_stop(py);
            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            memalloc_stop(py);
            assert_eq!(allocators(), original);
        });
    }

    #[test]
    fn tracemalloc_stopped_below_the_profiler_takes_the_hooks_out() {
        if !in_child_process(
            "memory::alloc::tests::tracemalloc_stopped_below_the_profiler_takes_the_hooks_out",
            &[("PYTHONTRACEMALLOC", "1")],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let tracemalloc = py.import("tracemalloc").unwrap();
            let is_tracing = tracemalloc.call_method0("is_tracing").unwrap();
            assert!(is_tracing.extract::<bool>().unwrap());
            let _cleanup = Cleanup::new();
            let traced = allocators();

            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            assert_eq!(allocators(), hooked(traced));
            assert_eq!(saved_allocators(), saved_over(traced));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), traced);
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked(traced));
            assert_eq!(saved_allocators(), saved_over(traced));

            tracemalloc.call_method0("stop").unwrap();
            let untraced = allocators();
            assert_ne!(untraced.0, traced.0);
            assert_ne!(untraced.0, hooked(traced).0);
            assert_eq!(alloc_and_free(&module), []);
            memalloc_stop(py);
            assert_eq!(allocators(), untraced);
            py.run(
                c"blocks = [bytes(n) for n in range(2000)]\ndel blocks",
                None,
                None,
            )
            .unwrap();
            assert_eq!(alloc_and_free(&module), []);

            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked(untraced));
            assert_eq!(saved_allocators(), saved_over(untraced));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), untraced);
        });
    }

    #[cfg(Py_3_12)]
    const LEGACY_FILE: &CStr = c"legacy_interpreter.py";
    #[cfg(Py_3_12)]
    const LEGACY_DEF: &CStr = c"def legacy_leaf():
    bytes(1000)
";
    #[cfg(Py_3_12)]
    const LEGACY_CALLS: &CStr = c"\n\n\n
legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf()
";
    #[cfg(Py_3_12)]
    const OWN_GIL_FILE: &CStr = c"own_gil_interpreter.py";
    #[cfg(Py_3_12)]
    const OWN_GIL_SOURCE: &CStr = c"def own_gil_leaf():
    bytes(1000)
    [None] * 100
for _ in range(20000):
    own_gil_leaf()
";

    #[cfg(Py_3_12)]
    unsafe fn new_interpreter(config: &ffi::PyInterpreterConfig) -> *mut ffi::PyThreadState {
        let mut tstate = ptr::null_mut();
        let status = unsafe { ffi::Py_NewInterpreterFromConfig(&mut tstate, config) };
        assert_eq!(unsafe { ffi::PyStatus_Exception(status) }, 0);
        tstate
    }

    #[cfg(Py_3_12)]
    unsafe fn run_code(source: &CStr, file: &CStr, globals: *mut ffi::PyObject) {
        unsafe {
            let code = ffi::Py_CompileString(source.as_ptr(), file.as_ptr(), ffi::Py_file_input);
            let result = if code.is_null() {
                code
            } else {
                ffi::PyEval_EvalCode(code, globals, globals)
            };
            if result.is_null() {
                ffi::PyErr_Print();
                panic!("{file:?} failed");
            }
            ffi::Py_DecRef(result);
            ffi::Py_DecRef(code);
        }
    }

    #[cfg(Py_3_12)]
    #[test]
    fn hooks_track_only_the_threads_of_the_profiled_gil() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        if !in_child_process(
            "memory::alloc::tests::hooks_track_only_the_threads_of_the_profiled_gil",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        static OWN_GIL_DONE: AtomicUsize = AtomicUsize::new(0);
        const OWN_GIL_INTERPRETERS: usize = 3;
        Python::attach(|py| {
            let module = hooks_module(py);
            let _cleanup = Cleanup::new();
            let size: i64 = py
                .eval(c"__import__('sys').getsizeof(bytes(1000))", None, None)
                .unwrap()
                .extract()
                .unwrap();
            let file = |file: &CStr| file.to_str().unwrap().to_owned();
            let in_file = |file: &str, samples: &[Sample]| -> Vec<Sample> {
                samples
                    .iter()
                    .filter(|(stack, _)| stack.iter().any(|(_, f, _)| f == file))
                    .cloned()
                    .collect()
            };

            let (defined_tx, defined) = mpsc::channel();
            let (go, go_rx) = mpsc::channel();
            let legacy = std::thread::spawn(move || unsafe {
                let tstate = new_interpreter(&ffi::_PyInterpreterConfig_LEGACY_INIT);
                let globals = ffi::PyDict_New();
                run_code(LEGACY_DEF, LEGACY_FILE, globals);
                let detached = ffi::PyEval_SaveThread();
                defined_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                ffi::PyEval_RestoreThread(detached);
                run_code(LEGACY_CALLS, LEGACY_FILE, globals);
                ffi::Py_DecRef(globals);
                ffi::Py_EndInterpreter(tstate);
            });
            py.detach(move || defined.recv().unwrap());
            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            go.send(()).unwrap();
            py.detach(|| legacy.join().unwrap());
            let samples = take_samples();
            let legacy_file = file(LEGACY_FILE);
            let legacy_stack = vec![
                ("<module>".to_owned(), legacy_file.clone(), 5),
                ("legacy_leaf".to_owned(), legacy_file.clone(), 2),
            ];
            assert_eq!(
                in_file(&legacy_file, &samples),
                [(legacy_stack, vec![10, 10 * size, 0, 0])],
                "{samples:#?}"
            );

            let (created_tx, created) = mpsc::channel();
            let own_gil: Vec<_> = (0..OWN_GIL_INTERPRETERS)
                .map(|_| {
                    let created_tx = created_tx.clone();
                    std::thread::spawn(move || unsafe {
                        let tstate = new_interpreter(&ffi::_PyInterpreterConfig_INIT);
                        created_tx.send(()).unwrap();
                        let globals = ffi::PyDict_New();
                        run_code(OWN_GIL_SOURCE, OWN_GIL_FILE, globals);
                        ffi::Py_DecRef(globals);
                        ffi::Py_EndInterpreter(tstate);
                        OWN_GIL_DONE.fetch_add(1, Ordering::SeqCst);
                    })
                })
                .collect();
            py.detach(move || {
                for _ in 0..OWN_GIL_INTERPRETERS {
                    created.recv().unwrap();
                }
            });
            let mut calls = 0;
            while OWN_GIL_DONE.load(Ordering::SeqCst) < OWN_GIL_INTERPRETERS {
                call(&module, "obj_malloc_site", &[1000]);
                call(&module, "obj_free_site", &[]);
                calls += 1;
            }
            py.detach(|| own_gil.into_iter().for_each(|t| t.join().unwrap()));
            let samples = take_samples();
            assert_eq!(in_file(&file(OWN_GIL_FILE), &samples), [], "{samples:#?}");
            assert_eq!(
                in_file(FILENAME, &samples),
                [(
                    vec![site("obj_malloc_site", 2)],
                    vec![calls, 1000 * calls, 0, 0]
                )],
                "{samples:#?}"
            );
        });
    }

    #[cfg(Py_3_12)]
    #[test]
    fn hooks_pass_through_threads_without_a_thread_state() {
        if !in_child_process(
            "memory::alloc::tests::hooks_pass_through_threads_without_a_thread_state",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let _cleanup = Cleanup::with_fake_obj_allocator(py);
            memalloc_start(py, 128, 0, true).unwrap();
            let tracked = unsafe { ffi::PyObject_Malloc(1000) };
            assert!(heap::memalloc_heap_is_tracked(py, tracked));
            unsafe { ffi::PyObject_Free(tracked) };
            assert!(!heap::memalloc_heap_is_tracked(py, tracked));

            let detached = |f: fn(usize) -> usize, block: usize| {
                std::thread::spawn(move || {
                    LIBC.set(true);
                    f(block)
                })
                .join()
                .unwrap()
            };
            let block = detached(|_| unsafe { ffi::PyObject_Malloc(1000) } as usize, 0);
            assert_ne!(block, 0);
            assert!(!heap::memalloc_heap_is_tracked(py, block as *mut c_void));
            detached(
                |block| {
                    unsafe { ffi::PyObject_Free(block as *mut c_void) };
                    0
                },
                block,
            );
            take_samples();
        });
    }
}
