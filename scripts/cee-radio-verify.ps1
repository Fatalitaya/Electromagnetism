# Build the two stations on an empty loaded site, or reuse the same fixture.
param(
    [Parameter(Mandatory=$true)][ValidateCount(3,3)][int[]]$Origin,
    [ValidateRange(1,65535)][int]$Port = 25585,
    [ValidateRange(5,600)][int]$TimeoutSeconds = 60
)
$ErrorActionPreference = 'Stop'
function Invoke-Station([string]$Action) {
    $rpc = & "$PSScriptRoot/cee-basic-autojs.ps1" -Script "$PSScriptRoot/cee-radio-stations.js" -Origin $Origin -Port $Port -Action $Action | ConvertFrom-Json
    $evaluation = $rpc.result.content[0].text | ConvertFrom-Json
    if (-not $evaluation.ok) { throw "AutoJS $Action failed: $($evaluation.error)" }
    return $evaluation.value | ConvertFrom-Json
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
    # Device placement and wire registration must happen on different server ticks.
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
