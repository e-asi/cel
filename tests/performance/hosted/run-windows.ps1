param(
    [ValidateRange(1, 32768)][int]$Items = 8192,
    [ValidateRange(100, 10000)][int]$Calls = 1024,
    [ValidateRange(1, 16384)][int[]]$SchedulerBudgets = @(16),
    [string]$BeforeStackless = '',
    [string]$OutputDirectory = '',
    [ValidateRange(0, 16384)][int[]]$NativeSliceBudgets = @(),
    [switch]$SkipSync
)
$ErrorActionPreference = 'Stop'
throw 'Hosted LLVM stackless/sync actor benchmarks (actor-stackless-llvm-build / actor-arb-sign) have been retired along with the LLVM AOT backend. Use tests/performance/handler-jit/run.mjs for Cranelift JIT resumable Actor handler benchmarks.'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
Push-Location $root
try {
    if (!$OutputDirectory) { $OutputDirectory = "target/hosted-bench-$([guid]::NewGuid().ToString('N'))" }
    if (Test-Path -LiteralPath $OutputDirectory) { throw "Output directory already exists: $OutputDirectory" }
    $out = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
    cargo build --release --locked -p celc --bin celc
    if ($LASTEXITCODE) { throw 'Build celc failed' }
    cargo build --release --locked -p cel-vm-actor-bridge-demo --example actor-host-bench
    if ($LASTEXITCODE) { throw 'Build hosted benchmark failed' }
    if (!$SkipSync) {
        cargo build --release --locked -p cer-native-upgrade --example actor-sync-host-bench
        if ($LASTEXITCODE) { throw 'Build synchronous hosted benchmark failed' }
    }
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cargo metadata failed' }
    $isWin = $IsWindows -or $env:OS -eq 'Windows_NT'
    $exe = if ($isWin) { '.exe' } else { '' }
    $extension = if ($isWin) { 'dll' } else { 'so' }
    $prefix = if ($isWin) { '' } else { 'lib' }
    $target = if ($isWin) { 'x86_64-pc-windows-msvc' } else { 'x86_64-unknown-linux-gnu' }
    $compiler = Join-Path $metadata.target_directory "release/celc$exe"
    $worker = Join-Path $metadata.target_directory "release/examples/actor-host-bench$exe"
    $syncWorker = Join-Path $metadata.target_directory "release/examples/actor-sync-host-bench$exe"
    # Fixed signing seed used only for these local benchmark packages.
    $key = Join-Path $out 'benchmark.key'
    [IO.File]::WriteAllBytes($key, [byte[]](@(83) * 32))
    if (!$isWin) {
        & chmod 600 $key
        if ($LASTEXITCODE) { throw 'Set benchmark key permissions failed' }
    }
    $source = Join-Path $PSScriptRoot 'worker.cer'
    foreach ($version in 1,2) {
        $build = Join-Path $out "v$version"
        & $compiler actor-stackless-llvm-build $source Worker $version $build
        if ($LASTEXITCODE) { throw "Build Actor v$version failed" }
        $sign = @('actor-arb-sign', $source, 'Worker', $version, 'stackless', $build,
            (Join-Path $build "actor-stackless.$extension"), $target, 'LOCAL-HOSTED-BENCHMARK',
            $key, $version, (Join-Path $out "worker-v$version.arb"))
        & $compiler @sign
        if ($LASTEXITCODE) { throw "Sign Actor v$version failed" }

        if ($SkipSync) { continue }
        $sync = Join-Path $out "sync-v$version"
        & $compiler actor-llvm-generate $source Worker $version $sync
        if ($LASTEXITCODE) { throw "Generate synchronous Actor v$version failed" }
        $syncTarget = Join-Path $out 'sync-build'
        cargo build --release --manifest-path (Join-Path $sync 'Cargo.toml') --target-dir $syncTarget
        if ($LASTEXITCODE) { throw "Build synchronous Actor v$version failed" }
        $manifest = Get-Content (Join-Path $sync 'Cargo.toml') -Raw
        $library = [regex]::Match($manifest, '(?m)^name\s*=\s*"([^"]+)"').Groups[1].Value
        $binary = Join-Path $sync "actor.$extension"
        Copy-Item -LiteralPath (Join-Path $syncTarget "release/$prefix$library.$extension") -Destination $binary
        $signSync = @('actor-arb-sign', $source, 'Worker', $version, 'sync', $sync,
            $binary, $target, 'LOCAL-HOSTED-BENCHMARK',
            $key, $version, (Join-Path $out "sync-v$version.arb"))
        & $compiler @signSync
        if ($LASTEXITCODE) { throw "Sign synchronous Actor v$version failed" }
    }
    & erlc -o $out (Join-Path $PSScriptRoot 'hosted_bench.erl')
    if ($LASTEXITCODE) { throw 'Compile Erlang benchmark failed' }
    $before = if ($BeforeStackless) { (Resolve-Path -LiteralPath $BeforeStackless).Path }
    $rows = foreach ($budget in $SchedulerBudgets) {
        if ($before) {
            $beforeArgs = @((Join-Path $before 'worker-v1.arb'), (Join-Path $before 'worker-v2.arb'),
                (Join-Path $out "cache-before-$budget"), $Items, $Calls, $budget)
            $oldRows = & $worker @beforeArgs
            if ($LASTEXITCODE) { throw "Baseline stackless benchmark failed at budget $budget" }
            $oldRows | Where-Object { $_ -like 'cel_actor_stackless_*' } | ForEach-Object {
                "$budget," + ($_ -replace '^cel_actor_stackless_', 'cel_actor_stackless_before_')
            }
        }
        $arguments = @((Join-Path $out 'worker-v1.arb'), (Join-Path $out 'worker-v2.arb'),
            (Join-Path $out "cache-$budget"), $Items, $Calls, $budget)
        $newRows = & $worker @arguments
        if ($LASTEXITCODE) { throw "Hosted cel benchmark failed at budget $budget" }
        $newRows | Select-Object -Skip 1 | ForEach-Object { "$budget,$_" }
    }
    if ($NativeSliceBudgets.Count) {
        foreach ($mode in 'native', 'mixed') {
            $tuningRows = foreach ($budget in $SchedulerBudgets) {
                foreach ($steps in $NativeSliceBudgets) {
                    $arguments = @((Join-Path $out 'worker-v1.arb'), (Join-Path $out 'worker-v2.arb'),
                        (Join-Path $out "cache-$budget"), $Items, $Calls, $budget, $mode, $steps)
                    $sample = & $worker @arguments
                    if ($LASTEXITCODE) { throw "Hosted $mode benchmark failed at $budget/$steps" }
                    "$budget,$steps,$($sample[1])"
                }
            }
            @("scheduler_budget,native_steps,$($sample[0])"; $tuningRows) |
                Set-Content -LiteralPath (Join-Path $out "$mode-slices.csv")
        }
    }
    $syncRows = @()
    if (!$SkipSync) {
        $syncArgs = @((Join-Path $out 'sync-v1.arb'), (Join-Path $out 'sync-v2.arb'),
            (Join-Path $out 'sync-cache'), $Items, $Calls)
        $syncRows = & $syncWorker @syncArgs
        if ($LASTEXITCODE) { throw 'Hosted synchronous cel benchmark failed' }
    }
    $erlang = & erl -noshell +S 2:2 -pa $out -s hosted_bench main -extra $Items $Calls
    if ($LASTEXITCODE) { throw 'Hosted Erlang benchmark failed' }
    & erl -noshell +S 2:2 -eval 'io:put_chars(erlang:system_info(system_version)), io:write(erlang:system_info(os_monotonic_time_source)), io:nl(), halt().' |
        Set-Content -LiteralPath (Join-Path $out 'erlang-clock.txt')
    if ($LASTEXITCODE) { throw 'Record Erlang clock failed' }
    @('scheduler_budget,backend,items,calls,requests_per_second,p50_us,p95_us,p99_us';
        $rows; ($syncRows + $erlang | ForEach-Object { ",$_" })) |
        Set-Content -LiteralPath (Join-Path $out 'comparison.csv')
    Get-Content -LiteralPath (Join-Path $out 'comparison.csv')
}
finally {
    Pop-Location
}
