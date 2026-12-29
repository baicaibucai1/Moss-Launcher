import { useRef, useState } from "react";
import { Icon } from "./Icon";

const phases = {
  awaiting_approval: "待独立审批",
  approved: "已批准演练，待复核",
  checking: "复核中，审批已消耗",
  completed: "演练完成，未部署",
  denied: "已拒绝",
  cancelled: "已取消",
  expired: "已过期",
  invalidated: "已失效",
  interrupted: "复核中断，审批已消耗",
};
type Phase = keyof typeof phases;
const fields = [
  "taskId",
  "phase",
  "instance",
  "createdAt",
  "updatedAt",
  "expiresAt",
  "reviewedAt",
  "decidedAt",
  "consumedAt",
  "drillOnly",
  "deployed",
  "result",
];
const stamp = (value: number) => new Date(value * 1000).toLocaleString("zh-CN", { hour12: false });

// Only accept the single compact CLI status envelope. A pasted document has
// no authenticated origin, even if its instance name matches the demo.
function parseStatus(text: string) {
  const raw = text.trim();
  if (!raw || raw.length > 2048) return;
  const doc = JSON.parse(raw);
  if (
    !doc ||
    doc.ok !== true ||
    JSON.stringify(doc) !== raw ||
    Object.keys(doc).some((k) => !["ok", "data", "journalWarning"].includes(k)) ||
    (doc.journalWarning !== undefined && doc.journalWarning !== "audit_delivery_failed")
  )
    return;
  const row = doc.data;
  if (
    !row ||
    typeof row !== "object" ||
    Object.keys(row).length !== fields.length ||
    !fields.every((key) => Object.hasOwn(row, key)) ||
    row.drillOnly !== true ||
    row.deployed !== false ||
    typeof row.instance !== "string" ||
    !/^[a-z][a-z0-9-]{0,47}$/.test(row.instance) ||
    typeof row.taskId !== "string" ||
    !/^drill-[0-9a-f]{32}$/.test(row.taskId) ||
    typeof row.phase !== "string" ||
    !Object.hasOwn(phases, row.phase)
  )
    return;
  const phase = row.phase as Phase;
  const { createdAt, expiresAt, updatedAt, reviewedAt, decidedAt, consumedAt } = row;
  const time = (t: number) => Number.isSafeInteger(t) && t > 0 && t < 253402300800;
  if (
    ![createdAt, updatedAt, expiresAt].every(time) ||
    createdAt > updatedAt ||
    expiresAt <= createdAt ||
    expiresAt - createdAt > 900 ||
    row.result !== (phase === "completed" ? phases.completed : null)
  )
    return;
  let prev = createdAt;
  let gap = false;
  for (const t of [reviewedAt, decidedAt, consumedAt]) {
    if (t === null) {
      gap = true;
      continue;
    }
    if (gap || !time(t) || t < prev || t >= expiresAt || t > updatedAt) return;
    prev = t;
  }
  if (
    (phase === "awaiting_approval" && decidedAt !== null) ||
    (["approved", "denied"].includes(phase) && decidedAt === null) ||
    (["checking", "completed", "interrupted"].includes(phase) && consumedAt === null) ||
    (["approved", "cancelled", "denied"].includes(phase) && consumedAt !== null) ||
    (phase === "expired" && updatedAt < expiresAt) ||
    (!["expired", "interrupted"].includes(phase) && updatedAt >= expiresAt)
  )
    return;
  return {
    task: row.taskId as string,
    instance: row.instance as string,
    phase,
    updatedAt: updatedAt as number,
    expiresAt: expiresAt as number,
    warning: !!doc.journalWarning,
  };
}

export function DrillStatus() {
  const input = useRef<HTMLTextAreaElement>(null);
  const [invalid, setInvalid] = useState(false);
  const [record, setRecord] = useState<ReturnType<typeof parseStatus>>();
  function read() {
    const box = input.current!;
    let result;
    try {
      result = parseStatus(box.value);
    } catch {
      result = undefined;
    }
    box.value = "";
    setRecord(result);
    setInvalid(!result);
  }
  return (
    <section className="card drill">
      <h2>
        离线演练记录<small>来源未经验证</small>
      </h2>
      <p>仅查看导出时的状态。记录与上方模拟主机无关联，离开任务中心后清除。</p>
      {record ? (
        <>
          <dl>
            <div>
              <dt>实例标识</dt>
              <dd>{record.instance}</dd>
            </div>
            <div>
              <dt>导出状态</dt>
              <dd>{phases[record.phase]}</dd>
            </div>
            <div>
              <dt>任务编号</dt>
              <dd>{record.task}</dd>
            </div>
            <div>
              <dt>最后变更</dt>
              <dd>{stamp(record.updatedAt)}</dd>
            </div>
            <div>
              <dt>演练截止</dt>
              <dd>{stamp(record.expiresAt)}</dd>
            </div>
          </dl>
          {record.warning && <p role="status">服务报告审计日志投递失败。</p>}
          <button className="outline" onClick={() => setRecord(undefined)}>
            清除记录
          </button>
        </>
      ) : (
        <>
          <p>
            粘贴 <code>mossctl auth drill status &lt;任务编号&gt; --json</code>{" "}
            的单行输出。请勿粘贴密钥或完整计划。
          </p>
          <textarea
            ref={input}
            aria-label="演练状态 JSON"
            placeholder="粘贴状态摘要…"
            autoComplete="off"
            spellCheck={false}
            rows={2}
            onChange={() => setInvalid(false)}
          />
          {invalid && <p role="alert">无法读取，请检查是否为单条演练状态摘要。</p>}
          <button className="outline" onClick={read}>
            <Icon name="tasks" />
            查看记录
          </button>
        </>
      )}
    </section>
  );
}
