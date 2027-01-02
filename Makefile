# check: formatting and lint for Rust and bash, warnings as errors. fmt: fix the formatting.
# test: the unit tests. integration: the built command on temporary files.
SH := .githooks/* packaging/*.sh

.PHONY: check fmt test integration

check:
	cargo fmt -- --check
	cargo clippy --locked --all-targets -- -D warnings
	shellcheck $(SH)
	shfmt -i 2 -d $(SH)

fmt:
	cargo fmt
	shfmt -i 2 -w $(SH)

test:
	cargo test --locked --bins

integration:
	cargo test --locked --test integration
