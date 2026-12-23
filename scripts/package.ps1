#Requires -Version 5.1
<#
.SYNOPSIS
    Vane 一键打包：前端构建 → Rust Release 编译 → 组装便携包 → ZIP + SHA256。

.DESCRIPTION
    在仓库内任意位置执行，自动完成从源码到可分发压缩包的全流程：

      1. 预检：Windows x64、cargo/rustc、MinGW、Node.js、kernels 内核文件；
      2. 前端：npm --prefix crates/app/ui run build（缺 node_modules 时自动 npm ci）；
      3. 后端：cargo build --release -p vane-app --features custom-protocol；
         自动把 TMP/TEMP 与 Tauri schema 输出重定向到 target/，规避
         Low Integrity 目录导致的「拒绝访问 (os error 5)」；
      4. 组装：dist/<包名>/ 放置 EXE、WebView2Loader.dll、MinGW 运行时 DLL、
         kernels/、README.md、LICENSE；
      5. 校验：必需文件齐全；node_modules / ui / WebView2 / *.pdb / *.log 不得出现；
      6. 压缩：tar.exe 生成 ZIP（条目使用 "/" 分隔，跨平台解压正常），
         并写 <zip>.sha256 校验文件（sha256sum 兼容格式）；
      7. 回写：新 EXE 同步到仓库根 Vane.exe（被运行中实例占用时仅告警，不算失败）；
      8. 启动：交互式终端下提示「按 L 启动」，直接打开本次最新包（回写成功用仓库根
         Vane.exe，否则用 dist/<包名>/Vane.exe）；其它键退出。

.PARAMETER Version
    版本号，用于产物命名与摘要输出。默认读取 crates/app/tauri.conf.json 的 version。

.PARAMETER OutputRoot
    产物根目录。默认 dist/（相对仓库根，已在 .gitignore 中忽略）。

.PARAMETER KernelDir
    内核与 geo 数据目录。默认 kernels/。

.PARAMETER SkipUiBuild
    跳过前端构建，直接复用 crates/app/ui/dist 现有产物（产物可能过期，仅调试用）。

.PARAMETER SkipBuild
    跳过前后端编译，仅用 target/release/vane-app.exe 组装并压缩。
    等价于旧版 package-native.ps1 的行为。

.PARAMETER ForceBuild
    忽略增量判断，强制重建前端与 Rust。默认情况下脚本会比较源文件与产物时间：
    前端源码未变则跳过 vite，Rust 源文件都早于 EXE 则跳过编译（省 1 分钟左右）。

.PARAMETER NoZip
    只生成包目录，不压缩、不算哈希。

.PARAMETER NoRootSync
    不把新 EXE 回写到仓库根 Vane.exe。

.PARAMETER KeepRunningApp
    回写根目录 EXE 时，如遇运行中的 Vane 占用文件，默认会自动结束该实例再替换；
    加此开关则保留运行实例（替换失败仅告警）。

.PARAMETER NoLaunchPrompt
    打包完成后不提示按键启动。默认在交互式终端下提示「按 L 启动最新包」，方便重新打包
    结束后直接拉起被结束的实例；CI 或输入被重定向时自动跳过。

.PARAMETER Force
    同名产物目录/压缩包已存在时覆盖。默认直接报错退出，避免误覆盖。

.PARAMETER LogPath
    打包过程日志路径。默认 target/logs/package-<时间戳>.log。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package.ps1
    标准全流程打包。

.EXAMPLE
    scripts\package.cmd
    双击运行（结束后暂停窗口），等价于上面的完整命令。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package.ps1 -SkipBuild -Force
    不重新编译，仅用现有 release 产物重新组装压缩包。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package.ps1 -Version 0.2.1 -NoRootSync
    指定版本号命名，且不回写根目录 EXE（适用于 EXE 正被运行占用时）。

.OUTPUTS
    System.Int32 退出码：
      0 成功；1 预检失败；2 前端构建失败；3 Rust 构建失败；4 组装/校验失败；5 压缩失败。

.NOTES
    适用平台：Windows 10/11 x64（本项目仅支持 Windows，Tauri 使用 WebView2）。
    环境依赖：PowerShell 5.1+、Rust stable（host x86_64-pc-windows-gnu）、MinGW-w64（gcc/ar）、
              Node.js >= 20 + npm、Windows 自带 tar.exe（缺失时回退 Compress-Archive）。
    产物命名：Vane-<Version>-win-x64-<yyyyMMdd-HHmmss>[.zip|.zip.sha256]
    完整文档：docs/packaging.md
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$OutputRoot = "dist",
    [string]$KernelDir = "kernels",
    [switch]$SkipUiBuild,
    [switch]$SkipBuild,
    [switch]$ForceBuild,
    [switch]$NoZip,
    [switch]$NoRootSync,
    [switch]$KeepRunningApp,
    [switch]$NoLaunchPrompt,
    [switch]$Force,
    [string]$LogPath
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$RepoRoot = Split-Path $PSScriptRoot -Parent
Set-Location $RepoRoot

$script:StartTime = Get-Date
# 根目录 EXE 是否已成功替换为本次产物（决定启动提示打开哪个路径）。
$script:RootSynced = $false
# 本次是否真的重建了前端。前端产物是被嵌进 EXE 的，
# 只要重建过，Rust 就必须重编，否则打出来的包还是旧界面。
$script:UiRebuilt = $false
$script:LogFile = if ($LogPath) { $LogPath } else {
    Join-Path $RepoRoot ("target/logs/package-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")
}
$script:NativeLog = $script:LogFile -replace "\.log$", ".native.log"
foreach ($p in @($script:LogFile, $script:NativeLog)) {
    $dir = Split-Path $p -Parent
    if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
}

