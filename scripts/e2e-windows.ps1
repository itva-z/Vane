# 全自动 Windows 实机 E2E：真实 vane-sfx、前端 Playwright、ACL/TUN 门禁。
# 每次运行把日志、截图与汇总报告写入 Artifact 目录。
#
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/e2e-windows.ps1
#   pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/e2e-windows.ps1 -ArtifactDir artifacts/e2e-windows
param(
    [string]$ArtifactDir = "artifacts/e2e-windows"
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root

if (-not [System.IO.Path]::IsPathRooted($ArtifactDir)) {
    $ArtifactDir = Join-Path $root $ArtifactDir
}
New-Item -ItemType Directory -Force -Path $ArtifactDir | Out-Null
$logFile = Join-Path $ArtifactDir 'e2e-windows.log'
$summaryFile = Join-Path $ArtifactDir 'summary.txt'
$script:Failures = New-Object System.Collections.Generic.List[string]
$script:Results = New-Object System.Collections.Generic.List[string]

function Write-Log([string]$Message) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message
    Write-Host $line
    Add-Content -LiteralPath $logFile -Value $line -Encoding utf8
}

function Add-Result([string]$Name, [bool]$Ok, [string]$Detail) {
    $mark = if ($Ok) { 'PASS' } else { 'FAIL' }
    $line = "{0}  {1}  {2}" -f $mark, $Name, $Detail
    $script:Results.Add($line) | Out-Null
    Write-Log $line
    if (-not $Ok) { $script:Failures.Add("$Name : $Detail") | Out-Null }
}

function Invoke-Logged([string]$Name, [scriptblock]$Action) {
    Write-Log "BEGIN $Name"
    try {
        & $Action
        Add-Result $Name $true 'ok'
    } catch {
        Add-Result $Name $false $_.Exception.Message
        Write-Log ($_ | Out-String)
    }
}

function Get-ContentTag([byte[]]$Bytes) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hash = $sha.ComputeHash($Bytes)
    } finally {
        $sha.Dispose()
    }
    return (($hash[0..7] | ForEach-Object { $_.ToString('x2') }) -join '')
}

function New-ZipWithEntries([string]$ZipPath, [object[]]$Entries) {
    if (Test-Path -LiteralPath $ZipPath) { Remove-Item -LiteralPath $ZipPath -Force }
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::Open($ZipPath, 'Create')
    try {
        foreach ($entry in $Entries) {
            $item = $zip.CreateEntry([string]$entry.Name)
            $stream = $item.Open()
            try {
                $bytes = [byte[]]$entry.Bytes
                $stream.Write($bytes, 0, $bytes.Length)
            } finally {
                $stream.Dispose()
            }
        }
    } finally {
        $zip.Dispose()
    }
}

function Stop-SfxProcess([System.Diagnostics.Process]$Process) {
    if ($null -eq $Process) { return }
    if (-not $Process.HasExited) {
        try { $Process.Kill() } catch { }
        try { $Process.WaitForExit(5000) | Out-Null } catch { }
    }
    Get-Process -Name 'vane-sfx*' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
}

function Invoke-Sfx([string]$ExePath, [int]$TimeoutSec = 20) {
    $proc = Start-Process -FilePath $ExePath -PassThru -WindowStyle Hidden
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while (-not $proc.HasExited -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 200
    }
    $timedOut = -not $proc.HasExited
    if ($timedOut) { Stop-SfxProcess $proc }
    return @{ Process = $proc; TimedOut = $timedOut; ExitCode = $(if ($proc.HasExited) { $proc.ExitCode } else { $null }) }
}

$script:OriginalLocalAppData = $env:LOCALAPPDATA
Write-Log "Vane Windows E2E 开始，产物目录 $ArtifactDir"
Write-Log ("OS={0} USER={1}" -f [System.Environment]::OSVersion.VersionString, $env:USERNAME)

# ---------- 前端产物（Playwright 需要） ----------
Invoke-Logged 'ui-build' {
    if (-not (Test-Path -LiteralPath 'crates/app/ui/node_modules')) {
        npm --prefix crates/app/ui ci
        if ($LASTEXITCODE -ne 0) { throw 'npm ci 失败' }
    }
    if (-not (Test-Path -LiteralPath 'crates/app/ui/dist/index.html')) {
        npm --prefix crates/app/ui run build
        if ($LASTEXITCODE -ne 0) { throw '前端 build 失败' }
    }
}

