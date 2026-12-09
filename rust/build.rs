use std::env;

fn main() {
    pyo3_build_config::use_pyo3_cfgs();

    // An extension module is not linked against libpython: its Python symbols
    // come from the interpreter that loads it, which the macOS linker has to be
    // told (the flags of pyo3's add_extension_module_link_args). setuptools-rust
    // passes them too, and sets PYO3_BUILD_EXTENSION_MODULE, which keeps pyo3
    // from linking libpython; so wheel builds get them twice, which is
    // harmless, and these cover extension builds that do not go through it.
    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "macos" {
        println!("cargo:rustc-link-arg=-undefined");
        println!("cargo:rustc-link-arg=dynamic_lookup");
    }
}
