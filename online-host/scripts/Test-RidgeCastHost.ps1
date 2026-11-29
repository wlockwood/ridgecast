#Requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Origin,
    [switch]$ReadinessOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$address = $null
if (-not [uri]::TryCreate($Origin, [UriKind]::Absolute, [ref]$address) -or
    $Origin -cne $address.GetLeftPart([UriPartial]::Authority) -or
    $address.UserInfo -or
    ($address.Scheme -ne 'https' -and ($address.Scheme -ne 'http' -or -not $address.IsLoopback))) {
    throw 'Enter an exact HTTPS origin such as https://networks.example.org, or an HTTP loopback origin for local testing. Omit the trailing slash, path, query and fragment.'
}

function Invoke-HostGet([string]$Path, [string]$Token) {
    $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Get, "$Origin$Path")
    $response = $null
    try {
        $request.Headers.Accept.ParseAdd('application/json')
        $request.Headers.UserAgent.ParseAdd('RidgeCast-Hosting-Check/1.0')
        if ($Token) {
            $request.Headers.Authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer', $Token)
        }
        $response = $client.SendAsync($request).GetAwaiter().GetResult()
        $data = $null
        if ($response.IsSuccessStatusCode -and $response.Content.Headers.ContentType -and
            $response.Content.Headers.ContentType.MediaType -eq 'application/json') {
            $data = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult() |
                ConvertFrom-Json -AsHashtable -NoEnumerate
        }
        return @{ Status = [int]$response.StatusCode; Data = $data }
    } catch {
        # Do not print request or response details, even on errors from an unexpected host.
        return @{ Status = 0; Data = $null }
    } finally {
        if ($response) { $response.Dispose() }
        $request.Dispose()
    }
}

function Format-HttpResult([int]$Status) {
    if ($Status -eq 0) { return 'request failed or returned invalid JSON' }
    if ($Status -ge 300 -and $Status -lt 400) { return "HTTP $Status redirect refused" }
    return "HTTP $Status"
}

$handler = [Net.Http.HttpClientHandler]::new()
$handler.AllowAutoRedirect = $false
$handler.UseCookies = $false
$handler.UseProxy = $false
$client = [Net.Http.HttpClient]::new($handler)
$client.Timeout = [TimeSpan]::FromSeconds(15)
$client.MaxResponseContentBufferSize = 1MB
$publisherToken = $null
try {
    Write-Host "Host $Origin"
    $health = Invoke-HostGet '/v1/health'
    $ready = $health.Status -eq 200 -and $health.Data -is [Collections.IDictionary] -and
        $health.Data['api_version'] -eq 1 -and $health.Data['ready'] -is [bool] -and $health.Data['ready']
    if ($ready) {
        Write-Host 'Readiness passed. The host reports API version 1 and a ready database.'
    } else {
        Write-Host "Readiness failed ($(Format-HttpResult $health.Status)). Expected API version 1 and ready true."
    }
    if ($ReadinessOnly) {
        if (-not $ready) { exit 1 }
        return
    }

    $publisherToken = Read-Host -MaskInput "Publisher token for $Origin (press Enter to skip)"
    if (-not $publisherToken) {
        Write-Host 'Publisher access skipped.'
        if (-not $ready) { exit 1 }
        return
    }
    if ($publisherToken -cnotmatch '\A[0-9a-f]{64}\z') {
        throw 'A publisher token has 64 lowercase hexadecimal characters.'
    }
    $listing = Invoke-HostGet '/v1/networks' $publisherToken
    $publisher = $listing.Status -eq 200 -and $listing.Data -is [array] -and
        @($listing.Data | Where-Object { $_ -isnot [Collections.IDictionary] -or
            $_['id'] -isnot [string] -or $_['title'] -isnot [string] }).Count -eq 0
    if ($publisher) {
        Write-Host "Publisher access passed. The host returned $($listing.Data.Count) network(s)."
    } else {
        Write-Host "Publisher access failed ($(Format-HttpResult $listing.Status)). Confirm the host and publisher token."
    }
    if (-not ($ready -and $publisher)) { exit 1 }
} finally {
    $publisherToken = $null
    $client.Dispose()
}
