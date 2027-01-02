# sax

Rust CLI that creates and extracts archives, guessing the format from the file name and whether to create
or extract from the arguments. Public, Linux only. Published to crates.io and the AUR (`sax`, `sax-git`).

## Docs

How sax is meant to behave lives in `docs/`, one file per area. Don't load them up front. Read the one for
an area when you need it, or before changing its behaviour. When behaviour changes or a rule is agreed,
update that file in the same commit. They describe sax as it is now, not its history.

- `docs/cli.md`: how arguments pick extract or create, output modes, prompts, the config file, error messages
- `docs/archives.md`: supported formats and detection, how each is extracted and created, top-level stripping, path safety, permissions, symlinks
- `docs/release.md`: when checks and tests run, how versions come from tags, cutting a release, crates.io and AUR publishing, secrets

## Stack

- Rust, edition 2024. CLI and flags via `clap`, prompts via `dialoguer`.
- One crate per format: `zip`, `tar`, `flate2`, `xz2`, `bzip2`, `zstd`, `sevenz-rust2`, `unrar-ng` (plus `unrar-ng-sys`, only in `src/rar.rs`).
- Format and lint: `cargo fmt` + `cargo clippy`, `shfmt -i 2` + `shellcheck`. Hooks in `.githooks` (`git config core.hooksPath .githooks`).
- Tests: integration tests of the built command in `tests/integration.rs`, unit tests inside each module for
  tricky logic (`kernal` asserts, `mockall` for the prompt, `tempfile`).

## Rules

- Linux only. Don't add code or builds for other targets.
- Nothing extracted may land outside the output directory: new extract code goes through `safe_join`
  (`src/util/fs.rs`).
- Never overwrite an existing archive when creating one.
- All work goes straight to `main` and nothing checks a push, so run `buildd check`, `buildd test` and `buildd integration` before pushing.
- Never bump the version in `Cargo.toml`: it stays `0.0.0`, and a release is just an `X.Y` tag on `main`, no `v` (`docs/release.md`).
- README.md is the user-facing page (crates.io and the repo show it). Keep its format list and config
  section in line with `docs/`.

## Commands

Steps are in `buildd.toml` (`buildd list`), which is local only: gitignored, like `logo.svg`.

- Build: `buildd run cargo build`
- Test: `buildd test` (unit tests), `buildd integration` (the built command)
- Check (format and lint, Rust and bash; the pre-commit hook runs it): `buildd check`, fix formatting with `buildd fmt`
- Try it: `cargo run -- samples/sample.tar.gz /tmp/out` (`samples/` has one archive per format)
