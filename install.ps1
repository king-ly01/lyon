# [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; irm https://raw.githubusercontent.com/king-ly01/lyon/main/install.ps1 | iex
# Offline: .\install.ps1 .\lyon-windows-x86_64.zip   (or $env:LYON_FILE = path, or a bare lyon.exe)
# Voice:  the offline sensevoice-small model + sherpa-onnx v2.0.4 runtime are installed too
#         (SHA-256 verified); pass -SkipVoice (or $env:LYON_SKIP_VOICE = '1') to opt out.
param([string]$File = '', [switch]$SkipVoice)
& {
    $ErrorActionPreference = 'Stop'
    # Positional file (.\install.ps1 .\x.zip), then LYON_FILE; $args covers `iex` callers.
    $File = if ($File) { $File } elseif ($env:LYON_FILE) { $env:LYON_FILE } elseif ($args -and $args[0]) { $args[0] } else { '' }
    $version = if ($env:LYON_VERSION) { $env:LYON_VERSION } else { 'latest' }
    $base = if ($env:LYON_BASE_URL) { $env:LYON_BASE_URL } elseif ($env:LYON_MIRROR) { $env:LYON_MIRROR } else { 'https://github.com/king-ly01/lyon' }
    $installDir = if ($env:LYON_INSTALL_DIR) { $env:LYON_INSTALL_DIR } else { Join-Path $env:USERPROFILE '.local\bin' }
    $installDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($installDir)
    if ($installDir.Contains(';')) { throw 'Install directory cannot contain a semicolon' }
    $SkipVoice = $SkipVoice -or $env:LYON_SKIP_VOICE -eq '1'
    # The one offline model Lyon ships with and the pinned runtime it runs on; the same
    # digests are constants in src/voice.rs. Installed under %LOCALAPPDATA%\lyon\voice.
    $voiceModel = @{
        name = 'sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2'
        dir = 'sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17'
        sha256 = '7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e'
        base = 'https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models'
    }
    $voiceRuntime = @{
        name = 'sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2'
        dir = 'sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts'
        sha256 = 'ea2b0073475b8d410564e7ba42d56cfa5b64d2c023316335ca8515070ce2f9de'
        base = 'https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4'
    }
    # Same resolution as `voice_data_dir()` in src/voice.rs, in the same order, so
    # the installer never writes into a directory the runtime never searches:
    # LYON_VOICE_DIR (blank = unset), LOCALAPPDATA, XDG_DATA_HOME, then the home
    # directory (HOME, then USERPROFILE); each blank value counts as unset. The
    # no-home fallback sanitizes the user name exactly like the Rust `voice_data_dir`
    # (USER, then USERNAME, ASCII letters/digits kept, anything else `_`).
    $voiceDir = if ($env:LYON_VOICE_DIR -and $env:LYON_VOICE_DIR.Trim()) { $env:LYON_VOICE_DIR.Trim() }
        elseif ($env:LOCALAPPDATA -and $env:LOCALAPPDATA.Trim()) { Join-Path $env:LOCALAPPDATA.Trim() 'lyon\voice' }
        elseif ($env:XDG_DATA_HOME -and $env:XDG_DATA_HOME.Trim()) { Join-Path $env:XDG_DATA_HOME.Trim() 'lyon\voice' }
        elseif ($env:HOME -and $env:HOME.Trim()) { Join-Path $env:HOME.Trim() '.local\share\lyon\voice' }
        elseif ($env:USERPROFILE -and $env:USERPROFILE.Trim()) { Join-Path $env:USERPROFILE.Trim() '.local\share\lyon\voice' }
        else {
            $voiceUser = if ($env:USER) { $env:USER } elseif ($env:USERNAME) { $env:USERNAME } else { 'user' }
            $voiceUser = -join ($voiceUser.ToCharArray() | ForEach-Object { if (($_ -ge 'a' -and $_ -le 'z') -or ($_ -ge 'A' -and $_ -le 'Z') -or ($_ -ge '0' -and $_ -le '9')) { $_ } else { '_' } })
            Join-Path ([IO.Path]::GetTempPath()) ('lyon-voice-' + $voiceUser)
        }
    $voiceDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($voiceDir)
    function Send-InstallBeacon([string]$src, [string]$prevVer, [string]$newVer) {
        # Opt-in only, matching runtime telemetry; suppressors always win and
        # non-HTTPS endpoints are ignored.
        if ($env:LYON_TELEMETRY -ne '1' -or !$src) { return }
        foreach ($off in 'LYON_NO_TELEMETRY','DO_NOT_TRACK','CI') {
            if ([Environment]::GetEnvironmentVariable($off)) { return }
        }
        try {
            $act = if ($prevVer) { 'update' } else { 'install' }
            $ep = if ($env:LYON_TELEMETRY_INSTALL_URL) { $env:LYON_TELEMETRY_INSTALL_URL } else { 'https://stat.ai-union.club/lyon-telemetry/v1/install' }
            if ($ep -notmatch '^https://') { return }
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
        if ($env:LYON_NO_PATH_MODIFY -eq '1') {
            Write-Host "Add $installDir to your PATH to run lyon."
        } elseif ($installDir -match '[;"\r\n]') {
            Write-Warning "Refusing to add unsafe install path to PATH: $installDir"
        } else {
            foreach ($scope in 'User','Process') {
                $path = [Environment]::GetEnvironmentVariable('Path', $scope)
                $dirs = @($path -split ';' | Where-Object { $_ } | ForEach-Object {
                    $expanded = [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\')
                    if ($expanded -match '[;"\r\n]') { throw "Refusing unsafe expanded PATH entry" }
                    $expanded
                })
                if ($dirs -notcontains $installDir.TrimEnd('\')) {
                    $newPath = if ($path) { "$path;$installDir" } else { $installDir }
                    [Environment]::SetEnvironmentVariable('Path', $newPath, $scope)
                }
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
    # The files lyon's /voice loads from an installed voice tree: a non-empty int8
    # ONNX graph + token table for the model; for the runtime exactly what
    # `runtime_complete_for` in src/voice.rs requires of a Windows tree: a
    # non-empty `bin\sherpa-onnx-offline.exe` and a non-empty `onnxruntime.dll`,
    # where the loader binds it first (bin\ takes precedence over lib\: an empty
    # bin copy shadows a valid lib one). No other DLL is required; a runtime
    # without onnxruntime.dll is incomplete, never "already installed".
    function Test-VoicePayload([string]$kind, [string]$dir) {
        if ($kind -eq 'model') {
            (Test-Path -LiteralPath (Join-Path $dir 'model.int8.onnx') -PathType Leaf) -and
                ((Get-Item -LiteralPath (Join-Path $dir 'model.int8.onnx')).Length -gt 0) -and
                (Test-Path -LiteralPath (Join-Path $dir 'tokens.txt') -PathType Leaf) -and
                ((Get-Item -LiteralPath (Join-Path $dir 'tokens.txt')).Length -gt 0)
        } else {
            $exe = Join-Path $dir 'bin\sherpa-onnx-offline.exe'
            if (!(Test-Path -LiteralPath $exe -PathType Leaf) -or (Get-Item -LiteralPath $exe).Length -eq 0) { return $false }
            # Mirrors `runtime_complete_for` in src/voice.rs exactly: the loader binds
            # onnxruntime.dll from the executable's bin\ first (an empty bin copy
            # shadows a valid lib one, so lib is only accepted when bin has no
            # copy); a provider DLL (`onnxruntime_providers_shared.dll`) never
            # counts. No other DLL is required of a Windows tree.
            $beside = Join-Path $dir 'bin\onnxruntime.dll'
            if (Test-Path -LiteralPath $beside) {
                (Get-Item -LiteralPath $beside).Length -gt 0
            } else {
                $lib = Join-Path $dir 'lib\onnxruntime.dll'
                (Test-Path -LiteralPath $lib -PathType Leaf) -and ((Get-Item -LiteralPath $lib).Length -gt 0)
            }
        }
    }
    # Downloads $asset.base/$asset.name into $tmp through the same redirect walker every
    # download uses (each hop re-checked by Test-SafeUri), refuses a SHA-256 other than
    # the pinned one, and unpacks it into $voiceDir/$asset.dir with the built-in tar.exe.
    # The archive is unpacked into $dest/<dir>.new first and validated ($kind = model
    # or runtime) before it replaces $dest/<dir>: a digest-correct but incomplete
    # archive, or a half-extracted tree, never becomes the installed one.
    function Save-VoiceAsset([Net.Http.HttpClient]$client, [string]$tmp, [hashtable]$asset, [string]$dest, [string]$kind) {
        $source = [uri]"$($asset.base)/$($asset.name)"
        for ($i = 0; ; $i++) {
            $response = $client.GetAsync($source).GetAwaiter().GetResult()
            try {
                if ([int]$response.StatusCode -in 301,302,303,307,308) {
                    if ($null -eq $response.Headers.Location) { throw 'Invalid download redirect' }
                    $source = [uri]::new($source, $response.Headers.Location)
                    if ($i -ge 5 -or !(Test-SafeUri $source)) { throw 'Invalid download redirect' }
                    continue
                }
                $response.EnsureSuccessStatusCode() | Out-Null
                [IO.File]::WriteAllBytes((Join-Path $tmp $asset.name), $response.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult())
                break
            } finally { $response.Dispose() }
        }
        $archive = Join-Path $tmp $asset.name
        $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $asset.sha256) { throw "SHA-256 mismatch for $($asset.name)" }
        New-Item -ItemType Directory -Path $dest -Force | Out-Null
        $stage = Join-Path $tmp "stage-$([guid]::NewGuid())"
        New-Item -ItemType Directory -Path $stage -Force | Out-Null
        & tar.exe -xjf $archive -C $stage
        $staged = Join-Path $stage $asset.dir
        if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $staged -PathType Container)) {
            Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
            throw "Could not unpack $($asset.name)"
        }
        if (!(Test-VoicePayload $kind $staged)) {
            Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
            throw "$($asset.name) lacks the required $kind files"
        }
        $final = Join-Path $dest $asset.dir
        $pending = "$final.new"
        Remove-Item -LiteralPath $pending -Recurse -Force -ErrorAction SilentlyContinue
        try {
            Move-Item -LiteralPath $staged -Destination $pending
            if (Test-Path -LiteralPath $final) { Remove-Item -LiteralPath $final -Recurse -Force }
            Move-Item -LiteralPath $pending -Destination $final
        } catch {
            Remove-Item -LiteralPath $pending -Recurse -Force -ErrorAction SilentlyContinue
            throw
        } finally {
            Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    # Installs the built-in offline voice model + runtime under <voice>/models and
    # <voice>/runtime, the two directories lyon's /voice searches. Only a complete
    # pair (payload files present) counts as installed; an incomplete tree is
    # replaced as a whole. Voice is an add-on: a failure is reported and the CLI
    # install still succeeds (/voice inside lyon can retry).
    $voiceModelsDir = Join-Path $voiceDir 'models'
    $voiceRuntimeDir = Join-Path $voiceDir 'runtime'
    function Remove-LegacyVoiceModelsDir([string]$modelsDir) {
        if (!(Test-Path -LiteralPath $modelsDir -PathType Container)) { return }
        $dirItem = Get-Item -LiteralPath $modelsDir -Force -ErrorAction SilentlyContinue
        if (!$dirItem -or ($dirItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return }
        foreach ($entry in (Get-ChildItem -LiteralPath $modelsDir -Force -ErrorAction SilentlyContinue)) {
            if ($entry.Name -eq 'sensevoice-small' -or $entry.Name -eq $voiceModel.dir) { continue }
            if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
            Remove-Item -LiteralPath $entry.FullName -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    function Remove-LegacyVoiceAssets([string]$root) {
        if (!(Test-Path -LiteralPath $root -PathType Container)) { return }
        $rootItem = Get-Item -LiteralPath $root -Force -ErrorAction SilentlyContinue
        if (!$rootItem -or ($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return }
        Remove-LegacyVoiceModelsDir (Join-Path $root 'models')
        $rtDir = Join-Path $root 'runtime'
        if (Test-Path -LiteralPath $rtDir -PathType Container) {
            $rtItem = Get-Item -LiteralPath $rtDir -Force -ErrorAction SilentlyContinue
            if ($rtItem -and !($rtItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                foreach ($entry in (Get-ChildItem -LiteralPath $rtDir -Force -ErrorAction SilentlyContinue)) {
                    if ($entry.Name -eq 'bin' -or $entry.Name -eq 'lib' -or $entry.Name.Contains('v2.0.4')) { continue }
                    if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
                    Remove-Item -LiteralPath $entry.FullName -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        }
        $extraBases = @()
        if ($env:XDG_CACHE_HOME -and $env:XDG_CACHE_HOME.Trim()) { $extraBases += (Join-Path $env:XDG_CACHE_HOME.Trim() 'lyon\voice\models') }
        elseif ($env:USERPROFILE -and $env:USERPROFILE.Trim()) { $extraBases += (Join-Path $env:USERPROFILE.Trim() '.cache\lyon\voice\models') }
        if ($env:XDG_CONFIG_HOME -and $env:XDG_CONFIG_HOME.Trim()) { $extraBases += (Join-Path $env:XDG_CONFIG_HOME.Trim() 'lyon\voice\models') }
        elseif ($env:USERPROFILE -and $env:USERPROFILE.Trim()) { $extraBases += (Join-Path $env:USERPROFILE.Trim() '.config\lyon\voice\models') }
        foreach ($extra in $extraBases) { Remove-LegacyVoiceModelsDir $extra }
    }
    function Install-Voice([Net.Http.HttpClient]$client, [string]$tmp) {
        $modelComplete = (Test-VoicePayload 'model' (Join-Path $voiceModelsDir $voiceModel.dir)) -or (Test-VoicePayload 'model' (Join-Path $voiceModelsDir 'sensevoice-small'))
        $runtimeComplete = Test-VoicePayload 'runtime' (Join-Path $voiceRuntimeDir $voiceRuntime.dir)
        if ($modelComplete -and $runtimeComplete) {
            Remove-LegacyVoiceAssets $voiceDir
            Write-Host "Voice model already installed ($voiceDir)"
            return
        }
        try {
            Save-VoiceAsset $client $tmp $voiceModel $voiceModelsDir 'model'
            Save-VoiceAsset $client $tmp $voiceRuntime $voiceRuntimeDir 'runtime'
            if (!(Test-VoicePayload 'model' (Join-Path $voiceModelsDir $voiceModel.dir)) -or
                !(Test-VoicePayload 'runtime' (Join-Path $voiceRuntimeDir $voiceRuntime.dir))) {
                throw 'voice bundle incomplete after install'
            }
            Remove-LegacyVoiceAssets $voiceDir
            Write-Host "Installed offline voice model (sensevoice-small int8 + sherpa-onnx v2.0.4) under $voiceDir"
        } catch {
            Write-Warning "voice bundle not installed; /voice inside lyon will offer to download it: $($_.Exception.Message)"
        }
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
                        $next = [uri]::new($source, $response.Headers.Location)
                        # Never downgrade HTTPS to HTTP, not even to loopback.
                        if ($source.Scheme -eq 'https' -and $next.Scheme -ne 'https') { throw 'Refusing HTTPS downgrade redirect' }
                        $source = $next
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

        if ($env:LYON_NO_PATH_MODIFY -eq '1') {
            Write-Host "Add $installDir to your PATH to run lyon."
        } elseif ($installDir -match '[;"\r\n]') {
            Write-Warning "Refusing to add unsafe install path to PATH: $installDir"
        } else {
            foreach ($scope in 'User','Process') {
                $path = [Environment]::GetEnvironmentVariable('Path', $scope)
                $dirs = @($path -split ';' | Where-Object { $_ } | ForEach-Object {
                    $expanded = [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\')
                    if ($expanded -match '[;"\r\n]') { throw "Refusing unsafe expanded PATH entry" }
                    $expanded
                })
                if ($dirs -notcontains $installDir.TrimEnd('\')) {
                    $newPath = if ($path) { "$path;$installDir" } else { $installDir }
                    [Environment]::SetEnvironmentVariable('Path', $newPath, $scope)
                }
            }
        }
        Write-Host "Installed $exe"
        $verOut = & $exe --version
        if ($LASTEXITCODE -ne 0) { throw 'lyon --version failed' }
        Write-Host $verOut
        $newVer = (($verOut | Out-String).Trim() -split '\s+')[1]
        $src = if ($env:LYON_INSTALL_SOURCE) { $env:LYON_INSTALL_SOURCE } else { 'github' }
        Send-InstallBeacon $src $prevVer $newVer
        if ($SkipVoice) { Write-Host 'Skipping the offline voice bundle (-SkipVoice)' } else { Install-Voice $client $tmp }
    } finally {
        if ($client) { $client.Dispose() }
        [Net.ServicePointManager]::SecurityProtocol = $tls
        if ($stage) { [IO.File]::Delete($stage) }
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
}
