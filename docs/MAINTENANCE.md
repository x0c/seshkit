# Maintenance (SeshKit maintainers)

## Rust release

Build the standalone CLI from an exact immutable source commit. The CLI and
core versions live in their `Cargo.toml` files and in `Cargo.lock`; the
`seshkit-stats` crate has an independent version. Use a release tag whose
version matches `seshkit --version` on the built executable.

The [Rust build workflow](../.github/workflows/rust-release.yml) runs locked
workspace lint/tests and a binary smoke test on macOS and glibc Linux, both
ARM64 and x86-64. Run it on the intended source before publication. The
artifact is `seshkit-<target>.tar.gz`, with a `source-commit.txt` and a
`SHA256SUMS` for each target. Download the workflow artifacts, verify their
source identity and recorded digests, then build a combined digest manifest
over only the four `.tar.gz` archives. Upload the verified archives,
manifest, and common source commit without rebuilding. Older run artifacts
record a `dist/` prefix in their digest manifest; verify the original digest
against the downloaded archive basename. The release manifest always uses
basenames and must work in the download directory.

For atomic release preflight and version bumping across `crates/seshkit-core/Cargo.toml`, `crates/seshkit-cli/Cargo.toml`, and `crates/seshkit-stats/Cargo.toml`, use the dependency-free `scripts/release.py` CLI (prints one compact JSON envelope per command):

```bash
python3 scripts/release.py check
python3 scripts/release.py ship --version v1.2.3 [--dry-run] [--skip-push]
```

## Parser cache version pre-push guard

`.githooks/pre-push` invokes `scripts/check_parser_cache_version.py` across the push range (`@{u}..HEAD` or `origin/main..HEAD`). Whenever any runtime parser source under `crates/seshkit-core/src/parsers/` (excluding `cache.rs` and test-only files) changes, `PARSER_CACHE_VERSION` in `crates/seshkit-core/src/parsers/cache.rs` must also be bumped in the same range. Set `SKIP_PARSER_CACHE_CHECK=1` only for pure comment or formatting refactors that do not alter parsed `SessionInfo`, status, or completion semantics. Completed-turn golden fixtures live in `crates/seshkit-core/tests/golden_fixtures.rs`.

For single-platform local verification independent of CI:

```bash
cargo build --release --locked -p seshkit-cli
./target/release/seshkit --version
./target/release/seshkit describe
```

Repeat verification on a fresh installation from the actual GitHub download.
Keep the native release an opt-in prerelease until the compatibility gate in
[the migration design](RUST_CORE_MIGRATION_DESIGN.md#consumer-cutover-gates)
passes. In particular, do not change the GitHub `latest` pointer while the
published Python upgrader needs a compatible wheel.

## Python source archive

The last Python source is frozen at [tag v0.3.19](https://github.com/x0c/seshkit/tree/v0.3.19).
The corresponding [release](https://github.com/x0c/seshkit/releases/tag/v0.3.19)
retains the wheels, Python source distribution, and their checksums. Use that
immutable tag/release for Python API consumers and differential verification.
Do not copy the retired implementation back into the active Rust tree or
replace pinned wheels with an executable without consumer acceptance.
