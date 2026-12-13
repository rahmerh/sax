# check: formatting and lint for Rust and bash, warnings as errors. fmt: fix the formatting.
SH := .githooks/* packaging/*.sh

.PHONY: check fmt

check:
	cargo fmt -- --check
	cargo clippy --locked --all-targets -- -D warnings
	shellcheck $(SH)
	shfmt -i 2 -d $(SH)

fmt:
	cargo fmt
	shfmt -i 2 -w $(SH)
