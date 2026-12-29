/** 用真实 Chromium 和 xterm 验证终端界面。测试仅在本地 Vite 进程注入模拟 IPC，不读取用户配置。 */
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { join } from "node:path";
import { chromium } from "playwright";
import { createServer } from "vite";

/** 在加载应用入口前安装内存配置与 Tauri 事件桥，允许模拟断线、迟到的数据帧和恢复。 */
function installFixture(mockWindows, mockIPC, emit) {
  localStorage.setItem("shhd-deploy.auto-download-update", "false");
  mockWindows("main");
  let config = {
    servers: [
      { id: "app", name: "应用服务器", group: "开发环境", os: "linux", host: "app.example.org", port: 22, username: "dev", auth: { method: "password", password: "" }, keepalive: { enabled: false } },
      { id: "win", name: "文件服务", group: "开发环境", os: "windows", host: "192.0.2.18", port: 22, username: "admin", auth: { method: "password", password: "" } },
      { id: "jump", name: "网关节点", group: "运维", os: "linux", host: "jump.example.org", port: 2222, username: "ops", auth: { method: "key", keyPath: "" }, keepalive: { enabled: true } },
    ],
    backendGroups: [], frontendTargets: [], dockerTargets: [],
    tunnels: [
      { id: "idle", name: "测试服务", viaServerId: "jump", localPort: 18000, remoteHost: "app.example.org", remotePort: 80, autoStart: false },
      { id: "busy", name: "文件服务", viaServerId: "jump", localPort: 18001, remoteHost: "192.0.2.18", remotePort: 22, autoStart: false },
    ],
    quickCommands: [
      { id: "disk", name: "磁盘使用情况", group: "系统检查", command: "df -h" },
      { id: "memory", name: "内存使用情况", group: "系统检查", command: "free -h" },
    ],
    mcp: { enabled: false, port: 8090, permission: "stage" },
    logging: { enabled: false }, sshIdleTimeoutMinutes: 5, sshSudoEnabled: false,
  };
  const calls = [];
  const states = new Map();
  const stats = serverId => ({
    serverId, uptimeDisplay: "12 天 8 小时", load1: 0.2, load5: 0.4, load15: 0.6, cpuPercent: 24,
    memoryPercent: 72, memoryUsed: 6184752906, memoryTotal: 8589934592, swapPercent: 0, swapUsed: 0, swapTotal: 0,
    networks: [], rxSpeedBytes: 34000, txSpeedBytes: 21000,
    topProcesses: [
      { pid: 123, cpuPercent: 1.1, memoryBytes: 524288, memoryDisplay: "512K", name: "sshd" },
      { pid: 456, cpuPercent: 9.3, memoryBytes: 102400, memoryDisplay: "100K", name: "nginx" },
    ],
    disks: [{ mountPoint: "/", filesystem: "ext4", freeBytes: 1073741824, totalBytes: 4294967296, usedBytes: 3221225472, usePercent: 75 }],
  });
  const detachedId = new URLSearchParams(window.location.hash.split("?")[1] || "").get("sessionId");
  // 独立窗口接管的是已在进行中的输出序列。
  let sequence = detachedId ? 1000 : 0;
  /** 推送指定标签的连接阶段，保留其他字段模拟后台更新。 */
  async function state(sessionId, patch) {
    const next = { sessionId, generation: 1, phase: "connected", keepalive: true, attempt: 0, reason: "", ...states.get(sessionId), ...patch };
    states.set(sessionId, next);
    await emit("term-state", next);
  }
  /** 发布带连接代次及单调序号的模拟 SSH 字节流。 */
  async function data(sessionId, text, generation = states.get(sessionId)?.generation) {
    await emit("term-data", { sessionId, generation, sequence: ++sequence, data: btoa(text) });
  }
  if (detachedId) states.set(detachedId, { sessionId: detachedId, generation: 1, phase: "connected", keepalive: true, reason: "", attempt: 0 });
  window.fixture = { calls, state, data, emit, config: () => config };
  // 将剪贴板读取挂起到模拟重连后再完成，仅使用测试文本。
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: {
      readText: () => new Promise(resolve => { window.fixture.finishPaste = resolve; }),
      writeText: async text => { window.fixture.copiedText = text; },
    },
  });
  mockIPC(async (cmd, args) => {
    if (cmd.startsWith("terminal_") || cmd.endsWith("_system_monitor") || cmd === "plugin:window|destroy") calls.push({ cmd, ...args });
    switch (cmd) {
      case "get_config": return JSON.parse(JSON.stringify(config));
      case "save_config": config = JSON.parse(JSON.stringify(args.config)); return;
      case "get_releases": case "get_frontend_releases": case "list_local_drives": case "list_local_dir": case "sftp_list": return [];
      case "get_home_dir": return "C:/test";
      case "get_log_dir": case "get_config_path": return "test";
      case "plugin:app|version": return "0.1.14";
      case "get_mcp_status": return null;
      case "tunnel_status": return [{ id: "busy", state: "active", message: "", activeConnections: 1, totalReconnects: 0 }];
      case "start_system_monitor": await emit("sysinfo-stats", stats(args.serverId)); return;
      case "get_system_stats": return stats(args.serverId);
      case "terminal_open": {
        const keepalive = !!config.servers.find(host => host.id === args.serverId).keepalive?.enabled;
        const tmuxName = args.tmux ? "kurumi-1234567890" : null;
        await state(args.sessionId, { phase: "connecting", generation: 0, keepalive, tmuxName });
        await state(args.sessionId, { phase: "connected", generation: 1 });
        await data(args.sessionId, "Welcome\r\nReady ready readying\r\ndev@app:~$ ");
        return;
      }
      case "terminal_status": return states.get(args.sessionId) ?? null;
      case "terminal_close": states.delete(args.sessionId); return;
      case "terminal_write": await data(args.sessionId, args.data, args.generation); return;
    }
  }, { shouldMockEvents: true });
}

