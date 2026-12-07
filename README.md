# pyroscope-python

Pyroscope continuous profiling agent for Python applications.

Uses [py-spy](https://github.com/benfred/py-spy) for stack sampling and the [pyroscope](https://crates.io/crates/pyroscope) Rust crate to send profiles to a Pyroscope server.

## Installation

Requires CPython 3.11–3.15 with the GIL enabled. The experimental Signal profiler
supports CPython 3.11–3.14 everywhere and CPython 3.15 on Linux (glibc on x86-64 and aarch64, musl).

```bash
pip install pyroscope-io
```

For source builds, initialize the native dependency submodules with
`git submodule update --init --recursive`. Cargo uses the `py-spy` submodule
as a local path dependency; its version is pinned by the parent repository.

## Fault recovery handlers

The Signal profiler reads Python stacks through kindasafe, which installs
`SIGSEGV`/`SIGBUS` handlers to recover from failed memory reads. Install any
other handlers for these signals before the profiler starts, keep previously
installed handlers loaded and chainable, and do not replace kindasafe's handlers
afterwards, including across profiler restarts. Keep both signals unblocked on
threads that run Python code while profiling. Otherwise a failed read can crash
the process. The memory profiler reads the allocating thread's own stack with
plain loads and installs no handlers.

## License

Apache-2.0
