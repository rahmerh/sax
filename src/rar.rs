use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use unrar_ng::FileHeader;
use unrar_ng::error::{Code, UnrarError, When};
use unrar_ng_sys as native;

/// `HeaderDataEx::redir_type`: a plain entry, and a file stored as "same contents as that one".
/// Every other value is some kind of link.
const REDIRECT_NONE: u32 = 0;
const REDIRECT_FILE_COPY: u32 = 5;

/// The names of all links in a RAR: symlinks, junctions and hard links.
///
/// unrar-ng doesn't expose this field, and the links must be known before extracting: unrar looks
/// for the target of a hard link in the current directory, links to it and changes its mode.
pub fn link_names(path: &Path) -> Result<HashSet<PathBuf>, UnrarError> {
    let listing = Listing::open(path)?;
    let mut links = HashSet::new();

    while let Some(header) = listing.next()? {
        if !matches!(header.redir_type, REDIRECT_NONE | REDIRECT_FILE_COPY) {
            links.insert(FileHeader::from(header).filename);
        }
    }

    Ok(links)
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

    /// Reads the next header and moves past its data.
    fn next(&self) -> Result<Option<native::HeaderDataEx>, UnrarError> {
        let mut header = native::HeaderDataEx::default();

        // SAFETY: the handle is open until drop, and `header` outlives the call.
        match Code::from(unsafe { native::RARReadHeaderEx(self.0, &raw mut header) }) {
            Code::Success => {}
            Code::EndArchive => return Ok(None),
            code => return Err(UnrarError::from(code, When::Read)),
        }

        // SAFETY: the handle is open, and skipping takes no destination.
        let skipped =
            unsafe { native::RARProcessFile(self.0, native::RAR_SKIP, ptr::null(), ptr::null()) };

        match Code::from(skipped) {
            Code::Success => Ok(Some(header)),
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