# ------------------------------ 输出辅助 ------------------------------
# 步骤总数随开关变化：预检/组装/校验/压缩/同步为固定 5 步，
# 完整构建再各加前端与 Rust 两步。
$script:StepNo = 0
$script:StepTotal = 3   # 预检 + 组装 + 校验
if (-not $NoZip) { $script:StepTotal += 1 }
if (-not $NoRootSync) { $script:StepTotal += 1 }
if (-not $SkipBuild) {
    $script:StepTotal += 1
    if (-not $SkipUiBuild) { $script:StepTotal += 1 }
}
$script:ProgressId = 1
$script:RestartAfterSync = $false

function Write-Step {
    param([string]$Text)
    $script:StepNo++
    $pct = [int]([math]::Floor(($script:StepNo - 1) / $script:StepTotal * 100))
    Write-Host ("`n==> [{0}/{1}] {2}" -f $script:StepNo, $script:StepTotal, $Text) -ForegroundColor Cyan
    Write-Progress -Id $script:ProgressId -Activity "Vane 打包" `
        -Status ("[{0}/{1}] {2}" -f $script:StepNo, $script:StepTotal, $Text) -PercentComplete $pct
}
function Set-StageProgress {
    param([string]$Status, [int]$Percent)
    Write-Progress -Id $script:ProgressId -Activity "Vane 打包" -Status $Status -PercentComplete $Percent
}
function Write-Done {
    param([string]$Text)
    Write-Host "    [OK] $Text" -ForegroundColor Green
}
function Write-Note {
    param([string]$Text)
    Write-Host "    [..] $Text" -ForegroundColor DarkGray
}
function Write-Hint {
    param([string[]]$Hints)
    foreach ($h in $Hints) {
        if (-not [string]::IsNullOrWhiteSpace($h)) {
            Write-Host "    提示: $h" -ForegroundColor Yellow
        }
    }
}
# 打包结束后按 L 直接启动最新产物。仅交互式终端提示；CI / 重定向输入自动跳过。
# 回写成功时启动仓库根 Vane.exe（与日常使用路径一致），否则启动本次包目录里的 EXE。
function Invoke-LaunchPrompt {
    param([string]$ExePath)
    if ($NoLaunchPrompt) { return }
    if (-not [Environment]::UserInteractive) { return }
    $redirected = $true
    try { $redirected = [Console]::IsInputRedirected } catch { }
    if ($redirected) {
        Write-Note "非交互终端，跳过启动提示；可手动运行: $ExePath"
        return
    }
    if (-not (Test-Path -LiteralPath $ExePath)) {
        Write-Note "未找到可启动的 Vane.exe: $ExePath"
        return
    }
    Write-Host "`n按 L 启动最新打包的 Vane，按其它任意键退出..." -ForegroundColor Cyan
    try {
        $key = [Console]::ReadKey($true)
    } catch {
        Write-Note "当前终端不支持按键读取，跳过启动提示。"
        return
    }
    if ($key.Key -ne [ConsoleKey]::L) { return }
    try {
        # 注意：Windows PowerShell 5.1 的 Split-Path 不支持 -LiteralPath 与 -Parent 组合，
        # 会报「无法使用指定的命名参数解析参数集」，这里用 .NET API 取父目录。
        $workDir = [System.IO.Path]::GetDirectoryName($ExePath)
        Start-Process -FilePath $ExePath -WorkingDirectory $workDir | Out-Null
        Write-Host ("    [OK] 已启动: " + $ExePath) -ForegroundColor Green
    } catch {
        Write-Host ("    [失败] 启动失败: " + $_.Exception.Message) -ForegroundColor Red
    }
}
function Stop-Packaging {
    param([int]$Code, [string]$Title, [string[]]$Hints = @())
    try { Write-Progress -Id $script:ProgressId -Activity "Vane 打包" -Completed } catch { }
    Write-Host "`n[失败] $Title" -ForegroundColor Red
    Write-Hint $Hints
    if ($script:LogFile) { Write-Host "日志: $script:LogFile" -ForegroundColor DarkGray }
    exit $Code
}

