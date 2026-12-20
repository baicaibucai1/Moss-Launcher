// Run after pnpm build with Playwright available to Node. Synthetic browser
// contexts only. Intercept all requests, including optional remote resources.
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const { chromium } = createRequire(import.meta.url)("playwright");
const browser = await chromium.launch({
  headless: true,
  executablePath: process.env.MOSS_TEST_CHROMIUM || undefined,
});
const origin = "http://127.0.0.1:15473";
const errors = [];

async function isolatedPage(width, height) {
  const page = await browser.newPage({ viewport: { width, height }, serviceWorkers: "block" });
  page.setDefaultTimeout(7000);
  page.on("pageerror", error => errors.push(error.message));
  await page.route("**/*", route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin || !(url.pathname === "/" || /^\/assets\/[\w.-]+$/.test(url.pathname))) {
      return route.abort();
    }
    return route.fulfill({ path: "dist" + (url.pathname === "/" ? "/index.html" : url.pathname) });
  });

  return page;
}

async function check(width, height, dark) {
  const page = await isolatedPage(width, height);
  const click = name => page.getByRole("button", { name, exact: true }).last().click();
  const value = async (selector, expected) => {
    const control = page.locator(selector).first();
    await control.waitFor();
    assert.equal(await control.inputValue(), expected);
  };
  const verifyLayout = async () => {
    const overflow = await page.evaluate(() => {
      const selectors = [".app-main", ".header-content", ".instance-settings", ".instance-content",
        ".settings-panel", ".section-card-body", ".instance-row-wrap", ".modal-body", ".account-library"];
      return Array.from(document.querySelectorAll(selectors.join(",")))
        .filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 2)
        .map(el => el.className);
    });
    assert.deepEqual(overflow, []);
  };

  await page.goto(origin);
  await page.waitForSelector(".app-shell:not(.app-booting)");
  if (dark) await page.evaluate(() => { document.documentElement.dataset.theme = "dark"; });
  await verifyLayout();
  await click("实例管理");
  await click("手动设置");
  await click("性能优化");
  await click("均衡");
  await click("运行内存");
  const slider = page.getByRole("slider", { name: "最大内存" });
  await slider.focus();
  await verifyLayout();
  await page.keyboard.press("Escape");
  await click("继续编辑");
  assert.ok(await slider.evaluate(el => document.activeElement === el));
  await click("性能优化");
  await page.locator(".perf-options").waitFor();
  await page.keyboard.press("Escape");
  await click("放弃修改");
  await page.locator(".instance-sidebar").waitFor({ state: "hidden" });
  await page.waitForFunction(() => !document.querySelector("#root").inert);
  assert.equal(await page.evaluate(() => document.activeElement.textContent.trim()), "实例管理");

  await click("好友联机");
  await page.getByLabel("邀请码").fill("MOSS-example");
  await verifyLayout();
  await page.locator(".friend-instance").click();
  await page.getByRole("searchbox").fill("河谷");
  await page.locator(".instance-row").first().click();
  await value(".friends input[placeholder^='U/']", "MOSS-example");
  assert.match(await page.locator(".friend-instance").innerText(), /河谷/);
  assert.equal(await page.evaluate(() => JSON.stringify(localStorage).includes("MOSS-example")), false);

  await click("实例列表");
  await value(".workspace-search", "");
  const main = page.locator(".app-main");
  const offset = await main.evaluate(el => {
    el.scrollTop = 180;
    return el.scrollTop;
  });
  assert.ok(offset > 0);
  await click("账户");
  await page.locator(".account-library").waitFor();
  await click("后退");
  await page.waitForFunction(top => document.querySelector(".app-main").scrollTop === top, offset);
  await click("实例列表");
  assert.equal(await main.evaluate(el => el.scrollTop), 0);
  await page.getByRole("searchbox").fill("河谷");
  await verifyLayout();
  await click("更多");
  await page.locator(".instance-more").waitFor();
  await click("修改服务器地址");
  const address = page.getByLabel("服务器地址", { exact: true });
  await address.fill("http://invalid");
  await page.getByText(/请填写主机名/).waitFor();
  await address.fill("demo.invalid:25565");
  await page.waitForTimeout(850); // Longer than the old implicit autosave delay.
  assert.equal(await page.evaluate(() => JSON.stringify(localStorage).includes("demo.invalid")), false);
  await click("首页");
  await click("后退");
  await value(".binding-form input[type=text]", "demo.invalid:25565");
  await click("保存地址");
  await page.getByText("已保存", { exact: true }).waitFor();
  await address.fill("");
  await click("解除绑定");
  await page.getByText("已保存", { exact: true }).waitFor();
  assert.equal(await address.inputValue(), "");

  await click("下载设置");
  await page.locator(".secret-row input").fill("synthetic-test-input");
  await verifyLayout();
  await click("账户");
  await click("留在此页");
  await click("账户");
  await click("放弃并离开");
  await page.locator(".account-library").waitFor();
  await verifyLayout();
  await page.keyboard.press("Alt+ArrowLeft");
  await value(".secret-row input", "");
  await page.keyboard.press("Alt+ArrowRight");
  await page.locator(".account-library").waitFor();

  await click("下载与任务");
  await page.getByRole("tab", { name: "失败/取消" }).click();
  await page.keyboard.press("ArrowLeft");
  const completed = page.getByRole("tab", { name: "已完成", selected: true });
  await completed.waitFor();
  await verifyLayout();
  await click("设置");
  await click("后退");
  await completed.waitFor();
  await click("实例列表");
  await value(".workspace-search", "河谷");
  await page.close();
  console.log("PASS", width, height, dark ? "dark" : "light");
}

