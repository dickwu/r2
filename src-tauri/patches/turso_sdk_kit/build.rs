// Patched for r2 (turso_sdk_kit 0.9.0-pre.10).
//
// Upstream's build.rs compiles a Windows VERSIONINFO resource and emits
// `cargo::rustc-link-arg-cdylib=.../turso_sdk_kit_version.res`. Cargo applies
// that flag when linking *this app's* cdylib (`r2_lib.dll`) as well. Starting
// with tauri-build 2.8, `WindowsResource::compile_for_everything()` also links
// Tauri's VERSION resource into every target, including that cdylib. MSVC then
// fails with:
//   CVTRES : fatal error CVT1100: duplicate resource. type:VERSION, name:1
//   LINK : fatal error LNK1123: failure during conversion to COFF
//
// r2 does not ship turso_sdk_kit.dll, so the kit's version resource is not
// needed here. The app binary and tests still get version/icon/manifest from
// tauri-build and from src-tauri/build.rs (`/MANIFEST:EMBED`).
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
}
