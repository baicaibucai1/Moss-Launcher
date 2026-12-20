import {
  cloneElement,
  isValidElement,
  useEffect,
  useId,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import {
  CheckIcon,
  ErrorIcon,
  InfoIcon,
  WarningIcon,
} from "./Icons";

export type Tone = "neutral" | "info" | "success" | "warning" | "danger";

const TONE_ICONS: Record<Exclude<Tone, "neutral">, typeof InfoIcon> = {
  info: InfoIcon,
  success: CheckIcon,
  warning: WarningIcon,
  danger: ErrorIcon,
};

export function StatusBadge({
  tone,
  label,
  pulse = false,
  title,
  className,
}: {
  tone: Tone;
  label: string;
  pulse?: boolean;
  title?: string;
  className?: string;
}) {
  const Icon = tone === "neutral" ? null : TONE_ICONS[tone];
  return (
    <span
      className={`status-badge status-badge-${tone}${pulse ? " is-pulsing" : ""}${
        className ? ` ${className}` : ""
      }`}
      title={title}
    >
      {Icon ? <Icon className="status-badge-icon" /> : <span className="status-badge-dot" />}
      <span className="status-badge-label">{label}</span>
    </span>
  );
}

export function PageHeader({
  kicker,
  title,
  description,
  actions,
}: {
  kicker?: string;
  title: string;
  description?: string;
  actions?: ReactNode;
}) {
  return (
    <header className="page-header">
      <div className="page-header-copy">
        {kicker ? <span className="page-kicker">{kicker}</span> : null}
        <h1 className="page-title">{title}</h1>
        {description ? <p className="page-description">{description}</p> : null}
      </div>
      {actions ? <div className="page-header-actions">{actions}</div> : null}
    </header>
  );
}

export function SectionCard({
  title,
  description,
  icon,
  actions,
  children,
  className,
  footer,
}: {
  title: string;
  description?: string;
  icon?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  className?: string;
  footer?: ReactNode;
}) {
  const headingId = useId();
  return (
    <section
      className={`section-card${className ? ` ${className}` : ""}`}
      aria-labelledby={headingId}
    >
      <div className="section-card-head">
        <div className="section-card-title">
          {icon ? <span className="section-card-icon">{icon}</span> : null}
          <div>
            <h2 id={headingId}>{title}</h2>
            {description ? <p>{description}</p> : null}
          </div>
        </div>
        {actions ? <div className="section-card-actions">{actions}</div> : null}
      </div>
      <div className="section-card-body">{children}</div>
      {footer ? <div className="section-card-foot">{footer}</div> : null}
    </section>
  );
}

export function EmptyState({
  title,
  description,
  icon,
  action,
}: {
  title: string;
  description: string;
  icon?: ReactNode;
  action?: ReactNode;
}) {
  return (
    <div className="empty-state">
      {icon ? <span className="empty-state-icon">{icon}</span> : null}
      <strong>{title}</strong>
      <p>{description}</p>
      {action ? <div className="empty-state-action">{action}</div> : null}
    </div>
  );
}

export function Notice({
  tone,
  title,
  children,
  action,
  role,
}: {
  tone: Exclude<Tone, "neutral">;
  title?: string;
  children?: ReactNode;
  action?: ReactNode;
  role?: "status" | "alert";
}) {
  const Icon = TONE_ICONS[tone];
  return (
    <div
      className={`notice notice-${tone}`}
      role={role ?? (tone === "danger" ? "alert" : "status")}
    >
      <Icon className="notice-icon" />
      <div className="notice-body">
        {title ? <strong className="notice-title">{title}</strong> : null}
        {children ? <div className="notice-text">{children}</div> : null}
      </div>
      {action ? <div className="notice-action">{action}</div> : null}
    </div>
  );
}

export function ProgressBar({
  value,
  label,
  indeterminate = false,
}: {
  value?: number | null;
  label?: string;
  indeterminate?: boolean;
}) {
  const clamped =
    typeof value === "number" && Number.isFinite(value)
      ? Math.min(100, Math.max(0, value))
      : null;
  const indeterminateBar = indeterminate || clamped === null;
  return (
    <div
      className={`progress${indeterminateBar ? " is-indeterminate" : ""}`}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={indeterminateBar ? undefined : (clamped ?? 0)}
      aria-valuetext={indeterminateBar ? "进行中" : `${Math.round(clamped ?? 0)}%`}
    >
      <span className="progress-track">
        <span
          className="progress-fill"
          style={indeterminateBar ? undefined : { width: `${clamped ?? 0}%` }}
        />
      </span>
    </div>
  );
}

export function Field({
  label,
  hint,
  error,
  children,
  htmlFor,
  labelHidden = false,
}: {
  label: string;
  hint?: string;
  error?: string | null;
  children: ReactNode;
  htmlFor?: string;
  labelHidden?: boolean;
}) {
  const id = useId();
  const fieldId = htmlFor ?? id;
  const hintId = `${fieldId}-hint`;
  const errorId = `${fieldId}-error`;
  const describedBy = [
    hint ? hintId : null,
    error ? errorId : null,
  ]
    .filter(Boolean)
    .join(" ");
  const control = isValidElement<{ id?: string; "aria-describedby"?: string; "aria-invalid"?: boolean }>(
    children,
  )
    ? cloneElement(children, {
        id: children.props.id ?? fieldId,
        ...(error ? { "aria-invalid": true } : {}),
        "aria-describedby":
          [children.props["aria-describedby"], describedBy]
            .filter(Boolean)
            .join(" ") || undefined,
      })
    : children;
  return (
    <div className="field">
      <label
        className={labelHidden ? "field-label visually-hidden" : "field-label"}
        htmlFor={htmlFor ?? fieldId}
      >
        {label}
      </label>
      {control}
      {hint ? (
        <span className="field-hint" id={hintId}>
          {hint}
        </span>
      ) : null}
      {error ? (
        <span className="field-error" id={errorId} role="alert">
          {error}
        </span>
      ) : null}
    </div>
  );
}

export function KeyValueList({
  items,
}: {
  items: Array<{ label: string; value: string; title?: string }>;
}) {
  return (
    <dl className="key-value-list">
      {items.map((item) => (
        <div className="key-value-row" key={item.label}>
          <dt>{item.label}</dt>
          <dd title={item.title}>{item.value}</dd>
        </div>
      ))}
    </dl>
  );
}

export function Skeleton({ rows = 3 }: { rows?: number }) {
  return (
    <div className="skeleton" aria-hidden="true">
      {Array.from({ length: rows }, (_, index) => (
        <span className="skeleton-row" key={index} />
      ))}
    </div>
  );
}

function updateModalStack() {
  const dialogs = Array.from(document.querySelectorAll<HTMLElement>(".modal-backdrop"));
  const root = document.getElementById("root");
  if (root) root.inert = dialogs.length > 0;
  dialogs.forEach((layer, index) => { layer.inert = index !== dialogs.length - 1; });
}

export function useModalBehaviour({
  open,
  onClose,
  initialFocusRef,
  dialogRef,
  closeOnEscape = true,
}: {
  open: boolean;
  onClose: () => void;
  initialFocusRef?: RefObject<HTMLElement | null>;
  dialogRef?: RefObject<HTMLElement | null>;
  closeOnEscape?: boolean;
}) {
  const fallbackRef = useRef<HTMLDivElement>(null);
  const scopeRef = dialogRef ?? fallbackRef;
  const closeHandler = useRef(onClose);
  const escapeEnabled = useRef(closeOnEscape);
  useEffect(() => {
    closeHandler.current = onClose;
    escapeEnabled.current = closeOnEscape;
  }, [onClose, closeOnEscape]);

  useEffect(() => {
    if (!open) {
      return;
    }

    const previouslyFocused = document.activeElement as HTMLElement | null;
    updateModalStack();

    const focusTarget = initialFocusRef?.current ?? scopeRef.current;
    if (focusTarget?.matches(":disabled")) scopeRef.current?.focus();
    else focusTarget?.focus({ preventScroll: true });

    const handleKeyDown = (event: KeyboardEvent) => {
      const dialogs = document.querySelectorAll('[role="dialog"][aria-modal="true"]');
      if (dialogs.length && dialogs[dialogs.length - 1] !== scopeRef.current) return;
      if (event.key === "Escape") {
        if (!escapeEnabled.current || event.isComposing || event.repeat) {
          return;
        }
        event.stopPropagation();
        event.preventDefault();
        closeHandler.current();
        return;
      }

      if (event.key !== "Tab") {
        return;
      }

      const scope = scopeRef.current;
      if (!scope) {
        return;
      }
      const focusables = Array.from(
        scope.querySelectorAll<HTMLElement>(
          "a[href], button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex='-1'])",
        ),
      ).filter((element) => element.offsetParent !== null);
      if (focusables.length === 0) {
        return;
      }

      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const active = document.activeElement as HTMLElement | null;
      if (event.shiftKey && (active === first || active === scope || !scope.contains(active))) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && (active === last || !scope.contains(active))) {
        event.preventDefault();
        first.focus();
      }
    };
    window.addEventListener("keydown", handleKeyDown, true);

    return () => {
      window.removeEventListener("keydown", handleKeyDown, true);
      updateModalStack();
      if (previouslyFocused?.isConnected && !previouslyFocused.closest("[inert]"))
        previouslyFocused.focus({ preventScroll: true });
    };
  }, [initialFocusRef, open, scopeRef]);
}

