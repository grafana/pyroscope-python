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
    max_nframe: GilCell<u16>,
    saved_alloc: SavedAllocator,
}

static GLOBAL_MEMALLOC_CTX: MemallocContext =
    MemallocContext::new(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ);

#[cfg(Py_3_12)]
static GLOBAL_MEMALLOC_CTX_MEM: MemallocContext =
    MemallocContext::new(PyMemAllocatorDomain::PYMEM_DOMAIN_MEM);

static MEMALLOC_ENABLED: GilCell<bool> = GilCell::new(false);

#[cfg(Py_3_12)]
static MEMALLOC_MEM_INSTALLED: GilCell<bool> = GilCell::new(false);

impl MemallocContext {
    const fn new(domain: PyMemAllocatorDomain) -> Self {
        Self {
            domain,
            max_nframe: GilCell::new(0),
            saved_alloc: SavedAllocator::new(),
        }
    }

    fn as_ctx(&'static self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    #[inline(always)]
    unsafe fn from_ctx(ctx: *mut c_void) -> &'static Self {
        unsafe { &*ctx.cast::<Self>().cast_const() }
    }

    #[inline(always)]
    unsafe fn track(&self, ptr: *mut c_void, size: usize) {
        let max_nframe = unsafe { self.max_nframe.with(|max_nframe| *max_nframe) };
        unsafe { heap::memalloc_heap_track(max_nframe, ptr, size, self.domain) };
    }

    fn hooks(&'static self) -> PyMemAllocatorEx {
        PyMemAllocatorEx {
            ctx: self.as_ctx(),
            malloc: Some(memalloc_malloc),
            calloc: Some(memalloc_calloc),
            realloc: Some(memalloc_realloc),
            free: Some(memalloc_free),
        }
    }

    fn install(&'static self, py: Python<'_>) {
        let current = current_allocator(py, self.domain);
        unsafe { self.saved_alloc.save(py, current) };
        let mut alloc = self.hooks();
        unsafe { PyMem_SetAllocator(self.domain, &mut alloc) };
    }

    fn uninstall(&self) {
        if let Some(mut restore) = self.saved_alloc.load() {
            unsafe { PyMem_SetAllocator(self.domain, &mut restore) };
        }
    }
}

fn current_allocator(_py: Python<'_>, domain: PyMemAllocatorDomain) -> PyMemAllocatorEx {
    let mut alloc = NO_ALLOCATOR;
    unsafe { PyMem_GetAllocator(domain, &mut alloc) };
    alloc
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

extern "C" fn memalloc_malloc(ctx: *mut c_void, size: usize) -> *mut c_void {
    memalloc_alloc(unsafe { MemallocContext::from_ctx(ctx) }, false, 1, size)
}

extern "C" fn memalloc_calloc(ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    memalloc_alloc(
        unsafe { MemallocContext::from_ctx(ctx) },
        true,
        nelem,
        elsize,
    )
}

extern "C" fn memalloc_realloc(ctx: *mut c_void, ptr: *mut c_void, new_size: usize) -> *mut c_void {
    memalloc_realloc_in(unsafe { MemallocContext::from_ctx(ctx) }, ptr, new_size)
}

extern "C" fn memalloc_free(ctx: *mut c_void, ptr: *mut c_void) {
    memalloc_free_in(unsafe { MemallocContext::from_ctx(ctx) }, ptr)
}

#[inline(always)]
fn memalloc_free_in(memalloc_ctx: &'static MemallocContext, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }

    unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };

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

    if !ptr.is_null() {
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

    GLOBAL_MEMALLOC_CTX.install(py);

    #[cfg(Py_3_12)]
    if enable_mem_domain {
        GLOBAL_MEMALLOC_CTX_MEM.max_nframe.set(py, max_nframe);
        GLOBAL_MEMALLOC_CTX_MEM.install(py);
        MEMALLOC_MEM_INSTALLED.set(py, true);
    }
    #[cfg(not(Py_3_12))]
    let _ = enable_mem_domain;

    MEMALLOC_ENABLED.set(py, true);

    Ok(())
}

pub(crate) fn memalloc_stop(py: Python<'_>) {
    if !MEMALLOC_ENABLED.get(py) {
        return;
    }

    GLOBAL_MEMALLOC_CTX.uninstall();

    #[cfg(Py_3_12)]
    if MEMALLOC_MEM_INSTALLED.get(py) {
        GLOBAL_MEMALLOC_CTX_MEM.uninstall();
        MEMALLOC_MEM_INSTALLED.set(py, false);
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
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pyo3::ffi;
    use pyo3::types::{PyModule, PyTuple};

    use super::super::cpython_tests::{Frame, Sample, dropped, lock, take_samples};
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

    fn real_obj() -> PyMemAllocatorEx {
        REAL_OBJ.load().unwrap()
    }

    extern "C" fn fake_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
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
}
