use std::env;

fn main() {
    println!(
        "cargo:rustc-env=SNIX_CURRENT_SYSTEM={}",
        env::var("TARGET").unwrap()
    );
}
