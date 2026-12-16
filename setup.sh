#!/bin/sh
# setup.sh - Development environment setup for rtp-engine
#
# Usage: ./setup.sh

set -e

echo "=== rtp-engine development setup ==="
echo ""

# Detect OS
OS="$(uname -s)"

# 1. Check Rust toolchain
echo "[1/5] Checking Rust toolchain..."
if ! command -v rustup >/dev/null 2>&1; then
    echo "  rustup not found. Installing..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    . "$HOME/.cargo/env"
fi

rustup update stable --no-self-update
rustup component add --toolchain stable rustfmt clippy
rustc +stable --version

# 2. Install system dependencies
echo ""
echo "[2/5] Installing system dependencies..."
case "$OS" in
    Linux)
        if command -v apt-get >/dev/null 2>&1; then
            echo "  Detected Debian/Ubuntu"
            sudo apt-get update -qq
            sudo apt-get install -y build-essential cmake libasound2-dev pkg-config meson ninja-build
        elif command -v dnf >/dev/null 2>&1; then
            echo "  Detected Fedora/RHEL"
            sudo dnf install -y gcc-c++ cmake alsa-lib-devel pkgconf-pkg-config meson ninja-build
        elif command -v pacman >/dev/null 2>&1; then
            echo "  Detected Arch Linux"
            sudo pacman -S --noconfirm base-devel cmake alsa-lib pkgconf meson ninja
        else
            echo "  WARNING: Unknown Linux distro. Please install ALSA headers, a C/C++ toolchain, CMake, pkg-config, Meson and Ninja manually."
        fi
        ;;
    Darwin)
        if command -v brew >/dev/null 2>&1; then
            echo "  Installing build tools via Homebrew..."
            brew install cmake pkgconf meson ninja
        else
            echo "  WARNING: Homebrew not found. Install CMake, pkg-config, Meson and Ninja manually."
        fi
        ;;
    *)
        echo "  WARNING: Unsupported OS '$OS'. Please install dependencies manually."
        ;;
esac

# 3. Configure git hooks
echo ""
echo "[3/5] Configuring git hooks..."
git config core.hooksPath .githooks
echo "  Git hooks path set to .githooks/"
echo "  Pre-commit hook will run: formatting, clippy and rustdoc"

# 4. Build the project
echo ""
echo "[4/5] Building project..."
cargo +stable build --locked --all-features

# 5. Run checks
echo ""
echo "[5/5] Running checks..."
echo "  Checking formatting..."
cargo +stable fmt --all -- --check

echo "  Running clippy..."
cargo +stable clippy --locked --all-features --all-targets

echo "  Running tests..."
cargo +stable test --locked --all-features

echo ""
echo "=== Setup complete ==="
echo ""
echo "You're ready to develop! The pre-commit hook will automatically"
echo "check formatting, clippy and rustdoc before each commit."
