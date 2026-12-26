# SPDX-License-Identifier: GPL-3.0-or-later
<#
.SYNOPSIS
Test package-release.ps1, the zip it makes, and with a real player its install and uninstall in
throw-away places.

.DESCRIPTION
Packs the zip from a stand-in (a copy of cmd.exe: nothing is built, nothing of it is started) and
checks:

- the zip holds exactly takt-player.exe, LICENSE, README.md and VERSION, with the bytes of the
  sources, and VERSION says <version>+<short commit>;
- SHA256SUMS names the zip with its real SHA-256, and packing twice gives the same bytes;
- what is refused: a commit that is no hex, a missing program;
- with -AppExe (or -BuildDir), the player itself: from the unpacked zip it installs itself into temp
  places (a throw-away registry root, temp Start menu, desktop and install folder; the account's own
  are never touched), over an install of the time of the scripts; the files, the shortcuts, the
  Settings > Apps entry; an update over it, also while the player runs; what it refuses (a Claude
  session, a zip with a script, a folder of somebody else's, another hive); then the entry of
  Settings > Apps, run as it stands (plus --yes, so no window asks), removes it all; and
  build-install.ps1 and uninstall.ps1 of the checkout under Windows PowerShell 5.1. Without -AppExe
  this part is skipped, and says so. The player refuses in a Claude session: do not run it there.

With -Zip the zip of a real build is checked too, against the takt-player.exe of -BuildDir (the
rolling workflow checks the zip it is about to publish this way), and that program must be a window
program: a console program opens a console window next to the player when it is started from the
Start menu.

Exit 0 when all checks pass.

.PARAMETER Zip
A zip made by package-release.ps1 from -BuildDir, checked as well.

.PARAMETER BuildDir
The folder with the takt-player.exe the -Zip was made from.

.PARAMETER AppExe
A real takt-player.exe (default: the one of -BuildDir). With it the install and the
uninstall are run.

.PARAMETER Label
The version label the -Zip must say (X.Y.Z+<short commit>).

.EXAMPLE
.\scripts\test-release.ps1
.\scripts\test-release.ps1 -Zip dist\takt-windows-x86_64.zip -BuildDir target\release -Label 0.0.1+0123456
#>
[CmdletBinding()]
param(
    [string] $Zip = '',
    [string] $BuildDir = '',
    [string] $AppExe = '',
    [string] $Label = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$packager = Join-Path $PSScriptRoot 'package-release.ps1'
$expected = @('LICENSE', 'README.md', 'VERSION', 'takt-player.exe')
$script:failed = 0

function Write-Check([bool] $Passed, [string] $Name) {
    if ($Passed) { Write-Host "ok    $Name" }
    else {
        Write-Host "FAIL  $Name"
        $script:failed++
    }
}

function Get-Sha([string] $Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }

# The subsystem of a program of Windows, from its header: 2 is a window program, 3 a console program.
function Get-Subsystem([string] $Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $pe = [BitConverter]::ToInt32($bytes, 0x3c)
    return [BitConverter]::ToUInt16($bytes, $pe + 24 + 68)
}

# A script in a child PowerShell; the child runs without CLAUDECODE (all its places are temp places).
function Invoke-Child([string] $Script, [string[]] $Arguments, [string] $Shell = 'pwsh') {
    $saved = $env:CLAUDECODE
    try {
        $env:CLAUDECODE = $null
        $output = & $Shell -NoProfile -ExecutionPolicy Bypass -File $Script @Arguments 2>&1 | Out-String
        return [pscustomobject]@{ Code = $LASTEXITCODE; Output = $output }
    }
    finally {
        $env:CLAUDECODE = $saved
    }
}

# The command of a Settings > Apps entry, run as it stands plus --yes (no window asks) and
# --allow-elevated (the hosted runners run elevated): the release kit's runner (uninstall-entry.ps1). The
# program gets a temp folder of the test and no CLAUDECODE; nothing of this process changes.
. (Join-Path $PSScriptRoot 'uninstall-entry.ps1')
function Invoke-Entry([string] $Command) {
    $r = Invoke-UninstallEntry -Command $Command -Temp $script:appTemp -Extra @('--yes', '--allow-elevated')
    return [pscustomobject]@{ Code = $r.Code; Output = $r.Text }
}

# The player $Exe with $Arguments (the words of its command line), in the same way.
function Invoke-Player([string] $Exe, [string] $Arguments) {
    $r = Invoke-UninstallEntry -Command "`"$Exe`" $Arguments" -Temp $script:appTemp -Extra @('--allow-elevated')
    return [pscustomobject]@{ Code = $r.Code; Output = $r.Text }
}

# The entries of a zip, sorted, and the folder it was unpacked into.
function Expand-Zip([string] $Path) {
    $dir = Join-Path $work ('unpacked-' + [Guid]::NewGuid().ToString('N'))
    Expand-Archive -LiteralPath $Path -DestinationPath $dir
    return $dir
}

function Get-Names([string] $Dir) {
    $names = @(Get-ChildItem -LiteralPath $Dir -Force | ForEach-Object { $_.Name })
    [Array]::Sort($names, [StringComparer]::Ordinal)
    return , $names
}

# The checks every zip must pass: content, VERSION, SHA256SUMS next to it.
function Test-Zip([string] $Path, [string] $Exe, [string] $WantLabel, [string] $Title) {
    $dir = Expand-Zip $Path
    Write-Check ((Get-Names $dir) -join ',' -ceq ($expected -join ',')) "${Title}: the zip holds exactly $($expected -join ', ')"
    Write-Check ((Get-Sha (Join-Path $dir 'takt-player.exe')) -eq (Get-Sha $Exe)) "${Title}: takt-player.exe has the bytes of the build"
    foreach ($source in @('LICENSE', 'LICENSES\GPL-3.0-or-later.txt'), @('README.md', 'scripts\release-readme.md')) {
        $from = Join-Path (Split-Path -Parent $PSScriptRoot) $source[1]
        Write-Check ((Get-Sha (Join-Path $dir $source[0])) -eq (Get-Sha $from)) "${Title}: $($source[0]) has the bytes of $($source[1])"
    }
    $label = [IO.File]::ReadAllText((Join-Path $dir 'VERSION'))
    Write-Check ($label -ceq "$WantLabel`n") "${Title}: VERSION says $WantLabel"
    $sums = Join-Path (Split-Path -Parent $Path) 'SHA256SUMS'
    if (Test-Path -LiteralPath $sums) {
        $line = [IO.File]::ReadAllText($sums)
        Write-Check ($line -ceq "$(Get-Sha $Path)  $(Split-Path -Leaf $Path)`n") "${Title}: SHA256SUMS names the zip with its SHA-256"
    }
    return $dir
}

$work = Join-Path ([IO.Path]::GetTempPath()) ('takt-release-test-' + [Guid]::NewGuid().ToString('N'))
$regRoot = 'HKCU:\Software\takt-release-test-' + [Guid]::NewGuid().ToString('N')
New-Item -ItemType Directory -Force -Path $work | Out-Null
try {
    $root = Split-Path -Parent $PSScriptRoot
    $cargo = Get-Content -LiteralPath (Join-Path $root 'apps\takt-player\Cargo.toml') -Raw
    $null = $cargo -match '(?m)^version\s*=\s*"([^"]+)"'
    $version = $Matches[1]

    # The stand-in program.
    $build = Join-Path $work 'build'
    New-Item -ItemType Directory -Force -Path $build | Out-Null
    $standIn = Join-Path $build 'takt-player.exe'
    Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\cmd.exe') -Destination $standIn
    $sha = '0123456789abcdef0123456789abcdef01234567'

    $out1 = Join-Path $work 'dist1'
    $out2 = Join-Path $work 'dist2'
    $null = & $packager -BuildDir $build -OutDir $out1 -Sha $sha
    $null = & $packager -BuildDir $build -OutDir $out2 -Sha $sha
    $zip1 = Join-Path $out1 'takt-windows-x86_64.zip'
    $payload = Test-Zip $zip1 $standIn "$version+0123456" 'stand-in'
    Write-Check ((Get-Sha $zip1) -eq (Get-Sha (Join-Path $out2 'takt-windows-x86_64.zip'))) 'packing twice gives the same bytes'

    $refused = $false
    try { $null = & $packager -BuildDir $build -OutDir (Join-Path $work 'x') -Sha 'nothex' } catch { $refused = $true }
    Write-Check $refused 'a commit that is no hex is refused'
    $refused = $false
    try { $null = & $packager -BuildDir (Join-Path $work 'empty') -OutDir (Join-Path $work 'y') -Sha $sha } catch { $refused = $true }
    Write-Check $refused 'a missing program is refused'

    if (-not $AppExe -and $BuildDir) { $AppExe = Join-Path $BuildDir 'takt-player.exe' }
    if (-not $AppExe) {
        Write-Host 'skip  the install and the uninstall, which the player itself does (no -AppExe, no -BuildDir)'
    }
    else {
        if (-not (Test-Path -LiteralPath $AppExe -PathType Leaf)) { throw "test-release.ps1: no such program: $AppExe" }
        $script:appTemp = Join-Path $work 'app temp'
        New-Item -ItemType Directory -Path $script:appTemp | Out-Null
        $install = Join-Path $work 'the install\takt\bin'
        $startMenu = Join-Path $work 'the startmenu'
        $desktop = Join-Path $work 'the desktop'
        $menuAndKey = "--start-menu-dir `"$startMenu`" --desktop-dir `"$desktop`" --registry-root `"$regRoot`""
        $places = "--install-dir `"$install`" $menuAndKey"
        # The zip with the real player in it.
        $real = Join-Path $work 'real payload'
        Copy-Item -LiteralPath $payload -Destination $real -Recurse
        Copy-Item -LiteralPath $AppExe -Destination (Join-Path $real 'takt-player.exe') -Force
        $setup = Join-Path $real 'takt-player.exe'
        $app = Join-Path $install 'takt-player.exe'
        $key = "$regRoot\Microsoft\Windows\CurrentVersion\Uninstall\takt"
        $files = 'LICENSE,README.md,VERSION,takt-player.exe'

        # Over an install of the time of the scripts, with an uninstall.ps1 that somebody changed: it is not one an
        # install had, so it stays and is named.
        New-Item -ItemType Directory -Path $install | Out-Null
        foreach ($name in 'takt-player.exe', 'LICENSE', 'README.md', 'VERSION', 'uninstall.ps1', 'libmpv-2.dll') { Set-Content -LiteralPath (Join-Path $install $name) -Value 'old' }
        $r = Invoke-Player $setup "--install --desktop-shortcut $places"
        Write-Check ($r.Code -eq 0) 'install: the player in the unpacked zip installs it, over an older install'
        if ($r.Code -ne 0) { Write-Output $r.Output }
        Write-Check ((Test-Path -LiteralPath (Join-Path $install 'uninstall.ps1')) -and $r.Output -match 'kept .*uninstall\.ps1') 'install: an uninstall.ps1 that no install had stays, and is named'
        Remove-Item -LiteralPath (Join-Path $install 'uninstall.ps1')
        Write-Check (((Get-Names $install) -join ',') -ceq $files) 'install: the folder then holds exactly the zip, without the libmpv of the older one'
        Write-Check ((Get-Sha $app) -eq (Get-Sha $AppExe)) 'install: and the player of the zip'
        $wsh = New-Object -ComObject WScript.Shell
        foreach ($linkDir in $startMenu, $desktop) {
            $lnk = Join-Path $linkDir 'Takt.lnk'
            # The shell may answer with the long form of a temp folder that is named in 8.3 form.
            $target = if (Test-Path -LiteralPath $lnk) { $wsh.CreateShortcut($lnk).TargetPath } else { '' }
            Write-Check ($target -and (Test-Path -LiteralPath $target) -and (Get-Item -LiteralPath $target).FullName -ieq (Get-Item -LiteralPath $app).FullName) "install: $(Split-Path -Leaf $linkDir) has Takt.lnk, which starts the installed player"
        }
        $entry = Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue
        $entryCommand = "`"$app`" --uninstall $menuAndKey"
        Write-Check ($null -ne $entry -and $entry.DisplayVersion -ceq "$version+0123456" -and $entry.UninstallString -ceq $entryCommand) 'install: the Settings > Apps entry names the version, and its command is the installed player with --uninstall and the places of this install'
        if ($null -ne $entry -and $entry.UninstallString -cne $entryCommand) { Write-Output "  it says: $($entry.UninstallString)" }
        $problems = @(Test-UninstallEntry -RegistryRoot $regRoot -Name 'takt' -DisplayName 'Takt' -Version "$version+0123456" `
                -InstallDir $install -App $app -StartMenuDir $startMenu -DesktopDir $desktop)
        Write-Check ($problems.Count -eq 0) 'install: the entry is the one of the release kit, and names no PowerShell, no shell and no script'
        if ($problems.Count) { $problems | ForEach-Object { Write-Output "  $_" } }
        $command = [string]$entry.UninstallString

        # What an install refuses, before it writes anything.
        $r = Invoke-Player $app "--install $places"
        Write-Check ($r.Code -ne 0 -and $r.Output -match 'from the unpacked zip') 'install: the installed player does not install itself'
        $foreign = Join-Path $work 'foreign'
        New-Item -ItemType Directory -Path $foreign | Out-Null
        Set-Content -LiteralPath (Join-Path $foreign 'notes.txt') -Value 'mine'
        $r = Invoke-Player $setup "--install --install-dir `"$foreign`" $menuAndKey"
        Write-Check ($r.Code -ne 0 -and $r.Output -match 'no takt install' -and (Get-Names $foreign).Count -eq 1) 'install: a folder of somebody else is refused and left alone'
        $new = Join-Path $work 'not made'
        $r = Invoke-Player $setup "--install --install-dir `"$new`" --start-menu-dir `"$startMenu`" --registry-root `"HKLM:\Software\x`""
        Write-Check ($r.Code -ne 0 -and $r.Output -match 'below HKCU' -and -not (Test-Path -LiteralPath $new)) 'install: a registry root outside HKCU is refused'
        foreach ($extra in 'install.ps1', 'libmpv-2.dll') {
            $file = Join-Path $real $extra
            Set-Content -LiteralPath $file -Value 'x'
            $r = Invoke-Player $setup "--install --install-dir `"$new`" $menuAndKey"
            Write-Check ($r.Code -ne 0 -and $r.Output -match [regex]::Escape($extra) -and -not (Test-Path -LiteralPath $new)) "install: a zip with $extra in it is refused"
            if ($extra -ceq 'libmpv-2.dll') {
                $r = Invoke-Player $setup "--install --with-libmpv --install-dir `"$new`" $menuAndKey"
                Write-Check ($r.Code -eq 0 -and (Test-Path -LiteralPath (Join-Path $new $extra))) 'install: --with-libmpv puts it next to the player'
                $r = Invoke-Entry ([string](Get-ItemProperty -LiteralPath $key).UninstallString)
                Write-Check ($r.Code -eq 0 -and -not (Test-Path -LiteralPath $new)) 'install: and the uninstall takes it away again'
                # A folder that something holds stays with exit 0 and says why: without the output a
                # red check of a runner names no reason.
                if ($r.Code -ne 0 -or (Test-Path -LiteralPath $new)) {
                    Write-Output $r.Output
                    if (Test-Path -LiteralPath $new) { Write-Output "left in ${new}: $((Get-Names $new) -join ', ')" }
                }
            }
            Remove-Item -LiteralPath $file
        }
        $savedClaude = $env:CLAUDECODE
        $savedPreference = $ErrorActionPreference
        try {
            $env:CLAUDECODE = '1'
            $ErrorActionPreference = 'Continue'
            $text = & $setup --install --install-dir $new --start-menu-dir $startMenu --registry-root $regRoot --allow-elevated 2>&1 | Out-String
            $code = $LASTEXITCODE
        }
        finally {
            $env:CLAUDECODE = $savedClaude
            $ErrorActionPreference = $savedPreference
        }
        Write-Check ($code -ne 0 -and $text -match 'Claude session' -and -not (Test-Path -LiteralPath $new)) 'install: a Claude session is refused'

        # The player runs from the install (the measuring loop, without a window and without a sound device): an
        # update goes over it, the removal is refused.
        $savedAudio = $env:TAKT_AUDIO
        $env:TAKT_AUDIO = 'sim'
        try { $running = Start-Process -FilePath $app -ArgumentList '--headless', '--seconds', '60' -WindowStyle Hidden -PassThru }
        finally { $env:TAKT_AUDIO = $savedAudio }
        try {
            Start-Sleep -Milliseconds 500
            $r = Invoke-Entry $command
            Write-Check ($r.Code -ne 0 -and $r.Output -match 'running from' -and $r.Output -match "PID $($running.Id)" -and ((Get-Names $install) -join ',') -ceq $files) 'entry: refused while the player runs from the install, with its PID, and nothing goes'
            if ($r.Code -eq 0 -or $r.Output -notmatch 'running from') { Write-Output $r.Output }
            $r = Invoke-Player $setup "--install --desktop-shortcut $places"
            Write-Check ($r.Code -eq 0 -and $r.Output -match 'until you close it' -and -not $running.HasExited) 'install: an update goes over a player that runs, and says so'
            if ($r.Code -ne 0) { Write-Output $r.Output }
        }
        finally {
            Stop-Process -Id $running.Id -Force -ErrorAction SilentlyContinue
            $running.WaitForExit(5000) | Out-Null
        }
        Start-Sleep -Milliseconds 300
        $r = Invoke-Player $setup "--install --desktop-shortcut $places"
        Write-Check ($r.Code -eq 0 -and ((Get-Names $install) -join ',') -ceq $files) 'install: the next update leaves no .old'
        $r = Invoke-Entry "`"$app`" --uninstall --start-menu-dir `"$startMenu`" --desktop-dir `"$desktop`" --registry-root `"HKLM:\Software\x`""
        Write-Check ($r.Code -ne 0 -and $r.Output -match 'below HKCU' -and ((Get-Names $install) -join ',') -ceq $files) 'entry: a registry root outside HKCU is refused'

        # A shortcut that leads elsewhere is not of this install and stays.
        $foreignLink = $wsh.CreateShortcut((Join-Path $startMenu 'Takt.lnk'))
        $foreignLink.TargetPath = Join-Path $env:SystemRoot 'System32\cmd.exe'
        $foreignLink.Save()
        $r = Invoke-Entry $command
        Write-Check ($r.Code -eq 0 -and -not (Test-Path -LiteralPath $install) -and -not (Test-Path -LiteralPath (Join-Path $desktop 'Takt.lnk'))) 'entry: the install and its desktop shortcut go'
        if ($r.Code -ne 0) { Write-Output $r.Output }
        Write-Check ((Test-Path -LiteralPath (Join-Path $startMenu 'Takt.lnk')) -and $r.Output -match 'kept .*Takt\.lnk') 'entry: a Start menu entry that starts another program is left alone, and named'
        Remove-Item -LiteralPath (Join-Path $startMenu 'Takt.lnk')

        # The whole of it: files with the rest of a cut short install, both shortcuts, the entry; and the
        # program itself, which is moved to the temp folder.
        $r = Invoke-Player $setup "--install --desktop-shortcut $places"
        Set-Content -LiteralPath (Join-Path $install 'README.md.new') -Value 'cut short'
        # The DLL of an install from the checkout goes with it (PRODUCT.files of src/uninstall.rs).
        Set-Content -LiteralPath (Join-Path $install 'libmpv-2.dll') -Value 'libmpv'
        Get-ChildItem -LiteralPath $script:appTemp -Force | Remove-Item -Force
        Set-Content -LiteralPath (Join-Path $script:appTemp 'takt-player-removed-1.exe') -Value 'left by an earlier removal'
        $r = Invoke-Entry ([string](Get-ItemProperty -LiteralPath $key).UninstallString)
        Write-Check ($r.Code -eq 0 -and -not (Test-Path -LiteralPath (Join-Path $work 'the install\takt')) -and -not (Test-Path -LiteralPath (Join-Path $startMenu 'Takt.lnk')) -and
            -not (Test-Path -LiteralPath (Join-Path $desktop 'Takt.lnk'))) 'entry: removes it all: the files, the folder the installer made, both shortcuts'
        if ($r.Code -ne 0) { Write-Output $r.Output }
        Write-Check (-not (Test-Path -LiteralPath $key)) 'entry: and the Settings > Apps entry itself'
        $moved = @(Get-ChildItem -LiteralPath $script:appTemp -Force | Where-Object { $_.Name -like 'takt-player-removed-*' })
        Write-Check ($moved.Count -eq 1 -and $moved[0].Name -match '^takt-player-removed-[0-9]+\.exe$' -and $moved[0].Name -ne 'takt-player-removed-1.exe' -and (Get-Sha $moved[0].FullName) -eq (Get-Sha $AppExe)) 'entry: the program moved itself to the temp folder (it cannot delete its own file) and took the one an earlier removal left'
        if ($moved.Count -ne 1) { Write-Output "  the temp folder holds: $(($moved | ForEach-Object { $_.Name }) -join ', ')" }
        Write-Check ($r.Output -match 'removed the Settings > Apps entry' -and $r.Output -match 'were not touched') 'entry: says what it removed and what stays'

        # A folder that is no install loses nothing.
        $loose = Join-Path $work 'loose'
        New-Item -ItemType Directory -Path $loose | Out-Null
        Copy-Item -LiteralPath $AppExe -Destination (Join-Path $loose 'takt-player.exe')
        Set-Content -LiteralPath (Join-Path $loose 'README.md') -Value 'mine'
        $r = Invoke-Entry "`"$(Join-Path $loose 'takt-player.exe')`" --uninstall $menuAndKey"
        Write-Check ($r.Code -ne 0 -and $r.Output -match 'not an install of takt' -and ((Get-Names $loose) -join ',') -ceq 'README.md,takt-player.exe') 'entry: the program in a folder that is no install removes nothing'
        if ($r.Code -eq 0) { Write-Output $r.Output }

        # From the checkout, under Windows PowerShell 5.1: build-install.ps1 with a build that is there, uninstall.ps1.
        # The places come from the environment, as neither script takes them all.
        $built = Join-Path $work 'built'
        New-Item -ItemType Directory -Path $built | Out-Null
        Copy-Item -LiteralPath $AppExe -Destination (Join-Path $built 'takt-player.exe')
        $values = @{ TAKT_INSTALL_DIR = $install; TAKT_START_MENU_DIR = $startMenu; TAKT_DESKTOP_DIR = $desktop; TAKT_REGISTRY_ROOT = $regRoot; TAKT_LIBMPV_DIR = $null }
        $saved = @{}
        foreach ($name in $values.Keys) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
        try {
            foreach ($name in $values.Keys) { [Environment]::SetEnvironmentVariable($name, $values[$name]) }
            $r = Invoke-Child (Join-Path $PSScriptRoot 'build-install.ps1') @('-BuildDir', $built, '-AllowElevated') 'powershell'
            Write-Check ($r.Code -eq 0 -and ((Get-Names $install) -join ',') -ceq $files -and (Test-Path -LiteralPath $key)) 'checkout: build-install.ps1 installs a build that is there'
            if ($r.Code -ne 0) { Write-Output $r.Output }
            $r = Invoke-Child (Join-Path $PSScriptRoot 'uninstall.ps1') @('-AllowElevated') 'powershell'
            Write-Check ($r.Code -eq 0 -and -not (Test-Path -LiteralPath $install) -and -not (Test-Path -LiteralPath $key)) 'checkout: uninstall.ps1 removes it'
            if ($r.Code -ne 0) { Write-Output $r.Output }
            $r = Invoke-Child (Join-Path $PSScriptRoot 'uninstall.ps1') @() 'powershell'
            Write-Check ($r.Code -eq 0 -and $r.Output -match 'nothing to remove') 'checkout: a second run finds nothing and says so'
        }
        finally {
            foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
        }
    }

    if ($Zip) {
        if (-not $BuildDir) { throw 'test-release.ps1: -Zip needs -BuildDir' }
        $want = if ($Label) { $Label } else { ([IO.File]::ReadAllText((Join-Path (Expand-Zip $Zip) 'VERSION'))).Trim() }
        $null = Test-Zip (Resolve-Path -LiteralPath $Zip).ProviderPath (Join-Path $BuildDir 'takt-player.exe') $want 'the build'
        Write-Check ((Get-Subsystem (Join-Path $BuildDir 'takt-player.exe')) -eq 2) 'the build: takt-player.exe is a window program (no console window at its start)'
    }
}
finally {
    Remove-Item -LiteralPath $regRoot -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

if ($script:failed) {
    Write-Output "$($script:failed) check(s) failed"
    exit 1
}
Write-Output 'all checks passed'
