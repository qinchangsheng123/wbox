# evidence.ps1 -- P21/C3: one-command evidence bundle for R3 / code rounds.
# Runs:
#   cargo test --workspace --offline
#   tools\check-bad-free.ps1
#   tools\check-hud-expectation.ps1
#   cargo test --offline -p wbox-core --lib config_layout_frozen
# Raw stdout/stderr is written under target\evidence\<yyyyMMdd>\<Label>\
# (timestamped file names so a rerun never overwrites earlier evidence).
# The combined <stamp>-evidence.log starts with time/version/commit and ends
# with exit_code=N. ASCII only (PS 5.1 reads BOM-less scripts as ANSI).
param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Root = 'C:\wbox-rs-install',
  [string]$Label = 'R3',
  [string]$Out = ''
)

$ErrorActionPreference = 'Continue'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))
$utf8 = New-Object System.Text.UTF8Encoding($false)

if (-not (Test-Path -LiteralPath (Join-Path $Project 'Cargo.toml'))) { throw "PROJECT_INVALID $Project" }
if (-not (Test-Path -LiteralPath (Join-Path $Project 'tools\check-bad-free.ps1'))) { throw "TOOLS_MISSING $Project" }
# Refuse while an observation window is active: cargo test must never run there.
foreach ($tn in @('WBOX-RS-G3OBS', 'WBOX-RS-G3')) {
  $t = Get-ScheduledTask -TaskName $tn -TaskPath '\' -ErrorAction SilentlyContinue
  if ($t -and $t.State.ToString() -eq 'Running') { throw "PRECHECK_FAILED observation task is Running: $tn" }
}

# --- locate cargo and make the offline toolchain deterministic ----------------
$cargo = $null
$g = Get-Command cargo.exe -ErrorAction SilentlyContinue
if ($g) { $cargo = $g.Source }
if (-not $cargo) {
  $cand = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
  if (Test-Path -LiteralPath $cand) { $cargo = $cand }
}
if (-not $cargo) { throw 'CARGO_NOT_FOUND: install cargo or add it to PATH' }
$cargoDir = Split-Path -Parent $cargo
$pre = @($cargoDir)
$sc = Join-Path $env:USERPROFILE '.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
if (Test-Path -LiteralPath $sc) { $pre += $sc }
foreach ($p in @('C:\Tools\mingw64\bin', (Join-Path $Project 'tools\mingw-bin'))) {
  if (Test-Path -LiteralPath $p) { $pre += $p }
}
$env:PATH = ($pre -join ';') + ';' + $env:PATH
if (-not $env:RUSTFLAGS) {
  $linker = 'C:\Tools\mingw64\bin\x86_64-w64-mingw32-gcc.exe'
  if (Test-Path -LiteralPath $linker) { $env:RUSTFLAGS = '-C linker=' + ($linker -replace '\\', '/') }
}
$env:CARGO_TERM_COLOR = 'never'

# --- header metadata ----------------------------------------------------------
$toml = [System.IO.File]::ReadAllText((Join-Path $Project 'Cargo.toml'), [System.Text.Encoding]::UTF8)
$vm = [regex]::Match($toml, '(?m)^version\s*=\s*"([^"]+)"')
$version = if ($vm.Success) { $vm.Groups[1].Value } else { 'unknown' }

