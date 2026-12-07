"""Emit CPython's line for every code unit of many code objects.

Oracle for the memory profiler's line table parser (rust/src/memory/linetable.rs).
One line per code object: version|co_firstlineno|co_linetable hex|lines, where
lines has one entry per code unit (co_positions(), cross-checked against
co_lines()), empty for code units without location info.
"""

import os
import sys
import sysconfig
import types
import warnings

# Stdlib sources with a wide range of constructs, compiled from source so the
# tables match the running interpreter (and its -X no_debug_ranges setting).
MODULES = (
    "argparse.py",
    "ast.py",
    "asyncio",
    "collections",
    "dataclasses.py",
    "difflib.py",
    "email",
    "enum.py",
    "functools.py",
    "inspect.py",
    "json",
    "logging",
    "textwrap.py",
    "typing.py",
)

SYNTHETIC = """
def outer(value):
    def inner():
        return value
    try:
        for i in range(10):
            if i % 2:
                value += inner()
        return [x * x for x in range(value)]
    except Exception:
        return -1
    finally:
        value = 0

async def asynchronous(iterator):
    async for item in iterator:
        yield item
    async with iterator as context:
        await context

class Example:
    @staticmethod
    def method(
        a,
        b,
    ):
        yield from range(10)
        return (
            a
            +
            b
        )

def matcher(command):
    match command:
        case [x, y, *rest] if x > y:
            return rest
        case {"key": value}:
            return value
        case _:
            return None
"""
# Large line deltas (long and no-column forms), long columns, long bytecode ranges.
SYNTHETIC += "\n" * 300 + "def wide():\n    return (\n"
SYNTHETIC += "".join(" " * 100 + f"{i},\n" for i in range(350))
SYNTHETIC += "    )\n"
SYNTHETIC += "def many(value):\n" + "".join(f"    value += {i}\n" for i in range(350))
SYNTHETIC += "    return value\n"
SYNTHETIC += "\n" * 70000 + "def far():\n    return 1\n"


def emit(code):
    units = len(code.co_code) // 2
    lines = [line for line, *_ in code.co_positions()]
    assert len(lines) == units, (code, len(lines), units)
    for start, end, line in code.co_lines():
        for offset in range(start, end, 2):
            assert lines[offset // 2] == line, (code, offset, lines[offset // 2], line)
    print(
        f"{sys.version_info[0]}.{sys.version_info[1]}|{code.co_firstlineno}|"
        f"{code.co_linetable.hex()}|"
        + ",".join("" if line is None else str(line) for line in lines)
    )
    for constant in code.co_consts:
        if isinstance(constant, types.CodeType):
            emit(constant)


def sources():
    stdlib = sysconfig.get_paths()["stdlib"]
    for name in MODULES:
        path = os.path.join(stdlib, name)
        if os.path.isdir(path):
            for root, dirs, files in os.walk(path):
                dirs[:] = sorted(d for d in dirs if d != "__pycache__" and d != "tests")
                for file in sorted(files):
                    if file.endswith(".py"):
                        yield os.path.join(root, file)
        elif os.path.exists(path):
            yield path


warnings.simplefilter("ignore")
emit(compile(SYNTHETIC, "memalloc_linetable_é.py", "exec"))
for path in sources():
    with open(path, encoding="utf-8") as f:
        emit(compile(f.read(), path, "exec"))
