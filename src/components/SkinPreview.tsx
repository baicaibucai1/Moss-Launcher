import { useCallback, useEffect, useRef, useState } from "react";
import type { SkinViewer } from "skinview3d";
import type { SkinModel } from "../api";
import type { Skin } from "../lib/skins";
import type { attachSkinLayers } from "../lib/skinLayers";
import type { Outfit } from "../lib/wardrobe";
import type { Cape } from "../lib/capes";
import { LayersIcon, PauseIcon, PlayIcon, RefreshIcon, RotateIcon, Spinner } from "./Icons";

const poses = { idle: "站立", walk: "行走", run: "奔跑", fly: "飞行" };
const backgrounds = { paper: "浅灰", night: "深色", sky: "雾蓝" };
type Motion = keyof typeof poses;

export function SkinFace({ skin }: { skin: Skin }) {
  const face = (offset: number) => ({
    backgroundImage: `url("${skin.url}")`,
    backgroundSize: `800% ${skin.height / 8 * 100}%`,
    backgroundPosition: `${offset / 56 * 100}% ${8 / (skin.height - 8) * 100}%`,
  });
  return <span className="skin-face" aria-hidden="true" style={face(8)}><span style={face(40)} /></span>;
}

export function SkinPreview({ skin, name, model, onDetect, layered, onToggle, preview, cape, showBack }: {
  skin: Skin;
  cape: Cape | null;
  showBack: boolean;
  preview: Outfit | null;
  name: string;
  model: SkinModel;
  onDetect: (model: SkinModel) => void;
  layered: boolean;
  onToggle: () => void;
}) {
  const host = useRef<HTMLDivElement>(null);
  const viewer = useRef<SkinViewer | null>(null);
  const library = useRef<typeof import("skinview3d") | null>(null);
  const makeLayers = useRef<typeof attachSkinLayers | null>(null);
  const layers = useRef<ReturnType<typeof attachSkinLayers> | null>(null);
  const [hasLayer, setHasLayer] = useState(false);
  const [state, setState] = useState<"loading" | "ready" | "error">("loading");
  const [angle, setAngle] = useState(0);
  const [motion, setMotion] = useState<Motion>("idle");
  const [paused, setPaused] = useState(true);
  const [spinning, setSpinning] = useState(false);
  const [background, setBackground] = useState<keyof typeof backgrounds>("paper");
  const [failedUrl, setFailedUrl] = useState("");
  const [capeFailed, setCapeFailed] = useState(false);
  const fit = useRef<() => void>(() => {});
  const displayed = preview?.skin ?? skin;
  const visibleModel = preview ? preview.skin.model : model;
  const automatic = displayed.autoDetect;

  useEffect(() => {
    const container = host.current!;
    let disposed = false;
    let observer: ResizeObserver | undefined;
    setState("loading");

    async function mount() {
      const [kit, { attachSkinLayers }] = await Promise.all([import("skinview3d"), import("../lib/skinLayers")]);
      if (disposed) return;
      library.current = kit;
      makeLayers.current = attachSkinLayers;
      const view = new kit.SkinViewer({ renderPaused: true, fov: 26, pixelRatio: Math.min(devicePixelRatio, 2) });
      viewer.current = view;
      view.playerObject.skin.head.outerLayer.scale.setScalar(8.08 / 9);
      view.autoRotateSpeed = .68;
      view.controls.enableZoom = false;
      view.controls.minPolarAngle = Math.PI / 4;
      view.controls.maxPolarAngle = 3 * Math.PI / 4;
      view.camera.position.setFromSphericalCoords(view.camera.position.length(), 1.42, .42);
      view.controls.update();
      view.canvas.setAttribute("aria-hidden", "true");
      container.appendChild(view.canvas);
      const draw = () => {
        setAngle((360 - Math.round(view.controls.getAzimuthalAngle() * 180 / Math.PI)) % 360);
        if (view.renderPaused) view.render();
      };
      const resize = () => {
        const { clientWidth: width, clientHeight: height } = container;
        if (!width || !height) return;
        view.setSize(width, height);
        const flying = view.animation instanceof kit.FlyingAnimation;
        const wings = view.playerObject.backEquipment === "elytra";
        const widthFactor = wings ? (flying ? .64 : 1.02) : flying ? .9 : 1.4;
        view.zoom = Math.min(flying ? .7 : .86, widthFactor * width / height, 540 / height);
        view.controls.position0.setFromSphericalCoords(view.camera.position.length(), 1.42, .42);
        draw();
      };
      fit.current = resize;
      view.controls.addEventListener("change", draw);
      observer = new ResizeObserver(resize);
      observer.observe(container);
      resize();
      setState("ready");
    }

    void mount().catch(() => { if (!disposed) setState("error"); });
    return () => {
      disposed = true;
      observer?.disconnect();
      layers.current?.dispose();
      layers.current = null;
      viewer.current?.canvas.remove();
      viewer.current?.dispose();
      viewer.current?.renderer.forceContextLoss();
      viewer.current = null;
    };
  }, []);

  useEffect(() => {
    const view = viewer.current;
    if (!view || state !== "ready") return;
    let cancelled = false;
    const image = new Image();
    image.src = displayed.url;
    void image.decode().then(() => {
      if (cancelled || !makeLayers.current) return;
      const targetModel = automatic ? "auto-detect" : visibleModel === "slim" ? "slim" : "default";
      layers.current?.dispose();
      view.loadSkin(image, { model: targetModel });
      if (!preview && automatic) onDetect(view.playerObject.skin.modelType === "slim" ? "slim" : "classic");
      layers.current = makeLayers.current(view);
      setHasLayer(layers.current.available);
      layers.current.show(layered);
      setFailedUrl("");
    }).catch(() => { if (!cancelled) setFailedUrl(displayed.url); });
    return () => { cancelled = true; };
  }, [displayed.url, automatic, visibleModel, state, preview, onDetect, layered]);

  useEffect(() => {
    const view = viewer.current;
    const kit = library.current;
    if (!view || !kit || state !== "ready") return;
    const animations = { idle: kit.IdleAnimation, walk: kit.WalkingAnimation, run: kit.RunningAnimation, fly: kit.FlyingAnimation };
    view.animation = new animations[motion]();
    view.animation.update(view.playerObject, 0);
    fit.current();
  }, [state, motion]);

  useEffect(() => {
    const view = viewer.current;
    if (!view || state !== "ready") return;
    const updatePlayback = () => {
      if (view.animation) view.animation.paused = paused || document.hidden;
      view.autoRotate = spinning && !document.hidden;
      view.renderPaused = document.hidden || (paused && !spinning);
      if (!document.hidden) view.render();
    };
    updatePlayback();
    document.addEventListener("visibilitychange", updatePlayback);
    return () => document.removeEventListener("visibilitychange", updatePlayback);
  }, [state, paused, spinning, motion]);

  useEffect(() => {
    const view = viewer.current;
    if (!view || state !== "ready") return;
    setCapeFailed(false);
    view.loadCape(null);
    fit.current();
    if (!cape) return;
    let cancelled = false;
    const image = new Image();
    image.src = cape.url;
    void image.decode().then(() => {
      if (cancelled) return;
      view.loadCape(image, { backEquipment: cape.mode });
      fit.current();
    }).catch(() => {
      if (!cancelled) setCapeFailed(true);
    });
    return () => { cancelled = true; };
  }, [state, cape]);

  const orient = useCallback((direction: "front" | "flight" | "back") => {
    setSpinning(false);
    const view = viewer.current;
    if (!view) return;
    view.playerWrapper.rotation.y = 0;
    const pitch = direction === "flight" ? .84 : 1.42;
    const yaw = direction === "flight" ? 2.55 : direction === "back" ? Math.PI - .24 : .42;
    view.camera.position.setFromSphericalCoords(view.camera.position.length(), pitch, yaw);
    view.controls.update();
    view.render();
  }, []);
  useEffect(() => {
    if (state === "ready") orient(motion === "fly" ? "flight" : showBack ? "back" : "front");
  }, [showBack, state, orient, motion === "fly"]);
  const reset = () => orient(motion === "fly" ? "flight" : showBack ? "back" : "front");
  return (
    <div className={`skin-stage stage-${background} motion-${motion}`}>
      <div className="stage-swatches" role="group" aria-label="预览背景">
        {(Object.keys(backgrounds) as (keyof typeof backgrounds)[]).map((color) => (
          <button key={color} type="button" className={`stage-${color}`} aria-pressed={background === color}
            title={backgrounds[color]} aria-label={`${backgrounds[color]}背景`} onClick={() => setBackground(color)} />
        ))}
      </div>
      {state === "ready" && <button type="button" className="layer-switch" role="switch"
        aria-checked={layered && hasLayer} disabled={!hasLayer} onClick={onToggle}
        title={hasLayer ? "对比普通贴图与 3D Skin Layers 预览" : "这张皮肤没有第二层像素"}>
        <LayersIcon />立体外层<span aria-hidden="true" />
      </button>}
      <div ref={host} className="skin-viewport" role="slider" tabIndex={0} aria-label={`${name} 的 3D 皮肤预览`}
        aria-valuenow={angle} aria-valuemin={0} aria-valuemax={359} aria-valuetext={`${angle} 度`}
        onDoubleClick={reset} onKeyDown={(event) => {
          const view = viewer.current;
          if (!view) return;
          const { controls, camera } = view;
          let yaw = controls.getAzimuthalAngle();
          let pitch = controls.getPolarAngle();
          switch (event.key) {
            case "ArrowRight": yaw -= Math.PI / 12; break;
            case "ArrowLeft": yaw += Math.PI / 12; break;
            case "ArrowUp": pitch -= Math.PI / 36; break;
            case "ArrowDown": pitch += Math.PI / 36; break;
            case "Home": reset(); return;
            default: return;
          }
          event.preventDefault();
          camera.position.setFromSphericalCoords(camera.position.length(), pitch, yaw);
          controls.update();
        }} />
      {state === "loading" && <div className="skin-fallback"><Spinner /></div>}
      {(state === "error" || failedUrl === displayed.url) && <div className="skin-fallback" role="status"><SkinFace skin={displayed} />无法加载 3D 预览</div>}
      {state === "ready" && <>
        {preview && <span className="fitting-label">试穿 · {preview.name}</span>}
        {capeFailed && <span role="alert" className="fitting-label">无法加载披风，请重新导入</span>}
        <div className="skin-controls">
          <div className="pose-row" role="group" aria-label="角色动作">
            {(Object.keys(poses) as Motion[]).map((pose) => (
              <button type="button" key={pose} aria-pressed={motion === pose} onClick={() => {
                setMotion(pose); setPaused(false);
              }}>{poses[pose]}</button>
            ))}
          </div>
          <div className="skin-instructions">
            <button type="button" title={paused ? "播放动作" : "暂停动作"} aria-label={paused ? "播放动作" : "暂停动作"}
              onClick={() => setPaused(!paused)}>{paused ? <PlayIcon /> : <PauseIcon />}</button>
            <button type="button" title="自动旋转" aria-label="自动旋转" aria-pressed={spinning} onClick={() => setSpinning(!spinning)}><RotateIcon /></button>
            <button type="button" title="还原视角" aria-label="还原视角" onClick={reset}><RefreshIcon /></button>
          </div>
        </div>
      </>}
    </div>
  );
}
