import { useEffect, useState } from "react";
import { getServerAccountLogo, type ServerAccountView } from "../api";

async function loadLogo(cliUrl: string) {
  const svg = await getServerAccountLogo(cliUrl);
  if (!svg || /<!DOCTYPE|<!ENTITY|<\?xml-stylesheet|<(?:[\w.-]+:)?(?:script|foreignObject)\b/i.test(svg)) {
    return null;
  }
  // Decode in image mode only. Never mount server markup in the launcher document.
  const image = new Image();
  image.src = "data:image/svg+xml;charset=utf-8," + encodeURIComponent(svg);
  await image.decode();
  return image.naturalWidth && image.naturalHeight ? image.src : null;
}

export function useServerLogos(accounts: ServerAccountView[]) {
  const [logos, setLogos] = useState(new Map<string, string>());
  useEffect(() => {
    let active = true;
    const urls = new Set(accounts.map(({ cliUrl }) => cliUrl));
    setLogos(new Map());
    for (const url of urls) {
      void loadLogo(url).then((src) => {
        if (active && src) setLogos((previous) => new Map(previous).set(url, src));
      }).catch(() => {
        // Older servers, unavailable endpoints and invalid images have no badge.
      });
    }
    return () => { active = false; };
  }, [accounts]);
  return logos;
}
