# v0.9.1: 给 zip 插件包内的入口 DLL 补 minisign 签名。
# 签名文本写进包内 plugin.json 的 signature 字段；公钥编译进内核，加载前验证。
# 私钥 tools/minisign.key 不入库（见 .gitignore），仅本机签发。
# 用法: powershell -ExecutionPolicy Bypass -File tools/sign_plugins.ps1 [-Deploy]
param([switch]$Deploy)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$key = Join-Path $root "tools/minisign.key"
if (-not (Test-Path $key)) { throw "缺签名私钥: $key" }

$pyArgs = @((Join-Path $root "tools/package_plugins.py"))
if ($Deploy) { $pyArgs += "--deploy" }
& python @pyArgs
if ($LASTEXITCODE -ne 0) { throw "package_plugins.py 失败: $LASTEXITCODE" }
