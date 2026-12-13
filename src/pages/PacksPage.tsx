import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  choosePackDestination,
  exportInstancePack,
  type PackInspection,
} from "../api";
import { usePackSource } from "../hooks/usePackSource";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatBytes, instanceInitial } from "../lib/format";
import {
  DownloadIcon,
  PackageIcon,
  RefreshIcon,
  ServerIcon,
  UploadIcon,
  WarningIcon,
} from "../components/Icons";
import {
  EmptyState,
  Field,
  Modal,
  Notice,
  PageHeader,
  SectionCard,
  StatusBadge,
} from "../components/Primitives";
import { PackInspectionPanel } from "../components/PackInspectionPanel";
import { Spinner } from "../components/Icons";

type CreateStep = "basics" | "source" | "review";

const STEP_LABELS: Array<{ id: CreateStep; label: string }> = [
  { id: "basics", label: "名称与服务器" },
  { id: "source", label: "包来源" },
  { id: "review", label: "安装预览与确认" },
];

export function PacksPage({ controller }: { controller: LauncherController }) {
  const {
    tauriRuntime,
    activeInstance,
    status,
    instanceBusy,
    instanceError,
    clearInstanceError,
    handleCreateInstance,
    handleInstallPackInstance,
    busy,
    phase,
  } = controller;

  const locked = instanceBusy || busy !== null || phase !== "idle";
  const curseforgeKeyConfigured = status?.curseforgeKeyConfigured ?? false;

  const [name, setName] = useState("");
  const [server, setServer] = useState("");
  const [step, setStep] = useState<CreateStep>("basics");
  const [inspectOpen, setInspectOpen] = useState(false);
  const [installPending, setInstallPending] = useState(false);
  const [localError, setLocalError] = useState<string | null>(null);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [blankConfirmOpen, setBlankConfirmOpen] = useState(false);

  const catalogServerRef = useRef("");

  const handlePackSelected = useCallback((inspection: PackInspection) => {
    setName((current) => (current.trim() ? current : inspection.name));
    setServer((current) =>
      current.trim()
        ? current
        : (inspection.server ?? catalogServerRef.current ?? ""),
    );
  }, []);

  const packSource = usePackSource({
    tauriRuntime,
    locked: locked || installPending,
    onSelected: handlePackSelected,
  });

  catalogServerRef.current = packSource.catalog?.server?.trim() ?? "";

  const selectedPack = packSource.selectedPack;
  const embeddedServer = selectedPack?.inspection.server?.trim() ?? "";
  const catalogServer = packSource.catalog?.server?.trim() ?? "";
  const effectiveServer = server.trim() || embeddedServer || catalogServer;
  const curseforgeBlocked =
    selectedPack?.inspection.format === "curseForge" &&
    !curseforgeKeyConfigured;
  const installSupported = selectedPack?.inspection.installSupported ?? false;

  const [includeUserFiles, setIncludeUserFiles] = useState(false);
  const [exportBusy, setExportBusy] = useState(false);
  const [exportMessage, setExportMessage] = useState<string | null>(null);

  useEffect(() => {
    setLocalError(null);
  }, [step]);

  const visibleError = localError ?? packSource.error ?? instanceError;

  const canContinueBasics = name.trim().length > 0;

  const stepValid = useMemo(() => {
    if (step === "basics") {
      return canContinueBasics;
    }
    if (step === "source") {
      return Boolean(selectedPack);
    }
    return (
      canContinueBasics &&
      Boolean(selectedPack) &&
      installSupported &&
      !curseforgeBlocked
    );
  }, [
    canContinueBasics,
    curseforgeBlocked,
    installSupported,
    selectedPack,
    step,
  ]);

  const handleExport = async () => {
    if (!tauriRuntime || locked || exportBusy || !activeInstance) {
      return;
    }

    setLocalError(null);
    setExportMessage(null);
    try {
      const safeName =
        activeInstance.name
          .replace(/[\\/:*?"<>|]/g, "-")
          .replace(/\s+/g, " ")
          .trim()
          .slice(0, 80) || "Mossbridge 实例";
      const destination = await choosePackDestination(`${safeName}.mrpack`);
      if (!destination) {
        return;
      }

      setExportBusy(true);
      const report = await exportInstancePack({
        destination,
        includeUserFiles,
      });
      setExportMessage(
        `已导出 ${report.fileCount} 个文件（${formatBytes(report.bytes)}）：${report.path}`,
      );
    } catch (reason) {
      setLocalError(errorMessage(reason));
    } finally {
      setExportBusy(false);
    }
  };

  const handleInstall = async () => {
    if (
      locked ||
      installPending ||
      !selectedPack ||
      !installSupported ||
      curseforgeBlocked ||
      !name.trim()
    ) {
      return;
    }

    setLocalError(null);
    setInstallPending(true);
    try {
      const ok = await handleInstallPackInstance(
        {
          name: name.trim(),
          server: effectiveServer,
          packPath: selectedPack.path,
          ownerId: selectedPack.ownerId,
        },
        selectedPack.inspection.loader?.kind ?? null,
      );
      if (ok) {
        setName("");
        setServer("");
        setStep("basics");
        packSource.clearSelectedPack();
      }
    } finally {
      setInstallPending(false);
    }
  };

  const handleCreateBlank = async () => {
    if (locked || !name.trim()) {
      return;
    }
    setLocalError(null);
    const ok = await handleCreateInstance(name.trim(), effectiveServer);
    if (ok) {
      setName("");
      setServer("");
      setStep("basics");
    }
  };

  return (
    <div className="page page-packs">
      <PageHeader
        kicker="PACKS"
        title="整合包"
        description="从服务器目录获取整合包，或导入本地 .mrpack / .zip。先完成包体检查，再确认安装。"
      />

      {!tauriRuntime ? (
        <Notice tone="info" title="浏览器预览模式">
          整合包识别、下载与导出需要在桌面应用中完成。
        </Notice>
      ) : null}

      {locked ? (
        <Notice tone="warning" title="当前任务进行中">
          游戏运行或任务进行中时不能安装整合包。
        </Notice>
      ) : null}

      <SectionCard
        title="服务器整合包目录"
        description="通过 server-cli 暴露的目录读取可用整合包"
        icon={<ServerIcon />}
      >
        <div className="form-grid">
          <Field
            label="CLI 地址"
            hint="HTTP 仅适合内网，公网请使用 HTTPS 反向代理"
          >
            <input
              type="text"
              value={packSource.cliUrl}
              maxLength={512}
              placeholder="http://host:35384"
              autoComplete="off"
              spellCheck={false}
              disabled={packSource.busy}
              onChange={(event) => packSource.setCliUrl(event.target.value)}
            />
          </Field>
          <Field label="访问密钥" hint="留空表示不需要鉴权">
            <input
              type="password"
              value={packSource.accessKey}
              maxLength={512}
              placeholder="可留空"
              autoComplete="off"
              disabled={packSource.busy}
              onChange={(event) => packSource.setAccessKey(event.target.value)}
            />
          </Field>
        </div>
        <div className="section-actions">
          <button
            className="button button-secondary"
            type="button"
            disabled={packSource.busy || !packSource.cliUrl.trim()}
            onClick={() => void packSource.scanCatalog()}
          >
            {packSource.catalogBusy ? (
              <>
                <Spinner />
                正在读取目录
              </>
            ) : (
              <>
                <RefreshIcon />
                扫描服务器整合包
              </>
            )}
          </button>
          {packSource.catalog ? (
            <StatusBadge
              tone={packSource.catalog.packs.length > 0 ? "success" : "warning"}
              label={`${packSource.catalog.packs.length} 个可用整合包`}
            />
          ) : null}
        </div>

        {packSource.catalog && packSource.catalog.packs.length > 0 ? (
          <ul className="pack-catalog" aria-label="服务器整合包目录">
            {packSource.catalog.packs.map((entry) => (
              <li className="pack-catalog-row" key={entry.id}>
                <span className="pack-catalog-mark" aria-hidden="true">
                  <PackageIcon />
                </span>
                <span className="pack-catalog-copy">
                  <strong>{entry.name}</strong>
                  <span>
                    {entry.fileName} · {formatBytes(entry.size)}
                  </span>
                </span>
                <button
                  className="button button-secondary"
                  type="button"
                  disabled={packSource.busy}
                  aria-label={`下载并选择 ${entry.name}`}
                  onClick={() => void packSource.downloadCatalogEntry(entry)}
                >
                  {packSource.downloadingId === entry.id ? (
                    <>
                      <Spinner />
                      下载中
                    </>
                  ) : (
                    <>
                      <DownloadIcon />
                      下载并选择
                    </>
                  )}
                </button>
              </li>
            ))}
          </ul>
        ) : null}
      </SectionCard>

      <SectionCard
        title="本地整合包"
        description="支持 Modrinth、CurseForge 与完整实例 ZIP"
        icon={<PackageIcon />}
      >
        <button
          className={`pack-dropzone${packSource.dragActive ? " is-dragging" : ""}`}
          type="button"
          disabled={!tauriRuntime || packSource.busy}
          onClick={() => void packSource.chooseLocalPack()}
        >
          <span className="pack-dropzone-icon" aria-hidden="true">
            {packSource.inspectBusy ? <Spinner /> : <PackageIcon />}
          </span>
          <span className="pack-dropzone-copy">
            <strong>
              {packSource.inspectBusy
                ? "正在识别整合包"
                : selectedPack
                  ? "更换整合包"
                  : "拖入 .mrpack / .zip，或点击选择"}
            </strong>
            <small>文件只会被读取识别，不会执行包内程序</small>
          </span>
        </button>

        {selectedPack ? (
          <div className="selected-pack">
            <div className="selected-pack-head">
              <div>
                <span>已选择整合包</span>
                <strong>
                  {selectedPack.inspection.name} {selectedPack.inspection.version}
                </strong>
              </div>
              <div className="selected-pack-actions">
                <button
                  className="text-button"
                  type="button"
                  onClick={() => setInspectOpen(true)}
                >
                  查看识别详情
                </button>
                <button
                  className="text-button"
                  type="button"
                  disabled={locked}
                  onClick={() => packSource.clearSelectedPack()}
                >
                  移除
                </button>
              </div>
            </div>
            <div className="selected-pack-meta">
              <span>MC {selectedPack.inspection.gameVersion ?? "未声明"}</span>
              <span>{selectedPack.inspection.fileCount} 个文件</span>
              <span>{selectedPack.inspection.overrideCount} 个覆盖文件</span>
              {selectedPack.inspection.packageCount > 0 ? (
                <span>{selectedPack.inspection.packageCount} 个文件引用</span>
              ) : null}
              {embeddedServer ? <span>服务器 {embeddedServer}</span> : null}
            </div>
            {!selectedPack.inspection.installSupported ? (
              <Notice tone="danger" title="当前包无法安装">
                {selectedPack.inspection.installBlockedReason ??
                  "当前格式仅支持识别"}
              </Notice>
            ) : null}
            {curseforgeBlocked ? (
              <Notice tone="warning" title="缺少 CurseForge API key">
                尚未配置 CurseForge API key。请先在设置中保存，再创建此实例。
              </Notice>
            ) : null}
          </div>
        ) : null}
      </SectionCard>

      <SectionCard
        title="创建实例"
        description="分三步完成：名称与服务器、包来源、安装预览与确认"
        icon={<UploadIcon />}
      >
        <ol className="stepper" aria-label="创建实例步骤">
          {STEP_LABELS.map((item, index) => {
            const active = step === item.id;
            const done =
              STEP_LABELS.findIndex((candidate) => candidate.id === step) > index;
            return (
              <li key={item.id}>
                <button
                  className={`stepper-item${active ? " is-active" : ""}${
                    done ? " is-done" : ""
                  }`}
                  type="button"
                  aria-current={active ? "step" : undefined}
                  disabled={locked}
                  onClick={() => setStep(item.id)}
                >
                  <span className="stepper-index">{index + 1}</span>
                  <span>{item.label}</span>
                </button>
              </li>
            );
          })}
        </ol>

        {step === "basics" ? (
          <div className="step-panel">
            <div className="form-grid">
              <Field label="实例名称" hint="最多 40 个字符">
                <input
                  type="text"
                  value={name}
                  maxLength={40}
                  placeholder={`例如：${activeInstance?.name ?? "朋友的新服"}`}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={locked}
                  onChange={(event) => setName(event.target.value)}
                />
              </Field>
              <Field
                label="服务器地址"
                hint={
                  embeddedServer
                    ? `已从整合包读取：${embeddedServer}`
                    : "例如 play.example.com:25565"
                }
              >
                <input
                  type="text"
                  value={server}
                  maxLength={255}
                  placeholder="play.example.com:25565"
                  autoComplete="off"
                  spellCheck={false}
                  disabled={locked}
                  onChange={(event) => setServer(event.target.value)}
                />
              </Field>
            </div>
          </div>
        ) : null}

        {step === "source" ? (
          <div className="step-panel">
            {selectedPack ? (
              <PackInspectionPanel inspection={selectedPack.inspection} compact />
            ) : (
              <EmptyState
                title="尚未选择整合包"
                description="从上方服务器目录下载，或拖入本地 .mrpack / .zip。"
                icon={<PackageIcon />}
              />
            )}
          </div>
        ) : null}

        {step === "review" ? (
          <div className="step-panel">
            {selectedPack ? (
              <>
                <PackInspectionPanel inspection={selectedPack.inspection} />
                <dl className="key-value-list review-summary">
                  <div className="key-value-row">
                    <dt>实例名称</dt>
                    <dd>{name.trim() || "未填写"}</dd>
                  </div>
                  <div className="key-value-row">
                    <dt>服务器地址</dt>
                    <dd>
                      {effectiveServer || "未绑定（启动到单人游戏主界面）"}
                    </dd>
                  </div>
                  <div className="key-value-row">
                    <dt>包文件</dt>
                    <dd title={selectedPack.path}>{selectedPack.path}</dd>
                  </div>
                </dl>
                {curseforgeBlocked ? (
                  <Notice tone="warning" title="缺少 CurseForge API key">
                    请先在设置中保存 CurseForge API key，再确认安装。
                  </Notice>
                ) : null}
              </>
            ) : (
              <EmptyState
                title="尚未选择整合包"
                description="返回上一步选择包来源，或直接创建空白实例。"
                icon={<PackageIcon />}
                action={
                  <button
                    className="button button-secondary"
                    type="button"
                    onClick={() => setStep("source")}
                  >
                    选择包来源
                  </button>
                }
              />
            )}
          </div>
        ) : null}

        {visibleError ? (
          <Notice tone="danger" title="操作失败" role="alert">
            {visibleError}
            <button
              className="text-button"
              type="button"
              onClick={() => {
                setLocalError(null);
                packSource.clearError();
                clearInstanceError();
              }}
            >
              清除
            </button>
          </Notice>
        ) : null}

        {installPending ? (
          <Notice tone="info" title="正在创建实例并安装整合包">
            请保持启动器开启，安装完成后会自动切换到新实例。
          </Notice>
        ) : null}

        <div className="step-actions">
          {step !== "basics" ? (
            <button
              className="button button-secondary"
              type="button"
              disabled={locked || installPending}
              onClick={() =>
                setStep(step === "review" ? "source" : "basics")
              }
            >
              上一步
            </button>
          ) : null}

          {step !== "review" ? (
            <button
              className="button button-primary"
              type="button"
              disabled={!stepValid || locked}
              onClick={() => setStep(step === "basics" ? "source" : "review")}
            >
              下一步
            </button>
          ) : (
            <button
              className="button button-primary"
              type="button"
              disabled={!stepValid || locked || installPending}
              onClick={() => setConfirmOpen(true)}
            >
              {installPending ? (
                <>
                  <Spinner />
                  正在创建并安装
                </>
              ) : (
                <>
                  <DownloadIcon />
                  创建实例并安装
                </>
              )}
            </button>
          )}

          <button
            className="text-button"
            type="button"
            disabled={locked || !name.trim()}
            onClick={() => setBlankConfirmOpen(true)}
          >
            仅创建空白实例
          </button>
        </div>
      </SectionCard>

      <SectionCard
        title="导出当前实例"
        description={
          activeInstance
            ? `将「${activeInstance.name}」整理为可重新导入的 .mrpack`
            : "没有可导出的实例"
        }
        icon={<UploadIcon />}
      >
        {activeInstance ? (
          <>
            <label className="checkbox">
              <input
                type="checkbox"
                checked={includeUserFiles}
                disabled={locked || exportBusy}
                onChange={(event) => setIncludeUserFiles(event.target.checked)}
              />
              <span>包含存档、选项与服务器列表</span>
            </label>
            <div className="section-actions">
              <button
                className="button button-secondary"
                type="button"
                disabled={!tauriRuntime || locked || exportBusy}
                onClick={() => void handleExport()}
              >
                {exportBusy ? (
                  <>
                    <Spinner />
                    正在导出
                  </>
                ) : (
                  <>
                    <DownloadIcon />
                    导出 .mrpack
                  </>
                )}
              </button>
              <span className="muted-note">
                <span className="instance-row-mark" aria-hidden="true">
                  {instanceInitial(activeInstance.name)}
                </span>
                {activeInstance.name}
              </span>
            </div>
            {exportMessage ? (
              <Notice tone="success" title="导出完成">
                {exportMessage}
              </Notice>
            ) : null}
          </>
        ) : (
          <EmptyState
            title="没有可导出的实例"
            description="创建或切换到一个实例后再导出。"
            icon={<WarningIcon />}
          />
        )}
      </SectionCard>

      <Modal
        open={inspectOpen && Boolean(selectedPack)}
        onClose={() => setInspectOpen(false)}
        title="整合包识别结果"
        description={selectedPack?.inspection.fileName}
        size="large"
        closeLabel="关闭整合包识别结果"
      >
        {selectedPack ? (
          <PackInspectionPanel inspection={selectedPack.inspection} />
        ) : null}
      </Modal>

      <Modal
        open={confirmOpen}
        onClose={() => setConfirmOpen(false)}
        title="确认创建实例并安装整合包"
        description="安装会在实例目录写入客户端文件，并自动切换到新实例。"
        size="small"
        closeLabel="取消安装"
        closeDisabled={installPending}
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              disabled={installPending}
              onClick={() => setConfirmOpen(false)}
            >
              取消
            </button>
            <button
              className="button button-primary"
              type="button"
              disabled={installPending}
              onClick={() => {
                setConfirmOpen(false);
                void handleInstall();
              }}
            >
              {installPending ? (
                <>
                  <Spinner />
                  正在创建并安装
                </>
              ) : (
                <>
                  <DownloadIcon />
                  确认安装
                </>
              )}
            </button>
          </>
        }
      >
        <dl className="key-value-list">
          <div className="key-value-row">
            <dt>实例名称</dt>
            <dd>{name.trim()}</dd>
          </div>
          <div className="key-value-row">
            <dt>服务器地址</dt>
            <dd>{effectiveServer || "未绑定（启动到单人游戏主界面）"}</dd>
          </div>
          <div className="key-value-row">
            <dt>整合包</dt>
            <dd>
              {selectedPack
                ? `${selectedPack.inspection.name} ${selectedPack.inspection.version}`
                : "未选择"}
            </dd>
          </div>
          <div className="key-value-row">
            <dt>文件规模</dt>
            <dd>
              {selectedPack
                ? `${selectedPack.inspection.fileCount} 个文件 · ${formatBytes(
                    selectedPack.inspection.totalDownloadBytes,
                  )} 下载`
                : "—"}
            </dd>
          </div>
        </dl>
        <p className="muted-note">
          安装过程不会执行包内程序。失败时会自动回滚新建的实例。
        </p>
      </Modal>

      <Modal
        open={blankConfirmOpen}
        onClose={() => setBlankConfirmOpen(false)}
        title="确认创建空白实例"
        description="空白实例不包含整合包文件，首次启动时会下载原版客户端。"
        size="small"
        closeLabel="取消创建"
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              onClick={() => setBlankConfirmOpen(false)}
            >
              取消
            </button>
            <button
              className="button button-primary"
              type="button"
              onClick={() => {
                setBlankConfirmOpen(false);
                void handleCreateBlank();
              }}
            >
              创建实例
            </button>
          </>
        }
      >
        <dl className="key-value-list">
          <div className="key-value-row">
            <dt>实例名称</dt>
            <dd>{name.trim()}</dd>
          </div>
          <div className="key-value-row">
            <dt>服务器地址</dt>
            <dd>{effectiveServer || "未绑定（启动到单人游戏主界面）"}</dd>
          </div>
        </dl>
      </Modal>
    </div>
  );
}
