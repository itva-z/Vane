#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][uri]$Url,
    [Parameter(Mandatory)][ValidateSet('single', 'parallel', 'idle', 'tun')][string]$Label,
    [ValidateSet('proxy', 'direct')][string]$Route = 'proxy',
    [string]$Proxy = 'http://127.0.0.1:1080',
    [ValidateRange(1, 64)][int]$Connections = 1,
    [ValidateRange(1, 10000)][int]$Rounds = 3,
    [ValidateRange(1, 3600)][int]$TimeoutSeconds = 60,
    [ValidateRange(1, 300)][int]$ConnectTimeoutSeconds = 10,
    [string]$RunId = ([guid]::NewGuid().ToString('N')),
    [string]$OutputDirectory = '.\perf-results',
    [string]$Notes = ''
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'This script requires Windows.' }
if ($Url.Scheme -notin @('http', 'https')) { throw 'Url must use HTTP or HTTPS.' }
if ($RunId -notmatch '^[a-zA-Z0-9_-]+$') { throw 'Invalid RunId.' }
if ($Route -eq 'proxy') {
    $proxyUri = $null
    if (![uri]::TryCreate($Proxy, [UriKind]::Absolute, [ref]$proxyUri) -or $proxyUri.Scheme -notin @('http', 'https', 'socks5', 'socks5h')) { throw 'Proxy must be an HTTP(S) or SOCKS5(h) URI.' }
}
# Start-Process joins arguments on Windows; reject quotes and whitespace rather than misquote them.
foreach ($value in @($Url.AbsoluteUri, $Proxy)) {
    if ($value -match '[\s"\r\n]') { throw 'URL/proxy must not contain quotes or whitespace; percent-encode URL characters.' }
}
$curl = (Get-Command curl.exe -ErrorAction Stop).Source
$curlVersion = (& $curl --version | Select-Object -First 1)
$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$prefix = Join-Path $OutputDirectory "$RunId-$Label"
foreach ($suffix in @('-throughput.csv', '-throughput.json')) {
    if (Test-Path "$prefix$suffix") { throw "Output already exists: $prefix$suffix" }
}
$temp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $temp
$rows = New-Object 'System.Collections.Generic.List[object]'
$active = New-Object 'System.Collections.Generic.List[object]'
$startedUtc = [DateTime]::UtcNow
$clock = [Diagnostics.Stopwatch]::StartNew()
try {
    for ($round = 1; $round -le $Rounds; $round++) {
        $active.Clear()
        for ($connection = 1; $connection -le $Connections; $connection++) {
            $out = Join-Path $temp "$round-$connection.out"
            $err = Join-Path $temp "$round-$connection.err"
            # --disable must be first: ignore user curlrc; explicit noproxy overrides environment.
            $argsList = @('--disable', '--silent', '--show-error', '--fail', '--location', '--max-redirs', '5',
                '--proto', '=http,https', '--proto-redir', '=http,https', '--output', 'NUL',
                '--max-time', "$TimeoutSeconds", '--connect-timeout', "$ConnectTimeoutSeconds",
                '--write-out', '%{http_code}|%{size_download}|%{time_total}|%{speed_download}|%{time_starttransfer}')
            if ($Route -eq 'proxy') { $argsList += @('--proxy', $Proxy, '--noproxy', '""') }
            else { $argsList += @('--noproxy', '*') }
            $argsList += @('--url', $Url.AbsoluteUri)
            $child = Start-Process -FilePath $curl -ArgumentList $argsList -NoNewWindow -PassThru -RedirectStandardOutput $out -RedirectStandardError $err
            # Cache the process handle before a short-lived curl exits (Windows PowerShell 5.1).
            $null = $child.Handle
            $active.Add(@{ process = $child; connection = $connection; output = $out; error = $err })
        }
        foreach ($item in $active) {
            $item.process.WaitForExit()
            # WaitForExit populates ExitCode using the cached handle.
            $exitCode = $item.process.ExitCode
            $parts = (([string](Get-Content $item.output -Raw)).Trim() -split '\|')
            $status = 0; $bytes = 0.0; $seconds = 0.0; $speed = 0.0; $ttfb = 0.0
            $parsed = $false
            if ($parts.Count -eq 5) {
                $culture = [Globalization.CultureInfo]::InvariantCulture
                try {
                    $status = [int]$parts[0]; $bytes = [double]::Parse($parts[1], $culture)
                    $seconds = [double]::Parse($parts[2], $culture); $speed = [double]::Parse($parts[3], $culture)
                    $ttfb = [double]::Parse($parts[4], $culture); $parsed = $true
                } catch { }
            }
            $rows.Add([pscustomobject][ordered]@{
                runId = $RunId; label = $Label; round = $round; connection = $item.connection
                timestampUtc = [DateTime]::UtcNow.ToString('o'); exitCode = $exitCode
                success = ($exitCode -eq 0 -and $parsed -and $status -ge 200 -and $status -lt 300)
                httpStatus = $status; downloadedBytes = $bytes; totalSeconds = $seconds
                bytesPerSecond = $speed; timeToFirstByteSeconds = $ttfb
                error = [string](Get-Content $item.error -Raw)
            })
            $item.process.Dispose()
        }
        $active.Clear()
    }
    $clock.Stop()
    $successful = @($rows | Where-Object success)
    $successfulBytes = [double]($successful | Measure-Object downloadedBytes -Sum).Sum
    $rows | Export-Csv "$prefix-throughput.csv" -NoTypeInformation -Encoding UTF8
    [ordered]@{
        schemaVersion = 1; runId = $RunId; label = $Label; notes = $Notes
        startedUtc = $startedUtc.ToString('o'); finishedUtc = [DateTime]::UtcNow.ToString('o'); curlVersion = $curlVersion
        url = $Url.AbsoluteUri; route = $Route; proxy = $(if ($Route -eq 'proxy') { $Proxy } else { $null })
        connections = $Connections; rounds = $Rounds; timeoutSeconds = $TimeoutSeconds; connectTimeoutSeconds = $ConnectTimeoutSeconds
        wallSeconds = $clock.Elapsed.TotalSeconds; successfulRequests = $successful.Count; failedRequests = $rows.Count - $successful.Count
        successfulBytes = $successfulBytes; aggregateMbps = ($successfulBytes * 8 / $clock.Elapsed.TotalSeconds / 1000000)
        requests = @($rows.ToArray())
    } | ConvertTo-Json -Depth 6 | Set-Content "$prefix-throughput.json" -Encoding UTF8
    Write-Output "Saved $prefix-throughput.csv, $prefix-throughput.json"
    if ($successful.Count -ne $rows.Count) { Write-Warning 'Some requests failed; inspect per-request results before comparing throughput.' }
} finally {
    foreach ($item in $active) {
        if (!$item.process.HasExited) { $item.process.Kill(); $item.process.WaitForExit() }
        $item.process.Dispose()
    }
    Remove-Item -LiteralPath $temp -Recurse -Force
}
