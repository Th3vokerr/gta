param(
    [Parameter(Mandatory = $true)][string]$TestExe,
    [string]$OutputDirectory = (Join-Path ([IO.Path]::GetTempPath()) ('victory-cpu-' + (Get-Date -Format 'yyyyMMdd-HHmmss')))
)
$ErrorActionPreference = 'Stop'
$binary = (Resolve-Path -LiteralPath $TestExe).Path
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..')).TrimEnd('\')
$output = [IO.Path]::GetFullPath($OutputDirectory).TrimEnd('\')
if ($output -eq $repo -or $output.StartsWith($repo + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Keep benchmark output outside the source repository.'
}
New-Item -ItemType Directory -Force -Path $output | Out-Null
$metadata = [ordered]@{
    started = (Get-Date).ToString('o')
    binary_sha256 = (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash
    cpu = @(Get-CimInstance Win32_Processor | Select-Object Name, NumberOfCores, NumberOfLogicalProcessors)
    physical_ram_bytes = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory
    gpu = @(Get-CimInstance Win32_VideoController | Select-Object Name, DriverVersion)
    switches = @(Get-ChildItem Env:VICTORY_* | Select-Object Name, Value)
}
$metadata | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $output 'machine.json') -Encoding UTF8
# Curated synthetic CPU workloads. Each is a separate process so OnceLocks,
# helper pools and global journals do not carry state between measurements.
# No title, shader dumps, private assets, or live pipeline cache is opened.
$benchmarks = @(
    'pool_selection_workload_matrix',
    'sift_indexed_ab',
    'write_watched_submission_throughput',
    'bench_ryzen_snapshot_jobs',
    'pass_overhead',
    'bench_ryzen_slot_partitions',
    'bench_released_record_lookup',
    'draw_zero_alloc_bench',
    'bench_send_plan_before_vs_after',
    'bench_card_record_bookkeeping_before_vs_after',
    'texture_checks_per_submission'
)
foreach ($name in $benchmarks) {
    Write-Host "Measuring $name"
    $log = Join-Path $output ($name + '.log')
    # Windows PowerShell 5 represents native stderr as ErrorRecord objects;
    # benchmark eprintln! output is informational, not a failed command.
    $previousPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $binary $name --ignored --test-threads=1 --nocapture 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previousPreference
    }
    $result = Get-Content -LiteralPath $log -Raw
    if ($code -ne 0 -or $result -notmatch 'test result: ok\. 1 passed; 0 failed') {
        throw "Benchmark failed or did not run exactly one test: $name (exit $code)"
    }
}
Write-Host "CPU benchmarks completed: $output"
Write-Host 'These are code-path timings, not measured game FPS.'
