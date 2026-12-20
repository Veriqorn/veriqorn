import { expect, test } from "bun:test";
import { createDataSource } from "../src/config";
import { ChatConversation } from "../src/entities/chat-conversation.entity";
import type { AuthUser } from "../src/http";
import type { AppServices } from "../src/services";
import { createServices } from "../src/services";
import { createTestApp, createTestConfig } from "./test-helpers";

const databaseUrl = process.env.VERIQORN_CLEAN_SCHEMA_TEST_URL;
const rustUrl = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_URL;
const rustToken = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN;

const normalizeBody = (value: unknown, options: { ignoreEntityIdentity?: boolean; ignoreEntityDates?: boolean } = {}): unknown => {
  if (Array.isArray(value)) return value.map((entry) => normalizeBody(entry, options));
  if (!value || typeof value !== "object") return value;
  return Object.fromEntries(Object.entries(value).map(([key, entry]) => {
    if (key === "timestamp") return [key, "<response-time>"];
    if (key === "correlationId") return [key, "<request-id>"];
    if (options.ignoreEntityIdentity && key === "id") return [key, "<generated-id>"];
    if (options.ignoreEntityDates && (key === "createdAt" || key === "updatedAt")) return [key, "<database-time>"];
    return [key, normalizeBody(entry, options)];
  }));
};

const responseSnapshot = async (response: Response, options: { ignoreEntityIdentity?: boolean; ignoreEntityDates?: boolean } = {}) => ({
  status: response.status,
  contentType: response.headers.get("content-type"),
  body: response.status === 204 ? null : normalizeBody(await response.clone().json(), options),
});

const call = (app: ReturnType<typeof createTestApp>, method: string, path: string, body?: unknown): Promise<Response> => app.handle(new Request(`http://localhost/api/v1/chat${path}`, {
  method,
  headers: { Authorization: "Bearer synthetic-chat-session", ...(body === undefined ? {} : { "Content-Type": "application/json" }) },
  ...(body === undefined ? {} : { body: JSON.stringify(body) }),
}));

const fakeAuth = (user: AuthUser): AppServices["auth"] => ({
  login: async () => ({ accessToken: "synthetic-chat-session", user }),
  verify: async () => user,
  revoke: async () => undefined,
}) as unknown as AppServices["auth"];

