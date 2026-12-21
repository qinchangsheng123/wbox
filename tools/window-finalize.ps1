# WBOX-RS P11 unattended G3 window finalizer. PS 5.1, ASCII-only.
# Registered as one-shot task WBOX-RS-G3FIN (2026-12-12 18:45, after the 24h
# window that ends ~18:38). Steps: wait for natural completion -> stats from
# samples.jsonl -> human report -> QUIESCE observer (P13-1: disable G3OBS,
# wait natural exit <= 10 min) -> restore-task-only -> G3OBS disposition per
# verdict -> overwrite review files.
# -DryRun: analysis + action preview only. No waiting, no task ops, no writes
# outside the work dir (dry-run report goes to finalize-dryrun-report.md).
# Chinese prose lives in template files (tools/g3-report-template.md,
# tools/review-request-p11-template.md) to avoid the GBK mojibake trap.

param(
  [switch]$DryRun,
  [switch]$SelfTest,
  # P21/C6: accumulated-window verdict. GAP is counted, not fatal:
  # valid >= MinValidSamples and red=0 -> GREEN_ACCUM, otherwise
  # INCOMPLETE_ACCUM; any red or stop.flag -> RED. Without this switch the
  # default P10/P11 verdict and output stay byte-for-byte unchanged.
  [switch]$Accumulate,
  [datetime]$Now = [datetime]::MinValue,
  # P13-1 self-test injection: simulate G3OBS task state for quiesce drills.
  # '' = use real state (read-only). 'Stuck' = Running forever despite Disable.
  [ValidateSet('', 'Running', 'Ready', 'Disabled', 'Stuck', 'ABSENT')]
  [string]$SimObs = '',
  [string]$Project = 'C:\wbox-rs',
  [string]$Root = 'C:\wbox-rs-install',
  [string]$Work = 'C:\wbox-rs\target\p10-g3-work',
  [string]$Version = '0.9.14',
  [int]$ExpectedSamples = 145,
  [int]$MinValidSamples = 144,
  [int]$WaitTimeoutMin = 180,
  [int]$StallStopMin = 40,
  # P16: report file name so a new window never overwrites an older window's
  # report. Default keeps the P10 name for backwards compatibility.
  [string]$ReportName = 'WBOX-G3-REPORT-20261212.md'
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))

# P12-1 injectable clock for self-tests of the wait branches. When -Now is given
# (or -SelfTest is on) the wait loop advances a virtual clock instead of sleeping.
# Production (G3FIN) passes neither -> real Get-Date + real sleeps, unchanged.
$script:ClockNow = if ($Now -ne [datetime]::MinValue) { $Now } else { $null }
function Get-Clock() {
  if ($null -ne $script:ClockNow) { return $script:ClockNow }
  return Get-Date
}
function Tick-Clock([int]$minutes) {
  if ($null -ne $script:ClockNow) { $script:ClockNow = $script:ClockNow.AddMinutes($minutes) }
}

