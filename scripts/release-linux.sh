#!/usr/bin/env bash
# Build and package the cel Linux release archive (.tar.gz + .sha256).
#
# Prerequisites (Linux build host):
#   1. Rust toolchain (rustup) with target (default: x86_64-unknown-linux-gnu)
#   2. C compiler & linker: gcc or clang, plus libc dev headers (build-essential / gcc)
#   3. Standard archive/hash utilities: tar, gzip, sha256sum (or shasum)
#
# Usage:
#   ./scripts/release-linux.sh
#   ./scripts/release-linux.sh --clean --out dist
#   ./scripts/release-linux.sh --target aarch64-unknown-linux-gnu --skip-tests

set -euo pipefail

OUT_DIR="target/release-dist"
TARGET_TRIPLE="x86_64-unknown-linux-gnu"
CLEAN=0
OFFLINE=0
SKIP_TESTS=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out|-o)
      OUT_DIR="$2"
      shift 2
      ;;
    --target)
      TARGET_TRIPLE="$2"
      shift 2
      ;;
    --clean)
      CLEAN=1
      shift
      ;;
    --offline)
      OFFLINE=1
      shift
      ;;
    --skip-tests)
      SKIP_TESTS=1
      shift
      ;;
    --help|-h)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      exit 1
      ;;
  esac
done

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: missing required tool '$1'. $2" >&2
    exit 1
  fi
}

require_cmd rustc "Install Rust via https://rustup.rs/"
require_cmd cargo "Install Rust via https://rustup.rs/"
require_cmd tar "Install tar (e.g. apt install tar)"
require_cmd gzip "Install gzip (e.g. apt install gzip)"

if ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1 && ! command -v clang >/dev/null 2>&1; then
  echo "error: missing C compiler/linker (cc/gcc/clang). Install build-essential or gcc." >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256_file() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  sha256_file() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  echo "error: missing sha256sum or shasum" >&2
  exit 1
fi

if command -v rustup >/dev/null 2>&1; then
  if ! rustup target list --installed | grep -qx "$TARGET_TRIPLE"; then
    echo "error: Rust target '$TARGET_TRIPLE' is not installed. Run: rustup target add $TARGET_TRIPLE" >&2
    exit 1
  fi
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$ROOT_DIR"

VERSION="$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)"
if [[ -z "$VERSION" ]]; then
  echo "error: could not determine workspace version from Cargo.toml" >&2
  exit 1
fi

case "$TARGET_TRIPLE" in
  x86_64-*-musl)  ARCH_LABEL="x64-musl" ;;
  x86_64-*)       ARCH_LABEL="x64" ;;
  aarch64-*-musl) ARCH_LABEL="arm64-musl" ;;
  aarch64-*)      ARCH_LABEL="arm64" ;;
  *)              ARCH_LABEL="$TARGET_TRIPLE" ;;
esac

mkdir -p "$OUT_DIR"
OUT_ABS="$(cd "$OUT_DIR" && pwd)"
PACKAGE_NAME="cel-${VERSION}-linux-${ARCH_LABEL}"
STAGING="${OUT_ABS}/${PACKAGE_NAME}"
ARCHIVE="${OUT_ABS}/${PACKAGE_NAME}.tar.gz"
CHECKSUM="${ARCHIVE}.sha256"
BUILD_DIR="${OUT_ABS}/build"

if [[ "$CLEAN" -eq 1 ]]; then
  rm -rf "$STAGING" "$ARCHIVE" "$CHECKSUM"
else
  for p in "$STAGING" "$ARCHIVE" "$CHECKSUM"; do
    if [[ -e "$p" ]]; then
      echo "error: release output already exists: $p (pass --clean to overwrite)" >&2
      exit 1
    fi
  done
fi

echo "==> Building ${PACKAGE_NAME} (${TARGET_TRIPLE})..."
CARGO_ARGS=(build -p cel -p cel-noded --release --target "$TARGET_TRIPLE" --locked --target-dir "$BUILD_DIR")
if [[ "$OFFLINE" -eq 1 ]]; then
  CARGO_ARGS+=(--offline)
fi
cargo "${CARGO_ARGS[@]}"

RELEASE_DIR="${BUILD_DIR}/${TARGET_TRIPLE}/release"
mkdir -p "${STAGING}/lib/std/src" "${STAGING}/examples/http-service"

