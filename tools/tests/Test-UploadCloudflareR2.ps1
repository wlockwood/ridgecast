# Run with: pwsh -NoProfile -File tools/tests/Test-UploadCloudflareR2.ps1
# Python 3.9+ verifies native SigV4 independently. AWS CLI is replaced, and
# the real HTTP uploader sends a fixture only to a temporary loopback server.
#requires -Version 7.2
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$uploader = Join-Path $PSScriptRoot '../Upload-CloudflareR2.ps1'
$scratchRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $scratchRoot ('r2-upload-test-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($scratch)
$global:r2UploadTest_metadataFile = $null
$global:r2UploadTest_fail = $false
$global:r2UploadTest_expectMetadata = $true
$originalTokens = @{ AWS_SESSION_TOKEN = $env:AWS_SESSION_TOKEN; AWS_SECURITY_TOKEN = $env:AWS_SECURITY_TOKEN }
function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function aws {
    Assert ($args[0] -eq 's3' -and $args[1] -eq 'cp') 'Upload did not use aws s3 cp.'
    Assert ([string]::IsNullOrEmpty($env:AWS_SESSION_TOKEN)) 'AWS CLI inherited an unrelated session token.'
    Assert ([string]::IsNullOrEmpty($env:AWS_SECURITY_TOKEN)) 'AWS CLI inherited an unrelated legacy security token.'
    $metadataIndex = [array]::IndexOf($args, '--metadata')
    if ($global:r2UploadTest_expectMetadata) {
        Assert ($metadataIndex -ge 0) 'AWS CLI upload omitted object metadata.'
        $value = [string]$args[$metadataIndex + 1]
        if ($value.StartsWith('file://')) {
            $global:r2UploadTest_metadataFile = $value.Substring(7)
            $value = [IO.File]::ReadAllText($global:r2UploadTest_metadataFile, [Text.Encoding]::ASCII)
        }
        $metadata = ConvertFrom-Json -InputObject $value -AsHashtable
        Assert ($metadata['description'] -ceq 'WorldPop constrained, 2020 "UN adjusted"') 'Metadata spaces, commas or quotes were lost.'
        Assert ($metadata['attribution'] -ceq '© WorldPop; CC BY 4.0') 'Metadata Unicode or punctuation was lost.'
        Assert ($metadata['year'] -ceq '2020') 'Metadata values were not converted to strings.'
    } else {
        Assert ($metadataIndex -lt 0) 'Upload without metadata added a metadata option.'
    }
    $global:LASTEXITCODE = $(if ($global:r2UploadTest_fail) { 9 } else { 0 })
}
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading.Tasks;
public sealed class R2UploadFixtureServer : IDisposable {
    readonly TcpListener listener;
    public int Port { get; }
    public Task<string> Request { get; }
    public R2UploadFixtureServer() {
        listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        Port = ((IPEndPoint)listener.LocalEndpoint).Port;
        Request = Task.Run(() => {
            using (var client = listener.AcceptTcpClient())
            using (var stream = client.GetStream())
            using (var reader = new StreamReader(stream, Encoding.ASCII, false, 1024, true)) {
                client.ReceiveTimeout = 5000;
                var headers = new StringBuilder();
                int contentLength = 0;
                string line;
                while (!string.IsNullOrEmpty(line = reader.ReadLine())) {
                    headers.AppendLine(line);
                    if (line.StartsWith("Content-Length:", StringComparison.OrdinalIgnoreCase))
                        contentLength = int.Parse(line.Substring(15).Trim());
                }
                var body = new char[contentLength];
                if (reader.ReadBlock(body, 0, body.Length) != body.Length)
                    throw new IOException("Incomplete fixture upload");
                var response = Encoding.ASCII.GetBytes("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.Write(response, 0, response.Length);
                return headers.ToString();
            }
        });
    }
    public void Dispose() { listener.Stop(); }
}
'@
try {
    $file = Join-Path $scratch 'country with spaces.tif'
    [IO.File]::WriteAllText($file, 'fixture')
    $parameters = @{
        FilePath = $file; Bucket = 'worldpop'; EndpointUrl = 'https://example.invalid'
        AccessKeyId = 'fixture-key'; SecretAccessKey = 'fixture-secret'; UseAwsCli = $true
    }
    $metadata = @{ description = 'WorldPop constrained, 2020 "UN adjusted"'; 'x-amz-meta-attribution' = '© WorldPop; CC BY 4.0'; year = 2020 }
    $env:AWS_SESSION_TOKEN = 'unrelated-session-token'
    $env:AWS_SECURITY_TOKEN = 'unrelated-legacy-token'
    $result = & $uploader @parameters -Metadata $metadata -PassThru
    Assert ($env:AWS_SESSION_TOKEN -ceq 'unrelated-session-token' -and $env:AWS_SECURITY_TOKEN -ceq 'unrelated-legacy-token') 'Successful upload did not restore AWS tokens.'
    Assert ($result.Method -eq 'AWS-CLI' -and $result.Key -eq 'country with spaces.tif') 'Upload result changed.'
    if ($global:r2UploadTest_metadataFile) {
        Assert (-not (Test-Path -LiteralPath $global:r2UploadTest_metadataFile)) 'Successful upload left its temporary metadata file.'
    }
    $global:r2UploadTest_fail = $true
    try { & $uploader @parameters -Metadata $metadata; throw 'Expected AWS CLI failure.' }
    catch { Assert ($_.Exception.Message -like '*AWS CLI upload failed with exit code 9*') "Unexpected failure: $_" }
    Assert ($env:AWS_SESSION_TOKEN -ceq 'unrelated-session-token' -and $env:AWS_SECURITY_TOKEN -ceq 'unrelated-legacy-token') 'Failed upload did not restore AWS tokens.'
    if ($global:r2UploadTest_metadataFile) {
        Assert (-not (Test-Path -LiteralPath $global:r2UploadTest_metadataFile)) 'Failed upload left its temporary metadata file.'
    }
    $global:r2UploadTest_fail = $false
    $global:r2UploadTest_expectMetadata = $false
    & $uploader @parameters
    foreach ($useCli in @($true, $false)) {
        foreach ($invalidKey in @('./tile.tif', 'one/../two.tif', '.', '..', 'one/.', 'one/..')) {
            $keyParameters = $parameters.Clone()
            $keyParameters.UseAwsCli = $useCli
            try { & $uploader @keyParameters -Key $invalidKey -TimeoutSeconds 1; throw 'Expected dot-segment rejection.' }
            catch { Assert ($_.Exception.Message -like '*dot path segments*') "Unexpected dot-segment failure: $_" }
        }
    }
    $validKey = & $uploader @parameters -Key 'country.v1/.../tile..tif' -PassThru
    Assert ($validKey.Key -ceq 'country.v1/.../tile..tif') 'Ordinary dots in object names were rejected or altered.'
    $server = [R2UploadFixtureServer]::new()
    try {
        $nativeParameters = $parameters.Clone()
        $nativeParameters.UseAwsCli = $false
        $nativeParameters.EndpointUrl = "http://127.0.0.1:$($server.Port)"
        & $uploader @nativeParameters -Key 'country/.../tile 2020.tif' -Metadata @{ description = "  WorldPop `t constrained   2020  " } -TimeoutSeconds 5 -PassThru | Out-Null
        $request = $server.Request.GetAwaiter().GetResult()
    } finally { $server.Dispose() }
    $requestFile = Join-Path $scratch 'request.txt'
    [IO.File]::WriteAllText($requestFile, $request, [Text.UTF8Encoding]::new($false))
    $signatureValidator = Join-Path $scratch 'verify_signature.py'
    [IO.File]::WriteAllText($signatureValidator, @'
import hashlib
import hmac
import re
import sys
from pathlib import Path

lines = Path(sys.argv[1]).read_text(encoding="utf-8").splitlines()
method, path, _ = lines[0].split(" ")
assert method == "PUT" and path == "/worldpop/country/.../tile%202020.tif", lines[0]
headers = {name.lower(): value.strip() for name, value in (line.split(":", 1) for line in lines[1:])}
assert headers["x-amz-meta-description"] == "WorldPop constrained 2020", headers
match = re.fullmatch(r"AWS4-HMAC-SHA256 Credential=fixture-key/([^,]+), SignedHeaders=([^,]+), Signature=([0-9a-f]{64})", headers["authorization"])
assert match, headers["authorization"]
scope, signed, signature = match.groups()
assert signed == "host;x-amz-content-sha256;x-amz-date;x-amz-meta-description", signed
payload_hash = hashlib.sha256(b"fixture").hexdigest()
assert headers["x-amz-content-sha256"] == payload_hash
canonical_headers = "".join(f"{name}:{' '.join(headers[name].split())}\n" for name in signed.split(";"))
canonical = f"PUT\n{path}\n\n{canonical_headers}\n{signed}\n{payload_hash}"
to_sign = f"AWS4-HMAC-SHA256\n{headers['x-amz-date']}\n{scope}\n{hashlib.sha256(canonical.encode()).hexdigest()}"
key = b"AWS4fixture-secret"
for component in scope.split("/"):
    key = hmac.new(key, component.encode(), hashlib.sha256).digest()
assert hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest() == signature, "Native SigV4 signature did not match independently normalized headers"
'@, [Text.UTF8Encoding]::new($false))
    & python $signatureValidator $requestFile
    Assert ($LASTEXITCODE -eq 0) 'Native HTTP metadata or SigV4 signature validation failed.'
    Write-Host 'PASS: AWS credential isolation, key validation, metadata preservation/normalization and independent native SigV4 verification.'
} finally {
    $env:AWS_SESSION_TOKEN = $originalTokens.AWS_SESSION_TOKEN
    $env:AWS_SECURITY_TOKEN = $originalTokens.AWS_SECURITY_TOKEN
    $tempPrefix = $scratchRoot.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    Assert ($scratch.StartsWith($tempPrefix, [StringComparison]::OrdinalIgnoreCase)) 'Unsafe cleanup path.'
    if (Test-Path -LiteralPath $scratch) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
