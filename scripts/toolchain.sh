#!/usr/bin/env bash
# Installs a private Rust toolchain into $1. Does not touch shell profiles.
set -euo pipefail
dir=$1; mkdir -p "$dir/dl"
export RUSTUP_HOME=$dir/rustup CARGO_HOME=$dir/cargo
base=https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu
cd "$dir/dl"
curl -sSfO "$base/rustup-init"
echo "$(curl -sSf "$base/rustup-init.sha256" | cut -d' ' -f1)  rustup-init" | sha256sum -c
chmod +x rustup-init
./rustup-init -y -q --no-modify-path --profile minimal -c clippy -c rustfmt --default-toolchain stable
