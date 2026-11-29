#Requires -Version 7.2
[CmdletBinding()]
param(
    [string]$Config = (Join-Path $PSScriptRoot '../wrangler.jsonc'),
    [ValidateSet('production', 'staging')][string]$Environment = 'production',
    [switch]$ConfiguredOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$configPath = (Resolve-Path -LiteralPath $Config).ProviderPath
$configuration = Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json -AsHashtable
$target = $configuration['env']?[$Environment]
if (-not $target) { throw "Missing env.$Environment in $configPath." }
$accountId = $target['account_id'] ?? $configuration['account_id']
if ($accountId -cnotmatch '\A[0-9a-f]{32}\z') {
    throw 'Set account_id to the 32-character ID shown in the intended Cloudflare account.'
}
if ($env:CLOUDFLARE_ACCOUNT_ID -and $env:CLOUDFLARE_ACCOUNT_ID -cne $accountId) {
    throw 'CLOUDFLARE_ACCOUNT_ID differs from the configured Cloudflare account. Make them agree before running remote commands.'
}
$origin = $target['vars']?['RIDGECAST_PUBLIC_ORIGIN']
$address = $null
if ($origin -cnotmatch '\Ahttps://[a-z0-9.-]+\z' -or $origin -match '\.example\.workers\.dev\z|\.example\.org\z' -or
    -not [uri]::TryCreate($origin, [UriKind]::Absolute, [ref]$address) -or
    $origin -cne $address.GetLeftPart([UriPartial]::Authority)) {
    throw "Set env.$Environment.vars.RIDGECAST_PUBLIC_ORIGIN to the exact live HTTPS address without a trailing slash."
}
$bindings = @($target['d1_databases'] | Where-Object { $_ -and $_['binding'] -ceq 'DB' })
if ($bindings.Count -ne 1 -or $bindings[0]['database_name'] -cnotmatch '\A[a-z0-9_-]{1,64}\z' -or
    $bindings[0]['database_id'] -cnotmatch '\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z') {
    throw "Set one DB binding with a D1 database name and UUID in env.$Environment.d1_databases."
}
$database = $bindings[0]
$worker = $target['name'] ?? "$($configuration['name'])-$Environment"
Write-Host "Configuration $configPath"
Write-Host "Environment $Environment"
Write-Host "Cloudflare account $accountId"
Write-Host "Worker $worker"
Write-Host "D1 database $($database['database_name']) ($($database['database_id']))"
Write-Host "Public origin $origin"
if ($ConfiguredOnly) { return }

$wrangler = Join-Path $PSScriptRoot '../node_modules/wrangler/bin/wrangler.js'
if (-not (Test-Path -LiteralPath $wrangler -PathType Leaf)) { throw 'Run npm ci in online-host before checking D1.' }
$previousCi = $env:CI
try {
    $env:CI = 'true'
    $raw = & node $wrangler d1 list --json --config $configPath --env $Environment
    if ($LASTEXITCODE -ne 0) { throw 'Wrangler could not list D1 databases. Check its output, your login and the account permissions.' }
    $databases = ($raw -join "`n") | ConvertFrom-Json -AsHashtable -NoEnumerate
} finally {
    $env:CI = $previousCi
}
if ($databases -isnot [array]) { throw 'Wrangler returned an unexpected D1 database list.' }
$matching = @($databases | Where-Object { $_['name'] -ceq $database['database_name'] })
if ($matching.Count -eq 0) {
    throw 'That database name is absent from the selected account. Confirm the target above before using the manual create command.'
}
if ($matching.Count -ne 1 -or $matching[0]['uuid'] -cne $database['database_id']) {
    throw "That database name exists, but the UUID differs. The account listed UUID $($matching[0]['uuid']). Review the configured target before continuing."
}
Write-Host 'Wrangler found that exact database name and UUID in the selected account.'