async function checkDesktopEvents() {
  const page = await isolatedPage(900, 640);
  await page.addInitScript(() => {
    const instance = {
      id: "test", name: "测试实例", server: "", gameRoot: "test", runtimeRoot: "test",
      minecraftVersion: "1.21.1", loader: { kind: "neoForge", version: "21.1.268" },
      autoJoin: false, active: true, account: null, java: { major: 21, path: null },
      memoryMb: 4096, jvmArgs: [], gameArgs: [], isolation: "full", managedFilesVersion: 0,
      installState: "ready", installedVersionId: "neoforge-21.1.268",
    };
    const callbacks = [];
    const events = {};
    window.writes = 0;
    window.__TAURI_INTERNALS__ = {
      transformCallback: fn => callbacks.push(fn) - 1,
      unregisterCallback: () => {},
      async invoke(command, args) {
        switch (command) {
          case "plugin:event|listen":
            events[args.event] = callbacks[args.handler];
            return args.handler;
          case "update_instance_server":
            if (++window.writes === 1) throw Error("模拟保存失败");
            await new Promise(resolve => { window.finishSave = resolve; });
            return Object.assign(instance, { server: args.server, autoJoin: args.autoJoin });
          case "get_launcher_status":
            return { launcherVersion: "0.1.4", dataRoot: "test", installRoot: "test",
              instanceId: instance.id, instanceName: instance.name, instanceServer: instance.server,
              instanceAutoJoin: false, javaVersion: "21", javaRequiredMajor: 21, gameVersion: "1.21.1" };
          case "get_instances": return { activeId: instance.id, installRoot: "test", instances: [instance] };
          case "get_account_status": return { configured: false, profile: null };
          case "get_system_memory": return { installedMb: 16384, totalMb: 16384, availableMb: 9000 };
          case "list_server_accounts": return { accounts: [], activeCliUrl: null };
          case "list_tasks": case "list_instance_mod_counts": return [];
          case "get_instance_preferences": return {};
          default: return null;
        }
      },
    };
    const task = { id: "a1", kind: "java-install", phase: "download", completedSteps: 1, totalSteps: 2,
      completedBytes: 7, totalBytes: 12, speedBps: 10, startedAtMs: Date.now() };
    window.emitTask = failed => events["launcher://task"]({ payload: {
      ...task, status: failed ? "failed" : "running", finishedAtMs: failed ? Date.now() : null,
      error: failed ? { code: "network", message: "模拟网络失败" } : null,
    } });
  });
  await page.goto(origin);
  await page.waitForSelector(".app-shell:not(.app-booting)");
  const click = name => page.getByRole("button", { name, exact: true }).last().click();
  await click("设置");
  await click("服务器");
  const address = page.locator(".binding-form input[type=text]");
  await address.fill("demo.invalid:25565");
  await page.waitForTimeout(850);
  assert.equal(await page.evaluate(() => window.writes), 0);
  await click("保存地址");
  await page.locator(".binding-form").getByText(/模拟保存失败/).waitFor();
  assert.equal(await address.inputValue(), "demo.invalid:25565");
  await click("保存地址");
  await click("首页");
  await click("后退");
  const discard = page.locator(".binding-form .button-secondary");
  await discard.waitFor();
  await page.evaluate(() => window.finishSave());
  await discard.waitFor({ state: "hidden" });
  assert.equal(await page.evaluate(() => window.writes), 2);
  assert.equal(await address.inputValue(), "demo.invalid:25565");
  await page.evaluate(() => window.emitTask(false));
  await page.locator(".nav-progress").waitFor();
  await page.evaluate(() => window.emitTask(true));
  await click("查看任务");
  await page.getByRole("tab", { name: "失败/取消", selected: true }).waitFor();
  await page.getByText(/模拟网络失败/).first().waitFor();
  await click("检查 Java 环境");
  await page.locator('.settings-nav [aria-current=true][aria-label="运行环境"]').waitFor();
  await page.close();
  console.log("PASS desktop IPC simulation");
}

try {
  await check(760, 520, true);
  await check(1160, 760, false);
  await checkDesktopEvents();
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
