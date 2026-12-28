use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use unrar_ng::FileHeader;
use unrar_ng::error::{Code, UnrarError, When};
use unrar_ng_sys as native;

/// `HeaderDataEx::redir_type`: a plain entry, and a file stored as "same contents as that one".
/// Every other value is some kind of link.
const REDIRECT_NONE: u32 = 0;
const REDIRECT_FILE_COPY: u32 = 5;

/// `HeaderDataEx::host_os` for an archive made on Windows; otherwise it says Unix.
const HOST_WINDOWS: u32 = 2;

/// Longest name unrar hands over, the same as for entry names.
const MAX_NAME: usize = 1024;

/// Seconds from 1601, where Windows time starts, to 1970.
const WINDOWS_TO_UNIX_SECONDS: u64 = 11_644_473_600;

/// An entry that points at something else instead of holding its own contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redirect {
    /// A symlink, junction or hard link.
    Link,
    /// A file with the same contents as the entry named `original`.
    Copy {
        original: PathBuf,
        mode: Option<u32>,
        modified: Option<SystemTime>,
    },
}

/// Every redirected entry in a RAR, by name.
///
/// unrar-ng doesn't expose these fields, and they must be known before extracting: unrar looks for
/// the target in the current directory, and for a hard link changes that file's mode.
pub fn redirects(path: &Path) -> Result<HashMap<PathBuf, Redirect>, UnrarError> {
    let listing = Listing::open(path)?;
    let mut redirects = HashMap::new();

    while let Some((header, target)) = listing.next()? {
        let redirect = match header.redir_type {
            REDIRECT_NONE => continue,
            REDIRECT_FILE_COPY => file_copy(&header, target),
            _ => Redirect::Link,
        };
        redirects.insert(FileHeader::from(header).filename, redirect);
    }

    Ok(redirects)
}

fn file_copy(header: &native::HeaderDataEx, target: String) -> Redirect {
    let from_windows = header.host_os == HOST_WINDOWS;
    let time = u64::from(header.mtime_high) << 32 | u64::from(header.mtime_low);

    Redirect::Copy {
        // WinRAR 5.0 wrote backslashes here.
        original: if from_windows {
            target.replace('\\', "/").into()
        } else {
            target.into()
        },
        mode: (!from_windows).then_some(header.file_attr),
        modified: windows_time(time),
    }
}

/// Windows time counts steps of 100 ns; unrar gives 0 when the archive holds no time.
fn windows_time(time: u64) -> Option<SystemTime> {
    let since_1601 = Duration::new(time / 10_000_000, (time % 10_000_000) as u32 * 100);
    let since_1970 = since_1601.checked_sub(Duration::from_secs(WINDOWS_TO_UNIX_SECONDS))?;
    Some(UNIX_EPOCH + since_1970)
}

/// An archive opened for listing with unrar's own functions; closed when dropped.
struct Listing(*const native::Handle);

impl Listing {
    fn open(path: &Path) -> Result<Self, UnrarError> {
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| UnrarError::from(Code::EOpen, When::Open))?;
        let mut data = native::OpenArchiveDataEx::new(name.as_ptr(), native::RAR_OM_LIST);
        // SAFETY: `data` and the name it points to outlive the call, which writes only to `data`.
        let handle = unsafe { native::RAROpenArchiveEx(&raw mut data) };
        let listing = Self(handle);

        match Code::from(data.open_result as i32) {
            Code::Success if !handle.is_null() => Ok(listing),
            code => Err(UnrarError::from(code, When::Open)),
        }
    }

    /// Reads the next header, with the name it redirects to, and moves past its data.
    fn next(&self) -> Result<Option<(native::HeaderDataEx, String)>, UnrarError> {
        let mut target = [0; MAX_NAME];
        let mut header = native::HeaderDataEx {
            redir_name: target.as_mut_ptr(),
            redir_name_size: MAX_NAME as u32,
            ..Default::default()
        };

        // SAFETY: the handle is open until drop, and `header` and `target` outlive the call.
        match Code::from(unsafe { native::RARReadHeaderEx(self.0, &raw mut header) }) {
            Code::Success => {}
            Code::EndArchive => return Ok(None),
            code => return Err(UnrarError::from(code, When::Read)),
        }

        header.redir_name = ptr::null_mut();
        let target = target
            .iter()
            .take_while(|&&unit| unit != 0)
            .map(|&unit| char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();

        // SAFETY: the handle is open, and skipping takes no destination.
        let skipped =
            unsafe { native::RARProcessFile(self.0, native::RAR_SKIP, ptr::null(), ptr::null()) };

        match Code::from(skipped) {
            Code::Success => Ok(Some((header, target))),
            code => Err(UnrarError::from(code, When::Process)),
        }
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle came from unrar and is not used after this.
            unsafe { native::RARCloseArchive(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use kernal::prelude::*;

    use super::*;

    #[test]
    fn windows_time_counts_from_1601() {
        // Act
        let actual = windows_time(133_444_736_005_000_000);

        // Assert
        let expected = UNIX_EPOCH + Duration::from_millis(1_700_000_000_500);
        assert_that!(actual).is_equal_to(Some(expected));
    }

    #[test]
    fn a_missing_windows_time_is_none() {
        // Act
        let actual = windows_time(0);

        // Assert
        assert_that!(actual).is_none();
    }

    #[test]
    fn a_copy_made_on_windows_has_no_unix_mode_and_a_name_with_slashes() {
        // Arrange
        let header = native::HeaderDataEx {
            host_os: HOST_WINDOWS,
            file_attr: 0x20,
            ..Default::default()
        };

        // Act
        let actual = file_copy(&header, r"dir\one.txt".to_string());

        // Assert
        assert_that!(actual).is_equal_to(Redirect::Copy {
            original: "dir/one.txt".into(),
            mode: None,
            modified: None,
        });
    }
}
