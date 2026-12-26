// SPDX-License-Identifier: GPL-3.0-or-later
//! Embeds the Industrial Dark Rust icon, version metadata, and DPI manifest.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/rustlink.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=rustlink.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let _ = embed_resource::compile("rustlink.rc", embed_resource::NONE);
    }
}
