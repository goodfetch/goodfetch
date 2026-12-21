# ADR 0043's outbound-traffic deny on a GitHub-hosted Windows runner, called by
# ci/egress/egress.sh: windows.ps1 deny|canary|check <workflow file>#<job id>.
#
# The runner's own agent must keep its connection, so nothing blocks the whole
# machine. Instead, Windows Firewall rules block the product's programs (every
# executable under the workspace, the build's tests and xtask included, and
# the test runtimes Node, Bun, Deno and the CPython builds) from every address
# but loopback and the job's allowed endpoints, as `xtask egress rules
# --windows` writes them. The firewall logs each dropped packet; that log,
# from the line where the deny began, is the record the canary's verdict and
# the end-of-job check read. A program the tests create after the deny, outside
# these folders, is not blocked: the gap is recorded in TESTING.md.
param(
    [Parameter(Mandatory = $true)][ValidateSet('deny', 'canary', 'check')][string] $Command,
    [Parameter(Mandatory = $true)][string] $Job
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$files = Join-Path $root 'target\egress'
$log = Join-Path $env:SystemRoot 'System32\LogFiles\Firewall\pfirewall.log'
$group = 'goodfetch-egress'

function Invoke-Xtask {
    param([string[]] $Arguments)
    Push-Location $root
    try {
        & cargo run --quiet --locked --bin xtask -- egress @Arguments
        if ($LASTEXITCODE -ne 0) { throw "xtask egress $($Arguments -join ' ') exited with $LASTEXITCODE" }
    }
    finally { Pop-Location }
}

# The firewall log's lines written since the deny began, copied where xtask reads them.
function Copy-NewLog {
    param([string] $Name)
    $start = [int](Get-Content (Join-Path $files 'log-start.txt'))
    $lines = @(Get-Content -Path $log -ErrorAction SilentlyContinue)
    $header = $lines | Where-Object { $_ -like '#*' }
    $new = if ($lines.Count -gt $start) { $lines[$start..($lines.Count - 1)] } else { @() }
    @($header) + @($new | Where-Object { $_ -notlike '#*' }) | Set-Content -Path (Join-Path $files $Name) -Encoding ascii
}

function Invoke-Deny {
    New-Item -ItemType Directory -Force -Path $files | Out-Null
    $endpoints = Invoke-Xtask @('endpoints', '--job', $Job)
    $resolved = foreach ($line in ($endpoints | Where-Object { $_ })) {
        $hostName, $port = $line -split ' '
        try {
            Resolve-DnsName -Name $hostName -Type A -ErrorAction Stop |
                Where-Object { $_.Type -eq 'A' } |
                ForEach-Object { "$hostName $port $($_.IPAddress)" }
        }
        catch { Write-Warning "$hostName did not resolve, so the job cannot reach it" }
    }
    [System.IO.File]::WriteAllLines(
        (Join-Path $files 'resolved.txt'),
        [string[]]@($resolved | Where-Object { $_ } | Sort-Object -Unique),
        [System.Text.Encoding]::ASCII
    )
    $rules = Invoke-Xtask @('rules', '--job', $Job, '--resolved', 'target/egress/resolved.txt', '--windows')

    $targetLink = Join-Path $root 'target'
    $targetReal = $null
    if (Test-Path -LiteralPath $targetLink) {
        $resolvedTarget = try {
            [System.IO.DirectoryInfo]::new($targetLink).ResolveLinkTarget($true)
        }
        catch {
            $null
        }
        if ($null -ne $resolvedTarget -and (Test-Path -LiteralPath $resolvedTarget.FullName)) {
            $targetReal = (Resolve-Path -LiteralPath $resolvedTarget.FullName).Path
        }
    }
    if (-not $targetReal -and $env:DEV_DRIVE) {
        $devTarget = Join-Path $env:DEV_DRIVE 'target'
        if (Test-Path -LiteralPath $devTarget) {
            $targetReal = (Resolve-Path -LiteralPath $devTarget).Path
        }
    }
    $scanRoots = @($root)
    if ($targetReal -and ($targetReal -notlike "$root\*")) {
        $scanRoots += $targetReal
    }
    $programs = @()
    foreach ($scanRoot in $scanRoots) {
        $programs += @(Get-ChildItem -Path $scanRoot -Recurse -File -Filter '*.exe' -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -notlike (Join-Path $root '.git\*') } |
                ForEach-Object { $_.FullName })
    }
    foreach ($runtime in 'node', 'bun', 'deno', 'python', 'pnpm', 'uv') {
        $programs += @(Get-Command $runtime -All -CommandType Application -ErrorAction SilentlyContinue |
                ForEach-Object { $_.Source })
    }
    foreach ($entry in ($env:GOODFETCH_NODE_LINES -split ' ' | Where-Object { $_ })) {
        $dir = ($entry -split '=', 2)[1]
        if ($dir -match '^/([a-zA-Z])/(.*)$') {
            $dir = "$($Matches[1].ToUpper()):\$($Matches[2] -replace '/', '\')"
        }
        $programs += Join-Path $dir 'node.exe'
    }
    $uvPythons = & uv python dir
    $programs += @(Get-ChildItem -Path $uvPythons -Recurse -File -Filter 'python*.exe' -ErrorAction SilentlyContinue |
            ForEach-Object { $_.FullName })
    $programs = @($programs | Where-Object { $_ -like '*.exe' -and (Test-Path -LiteralPath $_) } |
        ForEach-Object {
            $p = (Resolve-Path -LiteralPath $_).Path
            $linkTarget = try {
                [System.IO.FileInfo]::new($p).ResolveLinkTarget($true)
            }
            catch {
                $null
            }
            if ($null -ne $linkTarget) { $p = $linkTarget.FullName }
            if ($targetReal -and $p.StartsWith("$targetLink\", [System.StringComparison]::OrdinalIgnoreCase)) {
                $p = $targetReal + $p.Substring($targetLink.Length)
            }
            $p
        } | Sort-Object -Unique)

    Set-NetFirewallProfile -All -Enabled True -LogBlocked True -LogFileName $log -LogMaxSizeKilobytes 32767
    $start = if (Test-Path $log) { @(Get-Content -Path $log).Count } else { 0 }
    Set-Content -Path (Join-Path $files 'log-start.txt') -Value $start -Encoding ascii
    Set-Content -Path (Join-Path $files 'deny-start.txt') -Value ((Get-Date).ToUniversalTime().ToString('o')) -Encoding ascii
    try {
        # Keep at least 128 MiB of Security events so WFP block records do not
        # wrap before end-of-job egress diagnostics run.
        $logResizeOut = & wevtutil.exe sl Security /ms:134217728 2>&1
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "Could not resize Security event log to 128 MiB (exit $LASTEXITCODE): $logResizeOut"
        }
    }
    catch {
        Write-Warning "Could not resize Security event log to 128 MiB: $_"
    }
    # Subcategory GUIDs (locale-independent):
    # - {0CCE9226-...}: Filtering Platform Connection (Event 5157)
    # - {0CCE9225-...}: Filtering Platform Packet Drop (Event 5152)
    foreach ($subcat in @(
        @{ Name = 'Filtering Platform Connection'; Guid = '{0CCE9226-69AE-11D9-BED3-505054503030}' },
        @{ Name = 'Filtering Platform Packet Drop'; Guid = '{0CCE9225-69AE-11D9-BED3-505054503030}' }
    )) {
        try {
            $auditOut = & auditpol.exe /set "/subcategory:$($subcat.Guid)" /failure:enable 2>&1
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Could not enable WFP $($subcat.Name) failure auditing (exit $LASTEXITCODE): $auditOut"
            }
        }
        catch {
            Write-Warning "Could not enable WFP $($subcat.Name) failure auditing: $_"
        }
    }

    foreach ($program in $programs) {
        foreach ($rule in $rules) {
            $protocol, $addresses, $ports = $rule -split ' '
            $arguments = @{
                DisplayName   = "$group $program"
                Group         = $group
                Direction     = 'Outbound'
                Action        = 'Block'
                Program       = $program
                Protocol      = $protocol
                RemoteAddress = $addresses -split ','
            }
            if ($ports -ne '*') { $arguments.RemotePort = $ports -split ',' }
            New-NetFirewallRule @arguments | Out-Null
        }
    }
    Set-Content -Path (Join-Path $files 'denied') -Value $Job -Encoding ascii
    Write-Output "Outbound traffic denied for $Job, $($programs.Count) programs, but to $(@($endpoints | Where-Object { $_ }).Count) allowed endpoints."
}

