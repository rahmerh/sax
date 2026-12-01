# `sax` 🎷

![License](https://img.shields.io/github/license/rahmerh/sax)
[![Crates.io](https://img.shields.io/crates/v/sax)](https://crates.io/crates/sax)
[![Publish crate](https://github.com/rahmerh/sax/actions/workflows/publish.yml/badge.svg)](https://github.com/rahmerh/sax/actions/workflows/publish.yml)

<img src="https://img.shields.io/badge/%F0%9F%A4%96_100%25_AI_generated-tested_%26_used_by_a_human-8957e5?style=for-the-badge" alt="100% AI generated, tested and used by a human">

A simple but smart archiving and extraction tool.

Will automatically detect archive type and extract correctly, you no longer need to look up tar flags.

sax is developed for linux only, I have no interest into testing targets I don't personally use, but feel free to contribute.

sax can create and extract zip, tar, tar.gz, tgz, tar.xz, txz, tar.bz2,
tbz2, tar.zst, tzst, and 7z archives. RAR archives can only be extracted.

## Installation

### From the AUR

Arch users can install the stable [`sax`](https://aur.archlinux.org/packages/sax) or the latest commit [`sax-git`](https://aur.archlinux.org/packages/sax-git)
package with an AUR helper such as [`yay`](https://github.com/Jguer/yay):

```bash
yay -S sax
```

### From crates.io

```bash
cargo install sax
```

## Usage

#### Extracting archives

```bash
sax archive.tzst out/
```

Extracts the contents of an archive into the output directory, creating it if needed.

While it works, sax shows a progress bar on stderr when that is a terminal.

#### Archiving files and directories

```bash
sax folder/ file.txt ... archive.tzst
```

Creates an archive containing one or more input files or directories, creating
all missing subdirectories.

### Options

These flags change how sax extracts. Creating archives ignores them.

- `--strip` (default) / `--no-strip`: whether sax removes a single
  top-level directory that wraps everything in the archive.
- How sax picks the output directory:
  - `--prompt` (default): uses the output directory argument when given,
    otherwise asks interactively.
  - `--auto`: derives a directory beside the archive from its name.
  - `--manual`: requires an output directory argument.

sax has no config file. To make an option permanent, use a shell alias:

```bash
alias sax='sax --auto'
```