# P13-1 quiesce support. Real task ops only in production mode (neither
# -DryRun nor -SelfTest). G3OBS's 15-min repetition trigger can re-launch
# sampling during the restore wait (OBSERVER_STILL_RUNNING forever), so the
# sequence is: Disable -> wait natural exit (max 10 min) -> restore ->
# post-restore disposition per report verdict.
$script:RealOps = (-not $DryRun) -and (-not $SelfTest)
function Get-ObsTaskState() {
  if ($SelfTest -and $SimObs -ne '') { return $SimObs }
  $t = Get-ScheduledTask -TaskName $ObserveTask -TaskPath '\' -ErrorAction SilentlyContinue
  if (-not $t) { return 'ABSENT' }
  return $t.State.ToString()
}
function Test-ObsRunning([string]$st) { return ($st -eq 'Running' -or $st -eq 'Stuck') }
function Invoke-Quiesce() {
  # NOTE: console lines use Write-Host so they never pollute the pipeline;
  # the caller does `$q = Invoke-Quiesce` and relies on $q.ok being a clean bool.
  $st = Get-ObsTaskState
  Write-Host "QUIESCE state_before=$st"
  if ($st -eq 'ABSENT') { return @{ ok = $true; note = 'obs absent, nothing to quiesce' } }
  if ($st -ne 'Disabled') {
    if ($script:RealOps) {
      Disable-ScheduledTask -TaskName $ObserveTask -TaskPath '\' | Out-Null
      Write-Host "QUIESCE $ObserveTask disabled (repetition trigger can no longer relaunch it)"
    } else {
      Write-Host "QUIESCE preview: would Disable-ScheduledTask $ObserveTask"
    }
  } else {
    Write-Host "QUIESCE already disabled"
  }
  $deadline = (Get-Clock).AddMinutes(10)
  while ($true) {
    $st = Get-ObsTaskState
    if ($SelfTest -and $SimObs -eq 'Running') {
      # simulated instance exits naturally after 2 virtual minutes
      $script:SimQuiesceTicks = [int]$script:SimQuiesceTicks + 1
      if ($script:SimQuiesceTicks -ge 2) { $st = 'Ready'; Write-Host "QUIESCE selftest: simulated natural exit" }
    }
    if (-not (Test-ObsRunning $st)) { return @{ ok = $true; note = "obs settled to $st" } }
    if ($DryRun) { return @{ ok = $true; note = 'preview: obs Running, would wait natural exit (max 10 min) before restore' } }
    if ($SelfTest -and $null -eq $script:ClockNow) {
      return @{ ok = $true; note = 'selftest without -Now: cannot simulate wait; treated as settled (preview only)' }
    }
    if ((Get-Clock) -ge $deadline) {
      return @{ ok = $false; note = "obs still Running after 10 min despite Disable" }
    }
    if ($null -ne $script:ClockNow) { Tick-Clock 1 } else { Start-Sleep -Seconds 20 }
  }
}
$SampleFile = Join-Path $Work 'samples.jsonl'
$ContextFile = Join-Path $Work 'p8-context.json'
$ReportFile = Join-Path $Project $ReportName
$ReportTemplate = Join-Path $Project 'tools\g3-report-template.md'
$ReviewTemplate = Join-Path $Project 'tools\review-request-p11-template.md'
$ReviewRequestFile = Join-Path $Project 'REVIEW-REQUEST.md'
$ReviewStatusFile = Join-Path $Project 'REVIEW-STATUS.txt'
$RestoreOutputFile = Join-Path $Work 'finalize-restore-output.txt'
$Drill = Join-Path $Project 'tools\installer-drill.ps1'
$BackupRoot = 'C:\wbox-backup\wbox-rs-p8-canary-20261210-223038'
$ObserveTask = 'WBOX-RS-G3OBS'
$GuardTask = 'WBOX-RS-G3'

function Write-Utf8NoBom([string]$p, [string]$text) {
  [System.IO.File]::WriteAllText($p, $text, (New-Object System.Text.UTF8Encoding($false)))
}
function Read-Utf8([string]$p) {
  return [System.IO.File]::ReadAllText($p, [System.Text.Encoding]::UTF8)
}

