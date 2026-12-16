#Requires -Version 5.1
param(
    [ValidateSet('All', 'Tables', 'Timers', 'Compare')][string]$Suite = 'All',
    [switch]$Full,
    [ValidateRange(1, 20)][int]$Trials = $(if ($Full) { 3 } else { 1 }),
    [string]$ResultsRoot = 'artifacts/performance'
)

$ErrorActionPreference = 'Stop'
if ($Suite -eq 'Compare') {
    & "$PSScriptRoot/ets-comparison-windows.ps1" -Full:$Full -Trials $Trials -ResultsRoot $ResultsRoot
    return
}
$oldTmp = $env:TMP
$oldTemp = $env:TEMP
Push-Location (Join-Path $PSScriptRoot '../..')
try {
    $target = [IO.Path]::GetFullPath((Join-Path (Get-Location).Path 'target'))
    $scratch = New-Item -ItemType Directory -Path (Join-Path $target 'tmp') -Force
    $env:TMP = $env:TEMP = $scratch.FullName
    $examples = Join-Path $target 'release/examples'
    $tables = $Suite -in 'All', 'Tables'
    $timers = $Suite -in 'All', 'Timers'
    $build = @('build', '--release', '--locked', '--target-dir', $target, '-p', 'cel-eval')
    if ($tables) {
        $build += @('-p', 'cel-table')
        foreach ($name in 'table_scale', 'managed_table_crud', 'managed_table_scale', 'ets_table_bench', 'redis_table_bench') {
            $build += @('--example', $name)
        }
    }
    if ($timers) { $build += @('--example', 'timer_scale') }
    & cargo @build
    if ($LASTEXITCODE) { throw "Cargo build failed (exit $LASTEXITCODE)" }

    $runId = [guid]::NewGuid().ToString('N')
    $run = (New-Item -ItemType Directory -Path (Join-Path $ResultsRoot $runId) -Force).FullName
    Write-Host "Results: $run"
    if ($tables) {
        $counts = if ($Full) { 100000, 1000000, 10000000 } else { 1024 }
        $managedCount = if ($Full) { 100000 } else { 1024 }
        $hotCount = if ($Full) { 20000 } else { 1024 }
        & "$PSScriptRoot/table-scale-windows.ps1" -Binary "$examples/table_scale.exe" -Counts $counts -Actors 1,8 -Trials $Trials -ResultsRoot "$run/native"
        for ($trial = 1; $trial -le $Trials; $trial++) {
            foreach ($table in 'set', 'ordered', 'bag', 'duplicate', 'cache', 'zset') {
                foreach ($workers in 1,8) {
                    $out = "$run/managed-crud-$table-$workers-$trial.jsonl"
                    & "$examples/managed_table_crud.exe" $table --count $managedCount --actors $workers > $out
                    if ($LASTEXITCODE) { throw "Managed CRUD failed for $table, $workers actors, trial $trial" }
                }
            }
            & "$examples/managed_table_scale.exe" --count $counts[-1] > "$run/managed-capacity-$trial.jsonl"
            if ($LASTEXITCODE) { throw "Capacity check failed in trial $trial" }
            & "$examples/ets_table_bench.exe" --hot-bag $hotCount > "$run/hot-bag-$trial.txt"
            if ($LASTEXITCODE) { throw "Hot bag check failed in trial $trial" }
            foreach ($name in 'ets_table_bench', 'redis_table_bench') {
                & "$examples/$name.exe" > "$run/$name-$trial.txt"
                if ($LASTEXITCODE) { throw "$name failed in trial $trial" }
            }
        }
    }
    if ($timers) {
        $timerArgs = if ($Full) {
            @{Count = 1000000; IdleMs = 2000; Workloads = 'same','spread','burst','callbacks','concurrent','host-burst','churn'}
        } else {
            @{Count = 1024; IdleMs = 25; Workloads = 'same','concurrent','callbacks'}
        }
        & "$PSScriptRoot/timer-scale-windows.ps1" -Binary "$examples/timer_scale.exe" @timerArgs -Trials $Trials -ResultsRoot "$run/timers"
    }
    Write-Output $run
} finally {
    $env:TMP = $oldTmp
    $env:TEMP = $oldTemp
    Pop-Location
}
