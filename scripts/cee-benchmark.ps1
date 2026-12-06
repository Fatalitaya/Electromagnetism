# Run selected workloads in order against the same AutoJS server.
# Add -AuditSolveTimes to report newly observed overworld domain solves above 20 ms
# and capture-to-delivery latency separately. Include 'combined' to watch 20 ticks
# with multiple domains on fixtures you have already powered in the same world.
# A capture-to-delivery overrun or an unobserved timeout exit fails the audit.
param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('plant','half-wave-short','full-wave','full-wave-phase-open','full-wave-load-open','wiring-faults','machines','radio','train-conventional','train-power-loss','combined','phase-contact','coupler-contact','rail-contact')]
    [string[]]$Scenario,
    [guid]$ConventionalTrainId,
    [guid]$ElectricTrainId,
    [ValidateCount(3,3)][int[]]$RadioOrigin,
    [ValidateRange(1,65535)][int]$Port = 25585,
    [ValidateCount(3,3)][int[]]$FullWaveOrigin,
    [string]$RailPairs,
    [switch]$AuditSolveTimes
)
$ErrorActionPreference = 'Stop'
function Assert-WorkloadArguments([string]$name) {
    if ($name -like '*-contact' -and (!$RailPairs -or !(Test-Path -LiteralPath $RailPairs -PathType Leaf))) {
        throw 'Contact scenarios require -RailPairs with loaded stands wired for the selected contact.'
    }
    if ($name -eq 'combined' -and !$AuditSolveTimes) { throw 'The combined observation requires -AuditSolveTimes and powered fixtures in the same world.' }
    if ($name -eq 'radio' -and !$RadioOrigin) { throw 'Radio requires -RadioOrigin X,Y,Z.' }
    if ($name -eq 'train-conventional' -and !$ConventionalTrainId) { throw 'Select the assembled train with -ConventionalTrainId.' }
    if ($name -eq 'train-power-loss' -and !$ElectricTrainId) { throw 'Select the overhead-powered train with -ElectricTrainId.' }
    if ($name -eq 'wiring-faults' -and !$FullWaveOrigin) { throw 'Wiring faults require -FullWaveOrigin X,Y,Z. The DC bench sits 16 blocks east.' }
}
if (!$AuditSolveTimes) { foreach ($name in $Scenario) { Assert-WorkloadArguments $name } }
function Invoke-Workload([string]$name) {
    Write-Host "Running $name"
    switch ($name) {
        { $_ -like '*-contact' } {
            $mode = $name.Split('-')[0]
            & python "$PSScriptRoot/cee-three-phase-contacts.py" $RailPairs $mode --port $Port
            if ($LASTEXITCODE -ne 0) { throw "$name benchmark exited with code $LASTEXITCODE." }
        }
        'combined' {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            do {
                Start-Sleep -Milliseconds 250
                $current = Invoke-Audit observe
                if ($timer.Elapsed.TotalMinutes -ge 10) { throw 'Combined observation timed out.' }
            } while ($current.ticks -lt 20)
            if ($current.multiDomainTicks -lt 20) { throw 'Expected 20 ticks with fresh solves from multiple domains.' }
        }
        'train-conventional' {
            & "$PSScriptRoot/cee-train-fallback.ps1" -Scenario conventional -TrainId $ConventionalTrainId -Port $Port
        }
        'train-power-loss' {
            & "$PSScriptRoot/cee-train-fallback.ps1" -Scenario power-loss -TrainId $ElectricTrainId -Port $Port
        }
        'radio' {
            & "$PSScriptRoot/cee-radio-verify.ps1" -Origin $RadioOrigin -Port $Port
        }
        'machines' {
            $rpc = & "$PSScriptRoot/cee-basic-autojs.ps1" -Script cee-machines-scene.js -Action verify-machines -Port $Port | ConvertFrom-Json
            $evaluation = $rpc.result.content[0].text | ConvertFrom-Json
            if (!$evaluation.ok) { throw "Machine benchmark failed: $($evaluation.error)" }
            $evaluation.value
        }
        default {
            $sceneArgs = @('--scenario', $name, '--port', $Port)
            if ($AuditSolveTimes) { $sceneArgs += @('--max-solve-ms', '20') }
            if ($AuditSolveTimes -and $name -in 'full-wave-phase-open','full-wave-load-open') {
                # The sweep records a slow baseline and still opens and restores the wire.
                $fault = if ($name -eq 'full-wave-phase-open') { 'secondary-phase-open' } else { 'dc-load-open' }
                $sceneArgs = @('--scenario','wiring-faults','--port',$Port,'--max-solve-ms','20',
                    '--wiring-mode','independent','--wiring-case',$fault)
                if (!$FullWaveOrigin) { $sceneArgs += @('--origin',160,-59,8) }
            }
            if ($FullWaveOrigin -and ($name -like 'full-wave*' -or $name -eq 'wiring-faults')) {
                $sceneArgs += @('--origin') + $FullWaveOrigin
            }
            & python "$PSScriptRoot/cee-creative-power-plant.py" @sceneArgs
            if ($LASTEXITCODE -ne 0) { throw "$name benchmark exited with code $LASTEXITCODE." }
        }
    }
}

