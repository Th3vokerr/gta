param([Parameter(Mandatory=$true)][string]$LabRoot, [switch]$DryRun)
$ErrorActionPreference = 'Stop'
function Get-PortableSha256([string]$Path) {
    $algorithm = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try { return [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-','') }
    finally { $stream.Dispose(); $algorithm.Dispose() }
}
$lab = (Resolve-Path -LiteralPath $LabRoot).Path
$state = (Get-Content (Join-Path $lab 'build-test60.status') -Raw).Trim()
if ($state -ne 'SUCCESS' -and -not ($DryRun -and $state -eq 'VERIFYING')) { throw "Test60 hazir degil: $state" }
$exe = Join-Path $lab 'justcity-target\release\darner.exe'
$hash = (Get-PortableSha256 $exe)
if ($hash -ne (Get-Content (Join-Path $lab 'test60-binary.sha256') -Raw).Trim()) { throw 'Test60 SHA256 uyusmuyor' }
$homeDir = Join-Path $lab 'justcity-home'
$settings = Get-Content (Join-Path $homeDir 'justcity-settings.txt') -Raw
foreach ($line in @('DARNER_MENU_FRAMEGEN=0','DARNER_MENU_S_RES=720','DARNER_TEXTURE_QUALITY=medium')) {
    if ($settings -notmatch ('(?m)^'+[regex]::Escape($line)+'\s*$')) { throw "Test60 ayari degismis: $line" }
}
$profile = Get-Content (Join-Path $PSScriptRoot 'test60-profile.json') -Raw | ConvertFrom-Json
if ($DryRun) {
    Write-Output "DRY RUN GECTI: $exe"
    Write-Output "SHA256: $hash"
    Write-Output '720p / DLSS Quality / orta dokular / FG kapali. Oyun baslatilmadi.'
    return
}
if (Get-Process memreduct -ErrorAction SilentlyContinue) { throw 'Mem Reduct kapatilmali' }
if (Get-Process victory,darner -ErrorAction SilentlyContinue) { throw 'Once acik oyunu kapat' }
Get-ChildItem Env:DARNER_*,Env:VICTORY_* | ForEach-Object { Remove-Item "Env:$($_.Name)" }
$env:DARNER_HOME = $homeDir
$env:DARNER_CACHE_DIR = Join-Path $homeDir 'cache'
$env:DARNER_DATA_DIR = Join-Path $homeDir 'data'
$env:DARNER_STREAMLINE_DIR = Join-Path $lab 'nvidia-sdk\Streamline\bin\x64'
$env:DARNER_DXC = Join-Path $lab 'nvidia-probe'
$game = Join-Path (Split-Path $lab -Parent) 'GTA_6_FILES\game_scarlett_master.exe'
$gameArgs = @('play',$game,'--series-s','--dlss','quality','--fps','30','--no-framegen-ready')
foreach ($p in $profile.Overrides.PSObject.Properties) { $gameArgs += @('--set',($p.Name+'='+$p.Value)) }
$gameArgs += @('--set',('DARNER_DXC='+$env:DARNER_DXC),'--set','DARNER_D3D12_DRED=faults','--set','DARNER_FIRST_START_PRELOAD=0')
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$quoted = ($gameArgs | ForEach-Object { '"'+$_.Replace('"','\"')+'"' }) -join ' '
Write-Output 'Test60: FG kapali, Mem Reduct kapali. FPS/kararlilik henuz dogrulanmadi.'
Write-Output "Oyun loglari: $homeDir\logs"
$process = Start-Process -FilePath $exe -ArgumentList $quoted -WorkingDirectory $homeDir -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $lab "test60-console-$stamp.log") -RedirectStandardError (Join-Path $lab "test60-errors-$stamp.log")
[ordered]@{ Test=60; Binary=$exe; SHA256=$hash; ProcessId=$process.Id; StartedAt=(Get-Date).ToString('o'); FrameGeneration=0; DataDirectory=$env:DARNER_DATA_DIR } | ConvertTo-Json | Set-Content (Join-Path $lab "test60-run-$stamp.json") -Encoding UTF8
$process.WaitForExit()
Write-Output "Test60 kapandi. Cikis kodu: $($process.ExitCode). Loglar: $homeDir\logs"
