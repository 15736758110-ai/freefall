set shell := ["bash", "-euo", "pipefail", "-c"]

# Format Python, Rust and Nix files
fmt:
    ruff format src tests
    cargo fmt --manifest-path native/Cargo.toml --all
    alejandra -q flake.nix

# Verify formatting without modifying files
fmt-check:
    ruff format --check src tests
    cargo fmt --manifest-path native/Cargo.toml --all --check
    alejandra --check flake.nix

# Lint the client and transport
lint:
    ruff check src tests
    cargo clippy --manifest-path native/Cargo.toml --locked --all-targets -- -D warnings

# Run offline unit tests
test:
    PYTHONPATH=src python3 -m unittest discover -s tests -v
    cargo test --manifest-path native/Cargo.toml --locked

# Run all checks
check: fmt-check lint test

# Build the native WebRTC worker
build-native:
    cargo build --release --locked --manifest-path native/Cargo.toml

# Verify apps, typing and ink on a private Wayland display, without a service connection
test-headless *args: build-native
    cargo build --release --locked --manifest-path native/Cargo.toml --example replay
    nix develop .#headless --command python3 tests/headless.py {{args}}

# Exercise the browser controls, pending permissions, signaling cancellation and cleanup
test-ui *args:
    PYTHONPATH=src python3 tests/ui_lifecycle.py {{args}}

# Decode real loopback Opus packets and measure the tone on a private speaker
test-audio:
    python3 tests/voice.py

# Explicitly use the live service on an isolated display
test-live *args: build-native
    nix develop .#headless --command python3 tests/headless.py --live {{args}}

# Run the live two-click sandbox task
run-sandbox: build-native
    PATH="$PWD/native/target/release:$PATH" PYTHONPATH=src python3 -m freefall --transport rust

# Run interactive Chrome UI with live mic + Wayland capture (dry-run by default)
run-linux-ui port="0":
    PYTHONPATH=src python3 -m freefall.cli --mode linux --ui --port {{port}}

# Run headless Wayland dry-run smoke test
run-linux-dry:
    PYTHONPATH=src python3 -m freefall.cli --mode linux --fps 5 --timeout 15 --prompt "Move the mouse to the center of the screen, do not click anything, then stop."
