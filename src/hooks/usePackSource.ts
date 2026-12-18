import { useCallback, useEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  choosePackFile,
  downloadServerPack,
  inspectPack,
  listServerPacks,
  type PackCatalog,
  type PackCatalogEntry,
  type PackInspection,
} from "../api";
import { errorMessage, isPackFilePath, serverPackErrorMessage } from "../lib/format";
import type { SelectedPack } from "../types";

export interface PackSourceController {
  cliUrl: string;
  setCliUrl: (value: string) => void;
  accessKey: string;
  setAccessKey: (value: string) => void;
  catalog: PackCatalog | null;
  catalogBusy: boolean;
  downloadingId: string | null;
  inspectBusy: boolean;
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
}: {
  tauriRuntime: boolean;
  locked: boolean;
  onSelected?: (inspection: PackInspection) => void;
}): PackSourceController {
  const [cliUrl, setCliUrlState] = useState("");
  const [accessKey, setAccessKeyState] = useState("");
  const [catalog, setCatalog] = useState<PackCatalog | null>(null);
  const [catalogBusy, setCatalogBusy] = useState(false);
  const [downloadingId, setDownloadingId] = useState<string | null>(null);
  const [inspectBusy, setInspectBusy] = useState(false);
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

  const setCliUrl = useCallback((value: string) => {
    setCliUrlState(value);
    setCatalog(null);
  }, []);

  const setAccessKey = useCallback((value: string) => {
    setAccessKeyState(value);
    setCatalog(null);
  }, []);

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
      const next = await listServerPacks(cliUrl.trim(), accessKey);
      setCatalog(next);
      if (next.packs.length === 0) {
        setError("服务器没有提供可下载的整合包");
      }
    } catch (reason) {
      setCatalog(null);
      setError(serverPackErrorMessage(reason));
    } finally {
      setCatalogBusy(false);
    }
  }, [accessKey, busy, cliUrl]);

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
        setSelectedPack({
          path: downloaded.path,
          inspection: downloaded.inspection,
          ownerId: downloaded.ownerId,
        });
        onSelectedRef.current?.(downloaded.inspection);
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
    catalog,
    catalogBusy,
    downloadingId,
    inspectBusy,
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
