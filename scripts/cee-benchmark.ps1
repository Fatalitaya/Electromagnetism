# Run selected workloads in order against the same AutoJS server.
param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('plant','half-wave-short','full-wave','machines','radio','train-conventional','train-power-loss')]
    [string[]]$Scenario,
    [guid]$ConventionalTrainId,
    [guid]$ElectricTrainId,
    [ValidateCount(3,3)][int[]]$RadioOrigin,
    [ValidateRange(1,65535)][int]$Port = 25585
)
$ErrorActionPreference = 'Stop'
if ($Scenario -contains 'radio' -and !$RadioOrigin) { throw 'Radio requires -RadioOrigin X,Y,Z.' }
if ($Scenario -contains 'train-conventional' -and !$ConventionalTrainId) { throw 'Select the assembled train with -ConventionalTrainId.' }
if ($Scenario -contains 'train-power-loss' -and !$ElectricTrainId) { throw 'Select the overhead-powered train with -ElectricTrainId.' }

foreach ($name in $Scenario) {
    Write-Host "Running $name"
    switch ($name) {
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
            & python "$PSScriptRoot/cee-creative-power-plant.py" --scenario $name --port $Port
            if ($LASTEXITCODE -ne 0) { throw "$name benchmark exited with code $LASTEXITCODE." }
        }
    }
}