# ---------- 真实 SFX ----------
$sfxWork = Join-Path $ArtifactDir 'sfx-work'
New-Item -ItemType Directory -Force -Path $sfxWork | Out-Null
$stubDir = Join-Path $sfxWork 'stub'
New-Item -ItemType Directory -Force -Path $stubDir | Out-Null
$stubExe = Join-Path $stubDir 'Vane.exe'
$stubSrc = Join-Path $stubDir 'stub.c'
Set-Content -LiteralPath $stubSrc -Value 'int main(void){return 0;}' -Encoding ascii

Invoke-Logged 'sfx-build-stub-and-payload' {
    gcc -O2 -s -o $stubExe $stubSrc
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $stubExe)) { throw '编译最小 Vane.exe 桩失败' }
    $kernelDir = Join-Path $stubDir 'kernels'
    New-Item -ItemType Directory -Force -Path $kernelDir | Out-Null
    Set-Content -LiteralPath (Join-Path $kernelDir 'mihomo.exe') -Value 'kernel' -Encoding ascii
    $script:GoodZip = Join-Path $sfxWork 'payload-good.zip'
    $stubBytes = [System.IO.File]::ReadAllBytes($stubExe)
    $kernelBytes = [System.IO.File]::ReadAllBytes((Join-Path $kernelDir 'mihomo.exe'))
    New-ZipWithEntries $script:GoodZip @(
        @{ Name = 'Vane.exe'; Bytes = $stubBytes },
        @{ Name = 'kernels/mihomo.exe'; Bytes = $kernelBytes }
    )
    $env:VANE_SFX_PAYLOAD = $script:GoodZip
    cargo build --release -p vane-sfx
    if ($LASTEXITCODE -ne 0) { throw '编译 vane-sfx（正常 payload）失败' }
    $script:GoodSfx = Join-Path $sfxWork 'vane-sfx-good.exe'
    Copy-Item -LiteralPath 'target\release\vane-sfx.exe' -Destination $script:GoodSfx -Force
}

Invoke-Logged 'sfx-normal-extract' {
    $local = Join-Path $sfxWork 'localapp-normal'
    New-Item -ItemType Directory -Force -Path $local | Out-Null
    $env:LOCALAPPDATA = $local
    $zipBytes = [System.IO.File]::ReadAllBytes($script:GoodZip)
    $tag = Get-ContentTag $zipBytes
    $dest = Join-Path $local "Vane\app\$tag"
    $run = Invoke-Sfx $script:GoodSfx 25
    if (-not (Test-Path -LiteralPath (Join-Path $dest 'Vane.exe'))) { throw "正常解压后缺少 Vane.exe: $dest" }
    if (-not (Test-Path -LiteralPath (Join-Path $dest 'kernels\mihomo.exe'))) { throw '正常解压后缺少 kernels/mihomo.exe' }
    $marker = Join-Path $dest '.vane-extract-complete'
    if (-not (Test-Path -LiteralPath $marker)) { throw '正常解压后缺少完成标记' }
    $markerText = (Get-Content -LiteralPath $marker -Raw).Trim()
    if ($markerText -ne $tag) { throw "完成标记不匹配: $markerText != $tag" }
    Write-Log "正常解压目录 $dest timedOut=$($run.TimedOut)"
}

Invoke-Logged 'sfx-recover-incomplete' {
    $local = Join-Path $sfxWork 'localapp-recover'
    New-Item -ItemType Directory -Force -Path $local | Out-Null
    $env:LOCALAPPDATA = $local
    $zipBytes = [System.IO.File]::ReadAllBytes($script:GoodZip)
    $tag = Get-ContentTag $zipBytes
    $dest = Join-Path $local "Vane\app\$tag"
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    Set-Content -LiteralPath (Join-Path $dest 'Vane.exe') -Value 'partial' -Encoding ascii
    # 故意不写完成标记，并留下半成品目录。
    $run = Invoke-Sfx $script:GoodSfx 25
    $exeBytes = [System.IO.File]::ReadAllBytes((Join-Path $dest 'Vane.exe'))
    $stubBytes = [System.IO.File]::ReadAllBytes($stubExe)
    if ($exeBytes.Length -ne $stubBytes.Length) { throw '中断恢复后 Vane.exe 仍是半成品' }
    if (-not (Test-Path -LiteralPath (Join-Path $dest 'kernels\mihomo.exe'))) { throw '中断恢复后缺少内核文件' }
    $marker = Join-Path $dest '.vane-extract-complete'
    if (-not (Test-Path -LiteralPath $marker)) { throw '中断恢复后缺少完成标记' }
    Write-Log "中断恢复完成 $dest timedOut=$($run.TimedOut)"
}

