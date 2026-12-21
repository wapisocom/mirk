# Writes winget manifests for a published Mirk release, ready for a pull request to
# https://github.com/microsoft/winget-pkgs (folder manifests/w/WAPISolutions/...).
#
#   .\packaging\winget\new-manifests.ps1 -Version 0.7.3 -SumsFile dist\SHA256SUMS.txt
#
# Two packages, both single signed exes that winget installs as "portable" commands:
#   WAPISolutions.Mirk        -> `mirk`        (CLI and headless daemon)
#   WAPISolutions.MirkStudio  -> `mirk-studio` (desktop app)
# winget-pkgs takes one package per pull request, so each folder is its own submission.
# Check the result with:  winget validate --manifest <folder>

param(
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$SumsFile,
    [string]$ReleaseDate = (Get-Date -Format 'yyyy-MM-dd'),
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'
if (-not $OutDir) { $OutDir = Join-Path $PSScriptRoot 'manifests' }
$manifestVersion = '1.28.0' # the schema named in the winget-pkgs pull request template
$base = "https://github.com/wapisocom/mirk/releases/download/v$Version"

$sums = @{}
foreach ($line in Get-Content $SumsFile) {
    if ($line -match '^([0-9a-fA-F]{64})\s+\*?(\S+)$') { $sums[$Matches[2]] = $Matches[1].ToUpperInvariant() }
}

$packages = @(
    @{
        Id = 'WAPISolutions.Mirk'; Name = 'Mirk CLI'; Command = 'mirk'; Asset = 'mirk-cli-windows-x64.exe'
        Short = 'Command line and local daemon for Mirk, one workspace for all your AI coding agents.'
        Moniker = 'mirk'; Needs = @()
    },
    @{
        Id = 'WAPISolutions.MirkStudio'; Name = 'Mirk Studio'; Command = 'mirk-studio'; Asset = 'Mirk-Studio-Windows-x64.exe'
        Short = 'Desktop app for Mirk, one local workspace for all your AI coding agents.'
        Moniker = 'mirk-studio'; Needs = @('Microsoft.EdgeWebView2Runtime')
    }
)

$description = @'
Mirk sits on top of the AI coding tools you already use (Claude Code, Codex, Gemini CLI,
Antigravity, Cursor, Ollama). It brings their chats and projects into one place, routes each
task to a suitable model, has a judge model score the answer, and keeps an auditable record of
every session. Mirk itself runs on your computer and has no cloud service of its own.
'@

function Write-Utf8([string]$path, [string]$text) {
    [IO.File]::WriteAllText($path, $text.Replace("`r`n", "`n"), (New-Object Text.UTF8Encoding $false))
}

foreach ($p in $packages) {
    $sha = $sums[$p.Asset]
    if (-not $sha) { throw "No SHA-256 for $($p.Asset) in $SumsFile" }
    $dir = Join-Path $OutDir ("w\WAPISolutions\{0}\{1}" -f $p.Id.Split('.')[1], $Version)
    New-Item -ItemType Directory -Force $dir | Out-Null
    $schema = 'https://aka.ms/winget-manifest'

    Write-Utf8 (Join-Path $dir "$($p.Id).yaml") @"
# yaml-language-server: `$schema=$schema.version.$manifestVersion.schema.json
PackageIdentifier: $($p.Id)
PackageVersion: $Version
DefaultLocale: en-US
ManifestType: version
ManifestVersion: $manifestVersion
"@

    $deps = ''
    if ($p.Needs) {
        $deps = "Dependencies:`n  PackageDependencies:`n" + (($p.Needs | ForEach-Object { "  - PackageIdentifier: $_`n" }) -join '')
    }
    Write-Utf8 (Join-Path $dir "$($p.Id).installer.yaml") @"
# yaml-language-server: `$schema=$schema.installer.$manifestVersion.schema.json
PackageIdentifier: $($p.Id)
PackageVersion: $Version
InstallerType: portable
Commands:
- $($p.Command)
ReleaseDate: $ReleaseDate
${deps}Installers:
- Architecture: x64
  InstallerUrl: $base/$($p.Asset)
  InstallerSha256: $sha
ManifestType: installer
ManifestVersion: $manifestVersion
"@

    $desc = ($description.Trim() -split "`r?`n" | ForEach-Object { "  $_" }) -join "`n"
    Write-Utf8 (Join-Path $dir "$($p.Id).locale.en-US.yaml") @"
# yaml-language-server: `$schema=$schema.defaultLocale.$manifestVersion.schema.json
PackageIdentifier: $($p.Id)
PackageVersion: $Version
PackageLocale: en-US
Publisher: WAPI Solutions LLC
PublisherUrl: https://mirk.devsly.io
PublisherSupportUrl: https://github.com/wapisocom/mirk/issues
PackageName: $($p.Name)
PackageUrl: https://mirk.devsly.io
License: GPL-3.0-only
LicenseUrl: https://github.com/wapisocom/mirk/blob/main/LICENSE
ShortDescription: $($p.Short)
Description: |-
$desc
Moniker: $($p.Moniker)
Tags:
- ai
- coding-agent
- claude-code
- codex
- developer-tools
- llm
ReleaseNotesUrl: https://github.com/wapisocom/mirk/releases/tag/v$Version
ManifestType: defaultLocale
ManifestVersion: $manifestVersion
"@
    Write-Host "Wrote $dir"
}
