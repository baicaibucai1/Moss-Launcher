import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { guestPresentation, guestSession, type GuestPresentation, type GuestState, type TrustedServerSource } from "../api";
import {
  guestConfirmation, guestError, guestPurpose, guestRequests, guestStatus,
  type GuestRequest,
} from "../lib/guestSession";
import { GuestReleasePreview } from "./GuestReleasePreview";
import { Field, Notice } from "./Primitives";

export function GuestSessionPanel({ source: { origin, serverId }, allowLogin, releasesAvailable }: {
  source: TrustedServerSource;
  allowLogin: boolean;
  releasesAvailable: boolean;
}) {
  const source = useMemo(() => ({ origin, serverId }), [origin, serverId]);
  const [name, setName] = useState("");
  const [summary, setSummary] = useState<GuestState | null>(null);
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
      {active && (
        <GuestAnnouncements key={summary.presentationGeneration} source={source}
          generation={summary.presentationGeneration} expiresAt={summary.expiresAt}
          refreshStatus={() => void run({ action: "status" })} />
      )}
      {active && allowLogin && releasesAvailable && (
        <GuestReleasePreview key={"release-" + summary.releaseGeneration} source={source}
          generation={summary.releaseGeneration} expiresAt={summary.expiresAt}
          refreshStatus={() => void run({ action: "status" })} />
      )}
    </Notice>
  );
}

export function GuestAnnouncements({ source, generation, expiresAt, refreshStatus }: {
  refreshStatus: () => void;
  source: TrustedServerSource;
  generation?: string;
  expiresAt: number;
}) {
  const pending = useRef<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [content, setContent] = useState<GuestPresentation | null>(null);
  const [failure, setFailure] = useState("");
  const [clock, setClock] = useState(Date.now);

  useLayoutEffect(() => () => {
    const requestId = pending.current;
    pending.current = null;
    if (requestId) void guestSession(source, { action: "cancelRead", requestId }).catch(() => undefined);
  }, [source, generation]);

  // Local expiry only. Never fetch announcements from a timer or on mount.
  useEffect(() => {
    const next = Math.min(expiresAt, ...(content?.announcements ?? []).map(item => item.expiresAt ?? expiresAt));
    const timer = window.setTimeout(() => {
      const now = Date.now();
      setClock(now);
      setContent(previous => previous && now < expiresAt * 1000 ? visibleText(previous, now) : null);
    }, Math.max(1, next * 1000 - Date.now()));
    return () => window.clearTimeout(timer);
  }, [content, expiresAt]);

  async function read() {
    if (!generation || pending.current || Date.now() >= expiresAt * 1000) return;
    const requestId = crypto.randomUUID();
    pending.current = requestId;
    setLoading(true);
    setFailure("");
    setContent(null);
    try {
      const result = await guestPresentation(source, generation, requestId);
      const now = Date.now();
      if (pending.current !== requestId || now >= expiresAt * 1000) return;
      setClock(now);
      setContent(visibleText(result, now));
    } catch (reason) {
      if (pending.current === requestId) {
        setFailure(presentationError(reason));
        if (["sessionExpired", "unauthorized", "policy", "identity", "unavailable"].includes(String(reason))) {
          refreshStatus();
        }
      }
    } finally {
      if (pending.current === requestId) {
        pending.current = null;
        setLoading(false);
      }
    }
  }

  if (clock >= expiresAt * 1000) return null;
  if (!generation) return <p>当前游客会话未获公告读取权限。</p>;
  return (
    <section aria-label="服务器公告" aria-busy={loading}>
      <button className="text-button" type="button" disabled={loading} onClick={() => void read()}>
        {loading ? "正在读取公告…" : content ? "刷新公告" : "查看服务器公告"}
      </button>
      {failure && <p>{failure} 仍可使用本地实例。</p>}
      {content && <AnnouncementText content={content} />}
    </section>
  );
}

export function presentationError(reason: unknown) {
  switch (reason) {
    case "sessionExpired": return "游客会话已失效，请重新登录。";
    case "unauthorized": case "policy": case "unavailable": return "当前会话无权读取公告。";
    case "source": case "identity": case "cancelled": return "来源或会话已变化，请重新检测。";
    case "invalid": return "服务器返回的公告格式无效。";
    case "busy": return "公告正在读取，请稍后再试。";
    default: return "无法连接公告服务，请检查网络后重试。";
  }
}

export function visibleText(content: GuestPresentation, now: number): GuestPresentation {
  return { ...content, announcements: content.announcements.filter(item => item.expiresAt === null || item.expiresAt * 1000 > now) };
}

export function AnnouncementText({ content }: { content: GuestPresentation }) {
  return (
    <div style={{ overflowWrap: "anywhere", maxHeight: "20rem", overflowY: "auto" }}>
      <strong>{content.displayName}</strong>
      {content.announcements.length === 0 && <p>暂无公告。</p>}
      {content.announcements.map(({ title, body }, index) => (
        <article key={index}>
          <h4>{title}</h4>
          <p style={{ whiteSpace: "pre-wrap" }}>{body}</p>
        </article>
      ))}
    </div>
  );
}
