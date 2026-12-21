# WBOX-RS installer drill harness (P8, extended for P9 G3, P10 decoupling). PS 5.1, ASCII-only.
# Seven actions: backup | verify-backup | layout-up | switch-real | observe | rollback | restore-task-only
# Modes: sandbox (no scheduled task is touched) | real (one-shot task only).
# Every action prints PRECHECK[...] at start and CRITERIA[...] at end.
# No timestamp literal is hardcoded; all times come from Get-Date or parameters.
# P9 additions: -DurationHours/-Resume/-StopRoot, GAP records, install-root drift,
# pid/state.json checks. GAP is neither GREEN nor RED; it yields INCOMPLETE.
# P10 additions: restore-task-only finalization (keep install root, restore tasks+guard),
# exec_independent self-check, transcript, reboot self-heal (restart canary + GAP +
# baseline refresh), idempotent completion exit. Real-mode RED/finalize never calls
# installer uninstall; the 'rollback' action is kept for P8/sandbox semantics only.

param(
  [Parameter(Mandatory=$true)]
  [ValidateSet('backup','verify-backup','layout-up','switch-real','observe','rollback','restore-task-only')]
  [string]$Action,
  [ValidateSet('sandbox','real')]
  [string]$Mode = 'sandbox',
  [string]$Root,
  [string]$StopRoot,
  [string]$Task = 'WBOX-RS-CANARY',
  [string]$ObserveTask = 'WBOX-RS-G3OBS',
  [string]$Version = '0.9.13',
  [string]$Work,
  [string]$BackupRoot,
  [string]$Bundle,
  [string]$Installer,
  [string]$SourceExe,
  [string]$SourcePlugins,
  [string]$Log,
  [string]$Pipe,
  [string]$HudExpected = 'auto',
  [int]$ExpectPlugins = 8,
  [int]$IntervalMinutes = 5,
  [int]$Samples = 7,
  [int]$DurationHours = 0,
  [switch]$Resume,
  [string[]]$Exclude = @('target','vendor'),
  [switch]$Force
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))
$Project = 'C:\wbox-rs'
$Stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')

if (-not $Root)      { if ($Mode -eq 'real') { $Root = $Project } else { $Root = Join-Path $Project 'target\p8-sandbox' } }
if (-not $Work)      { if ($Mode -eq 'real') { $Work = Join-Path $Project 'target\p8-work-real' } else { $Work = Join-Path $Project 'target\p8-work' } }
if (-not $BackupRoot){ if ($Mode -eq 'real') { $BackupRoot = Join-Path 'C:\wbox-backup' ("wbox-rs-p8-canary-$Stamp") } else { $BackupRoot = Join-Path $Project 'target\p8-backup' } }
if (-not $Bundle)    { if ($Mode -eq 'real') { $Bundle = Join-Path $Project 'target\p8-bundle-real' } else { $Bundle = Join-Path $Project 'target\p8-bundle' } }
if (-not $Installer) { $Installer = Join-Path $Project 'target\release\wbox_installer.exe' }
if (-not $SourceExe) { $SourceExe = Join-Path $Project 'target\release\wbox-rs.exe' }
if (-not $SourcePlugins) { $SourcePlugins = Join-Path $Project 'plugins' }
if (-not $Log)       { $Log = Join-Path $Root 'guard_rs.log' }
if (-not $Pipe)      { if ($Mode -eq 'real') { $Pipe = '\\.\pipe\wbox-rs-beat' } else { $Pipe = '\\.\pipe\wbox-rs-p8-sandbox' } }

