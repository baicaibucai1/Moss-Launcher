// Package only a local Vite production build. No server, native IPC or remote assets.
import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
const dir = resolve("target/servicelink-preview");
const file = process.argv[2] || resolve(dir, "ServiceLink.html");
let page = await readFile(resolve(dir, "index.html"), "utf8");
for (const [re, tag] of [
  [/<script [^>]*src="\.\/(assets\/[\w.-]+\.js)"><\/script>/, "script"],
  [/<link [^>]*href="\.\/(assets\/[\w.-]+\.css)">/, "style"],
]) {
  const asset = page.match(re);
  if (!asset) throw Error("Expected a single JS and CSS bundle");
  const body = await readFile(resolve(dir, asset[1]), "utf8");
  if (body.toLowerCase().includes("</" + tag)) throw Error("Unsafe inline asset");
  page = page.replace(re, () =>
    tag === "script" ? '<script type="module">' + body + "</script>" : "<style>" + body + "</style>",
  );
}
page = page.replace(
  "<head>",
  `<head><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'">`,
);
await writeFile(file, page);
