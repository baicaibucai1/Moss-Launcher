import type { SkinModel } from "../api";
import { inferModelType } from "skinview-utils";

export interface Skin {
  url: string;
  height: 32 | 64;
  model: SkinModel;
  autoDetect?: boolean;
}

const palettes = [
  ["#221e21", "#392b28", "#573d32", "#f7b484", "#ce7f5f", "#ff6a24", "#d54312", "#ff9849"],
  ["#50271e", "#a34726", "#d07133", "#ffd2a9", "#e9946c", "#567c63", "#315146", "#92af78"],
  ["#272939", "#43475b", "#777489", "#ebaa89", "#c47b68", "#799fbd", "#3e586e", "#a7c8d9"],
];

const defaults = new Map<number, Skin>();

export function defaultSkin(variant: number): Skin {
  const cached = defaults.get(variant);
  if (cached) return cached;
  const colors = [...palettes[variant % palettes.length], "#15161c", "#292a32", "#41404b", "#ece3d5", "#fffbef", "#928880"];
  const texture = document.createElement("canvas");
  texture.width = texture.height = 64;
  const brush = texture.getContext("2d")!;
  function paint(left: number, top: number, width: number, height: number, color: number) {
    brush.fillStyle = colors[color];
    brush.fillRect(left, top, width, height);
  }
  function pixels(left: number, top: number, rows: string[]) {
    rows.forEach((row, rowIndex) => Array.from(row).forEach((pixel, column) => {
      if (pixel !== ".") paint(left + column, top + rowIndex, 1, 1, parseInt(pixel, 16));
    }));
  }

  paint(0, 0, 32, 16, 1);
  paint(8, 0, 8, 8, 0);
  paint(16, 0, 8, 8, 4);
  for (const column of [0, 16]) {
    pixels(column, 8, ["00110100", "11101101", "21110111", "11111211", "11443114", "01433143", "00111433", "01011333"]);
  }
  pixels(8, 8, ["00101100", "11110111", "21121101", "11441441", "13333331", "3c8338c3", "43344334", "43333334"]);
  pixels(24, 8, ["00110100", "11101001", "12111121", "01110111", "11121101", "01111111", "10110010", "01044011"]);
  const fringes = [
    ["00000010", "11101111", "21121010", "11..1.01", "0......1"],
    ["11111111", "21221212", "12211112", "21.1...2", "1......1", "1......1", "2......2"],
    ["00111001", "11221121", "21112111", "1.101.11", "1..1...1"],
  ];
  pixels(40, 8, fringes[variant % fringes.length]);
  paint(40, 0, 8, 8, 1);
  paint(40, 2, 8, 2, variant === 1 ? 5 : 0);
  for (const side of [32, 48]) {
    pixels(side, 8, ["..0000..", "..0..0..", ".000000.", ".855558.", ".857758.", ".865568.", "..8888.."]);
  }
  if (variant === 2) {
    paint(32, 8, 32, 2, 5);
    paint(40, 0, 8, 8, 5);
    paint(40, 10, 8, 1, 7);
  }
  paint(16, 16, 24, 16, 6);
  pixels(20, 20, ["66544566", "75588557", "55566555", "55b55b55", "55c55c55", "55555555", "55555555", "56555565", "65577556", "65555556", "56666665", "88899888"]);
  pixels(32, 20, ["65555556", "66555566", "56666665", "77555577", "55555555", "55885555", "55858555", "55558555", "55555555", "65555556", "66666666", "88999888"]);
  pixels(20, 36, ["65....56", ".65..56.", "..6..6..", "........", "........", "........", "........", "..6666..", ".655556.", ".555555.", "..6666.."]);
  pixels(32, 36, ["77555577", "75555557", ".555555.", "..6666.."]);
  for (const [left, top] of [[40, 16], [32, 48]]) {
    paint(left, top, 16, 16, 5);
    paint(left + 4, top, 4, 4, 7);
    paint(left + 8, top, 4, 4, 4);
    paint(left, top + 8, 16, 1, 6);
    paint(left, top + 10, 16, 1, 11);
    paint(left, top + 12, 16, 2, 8);
    paint(left, top + 14, 16, 2, 3);
    pixels(left + 4, top + 4, ["7755", "7555", "5556", "5655", "5566", "6555", "bbcb", "5556", "9899", "8988", "3334", "4334"]);
    const sleeve = left === 40 ? [40, 36] : [48, 52];
    paint(sleeve[0], sleeve[1] + 7, 16, 1, 6);
    paint(sleeve[0], sleeve[1] + 8, 16, 2, 9);
  }
  for (const [left, top] of [[0, 16], [16, 48]]) {
    paint(left, top, 16, 16, 9);
    paint(left + 8, top, 4, 4, 13);
    paint(left, top + 11, 16, 2, 8);
    paint(left, top + 13, 16, 1, 5);
    paint(left, top + 14, 16, 2, 11);
    pixels(left + 4, top + 4, ["8988", "9999", "9998", "8999", "99a9", "9999", "9899", "9998", "8888", "5bb5", "cccc", "bbbc"]);
    pixels(left === 0 ? 0 : 8, top === 16 ? 36 : 52, ["....", "8888", "aa99", "9998", "9988"]);
  }
  const skin: Skin = { url: texture.toDataURL(), model: "classic", height: 64 };
  defaults.set(variant, skin);
  return skin;
}

export async function readSkin(file: Blob, model?: SkinModel): Promise<Skin> {
  if (!file.size || file.size > 256 * 1024) throw new Error("皮肤图片大小不能超过 256 KB。");
  const header = new DataView(await file.slice(0, 24).arrayBuffer());
  if (header.byteLength !== 24 || header.getUint32(0) !== 0x89504e47 || header.getUint32(4) !== 0x0d0a1a0a) {
    throw new Error("请选择 PNG 格式的皮肤。");
  }
  const height = header.getUint32(20);
  if (header.getUint32(16) !== 64 || (height !== 64 && height !== 32)) {
    throw new Error("请选择 64 × 64 或 64 × 32 的皮肤贴图。");
  }
  const image = await createImageBitmap(file).catch(() => { throw new Error("皮肤文件无法解码，请换一张图片。"); });
  const canvas = document.createElement("canvas");
  canvas.width = 64;
  canvas.height = height;
  canvas.getContext("2d")!.drawImage(image, 0, 0);
  image.close();
  const detected = height === 64 && inferModelType(canvas) === "slim" ? "slim" : "classic";
  return { url: canvas.toDataURL(), height, model: model ?? detected, autoDetect: false };
}
