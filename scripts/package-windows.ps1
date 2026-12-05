<#
.SYNOPSIS
    Packages a Windows Release build of Fovea into a portable zip archive with checksums.

.DESCRIPTION
    Validates that the compiled fovea.exe exists, satisfies the <= 10 MB single-binary size
    budget, and contains the embedded Win32 PE icon resources (RT_GROUP_ICON #1 and RT_ICON #1).
    Assembles a clean distribution folder containing fovea.exe, LICENSE, THIRD_PARTY_NOTICES.md,
    README.md, and docs/data-format.md, creates fovea-v<Version>-x86_64-pc-windows-msvc.zip,
    copies the standalone fovea.exe into OutDir, and writes SHA256SUMS.txt.

.PARAMETER BinaryPath
    Path to the compiled fovea.exe binary. Defaults to target/release/fovea.exe relative to the
    repository root.

.PARAMETER OutDir
    Destination directory for packaged artifacts. Defaults to dist relative to the repository root.

.PARAMETER Version
    Release version string (with or without a leading 'v'). Defaults to [workspace.package].version
    read from the repository root Cargo.toml.

.PARAMETER MaxSizeBytes
    Maximum allowed executable size in bytes. Defaults to 10 MiB (10,485,760 bytes).

.PARAMETER SkipIconCheck
    Skip Win32 PE icon resource verification (for non-Windows testing only).
#>
[CmdletBinding()]
param(
    [string]$BinaryPath = '',
    [string]$OutDir = '',
    [string]$Version = '',
    [long]$MaxSizeBytes = 10485760,
    [switch]$SkipIconCheck
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path

function Resolve-RepoPath {
    param(
        [Parameter(Mandatory)]
        [string]$PathValue,
        [Parameter(Mandatory)]
        [string]$BaseDir
    )
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    return [System.IO.Path]::GetFullPath((Join-Path $BaseDir $PathValue))
}

function Read-WorkspaceVersion {
    param([Parameter(Mandatory)][string]$CargoTomlPath)

    if (-not (Test-Path -LiteralPath $CargoTomlPath -PathType Leaf)) {
        throw "Root Cargo.toml not found at '$CargoTomlPath'."
    }
    $content = Get-Content -LiteralPath $CargoTomlPath -Raw -Encoding UTF8
    if ($content -match '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') {
        return $Matches[1].Trim()
    }
    throw "Failed to parse [workspace.package].version from '$CargoTomlPath'."
}

function Assert-PeIconPresent {
    param([Parameter(Mandatory)][string]$ExePath)

    if (-not ('Fovea.PeResourceVerifier' -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

namespace Fovea {
    public static class PeResourceVerifier {
        private const uint LOAD_LIBRARY_AS_DATAFILE = 0x00000002;
        private const uint LOAD_LIBRARY_AS_IMAGE_RESOURCE = 0x00000020;

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr LoadLibraryExW(string lpFileName, IntPtr hFile, uint dwFlags);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr FindResourceW(IntPtr hModule, IntPtr lpName, IntPtr lpType);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool FreeLibrary(IntPtr hModule);

        public static bool HasPrimaryIcon(string exePath) {
            IntPtr hModule = LoadLibraryExW(
                exePath,
                IntPtr.Zero,
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE
            );
            if (hModule == IntPtr.Zero) {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            try {
                // Matches crates/fovea/build.rs: RT_GROUP_ICON (14) #1 and RT_ICON (3) #1.
                IntPtr groupIcon = FindResourceW(hModule, new IntPtr(1), new IntPtr(14));
                IntPtr iconFrame = FindResourceW(hModule, new IntPtr(1), new IntPtr(3));
                return groupIcon != IntPtr.Zero && iconFrame != IntPtr.Zero;
            } finally {
                FreeLibrary(hModule);
            }
        }
    }
}
"@
    }

    if (-not [Fovea.PeResourceVerifier]::HasPrimaryIcon($ExePath)) {
        throw "PE icon verification failed: '$ExePath' is missing embedded RT_GROUP_ICON (#1) or RT_ICON (#1) resources."
    }
}

if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $resolvedBinary = Resolve-RepoPath -PathValue 'target/release/fovea.exe' -BaseDir $RepoRoot
} else {
    $resolvedBinary = Resolve-RepoPath -PathValue $BinaryPath -BaseDir (Get-Location).Path
}

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $resolvedOutDir = Resolve-RepoPath -PathValue 'dist' -BaseDir $RepoRoot
} else {
    $resolvedOutDir = Resolve-RepoPath -PathValue $OutDir -BaseDir (Get-Location).Path
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Read-WorkspaceVersion -CargoTomlPath (Join-Path $RepoRoot 'Cargo.toml')
}

$cleanVersion = $Version.Trim().TrimStart('v', 'V')
if ([string]::IsNullOrWhiteSpace($cleanVersion)) {
    throw "Version must not be empty."
}
if ($cleanVersion -match '[\\/:*?"<>|\s]') {
    throw "Version '$cleanVersion' contains invalid filename characters."
}

$tagVersion = "v$cleanVersion"
$packageName = "fovea-$tagVersion-x86_64-pc-windows-msvc"

if (-not (Test-Path -LiteralPath $resolvedBinary -PathType Leaf)) {
    throw "Release binary not found at '$resolvedBinary'. Run 'cargo build --release --locked -p fovea' first."
}

# 1. Verify binary size <= 10 MiB (10,485,760 bytes).
$binaryItem = Get-Item -LiteralPath $resolvedBinary
$sizeBytes = $binaryItem.Length
$sizeMiB = $sizeBytes / 1MB
$limitMiB = $MaxSizeBytes / 1MB
Write-Host ("Binary: {0} ({1:N0} bytes / {2:F2} MiB; limit <= {3:F2} MiB)" -f $binaryItem.FullName, $sizeBytes, $sizeMiB, $limitMiB)
if ($sizeBytes -gt $MaxSizeBytes) {
    throw ("Binary size {0:F2} MiB ({1:N0} bytes) exceeds the {2:F2} MiB ({3:N0} bytes) budget." -f $sizeMiB, $sizeBytes, $limitMiB, $MaxSizeBytes)
}

# 2. Verify embedded PE icon resources on Windows.
if (-not $SkipIconCheck) {
    Assert-PeIconPresent -ExePath $binaryItem.FullName
    Write-Host 'Verified embedded Win32 PE icon resources (RT_GROUP_ICON #1 and RT_ICON #1).'
}

# 3. Verify all required distribution documents exist.
$requiredFiles = @(
    @{ Source = Join-Path $RepoRoot 'LICENSE'; DestRel = 'LICENSE' },
    @{ Source = Join-Path $RepoRoot 'THIRD_PARTY_NOTICES.md'; DestRel = 'THIRD_PARTY_NOTICES.md' },
    @{ Source = Join-Path $RepoRoot 'README.md'; DestRel = 'README.md' },
    @{ Source = Join-Path $RepoRoot 'docs/data-format.md'; DestRel = 'docs/data-format.md' }
)
foreach ($entry in $requiredFiles) {
    if (-not (Test-Path -LiteralPath $entry.Source -PathType Leaf)) {
        throw "Required distribution file is missing: '$($entry.Source)'."
    }
}

# 4. Assemble clean staging directory inside OutDir.
New-Item -ItemType Directory -Path $resolvedOutDir -Force | Out-Null
$stageDir = Join-Path $resolvedOutDir $packageName
$zipPath = Join-Path $resolvedOutDir "$packageName.zip"
$standaloneExePath = Join-Path $resolvedOutDir 'fovea.exe'
$checksumPath = Join-Path $resolvedOutDir 'SHA256SUMS.txt'

if (Test-Path -LiteralPath $stageDir) {
    Remove-Item -LiteralPath $stageDir -Recurse -Force
}
if (Test-Path -LiteralPath $zipPath) {
    Remove-Item -LiteralPath $zipPath -Force
}

New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
Copy-Item -LiteralPath $binaryItem.FullName -Destination (Join-Path $stageDir 'fovea.exe') -Force
foreach ($entry in $requiredFiles) {
    $destPath = Join-Path $stageDir $entry.DestRel
    $destParent = Split-Path -Path $destPath -Parent
    if (-not (Test-Path -LiteralPath $destParent)) {
        New-Item -ItemType Directory -Path $destParent -Force | Out-Null
    }
    Copy-Item -LiteralPath $entry.Source -Destination $destPath -Force
}

# 5. Create portable zip archive and standalone executable copy.
Compress-Archive -Path $stageDir -DestinationPath $zipPath -CompressionLevel Optimal -Force
if (-not [string]::Equals($binaryItem.FullName, $standaloneExePath, [System.StringComparison]::OrdinalIgnoreCase)) {
    Copy-Item -LiteralPath $binaryItem.FullName -Destination $standaloneExePath -Force
}

# 6. Write SHA256SUMS.txt in standard lowercase sha256sum format (LF line endings, UTF-8 without BOM).
$checksumTargets = @(
    (Get-Item -LiteralPath $zipPath),
    (Get-Item -LiteralPath $standaloneExePath)
)
$checksumLines = foreach ($item in $checksumTargets) {
    $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $($item.Name)"
}
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($checksumPath, ($checksumLines -join "`n") + "`n", $utf8NoBom)

$zipItem = Get-Item -LiteralPath $zipPath
Write-Host ("Created portable archive: {0} ({1:F2} MiB)" -f $zipItem.FullName, ($zipItem.Length / 1MB))
Write-Host ("Copied standalone binary: {0}" -f $standaloneExePath)
Write-Host ("Wrote SHA-256 checksums:  {0}" -f $checksumPath)
Get-Content -LiteralPath $checksumPath | ForEach-Object { Write-Host "  $_" }
