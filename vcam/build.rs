fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // COM entry points intentionally remain exported from the DLL; suppress the
        // import-library warning for those exports without changing the DLL surface.
        println!("cargo:rustc-link-arg-cdylib=/IGNORE:4104");
    }
}
