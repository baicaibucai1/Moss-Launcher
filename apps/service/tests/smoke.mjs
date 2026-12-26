// From repository root after pnpm service:build. No external HTTP or native IPC.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
const { chromium } = createRequire(import.meta.url)("playwright");
const browser = await chromium.launch({
  headless: true,
  executablePath: process.env.MOSS_TEST_CHROMIUM || undefined,
});
try {
  for (const width of [1120, 760]) {
    const page = await browser.newPage({
      viewport: { width, height: width === 760 ? 520 : 740 },
      colorScheme: width === 760 ? "dark" : "light",
      serviceWorkers: "block",
    });
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    page.setDefaultTimeout(6000);
    const origin = "http://127.0.0.1:15478";
    await page.route("**/*", (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== origin || !(url.pathname === "/" || /^\/assets\/[\w.-]+$/.test(url.pathname)))
        return route.abort();
      return route.fulfill({
        path: "apps/service/dist" + (url.pathname === "/" ? "/index.html" : url.pathname),
      });
    });
    await page.addInitScript(() => {
      window.isTauri = true;
      window.calls = [];
      window.hold = localStorage.getItem("moss_hold") === "1";
      window.__TAURI_INTERNALS__ = {
        invoke: async (cmd, args) => {
          if (cmd === "initial_profile")
            return JSON.stringify({
              name: "预填样例",
              host: "pre.example.org",
              port: 22,
              user: "monitor",
              identity: "",
              game: "minecraft.service",
              update: "mossbridge-update.service",
              rconPort: 25575,
            });
          window.calls.push([cmd, args]);
          if (cmd === "console")
            return window.consoleFailure
              ? Promise.reject("日志读取失败")
              : {
                  lines: [
                    "2026-12-26T12:00:00+00:00 moss-create-game[2026]: Server started",
                    "[Server thread/INFO]: Done (4.2s)!",
                  ],
                  truncated: false,
                };
          if (cmd === "service_action") return;
          if (cmd === "send_game_command") return "There are 2 players online.";
          if (cmd === "cancel_sample") return;
          if (cmd !== "sample") throw Error("Unexpected command");
          if (window.fail) throw "SSH 公钥认证失败";
          if (window.hold)
            await new Promise((resolve) => {
              window.done = resolve;
            });
          return {
            kernel: "Linux 6.11.0",
            uptime: 1970999,
            cpu: 8.5,
            memoryKib: 5014204,
            availableKib: 756324,
            diskKib: 20463184,
            freeKib: 5929800,
            usedKib: 13468580,
            dependent: true,
            game: {
              state: "active",
              detail: "running",
              pid: 2026,
              memoryBytes: 1289039872,
            },
            update: {
              state: "active",
              detail: "running",
              pid: 3120,
              memoryBytes: 1556480,
            },
          };
        },
      };
    });
    await page.goto(origin);
    const click = (name) => page.getByRole("button", { name, exact: true }).click();
    const wait = (text) => page.getByText(text).waitFor();
    const fill = (name, value) => page.getByLabel(name).fill(value);
    const input = async (name, host) => {
      await fill("显示名称", name);
      await fill("主机名", host);
      await fill("SSH 用户名", "monitor");
    };
    const layout = async () =>
      assert.deepEqual(
        await page
          .locator("body,main,aside,.panel,.content,.metric,.actions")
          .evaluateAll((ns) => ns.filter((n) => n.scrollWidth > n.clientWidth + 1).map((n) => n.className)),
        [],
      );
    await page.getByLabel("显示名称").waitFor();
    assert.equal(await page.getByLabel("显示名称").inputValue(), "预填样例");
    await input("苏打的服务器", "mc.example.org");
    await fill("私钥文件名", "../invalid");
    await layout();
    await click("保存并连接");
    await page.getByRole("alert").waitFor();
    assert.equal(await page.evaluate(() => window.calls.length), 0);
    await fill("私钥文件名", "");
    await click("保存并连接");
    await wait(/游戏服务依赖/);
    const checkPage = async (name, file) => {
      await layout();
      const rail = await page.locator("aside").boundingBox();
      const header = await page.locator("header").boundingBox();
      assert.equal(rail.x, 0);
      const content = await page.locator(".content").boundingBox();
      assert.ok(content.x >= rail.x + rail.width);
      assert.equal(rail.y, header.height);
      assert.equal(rail.y + rail.height, page.viewportSize().height);
      assert.equal(await page.locator('nav [aria-current="page"]').innerText(), name);
      assert.equal(await page.locator(".metrics").count(), Number(name === "概览"));
      assert.equal(await page.locator(".console").count(), Number(name === "控制台"));
      assert.equal(await page.locator(".history").count(), Number(name === "采样历史"));
      if (process.env.MOSS_PREVIEW_DIR)
        await page.screenshot({
          path: process.env.MOSS_PREVIEW_DIR + "/service-" + file + "-" + width + ".png",
        });
    };
    await checkPage("概览", "overview");
    assert.equal(await page.getByText("运行中", { exact: true }).count(), 2);
    assert.equal(await page.evaluate(() => window.calls.length), 1);
    await click("控制台");
    await checkPage("控制台", "console");
    await wait("Server started");
    assert.equal(await page.locator(".console").getByText("Server started").count(), 1);
    await fill("筛选日志", "done");
    assert.equal(await page.getByText("Server started").count(), 0);
    await fill("筛选日志", "");
    await click("刷新日志");
    await click("重启");
    await page.getByRole("alertdialog").waitFor();
    await click("确认操作");
    await wait("Server started");
    await click("控制台");
    await page.getByLabel("RCON 密码").fill("session-only-secret");
    await page.getByLabel("Minecraft 命令或聊天消息").fill("list");
    await click("执行命令");
    await wait(/There are 2 players online/);
    await page.getByLabel("Minecraft 命令或聊天消息").fill("hello players");
    await click("发送到游戏");
    await wait(/say hello players/);
    assert.equal(await page.evaluate(() => JSON.stringify(localStorage).includes("session-only-secret")), false);
    await click("采样历史");
    await checkPage("采样历史", "history");
    assert.equal(await page.locator(".history time").count(), 2);
    await click("概览");
    await click("查看 Moss Server 日志");
    await wait("Server started");
    assert.equal(await page.getByLabel("控制台服务").inputValue(), "mossbridge-update.service");
    await click("停止");
    await wait(/可能导致游戏停服/);
    await click("概览");
    await click("控制台");
    assert.equal(await page.getByRole("alertdialog").count(), 0);
    assert.deepEqual(
      await page.evaluate(() =>
        window.calls
          .filter(([cmd]) => cmd === "service_action")
          .map(([, args]) => [args.service, args.operation]),
      ),
      [["minecraft.service", "restart"]],
    );
    assert.equal(await page.evaluate(() => window.calls.filter(([cmd]) => cmd === "console").length), 4);
    await click("概览");
    await click("连接设置");
    assert.equal(await page.getByRole("button", { name: "采样历史" }).count(), 1);
    assert.equal(await page.locator(".editor").count(), 1);
    const sidebarX = await page.locator("aside").evaluate((node) => node.getBoundingClientRect().x);
    assert.equal(sidebarX, 0);
    const settingsMainX = await page.locator(".editor").evaluate((node) => node.getBoundingClientRect().x);
    assert.ok(settingsMainX > sidebarX);
    if (process.env.MOSS_PREVIEW_DIR)
      await page.screenshot({ path: process.env.MOSS_PREVIEW_DIR + "/service-settings-" + width + ".png" });
    await click("取消");
    await wait(/游戏服务依赖/);
    assert.equal(await page.evaluate(() => window.calls.filter(([cmd]) => cmd === "sample").length), 2);
    await page.getByLabel("刷新间隔").selectOption("30");
    await page.evaluate(() => (window.fail = true));
    await click("刷新");
    await wait(/上一次成功采样/);
    await page.getByText("连接失败 · SSH 公钥认证失败").waitFor();
    assert.equal(await page.getByLabel("刷新间隔").inputValue(), "0");
    await page.evaluate(() => {
      window.hold = true;
      window.fail = false;
      localStorage.setItem("moss_hold", "1");
    });
    await click("刷新");
    await wait("取消采样");
    await click("取消采样");
    assert.equal(await page.evaluate(() => window.calls.at(-1)?.[0]), "cancel_sample");
    await page.evaluate(() => {
      window.hold = false;
      localStorage.removeItem("moss_hold");
      window.done?.();
    });
    await page.evaluate(() => {
      window.fail = false;
      window.hold = false;
      localStorage.removeItem("moss_hold");
    });
    await click("添加服务器");
    await input("测试二服", "second.example.org");
    await click("保存并连接");
    await wait(/游戏服务依赖/);
    assert.equal(
      (await page.evaluate(() => JSON.parse(localStorage.getItem("moss.service.profiles.v1")))).length,
      2,
    );
    await page.reload();
    await wait(/游戏服务依赖/);
    assert.equal(await page.evaluate(() => window.calls[0][1].target.host), "second.example.org");
    await page.getByLabel("切换服务器").selectOption({ index: 0 });
    await wait(/游戏服务依赖/);
    await page.reload();
    await wait(/游戏服务依赖/);
    assert.equal(await page.evaluate(() => window.calls[0][1].target.host), "mc.example.org");
    await click("连接设置");
    await click("移除");
    await click("确认移除");
    assert.equal(await page.getByLabel("切换服务器").count(), 1);
    assert.deepEqual(errors, []);
    console.log(
      "PASS",
      width,
      "right rail, overview, console, history, persisted server, refresh, errors, cancellation, switch, remove",
    );
    await page.close();
  }
} finally {
  await browser.close();
}
