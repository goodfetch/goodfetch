//! Sets an 8 MiB main-thread stack on Windows MSVC builds of `xtask` (matching
//! Linux and macOS defaults): `xtask`'s top-level `clap` subcommand enum has
//! over 100 variants and overflows Windows' 1 MiB default stack in unoptimized
//! `dev` builds (`ci/junit-summary.sh` on `windows-x64`, issue 4194).
#![expect(
    clippy::disallowed_methods,
    reason = "a build script is synchronous and reads its own Cargo target environment"
)]

fn main() {
    println!("cargo::rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo::rerun-if-env-changed=CARGO_CFG_TARGET_ENV");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo::rustc-link-arg=/STACK:8388608");
    }
}
