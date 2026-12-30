use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum UnsafePathError {
    #[error("empty paths are not allowed")]
    Empty,
    #[error("absolute paths are not allowed")]
    Absolute,
    #[error("path traversal ('..') is not allowed")]
    Traversal,
}

/// An I/O error with the path it happened on, so the message says which file failed.
#[derive(Debug, Error)]
#[error("'{path}': {source}")]
pub struct PathIoError {
    path: PathBuf,
    #[source]
    source: io::Error,
}

pub trait IoResultExt<T> {
    /// Attaches `path` to the error.
    fn at(self, path: &Path) -> Result<T, PathIoError>;
}

impl<T> IoResultExt<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T, PathIoError> {
        self.map_err(|source| PathIoError {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveType {
    Zip,
    Tar,
    TarGz,
    TarXz,
    TarBz2,
    TarZst,
    SevenZip,
    Rar,
}

const ARCHIVE_SUFFIXES: [(&str, ArchiveType); 12] = [
    (".zip", ArchiveType::Zip),
    (".tar", ArchiveType::Tar),
    (".tar.gz", ArchiveType::TarGz),
    (".tgz", ArchiveType::TarGz),
    (".tar.zst", ArchiveType::TarZst),
    (".tzst", ArchiveType::TarZst),
    (".tar.xz", ArchiveType::TarXz),
    (".txz", ArchiveType::TarXz),
    (".tbz2", ArchiveType::TarBz2),
    (".tar.bz2", ArchiveType::TarBz2),
    (".7z", ArchiveType::SevenZip),
    (".rar", ArchiveType::Rar),
];

#[derive(Debug, Error)]
#[error("unsupported archive type: {path}")]
pub struct DetectArchiveTypeError {
    path: PathBuf,
}

/// Moves everything in `source_dir` into `out`. A directory that already exists in `out` is merged
/// into, entry by entry; anything else already there is replaced.
pub fn move_dir_contents(source_dir: &Path, out: &Path) -> io::Result<()> {
    fs::create_dir_all(out)?;

    for entry in fs::read_dir(source_dir)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = out.join(entry.file_name());

        let source_is_dir = entry.file_type()?.is_dir();
        let target = fs::symlink_metadata(&target_path).ok();

        match target {
            Some(target) if source_is_dir && target.is_dir() => {
                move_dir_contents(&source_path, &target_path)?;
                fs::remove_dir(&source_path)?;
            }
            Some(target) if source_is_dir && target.is_symlink() => {
                // rename can't replace a symlink with a directory; drop the link, never follow it.
                fs::remove_file(&target_path)?;
                fs::rename(&source_path, &target_path)?;
            }
            _ => fs::rename(&source_path, &target_path)?,
        }
    }

    Ok(())
}

/// Creates `dir` and its missing parents below `root`. A symlink on the way is replaced by a real
/// directory, never followed, so nothing ends up outside `root` through a link already there.
pub fn create_dir_no_follow(root: &Path, dir: &Path) -> io::Result<()> {
    let relative = dir.strip_prefix(root).map_err(|_| {
        io::Error::other(format!(
            "'{}' is not inside '{}'",
            dir.display(),
            root.display()
        ))
    })?;

    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);

        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(metadata) if metadata.is_symlink() => {
                fs::remove_file(&current)?;
                fs::create_dir(&current)?;
            }
            // A file in the way: create_dir reports it ("File exists").
            Ok(_) => fs::create_dir(&current)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
            Err(err) => return Err(err),
        }
    }

    Ok(())
}

/// Gets `file` (below `root`) ready to be written fresh: parents as in [`create_dir_no_follow`],
/// and whatever non-directory is already at `file` is removed, so a symlink or hard link there
/// is replaced instead of written through.
pub fn prepare_file_path(root: &Path, file: &Path) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        create_dir_no_follow(root, parent)?;
    }

    if fs::symlink_metadata(file).is_ok_and(|metadata| !metadata.is_dir()) {
        fs::remove_file(file)?;
    }

    Ok(())
}

/// Bytes an unprivileged user can still write on the file system holding `path`.
pub fn available_space(path: &Path) -> io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

/// The path of the only entry in `path` when that entry is a real directory (not a symlink to one).
pub fn try_get_only_child_dir(path: &Path) -> io::Result<Option<PathBuf>> {
    let mut entries = fs::read_dir(path)?;

    let Some(entry) = entries.next().transpose()? else {
        return Ok(None);
    };

    if entries.next().transpose()?.is_some() {
        return Ok(None);
    }

    Ok(entry.file_type()?.is_dir().then(|| entry.path()))
}

