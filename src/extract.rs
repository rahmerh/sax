use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use sevenz_rust2::{ArchiveEntry, ArchiveReader, EntryDecision, Password};
use tar::EntryType;
use thiserror::Error;
use time::PrimitiveDateTime;
use xz2::read::XzDecoder;
use zip::extra_fields::ExtraField;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::prefs::ExtractPrefs;
use crate::progress::{NoProgress, ProgressRead, ProgressReporter};
use crate::rar::{self, Redirect};
use crate::util::fs::{
    ArchiveType, DetectArchiveTypeError, IoResultExt, PROCESS_STATUS, PathIoError, UnsafePathError,
    available_space, create_dir_no_follow, current_umask, detect_archive_type, move_dir_contents,
    prepare_file_path, safe_join, set_permissions, try_get_only_child_dir,
};

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error(transparent)]
    UnsupportedArchiveType(#[from] DetectArchiveTypeError),
    #[error("failed to create output directory '{path}': {source}")]
    CreateOutputDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to read output directory '{path}': {source}")]
    ReadOutputDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not handle files in staging directory '{path}': {source}")]
    MoveStagedFiles {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("unsafe {format} path '{path}': {source}")]
    UnsafeArchivePath {
        format: &'static str,
        path: PathBuf,
        #[source]
        source: UnsafePathError,
    },
    #[error("could not remove staging directory '{path}': {source}")]
    RemoveStagingDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{source}; also could not remove staging directory '{path}': {cleanup}")]
    CleanupFailed {
        source: Box<ExtractError>,
        path: PathBuf,
        cleanup: io::Error,
    },
    #[error("not enough space for '{path}': it needs {needed} bytes, {free} are left")]
    NotEnoughSpace {
        path: PathBuf,
        needed: u64,
        free: u64,
    },
    #[error("'{path}' holds more data than the {declared} bytes the archive declares for it")]
    LargerThanDeclared { path: PathBuf, declared: u64 },
    #[error("RAR could not extract '{path}': {source}")]
    RarEntry {
        path: PathBuf,
        #[source]
        source: unrar_ng::error::UnrarError,
    },
    #[error(
        "RAR could not extract '{path}': it is a copy of '{original}', which was not extracted"
    )]
    MissingRarOriginal { path: PathBuf, original: PathBuf },
    #[error(transparent)]
    PathIo(#[from] PathIoError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("7z archive error: {0}")]
    SevenZip(sevenz_rust2::Error),
    #[error(
        "the 7z archive needs {needed_kb} KiB of memory to extract, more than the {limit_kb} KiB sax allows"
    )]
    TooMuchMemory { needed_kb: usize, limit_kb: usize },
    #[error("RAR archive error: {0}")]
    Rar(#[from] unrar_ng::error::UnrarError),
}

