import { useCallback, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { guestSession, type TrustedServerSource } from "../api";
import {
  guestConfirmation, guestError, guestPurpose, guestRequests, guestStatus,
  type GuestRequest, type GuestSummary,
} from "../lib/guestSession";
import { Field, Notice } from "./Primitives";

export function GuestSessionPanel({ source: { origin, serverId }, allowLogin }: {
  source: TrustedServerSource;
  allowLogin: boolean;
}) {
  const source = useMemo(() => ({ origin, serverId }), [origin, serverId]);
  const [name, setName] = useState("");
  const [summary, setSummary] = useState<GuestSummary | null>(null);
  const [error, setError] = useState("");
  const [requests] = useState(guestRequests);
  const run = useCallback(async (request: GuestRequest) => {
    if (!requests.begin(request)) return;
    setError("");
    if (request.action === "login") setSummary({ status: "signingIn" });
    if (request.action === "logout") setSummary({ status: "signingOut" });
    try {
      const result = await guestSession(source, request);
      if (requests.finish(request)) setSummary(result);
    } catch (reason) {
      if (!requests.finish(request)) return;
      setSummary(null);
      setError(guestError(reason));
    }
  }, [requests, source]);

  useLayoutEffect(() => {
    void run({ action: "status" });
    return () => {
      const requestId = requests.reset();
      if (requestId) void guestSession(source, { action: "cancel", requestId }).catch(() => undefined);
    };
  }, [requests, run, source]);

  // Local queries only. Another panel may have logged out or revoked the source.
  useEffect(() => {
    if (!summary) return;
    const delay = summary.status === "signedIn"
      ? Math.min(5000, Math.max(100, summary.expiresAt * 1000 - Date.now()))
      : summary.status === "signingIn" || summary.status === "signingOut" ? 750 : null;
    if (delay === null) return;
    const timer = window.setTimeout(() => void run({ action: "status" }), delay);
    return () => window.clearTimeout(timer);
  }, [run, summary]);

  const valid = /^[A-Za-z0-9_]{3,16}$/.test(name);
  const active = summary?.status === "signedIn";
  const pending = summary?.status === "signingIn" || summary?.status === "signingOut";
  if (!allowLogin && !active && !pending && summary?.status !== "logoutUnconfirmed" && !error) return null;
  return (
    <Notice title="V2 游客会话" tone={error || summary?.status === "logoutUnconfirmed" ? "warning" : "info"}>
      <p>{error || (summary ? guestStatus(summary) : "正在读取本机会话…")}</p>
      <p><code>{source.origin}</code> · <code>{source.serverId}</code></p>
      <p>{guestPurpose}</p>
      {allowLogin && summary && !active && !pending && (
        <Field label="游客玩家名" hint="3–16 位英文字母、数字或下划线，与已绑定账户无关。">
          <input value={name} onChange={(e) => setName(e.target.value)} maxLength={16}
            autoComplete="off" spellCheck={false} aria-invalid={!!name && !valid} />
        </Field>
      )}
      <div className="section-actions">
        {error ? (
          <button type="button" className="text-button" onClick={() => void run({ action: "status" })}>刷新本机状态</button>
        ) : active ? (
          <button type="button" className="button button-secondary" onClick={() => void run({ action: "logout" })}>注销游客会话</button>
        ) : allowLogin && !pending && summary ? (
          <button type="button" className="button button-secondary" disabled={!valid} onClick={() => {
            if (window.confirm(guestConfirmation(source, name))) {
              void run({ action: "login", playerName: name, requestId: crypto.randomUUID() });
            }
          }}>以游客身份登录</button>
        ) : null}
      </div>
    </Notice>
  );
}