# --- stats -------------------------------------------------------------------
function Get-Stats() {
  $s = [pscustomobject]@{
    valid = 0; green = 0; red = 0; gaps = 0; malformed = 0
    invalid_samples = 0; invalid_rows = @()
    red_rows = @(); gap_rows = @()
    first = ''; last = ''
    pid_history = ''; pid_transitions = ''
    plugin_min = 999; ping_fails = 0; failfast_max = 0; hud_mismatch = 0
    stop_flag = $false
  }
  if (-not (Test-Path -LiteralPath $SampleFile)) { return $s }
  $lines = [System.IO.File]::ReadAllLines($SampleFile, [System.Text.Encoding]::UTF8)
  $pidSeq = @()   # array of @{ pid=..; idx=..; t=.. } in sample order
  foreach ($line in $lines) {
    if (-not $line.Trim()) { continue }
    $r = $null
    try { $r = $line | ConvertFrom-Json } catch { $s.malformed++; continue }
    if ($r.kind -eq 'GAP') {
      $s.gaps++
      $reason = if ($r.reason) { $r.reason } else { 'UNKNOWN' }
      $pids = ''
      if ($null -ne $r.PSObject.Properties['pid_from'] -and $null -ne $r.PSObject.Properties['pid_to']) {
        $pids = " pid $($r.pid_from) -> $($r.pid_to)"
      }
      $s.gap_rows += ("t={0} reason={1}{2}" -f $r.sample_time, $reason, $pids)
      continue
    }
    if ($r.kind -ne 'SAMPLE') { continue }
    $s.valid++
    $canary = ''
    if ($null -ne $r.PSObject.Properties['canary_sandbox_dll']) { $canary = [string]$r.canary_sandbox_dll }
    if ($canary.Trim() -ne '') {
      $s.invalid_samples++
      $s.invalid_rows += ("t={0} idx={1} canary={2}" -f $r.sample_time, $r.index, $canary)
    }
    if ($s.first -eq '') { $s.first = $r.sample_time }
    $s.last = $r.sample_time
    if ($r.verdict -eq 'GREEN') { $s.green++ }
    elseif ($r.verdict -eq 'RED') {
      $s.red++
      $rr = if ($r.red_reasons) { ($r.red_reasons -join ',') } else { '?' }
      $s.red_rows += ("t={0} idx={1} reasons={2}" -f $r.sample_time, $r.index, $rr)
    }
    if ($r.plugins_got -lt $s.plugin_min) { $s.plugin_min = $r.plugins_got }
    if ($r.beat_reply_raw -notmatch 'pong') { $s.ping_fails++ }
    if ($r.failfast_count -gt $s.failfast_max) { $s.failfast_max = $r.failfast_count }
    $hudBad = ($r.hud_got -ne $r.hud_expected)
    if ($null -ne $r.PSObject.Properties['hud_expected_height'] -and [int]$r.hud_expected_height -gt 0) {
      $gh = 0
      if ([string]$r.hud_got -match '^(\d+)x(\d+)$') { $gh = [int]$Matches[2] }
      if ($gh -ne [int]$r.hud_expected_height) { $hudBad = $true }
      if ($null -ne $r.PSObject.Properties['hud_dpi_log'] -and $null -ne $r.PSObject.Properties['hud_expected_dpi'] -and [int]$r.hud_expected_dpi -gt 0 -and [int]$r.hud_dpi_log -ne [int]$r.hud_expected_dpi) { $hudBad = $true }
    }
    if ($hudBad) { $s.hud_mismatch++ }
    $pidSeq += ,@{ pid = [int]$r.pid; idx = [int]$r.index; t = [string]$r.sample_time }
  }
  # pid history: group consecutive identical pids
  $parts = @()
  $i = 0
  while ($i -lt $pidSeq.Count) {
    $j = $i
    while ($j + 1 -lt $pidSeq.Count -and $pidSeq[$j + 1].pid -eq $pidSeq[$i].pid) { $j++ }
    $parts += ("pid={0} samples {1}-{2} ({3} .. {4})" -f $pidSeq[$i].pid, $pidSeq[$i].idx, $pidSeq[$j].idx, $pidSeq[$i].t, $pidSeq[$j].t)
    $i = $j + 1
  }
  $s.pid_history = if ($parts.Count -gt 0) { $parts -join '; ' } else { 'NO_SAMPLES' }
  $s.stop_flag = Test-Path -LiteralPath (Join-Path $Root 'stop.flag')
  return $s
}