# 原生命令执行：合并 stderr、落盘日志、回显控制台。
# Windows PowerShell 5.1 会把原生命令的 stderr 包装成 ErrorRecord（控制台显示红色
# NativeCommandError），而 cargo/npm 的进度本来就写在 stderr，容易被误判为失败。
# 解决：交给 cmd.exe 做 2>&1 重定向，PowerShell 只看到普通 stdout 文本。
function Quote-Arg {
    param([string]$Value)
    if ($Value -match '[\s"]') { return '"' + ($Value -replace '"', '\"') + '"' }
    return $Value
}
function Invoke-Native {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [string]$LogFile,
        [string]$ProgressLabel = "",
        [int]$ProgressPercent = -1
    )
    $exeName = Split-Path $FilePath -Leaf
    $cmdLine = $exeName
    if ($Arguments -and $Arguments.Count -gt 0) {
        $cmdLine += " " + (($Arguments | ForEach-Object { Quote-Arg $_ }) -join " ")
    }
    $cmdLine += " 2>&1"
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    # 日志用 UTF-8（Tee-Object 在 PS 5.1 默认写 UTF-16），并去掉 ANSI 颜色控制符，
    # 保证纯文本查看器可读。
    $ansi = [regex]'\x1b\[[0-9;]*m'
    $writer = New-Object System.IO.StreamWriter($LogFile, $true, (New-Object System.Text.UTF8Encoding($false)))
    $writer.AutoFlush = $true
    $tick = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        & cmd.exe /d /c $cmdLine | ForEach-Object {
            $line = $ansi.Replace([string]$_, '')
            Write-Host $line
            $writer.WriteLine($line)
            # 长任务（cargo）定期刷新进度条：显示已用时与最新一行输出
            if ($ProgressLabel -and $ProgressPercent -ge 0 -and $tick.ElapsedMilliseconds -ge 800) {
                $short = $line.Trim()
                if ($short.Length -gt 66) { $short = "..." + $short.Substring($short.Length - 63) }
                Set-StageProgress -Status ("[{0}/{1}] {2}  {3:mm\:ss}  {4}" -f $script:StepNo, $script:StepTotal, $ProgressLabel, $tick.Elapsed, $short) -Percent $ProgressPercent
                $tick.Restart()
            }
        }
        return $LASTEXITCODE
    } finally {
        $writer.Dispose()
        $ErrorActionPreference = $prev
    }
}
function Get-LogTail {
    param([string]$Path, [int]$Lines = 25)
    if (Test-Path $Path) { Get-Content -LiteralPath $Path -Tail $Lines }
}
# 结束仓库目录下的进程（主程序 + 内核）。强制结束 Vane.exe 会遗留子进程 mihomo，
# 它继续占用 2080/7890 等监听端口，导致下次启动报「端口被占用」。
function Stop-RepoProcesses {
    param([string]$Root, [string[]]$Names)
    $killed = @()
    foreach ($n in $Names) {
        $procs = Get-Process -Name $n -ErrorAction SilentlyContinue | Where-Object {
            try {
                $_.Path -and [System.IO.Path]::GetFullPath($_.Path).StartsWith($Root, [System.StringComparison]::OrdinalIgnoreCase)
            } catch { $false }
        }
        foreach ($p in @($procs)) {
            try {
                Stop-Process -Id $p.Id -Force -ErrorAction Stop
                $killed += ("{0}#{1}" -f $p.ProcessName, $p.Id)
            } catch { }
        }
    }
    return $killed
}
function Get-BuildHints {
    param([string]$Path)
    $hints = @()
    if (-not (Test-Path $Path)) { return $hints }
    $text = Get-Content -LiteralPath $Path -Raw
    if ($text -match "os error 5|拒绝访问|Access is denied") {
        $hints += "疑似 Low Integrity 目录拒写：确认 VANE_GEN_DIR 指向 target 下目录；仍失败时以管理员运行 scripts/repair-launch.ps1。"
    }
    if ($text -match "cannot find -l|ld\.exe: cannot find|linker.*not found") {
        $hints += "MinGW 链接器/库缺失：安装 MinGW-w64 并把 mingw64\bin 加入 PATH（rustc host 为 x86_64-pc-windows-gnu）。"
    }
    if ($text -match "EPERM|operation not permitted") {
        $hints += "文件被占用或无权限：关闭正在运行的 Vane、退出杀毒拦截后重试。"
    }
    if ($text -match "error\[E\d+\]") {
        $hints += "存在 Rust 编译错误：先执行 cargo check -p vane-app --features custom-protocol 定位。"
    }
    if ($text -match "npm ERR|vite.*error") {
        $hints += "前端构建失败：cd crates/app/ui && npm ci 后重试；代理环境请配置 npm registry。"
    }
    return $hints
}

# ------------------------------ 主流程 ------------------------------
Start-Transcript -Path $script:LogFile -Force | Out-Null
try {

Write-Step "预检环境"

if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
    Stop-Packaging 1 "本项目仅支持 Windows 10/11 x64，当前系统不是 Windows。" @("Tauri/WebView2、系统代理、TUN 均依赖 Windows API。")
}
if (-not [System.Environment]::Is64BitOperatingSystem) {
    Stop-Packaging 1 "需要 64 位 Windows。" @("32 位系统无法运行 WebView2 与 mihomo x64 内核。")
}
Write-Done "Windows x64"

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Stop-Packaging 1 "未找到 cargo。" @("安装 Rust stable：https://rustup.rs", "安装后重开终端再执行。")
}
$rustcInfo = (& rustc -vV) 2>&1
$rustHost = ($rustcInfo | Where-Object { $_ -like "host:*" }) -replace "^host:\s*", ""
Write-Done ("Rust " + ((& rustc --version) -replace '^rustc ', '') + " ($rustHost)")

if ($rustHost -like "*windows-gnu*") {
    if (-not (Get-Command gcc -ErrorAction SilentlyContinue)) {
        $winlibsRoot = Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Packages"
        $mingwBin = $null
        if (Test-Path $winlibsRoot) {
            $mingwBin = Get-ChildItem -LiteralPath $winlibsRoot -Directory -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like "BrechtSanders.WinLibs*" } |
                ForEach-Object { Join-Path $_.FullName "mingw64\bin" } |
                Where-Object { Test-Path (Join-Path $_ "gcc.exe") } |
                Select-Object -First 1
        }
        if ($mingwBin) {
            $env:PATH = "$mingwBin;$env:PATH"
            Write-Note "已加入 MinGW 到 PATH: $mingwBin"
        } else {
            Stop-Packaging 1 "GNU 工具链缺少 gcc/ar。" @("安装 MinGW-w64（如 WinLibs），把 mingw64\bin 加入 PATH 后重试。")
        }
    }
    if (-not (Get-Command ar -ErrorAction SilentlyContinue)) {
        Stop-Packaging 1 "GNU 工具链缺少 ar。" @("MinGW-w64 的 ar.exe 需在同一 PATH 中可用。")
    }
    Write-Done "MinGW-w64 gcc/ar"
}

$needNode = (-not $SkipBuild) -and (-not $SkipUiBuild)
if ($needNode) {
    # Windows 上优先用 npm.cmd：npm.ps1 由 PowerShell 解析执行，会把 npm 的 notice/stderr
    # 包装成 NativeCommandError（红色报错），并受执行策略影响。
    $script:NpmExe = "npm"
    $npmCmd = Get-Command npm.cmd -ErrorAction SilentlyContinue
    if ($npmCmd) {
        $script:NpmExe = $npmCmd.Source
    } elseif (-not (Get-Command npm -ErrorAction SilentlyContinue)) {
        Stop-Packaging 1 "未找到 npm（构建前端需要 Node.js >= 20）。" @("安装 Node.js LTS：https://nodejs.org", "或加 -SkipUiBuild 复用现有 ui/dist。")
    }
    $nodeVersion = (& node --version).TrimStart("v")
    $nodeMajor = [int]($nodeVersion.Split(".")[0])
    if ($nodeMajor -lt 20) {
        Stop-Packaging 1 "Node.js 版本过低（当前 $nodeVersion，需要 >= 20）。" @("升级 Node.js 后重试，或加 -SkipUiBuild 复用现有 ui/dist。")
    }
    Write-Done "Node.js $nodeVersion / npm $(& $script:NpmExe --version)"
}