function Invoke-Canary {
    Push-Location $root
    try {
        & cargo run --quiet --locked --offline --bin xtask -- egress canary attempt --outcome target/egress/canary-outcome.txt
        if ($LASTEXITCODE -ne 0) { throw "the canary's attempt exited with $LASTEXITCODE" }
    }
    finally { Pop-Location }
    # The firewall writes its log in the background: wait for the canary's
    # drop to reach it, then judge. A wait for a record is not a retry.
    $canary = @(Get-Content (Join-Path $root 'ci\egress\endpoints.toml') |
            ForEach-Object { if ($_ -match '^canary = "(.*):(\d+)"') { $Matches[1] } }) |
        Select-Object -First 1
    for ($second = 0; $second -lt 30; $second++) {
        Copy-NewLog 'canary.log'
        if (Select-String -Path (Join-Path $files 'canary.log') -SimpleMatch " $canary " -Quiet) { break }
        Start-Sleep -Seconds 1
    }
    Invoke-Xtask @('canary', 'verdict', '--outcome', 'target/egress/canary-outcome.txt', '--firewall-log', 'target/egress/canary.log')
    Write-Output 'The Egress canary was refused.'
}

function Write-BlockedProcessDiagnostics {
    $startFile = Join-Path $files 'deny-start.txt'
    if (-not (Test-Path -LiteralPath $startFile)) { return }
    try {
        $since = [DateTime]::Parse((Get-Content -LiteralPath $startFile -Raw).Trim()).ToLocalTime()
        $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = @(5157, 5152); StartTime = $since } -Oldest -ErrorAction SilentlyContinue)
        if ($events.Count -eq 0) {
            $logInfo = Get-WinEvent -ListLog Security -ErrorAction SilentlyContinue
            $oldest = Get-WinEvent -LogName Security -Oldest -MaxEvents 1 -ErrorAction SilentlyContinue
            $recordCount = if ($null -ne $logInfo) { $logInfo.RecordCount } else { 'unknown' }
            $maxBytes = if ($null -ne $logInfo) { $logInfo.MaximumSizeInBytes } else { 'unknown' }
            $oldestTs = if ($null -ne $oldest -and $null -ne $oldest.TimeCreated) { $oldest.TimeCreated.ToUniversalTime().ToString('o') } else { 'unknown' }
            $auditParts = foreach ($guid in @(
                '{0CCE9226-69AE-11D9-BED3-505054503030}',
                '{0CCE9225-69AE-11D9-BED3-505054503030}'
            )) {
                try {
                    (& auditpol.exe /get "/subcategory:$guid" 2>&1) -join ' '
                }
                catch {
                    "auditpol($guid) failed: $_"
                }
            }
            $auditState = $auditParts -join ' | '
            Write-Warning "Windows WFP blocked-connection diagnostics: 0 Security Events (5157/5152) since $($since.ToUniversalTime().ToString('o')) (Security log records=$recordCount, maxBytes=$maxBytes, oldest=$oldestTs; auditpol: $auditState)"
            return
        }
        $seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
        Write-Warning "Windows WFP blocked-connection diagnostics (Security Events 5157/5152, $($events.Count) events):"
        foreach ($ev in $events) {
            $xml = [xml]$ev.ToXml()
            $eventData = $xml.SelectSingleNode('//*[local-name()="EventData"]')
            if ($null -eq $eventData) { continue }
            $data = @{}
            foreach ($item in $eventData.SelectNodes('./*[local-name()="Data"]')) {
                $name = $item.GetAttribute('Name')
                if ($name) { $data[$name] = $item.InnerText }
            }
            if ($data.ContainsKey('Direction') -and $data['Direction'] -eq '%%14592') { continue }
            $app = if ($data.ContainsKey('Application') -and $data['Application']) { $data['Application'] } else { '<unknown>' }
            $dest = if ($data.ContainsKey('DestAddress')) { $data['DestAddress'] } else { '<unknown>' }
            $port = if ($data.ContainsKey('DestPort')) { $data['DestPort'] } else { '?' }
            $proto = if ($data.ContainsKey('Protocol')) { $data['Protocol'] } else { '?' }
            $key = "id=$($ev.Id) $app -> proto=$proto ${dest}:${port}"
            if ($seen.Add($key)) {
                $ts = if ($null -ne $ev.TimeCreated) { $ev.TimeCreated.ToUniversalTime().ToString('o') } else { 'unknown' }
                Write-Warning "  wfp-block: [$ts] $key"
            }
        }
    }
    catch {
        Write-Warning "Could not read WFP Security Event 5157/5152 diagnostics: $_"
    }
}

function Invoke-Check {
    if (-not (Test-Path (Join-Path $files 'denied'))) {
        Write-Output 'The deny never started, so no step ran under it.'
        return
    }
    Copy-NewLog 'firewall.log'
    try {
        Invoke-Xtask @('report', '--firewall-log', 'target/egress/firewall.log')
    }
    catch {
        Write-BlockedProcessDiagnostics
        throw
    }
    Write-Output 'The deny refused nothing but the Egress canary.'
}

switch ($Command) {
    'deny' { Invoke-Deny }
    'canary' { Invoke-Canary }
    'check' { Invoke-Check }
}
