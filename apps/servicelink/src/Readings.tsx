import { useId, useState } from "react";
import { Icon } from "./Icon";
import {
  keys,
  kinds,
  levels,
  metrics,
  stamp,
  type EventRow,
  type Metric,
  type Sample,
  type Snapshot,
} from "./preview";

function Chart({ points, metric, large = false }: { points: Sample[]; metric: Metric; large?: boolean }) {
  const color = metrics[metric].color;
  const id = useId();
  const [hover, setHover] = useState<number>();
  if (points.length < 2) return large ? <div className="empty">等待下一次采样后显示趋势</div> : null;
  const values = points.map((p) => p[metric]);
  const high = Math.max(...values),
    low = Math.min(...values);
  const unit = metric === "memory" ? 0.1 : 1;
  const step = Math.max(1, Math.ceil((high - low) / (4 * unit))) * unit;
  const floor = large ? Math.floor(low / unit) * unit : low;
  const range = large ? Math.max(4 * step, high - floor) : high - low || 1;
  const w = large ? 740 : 124,
    h = large ? 174 : 44;
  const coords = values.map((v, i) => [
    (i / (values.length - 1)) * w,
    large ? (1 - (v - floor) / range) * h : h - 5 - ((v - low) / range) * (h - 11),
  ]);
  const path = coords.reduce((d, [x, y], i) => {
    if (!i) return "M0 " + y;
    const [px, py] = coords[i - 1];
    const mid = (px + x) / 2;
    return d + " C" + mid + " " + py + " " + mid + " " + y + " " + x + " " + y;
  }, "");
  const index = hover === undefined ? undefined : Math.min(hover, points.length - 1);
  return (
    <div
      className={large ? "chart large" : "chart"}
      style={{ color }}
      onPointerMove={
        large
          ? (e) => {
              const box = e.currentTarget.getBoundingClientRect();
              setHover(
                Math.round(
                  Math.max(0, Math.min(1, (e.clientX - box.left) / box.width)) * (points.length - 1),
                ),
              );
            }
          : undefined
      }
      onPointerLeave={() => setHover(undefined)}
    >
      {large && (
        <div className="yaxis">
          {[4, 3, 2, 1, 0].map((t) => (
            <span key={t}>{+(floor + (t * range) / 4).toFixed(2)}</span>
          ))}
        </div>
      )}
      <svg viewBox={"0 0 " + w + " " + h} preserveAspectRatio="none" aria-hidden="true">
        <defs>
          <linearGradient x1="0" x2="0" y1="0" y2="1" id={id}>
            <stop stopColor="currentColor" stopOpacity=".21" />
            <stop offset="100%" stopColor="currentColor" stopOpacity=".01" />
          </linearGradient>
        </defs>
        <path d={path + " L" + w + " " + h + "H0Z"} fill={"url(#" + id + ")"} />
        <path
          d={path}
          stroke="currentColor"
          fill="none"
          strokeWidth={large ? 2.4 : 1.8}
          vectorEffect="non-scaling-stroke"
          strokeLinecap="round"
        />
      </svg>
      {large && index !== undefined && (
        <div className="cross" style={{ left: (coords[index][0] / w) * 100 + "%" }}>
          <span style={{ top: (coords[index][1] / h) * 100 + "%" }} />
          <b style={index > points.length * 0.55 ? { right: 8 } : { left: 8 }}>
            {stamp(points[index].at)} · {values[index]} {metrics[metric].unit}
          </b>
        </div>
      )}
    </div>
  );
}

export function Metrics({ data, max, open }: { data: Snapshot; max: number; open: (k: Metric) => void }) {
  const current = data.points.at(-1)!;
  return (
    <div className="metrics">
      {keys.map((k) => {
        const m = metrics[k];
        return (
          <button key={k} className="card metric" onClick={() => open(k)} title={"查看" + m.name + "历史"}>
            <span className="label">
              <Icon name={m.icon} size={17} />
              {m.name}
            </span>
            <span className="value">
              {current[k]} <small>{k === "online" ? "/ " + max : m.unit}</small>
            </span>
            <Chart metric={k} points={data.points.slice(-24)} />
          </button>
        );
      })}
    </div>
  );
}

export function Rows({ items }: { items: EventRow[] }) {
  return (
    <div className="rows">
      {items.map((item, i) => (
        <div key={i} className={"row " + item.level}>
          <span className="dot" />
          <span>{kinds[item.kind]}</span>
          <code>{item.kind}</code>
          <span className="level">{levels[item.level]}</span>
        </div>
      ))}
    </div>
  );
}
function NoLogs() {
  return (
    <div className="empty">
      <Icon name="shield" size={25} />
      当前会话仅允许读取监控数据
    </div>
  );
}
export function Recent({ data, open }: { data: Snapshot; open: () => void }) {
  return (
    <section className="card">
      <h2>
        最近事件
        <button className="text" onClick={open}>
          查看全部
          <Icon name="arrow" size={15} />
        </button>
      </h2>
      {data.events.length ? <Rows items={data.events.slice(0, 4)} /> : <NoLogs />}
    </section>
  );
}

