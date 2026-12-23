#!/bin/sh
# Shiba Mail：把最新版的更新檔從 GitHub 抓到 NAS 上，給連不到外部網路的電腦更新用。
# 用法和 Synology 的設定步驟見 pcg/內部更新來源.md。
#
#   sh nas-sync-updates.sh [放檔案的資料夾] [電腦用來讀這個資料夾的網址]
#
# 例：sh nas-sync-updates.sh /volume1/web/shiba http://pi.pci.co.id/shiba
#
# 做的事：讀 GitHub 上的 latest.json；有新版就下載安裝檔，把 latest.json 裡的下載網址
# 改成指向 NAS，最後才換上新的 latest.json。已經是最新版就什麼都不做。
# 不需要任何密碼或金鑰：安裝檔的簽章由每台電腦上的 Shiba Mail 自己驗證。
set -eu

DEST="${1:-/volume1/web/shiba}"
BASE="${2:-http://pi.pci.co.id/shiba}"
SOURCE="https://github.com/fairy715/PCG_skim/releases/latest/download/latest.json"

BASE="${BASE%/}"
umask 022
mkdir -p "$DEST"
TMP="$DEST/.sync-$$"
rm -rf "$TMP"
mkdir "$TMP"
trap 'rm -rf "$TMP"' EXIT

say() { echo "$(date '+%Y-%m-%d %H:%M:%S') $*"; }
fail() { say "失敗：$*" >&2; exit 1; }
get() { curl -fsSL --retry 3 --connect-timeout 20 -o "$2" "$1"; }

get "$SOURCE" "$TMP/github.json" || fail "讀不到 GitHub 上的 latest.json（NAS 連得到外部網路嗎？）"

VERSION=$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([0-9][0-9A-Za-z.+-]*\)".*/\1/p' "$TMP/github.json" | head -n 1)
[ -n "$VERSION" ] || fail "latest.json 裡找不到版本號"

# 要下載的檔案：latest.json 裡每一個下載網址，各一次。
URLS=$(grep -o '"url"[[:space:]]*:[[:space:]]*"[^"]*"' "$TMP/github.json" | sed 's/.*"\(http[^"]*\)"$/\1/' | sort -u)
[ -n "$URLS" ] || fail "latest.json 裡找不到下載網址"
for url in $URLS; do
  case "$url" in
    https://github.com/*/releases/download/*) ;;
    *) fail "沒看過的下載網址：$url" ;;
  esac
done

# NAS 上已經是這一版、檔案也都在：不用做事。
if [ -f "$DEST/latest.json" ] && grep -q "\"version\"[[:space:]]*:[[:space:]]*\"$VERSION\"" "$DEST/latest.json"; then
  missing=0
  for url in $URLS; do
    [ -s "$DEST/${url##*/}" ] || missing=1
  done
  if [ "$missing" = 0 ]; then
    say "已經是最新版 $VERSION"
    exit 0
  fi
fi

say "發現新版 $VERSION，開始下載"
for url in $URLS; do
  file="${url##*/}"
  get "$url" "$TMP/$file" || fail "下載不了 $file"
  [ -s "$TMP/$file" ] || fail "$file 下載下來是空的"
done

# 下載網址改成指向 NAS。簽章不用動：它簽的是安裝檔的內容，不是網址。
sed "s#https://github.com/[^/\"]*/[^/\"]*/releases/download/[^/\"]*/#$BASE/#g" "$TMP/github.json" > "$TMP/latest.json"
if grep -q '"url"[[:space:]]*:[[:space:]]*"https://github.com/' "$TMP/latest.json"; then
  fail "下載網址沒有改成功"
fi

# 安裝檔先就位，latest.json 最後才換：電腦不會讀到一份指向還不存在的檔案的 latest.json。
for url in $URLS; do
  file="${url##*/}"
  chmod 644 "$TMP/$file"
  mv -f "$TMP/$file" "$DEST/$file"
done
chmod 644 "$TMP/latest.json"
mv -f "$TMP/latest.json" "$DEST/latest.json"

# 舊版的安裝檔不再有人需要，刪掉（只刪這支程式自己放的那種檔名）。
for old in "$DEST"/Shiba.Mail_*; do
  [ -f "$old" ] || continue
  grep -q "/${old##*/}\"" "$DEST/latest.json" || rm -f "$old"
done

say "完成：$DEST 現在是 $VERSION"
