/** 使用本地 Vite、真实浏览器和内存 IPC 验证部署备份选项，不访问用户配置或服务器。 */
import assert from "node:assert/strict";
import { chromium } from "playwright";
import { createServer } from "vite";

/** 在应用加载前安装内存配置及 Tauri 模拟；所有部署调用只记录参数。 */
function installFixture(mockWindows, mockIPC, emit) {
  localStorage.setItem("shhd-deploy.auto-download-update", "false");
  mockWindows("main");
  const config = {
    servers: [{ id: "server", name: "测试服务器", os: "linux", host: "example.invalid", port: 22, username: "test", auth: { method: "password", password: "" } }],
    backendGroups: [{ id: "group", name: "测试负载组", serverIds: ["server"], stagingDir: "/staging", backupDir: "/backup", copyMode: "upload", projects: [{ id: "project", name: "测试后端", localBinDir: "C:/test/bin", remoteAppDir: "/app", healthCheckRetries: 1, healthCheckDelaySecs: 1 }] }],
    frontendTargets: [
      { id: "target", name: "测试前端", serverIds: ["server"], localDir: "C:/test/dist", remoteDir: "/web", deleteExtraneous: false, group: "开发环境" },
      { id: "cleanup", name: "清理前端", serverIds: ["server"], localDir: "C:/test/clean", remoteDir: "/clean", deleteExtraneous: true, group: "开发环境" },
    ],
    dockerTargets: [], tunnels: [], quickCommands: [], mcp: { enabled: false, port: 8090, permission: "stage" }, logging: { enabled: false }, sshIdleTimeoutMinutes: 5, sshSudoEnabled: false,
  };
  const calls = [];
  window.fixture = { calls, emit };
  mockIPC(async (cmd, args) => {
    calls.push({ cmd, ...args });
    switch (cmd) {
      case "get_config": return structuredClone(config);
      case "get_releases": return [
        { id: "staged", releaseName: "20261229-中转", groupId: "group", groupName: "测试负载组", projectIds: ["project"], serverIds: ["server"], createdAt: "2026-12-29", status: "staged" },
        ...["full", "overwritten"].map(mode => ({ id: "backend-" + mode, releaseName: "20261229-" + mode, groupId: "group", groupName: "测试负载组", projectIds: ["project"], serverIds: ["server"], createdAt: "2026-12-29", status: "success", backupMode: mode })),
      ];
      case "get_frontend_releases": return ["full", "overwritten"].map(mode => ({ id: "frontend-" + mode, createdAt: "2026-12-29-" + mode, mode: "full", groupName: "开发环境", targetIds: ["target"], targetNames: ["测试前端"], serverNames: ["测试服务器"], backupSuffix: "snapshot", backupMode: mode, status: "success", message: "" }));
      case "tunnel_status": return [];
      case "preview_backend_pack": return [{ projectId: "project", projectName: "测试后端", localDir: "C:/test/bin", includedCount: 1, oldCount: 0, tree: [] }];
      case "start_backend_deploy": case "start_frontend_deploy": return "test-task";
      case "plugin:app|version": return "0.1.14";
      case "get_mcp_status": return null;
      default: return undefined;
    }
  }, { shouldMockEvents: true });
}

/** 创建全新页面隔离每个场景，并收集运行时错误及 Vue 警告。 */
async function runScenario(browser, url, action) {
  const context = await browser.newContext({ viewport: { width: 1320, height: 860 } });
  const page = await context.newPage();
  const errors = [];
  page.setDefaultTimeout(8000);
  page.on("pageerror", error => errors.push(error.message));
  page.on("console", message => {
    if (message.type() === "error" || message.text().includes("[Vue warn]")) errors.push(message.text());
  });
  try {
    await page.goto(url);
    await action(page);
    assert.equal(await page.locator("vite-error-overlay").count(), 0, "出现 Vite 编译遮罩");
    assert.deepEqual(errors, [], "浏览器控制台或 Vue 报错");
  } finally {
    await context.close();
  }
}

