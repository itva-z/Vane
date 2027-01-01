#Requires -Version 5.1
<#
.SYNOPSIS
    下载运行 Vane 所需的内核与 geo 数据到 kernels/。

.DESCRIPTION
    kernels/ 不入库（见 .gitignore），新克隆的仓库缺少内核无法运行。
    本脚本按内置更新器相同的来源抓取：
      - mihomo：MetaCubeX/mihomo 的 mihomo-windows-amd64-*.zip（跳过 compatible 变体）
      - geo：   MetaCubeX/meta-rules-dat 的 GeoIP.dat / GeoSite.dat
    已存在的文件会被覆盖。

.PARAMETER Version
    mihomo 版本 tag（如 v1.19.36）。默认 latest。

.PARAMETER Dest
    目标目录，默认为仓库根的 kernels/。

.PARAMETER Force
    已安装同一版本时也重新下载（默认跳过，避免每次都拉 ~110MB）。

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/fetch-kernels.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/fetch-kernels.ps1 -Version v1.19.36
#>
param(
    [string]$Version = "latest",
    [string]$Dest = (Join-Path (Split-Path $PSScriptRoot -Parent) "kernels"),
    # 仅供离线/镜像环境显式跳过校验；默认必须校验。
    [switch]$SkipHashCheck,
    # 已安装同一版本时也重新下载。
    [switch]$Force
)

$ErrorActionPreference = "Stop"
# PS 5.1 的 Invoke-WebRequest 带进度条时会慢几十倍
$ProgressPreference = "SilentlyContinue"

function Get-GitHubJson {
    param([string]$Url)
    Invoke-RestMethod -Uri $Url -Headers @{ "User-Agent" = "Vane-fetch-kernels" }
}

# 下载文件到本地路径。
#
# 用 curl.exe（Windows 10 自带）而不是 Invoke-WebRequest：
# - PS 5.1 的 Invoke-WebRequest 默认 100 秒超时，25MB 的包在慢网下必然超时；
# - curl 支持长超时、重试与断点续传，对大文件稳得多。
function Invoke-Download {
    param([string]$Url, [string]$OutFile, [string[]]$Headers = @())
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        $args = @("-L", "--fail", "--retry", "3", "--retry-delay", "2", "--connect-timeout", "30", "--max-time", "1800", "-sS", "-o", $OutFile)
        foreach ($h in $Headers) { $args += @("-H", $h) }
        $args += $Url
        & $curl.Source @args
        if ($LASTEXITCODE -ne 0) { throw "curl 下载失败（退出码 $LASTEXITCODE）: $Url" }
        return
    }
    # 没有 curl 时的兜底：把超时放宽到 30 分钟。
    $webHeaders = @{}
    foreach ($h in $Headers) {
        $parts = $h.Split(":", 2)
        if ($parts.Count -eq 2) { $webHeaders[$parts[0].Trim()] = $parts[1].Trim() }
    }
    Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -TimeoutSec 1800 -Headers $webHeaders
}

function Assert-Sha256 {
    param([string]$Path, [string]$Expected, [string]$Label)
    if ($SkipHashCheck) {
        Write-Warning "已跳过 $Label 的 SHA-256 校验（-SkipHashCheck）"
        return
    }
    if ([string]::IsNullOrWhiteSpace($Expected)) {
        throw "$Label 缺少 SHA-256，拒绝安装。确需跳过请加 -SkipHashCheck。"
    }
    # 兼容 `sha256:<hex>`、`<hex>  filename` 两种格式
    $expectedHex = ($Expected -replace '^sha256:', '' -replace '\s.*$', '').ToLowerInvariant()
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
    if ($actual -ne $expectedHex) {
        throw "$Label SHA-256 不匹配：`n  期望 $expectedHex`n  实际 $actual"
    }
    Write-Host "$Label SHA-256 校验通过"
}

New-Item -ItemType Directory -Force -Path $Dest | Out-Null
Write-Host "目标目录: $Dest"

# ---------- mihomo ----------
$repo = "MetaCubeX/mihomo"
$release = if ($Version -eq "latest") {
    Get-GitHubJson "https://api.github.com/repos/$repo/releases/latest"
} else {
    Get-GitHubJson "https://api.github.com/repos/$repo/releases/tags/$Version"
}

# 优先标准包 mihomo-windows-amd64-<tag>.zip。GitHub 资产列表里 go120 / v1 / v2
# 变体往往排在前面，若只取第一个 *windows-amd64*.zip 会装到非默认构建。
# 选择规则与 crates/core-manager/src/updater.rs 的 pick_asset 对齐：跳过
# compatible 与 go1xx，标准包缺失时再回退 compatible。
$tag = [string]$release.tag_name
$asset = $release.assets |
    Where-Object { $_.name -eq "mihomo-windows-amd64-$tag.zip" } |
    Select-Object -First 1
