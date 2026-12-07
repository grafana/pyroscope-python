"""Stack shapes walked by the memory profiler's traceback tests (rust/src/memory/cpython_tests.rs).

collect() is a test-only hook: it collects a traceback like the allocator hook
does, exports it, and returns the exported samples.
"""


def direct():
    return collect()  # call: direct


def nested():
    def outer():
        def inner():
            return collect()  # call: inner

        return inner()  # call: outer

    return outer()  # call: nested


class Klass:
    def method(self):
        return self.helper()  # call: method

    def helper(self):
        return Klass.static()  # call: helper

    @staticmethod
    def static():
        return collect()  # call: static


def methods():
    return Klass().method()  # call: methods


def generator_leaf():
    yield collect()  # call: generator_leaf


def generator_outer():
    yield from generator_leaf()  # call: generator_outer


def generators():
    return next(generator_outer())  # call: generators


async def coroutine_leaf():
    return collect()  # call: coroutine_leaf


async def coroutine_outer():
    return await coroutine_leaf()  # call: coroutine_outer


def coroutines():
    try:
        coroutine_outer().send(None)  # call: coroutines
    except StopIteration as done:
        return done.value


def café():
    return collect()  # call: café


class Ünicode:
    def method(self):
        return café()  # call: Ünicode.method


def non_ascii():
    return Ünicode().method()  # call: non_ascii


def lambdas():
    return (lambda: collect())()  # call: lambdas


def comprehension():
    return [collect() for _ in range(1)][0]  # call: comprehension


def exceptions():
    try:
        raise ValueError("take the exception branch")
    except ValueError:
        return collect()  # call: exceptions


def recursive(depth):
    if depth:
        return recursive(depth - 1)  # call: recursive
    return collect()  # leaf: recursive


def c_reentry(depth):
    if depth:
        return list(map(c_reentry, [depth - 1]))[0]  # call: c_reentry
    return collect()  # leaf: c_reentry


def closure():
    # A cell variable: CPython 3.11 runs MAKE_CELL before the first traceable
    # instruction (_co_firsttraceable > 0).
    value = 1

    def read():
        return value

    return read