function Get-Verdict($s) {
  # P10/P11 criteria: >= MinValidSamples valid AND zero red -> GREEN;
  # any GAP -> INCOMPLETE (never GREEN); any red or stop.flag -> RED.
  # P21/C6 -Accumulate: GAP is counted, not fatal; valid is sample rows minus
  # canary-contaminated samples; malformed rows are invalid. Output verdicts
  # are GREEN_ACCUM / INCOMPLETE_ACCUM / RED. Default path is unchanged.
  $basis = ''
  $v = 'GREEN'
  $invalidTotal = [int]$s.malformed + [int]$s.invalid_samples
  $validEff = [int]$s.valid - [int]$s.invalid_samples
  if ($Accumulate) {
    if ($s.red -gt 0 -or $s.stop_flag) {
      $v = 'RED'
      $basis = "red_samples=$($s.red)" + $(if ($s.stop_flag) { ' stop_flag_present_in_root' }) + ' reasons: ' + ($(if ($s.red_rows.Count -gt 0) { $s.red_rows -join ' | ' } else { 'protective stop without red sample row' })) + " valid=$validEff invalid=$invalidTotal gap=$($s.gaps) red=$($s.red)"
    } elseif ($validEff -lt $MinValidSamples) {
      $v = 'INCOMPLETE_ACCUM'
      $basis = "valid=$validEff < min_required=$MinValidSamples invalid=$invalidTotal gap=$($s.gaps) red=$($s.red)"
    } else {
      $v = 'GREEN_ACCUM'
      $basis = "valid=$validEff >= $MinValidSamples invalid=$invalidTotal gap=$($s.gaps) red=$($s.red) (GAP counted, not fatal)"
    }
    return @{ verdict = $v; basis = $basis }
  }
  if ($s.red -gt 0 -or $s.stop_flag) {
    $v = 'RED'
    $basis = "red_samples=$($s.red)" + $(if ($s.stop_flag) { ' stop_flag_present_in_root' }) + ' reasons: ' + ($(if ($s.red_rows.Count -gt 0) { $s.red_rows -join ' | ' } else { 'protective stop without red sample row' }))
  } elseif ($s.valid -lt $MinValidSamples) {
    $v = 'INCOMPLETE'
    $basis = "valid=$($s.valid) < min_required=$MinValidSamples gaps=$($s.gaps)"
  } elseif ($s.gaps -gt 0) {
    $v = 'INCOMPLETE'
    $basis = "gaps=$($s.gaps) (any GAP yields INCOMPLETE, never GREEN)"
  } else {
    $basis = "valid=$($s.valid) >= $MinValidSamples, gaps=0, reds=0"
  }
  return @{ verdict = $v; basis = $basis }
}

# --- wait for natural completion ----------------------------------------------
$waitNote = if ($DryRun) { 'dryrun_skipped' } else { 'selftest_skipped' }
if (-not $DryRun) {
  $startNow = Get-Clock
  $deadline = $startNow.AddMinutes($WaitTimeoutMin)
  $stallSince = $startNow
  $lastValid = -1
  "WAIT window completion: expected=$ExpectedSamples clock=$(if ($null -ne $script:ClockNow) { 'INJECTED ' + $script:ClockNow.ToString('o') } else { 'real' })"
  while ($true) {
    $st = Get-Stats
    if ($st.valid -ge $ExpectedSamples) { $waitNote = "complete valid=$($st.valid)"; break }
    if ($st.valid -ne $lastValid) { $lastValid = $st.valid; $stallSince = Get-Clock }
    if ($st.stop_flag -and ((Get-Clock) - $stallSince).TotalMinutes -gt $StallStopMin) {
      $waitNote = "red_protective_stop_detected valid=$($st.valid) (stalled $($StallStopMin)min with stop.flag)"
      break
    }
    if ((Get-Clock) -gt $deadline) {
      $waitNote = "timeout valid=$($st.valid) after $($WaitTimeoutMin)min"
      break
    }
    if ($null -ne $script:ClockNow) { Tick-Clock 1 } else { Start-Sleep -Seconds 60 }
  }
  "WAIT done: $waitNote"
} else {
  $st0 = Get-Stats
  "WAIT dryrun: current valid=$($st0.valid) gaps=$($st0.gaps) reds=$($st0.red)"
}

$stats = Get-Stats
$vd = Get-Verdict $stats
$validEff = [int]$stats.valid - [int]$stats.invalid_samples
$invalidTotal = [int]$stats.malformed + [int]$stats.invalid_samples
$validForReport = if ($Accumulate) { $validEff } else { $stats.valid }
"STATS valid=$($stats.valid)/$ExpectedSamples green=$($stats.green) red=$($stats.red) gaps=$($stats.gaps) malformed=$($stats.malformed) stop_flag=$($stats.stop_flag)"
if ($Accumulate) {
  "STATS_ACCUM valid=$validEff invalid=$invalidTotal gap=$($stats.gaps) red=$($stats.red)"
}
"VERDICT $($vd.verdict) basis=$($vd.basis)"

