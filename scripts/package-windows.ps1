Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $repoRoot

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) -and $env:DEVOS_ALLOW_ELEVATED_BUILD -ne '1') {
    [Console]::Error.WriteLine('Build DevOS as a standard user without Administrator elevation.')
    exit 1
}

if (-not [Environment]::Is64BitOperatingSystem -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    [Console]::Error.WriteLine('DevOS Windows release packaging requires an x86_64 (AMD64) environment.')
    exit 1
}

$packageJsonPath = Join-Path $repoRoot 'package.json'
$packageJson = Get-Content -LiteralPath $packageJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
$version = [string]$packageJson.version
if ($version -notmatch '^\d+\.\d+\.\d+$') {
    [Console]::Error.WriteLine("Invalid package.json version '$version'.")
    exit 1
}

function Add-PathIfPresent {
    param([string]$Dir)
    if ($Dir -and (Test-Path -LiteralPath $Dir)) {
        $existing = ($env:PATH -split ';') | Where-Object { $_ -ne '' }
        if ($existing -notcontains $Dir) {
            $env:PATH = "$Dir;$env:PATH"
        }
    }
}

# Ensure NSIS is on PATH when installed in its default location.
Add-PathIfPresent 'C:\Program Files (x86)\NSIS'
Add-PathIfPresent 'C:\Program Files\NSIS'

# Ensure MSVC linker and Windows SDK tools are discoverable even outside a Developer Prompt.
if (-not (Get-Command link.exe -ErrorAction SilentlyContinue) -or -not (Get-Command rc.exe -ErrorAction SilentlyContinue)) {
    $vsInstall = $null
    $vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        try {
            $found = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
            if ($LASTEXITCODE -eq 0 -and $found) {
                $vsInstall = ($found | Select-Object -First 1).Trim()
            }
        } catch {
            $vsInstall = $null
        }
    }
    if (-not $vsInstall) {
        $candidates = @(
            'C:\Program Files\Microsoft Visual Studio\18\Community',
            'C:\Program Files\Microsoft Visual Studio\18\BuildTools',
            'C:\Program Files\Microsoft Visual Studio\2022\Community',
            'C:\Program Files\Microsoft Visual Studio\2022\BuildTools'
        )
        foreach ($candidate in $candidates) {
            if (Test-Path -LiteralPath (Join-Path $candidate 'VC\Tools\MSVC')) {
                $vsInstall = $candidate
                break
            }
        }
    }

    if ($vsInstall) {
        $msvcRoot = Join-Path $vsInstall 'VC\Tools\MSVC'
        $msvcVer = Get-ChildItem -LiteralPath $msvcRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending |
            Select-Object -First 1
        if ($msvcVer) {
            $msvcDir = $msvcVer.FullName
            $env:VCINSTALLDIR = (Join-Path $vsInstall 'VC\')
            Add-PathIfPresent (Join-Path $msvcDir 'bin\Hostx64\x64')
            $msvcLib = Join-Path $msvcDir 'lib\x64'
            $msvcInc = Join-Path $msvcDir 'include'
            $env:LIB = if ($env:LIB) { "$msvcLib;$env:LIB" } else { $msvcLib }
            $env:INCLUDE = if ($env:INCLUDE) { "$msvcInc;$env:INCLUDE" } else { $msvcInc }
        }
    }

    $sdkRoot = 'C:\Program Files (x86)\Windows Kits\10'
    if (Test-Path -LiteralPath (Join-Path $sdkRoot 'Include')) {
        $sdkVer = Get-ChildItem -LiteralPath (Join-Path $sdkRoot 'Include') -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^10\.0\.\d+\.\d+$' } |
            Sort-Object Name -Descending |
            Select-Object -First 1
        if ($sdkVer) {
            $ver = $sdkVer.Name
            $env:WindowsSdkDir = "$sdkRoot\"
            $env:WindowsSDKVersion = "$ver\"
            Add-PathIfPresent (Join-Path $sdkRoot "bin\$ver\x64")
            $sdkLibs = "$(Join-Path $sdkRoot "Lib\$ver\ucrt\x64");$(Join-Path $sdkRoot "Lib\$ver\um\x64")"
            $sdkIncs = "$(Join-Path $sdkRoot "Include\$ver\ucrt");$(Join-Path $sdkRoot "Include\$ver\shared");$(Join-Path $sdkRoot "Include\$ver\um");$(Join-Path $sdkRoot "Include\$ver\winrt")"
            $env:LIB = if ($env:LIB) { "$env:LIB;$sdkLibs" } else { $sdkLibs }
            $env:INCLUDE = if ($env:INCLUDE) { "$env:INCLUDE;$sdkIncs" } else { $sdkIncs }
        }
    }
}

foreach ($tool in @('bun', 'cargo', 'makensis')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        [Console]::Error.WriteLine("Required build tool '$tool' was not found on PATH.")
        exit 1
    }
}

