import type { LoaderKind } from "../api";
import game from "../assets/minecraft.ico";
import forge from "../assets/forge.png";
import neoForge from "../assets/neoforge.ico";
import fabric from "../assets/fabric.png";

export type InstanceTile = Exclude<LoaderKind, "vanilla"> | "game" | "java" | "server" | "isolation";
const logos = { game, forge, neoForge, fabric };
const artwork = {
  quilt: <>
    <path fill="#684a83" d="M2 2h20v20H2z"/>
    <path fill="#edc0eb" d="M3 3h8v8H3zm10 10h8v8h-8z"/>
    <path fill="#aa88db" d="M13 3h8v8h-8zM3 13h8v8H3z"/>
    <path fill="#8057af" d="M3 3h8v8zm18 0v8h-8zM3 21v-8h8zm18 0h-8v-8z"/>
    <path fill="#fff1d1" d="M10 10h4v4h-4z"/>
  </>,
  java: <>
    <path fill="#ec7438" d="M8 2h2v3H8v3H6V5h2zm6 0h2v3h-2v3h-2V5h2z"/>
    <path fill="#33709d" d="M3 10h18v6h-4v2H6v-2H3zm14 2v2h2v-2zM2 19h18v2H2z" fillRule="evenodd"/>
    <path fill="#8cc1df" d="M5 11h3v4H5z"/>
  </>,
  isolation: <>
    <path fill="#ad692d" d="M2 6h20v15H2z"/>
    <path fill="#f6bb53" d="M2 4h8v2h12v5H2zm2 10h16v5H4z"/>
    <path fill="#5f442f" d="M2 11h20v2H2z"/>
    <path fill="#f6e7b2" d="M10 10h4v5h-4z"/>
  </>,
  server: <>
    <path fill="#475968" d="M2 3h20v8H2zm0 10h20v8H2z"/>
    <path fill="#91a4b9" d="M4 6h9v2H4zm0 10h9v2H4z"/>
    <path fill="#8de8a8" d="M17 6h3v3h-3zm0 10h3v3h-3z"/>
  </>,
};

export function InstanceTileIcon({ tile }: { tile: InstanceTile }) {
  if (tile === "game" || tile === "forge" || tile === "neoForge" || tile === "fabric") {
    return <img width="40" height="40" alt="" src={logos[tile]} />;
  }
  return <svg aria-hidden="true" width="36" height="36" viewBox="0 0 24 24" shapeRendering="crispEdges">{artwork[tile]}</svg>;
}
