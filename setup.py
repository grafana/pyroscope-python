import os
import sys
import sysconfig

from setuptools import setup
from setuptools_rust import Binding, RustExtension

if sys.version_info < (3, 11):
    raise SystemExit("pyroscope-io requires Python 3.11 or newer")

# The profilers read version-specific CPython internal structs. The build checks
# their layouts against the headers of the exact Python the wheel targets.
env = os.environ | {"Python3_EXECUTABLE": sys.executable}

if sysconfig.get_config_var("Py_GIL_DISABLED") == 1:
    raise SystemExit(
        f"pyroscope-io does not support free-threaded CPython: {sys.executable} is a "
        "Py_GIL_DISABLED build. The profilers read CPython internals that this "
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
