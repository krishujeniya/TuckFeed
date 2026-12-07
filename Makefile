.PHONY: help build test lint check install run

help:
	@echo "TuckFeed Rust targets:"
	@echo "  make build    Compile optimized release binary"
	@echo "  make test     Run Rust unit and integration tests"
	@echo "  make lint     Run strict cargo clippy checks (-D warnings)"
	@echo "  make check    Run live pre-flight checks with release binary"
	@echo "  make install  Build release, set 0700/0600 perms, symlink ~/.local/bin/tuckfeed"
	@echo "  make run      Launch interactive tuckfeed"

build:
	cargo build --release

test:
	cargo test

lint:
	cargo clippy --all-targets -- -D warnings

check: build
	./bin/tuckfeed --check

install: build
	./scripts/install.sh

run: build
	./bin/tuckfeed
