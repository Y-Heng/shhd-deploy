# KurumiDeploy Windows x64 打包与正式发布说明

本文用于发布 Windows x64 安装包到 [GitHub Releases](https://github.com/Y-Heng/shhd-deploy/releases)，并让已安装的客户端通过应用内更新获取新版本。`v0.1.11` 已发布，不要重复发布该版本；以下步骤用于后续未发布的版本。

## 1. 首次配置：权限、私钥、工具链

- **GitHub 权限**：请仓库管理员给你的 GitHub 账号开通 `Y-Heng/shhd-deploy` 的写权限。使用自己的账号登录，不需要对方提供个人 Token。如果 `master` 受分支保护，用 PR 合并发版改动。
- **更新签名私钥**：请负责人通过团队密码库等安全渠道授权你使用原来的 Tauri 更新签名私钥文件（例如 `kurumideploy.key`，不是 `.key.pub`）及其密码（如有）。也可以在已配置原私钥的授权 Windows 发布机上操作。不要新生成一把替代：已有客户端不会信任新的签名。私钥存放在仓库外，不要写入 Git、脚本或聊天记录。
- **Windows x64 工具链**：安装 Git for Windows（使用 Git Bash，不用 WSL）、GitHub CLI（`gh`，加入 `PATH`）、Node.js 24 x64、Rust stable（MSVC），以及 Visual Studio 2022 Build Tools（勾选「使用 C++ 的桌面开发」，包含 MSVC 和 Windows SDK）。首次构建需要联网。

在 Git Bash 登录 GitHub CLI：

```bash
 gh auth login --hostname github.com --git-protocol https --web
 gh auth status --hostname github.com
```

请使用从 [原仓库](https://github.com/Y-Heng/shhd-deploy) 克隆的 Git 工作副本（不是源码 ZIP 或 fork）。已有工作副本可以直接用，但发布时 `HEAD` 必须与 `master` 的远端最新提交一致，工作区不能有未提交改动。

## 2. 准备新版本

1. 切换到 `master`，同步最新代码（`git pull --ff-only origin master`）。
2. 在 `src/releaseNotes.json` 首条填写新版本号和更新内容，例如 `0.1.12`（如该版本尚未发布）。
3. 在仓库根目录执行 `npm run release:prepare`，同步 npm、Rust 和 Tauri 的版本号。
4. 提交更新说明和同步后的版本文件，推送到原仓库 `master`。如果走 PR，合并后切回本地 `master` 并拉取合并后的提交。

## 3. 签名并公开发布

在同一个 Git Bash 窗口执行。将示例路径换成原签名私钥的实际路径；如果私钥没有密码，提示时直接回车。

```bash
 export TAURI_SIGNING_PRIVATE_KEY='C:/ReleaseSecrets/kurumideploy.key'
 read -r -s -p 'Tauri 私钥密码（无密码直接回车）：' TAURI_SIGNING_PRIVATE_KEY_PASSWORD
 printf '\n'
 export TAURI_SIGNING_PRIVATE_KEY_PASSWORD

 npm ci && npm run release -- --publish
 unset TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD
```

正式发布脚本会自行打包和签名，不用先运行 `scripts/package.sh`。它会把安装包、`.sig` 和 `latest.json` 上传到 GitHub，并将 Release 设为最新公开版本。它不会覆盖已有标签或 Release。

如果需要先审核再上线，把上面的 `npm run release -- --publish` 换成 `npm run release`。它会创建并校验草稿；确认附件后，在 GitHub 网页发布草稿并设为最新版本。已有草稿时不要重跑 `--publish`。

## 4. 发布后验收

```bash
 npm run --silent release:check
```

检查通过后，把 [最新 Release](https://github.com/Y-Heng/shhd-deploy/releases/latest) 页面链接发给负责人。建议在装有上一版的测试机上，从「设置」手动检查更新，确认能发现新版。如脚本报错，先确认 GitHub 是否已创建草稿或公开 Release，再处理报错；不要删除已有标签来重试。

## 只打包、不发布（可选）

在 Git Bash 的仓库根目录运行 `bash scripts/package.sh`。不需要 GitHub 写权限或更新签名私钥。默认产物在 `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/` 下，取 `KurumiDeploy_<版本>_x64-setup.exe` 即可。
