import ctypes
import os
import signal
import subprocess
import sys

import pyroscope

libc = ctypes.CDLL(None)


def handler(signo):
    buf = ctypes.create_string_buffer(256)
    if libc.sigaction(signo, None, buf) != 0:
        raise OSError(ctypes.get_errno(), "sigaction")
    return ctypes.c_void_p.from_buffer(buf).value or 0


def handlers():
    return handler(signal.SIGSEGV), handler(signal.SIGBUS)


def expect(cond, message):
    if not cond:
        raise AssertionError(message)


def import_installs_nothing():
    expect(handlers() == (0, 0), f"import installed handlers: {handlers()}")


def pyspy_and_memory_install_nothing():
    expect(
        pyroscope.configure(
            application_name=os.environ["PYROSCOPE_APPLICATION_NAME"],
            server_address=os.environ["PYROSCOPE_SERVER_ADDRESS"],
            cpu_implementation=pyroscope.ProfilerImplementation.PySpy,
            mem_enabled=True,
        ),
        "configure() returned False",
    )
    expect(handlers() == (0, 0), f"py-spy + memory installed handlers: {handlers()}")
    expect(pyroscope.shutdown(), "shutdown() returned False")


SCENARIOS = {
    "import_installs_nothing",
    "pyspy_and_memory_install_nothing",
}


def main(scenario):
    expect(scenario in SCENARIOS, f"unknown scenario {scenario!r}")
    env = dict(os.environ)
    env.pop("PYTHONFAULTHANDLER", None)
    # The scenarios check SIGSEGV/SIGBUS ownership, which ASAN's own
    # fatal-signal handlers would change.
    env["ASAN_OPTIONS"] = ":".join(
        filter(None, (env.get("ASAN_OPTIONS"), "handle_segv=0", "handle_sigbus=0"))
    )
    result = subprocess.run(
        [sys.executable, __file__, "child", scenario],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=120,
        text=True,
    )
    sys.stderr.write(result.stderr)

    expect(
        result.returncode == 0,
        f"{scenario}: child exited with {result.returncode}, expected 0",
    )
    expect(
        "panicked" not in result.stderr,
        f"{scenario}: child stderr contains a native panic",
    )
    print(f"good {scenario}")


if __name__ == "__main__":
    if len(sys.argv) > 2 and sys.argv[1] == "child":
        globals()[sys.argv[2]]()
    else:
        main(os.environ["SCENARIO"])
