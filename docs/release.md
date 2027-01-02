# Release

When checks and tests run, and how a tag becomes a release on crates.io and the AUR.
Code: `.github/workflows/`, `packaging/set-version.sh`, `packaging/publish-aur.sh`, `packaging/aur/`

## Where it lives
- Repo: GitHub, `https://github.com/rahmerh/sax`. Publishing: GitHub Actions on `ubuntu-latest`.
- All work happens on `main`; there are no release branches or pull requests.
- Repo secrets the workflows need (GitHub repo settings → Secrets → Actions):
  - `CARGO_REGISTRY_TOKEN`: crates.io API token, scope publish-update for `sax`, with an expiry date.
    An expired token fails `publish-crate` with `403 Forbidden`.
  - `AUR_SSH_PRIVATE_KEY`: SSH key of the AUR account that maintains `sax` and `sax-git`.

## Versions
- Scheme: `MAJOR.MINOR`, no patch. Major for breaking changes, minor for any other release, feature or fix.
  Tags are the bare version, no `v` (`1.2`). Older tags (`v0.2.1` to `v1.1.0`) stay as they are.
- The release tag is the only source of the version. The repo's `Cargo.toml` and `Cargo.lock` stay at
  `0.0.0`, so a local build reports `sax 0.0.0`.
- `packaging/set-version.sh X.Y` writes the version into `Cargo.toml` and sax's `Cargo.lock` entry as
  `X.Y.0` (Cargo needs three parts), so `--locked` builds still work. It also takes `X.Y.Z`, for the old
  tags `sax-git` may still build from, and rejects anything else. Used by the publish workflow and
  both PKGBUILDs; never commit its result.

## Checks and tests
- No CI on pushes to `main`. `buildd check` (format and lint) runs in the pre-commit hook; run
  `buildd test` and `buildd integration` by hand before pushing.
- `buildd integration` runs `tests/integration.rs`: the built `sax` command on temporary files. Most new tests
  belong there: the normal case, the errors that matter, and one per fixed bug.
- `buildd test` runs the unit tests inside each module, for tricky logic the command can't easily reach. There is
  no coverage gate.
- A release runs both again (`cargo test --locked`) in `verify`, and nothing is published if they fail.

## Cutting a release (`.github/workflows/publish.yml`)
1. `git tag X.Y` on a commit on `main`, then `git push origin X.Y`. Nothing to bump or commit first. The
   workflow only runs for tags of that form.
2. `verify` fails unless the tagged commit is on `main`, then sets the version and runs the tests.
3. Then, in parallel:
   - `publish-crate`: sets the version, `cargo publish --locked --allow-dirty` (dirty because of the
     version write).
   - `publish-aur`: pushes `packaging/aur/sax/PKGBUILD` to AUR `sax` with `pkgver` and `sha256sums` filled
     in from GitHub's tag tarball. Its `prepare()` runs `set-version.sh "$pkgver"`.
- A version can be published to crates.io only once. If `publish-crate` fails, fix the cause and re-run
  that job (`gh run rerun <id> --failed`) instead of re-tagging.

## Publishing to the AUR (`packaging/publish-aur.sh`)
- Both workflows work out the `pkgver` (and for `sax` the checksum), then call this script for the rest:
  SSH setup, cloning the AUR repo, filling in the PKGBUILD, making `.SRCINFO` in an
  `archlinux:base-devel` container, and pushing when something changed.
- The SSH key comes in through the environment and is never printed.
- It writes to `~/.ssh`, so it is only for the GitHub runner, not for a local machine.

## sax-git (`.github/workflows/publish-aur-git.yml`)
- Runs on a push to `main` that changes `packaging/aur/sax-git/`, `packaging/publish-aur.sh` or the workflow
  itself, or by hand (`workflow_dispatch`). Pushes that PKGBUILD to AUR `sax-git`.
- `pkgver` is `<last tag>.r<commits since it>.g<short hash>` (from `git describe`, matching
  both `X.Y` tags and the old `vX.Y.Z` ones, `v` dropped), and `prepare()` sets the build's version to
  the last tag.

## Decisions
- `pkgver` and `sha256sums` in the repo's PKGBUILDs are stale on purpose: the workflows fill them in when they
  publish, so don't "fix" them by hand.
- Version from the tag, not from `Cargo.toml`: a release is one `git tag`, with no bump commit to forget
  or get out of step.
