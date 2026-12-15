set shell := ["bash", "-euo", "pipefail", "-c"]

# Format Python and Nix files
fmt:
    ruff format src tests
    alejandra -q flake.nix

# Verify formatting without modifying files
fmt-check:
    ruff format --check src tests
    alejandra --check flake.nix

# Lint Python code
lint:
    ruff check src tests

# Run offline unit tests
test:
    PYTHONPATH=src python3 -m unittest discover -s tests -v

# Run all checks
check: fmt-check lint test

# Run the live 2-step headless sandbox PoC (requires ~/.codex/auth.json + Chrome)
run-sandbox:
    PYTHONPATH=src python3 -m skydive_linux.cli --mode sandbox

# Run interactive Chrome UI with live mic + Wayland capture (dry-run by default)
run-linux-ui port="8765":
    PYTHONPATH=src python3 -m skydive_linux.cli --mode linux --ui --port {{port}}

# Run headless Wayland dry-run smoke test
run-linux-dry:
    PYTHONPATH=src python3 -m skydive_linux.cli --mode linux --fps 5 --timeout 15 --prompt "Move the mouse to the center of the screen, do not click anything, then stop."
