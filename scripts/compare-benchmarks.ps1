# Compare serial release benchmark logs from the same machine and flag regressions.
# Exits 0 when clean, 1 on regression or checksum mismatch, and 2 on invalid input.
param(
    [Parameter(Mandatory = $true)]
    [string[]]$Before,
    [Parameter(Mandatory = $true)]
    [string[]]$After
)

$ErrorActionPreference = 'Stop'
$invariant = [Globalization.CultureInfo]::InvariantCulture
$numStyles = [Globalization.NumberStyles]::Float
$micro = [char]0x00B5

function Stop-Compare {
    param([string]$Message)
    [Console]::Error.WriteLine($Message)
    exit 2
}

function Parse-Double {
    param([string]$Text)
    $parsed = 0.0
    if ([double]::TryParse($Text, $numStyles, $invariant, [ref]$parsed) -and
        ![double]::IsNaN($parsed) -and ![double]::IsInfinity($parsed)) {
        return $parsed
    }
    return $null
}

function Read-BenchLog {
    param([string]$Path)
    if (!(Test-Path -LiteralPath $Path -PathType Leaf)) {
        Stop-Compare "Cannot read $Path"
    }
    try {
        $lines = [IO.File]::ReadAllLines($Path, [Text.Encoding]::UTF8)
    } catch {
        Stop-Compare "Cannot read $Path"
    }
    $samples = @{}
    foreach ($line in $lines) {
        if ($line.Contains('test result: FAILED') -or
            $line.Contains('error: could not compile') -or
            $line.Contains('error: Build failed')) {
            Stop-Compare "Failed run in $Path`n$line"
        }
        $idx = $line.IndexOf('[BENCH] ', [StringComparison]::Ordinal)
        if ($idx -lt 0) { continue }
        $body = $line.Substring($idx + 8)
        $fields = $body -split ' \| '
        if ($fields.Count -lt 2 -or [string]::IsNullOrWhiteSpace($fields[0])) {
            Stop-Compare "Malformed result in $Path`n$line"
        }
        $name = $fields[0].Trim()
        $kv = @{}
        for ($i = 1; $i -lt $fields.Count; $i++) {
            $eq = $fields[$i].IndexOf('=')
            if ($eq -le 0) { continue }
            $k = $fields[$i].Substring(0, $eq).Trim()
            $v = ($fields[$i].Substring($eq + 1).Trim() -split ' ')[0]
            $kv[$k] = $v
        }
        $batch = $kv['n']
        $checksum = $kv['chk']
        $batchParts = if ($batch) { $batch.Split('x') } else { @() }
        $n0 = 0
        $n1 = 0
        $validBatch = ($batchParts.Count -eq 2) -and
            ([int]::TryParse($batchParts[0], [ref]$n0) -and $n0 -gt 0) -and
            ([int]::TryParse($batchParts[1], [ref]$n1) -and $n1 -gt 0)
        $chkVal = if ($checksum) { Parse-Double $checksum } else { $null }
        $median = if ($kv['median']) { Parse-Double $kv['median'] } else { $null }
        $p95 = if ($kv['p95']) { Parse-Double $kv['p95'] } else { $null }
        if (!$validBatch -or $null -eq $chkVal -or $null -eq $median -or $null -eq $p95 -or
            $median -lt 0.0 -or $p95 -lt $median) {
            Stop-Compare "Malformed result in $Path`n$line"
        }
        if ($samples.ContainsKey($name)) {
            Stop-Compare "Duplicate result for $name in $Path"
        }
        $samples[$name] = [PSCustomObject]@{
            Batch    = $batch
            Median   = $median
            P95      = $p95
            Checksum = $checksum
        }
    }
    if ($samples.Count -eq 0) {
        Stop-Compare "No benchmark results in $Path"
    }
    return $samples
}

function Expand-Paths {
    param([string[]]$Paths)
    $out = New-Object System.Collections.Generic.List[string]
    foreach ($item in $Paths) {
        if ((Test-Path -LiteralPath $item -PathType Leaf) -or !$item.Contains(',')) {
            $out.Add($item)
        } else {
            foreach ($part in $item.Split(',')) {
                if (![string]::IsNullOrWhiteSpace($part)) { $out.Add($part.Trim()) }
            }
        }
    }
    return @($out)
}

function Merge-Runs {
    param([string[]]$Paths)
    $Paths = Expand-Paths $Paths
    # An odd run count keeps each median an actual observation even if background work hits one run.
    if ($Paths.Count -eq 0 -or ($Paths.Count % 2) -eq 0) {
        Stop-Compare 'Use an odd number of runs for each version'
    }
    $runs = @($Paths | ForEach-Object { Read-BenchLog $_ })
    $first = $runs[0]
    $expectedKeys = @($first.Keys | Sort-Object)
    foreach ($run in $runs) {
        $keys = @($run.Keys | Sort-Object)
        if ($keys.Count -ne $expectedKeys.Count -or (Compare-Object $expectedKeys $keys)) {
            Stop-Compare 'Benchmark names changed within the same version'
        }
    }
    $mid = [int][Math]::Floor($runs.Count / 2)
    $merged = @{}
    foreach ($name in $expectedKeys) {
        $ref = $first[$name]
        $medians = New-Object System.Collections.Generic.List[double]
        $p95s = New-Object System.Collections.Generic.List[double]
        foreach ($run in $runs) {
            $sample = $run[$name]
            if ($sample.Batch -ne $ref.Batch -or $sample.Checksum -ne $ref.Checksum) {
                Stop-Compare "Inconsistent sample counts or checksums for $name within the same version"
            }
            $medians.Add($sample.Median)
            $p95s.Add($sample.P95)
        }
        $medians.Sort()
        $p95s.Sort()
        $merged[$name] = [PSCustomObject]@{
            Batch    = $ref.Batch
            Median   = $medians[$mid]
            P95      = $p95s[$mid]
            Checksum = $ref.Checksum
        }
    }
    return $merged
}

$baseline = Merge-Runs $Before
$candidate = Merge-Runs $After
$failures = 0

foreach ($name in ($baseline.Keys | Sort-Object)) {
    if (!$candidate.ContainsKey($name)) {
        Stop-Compare "Missing result for $name"
    }
    $old = $baseline[$name]
    $new = $candidate[$name]
    if ($old.Batch -ne $new.Batch) {
        Stop-Compare "Different sample counts for $name"
    }
    if ($old.Checksum -ne $new.Checksum) {
        Write-Host ("CHECKSUM  {0}  {1} -> {2}" -f $name, $old.Checksum, $new.Checksum)
        $failures++
    }
    # Require a shift in both median and p95 with a 1 us floor against clock noise.
    $slower = ($new.Median -gt ($old.Median * 1.25)) -and
        (($new.Median - $old.Median) -ge 1.0) -and
        ($new.P95 -gt ($old.P95 * 1.25))
    if ($slower) { $failures++ }
    $label = if ($slower) { 'RECHECK' } else { '       ' }
    Write-Host ("{0}  {1}  median {2} -> {3} {6}s  p95 {4} -> {5} {6}s" -f `
        $label, $name, $old.Median.ToString($invariant), $new.Median.ToString($invariant),
        $old.P95.ToString($invariant), $new.P95.ToString($invariant), $micro)
}

$newCount = $candidate.Count - $baseline.Count
Write-Host ("{0} compared, {1} new, {2} flagged" -f $baseline.Count, $newCount, $failures)
if ($failures -eq 0) { exit 0 } else { exit 1 }