$kernelPath = if ([System.IO.Path]::IsPathRooted($KernelDir)) { $KernelDir } else { Join-Path $RepoRoot $KernelDir }
$mihomo = Join-Path $kernelPath "mihomo.exe"
if (-not (Test-Path $mihomo)) {
    Stop-Packaging 1 "缺少内核文件: $mihomo" @("运行 scripts/fetch-kernels.ps1 自动下载 mihomo + GeoIP/GeoSite。", "或手动放入 kernels\mihomo.exe、geoip.dat、geosite.dat、wintun.dll。")
}
Write-Done "内核文件 $kernelPath"

foreach ($optional in @("geoip.dat", "geosite.dat", "wintun.dll")) {
    if (-not (Test-Path (Join-Path $kernelPath $optional))) {
        Write-Note "警告：缺少 $optional（应用可运行，但对应能力会降级）"
    }
}

$releaseDir = Join-Path $RepoRoot "target/release"
$builtExe = Join-Path $releaseDir "vane-app.exe"

if ($SkipBuild -and -not (Test-Path $builtExe)) {
    Stop-Packaging 1 "target/release/vane-app.exe 不存在，无法用 -SkipBuild 打包。" @("去掉 -SkipBuild 重新编译，或先执行 cargo build --release -p vane-app --features custom-protocol。")
}

# 增量判定：靠「内容指纹」，不用时间戳。
#
# 早期实现比较「源码修改时间 vs dist 修改时间」，被真实踩过两次：
#   1. 前端：11 号生成的 dist 比源码新之后，条件永远成立，之后改样式再也不重建，
#      打出来的包一直是旧界面（而 Rust 侧同样判「未变更」，两层跳过叠加）；
#   2. 时间戳会被 checkout / 复制 / 同步工具 / 编辑器保留 mtime 篡改，
#      同一份内容也可能被判定为「变过」。
# 内容指纹只看字节：内容没变就是没变，内容变了必然触发重建。
function Get-Fingerprint {
    param([string[]]$Files)
    # 按相对路径排序后再算：目录遍历顺序依赖文件系统，不排序会让同一份源码
    # 算出两个指纹，退化成「每次都重建」。
    $rel = @($Files |
        Where-Object { $_ -and (Test-Path -LiteralPath $_) } |
        ForEach-Object {
            $full = (Get-Item -LiteralPath $_).FullName
            $full.Substring([Math]::Min($RepoRoot.Length + 1, $full.Length)).Replace("\", "/")
        } |
        Sort-Object)
    if ($rel.Count -eq 0) { return "empty" }
    $all = New-Object System.Text.StringBuilder
    foreach ($r in $rel) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $RepoRoot $r) -Algorithm SHA256).Hash
        [void]$all.Append($r).Append(":").Append($hash).Append("`n")
    }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($all.ToString())
        return ([System.BitConverter]::ToString($sha.ComputeHash($bytes)) -replace '-', '').ToLowerInvariant()
    } finally { $sha.Dispose() }
}

$uiDir = Join-Path $RepoRoot "crates/app/ui"
$uiDist = Join-Path $uiDir "dist"
$uiIndex = Join-Path $uiDist "index.html"
# 指纹落盘位置：放进 dist 里，和产物同生共死（删 dist 就等于强制重建）。
$uiStampFile = Join-Path $uiDist ".build-stamp"

# 只盯真正影响产物的文件：src/ 与构建配置。
# 早先遍历整个 ui 目录（含 node_modules 两万多个文件），每次打包白花好几秒。
$uiSources = @()
foreach ($uiRoot in @((Join-Path $uiDir "src"))) {
    if (Test-Path -LiteralPath $uiRoot) {
        $uiSources += @(Get-ChildItem -LiteralPath $uiRoot -Recurse -File -ErrorAction SilentlyContinue |
            ForEach-Object { $_.FullName })
    }
}
foreach ($uiFile in @("package.json", "package-lock.json", "vite.config.ts", "tsconfig.json", "index.html")) {
    $path = Join-Path $uiDir $uiFile
    if (Test-Path -LiteralPath $path) { $uiSources += $path }
}
$uiFingerprint = Get-Fingerprint $uiSources
$uiStamp = if (Test-Path -LiteralPath $uiStampFile) {
    ((Get-Content -LiteralPath $uiStampFile -Raw) -replace '\s', '')
} else { "" }
# 三种情况都必须重建：产物缺失、没有指纹（旧版本产物）、指纹不一致。
$uiUpToDate = (Test-Path -LiteralPath $uiIndex) -and $uiStamp -and ($uiStamp -eq $uiFingerprint)
if (-not (Test-Path -LiteralPath $uiIndex)) {
    Write-Note "ui/dist 不存在（或已被删除），本次会重建前端"
} elseif (-not $uiStamp) {
    Write-Note "ui/dist 没有内容指纹（旧版本产物），本次会重建前端"
} elseif ($uiStamp -ne $uiFingerprint) {
    Write-Note "前端源码内容已变化（指纹不一致），本次会重建"
}

