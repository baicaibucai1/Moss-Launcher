import { test } from "node:test";
import assert from "node:assert/strict";
import {
  guestConfirmation, guestEligibility, guestError, guestRequests, guestStatus,
} from "../../src/lib/guestSession.ts";

const origin = "https://hub.example:8443";
const serverId = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const trusted = { origin, serverId };
const server = {
  serverId, gameAddress: "play.example:25565", capabilities: ["sessions"],
  admission: { offline: "open", official: "open" },
};

test("discovery alone and official-only admission never offer guest login", () => {
  assert.equal(guestEligibility(origin, { ...server, capabilities: [] }, trusted), "服务器尚未开放 V2 玩家会话");
  assert.ok(guestEligibility(origin, { ...server, admission: undefined }, trusted));
  for (const offline of ["invite", "allowlist", "disabled"]) {
    assert.ok(guestEligibility(origin, { ...server, admission: { offline, official: "open" } }, trusted));
  }
  assert.equal(guestEligibility(origin, server, trusted), null);
});

test("the entire saved HTTPS pair must match before offering login", () => {
  assert.ok(guestEligibility(origin, server));
  assert.ok(guestEligibility(null, server, trusted));
  assert.ok(guestEligibility(origin, server, { ...trusted, serverId: serverId.slice(0, -1) + "1" }));
  assert.ok(guestEligibility("https://hub.example", server, trusted));
  const local = "http://127.0.0.1:8000";
  assert.ok(guestEligibility(local, server, { origin: local, serverId }));
});

test("confirmation includes the exact service, full ID, player and limited purpose", () => {
  const message = guestConfirmation(trusted, "Guest_7");
  for (const text of [origin, serverId, "Guest_7", "短期游客会话", "不会加入游戏、下载或更新文件"]) {
    assert.ok(message.includes(text));
  }
  assert.ok(!message.includes(server.gameAddress));
});

test("duplicate login and late replies cannot update a replacement scope", () => {
  const guard = guestRequests();
  const old = { action: "login", requestId: "old", playerName: "Guest_7" };
  const next = { ...old, requestId: "next" };
  assert.ok(guard.begin(old));
  assert.ok(!guard.begin(next));
  assert.equal(guard.reset(), "old");
  assert.ok(guard.begin(next));
  assert.ok(!guard.finish(old));
  assert.ok(guard.finish(next));
  assert.equal(guard.reset(), null);
  assert.ok(guard.begin({ action: "logout" }));
  assert.equal(guard.reset(), null);
});

test("an automatic status refresh cannot swallow logout or restore a stale login", () => {
  const guard = guestRequests();
  const refresh = { action: "status" };
  const logout = { action: "logout" };
  assert.ok(guard.begin(refresh));
  assert.ok(guard.begin(logout));
  assert.ok(!guard.begin(logout));
  assert.ok(!guard.finish(refresh));
  assert.ok(guard.finish(logout));
});

test("IPC summaries cover expiry and both logout outcomes, errors never echo raw input", () => {
  assert.equal(guestStatus({ status: "signedOut" }), "未登录");
  assert.match(guestStatus({ status: "signingIn" }), /正在登录/);
  assert.match(guestStatus({ status: "signedIn", playerName: "Guest_7", expiresAt: 1800000000 }), /Guest_7 已登录/);
  assert.match(guestStatus({ status: "expired" }), /已到期/);
  assert.match(guestStatus({ status: "signingOut" }), /正在确认/);
  assert.equal(guestStatus({ status: "loggedOut" }), "服务器已注销");
  assert.equal(guestStatus({ status: "logoutUnconfirmed" }), "本机已清除，远端注销未确认");
  assert.equal(guestError("unavailable"), "服务器尚未开放 V2 玩家会话");
  assert.match(guestError("identity"), /身份已变化/);
  for (const reason of ["fictitious-ml-l3-bearer-49d5", new Error("fictitious"), { message: "fictitious" }]) {
    assert.ok(!guestError(reason).includes("fictitious"));
  }
});

// Compile the actual TSX with the project's Vite transform. No WebView or network.
import { readFile } from "node:fs/promises";
import { transformWithOxc } from "vite";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

const panel = await readFile(new URL("../../src/components/GuestSessionPanel.tsx", import.meta.url), "utf8");
const { code } = await transformWithOxc(panel, "GuestSessionPanel.tsx", { jsx: { runtime: "automatic" } });
const moduleUrl = (source) => "data:text/javascript;base64," + Buffer.from(source).toString("base64");
const releasePanel = await readFile(new URL("../../src/components/GuestReleasePreview.tsx", import.meta.url), "utf8");
const releaseCode = (await transformWithOxc(releasePanel, "GuestReleasePreview.tsx", { jsx: { runtime: "automatic" } })).code;
function compile(code) {
  return code
  .replace('"react"', JSON.stringify(import.meta.resolve("react")))
  .replace('"react/jsx-runtime"', JSON.stringify(import.meta.resolve("react/jsx-runtime")))
  .replace('"../lib/guestSession"', JSON.stringify(new URL("../../src/lib/guestSession.ts", import.meta.url).href))
  .replace('"../api"', JSON.stringify(moduleUrl("export function guestPresentation(){throw Error('unexpected read')} export const guestSession=guestPresentation, releaseTargets=guestPresentation, previewGuestRelease=guestPresentation;")))
  .replace('"./Primitives"', JSON.stringify(moduleUrl("export const Notice='section', Field='label';")));
}
const releaseModule = moduleUrl(compile(releaseCode));
const { GuestReleasePreview, Comparison, ReleaseDetails, releaseError, releaseRequests, validChannel } = await import(releaseModule);
const compiled = compile(code).replace('"./GuestReleasePreview"', JSON.stringify(releaseModule));
const { AnnouncementText, visibleText, presentationError, GuestSessionPanel, GuestAnnouncements } = await import(moduleUrl(compiled));

