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

## License

Apache-2.0. The memory profiler (`rust/src/memory/`) is derived from Datadog's
dd-trace-py, licensed under Apache-2.0 or BSD-3-Clause; see its `NOTICE` and
license files there.
