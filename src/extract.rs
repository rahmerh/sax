use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use tar::EntryType;
use thiserror::Error;
use unrar_ng::ExtractEvent;

use crate::config::ExtractPrefs;
use crate::progress::{NoProgress, ProgressRead, ProgressReporter};
use xz2::read::XzDecoder;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::util::fs::{
    ArchiveType, DetectArchiveTypeError, IoResultExt, PathIoError, UnsafePathError,
    detect_archive_type, move_dir_contents, safe_join, set_permissions, try_get_only_child_dir,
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
    #[error("RAR could not extract '{path}' (unrar error code {code})")]
    RarEntry { path: PathBuf, code: i32 },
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
        let dir_modes = extract_archive_to(path, out, progress)?;
        return apply_dir_modes(out, &dir_modes, Path::new(""));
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
    let cleanup =
        fs::remove_dir_all(&staging_dir).map_err(|source| ExtractError::RemoveStagingDir {
            path: staging_dir.clone(),
            source,
        });

    let (dir_modes, stripped) = staged?;
    cleanup?;

    apply_dir_modes(out, &dir_modes, &stripped)
}

/// Extracts into `staging_dir`, then moves the result into `out`, dropping a single top-level
/// directory. Returns the deferred directory modes and the stripped prefix ("" when none).
fn extract_via_staging(
    path: &Path,
    out: &Path,
    staging_dir: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<(DirModes, PathBuf), ExtractError> {
    let dir_modes = extract_archive_to(path, staging_dir, progress)?;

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

    Ok((dir_modes, stripped))
}

/// Directory modes from the archive, relative to the extraction root. They are applied last, so a
/// read-only directory doesn't stop its own contents from being written or moved.
type DirModes = Vec<(PathBuf, u32)>;

fn apply_dir_modes(out: &Path, dir_modes: &DirModes, stripped: &Path) -> Result<(), ExtractError> {
    // Deepest first, so a read-only parent is set after its children.
    for (relative, mode) in dir_modes.iter().rev() {
        let Ok(rest) = relative.strip_prefix(stripped) else {
            continue;
        };

        // The stripped directory itself is gone; `out` keeps its own mode.
        if rest.as_os_str().is_empty() {
            continue;
        }

        let path = out.join(rest);
        set_permissions(&path, *mode).at(&path)?;
    }

    Ok(())
}

fn extract_archive_to(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirModes, ExtractError> {
    let result = match detect_archive_type(path)? {
        ArchiveType::Zip => extract_zip(path, out, progress).map(|_| DirModes::new()),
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
        ArchiveType::TarZst => extract_tar(
            ZstdDecoder::new(File::open(path).at(path)?).at(path)?,
            out,
            progress,
        ),
        ArchiveType::SevenZip => extract_7z(path, out, progress).map(|_| DirModes::new()),
        ArchiveType::Rar => extract_rar(path, out, progress).map(|_| DirModes::new()),
    };

    progress.finish();
    result
}

fn extract_zip(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ExtractError> {
    let file = File::open(path).at(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let total = zip_total_uncompressed_size(&mut archive)?;

    progress.start("Extracting", Some(total));

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let out_path = safe_join(out, Path::new(entry.name())).map_err(|source| {
            ExtractError::UnsafeArchivePath {
                format: "ZIP",
                path: PathBuf::from(entry.name()),
                source,
            }
        })?;

        if entry.is_dir() {
            fs::create_dir_all(&out_path).at(&out_path)?;
            continue;
        }

        if !entry.is_file() {
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }

        let mode = entry.unix_mode().unwrap_or(0o644);
        progress.set_message(entry.name().to_string());
        write_file_from_reader_with_progress(&out_path, mode, &mut entry, progress)?;
    }

    Ok(())
}

fn zip_total_uncompressed_size<R: Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<u64, ExtractError> {
    let mut total = 0;

    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;

        if entry.is_file() {
            total += entry.size();
        }
    }

    Ok(total)
}

fn extract_tar<R>(
    reader: R,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<DirModes, ExtractError>
where
    R: Read,
{
    let mut archive = tar::Archive::new(reader);
    let mut dir_modes = DirModes::new();
    progress.start("Extracting", None);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_path = entry.path()?.into_owned();
        let out_path =
            safe_join(out, &entry_path).map_err(|source| ExtractError::UnsafeArchivePath {
                format: "TAR",
                path: entry_path.clone(),
                source,
            })?;
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().ok();

        match entry_type {
            EntryType::Directory => {
                fs::create_dir_all(&out_path).at(&out_path)?;

                if let Some(mode) = mode {
                    let relative = out_path.strip_prefix(out).unwrap_or(&out_path);
                    dir_modes.push((relative.to_path_buf(), mode));
                }
            }
            EntryType::Regular => {
                let mode = mode.unwrap_or(0o644);

                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).at(parent)?;
                }

                progress.set_message(entry_path.display().to_string());
                write_file_from_reader_with_progress(&out_path, mode, &mut entry, progress)?;
            }
            _ => {}
        }
    }

    Ok(dir_modes)
}