impl From<sevenz_rust2::Error> for ExtractError {
    fn from(err: sevenz_rust2::Error) -> Self {
        match err {
            sevenz_rust2::Error::MaxMemLimited { max_kb, actaul_kb } => Self::TooMuchMemory {
                needed_kb: actaul_kb,
                limit_kb: max_kb,
            },
            err => Self::SevenZip(err),
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_archive(path: &Path, out: &Path, prefs: &ExtractPrefs) -> Result<(), ExtractError> {
    let mut progress = NoProgress;
    extract_archive_with_progress(path, out, prefs, &mut progress)
}

pub fn extract_archive_with_progress(
    path: &Path,
    out: &Path,
    prefs: &ExtractPrefs,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ExtractError> {
    fs::create_dir_all(out).map_err(|source| ExtractError::CreateOutputDir {
        path: out.to_path_buf(),
        source,
    })?;

    if !prefs.strip_top_level_dir {
        let dirs = extract_archive_to(path, out, progress)?;
        return apply_dir_meta(out, &dirs, Path::new(""));
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    let staging_dir = out.join(format!(".extract-{ts}-staging"));
    fs::create_dir_all(&staging_dir).map_err(|source| ExtractError::CreateOutputDir {
        path: staging_dir.clone(),
        source,
    })?;

    let staged = extract_via_staging(path, out, &staging_dir, progress);

    // Always clean up: on failure the staging dir only holds a partial extract.
    let cleanup = fs::remove_dir_all(&staging_dir);

    let (dirs, stripped) = match (staged, cleanup) {
        (Ok(staged), Ok(())) => staged,
        (Ok(_), Err(source)) => {
            return Err(ExtractError::RemoveStagingDir {
                path: staging_dir,
                source,
            });
        }
        (Err(err), Ok(())) => return Err(err),
        (Err(err), Err(cleanup)) => {
            return Err(ExtractError::CleanupFailed {
                source: Box::new(err),
                path: staging_dir,
                cleanup,
            });
        }
    };

    apply_dir_meta(out, &dirs, &stripped)
}

/// Extracts into `staging_dir`, then moves the result into `out`, dropping a single top-level
/// directory. Returns the deferred directory metadata and the stripped prefix ("" when none).
fn extract_via_staging(
    path: &Path,
    out: &Path,
    staging_dir: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<(DirMeta, PathBuf), ExtractError> {
    let dirs = extract_archive_to(path, staging_dir, progress)?;

    let single_entry =
        try_get_only_child_dir(staging_dir).map_err(|source| ExtractError::ReadOutputDir {
            path: staging_dir.to_path_buf(),
            source,
        })?;

    let source_dir = single_entry.unwrap_or_else(|| staging_dir.to_path_buf());
    let stripped = source_dir
        .strip_prefix(staging_dir)
        .unwrap_or(Path::new(""))
        .to_path_buf();

    move_dir_contents(&source_dir, out).map_err(|source| ExtractError::MoveStagedFiles {
        path: source_dir,
        source,
    })?;

    Ok((dirs, stripped))
}

/// File-type bits of a Unix mode, and the values for a regular file and a symlink.
const UNIX_TYPE_MASK: u32 = 0o170000;
const UNIX_REGULAR: u32 = 0o100000;
const UNIX_SYMLINK: u32 = 0o120000;

/// False when a Unix mode says link, device, fifo or socket. Without type bits it is a file.
fn is_regular_mode(mode: u32) -> bool {
    matches!(mode & UNIX_TYPE_MASK, 0 | UNIX_REGULAR)
}

/// Mode and modification time an archive stores for an entry, when it stores them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Meta {
    mode: Option<u32>,
    modified: Option<SystemTime>,
}

/// Directory metadata, relative to the extraction root, its modes already without the bits the
/// umask forbids. It is applied last, deepest first, so a
/// read-only directory doesn't stop its own contents from being written or moved, and writing
/// into a directory doesn't undo its restored modification time.
type DirMeta = Vec<(PathBuf, Meta)>;

fn apply_dir_meta(out: &Path, dirs: &DirMeta, stripped: &Path) -> Result<(), ExtractError> {
    for (relative, meta) in dirs.iter().rev() {
        let Ok(rest) = relative.strip_prefix(stripped) else {
            continue;
        };

        // The stripped directory itself is gone; `out` keeps its own metadata.
        if rest.as_os_str().is_empty() {
            continue;
        }

        let path = out.join(rest);

        // Time first: a directory without write permission can't be opened to set it later.
        if let Some(modified) = meta.modified {
            File::open(&path)
                .and_then(|dir| dir.set_modified(modified))
                .at(&path)?;
        }

        if let Some(mode) = meta.mode {
            set_permissions(&path, mode).at(&path)?;
        }
    }

    Ok(())
}

/// Where every format writes its entries. It keeps each one inside `root` (never through a
/// symlink), stops before the disk is full, refuses entries larger than declared, and restores
/// modes (as far as the user's umask allows) and times.
struct Sink<'a> {
    root: PathBuf,
    format: &'static str,
    progress: &'a mut dyn ProgressReporter,
    /// Free bytes left on `root`'s file system, counting down as entries are written.
    space_left: u64,
    umask: u32,
    dirs: DirMeta,
}

impl<'a> Sink<'a> {
    fn new(
        root: &Path,
        format: &'static str,
        progress: &'a mut dyn ProgressReporter,
    ) -> Result<Self, ExtractError> {
        Ok(Self {
            root: root.to_path_buf(),
            format,
            progress,
            space_left: available_space(root).at(root)?,
            umask: current_umask().at(Path::new(PROCESS_STATUS))?,
            dirs: DirMeta::new(),
        })
    }

    /// The output path for an entry name from the archive.
    fn path(&self, name: &Path) -> Result<PathBuf, ExtractError> {
        safe_join(&self.root, name).map_err(|source| ExtractError::UnsafeArchivePath {
            format: self.format,
            path: name.to_path_buf(),
            source,
        })
    }

    fn dir(&mut self, path: &Path, meta: Meta) -> Result<(), ExtractError> {
        create_dir_no_follow(&self.root, path).at(path)?;

        if meta != Meta::default() {
            let meta = Meta {
                mode: meta.mode.map(|mode| mode & !self.umask),
                ..meta
            };
            let relative = path.strip_prefix(&self.root).unwrap_or(path);
            self.dirs.push((relative.to_path_buf(), meta));
        }

        Ok(())
    }

    /// Gives a file its stored mode, without the bits the umask forbids.
    fn set_file_mode(&self, path: &Path, mode: u32) -> Result<(), ExtractError> {
        set_permissions(path, mode & !self.umask).at(path)?;
        Ok(())
    }

    /// Takes `needed` bytes off the space budget, or fails before anything is written.
    fn reserve(&mut self, path: &Path, needed: u64) -> Result<(), ExtractError> {
        if needed > self.space_left {
            return Err(ExtractError::NotEnoughSpace {
                path: path.to_path_buf(),
                needed,
                free: self.space_left,
            });
        }

        self.space_left -= needed;
        Ok(())
    }

    /// Writes one file of `declared` bytes from `reader`.
    fn file(
        &mut self,
        path: &Path,
        declared: u64,
        reader: &mut dyn Read,
        meta: Meta,
    ) -> Result<(), ExtractError> {
        self.reserve(path, declared)?;
        prepare_file_path(&self.root, path).at(path)?;

        let mut file = File::create(path).at(path)?;
        // Read one byte past the declared size: getting it means the entry lied about its size.
        let mut reader = ProgressRead::new(reader.take(declared + 1), &mut *self.progress);
        let written = io::copy(&mut reader, &mut file).at(path)?;

        if written > declared {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(ExtractError::LargerThanDeclared {
                path: path.to_path_buf(),
                declared,
            });
        }

        if let Some(modified) = meta.modified {
            file.set_modified(modified).at(path)?;
        }

        self.set_file_mode(path, meta.mode.unwrap_or(0o644))
    }
}

fn extract_archive_to(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError> {
    let result = match detect_archive_type(path)? {
        ArchiveType::Zip => extract_zip(path, out, progress),
        ArchiveType::Tar => extract_tar(File::open(path).at(path)?, out, progress),
        ArchiveType::TarGz => {
            extract_tar(GzDecoder::new(File::open(path).at(path)?), out, progress)
        }
        ArchiveType::TarXz => {
            extract_tar(XzDecoder::new(File::open(path).at(path)?), out, progress)
        }
        ArchiveType::TarBz2 => {
            extract_tar(BzDecoder::new(File::open(path).at(path)?), out, progress)
        }
        ArchiveType::TarZst => {
            let decoder = ZstdDecoder::new(File::open(path).at(path)?).at(path)?;
            extract_tar(decoder, out, progress)
        }
        ArchiveType::SevenZip => extract_7z(path, out, progress, SEVEN_Z_MEMORY_LIMIT_KB),
        ArchiveType::Rar => extract_rar(path, out, progress),
    };

    progress.finish();
    result
}

fn extract_zip(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError> {
    let file = File::open(path).at(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let total = zip_total_uncompressed_size(&mut archive)?;

    progress.start("Extracting", Some(total));
    let mut sink = Sink::new(out, "ZIP", progress)?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        let out_path = sink.path(Path::new(&name))?;
        let meta = Meta {
            mode: entry.unix_mode(),
            modified: zip_modified(&entry),
        };

        if entry.is_dir() {
            sink.dir(&out_path, meta)?;
        } else if is_zip_file(&entry) {
            sink.progress.set_message(name);
            let declared = entry.size();
            sink.file(&out_path, declared, &mut entry, meta)?;
        }
    }

    Ok(sink.dirs)
}

/// True for a regular file; the zip crate also calls devices and fifos files.
fn is_zip_file<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    entry.is_file() && entry.unix_mode().is_none_or(is_regular_mode)
}

/// The entry's modification time: the Unix timestamp extra field when present, else the DOS
/// date and time (which has no time zone; read as UTC, the way sax writes it).
fn zip_modified<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> Option<SystemTime> {
    let unix = entry.extra_data_fields().find_map(|field| match field {
        ExtraField::ExtendedTimestamp(timestamp) => timestamp.mod_time(),
        _ => None,
    });

    if let Some(seconds) = unix {
        return Some(UNIX_EPOCH + Duration::from_secs(seconds.into()));
    }

    let dos = entry.last_modified()?;
    PrimitiveDateTime::try_from(dos)
        .ok()
        .map(|utc| SystemTime::from(utc.assume_utc()))
}

fn zip_total_uncompressed_size<R: Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<u64, ExtractError> {
    let mut total: u64 = 0;

    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;

        if is_zip_file(&entry) {
            total = total.saturating_add(entry.size());
        }
    }

    Ok(total)
}

fn extract_tar<R>(
    reader: R,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError>
where
    R: Read,
{
    let mut archive = tar::Archive::new(reader);
    progress.start("Extracting", None);
    let mut sink = Sink::new(out, "TAR", progress)?;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_path = entry.path()?.into_owned();
        let out_path = sink.path(&entry_path)?;
        let header = entry.header();
        let meta = Meta {
            mode: header.mode().ok(),
            modified: header
                .mtime()
                .ok()
                .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds)),
        };

        match header.entry_type() {
            EntryType::Directory => sink.dir(&out_path, meta)?,
            EntryType::Regular => {
                sink.progress.set_message(entry_path.display().to_string());
                let declared = entry.size();
                sink.file(&out_path, declared, &mut entry, meta)?;
            }
            _ => {}
        }
    }

    Ok(sink.dirs)
}

/// p7zip's flag for "the high 16 bits of the attributes hold a Unix mode".
const SEVEN_Z_UNIX_EXTENSION: u32 = 0x8000;

/// Most memory the header, or one decoder's dictionary, of a 7z may take. 7-Zip's Ultra preset
/// uses a dictionary of 256 MiB; this is twice that.
const SEVEN_Z_MEMORY_LIMIT_KB: usize = 512 * 1024;

fn extract_7z(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
    memory_limit_kb: usize,
) -> Result<DirMeta, ExtractError> {
    progress.start("Extracting", None);
    let mut sink = Sink::new(out, "7z", progress)?;
    let mut failed = None;

    // Straight through the reader: the library's own extract functions build a path and check it
    // against the disk before sax sees the entry, and here only the sink decides about paths.
    let file = File::open(path).at(path)?;
    let mut reader =
        ArchiveReader::new_with_memory_limit(file, Password::empty(), memory_limit_kb)?;

    reader.for_each_entries_with_decision(|entry, contents| {
        match extract_7z_entry(&mut sink, entry, contents) {
            Ok(()) => Ok(EntryDecision::Continue),
            Err(err) => {
                failed = Some(err);
                Ok(EntryDecision::Stop)
            }
        }
    })?;

    match failed {
        Some(err) => Err(err),
        None => Ok(sink.dirs),
    }
}

fn extract_7z_entry(
    sink: &mut Sink,
    entry: &ArchiveEntry,
    contents: &mut dyn Read,
) -> Result<(), ExtractError> {
    let dest = match sink.path(Path::new(entry.name())) {
        Ok(dest) => dest,
        // An unnamed directory entry is the archive root, which the output already is.
        Err(ExtractError::UnsafeArchivePath {
            source: UnsafePathError::Empty,
            ..
        }) if entry.is_directory() => return Ok(()),
        Err(err) => return Err(err),
    };

    let attributes = entry.windows_attributes();
    let meta = Meta {
        mode: (entry.has_windows_attributes && attributes & SEVEN_Z_UNIX_EXTENSION != 0)
            .then_some(attributes >> 16),
        modified: entry
            .has_last_modified_date
            .then(|| entry.last_modified_date().into()),
    };

    if entry.is_directory() {
        sink.dir(&dest, meta)
    } else if meta.mode.is_none_or(is_regular_mode) {
        sink.progress.set_message(entry.name().to_string());
        sink.file(&dest, entry.size(), contents, meta)
    } else {
        // The reader itself reads past what is skipped.
        Ok(())
    }
}

/// Windows attribute for a reparse point (how RAR made on Windows marks links).
const RAR_WINDOWS_REPARSE_POINT: u32 = 0x400;

/// True when a RAR entry's attributes, a Unix mode or Windows attributes, mean a link.
fn is_rar_link(attributes: u32) -> bool {
    match attributes & UNIX_TYPE_MASK {
        UNIX_SYMLINK => true,
        // In a Unix mode the reparse-point bit is setgid.
        UNIX_REGULAR => false,
        _ => attributes & RAR_WINDOWS_REPARSE_POINT != 0,
    }
}

fn extract_rar(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError> {
    progress.start("Extracting", None);
    let mut sink = Sink::new(out, "RAR", progress)?;
    let mut archive = unrar_ng::Archive::new(path).open_for_processing()?;
    let redirects = rar::redirects(path)?;
    let mut extracted = HashSet::new();

    // Entry by entry, so sax picks each destination itself instead of trusting unrar's paths.
    while let Some(header) = archive.read_header()? {
        let entry = header.entry();
        let name = entry.filename.clone();

        let redirect = redirects.get(&name);

        if redirect == Some(&Redirect::Link) || is_rar_link(entry.file_attr) {
            archive = header.skip()?;
            continue;
        }

        let dest = sink.path(&name)?;

        if entry.is_directory() {
            sink.dir(&dest, Meta::default())?;
            archive = header.skip()?;
            continue;
        }

        if let Some(Redirect::Copy {
            original,
            mode,
            modified,
        }) = redirect
        {
            let source = sink.path(original)?;
            // Only a file from this archive: another one may be a link to outside the output.
            if !extracted.contains(&source) {
                return Err(ExtractError::MissingRarOriginal {
                    path: name,
                    original: original.clone(),
                });
            }

            let meta = Meta {
                mode: *mode,
                modified: *modified,
            };
            let mut contents = File::open(&source).at(&source)?;
            let size = contents.metadata().at(&source)?.len();
            sink.progress.set_message(name.display().to_string());
            sink.file(&dest, size, &mut contents, meta)?;
            extracted.insert(dest);
            archive = header.skip()?;
            continue;
        }

        let size = entry.unpacked_size;
        sink.reserve(&dest, size)?;
        prepare_file_path(&sink.root, &dest).at(&dest)?;
        sink.progress.set_message(name.display().to_string());

        // unrar writes the file and restores its own time and mode, setuid bits included and
        // whatever the umask says.
        archive = header
            .extract_to(&dest)
            .map_err(|source| ExtractError::RarEntry { path: name, source })?;
        if let Ok(metadata) = fs::symlink_metadata(&dest)
            && metadata.is_file()
        {
            sink.set_file_mode(&dest, metadata.mode())?;
        }
        sink.progress.inc(size);
        extracted.insert(dest);
    }

    Ok(sink.dirs)
}

#[cfg(test)]
mod tests {
    use crate::prefs::OutputModes;
    use crate::progress::RecordingProgress;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use kernal::prelude::*;
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;
    use std::io::Write;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn sink_file_should_write_contents_restore_mode_and_time_and_report_bytes() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = RecordingProgress::default();
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
        sink.umask = 0o022;
        let path = temp_dir.path().join("nested/run.sh");
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let meta = Meta {
            mode: Some(0o755),
            modified: Some(modified),
        };

        // Act
        let actual = sink.file(&path, 13, &mut io::Cursor::new("file contents"), meta);

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(&path).is_file_with_content("file contents");
        let metadata = fs::metadata(&path).unwrap();
        assert_that!(metadata.permissions().mode() & 0o7777).is_equal_to(0o755);
        assert_that!(metadata.modified().unwrap()).is_equal_to(modified);
        assert_that!(progress.bytes).is_equal_to(13);
    }

    #[test]
    fn sink_file_should_fail_and_remove_the_file_when_entry_is_larger_than_declared() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
        let path = temp_dir.path().join("bomb.bin");

        // Act
        let actual = sink.file(
            &path,
            4,
            &mut io::Cursor::new("more than four"),
            Meta::default(),
        );

        // Assert
        assert_that!(matches!(
            actual,
            Err(ExtractError::LargerThanDeclared { declared: 4, .. })
        ))
        .is_true();
        assert_that!(path.exists()).is_false();
    }

    #[test]
    fn sink_file_should_fail_before_writing_when_space_runs_out() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
        sink.space_left = 10;
        let first = temp_dir.path().join("first");
        let second = temp_dir.path().join("second");
        sink.file(&first, 8, &mut io::Cursor::new("12345678"), Meta::default())
            .unwrap();

        // Act
        let actual = sink.file(
            &second,
            8,
            &mut io::Cursor::new("12345678"),
            Meta::default(),
        );

        // Assert
        assert_that!(matches!(
            actual,
            Err(ExtractError::NotEnoughSpace {
                needed: 8,
                free: 2,
                ..
            })
        ))
        .is_true();
        assert_that!(second.exists()).is_false();
    }

