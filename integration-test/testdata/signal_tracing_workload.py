"""Two threads burn CPU in their own spans while the main thread burns outside any span."""

import os
import threading
import time

import pyroscope

SECONDS = 3


def burn():
    end = time.thread_time() + SECONDS
    value = 0
    while time.thread_time() < end:
        value = (value * 1664525 + 1013904223) & 0xFFFFFFFF


def work_a():
    burn()


def work_b():
    burn()


def work_untraced():
    burn()


def traced(span_id, name, trace_id, work):
    pyroscope.set_tracing_context(span_id, pyroscope.register_span_name(name), trace_id)
    try:
        work()
    finally:
        pyroscope.clear_tracing_context()


def main():
    assert pyroscope.configure(
        application_name=os.environ["PYROSCOPE_APPLICATION_NAME"],
        server_address=os.environ["PYROSCOPE_SERVER_ADDRESS"],
        cpu_implementation=pyroscope.ProfilerImplementation.Signal,
        sample_rate=100,
        upload_interval=1,
        enable_logging=True,
    )
    threads = [
        threading.Thread(
            target=traced,
            args=(0x00000000000000A1, "GET /a", 0xA1A2A3A4A5A6A7A8A9AAABACADAEAFB0, work_a),
        ),
        threading.Thread(
            target=traced,
            args=(0x80000000000000B1, "GET /b", 0xB1, work_b),
        ),
    ]
    for thread in threads:
        thread.start()
    work_untraced()
    for thread in threads:
        thread.join()
    # Let the resolver drain and upload the last samples.
    time.sleep(2)
    assert pyroscope.shutdown()


main()
