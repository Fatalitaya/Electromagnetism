# Add -AuditSolveTimes to check overworld circuit updates (20 ms), steady solves (5 ms)
# and capture-to-delivery latency separately. Include 'combined' to watch 20 ticks
# with multiple domains on fixtures you have already powered in the same world.
# A capture-to-delivery overrun or an unobserved timeout exit fails the audit.
param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('plant','half-wave-short','full-wave','full-wave-phase-open','full-wave-load-open','wiring-faults','machines','train-conventional','train-power-loss','combined','phase-contact','coupler-contact','rail-contact')]
    [string[]]$Scenario,
    [guid]$ConventionalTrainId,
    [guid]$ElectricTrainId,
    # [ValidateCount(3,3)][int[]]$RadioOrigin,
    [ValidateRange(1,65535)][int]$Port = 25585,
    [ValidateCount(3,3)][int[]]$FullWaveOrigin,
    [string]$RailPairs,
    [ValidateSet('either','fuel','unpowered')][string]$Fuel = 'either',
    [ValidateRange(5,600)][int]$TimeoutSeconds = 60,
    [switch]$AuditSolveTimes
)
$ErrorActionPreference = 'Stop'
function Invoke-Scene {
    param([string]$Scene, [string]$Action = 'observe', [int[]]$Origin, [guid]$TrainId,
        [guid]$AuditId, [int]$TimeoutSeconds = 20)
    $rpc = & "$PSScriptRoot/cee-basic-autojs.ps1" -Port $Port @PSBoundParameters | ConvertFrom-Json
    $evaluation = $rpc.result.content[0].text | ConvertFrom-Json
    if (!$evaluation.ok) { throw "AutoJS $Scene failed. $($evaluation.error)" }
    $evaluation.value | ConvertFrom-Json
}

function Test-TrainAcceleration([string]$Mode, [guid]$TrainId) {
    $powered = $false
    $cutObserved = $false
    $previous = $null
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        $s = Invoke-Scene train -TrainId $TrainId
        if ($s.electricMotor -ne ($Mode -eq 'power-loss')) { throw "Unexpected motor on train $TrainId for $Mode" }
        if ($Mode -eq 'power-loss' -and $s.fresh -and $null -ne $s.torque -and
                $s.torque -gt 1 -and $s.amps -gt 0.001) { $powered = $true; $cutObserved = $false }
        if ($powered -and $s.fresh -and $null -ne $s.torque -and
                [Math]::Abs($s.torque) -lt 0.01 -and $s.amps -lt 0.001) { $cutObserved = $true }
        # Once the cut is observed at rest, a turning motor can produce braking current.
        $fallback = if ($Mode -eq 'conventional') { !$s.fresh } else {
            $cutObserved -and $s.fresh -and $null -ne $s.torque -and $s.torque -le 0.01
        }
        # A fuel count above ten excludes both CEE's short electric boost and our native boost.
        $fuelMatches = $Fuel -eq 'either' -or ($Fuel -eq 'fuel' -and $s.fuelTicks -gt 10) -or
            ($Fuel -eq 'unpowered' -and $s.fuelTicks -eq 0)
        if ($fallback -and $fuelMatches -and [Math]::Abs($s.targetSpeed) -gt [Math]::Abs($s.speed) -and
                $s.targetSpeed * $s.speed -ge 0) {
            if ($s.createAcceleration -le 0 -or [Math]::Abs($s.acceleration - $s.createAcceleration) -gt 1e-6) {
                throw "Create acceleration was overridden: $($s | ConvertTo-Json -Compress)"
            }
            if ($previous -and $s.tick -gt $previous.tick -and $previous.targetSpeed * $s.targetSpeed -gt 0 -and
                    [Math]::Abs($s.speed) -gt [Math]::Abs($previous.speed) + 1e-6) {
                [pscustomobject]@{passed=$true; scenario=$Mode; fuel=$Fuel; first=$previous; last=$s} | ConvertTo-Json -Depth 5
                return
            }
            $previous = $s
        } else { $previous = $null }
        Start-Sleep -Milliseconds 100
    }
    throw "No verified Create acceleration interval for $TrainId ($Mode, fuel=$Fuel, powered=$powered). Last sample: $($s | ConvertTo-Json -Compress)"
}

