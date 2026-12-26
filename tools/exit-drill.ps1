# exit-drill.ps1 -- P21/C10 exit-path drill for the v1.0.0-rc.14 candidate.
# WRITTEN ONLY IN THE OBSERVATION WINDOW; DO NOT RUN IT NOW.
# Run only after the observation window is closed and the candidate bundle
# (target\dist-release\v1.0.0-rc.14) exists. 20 x (cold start -> plugins/HUD healthy
# + 3s stable -> stop.flag graceful stop). Each cycle records exit code, duration,
# dump count before/after and the last 3 log lines. One extra run triggers 10
# hot reloads (plugins_reload.flag) and records the C2 "plugin bytes kept alive"
# lines: loads= / lib_handles= / process_modules= / plugin_modules=.
# Temp root only (T5 t5-work pattern): copies the candidate bundle, installs it
# with /S /NOTASK /DIR=<temp root> and seeds an isolated pipe_name plus
# idle_shutdown_enabled=false. Never touches the real install root, never uses
# target\release\wbox-rs.exe, never kills a process (only stop.flag), never
# deletes a dump. Run elevated in a clean context (normally a temporary task)
# and with no game active (hot reload only runs in the Idle phase).
param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Bundle = '',
  [string]$Version = '1.0.0-rc.14',
  [string]$Ev = '',
  [string]$Work = '',
  [int]$Cycles = 20,
  [int]$Reloads = 10,
  [int]$StableSec = 3
)
$ErrorActionPreference = 'Stop'
$utf8 = New-Object Text.UTF8Encoding($false)
try { [Console]::OutputEncoding = $utf8 } catch { }

