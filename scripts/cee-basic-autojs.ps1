param(
    [Parameter(Mandatory=$true)][string]$Script,
    [ValidateSet('layout','benchmark','observe','setup','connect','secure','wired','wireless','forward','reverse','amplify','bias-off','rc-long','rc-normal','rx-off','rx-on','mute','open','close','drain','discharge','charge','start','start-three-phase','stop','input-low','input-high','input-normal','load-light','load-heavy','load-normal','wiper-low','wiper-high','meter-reset','signal-low','signal-high','core-down','core-up','core-unity','transformer-unity','transformer-rated','verify-machines','verify-connected','verify-open','verify-partial')][string]$Action = 'observe',
    [ValidateSet('components','loads','bench','simurail-coupler','simurail-bogey','simurail-studs','loconautics-bogey')][string]$Fixture = 'components',
    [ValidateCount(3,3)][int[]]$Origin,
    [ValidateRange(1,65535)][int]$Port = 25585,
    [ValidateRange(1,600)][int]$TimeoutSeconds = 20,
    [string]$TranscriptPath,
    [ValidateSet('resistor','dc','single-phase','three-phase')][string]$Drive = 'resistor',
    [ValidateCount(3,3)][int[]]$SupplyOrigin,
    [ValidateCount(3,3)][int[]]$ContactOrigin,
    [ValidateCount(3,3)][int[]]$ReturnOrigin,
    [guid]$TrainId,
    [guid]$AuditId
)
$ErrorActionPreference = 'Stop'
if (-not [System.IO.Path]::IsPathRooted($Script) -and -not (Test-Path -LiteralPath $Script)) {
    $Script = Join-Path $PSScriptRoot $Script
}
$code = [string](Get-Content -Raw -Encoding UTF8 -LiteralPath $Script)
if ($Script -like '*cee-solve-audit.js') {
    $owner = if ($AuditId) { $AuditId.ToString() | ConvertTo-Json -Compress } else { 'null' }
    $code = "var ceeAuditId = $owner;`n" + $code
}
if ($PSBoundParameters.ContainsKey('SupplyOrigin')) {
    $code = 'var ceeSupplyOrigin = ' + (ConvertTo-Json -InputObject $SupplyOrigin -Compress) + ";`n" + $code
}
else {
    $code = "var ceeSupplyOrigin = undefined;`n" + $code
}
foreach ($name in 'ContactOrigin','ReturnOrigin') {
    $value = if ($PSBoundParameters.ContainsKey($name)) { ConvertTo-Json -InputObject $PSBoundParameters[$name] -Compress } else { 'undefined' }
    $code = "var cee$name = $value;`n" + $code
}
if ($PSBoundParameters.ContainsKey('TrainId')) {
    $code = 'var ceeTrainId = ' + ($TrainId.ToString() | ConvertTo-Json -Compress) + ";`n" + $code
}
$code = 'var ceeDrive = ' + ($Drive | ConvertTo-Json -Compress) + ";`n" + $code
if ($PSBoundParameters.ContainsKey('Origin')) {
    $code = 'var ceeSceneOrigin = ' + (ConvertTo-Json -InputObject $Origin -Compress) + ";`n" + $code
} else {
    $code = "var ceeSceneOrigin = undefined;`n" + $code
}
$code = 'var ceeSceneAction = ' + ($Action | ConvertTo-Json -Compress) + ";`n" +
    'var ceeSceneFixture = ' + ($Fixture | ConvertTo-Json -Compress) + ";`n" + $code
$request = @{jsonrpc='2.0';id=1;method='tools/call';params=@{name='eval_js';arguments=@{side='server';code=$code;timeout_ms=1000*$TimeoutSeconds}}}
$response = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/mcp" -Method Post -ContentType 'application/json' -Body ($request | ConvertTo-Json -Depth 12) -TimeoutSec ($TimeoutSeconds + 10)
if ($TranscriptPath) {
    @{time=[DateTime]::UtcNow.ToString('o');script=$Script;action=$Action;fixture=$Fixture;code=$code;response=$response} | ConvertTo-Json -Depth 20 -Compress | Add-Content -Encoding UTF8 -LiteralPath $TranscriptPath
}
$response | ConvertTo-Json -Depth 20
if ($response.error) { throw "AutoJS RPC failed: $($response.error.message)" }
if ($response.result.isError) { throw "AutoJS $Action failed: $($response.result.content[0].text)" }
if ($Action -eq 'benchmark') {
    $evaluation = $response.result.content[0].text | ConvertFrom-Json
    if (-not $evaluation.ok -or -not ($evaluation.value | ConvertFrom-Json).passed) {
        throw 'Creative plant benchmark failed.'
    }
}
