import test from "node:test";
import assert from "node:assert/strict";
import { defaultDisplay, normalizeDisplay, resolveDisplay, validSize } from "../../src/lib/launchDisplay.ts";

test("legacy settings and valid custom dimensions", () => {
  assert.deepEqual(resolveDisplay({}, {}), {
    width: 1280, height: 720, priority: "normal", fullscreen: undefined, launcherVisibility: "keep",
  });
  for (const size of ["854×480", "1366×768", "2560×1440", "7680×4320"]) {
    assert.ok(validSize(size));
    assert.equal(normalizeDisplay({ windowSize: size }).windowSize, size);
  }
});

test("reject invalid stored values and executable fields", () => {
  for (const size of ["853×480", "7680×4321", "854×479", "7681×480",
    "01280×720", "1280x720", "1280×720 --server", 123, null]) {
    assert.equal(validSize(size), false);
  }
  for (const priority of ["realtime", "constructor", "__proto__", 32]) {
    assert.deepEqual(normalizeDisplay({ priority, fullscreen: "false", javaPath: "fake", launcherVisibility: "exit" }), {});
  }
});

test("inherit each setting independently, including explicit false", () => {
  const global = { ...defaultDisplay, windowSize: "1680×1050", priority: "belowNormal", fullscreen: true };
  assert.deepEqual(resolveDisplay(global, { fullscreen: false, priority: "invalid" }), {
    width: 1680, height: 1050, priority: "belowNormal", fullscreen: false, launcherVisibility: "keep",
  });
  assert.deepEqual(resolveDisplay(global, { windowSize: "1280×720", priority: "normal" }), {
    width: 1280, height: 720, priority: "normal", fullscreen: true, launcherVisibility: "keep",
  });
});
