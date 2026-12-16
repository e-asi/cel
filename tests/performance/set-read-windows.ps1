#Requires -Version 5.1
param(
    [ValidateRange(1, [long]::MaxValue)][long]$Count = 100000,
    [ValidateRange(1, 64)][int[]]$Actors = @(1,8),
    [ValidateRange(1, 50)][int]$Trials = 3,
    [switch]$Confirm,
    [string]$BaselineExe,
    [string]$ResultsRoot = 'artifacts/performance'
)
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '../..')
$originalTmp, $originalTemp = $env:TMP, $env:TEMP
try {
    $env:TMP = $env:TEMP = (New-Item -ItemType Directory target/tmp -Force).FullName
    cargo build --locked --release --target-dir target -p cel-eval --example managed_table_crud
    if ($LASTEXITCODE) { throw 'Release build failed' }
    $executables = @{ current = (Resolve-Path target/release/examples/managed_table_crud.exe).Path }
    if ($BaselineExe) { $executables.before = (Resolve-Path -LiteralPath $BaselineExe).Path }
    $run = (New-Item -ItemType Directory "$ResultsRoot/set-read-$([guid]::NewGuid().ToString('N'))" -Force).FullName
    $hashes = @{}
    foreach ($name in $executables.Keys) { $hashes[$name] = (Get-FileHash -LiteralPath $executables[$name]).Hash }
    @{rows=$Count; actors=$Actors; trials=$Trials; confirm=[bool]$Confirm; rust=(rustc -V); binaries=$hashes} |
        ConvertTo-Json | Set-Content -LiteralPath "$run/environment.json"
    $expected = if ($Confirm) {'Get/64,Update/64'} else {'Ping/1,Codec/64,PreparedGet/64,Get/1,Get/8,Get/64,Update/64'}
    [string[]]$opts = @(if ($Confirm) { '--confirm' })
    for ($trial=1; $trial -le $Trials; $trial++) {
        foreach ($workers in $Actors) {
            $order = if (!$BaselineExe) { 'current' } elseif ($trial % 2) { 'before','current' } else { 'current','before' }
            foreach ($variant in $order) {
                $stages = @(& $executables[$variant] read-path --count $Count --actors $workers @opts | ConvertFrom-Json)
                if ($LASTEXITCODE -or (($stages | ForEach-Object {"$($_.phase)/$($_.batch)"}) -join ',') -ne $expected) {
                    throw "Incomplete benchmark for $variant, trial $trial, actors $workers"
                }
                foreach ($s in $stages) {
                    if ($s.rows -ne $Count -or $s.actors -ne $workers -or ([double]::IsNaN([double]$s.mops) -or [double]::IsInfinity([double]$s.mops)) -or $s.mops -le 0) {throw 'Invalid measurement'}
                    if ($s.phase -eq 'Ping' -and ($s.p50_us -le 0 -or $s.p99_us -lt $s.p50_us)) {throw 'Invalid latency sample'}
                    [ordered]@{trial=$trial;variant=$variant;phase=$s.phase;batch=$s.batch;rows=$s.rows;actors=$s.actors;mops=$s.mops;p50_us=$s.p50_us;p99_us=$s.p99_us} |
                        ConvertTo-Json -Compress | Add-Content -LiteralPath "$run/samples.jsonl"
                }
            }
        }
    }
    Write-Output $run
} finally {
    $env:TMP, $env:TEMP = $originalTmp, $originalTemp
    Pop-Location
}