$commit = 'unavailable'
$dirty = 'unknown'
$gitCli = 'absent'
$git = Get-Command git.exe -ErrorAction SilentlyContinue
if ($git) {
  $gitCli = 'present'
  try {
    $head = @(& $git.Source -C $Project rev-parse HEAD 2>$null)
    if ($LASTEXITCODE -eq 0 -and $head.Count -gt 0 -and ([string]$head[0]).Trim() -match '^[0-9a-f]{40}$') { $commit = ([string]$head[0]).Trim() }
    $st = @(& $git.Source -C $Project status --porcelain 2>$null)
    if ($LASTEXITCODE -eq 0) { $dirty = [string]@($st | Where-Object { $_ -and $_.Trim() }).Count }
  } catch { }
}
if ($commit -eq 'unavailable') {
  $gitDir = Join-Path $Project '.git'
  if (Test-Path -LiteralPath (Join-Path $gitDir 'HEAD')) {
    try {
      $headLine = (Get-Content -LiteralPath (Join-Path $gitDir 'HEAD') -Raw).Trim()
      if ($headLine -match '^ref:\s*(.+)$') {
        $ref = $Matches[1].Trim()
        $refPath = Join-Path $gitDir ($ref -replace '/', '\')
        if (Test-Path -LiteralPath $refPath) { $commit = (Get-Content -LiteralPath $refPath -Raw).Trim() }
        elseif (Test-Path -LiteralPath (Join-Path $gitDir 'packed-refs')) {
          $pm = Select-String -LiteralPath (Join-Path $gitDir 'packed-refs') -Pattern ('^([0-9a-f]{40})\s+' + [regex]::Escape($ref) + '$') -ErrorAction SilentlyContinue | Select-Object -First 1
          if ($pm) { $commit = $pm.Matches[0].Groups[1].Value }
        }
      } elseif ($headLine -match '^[0-9a-f]{40}$') {
        $commit = $headLine
      }
    } catch { }
  }
}

# Source-tree digest: pins the exact working tree when git is absent/dirty.
$rootAbs = $Project.TrimEnd('\')
$digestFiles = New-Object System.Collections.ArrayList
foreach ($d in @('src', 'crates')) {
  $dp = Join-Path $rootAbs $d
  if (Test-Path -LiteralPath $dp) {
    foreach ($f in @(Get-ChildItem -LiteralPath $dp -Recurse -File -Filter '*.rs' -ErrorAction SilentlyContinue)) {
      if ($f.FullName -notmatch '\\target\\') { [void]$digestFiles.Add($f) }
    }
  }
}
$tp = Join-Path $rootAbs 'tools'
if (Test-Path -LiteralPath $tp) {
  foreach ($f in @(Get-ChildItem -LiteralPath $tp -File -ErrorAction SilentlyContinue | Where-Object { $_.Extension -in @('.ps1', '.py') })) {
    [void]$digestFiles.Add($f)
  }
}
[void]$digestFiles.Add((Get-Item -LiteralPath (Join-Path $rootAbs 'Cargo.toml')))
$digestLines = @()
foreach ($f in @($digestFiles | Sort-Object FullName)) {
  $rel = $f.FullName.Substring($rootAbs.Length).TrimStart('\')
  $digestLines += ($rel + ' ' + (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLower())
}
$sha = [System.Security.Cryptography.SHA256]::Create()
$digest = ([BitConverter]::ToString($sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes(($digestLines -join "`n")))) -replace '-', '').ToLower()

# --- output directory ---------------------------------------------------------
$now = Get-Date
if ($Out) {
  $dir = if ([System.IO.Path]::IsPathRooted($Out)) { $Out } else { Join-Path (Get-Location).Path $Out }
} else {
  $dir = Join-Path $rootAbs ('target\evidence\' + $now.ToString('yyyyMMdd') + '\' + $Label)
}
$dir = [System.IO.Path]::GetFullPath($dir)
if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
$stamp = $now.ToString('yyyyMMdd-HHmmss')
$mainLog = Join-Path $dir ($stamp + '-evidence.log')
$latest = Join-Path $dir 'latest.txt'

$firstLine = '# EVIDENCE ts={0} host={1} version={2} commit={3} label={4}' -f $now.ToString('yyyy-MM-ddTHH:mm:sszzz'), $env:COMPUTERNAME, $version, $commit, $Label
$secondLine = '# source_sha256={0} git_cli={1} git_dirty={2} project={3} root={4}' -f $digest, $gitCli, $dirty, $rootAbs, $Root

function ConvertTo-ArgString([string[]]$items) {
  $parts = @()
  foreach ($x in $items) {
    if ($x -match '[\s"]') { $parts += ('"' + ($x -replace '"', '\"') + '"') } else { $parts += $x }
  }
  return ($parts -join ' ')
}
function Invoke-Captured([string]$name, [string]$exe, [string[]]$argv, [string]$cwd) {
  # Start-Process redirects the two streams to files, keeping real line breaks
  # (capturing with 2>&1 through the pipeline coalesces native output into one
  # giant ErrorRecord line under PS 5.1).
  $outFile = Join-Path $dir ($stamp + '-' + $name + '.stdout.log')
  $errFile = Join-Path $dir ($stamp + '-' + $name + '.stderr.log')
  $code = 97
  try {
    $argStr = ConvertTo-ArgString $argv
    $p = Start-Process -FilePath $exe -ArgumentList $argStr -WorkingDirectory $cwd -RedirectStandardOutput $outFile -RedirectStandardError $errFile -NoNewWindow -PassThru -Wait -ErrorAction Stop
    $code = [int]$p.ExitCode
  } catch {
    [System.IO.File]::WriteAllText($errFile, ('START_PROCESS_FAILED ' + $_.Exception.Message), $utf8)
    if (-not (Test-Path -LiteralPath $outFile)) { [System.IO.File]::WriteAllText($outFile, '', $utf8) }
    $code = 97
  }
  $o = @(); $e = @()
  if (Test-Path -LiteralPath $outFile) { $o = @([System.IO.File]::ReadAllLines($outFile, [System.Text.Encoding]::UTF8)) }
  if (Test-Path -LiteralPath $errFile) { $e = @([System.IO.File]::ReadAllLines($errFile, [System.Text.Encoding]::UTF8)) }
  return [pscustomobject]@{ code = $code; stdout = $o; stderr = $e; outFile = $outFile; errFile = $errFile }
}
function Write-Section([string]$name, [string[]]$cmdText, $res) {
  $script:sw.WriteLine(('=== [{0}] cmd: {1} ===' -f $name, ($cmdText -join ' ')))
  $script:sw.WriteLine(('raw_stdout={0}' -f (Split-Path -Leaf $res.outFile)))
  $script:sw.WriteLine(('raw_stderr={0}' -f (Split-Path -Leaf $res.errFile)))
  $script:sw.WriteLine('--- stdout ---')
  foreach ($l in @($res.stdout)) { $script:sw.WriteLine([string]$l) }
  $script:sw.WriteLine('--- stderr ---')
  foreach ($l in @($res.stderr)) { $script:sw.WriteLine([string]$l) }
  $script:sw.WriteLine(('--- exit={0} ---' -f [int]$res.code))
  $script:sw.WriteLine('')
}

$sw = New-Object System.IO.StreamWriter($mainLog, $false, $utf8)
$summary = @()
$overall = 0
try {
  $sw.WriteLine($firstLine)
  $sw.WriteLine($secondLine)
  $sw.WriteLine('')
  Set-Location -LiteralPath $rootAbs

  # 1) cargo test --workspace --offline
  $cargoArgs = @('test', '--workspace', '--offline')
  $res = Invoke-Captured 'cargo-test' $cargo $cargoArgs $rootAbs
  $code = $res.code
  Write-Section 'cargo-test' (@('cargo') + $cargoArgs) $res
  $summary += ('cargo_test_exit=' + $code)
  if ($code -ne 0) { $overall = 1 }

  # 2) static guard
  $badFree = Join-Path $rootAbs 'tools\check-bad-free.ps1'
  $res = Invoke-Captured 'check-bad-free' 'powershell.exe' @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $badFree, '-Project', $rootAbs) $rootAbs
  $code = $res.code
  Write-Section 'check-bad-free' @('powershell', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $badFree, '-Project', $rootAbs) $res
  $summary += ('check_bad_free_exit=' + $code)
  if ($code -ne 0) { $overall = 1 }

  # 3) HUD geometry guard (reads live DPI + install-root log; read-only)
  $hud = Join-Path $rootAbs 'tools\check-hud-expectation.ps1'
  $res = Invoke-Captured 'check-hud-expectation' 'powershell.exe' @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $hud, '-Project', $rootAbs, '-Root', $Root) $rootAbs
  $code = $res.code
  Write-Section 'check-hud-expectation' @('powershell', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $hud, '-Project', $rootAbs, '-Root', $Root) $res
  $summary += ('check_hud_exit=' + $code)
  if ($code -ne 0) { $overall = 1 }

  # 4) config layout freeze sentinel (standalone run; also covered by cargo test)
  $clfArgs = @('test', '--offline', '-p', 'wbox-core', '--lib', 'config_layout_frozen')
  $res = Invoke-Captured 'config-layout-frozen' $cargo $clfArgs $rootAbs
  $code = $res.code
  Write-Section 'config_layout_frozen' (@('cargo') + $clfArgs) $res
  $summary += ('config_layout_frozen_exit=' + $code)
  if ($code -ne 0) { $overall = 1 }

  $sw.WriteLine('=== SUMMARY ===')
  foreach ($s in $summary) { $sw.WriteLine($s) }
  $sw.WriteLine(('exit_code={0}' -f $overall))
} finally {
  $sw.Dispose()
}

$latestText = "main_log=$((Split-Path -Leaf $mainLog))`r`nexit_code=$overall`r`nts=$($now.ToString('yyyy-MM-ddTHH:mm:sszzz'))"
[System.IO.File]::WriteAllText($latest, $latestText, $utf8)
"EVIDENCE_DIR=$dir"
"EVIDENCE_FILE=$mainLog"
"EXIT_CODE=$overall"
exit $overall