export function Events({ data }: { data: Snapshot }) {
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState("all");
  const [paused, setPaused] = useState<Snapshot>();
  const shown = paused ?? data;
  const items = shown.events.filter(
    (v) =>
      (filter === "all" || v.level === filter) &&
      (kinds[v.kind] + v.kind).toLowerCase().includes(query.trim().toLowerCase()),
  );
  if (!data.events.length)
    return (
      <section className="card">
        <NoLogs />
      </section>
    );
  return (
    <section className="card">
      <h2>
        脱敏事件
        <button className="outline" onClick={() => setPaused(paused ? undefined : data)}>
          {paused ? "恢复显示" : "暂停显示"}
        </button>
      </h2>
      <p>最近一次读取于 {stamp(shown.points.at(-1)!.at)} · 只显示事件类型与级别，最新在前。</p>
      <div className="filters">
        <label className="search">
          <Icon name="search" />
          <input
            type="search"
            placeholder="搜索事件类型"
            aria-label="搜索事件类型"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </label>
        <select aria-label="事件级别" value={filter} onChange={(e) => setFilter(e.target.value)}>
          <option value="all">全部级别</option>
          {Object.entries(levels).map(([v, s]) => (
            <option key={v} value={v}>
              {s}
            </option>
          ))}
        </select>
      </div>
      {items.length ? (
        <Rows items={items} />
      ) : (
        <div className="empty">
          没有符合条件的事件
          <button
            className="text"
            onClick={() => {
              setFilter("all");
              setQuery("");
            }}
          >
            清除筛选
          </button>
        </div>
      )}
    </section>
  );
}
export function History({
  points,
  metric,
  change,
}: {
  points: Sample[];
  metric: Metric;
  change: (k: Metric) => void;
}) {
  const [limit, setLimit] = useState(30);
  const [count, setCount] = useState(10);
  const chosen = points.slice(-limit);
  const values = chosen.map((p) => p[metric]);
  const meta = metrics[metric];
  return (
    <>
      <section className="card">
        <div className="spread">
          <div className="tabs">
            {keys.map((k) => (
              <button key={k} aria-pressed={metric === k} onClick={() => change(k)}>
                {metrics[k].name}
              </button>
            ))}
          </div>
          <select aria-label="采样范围" value={limit} onChange={(e) => setLimit(Number(e.target.value))}>
            {[12, 30, 60].map((n) => (
              <option value={n} key={n}>
                最近 {n} 次
              </option>
            ))}
          </select>
        </div>
        <div className="summary">
          {["当前", "最低", "最高", "平均"].map((l, i) => (
            <div key={l}>
              {l}
              <strong>
                {
                  [
                    values.at(-1),
                    Math.min(...values),
                    Math.max(...values),
                    +(values.reduce((a, b) => a + b) / values.length).toFixed(2),
                  ][i]
                }{" "}
                <small>{meta.unit}</small>
              </strong>
            </div>
          ))}
        </div>
        <Chart large points={chosen} metric={metric} />
        {chosen.length > 1 && (
          <div className="axis">
            {(chosen.length < 5 ? [0, 1] : [0, 0.25, 0.5, 0.75, 1]).map((n) => (
              <span key={n}>{stamp(chosen[Math.round(n * (chosen.length - 1))].at)}</span>
            ))}
          </div>
        )}
      </section>
      <section className="card">
        <h2>
          采样记录<small>本次会话 · 模拟数据</small>
        </h2>
        <table>
          <thead>
            <tr>
              <th>本机时间</th>
              {keys.map((k) => (
                <th key={k}>{metrics[k].name}</th>
              ))}
            </tr>
          </thead>
          <tbody>
            {chosen
              .slice(-count)
              .reverse()
              .map((p, i) => (
                <tr key={i}>
                  <td>{stamp(p.at)}</td>
                  {keys.map((k) => (
                    <td key={k}>
                      {p[k]} {metrics[k].unit}
                    </td>
                  ))}
                </tr>
              ))}
          </tbody>
        </table>
        {count < chosen.length && (
          <button className="more text" onClick={() => setCount(count + 10)}>
            显示更多
            <Icon name="down" size={14} />
          </button>
        )}
      </section>
    </>
  );
}
