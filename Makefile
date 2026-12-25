.PHONY: build release test lint fmt check conformance clean install release-patch release-minor release-major update-deps msrv

# Minimum supported Rust version, read from Cargo.toml.
MSRV := $(shell sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)

build:
	cargo build

release:
	cargo build --release

test:
	cargo nextest run

lint:
	cargo fmt -- --check
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt

check: lint test

# Score the binary against The CLI Spec (clispec.dev). Requires `clispec`.
conformance: release
	clispec score ./target/release/plugboard

clean:
	cargo clean

install: release
	mkdir -p ~/.local/bin
	cp target/release/plugboard ~/.local/bin/plugboard

update-deps:
	upd --apply --max-bump minor --lang rust,actions

release-patch:
	vership bump patch

release-minor:
	vership bump minor

release-major:
	vership bump major

.PHONY: prepare-dependency-ci
prepare-dependency-ci:
	cargo install --locked --version 0.9.152 cargo-nextest

msrv:
	cargo +$(MSRV) check --locked --all-targets
