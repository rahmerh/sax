# Archives

Which formats sax knows, and how it extracts and creates each one.
Code: `src/extract.rs`, `src/rar.rs`, `src/archive.rs`, `src/util/fs.rs`

## Formats

| Format | Suffixes | Extract | Create | Compression on create |
|---|---|---|---|---|
| zip | `.zip` | yes | yes | deflate |
| tar | `.tar` | yes | yes | none |
| tar + gzip | `.tar.gz`, `.tgz` | yes | yes | gzip default (6) |
| tar + xz | `.tar.xz`, `.txz` | yes | yes | xz level 6 |
| tar + bzip2 | `.tar.bz2`, `.tbz2` | yes | yes | bzip2 default (6) |
| tar + zstd | `.tar.zst`, `.tzst` | yes | yes | zstd level 0 (library default, 3) |
| 7z | `.7z` | yes | yes | LZMA2, sevenz-rust2 default (6) |
| RAR | `.rar` | yes | no: `creating RAR archives is not supported` | - |

## Detection
- By file name only, never by content: lowercased name must end in a suffix above with something before
  it (`.zip` alone isn't an archive). List: `ARCHIVE_SUFFIXES` in `src/util/fs.rs`.
- Multi-part RAR: pass the first part (`x.part01.rar`); `unrar` finds the rest beside it.

## Extracting
Every format writes through one `Sink` (`src/extract.rs`); the libraries only decode.
- Paths: every entry name goes through `safe_join`: empty, absolute or `..` paths fail the whole
  extract with `unsafe ZIP|TAR|7z|RAR path '<p>': <reason>`. `.` parts are dropped. sax builds each
  path itself, also for 7z (read with `ArchiveReader`, not with sevenz-rust2's own extract functions,
  which check paths their own way) and RAR (entry by entry with `extract_to`). An unnamed 7z directory entry is the root and is skipped.
- Symlinks already in the output are never followed: a link where a directory goes is replaced by a
  real directory, and anything non-directory where a file goes (link, hard link, file) is removed
  before writing (`create_dir_no_follow`, `prepare_file_path` in `src/util/fs.rs`).
- Only directories and regular files are extracted. Symlinks, hard links and devices are skipped
  silently. zip and 7z: by the file type in the Unix mode. RAR: Unix mode `0o120000`, the Windows
  reparse-point attribute, or the link field in the header. unrar-ng doesn't expose that field, so
  `src/rar.rs` lists the archive with unrar's own functions first. unrar must never see a hard link: it
  looks for the target in the current directory and changes that file's mode.
- Disk space: free space on the output's file system is read once (`statvfs`); each file's declared
  size is taken off it before writing, and when it runs out the extract fails with
  `not enough space for '<p>': it needs <n> bytes, <m> are left`. A file holding more data than
  declared (a zip bomb lying about its size) fails with `'<p>' holds more data than the <n> bytes
  the archive declares for it` and is removed. On a compressing file system this can refuse an
  archive that would have fit.
- 7z memory: the header and each decoder dictionary may take at most 512 MiB
  (`SEVEN_Z_MEMORY_LIMIT_KB`), twice the dictionary of 7-Zip's Ultra preset. A dictionary counts for no
  more than the data it unpacks. Above the limit the extract fails with `the 7z archive needs <n> KiB of
  memory to extract, more than the 524288 KiB sax allows`.
- 7z methods: LZMA, LZMA2, uncompressed, and the BCJ, BCJ2 and delta filters. Others (PPMd, BZip2,
  encryption) fail as unsupported.
- Modes: the entry's mode masked to `0o777` (no setuid/sticky), or `0o644` for a file without one, and
  then without the bits the user's umask forbids: under `022` a stored `0777` becomes `0755`. So the maker
  of an archive can't open the user's files to others; with `umask 000` every bit comes back. The umask
  is read once per extract from `/proc/self/status`, so extracting needs `/proc`.
- Stored modes: zip and tar have one; 7z only with p7zip's Unix extension (attributes `0x8000`, mode in
  the high 16 bits), which sax writes. unrar restores RAR modes and times itself; sax masks the mode
  right after each file.
- Times: modification times are restored. zip: the `UT` extended timestamp when present, else the
  DOS time read as UTC.
- Directory modes and times are applied last, deepest first, so a read-only directory still gets its
  contents and writing into a directory doesn't undo its time.
- Existing files in the output are replaced; existing directories are merged into.
- RAR can store a file as a copy of an earlier one (`rar a -oi`). sax writes it itself from the file it
  just extracted, with the entry's own mode and time. If that file isn't there it fails with
  `RAR could not extract '<file>': it is a copy of '<original>', which was not extracted`.
- RAR: the first file unrar fails on stops the extract with `RAR could not extract '<file>': <cause>`.

## Top-level stripping
With `--strip` (default; `--no-strip` turns it off):
1. Extract into `<out>/.extract-<nanos>-staging`.
2. If the staging dir holds exactly one entry and it's a real directory (not a symlink), its contents
   are the result; otherwise the staging dir's contents are.
3. Move the result into `<out>` (`move_dir_contents`): `rename` each entry, recursing into a directory
   that already exists there. A symlink where a directory goes is removed, never followed.
4. Remove the staging dir, also when extraction failed (if that fails too, the error says both);
   then apply the deferred directory modes and times.
- So extracting the same archive twice into one directory works and updates its files.

## Creating
- One walk for every format (`Walk` in `src/archive.rs`): it goes through the inputs and their trees and
  hands each entry to the format's `EntryWriter`, which only knows how to store it.
- Files and dirs are stored with their Unix mode and modification time. Symlinks are stored as links in
  tar formats, never followed. Anything a format can't store (a symlink in zip or 7z, a socket) fails
  with `unsupported input type: <path>`.
- zip times: the DOS time (as UTC) plus the `UT` extended timestamp, which unzip, 7-Zip, libarchive
  and sax read first, so times are right in every time zone.
- zip sizes: a file of 4,000,000,000 bytes or more is stored as zip64, since plain zip stops at 4 GiB.
  Smaller files stay plain zip, which every tool reads.
- 7z modes: p7zip's attributes (`0x8000` + Unix mode in the high 16 bits), so 7-Zip restores them too.
  sevenz-rust2 writes them (`ArchiveEntry::from_path`).
- An input with no file name (`/`, `..`) fails with `input path has no file name: <path>`.
- The archive is opened with `create_new`, so an existing file is never overwritten, even one that
  appeared after the CLI checked.
- The archive itself is skipped when it lies inside an input directory (matched by device and inode),
  so `sax dir dir/out.tar` doesn't archive its own growing output.
- If creating fails, the partly written archive is deleted; if that fails too, the error says both.

## Tests
- Every file in `samples/` is embedded as bytes and extracted by a test in `src/extract.rs`. They were
  made with other tools, so a mistake sax makes both writing and reading still shows: one archive per
  suffix with the same small tree, `flatten-sample.tar` for stripping, and a two-part RAR.
- What other tools read from a created archive (the zip `UT` field, the 7z attributes) is compared with
  literal values, not with sax's own constants.
- No free tool writes RAR, so the link and mode tests build small RAR 5 archives by hand (`create_rar`).
