# 把便携包 ZIP 封装成单个自解压 EXE：构建时把整包编译进外壳。
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/make-sfx.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/make-sfx.ps1 -ZipPath dist\Vane-0.9.1-....zip
#
# 生成的 EXE 运行后解压到 %LOCALAPPDATA%\Vane\app\<内容哈希>\ 并启动 Vane.exe。
param(
    [string]$ZipPath,
    [string]$OutputPath
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root

if (-not $ZipPath) {
    $ZipPath = (Get-ChildItem -LiteralPath 'dist' -Filter 'Vane-*-win-x64-*.zip' |
        Where-Object { $_.Name -notlike '*.sha256' } |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1).FullName
    if (-not $ZipPath) { throw '未找到 dist\Vane-*-win-x64-*.zip，请先执行 scripts/package.ps1' }
}
$ZipPath = (Resolve-Path $ZipPath).Path
if (-not $OutputPath) {
    $OutputPath = Join-Path (Split-Path $ZipPath -Parent) ((Split-Path $ZipPath -Leaf) -replace '\.zip$', '.exe')
}

Write-Host "[1/2] 编译自解压外壳（静态 CRT，整包内嵌）" -ForegroundColor Cyan
$env:VANE_SFX_PAYLOAD = $ZipPath
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release -p vane-sfx
$code = $LASTEXITCODE
Remove-Item Env:\VANE_SFX_PAYLOAD -ErrorAction SilentlyContinue
Remove-Item Env:\RUSTFLAGS -ErrorAction SilentlyContinue
if ($code -ne 0) { throw '外壳编译失败' }

Write-Host "[2/2] 输出单文件" -ForegroundColor Cyan
Copy-Item -LiteralPath 'target\release\vane-sfx.exe' -Destination $OutputPath -Force
$info = Get-Item $OutputPath
Write-Host ("单文件: {0} ({1:N1} MB)" -f $info.FullName, ($info.Length / 1MB))
Write-Host ("来源包: {0}" -f $ZipPath)
