param([string]$WorkDir = 'E:\leek-temp\v11-cpu-bench', [switch]$CompileOnly)
$ErrorActionPreference = 'Stop'
$env:CARGO_TARGET_DIR = 'E:\leek-test-target'
$env:TEMP = 'E:\leek-temp'
$env:TMP = 'E:\leek-temp'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
[void](New-Item -ItemType Directory -Force -Path $WorkDir)
$WorkDir = (Resolve-Path -LiteralPath $WorkDir).Path
$env:V11_BENCH_WORK = $WorkDir.Replace('\', '/')
$utf8 = New-Object System.Text.UTF8Encoding($false)
$nl = [string][char]10
function Read-Source([string]$relative) {
    [IO.File]::ReadAllText((Join-Path $repo $relative)).Replace(([string][char]13 + [char]10), $nl)
}
function Between([string]$source, [string]$first, [string]$last) {
    $a = $source.IndexOf($first, [StringComparison]::Ordinal)
    if ($a -lt 0) { throw "Missing source marker: $first" }
    $b = $source.IndexOf($last, $a + $first.Length, [StringComparison]::Ordinal)
    if ($b -lt 0) { throw "Missing source marker: $last" }
    $source.Substring($a, $b - $a)
}
$hostSource = Read-Source 'crates/larp-gpu/src/host.rs'
$stage = Read-Source 'crates/larp-gpu/src/descriptor/stage.rs'
$key = Between $stage ("#[derive(Default)]" + $nl + 'pub(crate) struct KeyHasher') '/// A kept view:'
[IO.File]::WriteAllText((Join-Path $WorkDir 'key.rs'), ('use std::hash::Hasher;' + $nl + $key), $utf8)
$support = Between $hostSource 'pub(crate) const KEEP_BYTES:' 'impl Drop for Deferred'
[IO.File]::WriteAllText((Join-Path $WorkDir 'support.rs'), $support, $utf8)
$touch = Between $hostSource 'enum TouchRanges {' "/// What a submission's lists"
$joinAt = $hostSource.IndexOf('fn join_ranges(', [StringComparison]::Ordinal)
$joinEnd = $hostSource.IndexOf(($nl + '}' + $nl), $joinAt, [StringComparison]::Ordinal)
if ($joinAt -lt 0 -or $joinEnd -lt 0) { throw 'Missing join_ranges' }
$touch += $hostSource.Substring($joinAt, $joinEnd + 3 - $joinAt)
[IO.File]::WriteAllText((Join-Path $WorkDir 'touch.rs'), $touch, $utf8)
$exe = Join-Path $WorkDir 'v11-cpu-bench.exe'
Push-Location $repo
try {
    & rustc --edition=2024 -C opt-level=3 -C debuginfo=0 -A dead_code (Join-Path $PSScriptRoot 'v11-cpu-bench.rs') -o $exe
    if ($LASTEXITCODE -ne 0) { throw "rustc failed: $LASTEXITCODE" }
    if (-not $CompileOnly) {
        & $exe
        if ($LASTEXITCODE -ne 0) { throw "benchmark failed: $LASTEXITCODE" }
    }
} finally { Pop-Location }
