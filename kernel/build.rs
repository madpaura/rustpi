// Hands the linker script to rust-lld. Only the kernel binary is linked with it.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo:rustc-link-arg-bins=-T{dir}/linker.ld");
    println!("cargo:rustc-link-arg-bins=--no-dynamic-linker");
    // Cortex-A53 erratum 843419 (Raspberry Pi 3): an ADRP at the end of a 4 KiB page followed by
    // a load/store can compute a wrong address; lld moves such sequences out of harm's way.
    println!("cargo:rustc-link-arg-bins=--fix-cortex-a53-843419");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=build.rs");
}
