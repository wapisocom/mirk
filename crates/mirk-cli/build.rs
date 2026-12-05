//! Embeds the Windows icon and version information into the desktop executable
//! so Explorer, the taskbar and Task Manager show "Mirk Studio" with the Mirk logo.

fn main() {
    println!("cargo:rerun-if-changed=assets/mirk.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = env!("CARGO_PKG_VERSION");
    let mut res = winresource::WindowsResource::new();
    // Resource id 1 is also loaded at runtime as the window / taskbar icon.
    res.set_icon_with_id("assets/mirk.ico", "1")
        .set("ProductName", "Mirk Studio")
        .set("FileDescription", "Mirk Studio")
        .set("CompanyName", "Mirk")
        .set("InternalName", "Mirk-Studio")
        .set("OriginalFilename", "Mirk-Studio.exe")
        .set("LegalCopyright", "Copyright (c) Mirk contributors")
        .set("ProductVersion", version)
        .set("FileVersion", version);
    if let Err(err) = res.compile() {
        // Never fail the build over cosmetics; the app still works without resources.
        println!("cargo:warning=could not embed Windows resources: {err}");
    }
}
