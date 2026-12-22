//! What only `synk-helper.exe` needs from the linker.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    for arg in [
        // The VC runtime goes into the exe: a clean Windows has no VCRUNTIME140.dll. The C library
        // proper (ucrt) is part of Windows and stays a DLL. Tauri's build step does this for
        // synk-windows.exe.
        "/NODEFAULTLIB:msvcrt.lib",
        "/NODEFAULTLIB:vcruntime.lib",
        "/NODEFAULTLIB:libucrt.lib",
        "/DEFAULTLIB:libcmt.lib",
        "/DEFAULTLIB:libvcruntime.lib",
        "/DEFAULTLIB:ucrt.lib",
        // Load every imported DLL from System32 only, never from the exe's own folder: setup runs
        // with administrator rights from a folder the user can write to.
        "/DEPENDENTLOADFLAG:0x800",
        // No prompt just for starting it: Synk asks for administrator rights itself (`runas`).
        "/MANIFEST:EMBED",
        "/MANIFESTUAC:level='asInvoker' uiAccess='false'",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }

    let icon = "../synk-windows/icons/icon.ico";
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={icon}");
    let mut resource = tauri_winres::WindowsResource::new();
    resource
        .set_icon(icon)
        // The administrator prompt shows this as the program's name.
        .set("FileDescription", "Synk Helper")
        .set("ProductName", "Synk")
        .set("LegalCopyright", "GPL-3.0-only");
    if let Err(err) = resource.compile() {
        println!("cargo:warning=no icon and version information in synk-helper.exe: {err}");
        std::process::exit(1);
    }
}
