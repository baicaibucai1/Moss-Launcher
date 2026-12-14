import type { SystemMemory } from "../api";
import type { MemoryMode } from "../types";
import { formatMemoryMb } from "../lib/format";
import { recommendedMemoryRangeMb } from "../lib/settings";
import "./memory-summary.css";

export function MemorySummary({ system, allocated, preview, inherited }: {
  system: SystemMemory | null;
  allocated: number;
  preview: boolean;
  inherited?: MemoryMode;
}) {
  const { minMb, maxMb } = recommendedMemoryRangeMb(system?.totalMb, system?.availableMb);
  const total = system?.installedMb ?? system?.totalMb;
  const low = system && allocated > system.availableMb;
  return (
    <div className="memory-summary">
      <dl>
        <div title={system ? "系统可管理 " + formatMemoryMb(system.totalMb) : undefined}>
          <dt>{system && !system.installedMb ? "系统总内存" : "物理内存"}</dt>
          <dd>{total ? formatMemoryMb(total) : "—"}</dd>
        </div>
        <div>
          <dt>当前可用</dt>
          <dd>{system ? formatMemoryMb(system.availableMb) : "—"}</dd>
        </div>
        <div title="游戏 JVM 最大堆内存，实际占用随运行情况变化">
          <dt>游戏分配</dt>
          <dd><output>{formatMemoryMb(allocated)}</output></dd>
        </div>
      </dl>
      <div className="memory-caption">
        {preview && <span>示例数据</span>}
        {inherited && <span>跟随全局 · {inherited === "auto" ? "自动" : "手动"}</span>}
        <span>建议分配 {formatMemoryMb(minMb)}{maxMb !== minMb && " – " + formatMemoryMb(maxMb)}</span>
      </div>
      {low && <div className="memory-caution">分配上限超过当前可用内存，建议调低或关闭其他程序。</div>}
    </div>
  );
}
