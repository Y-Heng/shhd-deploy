# 部署工具（KurumiDeploy）

一个基于 Tauri（Rust + Vue 3）的桌面运维工具，替代 Termius + WinSCP + mstsc 拖文件的日常操作：

| 功能        | 说明                                                                                                                                                                   |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 隧道        | 经 Linux 跳板机做本地端口转发（MySQL / Redis / RDP / Windows SSH），断线自动重连                                                                                       |
| 后端部署    | 将本地发布产物部署到 Linux 或 Windows 负载组，支持中转、逐台备份和替换、健康检查及回滚 |
| 前端部署    | 本地 dist 与服务器 nginx 目录逐文件对比，增量上传；支持中转/替换两段式（中转目录可自定义）与日期备份                                                                   |
| Docker 部署 | SSH 到 Linux 服务器按顺序执行 compose 命令                                                                                                                             |
| SSH 终端    | Linux / Windows 多标签终端，支持跳板保活、后台重连、终端查找和快速切换主机 |
| 远程桌面    | 一键经跳板机建隧道并拉起 mstsc（macOS 调起 Windows App）                                                                                                               |
| MCP 服务    | 供 AI 客户端（Cursor 等）直接调用部署能力，权限分级可控                                                                                                                |

## SSH 保活与会话恢复

在「服务器 → 编辑」开启「SSH 保活」并保存。新服务器默认关闭。开启后，终端忽略本机空闲时限，连同跳板一起探测网络，无需配置间隔或活跃命令。旧版服务器保留各自的开关，旧版命令不再执行。

网络中断或电脑休眠后，客户端在原标签后台自动恢复，状态只显示在终端状态栏，保留本地滚动记录和窗口大小。重试从 1 秒逐步延长到 30 秒，恢复联网时会提前尝试。关闭标签即停止。已弹出的窗口关闭后会将该标签交还主窗口。普通 SSH 不再对远端 Shell 退出自动重连。

恢复期间会暂停输入，不会补发命令、粘贴内容或文件传输。普通 SSH 重新登录时，远端进程可能丢失。主动执行 `exit`、认证失败、主机指纹异常或连接配置变化时不会自动登录。

**恢复工作目录**　开启保活后新建 Linux Bash 终端。客户端在登录配置加载完毕后，给 `PROMPT_COMMAND` 追加目录报告。原有提示符命令在当前 Shell 继续执行，组合后的命令不会导出给子 Shell。断线重连或空闲唤醒时，会尝试在同一用户下回到上次提示符所在的目录。若识别到 Bash 因 `TMOUT` 自动注销，客户端会等待你切回标签、点击终端或按 Enter，不会反复登录。

远端需提供系统 `base64`、`/dev/fd` 和可修改的 `PROMPT_COMMAND`。使用应用的自动 sudo 时，还需提供 `getent`、`id` 并允许 `sudo -H` 启动 `/bin/sh`。如需密码，请按 sudo 提示输入。若服务器只允许 `sudo -i`，可关闭该服务器的保活并新建终端，继续使用原登录方式。手动用 `su` 或 `sudo` 进入的子 Shell、服务器脚本替换的 Shell、已被删除或无权进入的目录，均无法保证恢复。

- `Ctrl+Shift+P` 打开快速切换，可同时搜索分组、名称、地址和账号。上下键选择，回车确认。
- `Ctrl+Shift+F` 查找当前标签的输出。支持区分大小写、全字匹配，`Enter` 和 `Shift+Enter` 向后或向前查找，`Esc` 返回终端。上滚查看历史后，点「回到最新」继续跟随输出。
- `Ctrl+Enter` 在快速切换面板中为已开启保活的 Linux 主机新建独立的 tmux 终端。需远端已安装 tmux 并关闭应用的自动 sudo。断网后优先接回原进程和工作目录。服务器重启或 tmux 进程退出后只能新建会话。tmux 内请用 SFTP 传输文件。

普通 SSH 不会自动启用 tmux。关闭 tmux 标签只停止本地连接与重试，远端任务会继续运行。关闭前可点击状态栏的 tmux 会话名复制接回命令。用相同账号登录同一台服务器后，执行该命令即可接回，也可用 `tmux ls` 查看会话列表。

## 隧道的 IPv4 / 局域网访问

隧道默认只监听 `127.0.0.1`，因此用本机局域网 IPv4（如 `192.168.1.10`）连接会失败。

