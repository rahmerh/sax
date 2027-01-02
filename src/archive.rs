use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bzip2::Compression as BzCompression;
use bzip2::write::BzEncoder;
use flate2::Compression as GzCompression;
use flate2::write::GzEncoder;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
use thiserror::Error;
use time::{OffsetDateTime, PrimitiveDateTime};
use xz2::write::XzEncoder;
use zip::write::FullFileOptions;
use zstd::stream::write::Encoder as ZstdEncoder;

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
    #[error("{source}; also could not remove the partial archive '{path}': {cleanup}")]
    CleanupFailed {
        source: Box<ArchiveError>,
        path: PathBuf,
        cleanup: io::Error,
    },
    #[error(transparent)]
    PathIo(#[from] PathIoError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("7z archive error: {0}")]
    SevenZip(#[from] sevenz_rust2::Error),
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn create_archive(inputs: Vec<&Path>, out: &Path) -> Result<(), ArchiveError> {
    let mut progress = NoProgress;
    create_archive_with_progress(inputs, out, &mut progress)
}

pub fn create_archive_with_progress(
    inputs: Vec<&Path>,
    out: &Path,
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

    // On failure the file is ours and only partly written; leaving it would block a retry.
    match result {
        Err(err) => match fs::remove_file(out) {
            Ok(()) => Err(err),
            Err(cleanup) => Err(ArchiveError::CleanupFailed {
                source: Box::new(err),
                path: out.to_path_buf(),
                cleanup,
            }),
        },
        ok => ok,
    }
}

/// A directory, file or symlink on its way into the archive.
struct Entry<'a> {
    source: &'a Path,
    /// Its path inside the archive.
    name: &'a Path,
    metadata: &'a fs::Metadata,
}

/// How one format stores the entries [`Walk`] finds.
trait EntryWriter {
    fn store_dir(&mut self, entry: &Entry) -> Result<(), ArchiveError>;

    fn store_file(&mut self, entry: &Entry, contents: &mut dyn Read) -> Result<(), ArchiveError>;

    /// Returns false when the format can't store symlinks.
    fn store_symlink(&mut self, _entry: &Entry) -> Result<bool, ArchiveError> {
        Ok(false)
    }
}

/// Goes through the inputs and hands every entry to the format's [`EntryWriter`].
struct Walk<'a> {
    inputs: &'a [&'a Path],
    progress: &'a mut dyn ProgressReporter,
    archive_id: (u64, u64),
}

