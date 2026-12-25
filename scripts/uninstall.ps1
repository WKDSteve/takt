# SPDX-License-Identifier: GPL-3.0-or-later
<#
.SYNOPSIS
Remove takt for the current user on Windows, from a checkout.

.DESCRIPTION
Runs the installed player as "takt-player.exe --uninstall --yes", which does the work and has the
checks (apps/takt-player/src/uninstall.rs): it refuses while the player runs from the install, in an
elevated session and in a Claude session, and removes what the install made. This script only finds the
program; neither the rolling zip nor an install holds it. Settings > Apps runs the same command and
asks first, in a window.

.PARAMETER InstallDir
The install folder (default $env:TAKT_INSTALL_DIR, else %LOCALAPPDATA%\takt\bin).

.PARAMETER AllowElevated
Remove although the session is elevated (for a build machine).

.EXAMPLE
.\scripts\uninstall.ps1
#>
[CmdletBinding()]
param(
    [string] $InstallDir = '',
    [switch] $AllowElevated
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $InstallDir) { $InstallDir = $env:TAKT_INSTALL_DIR }
if (-not $InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA 'takt\bin' }
$app = Join-Path $InstallDir 'takt-player.exe'
if (-not (Test-Path -LiteralPath $app -PathType Leaf)) {
    Write-Output "nothing to remove: takt is not installed for this user (no $app)"
    return
}

$options = @('--uninstall', '--yes')
if ($AllowElevated) { $options += '--allow-elevated' }
# Through a pipe PowerShell waits for a window program and gets its exit code. Windows PowerShell 5.1
# makes an error of each line on stderr: they are only text here.
$ErrorActionPreference = 'Continue'
& $app @options 2>&1 | ForEach-Object { "$_" }
$code = $LASTEXITCODE
$ErrorActionPreference = 'Stop'
if ($code -ne 0) { throw "uninstall.ps1: takt was not removed (exit code $code)" }
