#Requires -Version 5.1
param(
    [string]$Binary,
    [ValidateRange(1, 50)][int]$Trials = 3,
    [ValidateRange(2, 1048576)][int]$Count = 1000000,
    [ValidateRange(1, 60000)][int]$IdleMs = 2000,
    [ValidateSet('same', 'spread', 'burst', 'callbacks', 'concurrent', 'host-burst', 'churn')]
    [string[]]$Workloads = @('same', 'spread', 'burst', 'callbacks', 'concurrent', 'host-burst'),
    [string]$ResultsRoot = "target/timer-scale"
)

$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '../..')
try {
    if (!$Binary) {
        cargo build --locked --release -p cel-eval --example timer_scale
        if ($LASTEXITCODE) { throw 'Timer benchmark build failed' }
        $metadata = cargo metadata --locked --format-version=1 --no-deps | ConvertFrom-Json
        $Binary = Join-Path $metadata.target_directory 'release/examples/timer_scale.exe'
    }
    $Binary = (Resolve-Path -LiteralPath $Binary).Path
    $directory = New-Item -ItemType Directory -Path (Join-Path $ResultsRoot ([guid]::NewGuid().ToString('N'))) -Force
    $results = Join-Path $directory.FullName 'results.jsonl'
    foreach ($trial in 1..$Trials) {
        foreach ($workload in $Workloads) {
            $mode = if ($workload -eq 'concurrent') { 'spread' } else { $workload }
            $producers = if ($workload -eq 'concurrent') { [Math]::Min($Count,8) } else { 1 }
            $stdout = Join-Path $directory.FullName "$workload-$trial.stdout"
            $stderr = Join-Path $directory.FullName "$workload-$trial.stderr"
            $process = Start-Process -FilePath $Binary -ArgumentList @($mode,'--count',$Count,'--producers',$producers,'--idle-ms',$IdleMs) -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
            try {
                $peak = 0L
                $cpu = 0.0
                do {
                    $process.Refresh()
                    if (!$process.HasExited) {
                        $peak = [Math]::Max($peak,$process.PeakWorkingSet64)
                        $cpu = [Math]::Max($cpu,$process.TotalProcessorTime.TotalSeconds)
                    }
                } until ($process.WaitForExit(10))
                $process.WaitForExit()
                if ($process.ExitCode) { throw (Get-Content -LiteralPath $stderr -Raw) }
                $stages = @(Get-Content -LiteralPath $stdout | ForEach-Object { $_ | ConvertFrom-Json })
                [ordered]@{ trial=$trial; scenario=$workload; peak=$peak; sampled_cpu_seconds=$cpu; stages=$stages } |
                    ConvertTo-Json -Compress -Depth 4 | Add-Content -LiteralPath $results
            } finally { $process.Dispose() }
        }
    }
    Write-Output $results
} finally { Pop-Location }