if (-not $Bundle) { $Bundle = Join-Path $Project ("target\dist-release\v" + $Version) }
if (-not $Ev) { $Ev = Join-Path $Project ("target\evidence\" + (Get-Date).ToString('yyyyMMdd') + '\C10') }
if (-not $Work) { $Work = Join-Path $Project 'target\exit-drill-work' }
$Root = Join-Path $Work 'root'
$BundleCopy = Join-Path $Work 'bundle'
$PipeName = 'wbox-rs-exit-drill'
$Log = Join-Path $Ev 'exit-drill.log'
$DumpDir = Join-Path $Project 'target\p10-repro\dumps'
$InstallRoot = 'C:\wbox-rs-install'
$RegKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\WBOX-RS'
$TargetReleaseExe = Join-Path $Project 'target\release\wbox-rs.exe'
$script:activeProc = $null

function W([string]$s) {
  $line = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff') + ' ' + $s
  [IO.File]::AppendAllText($Log, $line + "`r`n", $utf8)
}
function Sha256([string]$p) { (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLower() }
function Get-DumpNames() {
  @(Get-ChildItem -LiteralPath $DumpDir -Filter '*.dmp' -ErrorAction SilentlyContinue |
    Sort-Object Name | ForEach-Object { $_.Name })
}
function SnapshotPath([string]$root) {
  $o = @()
  $sp = Join-Path $root 'state.json'
  if (Test-Path -LiteralPath $sp) { $o += 'state_sha256=' + (Sha256 $sp) } else { $o += 'state=ABSENT' }
  $ci = Get-Item -LiteralPath (Join-Path $root 'bin\current') -Force -ErrorAction SilentlyContinue
  if ($ci) { $o += 'junction=' + ((@($ci.Target) -join ';')) } else { $o += 'junction=ABSENT' }
  $xp = Join-Path $root 'bin\current\wbox-rs.exe'
  if (Test-Path -LiteralPath $xp) { $o += 'exe_sha256=' + (Sha256 $xp) } else { $o += 'exe=ABSENT' }
  $files = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force -ErrorAction SilentlyContinue)
  $o += 'file_count=' + $files.Count
  return ($o -join '; ')
}
function TargetSnapshot() {
  if (-not (Test-Path -LiteralPath $TargetReleaseExe)) { return 'ABSENT' }
  $i = Get-Item -LiteralPath $TargetReleaseExe
  return ((Sha256 $TargetReleaseExe) + '|' + $i.LastWriteTime.ToString('o'))
}
function TempProcs() {
  $all = @(Get-CimInstance Win32_Process -Filter "Name='wbox-rs.exe'" -ErrorAction SilentlyContinue)
  return @($all | Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -like ($Root + '*')) })
}
function Read-LogSince([string]$path, [long]$offset) {
  if (-not (Test-Path -LiteralPath $path)) { return '' }
  $fs = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
  try {
    if ($fs.Length -lt $offset) { $offset = 0 }
    [void]$fs.Seek($offset, 'Begin')
    $sr = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
    $text = $sr.ReadToEnd()
    $sr.Dispose()
    return $text
  } finally { $fs.Dispose() }
}
function PipePing() {
  try {
    $c = New-Object System.IO.Pipes.NamedPipeClientStream('.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
    $c.Connect(2500)
    $b = [Text.Encoding]::ASCII.GetBytes('ping')
    $c.Write($b, 0, $b.Length); $c.Flush()
    $buf = New-Object byte[] 512
    $n = $c.Read($buf, 0, 512)
    $c.Dispose()
    return ([Text.Encoding]::ASCII.GetString($buf, 0, $n)).Trim([char]0, [char]13, [char]10, [char]32)
  } catch { return ('ERR:' + $_.Exception.Message.Split("`n")[0]) }
}
function Run-Installer([string]$inst, [string[]]$argv) {
  W ("CMD " + $inst + " " + ($argv -join ' '))
  $t0 = Get-Date
  $out = @(& $inst @argv 2>&1 | ForEach-Object { [string]$_ })
  $code = $LASTEXITCODE
  $ms = [int]((Get-Date) - $t0).TotalMilliseconds
  foreach ($ln in (($out -join "`r`n") -split "`r?`n")) { if ($ln.Trim()) { W ("OUT [" + $ln.Trim() + "]") } }
  W ("EXIT code={0} elapsed_ms={1}" -f $code, $ms)
  return @{ Code = $code; Out = ($out -join "`r`n") }
}
function Start-TempGuard([string]$tag) {
  $glog = Join-Path $Root 'guard_rs.log'
  $offset = [long]0
  if (Test-Path -LiteralPath $glog) { $offset = (Get-Item -LiteralPath $glog).Length }
  $gp = Join-Path $Root 'guard.pid'
  if (Test-Path -LiteralPath $gp) { Remove-Item -LiteralPath $gp -Force -ErrorAction SilentlyContinue }
  $exe = Join-Path $Root 'bin\current\wbox-rs.exe'
  if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "TEMP_EXE_MISSING $exe" }
  $t0 = Get-Date
  $p = Start-Process -FilePath $exe -ArgumentList 'run' -WorkingDirectory $Root -PassThru
  $script:activeProc = $p
  $deadline = (Get-Date).AddSeconds(60)
  $healthy = $false
  while ((Get-Date) -lt $deadline) {
    if ($p.HasExited) { break }
    if (Test-Path -LiteralPath $gp) {
      $pidv = 0
      try { $pidv = [int]((Get-Content -LiteralPath $gp -Raw -ErrorAction Stop).Trim()) } catch { $pidv = 0 }
      if ($pidv -eq $p.Id) {
        $txt = Read-LogSince $glog $offset
        if (($txt -match 'wbox-rs v') -and ($txt -match 'zip .*?8\s*/\s*8') -and ($txt -match '\u63D2\u4EF6\u6A21\u5757\u4FDD\u6D3B loads=1 ')) { $healthy = $true; break }
      }
    }
    Start-Sleep -Milliseconds 200
  }
  if (-not $healthy) {
    $st = if ($p.HasExited) { 'exited code=' + $p.ExitCode } else { 'running' }
    throw "GUARD_NOT_HEALTHY tag=$tag $st"
  }
  Start-Sleep -Seconds $StableSec
  if ($p.HasExited) { throw "GUARD_DIED_AFTER_STABLE tag=$tag exit=$($p.ExitCode)" }
  $bad = @()
  try {
    $mods = @((Get-Process -Id $p.Id -ErrorAction Stop).Modules)
    $bad = @($mods | ForEach-Object { $_.ModuleName } | Where-Object { $_ -match '(?i)tsbx|sandbox|workbuddy|wb-|hook64' })
  } catch { }
  if ($bad.Count -gt 0) { throw "GUARD_SANDBOX_DIRTY tag=$tag modules=$($bad -join ',')" }
  $ping = PipePing
  W ("  START tag={0} pid={1} healthy_ms={2} stable_sec={3} pipe={4}" -f $tag, $p.Id, [int]((Get-Date) - $t0).TotalMilliseconds, $StableSec, $ping)
  return [pscustomobject]@{ Proc = $p; StartTime = $t0; LogOffset = $offset; Pipe = $ping }
}
function Stop-TempGuard([string]$tag, $proc, [datetime]$t0) {
  $sf = Join-Path $Root 'stop.flag'
  $gp = Join-Path $Root 'guard.pid'
  [IO.File]::WriteAllText($sf, 'stop', $utf8)
  $exited = $proc.WaitForExit(30000)
  $code = $null
  if ($exited) {
    $code = $proc.ExitCode
    $script:activeProc = $null
  }
  $deadline = (Get-Date).AddSeconds(5)
  while ((Get-Date) -lt $deadline -and ((Test-Path -LiteralPath $gp) -or (Test-Path -LiteralPath $sf))) { Start-Sleep -Milliseconds 200 }
  $ms = [int]((Get-Date) - $t0).TotalMilliseconds
  W ("  STOP tag={0} exited={1} exit_code={2} duration_ms={3} guard_pid_gone={4} stop_flag_gone={5}" -f $tag, $exited, $code, $ms, (-not (Test-Path -LiteralPath $gp)), (-not (Test-Path -LiteralPath $sf)))
  return [pscustomobject]@{ Exited = $exited; ExitCode = $code; DurationMs = $ms; PidGone = (-not (Test-Path -LiteralPath $gp)); StopFlagGone = (-not (Test-Path -LiteralPath $sf)) }
}
function Record-CycleEnd([string]$tag, $stop, [string[]]$dumpsBefore) {
  $dumpsAfter = @(Get-DumpNames)
  $newDumps = @($dumpsAfter | Where-Object { $dumpsBefore -notcontains $_ })
  $glog = Join-Path $Root 'guard_rs.log'
  $tail = @(Get-Content -LiteralPath $glog -Tail 3 -Encoding UTF8 -ErrorAction SilentlyContinue)
  W ("CYCLE {0} end exit_code={1} duration_ms={2} dumps_before={3} dumps_after={4} new_dumps={5} exited={6} pid_gone={7} stop_flag_gone={8}" -f $tag, $stop.ExitCode, $stop.DurationMs, $dumpsBefore.Count, $dumpsAfter.Count, ($newDumps -join ','), $stop.Exited, $stop.PidGone, $stop.StopFlagGone)
  foreach ($l in $tail) { W ("  {0} logtail: {1}" -f $tag, $l) }
  if (-not $stop.Exited) { throw "CYCLE_NOT_EXITED tag=$tag stop_timeout=30s no_taskkill" }
  if ($stop.ExitCode -ne 0) { throw "CYCLE_BAD_EXIT tag=$tag exit=$($stop.ExitCode)" }
  if ($newDumps.Count -gt 0) { throw "CYCLE_NEW_DUMP tag=$tag new=$($newDumps -join ',')" }
  if (-not $stop.PidGone -or -not $stop.StopFlagGone) { throw "CYCLE_STALE_FLAGS tag=$tag pid_gone=$($stop.PidGone) stop_flag_gone=$($stop.StopFlagGone)" }
  return $dumpsAfter
}