<# Radio disabled.
function Test-RadioStations {
    function Invoke-Station([string]$Action) {
        Invoke-Scene radio -Action $Action -Origin $RadioOrigin
    }
    function Measure-Pilot([bool]$Connected, [bool]$Direct, [string]$Phase) {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $firstEnd = $null
        $lastEnd = $null
        $peaks = @()
        $ticks = @()
        $ends = @()
        while ($watch.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
            Start-Sleep -Milliseconds 300
            try { $r = Invoke-Station observe }
            catch { throw "Receiver observation failed during $Phase. $($_.Exception.Message)" }
            if ($r.feedConnected -ne $Connected -or $r.direct -ne $Direct -or !$r.pilotConnected -or !$r.wired -or $r.txHz -ne $r.rxHz -or
                $r.supplyHz -ne 0 -or $r.supplyVolts -ne 12 -or $r.interference.Count -gt 0) {
                throw "Unexpected station configuration: $($r | ConvertTo-Json -Compress -Depth 5)"
            }
            if (!$r.fresh -or $null -eq $r.pilotPeakVolts -or $null -eq $r.detectorMeanVolts) { continue }
            if ($null -eq $firstEnd) { $firstEnd = $r.windowEnd; continue }
            # Discard pre-change history and filter transients using accepted simulation time.
            if ($r.windowEnd -lt $firstEnd + 0.15) { continue }
            if ($null -ne $lastEnd -and $r.windowEnd -lt $lastEnd + 0.05) { continue }
            if ($ticks.Count -gt 0 -and $r.tick -le $ticks[-1]) { continue }
            $ticks += $r.tick
            $ends += $r.windowEnd
            $lastEnd = $r.windowEnd
            $peaks += [double]$r.pilotPeakVolts
            if ($peaks.Count -eq 3) {
                return [pscustomobject]@{ detectorMeanVolts = $r.detectorMeanVolts; ticks = $ticks; windowEnds = $ends; samples = $peaks; medianPeakVolts = ($peaks | Sort-Object)[1]; endSeconds = $lastEnd }
            }
        }
        throw "Timed out waiting for three fresh 50 Hz readings: $($r | ConvertTo-Json -Compress -Depth 5)"
    }
    $layout = Invoke-Station layout
    if ($layout.emptySite) {
        $placed = Invoke-Station setup
        # CEE needs a tick after placement to register the terminals used by connect.
        $watch = [Diagnostics.Stopwatch]::StartNew()
        while ((Invoke-Station layout).tick -le $placed.tick) {
            if ($watch.Elapsed.TotalSeconds -gt $TimeoutSeconds) { throw 'Server tick did not advance after setup' }
            Start-Sleep -Milliseconds 150
        }
    }
    $initial = Invoke-Station observe
    if ($initial.interference.Count -gt 0) { throw "Other radio devices near this site: $($initial.interference -join ', ')" }
    $null = Invoke-Station connect
    $started = Invoke-Station start
    try {
        $null = Invoke-Station wired
        $cable = Measure-Pilot $false $true 'direct RF cable'
        $null = Invoke-Station wireless
        $before = Measure-Pilot $true $false 'wireless'
        $null = Invoke-Station reverse
        $reversed = Measure-Pilot $true $false 'reversed discrete detector'
        $null = Invoke-Station forward
        $null = Invoke-Station open
        $without = Measure-Pilot $false $false 'open feed'
    } finally {
        $null = Invoke-Station forward
        $null = Invoke-Station wireless
    }
    $after = Measure-Pilot $true $false 'restored feed'
    $minimum = [Math]::Max(1e-6, 10 * $without.medianPeakVolts)
    $polarityChanged = $before.detectorMeanVolts -gt 0 -and $reversed.detectorMeanVolts -lt 0
    $passed = $polarityChanged -and [Math]::Min($before.medianPeakVolts,$after.medianPeakVolts) -gt $minimum -and $cable.medianPeakVolts -gt $minimum
    [pscustomobject]@{ passed=$passed; modVersion=$started.modVersion; positions=$started.positions
        pilotHz=50; carrierHz=$started.txHz; directCable=$cable; reversedDetector=$reversed; wireless=$before; openFeed=$without; restored=$after
        requiredPeakVolts=$minimum } | ConvertTo-Json -Depth 6
    if (!$passed) { throw 'Receiver pilot did not follow the RF feed' }
}

#>
function Assert-WorkloadArguments([string]$name) {
    if ($name -like '*-contact' -and (!$RailPairs -or !(Test-Path -LiteralPath $RailPairs -PathType Leaf))) {
        throw 'Contact scenarios require -RailPairs with loaded stands wired for the selected contact.'
    }
    if ($name -eq 'combined' -and !$AuditSolveTimes) { throw 'The combined observation requires -AuditSolveTimes and powered fixtures in the same world.' }
    # if ($name -eq 'radio' -and !$RadioOrigin) { throw 'Radio requires -RadioOrigin X,Y,Z.' }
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
            Test-TrainAcceleration conventional $ConventionalTrainId
        }
        'train-power-loss' {
            Test-TrainAcceleration power-loss $ElectricTrainId
        }
        # 'radio' { Test-RadioStations }
        'machines' {
            Invoke-Scene machines -Action verify-machines | ConvertTo-Json -Depth 20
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
    Invoke-Scene audit -Action $action -TimeoutSeconds 180 -AuditId $auditId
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
        updates=($results.timing | Measure-Object updates -Sum).Sum
        steady=($results.timing | Measure-Object steady -Sum).Sum
        updatesOver20ms=($results.timing | Measure-Object updatesOver20ms -Sum).Sum
        steadyOver5ms=($results.timing | Measure-Object steadyOver5ms -Sum).Sum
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
        $_.timing.discarded -or $_.timing.isolated -or $_.timing.backoff -or $_.timing.over20ms -or $_.timing.steadyOver5ms -or
        $_.timing.deliveryOver20ms -or $_.timing.deliveredOver20ms -or $_.timing.timeouts -ne $_.timing.timeoutExits }) {
        throw 'Solve audit found a workload error, incomplete observations, or requests exceeding 20 ms for updates or 5 ms for steady operation.'
    }
}
