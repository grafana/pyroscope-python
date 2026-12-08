use std::env;

fn main() {
    // dd's test-build switch (DD_PROFILING_MEMALLOC_ASSERT_ON_REENTRY): abort on
    // a reentrant allocator hook call instead of skipping it, in the reentrancy
    // guard (src/memory/reentrant.rs) and the free hook (src/memory/alloc.rs).
    // Debugging aid only; never set it for wheels.
    println!("cargo:rustc-check-cfg=cfg(memalloc_assert_on_reentry)");
    println!("cargo:rerun-if-env-changed=PYROSCOPE_MEMALLOC_ASSERT_ON_REENTRY");
    if env::var_os("PYROSCOPE_MEMALLOC_ASSERT_ON_REENTRY").is_some_and(|v| v == "1") {
        println!("cargo:rustc-cfg=memalloc_assert_on_reentry");
    }

    pyo3_build_config::use_pyo3_cfgs();

    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "macos" {
        println!("cargo:rustc-link-arg=-undefined");
        println!("cargo:rustc-link-arg=dynamic_lookup");
    }
}
