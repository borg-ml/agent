# Borg Agent installer for Windows (PowerShell 5.1+ and PowerShell 7+).
# Usage:
#   irm https://raw.githubusercontent.com/borg-ml/agent/main/scripts/install.ps1 | iex
# Optional environment variables:
#   $env:BORG_VERSION      - release tag or version (default: latest)
#   $env:BORG_INSTALL_DIR  - directory for borg.exe (default: %LOCALAPPDATA%\Borg\bin)
#   $env:BORG_REPO         - GitHub repo slug (default: borg-ml/agent)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}

function Write-Info($msg) { Write-Host $msg }
function Write-Step($msg) { Write-Host "==> $msg" -ForegroundColor Cyan }
function Write-Ok($msg)   { Write-Host $msg -ForegroundColor Green }
function Write-Warn($msg) { Write-Host "warning: $msg" -ForegroundColor Yellow }

function Invoke-DownloadWithRetry {
    param([string]$Url, [string]$OutFile, [int]$Attempts = 3)
    $headers = @{ 'User-Agent' = 'borg-installer' }
    for ($i = 1; $i -le $Attempts; $i++) {
        try {
            Invoke-WebRequest -Uri $Url -OutFile $OutFile -Headers $headers -UseBasicParsing
            return
        } catch {
            if ($i -eq $Attempts) { throw }
            $delay = [Math]::Pow(2, $i - 1)
            Write-Warn "download failed ($($_.Exception.Message)); retrying in ${delay}s..."
            Start-Sleep -Seconds $delay
        }
    }
}

function Get-BorgArch {
    # PROCESSOR_ARCHITEW6432 reports the native architecture even inside 32-bit WOW64 PowerShell.
    $raw = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    switch -Regex ($raw) {
        'ARM64|AARCH64' { return 'aarch64' }
        'AMD64|X86_64'  { return 'x86_64' }
        default         { throw "Unsupported Windows architecture: $raw (supported: x86_64, aarch64)" }
    }
}

function Resolve-Tag {
    param([string]$Repo, [string]$Requested)
    if ($Requested) {
        if ($Requested.StartsWith('v')) { return $Requested }
        return "v$Requested"
    }
    $headers = @{ 'User-Agent' = 'borg-installer'; 'Accept' = 'application/vnd.github+json' }
    $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers -UseBasicParsing
    if (-not $rel.tag_name) {
        throw "Could not determine latest release tag from GitHub ($Repo)"
    }
    return [string]$rel.tag_name
}

