param(
    [string]$Cel,
    [switch]$PerOperation,
    [string[]]$Cases,
    [ValidateRange(1, 10000)][int]$Repetitions = 20,
    [ValidateRange(1, 65536)][int]$Size = 32,
    [ValidateRange(1, 100)][int]$Trials = 3,
    [ValidateRange(1, 64)][int]$Schedulers = 2,
    [Int64]$CpuMask = 0,
    [string]$Output,
    [switch]$WithRust,
    [switch]$WithCpp,
    [ValidateRange(0, 60000)][int]$MinBatchMs = 0
)
$ErrorActionPreference = 'Stop'
# Inspect native exit codes below so Cel's JSON diagnostic survives a failing run.
$PSNativeCommandUseErrorActionPreference = $false
if ($WithRust -and -not $PerOperation) { throw '-WithRust requires -PerOperation' }
$available = if ($PerOperation) {
    @('vector', 'struct', 'list', 'map', 'set', 'ordset', 'queue', 'stack', 'table', 'ordered_table', 'atomic', 'process_dict')
} else {
    @('vector', 'map', 'set', 'queue', 'table', 'atomic', 'glock', 'glock_batch')
}
if (-not $Cases) { $Cases = $available }
if ($WithCpp -and (!$PerOperation -or $Cases -notcontains 'struct')) { throw '-WithCpp requires the per-operation struct workload' }
foreach ($caseName in $Cases) {
    if ($caseName -cnotin $available) { throw "Unknown case '$caseName' for this benchmark mode" }
}
$celEntry = if ($PerOperation) { 'crud' } else { 'bench' }
$erlEntry = if ($PerOperation) { 'paired_crud' } else { 'paired_measure' }
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
if (-not $Cel) {
    $name = if ($IsWindows -or $env:OS -eq 'Windows_NT') { 'cel.exe' } else { 'cel' }
    $Cel = Join-Path $root "target/release/$name"
}
$Cel = (Resolve-Path -LiteralPath $Cel).Path
if ($Output) { $Output = [IO.Path]::GetFullPath($Output) }
$erl = (Get-Command erl -ErrorAction Stop).Source
$erlc = (Get-Command erlc -ErrorAction Stop).Source
$work = Join-Path $root 'target/measure-paired'
$beam = Join-Path $work 'beam'
New-Item -ItemType Directory -Path $beam -Force | Out-Null
$sources = @((Join-Path $PSScriptRoot 'erlang/utTc.erl'), (Join-Path $PSScriptRoot 'erlang/paired_measure.erl'))
if ($PerOperation) { $sources += Join-Path $PSScriptRoot 'erlang/paired_crud.erl' }
& $erlc -o $beam @sources
if ($LASTEXITCODE -ne 0) { throw 'Erlang benchmark compilation failed' }

if ($WithRust) {
    $rustc = (Get-Command rustc -ErrorAction Stop).Source
    $rustName = if ($IsWindows -or $env:OS -eq 'Windows_NT') { 'rust-crud.exe' } else { 'rust-crud' }
    $rustCrud = Join-Path $work $rustName
    & $rustc --edition=2021 -O -C target-cpu=native (Join-Path $PSScriptRoot 'rust/paired_crud.rs') -o $rustCrud
    if ($LASTEXITCODE -ne 0) { throw 'Rust benchmark compilation failed' }
}

if ($WithCpp) {
    $cxx = if ($env:CXX) { $env:CXX } else { 'clang++' }
    $suffix = if ($IsWindows -or $env:OS -eq 'Windows_NT') { '.exe' } else { '' }
    $cppCrud = Join-Path $work "cpp-struct-crud$suffix"
    & $cxx -std=c++20 -O3 -march=native (Join-Path $PSScriptRoot 'struct_crud.cpp') -o $cppCrud
    if ($LASTEXITCODE -ne 0) { throw 'C++ struct benchmark compilation failed' }
}

