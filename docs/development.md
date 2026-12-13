# Development & Build from Source

## Prerequisites

- **Rust**: `>= 1.88` (Edition 2024).
- **BoringSSL build toolchain** (required by `wreq` / `boring2`):
  - **Windows (MSVC)**: Visual Studio Build Tools (C++), `cmake`, `nasm`, `perl` (e.g. Strawberry Perl), and LLVM (`clang` / `libclang`).
  - **Linux**: `build-essential`, `cmake`, `ninja-build`, `clang`, `libclang-dev`, `perl` (plus `nasm` on `x86_64`).
  - **macOS**: Xcode Command Line Tools, `cmake`, `ninja` (plus `nasm` on `x86_64`).
- **Python wheel (optional)**: Python `>= 3.9`, `maturin>=1.7,<2.0`, `numpy>=1.24`.
- **Optional runtime tools**: `gdalwarp` (only needed for `--crs` non-native reprojection) and `gdal_translate` (`--cog` prefers GDAL, automatically falling back to pure-Rust streaming tiled overviews). Check via `gehi doctor`.

## Build & Test

```bash
# 1. Build release CLI binary (`target/release-cli/gehi` or `gehi.exe`, slimmed with panic=abort)
cargo build --profile release-cli -p gehi-cli
# (Windows MSVC release link-time stripping: $env:RUSTFLAGS="-C link-arg=/OPT:REF -C link-arg=/OPT:ICF")

# 2. Build & install Python abi3-py39 wheel (Python 3.9–3.13+)
maturin build --release -m crates/gehi-py/Cargo.toml --out target/wheels
pip install --force-reinstall target/wheels/gehi-*.whl

# 3. Run full Rust + Python + Skill contract test suites
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
ruff check python examples skills/gehi/scripts
pytest python/tests -v
```

## Workspace Architecture

```text
GEHi/
├── Cargo.toml                  # Rust workspace (v1.1.0, edition 2024, MSRV 1.88)
├── pyproject.toml              # maturin abi3-py39 wheel, ruff & mypy config
├── .claude-plugin/             # Claude Code plugin & marketplace manifests
├── crates/
│   ├── gehi-core/              # Core async engine: Keyhole, Wayback, vector, egress, cache, raster, interactive XYZ, COG, STAC
│   ├── gehi-server/            # Local HTTP XYZ/WMTS tile & control-plane server (`axum`, Single-Flight L1, PriorityGate, SSE jobs)
│   ├── gehi-cli/               # Agent-native JSON CLI (`gehi`) & `gehi serve` daemon
│   └── gehi-py/                # PyO3 abi3-py39 Python extension (`gehi._gehi`)
├── python/                     # Python package, .pyi type stubs, pytest & skill contract suites
├── examples/                   # Runnable Python workflow examples
├── skills/gehi/                # Strict progressive-disclosure AI Agent Skill (agentskills.io)
└── docs/                       # Supplementary documentation (this file & Agent Skill install guide)
```
