# Builds Mirk's MSIX package (Mirk Studio + the `mirk` command) from release exes.
#
# For the Microsoft Store, pass the three identity values Partner Center shows under
# Product management > Product identity; the Store signs the package itself:
#
#   .\packaging\msix\build-msix.ps1 -IdentityName 'XXXX.Mirk' -Publisher 'CN=XXXXXXXX-...' `
#       -PublisherDisplayName 'WAPI Solutions LLC'
#
# Without them it builds a package for sideloading whose publisher is Mirk's code-signing
# certificate; add -Sign to sign it through Azure Artifact Signing (needs `az login`).

param(
    [string]$StudioExe = 'target\release\Mirk-Studio.exe',
    [string]$CliExe = 'target\release\mirk.exe',
    [string]$OutDir = 'target\msix',
    [string]$Version,
    [string]$IdentityName = 'WAPISolutions.Mirk',
    [string]$Publisher = 'CN=WAPI Solutions LLC, O=WAPI Solutions LLC, L=Sheridan, S=Wyoming, C=US',
    [string]$PublisherDisplayName = 'WAPI Solutions LLC',
    [string]$DisplayName = 'Mirk',
    [switch]$Sign,
    [string]$SigningEndpoint = 'https://eus.codesigning.azure.net/',
    [string]$SigningAccount = 'MIRK',
    [string]$SigningProfile = 'DEVSLY'
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
Push-Location $root
try {
    $kits = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Directory |
        Where-Object { Test-Path (Join-Path $_.FullName 'x64\makeappx.exe') } |
        Sort-Object Name -Descending | Select-Object -First 1
    if (-not $kits) { throw 'makeappx.exe not found: install the Windows 10/11 SDK.' }
    $bin = Join-Path $kits.FullName 'x64'

    if (-not $Version) {
        $m = Select-String -Path Cargo.toml -Pattern '^version = "(\d+)\.(\d+)\.(\d+)"' | Select-Object -First 1
        if (-not $m) { throw 'No version in Cargo.toml; pass -Version 1.2.3.0' }
        $Version = '{0}.{1}.{2}.0' -f $m.Matches[0].Groups[1].Value, $m.Matches[0].Groups[2].Value, $m.Matches[0].Groups[3].Value
    }
    if ($Version -notmatch '^\d+\.\d+\.\d+\.0$') { throw "MSIX versions look like 1.2.3.0 (the Store needs the last part to be 0): $Version" }
    foreach ($f in $StudioExe, $CliExe) { if (-not (Test-Path $f)) { throw "Missing ${f}: run cargo build --release -p mirk-cli first." } }

    $layout = Join-Path $OutDir 'layout'
    if (Test-Path $layout) { Remove-Item -Recurse -Force $layout }
    New-Item -ItemType Directory -Force (Join-Path $layout 'Assets') | Out-Null
    Copy-Item $StudioExe (Join-Path $layout 'Mirk-Studio.exe')
    Copy-Item $CliExe (Join-Path $layout 'mirk.exe')
    foreach ($a in 'Square44x44Logo.png', 'Square150x150Logo.png', 'Wide310x150Logo.png', 'StoreLogo.png') {
        Copy-Item (Join-Path $PSScriptRoot "Assets\$a") (Join-Path $layout "Assets\$a")
    }

    $esc = { param($s) [System.Security.SecurityElement]::Escape($s) }
    $manifest = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'AppxManifest.template.xml'))
    $values = @{
        IDENTITY_NAME = $IdentityName; PUBLISHER = $Publisher; VERSION = $Version
        DISPLAY_NAME = $DisplayName; PUBLISHER_DISPLAY_NAME = $PublisherDisplayName
    }
    foreach ($k in $values.Keys) { $manifest = $manifest.Replace("{{$k}}", (& $esc $values[$k])) }
    if ($manifest -match '\{\{[A-Z_]+\}\}') { throw "Unfilled placeholder in the manifest: $($Matches[0])" }
    [IO.File]::WriteAllText((Join-Path $layout 'AppxManifest.xml'), $manifest, (New-Object Text.UTF8Encoding $false))

    $msix = Join-Path $OutDir ("Mirk-{0}-x64.msix" -f $Version)
    & (Join-Path $bin 'makeappx.exe') pack /o /d $layout /p $msix | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "makeappx failed ($LASTEXITCODE)" }

    if ($Sign) {
        $dlib = Join-Path $env:LOCALAPPDATA 'Microsoft\MicrosoftArtifactSigningClientTools\Azure.CodeSigning.Dlib.dll'
        if (-not (Test-Path $dlib)) { throw 'Artifact Signing client tools are not installed (winget install Microsoft.Azure.ArtifactSigningClientTools).' }
        $meta = Join-Path $OutDir 'signing-metadata.json'
        $exclude = 'ManagedIdentityCredential', 'EnvironmentCredential', 'WorkloadIdentityCredential',
            'SharedTokenCacheCredential', 'VisualStudioCredential', 'VisualStudioCodeCredential',
            'AzurePowerShellCredential', 'AzureDeveloperCliCredential', 'InteractiveBrowserCredential'
        $json = [ordered]@{ Endpoint = $SigningEndpoint; CodeSigningAccountName = $SigningAccount; CertificateProfileName = $SigningProfile; ExcludeCredentials = $exclude } | ConvertTo-Json
        [IO.File]::WriteAllText($meta, $json, (New-Object Text.UTF8Encoding $false))
        & (Join-Path $bin 'signtool.exe') sign /fd SHA256 /tr 'http://timestamp.acs.microsoft.com' /td SHA256 /dlib $dlib /dmdf $meta $msix | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "signing failed ($LASTEXITCODE): the package Publisher must equal the certificate subject." }
    }

    Write-Host "Built $msix (identity $IdentityName, version $Version)"
    Get-Item $msix
}
finally {
    Pop-Location
}
