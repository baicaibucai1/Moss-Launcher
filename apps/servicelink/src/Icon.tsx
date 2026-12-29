const paths = {
  overview: "M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z",
  terminal: "M3 4h18v16H3z M7 9l3 3-3 3m6 0h4",
  history: "M3 11a9 9 0 1 1 2.2 7 M3 5v6h5m4-4v5l3 2",
  tasks: "M9 5H5v16h14V5h-4 M9 3h6v4H9z M9 14l2 2 4-5",
  shield: "M12 2l8 3v6q0 7-8 11-8-4-8-11V5z M8.5 12l2.5 2.5 4.5-5",
  settings:
    "M10 3h4l.7 2.4 2.2 1.3 2.5-.6 2 3.5-1.8 1.7v2l1.8 1.7-2 3.5-2.5-.6-2.2 1.3L14 22h-4l-.7-2.8-2.2-1.3-2.5.6-2-3.5 1.8-1.7v-2L2.6 9.6l2-3.5 2.5.6 2.2-1.3z M15.3 12.3a3.3 3.3 0 1 1-6.6 0 3.3 3.3 0 1 1 6.6 0",
  server: "M3 4h18v6H3z M3 14h18v6H3z M6 7h.7M6 17h.7",
  box: "M12 2 3 7v10l9 5 9-5V7z M3 7l9 5 9-5m-9 5v10M7.5 4.5l9 5",
  users:
    "M14 21v-2a5 5 0 0 0-5-5H7a5 5 0 0 0-5 5v2 M11.7 7.5a3.7 3.7 0 1 1-7.4 0 3.7 3.7 0 1 1 7.4 0 M16 4q6 3.5 0 7m1 3q5 1 5 6",
  activity: "M2 12h5l3-9 4 18 3-9h5",
  ram: "M2 6h20v12H2z M6 10v4m4-4v4m4-4v4m4-4v4 M6 18v2m4-2v2m4-2v2m4-2v2",
  refresh: "M20.5 11a8.5 8.5 0 1 0-1.8 6.5 M21 4v7h-7",
  down: "m6 9 6 6 6-6",
  next: "m9 6 6 6-6 6",
  arrow: "M3 12h17m-6-6 6 6-6 6",
  close: "M6 6l12 12M18 6 6 18",
  check: "m4 12 5 5L20 6",
  sun: "M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0 M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1 1m12 12 1 1M5 19l1-1M18 6l1-1",
  moon: "M21 13A9 9 0 0 1 11 3a9 9 0 1 0 10 10",
  monitor: "M3 4h18v13H3z M12 17v4m-4 0h8",
  search: "M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0 M16 16l5 5",
  plug: "M4 13l7 7m-5-5 5-5m-2 8 5-5M4 20l3-3m7-13 6 6m-5-5 3-3m1 7 3-3",
  clock: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 7v5l3 2",
  lab: "M9 3h6m-5 0v7L4 19q-1 2 2 2h12q3 0 2-2l-6-9V3M8 14h8",
  globe: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M3 12h18M12 3q8 9 0 18-8-9 0-18",
  signal: "M4 19v-2m5 2v-6m5 6V9m5 10V5",
};
export type Glyph = keyof typeof paths;
export function Icon({ name, size = 18 }: { name: Glyph; size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      aria-hidden="true"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.75"
      strokeLinejoin="round"
      strokeLinecap="round"
    >
      <path d={paths[name]} />
    </svg>
  );
}
