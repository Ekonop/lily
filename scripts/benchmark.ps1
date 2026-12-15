# Run the native benchmarks on one logical processor, below foreground work.
# Pass -TestBinary to repeat measurements without invoking Cargo.
param(
    [string]$TestBinary,
    [string]$SessionPath,
    [string]$HistoryPath,
    [string]$AudioDirectory,
    [string]$LimiterBase
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$hostProcess = Get-Process -Id $PID
$affinity = $hostProcess.ProcessorAffinity
$priority = $hostProcess.PriorityClass
$oldSession = $env:LILY_BENCH_SESSION
$oldHistory = $env:LILY_BENCH_HISTORY
$oldAudio = $env:LILY_BENCH_AUDIO
$oldRayon = $env:RAYON_NUM_THREADS
$utf8 = [Text.UTF8Encoding]::new($false)
$mask = $affinity.ToInt64()

try {
    $hostProcess.PriorityClass = 'Idle'
    # Use a single available bit even if the calling shell is already restricted.
    if ($mask -lt 0) {
        # The highest bit is already set. Subtracting one from MinValue overflows.
        $mask = if ([IntPtr]::Size -eq 8) { [long]::MinValue } else { [int]::MinValue }
    } else {
        while (($mask -band ($mask - 1)) -ne 0) { $mask = $mask -band ($mask - 1) }
    }
    $hostProcess.ProcessorAffinity = [IntPtr]$mask
    $env:RAYON_NUM_THREADS = '1'
    $env:LILY_BENCH_SESSION = if ($SessionPath) { $SessionPath } else { $null }
    $env:LILY_BENCH_HISTORY = if ($HistoryPath) { $HistoryPath } else { $null }
    $env:LILY_BENCH_AUDIO = if ($AudioDirectory) { $AudioDirectory } else { $null }
    if (!$TestBinary) {
        $TestBinary = cargo test --manifest-path (Join-Path $root 'Cargo.toml') `
            --bin lily --profile ci --locked --offline --jobs 1 --no-run --message-format=json-render-diagnostics |
            ForEach-Object {
                $event = $_ | ConvertFrom-Json
                if ($event.reason -eq 'compiler-artifact' -and $event.target.name -eq 'lily' -and
                    $event.profile.test -and $event.executable) { $event.executable }
            }
        if ($LASTEXITCODE -ne 0 -or !$TestBinary) { throw 'Test build failed' }
    }
    $TestBinary = (Resolve-Path -LiteralPath $TestBinary).Path
    Write-Host "Test executable $TestBinary"
    $listed = & $TestBinary --list '::benchmark_'
    if ($LASTEXITCODE -ne 0 -or !($listed -match '::benchmark_queue_rows: test')) {
        throw 'Expected a Lily test executable with the performance tests'
    }
    & $TestBinary --ignored --test-threads=1 --nocapture '::benchmark_'
    if ($LASTEXITCODE -ne 0) { throw 'Benchmark failed' }

    # The limiter is std-only. Compile its small module with optimisation even
    # when the UI tests above use the faster-to-build CI profile.
    $dir = Join-Path $root 'target\lily-perf'
    [void][IO.Directory]::CreateDirectory($dir)
    $source = Join-Path $dir "limiter_$PID.rs"
    $exe = Join-Path $dir "limiter_$PID.exe"
    $current = [IO.File]::ReadAllText((Join-Path $root 'src\audio\limiter.rs'))
    $code = "mod current {`n$current`n}`n"
    if ($LimiterBase) {
        $revision = git -C $root rev-parse --verify --end-of-options "$LimiterBase^{commit}"
        if ($LASTEXITCODE -ne 0) { throw 'Unknown baseline commit' }
        $base = (git -C $root show "${revision}:src/audio/limiter.rs") -join "`n"
        if ($LASTEXITCODE -ne 0) { throw 'Cannot read baseline limiter' }
        # Match just the top-level benchmark module, even if tests follow it.
        $module = [regex]'(?ms)^#\[cfg\(test\)\]\s*mod benchmark\s*\{.*?^\}'
        $timing = $module.Match($current).Value
        if (!$timing) { throw 'Cannot find the limiter benchmark module' }
        $base = $module.Replace($base, '')
        $code = "mod baseline {`n$base`n$timing`n}`n" + $code
    }
    try {
        [IO.File]::WriteAllText($source, $code, $utf8)
        rustc --edition=2024 -O -Ccodegen-units=1 -Cstrip=symbols --test $source -o $exe
        if ($LASTEXITCODE -ne 0) { throw 'Limiter build failed' }
        & $exe --include-ignored --test-threads=1 --nocapture
        if ($LASTEXITCODE -ne 0) { throw 'Limiter tests failed' }
    } finally {
        $symbols = [IO.Path]::ChangeExtension($exe, "pdb")
        Remove-Item -LiteralPath $source, $exe, $symbols -ErrorAction SilentlyContinue
    }
} finally {
    $env:LILY_BENCH_SESSION = $oldSession
    $env:LILY_BENCH_HISTORY = $oldHistory
    $env:LILY_BENCH_AUDIO = $oldAudio
    $env:RAYON_NUM_THREADS = $oldRayon
    $hostProcess.ProcessorAffinity = $affinity
    $hostProcess.PriorityClass = $priority
}
