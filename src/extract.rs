use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use tar::EntryType;
use thiserror::Error;
use time::PrimitiveDateTime;
use xz2::read::XzDecoder;
use zip::extra_fields::ExtraField;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::archive::SEVEN_Z_UNIX_EXTENSION;
use crate::prefs::ExtractPrefs;
use crate::progress::{NoProgress, ProgressRead, ProgressReporter};
use crate::util::fs::{
    ArchiveType, DetectArchiveTypeError, IoResultExt, PathIoError, UnsafePathError,
    available_space, create_dir_no_follow, detect_archive_type, move_dir_contents,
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
    #[error(transparent)]
    PathIo(#[from] PathIoError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("7z archive error: {0}")]
    SevenZip(#[from] sevenz_rust::Error),
    #[error("RAR archive error: {0}")]
    Rar(#[from] unrar_ng::error::UnrarError),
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

/// Mode and modification time an archive stores for an entry, when it stores them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Meta {
    mode: Option<u32>,
    modified: Option<SystemTime>,
}

/// Directory metadata, relative to the extraction root. It is applied last, deepest first, so a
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
/// modes and times.
struct Sink<'a> {
    root: PathBuf,
    format: &'static str,
    progress: &'a mut dyn ProgressReporter,
    /// Free bytes left on `root`'s file system, counting down as entries are written.
    space_left: u64,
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
            let relative = path.strip_prefix(&self.root).unwrap_or(path);
            self.dirs.push((relative.to_path_buf(), meta));
        }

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

        set_permissions(path, meta.mode.unwrap_or(0o644)).at(path)?;
        Ok(())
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
        ArchiveType::SevenZip => extract_7z(path, out, progress),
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
        } else if entry.is_file() {
            sink.progress.set_message(name);
            let declared = entry.size();
            sink.file(&out_path, declared, &mut entry, meta)?;
        }
    }

    Ok(sink.dirs)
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

        if entry.is_file() {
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

fn extract_7z(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError> {
    progress.start("Extracting", None);
    let mut sink = Sink::new(out, "7z", progress)?;
    let mut failed = None;

    // sevenz-rust joins entry names onto `out` unchecked (the ignored last argument), so every
    // entry goes through the sink instead.
    sevenz_rust::decompress_file_with_extract_fn(path, out, |entry, reader, _| {
        let step = (|| {
            let dest = match sink.path(Path::new(entry.name())) {
                Ok(dest) => dest,
                // An unnamed directory entry is the archive root, which `out` already is.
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
            } else {
                sink.progress.set_message(entry.name().to_string());
                sink.file(&dest, entry.size(), reader, meta)
            }
        })();

        match step {
            Ok(()) => Ok(true),
            Err(err) => {
                failed = Some(err);
                Ok(false)
            }
        }
    })?;

    match failed {
        Some(err) => Err(err),
        None => Ok(sink.dirs),
    }
}

/// Unix file-type bits in a RAR entry's attributes, and the value meaning "symlink".
const RAR_UNIX_TYPE_MASK: u32 = 0o170000;
const RAR_UNIX_SYMLINK: u32 = 0o120000;
/// Windows attribute for a reparse point (how RAR made on Windows marks links).
const RAR_WINDOWS_REPARSE_POINT: u32 = 0x400;

fn extract_rar(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirMeta, ExtractError> {
    progress.start("Extracting", None);
    let mut sink = Sink::new(out, "RAR", progress)?;
    let mut archive = unrar_ng::Archive::new(path).open_for_processing()?;

    // Entry by entry, so sax picks each destination itself instead of trusting unrar's paths.
    while let Some(header) = archive.read_header()? {
        let entry = header.entry();
        let name = entry.filename.clone();
        let is_link = entry.file_attr & RAR_UNIX_TYPE_MASK == RAR_UNIX_SYMLINK
            || entry.file_attr & RAR_WINDOWS_REPARSE_POINT != 0;

        if is_link {
            archive = header.skip()?;
            continue;
        }

        let dest = sink.path(&name)?;

        if entry.is_directory() {
            sink.dir(&dest, Meta::default())?;
            archive = header.skip()?;
            continue;
        }

        let size = entry.unpacked_size;
        sink.reserve(&dest, size)?;
        prepare_file_path(&sink.root, &dest).at(&dest)?;
        sink.progress.set_message(name.display().to_string());

        // unrar writes the file and restores its own time and mode.
        archive = header
            .extract_to(&dest)
            .map_err(|source| ExtractError::RarEntry { path: name, source })?;
        sink.progress.inc(size);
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
    use std::io::Write;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn sink_file_should_write_contents_restore_mode_and_time_and_report_bytes() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let mut progress = RecordingProgress::default();
        let mut sink = Sink::new(temp_dir.path(), "TEST", &mut progress).unwrap();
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
        assert_that!(metadata.permissions().mode() & 0o777).is_equal_to(0o755);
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

    #[test]
    fn extract_archive_should_reject_7z_entry_escaping_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("evil.7z");
        let out_dir = dir.path().join("out");

        let mut writer = sevenz_rust::SevenZWriter::create(&archive_path).unwrap();
        let mut entry = sevenz_rust::SevenZArchiveEntry::new();
        entry.name = "../escape.txt".to_string();
        entry.has_stream = true;
        writer
            .push_archive_entry(entry, Some(&b"pwned"[..]))
            .unwrap();
        writer.finish().unwrap();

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
        let input_dir = dir.path().join("input");
        let nested_dir = input_dir.join("nested");
        let archive_path = dir.path().join("a.7z");
        let out_dir = dir.path().join("out");

        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(input_dir.join("root.txt"), "hello").unwrap();
        fs::write(nested_dir.join("inner.txt"), "world").unwrap();

        sevenz_rust::compress_to_path(&input_dir, &archive_path).unwrap();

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
    fn extract_archive_should_extract_rar_into_output_directory() {
        // Arrange
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("test.part01.rar");
        let out_dir = dir.path().join("out");

        create_fixture_archive(&archive_path, TEST_RAR_PART_1);
        create_fixture_archive(&dir.path().join("test.part02.rar"), TEST_RAR_PART_2);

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

    fn dir_mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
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
            assert_that!(dir_mode(&locked)).is_equal_to(0o555);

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

    fn create_fixture_archive(path: &Path, encoded: &str) {
        fs::write(path, decode_base64(encoded)).unwrap();
    }

    fn decode_base64(input: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buffer = 0u32;
        let mut bits = 0u8;

        for byte in input.bytes() {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                b'\n' | b'\r' | b'\t' | b' ' => continue,
                other => panic!("invalid base64 byte {other}"),
            } as u32;

            buffer = (buffer << 6) | value;
            bits += 6;

            if bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
                buffer &= (1 << bits) - 1;
            }
        }

        out
    }

    const TEST_RAR_PART_1: &str = "UmFyIRoHAQBt4SgnCwEFBwEGAQGAgIAAEP5UsygCEwvhhgAEv8UApIMC4JlDmoADAQh0ZXN0LnR4dAoDEyO9GGi6v4cPz7QlBEVUMzUFU/JQNHL7mGuFIr5z/J6B4bcvXfL11LjidU6p04HF6D3xMapGjQBCKOxFtYcNiyPkggDd6gOAjCMD/5QACQANA/frHrT1r6z629b+uPXPrr1jyJ3Fx3Gx3Hx3Ix3Jx3Kxx+bmdzdJp5RtpNJpNJpNJpNZrNfPaW1ms1ms1mszMzMz5yLZmZmZmZtNptNpt588ttNptNpvN5vN5vN/PrbbzebzicTicTicTjzpluJxOZzOZzOZzOZz52u3M6nU6nU6nU6nU6nXgL7BnvsG++w899hHvsKe+wn32HvvsK++wt782/0bXeDjwc+D94OvB/8Hfg87Hvc7zb6TSaTSaTSaTSaTWazWazWazWazWazMzMzMzMzMzMzM2m02m02m36/jzH6fj57+I+n9jaf8f2/p5j+//juvx83/+x/K7g/r/v7r/pp/T/jDv+/PW/fbg+Ly9rzeMC+MDeMD+MEeME+MHvGCvGD/jBf1gz6wb4w8+sI+sKfWE/WHv1hX6wt9YX+sMeMM97r7QxMTExMTExMTE0mk0mk0mk0mk0mk1ms1ms1ms1ms1mszMzMzMzMzMzMzNptNptNptNptNptN5vN5vN5vN5vN5vOJxOJxOJxOJxOJxOZzOZzOZzOZzOZzOp1Op1Op1Op1Op5fOJiYmJiYmJiYn+vwF13j7QxMTExMTExMTy+cTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTE7yBBiIECBAgQIECBAgQIECBAgQIFdp8Wutda611rrXWutdYECBAgRpBGk0mk0mk0hpECBAgQIECBAgQIECBAgQIECBAgQIECBAgQIECBAgV2vxa611rrXWutda611gRiCBAg1iBAgQI1msFbzLPx9oazWazWeXygQIECBAgQIECBAgQIECBAgQIECBAgQIECBXZ+LXWutda611rrXWusCBAgQIECBAgQIECBAjMzMwRmZmZmGYgQIECBAgQIECBAgQIECBAgQIECBArtvi11rrXWutda611rrAgRiCBBtECBAgQIECBAgQIECBG02m02m0NvL52m07y+0BAgQIECBAgQIECBAgQIECBArt/i11rrXWutda611rrAgQIECBAgQIECBAgQIECBAgQIECBAgQIItHUSYDBQQBAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";

    const TEST_RAR_PART_2: &str = "UmFyIRoHAQCpwsTKDAEFBwMBBgEBgICAAKB9hWAoAgsLyIEABL/FAKSDApFhDOCAAwEIdGVzdC50eHQKAxMjvRhour+HD0G8QbxAgQIECBAgQIECBAgV3Hxa611rrXWutda611gQIEYgg4iBAgQIECBAgQIECBAgQIECBAgQIECBAgQI45+5faHM8vlAgQIOIgQIECu5+LXWutda611rrXWusCBAgQIECBAgQIECBAgQIECBAgQIECBAgQIECBAgQIECBAg5nfgfmBAgQdRXWutda611rrXWusCBAgRiHUQIECBAgQIECBAgQIECBAgQIECBAgQIECBAgQIECDqdTqdTqdTqdTqdTrr5dvOWHXdWUQMFBAA=";
}