$env:CARGO_TARGET_DIR = Join-Path $repoRoot 'src-tauri\target'
$bundleConfig = Join-Path ([System.IO.Path]::GetTempPath()) ("devos-bundle-" + [Guid]::NewGuid().ToString('N') + '.json')

try {
    [System.IO.File]::WriteAllText($bundleConfig, '{"bundle":{"active":true}}', (New-Object System.Text.UTF8Encoding($false)))
    & bun run tauri build --config $bundleConfig --bundles nsis -- --locked
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
} finally {
    if (Test-Path -LiteralPath $bundleConfig) {
        Remove-Item -LiteralPath $bundleConfig -Force -ErrorAction SilentlyContinue
    }
}

$nsisDir = Join-Path $env:CARGO_TARGET_DIR 'release\bundle\nsis'
$installerName = "DevOS_${version}_x64-setup.exe"
$installerPath = Join-Path $nsisDir $installerName

if (-not (Test-Path -LiteralPath $installerPath)) {
    [Console]::Error.WriteLine("Expected NSIS installer was not produced at $installerPath.")
    exit 1
}
$installer = Get-Item -LiteralPath $installerPath

$exePath = Join-Path $env:CARGO_TARGET_DIR 'release\devos.exe'
if (-not (Test-Path -LiteralPath $exePath)) {
    [Console]::Error.WriteLine("Windows release binary was not found at $exePath.")
    exit 1
}

$latin1 = [System.Text.Encoding]::GetEncoding(28591)
$exeText = $latin1.GetString([System.IO.File]::ReadAllBytes($exePath))
if ($exeText.IndexOf('connect-src ipc: http://ipc.localhost;', [System.StringComparison]::Ordinal) -lt 0) {
    [Console]::Error.WriteLine('Embedded Windows production CSP was not found in release\devos.exe.')
    exit 1
}
if ($exeText.IndexOf(' <?xml', [System.StringComparison]::Ordinal) -ge 0) {
    [Console]::Error.WriteLine('Invalid leading-space XML declaration found in release\devos.exe RT_MANIFEST.')
    exit 1
}
if ($exeText.IndexOf('127.0.0.1:1420', [System.StringComparison]::Ordinal) -ge 0) {
    [Console]::Error.WriteLine('Development devUrl reference leaked into release\devos.exe.')
    exit 1
}

$nsiPath = Join-Path $env:CARGO_TARGET_DIR 'release\nsis\x64\installer.nsi'
if (Test-Path -LiteralPath $nsiPath) {
    $nsiText = [System.IO.File]::ReadAllText($nsiPath)
    if ($nsiText.IndexOf('!define INSTALLWEBVIEW2MODE "embedBootstrapper"', [System.StringComparison]::Ordinal) -lt 0 -or
        $nsiText.IndexOf('!define INSTALLWEBVIEW2MODE "downloadBootstrapper"', [System.StringComparison]::Ordinal) -ge 0) {
        [Console]::Error.WriteLine("Expected embedBootstrapper WebView2 mode in $nsiPath.")
        exit 1
    }
}

$sha256 = [System.Security.Cryptography.SHA256]::Create()
try {
    $stream = [System.IO.File]::OpenRead($installer.FullName)
    try {
        $hashBytes = $sha256.ComputeHash($stream)
    } finally {
        $stream.Dispose()
    }
} finally {
    $sha256.Dispose()
}
$hash = ([System.BitConverter]::ToString($hashBytes) -replace '-', '').ToLowerInvariant()
$releaseDir = Join-Path $env:CARGO_TARGET_DIR "release\bundle\release-$version"
New-Item -ItemType Directory -Path $releaseDir -Force | Out-Null

$stagedInstaller = Join-Path $releaseDir $installerName
Copy-Item -LiteralPath $installer.FullName -Destination $stagedInstaller -Force

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$shaLine = "$hash  $installerName"
[System.IO.File]::WriteAllText((Join-Path $releaseDir "$installerName.sha256"), ($shaLine + "`n"), $utf8NoBom)

$sumsPath = Join-Path $releaseDir 'SHA256SUMS'
$existingLines = @()
if (Test-Path -LiteralPath $sumsPath) {
    $existingLines = Get-Content -LiteralPath $sumsPath -Encoding UTF8 | Where-Object {
        $trimmed = $_.Trim()
        $trimmed -ne '' -and ($trimmed -notmatch '_x64-setup\.exe$')
    }
}
$allLines = @($existingLines) + @($shaLine)
[System.IO.File]::WriteAllText($sumsPath, (($allLines -join "`n") + "`n"), $utf8NoBom)

Write-Output ("Release Dir: " + $releaseDir)
Write-Output ("Installer: " + $stagedInstaller)
Write-Output ("Size: " + $installer.Length + " bytes")
Write-Output ("SHA-256: " + $hash)
