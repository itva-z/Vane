#requires -Version 5.1
[CmdletBinding(DefaultParameterSetName = 'Attach')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Attach')][int[]]$RootProcessId,
    [Parameter(Mandatory, ParameterSetName = 'Launch')][string]$ExecutablePath,
    [Parameter(ParameterSetName = 'Launch')][string[]]$ArgumentList = @(),
    [Parameter(ParameterSetName = 'Launch')][string]$WorkingDirectory,
    [Parameter(ParameterSetName = 'Launch')][ValidateRange(0, 65535)][int]$ReadyTcpPort = 0,
    [Parameter(ParameterSetName = 'Launch')][ValidateRange(1, 600)][int]$StartupTimeoutSeconds = 30,
    [Parameter(Mandatory)][ValidateSet('single', 'parallel', 'idle', 'tun')][string]$Label,
    [ValidateRange(1, 86400)][int]$DurationSeconds = 60,
    [ValidateRange(100, 60000)][int]$IntervalMilliseconds = 1000,
    [string]$RunId = ([guid]::NewGuid().ToString('N')),
    [string]$OutputDirectory = '.\perf-results',
    [string]$Notes = ''
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'This script requires Windows.' }
if ($RunId -notmatch '^[a-zA-Z0-9_-]+$') { throw 'RunId must contain only letters, digits, underscore or hyphen.' }
$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$prefix = Join-Path $OutputDirectory "$RunId-$Label"
foreach ($suffix in @('-processes.csv', '-totals.csv', '-resources.json')) {
    if (Test-Path "$prefix$suffix") { throw "Output already exists: $prefix$suffix" }
}
$logicalProcessors = [int](Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
$startup = [ordered]@{ mode = $PSCmdlet.ParameterSetName; processCreatedMs = $null; tcpReadyMs = $null; readyTcpPort = $ReadyTcpPort; status = 'not-measured-attach' }
if ($PSCmdlet.ParameterSetName -eq 'Launch') {
    $launchArgs = @{ FilePath = (Resolve-Path $ExecutablePath).Path; PassThru = $true }
    if ($ArgumentList.Count) { $launchArgs.ArgumentList = $ArgumentList }
    if ($WorkingDirectory) { $launchArgs.WorkingDirectory = (Resolve-Path $WorkingDirectory).Path }
    # Reject a pre-existing listener: otherwise an unrelated service could satisfy readiness.
    if ($ReadyTcpPort -and (Get-NetTCPConnection -State Listen -LocalPort $ReadyTcpPort -ErrorAction SilentlyContinue)) {
        throw 'ReadyTcpPort already has a listener. Stop it or select another port.'
    }
    $launchClock = [Diagnostics.Stopwatch]::StartNew()
    $launched = Start-Process @launchArgs
    $RootProcessId = @($launched.Id)
    $startup.processCreatedMs = $launchClock.Elapsed.TotalMilliseconds
    $startup.status = 'process-created'
    if ($ReadyTcpPort) {
        $startup.status = 'tcp-timeout'
        while ($launchClock.Elapsed.TotalSeconds -lt $StartupTimeoutSeconds) {
            $client = New-Object Net.Sockets.TcpClient
            try {
                $pending = $client.BeginConnect('127.0.0.1', $ReadyTcpPort, $null, $null)
                if ($pending.AsyncWaitHandle.WaitOne(50)) {
                    $client.EndConnect($pending)
                    $startup.tcpReadyMs = $launchClock.Elapsed.TotalMilliseconds
                    $startup.status = 'tcp-ready'
                    break
                }
            } catch { } finally { $client.Dispose() }
            Start-Sleep -Milliseconds 50
        }
    }
}
$initial = @(Get-CimInstance Win32_Process | Where-Object { $RootProcessId -contains [int]$_.ProcessId })
if ($initial.Count -ne @($RootProcessId | Select-Object -Unique).Count) { throw 'One or more root processes do not exist (or exited during startup).' }
# Identity = PID + creation time. Retain discovered identities to follow orphaned children.
$known = @{}
foreach ($p in $initial) { $known[[int]$p.ProcessId] = $p.CreationDate.ToUniversalTime().Ticks }
$previous = @{}
$rows = New-Object 'System.Collections.Generic.List[object]'
$totals = New-Object 'System.Collections.Generic.List[object]'
$warnings = New-Object 'System.Collections.Generic.List[string]'
$startedUtc = [DateTime]::UtcNow
$clock = [Diagnostics.Stopwatch]::StartNew()
while ($clock.Elapsed.TotalSeconds -lt $DurationSeconds) {
    $iteration = $clock.Elapsed.TotalMilliseconds
    $snapshot = @(Get-CimInstance Win32_Process)
    $selected = @{}
    foreach ($p in $snapshot) {
        $id = [int]$p.ProcessId
        if ($known.ContainsKey($id) -and $known[$id] -eq $p.CreationDate.ToUniversalTime().Ticks) { $selected[$id] = $p }
    }
    do {
        $added = $false
        foreach ($p in $snapshot) {
            $id = [int]$p.ProcessId
            $parent = [int]$p.ParentProcessId
            if (!$selected.ContainsKey($id) -and $selected.ContainsKey($parent) -and $p.CreationDate -ge $selected[$parent].CreationDate) {
                $selected[$id] = $p
                $known[$id] = $p.CreationDate.ToUniversalTime().Ticks
                $added = $true
            }
        }
    } while ($added)
    $sampleUtc = [DateTime]::UtcNow.ToString('o')
    $sampleRows = @()
    $failures = 0
    foreach ($entry in $selected.GetEnumerator()) {
        $p = $entry.Value
        $id = [int]$p.ProcessId
        try {
            $live = Get-Process -Id $id -ErrorAction Stop
            if ([Math]::Abs(($live.StartTime.ToUniversalTime() - $p.CreationDate.ToUniversalTime()).TotalMilliseconds) -gt 10) { throw 'PID identity changed' }
            $cpuSeconds = $live.TotalProcessorTime.TotalSeconds
            $now = $clock.Elapsed.TotalSeconds
            $key = "$id-$($known[$id])"
            $cpuPercent = $null
            if ($previous.ContainsKey($key)) {
                $delta = $now - $previous[$key].time
                if ($delta -gt 0) { $cpuPercent = [Math]::Max(0, 100 * ($cpuSeconds - $previous[$key].cpu) / $delta / $logicalProcessors) }
            }
            $previous[$key] = @{ time = $now; cpu = $cpuSeconds }
            $category = 'child'
            if ($RootProcessId -contains $id) { $category = 'app' }
            elseif ($p.Name -match '^msedgewebview2\.exe$') { $category = 'webview2' }
            elseif ($p.Name -match '^(mihomo|sing-box|singbox|xray)(\.exe)?$') { $category = 'kernel' }
            $row = [pscustomobject][ordered]@{
                runId = $RunId; label = $Label; timestampUtc = $sampleUtc; elapsedSeconds = $now
                processId = $id; parentProcessId = [int]$p.ParentProcessId; name = $p.Name
                creationUtc = $p.CreationDate.ToUniversalTime().ToString('o'); category = $category
                workingSetBytes = $live.WorkingSet64; privateBytes = $live.PrivateMemorySize64
                cpuTotalSeconds = $cpuSeconds; cpuPercentMachine = $cpuPercent
            }
            $rows.Add($row)
            $sampleRows += $row
        } catch {
            $failures++
            if ($warnings.Count -lt 100) { $warnings.Add("PID ${id}: $($_.Exception.Message)") }
        }
    }
    foreach ($category in @('all', 'app', 'webview2', 'kernel', 'child')) {
        $group = @($sampleRows | Where-Object { $category -eq 'all' -or $_.category -eq $category })
        $validCpu = @($group | Where-Object { $null -ne $_.cpuPercentMachine })
        $totals.Add([pscustomobject][ordered]@{
            runId = $RunId; label = $Label; timestampUtc = $sampleUtc; elapsedSeconds = $clock.Elapsed.TotalSeconds
            category = $category; processCount = $group.Count; discoveredCount = $selected.Count; failedReads = $failures
            workingSetBytes = ($group | Measure-Object workingSetBytes -Sum).Sum
            privateBytes = ($group | Measure-Object privateBytes -Sum).Sum
            cpuPercentMachine = $(if ($validCpu.Count) { ($validCpu | Measure-Object cpuPercentMachine -Sum).Sum } else { $null })
            cpuSampleCount = $validCpu.Count
        })
    }
    $remaining = $IntervalMilliseconds - ($clock.Elapsed.TotalMilliseconds - $iteration)
    if ($remaining -gt 0) { Start-Sleep -Milliseconds ([int]$remaining) }
}
$rows | Export-Csv "$prefix-processes.csv" -NoTypeInformation -Encoding UTF8
$totals | Export-Csv "$prefix-totals.csv" -NoTypeInformation -Encoding UTF8
[ordered]@{
    schemaVersion = 1; runId = $RunId; label = $Label; notes = $Notes
    startedUtc = $startedUtc.ToString('o'); finishedUtc = [DateTime]::UtcNow.ToString('o')
    computerName = $env:COMPUTERNAME; osVersion = [Environment]::OSVersion.VersionString
    powerShellVersion = $PSVersionTable.PSVersion.ToString(); logicalProcessors = $logicalProcessors
    rootProcessIds = $RootProcessId; requestedDurationSeconds = $DurationSeconds
    actualDurationSeconds = $clock.Elapsed.TotalSeconds; intervalMilliseconds = $IntervalMilliseconds
    startup = $startup; warnings = @($warnings.ToArray()); processes = @($rows.ToArray()); totals = @($totals.ToArray())
} | ConvertTo-Json -Depth 8 | Set-Content "$prefix-resources.json" -Encoding UTF8
Write-Output "Saved $prefix-processes.csv, $prefix-totals.csv, $prefix-resources.json"
