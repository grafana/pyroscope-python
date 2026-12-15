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

## Tracing context

The Signal CPU profiler labels samples with the span the sampled thread was running, so that
profiles can be linked to traces. Like async-profiler in pyroscope-java, the span is kept per
thread in pthread specifics, and the `SIGPROF` handler reads it for the interrupted thread:

```python
import pyroscope

name = pyroscope.register_span_name("GET /users")  # interned, an integer > 0
pyroscope.set_tracing_context(span_id, name, trace_id)  # W3C IDs as integers
try:
    handle_request()
finally:
    pyroscope.clear_tracing_context()
```

Samples taken while a context is set carry the labels `span_id` (16 hex digits), `span_name` and
`trace_id` (32 hex digits). A zero `span_id` clears the context. Registered span names are kept
for the life of the process, so register only a bounded set of names. The PySpy profiler does not
read the tracing context. [pyroscope-otel](https://github.com/grafana/otel-profiling-python) sets
it from OpenTelemetry spans.

## License

Apache-2.0
