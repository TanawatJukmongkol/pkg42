# All build artefacts and toolchains stay on goinfre, wherever this directory is;
# nothing is written to $HOME except by `make install`.
BUILD ?= $(HOME)/goinfre/.pkg42-build
TOOLCHAIN ?= $(BUILD)/toolchain
export RUSTUP_HOME := $(TOOLCHAIN)/rustup
export CARGO_HOME := $(TOOLCHAIN)/cargo
export CARGO_TARGET_DIR ?= $(BUILD)/target
CARGO := $(CARGO_HOME)/bin/cargo

all: $(CARGO)
	$(CARGO) build --release --locked

$(CARGO):
	./scripts/toolchain.sh "$(TOOLCHAIN)"

test: $(CARGO)
	$(CARGO) test --locked

lint: $(CARGO)
	$(CARGO) fmt --check
	$(CARGO) clippy --locked --all-targets -- -D warnings

# pkg42 builds and installs itself, as a flake; also upgrades.
install:
	./scripts/install.sh

clean:
	rm -rf $(CARGO_TARGET_DIR)

.PHONY: all test lint install clean
