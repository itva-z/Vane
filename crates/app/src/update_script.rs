//! 替换脚本：应用退出后由独立 PowerShell 进程覆盖安装目录并重启。
//!
//! 运行中的 EXE 与已加载的 DLL 在 Windows 上无法替换，复制必须发生在进程退出之后。

use std::path::Path;

pub struct Plan<'a> {
    pub pid: u32,
    pub install_dir: &'a Path,
    pub staging_dir: &'a Path,
    pub exe_name: &'a str,
    pub log_path: &'a Path,
}

pub fn render(plan: &Plan) -> String {
    let staging = quote(plan.staging_dir);
    let install = quote(plan.install_dir);
    let exe = plan.exe_name.replace('\'', "''");
    let log = quote(plan.log_path);
    format!(
        "\
$ErrorActionPreference = 'Stop'
$targetPid = {pid}
$deadline = (Get-Date).AddSeconds(120)
while (((Get-Date) -lt $deadline) -and (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{
  Start-Sleep -Milliseconds 300
}}
try {{
  Get-ChildItem -LiteralPath {staging} -Force | Copy-Item -Destination {install} -Recurse -Force
  Start-Process -FilePath (Join-Path {install} '{exe}') -WorkingDirectory {install}
  Set-Content -LiteralPath {log} -Value 'ok' -Encoding UTF8
}} catch {{
  Set-Content -LiteralPath {log} -Value ('failed: ' + $_.Exception.Message) -Encoding UTF8
}}
Remove-Item -LiteralPath {staging} -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
",
        pid = plan.pid,
    )
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}
