# check: formatting and lint for Rust and bash, warnings as errors. fmt: fix the formatting.
# test: unit tests with a 90% line-coverage gate, then the end-to-end tests, which don't count for it.
SH := .githooks/* packaging/*.sh

.PHONY: check fmt test

check:
	cargo fmt -- --check
	cargo clippy --locked --all-targets -- -D warnings
	shellcheck $(SH)
	shfmt -i 2 -d $(SH)

fmt:
	cargo fmt
	shfmt -i 2 -w $(SH)

test:
	cargo llvm-cov --locked --bins --fail-under-lines 90
	cargo test --locked --test cli