$codePaths = @('-pa', $beam)
if ($Cases -contains 'glock' -or $Cases -contains 'glock_batch') {
    $source = Join-Path $PSScriptRoot 'erlang/eglock'
    $eglock = Join-Path $work 'eglock'
    New-Item -ItemType Directory -Path $eglock -Force | Out-Null
    foreach ($item in @('src', 'c_src', 'LICENSE', 'rebar.config')) {
        Copy-Item -LiteralPath (Join-Path $source $item) -Destination $eglock -Recurse -Force
    }
    if ($IsLinux) {
        $otpRoot = & $erl +S 1:1 -noshell -eval 'io:put_chars(code:root_dir()),halt().'
        if ($LASTEXITCODE) { throw 'Could not locate Erlang headers' }
        $headers = Join-Path $otpRoot 'usr/include'
        if (!(Test-Path (Join-Path $headers 'erl_nif.h'))) { throw "Missing erl_nif.h under $headers" }
        $cxx = if ($env:CXX) { $env:CXX } else { 'c++' }
        $priv = (New-Item -ItemType Directory -Path "$eglock/priv" -Force).FullName
        $appEbin = (New-Item -ItemType Directory -Path "$eglock/ebin" -Force).FullName
        & $cxx -std=c++20 -O3 -fPIC -shared -I $headers "$eglock/c_src/eNifLock/eNifLock.cc" -o "$priv/eNifLock.so"
        if ($LASTEXITCODE) { throw 'eGLock NIF build failed' }
        & $erlc -o $appEbin "$eglock/src/eGLock.erl" "$eglock/src/eNifLock.erl"
        if ($LASTEXITCODE) { throw 'eGLock Erlang build failed' }
    } else {
        Push-Location $eglock
        try {
            $buildLog = & rebar3 compile 2>&1
            if ($LASTEXITCODE -ne 0) { throw ($buildLog -join [Environment]::NewLine) }
            $buildLog | Set-Content -LiteralPath (Join-Path $work 'eglock-build.log') -Encoding utf8
        } finally { Pop-Location }
        # On a fresh Windows build rebar3 may create its private directory before
        # the compile hook produces the DLL. Use the app's actual sibling priv.
        $appEbin = Join-Path $eglock 'ebin'
        New-Item -ItemType Directory -Path $appEbin -Force | Out-Null
        Copy-Item -Path (Join-Path $eglock '_build/default/lib/eGLock/ebin/*') -Destination $appEbin -Force
    }
    $codePaths += @('-pa', $appEbin)
}

function Format-Stats($stats, [string]$runtime, [string]$caseName, [int]$trial, [string]$operation, $execution, [int]$effectiveReps) {
    if ([long]$stats.count -ne $effectiveReps) { throw "Unexpected sample count for $runtime $caseName (got $($stats.count), expected $effectiveReps)" }
    $rate = if ($runtime -ne 'cel') { $stats.ops_per_second }
            elseif ($stats.ops_per_second.variant -eq 'Some') { [long]$stats.ops_per_second.value }
            else { $null }
    $wallNs = [long]$stats.wall_ns
    $minNs = [long]$stats.min_ns
    $row = [ordered]@{
        runtime = $runtime; case = $caseName; trial = $trial; size = $Size; samples = $effectiveReps
        effective_repetitions = $effectiveReps; zero_min_ns = ($minNs -le 0)
        wall_ns = $wallNs; min_ns = $minNs; max_ns = [long]$stats.max_ns
        avg_ns = [long]$stats.avg_ns; p50_ns = [long]$stats.p50_ns; p90_ns = [long]$stats.p90_ns
        p95_ns = [long]$stats.p95_ns; p99_ns = [long]$stats.p99_ns; batches_per_second = $rate
    }
    if ($execution) {
        $row.backend = $execution.backend
        $row.jit_frames = $execution.jitFrames
        $row.metered = $execution.metered
    }
    if ($operation) {
        $row.operation = $operation
        $items = [long]$effectiveReps * $Size
        $row.ns_per_item = if ($wallNs -gt 0) { $wallNs / $items } else { $null }
        $row.items_per_second = if ($wallNs -gt 0) { $items * 1e9 / $wallNs } else { $null }
    }
    $row | ConvertTo-Json -Compress
}

