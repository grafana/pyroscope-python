import os
import sys
import sysconfig

from setuptools import setup
from setuptools_rust import Binding, RustExtension

if sys.version_info < (3, 11):
    raise SystemExit("pyroscope-io requires Python 3.11 or newer")

# The memory profiler and the Signal profiler read version-specific CPython
# internal structs, so the extension must be built for the exact Python the
# wheel targets. Pass the building interpreter down as Python3_EXECUTABLE:
# rust/crates/python-offsets/build.rs checks its checked-in struct layouts
# against that interpreter's headers.
env = os.environ.copy()
env.update({"Python3_EXECUTABLE": sys.executable})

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
