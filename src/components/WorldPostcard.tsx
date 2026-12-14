import { useId, useState, type ReactNode } from "react";
import type { GameInstance } from "../api";
import { bridgeArt, useCardImage, usePostcard, type Postcard } from "../lib/postcards";
import { ChevronRightIcon } from "./Icons";
import { HomeFrame, useHomePage } from "./Homepage";

function Postmark({ scene, number }: { scene: Postcard["scene"]; number: number }) {
  const id = useId();
  const top = `${id}-top`;
  const bottom = `${id}-bottom`;
  const wave = `${id}-wave`;
  return (
    <svg className="postmark" viewBox="0 0 112 112" aria-hidden="true">
      <defs>
        <path id={top} d="M15 56a41 41 0 0 1 82 0" />
        <path id={bottom} d="M8 56a48 48 0 0 0 96 0" />
        <path id={wave} d="M103 54q10 6 22 0t22 0t22 0t22 0t22 0" />
      </defs>
      <g fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round">
        <circle cx="56" cy="56" r="53" />
        <circle cx="56" cy="56" r="36" strokeWidth="1" />
        <use href={`#${wave}`} y="-8" /><use href={`#${wave}`} /><use href={`#${wave}`} y="8" />
        <g transform="rotate(12 56 56)" strokeLinejoin="round">
          {scene === "valley" ? <>
            <circle cx="62" cy="42" r="8" fill="var(--orange)" stroke="none" />
            <path d="M30 61Q56 39 82 61M30 65h11a16 16 0 0 1 30 0h11M34 69h17m6 0h20M44 74h24M36 56v-6m40 6v-6" />
          </> : scene === "birch" ? <>
            <circle cx="42" cy="43" r="7" fill="var(--orange)" stroke="none" />
            <path d="M31 63q17-2 33-20l17 20M31 68h50M38 73h14m6 0h14M45 63l8-4 9 4M55 52l7 1 2-2 8 3" />
          </> : <>
            <circle cx="68" cy="39" r="7" fill="var(--orange)" stroke="none" />
            <path d="M33 72h46M49 72V59m0-21L38 54h5L34 65h30L55 54h5ZM63 61l7-11 10 15H68m2 0v7" />
          </>}
        </g>
      </g>
      <text><textPath href={`#${top}`} startOffset="50%">MOSSBRIDGE</textPath></text>
      <text><textPath href={`#${bottom}`} startOffset="50%">WORLD {String(number).padStart(2, "0")}</textPath></text>
      <circle cx="12" cy="56" r="2" fill="currentColor" />
    </svg>
  );
}

export function WorldPostcard({ instances, index, locked, traveling, progress, onSwitch, address, manifestUrl, refresh, children }: {
  children: ReactNode;
  address: string;
  manifestUrl: string | null;
  refresh: number;
  instances: GameInstance[];
  index: number;
  locked: boolean;
  traveling: boolean;
  progress: number | null;
  onSwitch: (id: string) => void;
}) {
  const current = instances[index];
  const card = usePostcard(current?.id ?? "");
  const page = useHomePage(card, current?.id ?? "", address, manifestUrl, refresh);
  const { src, focus, isLineArt } = useCardImage(card);
  const [failed, setFailed] = useState<string>();
  const [showLetter, setShowLetter] = useState(true);
  const cover = current && !isLineArt && src && src !== failed && !traveling;
  const split = card.title.lastIndexOf(" ");
  const hasChoices = instances.length > 1;
  const offset = Math.min(Math.max(0, index - 2), Math.max(0, instances.length - 5));
  const move = (direction: number) => onSwitch(instances[(index + direction + instances.length) % instances.length].id);

  return (
    <section className={`world-stage${hasChoices ? " has-choices" : ""}`} aria-label="实例首页">
      <div className="world-visual">
        {page && !traveling ? (
          <HomeFrame key={current.id} page={page} title={`${current.name} · ${card.mode === "custom" ? "自定义网页" : "服务器首页"}`} />
        ) : cover ? (
          <div className="world-image" key={current.id}>
            <img src={src} alt={`${current.name}封面`} style={{ objectPosition: focus }} draggable={false}
              onError={() => setFailed(src)} />
            {(card.title || card.note) && (
              <button type="button" className="postcard" aria-pressed={showLetter} aria-label="显示封面题字"
                onClick={() => setShowLetter((visible) => !visible)}>
                <span className="letter">
                  {card.title && <span className={`place${/[^\x00-\x7F]/.test(card.title) ? " is-cjk" : ""}`}>
                    {split < 0 ? card.title : <>{card.title.slice(0, split)} <em>{card.title.slice(split + 1)}</em></>}
                  </span>}
                  {card.note && <span className="note">{card.note}</span>}
                </span>
                <Postmark scene={card.scene} number={index + 1} />
              </button>
            )}
          </div>
        ) : (
          <div className="bridge-art">
            <img src={bridgeArt} alt="连接松林和小屋的浮岛木桥" draggable={false} />
            {traveling && <div className="bridge-route" aria-hidden="true">
              <span className={progress === null ? "is-traveling" : ""} style={{ left: `${progress ?? 50}%` }} />
            </div>}
          </div>
        )}
      </div>
      {hasChoices && <>
        <button type="button" className="world-arrow prev" aria-label="上一个实例" disabled={locked} onClick={() => move(-1)}>
          <ChevronRightIcon />
        </button>
        <button type="button" className="world-arrow next" aria-label="下一个实例" disabled={locked} onClick={() => move(1)}>
          <ChevronRightIcon />
        </button>
      </>}
      <div className="world-caption">
        {children}
        {hasChoices && <div className="world-selector">
          {instances.slice(offset, offset + 5).map((item) => (
            <button type="button" key={item.id} aria-current={item.id === current?.id ? "true" : undefined}
              disabled={locked} title={item.name} aria-label={`切换到${item.name}`} onClick={() => onSwitch(item.id)} />
          ))}
        </div>}
      </div>
    </section>
  );
}
