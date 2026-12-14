#Requires -Version 7
# AmericasM load test, game side: starts the installed AmericasM game client hidden (off screen,
# never focused) and muted, joins the load-test server like a normal player, and records
# everything the player would feel while the bots play around him:
#   - net_feel / perf / health lines the client writes every 30 s (frame time p50/p95/p99, hitches,
#     render delay, jitter, extrapolation, snaps, sync cost), parsed into netfeel.csv
#   - game process CPU, memory, threads, handles every 5 s (client-proc.csv), GPU use if available
#   - a screenshot every -ShotEverySecs (what the player sees: are the bots there, is it smooth)
#   - crashes: exit codes, asi-crash.log, Windows crash dumps; the game is started again after a crash
#   - all client logs, zipped at the end into one archive to commit with the results
#
#   pwsh -File play-hidden.ps1 -Server <vps-ip>:30120 -InstallDir "C:\Games\AmericasM" -Minutes 150
#
# Stop early with Ctrl+C: the clean-up and the archive still run.
param(
    [Parameter(Mandatory)] [string]$Server,
    # Folder AmericasM Setup installed into (has bin\larp.exe|vodka.exe|victory.exe and game-dir.txt).
    [string]$InstallDir = '',
    # Or give the two programs directly.
    [string]$GameHost = '',
    [string]$GameExe = '',
    [int]$Minutes = 150,
    [string]$Nick = 'RealPlayer',
    [string]$Out = "$HOME\americasm-loadtest-client",
    [int]$ShotEverySecs = 60,
    [string]$Resolution = '1920x1080'
)
$ErrorActionPreference = 'Continue'
Add-Type -Path (Join-Path $PSScriptRoot '..\..\..\templates\asx-rp-starter\livecheck\Hide.cs')

# --- Find the game. ---------------------------------------------------------------------------
if (-not $InstallDir -and -not $GameHost) {
    # The AmericasM Setup puts a shortcut in the Start menu / on the desktop; its folder is the install.
    $sh = New-Object -ComObject WScript.Shell
    $lnk = Get-ChildItem "$env:APPDATA\Microsoft\Windows\Start Menu", "$env:ProgramData\Microsoft\Windows\Start Menu", "$HOME\Desktop", "$env:PUBLIC\Desktop" -Recurse -Filter 'AmericasM*.lnk' -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($lnk) { $t = $sh.CreateShortcut($lnk.FullName).TargetPath; if ($t) { $InstallDir = Split-Path $t } }
    if (-not $InstallDir -or -not (Test-Path "$InstallDir\game-dir.txt")) {
        $hit = Get-PSDrive -PSProvider FileSystem | ForEach-Object { Get-ChildItem "$($_.Root)" -Recurse -Depth 4 -Filter game-dir.txt -ErrorAction SilentlyContinue } | Select-Object -First 1
        if ($hit) { $InstallDir = $hit.DirectoryName }
    }
    if ($InstallDir) { "found AmericasM install: $InstallDir" }
}
if (-not $GameHost -and $InstallDir) {
    $GameHost = 'larp.exe', 'vodka.exe', 'victory.exe' | ForEach-Object { Join-Path $InstallDir "bin\$_"; Join-Path $InstallDir $_ } |
        Where-Object { Test-Path $_ } | Select-Object -First 1
}
if (-not $GameExe -and $InstallDir -and (Test-Path "$InstallDir\game-dir.txt")) {
    $GameExe = Join-Path (Get-Content "$InstallDir\game-dir.txt" -TotalCount 1).Trim() 'game_scarlett_master.exe'
}
if (-not $GameHost -or -not (Test-Path $GameHost)) { throw "game host not found: pass -InstallDir (AmericasM install folder) or -GameHost" }
if (-not $GameExe -or -not (Test-Path $GameExe)) { throw "game exe not found: pass -InstallDir or -GameExe" }

$stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmss')
$run = Join-Path $Out "client-$stamp"
$data = Join-Path $run 'data-mp'; $logs = Join-Path $run 'logs'; $cap = Join-Path $run 'screenshots'
New-Item -ItemType Directory -Force $run, $data, $logs, $cap, "$run\appdata", "$run\cache" | Out-Null
function Write-Run([string]$line) { "$((Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')) $line" | Tee-Object -Append -FilePath "$run\run.log" }

# Keep the player's own graphics settings if the install has them.
if ($InstallDir) {
    $sp = Get-ChildItem -Path "$InstallDir\data-mp", "$InstallDir\data" -Recurse -Filter settings.ini -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($sp) {
        $dst = Join-Path $data (Split-Path -Leaf (Split-Path -Parent $sp.FullName))
        New-Item -ItemType Directory -Force $dst | Out-Null; Copy-Item $sp.FullName $dst -Force
        Write-Run "copied settings from $($sp.FullName)"
    }
}

