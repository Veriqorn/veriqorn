// Reports the error contract the backend can return: every status and code
// pair raised through HttpError, plus the status-to-code defaults.
//
// R0 asks for the errors to be frozen alongside the routes, because a client
// branches on the code, not on the prose. The scan is static on purpose: a
// runtime sweep would have to provoke every failure, while these call sites are
// the full set of codes the server can produce.
//
// Usage: bun bench/report-error-contract.ts [<new file.json> | --check <file.json>]

import { readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";

const sourceRoot = resolve(import.meta.dir, "..", "src");

const walk = (directory: string): string[] =>
  readdirSync(directory).flatMap((entry) => {
    const path = join(directory, entry);
    return statSync(path).isDirectory() ? walk(path) : path.endsWith(".ts") ? [path] : [];
  });

// `new HttpError(status, "CODE", ...)` and the bare `HttpError(status, "CODE")`
// form used inside helpers are both counted.
const callSite = /HttpError\(\s*(\d{3})\s*,\s*"([A-Z0-9_]+)"/g;
const raised = new Map<string, Set<string>>();

for (const file of walk(sourceRoot).sort()) {
  const text = readFileSync(file, "utf8");
  for (const match of text.matchAll(callSite)) {
    const key = `${match[1]} ${match[2]}`;
    const where = raised.get(key) ?? new Set<string>();
    where.add(relative(sourceRoot, file).replaceAll("\\", "/"));
    raised.set(key, where);
  }
}

const errors = [...raised.entries()]
  .sort(([left], [right]) => left.localeCompare(right))
  .map(([key, files]) => {
    const [status, code] = key.split(" ");
    return { status: Number(status), code, sources: [...files].sort() };
  });

const byStatus: Record<string, number> = {};
for (const { status } of errors) byStatus[status] = (byStatus[status] ?? 0) + 1;

const output = `${JSON.stringify(
  {
    scope: "error codes raised through HttpError in the Community backend sources",
    // These are produced when a thrown error carries no explicit code.
    statusDefaults: {
      400: "BAD_REQUEST",
      401: "UNAUTHORIZED",
      403: "FORBIDDEN",
      404: "NOT_FOUND",
      409: "CONFLICT",
      429: "RATE_LIMITED",
      other: "INTERNAL_ERROR",
    },
    count: errors.length,
    countsByStatus: byStatus,
    errors,
  },
  null,
  2,
)}\n`;

const args = process.argv.slice(2);
if (args.length === 0) {
  process.stdout.write(output);
} else if (args.length === 2 && args[0] === "--check") {
  if (readFileSync(args[1]!, "utf8") !== output) {
    throw new Error("The error contract differs from the saved inventory");
  }
  console.log(`Compared the saved error contract with ${errors.length} status and code pairs`);
} else if (args.length === 1) {
  writeFileSync(args[0]!, output, { encoding: "utf8", flag: "wx" });
} else {
  throw new Error("Usage: bun bench/report-error-contract.ts [<new file.json> | --check <file.json>]");
}
