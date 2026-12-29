import { useState } from "react";
import examples from "../../../crates/servicelink-core/examples/observations.json";
import { Icon } from "./Icon";
import { Rows } from "./Readings";
import { kinds, levels, type EventRow } from "./preview";

const states: Record<string, string> = {
  active: "运行中",
  inactive: "未运行",
  failed: "失败",
  activating: "启动中",
  deactivating: "停止中",
  reloading: "重新加载中",
  maintenance: "维护中",
  refreshing: "刷新中",
  unknown: "未知",
};
const memory = (bytes: number | null) =>
  bytes === null ? "未提供" : bytes === 0 ? "0 B" : (bytes / 2 ** 30).toFixed(2) + " GiB";

function UnitView({
  name,
  unit,
}: {
  name: string;
  unit: { active: string; memoryBytes: number | null; restarts: number | null };
}) {
  return (
    <section className="card">
      <h2>
        {name}
        <small>{states[unit.active] ?? "未知"}</small>
      </h2>
      <dl>
        <div>
          <dt>重启次数</dt>
          <dd>{unit.restarts ?? "未提供"}</dd>
        </div>
        <div>
          <dt>进程内存</dt>
          <dd>{memory(unit.memoryBytes)}</dd>
        </div>
      </dl>
    </section>
  );
}

// Only the two checked-in synthetic projections are available here. No wire or credential data.
export function ObservationExample() {
  const [zero, setZero] = useState(false);
  const { status, events } = zero ? examples.zero : examples.isolated;
  const { game, playerHttp } = status;
  const observed = "online" in game ? game : null;
  const safeEvent = (event: { kind: string; level: string }): event is EventRow =>
    Object.hasOwn(kinds, event.kind) && Object.hasOwn(levels, event.level);
  return (
    <>
      <section className="card observation">
        <div className="spread">
          <h2>只读观测</h2>
          <div className="tabs">
            <button aria-pressed={!zero} onClick={() => setZero(false)}>
              隔离联调
            </button>
            <button aria-pressed={zero} onClick={() => setZero(true)}>
              零值测试
            </button>
          </div>
        </div>
        <p>
          {zero
            ? "客户端单测样例。游戏可达，当前没有在线玩家，仅授予监控权限。"
            : "OpenSSH 回环联调样例。服务管理通道可用，隔离环境没有运行游戏。"}
        </p>
        <div className="summary">
          <div>
            游戏探测<strong>{observed ? "可达" : "不可达"}</strong>
          </div>
          <div>
            在线玩家<strong>{observed ? observed.online + " / " + observed.max : "—"}</strong>
          </div>
          <div>
            探测延迟<strong>{observed ? observed.gameProbeLatencyMs + " ms" : "—"}</strong>
          </div>
          <div>
            玩家接口
            <strong>{playerHttp.healthy ? "正常" : playerHttp.status === null ? "无响应" : "异常"}</strong>
          </div>
        </div>
        <p>
          <Icon name="lab" size={14} /> 离线样例，使用合成数据。游戏探测延迟不代表 SSH 连接延迟。
        </p>
      </section>
      <div className="metrics observationUnits">
        <UnitView name="游戏进程" unit={status.gameUnit} />
        <UnitView name="更新进程" unit={status.updateUnit} />
      </div>
      <section className="card">
        <h2>
          脱敏事件<small>{events === null ? "未授权" : "按服务返回顺序"}</small>
        </h2>
        {events === null ? (
          <p>此样例仅允许监控。</p>
        ) : events.length ? (
          <Rows items={events.filter(safeEvent)} />
        ) : (
          <p>本次未返回事件。</p>
        )}
      </section>
    </>
  );
}
