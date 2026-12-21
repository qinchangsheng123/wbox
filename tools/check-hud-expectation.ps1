# P17 static/self-test for the DPI-derived HUD expectation in installer-drill.ps1.
# Reads only; never starts/stops guards or touches scheduled tasks.
param(
  [string]$Project = 'C:\wbox-rs',
  [string]$Root = 'C:\wbox-rs-install',
  [string]$Drill = '',
  [string]$Log = ''
)
$ErrorActionPreference = 'Stop'
if (-not $Drill) { $Drill = Join-Path $Project 'tools\installer-drill.ps1' }
if (-not $Log) { $Log = Join-Path $Root 'guard_rs.log' }
$script:fail = 0
function Check([string]$name, [bool]$ok, [string]$detail) {
  if ($ok) { "PASS $name $detail" } else { "FAIL $name $detail"; $script:fail++ }
}
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($Drill, [ref]$tokens, [ref]$errors)
if ($errors.Count -gt 0) { $errors | ForEach-Object { "PARSE_ERROR $($_.ToString())" }; exit 2 }
$wanted = @('Get-AppliedDpi', 'Get-HudExpectation', 'Test-HudGeometry')
$fns = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and ($wanted -contains $n.Name) }, $true)
foreach ($f in $fns) { . ([scriptblock]::Create($f.Extent.Text)) }
$e = Get-HudExpectation
$dpi = [string]$e.dpi
$scale = '{0:F2}' -f $e.scale
$font = [string]$e.font_px
$h = [int]$e.height
"EXPECTATION dpi=$dpi scale=$scale font_px=$font height=$h rows=$($e.rows)"
Check 'expectation_shape' ($e.dpi -ge 96 -and $e.height -gt 0 -and $e.font_px -ge 9) "dpi=$($e.dpi) height=$($e.height)"
$w240 = '240x' + $h
$w252 = '252x' + $h
$r1 = Test-HudGeometry -Mode real -HudExpected auto -Got $w240 -Req $w240 -LocSize $w240 -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'hist_240_style' $r1.ok "got=$w240 reason=$($r1.reason)"
$r2 = Test-HudGeometry -Mode real -HudExpected auto -Got $w252 -Req $w252 -LocSize $w252 -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'hist_252_style' $r2.ok "got=$w252 reason=$($r2.reason)"
$r3 = Test-HudGeometry -Mode real -HudExpected auto -Got $w240 -Req $w252 -LocSize $w252 -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'bad_req_got_mismatch' (-not $r3.ok -and $r3.reason -match 'req_got_mismatch') "reason=$($r3.reason)"
$badH = '240x' + ($h + 2)
$r4 = Test-HudGeometry -Mode real -HudExpected auto -Got $badH -Req $badH -LocSize $badH -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'bad_height' (-not $r4.ok -and $r4.reason -match 'height_mismatch') "reason=$($r4.reason)"
$badDpi = if ([int]$dpi -eq 96) { '144' } else { '96' }
$r5 = Test-HudGeometry -Mode real -HudExpected auto -Got $w240 -Req $w240 -LocSize $w240 -LogDpi $badDpi -LogScale $scale -LogFont $font
Check 'bad_dpi' (-not $r5.ok -and $r5.reason -match 'dpi_mismatch') "reason=$($r5.reason)"
$r6 = Test-HudGeometry -Mode real -HudExpected auto -Got '' -Req '' -LocSize '' -LogDpi '' -LogScale '' -LogFont ''
Check 'bad_missing_line' (-not $r6.ok) "reason=$($r6.reason)"
$r7 = Test-HudGeometry -Mode real -HudExpected '252x144' -Got '252x144' -Req '252x144' -LocSize '252x144' -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'fixed_override_ok' $r7.ok "reason=$($r7.reason)"
$r8 = Test-HudGeometry -Mode real -HudExpected '252x144' -Got $w240 -Req $w240 -LocSize $w240 -LogDpi $dpi -LogScale $scale -LogFont $font
Check 'fixed_override_mismatch' (-not $r8.ok) "reason=$($r8.reason)"
# P21/C0: HUD DPI can be 96 or 144 depending on display scaling; width 240 vs
# 252 is content-dependent. Both widths must PASS at both DPIs; the height,
# scale and font_px must follow the DPI-derived formula.
foreach ($dpiCase in @(96, 144)) {
  $ec = Get-HudExpectation -DpiOverride $dpiCase
  $sc = '{0:F2}' -f $ec.scale
  $fc = [string]$ec.font_px
  foreach ($wCase in @(240, 252)) {
    $rect = '{0}x{1}' -f $wCase, [int]$ec.height
    $rc = Test-HudGeometry -Mode real -HudExpected auto -Got $rect -Req $rect -LocSize $rect -LogDpi ([string]$dpiCase) -LogScale $sc -LogFont $fc -DpiOverride $dpiCase
    Check ("dpi{0}_{1}_ok" -f $dpiCase, $wCase) $rc.ok "got=$rect expected_height=$($ec.height) reason=$($rc.reason)"
  }
  $badLogDpi = if ($dpiCase -eq 96) { '144' } else { '96' }
  $badRect = '240x{0}' -f [int]$ec.height
  $rb = Test-HudGeometry -Mode real -HudExpected auto -Got $badRect -Req $badRect -LocSize $badRect -LogDpi $badLogDpi -LogScale $sc -LogFont $fc -DpiOverride $dpiCase
  Check ("dpi{0}_log_mismatch" -f $dpiCase) ((-not $rb.ok) -and ($rb.reason -match 'dpi_mismatch')) "reason=$($rb.reason)"
}
if (Test-Path -LiteralPath $Log) {
  $seg = [System.IO.File]::ReadAllText($Log, [System.Text.Encoding]::UTF8)
  $hm = [regex]::Matches($seg, 'HUD .*?req=(\d+x\d+).*?got=(\d+x\d+)')
  $lm = [regex]::Matches($seg, 'HUD [^\r\n]*?scale=([0-9]+(?:\.[0-9]+)?)[^\r\n]*?dpi=(\d+)\s+size=(\d+)x(\d+)\s+font=(\d+)px')
  Check 'log_parse_rect' ($hm.Count -gt 0) "matches=$($hm.Count)"
  Check 'log_parse_locate' ($lm.Count -gt 0) "matches=$($lm.Count)"
  if ($hm.Count -gt 0 -and $lm.Count -gt 0) {
    $m = $hm[$hm.Count-1]
    $l = $lm[$lm.Count-1]
    $locSize = "$($l.Groups[3].Value)x$($l.Groups[4].Value)"
    $rr = Test-HudGeometry -Mode real -HudExpected auto -Got $m.Groups[2].Value -Req $m.Groups[1].Value -LocSize $locSize -LogDpi $l.Groups[2].Value -LogScale $l.Groups[1].Value -LogFont $l.Groups[5].Value
    Check 'real_log_latest' $rr.ok "req=$($m.Groups[1].Value) got=$($m.Groups[2].Value) reason=$($rr.reason)"
  }
}
if ($script:fail -gt 0) { "RESULT FAIL failures=$($script:fail)"; exit 1 }
"RESULT PASS cases=all failures=0"
exit 0
