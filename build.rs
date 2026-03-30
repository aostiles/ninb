fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("wasm") {
        pyo3_build_config::add_libpython_rpath_link_args();
    }
}