/** 在行数不同的主窗口与独立窗口之间切换，分别校验实时跟随和手动上滚后的阅读位置。 */
async function checkPopoutHandoff(page, url, sessionId, errors, readingHistory = false) {
  const original = page.locator(".terminal-pane:visible .xterm-rows");
  let lastVisibleLine;
  if (readingHistory) {
    await page.locator(".terminal-pane:visible .xterm-screen").hover();
    await page.mouse.wheel(0, -900);
    await page.waitForFunction(() => !document.querySelector(".xterm-rows").innerText.includes("POPUP-SCREEN"));
    lastVisibleLine = (await original.innerText()).trimEnd().split("\n").at(-1);
    assert.match(lastVisibleLine, /^LOG-\d+$/);
  } else {
    await page.evaluate(id => {
      const log = Array.from({ length: 100 }, (_, i) => "LOG-" + i).join("\r\n");
      return window.fixture.data(id, "\r\n" + log + "\r\nMAIN-SCREEN\r\n");
    }, sessionId);
    await original.filter({ hasText: "MAIN-SCREEN" }).waitFor();
  }
  const grip = page.locator(".session-tab.active .drag-grip");
  const box = await grip.boundingBox();
  assert.ok(box);
  await page.mouse.move(box.x + 6, box.y + 6);
  await page.mouse.down();
  await page.mouse.move(box.x + 32, box.y + 120, { steps: 8 });
  await page.mouse.up();
  await page.locator(".term-empty").waitFor();
  const popup = await page.context().newPage();
  await popup.setViewportSize({ width: 980, height: 520 });
  popup.setDefaultTimeout(8000);
  popup.on("pageerror", error => errors.push(error.message));
  popup.on("console", message => { if (message.type() === "error") errors.push(message.text()); });
  try {
    await popup.goto(url + "#/popout-term?serverId=jump&sessionId=" + sessionId);
    const rows = popup.locator(".xterm-rows");
    if (readingHistory) {
      await popup.waitForFunction(line => document.querySelector(".xterm-rows")?.innerText.trimEnd().endsWith(line), lastVisibleLine);
    } else {
      await rows.filter({ hasText: "MAIN-SCREEN" }).waitFor();
      await popup.locator(".xterm-helper-textarea").focus();
      await popup.keyboard.press("m");
      await popup.evaluate(id => window.fixture.data(id, "POPUP-SCREEN\r\n"), sessionId);
      await rows.filter({ hasText: "POPUP-SCREEN" }).waitFor();
      assert.equal(await popup.evaluate(() => window.fixture.calls.filter(item => item.cmd === "terminal_write").length), 1);
    }
    await popup.evaluate(() => window.fixture.emit("tauri://close-requested"));
    await popup.waitForFunction(() => window.fixture.calls.some(item => item.cmd === "plugin:window|destroy"));
    await page.evaluate(() => window.fixture.emit("tauri://destroyed"));
    const restored = page.locator(".terminal-pane:visible .xterm-rows");
    await restored.waitFor();
    if (readingHistory) {
      await page.waitForFunction(line => document.querySelector(".xterm-rows")?.innerText.trimEnd().endsWith(line), lastVisibleLine);
    } else {
      await restored.filter({ hasText: "POPUP-SCREEN" }).waitFor();
      const text = await restored.innerText();
      for (const marker of ["MAIN-SCREEN", "POPUP-SCREEN"]) assert.equal(text.split(marker).length, 2);
    }
  } finally {
    await popup.close();
    await page.bringToFront();
  }
}

