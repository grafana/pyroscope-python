"""Traced and untraced stacks for the Rust signal sampler tests.

The test provides the tracing functions of the native module and a `sample(n)` hook that
raises SIGPROF n times on the calling thread.
"""

import _thread


def traced(span_id, name, trace_id, samples):  # first: traced
    set_tracing_context(span_id, register_span_name(name), trace_id)
    try:
        return handle(samples)  # call: traced
    finally:
        clear_tracing_context()


def handle(samples):  # first: handle
    return sample(samples)  # call: handle


def untraced(samples):  # first: untraced
    return sample(samples)  # call: untraced


def worker(done):  # first: worker
    try:
        # The context of the main thread does not apply here.
        untraced(7)  # untraced: worker
        traced(SPAN_B, "worker span", TRACE_B, 5)  # traced: worker
    finally:
        done.release()


def main():  # first: main
    set_tracing_context(SPAN_A, register_span_name("GET /a"), TRACE_A)
    done = _thread.allocate_lock()
    done.acquire()
    _thread.start_new_thread(worker, (done,))
    done.acquire()
    clear_tracing_context()
    untraced(2)  # untraced: main
    traced(SPAN_A, "GET /a", TRACE_A, 3)  # traced: main
