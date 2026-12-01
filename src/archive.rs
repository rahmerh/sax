use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use bzip2::Compression as BzCompression;
use bzip2::write::BzEncoder;
use flate2::Compression as GzCompression;
use flate2::write::GzEncoder;
use sevenz_rust::{SevenZArchiveEntry, SevenZWriter};
use thiserror::Error;
use xz2::write::XzEncoder;
use zip::write::SimpleFileOptions;
use zstd::stream::write::Encoder as ZstdEncoder;

use crate::config::CreatePrefs;
use crate::progress::{NoProgress, ProgressRead, ProgressReporter};
use crate::util::fs::{
    ArchiveType, DetectArchiveTypeError, IoResultExt, PathIoError, detect_archive_type,
};

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error(transparent)]
    UnsupportedArchiveType(#[from] DetectArchiveTypeError),
    #[error("creating {format} archives is not supported")]
    UnsupportedCreation { format: &'static str },
    #[error("input path has no file name: {path}")]
    MissingInputName { path: PathBuf },
    #[error("unsupported input type: {path}")]
    UnsupportedInputType { path: PathBuf },
    #[error(transparent)]
    PathIo(#[from] PathIoError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("7z archive error: {0}")]
    SevenZip(#[from] sevenz_rust::Error),
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn create_archive(
    inputs: Vec<&Path>,
    out: &Path,
    prefs: &CreatePrefs,
) -> Result<(), ArchiveError> {
    let mut progress = NoProgress;
    create_archive_with_progress(inputs, out, prefs, &mut progress)
}

pub fn create_archive_with_progress(
    inputs: Vec<&Path>,
    out: &Path,
    _prefs: &CreatePrefs,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ArchiveError> {
    let archive_type = detect_archive_type(out)?;

    if archive_type == ArchiveType::Rar {
        return Err(ArchiveError::UnsupportedCreation { format: "RAR" });
    }

    let total = total_input_bytes(&inputs)?;

    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent).at(parent)?;
    }

    // create_new: never overwrite an archive, even one that appeared after the CLI checked.
    let file = File::create_new(out).at(out)?;

    progress.start("Archiving", Some(total));
    let result = write_archive(archive_type, &inputs, file, progress);
    progress.finish();

    if result.is_err() {
        // The file is ours and only partly written; leaving it would block a retry.
        let _ = fs::remove_file(out);
    }

    result
}

/// What every append step needs: where progress goes, and which file is the archive itself.
struct Walk<'a> {
    progress: &'a mut dyn ProgressReporter,
    archive_id: (u64, u64),
}

impl Walk<'_> {
    /// True for the archive being written, which can sit inside an input directory.
    fn is_archive(&self, metadata: &fs::Metadata) -> bool {
        (metadata.dev(), metadata.ino()) == self.archive_id
    }
}

fn write_archive(
    archive_type: ArchiveType,
    inputs: &[&Path],
    file: File,
    progress: &mut dyn ProgressReporter,
) -> Result<(), ArchiveError> {
    let metadata = file.metadata()?;
    let mut walk = Walk {
        progress,
        archive_id: (metadata.dev(), metadata.ino()),
    };
    let walk = &mut walk;

    match archive_type {
        ArchiveType::Zip => create_zip(inputs, file, walk),
        ArchiveType::Tar => create_tar(inputs, file, walk).map(drop),
        ArchiveType::TarGz => {
            let encoder = GzEncoder::new(file, GzCompression::default());
            create_tar(inputs, encoder, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarXz => {
            create_tar(inputs, XzEncoder::new(file, 6), walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarBz2 => {
            let encoder = BzEncoder::new(file, BzCompression::default());
            create_tar(inputs, encoder, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarZst => {
            create_tar(inputs, ZstdEncoder::new(file, 0)?, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::SevenZip => create_7z(inputs, file, walk),
        ArchiveType::Rar => unreachable!("RAR creation was rejected before creating output"),
    }
}

fn total_input_bytes(inputs: &[&Path]) -> Result<u64, ArchiveError> {
    let mut total = 0;

    for input in inputs {
        total += total_path_bytes(input)?;
    }

    Ok(total)
}

/// File bytes under `path`. Symlinks count as 0; whether a format can store them is decided later.
fn total_path_bytes(path: &Path) -> Result<u64, ArchiveError> {
    let metadata = fs::symlink_metadata(path).at(path)?;

    if metadata.is_dir() {
        let mut total = 0;

        for entry in fs::read_dir(path).at(path)? {
            total += total_path_bytes(&entry.at(path)?.path())?;
        }

        Ok(total)
    } else if metadata.is_file() {
        Ok(metadata.len())
    } else if metadata.is_symlink() {
        Ok(0)
    } else {
        Err(ArchiveError::UnsupportedInputType {
            path: path.to_path_buf(),
        })
    }
}

fn create_zip(inputs: &[&Path], file: File, walk: &mut Walk) -> Result<(), ArchiveError> {
    let mut archive = zip::ZipWriter::new(file);

    for input in inputs {
        let name = input_name(input)?;
        append_zip_path(&mut archive, input, &name, walk)?;
    }

    archive.finish()?;
    Ok(())
}

fn append_zip_path(
    archive: &mut zip::ZipWriter<File>,
    source: &Path,
    archive_path: &Path,
    walk: &mut Walk,
) -> Result<(), ArchiveError> {
    let metadata = fs::symlink_metadata(source).at(source)?;

    if walk.is_archive(&metadata) {
        return Ok(());
    }

    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(metadata.permissions().mode());

    walk.progress
        .set_message(archive_path.display().to_string());

    if metadata.is_dir() {
        archive.add_directory_from_path(archive_path, options)?;

        for entry in fs::read_dir(source).at(source)? {
            let entry = entry.at(source)?;
            append_zip_path(
                archive,
                &entry.path(),
                &archive_path.join(entry.file_name()),
                walk,
            )?;
        }
    } else if metadata.is_file() {
        archive.start_file_from_path(archive_path, options)?;
        let mut reader = ProgressRead::new(File::open(source).at(source)?, &mut *walk.progress);
        io::copy(&mut reader, archive).at(source)?;
    } else {
        return Err(ArchiveError::UnsupportedInputType {
            path: source.to_path_buf(),
        });
    }

    Ok(())
}

fn create_tar<W: Write>(inputs: &[&Path], writer: W, walk: &mut Walk) -> Result<W, ArchiveError> {
    let mut archive = tar::Builder::new(writer);
    archive.follow_symlinks(false);

    for input in inputs {
        let name = input_name(input)?;
        append_tar_path(&mut archive, input, &name, walk)?;
    }

    Ok(archive.into_inner()?)
}

fn append_tar_path<W: Write>(
    archive: &mut tar::Builder<W>,
    source: &Path,
    archive_path: &Path,
    walk: &mut Walk,
) -> Result<(), ArchiveError> {
    let metadata = fs::symlink_metadata(source).at(source)?;

    if walk.is_archive(&metadata) {
        return Ok(());
    }

    walk.progress
        .set_message(archive_path.display().to_string());

    if metadata.is_dir() {
        archive.append_dir(archive_path, source).at(source)?;

        for entry in fs::read_dir(source).at(source)? {
            let entry = entry.at(source)?;
            append_tar_path(
                archive,
                &entry.path(),
                &archive_path.join(entry.file_name()),
                walk,
            )?;
        }
    } else if metadata.is_file() {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&metadata);
        header.set_path(archive_path)?;
        header.set_cksum();

        let mut reader = ProgressRead::new(File::open(source).at(source)?, &mut *walk.progress);
        archive.append(&header, &mut reader).at(source)?;
    } else if metadata.is_symlink() {
        // Stored as a link, not followed (follow_symlinks is off).
        archive
            .append_path_with_name(source, archive_path)
            .at(source)?;
    } else {
        return Err(ArchiveError::UnsupportedInputType {
            path: source.to_path_buf(),
        });
    }

    Ok(())
}

fn create_7z(inputs: &[&Path], file: File, walk: &mut Walk) -> Result<(), ArchiveError> {
    let mut archive = SevenZWriter::new(file)?;

    for input in inputs {
        let name = input_name(input)?;
        append_7z_path(&mut archive, input, &name, walk)?;
    }

    archive.finish()?;
    Ok(())
}

fn append_7z_path(
    archive: &mut SevenZWriter<File>,
    source: &Path,
    archive_path: &Path,
    walk: &mut Walk,
) -> Result<(), ArchiveError> {
    let metadata = fs::symlink_metadata(source).at(source)?;

    if walk.is_archive(&metadata) {
        return Ok(());
    }

    let name = archive_path.to_string_lossy().replace('\\', "/");
    let entry = SevenZArchiveEntry::from_path(source, name);

    walk.progress
        .set_message(archive_path.display().to_string());

    if metadata.is_dir() {
        archive.push_archive_entry::<&[u8]>(entry, None)?;

        for child in fs::read_dir(source).at(source)? {
            let child = child.at(source)?;
            append_7z_path(
                archive,
                &child.path(),
                &archive_path.join(child.file_name()),
                walk,
            )?;
        }
    } else if metadata.is_file() {
        let reader = ProgressRead::new(File::open(source).at(source)?, &mut *walk.progress);
        archive.push_archive_entry(entry, Some(reader))?;
    } else {
        return Err(ArchiveError::UnsupportedInputType {
            path: source.to_path_buf(),
        });
    }

    Ok(())
}

fn input_name(path: &Path) -> Result<PathBuf, ArchiveError> {
    path.file_name()
        .map(PathBuf::from)
        .ok_or_else(|| ArchiveError::MissingInputName {
            path: path.to_path_buf(),
        })
}

#[cfg(test)]
mod tests {
    use crate::progress::RecordingProgress;
    use kernal::prelude::*;
    use tempfile::TempDir;

    use crate::{
        config::{ExtractPrefs, OutputModes},
        extract::extract_archive,
    };

    use super::*;

    #[test]
    fn create_archive_should_return_err_when_trying_to_archive_as_rar() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let inputs = vec![];
        let archive = temp_dir.path().join("out.rar");
        let prefs = CreatePrefs {};

        // Act
        let actual = create_archive(inputs, &archive, &prefs);

        // Assert
        assert_that!(&actual).is_err();
        assert_that!(matches!(
            actual.unwrap_err(),
            ArchiveError::UnsupportedCreation { format: "RAR" }
        ))
        .is_true();
    }

    #[test]
    fn create_archive_with_progress_should_report_input_bytes() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input_dir = temp_dir.path().join("input");
        let nested_dir = input_dir.join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(input_dir.join("root.txt"), "foo").unwrap();
        fs::write(nested_dir.join("inner.txt"), "hello").unwrap();

        let archive = temp_dir.path().join("out.zip");
        let prefs = CreatePrefs {};
        let mut progress = RecordingProgress::default();

        // Act
        create_archive_with_progress(vec![input_dir.as_path()], &archive, &prefs, &mut progress)
            .unwrap();

        // Assert
        assert_that!(progress.started).is_equal_to(Some(("Archiving", Some(8))));
        assert_that!(progress.bytes).is_equal_to(8);
        assert_that!(progress.finished).is_true();
    }

    #[test]
    fn create_archive_should_create_zip() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.zip");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted_dir = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted_dir.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_tar() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted_dir = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted_dir.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_store_symlinks_in_tar_as_links() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("dir");
        fs::create_dir(&input).unwrap();
        fs::write(input.join("a.txt"), "foo").unwrap();
        std::os::unix::fs::symlink("a.txt", input.join("link")).unwrap();
        let archive = temp_dir.path().join("out.tar");

        // Act
        create_archive(vec![input.as_path()], &archive, &CreatePrefs {}).unwrap();

        // Assert
        let mut tar = tar::Archive::new(File::open(&archive).unwrap());
        let link = tar
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().unwrap() == Path::new("dir/link"))
            .unwrap();
        assert_that!(link.header().entry_type()).is_equal_to(tar::EntryType::Symlink);
        assert_that!(link.link_name().unwrap().unwrap().into_owned())
            .is_equal_to(PathBuf::from("a.txt"));
    }

    #[test]
    fn create_archive_should_leave_out_the_archive_when_it_is_inside_an_input() {
        for name in ["out.zip", "out.tar", "out.7z"] {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let input = temp_dir.path().join("dir");
            fs::create_dir(&input).unwrap();
            fs::write(input.join("a.txt"), "foo").unwrap();
            let archive = input.join(name);

            // Act
            create_archive(vec![input.as_path()], &archive, &CreatePrefs {}).unwrap();

            // Assert
            let extracted_dir = temp_dir.path().join("extracted");
            extract_archive(
                &archive,
                &extracted_dir,
                &ExtractPrefs {
                    strip_top_level_dir: false,
                    output_mode: OutputModes::Manual,
                },
            )
            .unwrap();
            assert_that!(extracted_dir.join("dir/a.txt")).is_file_with_content("foo");
            assert_that!(extracted_dir.join("dir").join(name).exists()).is_false();
        }
    }

    #[test]
    fn create_archive_should_not_overwrite_an_existing_archive() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();
        let archive = temp_dir.path().join("out.zip");
        fs::write(&archive, "keep me").unwrap();

        // Act
        let actual = create_archive(vec![file.as_path()], &archive, &CreatePrefs {});

        // Assert
        assert_that!(actual).is_err();
        assert_that!(&archive).is_file_with_content("keep me");
    }

    #[test]
    fn create_archive_should_remove_the_partial_archive_when_creating_fails() {
        // Arrange: zip can't store symlinks, so this fails after the archive file exists.
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("dir");
        fs::create_dir(&input).unwrap();
        fs::write(input.join("a.txt"), "foo").unwrap();
        std::os::unix::fs::symlink("a.txt", input.join("link")).unwrap();
        let archive = temp_dir.path().join("out.zip");

        // Act
        let actual = create_archive(vec![input.as_path()], &archive, &CreatePrefs {});

        // Assert
        assert_that!(matches!(
            actual,
            Err(ArchiveError::UnsupportedInputType { .. })
        ))
        .is_true();
        assert_that!(archive.exists()).is_false();
    }

    #[test]
    fn create_archive_should_name_the_file_it_could_not_read() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("dir");
        fs::create_dir(&input).unwrap();
        let secret = input.join("secret.txt");
        fs::write(&secret, "foo").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&secret).is_ok() {
            return; // running as root: permissions don't stop it
        }
        let archive = temp_dir.path().join("out.tar");

        // Act
        let actual = create_archive(vec![input.as_path()], &archive, &CreatePrefs {});

        // Assert
        let message = actual.unwrap_err().to_string();
        assert_that!(message.as_str()).starts_with(format!("'{}': ", secret.display()).as_str());
    }

    #[test]
    fn create_archive_should_create_tar_gz() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar.gz");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_tar_xz() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar.xz");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted_dir = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted_dir.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_tar_bz2() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar.bz2");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted_dir = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted_dir,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted_dir.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_tar_zst() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar.zst");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_7z() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.7z");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();

        let extracted = temp_dir.path().join("extracted");
        extract_archive(
            &archive,
            &extracted,
            &ExtractPrefs {
                strip_top_level_dir: false,
                output_mode: OutputModes::Manual,
            },
        )
        .unwrap();

        assert_that!(extracted.join("file.txt")).is_file_with_content("foo");
    }

    #[test]
    fn create_archive_should_create_missing_directories_when_required() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("missing-dir").join("out.zip");

        let prefs = CreatePrefs {};

        // Act
        create_archive(vec![file.as_path()], &archive, &prefs).unwrap();

        // Assert
        assert_that!(&archive).exists();
    }
}