需要通过 IPv4 访问时，在「隧道 → 编辑」开启「局域网访问」，保存后停止并重新启动该隧道。开启后监听 `0.0.0.0:本地端口`，客户端连接 `本机实际 IPv4:本地端口`（不要连接 `0.0.0.0`）；`127.0.0.1` 仍可用。旧配置默认关闭，一键远程桌面的临时隧道仍仅本机可用。

此开关会向所有 IPv4 网卡开放端口，包括可能存在的公网网卡；仅在可信网络中使用。其他设备访问还需允许本机防火墙对应 TCP 入站端口，并将来源限制为可信 IP 或子网；不要直接关闭防火墙。客户端到本机这一段并不由 SSH 隧道加密，敏感服务应启用自身的 TLS / 认证。MCP 服务不受此开关影响，仍仅监听回环地址。

## MCP 接入（AI 直接调用部署）

本工具必须保持运行，MCP 才可用。服务只监听 `127.0.0.1`，不对局域网暴露；`list_config` 摘要不含密码或私钥。

### 1. 在本工具里开启

「设置 → MCP 服务」打开开关，选择权限级别，需要时再限制允许访问的目标，保存。状态应变为「运行中 · 127.0.0.1:端口」。

默认端口 `17423`。绑定失败说明端口被占用，换一个后再改客户端配置。

### 2. 写入 Cursor 的 mcp.json

全局：`%USERPROFILE%\.cursor\mcp.json`；也可以写到项目 `.cursor\mcp.json`。保存后在 Cursor 里刷新 MCP（或重启 Cursor）。

```json
{
  "mcpServers": {
    "shhd-deploy": { "url": "http://127.0.0.1:17423/mcp" }
  }
}
```

### 3. 权限与工具（服务端强制执行）

| 权限 | 可用工具 | 说明 |
| --- | --- | --- |
| 只读 | `list_config`、`list_releases`、`list_frontend_releases`、`get_task_status`、`list_tunnels` | 只能查询 |
| 仅中转（推荐） | 上述查询 + `backend_deploy` / `frontend_deploy` | `mode` 只能是 `stage`，替换线上需人在「发布历史」点执行替换 |
| 完全访问 | 额外 `rollback`、`frontend_rollback`、`docker_deploy`、`tunnel_control`，以及 `mode=full/replace` | 可改线上，谨慎开启 |

工具要点：

- **list_config**：拿负载组 / 项目 / 前端 / Docker 的 id。部署前先调。
- **backend_deploy**：必填 `groupId`、`releaseName`（`yyyyMMdd-功能名`）。可选 `projectIds`、`mode`、`backupMode`（`full` 完整备份，`overwritten` 仅备份要覆盖的文件；默认 `full`）。按待发布产物的相对路径，只备份线上已有的对应文件。部分备份回滚只恢复已备份文件，线上新增文件会保留。返回 `taskId`。
- **frontend_deploy**：必填 `targetIds`。可选 `mode`、`backupMode`（`full` / `overwritten`，默认 `full`）和 `backupSibling`。`overwritten` 只备份与待发布产物相对路径相同的线上已有文件；回滚只恢复这些文件并保留新增文件。若开启删除多余文件，被删除的文件不在部分备份内，无法恢复；需要完整回滚时请选择 `full`。可关闭备份；仅上传到中转不备份。
- **get_task_status**：必填 `taskId`。建议 `waitSeconds=60` 轮询到 `success` / `failed` / `cancelled`（最长 300 秒）。
- **list_releases / list_frontend_releases**：最近发布历史；回滚用 `releaseId`。
- **rollback**：后端回滚，仅 `success` 记录可回滚。可选 `projectIds` 只回其中部分项目，省略则全部回滚。
- **frontend_rollback**：前端回滚，需 `success` 且带 `backupSuffix`。
- **docker_deploy**：按目标配置顺序执行命令。
- **list_tunnels / tunnel_control**：查看或启停隧道。

「指定目标」白名单：未勾选的组/项目一律禁止；空列表 = 全部禁止。`null`（所有目标）= 全部允许。

### 4. 推荐 AI 工作流

本地构建/发布脚本 → `list_config` → `backend_deploy(mode=stage)` 或 `frontend_deploy(mode=stage)` → `get_task_status(waitSeconds=60)` 轮询 → 人在软件「发布历史」点「执行替换」。

示例提示词：「先跑本地发布脚本，再用 shhd-deploy 的 list_config 找到对应负载组和项目，调用 backend_deploy（mode=stage，releaseName=今天日期-本次功能名），用 get_task_status waitSeconds=60 轮询，把结果告诉我。不要替换线上。」

