import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { CrashReport, GameInstance } from "../api";
import { Modal, Notice } from "./Primitives";
import { InstanceModsDialog } from "./InstanceModsDialog";
import { errorMessage } from "../lib/format";

export function CrashDialog({
  instance,
  name,
  report,
  code,
  history = false,
  onDiagnose,
  trialFolder,
  onClose,
}: {
  instance?: GameInstance;
  name: string;
  report: CrashReport | null;
  code?: number | null;
  history?: boolean;
  onDiagnose?: () => void;
  trialFolder?: string;
  onClose: () => void;
}) {
  const [mods, setMods] = useState(false);
  const [copied, setCopied] = useState("");
  const title = history ? "最近一次崩溃分析" : "Minecraft 异常退出";
  const details = [
    name,
    code != null ? "退出代码 " + code : "",
    report?.title,
    report?.cause,
    report?.exception,
    report?.advice,
    report?.source,
    ...(report?.evidence ?? []),
  ]
    .filter(Boolean)
    .join("\n");
  if (mods && instance)
    return <InstanceModsDialog instance={instance} open onClose={() => setMods(false)} />;
  return (
    <Modal
      open
      title={title}
      description={name + (history ? "" : " · 退出代码 " + (code ?? "未知"))}
      onClose={onClose}
      footer={
        <>
          <button
            className="text-button instance-reset"
            onClick={async () => {
              try {
                await navigator.clipboard.writeText(details);
                setCopied("已复制");
              } catch {
                setCopied("复制失败，请手动选择文本");
              }
            }}
          >
            {copied || "复制诊断信息"}
          </button>
          {onDiagnose && <button className="button button-secondary" onClick={onDiagnose}>排查模组</button>}
          {instance && (
            <button className="button button-secondary" onClick={() => setMods(true)}>
              管理模组
            </button>
          )}
          <button className="button button-primary" onClick={onClose}>
            关闭
          </button>
        </>
      }
    >
      <Notice tone="danger" title={report?.title || "未能确定退出原因"}>
        {report?.cause || "游戏进程意外结束，未找到能解释本次退出的日志或报告。"}
      </Notice>
      <div className="crash-analysis">
        {trialFolder && <p>排查副本内有新存档，已保留至 {trialFolder}，请及时备份。</p>}
        {report?.exception && (
          <>
            <strong>底层异常</strong>
            <p>
              <code>{report.exception}</code>
            </p>
          </>
        )}
        <strong>建议处理方式</strong>
        <p>
          {report?.advice ||
            "检查当前实例的 logs/latest.log 和 crash-reports 目录。若游戏窗口从未出现，请先检查 Java 路径、内存和 JVM 参数。"}
        </p>
        {report?.source && <p>依据 · {report.source}</p>}
        {!!report?.evidence.length && (
          <details open={!report?.exception}>
            <summary>查看关键日志</summary>
            <pre>{report.evidence.join("\n")}</pre>
          </details>
        )}
      </div>
    </Modal>
  );
}
export function RecentCrash({ instance, onDiagnose }: { instance: GameInstance; onDiagnose?: (report?: CrashReport) => void }) {
  const [data, setData] = useState<CrashReport | null>(null);
  const [message, setMessage] = useState("");
  const [loading, setLoading] = useState(false);
  return (
    <div className="recent-crash">
      <button type="button" className="text-button" disabled={!onDiagnose || loading}
        onClick={() => onDiagnose?.()}>模组诊断</button>
      <button
        type="button"
        className="text-button"
        disabled={loading}
        onClick={async () => {
          setLoading(true);
          setMessage("");
          try {
            const result = await invoke<CrashReport | null>("latest_game_crash", {
              instanceId: instance.id,
            });
            setData(result);
            if (!result) setMessage("没有找到该实例的崩溃报告。");
          } catch (e) {
            setMessage(errorMessage(e));
          } finally {
            setLoading(false);
          }
        }}
      >
        {loading ? "正在分析…" : "分析最近一次崩溃"}
      </button>
      <span role="status">{message || instance.name}</span>
      {data && (
        <CrashDialog
          history
          instance={instance}
          name={instance.name}
          report={data}
          onDiagnose={onDiagnose ? () => { setData(null); onDiagnose(data); } : undefined}
          onClose={() => setData(null)}
        />
      )}
    </div>
  );
}
