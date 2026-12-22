# Vendor patches

## turso_sdk_kit

Path patch of crates.io `turso_sdk_kit` 0.9.0-pre.10. The only change is
`build.rs`: the upstream Windows VERSION resource is not linked into consuming
cdylibs, because tauri-build 2.8's `compile_for_everything()` already links a
VERSION resource and MSVC rejects the duplicate (CVT1100 / LNK1123).

Drop this patch if a published turso_sdk_kit stops emitting
`cargo::rustc-link-arg-cdylib` for that resource (or tauri-build grows an
opt-out from linking VERSION into the cdylib).

### Updating it

The patch only applies while its version equals `turso_sdk_kit`'s in
`Cargo.lock`, and `cargo update` moves turso without touching this copy. Cargo
then ignores the patch: the only signs are a warning and a `[[patch.unused]]`
entry in `Cargo.lock`, and only the Windows build fails. To retarget it, from
`src-tauri/`:

```bash
cargo fetch   # downloads the new release
SRC=$(echo ~/.cargo/registry/src/*/turso_sdk_kit-<version in Cargo.lock>)
rm -rf patches/turso_sdk_kit/src
cp -R "$SRC/src" "$SRC/Cargo.toml" "$SRC/turso.h" patches/turso_sdk_kit/
```

Keep our `build.rs`, and update the version named in it and in this file. Then
run `cargo fetch` again and commit `Cargo.lock` once `[[patch.unused]]` is gone.
