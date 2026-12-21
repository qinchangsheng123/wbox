# release-mtime-check.ps1 -- P21/C8: refuse a stale release exe.
# Compares the candidate exe mtime with the newest Cargo.toml, src\**\*.rs and
# crates\**\*.rs (build target dirs excluded). Exit 0 = exe is newer or equal;
# exit 1 = exe is older (both timestamps are printed). PS 5.1, ASCII only.
param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Exe = ''
)
$ErrorActionPreference = 'Stop'
$Project = [System.IO.Path]::GetFullPath($Project).TrimEnd('\')
if (-not $Exe) { $Exe = Join-Path $Project 'target\release\wbox-rs.exe' }
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
  "MTIME_CHECK result=FAIL reason=exe_missing exe=$Exe"
  exit 1
}

$srcMax = $null
$cargoToml = Join-Path $Project 'Cargo.toml'
if (Test-Path -LiteralPath $cargoToml -PathType Leaf) { $srcMax = Get-Item -LiteralPath $cargoToml }
foreach ($d in @('src', 'crates')) {
  $dp = Join-Path $Project $d
  if (Test-Path -LiteralPath $dp -PathType Container) {
    $files = @(Get-ChildItem -LiteralPath $dp -Recurse -File -Filter '*.rs' -ErrorAction SilentlyContinue |
      Where-Object { $_.FullName -notmatch '\\target\\' })
    foreach ($f in $files) {
      if ($null -eq $srcMax -or $f.LastWriteTimeUtc -gt $srcMax.LastWriteTimeUtc) { $srcMax = $f }
    }
  }
}
if ($null -eq $srcMax) {
  'MTIME_CHECK result=FAIL reason=no_source_found'
  exit 1
}

$exeItem = Get-Item -LiteralPath $Exe
$exeTime = $exeItem.LastWriteTimeUtc
$srcTime = $srcMax.LastWriteTimeUtc
$exeLocal = $exeItem.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss.fffffff')
$srcLocal = $srcMax.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss.fffffff')
$srcRel = $srcMax.FullName.Substring($Project.Length).TrimStart('\')
"MTIME_CHECK exe_mtime=$exeLocal src_max_mtime=$srcLocal src_max_file=$srcRel exe=$Exe"
if ($exeTime -lt $srcTime) {
  'MTIME_CHECK result=FAIL exe_older_than_source=1'
  exit 1
}
'MTIME_CHECK result=PASS exe_newer_or_equal=1'
exit 0
