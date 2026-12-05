#!/usr/bin/env bash
set -euo pipefail

echo "==> Mirk Kurulumu Başlatılıyor (macOS / Linux)..."

if ! command -v cargo >/dev/null 2>&1; then
  echo "==> Rust derleyicisi bulunamadı, rustup kuruluyor..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi

echo "==> Mirk tek parça yerli ikili dosyası (single-binary) derleniyor..."
cargo install --git https://github.com/wapisocom/mirk.git mirk-cli --force

echo ""
echo "✓ Mirk başarıyla kuruldu!"
echo "  Çalıştırmak için terminalde sadece şunu yazın:"
echo "    mirk"