    #[test]
    fn sink_file_should_replace_a_symlink_instead_of_writing_through_it() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("out");
        fs::create_dir(&root).unwrap();
        let outside = temp_dir.path().join("outside.txt");
        fs::write(&outside, "untouched").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("file.txt")).unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(&root, "TEST", &mut progress).unwrap();

        // Act
        let actual = sink.file(
            &root.join("file.txt"),
            3,
            &mut io::Cursor::new("new"),
            Meta::default(),
        );

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(root.join("file.txt")).is_file_with_content("new");
        assert_that!(
            fs::symlink_metadata(root.join("file.txt"))
                .unwrap()
                .is_symlink()
        )
        .is_false();
        assert_that!(&outside).is_file_with_content("untouched");
    }

    #[test]
    fn sink_file_should_not_write_through_a_symlinked_parent_dir() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("out");
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("dir")).unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(&root, "TEST", &mut progress).unwrap();

        // Act
        let actual = sink.file(
            &root.join("dir/file.txt"),
            3,
            &mut io::Cursor::new("new"),
            Meta::default(),
        );

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(root.join("dir/file.txt")).is_file_with_content("new");
        assert_that!(elsewhere.join("file.txt").exists()).is_false();
    }

    #[test]
    fn extract_archive_should_extract_zip_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        let out_dir = dir.path().join("out");

        create_zip(
            &archive_path,
            &[
                ("root.txt", "hello"),
                ("nested/", ""),
                ("nested/inner.txt", "world"),
            ],
        );

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("nested")).is_dir();
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("world");
    }

    #[test]
    fn extract_archive_with_progress_should_report_zip_uncompressed_bytes() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        let out_dir = dir.path().join("out");
        let mut progress = RecordingProgress::default();

        create_zip(
            &archive_path,
            &[("root.txt", "hello"), ("nested/inner.txt", "world")],
        );

        // Act
        extract_archive_with_progress(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
            &mut progress,
        )
        .unwrap();

        // Assert
        assert_that!(progress.started).is_equal_to(Some(("Extracting", Some(10))));
        assert_that!(progress.bytes).is_equal_to(10);
        assert_that!(progress.finished).is_true();
    }

    #[test]
    fn extract_archive_with_progress_should_report_tar_bytes_without_total() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let out_dir = dir.path().join("out");
        let mut progress = RecordingProgress::default();

        create_tar(
            &archive_path,
            &[("root.txt", "hello"), ("nested/inner.txt", "world")],
        );

        // Act
        extract_archive_with_progress(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
            &mut progress,
        )
        .unwrap();

        // Assert
        assert_that!(progress.started).is_equal_to(Some(("Extracting", None)));
        assert_that!(progress.bytes).is_equal_to(10);
        assert_that!(progress.finished).is_true();
    }

    #[test]
    fn extract_archive_should_extract_tar_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let out_dir = dir.path().join("out");

        create_tar(
            &archive_path,
            &[("root.txt", "hello"), ("nested/inner.txt", "world")],
        );

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("nested")).is_dir();
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("world");
    }

    #[test]
    fn extract_archive_should_extract_tar_gz_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let tar_path = dir.path().join("a.tar");
        let archive_path = dir.path().join("a.tar.gz");
        let out_dir = dir.path().join("out");

        create_tar(
            &tar_path,
            &[("root.txt", "hello"), ("nested/inner.txt", "world")],
        );
        create_gzip(&tar_path, &archive_path);

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("nested")).is_dir();
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("world");
    }

    #[test]
    fn extract_archive_should_strip_single_top_level_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let out_dir = dir.path().join("out");

        create_tar(
            &archive_path,
            &[
                ("package/root.txt", "hello"),
                ("package/nested/inner.txt", "world"),
            ],
        );

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("world");
        assert_that!(out_dir.join("package")).does_not_exist();
    }

    #[test]
    fn extract_archive_should_preserve_single_top_level_directory_when_strip_is_false() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let out_dir = dir.path().join("out");

        create_tar(
            &archive_path,
            &[
                ("package/root.txt", "hello"),
                ("package/nested/inner.txt", "world"),
            ],
        );

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("package/root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("package/nested/inner.txt")).is_file_with_content("world");
    }

    fn create_7z(path: &Path, files: &[(&str, &[u8])]) {
        let mut writer = sevenz_rust2::ArchiveWriter::create(path).unwrap();
        for (name, contents) in files {
            writer
                .push_archive_entry(ArchiveEntry::new_file(name), Some(*contents))
                .unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn extracting_a_7z_replaces_symlinks_in_the_output_instead_of_following_them() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.7z");
        create_7z(
            &archive_path,
            &[("file.txt", b"new"), ("nested/inner.txt", b"new")],
        );
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("outside.txt"), "untouched").unwrap();
        let out_dir = dir.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("outside.txt"), out_dir.join("file.txt"))
            .unwrap();
        std::os::unix::fs::symlink(&elsewhere, out_dir.join("nested")).unwrap();

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        for name in ["file.txt", "nested"] {
            let metadata = fs::symlink_metadata(out_dir.join(name)).unwrap();
            assert_that!(metadata.is_symlink()).is_false();
        }
        assert_that!(out_dir.join("file.txt")).is_file_with_content("new");
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("new");
        assert_that!(elsewhere.join("outside.txt")).is_file_with_content("untouched");
        assert_that!(elsewhere.join("inner.txt").exists()).is_false();
    }

    #[test]
    fn extracting_a_7z_that_needs_more_memory_than_the_limit_fails_with_both_amounts() {
        // Arrange: the decoder's dictionary is as large as the file, 256 KiB.
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.7z");
        create_7z(&archive_path, &[("zeros.bin", &vec![0; 256 * 1024])]);

        // Act
        let actual = extract_7z(&archive_path, dir.path(), &mut NoProgress, 128);

        // Assert
        let message = actual.unwrap_err().to_string();
        assert_that!(message.as_str()).starts_with("the 7z archive needs 3");
        assert_that!(message.as_str())
            .ends_with(" KiB of memory to extract, more than the 128 KiB sax allows");
        assert_that!(dir.path().join("zeros.bin").exists()).is_false();
    }

    #[test]
    fn extract_archive_should_reject_7z_entry_escaping_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.7z");
        let out_dir = dir.path().join("out");

        create_7z(&archive_path, &[("../escape.txt", b"pwned")]);

        // Act
        let actual = extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        );

        // Assert
        assert_that!(matches!(
            actual,
            Err(ExtractError::UnsafeArchivePath {
                source: UnsafePathError::Traversal,
                ..
            })
        ))
        .is_true();
        assert_that!(dir.path().join("escape.txt").exists()).is_false();
    }

    #[test]
    fn extract_archive_should_extract_7z_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.7z");
        let out_dir = dir.path().join("out");

        create_7z(
            &archive_path,
            &[("root.txt", b"hello"), ("nested/inner.txt", b"world")],
        );

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        assert_that!(out_dir.join("root.txt")).is_file_with_content("hello");
        assert_that!(out_dir.join("nested")).is_dir();
        assert_that!(out_dir.join("nested/inner.txt")).is_file_with_content("world");
    }

    /// Every sample with the same tree, made by other tools than sax.
    const SAMPLES: [(&str, &[u8]); 11] = [
        ("sample.zip", include_bytes!("../samples/sample.zip")),
        ("sample.7z", include_bytes!("../samples/sample.7z")),
        ("sample.tar", include_bytes!("../samples/sample.tar")),
        ("sample.tar.gz", include_bytes!("../samples/sample.tar.gz")),
        ("sample.tgz", include_bytes!("../samples/sample.tgz")),
        ("sample.tar.xz", include_bytes!("../samples/sample.tar.xz")),
        ("sample.txz", include_bytes!("../samples/sample.txz")),
        (
            "sample.tar.bz2",
            include_bytes!("../samples/sample.tar.bz2"),
        ),
        ("sample.tbz2", include_bytes!("../samples/sample.tbz2")),
        (
            "sample.tar.zst",
            include_bytes!("../samples/sample.tar.zst"),
        ),
        ("sample.tzst", include_bytes!("../samples/sample.tzst")),
    ];

    #[test]
    fn extracting_archives_made_by_other_tools_gives_their_files() {
        for (name, bytes) in SAMPLES {
            // Arrange
            let dir = TempDir::new().unwrap();
            let archive_path = dir.path().join(name);
            fs::write(&archive_path, bytes).unwrap();
            let out_dir = dir.path().join("out");

            // Act
            extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

            // Assert
            let expected = [
                ("nested/deeper/data.json", "deep payload\n"),
                ("nested/inner.txt", "nested payload\n"),
                ("root.txt", "hello from sax sample\n"),
                ("run.sh", "#!/bin/sh\nprintf \"sample executable\\n\"\n"),
                (
                    "with spaces/name with spaces.txt",
                    "file with a spaced path\n",
                ),
            ]
            .map(|(path, content)| (PathBuf::from(path), content.to_string()));
            assert_that!((name, files_in(&out_dir))).is_equal_to((name, expected.into()));
        }
    }

    #[test]
    fn extracting_a_sample_with_one_top_level_directory_drops_that_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("flatten-sample.tar");
        fs::write(
            &archive_path,
            include_bytes!("../samples/flatten-sample.tar"),
        )
        .unwrap();
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &ExtractPrefs::default()).unwrap();

        // Assert
        let paths: Vec<_> = files_in(&out_dir).into_keys().collect();
        assert_that!(paths).is_equal_to(vec![
            PathBuf::from("README.txt"),
            PathBuf::from("docs/nested.txt"),
        ]);
    }

    #[test]
    fn extracting_a_zip_with_only_a_dos_time_reads_it_as_utc() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        let dos_time = zip::DateTime::from_date_and_time(2024, 1, 2, 3, 4, 6).unwrap();
        let mut archive = zip::ZipWriter::new(File::create(&archive_path).unwrap());
        archive
            .start_file(
                "file.txt",
                SimpleFileOptions::default().last_modified_time(dos_time),
            )
            .unwrap();
        archive.finish().unwrap();
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert: 2024-01-02 03:04:06 UTC.
        let modified = fs::metadata(out_dir.join("file.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_that!(modified).is_equal_to(UNIX_EPOCH + Duration::from_secs(1_704_164_646));
    }

    /// Path below `root` and contents of every file in it.
    fn files_in(root: &Path) -> BTreeMap<PathBuf, String> {
        let mut files = BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];

        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let name = path.strip_prefix(root).unwrap().to_path_buf();
                    files.insert(name, fs::read_to_string(&path).unwrap());
                }
            }
        }

        files
    }

    #[test]
    fn extract_archive_should_extract_rar_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("test.part01.rar");
        let out_dir = dir.path().join("out");

        fs::write(
            &archive_path,
            include_bytes!("../samples/sample.part01.rar"),
        )
        .unwrap();
        fs::write(
            dir.path().join("test.part02.rar"),
            include_bytes!("../samples/sample.part02.rar"),
        )
        .unwrap();

        // Act
        extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        // Assert
        let actual = fs::read(out_dir.join("test.txt")).unwrap();
        let digest: String = Sha1::digest(&actual)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_that!(digest).is_equal_to("4da7f88f69b44a3fdb705667019a65f4c6e058a3".to_owned());
    }

    /// A tar holding `top/locked/` (mode 0o555) with `top/locked/file.txt` inside it.
    fn create_tar_with_read_only_dir(path: &Path) {
        let mut builder = tar::Builder::new(File::create(path).unwrap());

        for (name, mode) in [("top/", 0o755), ("top/locked/", 0o555)] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(mode);
            header.set_size(0);
            builder.append_data(&mut header, name, io::empty()).unwrap();
        }

        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(5);
        builder
            .append_data(&mut header, "top/locked/file.txt", &b"hello"[..])
            .unwrap();
        builder.finish().unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn staging_dirs(out: &Path) -> Vec<PathBuf> {
        fs::read_dir(out)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains(".extract-"))
            .collect()
    }

    #[test]
    fn extract_archive_should_extract_into_read_only_tar_dirs_and_keep_their_mode() {
        for strip_top_level_dir in [true, false] {
            // Arrange
            let dir = TempDir::new().unwrap();
            let archive_path = dir.path().join("a.tar");
            let out_dir = dir.path().join("out");
            create_tar_with_read_only_dir(&archive_path);
            let locked = if strip_top_level_dir {
                out_dir.join("locked")
            } else {
                out_dir.join("top/locked")
            };

            // Act
            let actual = extract_archive(
                &archive_path,
                &out_dir,
                &ExtractPrefs {
                    strip_top_level_dir,
                    output_mode: OutputModes::Manual,
                },
            );

            // Assert
            assert_that!(actual).is_ok();
            assert_that!(locked.join("file.txt")).is_file_with_content("hello");
            assert_that!(mode(&locked)).is_equal_to(0o555 & !current_umask().unwrap());

            // TempDir can't clean up a read-only dir.
            set_permissions(&locked, 0o755).unwrap();
        }
    }

    #[test]
    fn extract_archive_should_extract_the_same_archive_twice_into_one_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        let out_dir = dir.path().join("out");
        create_zip(
            &archive_path,
            &[("top/", ""), ("top/nested/", ""), ("top/nested/a.txt", "a")],
        );
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Manual,
        };
        extract_archive(&archive_path, &out_dir, &prefs).unwrap();

        // Act
        let actual = extract_archive(&archive_path, &out_dir, &prefs);

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(out_dir.join("nested/a.txt")).is_file_with_content("a");
        assert_that!(staging_dirs(&out_dir)).is_empty();
    }

    #[test]
    fn extract_archive_should_remove_staging_dir_when_extraction_fails() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        let out_dir = dir.path().join("out");
        create_zip(&archive_path, &[("ok.txt", "ok"), ("../escape.txt", "x")]);

        // Act
        let actual = extract_archive(
            &archive_path,
            &out_dir,
            &ExtractPrefs {
                strip_top_level_dir: true,
                output_mode: OutputModes::Manual,
            },
        );

        // Assert
        assert_that!(actual).is_err();
        assert_that!(staging_dirs(&out_dir)).is_empty();
        assert_that!(dir.path().join("escape.txt").exists()).is_false();
    }

    #[test]
    fn extracting_a_file_drops_its_setuid_setgid_and_sticky_bits() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
        sink.umask = 0o022;
        let path = temp_dir.path().join("run.sh");
        let meta = Meta {
            mode: Some(0o7755),
            modified: None,
        };

        // Act
        sink.file(&path, 3, &mut io::Cursor::new("foo"), meta)
            .unwrap();

        // Assert
        assert_that!(mode(&path)).is_equal_to(0o755);
    }

    #[test]
    fn extracting_a_file_without_a_stored_mode_gives_it_0o644_within_the_umask() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = NoProgress;
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
        sink.umask = 0o027;
        let path = temp_dir.path().join("file.txt");

        // Act
        sink.file(&path, 3, &mut io::Cursor::new("foo"), Meta::default())
            .unwrap();

        // Assert
        assert_that!(mode(&path)).is_equal_to(0o640);
    }

    #[test]
    fn extracting_a_directory_drops_its_setuid_setgid_and_sticky_bits() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let mut builder = tar::Builder::new(File::create(&archive_path).unwrap());
        append_tar_entry(&mut builder, "shared/", EntryType::Directory, 0o7777, "");
        builder.finish().unwrap();
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_that!(mode(&out_dir.join("shared"))).is_equal_to(0o777 & !current_umask().unwrap());
    }

    #[test]
    fn extracting_a_tar_skips_symlinks_hard_links_and_devices() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.tar");
        let mut builder = tar::Builder::new(File::create(&archive_path).unwrap());
        for (name, kind) in [
            ("symlink", EntryType::Symlink),
            ("hard-link", EntryType::Link),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            builder.append_link(&mut header, name, "file.txt").unwrap();
        }
        append_tar_entry(&mut builder, "fifo", EntryType::Fifo, 0o644, "");
        append_tar_entry(&mut builder, "device", EntryType::Char, 0o644, "");
        append_tar_entry(&mut builder, "file.txt", EntryType::Regular, 0o644, "foo");
        builder.finish().unwrap();
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_only_file_txt_was_extracted(&out_dir);
    }

    #[test]
    fn extracting_a_zip_skips_symlinks_and_devices() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.zip");
        create_zip(
            &archive_path,
            &[("link", "file.txt"), ("fifo", ""), ("file.txt", "foo")],
        );
        set_zip_mode(&archive_path, 0, 0o120777);
        set_zip_mode(&archive_path, 1, 0o010644);
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_only_file_txt_was_extracted(&out_dir);
    }

    #[test]
    fn extracting_a_7z_skips_symlinks_and_devices() {
        // Arrange: one solid block, so skipping an entry must still read past its data.
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.7z");
        let mut writer = sevenz_rust2::ArchiveWriter::create(&archive_path).unwrap();
        let entries = [
            ("link", 0o120777),
            ("fifo", 0o010644),
            ("file.txt", 0o100644),
        ]
        .map(|(name, mode)| {
            let mut entry = ArchiveEntry::new();
            entry.name = name.to_string();
            entry.has_stream = true;
            entry.has_windows_attributes = true;
            entry.windows_attributes = (mode << 16) | 0x8020;
            entry
        });
        let contents = ["file.txt", "-", "foo"].map(|text| text.as_bytes().into());
        writer
            .push_archive_entries(
                entries.to_vec(),
                Vec::<sevenz_rust2::SourceReader<&[u8]>>::from(contents),
            )
            .unwrap();
        writer.finish().unwrap();
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_only_file_txt_was_extracted(&out_dir);
    }

    #[test]
    fn extracting_a_rar_skips_symlinks() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[
                rar_link("link", 0o120777, RAR_REDIR_SYMLINK, "file.txt"),
                rar_file("file.txt", 0o100644, "foo"),
            ],
        );
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_only_file_txt_was_extracted(&out_dir);
    }

    #[test]
    fn extracting_a_rar_skips_hard_links() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[
                rar_file("file.txt", 0o100644, "foo"),
                rar_link("hard-link", 0o100644, RAR_REDIR_HARD_LINK, "file.txt"),
            ],
        );
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_only_file_txt_was_extracted(&out_dir);
    }

    #[test]
    fn extracting_a_rar_leaves_a_hard_links_target_outside_the_output_alone() {
        // Arrange: in the current directory, where unrar would look for the target by default.
        let dir = TempDir::new_in(".").unwrap();
        let outside = dir.path().join("private.txt");
        fs::write(&outside, "secret").unwrap();
        set_permissions(&outside, 0o600).unwrap();
        let archive_path = dir.path().join("a.rar");
        let folder = dir.path().file_name().unwrap().to_str().unwrap();
        let target = format!("{folder}/private.txt");
        create_rar(
            &archive_path,
            &[rar_link("stolen", 0o100777, RAR_REDIR_HARD_LINK, &target)],
        );
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_that!(out_dir.join("stolen")).does_not_exist();
        assert_that!(mode(&outside)).is_equal_to(0o600);
    }

    #[test]
    fn a_rar_file_stored_as_a_copy_gets_the_contents_of_the_original_and_its_own_mode() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[
                rar_file("dir/one.txt", 0o100644, "foo"),
                rar_link("two.txt", 0o104755, RAR_REDIR_FILE_COPY, "dir/one.txt"),
            ],
        );
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_that!(out_dir.join("dir/one.txt")).is_file_with_content("foo");
        assert_that!(out_dir.join("two.txt")).is_file_with_content("foo");
        assert_that!(mode(&out_dir.join("two.txt"))).is_equal_to(0o755 & !current_umask().unwrap());
    }

    #[test]
    fn extracting_a_rar_takes_the_bits_the_umask_forbids_off_files_and_copies() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[
                rar_file("one.sh", 0o100777, "foo"),
                rar_link("two.sh", 0o100777, RAR_REDIR_FILE_COPY, "one.sh"),
            ],
        );
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        let expected = 0o777 & !current_umask().unwrap();
        assert_that!(mode(&out_dir.join("one.sh"))).is_equal_to(expected);
        assert_that!(mode(&out_dir.join("two.sh"))).is_equal_to(expected);
    }

    #[test]
    fn a_rar_copy_of_a_file_outside_the_output_fails_as_an_unsafe_path() {
        // Arrange
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("private.txt"), "secret").unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[rar_link(
                "stolen",
                0o100644,
                RAR_REDIR_FILE_COPY,
                "../private.txt",
            )],
        );
        let out_dir = dir.path().join("out");

        // Act
        let actual = extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL);

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str())
            .is_equal_to("unsafe RAR path '../private.txt': path traversal ('..') is not allowed");
        assert_that!(out_dir.join("stolen")).does_not_exist();
    }

    #[test]
    fn a_rar_copy_of_a_file_the_archive_did_not_extract_fails_even_when_the_output_has_one() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(
            &archive_path,
            &[rar_link(
                "two.txt",
                0o100644,
                RAR_REDIR_FILE_COPY,
                "one.txt",
            )],
        );
        let out_dir = dir.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        fs::write(out_dir.join("one.txt"), "already here").unwrap();

        // Act
        let actual = extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL);

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str()).is_equal_to(
            "RAR could not extract 'two.txt': it is a copy of 'one.txt', which was not extracted",
        );
        assert_that!(out_dir.join("two.txt")).does_not_exist();
    }

    #[test]
    fn extracting_a_rar_drops_setuid_setgid_and_sticky_bits() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("a.rar");
        create_rar(&archive_path, &[rar_file("run.sh", 0o104755, "foo")]);
        let out_dir = dir.path().join("out");

        // Act
        extract_archive(&archive_path, &out_dir, &KEEP_TOP_LEVEL).unwrap();

        // Assert
        assert_that!(mode(&out_dir.join("run.sh"))).is_equal_to(0o755 & !current_umask().unwrap());
    }

    #[test]
    fn a_rar_entry_with_a_unix_symlink_mode_is_a_link() {
        // Act
        let actual = is_rar_link(0o120777);

        // Assert
        assert_that!(actual).is_true();
    }

    #[test]
    fn a_rar_entry_with_the_windows_reparse_point_attribute_is_a_link() {
        // Act
        let actual = is_rar_link(0x420);

        // Assert
        assert_that!(actual).is_true();
    }

    #[test]
    fn a_setgid_file_in_a_rar_is_not_a_link() {
        // Act
        let actual = is_rar_link(0o102755);

        // Assert
        assert_that!(actual).is_false();
    }

    #[test]
    fn a_regular_file_in_a_rar_is_not_a_link() {
        // Act
        let actual = is_rar_link(0o100644);

        // Assert
        assert_that!(actual).is_false();
    }

    #[test]
    fn extracting_a_tar_fails_on_a_path_that_climbs_out_of_the_output() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.tar");
        create_tar_with_raw_name(&archive_path, "../escape.txt");

        // Act
        let actual = extract_archive(&archive_path, &dir.path().join("out"), &KEEP_TOP_LEVEL);

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str())
            .is_equal_to("unsafe TAR path '../escape.txt': path traversal ('..') is not allowed");
        assert_that!(dir.path().join("escape.txt")).does_not_exist();
    }

    #[test]
    fn extracting_a_tar_fails_on_an_absolute_path() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.tar");
        let target = dir.path().join("escape.txt");
        create_tar_with_raw_name(&archive_path, target.to_str().unwrap());

        // Act
        let actual = extract_archive(&archive_path, &dir.path().join("out"), &KEEP_TOP_LEVEL);

        // Assert
        let expected = format!(
            "unsafe TAR path '{}': absolute paths are not allowed",
            target.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
        assert_that!(&target).does_not_exist();
    }

    #[test]
    fn extracting_a_zip_fails_on_a_path_that_climbs_out_of_the_output() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.zip");
        create_zip(&archive_path, &[("../escape.txt", "pwned")]);

        // Act
        let actual = extract_archive(&archive_path, &dir.path().join("out"), &KEEP_TOP_LEVEL);

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str())
            .is_equal_to("unsafe ZIP path '../escape.txt': path traversal ('..') is not allowed");
        assert_that!(dir.path().join("escape.txt")).does_not_exist();
    }

    #[test]
    fn extracting_a_zip_fails_on_an_absolute_path() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.zip");
        let target = dir.path().join("escape.txt");
        create_zip(&archive_path, &[(target.to_str().unwrap(), "pwned")]);

        // Act
        let actual = extract_archive(&archive_path, &dir.path().join("out"), &KEEP_TOP_LEVEL);

        // Assert
        let expected = format!(
            "unsafe ZIP path '{}': absolute paths are not allowed",
            target.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
        assert_that!(&target).does_not_exist();
    }

    const KEEP_TOP_LEVEL: ExtractPrefs = ExtractPrefs {
        strip_top_level_dir: false,
        output_mode: OutputModes::Manual,
    };

    fn assert_only_file_txt_was_extracted(out: &Path) {
        // The directory listing also shows dangling links, which exists() would miss.
        let names: Vec<_> = fs::read_dir(out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_that!(names).is_equal_to(vec!["file.txt".into()]);
        assert_that!(out.join("file.txt")).is_file_with_content("foo");
    }

    fn append_tar_entry(
        builder: &mut tar::Builder<File>,
        name: &str,
        kind: EntryType,
        mode: u32,
        content: &str,
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(content.len() as u64);
        builder
            .append_data(&mut header, name, content.as_bytes())
            .unwrap();
    }

    /// Writes the name's bytes straight into the header: the tar crate refuses unsafe names.
    fn create_tar_with_raw_name(path: &Path, name: &str) {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_mode(0o644);
        header.set_size(5);
        header.set_cksum();
        let mut builder = tar::Builder::new(File::create(path).unwrap());
        builder.append(&header, &b"pwned"[..]).unwrap();
        builder.finish().unwrap();
    }

    /// Overwrites the Unix mode, file type included, of the zip's entry number `index`.
    fn set_zip_mode(path: &Path, index: usize, mode: u32) {
        let mut bytes = fs::read(path).unwrap();
        let (entry, _) = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, window)| window == b"PK\x01\x02")
            .nth(index)
            .unwrap();
        // The external attributes, with the mode in the high 16 bits.
        bytes[entry + 38..entry + 42].copy_from_slice(&(mode << 16).to_le_bytes());
        fs::write(path, bytes).unwrap();
    }

    const RAR_REDIR_SYMLINK: u32 = 1;
    const RAR_REDIR_HARD_LINK: u32 = 4;
    const RAR_REDIR_FILE_COPY: u32 = 5;

    /// A number the way RAR 5 stores it: 7 bits per byte, lowest first.
    fn rar_number(mut value: u32) -> Vec<u8> {
        let mut out = Vec::new();
        while value > 0x7F {
            out.push((value & 0x7F) as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    /// Length and bytes.
    fn rar_field(bytes: &[u8]) -> Vec<u8> {
        [rar_number(bytes.len() as u32), bytes.to_vec()].concat()
    }

    fn rar_header(body: &[u8]) -> Vec<u8> {
        let sized = rar_field(body);
        let mut crc = flate2::Crc::new();
        crc.update(&sized);
        [crc.sum().to_le_bytes().to_vec(), sized].concat()
    }

    fn rar_file(name: &str, mode: u32, content: &str) -> Vec<u8> {
        rar_entry(name, mode, &[], content)
    }

    fn rar_link(name: &str, mode: u32, redirection: u32, target: &str) -> Vec<u8> {
        let record = [
            vec![5],
            rar_number(redirection),
            vec![0],
            rar_field(target.as_bytes()),
        ];
        rar_entry(name, mode, &rar_field(&record.concat()), "")
    }

    fn rar_entry(name: &str, mode: u32, extra: &[u8], content: &str) -> Vec<u8> {
        let size = rar_number(content.len() as u32);
        let header = rar_header(
            &[
                vec![2, 3], // a file header, with an extra area and data
                rar_number(extra.len() as u32),
                size.clone(),
                vec![0], // no time or checksum
                size,
                rar_number(mode),
                vec![0, 1], // stored uncompressed, made on Unix
                rar_field(name.as_bytes()),
                extra.to_vec(),
            ]
            .concat(),
        );
        [header, content.as_bytes().to_vec()].concat()
    }

    /// A minimal RAR 5 archive: nothing but WinRAR's own tool can write one.
    fn create_rar(path: &Path, entries: &[Vec<u8>]) {
        let archive = [
            b"Rar!\x1A\x07\x01\x00".to_vec(),
            rar_header(&[1, 0, 0]),
            entries.concat(),
            rar_header(&[5, 0, 0]),
        ];
        fs::write(path, archive.concat()).unwrap();
    }

    fn create_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        let file_options = SimpleFileOptions::default().unix_permissions(0o644);
        let dir_options = SimpleFileOptions::default().unix_permissions(0o755);

        for (name, content) in entries {
            if name.ends_with('/') {
                archive.add_directory(*name, dir_options).unwrap();
                continue;
            }

            archive.start_file(*name, file_options).unwrap();
            archive.write_all(content.as_bytes()).unwrap();
        }

        archive.finish().unwrap();
    }

    fn create_tar(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut archive = tar::Builder::new(file);

        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_mode(0o644);
            header.set_size(content.len() as u64);
            header.set_cksum();
            archive
                .append(&header, content.as_bytes())
                .expect("append tar entry");
        }

        archive.finish().unwrap();
    }

    fn create_gzip(input_path: &Path, output_path: &Path) {
        let input = fs::read(input_path).unwrap();
        let output = File::create(output_path).unwrap();
        let mut encoder = GzEncoder::new(output, Compression::default());

        encoder.write_all(&input).unwrap();
        encoder.finish().unwrap();
    }
}
