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
    return route.fulfill({ path: (process.env.MOSS_UI_DIST || "dist") + (url.pathname === "/" ? "/index.html" : url.pathname) });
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

async function checkDesktopEvents(benchmark = false, launchOptions = false) {
  const page = await isolatedPage(900, 640);
  await page.addInitScript(() => {
    const instance = {
      id: "test", name: "测试实例", server: "", gameRoot: "test", runtimeRoot: "test",
      minecraftVersion: "1.21.1", loader: { kind: "neoForge", version: "21.1.268" },
      autoJoin: false, active: true, account: null, java: { major: 21, path: null },
      memoryMb: 4096, jvmArgs: [], gameArgs: [], isolation: "full", managedFilesVersion: 0,
      installState: "ready", installedVersionId: "neoforge-21.1.268",
    };
    const failedInstance = { ...instance, id: "retry-target", name: "另一个实例", active: false,
      installState: "failed", installedVersionId: null };
    const callbacks = [];
    const events = {};
    window.writes = 0;
    window.windowCommands = [];
    window.__TAURI_INTERNALS__ = {
      transformCallback: fn => callbacks.push(fn) - 1,
      unregisterCallback: () => {},
      async invoke(command, args) {
        switch (command) {
          case "plugin:window|start_dragging":
          case "plugin:window|internal_toggle_maximize":
            window.windowCommands.push(command);
            return;
          case "plugin:event|listen":
            events[args.event] = callbacks[args.handler];
            return args.handler;
          case "update_instance_server":
            if (++window.writes === 1) throw Error("模拟保存失败");
            await new Promise(resolve => { window.finishSave = resolve; });
            return Object.assign(instance, { server: args.server, autoJoin: args.autoJoin });
          case "list_java_runtimes":
            return { requiredMajor: 21, failed: 0, runtimes: [
              { id: "old", major: 17, version: "17.0.1", path: "C:/Test/17/java.exe" },
              { id: "current", major: 21, version: "21.0.6", path: "C:/Test/21/java.exe" },
            ] };
          case "select_java_runtime":
            window.javaSelection = args;
            instance.java = args.runtimeId ? { major: 21, path: "C:/Test/21/java.exe" } : {};
            return;
          case "get_launcher_status":
            return { launcherVersion: "0.1.4", dataRoot: "test", installRoot: "test",
              instanceId: instance.id, instanceName: instance.name, instanceServer: instance.server,
              instanceAutoJoin: false, javaPath: "test-java", javaVersion: "21", javaRequiredMajor: 21, gameVersion: "1.21.1" };
          case "inspect_launch_mods":
            return { key: "mod-key", files: ["first", "second", "api", "other"].map(id =>
              ({ path: "mods/" + id + ".jar", ids: [id], version: "1", sha256: id })),
              issues: [], rendering: window.clean ? [] : [["mods/first.jar", "mods/second.jar"]],
              baseline: 1700000000000, added: ["mods/first.jar"], changed: [], removed: ["mods/old.jar"] };
          case "preview_mod_trial":
            return args.disabled.includes("mods/api.jar") ?
              [{ modId: "other", relatedModId: "api", message: "缺少前置 api" }] : [];
          case "launch_game":
            window.launched = args.request;
            return { pid: 2000, startedAt: ++window.launchNumber };
          case "friend_room": return window.mockRoom ?? null;
          case "start_friend_room":
            window.roomStarted = (window.roomStarted || 0) + 1;
            window.mockRoom = {
              id: window.roomStarted, sessionId: window.roomStarted, phase: "ready", engine: "iroh",
              host: false, hostName: "Alex", members: ["Alex", "Guest"], address: "127.0.0.1:30001",
              message: "", route: "direct", rttMs: 15, pingMs: 39, probes: 3, missed: 0, retries: 0,
            };
            if (window.roomStarted === 2) {
              window.mockRoom = { ...window.mockRoom, id: 3, engine: "terracotta", fallback: true, route: null, rttMs: null };
            }
            return window.mockRoom;
          case "friend_mod_plan":
            if (window.mockRoom.fallback) return null;
            return { game: "1.21.1", loader: instance.loader, compatible: true, missing: [],
              extras: args.instanceId === "temp-id" ? [] : ["Other 1.0"], total: 1 };
          case "leave_friend_room":
            window.leftSession = args.id;
            window.mockRoom = null;
            return;
          case "list_minecraft_versions": return { latestRelease: "1.21.1", versions: [
            { id: "1.21.1", versionType: "release", installed: true }, { id: "1.20.1", versionType: "release" },
            { id: "b1.8.1", versionType: "old_beta" }, { id: "a1.2.6", versionType: "old_alpha" },
            ...Array.from({length: 242}, (_, n) => ({ id: "snapshot-" + n, versionType: "snapshot" })),
          ] };
          case "preview_runtime_change":
            window.reviewedRuntime = args.selection;
            return { files: 3, bytes: 3240, enabled: 1, forceDisabled: true, javaMajor: 17, fingerprint: "reviewed",
              report: { errorCount: 1, warningCount: 0, unknownCount: 0, issues: [{ modName: "Sample", message: "旧版依赖不兼容" }] } };
          case "list_loader_versions": return args.kind === "quilt"
            ? [{ version: "0.30.2", gameVersion: args.minecraftVersion, stable: true, recommended: true }]
            : [{ version: "21.1.268", gameVersion: "1.21.1" }];
          case "create_game_instance":
            if (args.migration) {
              window.runtimeChange = args;
              return { ...instance, ...args.request, id: "migrated", gameRoot: "separate" };
            }
            window.tempRequest = args.request;
            return { ...instance, ...args.request, id: "temp-id", gameRoot: "isolated" };
          case "switch_instance": return instance;
          case "get_instances": return { activeId: instance.id, installRoot: "test", instances: [instance, failedInstance] };
          case "world_info":
            return { name: "小屋 🌱", version: "1.20.1", mode: 1, lastPlayed: 1700000000000, hardcore: false };
          case "instance_library":
            return { warnings: [], worlds: ["苔藓 小屋"], invalid: 0, automatic: false, backups: ["first", "second"].map((id, index) => ({
              id, kind: "snapshot", packFiles: index === 0, reason: "manual", created: 1700000000000 - index * 10000, bytes: 1024, reused: 512,
              preferences: { memoryMode: "manual", memoryMb: 6144, windowSize: "1600×900" },
            })) };
          case "preview_snapshot":
            return { token: args.compare ? null : "current-stamp", launch: ["窗口大小 · 默认 → 1600×900"], groups: [
              { part: "mods", add: 1, change: 0, remove: 0, examples: ["补回 · mods/example.jar"], fields: [] },
              ...args.compare ? [] : [{ part: "pack", add: 0, change: 1, remove: 1, examples: ["替换 · patchouli_books/demo/book.json"], fields: [] }],
              { part: "graphics", add: 0, change: 1, remove: 0, examples: ["替换 · options.txt"], fields: ["渲染距离 · 12 → 8"] },
            ] };
          case "plugin:dialog|open":
            if (args.options.title === "导入单个世界") return "C:/Test/新世界.zip";
            return null;
          case "plugin:dialog|save":
            if (args.options.title === "导出世界到新 ZIP 文件") return "C:/Test/export.zip";
            return null;
          case "manage_instance_files":
            window.restoreRequest = args;
            return "已从测试快照恢复";
          case "install_instance":
            window.retried = args.instanceId;
            return Object.assign(failedInstance, { installState: "ready", installedVersionId: instance.installedVersionId });
          case "get_account_status": return { configured: false, profile: null };
          case "get_system_memory":
            window.memoryReads = (window.memoryReads || 0) + 1;
            return { installedMb: 16384, totalMb: 16384, availableMb: 9000 };
          case "list_server_accounts": return { accounts: [], activeCliUrl: null };
          case "get_game_source": return "auto";
          case "get_minecraft_version_java_major": return 17;
          case "get_java_match": return { found: true };
          case "search_content":
            return args.query.kind === "modpack" ? [{ id: "123", title: args.query.platform + " demo", description: "Sample", downloads: 1, slug: "demo", restricted: false }] : [];
          case "content_versions":
            return { more: !args.query.offset, versions: [{ id: args.query.offset ? "445" : "446", name: args.query.offset ? "Sample 1.0" : "Sample 2.0", filename: "demo.zip", channel: "正式版", date: "2026-01-01", size: 2024, compatibility: "1.20.1, Forge" }] };
          case "download_content":
            window.packDownload = args.query;
            return { pack: "C:/test/demo.zip" };
          case "inspect_pack_file":
            return { path: args.path, name: "Sample", fileName: "demo.zip", format: "curseforge", version: "1.0", gameVersion: "1.20.1",
              loader: { kind: "forge", version: "47.4.22" }, server: null, autoJoin: false, recommendedMemoryMb: 7000,
              fileCount: 1, clientFileCount: 1, hashedFileCount: 1, totalDownloadBytes: 2024, overrideCount: 1, downloadHosts: [],
              packageCount: 2, embeddedFileCount: 0, embeddedBytes: 0, content: [], installSupported: true, confidence: 100, missing: [], warnings: [] };
          case "install_pack_instance": {
            window.packRequest = args.request;
            window.pendingPack = { ...task, id: "p1", kind: "pack-install", phase: "waiting-pack-files", status: "running", startedAtMs: Date.now(),
              runtimeSteps: ["inspect","resolve","compare","download","extract","verify","commit"].map((s,i) => ({
                id: "pack-" + s, status: i === 0 ? "completed" : i === 1 ? "running" : "pending", elapsedMs: 0
              })),
              pendingFiles: [1, 2].map(id => ({ name: "file" + id + ".jar", size: 123, mismatch: id === 1, page: "https://www.curseforge.com/minecraft/mc-mods/demo/files/" + id })) };
            events["launcher://task"]({ payload: window.pendingPack });
            await new Promise(resolve => { window.resumePack = resolve; });
            events["launcher://task"]({ payload: { ...window.pendingPack, status: "completed", phase: "completed", finishedAtMs: Date.now(), pendingFiles: [],
              runtimeSteps: window.pendingPack.runtimeSteps.map(s => ({ ...s, status: "completed", elapsedMs: 58 })),
              recovery: { cachedFiles: 17, switches: 0, resumedBytes: 0, repairedFiles: 0 } } });
            window.pendingPack = null;
            return { ...instance, ...args.request, id: "pack-id" };
          }
          case "list_tasks": return window.pendingPack ? [window.pendingPack] : [];
          case "list_instance_mod_counts": return [];
          case "get_instance_preferences": return {};
          case "change_distance_trial":
            window.trialRequest = args;
            return;
          case "performance_overview": {
            const sample = { gpu: window.gpu || "Test RTX 4070", distance: 10, intervalMs: 10000,
              fps: 60, low: 32, heapMb: 3000, maxHeapMb: 4096, gcMs: 20, entities: 40, chunks: 99 };
            const summary = { windows: 9, activeMs: 90000, fps: 55, low: 25, p99: 38, stalls: 3,
              worstMs: 198, worstAt: 3, worstChunks: 123, worstEntities: 42, gcMs: 1030,
              peakHeap: 3850, pressure: 0, slow: 4, cpuHot: 1, gpuHot: 2, cpuWindows: 9,
              gpuWindows: 5, chunkSpikes: 0, reductions: 1, recoveries: 0, titleMs: 31500, mods: ["test@2"] };
            const run = { endedAt: 1700200000, duration: 130, heapLimit: 4096, cpuSeconds: 199, peakMb: 5800,
              sample: { ...sample, summary }, adaptive: true };
            return { plan: null, token: "demo", values: Array(6).fill(null), gpus: [sample.gpu],
              cpu: "Test", threads: 8, available: 9000, total: 16384, mods: 30, last: run,
              cards: [{ name: "Test GPU", dedicated: 6144, shared: 8192 }],
              displays: [{ width: 1920, height: 1080, hz: 120, primary: true }],
              experiment: { state: window.trialRequest?.proposal ? "testing" : "ready",
                proposal: window.trialRequest?.proposal ? undefined : "test-key",
                original: 12, cap: 10, base: { low: 21 }, count: 0 },
              history: [run, { ...run, endedAt: 1700100000, sample: { ...sample,
                summary: { ...summary, mods: ["test@1"], fps: 40 } } },
                { ...run, endedAt: 1700000000, sample }, { ...run, endedAt: 1699990000, sample: null }] };
          }
          case "list_instance_mods": return { mods: window.testMods ?? [], warnings: [] };
          case "analyze_instance_mods": return { issues: [] };
          case "list_modrinth_project_versions": return [{ id: args.projectId === "5XsC9NVt" ? "BBs14dQP" : "jWmuRsaI",
            projectId: args.projectId, gameVersions: ["1.21.1"], loaders: ["neoforge"], versionType: "alpha",
            versionNumber: "test-alpha", files: [{ primary: true, size: 555 }] }];
          case "plan_mod_batch": window.plan = args.items; throw Error("模拟冲突，停止安装");
          case "install_mod_batch": window.installRequested = true; throw Error("unexpected install");
          default: return null;
        }
      },
    };
    window.launchNumber = 0;
    window.exitGame = success => events["launcher://exited"]({ payload: {
      instanceId: instance.id, instanceName: instance.name, pid: 2000, startedAt: window.launchNumber,
      success, code: success ? 0 : 1, crash: success ? null : {
        title: "模拟崩溃", cause: "from mod first", advice: "检查模组", evidence: ["first.jar"], source: "test"
      }
    } });
    const task = { id: "a1", kind: "java-install", phase: "download", completedSteps: 1, totalSteps: 2,
      completedBytes: 7, totalBytes: 12, speedBps: 10, startedAtMs: Date.now() };
    window.emitTask = failed => events["launcher://task"]({ payload: {
      ...task, status: failed ? "failed" : "running", finishedAtMs: failed ? Date.now() : null,
      error: failed ? { code: "network", message: "模拟网络失败" } : null,
    } });
    window.emitInstall = (id, status, instanceId = failedInstance.id) => events["launcher://task"]({ payload: {
      ...task, id, instanceId, kind: "game-install", status, startedAtMs: Date.now(), finishedAtMs: Date.now(),
      runtimeSteps: [
        { id: "detect", status: "completed", elapsedMs: 8 },
        { id: "metadata", status: "completed", elapsedMs: 320 },
        { id: "base", status, elapsedMs: 1250 },
        { id: "loader", status: status === "failed" ? "skipped" : "completed", elapsedMs: 0 },
      ],
      recovery: { switches: 1, resumedBytes: 262144, repairedFiles: 2 },
      error: status === "failed" ? { code: "network", message: "依赖下载超时" } : null,
    } });
  });
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Performance.enable");
  const metrics = async () => Object.fromEntries((await cdp.send("Performance.getMetrics")).metrics.map(m => [m.name, m.value]));
  await page.goto(origin);
  await page.waitForSelector(".app-shell:not(.app-booting)");
  const readyMs = Math.round(await page.evaluate(() => performance.now()));
  const click = name => page.getByRole("button", { name, exact: true }).last().click();
  if (launchOptions) {
    await page.setViewportSize({ width: 760, height: 520 });
    await click("设置");
    await click("运行环境");
    await click("检测本机 Java");
    await page.getByLabel("可用运行时").waitFor();
    assert.ok(await page.locator('option[value="old"]').isDisabled());
    await page.getByLabel("可用运行时").selectOption("current");
    await click("固定此 Java");
    await page.getByText("固定使用 C:/Test/21/java.exe").waitFor();
    assert.equal(await page.evaluate(() => window.javaSelection.runtimeId), "current");
    await click("恢复自动匹配");
    await page.getByText("随游戏版本自动匹配", { exact: true }).waitFor();
    assert.equal(await page.evaluate(() => window.javaSelection.runtimeId), null);
    await click("游戏偏好");
    await page.getByLabel("启动窗口").selectOption("custom");
    await page.getByLabel("宽度", { exact: true }).fill("1366");
    await page.getByLabel("高度", { exact: true }).fill("768");
    await page.getByLabel("全屏启动").selectOption("true");
    await page.getByLabel("游戏进程优先级").selectOption("belowNormal");
    await click("首页");
    await click("实例管理");
    await click("游戏偏好");
    await page.getByLabel("启动窗口").selectOption("custom");
    await page.getByLabel("宽度", { exact: true }).fill("10");
    await page.getByText(/当前尺寸无效/).waitFor();
    assert.ok(await page.getByRole("button", { name: /请检查游戏偏好/ }).isDisabled());
    await click("运行内存");
    await click("游戏偏好");
    await page.getByLabel("宽度", { exact: true }).fill("1536");
    await page.getByLabel("高度", { exact: true }).fill("864");
    await page.getByLabel("全屏启动").selectOption("false");
    await page.getByLabel("游戏启动后", { exact: true }).selectOption("trayAndRestore");
    assert.ok(await page.locator(".instance-content").evaluate(el => el.scrollWidth <= el.clientWidth + 2));
    await click("保存设置");
    await page.getByText("设置已保存", { exact: true }).waitFor();
    await page.keyboard.press("Escape");
    await click("实例列表");
    await click("创建实例");
    const category = page.getByLabel("版本类别");
    for (const [type, expected] of [["old_beta","b1.8.1"], ["old_alpha","a1.2.6"], ["installed","1.21.1"]]) {
      await category.selectOption(type);
      await page.locator(".version-option").getByText(expected, { exact: true }).waitFor();
      assert.equal(await page.locator(".version-option").count(), 1);
    }
    await category.selectOption("snapshot");
    for (let n = 0; n < 2; n++) await page.getByRole("button", {name: /加载更多版本/}).click();
    assert.equal(await page.locator(".version-option").count(), 242);
    await category.selectOption("release");
    await page.locator(".version-option").first().click();
    await page.locator(".instance-tile").filter({hasText: "Quilt"}).click();
    await page.getByText("0.30.2", { exact: true }).first().click();
    await page.locator('.instance-tile[data-selected="true"]').filter({hasText:"Quilt"}).waitFor();
    await page.keyboard.press("Escape");
    await page.getByRole("button", { name: "实例维护", exact: true }).first().click();
    await page.locator(".world-details summary").click();
    await page.getByText("小屋 🌱", { exact: true }).waitFor();
    await page.getByText(/与存档版本不同/).waitFor();
    await page.locator(".world-row").getByText("复制", { exact: true }).click();
    await page.getByLabel("新存档目录名").fill("苔藓 小屋");
    assert.ok(await page.getByRole("button", { name: "确认复制" }).isDisabled());
    await page.getByLabel("新存档目录名").fill("存档副本");
    await click("确认复制");
    await page.waitForFunction(() => window.restoreRequest?.operation?.type === "duplicateWorld");
    assert.deepEqual(await page.evaluate(() => window.restoreRequest.operation),
      { type: "duplicateWorld", name: "存档副本", world: "苔藓 小屋" });
    await click("导入世界 ZIP");
    await click("确认导入");
    await page.waitForFunction(() => window.restoreRequest.operation.type === "importWorld");
    assert.equal(await page.evaluate(() => window.restoreRequest.operation.name), "新世界");
    await click("导出 ZIP");
    await page.waitForFunction(() => window.restoreRequest.operation.type === "exportWorld");
    assert.equal(await page.evaluate(() => window.restoreRequest.operation.path), "C:/Test/export.zip");
    await click("启动并进入");
    await click("仍然启动一次");
    await page.waitForFunction(() => window.launchNumber === 1);
    const request = await page.evaluate(() => window.launched);
    assert.equal(request.instanceId, "test");
    assert.equal(request.launcherVisibility, "trayAndRestore");
    assert.equal(request.world, "苔藓 小屋");
    assert.equal(request.server, null);
    assert.equal(request.friendRoomId, undefined);
    assert.deepEqual([request.width, request.height, request.fullscreen, request.priority],
      [1536, 864, false, "belowNormal"]);
    await page.close();
    console.log("PASS launch settings and singleplayer IPC simulation");
    return;
  }
  if (!benchmark) {
    const header = page.locator(".app-header");
    assert.equal(await header.getAttribute("data-tauri-drag-region"), "deep");
    assert.equal(await page.locator(".window-controls").getAttribute("data-tauri-drag-region"), "false");
    for (const [width, height] of [[760, 520], [886, 640], [931, 640], [997, 640], [1160, 760], [1440, 960], [900, 640]]) {
      await page.setViewportSize({ width, height });
      const strip = await page.locator(".window-drag-strip").boundingBox();
      const controls = await page.locator(".window-controls").boundingBox();
      assert.ok(strip.width >= 64 && strip.y === 0 && strip.height === 44, JSON.stringify(strip));
      assert.equal(controls.height, strip.height);
      assert.equal(controls.x + controls.width, width);
      const crowded = await header.evaluate(el => {
        const name = el.querySelector(".player-name");
        const original = name.textContent;
        const progress = document.createElement("span");
        progress.className = "nav-progress";
        progress.textContent = "100%";
        el.querySelector('button[aria-label="下载与任务"]').append(progress);
        name.textContent = "LongPlayerName16";
        const controls = el.querySelector(".window-controls").getBoundingClientRect();
        const account = el.querySelector(".account-link").getBoundingClientRect();
        progress.remove();
        name.textContent = original;
        return controls.right === innerWidth && account.right <= controls.left;
      });
      assert.ok(crowded, `window controls overflow at ${width}px`);
      assert.equal(await header.evaluate(el => {
        const drag = el.querySelector(".window-drag-strip");
        const area = drag.getBoundingClientRect();
        if (el.scrollWidth > innerWidth || el.offsetHeight !== area.height) return false;
        for (let x = Math.ceil(area.left) + 1; x < area.right - 1; x += 8) {
          for (const y of [1, area.height / 2, area.height - 1]) if (document.elementFromPoint(x, y) !== drag) return false;
        }
        return [...el.querySelectorAll("button")].every(button => {
          const rect = button.getBoundingClientRect();
          return rect.y + rect.height / 2 === area.height / 2 &&
            document.elementFromPoint(rect.x + rect.width / 2, area.height / 2)?.closest("button") === button;
        });
      }), true);
    }
    if (process.env.MOSS_CAPTION_FIXTURE) {
      const markup = await header.evaluate(el => {
        const copy = el.cloneNode(true);
        copy.querySelectorAll("img").forEach(img => img.removeAttribute("src"));
        const rect = el.querySelector(".window-drag-strip").getBoundingClientRect();
        const buttons = [...el.querySelectorAll("button")].map(button => {
          const r = button.getBoundingClientRect();
          return [Math.round(r.x + r.width / 2), Math.round(r.y + r.height / 2)];
        });
        return JSON.stringify({ header: copy.outerHTML, buttons,
          drag: [Math.ceil(rect.left) + 8, Math.floor(rect.right) - 8, rect.height] });
      });
      const fs = await import("node:fs/promises");
      await fs.writeFile(process.env.MOSS_CAPTION_FIXTURE, markup, {flag: "wx"});
    }
    // Run the actual locked Tauri event handler when available on the build machine.
    if (process.env.MOSS_TAURI_DRAG_SCRIPT) {
      const script = await import("node:fs/promises").then(fs => fs.readFile(process.env.MOSS_TAURI_DRAG_SCRIPT, "utf8"));
      await page.evaluate(source => (0, eval)(source), script.replaceAll("__TEMPLATE_os_name__", '"windows"'));
      await page.locator(".window-drag-strip").dblclick();
      await page.locator(".nav-item svg").first().dispatchEvent("mousedown", {button:0, detail:1});
      await page.locator(".window-control svg").first().dispatchEvent("mousedown", {button:0, detail:1});
      await page.locator(".window-drag-strip").click({button:"right"});
      assert.deepEqual(await page.evaluate(() => window.windowCommands),
        ["plugin:window|start_dragging", "plugin:window|internal_toggle_maximize"]);
    }
  }
  if (benchmark) {
    await page.waitForTimeout(800);
    const idle = await metrics();
    await page.waitForTimeout(5000);
    const end = await metrics();
    await page.evaluate(() => {
      window.testMods = Array.from({ length: 1000 }, (_, n) => ({
        name: "Synthetic " + n, modId: "test" + n, size: 500, enabled: true,
        fileName: n + ".jar", relativePath: "mods/" + n + ".jar", authors: ["Mock"], source: "local",
      }));
    });
    // Time from the actual click to the rendered first page, excluding locator retries.
    await page.evaluate(() => {
      document.addEventListener("click", () => {
        const start = performance.now();
        const check = () => {
          if (document.querySelectorAll(".mods-list .mod-row").length === 50) {
            window.listOpenMs = Math.round(performance.now() - start);
          } else requestAnimationFrame(check);
        };
        requestAnimationFrame(check);
      }, { capture: true, once: true });
    });
    await click("模组管理");
    const rows = page.locator(".mods-list .mod-row");
    await rows.nth(49).waitFor();
    await page.waitForFunction(() => window.listOpenMs !== undefined);
    const openMs = await page.evaluate(() => window.listOpenMs);
    assert.equal(await rows.count(), 50);
    const list = await metrics();
    await click("下一页");
    await rows.first().getByText("Synthetic 50", { exact: true }).waitFor();
    const search = performance.now();
    await page.getByLabel("搜索已安装模组").fill("test999");
    await rows.first().getByText("Synthetic 999", { exact: true }).waitFor();
    assert.equal(await rows.count(), 1);
    const searchMs = Math.round(performance.now() - search);
    console.log(JSON.stringify({ readyMs, idleTaskMs: Math.round(1000 * (end.TaskDuration - idle.TaskDuration)),
      idleHeapMiB: +(end.JSHeapUsedSize / 1048576).toFixed(1), openMs, searchMs, listNodes: list.Nodes }));
    await page.close();
    return;
  }
  await click("启动游戏");
  await page.getByText("启动前检查", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.launchNumber), 0);
  await click("二分排查");
  await page.setViewportSize({ width: 760, height: 520 });
  const query = page.getByRole("searchbox", { name: "筛选排查模组" });
  await query.fill("api");
  assert.equal(await page.locator(".diagnosis-files label").count(), 1);
  await query.fill("");
  assert.equal(await page.locator(".modal-body").evaluate(el => el.scrollWidth > el.clientWidth + 2), false);
  await page.getByText("未发现新增的阻断项。").waitFor();
  await page.getByRole("checkbox", { name: /api.jar/ }).check();
  await page.getByText("缺少前置 api").waitFor();
  assert.ok(await page.getByRole("button", { name: "启动排查副本" }).isDisabled());
  await click("恢复所需前置");
  await click("启动排查副本");
  await page.waitForFunction(() => window.launchNumber === 1);
  assert.deepEqual(await page.evaluate(() => window.launched.modSelection),
    { key: "mod-key", disabled: ["mods/first.jar", "mods/second.jar"] });
  assert.equal(await page.evaluate(() => window.launched.server), null);
  await page.evaluate(() => window.exitGame(true));
  await click("没有重现");
  await page.getByText(/第 2 轮 · 候选 2 项/).waitFor();
  await click("启动排查副本");
  await page.waitForFunction(() => window.launchNumber === 2);
  await page.evaluate(() => window.exitGame(false));
  await click("仍然重现");
  await page.getByText("已缩小到一个候选").waitFor();
  await click("撤销上一轮");
  await click("全部恢复");
  assert.equal(await page.locator(".diagnosis-files input:checked").count(), 0);
  await click("结束排查");
  await page.setViewportSize({ width: 900, height: 640 });
  await click("启动游戏");
  await click("仍然启动一次");
  await page.waitForFunction(() => window.launchNumber === 3);
  assert.equal(await page.evaluate(() => window.launched.modSelection.disabled), undefined);
  await page.evaluate(() => window.exitGame(false));
  await click("排查模组");
  await page.getByText(/日志提及/).first().waitFor();
  await page.keyboard.press("Escape");
  await page.evaluate(() => { window.clean = true; });
  await click("启动游戏");
  await page.waitForFunction(() => window.launchNumber === 4);
  await page.locator(".compact-game").waitFor();
  const reads = await page.evaluate(() => window.memoryReads);
  await page.waitForTimeout(5200);
  assert.equal(await page.evaluate(() => window.memoryReads), reads);
  await click("展开完整首页");
  await page.locator(".compact-game").waitFor({ state: "hidden" });
  await page.evaluate(() => window.exitGame(true));
  await page.waitForFunction(previous => window.memoryReads > previous, reads);
  await click("下载与任务");
  await click("模组诊断");
  await page.getByText("静态检查未发现明显冲突").waitFor();
  await page.keyboard.press("Escape");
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
  await page.getByText("待恢复的安装", { exact: true }).waitFor();
  await page.getByRole("button", { name: "继续安装", exact: true }).waitFor();
  await page.getByRole("tab", { name: "失败/取消", selected: true }).waitFor();
  await page.getByText(/模拟网络失败/).first().waitFor();
  await page.evaluate(() => window.emitInstall("missing", "failed", "deleted"));
  assert.equal(await page.getByRole("button", { name: "重试安装" }).count(), 0);
  await page.evaluate(() => window.emitInstall("b1", "failed"));
  await page.getByText("安装游戏 · 另一个实例", { exact: true }).waitFor();
  const steps = page.locator(".task-history-item").filter({ hasText: "安装游戏 · 另一个实例" }).locator(".runtime-steps");
  await steps.locator("summary").filter({ hasText: "原版文件失败" }).click();
  await steps.getByText("已跳过", { exact: true }).waitFor();
  await steps.getByText("1.3 秒", { exact: true }).waitFor();
  await page.getByText("待恢复的安装", { exact: true }).waitFor({ state: "hidden" });
  await page.getByText("自动换源 1 次 · 续传节省 256 KiB · 已修复 2 个文件").first().waitFor();
  await click("下载设置");
  await page.locator('.settings-nav [aria-current=true][aria-label="下载设置"]').waitFor();
  await click("下载与任务");
  await click("重试安装");
  await page.waitForFunction(() => window.retried === "retry-target");
  await page.evaluate(() => window.emitInstall("b2", "completed"));
  await page.getByText(/已有更新的安装任务/).waitFor();
  assert.equal(await page.getByRole("button", { name: "重试安装" }).count(), 0);
  await click("检查 Java 环境");
  await page.locator('.settings-nav [aria-current=true][aria-label="运行环境"]').waitFor();
  await click("首页");
  await click("实例管理");
  await click("性能优化");
  await page.getByText("显卡、显示器与上次负载").click();
  await page.getByText(/主屏 · 1920 × 1080 · 120 Hz/).waitFor();
  await click("开始视距试验");
  await click("撤销视距限制");
  await page.waitForFunction(() => window.trialRequest?.proposal === null);
  await click("游戏报告");
  await page.getByText(/最长一帧 198/).waitFor();
  await page.getByText("+15.0", { exact: true }).waitFor();
  await page.locator(".report-changes summary").click();
  await page.getByText(/新增或升级 · test@2/).waitFor();
  const record = page.locator(".report-picker select").first();
  await record.selectOption("2");
  await page.getByText(/旧版报告/).waitFor();
  await record.selectOption("3");
  await page.getByText(/本次只有进程统计/).waitFor();
  await click("超分与插帧");
  const generate = page.getByRole("checkbox", { name: /同时安装 Wisteria/ });
  await generate.check();
  await click("检查超分与插帧安装计划");
  await page.getByText(/模拟冲突，停止安装/).first().waitFor();
  assert.deepEqual(await page.evaluate(() => window.plan.map(p => [p.versionId, p.includeAlpha])),
    [["jWmuRsaI", true], ["BBs14dQP", true]]);
  assert.equal(await page.evaluate(() => !!window.installRequested), false);
  await page.keyboard.press("Escape");
  await page.evaluate(() => { window.testMods = [{ modId: "wisteria", enabled: false, fileName: "wisteria.jar" }]; });
  await click("检查超分与插帧安装计划");
  await page.getByText(/不会自动覆盖/).waitFor();
  await page.keyboard.press("Escape");
  await page.evaluate(() => { window.gpu = "Radeon RX 7800 XT"; });
  await click("实例管理");
  await click("超分与插帧");
  await generate.waitFor();
  assert.ok(await generate.isDisabled());
  await page.keyboard.press("Escape");
  await click("实例列表");
  await page.getByRole("button", { name: "实例维护", exact: true }).first().click();
  await click("快照与回退");
  const preview = () => page.getByRole("button", { name: "比较与恢复", exact: true }).first().click();
  await preview();
  await page.getByText(/模组 · 补回 1/).click();
  await page.getByText("补回 · mods/example.jar").waitFor();
  await page.getByText(/其他整合包文件 · 补回 0/).click();
  await page.getByText("替换 · patchouli_books/demo/book.json").waitFor();
  await page.getByLabel("恢复范围").selectOption("pack");
  await page.getByRole("button", { name: "确认恢复其他整合包文件" }).waitFor();
  await page.getByLabel("对比基准").selectOption("second");
  await page.getByText(/对比基准是旧版快照/).waitFor();
  await page.getByText(/正在比较两份快照/).waitFor();
  assert.equal(await page.getByLabel("恢复范围").count(), 0);
  await page.getByLabel("对比基准").selectOption("");
  await page.getByLabel("恢复范围").selectOption("graphics");
  await click("确认恢复画质六项");
  await page.getByText("已从测试快照恢复").waitFor();
  const request = await page.evaluate(() => window.restoreRequest);
  assert.equal(request.operation.selection.token, "current-stamp");
  assert.equal(request.operation.selection.part, "graphics");
  assert.equal(request.operation.id, "first");
  await preview();
  await page.getByLabel("恢复范围").selectOption("launch");
  await click("确认恢复启动偏好");
  await page.waitForFunction(() => {
    const id = window.restoreRequest.instanceId;
    return JSON.parse(localStorage.getItem("mossbridge-instance-preferences:" + id) || "{}").memoryMb === 6144;
  });
  await page.keyboard.press("Escape");
  await click("好友联机");
  const code = page.locator(".friends input[placeholder^='U/']");
  await code.fill("MOSS-A-1-synthetic");
  await page.getByText(/备用线路需手动核对/).waitFor();
  await click("连接并加入游戏");
  await page.getByText(/模组差异 · 缺少 0 个 · 额外 1 个/).waitFor();
  assert.equal(await page.evaluate(() => window.launchNumber), 4);
  await click("创建临时联机实例");
  await page.getByText(/临时实例 · 临时联机/).waitFor();
  const temp = await page.evaluate(() => window.tempRequest);
  assert.equal(temp.isolation, "modded");
  assert.equal(temp.loader.version, "21.1.268");
  assert.equal(temp.server, "");
  await page.getByText(/世界响应 39 ms/).waitFor();
  await click("记住「Alex」与当前实例");
  assert.equal(await page.evaluate(() => JSON.stringify(localStorage).includes("MOSS-A-1-synthetic")), false);
  await page.evaluate(() => {
    window.mockRoom = { ...window.mockRoom, phase: "ended", message: "连接中断", address: null, members: [] };
  });
  await click("重新连接");
  await page.waitForFunction(() => window.roomStarted === 2);
  await page.getByText(/请手动核对环境并加入/).waitFor();
  await page.getByText(/该邀请码没有提供模组清单/).waitFor();
  assert.equal(await page.evaluate(() => window.launchNumber), 4);
  await click("退出房间");
  await page.getByText("常用好友", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.leftSession), 2);
  await click("移除");
  await page.getByText("常用好友", { exact: true }).waitFor({ state: "hidden" });
  await click("实例列表");
  await click("创建实例");
  await page.getByRole("tab", { name: /导入整合包/ }).click();
  await click("在线整合包");
  await page.getByText("modrinth demo", { exact: true }).waitFor();
  await page.getByLabel("整合包平台").selectOption("curseforge");
  await page.getByText("curseforge demo", { exact: true }).click();
  await page.getByText("1.20.1, Forge", { exact: true }).waitFor();
  await click("下一页");
  await page.getByText("Sample 1.0", { exact: true }).waitFor();
  await page.getByText("下载预览", { exact: true }).click();
  await page.getByText("Java 17 已匹配", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.packDownload.version), "445");
  assert.equal(await page.evaluate(() => window.packDownload.offset), 24);
  assert.equal(await page.evaluate(() => window.packRequest), undefined);
  await page.getByRole("checkbox", { name: /此实例使用 7000 MB/ }).check();
  await click("创建并安装");
  const modal = page.getByRole("dialog").last();
  await modal.getByText("等待补齐 2 个文件", { exact: true }).waitFor();
  await modal.getByText(/同名文件未通过校验/).waitFor();
  assert.equal(await modal.getByText(/官方文件页/).count(), 2);
  assert.equal(await page.evaluate(() => window.packRequest.memoryMb), 7000);
  assert.equal(await page.evaluate(() => window.packRequest.packPath), "C:/test/demo.zip");
  await page.evaluate(() => window.resumePack());
  await page.getByRole("button", { name: "取消新建实例" }).waitFor({state:"hidden"});
  assert.equal(await page.evaluate(() => JSON.parse(localStorage.getItem("mossbridge-instance-preferences:pack-id")).memoryMb), 7000);
  await click("下载与任务");
  await page.getByRole("tab", { name: "全部", exact: true }).first().click();
  const packHistory = page.locator(".task-history-item").filter({ hasText: "复用校验 17 个文件" });
  await packHistory.locator("summary").filter({hasText:"安装步骤 7/7"}).click();
  await packHistory.getByText("解析文件引用", {exact:true}).waitFor();
  await packHistory.getByText("提交整合包", {exact:true}).waitFor();
  await click("实例列表");
  await page.setViewportSize({width:760,height:520});
  const more = page.locator('button[aria-controls="more-test"]');
  if (await more.getAttribute("aria-expanded") !== "true") await more.click();
  await click("切换版本与加载器");
  const dialog = page.getByRole("dialog").last();
  await dialog.getByLabel("加载器版本", {exact:true}).locator("option").filter({ hasText:"21.1.268" }).waitFor({state:"attached"});
  assert.equal(await dialog.getByRole("button",{name:"检查兼容性"}).isDisabled(),true);
  await dialog.getByLabel("目标加载器").selectOption("vanilla");
  await dialog.getByLabel("目标 Minecraft 版本").selectOption("1.20.1");
  await dialog.getByLabel("配置文件", {exact:true}).check();
  assert.ok(await dialog.evaluate(element => element.scrollWidth <= element.clientWidth + 1));
  await click("检查兼容性");
  await dialog.getByText("模组将在副本中全部禁用").waitFor();
  assert.equal(await page.evaluate(() => window.runtimeChange),undefined);
  await click("返回修改");
  await dialog.getByLabel("新实例名称").fill("1.20.1 测试副本");
  await click("检查兼容性");
  await click("安装副本并切换");
  await page.waitForFunction(() => !!window.runtimeChange);
  const change = await page.evaluate(() => window.runtimeChange);
  assert.deepEqual(change.migration.selection,{sourceId:"test",game:"1.20.1",loader:null,mods:true,config:true,resources:false});
  assert.equal(change.migration.disableMods,true);
  assert.equal(change.migration.fingerprint,"reviewed");
  assert.equal(change.request.isolation,"modded");
  assert.equal(change.request.autoJoin,false);
  assert.equal(change.request.name,"1.20.1 测试副本");
  await page.getByRole("dialog").waitFor({state:"hidden"});
  assert.deepEqual(await page.evaluate(() => JSON.parse(localStorage.getItem("mossbridge-instance-preferences:migrated"))),
    { memoryMode:"manual",memoryMb:6144 });
  await page.close();
  console.log("PASS desktop IPC simulation");
}

try {
  if (process.argv.includes("--launch-options")) {
    await checkDesktopEvents(false, true);
  } else if (process.argv.includes("--bench")) {
    for (let i = 0; i < 3; i++) await checkDesktopEvents(true);
  } else {
    await check(760, 520, true);
    await check(1160, 760, false);
    await checkDesktopEvents(false, true);
    await checkDesktopEvents();
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
