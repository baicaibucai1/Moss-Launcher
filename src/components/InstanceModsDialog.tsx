import { lazy, Suspense } from "react";
import type { GameInstance } from "../api";
import { Spinner } from "./Icons";
import { Modal } from "./Primitives";

const Manager = lazy(() => import("./ModManager"));

export function InstanceModsDialog({
  instance,
  open,
  downloads,
  onClose,
}: {
  instance: GameInstance | null;
  open: boolean;
  downloads?: boolean;
  onClose: () => void;
}) {
  if (!open || !instance) return null;
  return (
    <Suspense
      fallback={
        <Modal open onClose={onClose} title="模组">
          <div className="loading-state" role="status"><Spinner /> 正在加载模组管理…</div>
        </Modal>
      }
    >
      <Manager downloads={downloads} key={instance.id} instance={instance} onClose={onClose} />
    </Suspense>
  );
}
