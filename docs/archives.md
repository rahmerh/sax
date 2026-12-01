# Archives

Which formats sax knows, and how it extracts and creates each one.
Code: `src/extract.rs`, `src/archive.rs`, `src/util/fs.rs`

## Formats

| Format | Suffixes | Extract | Create | Compression on create |
|---|---|---|---|---|
| zip | `.zip` | yes | yes | deflate |
| tar | `.tar` | yes | yes | none |
| tar + gzip | `.tar.gz`, `.tgz` | yes | yes | gzip default (6) |
| tar + xz | `.tar.xz`, `.txz` | yes | yes | xz level 6 |
| tar + bzip2 | `.tar.bz2`, `.tbz2` | yes | yes | bzip2 default (6) |
| tar + zstd | `.tar.zst`, `.tzst` | yes | yes | zstd level 0 (library default, 3) |
| 7z | `.7z` | yes | yes | sevenz-rust default |
| RAR | `.rar` | yes | no: `creating RAR archives is not supported` | - |

## Detection
- By file name only, never by content: lowercased name must end in a suffix above with something before
  it (`.zip` alone isn't an archive). List: `ARCHIVE_SUFFIXES` in `src/util/fs.rs`.
- Multi-part RAR: pass the first part (`x.part01.rar`); `unrar` finds the rest beside it.

## Extracting
- zip, tar and 7z entries go through `safe_join`: empty, absolute or `..` paths fail the whole extract
  with `unsafe ZIP|TAR|7z path '<p>': <reason>`. `.` parts are dropped. sevenz-rust joins names
  unchecked, so sax builds the 7z path itself; an unnamed 7z directory entry is the root and is skipped.
- RAR is handed to unrar (`extract_all_with_callback`), which does its own path checks.
- zip and tar extract only directories and regular files. Symlinks, hard links and devices are skipped
  silently.
- Permissions: the entry's mode masked to `0o777` (no setuid/sticky); files without one get `0o644`.
  Tar directory modes are applied last, deepest first, so a read-only directory still gets its
  contents. Zip and 7z directories, and dirs without a mode, keep default permissions.
- Existing files in the output are overwritten; existing directories are merged into.
- RAR: the first file unrar fails on stops the extract with
  `RAR could not extract '<file>' (unrar error code <n>)`.

## Top-level stripping
With `strip_top_level_dir: true` (default):
1. Extract into `<out>/.extract-<nanos>-staging`.
2. If the staging dir holds exactly one entry and it's a real directory (not a symlink), its contents
   are the result; otherwise the staging dir's contents are.
3. Move the result into `<out>` (`move_dir_contents`): `rename` each entry, recursing into a directory
   that already exists there. A symlink where a directory goes is removed, never followed.
4. Remove the staging dir, also when extraction failed; then apply the deferred tar directory modes.
- So extracting the same archive twice into one directory works and updates its files.

## Creating
- tar formats: `tar::Builder` with `follow_symlinks(false)`, so symlinks are stored as links.
- zip and 7z walk the tree themselves and store files and dirs with their Unix mode; any other entry
  (a symlink, a socket) fails with `unsupported input type: <path>`.
- An input with no file name (`/`, `..`) fails with `input path has no file name: <path>`.
- The archive is opened with `create_new`, so an existing file is never overwritten, even one that
  appeared after the CLI checked.
- The archive itself is skipped when it lies inside an input directory (matched by device and inode),
  so `sax dir dir/out.tar` doesn't archive its own growing output.
- If creating fails, the partly written archive is deleted.

## Tests
- Fixtures are embedded as bytes from `samples/` (one per format, plus `flatten-sample.tar` for stripping
  and a two-part RAR).
