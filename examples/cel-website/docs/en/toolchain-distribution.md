# Packaging the Cel Toolchain (Windows / Linux / macOS)

This guide explains how to build cross-platform release archives of the **official Cel toolchain**, the required build-host environment, the layout of the release archive (including two-tier precompiled standard library mounting), target deployment requirements, and post-build verification.

For the single-binary `cel` footprint contract, automatic `cbin` mounting across official libraries, and package formats, see [Packaging, Distribution, and Build Artifact Architecture](../system-design/packaging-and-distribution-architecture.md).

## 1. Packaging Host Requirements

Because Cel executes uniformly through its embedded **Cranelift JIT + managed VM** and has retired the external LLVM AOT compilation chain (`cel build`), **neither packaging hosts nor deployment machines need LLVM `clang` installed** (only a standard host C compiler and linker are needed by Cargo when building native Rust crate dependencies such as `ring` and `mimalloc`).

### 1. Windows (`x86_64-pc-windows-msvc`)

| Dependency | Requirement | Installation |
| --- | --- | --- |
| **Rust toolchain** | `rustup` and stable `rustc` / `cargo` matching the workspace and `Cargo.lock` | Run `rustup target add x86_64-pc-windows-msvc` after installation. |
| **C/C++ linker tools** | Visual Studio 2022 Build Tools (**Desktop development with C++** + Windows 10/11 SDK) | Installed via Visual Studio Installer so Cargo can link the host binary and system libraries. |
| **Shell** | PowerShell 5.1+ or PowerShell 7 (`pwsh`) | Supplies `Compress-Archive` and `Get-FileHash`. |

> **Offline builds**: Before passing `-Offline` in an air-gapped environment, pre-populate the Cargo cache on a connected machine with `cargo fetch --locked --target x86_64-pc-windows-msvc`.

### 2. Linux (`x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu`)

| Dependency | Requirement | Installation |
| --- | --- | --- |
| **Rust toolchain** | `rustup` and stable `rustc` / `cargo` | Add the target: `rustup target add x86_64-unknown-linux-gnu`. |
| **C compiler & system linker** | `gcc` (or `cc`) + `libc` development headers + `pkg-config` | Debian/Ubuntu: `sudo apt update && sudo apt install -y build-essential pkg-config`<br>RHEL/Rocky/Fedora: `sudo dnf groupinstall -y "Development Tools"` |
| **Archive & checksum tools** | `tar`, `gzip`, `sha256sum` (or `shasum`) | Usually preinstalled; otherwise install `tar gzip coreutils`. |

- **glibc baseline compatibility**: Production Linux x64 releases should be built inside an older glibc baseline container (such as `manylinux_2_28_x86_64` / AlmaLinux 8, glibc 2.28) so binaries run directly on RHEL/Rocky 8+, Ubuntu 20.04+, and Debian 11+ while retaining full `mimalloc` and dynamic NIF `dlopen` support.
- **Static musl builds**: For a zero-glibc static binary, install `musl-tools` and pass `--target x86_64-unknown-linux-musl` (note that purely static `musl` binaries cannot dynamically `dlopen` external NIF libraries).

### 3. macOS (`aarch64-apple-darwin` / `x86_64-apple-darwin`)

- Install Xcode Command Line Tools (`xcode-select --install`) and `rustup`, add `aarch64-apple-darwin` or `x86_64-apple-darwin`, and run `./scripts/release-macos.sh`.

## 2. One-Command Packaging Scripts

### Windows (`.zip` + `.zip.sha256`)

```powershell
# Standard build + tests/stdlib smoke tests + third-party license collection
.\scripts\release-windows.ps1

# Clean earlier artifacts and write to a custom directory
.\scripts\release-windows.ps1 -Clean -OutputDirectory dist

# Offline build / skip smoke tests
.\scripts\release-windows.ps1 -Clean -Offline -SkipTests
```

### Linux / macOS (`.tar.gz` + `.tar.gz.sha256`)