# --- wait observer Ready, then restore-task-only -------------------------------
$restoreStatus = 'SKIPPED_DRYRUN'
$restoreDetail = ''
$previewMode = $DryRun -or $SelfTest
if ($vd.verdict -eq 'RED') {
  # P12-1: RED = protective closeout only. No task ops, no instance start;
  # restore-task-only is left to manual review (it would start the TEST guard).
  $restoreStatus = 'SKIPPED_RED_PROTECTIVE'
  $restoreDetail = 'verdict=RED: no restore-task-only, no task ops, no instance start; install root untouched; manual review required'
  if (-not $previewMode) { "RESTORE $restoreStatus $restoreDetail" } else { "RESTORE preview (RED): would skip restore entirely" }
} elseif ($previewMode) {
  # P13-1: exercise quiesce in drills too (DryRun: read-only preview;
  # SelfTest: simulated per -SimObs; no real task ops in either).
  $q = Invoke-Quiesce
  "QUIESCE note=$($q.note)"
  if ($q.ok) {
    $restoreDetail = "powershell -NoProfile -ExecutionPolicy Bypass -File `"$Drill`" -Action restore-task-only -Mode real -Root `"$Root`" -StopRoot `"$Project`" -Task $GuardTask -ObserveTask $ObserveTask -Work `"$Work`" -BackupRoot `"$BackupRoot`" -Version $Version"
  } else {
    $restoreStatus = 'QUIESCE_TIMEOUT'
    $restoreDetail = 'QUIESCE_TIMEOUT (preview): would skip restore (zero destructive), G3OBS left Disabled; manual review required'
  }
  "RESTORE preview: OBS state=$(if ($SelfTest -and $SimObs -ne '') { $SimObs } else { Get-ObsTaskState })"
  "RESTORE preview cmd: $restoreDetail"
  # P13-1 disposition preview (production logic runs the real thing below)
  $obsNow = Get-ObsTaskState
  if ($obsNow -eq 'ABSENT') { "OBS_DISPOSITION preview: already unregistered by restore" }
  elseif ($vd.verdict -eq 'GREEN' -and $q.ok) { "OBS_DISPOSITION preview: would Enable $ObserveTask (verdict GREEN)" }
  else { "OBS_DISPOSITION preview: would keep $ObserveTask Disabled (verdict $($vd.verdict), quiesce_ok=$($q.ok))" }
} else {
  # P13-1: quiesce before restore (see Invoke-Quiesce header).
  $q = Invoke-Quiesce
  if (-not $q.ok) {
    $restoreStatus = 'FAIL'
    $restoreDetail = 'QUIESCE_TIMEOUT: ' + $q.note + '; restore skipped (zero destructive), G3OBS left Disabled; manual review required'
    "RESTORE $restoreStatus"
  } else {
  "QUIESCE ok: $($q.note)"
  $attempt = 0
  while ($attempt -lt 3) {
    $attempt++
    $argline = "-NoProfile -ExecutionPolicy Bypass -File `"$Drill`" -Action restore-task-only -Mode real" +
      " -Root `"$Root`" -StopRoot `"$Project`" -Task $GuardTask -ObserveTask $ObserveTask" +
      " -Work `"$Work`" -BackupRoot `"$BackupRoot`" -Version $Version"
    "RESTORE attempt=$attempt cmd=$argline"
    $out = @(& powershell $argline 2>&1 | ForEach-Object { $_.ToString() })
    Write-Utf8NoBom $RestoreOutputFile ($out -join "`r`n")
    $crit = @($out | Where-Object { $_ -match 'CRITERIA\[restore-task-only\]' })
    if ($out -match 'OBSERVER_STILL_RUNNING') {
      "RESTORE refused (observer running), retry in 5 min"
      Start-Sleep -Minutes 5
      continue
    }
    if ($crit.Count -gt 0 -and $crit[$crit.Count - 1] -match 'result=PASS') {
      $restoreStatus = 'PASS'
      $restoreDetail = $crit[$crit.Count - 1]
    } else {
      $restoreStatus = 'FAIL'
      $restoreDetail = if ($crit.Count -gt 0) { $crit[$crit.Count - 1] } else { 'no CRITERIA line; see output file' }
    }
    break
  }
  if ($restoreStatus -eq 'SKIPPED_DRYRUN') { $restoreStatus = 'FAIL'; $restoreDetail = 'exhausted retries (observer kept running)' }
  "RESTORE $restoreStatus $restoreDetail"
  }
  # P13-1: post-restore G3OBS disposition per report verdict. If restore
  # unregistered it, nothing to do; otherwise GREEN -> re-enable (Ready),
  # anything else -> keep Disabled so no sampling resumes against TEST.
  $obsNow = Get-ObsTaskState
  if ($obsNow -eq 'ABSENT') {
    "OBS_DISPOSITION already unregistered by restore-task-only"
  } elseif ($vd.verdict -eq 'GREEN' -and $q.ok) {
    if ($script:RealOps) {
      Enable-ScheduledTask -TaskName $ObserveTask -TaskPath '\' | Out-Null
      "OBS_DISPOSITION $ObserveTask re-enabled (verdict GREEN)"
    } else {
      "OBS_DISPOSITION preview: would Enable $ObserveTask (verdict GREEN)"
    }
  } else {
    "OBS_DISPOSITION $ObserveTask kept Disabled (verdict $($vd.verdict))"
  }
}

