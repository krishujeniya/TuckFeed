.PHONY: help build test lint check install run watch

help:
	@echo "TuckFeed targets (streamer/ + clipper/):"
	@echo "  make build    Compile streamer release binary and sync clipper venv"
	@echo "  make test     Run Rust streamer tests and Python clipper pytest"
	@echo "  make lint     Run cargo clippy (-D warnings) and ruff lint/format"
	@echo "  make check    Run full lint + tests for streamer and clipper"
	@echo "  make install  Build, set 0700/0600 perms, symlink ~/.local/bin/{tuckfeed,kick-clipper}"
	@echo "  make run      Launch interactive tuckfeed with live clip session recording"
	@echo "  make watch    Launch live kick-clipper watcher"

build:
	cargo build --release --manifest-path streamer/Cargo.toml
	cd clipper && uv sync --locked

test:
	cargo test --manifest-path streamer/Cargo.toml
	cd clipper && uv run pytest -v

lint:
	cargo clippy --manifest-path streamer/Cargo.toml --all-targets -- -D warnings
	cd clipper && uv run ruff check . && uv run ruff format --check .

check: lint test

install:
	./scripts/install.sh

run:
	cargo build --release --manifest-path streamer/Cargo.toml
	./streamer/bin/tuckfeed --record-session

watch:
	cd clipper && uv run kick-clipper watch
