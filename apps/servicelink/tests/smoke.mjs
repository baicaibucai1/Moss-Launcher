// Run against the single offline artifact, never a live Service.
import { readFile } from "node:fs/promises";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { resolve } from "node:path";
const { chromium } = createRequire(import.meta.url)("playwright");
const browser = await chromium.launch({
  headless: true,
  executablePath: process.env.MOSS_TEST_CHROMIUM || undefined,
});
const file = pathToFileURL(resolve("target/servicelink-preview/ServiceLink.html")).href;
try {
  for (const [width, height] of [
    [1120, 740],
    [760, 520],
    [1360, 860],
    [390, 844],
  ]) {
    const page = await browser.newPage({
      viewport: { width, height },
      serviceWorkers: "block",
      reducedMotion: "reduce",
    });
    const errors = [];
    page.setDefaultTimeout(3800);
    page.on("pageerror", (e) => errors.push(e.message));
    page.on("request", (req) => {
      if (req.url() !== file && !req.url().startsWith("data:")) errors.push("External request");
    });
    page.on("popup", () => errors.push("unexpected popup"));
    await page.context().setOffline(true);
    await page.clock.install({ time: new Date("2026-12-29T15:28:06+08:00") });
    await page.goto(file);
    const click = (name) => page.getByRole("button", { name, exact: true }).click();
    const see = async (text) => page.getByText(text, { exact: true }).first().waitFor();
    const layout = async () =>
      assert.deepEqual(
        await page
          .locator("body,aside,main,.content,.card,header,dialog")
          .evaluateAll((ns) =>
            ns.filter((n) => n.scrollWidth > n.clientWidth + 1).map((n) => n.className || n.tagName),
          ),
        [],
      );
    const shot = async (name) => {
      if (width === 1120 && process.env.LINK_SHOTS)
        await page.screenshot({ path: resolve(process.env.LINK_SHOTS, "ServiceLink-" + name + ".png") });
    };
    await see("云杉生存服");
    await page.locator(".hero img").evaluate((i) => i.decode());
    await layout();
    await shot("overview");
    await click("实例详情");
    await see("服务端未提供");
    await layout();
    await page.keyboard.press("Escape");
    await page.clock.fastForward(4000);
    await click("刷新采样");
    await see("已刷新");
    await page.locator(".metric").nth(2).click();
    await page.getByRole("heading", { name: /采样记录/ }).waitFor();
    await layout();
    await page.getByLabel("采样范围").selectOption("12");
    await click("显示更多");
    assert.equal(await page.locator("tbody tr").count(), 12);
    await click("深色模式");
    await page.mouse.move(5, 6);
    await page.getByLabel("采样范围").selectOption("30");
    await page.locator("main").evaluate((el) => el.scrollTo(0, 0));
    await shot("history");
    await click("事件控制台");
    await click("暂停显示");
    await page.getByLabel("搜索事件类型").fill("tick");
    assert.equal(await page.locator(".rows .row").count(), 1);
    await page.getByLabel("事件级别").selectOption("info");
    await click("清除筛选");
    await click("恢复显示");
    await layout();
    await click("任务中心");
    const task = {
      taskId: "drill-" + "a".repeat(32),
      instance: "survival",
      phase: "completed",
      createdAt: 1800000000,
      updatedAt: 1800000010,
      expiresAt: 1800000600,
      reviewedAt: 1800000002,
      decidedAt: 1800000006,
      consumedAt: 1800000010,
      drillOnly: true,
      deployed: false,
      result: "演练完成，未部署",
    };
    const paste = async (raw) => {
      await page.getByLabel("演练状态 JSON").fill(raw);
      await click("查看记录");
    };
    for (const bad of [
      { deployed: true },
      { phase: "approved" },
      { drillOnly: false },
      { consumedAt: null },
      { instance: "invalid name" },
      { unexpected: true },
    ]) {
      await paste(JSON.stringify({ ok: true, data: { ...task, ...bad } }));
      await page.getByRole("alert").waitFor();
      assert.equal(await page.getByLabel("演练状态 JSON").inputValue(), "");
    }
    const sample = process.env.LINK_DRILL_SAMPLE
      ? await readFile(process.env.LINK_DRILL_SAMPLE, "utf8")
      : JSON.stringify({ ok: true, data: task });
    await paste(sample);
    await see("演练完成，未部署");
    if (JSON.parse(sample).journalWarning) await see("服务报告审计日志投递失败。");
    await layout();
    await page.locator("main").evaluate((el) => el.scrollTo(0, 0));
    await shot("drill");
    await click("清除记录");
    await paste(sample);
    await click("设备与权限");
    await click("任务中心");
    assert.equal(await page.locator(".drill dl").count(), 0);
    await page.locator("main .choice").click();
    await see("等待独立审批");
    await click("关闭");
    await click("设备与权限");
    await layout();
    await click("断开连接");
    await click("取消");
    await click("只读样例");
    await see("不可达");
    await see("游戏刻延迟");
    assert.equal(await page.locator(".observationUnits dd").getByText("未提供", { exact: true }).count(), 4);
    await layout();
    await shot("observations");
    await click("零值测试");
    await see("0 / 15");
    await see("0 ms");
    await see("0 B");
    await see("未授权");
    assert.equal(await page.locator(".row").count(), 0);
    await layout();
    await click("偏好设置");
    await page.getByLabel("自动采样").selectOption("0");
    await layout();
    await click("切换实例");
    await page.getByRole("dialog").getByText("白桦创造服").click();
    await see("尚未连接");
    await layout();
    await click("模拟申请连接");
    await click("取消申请");
    await page.clock.fastForward(2500);
    assert.equal(await page.locator(".hero").count(), 0);
    await click("模拟申请连接");
    await page.clock.fastForward(2200);
    await see("白桦创造服");
    await click("采样历史");
    await see("等待下一次采样后显示趋势");
    await click("实例概览");
    await click("刷新采样");
    await click("采样历史");
    await page.locator(".chart.large").waitFor();
    assert.equal(await page.locator("tbody tr").count(), 2);
    await layout();
    await click("切换主机");
    await page.getByRole("dialog").getByText("山谷节点").click();
    await click("模拟申请连接");
    await page.clock.fastForward(2200);
    await see("山谷原版服");
    await click("实例详情");
    await page.clock.fastForward(301000);
    await see("只读会话已到期");
    assert.equal(await page.locator("dialog").count(), 0);
    if (width === 1120) {
      const scenario = async (label) => {
        await click("模拟数据");
        await page.getByRole("dialog").getByText(label).click();
        await click("模拟申请连接");
        await page.clock.fastForward(2400);
      };
      await scenario("主机身份不符");
      await see("主机身份不匹配");
      assert.equal(await page.locator(".metric").count(), 0);
      await scenario("服主拒绝申请");
      await see("服主已拒绝本次申请");
      await scenario("仅允许监控");
      await click("查看事件");
      await see("当前会话仅允许读取监控数据");
      await scenario("更新服务异常");
      await see("已停止");
      await scenario("服主撤销权限");
      await see("山谷原版服");
      await click("任务中心");
      await page.locator("main .choice").click();
      await see("等待独立审批");
      await page.clock.fastForward(6100);
      await see("授权已撤销");
      assert.equal(await page.locator("dialog").count(), 0);
      assert.equal(await page.locator(".row").count(), 0);
      await scenario("正常只读连接");
      await click("设备与权限");
      await click("断开连接");
      await click("确认断开");
      await see("尚未连接");
      await click("任务中心");
      await paste(
        JSON.stringify({
          ok: true,
          data: {
            ...task,
            phase: "awaiting_approval",
            reviewedAt: null,
            decidedAt: null,
            consumedAt: null,
            result: null,
          },
        }),
      );
      await see("待独立审批");
      await click("切换实例");
      await page.keyboard.press("Escape");
      await click("实例概览");
    }
    assert.deepEqual(errors, []);
    console.log(width, height, "offline smoke passed");
    await page.close();
  }
} finally {
  await browser.close();
}
