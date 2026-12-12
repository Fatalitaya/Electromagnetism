# Use a level track and the same assembled train throughout the run. In conventional
# mode start from rest without an electric motor. In power-loss mode start under
# overhead electric traction with a CEE motor. Lower the pantograph or disconnect
# the line supply at rest, then accelerate using Create controls. Use no onboard source.
param(
    [Parameter(Mandatory=$true)][guid]$TrainId,
    [ValidateSet('conventional','power-loss')][string]$Scenario = 'conventional',
    [ValidateSet('either','fuel','unpowered')][string]$Fuel = 'either',
    [ValidateRange(1,65535)][int]$Port = 25585,
    [ValidateRange(5,300)][int]$TimeoutSeconds = 60
)
$ErrorActionPreference = 'Stop'
$powered = $false
$cutObserved = $false
$previous = $null
$watch = [Diagnostics.Stopwatch]::StartNew()
while ($watch.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
    $rpc = & "$PSScriptRoot/cee-basic-autojs.ps1" -Script cee-train-fallback.js -TrainId $TrainId -Port $Port | ConvertFrom-Json
    $reply = $rpc.result.content[0].text | ConvertFrom-Json
    if (!$reply.ok) { throw $reply.error }
    $s = $reply.value | ConvertFrom-Json
    if ($s.electricMotor -ne ($Scenario -eq 'power-loss')) { throw "Unexpected motor on train $TrainId for $Scenario" }
    if ($Scenario -eq 'power-loss' -and $s.fresh -and $null -ne $s.torque -and
            $s.torque -gt 1 -and $s.amps -gt 0.001) { $powered = $true; $cutObserved = $false }
    if ($powered -and $s.fresh -and $null -ne $s.torque -and
            [Math]::Abs($s.torque) -lt 0.01 -and $s.amps -lt 0.001) { $cutObserved = $true }
    # Once the cut is observed at rest, a turning motor can produce braking current.
    $fallback = if ($Scenario -eq 'conventional') { !$s.fresh } else {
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
            [pscustomobject]@{passed=$true; scenario=$Scenario; fuel=$Fuel; first=$previous; last=$s} | ConvertTo-Json -Depth 5
            return
        }
        $previous = $s
    } else { $previous = $null }
    Start-Sleep -Milliseconds 100
}
throw "No verified Create acceleration interval for $TrainId ($Scenario, fuel=$Fuel, powered=$powered). Last sample: $($s | ConvertTo-Json -Compress)"
