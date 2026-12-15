set shell := ["bash", "-euo", "pipefail", "-c"]

# Download and patch .deps/webrtc-sctp for non-Nix builds
prepare-deps *args:
    ./scripts/prepare-deps.sh {{args}}

# Format the client, test drivers and package
fmt:
    cargo fmt --all
    ruff format tests
    alejandra -q flake.nix

fmt-check:
    cargo fmt --all --check
    ruff format --check tests
    alejandra --check flake.nix

lint:
    cargo clippy --locked --all-targets -- -D warnings
    ruff check tests

# Run offline Rust tests, including the simulated input helpers
test:
    cargo test --locked

check: fmt-check lint test

# Build the client and both media and input workers
build-native:
    cargo build --release --locked --bins

# Verify apps, typing and ink on a private Wayland display, without signaling
test-headless *args: build-native
    cargo build --release --locked --example replay
    nix develop .#headless --command python3 tests/headless.py {{args}}

# Exercise browser controls, pending permissions, signaling cancellation and cleanup
test-ui *args: build-native
    python3 tests/ui_lifecycle.py {{args}}

# Decode real loopback Opus packets and measure the tone on a private speaker
test-audio:
    python3 tests/voice.py

# Explicitly use the live service on an isolated display
test-live *args: build-native
    nix develop .#headless --command python3 tests/headless.py --live {{args}}

# Run the live two-click sandbox task
run-sandbox: build-native
    target/release/freefall

# Serve the manual browser UI with Wayland capture and overlays
run-linux-ui port="0": build-native
    target/release/freefall --mode linux --ui --port {{port}}

# Run a brief Wayland session with input disabled
run-linux-dry: build-native
    target/release/freefall --mode linux --fps 5 --timeout 15 --prompt "Move the mouse to the center of the screen, do not click anything, then stop."
