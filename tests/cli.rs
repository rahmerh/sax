//! Runs the built `sax` command the way a script does: no terminal, output piped.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use kernal::prelude::*;
use tempfile::TempDir;

fn sax(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sax"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> &str {
    str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    str::from_utf8(&output.stderr).unwrap()
}

/// A temp directory holding `dir/a.txt` and `dir/nested/b.txt`.
fn dir_with_files() -> TempDir {
    let temp_dir = TempDir::new().unwrap();
    fs::create_dir_all(temp_dir.path().join("dir/nested")).unwrap();
    fs::write(temp_dir.path().join("dir/a.txt"), "foo").unwrap();
    fs::write(temp_dir.path().join("dir/nested/b.txt"), "bar").unwrap();
    temp_dir
}

#[test]
fn an_archive_it_creates_extracts_to_the_same_files_without_printing_anything() {
    // Arrange
    let temp_dir = dir_with_files();
    let path = temp_dir.path();

    // Act and assert: create
    let created = sax(path, &["dir", "out.tar.gz"]);
    assert_that!(created.status.code()).is_equal_to(Some(0));
    assert_that!(stderr(&created)).is_equal_to("");

    // Act and assert: extract
    let extracted = sax(path, &["--auto", "out.tar.gz"]);
    assert_that!(extracted.status.code()).is_equal_to(Some(0));
    assert_that!(stderr(&extracted)).is_equal_to("");
    assert_that!(path.join("out/a.txt")).is_file_with_content("foo");
    assert_that!(path.join("out/nested/b.txt")).is_file_with_content("bar");
}

#[test]
fn no_strip_keeps_the_top_level_directory() {
    // Arrange
    let temp_dir = dir_with_files();
    let path = temp_dir.path();
    sax(path, &["dir", "out.tar"]);

    // Act
    let actual = sax(path, &["--no-strip", "out.tar", "out"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(0));
    assert_that!(path.join("out/dir/a.txt")).is_file_with_content("foo");
}

#[test]
fn without_paths_it_prints_usage_and_the_supported_formats() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();

    // Act
    let actual = sax(temp_dir.path(), &[]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(0));
    assert_that!(stdout(&actual)).contains("sax [OPTIONS] [PATH]...");
    assert_that!(stdout(&actual)).contains("Supported archive formats: zip, tar,");
}

#[test]
fn a_corrupt_archive_exits_1_with_one_line_naming_the_archive_and_the_output() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    fs::write(temp_dir.path().join("bad.zip"), "not a zip").unwrap();

    // Act
    let actual = sax(temp_dir.path(), &["bad.zip", "out"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(1));
    assert_that!(stderr(&actual)).starts_with("could not extract archive bad.zip to out: ");
    assert_that!(stderr(&actual).lines().count()).is_equal_to(1);
}

#[test]
fn an_error_naming_an_entry_with_control_codes_prints_them_escaped() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    let mut header = tar::Header::new_gnu();
    let name = b"../\x1b]52;c;QUJD\x07";
    // Straight into the header: the tar crate refuses to write a path with `..`.
    header.as_mut_bytes()[..name.len()].copy_from_slice(name);
    header.set_size(0);
    header.set_mode(0o644);
    header.set_cksum();
    let file = File::create(temp_dir.path().join("evil.tar")).unwrap();
    let mut archive = tar::Builder::new(file);
    archive.append(&header, io::empty()).unwrap();
    archive.finish().unwrap();

    // Act
    let actual = sax(temp_dir.path(), &["evil.tar", "out"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(1));
    assert_that!(stderr(&actual).lines().count()).is_equal_to(1);
    assert_that!(actual.stderr.contains(&0x1b)).is_false();
    assert_that!(actual.stderr.contains(&0x07)).is_false();
    assert_that!(stderr(&actual)).contains(r"'../\x1b]52;c;QUJD\x07'");
}

#[test]
fn without_an_output_path_and_a_terminal_it_exits_1_and_asks_for_the_argument() {
    // Arrange
    let temp_dir = dir_with_files();
    sax(temp_dir.path(), &["dir", "out.zip"]);

    // Act
    let actual = sax(temp_dir.path(), &["out.zip"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(1));
    assert_that!(stderr(&actual)).starts_with("could not ask 'Where do you want to extract to?'");
    assert_that!(stderr(&actual)).ends_with("pass the path as an argument instead\n");
}

#[test]
fn conflicting_flags_exit_2() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();

    // Act
    let actual = sax(temp_dir.path(), &["--auto", "--manual", "a.zip"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(2));
}

#[test]
fn an_input_given_twice_is_stored_once() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    fs::write(temp_dir.path().join("a.txt"), "foo").unwrap();

    // Act
    let actual = sax(temp_dir.path(), &["a.txt", "a.txt", "out.tar"]);

    // Assert
    assert_that!(actual.status.code()).is_equal_to(Some(0));
    let mut archive = tar::Archive::new(File::open(temp_dir.path().join("out.tar")).unwrap());
    assert_that!(archive.entries().unwrap().count()).is_equal_to(1);
}
