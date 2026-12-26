# start-window.ps1 -- P21 canonical G3 window starter (PS 5.1, ASCII only).
# Starts the installed guard task, waits until its fresh log proves plugins+HUD
# (req==got), then measures T0, rewrites the observer/finalizer tasks from their
# current XML (regex replaces, idempotent) and starts the observer scheduled task.
# Never calls taskkill. A failed precheck throws and changes nothing.
# P20: verifies the driver transcript's first SELFCHECK business line is clean.
# P21/C0: G3OBS is forced to run with -WindowStyle Hidden (never steals focus).
# P21/C5: -Resume continues the same work dir: keeps samples/baseline/transcript,
# keeps -Resume on G3OBS, records segments[] in p8-context.json, and registers
# the finalizer with -Accumulate. Without -Resume the window starts fresh.

param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Root = 'C:\wbox-rs-install',
  [string]$Version = '1.0.0-rc.14',
  [int]$DurationHours = 24,
  [int]$IntervalMinutes = 10,
  [int]$Samples = 145,
  [string]$Work = '',
  [string]$ReportName = '',
  [switch]$KeepSamples,
  [switch]$Resume
)

$ErrorActionPreference = 'Stop'
if (-not $Work) { $Work = Join-Path $Project 'target\p21-g3-work' }
$guardTask = 'WBOX-RS-G3'
$obsTask = 'WBOX-RS-G3OBS'
$finTask = 'WBOX-RS-G3FIN'
$log = Join-Path $Root 'guard_rs.log'
$pidFile = Join-Path $Root 'guard.pid'
$stopFlag = Join-Path $Root 'stop.flag'
$transcript = Join-Path $Work 'g3obs-transcript.log'

function Read-TranscriptLines([string]$path) {
  if (-not (Test-Path -LiteralPath $path)) { return @() }
  try {
    $fs = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
    try {
      $b0 = $fs.ReadByte()
      $b1 = $fs.ReadByte()
      $fs.Position = 0
      $enc = [Text.Encoding]::UTF8
      if ($b0 -eq 0xFF -and $b1 -eq 0xFE) { $enc = [Text.Encoding]::Unicode }
      elseif ($b0 -eq 0xFE -and $b1 -eq 0xFF) { $enc = [Text.Encoding]::BigEndianUnicode }
      $sr = New-Object IO.StreamReader($fs, $enc)
      $txt = $sr.ReadToEnd()
    } finally { $fs.Dispose() }
    return @($txt -split "`r?`n")
  } catch { return @() }
}

if (-not (Test-Path -LiteralPath $Root -PathType Container)) { throw "ROOT_MISSING $Root" }
if (Test-Path -LiteralPath $Work) { } else { New-Item -ItemType Directory -Path $Work -Force | Out-Null }
if (Test-Path -LiteralPath $stopFlag) { throw 'PRECHECK_FAILED stop.flag present in install root' }
$existing = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -match '^wbox-rs$|^wbox_installer$' })
if ($existing.Count -gt 0) { throw "PRECHECK_FAILED wbox process already running: $($existing.Id -join ',')" }
$gt = Get-ScheduledTask -TaskName $guardTask -TaskPath '\' -ErrorAction Stop
if ($gt.State.ToString() -ne 'Ready') { throw "PRECHECK_FAILED guard task state=$($gt.State)" }
$statePath = Join-Path $Root 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) { throw 'PRECHECK_FAILED state.json missing' }
$stateObj = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
if ([string]$stateObj.version -ne $Version) { throw "PRECHECK_FAILED install version=$($stateObj.version) expected=$Version (use the start-window script matching the installed version)" }
$cur = Get-Item -LiteralPath (Join-Path $Root 'bin\current') -Force
if ((($cur.Target) -join ';') -notlike "*\bin\v$Version") { throw "PRECHECK_FAILED junction does not point to v$Version" }
foreach ($n in @($obsTask, $finTask)) {
  $t = Get-ScheduledTask -TaskName $n -TaskPath '\' -ErrorAction SilentlyContinue
  if ($t -and $t.State.ToString() -eq 'Running') { throw "PRECHECK_FAILED observer task already running: $n" }
}

