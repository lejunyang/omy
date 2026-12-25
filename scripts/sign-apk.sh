#!/usr/bin/env bash
# 给 APK 签名并当场验证。用法：scripts/sign-apk.sh <apk>...
#
# 从环境变量取 KEYSTORE_BASE64、KEYSTORE_PASSWORD、KEY_ALIAS、KEY_PASSWORD。四个都没有
# 就原样返回；只有一部分则失败。结果写进 $GITHUB_OUTPUT 的 signed。
#
# 密码经环境变量传给 apksigner，不放在命令行参数里：参数在进程列表里谁都看得到。
set -euo pipefail

report() {
  echo "signed=$1"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "signed=$1" >> "$GITHUB_OUTPUT"; fi
}

missing=()
for name in KEYSTORE_BASE64 KEYSTORE_PASSWORD KEY_ALIAS KEY_PASSWORD; do
  if [ -z "${!name:-}" ]; then missing+=("$name"); fi
done
if [ "${#missing[@]}" -eq 4 ]; then
  echo "没有配置签名密钥，保留未签名的 APK"
  report false
  exit 0
fi
if [ "${#missing[@]}" -gt 0 ]; then
  echo "::error::签名配置不完整，缺 ${missing[*]}"
  exit 1
fi

# APKSIGNER 供本地测试指定；CI 上取 SDK 里版本最高的一份
if [ -z "${APKSIGNER:-}" ]; then
  APKSIGNER="$(ls -d "${ANDROID_HOME:?没有设置 ANDROID_HOME}"/build-tools/*/apksigner | sort -V | tail -n 1)"
fi

store="$(mktemp)"
trap 'rm -f "$store"' EXIT
printf '%s' "$KEYSTORE_BASE64" | base64 -d > "$store"

export KEYSTORE_PASSWORD KEY_PASSWORD
for apk in "$@"; do
  "$APKSIGNER" sign --ks "$store" --ks-key-alias "$KEY_ALIAS" \
    --ks-pass env:KEYSTORE_PASSWORD --key-pass env:KEY_PASSWORD "$apk"
  # .idsig 只供 adb 增量安装用，不属于发布产物
  rm -f "$apk.idsig"
  "$APKSIGNER" verify --print-certs "$apk"
done
report true