if (-not $asset) {
    $asset = $release.assets |
        Where-Object {
            $_.name -like "*windows-amd64*" -and
            $_.name -like "*.zip" -and
            $_.name -notlike "*compatible*" -and
            $_.name -notlike "*go1*" -and
            $_.name -notlike "*-v1-*" -and
            $_.name -notlike "*-v2-*" -and
            $_.name -notlike "*-v3-*"
        } |
        Select-Object -First 1
}
if (-not $asset) {
    $asset = $release.assets |
        Where-Object {
            $_.name -like "*windows-amd64*" -and
            $_.name -like "*.zip"
        } |
        Select-Object -First 1
}
if (-not $asset) {
    throw "版本 $($release.tag_name) 中没有 windows-amd64 资产"
}

# 已经是同一个版本且文件齐全：跳过下载（内核 ~65MB + geo ~20MB）。
# 「齐全」必须包含 wintun.dll：TUN 模式建网卡要用它，缺了照样连不上。
$stampFile = Join-Path $Dest ".mihomo-version"
$installed = $null
if (Test-Path -LiteralPath $stampFile) {
    $installed = (Get-Content -LiteralPath $stampFile -Raw).Trim()
}
$required = @("mihomo.exe", "geoip.dat", "geosite.dat", "wintun.dll")
$missing = @($required | Where-Object { -not (Test-Path (Join-Path $Dest $_)) })
$haveAll = $missing.Count -eq 0
if ($installed -eq $release.tag_name -and $haveAll -and -not $Force) {
    Write-Host "已是 $installed，跳过下载（-Force 可强制重新下载）"
    exit 0
}
if ($installed -eq $release.tag_name -and -not $haveAll) {
    Write-Warning ("版本已是 $installed，但缺少: " + ($missing -join ", ") + "，继续补齐")
}

$zip = Join-Path $env:TEMP $asset.name
Write-Host ("下载 {0}（{1:N1} MB）..." -f $asset.name, ($asset.size / 1MB))
# 优先走 browser_download_url；部分网络下 github.com 不可达（直连被墙、
# 但 api.github.com / objects.githubusercontent.com 可达），这时回退到
# Releases API 的资产端点，二者拿到的都是同一个文件。
try {
    Invoke-Download -Url $asset.browser_download_url -OutFile $zip
} catch {
    Write-Warning ("直连 github.com 失败（{0}），改用 Releases API 资产端点" -f $_.Exception.Message)
    Invoke-Download -Url "https://api.github.com/repos/$repo/releases/assets/$($asset.id)" -OutFile $zip -Headers @(
        "User-Agent: Vane-fetch-kernels",
        "Accept: application/octet-stream"
    )
}
# GitHub Releases API 的 digest 字段（sha256:...）由发布方计算，先校验再解压。
Assert-Sha256 -Path $zip -Expected $asset.digest -Label $asset.name

$extract = Join-Path $env:TEMP ("mihomo-" + [guid]::NewGuid().ToString("N"))
Expand-Archive -LiteralPath $zip -DestinationPath $extract -Force
# 新版 release 的包内可执行文件叫 mihomo-windows-amd64-v1-go120.exe 之类，
# 不再叫 mihomo.exe——只认精确名字会让脚本永远失败（要手工放文件）。
# 这里接受任意 mihomo*.exe，统一改名成 mihomo.exe。
$exe = Get-ChildItem -Path $extract -Recurse -File |
    Where-Object { $_.Name -like "mihomo*.exe" } |
    Sort-Object { $_.Name -eq "mihomo.exe" } -Descending |
    Select-Object -First 1
if (-not $exe) {
    throw "压缩包内未找到 mihomo*.exe"
}
Copy-Item -LiteralPath $exe.FullName -Destination (Join-Path $Dest "mihomo.exe") -Force
# wintun.dll 随内核包一起发布：TUN 模式建虚拟网卡要用它，
# 缺失时内核能起但建不出网卡（TUN 开关会一直失败）。
$wintunInZip = Get-ChildItem -Path $extract -Recurse -File |
    Where-Object { $_.Name -eq "wintun.dll" } |
    Select-Object -First 1
if ($wintunInZip) {
    Copy-Item -LiteralPath $wintunInZip.FullName -Destination (Join-Path $Dest "wintun.dll") -Force
    Write-Host "wintun.dll（随内核包）-> kernels\wintun.dll"
}
Remove-Item -LiteralPath $zip -Force
Remove-Item -LiteralPath $extract -Recurse -Force
Write-Host "mihomo $($release.tag_name) -> kernels\mihomo.exe"

