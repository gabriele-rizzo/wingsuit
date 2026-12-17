//! macOS: embed an Info.plist in the binary. The Speech framework kills a
//! process that asks for speech recognition without a usage description, and an
//! unbundled CLI has nowhere else to put one.

fn main() {
    println!("cargo:rerun-if-changed=Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Linked from a copy in OUT_DIR: build-script output can be reused by
        // another checkout sharing the target dir (a git worktree), and a
        // path into a deleted checkout breaks the link.
        let src = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("Info.plist");
        let plist = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("Info.plist");
        std::fs::copy(&src, &plist).expect("copy Info.plist");
        println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
    }
}