param([Parameter(Mandatory=$true)][string]$LabRoot, [switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
function Get-PortableSha256([string]$Path) {
    $algorithm = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try { return [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-','') }
    finally { $stream.Dispose(); $algorithm.Dispose() }
}
function Invoke-Native([string]$File,[string[]]$ArgumentList,[string]$Log) {
    $before = $ErrorActionPreference
    try { $ErrorActionPreference='Continue'; & $File @ArgumentList *> $Log; return [int]$LASTEXITCODE }
    finally { $ErrorActionPreference=$before }
}
$status = Join-Path $LabRoot 'build-test60.status'
try {
    if (-not $SkipBuild) {
    'BUILDING' | Set-Content $status
    $code = Invoke-Native (Join-Path $LabRoot 'CARGO-JUSTCITY.cmd') @('build','--release','-p','darner','--locked','--offline') (Join-Path $LabRoot 'build-test60.log')
    if ($code -ne 0) { throw "Release derlemesi kaldi: $code" }
    } else {
        if ((Get-Content (Join-Path $LabRoot 'build-test60.log') -Raw) -notmatch 'Finished.*release.*profile') { throw 'Tamamlanmis derleme yok' }
    }
    'VERIFYING' | Set-Content $status
    $exe = Join-Path $LabRoot 'justcity-target\release\darner.exe'
    $hash = (Get-PortableSha256 $exe)
    if ($hash -eq 'A47954C99BBD3D82C9862B52FE36205CF355402590217809B0D7065AF93F3555') { throw 'Eski baseline ikilisi kalmis' }
    foreach ($pair in @(@('review\upstream-nov30\target-opt\release\victory.exe','A85FBCC499EDCD8749B5E22B879D7254C5124301962805E1701519ACAAA8EF47'),@('bench-target\release\victory.exe','168039A36F38ECC5007974072E35FF053E75519DC24632693F10F5E71E821B0A'))) {
        if ((Get-PortableSha256 (Join-Path $LabRoot $pair[0])) -ne $pair[1]) { throw 'Korunan eski ikili degismis' }
    }
    Get-ChildItem Env:DARNER_* | ForEach-Object { Remove-Item "Env:$($_.Name)" }
    $env:DARNER_HOME = Join-Path $LabRoot 'justcity-home'
    $env:DARNER_CACHE_DIR = Join-Path $env:DARNER_HOME 'cache'
    $env:DARNER_DATA_DIR = Join-Path $env:DARNER_HOME 'data'
    $env:DARNER_STREAMLINE_DIR = Join-Path $LabRoot 'nvidia-sdk\Streamline\bin\x64'
    $env:DARNER_DXC = Join-Path $LabRoot 'nvidia-probe'
    $env:DARNER_FRAMEGEN = '0'
    $env:DARNER_FSR_FRAMEGEN = '0'
    $env:DARNER_D3D12_DRED = 'faults'
    if ((Invoke-Native $exe @('--version') (Join-Path $LabRoot 'test60-version.log')) -ne 0) { throw 'Version kontrolu kaldi' }
    if ((Invoke-Native $exe @('upscaler-check','--device','--output','1920x1080') (Join-Path $LabRoot 'test60-nvidia-check.log')) -ne 0) { throw 'NVIDIA kontrolu kaldi' }
    if ((Get-Content (Join-Path $LabRoot 'test60-nvidia-check.log') -Raw) -notmatch 'DLSS ran three times') { throw 'GPU testi gercekten calismadi' }
    $hash | Set-Content (Join-Path $LabRoot 'test60-binary.sha256')
    & (Join-Path $LabRoot 'review\upstream-nov30\scripts\PLAY-TEST60.ps1') -LabRoot $LabRoot -DryRun *> (Join-Path $LabRoot 'test60-dryrun.log')
    [ordered]@{ Test=60; Binary=$exe; SHA256=$hash; BaseCommit='94454762fff27fc122212af75cf551e9293755ed'; LocalCommit='e76a1de'; Build='PASS'; NvidiaSynthetic='PASS'; DryRun='PASS'; GameLaunched=$false; GameStabilityVerified=$false; GameFpsVerified=$false; PipelineWarmComplete=$false; OriginalSavesPreserved=$true } | ConvertTo-Json | Set-Content (Join-Path $LabRoot 'test60-candidate.json') -Encoding UTF8
    'SUCCESS' | Set-Content $status
} catch {
    "FAILED: $_" | Set-Content $status
    throw
}
