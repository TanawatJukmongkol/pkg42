//! Compiles `loader/ld.rs`, which is embedded in pkg42 and has to be a
//! freestanding static executable.
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=loader/ld.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out = Path::new(&std::env::var_os("OUT_DIR").expect("set by cargo")).join("ld.so");
    let status = Command::new(std::env::var_os("RUSTC").expect("set by cargo"))
        .args(["--edition=2024", "--crate-type=bin", "--crate-name=ld"])
        .args(["--target=x86_64-unknown-linux-gnu"])
        .args(["-Copt-level=2", "-Cpanic=abort", "-Cstrip=symbols"])
        .args(["-Crelocation-model=pie", "-Ctarget-feature=+crt-static"])
        .args(["-Cforce-unwind-tables=no"])
        .args(["-Clink-arg=-nostartfiles", "-Clink-arg=-nostdlib"])
        .args(["-Clink-arg=-static-pie", "-Clink-arg=-Wl,--build-id=none"])
        .arg("-Clink-arg=-Wl,-z,noexecstack")
        .arg("loader/ld.rs")
        .arg("-o")
        .arg(&out)
        .status()
        .expect("running rustc");
    assert!(status.success(), "compiling loader/ld.rs failed");
}
