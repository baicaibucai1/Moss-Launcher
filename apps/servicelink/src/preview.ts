// Preview-only fixtures. Keep all data scoped to a single approved connection.
export const hosts = [
  {
    name: "林间工坊",
    alias: "grove",
    instances: [
      { id: "survival", name: "云杉生存服", max: 64, protocol: 767 },
      { id: "creative", name: "白桦创造服", max: 24, protocol: 769 },
    ],
  },
  {
    name: "山谷节点",
    alias: "valley",
    instances: [{ id: "vanilla", name: "山谷原版服", max: 32, protocol: 767 }],
  },
];
export type Target = { host: number; slot: number };
export const targetOf = ({ host, slot }: Target) => hosts[host].instances[slot];
export const keys = ["online", "latency", "memory"] as const;
export type Metric = (typeof keys)[number];
export const metrics = {
  online: { name: "在线玩家", unit: "人", color: "#f56623", icon: "users" },
  latency: { name: "状态延迟", unit: "ms", color: "#497bea", icon: "activity" },
  memory: { name: "游戏进程内存", unit: "GiB", color: "#12a27b", icon: "ram" },
} as const;
export const kinds = {
  join: "玩家加入",
  leave: "玩家离开",
  disconnect: "连接中断",
  ready: "游戏服务就绪",
  stopping: "游戏服务正在停止",
  tick_lag: "游戏刻延迟",
  other: "其他事件",
};
export const levels = { info: "信息", warn: "警告", error: "错误", other: "其他" };
export type EventRow = { kind: keyof typeof kinds; level: keyof typeof levels };
export type Sample = Record<Metric, number> & { at: number };
export type Snapshot = { points: Sample[]; events: EventRow[]; healthy: boolean; sequence: number };
export type Stage = "connected" | "disconnected" | "waiting" | "expired" | "revoked" | "mismatch" | "denied";
export type Fixture = "normal" | "monitor" | "mismatch" | "revoked" | "denied" | "unhealthy";
export const scenarios: Record<Fixture, string> = {
  normal: "正常只读连接",
  monitor: "仅允许监控",
  unhealthy: "更新服务异常",
  denied: "服主拒绝申请",
  revoked: "服主撤销权限",
  mismatch: "主机身份不符",
};
export const stageText: Record<Stage, string> = {
  connected: "已连接",
  disconnected: "尚未连接",
  waiting: "等待服主审批",
  expired: "只读会话已到期",
  revoked: "授权已撤销",
  mismatch: "主机身份不匹配",
  denied: "服主已拒绝本次申请",
};
export const stamp = (at: number) => new Date(at).toLocaleTimeString("zh-CN", { hour12: false });
export const duration = (n: number) =>
  [Math.floor(n / 60), n % 60].map((v) => String(v).padStart(2, "0")).join(":");
const presets: Record<Metric, number[]> = {
  online: [6, 7, 7, 10, 10, 9, 13, 12, 12, 10, 10, 13, 14, 12, 16, 15, 15, 17, 16, 18, 16, 17, 18, 18],
  latency: [19, 18, 21, 29, 20, 16, 18, 13, 15, 22, 17, 19, 17, 18, 23, 21, 27, 34, 21, 19, 21, 18, 20, 18],
  memory: [
    3.3, 3.4, 3.6, 3.5, 3.8, 3.9, 3.3, 3.4, 3.7, 3.8, 3.75, 4.2, 3.7, 3.8, 4.1, 4.2, 4.4, 4.3, 4.7, 4.4, 4.5,
    4.65, 4.7, 4.8,
  ],
};
const types: EventRow["kind"][] = [
  "join",
  "leave",
  "tick_lag",
  "join",
  "disconnect",
  "join",
  "leave",
  "join",
  "leave",
  "ready",
];
function point(t: Target, i: number, at: number): Sample {
  const atIndex = (key: Metric) => presets[key][(i + 24 + t.slot * 5 + t.host * 2) % 24];
  return {
    at,
    online: Math.round(atIndex("online") / (1 + t.slot * 2 + t.host)),
    latency: atIndex("latency") + t.host * 12,
    memory: +(atIndex("memory") / (1 + t.slot + t.host * 0.25)).toFixed(2),
  };
}
export interface PreviewSource {
  open(target: Target, mode: Fixture, now: number): Snapshot;
  sample(previous: Snapshot, target: Target, now: number): Snapshot;
}
// No network, storage or native commands. The chart history is synthetic.
export const demo: PreviewSource = {
  open(target, mode, now) {
    return {
      healthy: mode !== "unhealthy",
      sequence: 0,
      points: Array.from({ length: 60 }, (_, i) => {
        // Only initial preview data is backfilled. Keep the prior period continuous.
        const v = point(target, (i + 12) % 24, now - (59 - i) * 4_000);
        if (i < 36) {
          v.online = Math.round(
            (10 + 3 * Math.sin(i * 0.31) + Math.sin(i * 1.8)) / (1 + target.slot * 2 + target.host),
          );
          v.memory = +(v.memory * 0.83).toFixed(2);
        }
        return v;
      }),
      events:
        mode === "monitor"
          ? []
          : types.map((kind) => ({ kind, level: kind === "tick_lag" ? "warn" : "info" })),
    };
  },
  sample(old, target, now) {
    const last = old.points.at(-1)!;
    const n = old.sequence;
    const count = Math.max(0, Math.min(targetOf(target).max, last.online + [1, 0, -1, 1, -1, 0][n % 6]));
    const row: EventRow = { kind: count > last.online ? "join" : "leave", level: "info" };
    const next = {
      ...point(target, n + 12, now),
      online: count,
      memory: +(last.memory + ((n % 7) - 3) * 0.04).toFixed(2),
    };
    return {
      ...old,
      sequence: n + 1,
      points: [...old.points.slice(-119), next],
      events: !old.events.length || last.online === count ? old.events : [row, ...old.events].slice(0, 24),
    };
  },
};
export type Session = {
  stage: Stage;
  data?: Snapshot;
  deadline: number;
  limit: number;
  mode: Fixture;
  target: Target;
};
export function start(
  target: Target,
  mode: Fixture,
  stage: Stage = "disconnected",
  initial = false,
): Session {
  const data = stage === "connected" ? demo.open(target, mode, Date.now()) : undefined;
  if (data && !initial) data.points = data.points.slice(-1);
  return { target, mode, stage, data, deadline: Date.now() + 300000, limit: performance.now() + 300000 };
}
export function remaining(session: Session) {
  return Math.max(
    0,
    Math.ceil(Math.min(session.deadline - Date.now(), session.limit - performance.now()) / 1000),
  );
}
export function sample(s: Session): Session {
  if (s.stage !== "connected" || !s.data) return s;
  if (!remaining(s)) return start(s.target, s.mode, "expired");
  return { ...s, data: demo.sample(s.data, s.target, Date.now()) };
}
