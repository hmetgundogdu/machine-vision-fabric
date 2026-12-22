//! Gives the Windows executable the MVF icon (`rust/assets/mvf.res`; the MSVC linker takes it).

fn main() {
    println!("cargo:rerun-if-changed=../../assets/mvf.res");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        println!("cargo:rustc-link-arg-bins={dir}/../../assets/mvf.res");
    }
}
