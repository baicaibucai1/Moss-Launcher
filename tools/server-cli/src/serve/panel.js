"use strict";
const el = id => document.getElementById(id);
const text = (id, value) => { el(id).textContent = value; };
let key = "", busy = false, pending, savedNotice;
const date = time => new Date(time * 1000).toLocaleString("zh-CN");
function create(tag, value) {
  const node = document.createElement(tag);
  if (value != null) node.textContent = value;
  return node;
}
async function api(op) {
  const response = await fetch("/admin", {
    method:"POST", redirect:"error", cache:"no-store",
    headers: { "Content-Type":"application/json", Authorization:"Bearer " + key },
    body:JSON.stringify(op)
  });
  if (response.status === 403) throw Error("密钥或访问地址不正确，请使用启动时显示的本机地址。");
  const data = await response.json();
  if (!response.ok) throw Error(data.error || "操作失败");
  return data;
}
async function run(op) {
  if (busy) return;
  busy = true;
  document.querySelectorAll("button").forEach(b => b.disabled = true);
  text("status", "正在处理…");
  let done = "";
  const scan = ["inventory", "update", "rollback"].includes(op?.action);
  try {
    if (op && op.action !== "inventory") {
      const result = await api(op);
      done = op.action === "verify" ? "已校验 " + result.verifiedLocalFiles + " 个发布文件" : "操作完成";
      if (op.action === "announce") savedNotice = undefined;
    }
    if (scan) {
      text("mods", "正在检查模组文件…");
      drawMods(await api({action:"inventory"}));
    } else {
      draw(await api({action:"overview"}));
    }
    el("key").value = "";
    el("login").hidden = true;
    el("workspace").hidden = false;
    text("status", done);
  } catch (error) {
    if (scan) text("mods", "请重新扫描模组。");
    text("status", (done ? done + "，刷新失败。 " : "") + error.message);
    if (!el("login").hidden) key = "";
  } finally {
    busy = false;
    document.querySelectorAll("button").forEach(b => b.disabled = false);
  }
}
function confirmOp(title, detail, op) {
  pending = op;
  text("question",title);
  text("detail",detail);
  el("stop").checked = false;
  el("stopped").hidden = !op.stopped;
  el("proceed").disabled = !!op.stopped;
  el("confirm").showModal();
}
function row(parent, name, info) {
  const line = create("div");
  line.className = "row item";
  const label = create("div",name);
  label.append(create("small",info));
  line.append(label);
  el(parent).append(line);
  return line;
}
const samples = [];
function drawPerformance(s) {
  text("sample-time", s ? date(s.updatedAt) : "暂无最近 30 秒内的样本");
  text("sample", "");
  text("trend", "");
  if (!s) {
    samples.length = 0;
    text("sample-tip", "可选安装 Moss Performance 到游戏服务端，服务器工作目录应为项目的 server 目录。");
    return;
  }
  text("sample", "TPS " + s.tps.toFixed(1) + " · MSPT " + s.mspt.toFixed(1) + " ms · 堆 " +
    s.heapMb + " / " + s.maxHeapMb + " MiB · 近 " + Math.round(s.intervalMs / 1000) +
    " 秒 GC " + s.gcMs + " ms · 实体 " + (s.detailed === false ? "未采样" : s.entities + (s.truncated ? "+" : "")) +
    " · 区块 " + s.chunks + (s.peakMs == null ? "" : " · 慢刻 " + s.slowTicks + " 次 · 峰值 " + s.peakMs.toFixed(1) + " ms"));
  text("sample-tip", s.detailed ? "采样中实体最多 " + (s.entityLevel || "无") + " (" + s.levelEntities +
    ") · 区块最多 " + (s.chunkLevel || "无") + " (" + s.levelChunks + ")" + (s.truncated ? "，实体统计已截断" : "")
    : s.gcMs > s.intervalMs * .1 ? "GC 耗时较高，先检查堆使用趋势、内存上限和模组分配。"
    : s.slowTicks > 0 ? "检测到慢刻，运行 diagnose --dir <项目目录> 开启一分钟实体与区块采样。"
    : s.mspt > 50 ? "刻耗时偏高，可用 spark 定位实体、机器或区块热点。"
    : "持续观察多个样本后再调整内存或模拟距离。");
  if (samples.at(-1)?.updatedAt !== s.updatedAt) samples.push(s);
  if (samples.length > 12) samples.shift();
  text("trend", "最近刷新 · MSPT (ms)   " + samples.map(v => v.mspt.toFixed(1)).join(" → ") +
    " · 已用堆 (MiB)   " + samples.map(v => v.heapMb).join(" → "));
}
function draw(data) {
  drawPerformance(data.performance);
  const game = data.game;
  el("accounts").replaceChildren();
  text("name",data.name);
  text("address",data.server + " · " + new Date().toLocaleTimeString("zh-CN") + " 刷新");
  text("online",game ? "在线 · " + game.latencyMs + " ms" : "不可达");
  text("count",game ? game.onlinePlayers + " / " + game.maxPlayers : "—");
  text("version",data.version);
  text("motd",game ? [game.versionName,game.motd].filter(Boolean).join(" · ") : data.error);
  text("players",game ? "公开玩家样本 · " + (game.playerNames.join("、") || "暂无") : "");
  if (savedNotice === undefined || savedNotice === el("notice").value) {
    savedNotice = data.announcement?.text || "";
    el("notice").value = savedNotice;
  }
  text("date",data.announcement ? date(data.announcement.updatedAt) : "暂无公告");
  text("accounts", data.accounts.length ? "" : "暂无账户");
  for (const account of data.accounts) {
    const line = row("accounts", account.name, (account.disabled ? "已停用" : "正常") + " · " + date(account.createdAt));
    const button = create("button",account.disabled ? "启用" : "停用");
    button.onclick = () => confirmOp(button.textContent + "此账户？",account.name,{action:"account",id:account.id,disabled:!account.disabled});
    line.append(button);
  }
}
function drawMods(mods) {
  el("mods").replaceChildren();
  const byIds = new Map();
  for (const item of mods.incoming) {
    if (!item.ids?.length) continue;
    const id = JSON.stringify(item.ids);
    if (!byIds.has(id)) byIds.set(id, []);
    byIds.get(id).push(item);
  }
  text("mods", mods.installed.length ? "" : "尚未找到服务端模组");
  for (const mod of mods.installed) {
    const line = row("mods",mod.name,"SHA-256 · " + mod.digest.slice(0,12) + "…");
    line.title = mod.digest;
    if (!mod.ids?.length) {line.append(create("small","无法识别模组元数据"));continue;}
    const choices = [
      ...(byIds.get(JSON.stringify(mod.ids)) ?? []).filter(i => i.digest !== mod.digest).map(i => ({action:"update",source:i.name,digest:i.digest,title:"更新 · " + i.name})),
      ...mod.versions.map(v => ({action:"rollback",digest:v.digest,title:"回滚 · " + date(v.savedAt) + " · " + v.digest.slice(0,8)}))
    ];
    if (!choices.length) {line.append(create("small","暂无可选版本"));continue;}
    const select = create("select");
    select.setAttribute("aria-label",mod.name + " 版本");
    choices.forEach(c => select.append(create("option",c.title)));
    const button = create("button","核对版本");
    button.onclick = () => {
      const { title,...choice } = choices[select.selectedIndex];
      confirmOp(title, "替换 " + mod.name + "，并保留原版。目标 SHA-256 为 " + choice.digest,
        {...choice,name:mod.name,current:mod.digest,stopped:true});
    };
    line.append(select,button);
  }
}
el("login").onsubmit = event => {event.preventDefault(); key = el("key").value;run();};
el("logout").onclick = () => {key = "";location.reload();};
el("refresh").onclick = () => run();
el("scan").onclick = () => run({action:"inventory"});
el("verify").onclick = () => run({action:"verify"});
el("publish").onclick = () => run({action:"announce",text:el("notice").value});
el("clear").onclick = () => confirmOp("清除公告？","玩家将看不到此公告。",{action:"announce",text:null});
el("cancel").onclick = () => el("confirm").close();
el("stop").onchange = () => {el("proceed").disabled = !el("stop").checked;};
el("proceed").onclick = () => {el("confirm").close();run(pending);};
