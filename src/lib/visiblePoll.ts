// Pause display-only work in the tray. Native events and background jobs keep
// running. Resume overdue work once, without replaying missed intervals.
export function visiblePoll(
  refresh: () => Promise<void | false | number>,
  intervalMs: number,
  options: { initialDelay?: number; refreshOnShow?: boolean } = {},
) {
  let stopped = false;
  let pending = false;
  let timer: number | undefined;
  let due = performance.now() + (options.initialDelay ?? 0);

  function schedule() {
    window.clearTimeout(timer);
    if (stopped || pending || document.hidden) return;
    const remaining = due - performance.now();
    if (remaining <= 0) void run();
    else timer = window.setTimeout(schedule, Math.ceil(remaining));
  }

  async function run() {
    pending = true;
    let delay = intervalMs;
    try {
      const next = await refresh();
      if (next === false) stop();
      else if (typeof next === "number" && next > 0) delay = next;
    } finally {
      pending = false;
      due = performance.now() + delay;
      schedule();
    }
  }

  function visibilityChanged() {
    if (!document.hidden && options.refreshOnShow) due = 0;
    schedule();
  }

  function stop() {
    stopped = true;
    window.clearTimeout(timer);
    document.removeEventListener("visibilitychange", visibilityChanged);
  }

  document.addEventListener("visibilitychange", visibilityChanged);
  schedule();
  return stop;
}
