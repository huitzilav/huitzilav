// SPDX-License-Identifier: MPL-2.0
// PKS-D01. The engine rlib also supplies its own public C entry points.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-libs,libhuitzil.rlib");
    }
}
