//! Free space on the volume holding a path (used to reserve relay part cache space).

use std::path::Path;

#[cfg(unix)]
pub fn available_space(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL terminated and stats points to writable storage.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful statvfs initialized the complete structure.
    let stats = unsafe { stats.assume_init() };
    let bytes = u128::from(stats.f_bavail) * u128::from(stats.f_frsize);
    Ok(u64::try_from(bytes).unwrap_or(u64::MAX))
}
#[cfg(windows)]
pub fn available_space(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    // GetDiskFreeSpaceExW takes a directory and fails with ERROR_DIRECTORY
    // (267) for a file, while callers pass files too — a stage reserves its
    // growth against its own data file — as statvfs allows on Unix. Ask for
    // the nearest existing directory: the path itself or its closest ancestor.
    let probe = path
        .ancestors()
        .find(|candidate| candidate.is_dir())
        .unwrap_or(path);
    let path: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    // SAFETY: the path is NUL terminated, available is writable, and Windows
    // explicitly allows null pointers for the two unused output parameters.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}
#[cfg(not(any(unix, windows)))]
pub fn available_space(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::other("Unsupported staging filesystem"))
}