pub fn safe_join(base: &Path, rel: &Path) -> Result<PathBuf, UnsafePathError> {
    if rel.as_os_str().is_empty() {
        return Err(UnsafePathError::Empty);
    }

    if rel.is_absolute() {
        return Err(UnsafePathError::Absolute);
    }

    let mut clean = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(UnsafePathError::Traversal),
            Component::RootDir | Component::Prefix(_) => {
                return Err(UnsafePathError::Absolute);
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(UnsafePathError::Empty);
    }

    Ok(base.join(clean))
}

/// The umask of this process, read from `/proc`: the system call can only read it by changing it.
pub fn current_umask() -> io::Result<u32> {
    let status = fs::read_to_string(PROCESS_STATUS)?;

    parse_umask(&status)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "it holds no umask"))
}

pub const PROCESS_STATUS: &str = "/proc/self/status";

fn parse_umask(status: &str) -> Option<u32> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(value.trim(), 8).ok()
}

/// Sets the permission bits of `mode`, never setuid, setgid or sticky. The umask doesn't apply.
pub fn set_permissions(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
}

pub fn detect_archive_type(path: &Path) -> Result<ArchiveType, DetectArchiveTypeError> {
    let lowercase_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_lowercase();

    ARCHIVE_SUFFIXES
        .iter()
        .find(|(suffix, _)| {
            lowercase_name
                .strip_suffix(suffix)
                .is_some_and(|stem| !stem.is_empty())
        })
        .map(|(_, archive_type)| *archive_type)
        .ok_or_else(|| DetectArchiveTypeError {
            path: path.to_path_buf(),
        })
}

pub fn is_archive(path: &Path) -> bool {
    detect_archive_type(path).is_ok()
}

pub fn archive_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let lowercase_name = name.to_lowercase();
    let (suffix, _) = ARCHIVE_SUFFIXES
        .iter()
        .find(|(suffix, _)| lowercase_name.ends_with(suffix))?;
    let stem = name.get(..name.len() - suffix.len())?;

    (!stem.is_empty()).then_some(stem)
}

#[cfg(test)]
mod tests {
    use kernal::prelude::*;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parse_umask_should_read_the_octal_umask_line() {
        // Act
        let actual = parse_umask("Name:\tsax\nUmask:\t0027\nState:\tR (running)\n");

        // Assert
        assert_that!(actual).is_equal_to(Some(0o027));
    }

    #[test]
    fn parse_umask_should_find_nothing_without_a_umask_line() {
        // Act
        let actual = parse_umask("Name:\tsax\nState:\tR (running)\n");

        // Assert
        assert_that!(actual).is_equal_to(None);
    }

    #[test]
    fn move_dir_contents_should_move_content_recursively_when_called() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input_dir = temp_dir.path().join("in");
        let nested_dir = input_dir.join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(nested_dir.join("file.txt"), "foo").unwrap();

        let output_dir = temp_dir.path().join("out");
        fs::create_dir_all(&output_dir).unwrap();

        // Act
        let actual = move_dir_contents(&input_dir, &output_dir);

        // Assert
        assert_that!(actual).is_ok();

        let expected_file = output_dir.join("nested").join("file.txt");