# P21/C5: resume needs the previous segment in the same work dir, same root and
# same version. Refuse a complete window. The last sample must be in the past.
$priorCtx = $null
$lastSampleTime = $null
if ($Resume) {
  $priorCtxPath = Join-Path $Work 'p8-context.json'
  if (-not (Test-Path -LiteralPath $priorCtxPath)) { throw 'RESUME_PRECHECK_FAILED p8-context.json missing in work dir' }
  try { $priorCtx = [System.IO.File]::ReadAllText($priorCtxPath, [Text.Encoding]::UTF8) | ConvertFrom-Json }
  catch { throw "RESUME_PRECHECK_FAILED p8-context.json unreadable: $($_.Exception.Message)" }
  if ([string]$priorCtx.version -ne $Version) { throw "RESUME_PRECHECK_FAILED context version=$($priorCtx.version) expected=$Version" }
  if ([string]$priorCtx.root -ne $Root) { throw "RESUME_PRECHECK_FAILED context root=$($priorCtx.root) expected=$Root" }
  $samplesPath = Join-Path $Work 'samples.jsonl'
  if (Test-Path -LiteralPath $samplesPath) {
    $rows = @([System.IO.File]::ReadAllLines($samplesPath, [Text.Encoding]::UTF8) |
      Where-Object { $_.Trim() } |
      ForEach-Object { try { $_ | ConvertFrom-Json } catch { $null } } |
      Where-Object { $_ })
    $realRows = @($rows | Where-Object { $_.kind -eq 'SAMPLE' })
    if ($realRows.Count -ge $Samples) { throw "RESUME_PRECHECK_FAILED samples complete ($($realRows.Count) >= $Samples); run the finalizer" }
    if ($realRows.Count -gt 0) {
      $sortedReal = @($realRows | Sort-Object { [datetime]::Parse([string]$_.sample_time) })
      $lastSampleTime = [datetime]::Parse([string]$sortedReal[$sortedReal.Count - 1].sample_time)
      if ($lastSampleTime -ge (Get-Date)) { throw "RESUME_PRECHECK_FAILED last sample_time is not in the past: $($lastSampleTime.ToString('o'))" }
    }
  }
}

if (-not $KeepSamples -and -not $Resume) {
  foreach ($f in @('samples.jsonl', 'g3-baseline.json', 'g3obs-transcript.log')) {
    $p = Join-Path $Work $f
    if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
    Write-Output ("cleaned {0} absent={1}" -f $f, (-not (Test-Path -LiteralPath $p)))
  }
}

$glenBefore = if (Test-Path -LiteralPath $log) { (Get-Item -LiteralPath $log).Length } else { 0 }
$startNow = Get-Date
Write-Output ("GUARD_START task={0} at={1}" -f $guardTask, $startNow.ToString('o'))
Start-ScheduledTask -TaskName $guardTask -TaskPath '\'

