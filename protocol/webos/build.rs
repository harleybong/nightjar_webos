fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    println!("cargo:rerun-if-changed=native/smp.c");
    println!("cargo:rerun-if-changed=native/ss4s/include");
    println!("cargo:rustc-link-lib=dl");
    cc::Build::new()
        .file("native/smp.c")
        .include("native/ss4s/include")
        .compile("nightjar_webos_smp");
}
