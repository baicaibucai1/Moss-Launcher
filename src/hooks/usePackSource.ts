import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  choosePackFile,
  connectServerAccount,
  enrollServerAccount,
  downloadServerPack,
  discoverMossServer,
  inspectPack,
  listServerPacks,
  type PackCatalog,
  type PackCatalogEntry,
  type PackInspection,
  type MossServerDescriptor,
  type ServerDiscoveryResult,
} from "../api";
import { errorMessage, isPackFilePath, serverPackErrorMessage } from "../lib/format";
import { createDiscoverySession } from "../lib/serverDiscoveryRequest";
import type { SelectedPack } from "../types";

type DiscoveryError = Extract<ServerDiscoveryResult, { status: "failed" }>["error"];

const validGameName = /^[A-Za-z0-9_]{3,16}$/;

export interface PackSourceController {
  cliUrl: string;
  setCliUrl: (value: string) => void;
  accessKey: string;
  setAccessKey: (value: string) => void;
  gameName: string;
  setGameName: (value: string) => void;
  gameNameError: string | null;
  boundName: string;
  recoveryCode: string;
  catalog: PackCatalog | null;
  catalogBusy: boolean;
  downloadingId: string | null;
  inspectBusy: boolean;
  discoveryBusy: boolean;
  discovery: MossServerDescriptor | null;
  discoveryError: DiscoveryError | null;
  detectServer: () => Promise<void>;
  dragActive: boolean;
  error: string | null;
  clearError: () => void;
  selectedPack: SelectedPack | null;
  clearSelectedPack: () => void;
  busy: boolean;
  scanCatalog: () => Promise<void>;
  downloadCatalogEntry: (entry: PackCatalogEntry) => Promise<void>;
  chooseLocalPack: () => Promise<void>;
  inspectPath: (path: string) => Promise<void>;
}