Invoke-Logged 'sfx-reject-zip-slip' {
    $evilZip = Join-Path $sfxWork 'payload-evil.zip'
    $escapeName = '../e2e-sfx-escape.txt'
    New-ZipWithEntries $evilZip @(
        @{ Name = $escapeName; Bytes = [System.Text.Encoding]::ASCII.GetBytes('escaped') },
        @{ Name = 'Vane.exe'; Bytes = [System.IO.File]::ReadAllBytes($stubExe) }
    )
    $env:VANE_SFX_PAYLOAD = $evilZip
    cargo build --release -p vane-sfx
    if ($LASTEXITCODE -ne 0) { throw '编译 vane-sfx（恶意 payload）失败' }
    $evilSfx = Join-Path $sfxWork 'vane-sfx-evil.exe'
    Copy-Item -LiteralPath 'target\release\vane-sfx.exe' -Destination $evilSfx -Force

    $local = Join-Path $sfxWork 'localapp-evil'
    New-Item -ItemType Directory -Force -Path $local | Out-Null
    $env:LOCALAPPDATA = $local
    $zipBytes = [System.IO.File]::ReadAllBytes($evilZip)
    $tag = Get-ContentTag $zipBytes
    $dest = Join-Path $local "Vane\app\$tag"
    $escapeOutside = Join-Path $local 'Vane\app\e2e-sfx-escape.txt'
    $run = Invoke-Sfx $evilSfx 12
    if (Test-Path -LiteralPath $escapeOutside) { throw "路径穿越写出了目标目录之外: $escapeOutside" }
    if (Test-Path -LiteralPath (Join-Path $dest '.vane-extract-complete')) { throw '非法 payload 不应写出完成标记' }
    if (Test-Path -LiteralPath (Join-Path $dest 'Vane.exe')) { throw '非法 payload 不应留下可用安装' }
    Write-Log "已拒绝路径穿越 timedOut=$($run.TimedOut) destExists=$(Test-Path $dest)"
}

Invoke-Logged 'sfx-unit-tests' {
    cargo test -p vane-sfx -- --nocapture
    if ($LASTEXITCODE -ne 0) { throw 'cargo test -p vane-sfx 失败' }
}

# SFX 实证会改写 LOCALAPPDATA；npm 在 Windows 上会把它当缓存根，必须还原。
$env:LOCALAPPDATA = $script:OriginalLocalAppData

# ---------- Playwright 前端 ----------
Invoke-Logged 'playwright-ui' {
    Push-Location scripts/e2e
    try {
        if (-not (Test-Path -LiteralPath 'node_modules/playwright')) {
            npm ci
            if ($LASTEXITCODE -ne 0) { throw '安装 Playwright 失败' }
        }
        npx playwright install chromium
        if ($LASTEXITCODE -ne 0) { throw '安装 Chromium 失败' }
    } finally {
        Pop-Location
    }
    $env:VANE_E2E_ARTIFACT_DIR = $ArtifactDir
    node scripts/e2e/playwright-ui.mjs
    if ($LASTEXITCODE -ne 0) { throw 'Playwright UI E2E 失败' }
    $shots = @(Get-ChildItem -LiteralPath (Join-Path $ArtifactDir 'screenshots') -Filter '*.png' -ErrorAction SilentlyContinue)
    if ($shots.Count -lt 5) { throw "截图不足，实际 $($shots.Count) 张" }
}

# ---------- Bombadil 平台探测（Windows 上记录实测结果，不作为本 job 失败条件） ----------
Invoke-Logged 'bombadil-windows-probe' {
    $probeLog = Join-Path $ArtifactDir 'bombadil-windows-probe.log'
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        Push-Location scripts/e2e
        try {
            $npmOut = npm install @antithesishq/bombadil@0.9.0 --no-save 2>&1 | Out-String
        } finally {
            Pop-Location
        }
        Set-Content -LiteralPath $probeLog -Value $npmOut -Encoding utf8
        $bin = Join-Path $root 'scripts\e2e\node_modules\.bin\bombadil.cmd'
        $linuxNote = '官方发行仅提供 linux-x64 与 darwin-aarch64 二进制，探索任务改在 ubuntu-latest job 执行。'
        if (-not (Test-Path -LiteralPath $bin)) {
            Add-Content -LiteralPath $probeLog -Value "Windows 未能安装 bombadil 可执行入口。$linuxNote"
            Write-Log 'Bombadil 在 windows-latest 不可用，已记录限制原因'
            return
        }
        $ver = & $bin --version 2>&1 | Out-String
        Add-Content -LiteralPath $probeLog -Value $ver
        if ($LASTEXITCODE -ne 0) {
            Add-Content -LiteralPath $probeLog -Value "Windows 上 bombadil 无法运行。$linuxNote"
            Write-Log 'Bombadil 在 windows-latest 无法运行，已记录限制原因'
            return
        }
        Add-Content -LiteralPath $probeLog -Value 'Windows 可运行 bombadil；本仓库仍把探索放在 ubuntu-latest，以保证 Chromium/官方二进制稳定。'
    } catch {
        Set-Content -LiteralPath $probeLog -Value ("Bombadil Windows 探测异常: {0}`n官方二进制不支持 Windows，探索改在 ubuntu-latest job。" -f $_.Exception.Message) -Encoding utf8
        Write-Log 'Bombadil Windows 探测异常，已记录限制原因'
    } finally {
        $ErrorActionPreference = $prev
    }
}

