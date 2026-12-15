fn main() {
    // `owndesk_app` marks a compile of the shared sources (e.g. `src/lock.rs`)
    // inside the Tauri app crate, where the app's test harness sets it. The PC
    // host crate only declares it so `#[cfg(owndesk_app)]` is not an unexpected
    // cfg here; it is never set for this crate.
    println!("cargo::rustc-check-cfg=cfg(owndesk_app)");
}
