<#
.SYNOPSIS
  Mirk installer for Windows (x64).
.DESCRIPTION
  Pinned to a release tag and verified:
    1. downloads the prebuilt mirk.exe from the GitHub release and checks it against the
       release's SHA256SUMS (a mismatch is fatal);
    2. otherwise builds from the SAME tag with `cargo install --locked`.
  Rust is never installed without your explicit confirmation, and winget's own
  license prompts are NOT auto-accepted.
.PARAMETER Version
  Release tag to install (default: the version pinned below).
.PARAMETER FromSource
  Skip the prebuilt binary and build with cargo.
.PARAMETER Yes
  Do not ask before installing Rust (rustup) when it is missing.
#>
param(
    [string]$Version = $(if ($env:MIRK_VERSION) { $env:MIRK_VERSION } else { "v0.3.1" }),
    [switch]$FromSource,
    [switch]$Yes
)

$ErrorActionPreference = "Stop"
$Repo = "wapisocom/mirk"

if ($Version -notmatch '^v\d') { throw "Version must be a release tag such as v0.3.1 (got: $Version)" }

Write-Host "==> Installing Mirk $Version (Windows)" -ForegroundColor Cyan

function Install-Prebuilt {
    $asset = "mirk-x86_64-pc-windows-msvc.exe"
    $base = "https://github.com/$Repo/releases/download/$Version"
    $work = Join-Path ([System.IO.Path]::GetTempPath()) ("mirk-install-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        Write-Host "==> Downloading $asset"
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile (Join-Path $work $asset)
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile (Join-Path $work "SHA256SUMS")
        } catch {
            Write-Host "==> No prebuilt release found for $Version; falling back to a source build." -ForegroundColor Yellow
            return $false
        }
        $line = Get-Content (Join-Path $work "SHA256SUMS") |
            Where-Object { ($_ -split '\s+', 2)[1] -replace '^\*', '' -eq $asset } | Select-Object -First 1
        if (-not $line) { throw "SHA256SUMS has no entry for $asset; refusing to install." }
        $expected = ($line -split '\s+')[0].ToLower()
        $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $work $asset)).Hash.ToLower()
        if ($expected -ne $actual) { throw "Checksum mismatch for $asset (expected $expected, got $actual). Aborting." }
        Write-Host "==> Checksum OK"

        $dir = Join-Path $env:LOCALAPPDATA "Programs\Mirk"
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Copy-Item (Join-Path $work $asset) (Join-Path $dir "mirk.exe") -Force
        Write-Host "==> Installed to $dir\mirk.exe"

        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        if (($userPath -split ';') -notcontains $dir) {
            [Environment]::SetEnvironmentVariable("Path", "$userPath;$dir", "User")
            Write-Host "==> Added $dir to your user PATH (open a new terminal to pick it up)." -ForegroundColor Yellow
        }
        $env:Path = "$dir;$env:Path"
        return $true
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
}

function Install-FromSource {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "==> Rust (cargo) was not found." -ForegroundColor Yellow
        $ok = $Yes
        if (-not $ok) {
            $answer = Read-Host "Install Rustup with winget now? (winget will show its own license prompts) [y/N]"
            $ok = $answer -match '^(y|yes)$'
        }
        if (-not $ok) {
            throw "Install Rust from https://rustup.rs (and the Visual Studio C++ Build Tools), then run this script again."
        }
        if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
            throw "winget is not available. Install Rust manually from https://rustup.rs, then run this script again."
        }
        winget install --id Rustlang.Rustup -e
        if ($LASTEXITCODE -ne 0) { throw "winget failed to install Rustup (exit code $LASTEXITCODE)." }
        $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    }
    Write-Host "==> Building Mirk $Version from source (locked dependencies)" -ForegroundColor Cyan
    cargo install --locked --force --git "https://github.com/$Repo.git" --tag $Version mirk-cli
    if ($LASTEXITCODE -ne 0) {
        throw "cargo install failed (exit code $LASTEXITCODE). The MSVC C++ Build Tools are required to compile on Windows."
    }
}

$done = $false
if (-not $FromSource) { $done = Install-Prebuilt }
if (-not $done) { Install-FromSource }

if (-not (Get-Command mirk -ErrorAction SilentlyContinue)) {
    Write-Host "Note: 'mirk' is not on PATH in this session yet; open a new terminal." -ForegroundColor Yellow
}

Write-Host ""
Write-Host "Mirk $Version installed. Start it with:" -ForegroundColor Green
Write-Host "    mirk" -ForegroundColor White
