PREFIX ?= $(HOME)/.local
FROST_TARGET = $(shell cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
VERSION = $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
ARTIFACT = frost-v$(VERSION)-aarch64-apple-darwin
DIST = $(FROST_TARGET)/frost-dist

.PHONY: build check fmt lint test install service-install dist

build:
	@cargo build --workspace

check:
	@cargo check --workspace --all-targets

fmt:
	@cargo fmt --all

lint:
	@cargo fmt --all -- --check
	@cargo clippy --workspace --all-targets -- -D warnings

test:
	@cargo test --workspace

install:
	cargo build --release -p frost
	@mkdir -p "$(PREFIX)/bin"
	@install -m 755 "$(FROST_TARGET)/release/frost" "$(PREFIX)/bin/.frost.new" && \
		mv -f "$(PREFIX)/bin/.frost.new" "$(PREFIX)/bin/frost"

service-install: install
	"$(PREFIX)/bin/frost" service install

dist:
	@test "$$(uname -sm)" = "Darwin arm64"
	@mkdir -p "$(DIST)"
	$(MAKE) install PREFIX="$(DIST)/$(ARTIFACT)"
	@cp LICENSE README.md README.zh-CN.md "$(DIST)/$(ARTIFACT)/"
	@cd "$(DIST)" && COPYFILE_DISABLE=1 tar -czf "$(ARTIFACT).tar.gz" "$(ARTIFACT)" && \
		shasum -a 256 "$(ARTIFACT).tar.gz" > "$(ARTIFACT).tar.gz.sha256"
	@echo "$(DIST)/$(ARTIFACT).tar.gz"
