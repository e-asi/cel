#requires -Version 7.4
param(
    [Parameter(Mandatory)][string]$Directory,
    [ValidateSet('vector','struct','list','map','set','ordset','queue','stack','table','ordered_table','atomic','process_dict')]
    [string[]]$Cases = @('vector','struct','list','map','set','ordset','queue','stack','table','ordered_table','atomic','process_dict'),
    [ValidateRange(1,65536)][int[]]$Sizes = @(64,256,1024),
    [ValidateRange(1,10000)][int]$Repetitions = 24,
    [ValidateRange(1,100)][int]$Trials = 6,
    [ValidateRange(1,64)][int]$Schedulers = 2,
    [long]$CpuMask = 0
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if (!($Cases.Count -and $Sizes.Count) -or
    @($Cases | Sort-Object -Unique).Count -ne $Cases.Count -or
    @($Sizes | Sort-Object -Unique).Count -ne $Sizes.Count) { throw 'Cases and sizes must be nonempty and unique' }
$root = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$dir = (New-Item -ItemType Directory -Path $Directory -ErrorAction Stop).FullName
$raw = Join-Path $dir 'phases.ndjson'
Push-Location $root
try {
    # HEAD plus the content of every changed build/workload input identifies a dirty run.
    # Keep reports outside this list so writing the output cannot change the fingerprint.
    function SourceState {
        $inputs = @('Cargo.toml','Cargo.lock','.cargo','src','include','vendor','stdlib','examples',
            'tests/performance/measure/cel.config','tests/performance/measure/src',
            'tests/performance/measure/erlang','tests/performance/measure/run-paired.ps1',
            'tests/performance/measure/register-baseline.ps1')
        $changes = @(git -c core.quotepath=false diff --no-renames --name-only HEAD -- @inputs)
        $changes += @(git -c core.quotepath=false ls-files --others --exclude-standard -- @inputs)
        [ordered]@{
            head = (git rev-parse HEAD)
            changedInputs = @(foreach ($file in ($changes | Sort-Object -Unique)) {
                [ordered]@{ path = $file; sha256 = if (Test-Path -LiteralPath $file -PathType Leaf) {
                    (Get-FileHash -LiteralPath $file).Hash
                } else { $null } }
            })
        }
    }
    $source = SourceState
    $build = @('build','--locked','--release','--bin','cel','--message-format=json-render-diagnostics')
    $artifacts = @(cargo @build | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object {
        $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'cel' -and $_.executable
    })
    if ($LASTEXITCODE -ne 0 -or $artifacts.Count -ne 1) { throw 'Cargo did not identify a release cel executable' }
    $cel = $artifacts[0].executable
    $sha = (Get-FileHash -LiteralPath $cel).Hash
    $otp = erl +S "${Schedulers}:$Schedulers" -noshell -eval 'io:format("~s",[erlang:system_info(system_version)]),halt().'
    $cpu = if ($IsWindows -or $env:OS -eq 'Windows_NT') {
        (Get-ItemPropertyValue 'HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0' ProcessorNameString).Trim()
    } elseif ($IsLinux) {
        $model = Select-String '^(model name|Hardware)\s*:' /proc/cpuinfo | Select-Object -First 1
        if ($model) { ($model.Line -split ':',2)[1].Trim() } else { uname -m }
    } elseif ($IsMacOS) { sysctl -n machdep.cpu.brand_string }
    $affinity = try { [Diagnostics.Process]::GetCurrentProcess().ProcessorAffinity.ToInt64() } catch { $null }
    $manifest = [ordered]@{
        source = $source; build = $build; celSha256 = $sha; rustc = @(rustc -vV); cargo = (cargo -V)
        rustflags = $env:RUSTFLAGS; encodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
        os = [Runtime.InteropServices.RuntimeInformation]::OSDescription; cpu = $cpu
        logicalProcessorsAvailable = [Environment]::ProcessorCount; parentAffinityMask = $affinity
        requestedCpuMask = $CpuMask; otp = ($otp -join ' ').Trim(); schedulers = $Schedulers
        sizes = $Sizes; cases = $Cases; trials = $Trials; batches = $Repetitions; warmups = 4
        mirInline = $env:CEL_MIR_INLINE
        experimentalActorNativeJit = ($env:CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT -ceq '1'); observability = 1
        metric = 'sum of phase wall_ns / (size * batches) per trial, then median and range'
        status = 'incomplete'
    }
    $manifestPath = Join-Path $dir 'manifest.json'
    $manifest | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $manifestPath
    $summary = foreach ($size in $Sizes) {
        $rows = @(& (Join-Path $PSScriptRoot 'run-paired.ps1') -PerOperation -Cel $cel -Cases $Cases -Size $size `
            -Repetitions $Repetitions -Trials $Trials -Schedulers $Schedulers -CpuMask $CpuMask -Output $raw |
            ForEach-Object { $_ | ConvertFrom-Json })
        foreach ($case in $Cases) {
            $expected = switch ($case) {
                'stack' { 'insert,delete' }
                'atomic' { 'insert,read,update,traverse' }
                { $_ -in 'set','ordset','queue' } { 'insert,read,traverse,delete' }
                default { 'insert,read,update,traverse,delete' }
            }
            foreach ($runtime in 'cel','otp') {
                $totals = @(for ($t = 1; $t -le $Trials; $t++) {
                    $phases = @($rows | Where-Object { $_.case -ceq $case -and $_.runtime -ceq $runtime -and $_.trial -eq $t })
                    if (($phases.operation -join ',') -cne $expected) { throw "Unexpected phases for $runtime/$case/$size/$t" }
                    $sum = 0L
                    foreach ($phase in $phases) {
                        if ($phase.size -ne $size -or $phase.samples -ne $Repetitions -or $phase.wall_ns -le 0 -or
                            ($runtime -eq 'cel' -and (!$phase.backend -or $null -eq $phase.metered))) {
                            throw "Invalid sample for $runtime/$case/$size/$t"
                        }
                        $sum += $phase.wall_ns
                    }
                    $sum / ([long]$size * $Repetitions)
                })
                $sorted = @($totals | Sort-Object)
                $mid = [int][Math]::Floor($Trials / 2)
                $median = ($sorted[$mid] + $sorted[$Trials - 1 - $mid]) / 2
                [ordered]@{ case = $case; size = $size; runtime = $runtime; trialsNsPerItem = $totals
                    median = $median; min = $sorted[0]; max = $sorted[-1] }
            }
        }
    }
    if ($sha -ne (Get-FileHash -LiteralPath $cel).Hash -or
        ($source | ConvertTo-Json -Depth 6 -Compress) -cne ((SourceState) | ConvertTo-Json -Depth 6 -Compress)) {
        throw 'Build or workload inputs changed during the run'
    }
    ConvertTo-Json -InputObject @($summary) -Depth 4 | Set-Content -LiteralPath (Join-Path $dir 'summary.json')
    $manifest.phasesSha256 = (Get-FileHash -LiteralPath $raw).Hash
    $manifest.status = 'complete'
    $manifest | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $manifestPath
} finally { Pop-Location }
