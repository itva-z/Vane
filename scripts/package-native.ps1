param([string]$ReleaseDir = "target/release", [string]$OutputRoot = "dist")
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$exe = (Resolve-Path (Join-Path $ReleaseDir "vane-app.exe")).Path
$name = "Vane-native-win-x64-" + (Get-Date -Format "yyyyMMdd-HHmmss-fff")
$folder = Join-Path $OutputRoot $name
if (Test-Path $folder) { throw "Output already exists: $folder" }
New-Item -ItemType Directory -Path $folder | Out-Null
Copy-Item $exe (Join-Path $folder "Vane.exe")
Copy-Item "README.md" $folder
if (Test-Path "kernels") {
    $kernelDir = Join-Path $folder "kernels"
    New-Item -ItemType Directory -Path $kernelDir | Out-Null
    foreach ($name in @("mihomo.exe", "geoip.dat", "geosite.dat", "wintun.dll", "LICENSE", "LICENSE-Wintun")) {
        $src = Join-Path "kernels" $name
        if (Test-Path $src) { Copy-Item $src $kernelDir }
    }
}
# Tauri requires the WebView2 bootstrap loader beside the executable.
$loader = Join-Path $ReleaseDir "WebView2Loader.dll"
if (-not (Test-Path $loader)) {
    throw "Required WebView2Loader.dll not found in release directory: $loader"
}
Copy-Item $loader (Join-Path $folder "WebView2Loader.dll")
# GNU runtime DLLs are copied only if present in the selected toolchain/build.
foreach ($dll in @("libgcc_s_seh-1.dll", "libstdc++-6.dll", "libwinpthread-1.dll")) {
    $local = Join-Path $ReleaseDir $dll
    if (Test-Path $local) { Copy-Item $local $folder }
    else {
        $cmd = Get-Command $dll -ErrorAction SilentlyContinue
        if ($cmd) { Copy-Item $cmd.Source $folder }
    }
}
$forbidden = Get-ChildItem $folder -Recurse | Where-Object { $_.Name -match "^node_modules$|^ui$|^WebView2$" }
if ($forbidden) { throw "Unexpected web runtime resources in package" }
$zip = "$folder.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
# Use the bundled bsdtar instead of Compress-Archive: no .NET types (Add-Type can be
# blocked by policy) and entries use "/" separators, so non-Windows tools unzip correctly.
$absZip = Join-Path (Get-Location).Path $zip
Push-Location $folder
try {
    & tar.exe -a -c -f $absZip *
    if ($LASTEXITCODE -ne 0) { throw "tar failed (exit=$LASTEXITCODE)" }
} finally { Pop-Location }
$sourceHash = (Get-FileHash (Join-Path $folder "Vane.exe") -Algorithm SHA256).Hash
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
"$hash  $(Split-Path $zip -Leaf)" | Set-Content "$zip.sha256" -Encoding ASCII
Write-Output "ZIP: $((Resolve-Path $zip).Path)"
Write-Output "SHA256: $hash"
Write-Output "EXE SHA256: $sourceHash"
