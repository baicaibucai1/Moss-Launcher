import { useLayoutEffect, useRef } from "react";

export function ScrollingName({ name }: { name: string }) {
  const viewport = useRef<HTMLSpanElement>(null);
  const label = useRef<HTMLSpanElement>(null);

  useLayoutEffect(() => {
    const box = viewport.current!;
    const text = label.current!;
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    let animation: Animation | undefined;
    const measure = () => {
      animation?.cancel();
      box.scrollLeft = 0;
      const distance = text.offsetWidth - box.clientWidth;
      if (distance <= 0 || reduced.matches) return;
      const duration = Math.max(900, distance * 30) + 3000;
      const pause = 1500 / duration;
      const end = `translateX(-${distance}px)`;
      animation = text.animate([
        { transform: "translateX(0)", offset: 0 },
        { transform: "translateX(0)", offset: pause },
        { transform: end, offset: 1 - pause },
        { transform: end, offset: 1 },
      ], { duration, iterations: Infinity, direction: "alternate" });
    };
    const observer = new ResizeObserver(measure);
    observer.observe(box);
    observer.observe(text);
    reduced.addEventListener("change", measure);
    return () => {
      observer.disconnect();
      animation?.cancel();
      reduced.removeEventListener("change", measure);
    };
  }, [name]);

  return <span className="scrolling-name" ref={viewport}><span ref={label}>{name}</span></span>;
}
