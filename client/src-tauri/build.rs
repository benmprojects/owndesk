fn main() {
    // `owndesk_app` marks a compile of the shared sources (e.g. `src/lock.rs`)
    // inside this app crate, so their app-only tests (which lean on this
    // crate's test harness) build here and not in the PC host crate.
    println!("cargo::rustc-check-cfg=cfg(owndesk_app)");
    println!("cargo::rustc-cfg=owndesk_app");
    // The viewer page is shared with the host's browser viewer: copy it in so
    // the app bundles the same file.
    println!("cargo:rerun-if-changed=../../web/index.html");
    std::fs::copy("../../web/index.html", "../ui/index.html").expect("copy the shared viewer page");
    tauri_build::build()
}
