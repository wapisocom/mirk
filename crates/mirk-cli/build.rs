//! Embeds the Windows icon and version information into the desktop executable
//! so Explorer, the taskbar and Task Manager show "Mirk Studio" with the Mirk logo.

fn main() {
    println!("cargo:rerun-if-changed=assets/mirk.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=MIRK_REQUIRE_RESOURCES");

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
        // Release builds must have the icon. A developer without the Windows SDK can still build:
        // the app then draws its icon itself.
        if std::env::var_os("MIRK_REQUIRE_RESOURCES").is_some_and(|v| v != "0" && !v.is_empty()) {
            panic!("could not embed Windows resources: {err}");
        }
        println!("cargo:warning=could not embed Windows resources: {err}");
    }
}
