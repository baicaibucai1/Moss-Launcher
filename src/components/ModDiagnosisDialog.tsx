import { useEffect, useMemo, useState } from "react";
import { previewModTrial, type GameInstance, type ModCompatibilityIssue, type ModDiagnosis } from "../api";
import type { DiagnosisSession, LauncherController } from "../hooks/useLauncherState";
import { errorMessage } from "../lib/format";
import { InstanceModsDialog } from "./InstanceModsDialog";
import { fixHint } from "./ModReview";
import { Modal, Notice } from "./Primitives";
import "./mod-diagnosis.css";

const name = (file: string) => file.replace(/^mods\//, "");
const half = (paths: string[]) => paths.slice(0, Math.ceil(paths.length / 2));
type Round = { candidates: string[]; disabled: string[] };

function issuesList(issues: ModCompatibilityIssue[]) {
  return issues.map((issue, index) => (
    <article key={index}>
      <strong>{issue.modName || issue.modId}</strong>
      <p>{issue.message}</p>
      {fixHint(issue) && <p>{fixHint(issue)}</p>}
      <small>{issue.affectedFiles.map(name).join(" · ")}</small>
    </article>
  ));
}

function rankFiles(report: ModDiagnosis, crash: DiagnosisSession["crash"]) {
  const text = crash ? [crash.cause, crash.exception, ...crash.evidence].join(" ").toLowerCase() : "";
  const tokens = new Set(text.split(/[^a-z0-9_-]+/));
  const affected = new Set([...report.issues.flatMap(i => i.affectedFiles), ...report.rendering.flat()]);
  const changed = new Set([...report.added, ...report.changed]);
  return report.files.map(file => {
    const mentioned = text && (text.includes(name(file.path).toLowerCase()) ||
      file.ids.some(id => id.length >= 3 && tokens.has(id.toLowerCase())));
    const labels = [mentioned && "日志提及", changed.has(file.path) && "近期变更", affected.has(file.path) && "兼容提示"].filter(Boolean);
    return { ...file, labels, score: (mentioned ? 4 : 0) + (changed.has(file.path) ? 2 : 0) + Number(affected.has(file.path)) };
  }).sort((a,b) => b.score - a.score || a.path.localeCompare(b.path));
}

export default function ModDiagnosisDialog({ controller: c, session: s, instance }: {
  controller: LauncherController; session: DiagnosisSession; instance: GameInstance;
}) {
  const report = s.report;
  const [manager, setManager] = useState(false);
  const [trial, setTrial] = useState(false);
  const [search, setSearch] = useState("");
  const files = useMemo(() => report ? rankFiles(report, s.crash) : [], [report, s.crash]);
  const paths = useMemo(() => files.map(f => f.path), [files]);
  const [round, setRound] = useState<Round>({ candidates: paths, disabled: [] });
  const [history, setHistory] = useState<Round[]>([]);
  const [preview, setPreview] = useState<{ selection: string[]; errors: ModCompatibilityIssue[]; error?: string }>();
  const { candidates, disabled } = round;
  const selected = new Set(disabled);
  const candidateSet = new Set(candidates);
  const waiting = preview?.selection !== disabled;
  const locked = !!c.busy || c.instanceBusy || c.phase !== "idle";
  const issues = report?.issues ?? [];
  const suspects = files.filter(f => f.labels.length);
  const introduced = waiting ? [] : preview?.errors ?? [];
  const needed = new Set(introduced.map(issue => issue.relatedModId?.toLowerCase()));
  const restore = new Set(files.filter(f => selected.has(f.path) && f.ids.some(id => needed.has(id.toLowerCase()))).map(f => f.path));
  const blocked = introduced.length > 0 || !!preview?.error;
  const visible = files.filter(f => (f.path + " " + f.ids.join(" ")).toLowerCase().includes(search.trim().toLowerCase()));
  const canTrial = report && !report.incomplete && files.length > 0 && instance.installState === "ready" && c.derived.javaAvailable;
  const canContinue = s.beforeLaunch && (s.friendRoomId !== undefined || !c.derived.launchDisabled);
  useEffect(() => {
    if (!trial || !disabled.length || !report || s.running || s.result) return;
    let current = true;
    const timer = setTimeout(() => {
      void previewModTrial(instance.id, report.key, disabled).then(errors => {
        if (current) setPreview({ selection: disabled, errors });
      }).catch(reason => {
        if (current) setPreview({ selection: disabled, errors: [], error: errorMessage(reason) });
      });
    }, 160);
    return () => { current = false; clearTimeout(timer); };
  }, [disabled, report, instance.id, trial, s.running, s.result]);

  function choose(next: string[]) {
    setRound({ candidates, disabled: next });
  }
  function narrow(reproduced: boolean) {
    const next = candidates.filter(path => selected.has(path) !== reproduced);
    setHistory([...history, round]);
    setRound({ candidates: next, disabled: half(next) });
    setSearch("");
    c.clearTrialResult();
  }
  function begin(selectedPaths: string[]) {
    setTrial(true);
    setHistory([]);
    setSearch("");
    setRound({ candidates: paths, disabled: selectedPaths });
  }
  if (manager) return <InstanceModsDialog open instance={instance} onClose={c.closeDiagnosis} />;
  const close = c.closeDiagnosis;
  const result = s.result;
  return (
    <Modal open={!s.running} size="large" closeDisabled={locked} onClose={close}
      title={trial ? "副本排查" : s.beforeLaunch ? "启动前检查" : "模组诊断"}
      description={instance.name + " · " + (instance.minecraftVersion ?? "") + (report ? " · " + files.length + " 个启用的模组" : "")}
      footer={<>
        <button type="button" className="text-button instance-reset" disabled={locked} onClick={close}>
          {trial ? "结束排查" : "关闭"}
        </button>
        {trial && !result && <button type="button" className="button button-secondary" onClick={() => setTrial(false)}>返回诊断</button>}
        {!result && <button type="button" className="button button-secondary" disabled={locked} onClick={() => setManager(true)}>管理模组</button>}
        {!trial && s.beforeLaunch && <button type="button" className="button button-primary" disabled={!canContinue || locked}
          onClick={() => void c.runChecked()}>仍然启动一次</button>}
        {trial && !result && <button type="button" className="button button-primary"
          disabled={locked || waiting || blocked || !disabled.length} onClick={() => void c.runChecked(disabled)}>启动排查副本</button>}
      </>}>
      <div className="diagnosis">
        {s.error && <Notice tone="warning" title="操作未完成">{s.error}</Notice>}
        {!trial && report && <>
          {s.crash && <Notice tone="warning" title={s.crash.title}>{s.crash.cause}</Notice>}
          {report.incomplete && <Notice tone="warning" title="扫描不完整">有文件无法读取或超出扫描范围，暂不能创建排查副本。</Notice>}
          {issues.length || report.rendering.length ? <>
            <div className="diagnosis-title"><strong>需要核对</strong><span>{issues.length} 项兼容提示 · {report.rendering.length} 组渲染重叠</span></div>
            {report.rendering.map(group => <Notice key={group.join("|")} tone="warning" title="多个模组可能接管同一渲染功能">
              {group.map(name).join("、")}。建议在副本中只启用其中一个，再观察是否仍崩溃。
            </Notice>)}
            <div className="diagnosis-issues">{issuesList(issues)}</div>
          </> : !report.incomplete && <Notice tone="success" title="静态检查未发现明显冲突">运行时的渲染问题和模组交互仍需通过实际启动验证。</Notice>}
          <div className="diagnosis-title"><strong>与上次正常退出时对比</strong>
            {report.baseline && <span>{new Date(report.baseline).toLocaleString()}</span>}
          </div>
          {!report.baseline ? <p>原实例首次正常退出后会记录模组清单，副本测试不会覆盖它。</p> :
            <details className="diagnosis-diff">
              <summary>新增或启用 {report.added.length} · 变更 {report.changed.length} · 移除或停用 {report.removed.length}</summary>
              {([["新增或启用", report.added], ["变更", report.changed], ["移除或停用", report.removed]] as const).map(([label, list]) =>
                !!list.length && <p key={label}>{label}　{list.map(name).join("、")}</p>)}
            </details>}
          {suspects.length > 0 && <div className="diagnosis-leads">
            <strong>建议优先排查</strong><p>这些线索只能帮助缩小范围，不能单独确定崩溃原因。</p>
            {suspects.slice(0, 5).map(file => <article key={file.path}>
              <div>{name(file.path)}<small>{file.labels.join(" · ")}</small></div>
              {canTrial && <button className="text-button" onClick={() => begin([file.path])}>临时停用</button>}
            </article>)}
          </div>}
          {canTrial ? <div className="diagnosis-actions">
            <button className="button button-secondary" onClick={() => begin([])}>选择临时停用项</button>
            {paths.length > 1 && <button className="button button-primary" onClick={() => begin(half(paths))}>二分排查</button>}
          </div> : files.length > 0 && !report.incomplete && <p>请先准备好游戏文件和 Java，再进行副本测试。</p>}
        </>}
        {trial && result && <>
          <Notice tone={result.success ? "info" : "warning"} title={result.success ? "排查副本已正常退出" : "排查副本异常退出"}>
            {result.crash?.cause ?? "请根据游戏中的实际表现判断原问题是否出现。"} 原实例保持原样。
          </Notice>
          {result.trialFolder && <Notice tone="warning" title="副本中发现新存档">已保留副本，请及时备份至其他目录。<p>{result.trialFolder}</p></Notice>}
          <details><summary>本轮临时停用 {disabled.length} 项</summary><p>{disabled.map(name).join("、")}</p></details>
          <strong>原问题是否重现？</strong>
          <p>若出现新的报错，请调整范围，避免将新问题当作原故障。多模组交互可能需要交叉验证。</p>
          <div className="diagnosis-actions">
            <button className="button button-secondary" onClick={() => narrow(true)}>仍然重现</button>
            <button className="button button-primary" onClick={() => narrow(false)}>没有重现</button>
            <button className="text-button" onClick={c.clearTrialResult}>调整范围再试</button>
          </div>
        </>}
        {trial && !result && <>
          <details className="diagnosis-diff">
            <summary>仅在副本中停用，不复制存档，退出后恢复原实例</summary>
            <p>副本只复制保留的模组、配置和脚本，复用游戏运行库。不自动进服，不带自定义启动参数。请勿在副本中创建重要存档。</p>
          </details>
          {history.length > 0 && candidates.length <= 1 && <Notice tone="warning" title={candidates.length ? "已缩小到一个候选" : "当前范围无法解释故障"}>
            {candidates.length ? name(candidates[0]) + "。可再次单独停用验证，确认后再到模组管理中处理。" : "建议检查配置、驱动或多个模组之间的相互影响。"}
          </Notice>}
          <div className="diagnosis-title"><strong>第 {history.length + 1} 轮 · 候选 {candidates.length} 项</strong>
            <span>临时停用 {disabled.length} 项 · 保留 {paths.length - disabled.length} 项</span></div>
          <div className="diagnosis-actions diagnosis-tools">
            <button className="text-button" disabled={!candidates.length} onClick={() => choose(half(candidates))}>选取一半</button>
            <button className="text-button" onClick={() => choose(candidates.filter(p => !selected.has(p)))}>反选候选</button>
            <button className="text-button" onClick={() => choose([])}>全部恢复</button>
            {!!history.length && <button className="text-button" onClick={() => {
              setRound(history[history.length - 1]); setHistory(history.slice(0,-1)); setSearch("");
            }}>撤销上一轮</button>}
            <input className="diagnosis-search" type="search" aria-label="筛选排查模组" placeholder="模组 ID 或文件名" value={search} onChange={e => setSearch(e.target.value)} />
          </div>
          {disabled.length > 0 && (waiting ? <p role="status">正在核对本轮依赖…</p> :
            preview?.error ? <Notice tone="warning" title="请重新检查">{preview.error}</Notice> :
            introduced.length > 0 ? <Notice tone="danger" title="此选择会引入新的依赖问题">
              {introduced.slice(0,3).map(issue => <p key={issue.modId + issue.message}>{issue.message}</p>)}
              {!!restore.size && <button className="text-button" onClick={() => choose(disabled.filter(path => !restore.has(path)))}>恢复所需前置</button>}
            </Notice> : <p role="status">未发现新增的阻断项。</p>)}
          <div className="diagnosis-files">
            {!visible.length && <p>没有匹配的模组</p>}
            {visible.map(file => <label key={file.path}>
              <input type="checkbox" checked={selected.has(file.path)} onChange={event =>
                choose(event.target.checked ? [...disabled, file.path] : disabled.filter(p => p !== file.path))} />
              <span>{name(file.path)}<small>{[candidateSet.has(file.path) ? "候选" : "范围外", ...file.labels].join(" · ")}</small></span>
            </label>)}
          </div>
        </>}
      </div>
    </Modal>
  );
}
