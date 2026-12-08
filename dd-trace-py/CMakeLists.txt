cmake_minimum_required(VERSION 3.19)
include(CheckIPOSupported)
include(CheckSymbolExists)

project(_memalloc)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# Add compile options
add_compile_options(-fPIC -fvisibility=hidden -pthread -Wall -Wextra)

# Find Python (be flexible about what's available in build environments)
find_package(Python3 COMPONENTS Interpreter Development)

# Make sure we have necessary Python variables
if (NOT Python3_INCLUDE_DIRS)
    message(FATAL_ERROR "Python3_INCLUDE_DIRS not found")
endif ()

set(CMAKE_REQUIRED_INCLUDES ${Python3_INCLUDE_DIRS})
unset(PYROSCOPE_GIL_DISABLED CACHE)
check_symbol_exists(Py_GIL_DISABLED "Python.h" PYROSCOPE_GIL_DISABLED)
unset(CMAKE_REQUIRED_INCLUDES)
if (PYROSCOPE_GIL_DISABLED)
    message(FATAL_ERROR "free-threaded CPython is unsupported: ${Python3_EXECUTABLE} defines Py_GIL_DISABLED. Build against a GIL-enabled interpreter.")
endif ()

message(STATUS "Python3_EXECUTABLE ${Python3_EXECUTABLE}")
message(STATUS "Python3_VERSION ${Python3_VERSION}")
message(STATUS "Python3_INCLUDE_DIRS ${Python3_INCLUDE_DIRS}")

# Python3::Python target might not exist in all build environments so we'll link using include dirs and let the linker
# find Python dynamically
if (NOT TARGET Python3::Python)
    message(STATUS "Python3::Python target not found, using include dirs only")
endif ()

set(COLLECTOR_DIR ${CMAKE_CURRENT_SOURCE_DIR}/ddtrace/profiling/collector)

set(MEMALLOC_SOURCES
        ${COLLECTOR_DIR}/_memalloc.cpp
)

set(FULL_EXTENSION_NAME "datadog_mem_profiler")

add_library(pyroscope_common INTERFACE)
target_include_directories(pyroscope_common INTERFACE
        ${CMAKE_CURRENT_SOURCE_DIR}/pyroscope
        ${COLLECTOR_DIR}
        ${CMAKE_CURRENT_SOURCE_DIR}/../rust/include
)
target_include_directories(pyroscope_common SYSTEM INTERFACE ${Python3_INCLUDE_DIRS})

add_library(pyroscope_memalloc OBJECT ${MEMALLOC_SOURCES})
target_link_libraries(pyroscope_memalloc PRIVATE pyroscope_common)

target_compile_options(pyroscope_memalloc PRIVATE -Werror)

# Enable allocator-hook reentry assertions in test builds. Pyroscope patch: rust/build.rs
# turns this on when PYROSCOPE_MEMALLOC_ASSERT_ON_REENTRY=1 is set in the build environment
# (upstream: setup.py and DD_PROFILING_MEMALLOC_ASSERT_ON_REENTRY).
if(MEMALLOC_ASSERT_ON_REENTRY)
    message(STATUS "MEMALLOC_ASSERT_ON_REENTRY enabled: will abort on reentrant allocator hook calls")
    target_compile_definitions(pyroscope_memalloc PRIVATE MEMALLOC_ASSERT_ON_REENTRY)
endif()

add_library(${FULL_EXTENSION_NAME} STATIC
        $<TARGET_OBJECTS:pyroscope_memalloc>
)
set_target_properties(${FULL_EXTENSION_NAME} PROPERTIES LINKER_LANGUAGE CXX)


# Set properties to prevent CMake from adding any prefix or suffix
#set_target_properties(${FULL_EXTENSION_NAME} PROPERTIES PREFIX "" SUFFIX "")

# Set output directory if specified
if (DEFINED LIB_INSTALL_DIR)
    set_target_properties(${FULL_EXTENSION_NAME} PROPERTIES LIBRARY_OUTPUT_DIRECTORY ${LIB_INSTALL_DIR})
endif ()

# Link libraries Python3::Python target might not exist in all build environments (e.g., manylinux) Python modules
# should use -undefined dynamic_lookup on macOS and not link to libpython on Linux
if (TARGET Python3::Python AND NOT APPLE)
    target_link_libraries(${FULL_EXTENSION_NAME} PRIVATE Python3::Python)
endif ()

include(${CMAKE_CURRENT_SOURCE_DIR}/BundleStaticLibrary.cmake)

bundle_static_library(${FULL_EXTENSION_NAME} ${FULL_EXTENSION_NAME}_bundled)
