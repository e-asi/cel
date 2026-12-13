#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."

CLANG_BIN="${CEL_CLANG:-clang}"
if ! command -v "$CLANG_BIN" >/dev/null 2>&1; then
  echo "error: clang not found (set CEL_CLANG or install clang >= 15)" >&2
  exit 1
fi
CLANG_PATH="$(command -v "$CLANG_BIN")"
export CEL_CLANG="$CLANG_PATH"
"$CLANG_PATH" --version

TIMEOUT_SECONDS="${CEL_NATIVE_TIMEOUT:-10}"

cargo build --locked -p celc -p cel -p cel-value-runtime

TARGET_DIR="$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
COMPILER="$TARGET_DIR/debug/celc"
CEL="$TARGET_DIR/debug/cel"
VALUE_RUNTIME="$TARGET_DIR/debug/libcel_value_runtime.a"
OUT_DIR="$TARGET_DIR/compiler-smoke-linux"
mkdir -p "$OUT_DIR"

run_case() {
  local name="$1"
  local ll="$2"
  local expected_exit="$3"
  local level
  for level in 0 2; do
    local exe="$OUT_DIR/${name}-O${level}"
    "$CLANG_PATH" -x ir -Wno-override-module "-O${level}" "$ll" \
      -x none "$VALUE_RUNTIME" -ldl -lpthread -lm -o "$exe"
    set +e
    timeout "${TIMEOUT_SECONDS}s" "$exe" >/dev/null 2>&1
    local status=$?
    set -e
    if [ "$status" -eq 124 ]; then
      echo "error: native execution timed out: ${name} -O${level}" >&2
      exit 1
    fi
    if [ "$status" -ne "$expected_exit" ]; then
      echo "error: unexpected exit for ${name} -O${level}: got ${status}, expected ${expected_exit}" >&2
      exit 1
    fi
  done
}

# 1. Single-file example suites (expect exit 0)
count=0
for dir in examples/tagged-native examples/mixed-native examples/hello examples/generic-scalar; do
  while IFS= read -r src; do
    base="$(basename "$src" .cer)"
    name="$(basename "$dir")-${base}"
    ll="$OUT_DIR/${name}.ll"
    "$COMPILER" emit-llvm "$src" "$ll"
    run_case "$name" "$ll" 0
    count=$((count + 1))
  done < <(find "$dir" -maxdepth 1 -type f -name '*.cer' | sort)
done

# 2. Module projects (expect exit 0)
for project in module-project tagged-project mixed-project; do
  ll="$OUT_DIR/${project}.ll"
  "$COMPILER" emit-project-llvm "examples/${project}" app.main "$ll"
  run_case "$project" "$ll" 0
  count=$((count + 1))
done

# 3. Native checks cases.json (Windows STATUS_ILLEGAL_INSTRUCTION -1073741795 maps to Linux SIGILL 132)
CASES_TSV="$OUT_DIR/native-checks.tsv"
python3 - << 'PY' > "$CASES_TSV"
import json
with open("examples/native-checks/cases.json") as f:
    for item in json.load(f):
        print(f"{item['source']}\t{item['exit']}\t{item.get('maxHeapBytes', '')}")
PY

while IFS=$'\t' read -r src expected quota; do
  name="native-checks-$(basename "$src" .cer)"
  ll="$OUT_DIR/${name}.ll"
  if [ -n "$quota" ]; then
    CEL_MAX_HEAP_BYTES="$quota" "$COMPILER" emit-llvm "examples/native-checks/${src}" "$ll"
  else
    "$COMPILER" emit-llvm "examples/native-checks/${src}" "$ll"
  fi
  if [ "$expected" = "-1073741795" ]; then
    expected=132
  fi
  run_case "$name" "$ll" "$expected"
  count=$((count + 1))
done < "$CASES_TSV"

# 4. Extended types & mutual tail call lowering
"$COMPILER" emit-llvm examples/collections/extended-types.cer "$OUT_DIR/extended-types.ll"
run_case "extended-types" "$OUT_DIR/extended-types.ll" 42
count=$((count + 1))

MUTUAL_LL="$OUT_DIR/mutual-tail.ll"
"$COMPILER" emit-llvm tests/integration/mutual-tail.cer "$MUTUAL_LL"
if grep -q 'call i64 @cel_rotate(' "$MUTUAL_LL"; then
  echo "error: native mutual tail calls must lower to jumps (found call to @cel_rotate)" >&2
  exit 1
fi
walk_calls="$(grep -c 'call i64 @cel_walk(' "$MUTUAL_LL" || true)"
if [ "$walk_calls" -ne 1 ]; then
  echo "error: expected exactly 1 call to @cel_walk, got ${walk_calls}" >&2
  exit 1
fi
run_case "mutual-tail" "$MUTUAL_LL" 42
count=$((count + 1))

# 5. Public `cel build` end-to-end checks (including float math & value-runtime linking)
"$CEL" build examples/hello-stdout/main.cer "$OUT_DIR/hello-stdout"
hello_out="$("$OUT_DIR/hello-stdout")"
if [ "$hello_out" != "hello from cel" ]; then
  echo "error: unexpected hello-stdout output: $hello_out" >&2
  exit 1
fi

"$CEL" build examples/native-checks/floats.cer "$OUT_DIR/floats-e2e"
set +e
"$OUT_DIR/floats-e2e" >/dev/null 2>&1
floats_rc=$?
set -e
if [ "$floats_rc" -ne 42 ]; then
  echo "error: unexpected floats-e2e exit: $floats_rc (expected 42)" >&2
  exit 1
fi

"$CEL" build examples/dynamic-values/main.cer "$OUT_DIR/dynamic-values"
dyn_out="$("$OUT_DIR/dynamic-values")"
if [ "$dyn_out" != "removed=99; last=38; clone length=21; heap string bytes=768" ]; then
  echo "error: unexpected dynamic-values output: $dyn_out" >&2
  exit 1
fi

"$CEL" build examples/comprehensions/main.cer "$OUT_DIR/comprehensions"
"$OUT_DIR/comprehensions" >/dev/null

# 6. Parity rejection check for float main
set +e
checked="$("$COMPILER" check tests/integration/native-main-float.cer 2>&1)"
check_rc=$?
built="$("$COMPILER" build tests/integration/native-main-float.cer "$OUT_DIR/invalid-float-main" 2>&1)"
build_rc=$?
set -e
if [ "$check_rc" -ne 1 ] || [[ "$checked" != MainFloatReturn:* ]]; then
  echo "error: expected check to reject float main with MainFloatReturn:, got rc=$check_rc out=$checked" >&2
  exit 1
fi
if [ "$build_rc" -ne 1 ] || [ "$built" != "$checked" ]; then
  echo "error: native check and build disagree on float main: rc=$build_rc out=$built" >&2
  exit 1
fi

echo "Linux native AOT smoke passed: ${count} O0/O2 cases + 4 cel build e2e checks + float-main parity check."