        assert_that!(expected_file).exists();
    }

    #[test]
    fn move_dir_contents_should_create_all_output_dirs_when_they_dont_exist() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input_dir = temp_dir.path().join("in");
        let nested_dir = input_dir.join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(nested_dir.join("file.txt"), "foo").unwrap();

        let output_dir = temp_dir.path().join("out");

        // Act
        let actual = move_dir_contents(&input_dir, &output_dir);

        // Assert
        assert_that!(actual).is_ok();

        let expected_file = output_dir.join("nested").join("file.txt");

        assert_that!(expected_file).exists();
    }

    #[test]
    fn move_dir_contents_should_merge_into_existing_dirs_and_replace_files() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input_dir = temp_dir.path().join("in");
        fs::create_dir_all(input_dir.join("nested")).unwrap();
        fs::write(input_dir.join("nested/new.txt"), "new").unwrap();
        fs::write(input_dir.join("nested/same.txt"), "updated").unwrap();

        let output_dir = temp_dir.path().join("out");
        fs::create_dir_all(output_dir.join("nested")).unwrap();
        fs::write(output_dir.join("nested/old.txt"), "old").unwrap();
        fs::write(output_dir.join("nested/same.txt"), "stale").unwrap();

        // Act
        let actual = move_dir_contents(&input_dir, &output_dir);

        // Assert
        assert_that!(actual).is_ok();
        assert_that!(output_dir.join("nested/new.txt")).is_file_with_content("new");
        assert_that!(output_dir.join("nested/old.txt")).is_file_with_content("old");
        assert_that!(output_dir.join("nested/same.txt")).is_file_with_content("updated");
        assert_that!(input_dir.join("nested").exists()).is_false();
    }

    #[test]
    fn move_dir_contents_should_not_merge_through_a_symlinked_dir() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();

        let input_dir = temp_dir.path().join("in");
        fs::create_dir_all(input_dir.join("nested")).unwrap();
        fs::write(input_dir.join("nested/file.txt"), "foo").unwrap();

        let output_dir = temp_dir.path().join("out");
        fs::create_dir_all(&output_dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, output_dir.join("nested")).unwrap();

        // Act
        let actual = move_dir_contents(&input_dir, &output_dir);

        // Assert: the link is replaced by the real directory; nothing lands in its target.
        assert_that!(actual).is_ok();
        assert_that!(output_dir.join("nested/file.txt")).is_file_with_content("foo");
        assert_that!(elsewhere.join("file.txt").exists()).is_false();
    }

    #[test]
    fn try_get_only_child_dir_should_return_none_when_only_entry_is_a_symlink_to_a_dir() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let input_dir = temp_dir.path().join("in");
        fs::create_dir_all(&input_dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, input_dir.join("link")).unwrap();

        // Act
        let actual = try_get_only_child_dir(&input_dir).unwrap();

        // Assert
        assert_that!(actual).is_none();
    }

    #[test]
    fn try_get_only_child_dir_should_return_none_when_no_dirs_in_input() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        // Act
        let actual = try_get_only_child_dir(temp_dir.path());

        // Assert
        assert_that!(&actual).is_ok();

        let actual_value = actual.unwrap();

        assert_that!(&actual_value).is_none();
    }

    #[test]
    fn try_get_only_child_dir_should_return_none_when_more_than_one_dirs_in_input() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        fs::create_dir_all(temp_dir.path().join("dir1")).unwrap();
        fs::create_dir_all(temp_dir.path().join("dir2")).unwrap();

        // Act
        let actual = try_get_only_child_dir(temp_dir.path());

        // Assert
        assert_that!(&actual).is_ok();

        let actual_value = actual.unwrap();

        assert_that!(&actual_value).is_none();
    }

    #[test]
    fn try_get_only_child_dir_should_return_none_when_only_entry_is_a_file() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("test.txt"), "content").unwrap();

        // Act
        let actual = try_get_only_child_dir(temp_dir.path());

        // Assert
        assert_that!(&actual).is_ok();
        assert_that!(&actual.unwrap()).is_none();
    }

    #[test]
    fn try_get_only_child_dir_should_return_single_entry_path_when_only_one_dir_in_input() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let single_entry = temp_dir.path().join("dir");
        fs::create_dir_all(&single_entry).unwrap();

        // Act
        let actual = try_get_only_child_dir(temp_dir.path());

        // Assert
        assert_that!(&actual).is_ok();

        let actual_value = actual.unwrap();

        assert_that!(&actual_value).is_some();

        let actual_path = actual_value.unwrap();

        assert_that!(&actual_path).is_equal_to(&single_entry);
    }

    #[test]
    fn safe_join_should_return_unsafe_path_error_when_empty_path_given() {
        // Arrange
        let base = PathBuf::from("/tmp");
        let empty = PathBuf::from("");

        // Act
        let actual = safe_join(&base, &empty);

        // Assert
        assert_that!(matches!(actual.unwrap_err(), UnsafePathError::Empty)).is_true();
    }

    #[test]
    fn safe_join_should_return_unsafe_path_error_when_absolute_path_given() {
        // Arrange
        let base = PathBuf::from("/tmp");
        let empty = PathBuf::from("/absolute");

        // Act
        let actual = safe_join(&base, &empty);

        // Assert
        assert_that!(matches!(actual.unwrap_err(), UnsafePathError::Absolute)).is_true();
    }

    #[test]
    fn safe_join_should_return_unsafe_path_error_when_nested_traversel_path_given() {
        // Arrange
        let base = PathBuf::from("/tmp");
        let empty = PathBuf::from("nested/../../escape");

        // Act
        let actual = safe_join(&base, &empty);

        // Assert
        assert_that!(matches!(actual.unwrap_err(), UnsafePathError::Traversal)).is_true();
    }

    #[test]
    fn safe_join_should_join_two_paths_when_relative_path_given() {
        // Arrange
        let base = PathBuf::from("/tmp");
        let empty = PathBuf::from("foo/bar");

        // Act
        let actual = safe_join(&base, &empty).unwrap();

        // Assert
        assert_that!(actual).is_equal_to(PathBuf::from("/tmp/foo/bar"));
    }

    #[test]
    fn detect_archive_type_should_return_err_when_file_is_not_an_archive() {
        // Arrange
        let input = PathBuf::from("file.txt");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(&actual).is_err();
        assert_that!(matches!(
            actual.unwrap_err(),
            DetectArchiveTypeError { path: _ }
        ))
        .is_true();
    }

    #[test]
    fn detect_archive_type_should_return_err_when_file_contains_archive_extension_in_name() {
        // Arrange
        let input = PathBuf::from("zip.txt");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(&actual).is_err();
        assert_that!(matches!(
            actual.unwrap_err(),
            DetectArchiveTypeError { path: _ }
        ))
        .is_true();
    }

    #[test]
    fn detect_archive_type_should_detect_zip_extension() {
        // Arrange
        let input = PathBuf::from("archive.zip");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::Zip);
    }

    #[test]
    fn detect_archive_type_should_detect_tar_extension() {
        // Arrange
        let input = PathBuf::from("archive.tar");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::Tar);
    }

    #[test]
    fn detect_archive_type_should_detect_tar_gz_extension() {
        // Arrange
        let input = PathBuf::from("archive.tar.gz");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarGz);
    }

    #[test]
    fn detect_archive_type_should_detect_tgz_extension() {
        // Arrange
        let input = PathBuf::from("archive.tgz");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarGz);
    }

    #[test]
    fn detect_archive_type_should_detect_tar_zst_extension() {
        // Arrange
        let input = PathBuf::from("archive.tar.zst");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarZst);
    }

    #[test]
    fn detect_archive_type_should_detect_tzst_extension() {
        // Arrange
        let input = PathBuf::from("archive.tzst");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarZst);
    }

    #[test]
    fn detect_archive_type_should_detect_tar_xz_extension() {
        // Arrange
        let input = PathBuf::from("archive.tar.xz");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarXz);
    }

    #[test]
    fn detect_archive_type_should_detect_txz_extension() {
        // Arrange
        let input = PathBuf::from("archive.txz");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarXz);
    }

    #[test]
    fn detect_archive_type_should_detect_tbz2_extension() {
        // Arrange
        let input = PathBuf::from("archive.tbz2");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarBz2);
    }

    #[test]
    fn detect_archive_type_should_detect_tar_bz2_extension() {
        // Arrange
        let input = PathBuf::from("archive.tar.bz2");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarBz2);
    }

    #[test]
    fn detect_archive_type_should_detect_7z_extension() {
        // Arrange
        let input = PathBuf::from("archive.7z");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::SevenZip);
    }

    #[test]
    fn detect_archive_type_should_detect_rar_extension() {
        // Arrange
        let input = PathBuf::from("archive.rar");

        // Act
        let actual = detect_archive_type(&input);

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::Rar);
    }

    #[test]
    fn is_archive_should_return_false_when_input_is_not_archive() {
        // Arrange
        let input = PathBuf::from("file.txt");

        // Act
        let actual = is_archive(&input);

        // Assert
        assert_that!(actual).is_false();
    }

    #[test]
    fn is_archive_should_return_true_when_input_is_archive() {
        // Arrange
        let input = PathBuf::from("archive.zip");

        // Act
        let actual = is_archive(&input);

        // Assert
        assert_that!(actual).is_true();
    }

    #[test]
    fn archive_stem_should_return_none_when_normal_file_given() {
        // Arrange
        let input = PathBuf::from("file.txt");

        // Act
        let actual = archive_stem(&input);

        // Assert
        assert_that!(actual).is_none();
    }

    #[test]
    fn archive_stem_should_return_file_name_when_archive_given() {
        // Arrange
        let input = PathBuf::from("file.tar.gz");

        // Act
        let actual = archive_stem(&input);

        // Assert
        assert_that!(actual).to_value().is_equal_to("file");
    }

    #[test]
    fn an_upper_case_suffix_is_still_an_archive() {
        // Act
        let actual = detect_archive_type(Path::new("Foo.TAR.GZ"));

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(ArchiveType::TarGz);
    }

    #[test]
    fn the_stem_drops_an_upper_case_suffix_and_keeps_its_own_case() {
        // Act
        let actual = archive_stem(Path::new("Foo.TAR.GZ"));

        // Assert
        assert_that!(actual).to_value().is_equal_to("Foo");
    }

    #[test]
    fn a_name_that_is_only_a_suffix_is_not_an_archive() {
        // Act
        let actual = is_archive(Path::new(".zip"));

        // Assert
        assert_that!(actual).is_false();
    }
}
