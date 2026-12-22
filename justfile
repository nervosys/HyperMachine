# IronHypervisor development task runner
# Install: cargo install just
# Usage: just <recipe>

# Default recipe - show available commands
default:
    @just --list

# Build all crates in debug mode
build:
    cargo build --workspace --exclude ih1-core --exclude ih1-boot

# Build in release mode
build-release:
    cargo build --workspace --release --exclude ih1-core --exclude ih1-boot

# Run all tests
test:
    cargo test --workspace --exclude ih1-core --exclude ih1-boot

# Run tests with output
test-verbose:
    cargo test --workspace --exclude ih1-core --exclude ih1-boot -- --nocapture

# Run clippy lints
lint:
    cargo clippy --workspace --all-targets --exclude ih1-core --exclude ih1-boot -- -D warnings

# Check formatting
fmt-check:
    cargo fmt --all -- --check

# Format all code
fmt:
    cargo fmt --all

# Run clippy + fmt check (CI equivalent)
ci: lint fmt-check test

# Run benchmarks
bench:
    cargo bench -p ih2-core --bench crypto_bench -- --noplot
    cargo bench -p ih2-api --bench api_bench -- --noplot

# Run security audit
audit:
    cargo deny check
    cargo audit

# Generate documentation
doc:
    cargo doc --workspace --no-deps --exclude ih1-core --exclude ih1-boot

# Open documentation in browser  
doc-open:
    cargo doc --workspace --no-deps --exclude ih1-core --exclude ih1-boot --open

# Clean build artifacts
clean:
    cargo clean

# Check workspace compiles without building
check:
    cargo check --workspace --all-targets --exclude ih1-core --exclude ih1-boot

# Run a specific crate's tests
test-crate crate:
    cargo test -p {{crate}}

# Run the IronHypervisor CLI
run-cli *args:
    cargo run -p ih-cli -- {{args}}

# Run the hypervisor CLI
run-ih2 *args:
    cargo run -p ih2-cli -- {{args}}

# Build container image
container-build:
    docker build -f Containerfile -t ironhypervisor:dev .

# Run coverage (requires cargo-tarpaulin)
coverage:
    cargo tarpaulin --workspace --exclude ih1-core --exclude ih1-boot --out html --output-dir target/coverage

# ── IH1 (Type 1 bare-metal hypervisor) — requires nightly ──

# Check ih1-core compiles for bare-metal target
ih1-check:
    cargo +nightly check -p ih1-core --target x86_64-unknown-none -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem

# Check ih1-boot compiles for bare-metal target
ih1-check-boot:
    cargo +nightly check -p ih1-boot --target x86_64-unknown-none -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem

# Run ih1-core unit tests (on host)
ih1-test:
    cargo +nightly test -p ih1-core

# Run ih1-core unit tests with output
ih1-test-verbose:
    cargo +nightly test -p ih1-core -- --nocapture

# Build ih1-core for bare-metal target
ih1-build:
    cargo +nightly build -p ih1-core --target x86_64-unknown-none -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem

# Build ih1-boot UEFI disk image
ih1-build-boot:
    cargo +nightly build -p ih1-boot --target x86_64-unknown-none -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem

# Run clippy on ih1-core (nightly)
ih1-lint:
    cargo +nightly clippy -p ih1-core --target x86_64-unknown-none -Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -- -D warnings

# Full IH1 CI equivalent
ih1-ci: ih1-check ih1-check-boot ih1-test ih1-lint

# Build IH1 UEFI disk image (debug)
ih1-image:
    python tools/mk-ih1-image.py

# Build IH1 UEFI disk image (release)
ih1-image-release:
    python tools/mk-ih1-image.py --release
