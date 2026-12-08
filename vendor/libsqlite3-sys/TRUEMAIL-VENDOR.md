# TrueMail SQLCipher vendor provenance

This directory is `libsqlite3-sys` 0.37.0 with its bundled SQLCipher
amalgamation updated to SQLCipher 4.17.0 / SQLite 3.53.3.

The 0.37.0 package version is intentionally retained because SQLx 0.9 declares
`libsqlite3-sys >=0.30.1, <0.38.0`. The Rust API and build integration remain
from 0.37.0; only these generated SQLCipher files were replaced:

- `sqlcipher/sqlite3.c`
- `sqlcipher/sqlite3.h`
- `sqlcipher/sqlite3ext.h`
- `sqlcipher/bindgen_bundled_version.rs`

Source commit:
`https://github.com/rusqlite/rusqlite/commit/62648175c23f84b45238f4a1fbb0133b75ce68f1`
(`Bump bundled SQLCipher to version 4.17.0`). The amalgamation in that commit
was generated from the official SQLCipher `v4.17.0` release.

The Linux CI job verifies `TRUEMAIL-SHA256SUMS` with `python3 scripts/check-sqlcipher-vendor.py`.
It converts CRLF to LF before hashing, so the checks match the upstream files on each platform.
The build script fails
before compilation if the vendored SQLite or SQLCipher version marker differs
from the required versions. The application test `uses_the_vendored_sqlcipher_versions`
checks the linked runtime in each platform's core test run. The vendor can also
be tested separately with:

```powershell
cargo test --manifest-path vendor/libsqlite3-sys/Cargo.toml `
  --target-dir target --features bundled-sqlcipher-vendored-openssl `
  --test bundled_versions
```
