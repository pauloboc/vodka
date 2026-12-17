<#
.SYNOPSIS
    Builds vodka-dub and packages the mod for distribution.

.DESCRIPTION
    Runs the tests, builds the DLL in release and writes out\vodka-dub-<version>.zip:

        README.txt
        mods\vodka_dub.dll
        mods\vodka-dub\dub.ini
        mods\vodka-dub\manifest.tsv      (from audio\manifest.tsv)
        mods\vodka-dub\ptbr\*.wav        (from audio\ptbr\)

    Users extract the zip into the VODKA folder (where vodka.exe is).
    Nothing in the VODKA repository is read or changed.

.PARAMETER NoAudio
    Package only the DLL and dub.ini (the voice lines ship separately).

.PARAMETER SkipTests
    Skip cargo test.

.PARAMETER Mode
    The "mode" written to the packaged dub.ini: on, dump, trace or off. Default: on.

.PARAMETER OutDir
    Where the package is written. Default: out\ in the project.

.EXAMPLE
    .\scripts\build-mod.ps1
.EXAMPLE
    .\scripts\build-mod.ps1 -Mode dump -NoAudio   # package that collects the English lines
#>
[CmdletBinding()]
param(
    [switch]$NoAudio,
    [switch]$SkipTests,
    [ValidateSet('on', 'dump', 'trace', 'off')]
    [string]$Mode = 'on',
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $root 'out' }

function Write-Step([string]$text) { Write-Host "==> $text" -ForegroundColor Cyan }

function Invoke-Cargo {
    & cargo @args
    if ($LASTEXITCODE -ne 0) { throw "cargo $($args -join ' ') failed (exit code $LASTEXITCODE)" }
}

# --- Tools -------------------------------------------------------------------

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo not found. Install Rust from https://rustup.rs'
    }
}

# The MSVC linker needs the Visual Studio environment. Git's link.exe
# (usr\bin) has the same name and breaks the build if it comes first in PATH.
if (-not $env:VSCMD_VER) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = $null
    if (Test-Path $vswhere) {
        $env:PATH = "$(Split-Path $vswhere);$env:PATH"
        $vs = & $vswhere -latest -prerelease -products * `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath |
            Select-Object -First 1
    }
    if (-not $vs) {
        throw 'Visual Studio with "Desktop development with C++" not found.'
    }
    Write-Step "Loading the Visual Studio environment ($vs)"
    $devShell = Join-Path $vs 'Common7\Tools\Launch-VsDevShell.ps1'
    & $devShell -Arch amd64 -HostArch amd64 -SkipAutomaticLocation *> $null
}
$env:PATH = (($env:PATH -split ';') | Where-Object { $_ -notmatch '\\Git\\usr\\bin' }) -join ';'

# --- Build -------------------------------------------------------------------

$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value

Push-Location $root
try {
    if (-not $SkipTests) {
        Write-Step 'Running the tests'
        Invoke-Cargo test --quiet
    }
    Write-Step "Building vodka_dub.dll $version (release)"
    Invoke-Cargo build --release --quiet
} finally {
    Pop-Location
}

$dll = Join-Path $root 'target\release\vodka_dub.dll'
if (-not (Test-Path $dll)) { throw "DLL not built: $dll" }

# --- Package -----------------------------------------------------------------

$name = "vodka-dub-$version"
$stage = Join-Path $OutDir $name
$zip = Join-Path $OutDir "$name.zip"

Write-Step "Staging $stage"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
$data = Join-Path $stage 'mods\vodka-dub'
New-Item -ItemType Directory -Force $data | Out-Null

Copy-Item $dll (Join-Path $stage 'mods\vodka_dub.dll')
Copy-Item (Join-Path $root 'mod\README.txt') $stage

$ini = Get-Content -Raw -Encoding utf8 (Join-Path $root 'mod\dub.ini')
$ini = $ini -replace '(?m)^mode\s*=.*$', "mode = $Mode"
[IO.File]::WriteAllText((Join-Path $data 'dub.ini'), $ini, (New-Object Text.UTF8Encoding $false))

$lines = 0
if (-not $NoAudio) {
    $audio = Join-Path $root 'audio'
    $manifest = Join-Path $audio 'manifest.tsv'
    $voices = Get-ChildItem (Join-Path $audio 'ptbr') -Filter *.wav -File -ErrorAction SilentlyContinue
    if (Test-Path $manifest) {
        Copy-Item $manifest $data
    } elseif ($voices) {
        throw 'audio\ptbr has voice lines, but audio\manifest.tsv (written by mode = dump) is missing.'
    }
    if ($voices) {
        $target = Join-Path $data 'ptbr'
        New-Item -ItemType Directory -Force $target | Out-Null
        $voices | Copy-Item -Destination $target
        $lines = $voices.Count
    }
    if ((Test-Path $manifest) -and (Get-Command python -ErrorAction SilentlyContinue)) {
        Write-Step 'Checking the voice lines (dubtool check)'
        & python -I -B (Join-Path $root 'scripts\dubtool.py') check $audio
    }
    if ($lines -eq 0 -and $Mode -eq 'on') {
        Write-Warning 'No voice lines in audio\ptbr: the package will not dub anything. Pass -NoAudio if that is intended.'
    }
}

Write-Step "Compressing $zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
# Compress-Archive in PowerShell 5.1 writes "\" in entry names; the zip uses "/".
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::Open($zip, 'Create')
try {
    Get-ChildItem $stage -Recurse -File | ForEach-Object {
        $entry = $_.FullName.Substring($stage.Length + 1).Replace('\', '/')
        [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $_.FullName, $entry, 'Optimal')
    }
} finally {
    $archive.Dispose()
}

$size = '{0:N1} MB' -f ((Get-Item $zip).Length / 1MB)
Write-Host ''
Write-Host "Package ready: $zip ($size, $lines voice lines, mode = $Mode)" -ForegroundColor Green
Write-Host 'To install: extract the zip into the VODKA folder, where vodka.exe is.'
