# npm distribution

The npm package is a launcher for the native binary, the same pattern esbuild,
Biome, SWC and oxlint use. It is not WebAssembly.

```
@sunsided/apitest                        bin `apitest` (bin/apitest.js), types/index.d.ts, platforms.json
  optionalDependencies:
    @sunsided/apitest-linux-x64-gnu      each holds only bin/apitest[.exe] and declares
    @sunsided/apitest-linux-x64-musl     "os" / "cpu" / "libc", so npm installs just the
    @sunsided/apitest-linux-arm64-gnu    one matching the machine
    @sunsided/apitest-linux-arm64-musl
    @sunsided/apitest-darwin-arm64
    @sunsided/apitest-darwin-x64
    @sunsided/apitest-win32-x64-msvc
```

- `cli/platforms.json` is the single list of targets (Rust triple → npm package/os/cpu/libc);
  the launcher and the build script both read it.
- `scripts/build-platform-package.mjs` turns a built binary into a platform package.
- `scripts/set-version.mjs` keeps the wrapper and its optional dependencies in lockstep.
- `.github/workflows/release-binaries.yml` (runs on `v*` tags) builds all targets and
  publishes the platform packages first, then the wrapper.

The npm name `apitest` belongs to an unrelated package and the `@apitest` scope to someone
else, so the packages live in the maintainer's user scope, `@sunsided`.

## Try it locally

```bash
cargo build -p apitest-cli
node npm/scripts/build-platform-package.mjs --target x86_64-unknown-linux-gnu --binary target/debug/apitest
(cd npm/cli && npm pack) && (cd npm/dist/apitest-linux-x64-gnu && npm pack)
# in a scratch project:
npm i --omit=optional /path/to/sunsided-apitest-0.0.1.tgz /path/to/sunsided-apitest-linux-x64-gnu-0.0.1.tgz
npx apitest --version
```

Type-check the demo JS suite against the declarations:

```bash
npx -p typescript tsc -p demo/suites/jsconfig.json
```
