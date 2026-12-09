fn main() {
    // The viewer page is shared with the host's browser viewer: copy it in so
    // the app bundles the same file.
    println!("cargo:rerun-if-changed=../../web/index.html");
    std::fs::copy("../../web/index.html", "../ui/index.html").expect("copy the shared viewer page");
    tauri_build::build()
}