# --- report -------------------------------------------------------------------
$nowStr = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
$t0Text = ''
if (Test-Path -LiteralPath $ContextFile) {
  try { $ctxObj = (Read-Utf8 $ContextFile) | ConvertFrom-Json; $t0Text = [string]$ctxObj.started } catch { }
}
$gapTable = if ($stats.gap_rows.Count -gt 0) { ($stats.gap_rows | ForEach-Object { "- $_" }) -join "`n" } else { '- (none)' }
$redTable = if ($stats.red_rows.Count -gt 0) { ($stats.red_rows | ForEach-Object { "- $_" }) -join "`n" } else { '- (none)' }
$restoreBlock = "STATUS: $restoreStatus`nDETAIL: $restoreDetail`nOUTPUT: $RestoreOutputFile"
if ($DryRun) { $restoreBlock = "STATUS: SKIPPED (dry-run)`nWOULD RUN: $restoreDetail" }
if ($SelfTest) { $restoreBlock = "STATUS: SKIPPED (self-test)`nWOULD HAPPEN: $restoreDetail" }

$rep = Read-Utf8 $ReportTemplate
$rep = $rep.Replace('{{GEN_TIME}}', $nowStr)
$rep = $rep.Replace('{{VERDICT}}', $vd.verdict)
$rep = $rep.Replace('{{BASIS}}', $vd.basis)
$rep = $rep.Replace('{{SAMPLES_EXPECTED}}', [string]$ExpectedSamples)
$rep = $rep.Replace('{{SAMPLES_VALID}}', [string]$validForReport)
$rep = $rep.Replace('{{SAMPLES_GREEN}}', [string]$stats.green)
$rep = $rep.Replace('{{SAMPLES_RED}}', [string]$stats.red)
$rep = $rep.Replace('{{GAP_COUNT}}', [string]$stats.gaps)
$rep = $rep.Replace('{{MALFORMED}}', [string]$stats.malformed)
$rep = $rep.Replace('{{GAP_TABLE}}', $gapTable)
$rep = $rep.Replace('{{RED_TABLE}}', $redTable)
$rep = $rep.Replace('{{FIRST_SAMPLE}}', $stats.first)
$rep = $rep.Replace('{{LAST_SAMPLE}}', $stats.last)
$rep = $rep.Replace('{{PID_HISTORY}}', $stats.pid_history)
$rep = $rep.Replace('{{PLUGIN_MIN}}', [string]$stats.plugin_min)
$rep = $rep.Replace('{{PING_FAILS}}', [string]$stats.ping_fails)
$rep = $rep.Replace('{{FAILFAST_MAX}}', [string]$stats.failfast_max)
$rep = $rep.Replace('{{HUD_MISMATCH}}', [string]$stats.hud_mismatch)
$rep = $rep.Replace('{{STOP_FLAG}}', [string]$stats.stop_flag)
$rep = $rep.Replace('{{RESTORE_BLOCK}}', $restoreBlock)
$rep = $rep.Replace('{{WAIT_NOTE}}', $waitNote)
$rep = $rep.Replace('{{VERSION}}', $Version)
$rep = $rep.Replace('{{WORK}}', $Work)
$rep = $rep.Replace('{{T0}}', $t0Text)