test("only an active login with the presentation grant renders a manual read button", () => {
  const render = (generation, expiresAt) => renderToStaticMarkup(createElement(GuestAnnouncements, {
    source: trusted, generation, expiresAt,
  }));
  const now = Math.floor(Date.now() / 1000);
  assert.equal(render("1", now), "");
  assert.match(render(undefined, now + 60), /未获公告读取权限/);
  assert.doesNotMatch(render(undefined, now + 60), /<button/);
  const initial = render("1", now + 60);
  assert.match(initial, /查看服务器公告/);
  assert.doesNotMatch(initial, /读取公告…|刷新公告|暂无公告/);
});

test("announcement text is escaped and links, scripts, images and Markdown stay inert", () => {
  const content = { displayName: "<img src=x>", announcements: [
    { title: "<script>alert(1)</script>", body: "[open](https://example.invalid/)\n<a href='x'>click</a>", expiresAt: null },
  ] };
  const html = renderToStaticMarkup(createElement(AnnouncementText, { content }));
  assert.ok(html.includes("&lt;img") && html.includes("&lt;script&gt;") && html.includes("&lt;a href="));
  assert.ok(html.includes("[open](https://example.invalid/)"));
  assert.ok(!html.includes("<script") && !html.includes("<img") && !html.includes("<a "));
  assert.ok(html.includes("white-space:pre-wrap"));
});

test("local expiry removes content at the boundary, empty and failed states stay distinct", () => {
  const content = { displayName: "Synthetic", announcements: [{ title: "Title", body: "Body", expiresAt: 123 }] };
  assert.equal(visibleText(content, 122999).announcements.length, 1);
  const empty = visibleText(content, 123000);
  assert.equal(empty.announcements.length, 0);
  assert.match(renderToStaticMarkup(createElement(AnnouncementText, { content: empty })), /暂无公告/);
  assert.match(presentationError("unauthorized"), /无权/);
  assert.match(presentationError("network"), /网络/);
  assert.match(presentationError("invalid"), /格式无效/);
  assert.ok(!presentationError("synthetic-private").includes("synthetic-private"));
  const signedOut = renderToStaticMarkup(createElement(GuestSessionPanel, { source: trusted, allowLogin: true }));
  assert.ok(!signedOut.includes("查看服务器公告"));
});

test("expired announcement credentials require login while denial only removes read access", () => {
  assert.match(presentationError("sessionExpired"), /重新登录/);
  assert.match(presentationError("unauthorized"), /无权读取/);
});

test("release checks require permission, a live session, channel and explicit instance", () => {
  const props = { source: trusted, expiresAt: Math.floor(Date.now()/1000) + 60 };
  const render = (component, extra) => renderToStaticMarkup(createElement(component, { ...props, ...extra }));
  assert.match(render(GuestReleasePreview, {}), /无权预览/);
  assert.equal(render(GuestReleasePreview, { generation: "3", expiresAt: 1 }), "");
  const selected = { generation: "3", target: { id: "local", name: "Demo" }, channel: "stable" };
  assert.match(render(Comparison, { ...selected, target: undefined }), /disabled/);
  assert.match(render(Comparison, { ...selected, channel: "" }), /disabled/);
  const html = render(Comparison, selected);
  assert.match(html, /预览服务器更新/);
  assert.doesNotMatch(html, /disabled|安装|应用更新|下载/);
});

test("release display uses actual counts and inert text, never infers installation or running state", () => {
  const data = { channel: "stable", packVersion: "<script>v2</script>", minecraft: "1.21.1", maintenance: true,
    counts: { added: 501, changed: 2, deleted: 3, conflict: 4, extra: 0, unchanged: 0, userModified: 1 },
    needsReview: true, entriesTruncated: true, entries: [{ change: "conflict", relativePath: "mods/a.jar" }] };
  const html = renderToStaticMarkup(createElement(ReleaseDetails, { data, instanceName: "Demo" }));
  for (const word of ["stable", "维护中", "&lt;script&gt;", "新增 501", "修改 2", "删除 3", "冲突 4", "前 500", "mods/a.jar", "人工核对"]) assert.ok(html.includes(word));
  assert.doesNotMatch(html, /<script|已安装|运行中|<button/);
  assert.match(releaseError("ownership"), /归属/);
  assert.match(releaseError("staleRelease"), /切换版本/);
  assert.match(releaseError("sessionExpired"), /重新登录/);
  assert.match(releaseError("unauthorized"), /无权/);
  assert.doesNotMatch(releaseError("private-detail"), /private-detail/);
});
test("release selection rejects aliases, prevents duplicate checks and discards late results", () => {
  for (const value of ["", "_stable", "-a", "../stable", "Stable", "a.b", "a".repeat(33), "st%61ble", "stable "]) {
    assert.equal(validChannel(value), false);
  }
  for (const value of ["stable", "1_beta-2", "a".repeat(32)]) assert.ok(validChannel(value));
  const requests = releaseRequests();
  const old = requests.begin();
  assert.ok(old);
  assert.equal(requests.begin(), null);
  assert.equal(requests.cancel(), old);
  const current = requests.begin();
  assert.notEqual(current, old);
  assert.equal(requests.finish(old), false);
  assert.equal(requests.begin(), null);
  assert.ok(requests.finish(current));
  assert.equal(requests.finish(current), false);
  assert.equal(requests.cancel(), null);
});