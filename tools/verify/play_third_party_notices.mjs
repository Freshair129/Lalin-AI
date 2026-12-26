import { spawnSync } from "node:child_process";
import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

function fail(message) {
  process.stderr.write(`[play-notices] ERROR: ${message}\n`);
  process.exit(1);
}

const metadataResult = spawnSync(
  "cargo",
  [
    "metadata",
    "--locked",
    "--format-version",
    "1",
    "--manifest-path",
    "src-tauri/Cargo.toml",
    "--filter-platform",
    "x86_64-pc-windows-msvc",
  ],
  { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
);
if (metadataResult.error) fail(`could not run cargo metadata: ${metadataResult.error.message}`);
if (metadataResult.status !== 0) {
  fail(`cargo metadata failed (exit code ${metadataResult.status}):\n${metadataResult.stderr.trim()}`);
}

let cargoMetadata;
try {
  cargoMetadata = JSON.parse(metadataResult.stdout);
} catch {
  fail("cargo metadata did not return valid JSON.");
}

let packageLock;
try {
  packageLock = JSON.parse(readFileSync("package-lock.json", "utf8"));
} catch (error) {
  fail(`could not read package-lock.json: ${error.message}`);
}

const LICENSE_FILE = /^(licen[sc]e|copying|notice|unlicense|copyright)/i;

function licenseTexts(directory, extraFile) {
  let names;
  try {
    names = readdirSync(directory, { withFileTypes: true })
      .filter((entry) => entry.isFile() && LICENSE_FILE.test(entry.name) && !entry.name.endsWith(".spdx"))
      .map((entry) => entry.name);
  } catch (error) {
    fail(`could not read ${directory}: ${error.message}`);
  }
  if (extraFile && !names.includes(extraFile)) names.push(extraFile);
  return names.sort().map((name) => readFileSync(join(directory, name), "utf8").replace(/\r\n?/g, "\n").trim()).filter(Boolean);
}

const resolvedCargoIds = new Set((cargoMetadata.resolve?.nodes ?? []).map((node) => node.id));
const rootId = cargoMetadata.resolve?.root;
const cargoPackages = cargoMetadata.packages
  .filter((pkg) => resolvedCargoIds.has(pkg.id) && pkg.id !== rootId)
  .map((pkg) => ({
    name: pkg.name,
    version: pkg.version,
    license: pkg.license?.trim() || (pkg.license_file ? `SEE ${pkg.license_file}` : ""),
    holders: (pkg.authors ?? []).join(", "),
    source: `https://crates.io/crates/${pkg.name}/${pkg.version}`,
    texts: licenseTexts(dirname(pkg.manifest_path), pkg.license_file),
  }))
  .sort((left, right) => left.name.localeCompare(right.name) || left.version.localeCompare(right.version));

const npmPackages = Object.entries(packageLock.packages ?? {})
  .filter(([path, pkg]) => path.startsWith("node_modules/") && pkg.dev !== true)
  .map(([path, pkg]) => ({
    name: pkg.name || path.slice("node_modules/".length),
    version: pkg.version || "unknown-version",
    license: typeof pkg.license === "string" ? pkg.license.trim() : "",
    holders: "",
    source: `https://www.npmjs.com/package/${pkg.name || path.slice("node_modules/".length)}/v/${pkg.version}`,
    texts: licenseTexts(path),
  }))
  .sort((left, right) => left.name.localeCompare(right.name) || left.version.localeCompare(right.version));

const missing = [
  ...cargoPackages.filter((pkg) => !pkg.license).map((pkg) => `Cargo: ${pkg.name}@${pkg.version}`),
  ...npmPackages.filter((pkg) => !pkg.license).map((pkg) => `npm: ${pkg.name}@${pkg.version}`),
];
if (missing.length) {
  fail(`license metadata is missing for ${missing.length} dependency package(s):\n${missing.map((item) => `- ${item}`).join("\n")}`);
}

// Some published packages carry no license file. Apache-2.0 and MPL-2.0 are the same text for
// every project, so it is taken from a dependency that ships it. MIT and BSD need the holder's name.
const allPackages = [...cargoPackages, ...npmPackages];
const allTexts = allPackages.flatMap((pkg) => pkg.texts);
const apacheText = allTexts.find((text) => text.includes("Version 2.0, January 2004") && text.includes("END OF TERMS AND CONDITIONS"));
const mplText = allTexts.find((text) => /^Mozilla Public License,? [Vv]ersion 2\.0/.test(text));

const MIT_TEXT = `Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.`;

const BSD_3_TEXT = `Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`;

function standardText(pkg) {
  const offers = (id) => pkg.license.split(/[\s()/]+/).includes(id);
  const copyright = `Copyright (c) ${pkg.holders || `the ${pkg.name} authors`}`;
  if (offers("Apache-2.0") && apacheText) return apacheText;
  if (offers("MPL-2.0")) return mplText;
  if (offers("MIT")) return `${copyright}\n\n${MIT_TEXT}`;
  if (offers("BSD-3-Clause")) return `${copyright}\n\n${BSD_3_TEXT}`;
  return undefined;
}

for (const pkg of allPackages) {
  if (pkg.texts.length) continue;
  const text = standardText(pkg);
  if (text) pkg.texts = [text];
}
const untexted = allPackages.filter((pkg) => !pkg.texts.length).map((pkg) => `- ${pkg.name}@${pkg.version} (${pkg.license})`);
if (untexted.length) fail(`no license text for ${untexted.length} dependency package(s):\n${untexted.join("\n")}`);

const packagesByText = new Map();
for (const pkg of allPackages) {
  for (const text of pkg.texts) {
    packagesByText.set(text, [...(packagesByText.get(text) ?? []), `${pkg.name} ${pkg.version}`]);
  }
}

const version = packageLock.packages?.[""]?.version || packageLock.version || "unknown";
const separator = "=".repeat(78);
const lines = [
  `Lalin Play ${version} — third-party software notices`,
  `Generated: ${new Date().toISOString()}`,
  "",
  "Lalin Play itself is licensed under the MIT License (see the LICENSE file).",
  "It includes the third-party packages listed below. Their license texts follow the list.",
  "",
  "Rust dependencies (Cargo metadata, Windows x86_64 target):",
  ...cargoPackages.map((pkg) => `- ${pkg.name} ${pkg.version} — ${pkg.license}`),
  "",
  "Production npm dependencies (package-lock.json; dev-only packages excluded):",
  ...npmPackages.map((pkg) => `- ${pkg.name} ${pkg.version} — ${pkg.license}`),
  "",
  "Source code of the Mozilla Public License 2.0 packages (used unmodified):",
  ...allPackages.filter((pkg) => pkg.license.includes("MPL-2.0")).map((pkg) => `- ${pkg.name} ${pkg.version} — ${pkg.source}`),
  "",
  ...[...packagesByText].flatMap(([text, names]) => [separator, `Applies to: ${names.join(", ")}`, separator, "", text, ""]),
];

writeFileSync(resolve("THIRD_PARTY_NOTICES.txt"), lines.join("\n"), "utf8");
process.stdout.write(`[play-notices] Generated THIRD_PARTY_NOTICES.txt (${cargoPackages.length} Cargo, ${npmPackages.length} npm packages, ${packagesByText.size} license texts).\n`);