function Invoke-CaseOnce([string]$runtime, [string]$caseName, [int]$trial, [int]$effectiveReps) {
    if ($runtime -eq 'cel') {
        $raw = & $Cel run-project $PSScriptRoot $celEntry --json -- $caseName $effectiveReps $Size
        $status = $LASTEXITCODE
        $packet = ($raw -join "`n") | ConvertFrom-Json
        if ($status -ne 0 -or -not $packet.ok -or $packet.result.value.variant -ne 'Ok') {
            throw "Cel $caseName failed: $raw"
        }
        $rows = @()
        $minWall = [long]::MaxValue
        $hasZeroMin = $false
        if ($PerOperation) {
            foreach ($phase in $packet.result.value.value) {
                $w = [long]$phase.stats.wall_ns
                if ($w -lt $minWall) { $minWall = $w }
                if ([long]$phase.stats.min_ns -le 0) { $hasZeroMin = $true }
                $rows += Format-Stats $phase.stats $runtime $caseName $trial $phase.operation $packet.stats $effectiveReps
            }
        } else {
            $minWall = [long]$packet.result.value.value.wall_ns
            $hasZeroMin = ([long]$packet.result.value.value.min_ns -le 0)
            $rows += Format-Stats $packet.result.value.value $runtime $caseName $trial '' $packet.stats $effectiveReps
        }
        return @{ rows = $rows; minWall = $minWall; hasZeroMin = $hasZeroMin }
    } else {
        if ($runtime -eq 'otp') {
            $raw = & $erl +S "${Schedulers}:$Schedulers" -noshell @codePaths -s $erlEntry main -extra $caseName $effectiveReps $Size
        } elseif ($runtime -eq 'cpp') {
            $raw = & $cppCrud $effectiveReps $Size
        } else {
            $raw = & $rustCrud $caseName $effectiveReps $Size
        }
        if ($LASTEXITCODE -ne 0) { throw "$runtime $caseName failed: $raw" }
        $rows = @()
        $minWall = [long]::MaxValue
        $hasZeroMin = $false
        foreach ($line in $raw) {
            $stats = $line | ConvertFrom-Json
            $w = [long]$stats.wall_ns
            if ($w -lt $minWall) { $minWall = $w }
            if ([long]$stats.min_ns -le 0) { $hasZeroMin = $true }
            $rows += Format-Stats $stats $runtime $caseName $trial $stats.operation $null $effectiveReps
        }
        return @{ rows = $rows; minWall = $minWall; hasZeroMin = $hasZeroMin }
    }
}

function Run-Case([string]$runtime, [string]$caseName, [int]$trial) {
    $effectiveReps = $Repetitions
    $minWallTarget = [long]$MinBatchMs * 1000000L
    $maxReps = 2000
    $doublings = 0
    while ($true) {
        $res = Invoke-CaseOnce $runtime $caseName $trial $effectiveReps
        if ($minWallTarget -le 0 -or $effectiveReps -ge $maxReps -or $doublings -ge 6) { return $res.rows }
        if ($res.minWall -ge $minWallTarget) { return $res.rows }
        $nextReps = [Math]::Min($maxReps, [Math]::Max($effectiveReps * 2, $effectiveReps + 1))
        if ($nextReps -eq $effectiveReps) { return $res.rows }
        $effectiveReps = $nextReps
        $doublings += 1
    }
}

$process = [Diagnostics.Process]::GetCurrentProcess()
$previousMask = if ($CpuMask -ne 0) { $process.ProcessorAffinity }
$previousObservability = [Environment]::GetEnvironmentVariable('CEL_BACKEND_OBSERVABILITY')
Push-Location $work
try {
    if ($CpuMask -ne 0) { $process.ProcessorAffinity = [IntPtr]$CpuMask }
    [Environment]::SetEnvironmentVariable('CEL_BACKEND_OBSERVABILITY', '1')
    $baseRuntimes = if ($WithRust) { @('cel', 'otp', 'rust') } else { @('cel', 'otp') }
    for ($trial = 1; $trial -le $Trials; $trial++) {
        foreach ($caseName in $Cases) {
            $runtimes = $baseRuntimes
            if ($WithCpp -and $caseName -eq 'struct') { $runtimes = $baseRuntimes + 'cpp' }
            $order = for ($i = 0; $i -lt $runtimes.Count; $i++) { $runtimes[($trial + $i - 1) % $runtimes.Count] }
            foreach ($runtime in $order) {
                $line = Run-Case $runtime $caseName $trial
                if ($Output) { Add-Content -LiteralPath $Output -Value $line -Encoding utf8 }
                $line
            }
        }
    }
} finally {
    [Environment]::SetEnvironmentVariable('CEL_BACKEND_OBSERVABILITY', $previousObservability)
    if ($CpuMask -ne 0) { $process.ProcessorAffinity = $previousMask }
    Pop-Location
}