# Rust 侧源码：crates/*/src、crates/*/tests、构建脚本与配置。
# 注意：不要用 `Get-ChildItem -LiteralPath ... -Include`，PowerShell 会忽略
# -Include（该参数只对 -Path 生效），于是过滤失效、整棵目录都被当成
# 「Rust 源码」——改一个 .vue 文件也会触发完整的 release 编译。
$cargoRoots = @()
foreach ($crateDir in @(Get-ChildItem -LiteralPath (Join-Path $RepoRoot "crates") -Directory -ErrorAction SilentlyContinue)) {
    foreach ($sub in @("src", "tests")) {
        $path = Join-Path $crateDir.FullName $sub
        if (Test-Path -LiteralPath $path) { $cargoRoots += $path }
    }
}
$patchDir = Join-Path $RepoRoot "patch"
if (Test-Path -LiteralPath $patchDir) { $cargoRoots += $patchDir }
$cargoExtensions = @(".rs", ".toml", ".json", ".ico")
$cargoSources = @()
foreach ($root in $cargoRoots) {
    $cargoSources += @(Get-ChildItem -LiteralPath $root -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $cargoExtensions -contains $_.Extension.ToLowerInvariant() } |
        ForEach-Object { $_.FullName })
}
$cargoSources += @(
    (Join-Path $RepoRoot "Cargo.toml"),
    (Join-Path $RepoRoot "Cargo.lock"),
    (Join-Path $RepoRoot "crates/app/Cargo.toml"),
    (Join-Path $RepoRoot "crates/app/build.rs"),
    (Join-Path $RepoRoot "crates/app/tauri.conf.json"),
    $uiIndex
)
$cargoFingerprintInputs = @(
    (Join-Path $RepoRoot "Cargo.toml"),
    (Join-Path $RepoRoot "Cargo.lock"),
    (Join-Path $RepoRoot "crates/app/Cargo.toml"),
    (Join-Path $RepoRoot "crates/app/build.rs"),
    (Join-Path $RepoRoot "crates/app/tauri.conf.json"),
    $uiIndex,
    $uiStampFile
)
# Rust 侧的指纹同样只看内容；前端指纹参与其中，等价于「ui/dist 变了就重编」。
$cargoFingerprint = Get-Fingerprint ($cargoSources + $cargoFingerprintInputs)
$cargoStampFile = Join-Path $releaseDir ".build-stamp"
$cargoStamp = if (Test-Path -LiteralPath $cargoStampFile) {
    ((Get-Content -LiteralPath $cargoStampFile -Raw) -replace '\s', '')
} else { "" }
$cargoUpToDate = (Test-Path -LiteralPath $builtExe) -and $cargoStamp -and ($cargoStamp -eq $cargoFingerprint)

# ---------- 1. 前端 ----------
if (-not $SkipBuild -and -not $SkipUiBuild) {
    Write-Step "构建前端（vite）"
    if ($uiUpToDate -and -not $ForceBuild) {
        Write-Note "前端源码内容未变（指纹一致），跳过构建（-ForceBuild 强制重建）"
        $script:UiRebuilt = $false
    } else {
    if (-not (Test-Path (Join-Path $uiDir "node_modules"))) {
        Write-Note "node_modules 缺失，先执行 npm ci ..."
        $code = Invoke-Native -FilePath $script:NpmExe -Arguments @("ci", "--prefix", "crates/app/ui") -LogFile $script:NativeLog
        if ($code -ne 0) {
            Get-LogTail $script:NativeLog 20 | ForEach-Object { Write-Host $_ -ForegroundColor DarkGray }
            Stop-Packaging 2 "npm ci 失败（退出码 $code）。" (Get-BuildHints $script:NativeLog)
        }
    }
    $code = Invoke-Native -FilePath $script:NpmExe -Arguments @("--prefix", "crates/app/ui", "run", "build") -LogFile $script:NativeLog `
        -ProgressLabel "构建前端" -ProgressPercent ([int](($script:StepNo - 1) / $script:StepTotal * 100))
    if ($code -ne 0) {
        Get-LogTail $script:NativeLog 25 | ForEach-Object { Write-Host $_ -ForegroundColor DarkGray }
        Stop-Packaging 2 "前端构建失败（退出码 $code）。" (Get-BuildHints $script:NativeLog)
    }
    if (-not (Test-Path (Join-Path $uiDist "index.html"))) {
        Stop-Packaging 2 "前端产物缺失：$uiDist\index.html" @("检查 vite.config.ts 的 outDir 配置。")
    }
    # 构建成功才写指纹：构建失败时指纹保持旧值，下次仍会重试。
    Set-Content -LiteralPath $uiStampFile -Value $uiFingerprint -Encoding ASCII -NoNewline
    $uiBundle = Get-ChildItem -LiteralPath (Join-Path $uiDist "assets") -Filter "*.js" -ErrorAction SilentlyContinue |
        Sort-Object Length -Descending | Select-Object -First 1
    $uiBundleName = if ($uiBundle) { $uiBundle.Name } else { "?" }
    Write-Done ("ui/dist 已生成（$uiBundleName）")
    $script:UiRebuilt = $true
    }
} else {
    Write-Note "跳过前端构建，使用现有 crates/app/ui/dist（可能过期）"
    $script:UiRebuilt = $false
}

# ---------- 2. Rust Release ----------
if (-not $SkipBuild) {
    Write-Step "编译 Rust Release（custom-protocol）"
    if ($cargoUpToDate -and -not $ForceBuild -and -not $script:UiRebuilt) {
        Write-Note "源码与前端产物内容均未变（指纹一致），跳过编译；-ForceBuild 可强制重建"
    } else {
        if ($script:UiRebuilt) {
            Write-Note "前端已重建 → 必须重编 Rust，把新界面嵌进 EXE"
        }
        $tmpDir = Join-Path $RepoRoot "target/tmp"
        $genDir = Join-Path $RepoRoot "target/gen-schemas"
        foreach ($d in @($tmpDir, $genDir)) {
            if (-not (Test-Path $d)) { New-Item -ItemType Directory -Force -Path $d | Out-Null }
        }
        $env:TMP = $tmpDir
        $env:TEMP = $tmpDir
        $env:VANE_GEN_DIR = $genDir
        # 前端已由本脚本构建，禁止 tauri-build 再跑 beforeBuildCommand（避免二次构建与 node 权限问题）。
        $env:VANE_SKIP_UI_BUILD = "1"
        Write-Note "TMP/TEMP -> target/tmp；Tauri schema -> target/gen-schemas"

        $code = Invoke-Native -FilePath "cargo" -Arguments @("build", "--release", "-p", "vane-app", "--features", "custom-protocol") -LogFile $script:NativeLog `
            -ProgressLabel "编译 Rust Release" -ProgressPercent ([int](($script:StepNo - 1) / $script:StepTotal * 100))
        if ($code -ne 0) {
            Get-LogTail $script:NativeLog 30 | ForEach-Object { Write-Host $_ -ForegroundColor DarkGray }
            Stop-Packaging 3 "Rust Release 编译失败（退出码 $code）。" (Get-BuildHints $script:NativeLog)
        }
        if (-not (Test-Path $builtExe)) {
            Stop-Packaging 3 "编译结束但未找到 $builtExe。" @("检查 crate 名与 features 是否正确。")
        }
        # 编译成功才写指纹；记录的是「本次参与判定的输入」，下次内容不变才会跳过。
        Set-Content -LiteralPath $cargoStampFile -Value $cargoFingerprint -Encoding ASCII -NoNewline
        Write-Done ("vane-app.exe " + [math]::Round(((Get-Item $builtExe).Length / 1MB), 1) + " MB")
    }
}

