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

The Signal profiler reads Python stacks, and later their names and lines, with
kindasafe: plain loads, with `SIGSEGV`/`SIGBUS` handlers that recover a read
that faults. Once the profiler has started, these handlers must stay installed:

- Install any other `SIGSEGV`/`SIGBUS` handlers before the profiler starts, and
  keep them loaded: kindasafe's handlers chain to them with direct calls.
- Do not replace kindasafe's handlers afterwards, also not across profiler stops
  and restarts. The profiler does not check that they are still installed.
- Keep both signals unblocked on threads that run Python code, also in signal
  handlers that a sample can interrupt, and on the profiler's own threads.

Otherwise a failed read can crash the process.

The memory profiler reads only the allocating thread's own frames, with the GIL
held, with plain loads. It does not use kindasafe or depend on its handlers.

## License

Apache-2.0
