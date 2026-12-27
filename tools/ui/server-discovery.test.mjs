import { test } from "node:test";
import assert from "node:assert/strict";
import {
  createDiscoverySession, matchingSourceOrigin, normalizeDiscoveryOrigin,
} from "../../src/lib/serverDiscoveryRequest.ts";

test("the backend receives the original address and path for validation", () => {
  assert.equal(normalizeDiscoveryOrigin(" hub.example:444 "), "https:// hub.example:444 " );
  for (const url of ["https://hub.example//", "https://hub.example/../", "http://[::1]:80/"]) {
    assert.equal(normalizeDiscoveryOrigin(url), url);
  }
});

test("duplicate clicks, old replies and old failures cannot replace the new request", () => {
  const session = createDiscoverySession();
  assert.equal(session.begin(" "), null);
  const old = session.begin("first.example");
  assert.equal(session.begin("first.example"), null);
  session.addressChanged();
  const current = session.begin("next.example");
  assert.equal(session.isCurrent(old), false);
  assert.equal(session.finish(old, "untrusted"), false);
  assert.equal(session.finish(old), false);
  assert.equal(session.isCurrent(current), true);
  assert.equal(session.finish(current, "second"), true);
  assert.equal(session.begin("first.example").expectedServerId, null);
});

test("editing the same origin cannot erase the page's earlier identity", () => {
  const session = createDiscoverySession();
  session.finish(session.begin("Hub.Example"), "pinned");
  session.addressChanged();
  const equivalent = session.begin("https://hub.example:443/");
  assert.equal(equivalent.expectedServerId, "pinned");
  session.finish(equivalent); // an error must not replace the previously observed ID
  const other = session.begin("hub.example:444");
  assert.equal(other.expectedServerId, null);
  session.finish(other, "other");
  assert.equal(session.begin("hub.example").expectedServerId, "pinned");
});

test("changing scope clears pins and invalidates late replies even for the same address", () => {
  const session = createDiscoverySession();
  session.finish(session.begin("hub.example"), "first");
  const pending = session.begin("hub.example");
  session.reset();
  const fresh = session.begin("hub.example");
  assert.equal(fresh.expectedServerId, null);
  assert.equal(session.finish(pending, "old"), false);
  assert.equal(session.isCurrent(fresh), true);
});

test("revocation cancels only the matching origin and drops its earlier ID", () => {
  const session = createDiscoverySession();
  session.finish(session.begin("one.example"), "first");
  session.finish(session.begin("two.example"), "second");
  const pending = session.begin("one.example");
  session.forget("https://ONE.example:443");
  assert.equal(session.finish(pending, "stale"), false);
  assert.equal(session.begin("one.example").expectedServerId, null);
  session.addressChanged();
  const other = session.begin("two.example");
  assert.equal(other.expectedServerId, "second");
  session.forget("https://one.example");
  assert.equal(session.isCurrent(other), true);
});

test("the preview accepts bare service hosts but never strips URL credentials or paths", () => {
  assert.equal(matchingSourceOrigin("ONE.example:443/"), "https://one.example");
  for (const input of ["https://one.example//", "one.example/..", "one.example?x",
    "one.example#", "a@one.example", " https://one.example", "one.example:"]) {
    assert.equal(matchingSourceOrigin(input), null);
  }
});
