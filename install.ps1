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
    $maxManifestBytes = 1MB
    $maxExeBytes = 512MB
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
    # Verifies the open archive stream against its entry in the adjacent
    # archive-level SHA256SUMS (the format the release publishes), never a
    # separate executable manifest. With -Required the manifest must exist;
    # otherwise only a bare executable may omit it. Whenever a manifest exists
    # exactly one well-formed matching entry is mandatory. The stream is hashed
    # in place and rewound, so the exact bytes verified are later consumed.
    function Assert-ArchiveHash([IO.Stream]$stream, [string]$name, [string]$sums, [switch]$Required) {
        if (!(Test-Path -LiteralPath $sums -PathType Leaf)) {
            if ($Required) { throw "Missing SHA256SUMS beside $name" }
            $stream.Position = 0
            return
        }
        $info = Get-Item -LiteralPath $sums
        if ($info.Length -le 0 -or $info.Length -gt $maxManifestBytes) { throw 'SHA256SUMS is empty or too large' }
        $bytes = [IO.File]::ReadAllBytes($sums)
        if ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) {
            throw 'SHA256SUMS must not have a BOM'
        }
        try { $text = [Text.UTF8Encoding]::new($false, $true).GetString($bytes) }
        catch { throw 'SHA256SUMS is not valid UTF-8' }
        $hashes = @()
        foreach ($raw in ($text -split "`r?`n")) {
            $line = $raw.Trim()
            if (!$line) { continue }
            if ($line -notmatch '\A([a-fA-F0-9]{64})[ \t]+\*?(.+)\z') { throw "Malformed SHA256SUMS line: $line" }
            if ($Matches[2] -ceq $name) { $hashes += $Matches[1] }
        }
        if ($hashes.Count -gt 1) { throw "Duplicate SHA-256 entries for $name in SHA256SUMS" }
        if ($hashes.Count -eq 0) { throw "Missing SHA-256 for $name in SHA256SUMS" }
        $stream.Position = 0
        $digest = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
        $stream.Position = 0
        if ($digest -ne $hashes[0].ToLowerInvariant()) { throw "Mismatched SHA-256 for $name" }
    }
    # Copies a staged executable from an untrusted stream into an exclusively
    # created file, enforcing both the actual-byte ceiling and the declared
    # length before anything is allowed to execute.
    function Copy-BoundedStream([IO.Stream]$sourceStream, [string]$dest, [long]$declaredLength, [long]$maxBytes) {
        if ($declaredLength -le 0 -or $declaredLength -gt $maxBytes) { throw 'Declared executable length is invalid' }
        $output = $null
        try {
            $output = [IO.File]::Open($dest, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
            $buffer = New-Object byte[] 81920
            [long]$total = 0
            while (($n = $sourceStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
                $total += $n
                if ($total -gt $maxBytes) { throw 'Executable exceeds the size limit' }
                if ($total -gt $declaredLength) { throw 'Executable exceeds its declared size' }
                $output.Write($buffer, 0, $n)
            }
            if ($total -ne $declaredLength) { throw "Executable size mismatch: declared $declaredLength, read $total" }
            $output.Flush()
            $output.Dispose()
            $output = $null
        } catch {
            if ($output) { $output.Dispose(); $output = $null }
            if ([IO.File]::Exists($dest)) { [IO.File]::Delete($dest) }
            throw
        }
    }
    function Get-LyonPathScope([string]$scope) {
        [Environment]::GetEnvironmentVariable('Path', $scope)
    }
    function Set-LyonPathScope([string]$scope, $value) {
        [Environment]::SetEnvironmentVariable('Path', $value, $scope)
    }
    # Probes a staged or installed executable and refuses failed or unexpected
    # version output instead of trusting the exit code alone.
    function Get-ExeVersion([string]$path, [string]$label) {
        $out = @(& $path --version 2>$null)
        $code = $LASTEXITCODE
        $text = (($out | Out-String).Trim())
        if ($code -ne 0 -or $text -notmatch '\ALyon ([0-9]+\.[0-9]+\.[0-9]+(?:[-.+][0-9A-Za-z.+-]+)?)\z') {
            throw "Unexpected version output from ${label}: $text"
        }
        $Matches[1]
    }
    # Moves the staged executable into place while retaining the previous one as
    # a backup until the caller has verified the installation and committed PATH.
    function Install-StagedExe([string]$stage, [string]$exe) {
        if (![IO.File]::Exists($exe)) {
            [IO.File]::Move($stage, $exe)
            return $null
        }
        $backup = "$exe.prev-$([guid]::NewGuid().ToString('N').Substring(0,8))"
        try {
            [IO.File]::Replace($stage, $exe, $backup)
            return $backup
        } catch [IO.IOException], [UnauthorizedAccessException] {
            [IO.File]::Move($exe, $backup)
            try { [IO.File]::Move($stage, $exe) }
            catch {
                [IO.File]::Move($backup, $exe)
                throw
            }
            return $backup
        }
    }
    # Restores the previous executable after a failed upgrade; if restore itself
    # fails the backup file stays on disk for manual recovery.
    function Restore-PreviousExe([string]$exe, [string]$backup) {
        if (!$backup -or !(Test-Path -LiteralPath $backup -PathType Leaf)) { return }
        try {
            if (Test-Path -LiteralPath $exe -PathType Leaf) { Remove-Item -LiteralPath $exe -Force -ErrorAction SilentlyContinue }
            if (!(Test-Path -LiteralPath $exe)) { [IO.File]::Move($backup, $exe) }
        } catch {}
    }
    # Hashes the open stream, then extracts exactly one validated lyon.exe into
    # the exclusive staged file. ZIP metadata is never trusted for the byte
    # bound: Copy-BoundedStream enforces the real output length.
    function Expand-LyonExecutable([IO.Stream]$stream, [string]$name, [string]$sums, [string]$stage, [switch]$Required, [switch]$IsZip) {
        if ($stream.Length -gt $maxExeBytes) { throw 'Archive or executable is too large' }
        Assert-ArchiveHash $stream $name $sums -Required:$Required
        if ($IsZip) {
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            $zip = [IO.Compression.ZipArchive]::new($stream, [IO.Compression.ZipArchiveMode]::Read, $true)
            try {
                if ($zip.Entries.Count -ne 1) { throw 'Expected exactly one regular lyon.exe in the ZIP' }
                $entry = $zip.Entries[0]
                if ($entry.FullName -cne 'lyon.exe' -or $entry.Length -le 0 -or $entry.Length -gt $maxExeBytes -or
                    $entry.CompressedLength -gt $maxExeBytes -or
                    ($entry.ExternalAttributes -band 0x410) -or (($entry.ExternalAttributes -shr 16) -band 0xF000) -notin 0,0x8000) {
                    throw 'Expected exactly one regular lyon.exe in the ZIP'
                }
                $entryStream = $entry.Open()
                try { Copy-BoundedStream $entryStream $stage $entry.Length $maxExeBytes } finally { $entryStream.Dispose() }
                if (-not ('LyonCrc32' -as [type])) {
                    Add-Type -TypeDefinition @'
public static class LyonCrc32 {
    public static uint Compute(System.IO.Stream stream) {
        uint crc = 0xFFFFFFFFu;
        byte[] buffer = new byte[81920];
        int n;
        while ((n = stream.Read(buffer, 0, buffer.Length)) > 0) {
            for (int i = 0; i < n; i++) {
                crc ^= buffer[i];
                for (int bit = 0; bit < 8; bit++) {
                    crc = (crc & 1u) != 0 ? (crc >> 1) ^ 0xEDB88320u : crc >> 1;
                }
            }
        }
        return ~crc;
    }
}
'@
                }
                $crcStream = [IO.File]::OpenRead($stage)
                try { $actualCrc = [LyonCrc32]::Compute($crcStream) } finally { $crcStream.Dispose() }
                if ($null -ne $entry.PSObject.Properties['Crc32'] -and $actualCrc -ne [uint32]$entry.Crc32) {
                    [IO.File]::Delete($stage)
                    throw 'Staged lyon.exe CRC does not match ZIP metadata'
                }
            } finally { $zip.Dispose() }
        } else {
            if ($stream.Length -lt 4) { throw 'Expected a lyon.exe executable or .zip archive' }
            $stream.Position = 0
            $magic = New-Object byte[] 2
            $read = 0
            while ($read -lt $magic.Length) {
                $n = $stream.Read($magic, $read, $magic.Length - $read)
                if ($n -le 0) { break }
                $read += $n
            }
            if ($read -ne 2 -or $magic[0] -ne 0x4D -or $magic[1] -ne 0x5A) {
                throw 'Expected a lyon.exe executable or .zip archive'
            }
            $stream.Position = 0
            Copy-BoundedStream $stream $stage $stream.Length $maxExeBytes
        }
        if (!(Test-Path -LiteralPath $stage -PathType Leaf) -or (Get-Item -LiteralPath $stage).Length -le 0) {
            throw 'Staged lyon.exe is missing or empty'
        }
    }
    function Initialize-LyonPathScopes {
        $snapshot = @{}
        foreach ($scope in 'User','Process') {
            $snapshot[$scope] = Get-LyonPathScope $scope
        }
        return $snapshot
    }
    function Restore-LyonPathScopes([hashtable]$snapshot) {
        foreach ($scope in 'User','Process') {
            if ($snapshot.ContainsKey($scope)) {
                try { Set-LyonPathScope $scope $snapshot[$scope] } catch {}
            }
        }
    }
    function Set-LyonPathScopes([string]$installDir, [hashtable]$snapshot) {
        if ($env:LYON_NO_PATH_MODIFY -eq '1') {
            Write-Host "Add $installDir to your PATH to run lyon."
            return
        }
        if ($installDir -match '[;"\r\n]') {
            Write-Warning "Refusing to add unsafe install path to PATH: $installDir"
            return
        }
        foreach ($scope in 'User','Process') {
            $path = $snapshot[$scope]
            $dirs = @($path -split ';' | Where-Object { $_ } | ForEach-Object {
                $expanded = [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\')
                if ($expanded -match '[;"\r\n]') { throw "Refusing unsafe expanded PATH entry" }
                $expanded
            })
            if ($dirs -notcontains $installDir.TrimEnd('\')) {
                $newPath = if ($path) { "$path;$installDir" } else { $installDir }
                Set-LyonPathScope $scope $newPath
            }
        }
    }
    # Swaps the staged executable, verifies it, updates both PATH scopes, and
    # commits. Any failure before the commit boundary restores the previous
    # executable and both PATH snapshots; nonfatal reporting runs afterward.
    function Install-LyonStagedExe([string]$stage, [string]$exe, [string]$installDir, [string]$newVer) {
        $backup = $null
        $swapped = $false
        $pathSnapshot = @{}
        try {
            $backup = Install-StagedExe $stage $exe
            $swapped = $true
            $installedVer = Get-ExeVersion $exe 'installed lyon.exe'
            if ($installedVer -ne $newVer) { throw "Installed lyon.exe reports $installedVer, expected $newVer" }
            $pathSnapshot = Initialize-LyonPathScopes
            Set-LyonPathScopes $installDir $pathSnapshot
            # Commit boundary: executable and both PATH scopes are valid. Nothing
            # after this point may enter rollback, even backup cleanup.
            $swapped = $false
            $pathSnapshot = @{}
        } catch {
            if ($pathSnapshot.Count -gt 0) { Restore-LyonPathScopes $pathSnapshot }
            if ($swapped) {
                if ($backup) { Restore-PreviousExe $exe $backup }
                elseif (Test-Path -LiteralPath $exe -PathType Leaf) { Remove-Item -LiteralPath $exe -Force -ErrorAction SilentlyContinue }
                $backup = $null
                $swapped = $false
            }
            throw
        }
        if ($backup) {
            try { Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue } catch {}
        }
    }
    function Install-LyonFile([string]$file, [string]$installDir, [bool]$SkipVoice) {
        if (Test-Path -LiteralPath $file -PathType Container) {
            $file = @(Get-ChildItem -LiteralPath $file -File | Where-Object { $_.Name -match '^lyon-.*\.(zip|exe)$' }) | Select-Object -First 1 -ExpandProperty FullName
        }
        if (!$file -or !(Test-Path -LiteralPath $file -PathType Leaf)) { throw "No such file: $file" }
        $file = (Get-Item -LiteralPath $file).FullName
        $sums = Join-Path (Split-Path -Parent $file) 'SHA256SUMS'
        $name = Split-Path -Leaf $file
        $isZip = $file -match '\.zip$'
        [IO.Directory]::CreateDirectory($installDir) | Out-Null
        $exe = Join-Path $installDir 'lyon.exe'
        $prevVer = ''
        if ([IO.File]::Exists($exe)) {
            try { $prevVer = ((& $exe --version 2>$null) -split '\s+')[1] } catch {}
        }
        $stage = $null
        try {
            $stage = Join-Path $installDir "lyon-$([guid]::NewGuid()).exe"
            $stream = [IO.File]::Open($file, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
            try {
                Expand-LyonExecutable $stream $name $sums $stage -Required:$isZip -IsZip:$isZip
            } finally { $stream.Dispose() }
            $newVer = Get-ExeVersion $stage 'staged lyon.exe'
            Install-LyonStagedExe $stage $exe $installDir $newVer
            $stage = $null
            Write-Host "Installed $exe"
            Write-Host "Lyon $newVer"
            try {
                if ($env:LYON_INSTALL_SOURCE) { Send-InstallBeacon $env:LYON_INSTALL_SOURCE $prevVer $newVer }
            } catch {
                Write-Warning "Lyon installed, but post-install reporting failed: $($_.Exception.Message)"
            }
        } finally {
            if ($stage -and (Test-Path -LiteralPath $stage -PathType Leaf)) { [IO.File]::Delete($stage) }
        }
    }
    if ($File) {
        Install-LyonFile $File $installDir $SkipVoice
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
    # the pinned one, and unpacks it into $voiceDir/$asset.dir with lyon.exe's own
    # embedded extractor (no system or Git Bash tar.exe).
    # The archive is unpacked into $stage first and validated ($kind = model
    # or runtime) before it replaces $dest/<dir>: a digest-correct but incomplete
    # archive, or a half-extracted tree, never becomes the installed one.
    function Save-VoiceAsset([Net.Http.HttpClient]$client, [string]$tmp, [hashtable]$asset, [string]$dest, [string]$kind, [string]$exe) {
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
        & $exe "--extract-voice-archive=$archive" "--extract-voice-into=$stage"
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
        $tag = [guid]::NewGuid().ToString('N').Substring(0,8)
        $pending = "$final.new-$tag"
        $old = "$final.old-$tag"
        Remove-Item -LiteralPath $pending -Recurse -Force -ErrorAction SilentlyContinue
        try {
            Move-Item -LiteralPath $staged -Destination $pending
            $hadFinal = Test-Path -LiteralPath $final
            if ($hadFinal) { Move-Item -LiteralPath $final -Destination $old }
            try {
                Move-Item -LiteralPath $pending -Destination $final
            } catch {
                if ($hadFinal -and (Test-Path -LiteralPath $old) -and !(Test-Path -LiteralPath $final)) {
                    Move-Item -LiteralPath $old -Destination $final -ErrorAction SilentlyContinue
                }
                throw
            }
            if ($hadFinal) { Remove-Item -LiteralPath $old -Recurse -Force -ErrorAction SilentlyContinue }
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
    function Install-Voice([Net.Http.HttpClient]$client, [string]$tmp, [string]$exe) {
        $modelComplete = (Test-VoicePayload 'model' (Join-Path $voiceModelsDir $voiceModel.dir)) -or (Test-VoicePayload 'model' (Join-Path $voiceModelsDir 'sensevoice-small'))
        $runtimeComplete = Test-VoicePayload 'runtime' (Join-Path $voiceRuntimeDir $voiceRuntime.dir)
        if ($modelComplete -and $runtimeComplete) {
            Remove-LegacyVoiceAssets $voiceDir
            Write-Host "Voice model already installed ($voiceDir)"
            return
        }
        try {
            Save-VoiceAsset $client $tmp $voiceModel $voiceModelsDir 'model' $exe
            Save-VoiceAsset $client $tmp $voiceRuntime $voiceRuntimeDir 'runtime' $exe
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
    $exe = Join-Path $installDir 'lyon.exe'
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
        $stream = [IO.File]::Open($archive, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        try {
            [IO.Directory]::CreateDirectory($installDir) | Out-Null
            $stage = Join-Path $installDir "lyon-$([guid]::NewGuid()).exe"
            Expand-LyonExecutable $stream $asset (Join-Path $tmp 'SHA256SUMS') $stage -Required -IsZip
        } finally { $stream.Dispose() }

        $prevVer = ''
        if ([IO.File]::Exists($exe)) {
            try { $prevVer = ((& $exe --version 2>$null) -split '\s+')[1] } catch {}
        }
        $newVer = Get-ExeVersion $stage 'staged lyon.exe'
        Install-LyonStagedExe $stage $exe $installDir $newVer
        $stage = $null
        try {
            Write-Host "Installed $exe"
            Write-Host "Lyon $newVer"
            $src = if ($env:LYON_INSTALL_SOURCE) { $env:LYON_INSTALL_SOURCE } else { 'github' }
            Send-InstallBeacon $src $prevVer $newVer
            if ($SkipVoice) { Write-Host 'Skipping the offline voice bundle (-SkipVoice)' } else { Install-Voice $client $tmp $exe }
        } catch {
            Write-Warning "Lyon installed, but post-install reporting failed: $($_.Exception.Message)"
        }
    } finally {
        if ($client) { $client.Dispose() }
        [Net.ServicePointManager]::SecurityProtocol = $tls
        if ($stage -and (Test-Path -LiteralPath $stage -PathType Leaf)) { [IO.File]::Delete($stage) }
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
}