# ---------- 3. 版本与命名 ----------
if (-not $Version) {
    $confPath = Join-Path $RepoRoot "crates/app/tauri.conf.json"
    if (Test-Path $confPath) { $Version = (Get-Content -LiteralPath $confPath -Raw | ConvertFrom-Json).version }
    if (-not $Version) { $Version = "0.0.0" }
}
$Version = ($Version -replace '[^\w\.\-]', '-')

$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$pkgName = "Vane-$Version-win-x64-$stamp"
$outRoot = if ([System.IO.Path]::IsPathRooted($OutputRoot)) { $OutputRoot } else { Join-Path $RepoRoot $OutputRoot }
$staging = Join-Path $outRoot $pkgName

Write-Step "组装便携包"
Write-Note "目标目录: $staging"

if (Test-Path $staging) {
    if ($Force) { Remove-Item -LiteralPath $staging -Recurse -Force }
    else { Stop-Packaging 4 "产物目录已存在: $staging" @("加 -Force 覆盖，或稍后重试（命名含秒级时间戳）。") }
}
New-Item -ItemType Directory -Force -Path $staging | Out-Null

Copy-Item -LiteralPath $builtExe -Destination (Join-Path $staging "Vane.exe") -Force

$loader = Join-Path $releaseDir "WebView2Loader.dll"
if (-not (Test-Path $loader)) {
    $loader = Join-Path $RepoRoot "WebView2Loader.dll"
    if (Test-Path $loader) { Write-Note "target/release 无 WebView2Loader.dll，改用仓库根同名文件" }
}
if (-not (Test-Path $loader)) {
    Stop-Packaging 4 "缺少 WebView2Loader.dll（Tauri 必需）。" @("从 WebView2 SDK 获取后放到仓库根或 target/release。")
}
Copy-Item -LiteralPath $loader -Destination (Join-Path $staging "WebView2Loader.dll") -Force

foreach ($doc in @("README.md", "LICENSE")) {
    $src = Join-Path $RepoRoot $doc
    if (Test-Path $src) { Copy-Item -LiteralPath $src -Destination (Join-Path $staging $doc) -Force }
}
if (-not (Test-Path (Join-Path $staging "README.md"))) {
    Stop-Packaging 4 "缺少 README.md。" @("仓库根 README.md 是分发包的一部分。")
}

# GNU 运行时 DLL：优先取 release 目录，其次从 PATH 解析。
foreach ($dll in @("libgcc_s_seh-1.dll", "libstdc++-6.dll", "libwinpthread-1.dll")) {
    $local = Join-Path $releaseDir $dll
    if (Test-Path $local) {
        Copy-Item -LiteralPath $local -Destination $staging -Force
        continue
    }
    $cmd = Get-Command $dll -ErrorAction SilentlyContinue
    if ($cmd) { Copy-Item -LiteralPath $cmd.Source -Destination $staging -Force }
}
if (-not (Test-Path (Join-Path $staging "libwinpthread-1.dll"))) {
    Write-Note "警告：未找到 MinGW 运行时 DLL（目标机可能缺少 libgcc/libstdc++/libwinpthread）"
}

$kernelOut = Join-Path $staging "kernels"
New-Item -ItemType Directory -Force -Path $kernelOut | Out-Null
foreach ($name in @("mihomo.exe", "geoip.dat", "geosite.dat", "wintun.dll", "LICENSE", "LICENSE-Wintun")) {
    $src = Join-Path $kernelPath $name
    if (Test-Path $src) { Copy-Item -LiteralPath $src -Destination $kernelOut -Force }
    else { Write-Note "警告：kernels\$name 缺失，未打入包内" }
}

# ---------- 4. 校验 ----------
Write-Step "校验包内容"

$required = @(
    "Vane.exe",
    "WebView2Loader.dll",
    "README.md",
    "kernels/mihomo.exe"
)
$missing = @()
foreach ($rel in $required) {
    if (-not (Test-Path (Join-Path $staging $rel))) { $missing += $rel }
}
if ($missing.Count -gt 0) {
    Stop-Packaging 4 ("包内缺少必需文件: " + ($missing -join ", ")) @("检查 kernels/ 与 target/release 产物。")
}

$exeInfo = Get-Item (Join-Path $staging "Vane.exe")
if ($exeInfo.Length -lt 1MB) {
    Stop-Packaging 4 ("Vane.exe 体积异常（" + $exeInfo.Length + " 字节），疑似构建产物损坏。") @("重新执行完整打包（去掉 -SkipBuild）。")
}

$forbidden = Get-ChildItem -LiteralPath $staging -Recurse -Force |
    Where-Object {
        $_.Name -match '^(node_modules|ui|WebView2|src|target|\.git)$' -or
        $_.Extension -in @(".pdb", ".ilk", ".log", ".rlib", ".rmeta", ".d")
    }
if ($forbidden) {
    $list = ($forbidden | Select-Object -First 10 | ForEach-Object { $_.FullName }) -join "`n"
    Stop-Packaging 4 "包内出现排除项（不应分发）：`n$list" @("检查组装白名单，勿整目录复制。")
}