test.skipIf(!(databaseUrl && rustUrl && rustToken))("keeps native chat CRUD HTTP responses, ownership, and Bun rollback in parity", async () => {
  const database = new URL(databaseUrl!);
  if (database.hostname !== "127.0.0.1" || database.pathname !== "/veriqorn_rust_clean_schema_test"
    || new URL(rustUrl!).hostname !== "127.0.0.1") {
    throw new Error("Refusing non-isolated native chat verification target");
  }

  const config = createTestConfig({
    databaseUrl: databaseUrl!, rustRunsUrl: rustUrl!, rustRunsToken: rustToken!,
    rustWritesEnabled: true, rustChatNativeEnabled: true,
  });
  const db = createDataSource(config);
  await db.initialize();
  const userId = 2100000000 + Math.floor(Math.random() * 1000000);
  const owner: AuthUser = { sub: String(userId), email: "synthetic-chat-owner@example.test", name: "Synthetic chat owner", role: "user" };
  const other: AuthUser = { sub: String(userId + 1), email: "synthetic-chat-other@example.test", name: "Synthetic chat other", role: "user" };
  try {
    const bunServices = await createServices({ ...config, rustWritesEnabled: false, rustChatNativeEnabled: false }, db);
    const rustServices = await createServices(config, db);
    const client = rustServices.rustRuns!;
    const bunOwner = createTestApp({ services: { ...bunServices, auth: fakeAuth(owner) } });
    const rustOwner = createTestApp({ services: { ...rustServices, auth: fakeAuth(owner) } });
    const bunOther = createTestApp({ services: { ...bunServices, auth: fakeAuth(other) } });
    const rustOther = createTestApp({ services: { ...rustServices, auth: fakeAuth(other) } });

    const bunCreate = await call(bunOwner, "POST", "/conversations", { projectId: 7301 });
    const rustCreate = await call(rustOwner, "POST", "/conversations", { projectId: 7301 });
    expect(await responseSnapshot(bunCreate, { ignoreEntityIdentity: true, ignoreEntityDates: true }))
      .toEqual(await responseSnapshot(rustCreate, { ignoreEntityIdentity: true, ignoreEntityDates: true }));
    const bunConversation = (await bunCreate.clone().json()).data as { id: number };
    const rustConversation = (await rustCreate.clone().json()).data as { id: number };

    expect(await responseSnapshot(await call(bunOwner, "GET", "/conversations")))
      .toEqual(await responseSnapshot(await call(rustOwner, "GET", "/conversations")));
    expect(await responseSnapshot(await call(bunOwner, "GET", `/conversations/${rustConversation.id}`)))
      .toEqual(await responseSnapshot(await call(rustOwner, "GET", `/conversations/${rustConversation.id}`)));
    expect(await responseSnapshot(await call(bunOther, "GET", `/conversations/${rustConversation.id}`)))
      .toEqual(await responseSnapshot(await call(rustOther, "GET", `/conversations/${rustConversation.id}`)));

    const bunTitle = await call(bunOwner, "PUT", `/conversations/${rustConversation.id}/title`, { title: "Synthetic title" });
    const rustTitle = await call(rustOwner, "PUT", `/conversations/${rustConversation.id}/title`, { title: "Synthetic title" });
    expect(await responseSnapshot(bunTitle, { ignoreEntityDates: true }))
      .toEqual(await responseSnapshot(rustTitle, { ignoreEntityDates: true }));

    const bunMessage = await call(bunOwner, "POST", `/conversations/${rustConversation.id}/messages`, { role: "user", content: "synthetic prompt" });
    const rustMessage = await call(rustOwner, "POST", `/conversations/${rustConversation.id}/messages`, { role: "user", content: "synthetic prompt" });
    expect(await responseSnapshot(bunMessage, { ignoreEntityIdentity: true, ignoreEntityDates: true }))
      .toEqual(await responseSnapshot(rustMessage, { ignoreEntityIdentity: true, ignoreEntityDates: true }));
    const message = (await bunMessage.clone().json()).data as { id: number };
    const rustMessageData = (await rustMessage.clone().json()).data as { id: number };

    expect(await responseSnapshot(await call(bunOwner, "GET", `/conversations/${rustConversation.id}/messages`)))
      .toEqual(await responseSnapshot(await call(rustOwner, "GET", `/conversations/${rustConversation.id}/messages`)));
    expect(await responseSnapshot(await call(bunOwner, "GET", `/conversations/${rustConversation.id}`)))
      .toEqual(await responseSnapshot(await call(rustOwner, "GET", `/conversations/${rustConversation.id}`)));
    expect(await responseSnapshot(await call(bunOther, "DELETE", `/messages/${message.id}`)))
      .toEqual(await responseSnapshot(await call(rustOther, "DELETE", `/messages/${message.id}`)));
    expect((await call(bunOther, "DELETE", `/messages/${message.id}`)).status).toBe(403);

    const originalAdd = client.addChatMessage;
    const originalBunAdd = rustServices.chat.addMessage;
    let rustDispatches = 0;
    let bunFallbacks = 0;
    rustServices.rustRuns!.addChatMessage = async () => { rustDispatches++; throw new Error("Rust chat request failed after dispatch"); };
    rustServices.chat.addMessage = async (...args) => { bunFallbacks++; return originalBunAdd.apply(rustServices.chat, args); };
    try {
      const failed = await call(rustOwner, "POST", `/conversations/${rustConversation.id}/messages`, { content: "synthetic no-retry" });
      expect(failed.status).toBe(500);
      expect(rustDispatches).toBe(1);
      expect(bunFallbacks).toBe(0);
    } finally {
      rustServices.rustRuns!.addChatMessage = originalAdd;
      rustServices.chat.addMessage = originalBunAdd;
    }

    expect(await responseSnapshot(await call(rustOwner, "DELETE", `/messages/${message.id}`)))
      .toEqual(await responseSnapshot(await call(bunOwner, "DELETE", `/messages/${rustMessageData.id}`)));
    expect(await responseSnapshot(await call(rustOwner, "DELETE", `/conversations/${rustConversation.id}`)))
      .toEqual(await responseSnapshot(await call(bunOwner, "DELETE", `/conversations/${bunConversation.id}`)));

    const fallbackServices = {
      ...rustServices,
      config: { ...rustServices.config, rustChatNativeEnabled: false },
      auth: fakeAuth(owner),
    };
    const fallbackApp = createTestApp({ services: fallbackServices });
    const originalCreate = client.createChatConversation;
    client.createChatConversation = async () => { throw new Error("Rust must not be called when the chat gate is disabled"); };
    try {
      expect((await call(fallbackApp, "POST", "/conversations")).status).toBe(200);
    } finally {
      client.createChatConversation = originalCreate;
    }

  } finally {
    await db.getRepository(ChatConversation).delete({ userId }).catch(() => undefined);
    await db.getRepository(ChatConversation).delete({ userId: userId + 1 }).catch(() => undefined);
    await db.destroy();
  }
});