impl Walk<'_> {
    fn store_inputs(&mut self, writer: &mut dyn EntryWriter) -> Result<(), ArchiveError> {
        for input in self.inputs {
            self.store(input, &input_name(input)?, writer)?;
        }

        Ok(())
    }

    fn store(
        &mut self,
        source: &Path,
        name: &Path,
        writer: &mut dyn EntryWriter,
    ) -> Result<(), ArchiveError> {
        let metadata = fs::symlink_metadata(source).at(source)?;

        // The archive being written can sit inside an input directory.
        if (metadata.dev(), metadata.ino()) == self.archive_id {
            return Ok(());
        }

        self.progress.set_message(name.display().to_string());

        let entry = Entry {
            source,
            name,
            metadata: &metadata,
        };

        if metadata.is_dir() {
            writer.store_dir(&entry)?;

            for child in fs::read_dir(source).at(source)? {
                let child = child.at(source)?;
                self.store(&child.path(), &name.join(child.file_name()), writer)?;
            }
        } else if metadata.is_file() {
            let file = File::open(source).at(source)?;
            writer.store_file(&entry, &mut ProgressRead::new(file, &mut *self.progress))?;
        } else if !(metadata.is_symlink() && writer.store_symlink(&entry)?) {
            return Err(ArchiveError::UnsupportedInputType {
                path: source.to_path_buf(),
            });
        }

        Ok(())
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
        inputs,
        progress,
        archive_id: (metadata.dev(), metadata.ino()),
    };
    let walk = &mut walk;

    match archive_type {
        ArchiveType::Zip => create_zip(file, walk),
        ArchiveType::Tar => create_tar(file, walk).map(drop),
        ArchiveType::TarGz => {
            let encoder = GzEncoder::new(file, GzCompression::default());
            create_tar(encoder, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarXz => {
            create_tar(XzEncoder::new(file, 6), walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarBz2 => {
            let encoder = BzEncoder::new(file, BzCompression::default());
            create_tar(encoder, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::TarZst => {
            create_tar(ZstdEncoder::new(file, 0)?, walk)?.finish()?;
            Ok(())
        }
        ArchiveType::SevenZip => create_7z(file, walk),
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

fn create_zip(file: File, walk: &mut Walk) -> Result<(), ArchiveError> {
    let mut archive = zip::ZipWriter::new(file);
    walk.store_inputs(&mut archive)?;
    archive.finish()?;
    Ok(())
}

impl EntryWriter for zip::ZipWriter<File> {
    fn store_dir(&mut self, entry: &Entry) -> Result<(), ArchiveError> {
        self.add_directory_from_path(entry.name, zip_options(entry.metadata)?)?;
        Ok(())
    }

    fn store_file(&mut self, entry: &Entry, contents: &mut dyn Read) -> Result<(), ArchiveError> {
        self.start_file_from_path(entry.name, zip_options(entry.metadata)?)?;
        io::copy(contents, self).at(entry.source)?;
        Ok(())
    }
}

/// Compression, mode and modification time for a zip entry.
fn zip_options(metadata: &fs::Metadata) -> Result<FullFileOptions<'static, 'static>, ArchiveError> {
    let mut options = FullFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(metadata.permissions().mode())
        .large_file(metadata.is_file() && metadata.len() >= ZIP64_MIN_BYTES);

    if let Ok(modified) = metadata.modified() {
        // DOS time has no zone (sax writes UTC), so also store the Unix time in the extended
        // timestamp field ("UT"), which unzip, 7-Zip, libarchive and sax read first.
        if let Ok(dos) = {
            let utc = OffsetDateTime::from(modified);
            zip::DateTime::try_from(PrimitiveDateTime::new(utc.date(), utc.time()))
        } {
            options = options.last_modified_time(dos);
        }

        if let Some(seconds) = modified
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| u32::try_from(since.as_secs()).ok())
        {
            let mut field = vec![ZIP_TIMESTAMP_HAS_MTIME];
            field.extend_from_slice(&seconds.to_le_bytes());
            options.add_extra_field(ZIP_EXTENDED_TIMESTAMP, field, false)?;
        }
    }

    Ok(options)
}

fn create_tar<W: Write>(writer: W, walk: &mut Walk) -> Result<W, ArchiveError> {
    let mut archive = tar::Builder::new(writer);
    archive.follow_symlinks(false);
    walk.store_inputs(&mut archive)?;
    Ok(archive.into_inner()?)
}

impl<W: Write> EntryWriter for tar::Builder<W> {
    fn store_dir(&mut self, entry: &Entry) -> Result<(), ArchiveError> {
        self.append_dir(entry.name, entry.source).at(entry.source)?;
        Ok(())
    }

    fn store_file(&mut self, entry: &Entry, contents: &mut dyn Read) -> Result<(), ArchiveError> {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(entry.metadata);
        header.set_path(entry.name)?;
        header.set_cksum();
        self.append(&header, contents).at(entry.source)?;
        Ok(())
    }

    fn store_symlink(&mut self, entry: &Entry) -> Result<bool, ArchiveError> {
        // Stored as a link, not followed (follow_symlinks is off).
        self.append_path_with_name(entry.source, entry.name)
            .at(entry.source)?;
        Ok(true)
    }
}

fn create_7z(file: File, walk: &mut Walk) -> Result<(), ArchiveError> {
    let mut archive = ArchiveWriter::new(file)?;
    walk.store_inputs(&mut archive)?;
    archive.finish()?;
    Ok(())
}

impl EntryWriter for ArchiveWriter<File> {
    fn store_dir(&mut self, entry: &Entry) -> Result<(), ArchiveError> {
        self.push_archive_entry::<&[u8]>(seven_z_entry(entry), None)?;
        Ok(())
    }

    fn store_file(&mut self, entry: &Entry, contents: &mut dyn Read) -> Result<(), ArchiveError> {
        match self.push_archive_entry(seven_z_entry(entry), Some(contents)) {
            Ok(_) => Ok(()),
            Err(sevenz_rust2::Error::Io(err, _)) => Err(err).at(entry.source)?,
            Err(err) => Err(err.into()),
        }
    }
}

/// Times and attributes come from the file. The library stores the Unix mode in the attributes the
/// way p7zip does, so 7-Zip and sax restore it.
fn seven_z_entry(entry: &Entry) -> ArchiveEntry {
    let name = entry.name.to_string_lossy().replace('\\', "/");
    ArchiveEntry::from_path(entry.source, name)
}

/// Files from this size are stored as zip64. Plain zip stops at 4 GiB, compressed size included, and
/// deflate makes data it can't shrink slightly larger, so this stays below that.
const ZIP64_MIN_BYTES: u64 = 4_000_000_000;

/// Zip extra field id for the extended timestamp ("UT"), and its flag for "holds mtime".
const ZIP_EXTENDED_TIMESTAMP: u16 = 0x5455;
const ZIP_TIMESTAMP_HAS_MTIME: u8 = 0x01;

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
    use crate::util::fs::{current_umask, set_permissions};
    use kernal::prelude::*;
    use std::time::Duration;
    use tempfile::TempDir;

    use crate::{
        extract::extract_archive,
        prefs::{ExtractPrefs, OutputModes},
    };

    use super::*;

    #[test]
    fn create_archive_should_return_err_when_trying_to_archive_as_rar() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let inputs = vec![];
        let archive = temp_dir.path().join("out.rar");

        // Act
        let actual = create_archive(inputs, &archive);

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
        let mut progress = RecordingProgress::default();

        // Act
        create_archive_with_progress(vec![input_dir.as_path()], &archive, &mut progress).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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
        create_archive(vec![input.as_path()], &archive).unwrap();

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
            create_archive(vec![input.as_path()], &archive).unwrap();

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
        let actual = create_archive(vec![file.as_path()], &archive);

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
        let actual = create_archive(vec![input.as_path()], &archive);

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
        let actual = create_archive(vec![input.as_path()], &archive);

        // Assert
        let message = actual.unwrap_err().to_string();
        assert_that!(message.as_str()).starts_with(format!("'{}': ", secret.display()).as_str());
    }

    #[test]
    fn creating_an_archive_names_the_file_whose_contents_could_not_be_read() {
        // Opening this file works and reading it fails: nothing is mapped at address 0.
        let unreadable = Path::new("/proc/self/mem");

        for name in ["out.zip", "out.tar", "out.7z"] {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let archive = temp_dir.path().join(name);

            // Act
            let actual = create_archive(vec![unreadable], &archive);

            // Assert
            let message = actual.unwrap_err().to_string();
            assert_that!(message.as_str()).starts_with("'/proc/self/mem': ");
        }
    }

    #[test]
    fn creating_a_zip_or_7z_refuses_symlinks() {
        for name in ["out.zip", "out.7z"] {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let link = temp_dir.path().join("link");
            std::os::unix::fs::symlink("a.txt", &link).unwrap();
            let archive = temp_dir.path().join(name);

            // Act
            let actual = create_archive(vec![link.as_path()], &archive);

            // Assert
            assert_that!(matches!(
                actual,
                Err(ArchiveError::UnsupportedInputType { path }) if path == link
            ))
            .is_true();
        }
    }

    const CREATABLE: [&str; 7] = [
        "out.zip",
        "out.tar",
        "out.tar.gz",
        "out.tar.xz",
        "out.tar.bz2",
        "out.tar.zst",
        "out.7z",
    ];

    fn extract_unstripped(archive: &Path, out: &Path) {
        let prefs = ExtractPrefs {
            strip_top_level_dir: false,
            output_mode: OutputModes::Manual,
        };
        extract_archive(archive, out, &prefs).unwrap();
    }

    #[test]
    fn created_archives_keep_file_and_directory_modes() {
        for name in CREATABLE {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let private = temp_dir.path().join("private");
            fs::create_dir(&private).unwrap();
            fs::write(private.join("run.sh"), "#!/bin/sh").unwrap();
            set_permissions(&private.join("run.sh"), 0o755).unwrap();
            set_permissions(&private, 0o750).unwrap();
            let archive = temp_dir.path().join(name);

            // Act
            create_archive(vec![private.as_path()], &archive).unwrap();

            // Assert
            let out = temp_dir.path().join("extracted");
            extract_unstripped(&archive, &out);
            let mode = |path| fs::metadata(out.join(path)).unwrap().mode() & 0o7777;
            let allowed = !current_umask().unwrap();
            assert_that!((name, mode("private/run.sh"))).is_equal_to((name, 0o755 & allowed));
            assert_that!((name, mode("private"))).is_equal_to((name, 0o750 & allowed));
        }
    }

    #[test]
    fn created_archives_keep_modification_times_to_the_second() {
        // Odd seconds: zip's DOS time has 2-second steps, so only its Unix time can hold them.
        let file_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
        let dir_time = UNIX_EPOCH + Duration::from_secs(1_600_000_001);

        for name in CREATABLE {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let input = temp_dir.path().join("dir");
            fs::create_dir(&input).unwrap();
            let file = File::create(input.join("file.txt")).unwrap();
            file.set_modified(file_time).unwrap();
            File::open(&input).unwrap().set_modified(dir_time).unwrap();
            let archive = temp_dir.path().join(name);

            // Act
            create_archive(vec![input.as_path()], &archive).unwrap();

            // Assert
            let out = temp_dir.path().join("extracted");
            extract_unstripped(&archive, &out);
            let modified = |path| fs::metadata(out.join(path)).unwrap().modified().unwrap();
            assert_that!((name, modified("dir/file.txt"))).is_equal_to((name, file_time));
            assert_that!((name, modified("dir"))).is_equal_to((name, dir_time));
        }
    }

    #[test]
    fn a_created_zip_holds_the_exact_unix_time_for_other_tools() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("file.txt");
        let file = File::create(&input).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_001))
            .unwrap();
        let archive = temp_dir.path().join("out.zip");

        // Act
        create_archive(vec![input.as_path()], &archive).unwrap();

        // Assert: field "UT", 5 bytes long, flag 1 (holds mtime), then the time.
        let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let entry = zip.by_index(0).unwrap();
        let mut expected = b"UT\x05\x00\x01".to_vec();
        expected.extend_from_slice(&1_700_000_001_u32.to_le_bytes());
        assert_that!(entry.extra_data().unwrap().to_vec()).is_equal_to(expected);
    }

    #[test]
    fn a_file_near_4_gib_gets_a_zip64_entry() {
        // Compressing that much takes over a minute in a debug build, so this only starts the entry.
        for (size, version_needed) in [(3_999_999_999, 20), (4_000_000_000, 45), (1 << 33, 45)] {
            // Arrange: sparse, so it takes no disk space.
            let temp_dir = TempDir::new().unwrap();
            let input = File::create(temp_dir.path().join("big.bin")).unwrap();
            input.set_len(size).unwrap();
            let mut archive = zip::ZipWriter::new(io::Cursor::new(Vec::new()));

            // Act
            let options = zip_options(&input.metadata().unwrap()).unwrap();
            archive.start_file("big.bin", options).unwrap();

            // Assert: bytes 4 and 5 of the local header are the version needed, 4.5 for zip64.
            let bytes = archive.finish().unwrap().into_inner();
            assert_that!(u16::from_le_bytes([bytes[4], bytes[5]])).is_equal_to(version_needed);
        }
    }

    #[test]
    fn a_created_7z_holds_modes_the_way_p7zip_writes_them() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("bin");
        fs::create_dir(&input).unwrap();
        fs::write(input.join("run.sh"), "#!/bin/sh").unwrap();
        set_permissions(&input.join("run.sh"), 0o755).unwrap();
        set_permissions(&input, 0o750).unwrap();
        let archive = temp_dir.path().join("out.7z");

        // Act
        create_archive(vec![input.as_path()], &archive).unwrap();

        // Assert
        let reader =
            sevenz_rust2::ArchiveReader::open(&archive, sevenz_rust2::Password::empty()).unwrap();
        let mut attributes: Vec<_> = reader
            .archive()
            .files
            .iter()
            .map(|entry| (entry.name(), entry.windows_attributes()))
            .collect();
        attributes.sort_unstable();
        assert_that!(attributes)
            .is_equal_to(vec![("bin", 0x41E8_8010), ("bin/run.sh", 0x81ED_8020)]);
    }

    #[test]
    fn several_inputs_each_go_in_at_the_archive_root_under_their_own_name() {
        for name in CREATABLE {
            // Arrange
            let temp_dir = TempDir::new().unwrap();
            let file = temp_dir.path().join("somewhere/file.txt");
            let dir = temp_dir.path().join("elsewhere/dir");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::create_dir_all(dir.join("nested")).unwrap();
            fs::write(&file, "foo").unwrap();
            fs::write(dir.join("nested/inner.txt"), "bar").unwrap();
            let archive = temp_dir.path().join(name);

            // Act
            create_archive(vec![file.as_path(), dir.as_path()], &archive).unwrap();

            // Assert
            let out = temp_dir.path().join("extracted");
            extract_unstripped(&archive, &out);
            assert_that!(fs::read_dir(&out).unwrap().count()).is_equal_to(2);
            assert_that!(out.join("file.txt")).is_file_with_content("foo");
            assert_that!(out.join("dir/nested/inner.txt")).is_file_with_content("bar");
        }
    }

    #[test]
    fn create_archive_should_create_tar_gz() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let file = temp_dir.path().join("file.txt");
        fs::write(&file, "foo").unwrap();

        let archive = temp_dir.path().join("out.tar.gz");

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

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

        // Act
        create_archive(vec![file.as_path()], &archive).unwrap();

        // Assert
        assert_that!(&archive).exists();
    }
}
