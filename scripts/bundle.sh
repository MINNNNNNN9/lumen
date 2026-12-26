#!/bin/bash
# 打包成 Lumen.app。
#
#   scripts/bundle.sh              編譯並產生 target/Lumen.app
#   scripts/bundle.sh --install    再安裝到「應用程式」資料夾
#   LUMEN_BINARY=路徑 scripts/bundle.sh   用已經編好的執行檔（CI 用）
#   LUMEN_SIGN_ID="Apple Development: …" scripts/bundle.sh   用自己的憑證簽章
set -euo pipefail
cd "$(dirname "$0")/.."

install=false
case "${1:-}" in
  "") ;;
  --install) install=true ;;
  *) echo "用法：scripts/bundle.sh [--install]" >&2; exit 2 ;;
esac

binary="${LUMEN_BINARY:-}"
if [ -z "$binary" ]; then
  cargo build --release --locked
  binary=target/release/lumen
fi
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

app=target/Lumen.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/lumen"
cp packaging/Lumen.icns "$app/Contents/Resources/Lumen.icns"
sed "s/__VERSION__/$version/g" packaging/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" > /dev/null

# 沒有憑證時用 ad-hoc 簽章（-）：能執行，但每次重新編譯身分都會變，
# 鑰匙圈會再問一次。有自己的憑證就用 LUMEN_SIGN_ID，身分固定。
codesign --force --sign "${LUMEN_SIGN_ID:--}" "$app"
codesign --verify --strict "$app"
echo "已產生 ${app}（${version}）"

if $install; then
  dest=/Applications/Lumen.app
  if pgrep -f "^$dest/Contents/MacOS/lumen" > /dev/null; then
    echo "Lumen 正在執行，請先結束再安裝" >&2
    exit 1
  fi
  # 同名的可能是別家的 App（真的有），不是我們的就不要蓋掉
  if [ -e "$dest" ]; then
    id=$(plutil -extract CFBundleIdentifier raw "$dest/Contents/Info.plist" 2> /dev/null || true)
    if [ "$id" != "dev.lumen.browser" ]; then
      echo "${dest} 是別的程式（${id:-無法辨識}），沒有安裝" >&2
      exit 1
    fi
  fi
  rm -rf "$dest"
  ditto "$app" "$dest"
  echo "已安裝到 $dest"
fi
