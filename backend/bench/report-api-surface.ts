import { readFileSync, writeFileSync } from "node:fs";
import { createTestApp } from "../test/test-helpers";

const app = createTestApp();
const routeKeys = new Set(app.routes.map(({ method, path }) => `${method} ${path}`));
const routes = [...routeKeys].sort().map((entry) => {
  const delimiter = entry.indexOf(" ");
  return { method: entry.slice(0, delimiter), path: entry.slice(delimiter + 1) };
});
const counts: Record<string, number> = {};
for (const { method } of routes) counts[method] = (counts[method] ?? 0) + 1;

const output = JSON.stringify({
  scope: "Community gateway route registration with test services and no extension modules",
  count: routes.length,
  counts,
  routes,
}, null, 2) + "\n";
const args = process.argv.slice(2);
if (args.length === 0) {
  process.stdout.write(output);
} else if (args.length === 2 && args[0] === "--check") {
  if (readFileSync(args[1]!, "utf8") !== output) {
    throw new Error("The Community gateway route registrations differ from the saved inventory");
  }
  console.log(`Compared the saved Community inventory with ${routes.length} route registrations`);
} else if (args.length === 1) {
  writeFileSync(args[0]!, output, { encoding: "utf8", flag: "wx" });
} else {
  throw new Error("Usage: bun bench/report-api-surface.ts [<new file.json> | --check <file.json>]");
}
