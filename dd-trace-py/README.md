# Vendored memory profiler sources

The C++ memory profiler (`_memalloc*`) that pyroscope-python links into
`pyroscope._native`. `rust/build.rs` builds it through `CMakeLists.txt`.

Origin: [grafana/dd-trace-py](https://github.com/grafana/dd-trace-py) commit
`c9b64d148`, a fork of [DataDog/dd-trace-py](https://github.com/DataDog/dd-trace-py).
This directory was a git submodule; it now holds only the files the build
compiles or includes, at their upstream paths. Pyroscope changes are marked
`// Pyroscope patch:`; the headers in `pyroscope/` are Pyroscope's own
(`ReentrantGuard.h` and `Traceback.h` bridge the remaining C++ to the Rust
reentrancy guard and traceback collection).

This code is being ported to Rust in `rust/src/memory/`. Ported files are
removed from here, and the directory goes away when the port is complete.

Licensed under Apache-2.0 or BSD-3-Clause, at your option; see `LICENSE`,
`LICENSE.Apache`, `LICENSE.BSD3` and `NOTICE`.