if ($DryRun) {
  $outReport = Join-Path $Work 'finalize-dryrun-report.md'
} elseif ($SelfTest) {
  $outReport = Join-Path $Work 'finalize-selftest-report.md'
} else {
  $outReport = $ReportFile
}
Write-Utf8NoBom $outReport $rep
"REPORT written $outReport"

# --- review files ---------------------------------------------------------------
$rev = Read-Utf8 $ReviewTemplate
$rev = $rev.Replace('{{GEN_TIME}}', $nowStr)
$rev = $rev.Replace('{{VERDICT}}', $vd.verdict)
$rev = $rev.Replace('{{SAMPLES_VALID}}', [string]$validForReport)
$rev = $rev.Replace('{{SAMPLES_EXPECTED}}', [string]$ExpectedSamples)
$rev = $rev.Replace('{{GAP_COUNT}}', [string]$stats.gaps)
$rev = $rev.Replace('{{SAMPLES_RED}}', [string]$stats.red)
$rev = $rev.Replace('{{RESTORE_STATUS}}', $restoreStatus)
$rev = $rev.Replace('{{REPORT_PATH}}', $outReport)
$rev = $rev.Replace('{{VERSION}}', $Version)
$rev = $rev.Replace('{{WAIT_NOTE}}', $waitNote)
$rev = $rev.Replace('{{WORK}}', $Work)

if ($Accumulate) {
  $statusLine = "pending-review $nowStr v$Version G3-window-closed window=$(Split-Path -Leaf $Work) verdict=$($vd.verdict) valid=$validForReport invalid=$invalidTotal gaps=$($stats.gaps) reds=$($stats.red); restore=$restoreStatus; report=$(Split-Path -Leaf $outReport)"
} else {
  $statusLine = "pending-review $nowStr v$Version G3-window-closed window=$(Split-Path -Leaf $Work) verdict=$($vd.verdict) valid=$($stats.valid)/$ExpectedSamples gaps=$($stats.gaps) reds=$($stats.red); restore=$restoreStatus; report=$(Split-Path -Leaf $outReport)"
}

if ($DryRun) {
  "DRYRUN review-request target=$ReviewRequestFile (not written), content:"
  $rev -split "`n" | Select-Object -First 40 | ForEach-Object { "DRYRUN| $_" }
  "DRYRUN review-status target=$ReviewStatusFile (not written), content:"
  "DRYRUN| $statusLine"
} elseif ($SelfTest) {
  "SELFTEST review-request target=$ReviewRequestFile (not written), status-line would be:"
  "SELFTEST| $statusLine"
} else {
  Write-Utf8NoBom $ReviewRequestFile $rev
  Write-Utf8NoBom $ReviewStatusFile $statusLine
  "REVIEW overwritten: $ReviewRequestFile / $ReviewStatusFile"
}

if ($Accumulate) {
  "FINALIZE_RESULT verdict=$($vd.verdict) valid=$validForReport invalid=$invalidTotal gaps=$($stats.gaps) reds=$($stats.red) restore=$restoreStatus report=$outReport"
} else {
  "FINALIZE_RESULT verdict=$($vd.verdict) valid=$($stats.valid) gaps=$($stats.gaps) reds=$($stats.red) restore=$restoreStatus report=$outReport"
}
