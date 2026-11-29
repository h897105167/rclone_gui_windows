#Requires -Version 7.2
<#
.SYNOPSIS
    Verify the native provider registry of the pinned rclone.exe from a Windows portable ZIP.
.DESCRIPTION
    Supply a trusted SHA256SUMS for the ZIP. For a published ZIP, also supply the
    schema-2 core-manifest.json from its release tag. No current workspace version
    or build outputs are used. This script does not download anything, start the
    GUI, or contact storage backends.
.EXAMPLE
    ./scripts/verify-core-providers.ps1 -PortableZip $zip -Checksums $sums -ManifestPath $releaseManifest
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$PortableZip,
    [Parameter(Mandatory)][string]$Checksums,
    [string]$ManifestPath = (Join-Path $PSScriptRoot '../packaging/core-manifest.json'),
    [string]$Source,
    [string]$EvidencePath
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This probe requires Windows.' }

function Get-LocalFile {
    param([string]$Path)
    $item = Get-Item -LiteralPath $Path
    if ($item -isnot [IO.FileInfo] -or $item.FullName.StartsWith('\\')) {
        throw 'The probe requires local files for the ZIP, checksums and manifest.'
    }
    return $item
}

function Invoke-ProbeRc {
    param([string]$Method, [hashtable]$Headers = @{}, [int]$ExpectedStatus = 200, [string]$Body = '{}')
    if ($child.HasExited) { throw 'The packaged core exited before the RC request.' }
    try {
        $response = Invoke-WebRequest -Uri "http://127.0.0.1:$port/$Method" -Method Post `
            -ContentType 'application/json' -Body $Body -Headers $Headers `
            -TimeoutSec 5 -NoProxy -MaximumRedirection 0 -SkipHttpErrorCheck
    } catch {
        throw "RC $Method failed to respond on the probe's loopback endpoint."
    }
    if ([int]$response.StatusCode -ne $ExpectedStatus) {
        throw "RC $Method returned HTTP $($response.StatusCode); expected $ExpectedStatus."
    }
    if ($ExpectedStatus -eq 200) {
        try { return ($response.Content | ConvertFrom-Json -AsHashtable) }
        catch { throw "RC $Method did not return valid JSON." }
    }
}

$archive = Get-LocalFile $PortableZip
$checksumsFile = Get-LocalFile $Checksums
$manifestFile = Get-LocalFile $ManifestPath
$manifest = Get-Content -LiteralPath $manifestFile.FullName -Raw | ConvertFrom-Json -AsHashtable
if ($manifest.schema_version -ne 2 -or $manifest.sources -isnot [System.Collections.IDictionary]) {
    throw 'A schema-2 core manifest with a sources object is required.'
}
if (-not $Source) { $Source = $manifest.default_source }
if (-not $Source -or $Source -cnotin $manifest.sources.Keys) { throw 'Unknown core source in the supplied manifest.' }
$pin = $manifest.sources[$Source]
foreach ($field in @('asset_sha256', 'exe_sha256', 'license_sha256')) {
    if ($pin[$field] -notmatch '^[0-9a-f]{64}$') { throw "Invalid manifest digest: $field." }
}
if (-not $pin.project -or -not $pin.asset_name -or -not $pin.version -or $pin.exe_bytes -le 0) {
    throw 'The selected core pin is missing its project, asset, version or executable length.'
}

$requiredIds = @('local', 'webdav')
$absentIds = @()
foreach ($key in $manifest.sources.Keys) {
    $ids = $manifest.sources[$key].extra_backends
    if ($ids -isnot [array]) { throw "Missing extra_backends array for source '$key'." }
    foreach ($id in $ids) {
        if ($id -isnot [string] -or $id -cnotmatch '^[a-z0-9][a-z0-9_-]*$') {
            throw "Invalid extra_backends entry for source '$key'."
        }
    }
    if ($key -ceq $Source) { $requiredIds += $ids } else { $absentIds += $ids }
}
$absentIds = @($absentIds | Where-Object { $_ -cnotin $requiredIds } | Sort-Object -Unique)

$expectedZipHashes = @(
    foreach ($line in Get-Content -LiteralPath $checksumsFile.FullName) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+?)\s*$' -and $Matches[2] -ceq $archive.Name) {
            $Matches[1].ToLowerInvariant()
        }
    }
)
if ($expectedZipHashes.Count -ne 1) { throw 'SHA256SUMS must contain exactly one entry for the supplied ZIP filename.' }

