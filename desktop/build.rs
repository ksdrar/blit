fn main() {
    println!("cargo:rerun-if-env-changed=BLIT_LAYER_TRACE");
    println!("cargo:rustc-check-cfg=cfg(layer_trace)");
    if std::env::var_os("BLIT_LAYER_TRACE").is_some() {
        println!("cargo:rustc-cfg=layer_trace");
    }
}
