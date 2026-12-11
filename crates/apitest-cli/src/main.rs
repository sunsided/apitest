//! `apitest`: the command-line runner. Its code is in the library.

#![forbid(unsafe_code)]

/// Runs [`apitest_cli::main`].
fn main() -> std::process::ExitCode {
    apitest_cli::main()
}