New-Item -ItemType Directory -Path $Ev -Force | Out-Null
if (Test-Path -LiteralPath $Log) { Remove-Item -LiteralPath $Log -Force }
$selfMods = @((Get-Process -Id $PID).Modules | ForEach-Object { $_.ModuleName })
$badSelf = @($selfMods | Where-Object { $_ -match '(?i)tsbx|sandbox|workbuddy|wb-|hook64' })
W ("SELFCHECK {0} driver_modules={1} sandbox_dll={2}" -f $(if ($badSelf.Count -gt 0) { 'DIRTY' } else { 'clean' }), $selfMods.Count, $(if ($badSelf.Count -gt 0) { $badSelf -join ',' } else { 'absent' }))
if ($badSelf.Count -gt 0) { W 'EXIT_DRILL RESULT=INVALID_CONTEXT'; Write-Output 'EXIT_DRILL RESULT=INVALID_CONTEXT'; exit 9 }

$workFull = [IO.Path]::GetFullPath($Work)
$rootFull = [IO.Path]::GetFullPath($Root)
$targetPrefix = [IO.Path]::GetFullPath((Join-Path $Project 'target')).TrimEnd('\') + '\'
if (-not $rootFull.StartsWith($targetPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
  W ("PRECHECK_FAILED temp root is not under project target: " + $rootFull)
  W 'EXIT_DRILL RESULT=FAIL'
  Write-Output 'EXIT_DRILL RESULT=FAIL'
  exit 1
}

$result = 'FAIL'
$cycleOk = 0
$reloadOk = 0
$installBefore = ''
$targetBefore = ''
$dumpsBeforeAll = @()
$regBefore = $false

try {
  W ("EXIT_DRILL start={0} version={1} bundle={2} temp_root={3} pipe={4} cycles={5} reloads={6} stable_sec={7}" -f (Get-Date).ToString('o'), $Version, $Bundle, $Root, $PipeName, $Cycles, $Reloads, $StableSec)
  foreach ($tn in @('WBOX-RS-G3', 'WBOX-RS-G3OBS')) {
    $t = Get-ScheduledTask -TaskName $tn -TaskPath '\' -ErrorAction SilentlyContinue
    if ($t -and $t.State.ToString() -eq 'Running') { throw "PRECHECK_FAILED observation task is Running: $tn (do not run in the window)" }
  }
  $wprocs = @(Get-Process -Name 'wbox-rs' -ErrorAction SilentlyContinue)
  if ($wprocs.Count -gt 0) { throw "PRECHECK_FAILED wbox-rs process already running: $((@($wprocs | ForEach-Object { $_.Id }) -join ','))" }
  $prod = @(Get-Process -Name 'WBOX' -ErrorAction SilentlyContinue)
  if ($prod.Count -gt 0) { throw 'PRECHECK_FAILED production WBOX process is running' }
  foreach ($f in @('wbox-rs.exe', 'wbox_installer.exe', 'release.json', 'config.json')) {
    if (-not (Test-Path -LiteralPath (Join-Path $Bundle $f) -PathType Leaf)) { throw "PRECHECK_FAILED bundle missing $f : $Bundle" }
  }
  $zips = @(Get-ChildItem -LiteralPath (Join-Path $Bundle 'plugins') -Filter '*.zip' -ErrorAction SilentlyContinue).Count
  if ($zips -ne 8) { throw "PRECHECK_FAILED bundle plugin zips=$zips expected=8" }
  if (-not (Test-Path -LiteralPath $InstallRoot -PathType Container)) { throw "PRECHECK_FAILED real install root missing: $InstallRoot" }
  if (Test-Path -LiteralPath $RegKey) {
    $preLoc = ''
    try { $preLoc = [string](Get-ItemProperty -LiteralPath $RegKey -ErrorAction Stop).InstallLocation } catch { $preLoc = '' }
    throw "PRECHECK_FAILED Uninstall\WBOX-RS already exists (InstallLocation=$preLoc); refusing to let the temp installer overwrite it"
  }

  $installBefore = SnapshotPath $InstallRoot
  $targetBefore = TargetSnapshot
  $dumpsBeforeAll = @(Get-DumpNames)
  $regBefore = Test-Path -LiteralPath $RegKey
  W ("INSTALLROOT before: " + $installBefore)
  W ("TARGET_RELEASE before: " + $targetBefore)
  W ("REG before: Uninstall\WBOX-RS exists={0}" -f $regBefore)
  W ("DUMP count_before_all={0}" -f $dumpsBeforeAll.Count)

  if (Test-Path -LiteralPath $Work) { Remove-Item -LiteralPath $Work -Recurse -Force }
  New-Item -ItemType Directory -Path $Work -Force | Out-Null
  Copy-Item -LiteralPath $Bundle -Destination $BundleCopy -Recurse
  New-Item -ItemType Directory -Path $Root -Force | Out-Null
  $bundleExe = Join-Path $BundleCopy 'wbox-rs.exe'
  $bundleExeSha = Sha256 $bundleExe
  $inst = Join-Path $BundleCopy 'wbox_installer.exe'
  $cfg = [IO.File]::ReadAllText((Join-Path $BundleCopy 'config.json'), [Text.Encoding]::UTF8)
  $cfg2 = [regex]::Replace($cfg, '"pipe_name"\s*:\s*"[^"]*"', '"pipe_name": "\\\\.\\pipe\\' + $PipeName + '"')
  $cfg2 = [regex]::Replace($cfg2, '"idle_shutdown_enabled"\s*:\s*true', '"idle_shutdown_enabled": false')
  [IO.File]::WriteAllText((Join-Path $Root 'config.json'), $cfg2, $utf8)
  W ("SEED config.json pipe_name={0} idle_shutdown_false={1}" -f (([regex]::Match($cfg2, '"pipe_name"\s*:\s*"[^"]*"')).Value), ($cfg2 -match '"idle_shutdown_enabled"\s*:\s*false'))
  W ("BUNDLE exe_sha256={0} installer_sha256={1} plugins_zip={2}" -f $bundleExeSha, (Sha256 $inst), $zips)

  $ri = Run-Installer $inst @('/S', '/NOTASK', "/DIR=$Root")
  if ($ri.Code -ne 0) { throw "TEMP_ROOT_INSTALL_FAILED exit=$($ri.Code)" }
  $rootExe = Join-Path $Root 'bin\current\wbox-rs.exe'
  if (-not (Test-Path -LiteralPath $rootExe -PathType Leaf)) { throw 'TEMP_ROOT_INSTALLED_EXE_MISSING' }
  $installedExeSha = Sha256 $rootExe
  if ($installedExeSha -ne $bundleExeSha) { throw "TEMP_ROOT_EXE_MISMATCH root=$installedExeSha bundle=$bundleExeSha" }
  $statePath = Join-Path $Root 'state.json'
  $stateTxt = if (Test-Path -LiteralPath $statePath) { (Get-Content -LiteralPath $statePath -Raw -Encoding UTF8) } else { '' }
  if ($stateTxt -notmatch ('"version"\s*:\s*"' + [regex]::Escape($Version) + '"')) { throw "TEMP_ROOT_VERSION_MISMATCH expected=$Version state=$stateTxt" }
  [IO.File]::WriteAllText((Join-Path $Root 'config.json'), $cfg2, $utf8)
  W ("TEMP_ROOT installed state_version={0} exe_sha256={1}" -f $Version, $installedExeSha)

  for ($i = 1; $i -le $Cycles; $i++) {
    $tag = 'C{0:D2}' -f $i
    $before = @(Get-DumpNames)
    W ("CYCLE {0} begin dumps_before={1}" -f $tag, $before.Count)
    $h = Start-TempGuard $tag
    $stop = Stop-TempGuard $tag $h.Proc $h.StartTime
    [void](Record-CycleEnd $tag $stop $before)
    $glogC = Join-Path $Root 'guard_rs.log'
    if (Test-Path -LiteralPath $glogC) { Move-Item -LiteralPath $glogC -Destination (Join-Path $Ev ("cycle-" + $tag + "-guard.log")) -Force }
    $cycleOk++
  }
  W ("CYCLES_DONE count={0}/{1}" -f $cycleOk, $Cycles)

  # One extra run with 10 hot reloads; the first C2 line is loads=1.
  $before = @(Get-DumpNames)
  W 'RELOAD_RUN begin'
  $h = Start-TempGuard 'R'
  $glog = Join-Path $Root 'guard_rs.log'
  $initTxt = Read-LogSince $glog $h.LogOffset
  $initM = [regex]::Matches($initTxt, '\u63D2\u4EF6\u6A21\u5757\u4FDD\u6D3B loads=1 lib_handles=(\d+) process_modules=(\d+) plugin_modules=(\d+)')
  if ($initM.Count -eq 0) { throw 'RELOAD_INITIAL_LOG_MISSING' }
  W ("RELOAD initial=[" + $initM[$initM.Count - 1].Value + "]")
  for ($i = 1; $i -le $Reloads; $i++) {
    [IO.File]::WriteAllText((Join-Path $Root 'plugins_reload.flag'), 'reload', $utf8)
    $want = $i + 1
    $deadline = (Get-Date).AddSeconds(30)
    $line = ''
    while ((Get-Date) -lt $deadline) {
      $txt = Read-LogSince $glog $h.LogOffset
      $ms = [regex]::Matches($txt, ('\u63D2\u4EF6\u6A21\u5757\u4FDD\u6D3B loads=' + $want + ' lib_handles=(\d+) process_modules=(\d+) plugin_modules=(\d+)'))
      if ($ms.Count -gt 0) { $line = $ms[$ms.Count - 1].Value; break }
      if ($h.Proc.HasExited) { break }
      Start-Sleep -Milliseconds 200
    }
    if (-not $line) { throw "RELOAD_NOT_OBSERVED i=$i want_loads=$want" }
    $ext = -1
    try { $ext = @((Get-Process -Id $h.Proc.Id -ErrorAction Stop).Modules).Count } catch { $ext = -1 }
    W ("  RELOAD i={0} want_loads={1} line=[{2}] external_modules={3}" -f $i, $want, $line, $ext)
    $reloadOk++
  }
  W ("RELOADS_DONE count={0}/{1}" -f $reloadOk, $Reloads)
  $stop = Stop-TempGuard 'R' $h.Proc $h.StartTime
  [void](Record-CycleEnd 'R' $stop $before)
  $result = 'PASS'
  W ("DRILL_BODY result=PASS cycles={0} reloads={1}" -f $cycleOk, $reloadOk)
} catch {
  $result = 'FAIL'
  W ("EXCEPTION " + $_.Exception.Message)
} finally {
  $cleanupNotes = @()
  try {
    if ($script:activeProc -ne $null -and -not $script:activeProc.HasExited) {
      $sf = Join-Path $Root 'stop.flag'
      [IO.File]::WriteAllText($sf, 'stop', $utf8)
      [void]$script:activeProc.WaitForExit(15000)
      if (-not $script:activeProc.HasExited) { $cleanupNotes += 'ACTIVE_PROC_STILL_RUNNING_NO_TASKKILL' }
    }
    $left = @(TempProcs)
    if ($left.Count -gt 0) {
      $cleanupNotes += ("TEMP_PROCS_LEFT=" + (@($left | ForEach-Object { $_.ProcessId }) -join ','))
    } else {
      $glog = Join-Path $Root 'guard_rs.log'
      if (Test-Path -LiteralPath $glog) { Copy-Item -LiteralPath $glog -Destination (Join-Path $Ev 'exit-drill-guard.log') -Force }
      if (Test-Path -LiteralPath (Join-Path $Root 'state.json')) {
        $inst2 = Join-Path $BundleCopy 'wbox_installer.exe'
        if (Test-Path -LiteralPath $inst2) {
          $ui = Run-Installer $inst2 @('/S', '/uninstall', "/DIR=$Root", '/NOTASK')
          $cleanupNotes += ("UNINSTALL_TEMP exit=" + $ui.Code)
        }
      }
      if (Test-Path -LiteralPath $RegKey) {
        $loc = ''
        try { $loc = [string](Get-ItemProperty -LiteralPath $RegKey -ErrorAction Stop).InstallLocation } catch { $loc = '' }
        if ($loc -and ([IO.Path]::GetFullPath($loc).TrimEnd('\') -eq $Root.TrimEnd('\'))) {
          Remove-Item -LiteralPath $RegKey -Recurse -Force
          $cleanupNotes += 'REMOVED_TEMP_UNINSTALL_KEY'
        } else {
          $cleanupNotes += ("UNINSTALL_KEY_NOT_OURS loc=" + $loc)
        }
      }
      if ((Test-Path -LiteralPath $Work) -and ((@(TempProcs)).Count -eq 0)) {
        Remove-Item -LiteralPath $Work -Recurse -Force
        $cleanupNotes += 'WORK_DIR_REMOVED'
      }
    }
  } catch {
    $cleanupNotes += ("CLEANUP_EXCEPTION=" + $_.Exception.Message)
  }
  $installAfter = SnapshotPath $InstallRoot
  $targetAfter = TargetSnapshot
  $dumpsAfterAll = @(Get-DumpNames)
  $procLeft = @(TempProcs).Count
  $regAfter = Test-Path -LiteralPath $RegKey
  $installSame = ($installAfter -eq $installBefore)
  $targetSame = ($targetAfter -eq $targetBefore)
  $dumpsSame = ($dumpsAfterAll.Count -eq $dumpsBeforeAll.Count)
  $regSame = ($regAfter -eq $regBefore)
  W ("INSTALLROOT after: " + $installAfter)
  W ("TARGET_RELEASE after: " + $targetAfter)
  W ("DUMP count_after_all={0}" -f $dumpsAfterAll.Count)
  W ("REG after: Uninstall\WBOX-RS exists={0}" -f $regAfter)
  W ("CLEANUP notes=" + ($cleanupNotes -join '; '))
  W ("POSTCHECK install_root_same={0} target_release_same={1} dumps_same={2} reg_same={3} temp_procs_left={4}" -f $installSame, $targetSame, $dumpsSame, $regSame, $procLeft)
  $postOk = ($installSame -and $targetSame -and $dumpsSame -and $regSame -and ($procLeft -eq 0))
  if (($result -eq 'PASS') -and (-not $postOk)) { $result = 'FAIL' }
  W ("EXIT_DRILL RESULT={0} cycles={1} reloads={2} new_dumps={3}" -f $result, $cycleOk, $reloadOk, ($dumpsAfterAll.Count - $dumpsBeforeAll.Count))
}
Write-Output ("EXIT_DRILL RESULT=" + $result)
if ($result -eq 'PASS') { exit 0 } else { exit 1 }