# 界面自检：EXE 里的前端产物必须与当前 ui/dist 一致。
# 这条检查专门拦「源码改了、打出来的包还是旧界面」——增量判定出错时
# 此前只表现为用户装上新包却看不到改动，很难归因。
$uiAssets = @(Get-ChildItem -LiteralPath (Join-Path $uiDist "assets") -Filter "index-*" -File -ErrorAction SilentlyContinue |
    ForEach-Object { $_.Name })
if ($uiAssets.Count -gt 0) {
    $exeBytes = [System.IO.File]::ReadAllBytes((Join-Path $staging "Vane.exe"))
    $exeText = [System.Text.Encoding]::ASCII.GetString($exeBytes)
    $absent = @($uiAssets | Where-Object { -not $exeText.Contains($_) })
    if ($absent.Count -gt 0) {
        Stop-Packaging 4 ("EXE 内没有当前前端产物：" + ($absent -join ", ")) @(
            "界面源码改了但 EXE 未重编：用 -ForceBuild 重新打包。",
            "若刚改过样式仍报错，检查 crates/app/ui/dist 是否被跳过构建后的旧产物占用。"
        )
    }
    Write-Done ("界面自检通过（EXE 内嵌 " + ($uiAssets -join ", ") + "）")
} else {
    Write-Note "警告：ui/dist/assets 下没有 index-* 产物，跳过界面自检"
}
Write-Done ("必需文件齐全，EXE " + [math]::Round($exeInfo.Length / 1MB, 1) + " MB")

# ---------- 5. 压缩与哈希 ----------
$zipPath = "$staging.zip"
$exeHash = (Get-FileHash -LiteralPath (Join-Path $staging "Vane.exe") -Algorithm SHA256).Hash

if (-not $NoZip) {
    Write-Step "生成 ZIP 与 SHA256"
    if (Test-Path $zipPath) {
        if ($Force) { Remove-Item -LiteralPath $zipPath -Force }
        else { Stop-Packaging 5 "压缩包已存在: $zipPath" @("加 -Force 覆盖。") }
    }

    $tar = Get-Command tar.exe -ErrorAction SilentlyContinue
    if ($tar) {
        Push-Location $staging
        try {
            & tar.exe -a -c -f $zipPath *
            $tarCode = $LASTEXITCODE
        } finally { Pop-Location }
        if ($tarCode -ne 0) { Stop-Packaging 5 "tar 压缩失败（退出码 $tarCode）。" @("检查磁盘空间与文件占用。") }
        # 归档可读性校验：列出条目成功才算压缩完成（拦截磁盘写坏/占用导致的半截包）。
        $null = & tar.exe -tf $zipPath
        if ($LASTEXITCODE -ne 0) { Stop-Packaging 5 "ZIP 完整性校验失败（tar -tf 退出码 $LASTEXITCODE）。" @("删除该 zip 后重新打包。") }
        Write-Done "ZIP 已生成（bsdtar，路径分隔符 /）"
    } else {
        Write-Note "未找到 tar.exe，回退 Compress-Archive"
        Compress-Archive -Path (Join-Path $staging "*") -DestinationPath $zipPath -Force
        Write-Done "ZIP 已生成（Compress-Archive）"
    }

    $zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash
    "$zipHash  $pkgName.zip" | Set-Content -LiteralPath "$zipPath.sha256" -Encoding ASCII
    Write-Done "SHA256 校验文件已写入"
}

# ---------- 5.5 清理旧产物 ----------
# dist/ 与 target/logs 只增不减：每次打包要塞进 ~90MB 的内核与 geo 数据，
# 攒几次就能吃掉几百 MB。只保留最近的若干份，其余删除。
$KeepDist = 3
$KeepLogs = 10
try {
    $oldDirs = @(Get-ChildItem -LiteralPath $outRoot -Directory -Filter "Vane-*" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -Skip $KeepDist)
    foreach ($dir in $oldDirs) {
        Remove-Item -LiteralPath $dir.FullName -Recurse -Force -ErrorAction SilentlyContinue
        $zip = "$($dir.FullName).zip"
        if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue }
        $sha = "$zip.sha256"
        if (Test-Path -LiteralPath $sha) { Remove-Item -LiteralPath $sha -Force -ErrorAction SilentlyContinue }
    }
    if ($oldDirs.Count -gt 0) {
        Write-Note ("已清理旧产物 " + $oldDirs.Count + " 份（保留最近 $KeepDist 份）")
    }
} catch { Write-Note ("清理旧产物失败（可忽略）: " + $_.Exception.Message) }

$logDir = Join-Path $RepoRoot "target/logs"
if (Test-Path -LiteralPath $logDir) {
    $oldLogs = @(Get-ChildItem -LiteralPath $logDir -File -Filter "package-*.log" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -Skip $KeepLogs)
    foreach ($log in $oldLogs) { Remove-Item -LiteralPath $log.FullName -Force -ErrorAction SilentlyContinue }
    if ($oldLogs.Count -gt 0) { Write-Note ("已清理旧打包日志 " + $oldLogs.Count + " 个") }
}