$deadline = (Get-Date).AddSeconds(150)
$canaryPid = 0
$healthy = $false
while ((Get-Date) -lt $deadline) {
  Start-Sleep -Seconds 2
  if (Test-Path -LiteralPath $pidFile) {
    $p = 0
    if ([int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$p) -and $p -gt 0) { $canaryPid = $p }
  }
  if ($canaryPid -gt 0 -and (Get-Process -Id $canaryPid -ErrorAction SilentlyContinue)) {
    if (Test-Path -LiteralPath $log) {
      $bytes = [IO.File]::ReadAllBytes($log)
      if ($bytes.Length -gt $glenBefore) {
        $newTxt = [Text.Encoding]::UTF8.GetString($bytes, [int]$glenBefore, [int]($bytes.Length - $glenBefore))
        $hudOk = $false
        $hm = [regex]::Matches($newTxt, 'HUD .*?req=(\d+x\d+).*?got=(\d+x\d+)')
        foreach ($m in $hm) {
          if ($m.Groups[1].Value -eq $m.Groups[2].Value) { $hudOk = $true; break }
        }
        if (($newTxt -match 'zip .*?8\s*/\s*8') -and $hudOk) { $healthy = $true; break }
      }
    }
  }
}
if (-not $healthy) {
  $st = (Get-ScheduledTask -TaskName $guardTask -TaskPath '\' -ErrorAction SilentlyContinue).State
  throw "GUARD_NOT_HEALTHY task_state=$st pid=$canaryPid after 150s (no taskkill issued)"
}
$proc = Get-Process -Id $canaryPid -ErrorAction Stop
$procExe = $proc.Path
if ($procExe -notlike "$Root\*") { throw "GUARD_EXE_OUTSIDE_ROOT path=$procExe" }
$badMods = @()
try {
  $badMods = @($proc.Modules | ForEach-Object { $_.ModuleName } | Where-Object { $_ -match '(?i)tsbx|sandbox|workbuddy|hook64' })
} catch { }
if ($badMods.Count -gt 0) { throw "GUARD_SANDBOX_CONTAMINATED modules=$($badMods -join ',')" }

# Locate the first byte of the guard's fresh startup block.
$bytes = [IO.File]::ReadAllBytes($log)
$pat = [Text.Encoding]::UTF8.GetBytes('{"detail":"wbox-rs v' + $Version + '"')
$idx = -1
$plen = $pat.Length
$from = [int]$glenBefore
for ($i = $bytes.Length - $plen; $i -ge $from; $i--) {
  $ok = $true
  for ($k = 0; $k -lt $plen; $k++) { if ($bytes[$i + $k] -ne $pat[$k]) { $ok = $false; break } }
  if ($ok) { $idx = $i; break }
}
if ($idx -lt 0) { throw 'log_offset: startup marker not found in fresh log bytes' }
$j = $idx
while ($j -gt 0 -and $bytes[$j - 1] -ne 10) { $j-- }
$offset = $j
$checkLen = [Math]::Min(40, $bytes.Length - $offset)
$headTxt = [Text.Encoding]::UTF8.GetString($bytes, $offset, $checkLen)
Write-Output ("log_offset={0} head={1}" -f $offset, $headTxt)
if ($headTxt -notlike ('{"detail":"wbox-rs v' + $Version + '"*')) { throw 'log_offset self check failed' }

# T0 is measured here, after the guard is proven healthy, never typed by hand.
$t0 = Get-Date
$t0s = $t0.ToString('yyyy-MM-ddTHH:mm:sszzz')
$fins = $t0.AddHours($DurationHours).AddMinutes(7).ToString('yyyy-MM-ddTHH:mm:sszzz')
if ($Resume -and -not $ReportName -and $priorCtx -and $priorCtx.PSObject.Properties['report_name'] -and [string]$priorCtx.report_name) {
  $ReportName = [string]$priorCtx.report_name
}
if (-not $ReportName) { $ReportName = 'WBOX-G3-REPORT-' + $t0.ToString('yyyyMMdd') + '-24h.md' }
$origStarted = $t0.ToString('o')
$segments = @()
if ($Resume) {
  if (-not [string]::IsNullOrWhiteSpace([string]$priorCtx.started)) { $origStarted = [string]$priorCtx.started }
  if ($null -ne $priorCtx.PSObject.Properties['segments'] -and $priorCtx.segments) {
    $segments = @($priorCtx.segments)
  } elseif (-not [string]::IsNullOrWhiteSpace([string]$priorCtx.started)) {
    # Older contexts predate segments[]: reconstruct the first segment.
    $segments = @([pscustomobject]@{ segment=1; started=[string]$priorCtx.started; ended=''; version=[string]$priorCtx.version; log_offset=[long]$priorCtx.log_offset; canary_pid=[int]$priorCtx.canary_pid })
  }
  if ($segments.Count -gt 0) {
    $lastSeg = $segments[$segments.Count - 1]
    if (-not $lastSeg.PSObject.Properties['ended'] -or [string]::IsNullOrEmpty([string]$lastSeg.ended)) {
      $lastSeg | Add-Member -NotePropertyName ended -NotePropertyValue $t0.ToString('o') -Force
    }
  }
  if ($lastSampleTime -and $t0 -le $lastSampleTime) { throw "RESUME_PRECHECK_FAILED segment T0 is not after the last sample: last=$($lastSampleTime.ToString('o')) t0=$($t0.ToString('o'))" }
}
$segNo = $segments.Count + 1
$segments += [pscustomobject]@{ segment=$segNo; started=$t0.ToString('o'); ended=''; version=$Version; log_offset=$offset; canary_pid=$canaryPid }
Write-Output ("T0={0}" -f $t0.ToString('o'))
Write-Output ("T0_xml={0}" -f $t0s)
Write-Output ("FIN_xml={0}" -f $fins)
Write-Output ("REPORT={0}" -f $ReportName)
Write-Output ("SEGMENT n={0} resumed={1}" -f $segNo, [bool]$Resume)

$canaryExe = Join-Path $Root 'bin\current\wbox-rs.exe'
$boot = (Get-CimInstance Win32_OperatingSystem -ErrorAction Stop).LastBootUpTime.ToString('o')
$ctx = [ordered]@{
  mode = 'real'; version = $Version; root = $Root; stop_root = $Project;
  task = $guardTask; baseline_task = 'WBOX-RS-TEST'; observer_task = $obsTask; finalizer_task = $finTask;
  report_name = $ReportName; duration_hours = $DurationHours; interval_minutes = $IntervalMinutes; samples = $Samples;
  boot = $boot; log = $log; pipe = '\\.\pipe\wbox-rs-beat'; log_offset = $offset;
  started = $origStarted; segments = $segments; baseline_pid = 0; canary_pid = $canaryPid; canary_exe = $canaryExe;
  canary_task = [ordered]@{
    name = $guardTask; state = 'Running'; execute = $canaryExe;
    arguments = 'run'; working_directory = $Root
  };
  guard_process_path = $procExe; task_before = @()
}
$json = $ctx | ConvertTo-Json -Depth 8
[IO.File]::WriteAllText((Join-Path $Work 'p8-context.json'), $json, (New-Object Text.UTF8Encoding($false)))
Write-Output ("context written canary_pid={0} offset={1}" -f $canaryPid, $offset)

# G3OBS: work dir + version + start boundary + enabled (fresh window or -Resume continuation).
$xo = Export-ScheduledTask -TaskName $obsTask -TaskPath '\'
$xo = [regex]::Replace($xo, '-Work [^ <]+', "-Work $Work")
$xo = [regex]::Replace($xo, '-Version [0-9.]+', "-Version $Version")
if ($Resume) {
  if ($xo -notmatch '<Arguments>[^<]*\s-Resume(\s|</Arguments>)') {
    $xo = [regex]::Replace($xo, '(<Arguments>[^<]*)</Arguments>', '$1 -Resume</Arguments>')
  }
} else {
  $xo = $xo.Replace(' -Resume', '')
}
# P21/C0: powershell.exe must run hidden so the observer never steals focus.
if ($xo -notmatch '<Arguments>[^<]*-WindowStyle\s+Hidden') {
  if ($xo -notmatch '<Arguments>[^<]*-ExecutionPolicy\s+Bypass\s+-File') { throw 'G3OBS xml: cannot place -WindowStyle Hidden before -File' }
  $xo = [regex]::Replace($xo, '(<Arguments>[^<]*?-ExecutionPolicy\s+Bypass)(\s+-File)', '$1 -WindowStyle Hidden$2')
}
$xo = [regex]::Replace($xo, '<StartBoundary>[^<]*</StartBoundary>', "<StartBoundary>$t0s</StartBoundary>")
$xo = $xo.Replace('<Enabled>false</Enabled>', '<Enabled>true</Enabled>')
if ($xo -notmatch [regex]::Escape($Work) -or $xo -notmatch [regex]::Escape($t0s) -or $xo -notmatch ('-Version ' + [regex]::Escape($Version))) { throw 'G3OBS xml check failed' }
if ($xo -notmatch '<Arguments>[^<]*-WindowStyle\s+Hidden') { throw 'G3OBS xml missing -WindowStyle Hidden' }
if ($Resume) {
  if ($xo -notmatch '<Arguments>[^<]*\s-Resume(\s|</Arguments>)') { throw 'G3OBS xml missing -Resume' }
} else {
  if ($xo -match '<Arguments>[^<]*\s-Resume(\s|</Arguments>)') { throw 'G3OBS xml still has -Resume' }
}
Register-ScheduledTask -TaskName $obsTask -TaskPath '\' -Xml $xo -Force | Out-Null
Write-Output 'G3OBS re-registered'

# G3FIN: one-shot at window end + 7 min, report name unique to this window.
$xf = Export-ScheduledTask -TaskName $finTask -TaskPath '\'
$newFinArgs = "-NoProfile -ExecutionPolicy Bypass -File $Project\tools\window-finalize.ps1 -Work $Work -Version $Version -ReportName $ReportName"
if ($Resume) { $newFinArgs += ' -Accumulate' }
$xf = [regex]::Replace($xf, '-NoProfile -ExecutionPolicy Bypass -File [^<]*window-finalize\.ps1[^<]*', $newFinArgs)
$xf = [regex]::Replace($xf, '<StartBoundary>[^<]*</StartBoundary>', "<StartBoundary>$fins</StartBoundary>")
$xf = $xf.Replace('<Enabled>false</Enabled>', '<Enabled>true</Enabled>')
if ($xf -notmatch [regex]::Escape($Work) -or $xf -notmatch [regex]::Escape($fins) -or $xf -notmatch [regex]::Escape($ReportName)) { throw 'G3FIN xml check failed' }
Register-ScheduledTask -TaskName $finTask -TaskPath '\' -Xml $xf -Force | Out-Null
Write-Output 'G3FIN re-registered'

$o = Get-ScheduledTask -TaskName $obsTask -TaskPath '\'
$f = Get-ScheduledTask -TaskName $finTask -TaskPath '\'
Write-Output ("G3OBS state={0} args={1}" -f $o.State, $o.Actions[0].Arguments)
Write-Output ("G3FIN state={0} args={1}" -f $f.State, $f.Actions[0].Arguments)

# Count SELFCHECK lines currently in the transcript (if any), then start observer.
$selfBefore = 0
if (Test-Path -LiteralPath $transcript) {
  $selfBefore = @((Read-TranscriptLines $transcript) | Where-Object { $_ -match '^SELFCHECK ' }).Count
}
Start-ScheduledTask -TaskName $obsTask -TaskPath '\'
Start-Sleep -Seconds 5
Write-Output ("STARTED G3OBS state={0}" -f (Get-ScheduledTask -TaskName $obsTask -TaskPath '\').State)

# Hard precondition: the driver transcript's first SELFCHECK business line must
# be clean. Do not let a DIRTY/missing selfcheck start a window.
$selfLine = ''
$selfDeadline = (Get-Date).AddSeconds(25)
while ((Get-Date) -lt $selfDeadline) {
  if (Test-Path -LiteralPath $transcript) {
    $selfs = @((Read-TranscriptLines $transcript) | Where-Object { $_ -match '^SELFCHECK ' })
    if ($selfs.Count -gt $selfBefore) {
      $selfLine = [string]$selfs[$selfs.Count - 1]
      break
    }
  }
  Start-Sleep -Milliseconds 500
}
if (-not $selfLine) {
  try { Stop-ScheduledTask -TaskName $obsTask -TaskPath '\' -ErrorAction SilentlyContinue } catch { }
  throw "OBSERVER_SELFCHECK_MISSING transcript=$transcript"
}
Write-Output ("SELFCHECK_VERIFIED {0}" -f $selfLine)
if ($selfLine -notmatch '^SELFCHECK clean .*sandbox_dll=absent') {
  try { Stop-ScheduledTask -TaskName $obsTask -TaskPath '\' -ErrorAction SilentlyContinue } catch { }
  throw "OBSERVER_SELFCHECK_NOT_CLEAN line=$selfLine"
}

Write-Output ("NRUN=T0={0} FIN={1}" -f $t0.ToString('o'), $fins)