for bin in cel cel-noded; do
  src_bin="${RELEASE_DIR}/${bin}"
  cp "$src_bin" "${STAGING}/${bin}"
  chmod +x "${STAGING}/${bin}"
  if [[ "$SKIP_TESTS" -eq 0 ]]; then
    reported="$("${STAGING}/${bin}" --version | tr -d '\r')"
    expected="${bin} ${VERSION}"
    if [[ "$reported" != "$expected" ]]; then
      echo "error: unexpected --version from ${bin}: got '${reported}', expected '${expected}'" >&2
      exit 1
    fi
  fi
done

cp stdlib/std/*.cer "${STAGING}/lib/std/src/"
cp stdlib/README.md "${STAGING}/lib/README.md"

# Stage 2: Precompile any external official feature directories (`stdlib/<feature>/`) into `lib/<feature>/cbin/*.ccm`
for feature_dir in stdlib/*/; do
  [[ -d "$feature_dir" ]] || continue
  feature_name="$(basename "$feature_dir")"
  [[ "$feature_name" == "std" ]] && continue
  if compgen -G "${feature_dir}*.cer" >/dev/null || [[ -d "${feature_dir}src" ]]; then
    mkdir -p "${STAGING}/lib/${feature_name}/src" "${STAGING}/lib/${feature_name}/cbin"
    if [[ -d "${feature_dir}src" ]]; then
      cp -R "${feature_dir}src/." "${STAGING}/lib/${feature_name}/src/"
    else
      cp "${feature_dir}"*.cer "${STAGING}/lib/${feature_name}/src/"
    fi
    "${STAGING}/cel" compile "${STAGING}/lib/${feature_name}" --deterministic -o "${STAGING}/lib/${feature_name}/cbin"
  fi
done
cp examples/http-service/main.cer examples/http-service/service.conf "${STAGING}/examples/http-service/"
cp docs/deployment/发布打包指南.md "${STAGING}/README.md"

if [[ "$SKIP_TESTS" -eq 0 ]]; then
  echo "==> Running stdlib smoke tests with packaged cel..."
  "${STAGING}/cel" test tests/stdlib
fi

# Generate THIRD-PARTY-NOTICES.txt (dependency inventory)
{
  echo "cel Linux release (${PACKAGE_NAME})"
  echo ""
  echo "cel workspace Cargo license declaration: MIT OR Apache-2.0"
  echo ""
  echo "Cargo dependencies resolved for ${TARGET_TRIPLE}:"
  TREE_ARGS=(tree -p cel -p cel-noded --target "$TARGET_TRIPLE" --edges normal,build --prefix none --format '{p}  ({l})' --locked)
  if [[ "$OFFLINE" -eq 1 ]]; then TREE_ARGS+=(--offline); fi
  cargo "${TREE_ARGS[@]}" | sort -u
} > "${STAGING}/THIRD-PARTY-NOTICES.txt"

RUSTC_VER="$(rustc -Vv | sed 's/"/\\"/g' | awk '{printf "%s%s", (NR>1?", ":""), "\""$0"\""}')"
CARGO_VER="$(cargo --version)"
LOCK_SHA="$(sha256_file Cargo.lock)"

cat > "${STAGING}/BUILD-INFO.json" <<EOF
{
  "version": "${VERSION}",
  "target": "${TARGET_TRIPLE}",
  "profile": "release",
  "cargo": "${CARGO_VER}",
  "rustc": [${RUSTC_VER}],
  "cargoLockSha256": "${LOCK_SHA}"
}
EOF

(
  cd "$STAGING"
  find . -type f ! -name 'SHA256SUMS.txt' | sed 's|^\./||' | LC_ALL=C sort | while IFS= read -r rel; do
    printf '%s  %s\n' "$(sha256_file "$rel")" "$rel"
  done > SHA256SUMS.txt
)

echo "==> Archiving ${ARCHIVE}..."
tar -C "$OUT_ABS" -czf "$ARCHIVE" "$PACKAGE_NAME"
ARCHIVE_SHA="$(sha256_file "$ARCHIVE")"
printf '%s  %s.tar.gz\n' "$ARCHIVE_SHA" "$PACKAGE_NAME" > "$CHECKSUM"

echo "Done:"
echo "  Archive : ${ARCHIVE}"
echo "  SHA-256 : ${CHECKSUM} (${ARCHIVE_SHA})"
