import { strict as assert } from "node:assert";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

const expected = readFileSync("target/release/mossbridge-app.exe");
const installed = readFileSync(process.argv[2]);
// Tauri patches the bundle type in the packaged copy. Keep the build output untouched.
const unknown = "BUNDLE_TYPE_VAR_UNK";
const offset = expected.indexOf(unknown);
if (offset !== -1) {
  assert.equal(expected.lastIndexOf(unknown), offset, "Ambiguous bundle marker");
  expected.write("BUNDLE_TYPE_VAR_NSS", offset, "ascii");
}
const digest = data => createHash("sha256").update(data).digest("hex");
assert.equal(digest(installed), digest(expected), "Installed executable differs from the NSIS build");
console.log("Verified installed executable SHA-256", digest(installed));
