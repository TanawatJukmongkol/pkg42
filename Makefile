# All build artefacts and toolchains stay on goinfre; nothing is written to $HOME
# except by `make install`.
TOOLCHAIN ?= $(CURDIR)/.toolchain
export RUSTUP_HOME := $(TOOLCHAIN)/rustup
export CARGO_HOME := $(TOOLCHAIN)/cargo
export CARGO_TARGET_DIR ?= $(CURDIR)/target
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
