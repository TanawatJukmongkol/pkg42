# Vendored snix-eval

Source: https://git.snix.dev/snix/snix, revision 6b29db25b568b7564947c86b330273ff2e9214d9,
directory `snix/eval` (GPL-3.0). Vendored on 2026-11-26 without its tests.

Changes, marked `pkg42:` in the code:

- `compiler/import.rs`: directories are detected through `EvalIO` instead of the
  host file system, and the compiler receives the parent directory of a file.
- `compiler/mod.rs`: `__curPos` does not require the file to exist on the host.
- `Cargo.toml`, `build.rs`, `lib.rs`: detached from the workspace and the tests.

Reason: pkg42 evaluates `/nix/store` paths on machines that have no `/nix`.