function Ensure-UserPath {
    param([string]$Dir)
    # Preserve REG_EXPAND_SZ and unexpanded %VAR% entries in HKCU\Environment\Path.
    $reg = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (-not $reg) {
        throw "Could not open HKCU\Environment registry key"
    }
    try {
        $existing = [string]$reg.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $parts = @($existing -split ';' | Where-Object { $_ -and $_.Trim().Length -gt 0 })
        $norm = $Dir.TrimEnd('\')
        $already = $false
        foreach ($p in $parts) {
            if ($p.Trim().TrimEnd('\').Equals($norm, [StringComparison]::OrdinalIgnoreCase)) {
                $already = $true
                break
            }
        }
        if (-not $already) {
            $next = ($parts + $norm) -join ';'
            $reg.SetValue('Path', $next, [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Broadcast WM_SETTINGCHANGE so Explorer and new terminals see borg without relogin.
            try {
                if (-not ('BorgInstaller.NativeMethods' -as [type])) {
                    Add-Type -Namespace BorgInstaller -Name NativeMethods -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeoutW(
    IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
                }
                $res = [UIntPtr]::Zero
                [void][BorgInstaller.NativeMethods]::SendMessageTimeoutW([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 2000, [ref]$res)
            } catch {}
        }
    } finally {
        $reg.Close()
    }

    # Update current session PATH immediately (append if missing).
    $curParts = @($env:Path -split ';' | Where-Object { $_ -and $_.Trim().Length -gt 0 })
    $inCur = $false
    foreach ($p in $curParts) {
        if ($p.Trim().TrimEnd('\').Equals($Dir.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)) {
            $inCur = $true
            break
        }
    }
    if (-not $inCur) {
        $env:Path = ($curParts + $Dir.TrimEnd('\')) -join ';'
    }
}

$repo = if ($env:BORG_REPO) { $env:BORG_REPO } else { 'borg-ml/agent' }
$arch = Get-BorgArch
$tag = Resolve-Tag -Repo $repo -Requested $env:BORG_VERSION
$installDir = if ($env:BORG_INSTALL_DIR) { $env:BORG_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Borg\bin' }
$asset = "borg-$arch-pc-windows-msvc.zip"
$baseUrl = "https://github.com/$repo/releases/download/$tag"

$tmp = Join-Path $env:TEMP ("borg-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp, $installDir -Force | Out-Null

try {
    $zipPath = Join-Path $tmp $asset
    $shaPath = Join-Path $tmp "$asset.sha256"

    Write-Step "Downloading Borg $tag ($arch)..."
    Invoke-DownloadWithRetry -Url "$baseUrl/$asset" -OutFile $zipPath
    Invoke-DownloadWithRetry -Url "$baseUrl/$asset.sha256" -OutFile $shaPath

    Write-Step "Verifying SHA-256 checksum..."
    $expected = ((Get-Content -Raw $shaPath).Trim() -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not $expected -or $actual -ne $expected) {
        throw "SHA-256 mismatch for ${asset}: expected $expected, got $actual"
    }

    Write-Step "Installing borg.exe to $installDir..."
    $extractDir = Join-Path $tmp 'extract'
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $launcher = Join-Path $extractDir 'borg.exe'
    if (-not (Test-Path $launcher)) {
        throw "Expected top-level borg.exe inside $asset"
    }

    # If a previous runtime exists, also update it cleanly via borg launcher / runtime refresh.
    $destExe = Join-Path $installDir 'borg.exe'
    $runtimeDir = Join-Path $env:LOCALAPPDATA 'Borg\runtime'
    $hadRuntime = Test-Path $runtimeDir
    Move-Item -Path $launcher -Destination $destExe -Force
    Ensure-UserPath -Dir $installDir

    if ($hadRuntime) {
        # Refresh bundled runtime from the freshly downloaded archive so reinstalls upgrade cleanly.
        $extractedBin = Join-Path $extractDir 'bin'
        if (Test-Path $extractedBin) {
            Stop-Process -Name borgd,borg-relay,borg-capture -Force -ErrorAction SilentlyContinue
            for ($w = 0; $w -lt 50; $w++) {
                if (-not (Get-Process -Name borgd,borg-relay,borg-capture -ErrorAction SilentlyContinue)) { break }
                Start-Sleep -Milliseconds 100
            }
            $cliRename = Join-Path $extractedBin 'borg-cli.exe'
            $cliTarget = Join-Path $extractedBin 'borg.exe'
            if ((Test-Path $cliRename) -and -not (Test-Path $cliTarget)) {
                Move-Item -Path $cliRename -Destination $cliTarget -Force
            }
            $stageDir = Join-Path $env:LOCALAPPDATA ("Borg\.runtime-new-" + [Guid]::NewGuid().ToString('N'))
            New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
            Copy-Item -Path $extractedBin -Destination (Join-Path $stageDir 'bin') -Recurse -Force
            $extractedShare = Join-Path $extractDir 'share'
            if (Test-Path $extractedShare) {
                Copy-Item -Path $extractedShare -Destination (Join-Path $stageDir 'share') -Recurse -Force
            }
            $oldDir = Join-Path $env:LOCALAPPDATA ("Borg\.runtime-old-" + [Guid]::NewGuid().ToString('N'))
            try {
                Move-Item -Path $runtimeDir -Destination $oldDir -Force
                Move-Item -Path $stageDir -Destination $runtimeDir -Force
                Remove-Item -Path $oldDir -Recurse -Force -ErrorAction SilentlyContinue
            } catch {
                if (-not (Test-Path $runtimeDir) -and (Test-Path $oldDir)) {
                    Move-Item -Path $oldDir -Destination $runtimeDir -Force -ErrorAction SilentlyContinue
                }
                Remove-Item -Path $stageDir -Recurse -Force -ErrorAction SilentlyContinue
                throw
            }
        }
    }

    Write-Step "Initializing Borg runtime..."
    $verOut = & $destExe --version
    if ($LASTEXITCODE -ne 0) {
        throw "borg --version failed with exit code $LASTEXITCODE"
    }

    $resolved = Get-Command borg -ErrorAction SilentlyContinue
    if ($resolved -and -not $resolved.Source.Equals($destExe, [StringComparison]::OrdinalIgnoreCase)) {
        Write-Warn "Another 'borg' precedes $destExe on PATH: $($resolved.Source)"
    }

    $uiExe = Join-Path $env:LOCALAPPDATA 'Borg\runtime\bin\borg-ui.exe'
    $uiIco = Join-Path $env:LOCALAPPDATA 'Borg\runtime\share\borg\borg.ico'
    if (Test-Path $uiExe) {
        try {
            $programsDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
            New-Item -ItemType Directory -Path $programsDir -Force | Out-Null
            $lnkPath = Join-Path $programsDir 'Borg.lnk'
            $wsh = New-Object -ComObject WScript.Shell
            $sc = $wsh.CreateShortcut($lnkPath)
            $sc.TargetPath = $uiExe
            $sc.WorkingDirectory = $env:USERPROFILE
            $sc.Description = 'Borg Agent'
            if (Test-Path $uiIco) { $sc.IconLocation = "$uiIco,0" } else { $sc.IconLocation = "$uiExe,0" }
            $sc.Save()
        } catch {
            Write-Warn "Could not create Start Menu shortcut: $_"
        }
    }

    Write-Ok "Installed $verOut"
    Write-Info ""
    Write-Info "Next steps:"
    if (Test-Path $uiExe) {
        Write-Info "  Borg               Launch Borg GUI from the Start Menu (or run 'borg' in this terminal)"
    } else {
        Write-Info "  borg               Start Borg in this terminal"
    }
    Write-Info "  borg up            Enable remote access, start background service, and show pairing code"
} finally {
    Remove-Item -Path $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