## 环境要求（开发机）

### Windows

- Node.js 18+（当前使用 v24）
- Rust stable（rustup 安装，MSVC 工具链）
- Visual Studio 2022 Build Tools（C++ 桌面开发工作负载）

### macOS

- Xcode 命令行工具：`xcode-select --install`
- Rust stable：`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- Node.js 18+（建议用 brew 或 nvm 安装）

## 常用命令

```powershell
npm install          # 安装前端依赖
npm run typecheck    # Vue 与 TypeScript 类型检查
npm run build        # 编译前端
npm run tauri dev    # 开发模式运行
npm run tauri build  # 打包生成安装程序
```

- Windows 产物：`src-tauri\target\release\bundle\nsis\*.exe`
- macOS 产物：`src-tauri/target/release/bundle/dmg/*.dmg`（Apple 限制，macOS 包只能在 Mac 上构建）

### SSH 终端回归测试

运行 `npm run test:backup` 和 `npm run test:terminal` 可检查备份逻辑与终端界面。首次运行终端界面测试前执行 `npx playwright install chromium`；`test:terminal` 会启动本地 Vite 和 Chromium，使用模拟配置与 Tauri 事件检查界面、快捷键、断线恢复和窗口交接，不读取个人服务器配置。

在 `src-tauri` 目录运行 `cargo test --locked --lib terminal::tests_loopback -- --ignored --skip openssh_`，可运行回环 SSH 测试并跳过三个 OpenSSH 测试。

要验证普通 Bash 真实重连与超时、自动 sudo 的 root 目录恢复，以及 tmux 原进程恢复，另备隔离且仅监听本机回环端口的临时 OpenSSH 服务。安装 Bash 和 tmux，为普通用户 `terminal` 配置密码登录和免密 sudo。两个账号的登录 Shell 均设为 Bash，并创建仅 root 可访问的目录 `/opt/cgy2.0/service`。建议为普通账号和 root 分别设置标量和数组形式的 `PROMPT_COMMAND`，验证原有提示符配置仍能生效。在当前终端设置环境变量 `KURUMI_TEST_SSH_PORT` 和 `KURUMI_TEST_SSH_PASSWORD`，随后在 `src-tauri` 运行 `cargo test --locked --lib openssh_ -- --ignored`。三个 OpenSSH 用例会验证 Bash 重连/超时、自动 sudo 下 root 目录恢复及 tmux 会话恢复，使用后请销毁测试环境。

### 交给同事打包

同事拿到完整源码后，装好上面的工具链，在 Windows x64 的 **Git Bash（不是 WSL）** 或 macOS 终端运行：

```bash
bash scripts/package.sh
```

脚本按锁文件安装依赖并打包，只生成本地安装包，不上传 GitHub，也不需要更新签名私钥。终端会显示安装包路径；默认在 `src-tauri/target/<Rust 目标>/release/bundle/` 下，Windows 取 `nsis/` 里的 `.exe`，macOS 取 `dmg/` 里的 `.dmg`（默认按当前 Node.js 架构构建）。要发布应用内更新，仍须使用下面的签名发布流程。

### GitHub Releases 与应用内更新

在「设置」中可手动检查更新。「自动下载更新」默认开启，应用启动时会检查并下载，退出应用安装前仍需确认。已手动关闭的设置会保留。`v0.1.1` 及更早版本需先手动安装新版。未提供当前平台安装包时，请到发布页查看可用下载。

**Windows x64 正式发布（用户可通过 GitHub 下载，应用内更新可获取）**

1. **准备发布机**：安装 Windows x64 打包工具链和 GitHub CLI，确保 `gh` 在 `PATH`，并用有仓库写权限的账号执行 `gh auth login`。将原 Tauri 更新签名私钥的**文件路径**设为 `TAURI_SIGNING_PRIVATE_KEY`，有密码时设置 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。沿用原私钥，不要把私钥、密码或 GitHub token 写进仓库。
2. **准备版本**：在 `src/releaseNotes.json` 首条填写新版本及更新内容，执行 `npm run release:prepare` 同步版本号，然后提交并推送到 `origin/master`。发布脚本要求工作区干净，当前提交必须是 GitHub 默认分支的最新提交。
3. **执行正式发布**：在仓库根目录运行以下命令。不必先跑 `package.sh`，发布脚本会自行构建和签名，生成 `latest.json`，并将安装包、签名和更新清单上传为 GitHub 最新公开版本。它不会覆盖已有标签或 Release。

   ```bash
   npm ci
   npm run release -- --publish
   ```

4. **只读复核**：执行 `npm run --silent release:check`，验证最新版本、安装包、签名和更新清单，不会重跑构建。

如需先审核再公开，用 `npm run release` 创建并校验草稿，核对附件后在 GitHub 将草稿公开并设为最新，再执行只读复核。已有草稿时不要重跑 `--publish`。

其他平台仍可手动使用 `npm run build:release -- -- --locked` 和 `npm run update:manifest -- <平台> <签名安装包路径>`；同一版本有多个平台时，一次传入多组参数。macOS 的更新包是签名的 `.app.tar.gz`，不是 `.dmg`。

### macOS 补充说明

- 一键远程桌面需要先从 App Store 安装 **Windows App**（原 Microsoft Remote Desktop），工具会生成 `.rdp` 文件自动调起它。
- 同时支持 Intel 与 Apple Silicon 的通用包：

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
npm run tauri build -- --target universal-apple-darwin
```

- 未做签名公证的包首次打开被 Gatekeeper 拦截时，执行 `xattr -cr /Applications/KurumiDeploy.app` 或右键 → 打开。
- 换机器迁移配置：旧机器「设置 → 导出配置」，新机器「导入配置」；注意配置里"本地目录"（发布产物、前端 dist）是每台机器自己的路径，跨系统需要改成对应路径。

## 服务器准备（一次性）

### 四台 Windows 服务器开启 OpenSSH Server

以管理员身份在每台服务器执行（Server 2019 及以上自带该可选功能）：

```powershell
# 安装并设置自启动
Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0
Set-Service -Name sshd -StartupType Automatic
Start-Service sshd

# 防火墙只允许内网访问 22 端口（Windows 服务器本来就不通外网，此步为双保险）
New-NetFirewallRule -Name sshd-lan -DisplayName 'OpenSSH Server (LAN only)' `
  -Enabled True -Direction Inbound -Protocol TCP -Action Allow `
  -LocalPort 22 -RemoteAddress 172.16.0.0/12
```

验证：在本工具「服务器」页点「测试」，应显示计算机名与系统版本。

### Linux 服务器

已有 SSH 即可，无需额外准备。

## 首次使用

1. 启动后先到「服务器」页，把默认模板里的主机地址、密码补全（跳板机公网 IP、四台 Windows 内网 IP 已预填）。也可以让同事「设置 → 导出配置」，你再「导入配置」。
2. 每台服务器点一次「测试」确认连通（第一次会记录主机指纹）。
3. 「设置」页检查外观、MCP（如需 AI 接入）、诊断日志；「后端部署 → 项目配置」核对本机产物目录、服务器应用目录与健康检查地址。本地路径必须是你这台电脑上的实际目录。
4. 到「后端部署」页选组、勾项目、填功能名，开始部署。软件内完整说明见「设置 → 使用说明」。

## 后端部署流程细节

同一负载组使用同一种操作系统。Linux 组需要配置绝对路径，通过 SSH 逐台上传 zip，使用 `unzip` 或 `python3` 解压。启停脚本使用 sh，启用健康检查时服务器还需要 `curl`。

1. 校验本地 `build-info` 产物存在且非空，产物超过 24 小时会警告（防发旧包）。
2. 每个项目的产物压缩为 zip。Windows 组可经跳板机内网分发（不依赖 `D$`），也可用 SMB/`robocopy` 同步备机。
3. 服务器端解压。Windows 按应用路径组织中转目录（如 `D:\code\sites\devlop\20260812-功能名\to\service\rest\bin`），Linux 按发布名和项目 ID 组织中转目录。
4. 默认完整备份当前应用目录；也可选择仅备份与待发布产物相对路径相同的线上已有文件。后者回滚只恢复已备份文件，保留新增文件。覆盖已上传的文件，健康检查通过后继续下一台。其他线上文件保留。
5. 任何一步失败立即停止；「发布历史」可按负载组查看、回滚（可只勾选其中若干项目）或删除记录。

## 安全说明

- 所有流量走 SSH 加密通道；Windows 服务器经 Linux 跳板访问，不暴露公网。
- 主机密钥采用首次信任（TOFU），指纹变化会拒绝连接并提示，防中间人攻击。
- 密码保存在本机 `%APPDATA%\shhd-deploy\config.json`，建议尽量改用私钥认证。
- 诊断日志默认关闭，开启后写在 `%APPDATA%\shhd-deploy\logs\`。
- MCP 只绑定本机回环地址；关掉本工具后 AI 客户端立即连不上。