```bash
# Standard Linux build (defaults to x86_64-unknown-linux-gnu) + tests/stdlib smoke tests
./scripts/release-linux.sh --clean --out dist

# Linux ARM64 or musl targets
./scripts/release-linux.sh --clean --target aarch64-unknown-linux-gnu
./scripts/release-linux.sh --clean --target x86_64-unknown-linux-musl

# macOS Apple Silicon / Intel builds
./scripts/release-macos.sh --clean --out dist --target aarch64-apple-darwin
./scripts/release-macos.sh --clean --out dist --target x86_64-apple-darwin --skip-tests
```

## 3. Archive Layout and Two-Tier Official Library Mounting

Windows produces `cel-<version>-windows-x64.zip`, Linux produces `cel-<version>-linux-<arch>.tar.gz`, and macOS produces `cel-<version>-macos-<arch>.tar.gz`:

```text
cel-<version>-<platform>/
├── cel(.exe)                    # Primary executable: compiler, managed VM/JIT runtime, LSP, Shell, test runner & hot-upgrade manager (embeds std/*.ccm)
├── cel-noded(.exe)              # Lightweight distributed node discovery daemon
├── lib/                         # Official multi-directory feature libraries (analogous to Erlang/OTP lib/<app>/ebin)
│   ├── std/
│   │   └── src/*.cer            # Core std sources for IDE / cel lsp go-to-definition (runtime uses embedded std/*.ccm)
│   └── <feature>/               # Official feature libraries outside std (precompiled .cer -> cbin/*.ccm during packaging)
│       ├── cbin/*.ccm           # Precompiled bytecode automatically mounted via relative code:add_pathz at startup
│       └── src/*.cer            # Optional bundled sources for LSP navigation
├── examples/
│   └── http-service/
│       ├── main.cer             # Ready-to-run reference HTTP service
│       └── service.conf
├── README.md                    # Deployment and usage guide
├── BUILD-INFO.json              # Version, target triple, rustc/cargo versions, Cargo.lock SHA-256
├── THIRD-PARTY-NOTICES.txt      # Third-party dependency and license inventory (plus licenses/ on Windows)
└── SHA256SUMS.txt               # SHA-256 manifest for every file in the archive
```

**Two-tier official library layout**:
- **Embedded core `std`**: Modules under `std` are precompiled to `.ccm` and embedded directly inside `cel(.exe)` so even a standalone copied binary runs core programs out of the box.
- **External `lib/<feature>/cbin` with relative auto-mounting**: Official `.cer` feature packages outside `std` compile into `lib/<feature>/cbin/*.ccm` during release packaging. At startup, `cel(.exe)` resolves `canonicalize(current_exe())` and automatically appends `./lib/*/cbin` to the module search path (equivalent to `code:add_pathz`) with zero environment variable setup.

## 4. Deployment Host Requirements

| Workload | Windows Target | Linux Target | macOS Target |
| --- | --- | --- | --- |
| **Direct `.cer` runs, `.cpl` bundles, `.cps` scripts, `.cpr` signed services, `cel test` / `shell` / `lsp`** | Windows x64 + Microsoft Visual C++ Redistributable (`VCRUNTIME140.dll`); **no** Rust or Clang needed | `glibc` >= build baseline (glibc >= 2.28 on CI builds; zero external dependencies on `musl`); **no** Rust or Clang needed | macOS 12+ (arm64 / x64); **no** Xcode or Clang needed |

## 5. Pre-Release Verification

```powershell
# Verify Windows archive hash, versions, and standard library smoke tests
Get-FileHash .\dist\cel-*-windows-x64.zip -Algorithm SHA256
.\dist\cel-*-windows-x64\cel.exe --version
.\dist\cel-*-windows-x64\cel-noded.exe --version
.\dist\cel-*-windows-x64\cel.exe test tests/stdlib
```

```bash
# Verify Linux / macOS archive checksum and versions
cd dist
sha256sum -c cel-*-linux-x64.tar.gz.sha256
tar -xzf cel-*-linux-x64.tar.gz
./cel-*-linux-x64/cel --version
./cel-*-linux-x64/cel-noded --version
```