# System facts for the report (no names, no addresses).
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$gpu = Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) driver $($_.DriverVersion)" }
$os = Get-CimInstance Win32_OperatingSystem
@(
    "cpu: $($cpu.Name) ($($cpu.NumberOfCores) cores / $($cpu.NumberOfLogicalProcessors) threads)"
    "ram: $([math]::Round($os.TotalVisibleMemorySize / 1MB, 1)) GB"
    "gpu: $($gpu -join '; ')"
    "os: $($os.Caption) $($os.Version)"
    "resolution: $Resolution windowed, off screen"
    "game host: $(Split-Path -Leaf $GameHost)  game: $(Split-Path -Leaf $GameExe)"
    "client asi: $((Get-Item (Join-Path (Split-Path $GameExe) 'americasm.asi') -ErrorAction SilentlyContinue).LastWriteTimeUtc)"
) | Set-Content "$run\environment.txt"

# --- Client environment (same switches the installed launcher sets). ----------------------------
$env:AMERICASM_MP = '1'; $env:CTA_MP = '1'; $env:LARP_MP = '0'
$env:AMERICASM_SERVER = $Server
$env:AMERICASM_NICK = $Nick
$env:AMERICASM_DATA_DIR = $data; $env:LARP_DATA_DIR = $data; $env:VICTORY_DATA_DIR = $data
$env:AMERICASM_LOG_DIR = $logs
$env:AMERICASM_APPDATA_DIR = "$run\appdata"
$env:AMERICASM_QA_CAPTURE_DIR = $cap
$env:LARP_CACHE_DIR = "$run\cache"; $env:VICTORY_CACHE_DIR = "$run\cache"
$env:LARP_RESOLUTION = $Resolution
$env:LARP_DISPLAY_MODE = 'windowed'
$env:SDL_VIDEO_WINDOW_POS = '-32000,-32000'
$env:LARP_DS_HAPTICS = '0'; $env:LARP_DS_TRIGGERS = '0'; $env:LARP_DUALSENSE = '0'

