#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

for tool in node npm cargo; do
  if ! command -v "$tool" >/dev/null; then
    printf '缺少 %s，请先按 README 安装打包工具链。\n' "$tool" >&2
    exit 1
  fi
done

case "$(node -p 'process.platform + "-" + process.arch')" in
  win32-x64) target=x86_64-pc-windows-msvc ;;
  darwin-arm64) target=aarch64-apple-darwin ;;
  darwin-x64) target=x86_64-apple-darwin ;;
  *)
    printf '请在 Windows x64 的 Git Bash（不是 WSL）或 macOS 终端打包。\n' >&2
    exit 1
    ;;
esac

npm ci
npm run build:installer -- --target "$target" --ci -- --locked
