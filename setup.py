import os
import sys
import sysconfig
from pathlib import Path

from setuptools import setup
from setuptools_rust import Binding, RustExtension

if sys.version_info < (3, 11):
    raise SystemExit("pyroscope-io requires Python 3.11 or newer")

# The C++ memory profiler reads version-specific CPython internal structs, so it
# must be compiled against the exact Python the wheel targets. Pass the
# building interpreter and its install root down to build.rs, which forwards
# them to CMake as Python3_EXECUTABLE / Python3_ROOT_DIR. Python3_EXECUTABLE
# pins the exact interpreter even when several Pythons share a prefix (the
# root dir alone is just a search hint). sys.base_prefix points at the real
# installation even when building inside an isolated (PEP 517) build
# environment.
python_root = Path(sys.base_prefix).resolve()

env = os.environ.copy()
env.update(
    {
        "Python3_ROOT_DIR": f"{python_root}",
        "Python3_EXECUTABLE": sys.executable,
    }
)

if sysconfig.get_config_var("Py_GIL_DISABLED") == 1:
    raise SystemExit(
        f"pyroscope-io does not support free-threaded CPython: {sys.executable} is a "
        "Py_GIL_DISABLED build. The C++ memory profiler reads CPython internals that this "
        "build lays out differently, and py-spy cannot attach to it at all "
        "(https://github.com/grafana/pyroscope-python/issues/163)."
    )

setup(
    rust_extensions=[
        RustExtension(
            "pyroscope._native",
            path="rust/Cargo.toml",
            binding=Binding.PyO3,
            cargo_manifest_args=["--locked"],
            env=env,
        )
    ],
)
