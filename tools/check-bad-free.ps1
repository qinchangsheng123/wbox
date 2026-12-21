# check-bad-free.ps1 -- static guard against "free a kernel handle" misuse.
# PS 5.1, ASCII-only (no BOM / no CJK: GBK codepage would corrupt it).
#
# Why: v0.9.14 and earlier did `LocalFree(Some(HLOCAL(token.0)))` on a handle
# returned by OpenProcessToken. LocalFree is an allocator API; feeding it a
# kernel handle neither closes the handle nor frees anything, it corrupts the
# process heap. The next heap allocation then raises STATUS_HEAP_CORRUPTION
# (0xC0000374) during ntdll heap validation. 17/17 cold-start crashes landed in
# the 1-3 ms window right after that call (P15 root cause, A-level).
#
# Rules (each hit is a FAIL):
#   R1 LocalFree( ... )                 allocator API; no legitimate use here
#   R2 HLOCAL(<handle-ish expr>)        handle value cast into an HLOCAL
#   R3 CloseHandle(<HLOCAL ...)         reverse misuse: closing an alloc block
#   R4 HeapFree(..., <handle-ish>)      same class, different free API
#
# Exemptions:
#   - comment lines (first non-space chars are //, ///, *, /*, --)
#   - lines carrying the marker  ALLOW-BADFREE:  plus a reason
#
# Exit code: 0 = PASS (no findings), 1 = FAIL.
# Last line is machine-readable:
#   CRITERIA[check-bad-free] result=PASS|FAIL findings=N files=M

param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Out = ''
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))

$buildDir = (Join-Path $Project 'target')
$scanRoots = @((Join-Path $Project 'src'), (Join-Path $Project 'crates'))
$files = @()
foreach ($r in $scanRoots) {
  if (Test-Path -LiteralPath $r) {
    $files += Get-ChildItem -LiteralPath $r -Recurse -File -Filter '*.rs' -ErrorAction SilentlyContinue |
      Where-Object { -not $_.FullName.StartsWith($buildDir, [System.StringComparison]::OrdinalIgnoreCase) }
  }
}

# handle-ish expression: token, handle, h, hSome, x.0 (raw handle field)
$handleExpr = '(token|handle|h|\w*handle\w*|h_\w+|[\w\.]+\.0)'

$rules = @(
  @{ Id = 'R1'; Re = 'LocalFree\s*\(';                                   Why = 'allocator API used as handle close' },
  @{ Id = 'R2'; Re = ('HLOCAL\s*\(\s*' + $handleExpr + '\s*\)');         Why = 'handle value cast to HLOCAL' },
  @{ Id = 'R3'; Re = 'CloseHandle\s*\(\s*HLOCAL';                        Why = 'alloc block passed to CloseHandle' },
  @{ Id = 'R4'; Re = ('HeapFree\s*\(\s*[A-Za-z_][\w:]*\s*\([^)]*\)\s*,\s*\d+\s*,\s*' + $handleExpr + '\s*\)'); Why = 'free API fed a handle' },
  @{ Id = 'R5'; Re = ('HeapFree\s*\(\s*\w+\s*,\s*\d+\s*,\s*' + $handleExpr + '\s*\)'); Why = 'free API fed a handle' }
)

$findings = New-Object System.Collections.ArrayList

foreach ($f in $files) {
  $text = [System.IO.File]::ReadAllText($f.FullName)
  $lines = $text -split "`r?`n"
  for ($i = 0; $i -lt $lines.Count; $i++) {
    $line = $lines[$i]
    $t = $line.Trim()
    if ($t -eq '') { continue }
    if ($t.StartsWith('//') -or $t.StartsWith('*') -or $t.StartsWith('/*') -or $t.StartsWith('--')) { continue }
    if ($line -match 'ALLOW-BADFREE:') { continue }
    foreach ($rule in $rules) {
      if ($line -match $rule.Re) {
        $rel = $f.FullName.Substring($Project.Length).TrimStart('\')
        $null = $findings.Add(("BADFREE[{0}] {1}:{2}: {3}  <-- {4}" -f $rule.Id, $rel, ($i + 1), $t, $rule.Why))
      }
    }
  }
}

# Self-proof: the guard must actually catch the historical bug text. We test the
# regex set against a synthetic line so a silently-broken rule cannot pass as
# green (a guard that never fires is not a guard).
$synthetic = 'let _ = LocalFree(Some(HLOCAL(token.0)));'
$selfCaught = $false
foreach ($rule in $rules) { if ($synthetic -match $rule.Re) { $selfCaught = $true; break } }
if (-not $selfCaught) {
  $null = $findings.Add('BADFREE[SELFTEST] rule set failed to flag the historical pattern - guard is broken')
}

$result = if ($findings.Count -eq 0) { 'PASS' } else { 'FAIL' }

$report = @()
$report += "# check-bad-free report"
$report += ("# scanned_files=" + $files.Count + " project=" + $Project)
$report += ("# generated=" + (Get-Date).ToString('yyyy-MM-dd HH:mm:ss'))
$report += ''
if ($findings.Count -eq 0) {
  $report += 'no findings'
} else {
  foreach ($x in $findings) { $report += $x }
}
$report += ''
$report += ("CRITERIA[check-bad-free] result={0} findings={1} files={2} selftest={3}" -f $result, $findings.Count, $files.Count, $selfCaught)

if ($Out -ne '') {
  [System.IO.File]::WriteAllText($Out, ($report -join "`r`n"), (New-Object System.Text.UTF8Encoding($false)))
  Write-Host ("REPORT written " + $Out)
}

foreach ($x in $findings) { Write-Host $x }
Write-Host ("CRITERIA[check-bad-free] result={0} findings={1} files={2} selftest={3}" -f $result, $findings.Count, $files.Count, $selfCaught)

if ($result -eq 'PASS') { exit 0 } else { exit 1 }