# ---------- 6. 回写根目录 EXE ----------
if (-not $NoRootSync) {
    Write-Step "同步根目录 Vane.exe"
    $rootExe = Join-Path $RepoRoot "Vane.exe"
    $srcExe = Join-Path $staging "Vane.exe"

    # 根目录已是同一构建：跳过同步。否则会为了覆盖文件去结束运行中的实例——
    # 内容一致时这份打断毫无意义（此前两次打包都因此断掉了正在使用的代理）。
    if ((Test-Path -LiteralPath $rootExe) -and
        ((Get-FileHash -LiteralPath $rootExe -Algorithm SHA256).Hash -eq $exeHash)) {
        Write-Done "根目录 Vane.exe 与本次构建一致，跳过同步"
    } else {
    $copied = $false
    # 先直接覆盖；失败通常是实例正在运行占用 EXE，重试 3 次。
    for ($i = 1; $i -le 3 -and -not $copied; $i++) {
        try {
            Copy-Item -LiteralPath $srcExe -Destination $rootExe -Force
            $copied = $true
        } catch {
            Start-Sleep -Milliseconds 700
        }
    }
    # 仍失败：结束占用根目录 EXE 的运行中实例（默认行为，-KeepRunningApp 可关闭）。
    if (-not $copied -and -not $KeepRunningApp) {
        $running = @(Get-Process -Name "Vane" -ErrorAction SilentlyContinue | Where-Object {
            try { $_.Path -and ([System.IO.Path]::GetFullPath($_.Path) -eq $rootExe) } catch { $false }
        })
        if ($running.Count -gt 0) {
            Write-Note ("根目录 EXE 被运行中实例占用（PID " + (($running | ForEach-Object { $_.Id }) -join ", ") + "），自动结束实例后替换")
            $killed = @()
            foreach ($proc in $running) {
                try {
                    Stop-Process -Id $proc.Id -Force -ErrorAction Stop
                    $killed += ("{0}#{1}" -f $proc.ProcessName, $proc.Id)
                } catch { }
            }
            Start-Sleep -Milliseconds 900
            # 主进程被强杀后内核进程会变孤儿，必须一并清理，否则端口仍被占用。
            $killed += Stop-RepoProcesses -Root $RepoRoot -Names @("mihomo")
            if ($killed.Count -gt 0) { Write-Note ("已结束进程: " + ($killed -join ", ")) }
            # 打断用户的运行状态就要负责恢复：替换成功后自动拉起新构建
            #（应用若开启「启动时自动连接」会自动恢复代理）。
            $script:RestartAfterSync = $true
            $leftover = @(Get-Process -Name "mihomo" -ErrorAction SilentlyContinue | Where-Object {
                try { $_.Path -and [System.IO.Path]::GetFullPath($_.Path).StartsWith($RepoRoot, [System.StringComparison]::OrdinalIgnoreCase) } catch { $false }
            })
            if ($leftover.Count -gt 0) {
                Write-Note ("警告：仍有内核进程未结束（PID " + (($leftover | ForEach-Object { $_.Id }) -join ", ") + "），2080/7890 端口可能仍被占用，请以管理员身份手动结束。")
            }
            # 强杀进程后文件锁的释放有延迟（Windows 仍持有映像映射），
            # 这里多试几次：只试一次会留下「旧 EXE 躺在根目录」的坑——
            # 用户随后从根目录启动，拿到的还是上一次的旧程序。
            for ($i = 1; $i -le 10 -and -not $copied; $i++) {
                try {
                    Copy-Item -LiteralPath $srcExe -Destination $rootExe -Force
                    $copied = $true
                } catch {
                    Start-Sleep -Milliseconds 500
                }
            }
        }
    }
    if ($copied) {
        $script:RootSynced = $true
        $rootHash = (Get-FileHash -LiteralPath $rootExe -Algorithm SHA256).Hash
        Write-Done ("已更新仓库根 Vane.exe（" + $rootHash.Substring(0, 12) + "…）")
    } else {
        Write-Host "    [!!] 根目录 Vane.exe 仍被占用或无权限，未替换。" -ForegroundColor Yellow
        Write-Host "    [!!] 根目录里还是旧版本，直接启动它会看不到本次改动！" -ForegroundColor Yellow
        Write-Host ("    [!!] 请改用本次产物：" + $srcExe) -ForegroundColor Yellow
        Write-Note "关闭正在运行的 Vane 后重试，或加 -KeepRunningApp 保留运行实例。"
    }
    }
}

# 替换文件时结束过运行实例：自动用新构建拉起，恢复被打断的使用。
# （应用若开启「启动时自动连接」会自动恢复代理连接。）
if ($script:RestartAfterSync) {
    try {
        Start-Process -FilePath $rootExe -WorkingDirectory $RepoRoot | Out-Null
        Write-Done "已自动重启 Vane（原实例为替换文件而结束）"
    } catch {
        Write-Note ("自动重启失败: " + $_.Exception.Message + "；请手动启动 $rootExe")
    }
}

# ---------- 7. 摘要 ----------
Set-StageProgress -Status ("[{0}/{0}] 完成" -f $script:StepTotal) -Percent 100
$elapsed = (Get-Date) - $script:StartTime
Write-Host "`n打包完成" -ForegroundColor Green
Write-Host ("  版本     : " + $Version)
Write-Host ("  包目录   : " + $staging)
if (-not $NoZip) {
    Write-Host ("  压缩包   : " + $zipPath)
    Write-Host ("  ZIP SHA256: " + $zipHash)
}
Write-Host ("  EXE SHA256: " + $exeHash)
if (-not $NoZip) {
    Write-Host ("  压缩包体积: " + [math]::Round(((Get-Item $zipPath).Length / 1MB), 1) + " MB")
}
Write-Host ("  耗时     : " + [math]::Round($elapsed.TotalSeconds, 1) + " 秒")
Write-Host ("  日志     : " + $script:LogFile)
Write-Host "`n提示：分发包解压后直接运行 Vane.exe；目标机需已安装 WebView2 Runtime。" -ForegroundColor DarkGray

Write-Progress -Id $script:ProgressId -Activity "Vane 打包" -Completed

# 重新打包会结束运行中的实例（回写根 EXE 时），这里给一个按键直接拉起最新包。
# 若同步时因替换文件结束过实例，已经自动拉起新构建：跳过提示，避免二次启动。
$launchExe = if ($script:RootSynced) {
    Join-Path $RepoRoot "Vane.exe"
} else {
    Join-Path $staging "Vane.exe"
}
if ($script:RestartAfterSync) {
    Write-Note "已自动重启 Vane（原实例为替换文件而结束）"
} else {
    Invoke-LaunchPrompt -ExePath $launchExe
}
exit 0

} finally {
    try { Stop-Transcript | Out-Null } catch { }
}
