# AGENTS.md

## Profiler integration assertions

- Never assert a profiler stack trace with a substring or `contains` check. Inspect the actual profiler output and assert complete root-to-leaf frame sequences and their sample values or proportions.
- Check the profile's shape: expected dominant stacks must account for the expected share of total weight, with documented tolerance for sampling noise. A matching function name or a single matching sample is not sufficient.
- Account explicitly for supported Python versions and implementation-specific frames. Keep the full observed profile in assertion diagnostics.

## OpenSSL

- Use the OpenSSL LTS branch with the longest remaining support. Now this is 3.5 (supported until 2030-04-08). Do not move to a non-LTS branch (3.6, 4.0, ...), also not for a CVE fix: the LTS branch gets the same security fixes.
- Use the same OpenSSL version in all Pyroscope SDK repos: pyroscope-python, pyroscope-ruby, pyroscope-dotnet.
- `renovate.json` allows only patch updates for `openssl/openssl`. Move to a new branch only when a newer LTS has a longer support period.

## Thread state in the signal handler

- CPython 3.15 keeps the thread state in a thread-local variable. Do not call `PyGILState_GetThisThreadState` or any other TLS accessor of another module from the signal handler on glibc: the access can allocate and lock in the dynamic loader.
- The handler reads the variable with direct loads: at a fixed offset from the thread pointer, or through the thread's DTV when libpython is in dynamic TLS. Keep both; the DTV has no entry for threads that predate a `dlopen` into the static TLS surplus.
- Both depend on glibc's private TCB and DTV layouts. Keep the init-time verification against the loader on two threads, and fail Signal startup when it does not hold.
- Through the DTV, two cases are known and unsupported. A thread state attached on a thread other than its creator is not sampled. A stale or just-freed DTV entry yields an arbitrary word: glibc does not update other threads' DTVs when a module is unloaded and its id reused, and a signal can land inside a DTV resize.
- Keep the `thread_id` check on values read through the DTV. It is the only defence against the arbitrary word and the reason for the first case.
- Do not reject threads by comparing their DTV generation with the generation of the thread that ran the search. That is only an upper bound of libpython's, and it drops genuine threads, for good on glibc 2.35.
- Keep these cases documented in the `thread_state::glibc` module docs of `python-unwind`.

## Fault recovery signal handlers

- The purpose of kindasafe reads is to read memory directly without syscalls on the successful memory-load path. Preserve this design goal: do not replace them with syscall-based memory reads or add per-read syscalls.
- The Python stack unwinder assumes kindasafe's `SIGSEGV`/`SIGBUS` handlers remain installed after successful initialization. SDK users must ensure their application and dependencies do not change these handlers during installation or afterward, including across profiler stops/restarts.
- Install other handlers before profiler initialization. Previously installed callbacks must support direct chaining and remain loaded.
- Do not add runtime handler ownership checks or automatically reclaim/reinstall handlers. Initialization is cached once; handler replacement violates the SDK contract and may crash the process.
- Successful recovery initialization before unwinding and unblocked `SIGSEGV`/`SIGBUS` throughout the walk are caller preconditions, including when sampling interrupts another signal handler. Do not add runtime initialization or signal-mask checks to the unwinder. Blocked recovery signals do not skip samples; a failed read can crash the process.
- Keep this contract documented in `README.md` and the `python-unwind` crate docs when changing recovery behavior.
- Deferred name and line resolution also uses kindasafe. Recovery signals must remain unblocked on the resolver thread, and source ranges must not overlap unrelated live Rust exclusive borrows, including after allocation reuse. Treat copied bytes as untrusted; fault recovery does not guarantee object identity or a coherent snapshot.

## Memory profiler

- `rust/crates/memalloc` is a Rust port of dd-trace-py's memalloc (`_memalloc*.cpp`). Keep it close to upstream: same module split, sampling math, weights, caps and hook behavior. Port upstream fixes rather than redesigning. The exception is stack collection, which uses the signal sampler's walker and resolver.
- The allocator hooks run with the GIL held inside `PyObject_*`/`PyMem_*`. Nothing they call may allocate through CPython's allocators, touch refcounts, or run Python code. The `Sink` must not either.
- The hooks are process-wide, and from CPython 3.12 subinterpreters with their own GIL run them concurrently. Only threads of the main interpreter may touch the heap tracker; keep the interpreter check in the hooks.
- A sampled allocation walks its own thread's frame chain with `python_unwind::unwind_thread_state`, given the hook's thread state, and resolves it with `python-resolve`, both through kindasafe. Memory profiler start initializes recovery, and the fault recovery contract above applies to every thread that allocates while profiling.
- Do not count memory profiler stacks in `python_unwind::METRICS` (use `unwind_thread_state` and a resolve count of 0): those counts become the CPU profile's dropped samples. A stack the walker or resolver rejects keeps its weight under one marker frame.
- Sampling draws are a bit-exact port of libstdc++'s `minstd_rand` and `exponential_distribution`. Keep `rng.rs`'s reference test passing.
