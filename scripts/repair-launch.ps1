param([string]$Executable = (Join-Path $PSScriptRoot '../Vane.exe'))
$ErrorActionPreference = 'Stop'
$Executable = (Resolve-Path $Executable).Path
# A Low integrity label inherited from a build folder prevents normal data writes.
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $arguments = '-NoProfile -ExecutionPolicy Bypass -File "{0}" -Executable "{1}"' -f $PSCommandPath, $Executable
    $process = Start-Process powershell.exe -Verb RunAs -ArgumentList $arguments -Wait -PassThru
    exit $process.ExitCode
}
& icacls.exe $Executable /setintegritylevel M
if ($LASTEXITCODE -ne 0) { throw 'Failed to set executable integrity level.' }
# 目录本身也要改：只改 EXE 的话，下次构建/复制出来的文件会再次继承 Low 标签。
$folder = Split-Path -Parent $Executable
& icacls.exe $folder /setintegritylevel M
if ($LASTEXITCODE -ne 0) { throw 'Failed to set folder integrity level.' }
# 整棵树递归清掉继承来的 Low：target/ 等子目录里已存在的文件也带着 Low，
# 不递归的话测试二进制/构建产物仍会以 Low 运行（ICMP、部分写入被拒）。
# /T 可能在个别占用/系统文件上失败（返回非 0），但不影响主体，故只提示不中断。
& icacls.exe $folder /setintegritylevel '(OI)(CI)M' /T /C /Q
if ($LASTEXITCODE -ne 0) {
    Write-Host "Recursive step finished with per-file errors (exit=$LASTEXITCODE); main tree is repaired."
}
Write-Host 'Repaired. Launch the application normally, without Run as administrator.'
