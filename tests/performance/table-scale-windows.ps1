#Requires -Version 5.1
param(
    [string]$Binary,
    [string]$ResultsRoot = "target/table-scale",
    [ValidateSet('set','ordered','bag','duplicate','cache','zset','typed')]
    [string[]]$Tables = @('set','ordered','bag','duplicate','cache','zset','typed'),
    [ValidateRange(1,[long]::MaxValue)][long[]]$Counts = @(100000,1000000,10000000),
    [ValidateRange(1,64)][int[]]$Actors = @(1,8),
    [ValidateRange(1,20)][int]$Trials = 1
)
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '../..')
try {
    if (!$Binary) {
        cargo build --release --locked -p cel-eval --example table_scale
        if ($LASTEXITCODE) { throw 'Table benchmark build failed' }
        $metadata = cargo metadata --locked --format-version=1 --no-deps | ConvertFrom-Json
        $Binary = Join-Path $metadata.target_directory 'release/examples/table_scale.exe'
    }
    $Binary = (Resolve-Path -LiteralPath $Binary).Path
    $dir = New-Item -ItemType Directory -Path (Join-Path $ResultsRoot ([guid]::NewGuid().ToString('N'))) -Force
    $results = Join-Path $dir.FullName 'results.jsonl'
    foreach ($trial in 1..$Trials) {
        foreach ($count in $Counts) {
            foreach ($table in $Tables) {
                foreach ($workers in $Actors) {
                    $prefix = Join-Path $dir.FullName "$table-$count-$workers-$trial"
                    $ps = Start-Process -WindowStyle Hidden -PassThru -FilePath $Binary -ArgumentList @($table,'--count',$count,'--actors',$workers) -RedirectStandardOutput "$prefix.stdout" -RedirectStandardError "$prefix.stderr"
                    try {
                        $peak = 0L
                        do {
                            $ps.Refresh()
                            if (!$ps.HasExited) { $peak = [Math]::Max($peak,$ps.PeakWorkingSet64) }
                        } until ($ps.WaitForExit(25))
                        $ps.WaitForExit()
                        if ($ps.ExitCode) { throw (Get-Content "$prefix.stderr" -Raw) }
                        $lines = @(Get-Content "$prefix.stdout" | ForEach-Object { $_ | ConvertFrom-Json })
                        if ($lines.Count -ne 7 -or $lines[-1].phase -ne 'Drop') { throw "Incomplete benchmark $prefix" }
                        [ordered]@{trial=$trial;table=$table;count=$count;actors=$workers;peak=$peak;stages=$lines} | ConvertTo-Json -Compress -Depth 4 | Add-Content -LiteralPath $results
                    } finally { $ps.Dispose() }
                }
            }
        }
    }
    Write-Output $results
} finally { Pop-Location }
