# Memory profiler

The memory profiler (`mem_enabled`) is a Rust port of Datadog's dd-trace-py
memory profiler, `ddtrace/profiling/collector/_memalloc*`, as of
[grafana/dd-trace-py](https://github.com/grafana/dd-trace-py) commit
`c9b64d148`, a fork of [DataDog/dd-trace-py](https://github.com/DataDog/dd-trace-py).
Until the port, that C++ code was a git submodule (later a vendored directory)
named `dd-trace-py`.

The port keeps dd's algorithms, constants, names and comments. Each function
cites the dd function it comes from; Pyroscope changes are marked
`Pyroscope patch:`.

| Module | dd source |
| --- | --- |
| `alloc.rs` | `_memalloc.cpp`, `_pymacro.h`: allocator hooks, start/stop |
| `heap.rs` | `_memalloc_heap.{h,cpp}`: sampling and the live heap samples |
| `random.rs` | the `<random>` engine and distributions `_memalloc_heap.cpp` uses, as libstdc++ implements them |
| `traceback.rs` | `_memalloc_tb.{h,cpp}`, and Pyroscope's `pyroscope/Pyroscope.h` sample adapter |
| `frame.rs` | `_memalloc_frame.h`, `ddtrace/internal/datadog/profiling/profiling_helpers/{frame_accessors,version_compat}.h` |
| `linetable.rs` | `profiling_helpers/linetable_parser.h` |
| `reentrant.rs` | `_memalloc_reentrant.{h,cpp}` |
| `gc_guard.rs` | `_memalloc_gc_guard.hpp` |
| `gil_cell.rs` | `_memalloc_debug.h` |

`mod.rs` (the profile builder and the profiler's configuration) is Pyroscope's.

## License

dd-trace-py is licensed under Apache-2.0 or BSD-3-Clause, at your option; see
`LICENSE`, `LICENSE.Apache`, `LICENSE.BSD3` and `NOTICE` in this directory
(dd's files, unchanged). The sdist and the wheels ship them.
