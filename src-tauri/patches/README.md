# Vendor patches

## turso_sdk_kit

Path patch of crates.io `turso_sdk_kit` 0.9.0-pre.7. The only change is
`build.rs`: the upstream Windows VERSION resource is not linked into consuming
cdylibs, because tauri-build 2.8's `compile_for_everything()` already links a
VERSION resource and MSVC rejects the duplicate (CVT1100 / LNK1123).

Drop this patch if a published turso_sdk_kit stops emitting
`cargo::rustc-link-arg-cdylib` for that resource (or tauri-build grows an
opt-out from linking VERSION into the cdylib).