export function Modal({
  open,
  onClose,
  title,
  description,
  size = "medium",
  closeLabel = "关闭",
  closeDisabled = false,
  dirty = false,
  children,
  footer,
}: {
  open: boolean;
  onClose: () => void;
  title: string;
  description?: string;
  size?: "small" | "medium" | "large";
  closeLabel?: string;
  closeDisabled?: boolean;
  dirty?: boolean;
  children: ReactNode;
  footer?: ReactNode;
}) {
  const titleId = useId();
  const descriptionId = useId();
  const closeRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const [discarding, setDiscarding] = useState(false);
  const keepEditing = useRef<HTMLButtonElement>(null);
  const editTarget = useRef<HTMLElement | null>(null);
  function resumeEditing() {
    setDiscarding(false);
    const target = editTarget.current;
    if (target?.isConnected && !target.matches(":disabled")) target.focus({ preventScroll: true });
    else closeRef.current?.focus({ preventScroll: true });
  }
  useEffect(() => {
    if (!open || !dirty) setDiscarding(false);
    else if (discarding) keepEditing.current?.focus({ preventScroll: true });
  }, [open, dirty, discarding]);
  function requestClose() {
    if (closeDisabled) return;
    if (!dirty) onClose();
    else if (discarding) resumeEditing();
    else {
      const focused = document.activeElement;
      editTarget.current = focused instanceof HTMLElement && dialogRef.current?.contains(focused) ? focused : null;
      setDiscarding(true);
    }
  }
  useModalBehaviour({
    open,
    onClose: requestClose,
    initialFocusRef: closeRef,
    dialogRef,
    closeOnEscape: !closeDisabled,
  });

  if (!open) {
    return null;
  }

  // Rendered into <body> so the fixed backdrop is positioned against the
  // viewport even when an ancestor keeps a transform (page-enter animation).
  return createPortal(
    <div
      className="modal-backdrop"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !closeDisabled) {
          if (!discarding) requestClose();
        }
      }}
    >
      <div
        className={`modal modal-${size}`}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={description ? descriptionId : undefined}
        ref={dialogRef}
        tabIndex={-1}
      >
        <header className="modal-head">
          <div className="modal-head-copy">
            <h2 id={titleId}>{title}</h2>
            {description ? <p id={descriptionId}>{description}</p> : null}
          </div>
          <button
            ref={closeRef}
            className="modal-close"
            type="button"
            aria-label={closeLabel}
            disabled={closeDisabled}
            onClick={requestClose}
          >
            <span aria-hidden="true">×</span>
          </button>
        </header>
        {discarding && dirty && <div className="discard-strip" role="alert">
          <span>还有未保存的修改</span>
          <button className="text-button text-button-danger" type="button" disabled={closeDisabled} onClick={onClose}>放弃修改</button>
          <button className="button button-secondary" ref={keepEditing} type="button" onClick={resumeEditing}>继续编辑</button>
        </div>}
        <div className="modal-body">{children}</div>
        {footer ? <footer className="modal-foot">{footer}</footer> : null}
      </div>
    </div>,
    document.body,
  );
}
