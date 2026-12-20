import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";

import { extractReadmeLicenseText } from "./readme-license";

type PackageManifest = {
  name: string;
  version: string;
  license?: string;
  dependencies?: Record<string, string>;
  optionalDependencies?: Record<string, string>;
};

const repository = realpathSync(resolve(import.meta.dir, "../.."));
const workspaces = ["backend", "frontend", "packages/contracts", "packages/extension-sdk"]
  .map((directory) => realpathSync(join(repository, directory)));
const workspaceRoots = new Set(workspaces);
const seen = new Set<string>();
const missingRequired = new Set<string>();
const missingOptional = new Set<string>();
const entries = new Map<string, { license?: string; notices: Array<{ name: string; content: string; hash: string }> }>();

const sha256 = (data: Uint8Array) => createHash("sha256").update(data).digest("hex");
const withinRepository = (directory: string) => directory === repository || directory.startsWith(repository + sep);
const compare = (a: string, b: string) => a < b ? -1 : a > b ? 1 : 0;

function resolveInstalledPackage(from: string, name: string): string | undefined {
  if (!/^(?:@[\w.-]+\/)?[\w.-]+$/.test(name) || name.split("/").some((part) => part === "." || part === "..")) {
    throw new Error(`Invalid dependency name: ${name}`);
  }
  for (let directory = from; withinRepository(directory); directory = dirname(directory)) {
    const candidate = join(directory, "node_modules", name, "package.json");
    if (!existsSync(candidate)) continue;
    const resolved = dirname(realpathSync(candidate));
    if (!withinRepository(resolved)) throw new Error(`Installed dependency escapes the repository: ${name}`);
    return resolved;
  }
}

function visit(directory: string): void {
  if (seen.has(directory)) return;
  seen.add(directory);
  const manifest = JSON.parse(readFileSync(join(directory, "package.json"), "utf8")) as PackageManifest;
  const id = `${manifest.name}@${manifest.version}`;
  if (!workspaceRoots.has(directory)) {
    const notices = readdirSync(directory, { withFileTypes: true })
      .filter((file) => file.isFile() && /^(?:licen[cs]e|copying|notice)(?:[-_.].*)?$/i.test(file.name))
      .sort((a, b) => compare(a.name, b.name))
      .map((file) => {
        const bytes = readFileSync(join(directory, file.name));
        return { name: file.name, content: new TextDecoder("utf-8", { fatal: true }).decode(bytes), hash: sha256(bytes) };
      });
    if (!notices.some(({ name }) => /^(?:licen[cs]e|copying)(?:[-_.].*)?$/i.test(name)) && manifest.license === "MIT") {
      const readmePath = join(directory, "README.md");
      if (existsSync(readmePath)) {
        const readme = new TextDecoder("utf-8", { fatal: true }).decode(readFileSync(readmePath));
        const license = extractReadmeLicenseText(readme, manifest.license);
        if (license) notices.push(license);
      }
    }
    const entry = { license: manifest.license, notices };
    const previous = entries.get(id);
    if (previous && JSON.stringify(previous) !== JSON.stringify(entry)) {
      throw new Error(`Installed copies of ${id} have different notices`);
    }
    entries.set(id, entry);
  }
  const dependencies = { ...manifest.dependencies, ...manifest.optionalDependencies };
  for (const name of Object.keys(dependencies).sort(compare)) {
    const target = resolveInstalledPackage(directory, name);
    if (target) {
      visit(target);
    } else {
      const missing = Object.hasOwn(manifest.optionalDependencies ?? {}, name) ? missingOptional : missingRequired;
      missing.add(`${id} -> ${name}@${dependencies[name]}`);
    }
  }
}

for (const directory of workspaces) visit(directory);
const inventory = [...entries].sort(([a], [b]) => compare(a, b));
const needsReview = inventory.filter(([, entry]) => !entry.license || !entry.notices.some(({ name }) => !/^notice/i.test(name)));
const lines = [
  "Third-party notices for the installed Veriqorn Community dependency tree",
  "Source-level draft. Match packages and notices to the exact Linux image SBOM before distribution.",
  `Lockfile SHA-256: ${sha256(readFileSync(join(repository, "bun.lock")))}`,
  `Audit platform: ${process.platform}/${process.arch}`,
  `Roots: ${workspaces.map((path) => relative(repository, path).split(sep).join("/")).join(", ")}`,
  "Scope: installed dependencies and optionalDependencies. Includes neither devDependencies nor dependencies reachable only through peerDependencies.",
  `Installed package versions: ${inventory.length}`,
  `Missing license declaration or complete license text: ${needsReview.map(([id]) => id).join(", ") || "none"}`,
  `Missing optional dependencies: ${[...missingOptional].sort(compare).join(", ") || "none"}`,
  `Missing required dependencies: ${[...missingRequired].sort(compare).join(", ") || "none"}`,
];

for (const [id, entry] of inventory) {
  lines.push("", `=== ${id} | ${entry.license ?? "LICENSE NOT DECLARED"} ===`);
  for (const file of entry.notices) {
    lines.push(`----- BEGIN ${file.name} (SHA-256 ${file.hash}) -----`, file.content, `----- END ${file.name} -----`);
  }
}
const output = lines.join("\n") + "\n";
if (process.argv[2]) {
  writeFileSync(process.argv[2], output, { encoding: "utf8", flag: "wx" });
} else {
  process.stdout.write(output);
}
if (missingRequired.size) process.exitCode = 1;