fn extract_7z(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ExtractError> {
    progress.start("Extracting", None);

    let mut unsafe_path = None;

    sevenz_rust::decompress_file_with_extract_fn(path, out, |entry, reader, _| {
        // The library joins entry names onto `out` unchecked, so build the path ourselves.
        let dest = match safe_join(out, Path::new(entry.name())) {
            Ok(dest) => dest,
            // An unnamed directory entry is the archive root, which `out` already is.
            Err(UnsafePathError::Empty) if entry.is_directory() => return Ok(true),
            Err(source) => {
                unsafe_path = Some(ExtractError::UnsafeArchivePath {
                    format: "7z",
                    path: PathBuf::from(entry.name()),
                    source,
                });
                return Ok(false);
            }
        };

        progress.set_message(entry.name().to_string());

        if entry.is_directory() {
            fs::create_dir_all(&dest).map_err(|e| sevenz_io(e, &dest))?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| sevenz_io(e, parent))?;
            }

            let file = File::create(&dest).map_err(|e| sevenz_io(e, &dest))?;
            let mut reader = ProgressRead::new(reader, progress);
            io::copy(&mut reader, &mut io::BufWriter::new(file))
                .map_err(|e| sevenz_io(e, &dest))?;
        }

        Ok(true)
    })?;

    match unsafe_path {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn extract_rar(
    path: &Path,
    out: &Path,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ExtractError> {
    progress.start("Extracting", None);

    let mut failed = None;

    unrar_ng::Archive::new(path)
        .open_for_processing()?
        .extract_all_with_callback(out, |event| match event {
            ExtractEvent::Start { filename, .. } => {
                progress.set_message(filename.display().to_string());
                true
            }
            ExtractEvent::Ok { size, .. } => {
                progress.inc(size);
                true
            }
            ExtractEvent::Err {
                filename,
                error_code,
            } => {
                // Stop at the first failed file; otherwise unrar carries on and sax reports success.
                failed = Some(ExtractError::RarEntry {
                    path: filename,
                    code: error_code,
                });
                false
            }
            _ => true,
        })?;

    match failed {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn write_file_from_reader_with_progress(
    path: &Path,
    mode: u32,
    reader: &mut dyn Read,
    progress: &mut dyn ProgressReporter,
) -> Result<(), PathIoError> {
    let mut file = File::create(path).at(path)?;
    let mut reader = ProgressRead::new(reader, progress);
    io::copy(&mut reader, &mut file).at(path)?;
    set_permissions(path, mode).at(path)?;
    Ok(())
}

/// A sevenz-rust error for an I/O failure on `path` (its plain `Error::io` drops the path).
fn sevenz_io(source: io::Error, path: &Path) -> sevenz_rust::Error {
    sevenz_rust::Error::FileOpen(source, path.display().to_string())
}

#[cfg(test)]
mod tests {
    use crate::config::OutputModes;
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
    fn write_file_from_reader_with_progress_should_write_contents_and_report_bytes() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("output.txt");
        let mut reader = io::Cursor::new("file contents");
        let mut progress = RecordingProgress::default();

        // Act
        let actual =
            write_file_from_reader_with_progress(&output_path, 0o644, &mut reader, &mut progress);

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(output_path).is_file_with_content("file contents");
        assert_that!(progress.bytes).is_equal_to(13);
    }

    #[test]
    fn write_file_from_reader_with_progress_should_set_permissions_correctly() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("executable");
        let mut reader = io::Cursor::new([]);
        let input = 0o755;

        // Act
        let actual =
            write_file_from_reader_with_progress(&output_path, input, &mut reader, &mut NoProgress);

        // Assert
        assert_that!(actual).is_ok();
        let permissions = fs::metadata(output_path).unwrap().permissions().mode() & 0o777;
        assert_that!(permissions).is_equal_to(input);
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
        let digest = Sha1::digest(&actual);
        assert_that!(format!("{digest:x}"))
            .is_equal_to("4da7f88f69b44a3fdb705667019a65f4c6e058a3".to_owned());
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
