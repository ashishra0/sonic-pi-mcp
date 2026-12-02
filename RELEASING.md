# Releasing

1. Update `version` in `Cargo.toml` and `server.json` (both the top-level and the package version),
   move the `[Unreleased]` notes in `CHANGELOG.md` under a new `## [x.y.z] - YYYY-MM-DD` heading,
   and update the compare links at the bottom.
2. Run the checks, plus the real suite with Sonic Pi open:
   ```sh
   cargo fmt --check && cargo clippy --locked --all-targets --all-features -- -D warnings && cargo test --locked --all-features
   cargo test --test real_sonic_pi -- --ignored --test-threads=1 --skip real_soak_long_recording
   ```
3. Commit, push to `main`, wait for CI to pass, then tag:
   ```sh
   git tag -a vx.y.z -m "vx.y.z" && git push origin vx.y.z
   ```
   The release workflow builds macOS (arm64, x86_64), Linux (x86_64, aarch64) and Windows (x86_64)
   archives with SHA-256 checksums and drafts a GitHub release from the CHANGELOG section.
   Review the draft and publish it.
4. Publish the crate (needs a crates.io token: `cargo login`):
   ```sh
   cargo publish --locked
   ```
5. Publish to the MCP Registry (needs `mcp-publisher`, e.g. `brew install mcp-publisher`):
   ```sh
   mcp-publisher login github
   mcp-publisher publish
   ```
   Ownership is verified through the `mcp-name: io.github.ashishra0/sonic-pi-mcp` line in the
   README, so publish the crate first: the registry checks the README on crates.io.
