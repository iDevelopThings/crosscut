<#
.SYNOPSIS
Builds Crosscut and puts it in a stable install directory, even while it runs.

.DESCRIPTION
MCP configurations and other clients point at the install directory, never at `target\`, so a
build never has to replace a running executable (Windows refuses to remove or overwrite one).
Each file of the bundle (crosscut.exe, crosscutd.exe and the published C# worker) is copied
into the install directory; one that is running is first renamed aside to `<name>.old-<n>`,
and leftovers from earlier installs are deleted once nothing runs them. Each installed file is
stamped with the install time, so the next `crosscut mcp` sees that the running daemon was
started from a file since replaced, stops it and starts the new one, and open MCP sessions
reconnect to it (ADR 0002, section 2).

.PARAMETER BuildProfile
The Cargo profile to build and install, also `-Profile`: `release` (the default) or `debug`.

.PARAMETER From
The directory holding an already-built bundle. Defaults to the profile's target directory.

.PARAMETER NoBuild
Install the bundle in -From as it is, without running cargo or dotnet.

.PARAMETER InstallDir
Where to install. Defaults to `%LOCALAPPDATA%\Crosscut\bin`.

.EXAMPLE
.\scripts\install.ps1

.EXAMPLE
.\scripts\install.ps1 -NoBuild -From C:\builds\crosscut\release
#>
[CmdletBinding()]
param(
    # Not `$Profile`, which names PowerShell's own profile script.
    [Alias('Profile')]
    [ValidateSet('release', 'debug')]
    [string]$BuildProfile = 'release',
    [string]$From,
    [switch]$NoBuild,
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Crosscut\bin')
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path -Parent $PSScriptRoot

if (-not $From) {
    $target = (cargo metadata --format-version 1 --no-deps --locked --manifest-path (Join-Path $root 'Cargo.toml') | ConvertFrom-Json).target_directory
    $From = Join-Path $target $BuildProfile
}

if (-not $NoBuild) {
    $cargoArgs = @('build', '--locked', '--manifest-path', (Join-Path $root 'Cargo.toml'), '-p', 'crosscut', '-p', 'crosscutd')
    if ($BuildProfile -eq 'release') { $cargoArgs += '--release' }
    cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed.' }
    # The C# worker ships beside the daemon (ADR 0005 §9).
    if (Get-Command dotnet -ErrorAction SilentlyContinue) {
        # A Visual Studio developer prompt sets Platform=x64, which MSBuild would read.
        $env:Platform = $null
        dotnet publish (Join-Path $root 'plugins/csharp/worker/src/Crosscut.CSharp.Worker.csproj') -c Release --nologo -o (Join-Path $From 'csharp-worker')
        if ($LASTEXITCODE -ne 0) { throw 'The C# worker does not publish.' }
    }
    else {
        Write-Warning 'dotnet is not on PATH: installing without the C# worker; C# answers will be unavailable.'
    }
}

$From = (Resolve-Path -LiteralPath $From).Path
foreach ($exe in 'crosscut.exe', 'crosscutd.exe') {
    if (-not (Test-Path -LiteralPath (Join-Path $From $exe))) { throw "$exe is not in $From; build it or pass -From." }
}
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$InstallDir = (Resolve-Path -LiteralPath $InstallDir).Path

# Leftovers of earlier installs, deleted once no process runs them.
Get-ChildItem -LiteralPath $InstallDir -Recurse -File -Filter '*.old-*' | ForEach-Object {
    Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
}

# The bundle: both executables and, when published, the C# worker's directory. The bridge goes
# last, so a bridge started meanwhile finds the daemon it starts already in place.
$files = @()
$worker = Join-Path $From 'csharp-worker'
if (Test-Path -LiteralPath $worker) {
    $files += Get-ChildItem -LiteralPath $worker -Recurse -File | ForEach-Object { $_.FullName.Substring($From.Length + 1) }
}
elseif ($NoBuild) {
    # A bundle built elsewhere may lack the worker: cargo builds only the executables.
    $installed = Test-Path -LiteralPath (Join-Path $InstallDir 'csharp-worker')
    Write-Warning ("$From has no csharp-worker folder, so the C# worker is not installed from it" +
        $(if ($installed) { '; the one already in the install directory stays, possibly of an older build.' }
          else { ', and C# answers will be unavailable.' }) +
        " Publish it with: dotnet publish plugins/csharp/worker/src/Crosscut.CSharp.Worker.csproj -c Release -o $worker")
}
$files += 'crosscutd.exe', 'crosscut.exe'

$now = Get-Date
$asideCount = 0
foreach ($relative in $files) {
    $source = Join-Path $From $relative
    $dest = Join-Path $InstallDir $relative
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    if (Test-Path -LiteralPath $dest) {
        try {
            Remove-Item -LiteralPath $dest -Force
        }
        catch {
            # Running: Windows lets a running executable or loaded library be renamed, not removed.
            $n = 1
            while (Test-Path -LiteralPath "$dest.old-$n") { $n++ }
            Rename-Item -LiteralPath $dest -NewName ((Split-Path -Leaf $dest) + ".old-$n")
            $asideCount++
        }
    }
    Copy-Item -LiteralPath $source -Destination $dest
    # A copy keeps the build's write time; the install time is what tells a running daemon
    # started before it from the file that replaced its own.
    (Get-Item -LiteralPath $dest).LastWriteTime = $now
}

Write-Output "Installed Crosscut ($BuildProfile) from $From into $InstallDir; $asideCount running file(s) renamed aside."
Write-Output "Point MCP configurations at $(Join-Path $InstallDir 'crosscut.exe') mcp."
