param([Parameter(Mandatory = $true)][string]$LabRoot, [switch]$NoGpuProfile, [switch]$GpuProfile, [switch]$FrameGen, [switch]$Pool, [switch]$Tune, [switch]$T32, [switch]$T33, [switch]$T34, [switch]$T35, [switch]$T36, [switch]$T37, [switch]$T38, [switch]$T39, [switch]$T40, [switch]$T41, [switch]$T42, [switch]$T43, [switch]$T44, [switch]$T45, [switch]$T46, [switch]$T47, [switch]$T48, [switch]$T49, [switch]$T58, [switch]$KeepF1, [switch]$DryRun, [int]$Dakika = 0)
$ErrorActionPreference = "Stop"
$LabRoot = (Resolve-Path -LiteralPath $LabRoot).Path
if ((Get-Content -LiteralPath (Join-Path $LabRoot 'build-test59.status') -Raw).Trim() -ne 'SUCCESS') {
    throw 'Test 59 derlemesi ve kontrolleri tamamlanmadi.'
}
# Detailed timing is opt-in; the completed Test 56 profile is retained.
$GpuProfile = [bool]$GpuProfile -and -not $NoGpuProfile
# The CMD launcher requests DLSS FG 2x; direct PS calls can still measure native frames.
$T58 = $true
if (-not $DryRun -and (Get-Process -Name memreduct -ErrorAction SilentlyContinue)) {
    throw 'Test 59: Mem Reduct kapatilmali; sureci kapatip yeniden baslatin.'
}
if ($KeepF1 -and (Test-Path (Join-Path $LabRoot 'nvidia-probe\victory-settings.txt'))) {
    $saved = Get-Content (Join-Path $LabRoot 'nvidia-probe\victory-settings.txt') -Raw
    if (-not $FrameGen -and $saved -match '(?m)^VICTORY_MENU_FRAMEGEN=[1-9]') {
        throw 'Test 59: kayitli F1 ayarinda FG acik. Test 50 ile ayni FG-kapali profil icin -KeepF1 kullanmayin.'
    }
    if ($FrameGen -and ($saved -notmatch '(?m)^VICTORY_MENU_FRAMEGEN=2\s*$' -or $saved -notmatch '(?m)^VICTORY_MENU_FG_TYPE=dlss\s*$')) {
        throw 'Test 59 FG 2x: -KeepF1 yerine hazir FG profilini kullanin.'
    }
}
# Test 30 = kalici oyun profili: 30 fps, dokular bozulmasin.
#   (varsayilan) native 30 fps, FG kapali.
#   -Fg   : frame generation 2x ACIK (gosterilen kare ~2x; VRAM/RAM baskisi
#           daha yuksek).
#   -Pool : Test 30 + VICTORY_POOL_SMALL=1 + TEXTURE_BUDGET_MB=1200
#           (kartta ~800 MB az yer; doku kuyrugu bosalir, agaclar tam gelir).
#   -DryRun : oyunu BASLATMAZ; yalniz ortami ve yolu yazdirip cikar.
#   -Dakika N : olcum kosusu; N dakika sonra oyunu kendisi kapatir ve
#           ANALYZE-30 raporunu basar (elle oynamadan A/B icin).
# Oyunu normalde kullanici calistirir; -Dakika yalniz olcum icindir.
#
# Kullanim:  play-30fps.cmd            (lab kokunde, native 30 fps)
#            play-30fps-fg.cmd         (FG 2x ile daha akici)
#            play-30fps-pool.cmd       (kartta yer yoksa / agaclar eksikse)
#            TEST-30.cmd / TEST-26.cmd (ayni seylar, VictoryLab icinde)
#            PLAY-TEST30.ps1 -Dakika 8 (otomatik 8 dakikalik olcum)

$running = Get-Process victory -ErrorAction SilentlyContinue
if ($running -and -not $DryRun) {
    Write-Host "UYARI: victory.exe zaten calisiyor (PID: $($running.Id -join ', '))."
    Write-Host "Once oyunu kapat, sonra bu betigi calistir."
    exit 1
}

