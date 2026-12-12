fn main() {
    slint_build::compile("ui/main.slint").expect("Slint UI compilation failed");

    // The GameActivity C++ glue (android-activity crate) references
    // libc++ symbols (std::__ndk1::__hash_memory) but nothing linked
    // libc++_shared into the cdylib, so dlopen failed on the tablet
    // with UnsatisfiedLinkError (cannot locate symbol) even though
    // libc++_shared.so was present in the APK via the libmpv AAR.
    // Declare it so it lands in DT_NEEDED. It resolves at runtime
    // against the libc++_shared.so packaged by the libmpv AAR,
    // whose older libc++ still exports __hash_memory (NDK r28's
    // copy does not, so do not stage that one).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-lib=c++_shared");
    }
}
