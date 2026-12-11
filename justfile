default: check

# Build the debug binary.
build:
    cargo build

# Build the release binary.
release:
    cargo build --release

# Build a release binary into dist/, named by target triple, for handing
# out to external testers. Run once per OS (macOS + Linux); the release
# profile already strips symbols.
dist: release
    @mkdir -p dist
    @cp target/release/skope "dist/skope-$(rustc -vV | sed -n 's/host: //p')"
    @echo "→ dist/skope-$(rustc -vV | sed -n 's/host: //p')"

# Run the CLI (pass extra args after `--`, e.g. `just run -- version`).
run *ARGS:
    cargo run -- {{ARGS}}

# Format check + clippy + tests. Use before pushing.
check: fmt-check lint test

# Apply formatting.
fmt:
    cargo fmt --all

# Verify formatting without modifying files.
fmt-check:
    cargo fmt --all -- --check

# Clippy with warnings as errors.
lint:
    cargo clippy --all-targets -- -D warnings

# Run all tests.
test:
    cargo test

# Remove build artifacts.
clean:
    cargo clean

# Build desktop/target/release/bundle/macos/skope.app with the skope binary
# bundled inside. Needs the Tauri CLI (`cargo install tauri-cli --version "^2" --locked`).
desktop-app: release
    @mkdir -p desktop/binaries
    @cp target/release/skope "desktop/binaries/skope-$(rustc -vV | sed -n 's/host: //p')"
    cd desktop && cargo tauri build --bundles app --config tauri.bundle.conf.json
