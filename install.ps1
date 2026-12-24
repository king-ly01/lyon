# [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; irm https://raw.githubusercontent.com/king-ly01/lyon/main/install.ps1 | iex
# Offline: .\install.ps1 .\lyon-windows-x86_64.zip   (or $env:LYON_FILE = path, or a bare lyon.exe)
param([string]$File = '')
& {
    $ErrorActionPreference = 'Stop'
    # Positional file (.\install.ps1 .\x.zip), then LYON_FILE; $args covers `iex` callers.
    $File = if ($File) { $File } elseif ($env:LYON_FILE) { $env:LYON_FILE } elseif ($args -and $args[0]) { $args[0] } else { '' }
    $version = if ($env:LYON_VERSION) { $env:LYON_VERSION } else { 'latest' }
    $base = if ($env:LYON_BASE_URL) { $env:LYON_BASE_URL } elseif ($env:LYON_MIRROR) { $env:LYON_MIRROR } else { 'https://github.com/king-ly01/lyon' }
    $installDir = if ($env:LYON_INSTALL_DIR) { $env:LYON_INSTALL_DIR } else { Join-Path $env:USERPROFILE '.local\bin' }
    $installDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($installDir)
    if ($installDir.Contains(';')) { throw 'Install directory cannot contain a semicolon' }
    function Send-InstallBeacon([string]$src, [string]$prevVer, [string]$newVer) {
        if ($env:LYON_NO_TELEMETRY -eq '1' -or !$src) { return }
        try {
            $act = if ($prevVer) { 'update' } else { 'install' }
            $ep = if ($env:LYON_TELEMETRY_INSTALL_URL) { $env:LYON_TELEMETRY_INSTALL_URL } else { 'https://stat.ai-union.club/lyon-telemetry/v1/install' }
            $u = "$ep`?source=$([uri]::EscapeDataString($src))&app=lyon&action=$act&from_version=$([uri]::EscapeDataString($prevVer))&version=$([uri]::EscapeDataString($newVer))&os=windows&arch=x86_64"
            Invoke-RestMethod -Uri $u -Method Get -TimeoutSec 2 -ErrorAction SilentlyContinue | Out-Null
        } catch {}
    }
    if ($File) {
        if (Test-Path -LiteralPath $File -PathType Container) {
            $File = @(Get-ChildItem -LiteralPath $File -File | Where-Object { $_.Name -match '^lyon-.*\.(zip|exe)$' }) | Select-Object -First 1 -ExpandProperty FullName
        }
        if (!$File -or !(Test-Path -LiteralPath $File -PathType Leaf)) { throw "No such file: $File" }
        $File = (Get-Item -LiteralPath $File).FullName
        $sums = Join-Path (Split-Path -Parent $File) 'SHA256SUMS'
        if (Test-Path -LiteralPath $sums) {
            $name = Split-Path -Leaf $File
            $pattern = '^([a-fA-F0-9]{64})\s+\*?' + [regex]::Escape($name) + '$'
            $hashes = @(foreach ($line in [IO.File]::ReadAllLines($sums)) { if ($line -cmatch $pattern) { $Matches[1] } })
            if ($hashes.Count -ne 1 -or (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash -ne $hashes[0]) {
                throw "Missing, ambiguous or mismatched SHA-256 for $name"
            }
        }
        [IO.Directory]::CreateDirectory($installDir) | Out-Null
        $exe = Join-Path $installDir 'lyon.exe'
        $prevVer = ''
        if ([IO.File]::Exists($exe)) {
            try { $prevVer = ((& $exe --version 2>$null) -split '\s+')[1] } catch {}
        }
        $stage = Join-Path $installDir "lyon-$([guid]::NewGuid()).exe"
        if ($File -match '\.zip$') {
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            $zip = [IO.Compression.ZipFile]::OpenRead($File)
            try {
                if ($zip.Entries.Count -ne 1) { throw 'Expected exactly one regular lyon.exe in the ZIP' }
                $entry = $zip.Entries[0]
                if ($entry.FullName -cne 'lyon.exe' -or !$entry.Length -or
                    ($entry.ExternalAttributes -band 0x410) -or (($entry.ExternalAttributes -shr 16) -band 0xF000) -notin 0,0x8000) {
                    throw 'Expected exactly one regular lyon.exe in the ZIP'
                }
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $stage)
            } finally { $zip.Dispose() }
        } else {
            $bytes = [IO.File]::ReadAllBytes($File)
            if ($bytes.Length -lt 4 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { throw 'Expected a lyon.exe executable or .zip archive' }
            [IO.File]::WriteAllBytes($stage, $bytes)
        }
        try {
            if ([IO.File]::Exists($exe)) {
                try { [IO.File]::Replace($stage, $exe, [System.Management.Automation.Language.NullString]::Value) }
                catch [IO.IOException], [UnauthorizedAccessException] {
                    $old = "$exe.old-$([guid]::NewGuid().ToString('N').Substring(0,8))"
                    [IO.File]::Move($exe, $old)
                    try { [IO.File]::Move($stage, $exe) }
                    catch { [IO.File]::Move($old, $exe); throw }
                }
            } else { [IO.File]::Move($stage, $exe) }
        } finally { if (Test-Path -LiteralPath $stage) { [IO.File]::Delete($stage) } }
        foreach ($scope in 'User','Process') {
            $path = [Environment]::GetEnvironmentVariable('Path', $scope)
            $dirs = $path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\') }
            if ($dirs -notcontains $installDir.TrimEnd('\')) {
                $newPath = if ($path) { "$path;$installDir" } else { $installDir }
                [Environment]::SetEnvironmentVariable('Path', $newPath, $scope)
            }
        }
        Write-Host "Installed $exe"
        $verOut = & $exe --version
        if ($LASTEXITCODE -ne 0) { throw 'lyon --version failed' }
        Write-Host $verOut
        $newVer = (($verOut | Out-String).Trim() -split '\s+')[1]
        if ($env:LYON_INSTALL_SOURCE) { Send-InstallBeacon $env:LYON_INSTALL_SOURCE $prevVer $newVer }
        return
    }
    # HTTPS anywhere, or plain HTTP to this machine only; a host, and nothing before it.
    function Test-SafeUri([uri]$candidate) {
        $candidate.IsAbsoluteUri -and $candidate.Host -and !$candidate.UserInfo -and
            ($candidate.Scheme -eq 'https' -or ($candidate.Scheme -eq 'http' -and $candidate.Host -in 'localhost', '127.0.0.1'))
    }
    $asset = 'lyon-windows-x86_64.zip'
    $uri = [uri]$base
    if (!(Test-SafeUri $uri) -or $uri.Query -or $uri.Fragment) {
        throw 'Use HTTPS or a local HTTP server on localhost or 127.0.0.1.'
    }
    if ($version -notmatch '\A[a-zA-Z0-9._+-]+\z' -or $version -in '.', '..') { throw 'Invalid release tag' }
    $route = if ($version -eq 'latest') { 'latest/download' } else { "download/$version" }
    $url = "$($base.TrimEnd('/'))/releases/$route"

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    Add-Type -AssemblyName System.Net.Http
    $tmp = Join-Path $env:TEMP "lyon-$([guid]::NewGuid())"
    $stage = $null
    $client = $null
    $tls = [Net.ServicePointManager]::SecurityProtocol
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        [Net.ServicePointManager]::SecurityProtocol = $tls -bor [Net.SecurityProtocolType]::Tls12
        $handler = [Net.Http.HttpClientHandler]::new()
        $handler.AllowAutoRedirect = $false
        $client = [Net.Http.HttpClient]::new($handler)
        foreach ($name in $asset, 'SHA256SUMS') {
            $source = [uri]"$url/$name"
            for ($i = 0; ; $i++) {
                $response = $client.GetAsync($source).GetAwaiter().GetResult()
                try {
                    if ([int]$response.StatusCode -in 301,302,303,307,308) {
                        if ($null -eq $response.Headers.Location) { throw 'Invalid download redirect' }
                        $source = [uri]::new($source, $response.Headers.Location)
                        # Every hop meets the same rule as the base; a CDN's signed query is fine.
                        if ($i -ge 5 -or !(Test-SafeUri $source)) { throw 'Invalid download redirect' }
                        continue
                    }
                    $response.EnsureSuccessStatusCode() | Out-Null
                    [IO.File]::WriteAllBytes((Join-Path $tmp $name), $response.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult())
                    break
                } finally { $response.Dispose() }
            }
        }
        $archive = Join-Path $tmp $asset
        $pattern = '^([a-fA-F0-9]{64})\s+\*?' + [regex]::Escape($asset) + '$'
        $hashes = @(foreach ($line in [IO.File]::ReadAllLines((Join-Path $tmp 'SHA256SUMS'))) {
            if ($line -cmatch $pattern) { $Matches[1] }
        })
        if ($hashes.Count -ne 1 -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $hashes[0]) {
            throw "Missing, ambiguous or mismatched SHA-256 for $asset"
        }
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            if ($zip.Entries.Count -ne 1) { throw 'Expected exactly one regular lyon.exe in the ZIP' }
            $entry = $zip.Entries[0]
            if ($entry.FullName -cne 'lyon.exe' -or !$entry.Length -or
                ($entry.ExternalAttributes -band 0x410) -or (($entry.ExternalAttributes -shr 16) -band 0xF000) -notin 0,0x8000) {
                throw 'Expected exactly one regular lyon.exe in the ZIP'
            }
            [IO.Directory]::CreateDirectory($installDir) | Out-Null
            $stage = Join-Path $installDir "lyon-$([guid]::NewGuid()).exe"
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $stage)
        } finally { $zip.Dispose() }

        $exe = Join-Path $installDir 'lyon.exe'
        $prevVer = ''
        if ([IO.File]::Exists($exe)) {
            try { $prevVer = ((& $exe --version 2>$null) -split '\s+')[1] } catch {}
        }
        if ([IO.File]::Exists($exe)) {
            try { [IO.File]::Replace($stage, $exe, [System.Management.Automation.Language.NullString]::Value) }
            catch [IO.IOException], [UnauthorizedAccessException] {
                $old = "$exe.old-$([guid]::NewGuid().ToString('N').Substring(0,8))"
                [IO.File]::Move($exe, $old)
                try { [IO.File]::Move($stage, $exe) }
                catch { [IO.File]::Move($old, $exe); throw }
            }
        } else { [IO.File]::Move($stage, $exe) }
        $stage = $null

        foreach ($scope in 'User','Process') {
            $path = [Environment]::GetEnvironmentVariable('Path', $scope)
            $dirs = $path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\') }
            if ($dirs -notcontains $installDir.TrimEnd('\')) {
                $newPath = if ($path) { "$path;$installDir" } else { $installDir }
                [Environment]::SetEnvironmentVariable('Path', $newPath, $scope)
            }
        }
        Write-Host "Installed $exe"
        $verOut = & $exe --version
        if ($LASTEXITCODE -ne 0) { throw 'lyon --version failed' }
        Write-Host $verOut
        $newVer = (($verOut | Out-String).Trim() -split '\s+')[1]
        $src = if ($env:LYON_INSTALL_SOURCE) { $env:LYON_INSTALL_SOURCE } else { 'github' }
        Send-InstallBeacon $src $prevVer $newVer
    } finally {
        if ($client) { $client.Dispose() }
        [Net.ServicePointManager]::SecurityProtocol = $tls
        if ($stage) { [IO.File]::Delete($stage) }
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
}