$started = New-Object 'System.Collections.Generic.HashSet[int]'
function Get-Tree([int]$root) {
    $all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId
    $set = New-Object 'System.Collections.Generic.HashSet[int]'; [void]$set.Add($root)
    do { $n = $set.Count; foreach ($p in $all) { if ($set.Contains([int]$p.ParentProcessId)) { [void]$set.Add([int]$p.ProcessId) } } } while ($set.Count -ne $n)
    foreach ($p in $set) { [void]$started.Add($p) }
    return , $set
}
function Start-Client {
    $id = [AsxHide]::Start($GameHost, "run `"$GameExe`" --execute -- -skipToIIS", (Split-Path $GameHost))
    Write-Run "client started pid $id"
    [void]$started.Add($id)
    return $id
}
function Stop-Tree([int]$id) {
    $tree = Get-Tree $id
    & taskkill.exe /PID $id /T /F 2>&1 | Out-Null
    foreach ($p in $tree) { Stop-Process -Id $p -Force -ErrorAction SilentlyContinue }
}

"ts,pid,name,cpu_pct,working_set_mb,private_mb,threads,handles,gpu_pct" | Set-Content "$run\client-proc.csv"
$gpuCounter = $true
$client = Start-Client; $clientStart = Get-Date
$end = (Get-Date).AddMinutes($Minutes)
$strikes = 0; $tree = $null; $everMuted = $false; $lastMute = ''; $tick = 0
$nextProc = Get-Date; $nextShot = (Get-Date).AddSeconds(90); $lastCpu = @{}; $lastT = Get-Date
$restarts = 0
try {
    while ((Get-Date) -lt $end) {
        $tick++
        if (-not (Get-Process -Id $client -ErrorAction SilentlyContinue)) {
            $code = try { (Get-Process -Id $client -ErrorAction Stop).ExitCode } catch { 'unknown' }
            Write-Run "CLIENT EXITED (crash or kicked) after $([int]((Get-Date) - $clientStart).TotalSeconds) s, exit=$code"
            Get-ChildItem $data -Filter 'asi-crash*.log' -Recurse -ErrorAction SilentlyContinue | ForEach-Object { Copy-Item $_.FullName "$run\crash-$restarts-$($_.Name)" }
            $restarts++
            if ($restarts -gt 10) { Write-Run 'giving up after 10 client restarts'; break }
            Start-Sleep 10
            $client = Start-Client; $clientStart = Get-Date; $tree = $null; $everMuted = $false; $strikes = 0
            continue
        }
        if ($null -eq $tree -or ($tick % 50) -eq 0) { $tree = Get-Tree $client }

        # Hidden: off screen and never focused. Two strikes stop the run (never disturb the desktop).
        foreach ($h in [AsxHide]::Windows($tree)) {
            $d = [AsxHide]::Describe($h)
            if ((-not [AsxHide]::IsOffScreen($h) -and -not ($d -match 'iconic=True')) -or ($d -match 'foreground=True')) { $strikes++; Write-Run "visible or focused (strike $strikes): $d" }
            [AsxHide]::NoActivate($h)
            if (-not [AsxHide]::IsOffScreen($h)) { [AsxHide]::OffScreen($h) }
        }
        if ($strikes -ge 2) { Write-Run 'ABORT: the game window would not stay hidden'; break }

        # Muted: every audio session of the game, re-applied as new ones appear.
        $m = try { [AsxHide]::Mute($tree) } catch { "error $($_.Exception.Message)" }
        if ($m -ne $lastMute) { Write-Run "muted sessions $m"; $lastMute = $m }
        if ($m -match '^([1-9]\d*)/\1$') { $everMuted = $true }
        if (-not $everMuted -and ((Get-Date) - $clientStart).TotalSeconds -gt 120) { Write-Run 'ABORT: the game could not be confirmed muted within 2 minutes'; break }

        # Process stats every 5 s.
        if ((Get-Date) -ge $nextProc) {
            $now = Get-Date; $dt = [math]::Max(($now - $lastT).TotalSeconds, 0.001); $lastT = $now; $nextProc = $now.AddSeconds(5)
            $gpuPct = ''
            if ($gpuCounter) {
                try {
                    $samples = (Get-Counter '\GPU Engine(*engtype_3D)\Utilization Percentage' -ErrorAction Stop).CounterSamples
                    $gpuPct = [math]::Round((($samples | Where-Object { $p = $_.InstanceName; $tree | Where-Object { $p -match "pid_$_\b" } } | Measure-Object CookedValue -Sum).Sum), 1)
                } catch { $gpuCounter = $false }
            }
            foreach ($id in $tree) {
                $p = Get-Process -Id $id -ErrorAction SilentlyContinue; if (-not $p) { continue }
                $cpuS = $p.TotalProcessorTime.TotalSeconds
                $pct = if ($lastCpu.ContainsKey($id)) { [math]::Round(($cpuS - $lastCpu[$id]) / $dt * 100, 1) } else { 0 }
                $lastCpu[$id] = $cpuS
                "$($now.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')),$id,$($p.ProcessName),$pct,$([math]::Round($p.WorkingSet64 / 1MB)),$([math]::Round($p.PrivateMemorySize64 / 1MB)),$($p.Threads.Count),$($p.HandleCount),$gpuPct" | Add-Content "$run\client-proc.csv"
            }
        }
        # Screenshot request (the client saves <name>.bmp into the capture folder).
        if ((Get-Date) -ge $nextShot) {
            $nextShot = (Get-Date).AddSeconds($ShotEverySecs)
            Set-Content -Path "$cap\capture.req" -Value ("shot-" + (Get-Date).ToUniversalTime().ToString('HHmmss')) -NoNewline
        }
        Start-Sleep -Milliseconds 200
    }
} finally {
    Write-Run 'stopping the game'
    Stop-Tree $client
    $left = @($started | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue })
    foreach ($p in $left) { Stop-Process -Id $p -Force -ErrorAction SilentlyContinue }
    Write-Run "left running: $(@($started | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue }).Count)"

    # Collect every log, crash file and dump; parse net_feel lines into a CSV.
    Get-ChildItem $data, $logs, "$run\appdata" -Recurse -Include *.log, *.txt, *.json -ErrorAction SilentlyContinue |
        Where-Object { $_.Length -lt 200MB } | ForEach-Object { Copy-Item $_.FullName (Join-Path $logs ("copy-" + $_.Name)) -ErrorAction SilentlyContinue }
    Get-ChildItem "$env:LOCALAPPDATA\CrashDumps" -Filter '*.dmp' -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -gt (Get-Date).AddMinutes(-$Minutes - 5) } | ForEach-Object { Copy-Item $_.FullName $run; Write-Run "crash dump $($_.Name)" }
    $rows = foreach ($f in Get-ChildItem $run -Recurse -Filter 'americasm*.log' -ErrorAction SilentlyContinue) {
        foreach ($l in Select-String -Path $f.FullName -Pattern 'net_feel' -ErrorAction SilentlyContinue) {
            $t = $l.Line
            $m = [regex]::Match($t, 'frame_ms p50=([\d.]+) p95=([\d.]+) p99=([\d.]+) max=([\d.]+) hitches=(\d+) frames=(\d+).*rtt=(\d+) loss=([\d.]+)% delay=([\d.]+)ms jitter=([\d.]+)ms clock_snaps=(\d+).*ped extrap=([\d.]+)% max_extrap=(\d+)ms.*snaps=(\d+)')
            if ($m.Success) { ($t.Substring(0, [math]::Min(24, $t.Length)) -replace ',', ' ') + ',' + (($m.Groups | Select-Object -Skip 1 | ForEach-Object Value) -join ',') }
        }
    }
    "time,frame_p50_ms,frame_p95_ms,frame_p99_ms,frame_max_ms,hitches,frames,rtt_ms,loss_pct,render_delay_ms,jitter_ms,clock_snaps,ped_extrap_pct,max_extrap_ms,ped_snaps" | Set-Content "$run\netfeel.csv"
    $rows | Add-Content "$run\netfeel.csv"
    Write-Run "net_feel samples: $(@($rows).Count)  restarts: $restarts"
    Remove-Item "$run\cache" -Recurse -Force -ErrorAction SilentlyContinue
    Compress-Archive -Path "$run\*" -DestinationPath "$run.zip" -Force
    Write-Run "archive: $run.zip"
}
