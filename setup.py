import os
import sys
import sysconfig

from setuptools import setup
from setuptools_rust import Binding, RustExtension

if sys.version_info < (3, 11):
    raise SystemExit("pyroscope-io requires Python 3.11 or newer")

# The memory and Signal profilers read version-specific CPython internal
# structs, so their layouts must match the exact Python the wheel targets.
# Pass the building interpreter down to the build scripts of
# rust/crates/python-offsets, which check the layouts against its headers.
env = os.environ.copy()
env["Python3_EXECUTABLE"] = sys.executable

if sysconfig.get_config_var("Py_GIL_DISABLED") == 1:
    raise SystemExit(
        f"pyroscope-io does not support free-threaded CPython: {sys.executable} is a "
        "Py_GIL_DISABLED build. The memory profiler reads CPython internals that this "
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
