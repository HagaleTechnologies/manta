//! MAN-771: space available to this process on the recording volume (`df` Avail).
//! Uses the existing libc and windows-sys dependencies.
use std::{io, path::Path};

#[cfg(unix)]
fn c_path(dir: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

#[cfg(target_os = "macos")]
pub(crate) fn available_bytes(dir: &Path) -> io::Result<u64> {
    let path = c_path(dir)?;
    // SAFETY: `path` is NUL terminated and `stat` is writable for the call.
    let mut stat = unsafe { std::mem::zeroed::<libc::statfs>() };
    // SAFETY: both pointers are valid for the duration of this call.
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.f_blocks == 0 {
        return Err(io::Error::other("the filesystem reports no capacity"));
    }
    Ok(u64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_bsize)).unwrap_or(u64::MAX))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn available_bytes(dir: &Path) -> io::Result<u64> {
    let path = c_path(dir)?;
    // SAFETY: `path` is NUL terminated and `stat` is writable for the call.
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    // SAFETY: both pointers are valid for the duration of this call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.f_blocks == 0 {
        return Err(io::Error::other("the filesystem reports no capacity"));
    }
    Ok(u64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_frsize)).unwrap_or(u64::MAX))
}

#[cfg(windows)]
fn windows_directory_path(dir: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    // GetDiskFreeSpaceExW requires a trailing backslash on UNC paths.
    let is_unc = matches!(
        dir.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    );
    let backslash = u16::from(b'\\');
    if is_unc && !wide.ends_with(&[backslash]) {
        wide.push(backslash);
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
pub(crate) fn available_bytes(dir: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide = windows_directory_path(dir)?;
    let (mut available, mut total) = (0, 0);
    // SAFETY: all pointers are valid for this call and the input is NUL terminated.
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if total == 0 {
        return Err(io::Error::other("the filesystem reports no capacity"));
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn windows_probe_terminates_unc_directories_with_a_backslash() {
        for (input, normalized) in [
            (r"\\server\captures", r"\\server\captures\"),
            (r"\\server\captures\", r"\\server\captures\"),
            (r"\\server\captures\nested", r"\\server\captures\nested\"),
            (r"\\?\UNC\server\captures", r"\\?\UNC\server\captures\"),
            (r"C:\captures", r"C:\captures"),
        ] {
            let expected: Vec<u16> = normalized.encode_utf16().chain([0]).collect();
            assert_eq!(
                windows_directory_path(Path::new(input)).unwrap(),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn an_existing_directory_reports_free_bytes() {
        assert!(available_bytes(tempfile::tempdir().unwrap().path()).unwrap() > 0);
    }
    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            available_bytes(&dir.path().join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn a_filesystem_without_capacity_is_an_error() {
        assert!(available_bytes(Path::new("/proc"))
            .unwrap_err()
            .to_string()
            .contains("no capacity"));
    }
}
