//! `cargo-apitest`: the `cargo apitest` subcommand. Its code is in the
//! library.

#![forbid(unsafe_code)]

/// Runs [`apitest_cli::cargo_main`].
fn main() -> std::process::ExitCode {
    apitest_cli::cargo_main()
}
