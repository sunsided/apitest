# apitest-tui

[![CI](https://github.com/sunsided/apitest/actions/workflows/ci.yml/badge.svg)](https://github.com/sunsided/apitest/actions/workflows/ci.yml)

The full-screen runner behind `apitest tui`, a prototype of the
[TUI design](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md). Don't depend on this crate
directly: build the CLI with its `tui` feature.

```sh
cargo run -p apitest-cli --features tui -- tui    # in a project with apitest.nova
```

It follows a run through the library's event stream (`apitest::events`) and needs a terminal on stdin and
stdout. Under a coding agent (`APITEST_AGENT` set) it refuses to start: use `apitest run --events ndjson`
there.