# ---------- geo ----------
# geo 数据同样从 Releases 资产端点取：直连 github.com 不通时仍能工作。
$geoRepo = "MetaCubeX/meta-rules-dat"
$geoRelease = Get-GitHubJson "https://api.github.com/repos/$geoRepo/releases/tags/latest"
foreach ($name in @("geoip.dat", "geosite.dat")) {
    $target = Join-Path $Dest $name
    $geoAsset = $geoRelease.assets | Where-Object { $_.name -eq $name } | Select-Object -First 1
    if (-not $geoAsset) {
        throw "release $($geoRelease.tag_name) 中没有 $name 资产"
    }
    Write-Host "下载 $name ..."
    try {
        Invoke-Download -Url $geoAsset.browser_download_url -OutFile $target
    } catch {
        Write-Warning ("直连 github.com 失败（{0}），改用 Releases API 资产端点" -f $_.Exception.Message)
        Invoke-Download -Url "https://api.github.com/repos/$geoRepo/releases/assets/$($geoAsset.id)" -OutFile $target -Headers @(
            "User-Agent: Vane-fetch-kernels",
            "Accept: application/octet-stream"
        )
    }
    # geo 数据不是可执行文件，但被内核直接解析；有 sidecar 哈希就校验。
    $geoHash = $null
    if ($geoAsset.digest) {
        $geoHash = $geoAsset.digest
    } else {
        try {
            $geoHash = (Invoke-WebRequest -Uri "$($geoAsset.browser_download_url).sha256" -UseBasicParsing -TimeoutSec 120).Content.Trim()
        } catch {
            $geoHash = $null
        }
    }
    if ($geoHash) {
        Assert-Sha256 -Path $target -Expected $geoHash -Label $name
    } elseif (-not $SkipHashCheck) {
        Write-Warning "$name 未提供 SHA-256，无法校验（来源仍为 GitHub HTTPS）"
    }
}

# ---------- wintun ----------
# TUN 模式建虚拟网卡要用 wintun.dll。
# mihomo 的发布包里**不含**它（内核动态加载），所以要从官方 wintun.net 取：
#   https://www.wintun.net/builds/wintun-<版本>.zip  →  wintun.dll / LICENSE-Wintun
$wintunPath = Join-Path $Dest "wintun.dll"
if (-not (Test-Path -LiteralPath $wintunPath)) {
    $wintunVersion = "0.14.1"
    $wintunZip = Join-Path $env:TEMP "wintun-$wintunVersion.zip"
    Write-Host "下载 wintun.dll（wintun $wintunVersion）..."
    Invoke-Download -Url "https://www.wintun.net/builds/wintun-$wintunVersion.zip" -OutFile $wintunZip
    $wintunExtract = Join-Path $env:TEMP ("wintun-" + [guid]::NewGuid().ToString("N"))
    Expand-Archive -LiteralPath $wintunZip -DestinationPath $wintunExtract -Force
    # 官方包里是 x86_64/ 子目录下的 wintun.dll（arm64 目录是给 ARM 机器的）。
    $wintunDll = Get-ChildItem -Path $wintunExtract -Recurse -File |
        Where-Object { $_.Name -eq "wintun.dll" -and $_.DirectoryName -match "x86_64|amd64" } |
        Select-Object -First 1
    if (-not $wintunDll) {
        $wintunDll = Get-ChildItem -Path $wintunExtract -Recurse -File |
            Where-Object { $_.Name -eq "wintun.dll" } |
            Select-Object -First 1
    }
    if (-not $wintunDll) {
        throw "wintun 包内未找到 wintun.dll"
    }
    Copy-Item -LiteralPath $wintunDll.FullName -Destination $wintunPath -Force
    # 官方包里的许可文件一并带上（分发时应当保留）。
    foreach ($license in @("LICENSE-Wintun")) {
        $found = Get-ChildItem -Path $wintunExtract -Recurse -File |
            Where-Object { $_.Name -eq $license } |
            Select-Object -First 1
        if ($found) {
            Copy-Item -LiteralPath $found.FullName -Destination (Join-Path $Dest $license) -Force
        }
    }
    Remove-Item -LiteralPath $wintunZip -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $wintunExtract -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "wintun.dll -> kernels\wintun.dll"
}

# 全部资源就位后才记版本：中途失败不会留下「已装好」的假象。
Set-Content -LiteralPath $stampFile -Value $release.tag_name -Encoding ASCII -NoNewline

Write-Host ""
Write-Host "完成。kernels/ 内容："
Get-ChildItem -Path $Dest | Select-Object Name, @{ n = "MB"; e = { [math]::Round($_.Length / 1MB, 2) } } | Format-Table -AutoSize
