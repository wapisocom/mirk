$ErrorActionPreference = "Stop"
Write-Host "==> Mirk Kurulumu Başlatılıyor (Windows)..." -ForegroundColor Cyan

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Host "==> Rust (cargo) bulunamadı. winget ile Rustup kuruluyor..." -ForegroundColor Yellow
    winget install --id Rustlang.Rustup -e --accept-package-agreements --accept-source-agreements
    $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
}

Write-Host "==> Mirk tek parça masaüstü & CLI uygulaması derleniyor..." -ForegroundColor Cyan
cargo install --git https://github.com/wapisocom/mirk.git mirk-cli --force

Write-Host ""
Write-Host "✓ Mirk başarıyla kuruldu!" -ForegroundColor Green
Write-Host "  Başlatmak için PowerShell veya CMD'de sadece şunu yazın:"
Write-Host "    mirk" -ForegroundColor White
