default: check

# Build the debug binary.
build:
    cargo build

# Build the release binary.
release:
    cargo build --release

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
