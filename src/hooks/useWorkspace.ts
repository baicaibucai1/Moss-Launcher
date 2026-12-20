import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore, type SetStateAction } from "react";
import type { PageId } from "../types";

export const pageTitles = {
  overview: "首页", instances: "实例列表", friends: "好友联机",
  activity: "下载与任务", settings: "设置", account: "账户",
} satisfies Record<PageId, string>;

export type SettingsGroup = "appearance" | "server" | "preferences" | "curseforge" | "update" | "memory" | "environment";
export type Navigate = (page: PageId, group?: SettingsGroup) => void;
type Feedback = { text: string; tone: "success" | "info" | "danger"; page?: PageId };
// A pending save may finish after its form was unmounted and reopened.
// Keep a single copy per window and notify only controls using that key.
class ViewValues {
  private data = new Map<string, unknown>();
  private listeners = new Map<string, Set<() => void>>();

  subscribe(key: string, listener: () => void) {
    const group = this.listeners.get(key) ?? new Set<() => void>();
    this.listeners.set(key, group);
    group.add(listener);
    return () => {
      group.delete(listener);
      if (!group.size) this.listeners.delete(key);
    };
  }
  get<T>(key: string, initial: T): T {
    return this.data.has(key) ? this.data.get(key) as T : initial;
  }
  set(key: string, value: unknown) {
    if (value == null || value === "") this.data.delete(key);
    else this.data.set(key, value);
    this.listeners.get(key)?.forEach(listener => listener());
  }
}
type Workspace = {
  values: ViewValues;
  notify: (text: string, tone?: Feedback["tone"], page?: PageId) => void;
};
export const WorkspaceContext = createContext<Workspace | null>(null);
export function useWorkspace() {
  const workspace = useContext(WorkspaceContext);
  if (!workspace) throw new Error("工作区未初始化");
  return workspace;
}

export function useViewState<T>(key: string, initial: T) {
  const { values } = useWorkspace();
  const subscribe = useCallback((listener: () => void) => values.subscribe(key, listener), [values, key]);
  const value = useSyncExternalStore(subscribe, () => values.get(key, initial));
  const setValue = useCallback((next: SetStateAction<T>) => {
    values.set(key, typeof next === "function"
      ? (next as (current: T) => T)(values.get(key, initial)) : next);
  }, [values, key, initial]);
  return [value, setValue] as const;
}

type Entry = { page: PageId; scroll: number; pickingForRoom?: boolean };
export function useNavigation(preview: boolean) {
  const mainRef = useRef<HTMLElement>(null);
  const [feedback, setFeedback] = useState<Feedback | null>(null);
  const [workspace] = useState<Workspace>(() => ({
    values: new ViewValues(),
    notify: (text, tone = "success", page) => setFeedback({ text, tone, page }),
  }));
  const [route, setRoute] = useState(() => {
    const initial = location.hash.slice(1);
    const page = Object.hasOwn(pageTitles, initial) ? initial as PageId : "overview";
    return { entries: [{ page, scroll: 0 }] as Entry[], index: 0 };
  });
  const { entries, index } = route;
  const current = entries[index];
  const page = current.page;
  const activeRoute = useRef(route);
  useLayoutEffect(() => { activeRoute.current = route; }, [route]);
  const go = useCallback((destination: PageId | number, group?: SettingsGroup, pickingForRoom = false) => {
    // A slow switch initiated from a room must not pull the user off another page.
    if (activeRoute.current !== route) return;
    if (destination === page) {
      mainRef.current?.scrollTo(0, 0);
      return;
    }
    const nextIndex = typeof destination === "number" ? index + destination : index + 1;
    if (typeof destination === "number" && !entries[nextIndex]) return;
    function proceed() {
      if (activeRoute.current !== route) return;
      const next = entries.slice();
      next[index] = { ...entries[index], scroll: mainRef.current?.scrollTop ?? 0 };
      if (typeof destination === "string") {
        if (group) workspace.values.set("settings.group", group);
        next.splice(nextIndex, Infinity, { page: destination, scroll: 0, pickingForRoom });
      }
      const trim = Math.max(next.length - 32, 0);
      setFeedback(null);
      setRoute({ entries: next.slice(trim), index: nextIndex - trim });
    }
    if (window.dispatchEvent(new CustomEvent("moss:leave", { cancelable: true, detail: proceed }))) proceed();
  }, [entries, index, page, route, workspace]);

  useEffect(() => {
    if (!preview) return;
    const url = new URL(location.href);
    url.hash = page === "overview" ? "" : page;
    history.replaceState(history.state, "", url);
  }, [page, preview]);
  useLayoutEffect(() => {
    const main = mainRef.current;
    if (!main) return;
    main.focus({ preventScroll: true });
    main.scrollTop = current.scroll;
    if (!current.scroll || main.scrollTop >= current.scroll) return;
    // A lazy page may render its placeholder for one or more frames.
    const observer = new ResizeObserver(() => {
      main.scrollTop = current.scroll;
      if (main.scrollTop >= current.scroll) observer.disconnect();
    });
    const content = main.querySelector(".page-transition");
    if (content) observer.observe(content);
    const stop = () => observer.disconnect();
    const timeout = window.setTimeout(stop, 1200);
    main.addEventListener("wheel", stop, { passive: true });
    return () => { stop(); window.clearTimeout(timeout); main.removeEventListener("wheel", stop); };
  }, [current]);

  useEffect(() => {
    function key(e: KeyboardEvent) {
      const target = e.target;
      if (target instanceof HTMLButtonElement && target.getAttribute("role") === "tab" &&
        !e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey &&
        ["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) {
        const tabs = Array.from(target.closest('[role="tablist"]')?.querySelectorAll<HTMLButtonElement>(
          'button[role="tab"]:enabled') ?? []);
        if (!tabs.length) return;
        e.preventDefault();
        const pos = tabs.indexOf(target);
        const chosen = e.key === "Home" ? 0 : e.key === "End" ? tabs.length - 1 :
          (pos + (e.key === "ArrowLeft" ? -1 : 1) + tabs.length) % tabs.length;
        tabs[chosen].focus();
        tabs[chosen].click();
        return;
      }
      if (e.defaultPrevented || !e.altKey || e.ctrlKey || e.metaKey || e.shiftKey ||
        !["ArrowLeft", "ArrowRight"].includes(e.key)) return;
      e.preventDefault();
      if (!document.querySelector('[aria-modal="true"]')) go(e.key === "ArrowLeft" ? -1 : 1);
    }
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [go]);
  useEffect(() => {
    if (!feedback || feedback.tone === "danger") return;
    const timer = window.setTimeout(() => setFeedback(null), 4200);
    return () => window.clearTimeout(timer);
  }, [feedback]);
  return {
    page, workspace, mainRef, navigate: go, pickingForRoom: current.pickingForRoom,
    previous: entries[index - 1]?.page, next: entries[index + 1]?.page,
    feedback, dismiss: () => setFeedback(null),
  };
}
