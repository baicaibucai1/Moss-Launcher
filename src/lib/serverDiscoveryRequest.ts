// Request text must reach the Rust validator intact. URL canonicalization is
// used only for comparing previously validated origins within the current view.
export function normalizeDiscoveryOrigin(address: string): string {
  return address.includes("://") ? address : `https://${address}`;
}

// URL.origin alone would silently strip paths, queries and credentials.
export function matchingSourceOrigin(address: string): string | null {
  const origin = normalizeDiscoveryOrigin(address);
  if (!/^https?:\/\/[^\s\\/@?#]+\/?$/i.test(origin) || /:\/?$/.test(origin)) return null;
  try {
    return new URL(origin).origin;
  } catch {
    return null;
  }
}

function identityKey(origin: string): string {
  try {
    return new URL(origin).origin;
  } catch {
    return origin;
  }
}

interface DiscoveryRequest {
  origin: string;
  expectedServerId: string | null;
}

export function createDiscoverySession() {
  const identities = new Map<string, string>();
  let current: DiscoveryRequest | null = null;
  return {
    begin(address: string): DiscoveryRequest | null {
      if (current || !address.trim()) return null;
      const origin = normalizeDiscoveryOrigin(address);
      current = { origin, expectedServerId: identities.get(identityKey(origin)) ?? null };
      return current;
    },
    isCurrent(request: DiscoveryRequest) {
      return current === request;
    },
    finish(request: DiscoveryRequest, verifiedId?: string) {
      if (current !== request) return false;
      if (verifiedId) identities.set(identityKey(request.origin), verifiedId);
      current = null;
      return true;
    },
    addressChanged() {
      current = null;
    },
    forget(origin: string) {
      const key = identityKey(origin);
      identities.delete(key);
      if (current && identityKey(current.origin) === key) current = null;
    },
    reset() {
      current = null;
      identities.clear();
    },
  };
}
