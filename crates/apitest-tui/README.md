# apitest-tui

[![crates.io](https://img.shields.io/crates/v/apitest-tui.svg)](https://crates.io/crates/apitest-tui)
[![docs.rs](https://img.shields.io/docsrs/apitest-tui)](https://docs.rs/apitest-tui)
[![CI](https://github.com/sunsided/apitest/actions/workflows/ci.yml/badge.svg)](https://github.com/sunsided/apitest/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/apitest-tui)](https://github.com/sunsided/apitest#license)

The full-screen runner behind `apitest tui`, a prototype of the
[TUI design](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md). Don't depend on this crate
directly: build the CLI with its `tui` feature.

```sh
cargo install apitest-cli --features tui
apitest tui            # in a project with apitest.nova
```

It follows a run through the library's event stream (`apitest::events`) and needs a terminal on stdin and
stdout. Under a coding agent (`APITEST_AGENT` set) it refuses to start: use `apitest run --events ndjson`
there.