function Invoke-Audit([string]$action) {
    $rpc = & "$PSScriptRoot/cee-basic-autojs.ps1" -Script cee-solve-audit.js -Action $action -Port $Port -TimeoutSeconds 180 -AuditId $auditId | ConvertFrom-Json
    $evaluation = $rpc.result.content[0].text | ConvertFrom-Json
    if (!$evaluation.ok) { throw "Solve audit $action failed. $($evaluation.error)" }
    $evaluation.value | ConvertFrom-Json
}

$results = @()
foreach ($name in $Scenario) {
    if (!$AuditSolveTimes) { Invoke-Workload $name; continue }
    try { Assert-WorkloadArguments $name }
    catch {
        $results += [pscustomobject]@{scenario=$name; workloadError=$_.Exception.Message; auditError=$null; timing=$null}
        continue
    }
    $auditId = [guid]::NewGuid()
    $sample = $null
    $failure = $null
    $auditError = $null
    try {
        $null = Invoke-Audit start
        Invoke-Workload $name | ForEach-Object { Write-Verbose ([string]$_) }
    }
    catch { $failure = $_.Exception.Message }
    finally {
        # AutoJS can time out on the client while its queued start still executes.
        try {
            $sample = Invoke-Audit drain
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while ($sample.pendingTimeouts -gt 0 -and $timer.Elapsed.TotalSeconds -lt 30) {
                Start-Sleep -Milliseconds 100
                $sample = Invoke-Audit observe
            }
        } catch { $auditError = $_.Exception.Message }
        try { $sample = Invoke-Audit stop }
        catch { $auditError = $_.Exception.Message }
    }
    $results += [pscustomobject]@{scenario=$name; workloadError=$failure; auditError=$auditError; timing=$sample}
}
if ($AuditSolveTimes) {
    [pscustomobject]@{
        observedRequests=($results.timing | Measure-Object observedRequests -Sum).Sum
        over20ms=($results.timing | Measure-Object over20ms -Sum).Sum
        delivered=($results.timing | Measure-Object delivered -Sum).Sum
        failed=($results.timing | Measure-Object failed -Sum).Sum
        timeouts=($results.timing | Measure-Object timeouts -Sum).Sum
        isolated=($results.timing | Measure-Object isolated -Sum).Sum
        backoff=($results.timing | Measure-Object backoff -Sum).Sum
        waitMs=($results.timing | Measure-Object waitMs -Sum).Sum
        scenarios=$results
    } | ConvertTo-Json -Depth 8
    if ($results | Where-Object { $_.workloadError -or $_.auditError -or $_.timing.samplingErrors -or
        $_.timing.missingReports -or !$_.timing.delivered -or $_.timing.failed -or $_.timing.timeouts -or
        $_.timing.discarded -or $_.timing.isolated -or $_.timing.backoff -or $_.timing.over20ms -or
        $_.timing.deliveryOver20ms -or $_.timing.deliveredOver20ms -or $_.timing.timeouts -ne $_.timing.timeoutExits }) {
        throw 'Solve audit found a workload error, incomplete observations, or requests exceeding 20 ms.'
    }
}
