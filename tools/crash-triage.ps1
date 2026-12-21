# WBOX-RS P13-2 one-shot crash triage. PS 5.1, ASCII-only.
# Finds the newest .dmp under a dump dir, runs minidump_probe.py (stdlib +
# system dbghelp, zero deps), tails guard_rs.log for the last startup-stage
# breadcrumb lines, and writes a one-page four-fact report:
#   1) exception code    2) faulting module + offset
#   3) approx stack      4) which startup stage it died at
# Usage: powershell -File tools\crash-triage.ps1 [-DumpDir ...] [-Out ...]
# The produced report path is printed as TRIAGE_REPORT= for the responder.

param(
  [string]$DumpDir = 'C:\wbox-rs\target\p10-repro\dumps',
  [string]$GuardLog = 'C:\wbox-rs-install\guard_rs.log',
  [string]$Probe = 'C:\wbox-rs\target\p12-dumptool\minidump_probe.py',
  [string]$Python = 'C:\Python38\python.exe',
  [string]$Out = ''
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))

function Write-Utf8NoBom([string]$p, [string]$text) {
  [System.IO.File]::WriteAllText($p, $text, (New-Object System.Text.UTF8Encoding($false)))
}

# --- 1) newest dump -----------------------------------------------------------
$dmp = Get-ChildItem -LiteralPath $DumpDir -Filter '*.dmp' -File -ErrorAction SilentlyContinue |
  Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $dmp) { throw "TRIAGE_FAIL: no .dmp found under $DumpDir" }
"TRIAGE_SOURCE dump=$($dmp.FullName) size=$($dmp.Length) crashed_at=$($dmp.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss'))"

# --- 2) probe -----------------------------------------------------------------
if (-not (Test-Path -LiteralPath $Python)) { $Python = 'python' }
$probeOut = & $Python $Probe $dmp.FullName 2>&1 | ForEach-Object { $_.ToString() }
$probeExit = $LASTEXITCODE
if ($probeExit -ne 0) { throw "TRIAGE_FAIL: minidump_probe exit=$probeExit`n$($probeOut -join "`n")" }

# --- 3) startup-stage breadcrumbs ---------------------------------------------
# guard_rs.log lines look like: "stage=N <step> ok dt=Xms" (v0.9.14 P12-3
# breadcrumbs in cmd_run early init). Everything after the last "wbox-rs v..."
# start line belongs to the crashed process run.
$stageLines = @()
$bootLine = ''
if (Test-Path -LiteralPath $GuardLog) {
  $all = [System.IO.File]::ReadAllLines($GuardLog) | Where-Object { $_.Trim() }
  for ($i = $all.Count - 1; $i -ge 0; $i--) {
    if ($all[$i] -match 'wbox-rs v\d') { $bootLine = $all[$i]; break }
  }
  $stageLines = @($all | Where-Object { $_ -match 'stage=\d' } | Select-Object -Last 8)
}
$diedAt = if ($stageLines.Count -gt 0) { $stageLines[$stageLines.Count - 1] } else { '(no stage lines: died before stage 1, or exe predates breadcrumbs)' }

# --- 4) one-page report -------------------------------------------------------
$now = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
$page = @()
$page += "# CRASH TRIAGE REPORT (auto, one page)"
$page += ""
$page += "generated: $now"
$page += "dump:      $($dmp.FullName)  ($($dmp.Length) bytes, crashed $($dmp.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss')))"
$page += "guard log: $GuardLog  (last boot: $bootLine)"
$page += ""
$page += "## 1) exception code"
$page += ($probeOut | Where-Object { $_ -match 'EXCEPTION code' } | ForEach-Object { "- $_" })
$page += ""
$page += "## 2) faulting module + offset"
$page += ($probeOut | Where-Object { $_ -match 'FAULTING_MODULE|THREAD .*RIP=' } | ForEach-Object { "- $_" })
$page += ""
$page += "## 3) approximate stack (module+range scan)"
$page += ($probeOut | Where-Object { $_ -match 'APPROX_STACK|rsp\+0x' } | ForEach-Object { "- $_" })
$page += ""
$page += "## 4) died at startup stage"
$page += "- last stage: $diedAt"
$page += "- stage trail:"
$page += ($stageLines | ForEach-Object { "  - $_" })
$page += ""
$page += "## raw probe output"
$page += ($probeOut | ForEach-Object { "    $_" })
$page += ""
$page += "## next actions"
$page += "- if fault module is wbox-rs.exe: offset + approx stack give the crash site; compare across dumps for a fixed offset (heap corruption usually varies, fixed offset = deterministic bug)"
$page += "- if died before stage 1: early-init crash (mutex/pipe/config), correlate module+offset"
$page += "- keep this dump; do not delete until 0xC0000374 is closed"
$pageText = ($page -join "`r`n")

if ($Out -eq '') {
  $Out = Join-Path (Split-Path -Parent $dmp.FullName) ("triage-" + $dmp.BaseName + ".md")
}
Write-Utf8NoBom $Out $pageText
"TRIAGE_REPORT=$Out"
"TRIAGE_RESULT ok dump=$($dmp.Name) probe_exit=$probeExit stages=$($stageLines.Count)"
