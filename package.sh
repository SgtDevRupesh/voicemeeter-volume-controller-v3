#!/bin/sh
# Builds dist/VVC.exe (portable) and dist/VVC-Setup.exe (the same file; the name makes it install).
set -e
cargo test
cargo build --release
mkdir -p dist
cp target/release/VVC.exe dist/VVC.exe
cp target/release/VVC.exe dist/VVC-Setup.exe