/** 检查实际渲染颜色，主要操作的背景和文字须一致，正常大小文本对比度至少为 4.5。 */
async function checkButtonColors(page, selector = ".hosts-view .el-button:visible") {
  const buttons = await page.locator(selector).evaluateAll(elements => {
    // 浏览器可能返回 rgb() 或 color(srgb …)，统一按实际绘制的 8 位通道计算。
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 1;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    const rgb = color => {
      ctx.clearRect(0, 0, 1, 1);
      ctx.fillStyle = color;
      ctx.fillRect(0, 0, 1, 1);
      return [...ctx.getImageData(0, 0, 1, 1).data];
    };
    return elements.map(el => {
      const style = getComputedStyle(el);
      return { name: el.textContent.trim(), primary: el.classList.contains("el-button--primary"), fg: rgb(style.color), bg: rgb(style.backgroundColor) };
    });
  });
  assert.ok(buttons.length > 0);
  const primaries = buttons.filter(item => item.primary);
  if (selector.startsWith(".hosts-view")) {
    assert.ok(primaries.length >= 3);
    assert.equal(new Set(primaries.map(item => [...item.bg, ...item.fg].join())).size, 1);
  }
  const luminance = value => {
    assert.equal(value[3], 255);
    const [r, g, b] = value.slice(0, 3).map(v => v / 255)
      .map(x => x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4);
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  for (const button of buttons) {
    const a = luminance(button.fg);
    const b = luminance(button.bg);
    const contrast = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
    assert.ok(contrast >= 4.5, button.name + " 对比度不足 " + contrast.toFixed(2));
  }
}

/** 验证隧道的启动、停止和删除按钮，测试环境不连接或修改任何真实隧道。 */
async function checkTunnelColors(page) {
  await page.getByRole("menuitem", { name: "隧道" }).click();
  await page.locator(".tunnel-row .el-button--warning").waitFor();
  await page.locator(".tunnel-row .el-button--success").waitFor();
  await checkButtonColors(page, ".tunnel-row .el-button");
  await page.getByRole("menuitem", { name: "服务器" }).click();
  await page.locator(".host-row").first().waitFor();
}

/** 在浏览器中等待特定状态，所有断言受 Playwright 默认超时约束。 */
async function exercise(page, url, screenshots) {
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  page.on("console", message => {
    if (message.type() === "error" || message.text().includes("[Vue warn]")) errors.push(message.text());
  });
  const shot = async name => {
    if (!screenshots) return;
    await mkdir(screenshots, { recursive: true });
    await page.screenshot({ path: join(screenshots, name + ".png"), animations: "disabled" });
  };
  const visibleText = (selector, text) => page.locator(selector).filter({ hasText: text }).first().waitFor();
  const calls = cmd => page.evaluate(key => window.fixture.calls.filter(call => call.cmd === key), cmd);
  const state = (sessionId, patch) => page.evaluate(([id, next]) => window.fixture.state(id, next), [sessionId, patch]);
  const data = (sessionId, text, generation) => page.evaluate(values => window.fixture.data(...values), [sessionId, text, generation]);

  await page.goto(url);
  const app = page.locator('[data-server-id="app"]');
  await app.waitFor();
  await checkButtonColors(page);
  await shot("servers-light");
  await checkTunnelColors(page);
  const filter = page.getByLabel("筛选服务器");
  await filter.fill("app dev");
  assert.equal(await page.locator(".host-row").count(), 1);
  await filter.fill("");
  await app.getByRole("button", { name: "编辑" }).click();
  const dialog = page.locator(".server-dialog");
  const keepalive = dialog.getByRole("switch");
  await keepalive.waitFor({ state: "attached" });
  assert.equal(await keepalive.count(), 1);
  await dialog.locator(".el-switch").click();
  assert.equal(await keepalive.isChecked(), true);
  assert.doesNotMatch(await dialog.innerText(), /协议心跳|断线判定|TCP 空闲|活跃命令/);
  await shot("keepalive-light");
  await dialog.getByRole("button", { name: "保存" }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(await page.evaluate(() => window.fixture.config().servers[0].keepalive), { enabled: true });
  await page.locator('[data-server-id="win"]').getByRole("button", { name: "编辑" }).click();
  await dialog.waitFor();
  assert.equal(await keepalive.isChecked(), false, "旧配置不应继承刚编辑服务器的开关");
  await dialog.getByRole("button", { name: "取消" }).click();
  await dialog.waitFor({ state: "hidden" });

  await app.getByRole("button", { name: "SSH", exact: true }).click();
  const pane = page.locator(".terminal-pane:visible");
  await visibleText(".terminal-status", "保活中");
  await visibleText(".xterm-rows", "Welcome");
  const id = (await calls("terminal_open"))[0].sessionId;
  await pane.locator(".xterm-helper-textarea").focus();
  await page.keyboard.press("Control+Shift+f");
  const find = page.locator(".term-find input");
  await find.fill("ready");
  await visibleText(".result-count", "/ 3");
  await pane.getByLabel("区分大小写").click();
  await visibleText(".result-count", "/ 2");
  await pane.getByLabel("全字匹配").click();
  await visibleText(".result-count", "/ 1");
  await shot("terminal-search");
  await find.press("Escape");
  assert.equal((await calls("terminal_write")).length, 0);

  await pane.locator(".xterm-helper-textarea").focus();
  await page.keyboard.press("Control+v");
  await page.waitForFunction(() => !!window.fixture.finishPaste);
  await state(id, { phase: "recovering", reason: "连接中断", attempt: 1 });
  await pane.locator('.phase[aria-busy="true"]').waitFor();
  assert.equal(await pane.getByRole("button", { name: "立即重试" }).count(), 0, "短时抖动不应切换状态栏布局");
  await page.keyboard.type("never-send");
  await visibleText(".terminal-status", "正在恢复");
  assert.equal((await calls("terminal_write")).length, 0);
  assert.equal(await page.locator(".term-closed,.term-connecting").count(), 0);
  assert.doesNotMatch(await pane.locator(".xterm-rows").innerText(), /断开|断线|重连|中断/);
  await shot("recovering");
  await pane.getByRole("button", { name: "立即重试" }).click();
  assert.equal((await calls("terminal_retry")).length, 1);
  await state(id, { generation: 2, phase: "connected", reason: "", attempt: 0 });
  await page.evaluate(() => window.fixture.finishPaste("private-input"));
  await data(id, "STALE", 1);
  await data(id, "Resumed\r\n", 2);
  await visibleText(".xterm-rows", "Resumed");
  const text = await pane.locator(".xterm-rows").innerText();
  assert.match(text, /Welcome/);
  assert.match(text, /Ready ready readying/);
  assert.match(text, /dev@app:~\$/);
  assert.ok(text.indexOf("Resumed") > text.indexOf("dev@app:~$"), "新 shell 必须追加在原输出之后");
  assert.doesNotMatch(text, /STALE|never-send|private-input/);
  assert.equal((await calls("terminal_open")).length, 1);
  await pane.locator(".xterm-helper-textarea").focus();
  await page.keyboard.press("x");
  assert.deepEqual((await calls("terminal_write")).map(call => [call.generation, call.data]), [[2, "x"]]);

  // 目录报告即便拆成两帧也应在 xterm 内不可见。用结尾的可见文本确认数据已实际渲染。
  await data(id, "\x1b]6973;12345;0;30;L3R", 2);
  await data(id, "tcAo=\x07prompt-ready", 2);
  await visibleText(".xterm-rows", "prompt-ready");
  // 空闲退出仅改变状态栏，连续的激活与点击只唤醒一次。
  const retriesOnIdleEntry = (await calls("terminal_retry")).length;
  await state(id, { phase: "idle", keepalive: true, reason: "空闲已退出" });
  await visibleText(".terminal-status", "空闲已退出");
  assert.equal((await calls("terminal_retry")).length, retriesOnIdleEntry, "进入空闲状态不应立即重连");
  assert.doesNotMatch(await pane.locator(".xterm-rows").innerText(), /空闲已退出|12345|L3RtcAo=/);
  assert.equal(await pane.getByRole("button", { name: "恢复连接" }).count(), 1);
  await page.evaluate(() => { window.dispatchEvent(new Event("focus")); window.dispatchEvent(new Event("focus")); });
  await pane.locator(".xterm-helper-textarea").click();
  await page.waitForFunction(before => window.fixture.calls.filter(call => call.cmd === "terminal_retry").length === before + 1, retriesOnIdleEntry);
  await page.evaluate(() => { window.dispatchEvent(new Event("focus")); window.dispatchEvent(new Event("focus")); });
  assert.equal((await calls("terminal_retry")).length, retriesOnIdleEntry + 1, "重复激活时只唤醒一次");
  await state(id, { phase: "connected", generation: 3, reason: "" });
  await data(id, "\x1b]6973;67890;0;30;L29wdC9jZ3kyLjAvc2VydmljZQo=\x07(base) root@localhost:/opt/cgy2.0/service# ", 3);
  await visibleText(".xterm-rows", "root@localhost:/opt/cgy2.0/service#");
  assert.doesNotMatch(await pane.locator(".xterm-rows").innerText(), /67890|L29wdC9j|PROMPT_COMMAND|重连|恢复连接/);
  await state(id, { phase: "idle", keepalive: false, reason: "空闲已退出" });
  const retriesBeforeDisabledIdle = (await calls("terminal_retry")).length;
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await pane.locator(".xterm-helper-textarea").click();
  assert.equal((await calls("terminal_retry")).length, retriesBeforeDisabledIdle, "关闭保活后不能自动唤醒");
  await state(id, { phase: "closed", keepalive: true, reason: "主机指纹发生变化" });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  assert.equal((await calls("terminal_retry")).length, retriesBeforeDisabledIdle, "指纹错误不自动重试");
  await state(id, { phase: "closed", reason: "远端 Shell 已退出，按 Enter 重新连接" });
  await pane.locator(".xterm-helper-textarea").focus();
  await page.keyboard.press("Enter");
  assert.equal((await calls("terminal_retry")).length, retriesBeforeDisabledIdle + 1, "手动回车应能重新连接已退出的会话");
  assert.equal((await calls("terminal_write")).length, 1, "恢复按键不可发送到新建 Shell");
  await state(id, { phase: "connected", generation: 4, keepalive: true, reason: "" });

  // 启用 Bash 常见的括号粘贴模式，确认「执行」的提交回车不会被当作待编辑文本。
  await data(id, "\x1b[?2004h\r\nbracketed-ready", 4);
  await visibleText(".xterm-rows", "bracketed-ready");
  await page.locator(".snippet-item").first().hover();
  await page.locator(".run-btn").first().click();
  await page.locator(".paste-btn").first().click();
  assert.deepEqual((await calls("terminal_write")).slice(1).map(call => call.data),
    ["\x1b[200~df -h\x1b[201~\r", "\x1b[200~df -h\x1b[201~"]);

  await page.keyboard.press("Control+Shift+p");
  const switcher = page.getByRole("combobox", { name: "搜索标签和服务器" });
  await switcher.fill("运维 ops");
  await shot("switcher");
  await switcher.press("Enter");
  await page.locator(".session-tab").nth(1).waitFor();
  assert.equal((await calls("terminal_open"))[1]?.serverId, "jump");
  assert.equal((await calls("terminal_open"))[1]?.tmux, false);
  await page.getByRole("button", { name: "系统信息" }).click();
  await visibleText(".sysinfo-panel", "实时监控");
  assert.equal(await page.locator(".cmd-cell").first().innerText(), "nginx");
  await page.locator(".proc-col.mem-col").click();
  assert.equal(await page.locator(".cmd-cell").first().innerText(), "sshd");
  await shot("sysinfo-light");
  await page.locator(".session-add").click();
  await switcher.fill("应用服务器");
  await switcher.press("Enter");
  await visibleText(".session-tab.active", "应用服务器");
  assert.equal((await calls("terminal_open")).length, 2);
  await page.waitForFunction(() => window.fixture.calls.some(call => call.cmd === "start_system_monitor" && call.serverId === "app"));
  assert.deepEqual((await calls("stop_system_monitor")).map(item => item.serverId), ["jump"]);
  await page.getByRole("button", { name: "系统信息" }).click();
  await page.locator(".session-add").click();
  await switcher.fill("文件服务");
  assert.equal(await page.locator(".tmux-hint").count(), 0);
  await switcher.fill("dev app");
  await visibleText(".tmux-hint", "断线可接回原进程");
  await switcher.press("Control+Enter");
  await visibleText(".terminal-pane:visible .tmux-label", "12345678");
  const tmuxCall = (await calls("terminal_open"))[2];
  assert.equal(tmuxCall.tmux, true);
  assert.equal(tmuxCall.serverId, "app");
  const beforeCopy = (await calls("terminal_write")).length;
  await pane.getByRole("button", { name: "复制 tmux 接回命令" }).click();
  assert.equal(await page.evaluate(() => window.fixture.copiedText), "tmux attach -t kurumi-1234567890");
  assert.equal((await calls("terminal_write")).length, beforeCopy);
  await state(tmuxCall.sessionId, { phase: "recovering", attempt: 1 });
  await visibleText(".terminal-pane:visible .terminal-status", "正在恢复");
  const retriesBeforeOnline = (await calls("terminal_retry")).length;
  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  await page.waitForFunction(before => window.fixture.calls.filter(call => call.cmd === "terminal_retry").length === before + 1, retriesBeforeOnline);
  assert.equal((await calls("terminal_retry")).at(-1).sessionId, tmuxCall.sessionId);
  await state(tmuxCall.sessionId, { phase: "connected", generation: 2 });
  await data(tmuxCall.sessionId, "tmux resume", 2);
  await visibleText(".terminal-pane:visible .xterm-rows", "tmux resume");
  assert.equal(await pane.locator(".renewed").count(), 0);
  await page.locator(".session-tab.active .session-close").click();
  await page.locator(".session-tab").filter({ hasText: "应用服务器" }).first().click();
  await state(id, { phase: "closed", reason: "主机指纹发生变化" });
  await visibleText(".terminal-status", "主机指纹发生变化");
  await page.locator(".session-tab.active .session-close").click();
  assert.deepEqual((await calls("terminal_close")).map(item => item.sessionId), [tmuxCall.sessionId, id]);
  const remainingId = (await calls("terminal_open"))[1].sessionId;
  await checkPopoutHandoff(page, url, remainingId, errors);
  await checkPopoutHandoff(page, url, remainingId, errors, true);
  const follow = page.getByRole("button", { name: "回到最新" });
  const beforeFollow = (await calls("terminal_write")).length;
  await follow.click();
  await visibleText(".terminal-pane:visible .xterm-rows", "POPUP-SCREEN");
  await follow.waitFor({ state: "hidden" });
  assert.equal((await calls("terminal_write")).length, beforeFollow);
  await page.getByRole("menuitem", { name: "设置" }).click();
  await page.getByText("深色", { exact: true }).click();
  await page.locator("html.dark").waitFor();
  await shot("settings-dark");
  await page.getByRole("menuitem", { name: "服务器" }).click();
  await app.waitFor();
  await checkButtonColors(page);
  await shot("servers-dark");
  await checkTunnelColors(page);
  await page.setViewportSize({ width: 1080, height: 700 });
  await app.getByRole("button", { name: "编辑" }).click();
  await dialog.waitFor();
  await shot("keepalive-dark");
  assert.equal(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1), true);
  await page.goto(url + "#/popout-term?sessionId=popout&serverId=app&title=SSH");
  await page.reload();
  await visibleText(".popout .terminal-status", "保活中");
  await data("popout", "Popout data");
  await visibleText(".xterm-rows", "Popout data");
  await state("popout", { phase: "recovering", attempt: 1 });
  await state("popout", { phase: "connected", generation: 2 });
  await data("popout", " new generation");
  await visibleText(".xterm-rows", "new generation");
  assert.equal((await calls("terminal_open")).length, 0);
  await shot("popout-dark");
  assert.equal(await page.locator("vite-error-overlay").count(), 0);
  assert.deepEqual(errors, [], "浏览器控制台或 Vue 报错");
}

/** 仅在回环端口启动前端测试，结束后关闭浏览器和 Vite，不影响已运行的桌面客户端。 */
async function main() {
  const server = await createServer({
    cacheDir: "node_modules/.vite-terminal-test",
    server: { host: "127.0.0.1", port: 0, strictPort: false, open: false },
    plugins: [{
      name: "terminal-test-fixture",
      transformIndexHtml: { order: "pre", handler: html => html.replace(
        '<script type="module" src="/src/main.ts"></script>',
        '<script type="module">import { mockWindows, mockIPC } from "@tauri-apps/api/mocks";' +
        'import { emit } from "@tauri-apps/api/event";(' + installFixture.toString() + ')(mockWindows, mockIPC, emit);' +
        'await import("/src/main.ts");</script>'
      ) },
    }],
  });
  let browser;
  try {
    await server.listen();
    browser = await chromium.launch();
    const context = await browser.newContext({ viewport: { width: 1320, height: 860 }, colorScheme: "light" });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    page.on("pageerror", error => console.error(error));
    await exercise(page, server.resolvedUrls.local[0], process.env.TERMINAL_TEST_SCREENSHOTS);
    console.log("SSH 终端界面测试通过");
  } finally {
    await browser?.close();
    await server.close();
  }
}

await main();
