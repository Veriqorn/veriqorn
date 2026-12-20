import { describe, expect, it } from "bun:test";

import { McpService } from "../src/domain/mcp";
import type { AppServices } from "../src/services";
import { createProjectScopedServices, createTestApp, defaultAuthUser } from "./test-helpers";

describe("MCP SSE session ownership", () => {
  it("sends message events only to the authenticated owner of the SSE stream", async () => {
    const owner = { ...defaultAuthUser, sub: "owner-1", role: "user" as const };
    const sender = { ...defaultAuthUser, sub: "sender-2", role: "user" as const };
    const mcp = new McpService({
      retrieveEvidence: async ({ projectId }: { projectId: string }) => ({
        status: "ok", generatedAt: "2026-12-19T00:00:00.000Z", totalChunksSearched: 1,
        items: [{ filePath: `${projectId}.ts`, snippet: `private-${projectId}`, relevanceScore: 1, chunkIndex: 0 }],
      }),
    } as any, {} as any);
    const app = createTestApp({
      auth: { verify: async (token) => token === "owner-token" ? owner : sender },
      services: createProjectScopedServices({
        mcp: mcp as AppServices["mcp"],
        projects: { resolveProjectId: async (projectId = "default") => projectId } as unknown as AppServices["projects"],
      }),
    });
    const abort = new AbortController();
    const stream = await app.handle(new Request("http://localhost/api/v1/mcp/sse", {
      headers: { Authorization: "Bearer owner-token", Origin: "http://localhost:3000" },
      signal: abort.signal,
    }));
    expect(stream.status).toBe(200);
    const reader = stream.body!.getReader();

    try {
      const endpoint = new TextDecoder().decode((await reader.read()).value);
      const sessionId = endpoint.match(/sessionId=([0-9a-f-]+)/i)?.[1];
      expect(sessionId).toBeTruthy();

      const post = (token: string, id: number, projectId: string) => app.handle(new Request(
        `http://localhost/api/v1/mcp/messages?projectId=${projectId}&sessionId=${sessionId}`,
        {
          method: "POST",
          headers: { Authorization: `Bearer ${token}`, Origin: "http://localhost:3000", "Content-Type": "application/json" },
          body: JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "search_code", arguments: { query: "private" } } }),
        },
      ));

      const foreign = await post("sender-token", 1, "project-b");
      expect(foreign.status).toBe(200);
      const ownerResponse = await post("owner-token", 2, "project-a");
      expect(ownerResponse.status).toBe(200);
      const message = new TextDecoder().decode((await reader.read()).value);
      expect(message).toContain('"id":2');
      expect(message).not.toContain('"id":1');
      expect(message).toContain("private-project-a");
      expect(message).not.toContain("private-project-b");
    } finally {
      abort.abort();
      await reader.cancel().catch(() => undefined);
    }
  });
});