# F1 menusunun dosyasini profille degistir; oyun kapaninca eski haline don.
# -KeepF1: kullanicinin kendi F1 ayarlari (DLSS performance / 550p sahne)
# oldugu gibi kalir; yalniz ortam degisir. Oynamak icin bu.
$settingsPath = Join-Path $LabRoot 'nvidia-probe\victory-settings.txt'
$profilePath  = Join-Path $LabRoot ("nvidia-probe\" + $(if ($Tune -or $T32 -or $T33 -or $T34 -or $T35 -or $T36 -or $T37 -or $T38 -or $T39 -or $T40 -or $T41 -or $T42 -or $T43) { 'victory-settings.test31.txt' } elseif ($FrameGen) { 'victory-settings.30fps-fg.txt' } else { 'victory-settings.30fps.txt' }))
$backupPath   = Join-Path $LabRoot 'nvidia-probe\victory-settings.onceki-test59.txt'
# Kullanicinin kendi F1 ayarlari: oyun kapaninca geri konur. Oyun F1'den yeni
# bir sey yazdiysa dokunulmaz (asagidaki karsilastirma).
function Restore-Settings {
    if ($KeepF1 -or $DryRun) { return }
    if (-not (Test-Path $backupPath)) { return }
    if (Test-Path $settingsPath) {
        $now  = Get-Content -LiteralPath $settingsPath -Raw
        $prof = Get-Content -LiteralPath $profilePath -Raw
        if ($now -ne $prof) { return }
    }
    Copy-Item $backupPath $settingsPath -Force
    Write-Host 'F1 ayar dosyasi eski haline donduruldu.'
}
if ($KeepF1) {
    Write-Host '    F1 ayarlari: kullanicinin kendi dosyasi (degistirilmiyor)'
} elseif (-not $DryRun) {
    if (Test-Path $settingsPath) {
        Copy-Item $settingsPath $backupPath -Force
    }
    Copy-Item $profilePath $settingsPath -Force
}

Get-ChildItem Env:VICTORY_* | ForEach-Object { Remove-Item "Env:$($_.Name)" }
if ($T58) {
    . (Join-Path $LabRoot 'env-test58.ps1')
    $TestLabel = 'Test 59'
    Write-Host '--- Test 59: GitHub performans degisiklikleri; gercek FPS henuz dogrulanmadi ---'   # Test 49 + duzeltilmis in-place (yeni derleme)
} elseif ($T49) {
    . (Join-Path $LabRoot 'env-test49.ps1')   # Test 48 + sifir-kopya bellek (INPLACE=3)
} elseif ($T48) {
    . (Join-Path $LabRoot 'env-test48.ps1')   # Test 47 + RAM pini 6 GB
} elseif ($T47) {
    . (Join-Path $LabRoot 'env-test47.ps1')   # Test 46 + calisma kumesi 8 GB (KEEP_RAM_GB) + lowspec kirpma
} elseif ($T46) {
    . (Join-Path $LabRoot 'env-test46.ps1')   # YAMALI derleme: PR #4827 (doku ilk-yukleme karari)
} elseif ($T45) {
    . (Join-Path $LabRoot 'env-test45.ps1')   # Test 44 + olculen hiz seti
} elseif ($T44) {
    . (Join-Path $LabRoot 'env-test44.ps1')   # Test 41 + KEEP_SHOWN=2
} elseif ($T43) {
    . (Join-Path $LabRoot 'env-test43.ps1')   # foxhound derlemesi
} elseif ($T42) {
    . (Join-Path $LabRoot 'env-test42.ps1')   # Test 41 + STORE_BESIDE
} elseif ($T41) {
    . (Join-Path $LabRoot 'env-test41.ps1')   # Test 40 + render target rezervi 1556 MB
} elseif ($T40) {
    . (Join-Path $LabRoot 'env-test40.ps1')   # Test 39 + soguk kutuphane kuyrugu
} elseif ($T39) {
    . (Join-Path $LabRoot 'env-test39.ps1')   # YAMALI derleme: 4567 + 4890
} elseif ($T38) {
    . (Join-Path $LabRoot 'env-test38.ps1')   # YENI upstream derlemesi + Test 37 ortami
} elseif ($T37) {
    . (Join-Path $LabRoot 'env-test37.ps1')   # Test 36 + RAM kis
} elseif ($T36) {
    . (Join-Path $LabRoot 'env-test36.ps1')   # Test 34 + PACER KAPALI
} elseif ($T35) {
    . (Join-Path $LabRoot 'env-test35.ps1')   # Test 34 + PASSES_HOT + WAIT_SPIN
} elseif ($T34) {
    . (Join-Path $LabRoot 'env-test34.ps1')   # Test 33 + PIPELINE_WORKERS 2
} elseif ($T33) {
    . (Join-Path $LabRoot 'env-test33.ps1')   # Test 31 + FAST_CORES 3
} elseif ($T32) {
    . (Join-Path $LabRoot 'env-test32.ps1')   # Test 31 + ROOM %70
} elseif ($Tune) {
    . (Join-Path $LabRoot 'env-test31.ps1')   # Test 26 + SPARE_SCALE + RESIDENCY_HIGH
} elseif ($Pool) {
    . (Join-Path $LabRoot 'env-test26.ps1')   # env-test30 + POOL_SMALL=1
} else {
    . (Join-Path $LabRoot 'env-test30.ps1')
}

if ($FrameGen) {
    $env:VICTORY_MENU_FRAMEGEN = '2'
    $env:VICTORY_MENU_FG_TYPE = 'dlss'
    $env:VICTORY_FRAMEGEN = '1'
    $env:VICTORY_FRAMEGEN_X = '2'
    $env:VICTORY_TEXTURE_ROOM_PERCENT = '80'   # FG'nin ek hedeflerine yer
    Write-Host '    FRAME GENERATION 2x ACIK (gosterilen kare ~2x)'
}

if ($GpuProfile) {
    $env:VICTORY_CARD_METER_PIPELINES = '1'
    Write-Host 'GPU PROFILI: her pipeline icin GPU zamanlari kaydediliyor. Bu kosudaki FPS, normal profil ile birebir karsilastirilmaz.'
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$env:VICTORY_LOG_FILE = Join-Path $LabRoot ("performance-$stamp.log")
$label = if ($T58) { 'Test 59' } elseif ($T49) { 'Test 49' } elseif ($T48) { 'Test 48' } elseif ($T47) { 'Test 47' } elseif ($T46) { 'Test 46' } elseif ($T45) { 'Test 45' } elseif ($T44) { 'Test 44' } elseif ($T43) { 'Test 43' } elseif ($T42) { 'Test 42' } elseif ($T41) { 'Test 41' } elseif ($T40) { 'Test 40' } elseif ($T39) { 'Test 39' } elseif ($T38) { 'Test 38' } elseif ($T37) { 'Test 37' } elseif ($T36) { 'Test 36' } elseif ($T35) { 'Test 35' } elseif ($T34) { 'Test 34' } elseif ($T33) { 'Test 33' } elseif ($T32) { 'Test 32' } elseif ($Tune) { 'Test 31' } elseif ($Pool) { 'Test 26' } elseif ($FrameGen) { 'Test 30 FG' } else { 'Test 30' }
Write-Host ("{0} log: performance-{1}.log" -f $label, $stamp)

$exe = if ($T58) {
    Join-Path $LabRoot 'bench-target\release\victory.exe'
} elseif ($T49) {
    Join-Path $LabRoot 'review\t47\victory.exe'
} elseif ($T48) {
    Join-Path $LabRoot 'review\t47\victory.exe'
} elseif ($T47) {
    Join-Path $LabRoot 'review\t47\victory.exe'
} elseif ($T46) {
    Join-Path $LabRoot 'review\t46\victory.exe'
} elseif ($T43) {
    Join-Path $LabRoot 'review\foxhound\target-opt\release\victory.exe'
} elseif ($T38 -or $T39 -or $T40 -or $T41 -or $T42 -or $T44 -or $T45) {
    Join-Path $LabRoot 'review\upstream-nov30\target-opt\release\victory.exe'
} else {
    Join-Path $LabRoot 'review\upstream-nov29\target-opt\release\victory.exe'
}
# A Test 59 run must use the exact binary that passed this build's checks.
$hashFile = Join-Path $LabRoot 'test59-binary.sha256'
if (-not (Test-Path -LiteralPath $hashFile)) { throw 'Test 59 derlemesi henuz dogrulanmadi; hash dosyasi yok.' }
$expectedHash = (Get-Content -LiteralPath $hashFile -Raw).Trim()
$sha = [Security.Cryptography.SHA256]::Create()
$stream = [IO.File]::OpenRead($exe)
try { $actualHash = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-','') }
finally { $stream.Dispose(); $sha.Dispose() }
if ($actualHash -ne $expectedHash) {
    throw 'Test 59 ikilisi dogrulanan SHA256 ile eslesmiyor. Yanlis derleme ile oyun baslatilmadi.'
}
$game = Join-Path (Split-Path $LabRoot -Parent) 'GTA_6_FILES\game_scarlett_master.exe'

if ($DryRun) {
    Write-Host ''
    Write-Host '--- DRY RUN: oyun BASLATILMADI. Kontrol: ---'
    Write-Host ('  ikili      : {0}  ({1})' -f $exe, $(if (Test-Path $exe) { 'var' } else { 'YOK!' }))
    Write-Host ('  oyun       : {0}  ({1})' -f $game, $(if (Test-Path $game) { 'var' } else { 'YOK!' }))
    Write-Host ('  ayar dosyasi: {0}' -f $(if ($KeepF1) { 'kullanicinin kendi F1 dosyasi (degistirilmiyor)' } else { (Split-Path $profilePath -Leaf) + ' -> victory-settings.txt' }))
    Write-Host ('  log        : {0}' -f $env:VICTORY_LOG_FILE)
    Write-Host ''
    Get-ChildItem Env:VICTORY_* | Sort-Object Name | ForEach-Object {
        '  {0,-40} {1}' -f $_.Name, $_.Value
    }
    Restore-Settings
    exit 0
}

[pscustomobject]@{
    Test = 59; StartedAt = (Get-Date).ToString('o'); BinarySha256 = $expectedHash
    GpuProfile = [bool]$GpuProfile; MemReductRunning = [bool](Get-Process memreduct -ErrorAction SilentlyContinue)
    FrameGeneration = $env:VICTORY_MENU_FRAMEGEN; TextureBudgetMiB = $env:VICTORY_TEXTURE_BUDGET_MB
    TextureSoftMiB = $env:VICTORY_TEXTURE_SOFT_MB; MeshRest = $env:VICTORY_MESH_REST
    PerformanceLog = $env:VICTORY_LOG_FILE
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $LabRoot "run-metadata-$stamp.json") -Encoding UTF8

# --- bellek olcumu: oyun kapaninca ram-<stamp>.csv kalir ---
$csv = Join-Path $LabRoot "ram-$stamp.csv"
"time,ws_mb,private_mb,commit_mb,gpu_mb,gpu_pct,free_ram_mb,memreduct_running,gpu_clock_mhz,gpu_memory_clock_mhz,gpu_power_w,gpu_power_limit_w,gpu_temp_c,gpu_pstate" | Set-Content -LiteralPath $csv
$sampler = Start-Job -ArgumentList $csv -ScriptBlock {
    param($csv)
    $smi = Join-Path $env:SystemRoot 'System32\nvidia-smi.exe'
    while ($true) {
        $p = Get-Process victory -ErrorAction SilentlyContinue
        if ($p) {
            $gpu = ''; $gpup = ''; $clock = ''; $memoryClock = ''; $power = ''; $powerLimit = ''; $temperature = ''; $pstate = ''
            if (Test-Path $smi) {
                $q = & $smi --query-gpu=memory.used,utilization.gpu,clocks.gr,clocks.mem,power.draw,power.limit,temperature.gpu,pstate --format=csv,noheader,nounits 2>$null
                if ($q) { $parts = ($q | Select-Object -First 1) -split ','; $gpu = $parts[0].Trim(); $gpup = $parts[1].Trim(); if ($parts.Count -ge 8) { $clock=$parts[2].Trim(); $memoryClock=$parts[3].Trim(); $power=$parts[4].Trim(); $powerLimit=$parts[5].Trim(); $temperature=$parts[6].Trim(); $pstate=$parts[7].Trim() } }
            }
            $free = [int]((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory / 1KB)
            $memReduct = [int][bool](Get-Process memreduct -ErrorAction SilentlyContinue)
            $line = "{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12},{13}" -f (Get-Date -Format 'HH:mm:ss'),
                [int]($p.WorkingSet64 / 1MB), [int]($p.PrivateMemorySize64 / 1MB),
                [int]($p.PagedMemorySize64 / 1MB), $gpu, $gpup, $free, $memReduct, $clock, $memoryClock, $power, $powerLimit, $temperature, $pstate
            Add-Content -LiteralPath $csv -Value $line
        }
        Start-Sleep -Seconds 5
    }
}

# Olcum kosusu: yukleme ekranini gecmek icin gercek klavye olayi (nudge).
# Oyun 11 draws/frame'de tus bekliyor; SendKeys'e bakmiyor, SendInput'e bakiyor
# (kanit: 2026-11-30 21:18, ayni saniyede 11 -> 2818 draws).
$nudger = $null
if ($Dakika -gt 0) {
    $nudger = Start-Job -ArgumentList (Join-Path $LabRoot 'nudge.ps1') -ScriptBlock {
        param($script)
        Start-Sleep -Seconds 30
        # nudge kendi icinde draws artana kadar (en fazla 240 s) Enter/Space
        # gonderir; oyun birkac ayri "devam" ekrani gosteriyor (profil secimi,
        # parlaklik...). Kanit 21:40: 5 tur sonra 4 -> 1705 draws.
        & powershell -NoProfile -ExecutionPolicy Bypass -File $script -Saniye 240 -Sessiz
        Start-Sleep -Seconds 15
        & powershell -NoProfile -ExecutionPolicy Bypass -File $script -Saniye 180 -Sessiz
    }
}

# Olcum kosusu: -Dakika N verilirse N dakika sonra oyunu kapatir.
$stopper = $null
if ($Dakika -gt 0) {
    Write-Host ("    OLCUM KOSUSU: {0} dakika sonra oyun kendiliginden kapanacak." -f $Dakika)
    $stopper = Start-Job -ArgumentList $Dakika -ScriptBlock {
        param($dakika)
        Start-Sleep -Seconds ($dakika * 60)
        $p = Get-Process victory -ErrorAction SilentlyContinue
        if (-not $p) { return }
        $p.CloseMainWindow() | Out-Null
        Start-Sleep -Seconds 10
        $p = Get-Process victory -ErrorAction SilentlyContinue
        if ($p) { $p | Stop-Process -Force }
    }
}

try {
    $consoleLog = Join-Path $LabRoot ("konsol-$stamp.log")
    # 2>&1 + ErrorActionPreference=Stop, exe'nin her stderr satirinda betigi
    # keserdi; Continue ile satirlar sadece dosyaya yazilir.
    $eap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    & $exe run $game --execute --console series-s *>&1 | Tee-Object -FilePath $consoleLog
    $ErrorActionPreference = $eap
} finally {
    Stop-Job $sampler -ErrorAction SilentlyContinue
    Remove-Job $sampler -Force -ErrorAction SilentlyContinue
    if ($stopper) { Stop-Job $stopper -ErrorAction SilentlyContinue; Remove-Job $stopper -Force -ErrorAction SilentlyContinue }
    Restore-Settings
    Write-Host "Bellek kaydi: $csv"
    $log = $env:VICTORY_LOG_FILE
    Write-Host ""
    Write-Host ("=== {0} ozet (istatistik icin) ===" -f $label)
    if (Test-Path $log) {
        $l = Get-Content $log | ForEach-Object { $_ -replace '\x1b\[[0-9;]*m', '' }
        $fps = @()
        foreach ($h in ($l | Select-String -Pattern '([\d.]+) fps, ([\d.]+) ms/frame')) {
            $fps += [double]$h.Matches[0].Groups[1].Value
        }
        if ($fps.Count) {
            $sorted = $fps | Sort-Object
            $med = $sorted[[int]($sorted.Count / 2)]
            $p10 = $sorted[[int]($sorted.Count * 0.10)]
            'fps: satir={0}  medyan={1:N1}  p10={2:N1}  en iyi={3:N1}  son={4:N1}' -f `
                $fps.Count, $med, $p10, $sorted[-1], $fps[-1]
        }
        $mem = $l | Select-String -Pattern 'memory now: committed' | Select-Object -Last 1
        if ($mem) { $mem.Line.Trim() }
        'kartta yer yok (no room for new ones): {0} satir' -f ($l | Select-String -Pattern 'no room for new ones' | Measure-Object).Count
        $f = $l | Select-String -Pattern 'pipeline failures' | Select-Object -Last 1
        if ($f) { 'son pipeline: ' + $f.Line.Trim() }
        $u = $l | Select-String -Pattern 'do not translate' | Select-Object -Last 1
        if ($u) { 'son shader: ' + $u.Line.Trim() }
    } else {
        Write-Host "(log yok: oyun hic baslamadi)"
    }
    if (Test-Path $log) {
        Write-Host ""
        Write-Host "=== VERDICT (ANALYZE-30) ==="
        if (-not $GpuProfile) {
        & (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe') -NoProfile -ExecutionPolicy Bypass -File (Join-Path $LabRoot 'ANALYZE-30.ps1') -Log $log 2>&1 | ForEach-Object { $_ }
        } else { Write-Host 'GPU PROFILI: FPS basari karari verilmedi; shader zamanlari icin kullanilir.' }
        Write-Host ""
        Write-Host '=== Test 59: bellek tepe ornekleri ve kaynak temizligi ==='
        if ($GpuProfile) {
            & (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe') -NoProfile -ExecutionPolicy Bypass -File (Join-Path $LabRoot 'ANALYZE-GPU55.ps1') -LogPath $log 2>&1 | Tee-Object -FilePath (Join-Path $LabRoot "GPU-PROFILE59-$stamp.txt")
        }
        & (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe') -NoProfile -ExecutionPolicy Bypass -File (Join-Path $LabRoot 'ANALYZE-55.ps1') -LogPath $log 2>&1 | Tee-Object -FilePath (Join-Path $LabRoot "SONUC-TEST59-$stamp.txt")
    }
}
