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
