# WBOX-RS release packer (P9). PowerShell 5.1, ASCII-only source.
# Usage: release-pack.ps1 -Version 0.9.13 [-ProjectDir D:\repo] [-OutRoot D:\path\to\dist-release]
#        [-ExeRoot D:\path\to\release] [-PluginsDir D:\path\to\plugins] [-MingwBin D:\path\to\mingw\bin]
#        [-KeyPath D:\path\to\minisign.key] [-HudJson D:\path\to\hud.json] [-Force]
# Paths may also come from WBOX_PROJECT_DIR / WBOX_OUT_ROOT / WBOX_EXE_ROOT /
# WBOX_PLUGINS_DIR / WBOX_MINGW_BIN environment variables; defaults stay repo-relative.
# Output: <OutRoot>\v<Version>\  (bundle + signature + metadata)
# No timestamp literal is hardcoded; all times come from Get-Date / file mtime.

param(
  [Parameter(Mandatory=$true)]
  [string]$Version,
  [string]$OutRoot,
  [string]$ExeRoot = '',
  [string]$ProjectDir,
  [string]$PluginsDir,
  [string]$MingwBin,
  [string]$KeyPath,
  [string]$HudJson,
  [switch]$Force
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding($false))
if (-not $ProjectDir) { $ProjectDir = $env:WBOX_PROJECT_DIR }
if (-not $ProjectDir) { $ProjectDir = Split-Path -Parent $PSScriptRoot }
$Project = [System.IO.Path]::GetFullPath($ProjectDir).TrimEnd('\')
if (-not $OutRoot) { $OutRoot = $env:WBOX_OUT_ROOT }
if (-not $OutRoot) { $OutRoot = Join-Path $Project 'target\dist-release' }
$OutRoot = [System.IO.Path]::GetFullPath($OutRoot).TrimEnd('\')
$Dest = Join-Path $OutRoot ("v" + $Version)
if (-not $ExeRoot) { $ExeRoot = $env:WBOX_EXE_ROOT }
if (-not $ExeRoot) { $ExeRoot = Join-Path $Project 'target\build-rc\release' }
$ExeRoot = [System.IO.Path]::GetFullPath($ExeRoot).TrimEnd('\')
$Exe = Join-Path $ExeRoot 'wbox-rs.exe'
$InstallerExe = Join-Path $ExeRoot 'wbox_installer.exe'
if (-not $PluginsDir) { $PluginsDir = $env:WBOX_PLUGINS_DIR }
if ($PluginsDir) {
  $Plugins = [System.IO.Path]::GetFullPath($PluginsDir).TrimEnd('\')
} else {
  $Plugins = Join-Path $Project 'plugins'
}
if (-not $MingwBin) { $MingwBin = $env:WBOX_MINGW_BIN }
if ($MingwBin) {
  $MingwBin = [System.IO.Path]::GetFullPath($MingwBin).TrimEnd('\')
  $env:PATH = $MingwBin + ';' + $env:PATH
}
if ($KeyPath) {
  $Key = [System.IO.Path]::GetFullPath($KeyPath).TrimEnd('\')
} else {
  $Key = Join-Path $Project 'tools\minisign.key'
}
if ($HudJson) {
  $Hud = [System.IO.Path]::GetFullPath($HudJson).TrimEnd('\')
} else {
  $Hud = Join-Path $Project 'data\hud.json'
}
$Signer = Join-Path $Project 'tools\minisign_sign.py'
$VerifyRoot = Join-Path $Project 'target\p9-pack-verify'
$ScriptVer = 'v1.0.0-rc.15'

function Assert([bool]$ok, [string]$msg) { if (-not $ok) { throw "PRECHECK_FAILED: $msg" } }
function Pre([string]$tag) { "PRECHECK[$tag] time=$((Get-Date).ToString('o')) version=$Version out=$Dest" }
function Result([string]$tag, [bool]$ok, [string]$detail) {
  $v = if ($ok) { 'PASS' } else { 'FAIL' }
  "CRITERIA[$tag] result=$v $detail"
  if (-not $ok) { throw "CRITERIA_FAILED: $tag" }
}
function Sha([string]$p) { (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant() }
function New-Dir([string]$p) { if (-not (Test-Path -LiteralPath $p)) { New-Item -ItemType Directory -Path $p -Force | Out-Null } }
function RelPath([string]$base, [string]$full) {
  if ($full.StartsWith($base + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    return $full.Substring($base.Length + 1)
  }
  return $full
}
function Write-Utf8([string]$p, [string]$text) {
  [System.IO.File]::WriteAllText($p, $text, (New-Object System.Text.UTF8Encoding($false)))
}
function Run-Installer([string[]]$argv) {
  $out = @(& $InstallerExe @argv 2>&1 | ForEach-Object { $_.ToString() })
  $code = $LASTEXITCODE
  foreach ($l in $out) { "INSTALLER $l" }
  if ($code -ne 0) { throw "INSTALLER_FAILED exit=$code argv=$($argv -join ' ')" }
  return ($out -join "`n")
}

Pre 'release-pack'
Assert ($Version -match '^[0-9A-Za-z][0-9A-Za-z.\-_]*$') "bad version: $Version"
Assert (Test-Path -LiteralPath $Exe -PathType Leaf) "candidate wbox-rs.exe missing: $Exe"
# P21/C8: never package a target\release exe that predates the source tree.
$mtimeGuard = Join-Path $Project 'tools\release-mtime-check.ps1'
Assert (Test-Path -LiteralPath $mtimeGuard -PathType Leaf) 'release-mtime-check.ps1 missing'
$guardOut = @(& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $mtimeGuard -Project $Project -Exe $Exe 2>&1 | ForEach-Object { [string]$_ })
$guardCode = $LASTEXITCODE
foreach ($l in $guardOut) { "MTIMECHECK $l" }
if ($guardCode -ne 0) { throw "PRECHECK_FAILED: release mtime guard failed: $($guardOut -join ' | ')" }
Assert (Test-Path -LiteralPath $InstallerExe -PathType Leaf) "candidate wbox_installer.exe missing: $InstallerExe"
Assert (Test-Path -LiteralPath $Plugins -PathType Container) 'plugins dir missing'
Assert (Test-Path -LiteralPath $Key -PathType Leaf) 'signing key missing (tools/minisign.key)'
Assert (Test-Path -LiteralPath $Hud -PathType Leaf) 'hud.json missing (data/hud.json)'
Assert (Test-Path -LiteralPath $Signer -PathType Leaf) 'signer missing (tools/minisign_sign.py)'
Assert ([bool](Get-Command python -ErrorAction SilentlyContinue)) 'python missing'
$GitExe = $null
try { $GitExe = (Get-Command git -ErrorAction Stop).Source } catch { }
if (-not $GitExe) {
  foreach ($cand in @(
    (Join-Path $env:USERPROFILE '.workbuddy\binaries\PortableGit\versions\1.3.0\cmd\git.exe'),
    (Join-Path $env:USERPROFILE '.workbuddy\binaries\PortableGit\versions\1.3.0\bin\git.exe'),
    (Join-Path $env:ProgramFiles 'Git\cmd\git.exe'),
    (Join-Path ${env:ProgramFiles(x86)} 'Git\cmd\git.exe')
  )) {
    if ($cand -and (Test-Path -LiteralPath $cand -PathType Leaf)) { $GitExe = $cand; break }
  }
}
Assert ([bool]$GitExe) "git missing (tried PATH and PortableGit)"

$zipCount = @(Get-ChildItem -LiteralPath $Plugins -File -Filter '*.zip').Count
Assert ($zipCount -eq 8) "expected 8 plugin zips, got $zipCount"

if (Test-Path -LiteralPath $Dest) {
  if ($Force) {
    Assert ($Dest.StartsWith($Project + '\', [System.StringComparison]::OrdinalIgnoreCase)) '-Force cleanup only allowed inside project tree'
    Assert ($Dest.StartsWith($OutRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) 'dest mismatch'
    Remove-Item -LiteralPath $Dest -Recurse -Force
  } else {
    Assert (@(Get-ChildItem -LiteralPath $Dest -Force).Count -eq 0) "dest not empty: $Dest (use -Force)"
  }
}
New-Dir $OutRoot
New-Dir $Dest

# 1) Canonical bundle via installer gen-release: copies exe + 8 zips, writes
#    release.json with fingerprint / exe sha256 / per-plugin sha256+minisign.
Run-Installer @('gen-release',$Version,$Exe,$Plugins,$Dest)
Assert (Test-Path -LiteralPath (Join-Path $Dest 'release.json')) 'release.json missing after gen-release'

# 2) Installer + runtime payload (all sourced from this project, not from vendor/src).
Copy-Item -LiteralPath $InstallerExe -Destination (Join-Path $Dest 'wbox_installer.exe') -Force
Copy-Item -LiteralPath (Join-Path $Project 'config.json') -Destination (Join-Path $Dest 'config.json') -Force
foreach ($d in @('assets','skins','docs')) {
  Copy-Item -LiteralPath (Join-Path $Project $d) -Destination (Join-Path $Dest $d) -Recurse -Force
}
New-Dir (Join-Path $Dest 'data')
Copy-Item -LiteralPath $Hud -Destination (Join-Path $Dest 'data\hud.json') -Force

# 3) Build metadata (no hardcoded timestamp).
$commit = (@(& $GitExe -C $Project rev-parse HEAD 2>&1) | ForEach-Object { $_.ToString() }) -join ''
if ($LASTEXITCODE -ne 0 -or $commit.Length -lt 40) { throw 'GIT_COMMIT_FAILED' }
$built = (Get-Item -LiteralPath $Exe).LastWriteTime.ToString('o')
$rustcPath = Join-Path $env:USERPROFILE '.cargo\bin\rustc.exe'
$cargoPath = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
$rustcVer = if (Test-Path -LiteralPath $rustcPath) { (& $rustcPath --version) } else { 'UNAVAILABLE' }
$cargoVer = if (Test-Path -LiteralPath $cargoPath) { (& $cargoPath --version) } else { 'UNAVAILABLE' }
Write-Utf8 (Join-Path $Dest 'VERSION') ($Version + "`r`n")
$binfo = @(
  'WBOX-RS BUILD INFO',
  "version=$Version",
  "script=$ScriptVer",
  "git_commit=$commit",
  "exe_built=$built",
  "rustc=$rustcVer",
  "cargo=$cargoVer",
  "pack_time=$((Get-Date).ToString('o'))",
  "plugin_zips=$zipCount"
)
Write-Utf8 (Join-Path $Dest 'BUILD-INFO.txt') (($binfo -join "`r`n") + "`r`n")

# 4) Add full-hash inventory to release.json (extra keys are ignored by the
#    kernel's ReleaseManifest deserializer; existing required keys stay intact).
$manifestPath = Join-Path $Dest 'release.json'
$man = [System.IO.File]::ReadAllText($manifestPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
$files = @()
foreach ($f in @(Get-ChildItem -LiteralPath $Dest -Recurse -File -Force)) {
  $rel = RelPath $Dest $f.FullName
  if ($rel -eq 'release.json' -or $rel -eq 'SHA256SUMS.txt' -or $rel -eq 'release.json.minisig') { continue }
  $files += [pscustomobject]@{ path=$rel; sha256=(Sha $f.FullName); bytes=[int64]$f.Length }
}
$files = @($files | Sort-Object path)
$man | Add-Member -NotePropertyName 'files' -NotePropertyValue $files -Force
Write-Utf8 $manifestPath ((($man | ConvertTo-Json -Depth 20) -replace "`r`n","`n") + "`n")

# 5) Minisign signature over the final release.json bytes.
$sig = Join-Path $Dest 'release.json.minisig'
$trusted = "wbox-rs v$Version release.json"
& python $Signer 'sign' $manifestPath $Key $sig $trusted
if ($LASTEXITCODE -ne 0) { throw "SIGN_FAILED exit=$LASTEXITCODE" }
Assert (Test-Path -LiteralPath $sig -PathType Leaf) 'signature missing'

# 6) SHA256SUMS.txt over everything except itself.
$sums = @()
foreach ($f in @(Get-ChildItem -LiteralPath $Dest -Recurse -File -Force | Sort-Object FullName)) {
  $rel = RelPath $Dest $f.FullName
  if ($rel -eq 'SHA256SUMS.txt') { continue }
  $sums += "$(Sha $f.FullName)  $rel"
}
Write-Utf8 (Join-Path $Dest 'SHA256SUMS.txt') (($sums -join "`r`n") + "`r`n")

# 7) Fail-closed checks.
$sigTmp = Join-Path $VerifyRoot 'release-recheck.minisig'
New-Dir $VerifyRoot
& python $Signer 'sign' $manifestPath $Key $sigTmp $trusted
if ($LASTEXITCODE -ne 0) { throw "SIGN_RECHECK_FAILED exit=$LASTEXITCODE" }
$sigOk = ((Sha $sig) -eq (Sha $sigTmp))
if (Test-Path -LiteralPath $sigTmp) { Remove-Item -LiteralPath $sigTmp -Force }

$forbidden = @()
foreach ($f in @(Get-ChildItem -LiteralPath $Dest -Recurse -Force)) {
  $rel = RelPath $Dest $f.FullName
  $parts = $rel.Split('\')
  $inDocs = ($parts.Length -gt 0 -and $parts[0] -ieq 'docs')
  if (-not $inDocs) {
    foreach ($bad in @('target','vendor','.git','src','crates')) {
      if ($parts -contains $bad) { $forbidden += "DIRNAME:${bad}:${rel}" }
    }
    if ($f.Name -like 'Cargo.*') { $forbidden += "CARGO:$rel" }
    if ($f.Extension -eq '.rs') { $forbidden += "RUSTSRC:$rel" }
    if ($f.Extension -in @('.ttf','.ttc')) { $forbidden += "FONT:$rel" }
  }
}

# Installer full-chain verification on a throwaway root.
if (Test-Path -LiteralPath $VerifyRoot) {
  Remove-Item -LiteralPath (Join-Path $VerifyRoot 'bin') -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath (Join-Path $VerifyRoot 'state.json') -Force -ErrorAction SilentlyContinue
}
Run-Installer @($VerifyRoot,'init')
Run-Installer @($VerifyRoot,'add-version',$Version,$Dest)
Run-Installer @($VerifyRoot,'verify',$Version)

$allFiles = @(Get-ChildItem -LiteralPath $Dest -Recurse -File -Force)
$count = $allFiles.Count
$bytes = [int64]0
foreach ($f in $allFiles) { $bytes += $f.Length }
$required = @('wbox-rs.exe','wbox_installer.exe','release.json','release.json.minisig','SHA256SUMS.txt','VERSION','BUILD-INFO.txt','config.json','assets','skins','data','plugins','docs','docs\PLUGIN-SPEC.md','docs\plugin-template')
$missing = @()
foreach ($n in $required) { if (-not (Test-Path -LiteralPath (Join-Path $Dest $n))) { $missing += $n } }
$docHtmlOk = (@(Get-ChildItem -LiteralPath (Join-Path $Dest 'docs') -Filter '*.html' -File -ErrorAction SilentlyContinue).Count -ge 1)
if (-not $docHtmlOk) { $missing += 'docs\*.html' }

Result 'release-pack' (($forbidden.Count -eq 0) -and $sigOk -and ($missing.Count -eq 0) -and ($zipCount -eq 8) -and ($files.Count -eq ($count - 3)) -and $docHtmlOk) "files=$count bytes=$bytes plugin_zips=$zipCount manifest_files=$($files.Count) signature_recheck=$sigOk forbidden=$($forbidden.Count) missing=$($missing.Count) doc_html=$docHtmlOk dest=$Dest"