/** 确认部署弹窗并返回模拟 IPC 记录的指定调用。 */
async function confirmAndRead(page, command) {
  await page.locator(".el-message-box").getByRole("button", { name: "执行", exact: true }).click();
  await page.waitForFunction(cmd => window.fixture.calls.some(call => call.cmd === cmd), command);
  return page.evaluate(cmd => window.fixture.calls.find(call => call.cmd === cmd), command);
}

/** 依次检查前后端默认全量、选择覆盖范围与前端禁用备份。 */
async function exercise(browser, url) {
  for (const mode of ["full", "overwritten", "disabled"]) {
    await runScenario(browser, url, async page => {
      await page.getByRole("menuitem", { name: "前端部署" }).click();
      const full = page.getByRole("radio", { name: "完整备份" });
      const changed = page.getByRole("radio", { name: "仅备份要覆盖的文件" });
      await full.waitFor();
      assert.equal(await full.isChecked(), true);
      if (mode === "overwritten") {
        await changed.locator("xpath=../..").click();
        assert.equal(await changed.isChecked(), true);
      }
      if (mode === "disabled") {
        await page.getByText("替换前备份（用于回滚）").click();
        assert.equal(await full.count(), 0);
      }
      await page.locator(".el-table__body-wrapper tr").filter({ hasText: "测试前端" }).getByRole("button", { name: "部署", exact: true }).click();
      assert.match(await page.locator(".el-message-box").innerText(),
        mode === "overwritten" ? /仅备份要覆盖的文件/ : mode === "full" ? /完整备份/ : /无法回滚/);
      const call = await confirmAndRead(page, "start_frontend_deploy");
      assert.deepEqual(call.targetIds, ["target"]);
      assert.equal(call.options.backupSibling, mode !== "disabled");
      assert.equal(call.options.backupMode, mode === "overwritten" ? "overwritten" : "full");
    });
  }
  for (const mode of ["full", "overwritten"]) {
    await runScenario(browser, url, async page => {
      await page.getByRole("menuitem", { name: "后端部署" }).click();
      const full = page.getByRole("radio", { name: "完整备份" });
      await full.waitFor();
      assert.equal(await full.isChecked(), true);
      if (mode === "overwritten") {
        const changed = page.getByRole("radio", { name: "仅备份要覆盖的文件" });
        await changed.locator("xpath=../..").click();
        assert.equal(await changed.isChecked(), true);
      }
      await page.getByRole("checkbox", { name: /测试后端/ }).locator("xpath=../..").click();
      await page.getByPlaceholder("本次上线的功能名称，如：优惠券功能").fill("测试");
      await page.getByRole("button", { name: "开始部署" }).click();
      assert.match(await page.locator(".el-message-box").innerText(),
        mode === "overwritten" ? /仅备份要覆盖的文件/ : /完整备份/);
      const call = await confirmAndRead(page, "start_backend_deploy");
      assert.equal(call.request.groupId, "group");
      assert.deepEqual(call.request.projectIds, ["project"]);
      assert.equal(call.request.backupMode, mode);
    });
  }
  for (const menu of ["前端部署", "后端部署"]) {
    await runScenario(browser, url, async page => {
      await page.getByRole("menuitem", { name: menu }).click();
      const full = page.getByRole("radio", { name: "完整备份" });
      await full.waitFor();
      await page.getByText("仅上传到中转", { exact: true }).filter({ visible: true }).click();
      assert.equal(await full.count(), 0, "仅上传中转时应隐藏备份范围");
    });
  }
  for (const mode of ["full", "overwritten"]) {
    await runScenario(browser, url, async page => {
      await page.getByRole("menuitem", { name: "后端部署" }).click();
      await page.getByRole("tab", { name: "发布历史 / 回滚" }).click();
      await page.locator("tr").filter({ hasText: "20261229-中转" }).getByRole("button", { name: "执行替换" }).click();
      const dialog = page.getByRole("dialog", { name: "确认中转发布替换" });
      assert.match(await dialog.innerText(), /测试后端/);
      const full = dialog.getByRole("radio", { name: "完整备份" });
      await full.waitFor();
      assert.equal(await full.isChecked(), true);
      if (mode === "overwritten") {
        const changed = dialog.getByRole("radio", { name: "仅备份要覆盖的文件" });
        await changed.locator("xpath=../..").click();
        assert.equal(await changed.isChecked(), true);
      }
      await dialog.getByRole("button", { name: "执行替换" }).click();
      await page.waitForFunction(() => window.fixture.calls.some(call => call.cmd === "start_backend_deploy"));
      const call = await page.evaluate(() => window.fixture.calls.find(call => call.cmd === "start_backend_deploy"));
      assert.equal(call.request.mode, "replace");
      assert.equal(call.request.backupMode, mode);
      assert.equal(call.request.releaseName, "20261229-中转");
      assert.deepEqual(call.request.projectIds, ["project"]);
    });
  }
  for (const mode of ["full", "overwritten"]) {
    await runScenario(browser, url, async page => {
      await page.getByRole("menuitem", { name: "前端部署" }).click();
      if (mode === "overwritten") await page.getByRole("radio", { name: "仅备份要覆盖的文件" }).locator("xpath=../..").click();
      await page.locator(".el-table__body-wrapper tr").filter({ hasText: "清理前端" }).getByRole("button", { name: "部署", exact: true }).click();
      const text = await page.locator(".el-message-box").innerText();
      if (mode === "overwritten") assert.match(text, /清理多余文件而删除的文件无法恢复/);
      else assert.doesNotMatch(text, /清理多余文件而删除的文件无法恢复/);
      const call = await confirmAndRead(page, "start_frontend_deploy");
      assert.deepEqual(call.targetIds, ["cleanup"]);
      assert.equal(call.options.backupMode, mode);
    });
  }
  for (const menu of ["前端部署", "后端部署"]) {
    for (const mode of ["full", "overwritten"]) {
      await runScenario(browser, url, async page => {
        await page.getByRole("menuitem", { name: menu }).click();
        const backend = menu === "后端部署";
        await page.getByRole("tab", { name: backend ? "发布历史 / 回滚" : "发布历史", exact: true }).click();
        const marker = backend ? "20261229-" + mode : "2026-12-29-" + mode;
        await page.locator("tr").filter({ hasText: marker }).getByRole("button", { name: "回滚" }).click();
        const dialog = backend ? page.getByRole("dialog", { name: "选择要回滚的项目" }) : page.locator(".el-message-box");
        const text = await dialog.innerText();
        if (mode === "overwritten") {
          assert.match(text, /回滚只恢复已备份文件/);
          assert.match(text, /新增的文件会保留/);
          if (!backend) assert.match(text, /清理多余文件而删除的文件无法恢复/);
        } else assert.doesNotMatch(text, /回滚只恢复已备份文件/);
      });
    }
  }
}

/** 仅监听回环地址，退出时关闭浏览器与 Vite 服务。 */
async function main() {
  const server = await createServer({
    cacheDir: "node_modules/.vite-backup-test",
    server: { host: "127.0.0.1", port: 0, strictPort: false, open: false },
    plugins: [{ name: "backup-test-fixture", transformIndexHtml: { order: "pre", handler: html => html.replace(
      '<script type="module" src="/src/main.ts"></script>',
      '<script type="module">import { mockWindows, mockIPC } from "@tauri-apps/api/mocks";' +
      'import { emit } from "@tauri-apps/api/event";(' + installFixture.toString() + ')(mockWindows, mockIPC, emit);' +
      'await import("/src/main.ts");</script>'
    ) } }],
  });
  let browser;
  try {
    await server.listen();
    browser = await chromium.launch();
    await exercise(browser, server.resolvedUrls.local[0]);
    console.log("部署备份选项浏览器测试通过");
  } finally {
    await browser?.close();
    await server.close();
  }
}

await main();