$scratch = Join-Path ([IO.Path]::GetTempPath()) ('rcgui-core-proof-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $scratch
$child = $null
try {
    $extract = Join-Path $scratch 'archive'
    $sandbox = Join-Path $scratch 'probe'
    $null = New-Item -ItemType Directory -Path (Join-Path $extract 'core'), $sandbox

    # Open one read-only stream for both checksum and extraction. Extract only the
    # known core files, not neighboring scripts or DLLs from the archive.
    $archiveStream = [IO.File]::OpenRead($archive.FullName)
    try {
        $zipSha = (Get-FileHash -InputStream $archiveStream -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($zipSha -ne $expectedZipHashes[0]) { throw 'The portable ZIP does not match SHA256SUMS.' }
        $archiveStream.Position = 0
        $zip = [IO.Compression.ZipArchive]::new($archiveStream, [IO.Compression.ZipArchiveMode]::Read, $true)
        try {
            foreach ($name in @('core/rclone.exe', 'core/rclone-COPYING.txt', 'core/.fetched.json')) {
                $entries = @($zip.Entries | Where-Object { $_.FullName.Replace('\', '/') -eq $name })
                if ($entries.Count -ne 1) { throw "Portable ZIP must contain exactly one '$name' at that path." }
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], (Join-Path $extract $name))
            }
        } finally { $zip.Dispose() }
    } finally { $archiveStream.Dispose() }

    $marker = Get-Content -LiteralPath (Join-Path $extract 'core/.fetched.json') -Raw | ConvertFrom-Json -AsHashtable
    if ($marker.source_key -cne $Source) { throw 'The packaged core marker reports the wrong source.' }
    foreach ($field in @('project', 'version', 'asset_name', 'asset_sha256', 'exe_sha256', 'license_sha256')) {
        if ($marker[$field] -ne $pin[$field]) { throw "The packaged core marker disagrees with the manifest: $field." }
    }
    $exe = Join-Path $extract 'core/rclone.exe'
    $license = Join-Path $extract 'core/rclone-COPYING.txt'
    $exeSha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
    $licenseSha = (Get-FileHash -LiteralPath $license -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($exeSha -ne $pin.exe_sha256 -or (Get-Item -LiteralPath $exe).Length -ne $pin.exe_bytes) {
        throw 'The extracted core executable does not match the manifest.'
    }
    if ($licenseSha -ne $pin.license_sha256) { throw 'The extracted core license does not match the manifest.' }

    $relativePaths = [ordered]@{ config = 'rclone.conf'; cache = 'cache'; temp = 'temp' }
    $config = Join-Path $sandbox $relativePaths.config
    $cache = Join-Path $sandbox $relativePaths.cache
    $temp = Join-Path $sandbox $relativePaths.temp
    $null = New-Item -ItemType Directory -Path $cache, $temp
    [IO.File]::WriteAllText($config, "# Synthetic CI config; no remotes.`n")

    $user = 'rcgui-ci-' + [guid]::NewGuid().ToString('N')
    $password = [guid]::NewGuid().ToString('N')
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $exe
    $start.WorkingDirectory = $sandbox
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardError = $true
    $start.RedirectStandardOutput = $true
    # Do not inherit rclone settings, proxy settings or runner secrets.
    $start.Environment.Clear()
    $start.Environment['SystemRoot'] = $env:SystemRoot
    foreach ($key in @('HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA')) { $start.Environment[$key] = $sandbox }
    $start.Environment['TEMP'] = $temp
    $start.Environment['TMP'] = $temp
    $start.Environment['RCLONE_RC_USER'] = $user
    $start.Environment['RCLONE_RC_PASS'] = $password
    foreach ($arg in @('rcd', '--rc-addr', '127.0.0.1:0', '--config', $config, '--cache-dir', $cache, '--temp-dir', $temp)) {
        $start.ArgumentList.Add($arg)
    }
    $child = [Diagnostics.Process]::Start($start)
    $null = $child.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
    $null = $child.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null)

    # Let Windows allocate the port. Look up only this child's listener by PID;
    # never scan or send anything to an endpoint not owned by the launched process.
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($child.HasExited) { throw "The packaged core exited during startup (exit $($child.ExitCode))." }
        $listeners = @(Get-NetTCPConnection -State Listen -OwningProcess $child.Id -ErrorAction SilentlyContinue)
        if ($listeners.Count) { break }
        Start-Sleep -Milliseconds 200
    } while ($timer.Elapsed.TotalSeconds -lt 30)
    if ($listeners.Count -ne 1 -or $listeners[0].LocalAddress -ne '127.0.0.1' -or $listeners[0].LocalPort -le 0) {
        throw 'Expected one loopback-only listener owned by the packaged core within 30 seconds.'
    }
    $port = $listeners[0].LocalPort

    Invoke-ProbeRc -Method 'rc/noopauth' -ExpectedStatus 401
    $basic = [Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes("${user}:$password"))
    $auth = @{ Authorization = "Basic $basic" }
    $challenge = [guid]::NewGuid().ToString('N')
    $authenticated = Invoke-ProbeRc -Method 'rc/noopauth' -Headers $auth -Body (@{ probe = $challenge } | ConvertTo-Json -Compress)
    if ($authenticated.probe -cne $challenge) { throw 'Authenticated RC did not echo the probe challenge.' }
    $coreVersion = Invoke-ProbeRc -Method 'core/version' -Headers $auth
    if ($coreVersion.version -cne $pin.version) { throw "RC core/version did not report the pinned version '$($pin.version)'." }

    $paths = Invoke-ProbeRc -Method 'config/paths' -Headers $auth
    foreach ($key in $relativePaths.Keys) {
        $reported = [string]$paths[$key]
        $expected = Join-Path $sandbox $relativePaths[$key]
        if (-not [IO.Path]::IsPathFullyQualified($reported) -or
            [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($reported)) -ine $expected) {
            throw "RC config/paths did not report the synthetic $key path."
        }
    }

    $registry = Invoke-ProbeRc -Method 'config/providers' -Headers $auth
    if ($registry.providers -isnot [array] -or $registry.providers.Count -eq 0) {
        throw 'RC config/providers did not report a nonempty provider array.'
    }
    $providerNames = @(
        foreach ($provider in $registry.providers) {
            # Name is the registered backend ID, not Prefix or a display label.
            $id = $provider['Name']
            if ($id -isnot [string] -or [string]::IsNullOrWhiteSpace($id) -or $id -match '[\p{C}]') {
                throw 'RC config/providers returned a missing or malformed Name.'
            }
            $id
        }
    )
    $sorted = @($providerNames | Sort-Object -CaseSensitive -Unique)
    if ($sorted.Count -ne $providerNames.Count) { throw 'RC config/providers returned duplicate provider IDs.' }
    $missing = @($requiredIds | Where-Object { $_ -cnotin $sorted })
    $unexpected = @($absentIds | Where-Object { $_ -cin $sorted })
    $evidence = [ordered]@{
        archive = $archive.Name
        archive_sha256 = $zipSha
        source = $Source
        source_asset_sha256 = $pin.asset_sha256
        core_exe_sha256 = $exeSha
        core_license_sha256 = $licenseSha
        core_version = $coreVersion.version
        rc_authenticated = $true
        synthetic_config_paths = $relativePaths
        provider_count = $sorted.Count
        provider_names = $sorted
        required_provider_ids = $requiredIds
        absent_provider_ids = $absentIds
        missing_provider_ids = $missing
        unexpected_provider_ids = $unexpected
    } | ConvertTo-Json -Depth 5
    if ($EvidencePath) { Set-Content -LiteralPath $EvidencePath -Value $evidence -Encoding utf8 }
    Write-Output $evidence
    if ($missing.Count -or $unexpected.Count) {
        throw "Native provider mismatch for '$Source': missing [$($missing -join ', ')]; unexpected [$($unexpected -join ', ')]."
    }
} finally {
    try {
        if ($null -ne $child) {
            try {
                if (-not $child.HasExited) { $child.Kill() }
                if (-not $child.WaitForExit(5000)) { throw 'The owned probe process did not exit.' }
            } finally { $child.Dispose() }
        }
    } finally {
        Remove-Item -LiteralPath $scratch -Recurse -Force
    }
}