$Root = [System.IO.Path]::GetFullPath($Root).TrimEnd('\')
if (-not $StopRoot) { $StopRoot = $Root }
$StopRoot = [System.IO.Path]::GetFullPath($StopRoot).TrimEnd('\')
$Work = [System.IO.Path]::GetFullPath($Work).TrimEnd('\')
$BackupRoot = [System.IO.Path]::GetFullPath($BackupRoot).TrimEnd('\')
$Bundle = [System.IO.Path]::GetFullPath($Bundle).TrimEnd('\')
if ($DurationHours -gt 0) {
  if ($IntervalMinutes -le 0) { throw 'PRECHECK_FAILED: DurationHours requires IntervalMinutes > 0' }
  $Samples = [int](($DurationHours * 60 / $IntervalMinutes) + 1)
}

$BaselineTask = 'WBOX-RS-TEST'
$GuardTasks = @('WBOX','WBOX-RS-TEST','WBOX-RS-GUI')
$Manifest = Join-Path $BackupRoot 'manifest.tsv'
$JuncFile = Join-Path $BackupRoot 'junction-targets.txt'
$MetaFile = Join-Path $BackupRoot 'backup-meta.json'
$ContextFile = Join-Path $Work 'p8-context.json'
$SampleFile = Join-Path $Work 'samples.jsonl'
$EvidenceFile = Join-Path $Work 'rollback-evidence.txt'

function Write-Utf8NoBom([string]$p, [string[]]$lines) {
  [System.IO.File]::WriteAllLines($p, $lines, (New-Object System.Text.UTF8Encoding($false)))
}
function Sha([string]$p) { (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant() }
function Get-AppliedDpi {
  # P17: HUD geometry must follow the live display DPI, never a hardcoded literal.
  # P21: legacy HKCU AppliedDPI is stale under "recommended" scaling (reads 96
  # while GetDpiForWindow on the HUD thread returns 144). Ask Win32 with a
  # per-monitor-aware V2 thread context first; registry is fallback only.
  try {
    if (-not ('WboxDpiProbe' -as [type])) {
      Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class WboxDpiProbe {
  [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr dpiContext);
  [DllImport("user32.dll")] static extern uint GetDpiForSystem();
  public static uint LiveDpi() {
    IntPtr prev = SetThreadDpiAwarenessContext(new IntPtr(-4));
    try { return GetDpiForSystem(); } finally { if (prev != IntPtr.Zero) { SetThreadDpiAwarenessContext(prev); } }
  }
}
'@ -Language CSharp | Out-Null
    }
    $d = [int][WboxDpiProbe]::LiveDpi()
    if ($d -ge 96) { return $d }
  } catch { }
  try {
    $v = (Get-ItemProperty -LiteralPath 'HKCU:\Control Panel\Desktop\WindowMetrics' -ErrorAction Stop).AppliedDPI
    if ($null -ne $v -and [int]$v -ge 96) { return [int]$v }
  } catch { }
  return 96
}
function Get-HudExpectation {
  # Optional DpiOverride (>= 96) lets static guards test both 96 and 144 DPI
  # without depending on the live desktop state. 0 = derive from the live DPI.
  param([int]$DpiOverride = 0)
  # Mirrors crates/plugin-desktop-hud/src/desktop_hud.rs hud_metrics():
  #   scale = max(dpi/96, 1.0); font_px = round(font_size*scale);
  #   pad = max(round(8*scale), 6); line_h = round(font_px*1.45);
  #   height = line_h*rows + pad*2 (rows = enabled HUD sections, min 1).
  # Width is content-dependent (measured glyph widths, e.g. 100% vs "  -"),
  # so only height/DPI/font are deterministic; width is checked for req==got
  # and a sane range instead of a fixed literal.
  $dpi = if ($DpiOverride -ge 96) { $DpiOverride } else { Get-AppliedDpi }
  $scale = [Math]::Max($dpi / 96.0, 1.0)
  $fontSize = 14
  $rows = 4
  try {
    $cfgPath = Join-Path $Root 'config.json'
    $cfg = [System.IO.File]::ReadAllText($cfgPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
    $hud = $null
    if ($null -ne $cfg.PSObject.Properties['desktop_hud']) { $hud = $cfg.desktop_hud }
    if ($hud -and $null -ne $hud.PSObject.Properties['font_size'] -and [int]$hud.font_size -gt 0) { $fontSize = [int]$hud.font_size }
    $rows = 0
    foreach ($k in @('show_cpu','show_gpu','show_vram','show_ram')) {
      $on = $true
      if ($hud -and $null -ne $hud.PSObject.Properties[$k]) { $on = [bool]$hud.$k }
      if ($on) { $rows++ }
    }
    if ($rows -le 0) { $rows = 1 }
  } catch { $rows = 4 }
  if ($fontSize -lt 9) { $fontSize = 9 }
  $fontPx = [int][Math]::Floor(($fontSize * $scale) + 0.5)
  $pad = [int][Math]::Max([Math]::Floor((8.0 * $scale) + 0.5), 6)
  $lineH = [int][Math]::Floor(($fontPx * 1.45) + 0.5)
  $height = $lineH * $rows + $pad * 2
  return [pscustomobject]@{
    dpi=$dpi; scale=[Math]::Round($scale, 2); font_size=$fontSize; font_px=$fontPx;
    rows=$rows; pad=$pad; line_h=$lineH; height=$height
  }
}
function Assert([bool]$ok, [string]$msg) { if (-not $ok) { throw "PRECHECK_FAILED: $msg" } }
function Test-HudGeometry {
  # P17 shared HUD verdict logic (also exercised by tools\check-hud-expectation.ps1).
  # 'auto' mode: the product computes req from DPI/font; the test proves no DWM
  # bitmap scaling (got==req), the deterministic height matches the live DPI and
  # config, and the logged DPI/scale/font match. Width is content-dependent, so
  # only a sane range is enforced.
  param([string]$Mode, [string]$HudExpected, [string]$Got, [string]$Req, [string]$LocSize, [string]$LogDpi, [string]$LogScale, [string]$LogFont, [int]$DpiOverride = 0)
  $auto = ($HudExpected -eq 'auto') -or [string]::IsNullOrWhiteSpace($HudExpected)
  if (-not $auto) {
    $okFixed = ($Got -eq $HudExpected)
    return [pscustomobject]@{ ok=$okFixed; exp=$null; expected_out=$HudExpected; reason=$(if ($okFixed) { '' } else { 'fixed_expected_mismatch' }) }
  }
  $exp = Get-HudExpectation -DpiOverride $DpiOverride
  $reasons = @()
  if (-not $Got) {
    $reasons += 'hud_line_missing'
  } else {
    if ($Got -ne $Req) { $reasons += 'req_got_mismatch' }
    if ($Mode -eq 'real' -and $LocSize -ne $Req) { $reasons += 'locate_size_mismatch' }
    $gw = 0; $gh = 0
    if ($Got -match '^(\d+)x(\d+)$') { $gw = [int]$Matches[1]; $gh = [int]$Matches[2] }
    else { $reasons += 'rect_unparseable' }
    if ($gh -ne [int]$exp.height) { $reasons += 'height_mismatch' }
    if ($gw -lt 80 -or $gw -gt 1200) { $reasons += 'width_out_of_range' }
  }
  if ($Mode -eq 'real') {
    $logScaleOk = $false
    if ($LogScale -ne '') { try { $logScaleOk = ([Math]::Abs([double]$LogScale - [double]$exp.scale) -lt 0.011) } catch { } }
    if ($LogDpi -eq '' -or [int]$LogDpi -ne [int]$exp.dpi) { $reasons += 'dpi_mismatch' }
    if (-not $logScaleOk) { $reasons += 'scale_mismatch' }
    if ($LogFont -eq '' -or [int]$LogFont -ne [int]$exp.font_px) { $reasons += 'font_px_mismatch' }
  }
  return [pscustomobject]@{
    ok=($reasons.Count -eq 0); exp=$exp; expected_out=$Req; reason=($reasons -join ',')
  }
}
function Pre([string]$action) { "PRECHECK[$action] time=$((Get-Date).ToString('o')) mode=$Mode root=$Root task=$Task" }
function Result([string]$action, [bool]$ok, [string]$detail) {
  $v = if ($ok) { 'PASS' } else { 'FAIL' }
  "CRITERIA[$action] result=$v $detail"
  if (-not $ok) { throw "CRITERIA_FAILED: $action" }
}
function RelPath([string]$base, [string]$full) {
  if ($full.StartsWith($base + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    return $full.Substring($base.Length + 1)
  }
  return $full
}
function IsUnder([string]$base, [string]$candidate) {
  return $candidate.StartsWith($base + '\', [System.StringComparison]::OrdinalIgnoreCase)
}
function New-Dir([string]$p) { if (-not (Test-Path -LiteralPath $p)) { New-Item -ItemType Directory -Path $p -Force | Out-Null } }
function Save-Json([string]$p, $obj) {
  New-Dir (Split-Path -Parent $p)
  [System.IO.File]::WriteAllText($p, ($obj | ConvertTo-Json -Depth 12), (New-Object System.Text.UTF8Encoding($false)))
}
function Load-Json([string]$p) { return [System.IO.File]::ReadAllText($p, [System.Text.Encoding]::UTF8) | ConvertFrom-Json }
function Run-Installer([string[]]$argv) {
  $out = @(& $Installer @argv 2>&1 | ForEach-Object { $_.ToString() })
  $code = $LASTEXITCODE
  foreach ($l in $out) { "INSTALLER $l" }
  if ($code -ne 0) { throw "INSTALLER_FAILED exit=$code argv=$($argv -join ' ')" }
  return ($out -join "`n")
}
function Protected-Snapshot([string]$outFile) {
  # C27/F15: layout-up only. config.json and data/ are user/runtime state and
  # must not be hard-protected here (the guard legitimately rewrites data/).
  # Observation hard-protects dist, plugins, state.json and the junction in
  # Root-Snapshot; config.json and data/ are recorded as benign changes there.
  $lines = @()
  foreach ($d in @('dist','plugins')) {
    $p = Join-Path $Root $d
    if (Test-Path -LiteralPath $p -PathType Leaf) { $lines += "$(Sha $p)`t$d" }
    elseif (Test-Path -LiteralPath $p -PathType Container) {
      foreach ($f in @(Get-ChildItem -LiteralPath $p -Recurse -File -Force)) {
        $lines += "$(Sha $f.FullName)`t$(RelPath $Root $f.FullName)"
      }
    }
  }
  [Array]::Sort($lines)
  Write-Utf8NoBom $outFile $lines
  return $lines.Count
}
function TriggerCount($taskObj) {
  if ($null -eq $taskObj.Triggers) { return 0 }
  return @($taskObj.Triggers).Count
}
function Get-TaskSnap([string]$name, [string]$xmlDir) {
  $t = Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction Stop
  $xml = Export-ScheduledTask -TaskName $name -TaskPath '\'
  New-Dir $xmlDir
  $xp = Join-Path $xmlDir "$name.xml"
  [System.IO.File]::WriteAllText($xp, $xml, (New-Object System.Text.UTF8Encoding($false)))
  $a = $t.Actions[0]
  return [pscustomobject]@{
    name=$name
    state=$t.State.ToString()
    execute=$a.Execute
    arguments=$a.Arguments
    working_directory=$a.WorkingDirectory
    logon_type=$t.Principal.LogonType.ToString()
    run_level=$t.Principal.RunLevel.ToString()
    user_id=$t.Principal.UserId
    trigger_count=(TriggerCount $t)
    xml_path=$xp
    xml_hash=(Sha $xp)
  }
}
function Assert-TaskDefsMatchBackup() {
  $bad = @()
  foreach ($n in $GuardTasks) {
    $src = Join-Path $BackupRoot "tasks\$n.xml"
    if (-not (Test-Path -LiteralPath $src)) { $bad += "NO_BACKUP_XML $n"; continue }
    $cur = Get-TaskSnap $n (Join-Path $Work 'task-xml-current')
    if ($cur.xml_hash -ne (Sha $src)) { $bad += "XML_DIFF $n" }
  }
  return $bad
}
function Stop-Guardian([string]$taskName) {
  $pidFile = Join-Path $StopRoot 'guard.pid'
  $flag = Join-Path $StopRoot 'stop.flag'
  $oldPid = 0
  if (Test-Path -LiteralPath $pidFile) { [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$oldPid) | Out-Null }
  $proc = if ($oldPid -gt 0) { Get-Process -Id $oldPid -ErrorAction SilentlyContinue } else { $null }
  if ($proc) {
    Write-Host "STOP graceful stop.flag pid=$oldPid task=$taskName"
    [System.IO.File]::WriteAllText($flag, 'stop', (New-Object System.Text.UTF8Encoding($false)))
    $deadline = (Get-Date).AddSeconds(90)
    while ((Get-Date) -lt $deadline) {
      if (-not (Test-Path -LiteralPath $pidFile)) { break }
      Start-Sleep -Milliseconds 500
    }
    if (Test-Path -LiteralPath $pidFile) { throw "STOP_TIMEOUT pid=$oldPid (no taskkill used)" }
  } else {
    Write-Host "STOP no live guardian pid (pidfile pid=$oldPid)"
  }
  $deadline2 = (Get-Date).AddSeconds(15)
  while ((Get-Date) -lt $deadline2) {
    $st = (Get-ScheduledTask -TaskName $taskName -TaskPath '\').State.ToString()
    if ($st -eq 'Ready') { break }
    Start-Sleep -Milliseconds 500
  }
  $st = (Get-ScheduledTask -TaskName $taskName -TaskPath '\').State.ToString()
  if ($st -ne 'Ready') { throw "BASELINE_TASK_NOT_READY state=$st" }
  return $oldPid
}
function Create-Canary() {
  if (Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue) { throw "TASK_ALREADY_EXISTS $Task" }
  $exe = Join-Path $Root 'bin\current\wbox-rs.exe'
  $action = New-ScheduledTaskAction -Execute $exe -Argument 'run' -WorkingDirectory $Root
  $principal = New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\$env:USERNAME" -LogonType Interactive -RunLevel Highest
  # P10: 0xC0000374 first-start crash pattern (exe file-version first run crashes,
  # second start healthy, n=4/4 vs 6/6) -> task-level auto-restart + observer-side
  # Start-CanaryGuard retry as double self-heal.
  $settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable -AllowStartIfOnBatteries -ExecutionTimeLimit (New-TimeSpan -Hours 26)
  Register-ScheduledTask -TaskName $Task -TaskPath '\' -Action $action -Principal $principal -Settings $settings -Description 'WBOX-RS timeboxed observation; no trigger' | Out-Null
  $t = Get-ScheduledTask -TaskName $Task -TaskPath '\'
  $a = $t.Actions[0]
  $tc = TriggerCount $t
  $ok = ($a.Execute -eq $exe) -and ($a.Arguments -eq 'run') -and ($a.WorkingDirectory -eq $Root) -and
        ($tc -eq 0) -and ($t.Principal.RunLevel.ToString() -eq 'Highest') -and
        ($t.Principal.LogonType.ToString() -eq 'Interactive')
  if (-not $ok) { throw "CANARY_TASK_DEF_MISMATCH exec=$($a.Execute) args=$($a.Arguments) cwd=$($a.WorkingDirectory) triggers=$tc runlevel=$($t.Principal.RunLevel)" }
  return (Get-TaskSnap $Task (Join-Path $Work 'task-xml-current'))
}
function Read-LogSegment([long]$offset) {
  if (-not (Test-Path -LiteralPath $Log)) { return '' }
  $fs = $null; $sr = $null
  try {
    $fs = [System.IO.File]::Open($Log, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    if ($offset -gt $fs.Length) { $offset = $fs.Length }
    $fs.Seek($offset, [System.IO.SeekOrigin]::Begin) | Out-Null
    $sr = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8, $true)
    return $sr.ReadToEnd()
  } finally {
    if ($sr) { $sr.Dispose() }
    if ($fs) { $fs.Dispose() }
  }
}
function Ensure-PingHelper() {
  $helper = Join-Path $Work 'pipe_ping.py'
  $py = @'
import ctypes, time, sys
k = ctypes.WinDLL('kernel32', use_last_error=True)
k.CreateFileW.restype = ctypes.c_void_p
k.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p]
k.WriteFile.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p]
k.ReadFile.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p]
k.CloseHandle.argtypes = [ctypes.c_void_p]
INVALID = ctypes.c_void_p(-1).value
h = INVALID
for _ in range(10):
    h = k.CreateFileW(sys.argv[1], 0xC0000000, 0, None, 3, 0, None)
    if h != INVALID:
        break
    time.sleep(0.05)
if h == INVALID:
    print('ERR:CreateFile ' + str(ctypes.get_last_error()))
    raise SystemExit(0)
try:
    n = ctypes.c_uint32(0)
    if not k.WriteFile(h, b'ping', 4, ctypes.byref(n), None):
        print('ERR:WriteFile ' + str(ctypes.get_last_error()))
        raise SystemExit(0)
    buf = ctypes.create_string_buffer(4096)
    r = ctypes.c_uint32(0)
    if not k.ReadFile(h, buf, 4096, ctypes.byref(r), None):
        print('ERR:ReadFile ' + str(ctypes.get_last_error()))
        raise SystemExit(0)
    print(buf.raw[:r.value].decode('utf-8', 'replace').strip('\x00\r\n'))
finally:
    k.CloseHandle(h)
'@
  [System.IO.File]::WriteAllText($helper, $py, (New-Object System.Text.UTF8Encoding($false)))
  return $helper
}
function Ping-Beat([string]$name) {
  # Server creates one pipe instance per round. .NET Connect(timeout) races with
  # that handshake on this host; use the same CreateFile/WriteFile/ReadFile model
  # as the Rust client (stdlib ctypes only, no new dependency).
  if (-not (Get-Command python -ErrorAction SilentlyContinue)) { return 'ERR: python ping client unavailable' }
  $helper = Ensure-PingHelper
  $reply = @(& python $helper $name 2>&1 | ForEach-Object { $_.ToString() })
  if ($LASTEXITCODE -ne 0) { return "ERR: python exit=$LASTEXITCODE" }
  return ($reply -join '').Trim()
}
function Get-PidExe([int]$pidValue) {
  $p = Get-Process -Id $pidValue -ErrorAction SilentlyContinue
  if (-not $p) { return 'ABSENT' }
  try { return $p.Path } catch { return 'UNKNOWN' }
}
function Boot-Time() {
  try { return (Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToString('o') }
  catch { return 'UNKNOWN' }
}
function Text-Sha([string]$text) {
  $bytes = [System.Text.Encoding]::UTF8.GetBytes($text)
  $alg = [System.Security.Cryptography.SHA256]::Create()
  try { return ([System.BitConverter]::ToString($alg.ComputeHash($bytes)).Replace('-','').ToLowerInvariant()) }
  finally { $alg.Dispose() }
}
function Root-Snapshot() {
  $count = 0
  foreach ($f in @(Get-ChildItem -LiteralPath $Root -Recurse -File -Force -ErrorAction SilentlyContinue)) {
    $rel = RelPath $Root $f.FullName
    if ($rel -like 'guard_rs.log*' -or $rel -eq 'guard.pid' -or $rel -eq 'stop.flag' -or $rel -like '*.tmp') { continue }
    # C27/F15: config.json and data/ are benign user/runtime state. The guard
    # rewrites data\plugins_state.json while observing; keeping them in the
    # hard bucket made every real window red. They are hashed into benign_files
    # below and reported in each sample's benign_change field instead.
    if ($rel -eq 'config.json' -or $rel -like 'data\*') { continue }
    $count++
  }
  $lines = @()
  foreach ($d in @('assets','skins','dist','plugins')) {
    $p = Join-Path $Root $d
    if (Test-Path -LiteralPath $p -PathType Leaf) { $lines += "$(Sha $p)`t$d" }
    elseif (Test-Path -LiteralPath $p -PathType Container) {
      foreach ($f in @(Get-ChildItem -LiteralPath $p -Recurse -File -Force)) {
        $lines += "$(Sha $f.FullName)`t$(RelPath $Root $f.FullName)"
      }
    }
  }
  $sp = Join-Path $Root 'state.json'
  if (Test-Path -LiteralPath $sp -PathType Leaf) {
    $lines += "$(Sha $sp)`tstate.json"
  }
  $junction = ''
  $cur = Join-Path $Root 'bin\current'
  $li = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
  if ($li) {
    $junction = (@($li.Target) -join ';')
    if ($junction) { $lines += "junction`t$junction" }
  }
  $vdir = Join-Path $Root "bin\v$Version"
  if (Test-Path -LiteralPath $vdir -PathType Container) {
    foreach ($f in @(Get-ChildItem -LiteralPath $vdir -Recurse -File -Force)) {
      $rel = RelPath $Root $f.FullName
      if ($rel -like '*\plugins\cache\*') { continue }
      $lines += "$(Sha $f.FullName)`t$rel"
    }
  }
  [Array]::Sort($lines)
  $benign = @()
  $cfg = Join-Path $Root 'config.json'
  if (Test-Path -LiteralPath $cfg -PathType Leaf) { $benign += "$(Sha $cfg)`tconfig.json" }
  $data = Join-Path $Root 'data'
  if (Test-Path -LiteralPath $data -PathType Container) {
    foreach ($f in @(Get-ChildItem -LiteralPath $data -Recurse -File -Force)) {
      $benign += "$(Sha $f.FullName)`t$(RelPath $Root $f.FullName)"
    }
  }
  [Array]::Sort($benign)
  return [pscustomobject]@{
    file_count=$count
    protected_hash=(Text-Sha ($lines -join "`n"))
    protected_files=$lines.Count
    benign_hash=(Text-Sha ($benign -join "`n"))
    benign_files=$benign
    state_hash=$(if (Test-Path -LiteralPath $sp) { (Sha $sp) } else { 'ABSENT' })
    junction_target=$junction
    boot=(Boot-Time)
    taken=(Get-Date).ToString('o')
  }
}
function Get-BenignChanges($base, $current) {
  $b = @{}; $c = @{}
  if ($base -and $base.PSObject.Properties.Name -contains 'benign_files') {
    foreach ($l in @($base.benign_files)) {
      $p = ($l -split "`t"); if ($p.Count -ge 2) { $b[$p[1]] = $p[0] }
    }
  }
  if ($current -and $current.PSObject.Properties.Name -contains 'benign_files') {
    foreach ($l in @($current.benign_files)) {
      $p = ($l -split "`t"); if ($p.Count -ge 2) { $c[$p[1]] = $p[0] }
    }
  }
  $keys = @(@($b.Keys) + @($c.Keys)) | Sort-Object -Unique
  foreach ($k in $keys) {
    $bh = if ($b.ContainsKey($k)) { $b[$k] } else { 'ABSENT' }
    $ch = if ($c.ContainsKey($k)) { $c[$k] } else { 'ABSENT' }
    if ($bh -ne $ch) {
      [pscustomobject]@{ path=$k; baseline_hash=$bh; current_hash=$ch }
    }
  }
}
function Append-Record([string]$path, $obj) {
  [System.IO.File]::AppendAllText($path, (($obj | ConvertTo-Json -Depth 10 -Compress) + "`r`n"), (New-Object System.Text.UTF8Encoding($false)))
}
function Invoke-Finalize() {
  # P10: real-mode finalize keeps the install root (restore-task-only); the
  # uninstalling 'rollback' action is reserved for explicit P8/sandbox use.
  $finalAction = if ($Mode -eq 'real') { 'restore-task-only' } else { 'rollback' }
  $params = @{
    Action=$finalAction; Mode=$Mode; Root=$Root; StopRoot=$StopRoot; Work=$Work; BackupRoot=$BackupRoot;
    Bundle=$Bundle; Installer=$Installer; SourceExe=$SourceExe; SourcePlugins=$SourcePlugins;
    Log=$Log; Pipe=$Pipe; Task=$Task; ObserveTask=$ObserveTask; Version=$Version; HudExpected=$HudExpected;
    ExpectPlugins=$ExpectPlugins; IntervalMinutes=$IntervalMinutes; Samples=$Samples;
    DurationHours=$DurationHours; Resume=$Resume
  }
  try { & $PSCommandPath @params }
  catch { throw "AUTO_FINALIZE_FAILED: $($_.Exception.Message)" }
}
function Get-ParentInfo() {
  $me = Get-CimInstance Win32_Process -Filter "ProcessId=$PID" -ErrorAction SilentlyContinue
  if (-not $me) { return [pscustomobject]@{ parent_pid=0; parent_name='UNKNOWN' } }
  $pp = [int]$me.ParentProcessId
  $pproc = Get-CimInstance Win32_Process -Filter "ProcessId=$pp" -ErrorAction SilentlyContinue
  $pname = if ($pproc) { $pproc.Name } else { 'EXITED_OR_UNKNOWN' }
  return [pscustomobject]@{ parent_pid=$pp; parent_name=$pname }
}
function Test-ExecIndependent() {
  # P10 criterion: the sampling process must not be a child of the AI workbench.
  $pi = Get-ParentInfo
  $name = ('' + $pi.parent_name).ToLowerInvariant()
  $forbidden = @('workbuddy.exe','workbuddy-app.exe','qoder.exe','doubaowork.exe','doubao-work.exe','python.exe','pythonw.exe')
  $bad = $false
  foreach ($f in $forbidden) { if ($name -eq $f) { $bad = $true } }
  # Write-Host: survives transcript capture even when the return value is consumed
  Write-Host "EXEC_INDEPENDENT exec_independent=$(-not $bad) parent_pid=$($pi.parent_pid) parent=$($pi.parent_name)"
  return (-not $bad)
}
function Start-CanaryGuard() {
  # P10 self-heal: restart the canary guard task after reboot/crash (no taskkill).
  # First start of an exe file-version after boot/rebuild crashes 0xC0000374
  # (pattern n=4/4, second start healthy) -> retry up to 3 starts.
  # Returns the new guard pid, or 0 if it did not come up.
  $canaryExe = Join-Path $Root 'bin\current\wbox-rs.exe'
  $deadline = (Get-Date).AddSeconds(180)
  for ($attempt = 1; $attempt -le 3; $attempt++) {
    if ((Get-Date) -gt $deadline) { break }
    try { Start-ScheduledTask -TaskName $Task -TaskPath '\' } catch { "HEAL start failed: $($_.Exception.Message)" }
    $inner = (Get-Date).AddSeconds(40)
    while ((Get-Date) -lt $inner) {
      $st = (Get-ScheduledTask -TaskName $Task -TaskPath '\').State.ToString()
      if ($st -eq 'Running') {
        $pidFile = Join-Path $Root 'guard.pid'
        if (Test-Path -LiteralPath $pidFile) {
          $p = 0
          if ([int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$p) -and $p -gt 0) {
            $exe = Get-PidExe $p
            if ([bool](Get-Process -Id $p -ErrorAction SilentlyContinue) -and ($exe -ieq $canaryExe)) { return $p }
          }
        }
      }
      Start-Sleep -Seconds 2
    }
    "HEAL attempt $attempt failed (crash expected on first start per 0xC0000374 pattern); retrying"
    $deadPid = 0
    $pidFile = Join-Path $Root 'guard.pid'
    if (Test-Path -LiteralPath $pidFile) {
      [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$deadPid) | Out-Null
      if ($deadPid -gt 0 -and -not (Get-Process -Id $deadPid -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $pidFile -Force -ErrorAction SilentlyContinue
      }
    }
  }
  return 0
}

# P16 hard prerequisite (INSTALLER-PLAN 28): the very first output line of any
# experiment run is the sandbox-contamination self-check. The WorkBuddy sandbox
# injects tsbx.dll into child processes, which shifts the heap layout and
# invalidated the whole P14 matrix; a missing line or a DIRTY verdict in real
# mode means INVALID_CONTEXT - never a usable sample.
$selfMods = @()
try { $selfMods = @((Get-Process -Id $PID).Modules | ForEach-Object { $_.ModuleName }) } catch { }
$badMods = @($selfMods | Where-Object { $_ -match '(?i)tsbx|sandbox|workbuddy|hook64' })
if ($badMods.Count -gt 0) {
  "SELFCHECK DIRTY driver_modules=$($selfMods.Count) sandbox_dll=$($badMods -join ',')"
  if ($Mode -eq 'real') {
    "CRITERIA[$Action] result=INVALID_CONTEXT driver_has_sandbox_dll=1"
    exit 9
  }
  "SELFCHECK_NOTE sandbox mode: DIRTY tolerated for drills only, never valid evidence"
} else {
  "SELFCHECK clean driver_modules=$($selfMods.Count) sandbox_dll=absent"
}

Pre $Action
New-Dir $Work

switch ($Action) {
  'backup' {
    "PRECHECK[backup] root_exists=$(Test-Path -LiteralPath $Root) backup_outside_root=$(-not (IsUnder $Root $BackupRoot))"
    Assert (Test-Path -LiteralPath $Root -PathType Container) 'root missing'
    Assert (-not (IsUnder $Root $BackupRoot)) 'backup root must be outside install root'
    if ((Test-Path -LiteralPath $BackupRoot) -and -not $Force) {
      Assert (@(Get-ChildItem -LiteralPath $BackupRoot -Force).Count -eq 0) "backup root not empty: $BackupRoot (use -Force)"
    }
    if ($Force -and (Test-Path -LiteralPath $BackupRoot)) { Remove-Item -LiteralPath $BackupRoot -Recurse -Force }
    New-Dir $BackupRoot
    New-Dir (Join-Path $BackupRoot 'tree')
    $skipTop = @($Exclude)
    $lines = @(); $bytes = [int64]0; $count = 0
    foreach ($f in @(Get-ChildItem -LiteralPath $Root -Recurse -File -Force)) {
      $rel = RelPath $Root $f.FullName
      $first = $rel.Split('\')[0]
      if ($skipTop -contains $first) { continue }
      if (IsUnder $BackupRoot $f.FullName) { continue }
      $h = Sha $f.FullName
      $lines += "$rel`t$h`t$($f.Length)"
      $dest = Join-Path (Join-Path $BackupRoot 'tree') $rel
      New-Dir (Split-Path -Parent $dest)
      Copy-Item -LiteralPath $f.FullName -Destination $dest -Force
      $bytes += $f.Length
      $count++
    }
    [Array]::Sort($lines)
    Write-Utf8NoBom $Manifest $lines
    $jlines = @()
    foreach ($j in @(Get-ChildItem -LiteralPath $Root -Recurse -Directory -Force | Where-Object { $_.LinkType -eq 'Junction' })) {
      $jlines += "$(RelPath $Root $j.FullName)`t$(($j.Target) -join ';')"
    }
    Write-Utf8NoBom $JuncFile $jlines
    $taskCount = 0
    $taskStates = @()
    if ($Mode -eq 'real') {
      New-Dir (Join-Path $BackupRoot 'tasks')
      foreach ($n in $GuardTasks) {
        $s = Get-TaskSnap $n (Join-Path $BackupRoot 'tasks')
        $taskStates += "$($s.name)=$($s.state)"
        $taskCount++
      }
      Save-Json (Join-Path $BackupRoot 'tasks\snapshot.json') $taskStates
    }
    $meta = [pscustomobject]@{ mode=$Mode; root=$Root; backup_root=$BackupRoot; created=(Get-Date).ToString('o');
      file_count=$count; total_bytes=$bytes; junction_count=$jlines.Count; task_count=$taskCount;
      manifest=$Manifest; script='installer-drill.ps1'; excludes=($skipTop -join ',') }
    Save-Json $MetaFile $meta
    Result 'backup' ($lines.Count -eq $count) "files=$count bytes=$bytes junctions=$($jlines.Count) tasks=$taskCount manifest_lines=$($lines.Count)"
  }

  'verify-backup' {
    "PRECHECK[verify-backup] manifest=$(Test-Path -LiteralPath $Manifest) tree=$(Test-Path -LiteralPath (Join-Path $BackupRoot 'tree'))"
    Assert (Test-Path -LiteralPath $Manifest) 'manifest missing'
    Assert (Test-Path -LiteralPath (Join-Path $BackupRoot 'tree') -PathType Container) 'backup tree missing'
    $m = @()
    foreach ($l in [System.IO.File]::ReadAllLines($Manifest, [System.Text.Encoding]::UTF8)) {
      if (-not $l) { continue }
      $c = $l -split "`t"
      $m += [pscustomobject]@{ Rel=$c[0]; Hash=$c[1]; Bytes=[int64]$c[2] }
    }
    $bad = @(); $treeFiles = @(Get-ChildItem -LiteralPath (Join-Path $BackupRoot 'tree') -Recurse -File -Force)
    foreach ($e in $m) {
      $p = Join-Path (Join-Path $BackupRoot 'tree') $e.Rel
      if (-not (Test-Path -LiteralPath $p)) { $bad += "MISSING $($e.Rel)"; continue }
      if ((Sha $p) -ne $e.Hash) { $bad += "HASH $($e.Rel)" }
      if ((Get-Item -LiteralPath $p).Length -ne $e.Bytes) { $bad += "SIZE $($e.Rel)" }
    }
    $set = @{}; foreach ($e in $m) { $set[$e.Rel] = $true }
    $extras = @()
    foreach ($f in $treeFiles) {
      $rel = RelPath (Join-Path $BackupRoot 'tree') $f.FullName
      if (-not $set.ContainsKey($rel)) { $extras += $rel }
    }
    $n = $m.Count
    $idx = @(0,1,2,3,4,5,7,11,101,257,509,1024,2048,4096,8192,12288,16384,24576,30000,$($n-1))
    $checked = 0; $spotBad = @()
    foreach ($i in $idx) {
      if ($i -ge $n -or $i -lt 0) { continue }
      $rel = $m[$i].Rel
      $sp = Join-Path $Root $rel
      if (-not (Test-Path -LiteralPath $sp)) { $spotBad += "SRC_MISSING $rel"; continue }
      $checked++
      if ((Sha $sp) -ne $m[$i].Hash) { $spotBad += "SRC_MISMATCH $rel" }
    }
    if ($Mode -eq 'real') {
      foreach ($tn in $GuardTasks) {
        if (-not (Test-Path -LiteralPath (Join-Path $BackupRoot "tasks\$tn.xml"))) { $spotBad += "TASK_XML_MISSING $tn" }
      }
    }
    $ok = ($bad.Count -eq 0) -and ($extras.Count -eq 0) -and ($treeFiles.Count -eq $n) -and ($spotBad.Count -eq 0)
    Result 'verify-backup' $ok "manifest=$n actual=$($treeFiles.Count) hash_mismatch=$($bad.Count) extras=$($extras.Count) spot_checked=$checked spot_mismatch=$($spotBad.Count)"
  }

  'layout-up' {
    "PRECHECK[layout-up] installer=$(Test-Path -LiteralPath $Installer) exe=$(Test-Path -LiteralPath $SourceExe) plugins=$(Test-Path -LiteralPath $SourcePlugins -PathType Container)"
    Assert (Test-Path -LiteralPath $Installer) 'installer missing'
    Assert (Test-Path -LiteralPath $SourceExe) 'source exe missing'
    Assert (Test-Path -LiteralPath $SourcePlugins -PathType Container) 'plugins dir missing'
    Assert (-not (Test-Path -LiteralPath (Join-Path $Root 'state.json'))) 'state.json already exists; use clean root or -Force cleanup first'
    if ($Force) { if (Test-Path -LiteralPath (Join-Path $Root 'bin')) { Remove-Item -LiteralPath (Join-Path $Root 'bin') -Recurse -Force } }
    $beforeFile = Join-Path $Work 'protected-before.tsv'
    $afterFile = Join-Path $Work 'protected-after.tsv'
    New-Dir $Work
    $cntBefore = Protected-Snapshot $beforeFile
    Run-Installer @($Root,'init')
    Run-Installer @('gen-release',$Version,$SourceExe,$SourcePlugins,$Bundle)
    Run-Installer @($Root,'add-version',$Version,$Bundle)
    Run-Installer @($Root,'verify',$Version)
    Run-Installer @($Root,'status')
    $cntAfter = Protected-Snapshot $afterFile
    $diff = Compare-Object ([System.IO.File]::ReadAllLines($beforeFile,[Text.Encoding]::UTF8)) ([System.IO.File]::ReadAllLines($afterFile,[Text.Encoding]::UTF8))
    $state = Load-Json (Join-Path $Root 'state.json')
    $verDir = Join-Path $Root "bin\v$Version"
    $verOk = Test-Path -LiteralPath $verDir -PathType Container
    $stageOk = ($state.stage -eq 'stable') -or ($state.stage -eq 'committed')
    $cur = Join-Path $Root 'bin\current'
    $link = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
    $ok = (-not $diff) -and $verOk -and $stageOk
    if ($diff) { $diff | ForEach-Object { "DIFF $($_.SideIndicator) $($_.InputObject)" } }
    Result 'layout-up' $ok "protected_before=$cntBefore protected_after=$cntAfter protected_diff=$(@($diff).Count) version_dir=$verOk state=$($state.version)/$($state.stage) junction=$($link.LinkType)"
  }

  'switch-real' {
    "PRECHECK[switch-real] state=$(Test-Path -LiteralPath (Join-Path $Root 'state.json')) canary_exists=$([bool](Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue))"
    Assert (Test-Path -LiteralPath (Join-Path $Root 'state.json')) 'state.json missing'
    Assert (Test-Path -LiteralPath (Join-Path $Work 'protected-after.tsv')) 'run layout-up first'
    New-Dir $Work
    if ($Mode -eq 'real') {
      Assert (Test-Path -LiteralPath (Join-Path $BackupRoot 'tasks\WBOX.xml')) 'run real backup first'
      $t0 = Get-ScheduledTask -TaskName 'WBOX' -TaskPath '\'
      $t1 = Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\'
      $t2 = Get-ScheduledTask -TaskName 'WBOX-RS-GUI' -TaskPath '\'
      Assert ($t0.State.ToString() -eq 'Disabled') 'WBOX must stay Disabled'
      Assert ($t1.State.ToString() -eq 'Running') 'baseline task must be Running before switch'
      Assert ($t2.State.ToString() -eq 'Ready') 'GUI task must be Ready'
      $defBad = Assert-TaskDefsMatchBackup
      if ($defBad.Count -gt 0) { throw "TASK_DEFS_CHANGED_BEFORE_SWITCH $($defBad -join ',')" }
      $before = @()
      foreach ($n in $GuardTasks) { $before += (Get-TaskSnap $n (Join-Path $Work 'task-xml-before')) }
      $baselinePid = Stop-Guardian $BaselineTask
      $canarySnap = Create-Canary
      $offset = (Get-Item -LiteralPath $Log).Length
      Run-Installer @($Root,'switch',$Version,'--real',$Task,$Root,$Pipe,$Log,"$ExpectPlugins")
      $pidFile = Join-Path $Root 'guard.pid'
      $canaryPid = 0
      if (Test-Path -LiteralPath $pidFile) { [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$canaryPid) | Out-Null }
      Assert ($canaryPid -gt 0) 'canary guard.pid missing after switch'
      Assert ([bool](Get-Process -Id $canaryPid -ErrorAction SilentlyContinue)) 'canary pid not alive'
      $ctx = [pscustomobject]@{
        mode=$Mode; version=$Version; root=$Root; stop_root=$StopRoot; task=$Task; baseline_task=$BaselineTask;
        duration_hours=$DurationHours; interval_minutes=$IntervalMinutes; samples=$Samples; boot=(Boot-Time);
        log=$Log; pipe=$Pipe; log_offset=$offset; started=(Get-Date).ToString('o');
        baseline_pid=$baselinePid; canary_pid=$canaryPid; canary_exe=(Get-PidExe $canaryPid);
        canary_task=$canarySnap; task_before=$before
      }
      Save-Json $ContextFile $ctx
      "CANARY pid=$canaryPid exe=$($ctx.canary_exe) trigger=$($canarySnap.execute) args=$($canarySnap.arguments) cwd=$($canarySnap.working_directory) triggers=$($canarySnap.trigger_count) runlevel=$($canarySnap.run_level)"
      Result 'switch-real' $true "canary_task=$Task state=$((Get-ScheduledTask -TaskName $Task -TaskPath '\').State) pid=$canaryPid log_offset=$offset baseline_pid=$baselinePid"
    } else {
      Assert (-not (Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue)) 'sandbox mode must not touch scheduled tasks'
      Run-Installer @($Root,'switch',$Version)
      $offset = (Get-Item -LiteralPath $Log).Length
      $hudFixture = $HudExpected
      if ($hudFixture -eq 'auto' -or [string]::IsNullOrWhiteSpace($hudFixture)) { $hudFixture = "240x$((Get-HudExpectation).height)" }
      [System.IO.File]::AppendAllText($Log, "zip canary selfcheck: $ExpectPlugins/$ExpectPlugins`r`nHUD selfcheck req=$hudFixture got=$hudFixture`r`n", (New-Object System.Text.UTF8Encoding($false)))
      $ctx = [pscustomobject]@{
        mode=$Mode; version=$Version; root=$Root; task=$Task; baseline_task=$BaselineTask;
        log=$Log; pipe=$Pipe; log_offset=$offset; started=(Get-Date).ToString('o');
        baseline_pid=0; canary_pid=0; canary_exe='SANDBOX_FIXTURE'; canary_task=$null; task_before=@()
      }
      Save-Json $ContextFile $ctx
      Result 'switch-real' $true "sandbox mock switch; no scheduled task touched; fixture_offset=$offset"
    }
  }

  'observe' {
    # SELFCHECK already printed to the console as the first line of this run.
    # It is printed again right here, inside the transcript, so that the
    # driver log itself carries the self-check as its first business line.
    # (The PowerShell transcript header is written by the host, not by us.)
    New-Dir $Work
    try { Start-Transcript -Path (Join-Path $Work 'g3obs-transcript.log') -Append -ErrorAction Stop | Out-Null } catch { "TRANSCRIPT_UNAVAILABLE $($_.Exception.Message)" }
    $selfState = if ($badMods.Count -gt 0) { 'DIRTY' } else { 'clean' }
    $badList = if ($badMods.Count -gt 0) { $badMods -join ',' } else { 'absent' }
    "SELFCHECK $selfState driver_modules=$($selfMods.Count) sandbox_dll=$badList"
    # P16: a new window must never append into an old sample file.
    if ((-not $Resume) -and (Test-Path -LiteralPath $SampleFile)) {
      "PRECHECK_FAILED sample_file_exists_without_resume path=$SampleFile"
      "CRITERIA[observe] result=REFUSED_STALE_WORK_DIR"
      try { Stop-Transcript | Out-Null } catch { }
      exit 8
    }
    Assert (Test-Path -LiteralPath $ContextFile) 'run switch-real first'
    $ctx = Load-Json $ContextFile
    $offset = [long]$ctx.log_offset
    $baseFile = Join-Path $Work 'g3-baseline.json'
    $null = Test-ExecIndependent
    if ($Mode -eq 'real') {
      $canaryState = (Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction Stop).State.ToString()
      $canaryAlive = [bool](Get-Process -Id ([int]$ctx.canary_pid) -ErrorAction SilentlyContinue)
      if ($canaryState -eq 'Running' -and $canaryAlive) {
        "CANARY_OK task=$Task state=Running pid=$($ctx.canary_pid)"
      } elseif ($Resume) {
        "RESUME_CANARY_DOWN task=$Task state=$canaryState pid=$($ctx.canary_pid) alive=$canaryAlive (self-heal will restart)"
      } else {
        try { Stop-Transcript | Out-Null } catch { }
        throw "PRECHECK_FAILED: canary task not healthy state=$canaryState pid_alive=$canaryAlive"
      }
    }
    $toleranceMin = 2
    $gapCount = 0
    $startIndex = 1
    $expectedNext = [datetime]::Parse([string]$ctx.started)
    $lastPid = [int]$ctx.canary_pid
    if ($Resume -and (Test-Path -LiteralPath $SampleFile)) {
      $records = @()
      foreach ($line in @([System.IO.File]::ReadAllLines($SampleFile, [System.Text.Encoding]::UTF8))) {
        if (-not $line) { continue }
        try { $records += ($line | ConvertFrom-Json) } catch { }
      }
      $real = @($records | Where-Object { $_.kind -ne 'GAP' })
      if ($real.Count -gt 0) {
        $last = $real[$real.Count - 1]
        $startIndex = [int]$last.index + 1
        $lastPid = [int]$last.pid
        $expectedNext = [datetime]::Parse([string]$last.sample_time).AddMinutes($IntervalMinutes)
        "RESUME last_index=$([int]$last.index) last_time=$($last.sample_time) next=$($expectedNext.ToString('o'))"
      }
    }

    # P10: idempotent completion exit. A re-triggered instance after the window
    # is complete must NOT rollback or re-sample; it reports and exits.
    if ($startIndex -gt $Samples) {
      $finalRecords = @()
      foreach ($line in @([System.IO.File]::ReadAllLines($SampleFile, [System.Text.Encoding]::UTF8))) {
        if (-not $line) { continue }
        try { $r = $line | ConvertFrom-Json } catch { continue }
        $finalRecords += $r
      }
      $realN = @($finalRecords | Where-Object { $_.kind -ne 'GAP' }).Count
      $gapN = @($finalRecords | Where-Object { $_.kind -eq 'GAP' }).Count
      $finalVerdict = if ($gapN -gt 0) { 'INCOMPLETE' } else { 'PASS' }
      "CRITERIA[observe] result=$finalVerdict already_complete real_samples=$realN gaps=$gapN record=$SampleFile (install root kept; run -Action restore-task-only to finalize)"
      try { Stop-Transcript | Out-Null } catch { }
      exit 0
    }

    if ($Mode -eq 'real') {
      if (-not (Test-Path -LiteralPath $baseFile)) {
        Start-Sleep -Seconds 20
        $base = Root-Snapshot
        Save-Json $baseFile $base
      } else { $base = Load-Json $baseFile }
      $curBoot = [string]$base.boot
      "BASELINE file=$baseFile files=$($base.file_count) protected=$($base.protected_hash) protected_files=$($base.protected_files) state=$($base.state_hash) boot=$($base.boot)"
    } else { $base = $null; $curBoot = $null }

    # P10 self-heal: canary pid dead on resume (reboot or crash). Restart the
    # guard task; the pid change is judged by the normal per-sample rules
    # (GAP when the host actually rebooted, RED/PID_CHANGED when it did not).
    if ($Mode -eq 'real' -and -not (Get-Process -Id $lastPid -ErrorAction SilentlyContinue)) {
      $healPid = Start-CanaryGuard
      if ($healPid -gt 0) {
        "HEAL canary restarted pid=$healPid old_pid=$lastPid"
        # startup settle: wait until plugins 8/8 and HUD rect appear in the fresh
        # log segment (max 150s), so sample #1 does not hit transient startup reds.
        $settleDeadline = (Get-Date).AddSeconds(150)
        $settled = $false
        while ((Get-Date) -lt $settleDeadline) {
          Start-Sleep -Seconds 5
          $segH = Read-LogSegment $offset
          $plugOk = [regex]::IsMatch($segH, 'zip .*?8\s*/\s*8')
          $hudOk = [regex]::IsMatch($segH, 'HUD .*?req=\d+x\d+.*?got=\d+x\d+')
          if ($plugOk -and $hudOk) { $settled = $true; break }
          if (-not (Get-Process -Id $healPid -ErrorAction SilentlyContinue)) { break }
        }
        "SETTLE settled=$settled after_restart pid=$healPid"
        if ($settled) {
          # pre-window restart: record as GAP, continue with the new pid
          $nowH = Get-Date
          $gap = [pscustomobject]@{ kind='GAP'; verdict='GAP'; sample_time=$nowH.ToString('o'); observed_at=$nowH.ToString('o');
            missing_slots=0; expected_from=$nowH.ToString('o'); expected_to=$nowH.ToString('o');
            reason='PRE_WINDOW_CANARY_RESTART'; red_reasons=@(); pid_from=$lastPid; pid_to=$healPid;
            note='canary crashed before first sample (first-start crash pattern); healed, window continues' }
          Append-Record $SampleFile $gap
          $gapCount++
          $lastPid = $healPid
        }
      } else {
        "HEAL_FAILED canary not healthy after 180s; judging samples will decide (expect RED/PID_DEAD)"
      }
    }
    if ($Mode -eq 'real' -and (Test-Path -LiteralPath $baseFile) -and $lastPid -ne [int]$ctx.canary_pid) {
      # baseline predates the restart; re-take so drift detection resumes cleanly
      $base = Root-Snapshot
      Save-Json $baseFile $base
      $curBoot = [string]$base.boot
      "BASELINE_REFRESHED post-heal files=$($base.file_count) boot=$($base.boot)"
    }

    $now = Get-Date
    if ($IntervalMinutes -gt 0 -and $expectedNext -lt $now.AddMinutes(-$toleranceMin)) {
      $missed = 0
      while ($expectedNext -le $now.AddMinutes(-$toleranceMin)) { $missed++; $expectedNext = $expectedNext.AddMinutes($IntervalMinutes) }
      $gap = [pscustomobject]@{ kind='GAP'; verdict='GAP'; sample_time=$now.ToString('o'); observed_at=$now.ToString('o');
        missing_slots=$missed; expected_from=$expectedNext.AddMinutes(-($missed+1)*$IntervalMinutes).ToString('o');
        expected_to=$expectedNext.AddMinutes(-$IntervalMinutes).ToString('o'); reason='OBSERVER_INTERRUPTED_OR_HOST_SLEEP'; red_reasons=@() }
      Append-Record $SampleFile $gap
      $gapCount += $missed
      "GAP slots=$missed from=$($gap.expected_from) to=$($gap.expected_to) observed_at=$($now.ToString('o'))"
      $expectedNext = $now
    }

    for ($i = $startIndex; $i -le $Samples; $i++) {
      $waitSec = [int](($expectedNext - (Get-Date)).TotalSeconds)
      if ($waitSec -gt 0) { Start-Sleep -Seconds $waitSec }
      $now = Get-Date
      $slot = $expectedNext
      if ($IntervalMinutes -gt 0 -and ($now - $slot).TotalMinutes -gt ($IntervalMinutes + $toleranceMin)) {
        $missed = 0
        while ($slot -le $now.AddMinutes(-$toleranceMin)) { $missed++; $slot = $slot.AddMinutes($IntervalMinutes) }
        $gap = [pscustomobject]@{ kind='GAP'; verdict='GAP'; sample_time=$now.ToString('o'); observed_at=$now.ToString('o');
          missing_slots=$missed; expected_from=$slot.AddMinutes(-($missed+1)*$IntervalMinutes).ToString('o');
          expected_to=$slot.AddMinutes(-$IntervalMinutes).ToString('o'); reason='SLOT_MISSED'; red_reasons=@() }
        Append-Record $SampleFile $gap
        $gapCount += $missed
        "GAP slots=$missed from=$($gap.expected_from) to=$($gap.expected_to) observed_at=$($now.ToString('o'))"
        $expectedNext = $now
        $slot = $now
      }
      $ts = $now.ToString('o')
      $seg = Read-LogSegment $offset
      $plugLine = ''
      $plugGot = 0; $plugTotal = 0
      $m = [regex]::Matches($seg, 'zip .*?(\d+)\s*/\s*(\d+)')
      if ($m.Count -gt 0) { $plugLine = $m[$m.Count-1].Value; $plugGot = [int]$m[$m.Count-1].Groups[1].Value; $plugTotal = [int]$m[$m.Count-1].Groups[2].Value }
      $hudLine = ''; $hudGot = ''; $hudReq = ''
      $hm = [regex]::Matches($seg, 'HUD .*?req=(\d+x\d+).*?got=(\d+x\d+)')
      $hudRectIndex = -1
      if ($hm.Count -gt 0) {
        $hudRectIndex = $hm[$hm.Count-1].Index
        $hudLine = $hm[$hm.Count-1].Value
        $hudReq = $hm[$hm.Count-1].Groups[1].Value
        $hudGot = $hm[$hm.Count-1].Groups[2].Value
      }
      $hudLocLine = ''; $hudLocSize = ''; $hudLogDpi = ''; $hudLogScale = ''; $hudLogFont = ''
      # Only look for the locate line that precedes the latest measured-rect line,
      # so a line caught mid-write (locate of the next place() call) cannot be
      # paired with the previous rect and cause a false RED.
      $hudLocSeg = if ($hudRectIndex -ge 0) { $seg.Substring(0, $hudRectIndex) } else { $seg }
      $lm = [regex]::Matches($hudLocSeg, 'HUD [^\r\n]*?scale=([0-9]+(?:\.[0-9]+)?)[^\r\n]*?dpi=(\d+)\s+size=(\d+)x(\d+)\s+font=(\d+)px')
      if ($lm.Count -gt 0) {
        $ml = $lm[$lm.Count-1]
        $hudLocLine = $ml.Value
        $hudLogScale = $ml.Groups[1].Value
        $hudLogDpi = $ml.Groups[2].Value
        $hudLocSize = "$($ml.Groups[3].Value)x$($ml.Groups[4].Value)"
        $hudLogFont = $ml.Groups[5].Value
      }
      $failLines = @($seg -split "`r?`n" | Where-Object { $_ -match 'fail-fast|0xC0000409|memory allocation of|panic' })
      $rawLines = @($seg -split "`r?`n" | Where-Object { $_ -match 'zip .*?\d+/\d+|HUD .*?req=|fail-fast|0xC0000409|memory allocation of|panic|"kind":"tick"' } | Select-Object -Last 12)
      $snap = $null; $curPid = $lastPid; $pidChanged = $false; $hostChanged = $false
      if ($Mode -eq 'real') {
        $reply = Ping-Beat $Pipe
        $pidFile = Join-Path $Root 'guard.pid'
        $curPid = $lastPid
        if (Test-Path -LiteralPath $pidFile) {
          $p = 0
          if ([int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$p)) { $curPid = $p }
        }
        $pidChanged = ($curPid -ne $lastPid)
        $pidAlive = [bool](Get-Process -Id $curPid -ErrorAction SilentlyContinue)
        $pidExe = Get-PidExe $curPid
        # P16: the watched guard itself must not carry a sandbox-injected module,
        # otherwise the sample describes a contaminated process, not production.
        $canaryBad = @()
        try {
          $canaryBad = @((Get-Process -Id $curPid -ErrorAction Stop).Modules |
            ForEach-Object { $_.ModuleName } |
            Where-Object { $_ -match '(?i)tsbx|sandbox|workbuddy|hook64' })
        } catch { }
        $snap = Root-Snapshot
        $hostChanged = ($snap.boot -ne $curBoot)
      } else {
        $reply = 'SKIPPED_NO_REAL_PIPE'
        $curPid = [int]$PID
        $pidAlive = $true
        $pidExe = 'SELF_PROCESS_CHECK'
        $canaryBad = @()
      }
      $red = @()
      if (-not $pidAlive) { $red += 'PID_DEAD' }
      if ($plugGot -lt $ExpectPlugins) { $red += 'PLUGINS_LT_EXPECTED' }
      if ($Mode -eq 'real' -and $reply -notmatch 'pong') { $red += 'PIPE_NO_PONG' }
      if ($failLines.Count -gt 0) { $red += 'FAILFAST_GT_0' }
      $hudCheck = Test-HudGeometry -Mode $Mode -HudExpected $HudExpected -Got $hudGot -Req $hudReq -LocSize $hudLocSize -LogDpi $hudLogDpi -LogScale $hudLogScale -LogFont $hudLogFont
      $hudExp = $hudCheck.exp
      $hudExpectedOut = $hudCheck.expected_out
      if (-not $hudCheck.ok) { $red += 'HUD_RECT_ABNORMAL' }
      if ($Mode -eq 'real' -and $canaryBad.Count -gt 0) { $red += 'SANDBOX_CONTAMINATED' }
      if ($Mode -eq 'real') {
        if ($snap.file_count -ne [int]$base.file_count) { $red += 'ROOT_FILE_COUNT_DRIFT' }
        if ($snap.protected_hash -ne $base.protected_hash) { $red += 'PROTECTED_HASH_DRIFT' }
        if ($snap.state_hash -ne $base.state_hash) { $red += 'STATE_REWRITTEN' }
        if ($pidChanged) { $red += 'PID_CHANGED' }
      }
      $verdict = if ($red.Count -eq 0) { 'GREEN' } else { 'RED' }
      if ($Mode -eq 'real' -and ($hostChanged -or ($pidChanged -and ($now - $slot).TotalMinutes -gt ($IntervalMinutes + $toleranceMin)))) {
        $reason = if ($hostChanged) { 'HOST_REBOOT_OR_WAKE' } else { 'PROCESS_RESTART_WITH_GAP' }
        $gap = [pscustomobject]@{ kind='GAP'; verdict='GAP'; sample_time=$ts; observed_at=$ts; missing_slots=1;
          expected_from=$slot.ToString('o'); expected_to=$slot.ToString('o'); reason=$reason; red_reasons=$red;
          pid_from=$lastPid; pid_to=$curPid; note='recorded as GAP, neither GREEN nor RED' }
        Append-Record $SampleFile $gap
        $gapCount++
        $verdict = 'GAP'
        "GAP reason=$reason time=$ts (pid $lastPid -> $curPid, boot $curBoot -> $($snap.boot))"
        if ($hostChanged) {
          # P10: after a host reboot the environment legitimately changes (log
          # rotation, data dirs); re-baseline so drift detection resumes cleanly.
          $base = Root-Snapshot
          Save-Json $baseFile $base
          $curBoot = [string]$base.boot
          "BASELINE_REFRESHED after host change files=$($base.file_count) protected_files=$($base.protected_files) boot=$($base.boot)"
        }
      }
      $benignChange = @(Get-BenignChanges $base $snap)
      $sample = [pscustomobject]@{
        kind='SAMPLE'; index=$i; sample_time=$ts; expected_time=$slot.ToString('o');
        delay_minutes=[math]::Round(($now - $slot).TotalMinutes,2);
        elapsed_minutes=[math]::Round(($now - [datetime]::Parse([string]$ctx.started)).TotalMinutes,2);
        mode=$Mode; plugins_got=$plugGot; plugins_total=$plugTotal; plugin_line_raw=$plugLine;
        beat_reply_raw=$reply; failfast_count=$failLines.Count; failfast_lines_raw=$failLines;
        hud_got=$hudGot; hud_expected=$hudExpectedOut; hud_req=$hudReq; hud_line_raw=$hudLine;
        hud_expected_height=$(if ($hudExp) { [int]$hudExp.height } else { 0 });
        hud_expected_dpi=$(if ($hudExp) { [int]$hudExp.dpi } else { 0 });
        hud_expected_scale=$(if ($hudExp) { $hudExp.scale } else { 0 });
        hud_expected_font_px=$(if ($hudExp) { [int]$hudExp.font_px } else { 0 });
        hud_dpi_log=$hudLogDpi; hud_scale_log=$hudLogScale; hud_font_log_px=$hudLogFont; hud_locate_raw=$hudLocLine;
        hud_check_reason=$hudCheck.reason;
        pid=$curPid; pid_alive=$pidAlive; pid_exe=$pidExe; canary_sandbox_dll=($canaryBad -join ',');
        root_file_count=$(if ($snap) { $snap.file_count } else { -1 });
        root_files_expected=$(if ($base) { [int]$base.file_count } else { -1 });
        protected_hash=$(if ($snap) { $snap.protected_hash } else { '' });
        protected_expected=$(if ($base) { $base.protected_hash } else { '' });
        state_hash=$(if ($snap) { $snap.state_hash } else { '' });
        boot_time=$(if ($snap) { $snap.boot } else { '' });
        benign_change=$benignChange;
        log_tail_raw=$rawLines; verdict=$verdict; red_reasons=$red
      }
      Append-Record $SampleFile $sample
      "SAMPLE $i/$Samples time=$ts plugins=$plugGot/$plugTotal ping=$reply failfast=$($failLines.Count) hud=$hudGot req=$hudReq exp_h=$(if ($hudExp) { [int]$hudExp.height } else { 0 }) dpi=$(if ($hudExp) { [int]$hudExp.dpi } else { 0 }) pid=$curPid alive=$pidAlive root_files=$($sample.root_file_count)/$($sample.root_files_expected) state=$($sample.state_hash) benign_changes=$($benignChange.Count) verdict=$verdict"
      if ($verdict -eq 'RED') {
        "RED_SAMPLE_REASONS $($red -join ',') raw_record=$SampleFile"
        "CRITERIA[observe] result=FAIL early_exit sample=$i red=$($red -join ',')"
        if ($Mode -eq 'real') {
          # P10: real-mode RED never auto-uninstalls. Protective graceful stop of
          # the canary guard only; install root and task registrations are kept.
          try {
            [System.IO.File]::WriteAllText((Join-Path $Root 'stop.flag'), 'stop', (New-Object System.Text.UTF8Encoding($false)))
            "RED_PROTECTIVE_STOP stop.flag written to $Root (root kept, no taskkill, no uninstall)"
          } catch { "RED_PROTECTIVE_STOP_FAILED $($_.Exception.Message)" }
        } else {
          Invoke-Finalize
        }
        try { Stop-Transcript | Out-Null } catch { }
        throw "OBSERVE_RED_EARLY_EXIT sample=$i red=$($red -join ',')"
      }
      $lastPid = $curPid
      $expectedNext = $slot.AddMinutes($IntervalMinutes)
    }
    if ($gapCount -gt 0) {
      "CRITERIA[observe] result=INCOMPLETE samples=$Samples interval_minutes=$IntervalMinutes gaps=$gapCount record=$SampleFile"
    } else {
      Result 'observe' $true "samples=$Samples interval_minutes=$IntervalMinutes window_minutes=$(($Samples-1)*$IntervalMinutes) gaps=0 record=$SampleFile"
    }
    if ($Mode -ne 'real') { Invoke-Finalize } else {
      # P10 real closeout: keep install root and task registrations; retriggered
      # instances exit idempotently via ALREADY_COMPLETE. Explicit finalize is
      # 'restore-task-only' run outside the observer instance.
      "CLOSEOUT real window ended; install root kept; finalize with -Action restore-task-only when ready"
    }
    try { Stop-Transcript | Out-Null } catch { }
  }

  'rollback' {
    Pre 'rollback'
    if ($Mode -eq 'real') {
      if (Test-Path -LiteralPath $ContextFile) {
        $ctx = Load-Json $ContextFile
        $ev = @("ROLLBACK_EVIDENCE time=$((Get-Date).ToString('o')) mode=$Mode task=$Task")
        $ev += "canary_pid=$($ctx.canary_pid) canary_exe=$($ctx.canary_exe) sample_record=$SampleFile"
        $sp = Join-Path $Root 'state.json'
        if (Test-Path -LiteralPath $sp) { $ev += "state_before=$(Get-Content -LiteralPath $sp -Raw -Encoding UTF8)" } else { $ev += 'state_before=ABSENT' }
        $cur = Join-Path $Root 'bin\current'
        $li = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
        if ($li) { $ev += "junction_before=$($li.LinkType) target=$(($li.Target) -join ';')" } else { $ev += 'junction_before=ABSENT' }
        foreach ($tn in @($Task,$BaselineTask,'WBOX','WBOX-RS-GUI')) {
          $t = Get-ScheduledTask -TaskName $tn -TaskPath '\' -ErrorAction SilentlyContinue
          if ($t) { $ev += "task_before=$tn state=$($t.State)" } else { $ev += "task_before=$tn ABSENT" }
        }
        Write-Utf8NoBom $EvidenceFile $ev
      }
      if (Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue) {
        Run-Installer @($Root,'uninstall','--real',$Task,$Root)
      } else {
        Run-Installer @($Root,'uninstall')
      }
      $taskGone = -not [bool](Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue)
      $binGone = -not (Test-Path -LiteralPath (Join-Path $Root 'bin'))
      $stateGone = -not (Test-Path -LiteralPath (Join-Path $Root 'state.json'))
      $defBad = Assert-TaskDefsMatchBackup
      if ($defBad.Count -gt 0) { throw "TASK_DEFS_CHANGED_AFTER_ROLLBACK $($defBad -join ',')" }
      Start-ScheduledTask -TaskName $BaselineTask -TaskPath '\'
      $deadline = (Get-Date).AddSeconds(60)
      while ((Get-Date) -lt $deadline) {
        if ((Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\').State.ToString() -eq 'Running') { break }
        Start-Sleep -Milliseconds 500
      }
      $st = Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\'
      $pidFile = Join-Path $Root 'guard.pid'
      $newPid = 0
      if (Test-Path -LiteralPath $pidFile) { [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$newPid) | Out-Null }
      $newExe = if ($newPid -gt 0) { Get-PidExe $newPid } else { 'ABSENT' }
      $alive = [bool](Get-Process -Id $newPid -ErrorAction SilentlyContinue)
      $expectExe = Join-Path $Project 'target\release\wbox-rs.exe'
      $origExeOk = $newExe -ieq $expectExe
      $wboxState = (Get-ScheduledTask -TaskName 'WBOX' -TaskPath '\').State.ToString()
      $guiState = (Get-ScheduledTask -TaskName 'WBOX-RS-GUI' -TaskPath '\').State.ToString()
      $ok = $taskGone -and $binGone -and $stateGone -and ($st.State.ToString() -eq 'Running') -and $alive -and $origExeOk -and
            ($wboxState -eq 'Disabled') -and ($guiState -eq 'Ready') -and ($defBad.Count -eq 0)
      if (Test-Path -LiteralPath $EvidenceFile) {
        [System.IO.File]::AppendAllText($EvidenceFile, "task_after=$Task absent=$taskGone`r`nbin_after=$binGone state_after=$stateGone`r`nbaseline_after=$BaselineTask state=$($st.State) pid=$newPid exe=$newExe`r`nWBOX=$wboxState GUI=$guiState task_def_diff=$($defBad.Count)`r`n", (New-Object System.Text.UTF8Encoding($false)))
      }
      Result 'rollback' $ok "canary_absent=$taskGone bin_absent=$binGone state_absent=$stateGone baseline=$($st.State) pid=$newPid exe=$newExe orig_exe_ok=$origExeOk WBOX=$wboxState GUI=$guiState task_def_diff=$($defBad.Count) evidence=$EvidenceFile"
    } else {
      Assert (-not (Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue)) 'sandbox mode must not touch scheduled tasks'
      Run-Installer @($Root,'uninstall')
      $taskAbsent = -not [bool](Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue)
      $binGone = -not (Test-Path -LiteralPath (Join-Path $Root 'bin'))
      $stateGone = -not (Test-Path -LiteralPath (Join-Path $Root 'state.json'))
      Result 'rollback' ($taskAbsent -and $binGone -and $stateGone) "sandbox mock uninstall; canary_absent=$taskAbsent bin_absent=$binGone state_absent=$stateGone"
    }
  }

  'restore-task-only' {
    # P10 closeout scope: restore tasks and the baseline guard, KEEP the install
    # root (bin/state/config untouched). No installer uninstall is invoked.
    Pre 'restore-task-only'
    Assert ($Mode -eq 'real') 'restore-task-only is real-mode only'
    $canaryExe = Join-Path $Root 'bin\current\wbox-rs.exe'
    $obsState = 'ABSENT'
    $obsT = Get-ScheduledTask -TaskName $ObserveTask -TaskPath '\' -ErrorAction SilentlyContinue
    if ($obsT) { $obsState = $obsT.State.ToString() }
    if ($obsState -eq 'Running' -and -not $Force) {
      throw "OBSERVER_STILL_RUNNING refuse during live window (use -Force): $ObserveTask"
    }
    $rootSnapBefore = Root-Snapshot
    $sp = Join-Path $Root 'state.json'
    $cur = Join-Path $Root 'bin\current'
    $li = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
    $ev = @("RESTORE_TASK_ONLY time=$((Get-Date).ToString('o')) task=$Task observe_task=$ObserveTask root=$Root")
    $ev += "root_before files=$($rootSnapBefore.file_count) protected_files=$($rootSnapBefore.protected_files) state_hash=$($rootSnapBefore.state_hash)"
    $ev += "state_before=$(if (Test-Path -LiteralPath $sp) { (Get-Content -LiteralPath $sp -Raw -Encoding UTF8).Trim() } else { 'ABSENT' })"
    $ev += "junction_before=$(if ($li) { "$($li.LinkType) target=$(($li.Target) -join ';')" } else { 'ABSENT' })"
    foreach ($tn in @($Task,$ObserveTask,$BaselineTask,'WBOX','WBOX-RS-GUI')) {
      $t = Get-ScheduledTask -TaskName $tn -TaskPath '\' -ErrorAction SilentlyContinue
      if ($t) { $ev += "task_before=$tn state=$($t.State)" } else { $ev += "task_before=$tn ABSENT" }
    }
    $pidFile = Join-Path $Root 'guard.pid'
    $oldPid = 0
    if (Test-Path -LiteralPath $pidFile) { [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$oldPid) | Out-Null }
    $proc = if ($oldPid -gt 0) { Get-Process -Id $oldPid -ErrorAction SilentlyContinue } else { $null }
    $exeMatches = [bool]($proc -and $proc.Path -ieq $canaryExe)
    if ($exeMatches) {
      Write-Host "RESTORE graceful stop.flag pid=$oldPid (no taskkill)"
      [System.IO.File]::WriteAllText((Join-Path $Root 'stop.flag'), 'stop', (New-Object System.Text.UTF8Encoding($false)))
      $deadline = (Get-Date).AddSeconds(90)
      while ((Get-Date) -lt $deadline) { if (-not (Test-Path -LiteralPath $pidFile)) { break }; Start-Sleep -Milliseconds 500 }
      if (Test-Path -LiteralPath $pidFile) { throw "RESTORE_STOP_TIMEOUT pid=$oldPid (no taskkill used)" }
      $ev += "guard_stopped pid=$oldPid (graceful)"
    } else {
      $ev += "guard_stop skipped old_pid=$oldPid alive=$([bool]$proc) exe=$(if ($proc) { $proc.Path } else { 'ABSENT' })"
    }
    if ($obsState -eq 'Running') {
      Stop-ScheduledTask -TaskName $ObserveTask -TaskPath '\'
      $ev += "observer_stopped=$ObserveTask (via -Force)"
      Start-Sleep -Seconds 3
    }
    foreach ($tn in @($Task,$ObserveTask)) {
      if (Get-ScheduledTask -TaskName $tn -TaskPath '\' -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $tn -TaskPath '\' -Confirm:$false
        $ev += "unregistered=$tn"
      }
    }
    $taskGone = -not [bool](Get-ScheduledTask -TaskName $Task -TaskPath '\' -ErrorAction SilentlyContinue)
    $obsGone = -not [bool](Get-ScheduledTask -TaskName $ObserveTask -TaskPath '\' -ErrorAction SilentlyContinue)
    if (Test-Path -LiteralPath $BackupRoot) {
      $defBad = Assert-TaskDefsMatchBackup
      if ($defBad.Count -gt 0) { throw "TASK_DEFS_CHANGED_AFTER_RESTORE $($defBad -join ',')" }
      $ev += "task_def_diff=0 (vs $BackupRoot)"
    } else {
      $ev += 'task_def_diff=SKIPPED (no task xml backup)'
    }
    if ((Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\').State.ToString() -ne 'Running') {
      Start-ScheduledTask -TaskName $BaselineTask -TaskPath '\'
    }
    $deadline = (Get-Date).AddSeconds(60)
    while ((Get-Date) -lt $deadline) {
      if ((Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\').State.ToString() -eq 'Running') { break }
      Start-Sleep -Milliseconds 500
    }
    $st = Get-ScheduledTask -TaskName $BaselineTask -TaskPath '\'
    # baseline guard pidfile lives in the baseline root (StopRoot), not the install root
    $pidFile = Join-Path $StopRoot 'guard.pid'
    $newPid = 0
    if (Test-Path -LiteralPath $pidFile) { [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$newPid) | Out-Null }
    $newExe = if ($newPid -gt 0) { Get-PidExe $newPid } else { 'ABSENT' }
    $alive = [bool](Get-Process -Id $newPid -ErrorAction SilentlyContinue)
    $expectExe = Join-Path $Project 'target\release\wbox-rs.exe'
    $origExeOk = $newExe -ieq $expectExe
    $wboxState = (Get-ScheduledTask -TaskName 'WBOX' -TaskPath '\').State.ToString()
    $guiState = (Get-ScheduledTask -TaskName 'WBOX-RS-GUI' -TaskPath '\').State.ToString()
    $rootSnapAfter = Root-Snapshot
    $state = Load-Json $sp
    $li2 = Get-Item -LiteralPath $cur -Force -ErrorAction SilentlyContinue
    $rootKept = ($rootSnapAfter.file_count -eq $rootSnapBefore.file_count) -and
                ($rootSnapAfter.protected_hash -eq $rootSnapBefore.protected_hash) -and
                (Test-Path -LiteralPath $sp) -and ($state.stage -eq 'committed') -and ($state.version -eq $Version) -and
                ([bool]($li2 -and $li2.LinkType -eq 'Junction'))
    $ok = $taskGone -and $obsGone -and $rootKept -and ($st.State.ToString() -eq 'Running') -and $alive -and $origExeOk -and ($wboxState -eq 'Disabled') -and ($guiState -eq 'Ready')
    $ev += "task_after=$Task absent=$taskGone observe_absent=$obsGone"
    $ev += "root_after files=$($rootSnapAfter.file_count) (before $($rootSnapBefore.file_count)) protected_hash_kept=$($rootSnapAfter.protected_hash -eq $rootSnapBefore.protected_hash) state=$($state.version)/$($state.stage) junction=$(if ($li2) { ($li2.Target) -join ';' } else { 'ABSENT' })"
    $ev += "baseline_after=$BaselineTask state=$($st.State) pid=$newPid exe=$newExe orig_exe_ok=$origExeOk"
    $ev += "WBOX=$wboxState GUI=$guiState"
    Write-Utf8NoBom $EvidenceFile $ev
    Result 'restore-task-only' $ok "drill_task_absent=$taskGone observe_absent=$obsGone root_files=$($rootSnapAfter.file_count)/$($rootSnapBefore.file_count) root_hash_kept=$($rootSnapAfter.protected_hash -eq $rootSnapBefore.protected_hash) state=$($state.version)/$($state.stage) baseline=$($st.State) pid=$newPid exe_ok=$origExeOk WBOX=$wboxState GUI=$guiState evidence=$EvidenceFile"
  }
}