# ---------- ACL + TUN ----------
Invoke-Logged 'acl-and-tun-gates' {
    $aclLog = Join-Path $ArtifactDir 'acl-tun-report.log'
    $chunks = New-Object System.Collections.Generic.List[string]
    function Invoke-CargoTest([string]$Title, [string[]]$CargoArgs) {
        $chunks.Add("===== $Title =====") | Out-Null
        $output = & cargo @CargoArgs 2>&1 | Out-String
        $chunks.Add($output) | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "$Title 失败" }
        if ($output -notmatch 'test result: ok') { throw "$Title 未看到 test result: ok" }
    }
    Invoke-CargoTest 'file_acl' @('test','-p','vane-core-manager','file_acl','--','--nocapture')
    Invoke-CargoTest 'restore_reapplies_config_acl' @('test','-p','vane-core-manager','restore_reapplies_config_acl','--','--nocapture')
    Invoke-CargoTest 'restore_failure_cleans_config_and_leaves_kernel_stopped' @('test','-p','vane-core-manager','restore_failure_cleans_config_and_leaves_kernel_stopped','--','--nocapture')
    Invoke-CargoTest 'concurrent_snapshot_and_stop_do_not_deadlock' @('test','-p','vane-core-manager','concurrent_snapshot_and_stop_do_not_deadlock','--','--nocapture')
    Invoke-CargoTest 'tun_host' @('test','-p','vane-app','--test','tun_host','--','--nocapture')
    Invoke-CargoTest 'session' @('test','-p','vane-app','--test','session','--','--nocapture')
    Invoke-CargoTest 'lifecycle_lock' @('test','-p','vane-app','--test','lifecycle_lock','--','--nocapture')
    Invoke-CargoTest 'proxy_settings' @('test','-p','vane-app','--test','proxy_settings','--','--nocapture')
    $report = ($chunks -join "`n")
    Set-Content -LiteralPath $aclLog -Value $report -Encoding utf8
    if ($report -notmatch 'write_owner_only_creates_restricted_file') { throw 'ACL 报告缺少 write_owner_only_creates_restricted_file' }
    if ($report -notmatch 'restore_reapplies_config_acl') { throw 'ACL 报告缺少 restore_reapplies_config_acl' }
    if ($report -notmatch 'restore_failure_cleans_config_and_leaves_kernel_stopped') { throw '生命周期报告缺少 restore_failure_cleans_config_and_leaves_kernel_stopped' }
    if ($report -notmatch 'concurrent_snapshot_and_stop_do_not_deadlock') { throw '生命周期报告缺少 concurrent_snapshot_and_stop_do_not_deadlock' }
    if ($report -notmatch 'failed_replace_then_stop_releases_locks_and_clears_owned_proxy') { throw '会话报告缺少失败路径锁释放用例' }
    if ($report -notmatch 'documented_lock_order_completes_under_contention') { throw '锁顺序报告缺少 documented_lock_order_completes_under_contention' }
    if ($report -notmatch 'windows_enable_then_restore_returns_to_previous_system_proxy') { throw '系统代理报告缺少 Windows 恢复往返用例' }
    if ($report -notmatch 'token_file_') { throw 'TUN 报告缺少 token_file 用例' }
}

$summary = @()
$summary += 'Vane Windows E2E 汇总'
$summary += ("时间: {0}" -f (Get-Date -Format 'o'))
$summary += ("失败数: {0}" -f $script:Failures.Count)
$summary += ''
$summary += $script:Results
$summary += ''
$summary += '说明: Bombadil 官方二进制仅 linux-x64 / darwin-aarch64，Windows 探测结果见 bombadil-windows-probe.log；探索式 UI 在 ubuntu-latest job 执行。'
Set-Content -LiteralPath $summaryFile -Value $summary -Encoding utf8
Write-Log ("汇总已写入 {0}" -f $summaryFile)

if ($script:Failures.Count -gt 0) {
    Write-Log 'E2E 失败:'
    $script:Failures | ForEach-Object { Write-Log "  $_" }
    exit 1
}
Write-Log 'E2E 全部通过'
exit 0
