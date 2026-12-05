param(
    [Parameter(Mandatory = $true)][string]$LabRoot,
    [Parameter(Mandatory = $true)][switch]$DryRun,
    [string]$Candidate,
    [string]$HashFile
)
$ErrorActionPreference = 'Stop'
if (-not $DryRun) { throw 'This script only supports -DryRun; it never launches a title.' }
$lab = (Resolve-Path -LiteralPath $LabRoot).Path
if (-not $Candidate) { $Candidate = Join-Path $lab 'bench-target\release\victory.exe' }
if (-not $HashFile) { $HashFile = Join-Path $lab 'perf-candidate.sha256' }
$candidatePath = (Resolve-Path -LiteralPath $Candidate).Path
$expected = (Get-Content -LiteralPath $HashFile -Raw).Trim()
$actual = (Get-FileHash -LiteralPath $candidatePath -Algorithm SHA256).Hash
if ($actual -ne $expected) { throw 'Candidate SHA256 differs from the verified build.' }
$baseline = Join-Path $lab 'review\upstream-nov30\target-opt\release\victory.exe'
$baselineHash = (Get-Content -LiteralPath (Join-Path $lab 'test58-binary.sha256') -Raw).Trim()
if ((Get-FileHash -LiteralPath $baseline -Algorithm SHA256).Hash -ne $baselineHash) {
    throw 'The preserved Test 58 executable changed.'
}
# This existing profile contains environment assignments only. Do not invoke
# PLAY-TEST58, change F1 settings, or supply any title path to the executable.
Get-ChildItem Env:VICTORY_* | ForEach-Object { Remove-Item "Env:$($_.Name)" }
. (Join-Path $lab 'env-test58.ps1')
$required = [ordered]@{
    VICTORY_TEXTURE_BUDGET_MB = '1800'
    VICTORY_TEXTURE_SOFT_MB = '1024'
    VICTORY_MESH_REST = 'Off'
    VICTORY_MENU_FRAMEGEN = '0'
    VICTORY_PIPELINE_NOW_FIRST = '1'
    VICTORY_PIPELINE_MOST_DROPPED = '1'
    VICTORY_PIPELINE_QUICK_FIRST = '1'
    VICTORY_PIPELINE_HITS_FIRST = '1'
    VICTORY_PIPELINE_ASKED_WORKERS = '1'
}
foreach ($entry in $required.GetEnumerator()) {
    $value = [Environment]::GetEnvironmentVariable($entry.Key)
    if ($value -ne $entry.Value) { throw "Profile mismatch: $($entry.Key)=$value; expected $($entry.Value)" }
}
if ($env:VICTORY_FRAMEGEN -eq '1' -or $env:VICTORY_FSR_FRAMEGEN -eq '1') { throw 'Frame Generation must remain off.' }
& $candidatePath --version
if ($LASTEXITCODE -ne 0) { throw 'Candidate --version failed.' }
Write-Host "Verified candidate: $candidatePath"
Write-Host "SHA256: $actual"
Write-Host 'DRY RUN passed: profile preserved; no title launched; no F1 file or pipeline cache changed.'