export function usePackSource({
  tauriRuntime,
  locked,
  onSelected,
  playerName,
  refreshAccounts,
  discoveryScope = "default",
}: {
  playerName: string;
  refreshAccounts: () => Promise<void>;
  tauriRuntime: boolean;
  locked: boolean;
  discoveryScope?: string;
  onSelected?: (inspection: PackInspection) => void;
}): PackSourceController {
  const [cliUrl, setCliUrlState] = useState("");
  const [accessKey, setAccessKeyState] = useState("");
  const [gameName, setGameNameState] = useState(() => {
    const preferred = playerName.trim();
    return validGameName.test(preferred) && preferred !== "Player"
      ? preferred
      : "Player_" + crypto.randomUUID().slice(0, 8);
  });
  const [nameTaken, setNameTaken] = useState(false);
  const gameNameError = !validGameName.test(gameName.trim())
    ? "请输入 3–16 位英文字母、数字或下划线"
    : nameTaken ? "这个游戏名已被使用，请换一个。邀请码仍然有效。" : null;
  const [boundName, setBoundName] = useState("");
  const [recoveryCode, setRecoveryCode] = useState("");
  const [catalog, setCatalog] = useState<PackCatalog | null>(null);
  const [catalogBusy, setCatalogBusy] = useState(false);
  const [downloadingId, setDownloadingId] = useState<string | null>(null);
  const [inspectBusy, setInspectBusy] = useState(false);
  const [discoveryBusy, setDiscoveryBusy] = useState(false);
  const [discovery, setDiscovery] = useState<MossServerDescriptor | null>(null);
  const [discoveryError, setDiscoveryError] = useState<DiscoveryError | null>(null);
  const [discoverySession] = useState(createDiscoverySession);
  const [dragActive, setDragActive] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [selectedPack, setSelectedPack] = useState<SelectedPack | null>(null);

  const lockedRef = useRef(locked);
  lockedRef.current = locked;
  const onSelectedRef = useRef(onSelected);
  onSelectedRef.current = onSelected;
  const acceptPathRef = useRef<(path: string) => void>(() => undefined);

  const busy =
    locked ||
    catalogBusy ||
    inspectBusy ||
    downloadingId !== null;

  useLayoutEffect(() => {
    setDiscoveryBusy(false);
    setDiscovery(null);
    setDiscoveryError(null);
    return () => discoverySession.reset();
  }, [discoveryScope, discoverySession]);

  const setCliUrl = useCallback((value: string) => {
    discoverySession.addressChanged();
    setDiscoveryBusy(false);
    setDiscovery(null);
    setDiscoveryError(null);
    setCliUrlState(value);
    setAccessKeyState("");
    setNameTaken(false);
    setBoundName("");
    setRecoveryCode("");
    setSelectedPack(null);
    setCatalog(null);
  }, [discoverySession]);

  const detectServer = useCallback(async () => {
    const request = discoverySession.begin(cliUrl);
    if (!request) return;
    setDiscoveryBusy(true);
    setDiscovery(null);
    setDiscoveryError(null);
    try {
      const result = await discoverMossServer(request.origin, request.expectedServerId);
      if (!discoverySession.isCurrent(request)) return;
      if (result.status === "found") {
        discoverySession.finish(request, result.descriptor.serverId);
        setDiscovery(result.descriptor);
      } else {
        discoverySession.finish(request);
        setDiscoveryError(result.error);
      }
    } catch {
      if (!discoverySession.finish(request)) return;
      setDiscoveryError({ code: "network", message: "服务器检测暂时不可用，请检查网络后重试。" });
    }
    setDiscoveryBusy(false);
  }, [cliUrl, discoverySession]);

  const setAccessKey = useCallback((value: string) => {
    setAccessKeyState(value);
    setNameTaken(false);
    setSelectedPack(null);
    setCatalog(null);
  }, []);

  const setGameName = (value: string) => {
    setGameNameState(value);
    setNameTaken(false);
  };

  const inspectPath = useCallback(
    async (path: string) => {
      if (lockedRef.current || !isPackFilePath(path)) {
        return;
      }

      setInspectBusy(true);
      setError(null);
      try {
        const inspection = await inspectPack(path);
        setSelectedPack({ path, inspection, ownerId: null });
        onSelectedRef.current?.(inspection);
      } catch (reason) {
        setError(errorMessage(reason));
      } finally {
        setInspectBusy(false);
      }
    },
    [],
  );

  acceptPathRef.current = (path) => {
    void inspectPath(path);
  };

  useEffect(() => {
    if (!tauriRuntime) {
      return;
    }

    let disposed = false;
    let unlisten: (() => void) | undefined;
    const handleDragDrop = (event: {
      payload: { type: string; paths?: string[] };
    }) => {
      if (document.querySelector("[data-mod-manager]")) {
        setDragActive(false);
        return;
      }
      if (event.payload.type === "enter" || event.payload.type === "over") {
        setDragActive(true);
        return;
      }
      if (event.payload.type === "leave") {
        setDragActive(false);
        return;
      }
      if (event.payload.type === "drop") {
        setDragActive(false);
        const path = (event.payload.paths ?? []).find(isPackFilePath);
        if (path) {
          acceptPathRef.current(path);
        } else {
          setError("请拖入 .mrpack 或 .zip 格式的整合包");
        }
      }
    };

    // Drag and drop is an optional convenience: a failure here must never take
    // the page down, so both the synchronous lookup and the async subscription
    // are guarded.
    try {
      void getCurrentWebview()
        .onDragDropEvent(handleDragDrop)
        .then((stop) => {
          if (disposed) {
            stop();
          } else {
            unlisten = stop;
          }
        })
        .catch((reason) => {
          console.warn("无法监听文件拖放", reason);
        });
    } catch (reason) {
      console.warn("无法监听文件拖放", reason);
    }

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [tauriRuntime]);

  const scanCatalog = useCallback(async () => {
    if (busy || !cliUrl.trim()) {
      return;
    }

    setCatalogBusy(true);
    setError(null);
    try {
      const address = cliUrl.trim();
      const url = address.includes("://") ? address : "https://" + address;
      const key = accessKey.trim();
      const invited = key.startsWith("mbi_");
      if (invited) {
        if (!/^mbi_[0-9a-f]{64}$/i.test(key)) {
          throw new Error("邀请码不完整，请重新复制服主发来的整段代码");
        }
        const connection = await connectServerAccount(url, null);
        if (connection.existingAccount) {
          setBoundName(connection.existingAccount.account.playerName);
        } else {
          if (gameNameError) return;
          const result = await enrollServerAccount(connection.cliUrl, gameName.trim(), null, key);
          setBoundName(result.account.account.playerName);
          setRecoveryCode(result.recoveryCode);
        }
        setAccessKeyState("");
        await refreshAccounts();
      }
      // Never send the invitation to the pack endpoint. Rust looks up the device
      // token for this exact URL even on retries or subsequent visits.
      const next = await listServerPacks(url, invited ? "" : key);
      setCatalog(next);
      if (next.packs.length === 0) {
        setError("服务器没有提供可下载的整合包");
      }
    } catch (reason) {
      setCatalog(null);
      if (/player name is already registered/i.test(errorMessage(reason))) {
        setNameTaken(true);
      } else {
        setError(serverPackErrorMessage(reason));
      }
    } finally {
      setCatalogBusy(false);
    }
  }, [accessKey, busy, cliUrl, gameName, gameNameError, refreshAccounts]);

  const downloadCatalogEntry = useCallback(
    async (entry: PackCatalogEntry) => {
      if (busy) {
        return;
      }

      setDownloadingId(entry.id);
      setError(null);
      try {
        const downloaded = await downloadServerPack(
          cliUrl.trim(),
          accessKey,
          entry.id,
        );
        const inspection = {
          ...downloaded.inspection,
          server: downloaded.server || downloaded.inspection.server,
        };
        setSelectedPack({
          path: downloaded.path,
          inspection,
          ownerId: downloaded.ownerId,
        });
        onSelectedRef.current?.(inspection);
      } catch (reason) {
        setError(serverPackErrorMessage(reason));
      } finally {
        setDownloadingId(null);
      }
    },
    [accessKey, busy, cliUrl],
  );

  const chooseLocalPack = useCallback(async () => {
    if (busy) {
      return;
    }
    try {
      const path = await choosePackFile();
      if (path) {
        await inspectPath(path);
      }
    } catch (reason) {
      setError(errorMessage(reason));
    }
  }, [busy, inspectPath]);

  const clearSelectedPack = useCallback(() => setSelectedPack(null), []);
  const clearError = useCallback(() => setError(null), []);

  return {
    cliUrl,
    setCliUrl,
    accessKey,
    setAccessKey,
    gameName,
    setGameName,
    gameNameError,
    boundName,
    recoveryCode,
    catalog,
    catalogBusy,
    downloadingId,
    inspectBusy,
    discoveryBusy,
    discovery,
    discoveryError,
    detectServer,
    dragActive,
    error,
    clearError,
    selectedPack,
    clearSelectedPack,
    busy,
    scanCatalog,
    downloadCatalogEntry,
    chooseLocalPack,
    inspectPath,
  };
}
