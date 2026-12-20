import "reflect-metadata";
import { expect, setSystemTime, test } from "bun:test";
import { createHmac } from "node:crypto";
import { mkdtemp, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import AdmZip from "adm-zip";
import { SignJWT, jwtVerify } from "jose";
import { hash } from "bcrypt";
import { broadcastRunEvent } from "../src/app";
import { createDataSource } from "../src/config";
import { prepareDatabase } from "../src/database";
import type { TestResultsForRunResponse } from "../src/domain/test-results-query";
import { User } from "../src/entities/user.entity";
import { ApiKey } from "../src/entities/api-key.entity";
import { ProjectMembership } from "../src/entities/project-membership.entity";
import { Project } from "../src/entities/project.entity";
import { createServices } from "../src/services";
import { createTestApp, createTestConfig, defaultAuthUser } from "./test-helpers";

const databaseUrl = process.env.VERIQORN_CLEAN_SCHEMA_TEST_URL;
const rustUrl = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_URL;
const token = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN;
const jwtSecret = process.env.VERIQORN_CLEAN_SESSION_TEST_SECRET;

test.skipIf(!(databaseUrl && rustUrl && token && jwtSecret))("imports both pilot archives through the public API and confirms run history", async () => {
  const database = new URL(databaseUrl!);
  if (database.hostname !== "127.0.0.1" || database.pathname !== "/veriqorn_rust_clean_schema_test"
    || new URL(rustUrl!).hostname !== "127.0.0.1") {
    throw new Error("Refusing non-isolated pilot verification target");
  }

  const dir = await mkdtemp(join(tmpdir(), "veriqorn-pilot-archives-"));
  const credentials = { email: "synthetic-pilot@example.test", password: crypto.randomUUID() };
  const uploadsDir = join(dir, "uploads");
  const config = createTestConfig({
    databaseUrl, uploadsDir, bootstrapAdminEmail: credentials.email, bootstrapAdminPassword: credentials.password,
    jwtSecret,
  });
  const db = createDataSource(config);
  try {
    await db.initialize();
    await prepareDatabase(config, db);
    const bunServices = await createServices(config, db);
    const rustServices = await createServices({
      ...config, rustRunsUrl: rustUrl, rustRunsToken: token, rustWritesEnabled: true,
      rustAllureScalarsEnabled: true, rustAllureResultsEnabled: true, rustAllureStepsEnabled: true,
      rustAllureAttachmentReferencesEnabled: true, rustAllureObjectMetadataEnabled: true,
      rustAllureInlineContentEnabled: true, rustAllureResultAttachmentsEnabled: true, rustAllureMergeDeleteEnabled: true,
      rustAuthJwtEnabled: true,
      rustAuthJwtIssueEnabled: true,
      rustAuthApiKeyReadsEnabled: true,
      rustAuthApiKeyTouchesEnabled: true,
      rustProjectAccessReadsEnabled: true,
      rustProjectListEnabled: true,
      rustProjectCreateEnabled: true,
      rustProjectDetailsWriteEnabled: true,
      rustProjectDefaultWriteEnabled: true,
      rustProjectPermanentDeleteEnabled: true,
      rustProjectMembershipWritesEnabled: true,
      rustApiKeyWritesEnabled: true,
      rustAccountWritesEnabled: true,
    }, db);
    const client = rustServices.rustRuns!;
    const readSnapshot = client.getResultsSnapshot.bind(client);
    client.getResultsSnapshot = async (...args) => {
      const snapshot = await readSnapshot(...args);
      expect(snapshot).toBeDefined();
      return snapshot;
    };

    const apps = [bunServices, rustServices].map((services) => createTestApp({ services }));
    const session = await apps[0]!.handle(new Request("http://localhost/api/v1/auth/session", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(credentials),
    }));
    expect(session.status).toBe(200);
    const cookie = session.headers.get("Set-Cookie")?.split(";", 1)[0];
    if (!cookie) throw new Error("Pilot session returned no cookie");
    const headers = { Cookie: cookie };
    const prefix = "http://localhost/api/v1/projects/default";
    const runIds: number[] = [];
    for (const [batch, app] of apps.entries()) {
      const fixture = join(dir, `batch-${batch}`);
      const output = Bun.spawnSync([process.execPath, join(import.meta.dir, "../bench/allure-fixtures.ts"), fixture, "1000", "plain", String(batch)]);
      if (!output.success) throw new Error(output.stderr.toString());
      const zip = new AdmZip();
      zip.addLocalFolder(fixture);
      expect(zip.getEntries()).toHaveLength(1000);
      const form = new FormData();
      form.set("file", new File([Uint8Array.from(zip.toBuffer())], `pilot-${batch}.zip`, { type: "application/zip" }));
      form.set("sourceKind", "ci_archive");
      form.set("runName", `Synthetic pilot ${batch}`);
      const response = await app.handle(new Request(`${prefix}/imports/allure-jobs`, { method: "POST", headers, body: form }));
      if (response.status !== 200) throw new Error(`ZIP import returned ${response.status}: ${await response.text()}`);
      const receipt = await response.json();
      expect(receipt.data.job).toEqual({ sourceKind: "ci_archive", merged: false, status: "completed" });
      expect(receipt.data.testRun).toMatchObject({ status: "completed", stats: { total: 1000, failed: 100, passed: 900 } });
      runIds.push(receipt.data.testRun.id);
    }

    try {
      setSystemTime(new Date());
      const responses = await Promise.all(apps.map((app) => app.handle(
        new Request(`${prefix}/runs/${runIds[1]}/results`, { headers }),
      )));
      for (const response of responses) expect(response.status).toBe(200);
      const [bun, rust] = await Promise.all(responses.map((response) => response.json()));
      expect(rust).toEqual(bun);
      const results = rust.data as TestResultsForRunResponse;
      expect(results.total).toBe(1000);
      const failures = results.items.filter((item) => item.status === "failed");
      expect(failures).toHaveLength(100);
      const checkout = failures.find((item) => item.name === "Synthetic checkout 10");
      expect(checkout?.history).toEqual(expect.arrayContaining([
        expect.objectContaining({ testRunId: String(runIds[0]), status: "failed" }),
      ]));
      expect(checkout?.steps[0]?.childSteps?.[0]?.name).toBe("confirm");
    } finally {
      setSystemTime();
    }
    const retryZip = new AdmZip();
    retryZip.addFile("pilot-rerun-result.json", Buffer.from(JSON.stringify({
      uuid: crypto.randomUUID(), name: "Synthetic checkout 10", status: "passed",
      start: 1735691600000, stop: 1735691600100,
    })));
    const retryForm = new FormData();
    retryForm.set("file", new File([Uint8Array.from(retryZip.toBuffer())], "pilot-rerun.zip", { type: "application/zip" }));
    retryForm.set("sourceKind", "ci_archive");
    retryForm.set("parentRunId", String(runIds[1]));
    const retry = await apps[1]!.handle(new Request(`${prefix}/imports/allure-jobs`, {
      method: "POST", headers, body: retryForm,
    }));
    if (retry.status !== 200) throw new Error(`ZIP merge returned ${retry.status}: ${await retry.text()}`);
    const retryReceipt = await retry.json();
    expect(retryReceipt.data.job).toMatchObject({ merged: true, status: "completed" });
    const afterRetry = await apps[1]!.handle(new Request(`${prefix}/runs/${runIds[1]}/results`, { headers }));
    expect(afterRetry.status).toBe(200);
    const retried = (await afterRetry.json()).data as TestResultsForRunResponse;
    expect(retried.total).toBe(1000);
    expect(retried.items.filter((item) => item.name === "Synthetic checkout 10")).toEqual([
      expect.objectContaining({ status: "passed", history: expect.arrayContaining([
        expect.objectContaining({ testRunId: String(runIds[0]), status: "failed" }),
      ]) }),
    ]);
    for (const batchDirectory of await readdir(uploadsDir)) {
      expect(await readdir(join(uploadsDir, batchDirectory))).toEqual([]);
    }

    const users = db.getRepository(User);
    const user = await users.findOneByOrFail({ email: credentials.email });
    const passwordsReadable = await db.query(`SELECT has_column_privilege('veriqorn_rust_reader', 'public."user"', 'password', 'SELECT') AS allowed`);
    expect(passwordsReadable[0].allowed).toBe(false);
    const sessionUrl = "http://localhost/api/v1/auth/session";
    const rawSessionToken = cookie.slice(cookie.indexOf("=") + 1);
    const policyProof = createHmac("sha256", jwtSecret!).update(JSON.stringify([
      "veriqorn-rust-jwt-policy-v1", config.jwtIssuer, config.jwtAudience,
    ])).digest("base64url");
    const verifyJwt = (token: string) => client.verifySessionJwt(token, policyProof);
    expect(await verifyJwt(rawSessionToken)).toEqual({
      sub: String(user.id), name: user.name, role: user.role, email: user.email,
    });
    const encoder = new TextEncoder();
    const keyBytes = encoder.encode(jwtSecret!);
    const now = Math.floor(Date.now() / 1000);
    const signedFixture = (header: { alg: string; typ?: string } = { alg: "HS256" }) => new SignJWT({ sv: user.sessionVersion })
      .setProtectedHeader(header).setIssuer(config.jwtIssuer).setAudience(config.jwtAudience)
      .setSubject(String(user.id)).setIssuedAt(now).setExpirationTime(now + 60);
    expect(await verifyJwt(await signedFixture().setExpirationTime(now - 1).sign(keyBytes))).toBeNull();
    expect(await verifyJwt(await signedFixture().setNotBefore(now + 30).sign(keyBytes))).toBeNull();
    expect(await verifyJwt(await signedFixture().setIssuer("synthetic other issuer").sign(keyBytes))).toBeNull();
    expect(await verifyJwt(await signedFixture().setAudience("synthetic other audience").sign(keyBytes))).toBeNull();
    expect(await verifyJwt(await signedFixture().sign(encoder.encode(crypto.randomUUID())))).toBeNull();
    expect(await verifyJwt(await signedFixture().setAudience(["synthetic extra audience", config.jwtAudience]).sign(keyBytes))).toMatchObject({ sub: String(user.id) });
    const legacyJwt = await signedFixture({ alg: "HS256", typ: "JWT" }).sign(keyBytes);
    expect(await verifyJwt(legacyJwt)).toBeUndefined();
    expect((await apps[1]!.handle(new Request(sessionUrl, { headers: { Authorization: `Bearer ${legacyJwt}` } }))).status).toBe(200);
    const rotatedSecret = crypto.randomUUID() + crypto.randomUUID();
    const rotated = await createServices({ ...rustServices.config, jwtSecret: rotatedSecret }, db);
    const rotatedApp = createTestApp({ services: rotated });
    expect((await rotatedApp.handle(new Request(sessionUrl, { headers }))).status).toBe(401);
    const renewedToken = await signedFixture().sign(encoder.encode(rotatedSecret));
    expect((await rotatedApp.handle(new Request(sessionUrl, { headers: { Authorization: `Bearer ${renewedToken}` } }))).status).toBe(200);
    const authenticate = (app: typeof rotatedApp, email: string, password: string) => app.handle(new Request(sessionUrl, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ email, password }),
    }));
    const rustIssue = client.issueSessionJwt.bind(client);
    let issuedByRust = 0;
    client.issueSessionJwt = async (...args) => {
      const issued = await rustIssue(...args);
      expect(typeof issued).toBe("string");
      issuedByRust++;
      return issued;
    };
    const readCookieToken = (response: Response) => {
      const pair = response.headers.get("Set-Cookie")?.split(";", 1)[0] ?? "";
      return pair.slice(pair.indexOf("=") + 1);
    };
    try {
      await expect(rustServices.auth.login(credentials.email, "synthetic wrong password")).rejects.toThrow("Invalid email or password");
      expect(issuedByRust).toBe(0);
      const nativeLogin = await authenticate(apps[1]!, credentials.email, credentials.password);
      expect(nativeLogin.status).toBe(200);
      expect(issuedByRust).toBe(1);
      const { payload, protectedHeader } = await jwtVerify(readCookieToken(nativeLogin), keyBytes);
      expect(protectedHeader).toEqual({ alg: "HS256" });
      expect(payload).toMatchObject({ sub: String(user.id), iss: config.jwtIssuer, aud: config.jwtAudience, sv: user.sessionVersion });
      expect(payload.exp! - payload.iat!).toBe(86_400);
      expect((await apps[0]!.handle(new Request("http://localhost/api/v1/me", { headers: { Authorization: `Bearer ${readCookieToken(nativeLogin)}` } }))).status).toBe(200);
    } finally {
      client.issueSessionJwt = rustIssue;
    }
    client.issueSessionJwt = async () => null;
    try {
      await expect(rustServices.auth.login(credentials.email, credentials.password)).rejects.toThrow("Invalid email or password");
    } finally {
      client.issueSessionJwt = rustIssue;
    }
    const rotatedLogin = await rotated.auth.login(credentials.email, credentials.password);
    expect((await jwtVerify(rotatedLogin.accessToken, encoder.encode(rotatedSecret))).payload.sub).toBe(String(user.id));
    const issueNow = Math.floor(Date.now() / 1000);
    const unsigned = { sub: String(user.id), name: user.name, role: user.role, email: user.email, sv: user.sessionVersion,
      iss: config.jwtIssuer, aud: config.jwtAudience, iat: issueNow, exp: issueNow + 86_400 };
    const signIssueProof = (claims: string) => createHmac("sha256", keyBytes).update("veriqorn-rust-jwt-issue-v1\0").update(claims).digest("base64url");
    const claims = JSON.stringify(unsigned);
    const proof = signIssueProof(claims);
    expect(await rustIssue(claims, policyProof)).toBeUndefined();
    expect(await rustIssue(JSON.stringify({ ...unsigned, name: "different fixture" }), proof)).toBeUndefined();
    const oldClaims = JSON.stringify({ ...unsigned, iat: issueNow - 60, exp: issueNow - 60 + 86_400 });
    expect(await rustIssue(oldClaims, signIssueProof(oldClaims))).toBeUndefined();
    const staleSession = JSON.stringify({ ...unsigned, sv: user.sessionVersion + 1 });
    expect(await rustIssue(staleSession, signIssueProof(staleSession))).toBeNull();
    const expectedToken = await new SignJWT(unsigned).setProtectedHeader({ alg: "HS256" }).sign(keyBytes);
    expect(await rustIssue(claims, proof)).toBe(expectedToken);
    expect(await rustIssue(claims, proof)).toBe(expectedToken);

    const legacyPassword = `Synthetic legacy ${crypto.randomUUID()}`;
    const legacyAccount = await users.save(users.create({ email: "synthetic-rehash@example.test", name: "Legacy fixture", password: await hash(legacyPassword, 4) }));
    const originalUpdate = users.update.bind(users);
    const concurrentHash = await hash(`Synthetic concurrent ${crypto.randomUUID()}`, 4);
    users.update = async (...args) => {
      await originalUpdate(legacyAccount.id, { password: concurrentHash, sessionVersion: 1 });
      return originalUpdate(...args);
    };
    try {
      await expect(rustServices.auth.login(legacyAccount.email, legacyPassword)).rejects.toThrow("Invalid email or password");
      const saved = await users.findOneByOrFail({ id: legacyAccount.id });
      expect(saved.sessionVersion).toBe(1);
      expect(saved.password === concurrentHash).toBe(true);
    } finally {
      users.update = originalUpdate;
    }
    const keyUrl = "http://localhost/api/v1/me/api-keys";
    const issue = async (mode: number, expiresAt: Date) => {
      const response = await apps[mode]!.handle(new Request(keyUrl, {
        method: "POST", headers: { ...headers, "Content-Type": "application/json" },
        body: JSON.stringify({ name: "synthetic pilot API key", expiresAt: expiresAt.toISOString() }),
      }));
      expect(response.status).toBe(200);
      return (await response.json()).data as { id: number; key: string; keyPrefix: string; expiresAt: string; lastUsedAt: string | null };
    };
    const apiKeys = db.getRepository(ApiKey);
    const expiresAt = new Date(Date.now() + 60_000);
    const expiredKey = await issue(0, new Date(Date.now() - 60_000));
    const originalKeySave = apiKeys.save;
    let bunKeySaves = 0;
    apiKeys.save = ((...args: Parameters<typeof originalKeySave>) => {
      bunKeySaves++;
      return originalKeySave.apply(apiKeys, args);
    }) as typeof originalKeySave;
    const activeKey = await issue(1, expiresAt).finally(() => { apiKeys.save = originalKeySave; });
    expect(bunKeySaves).toBe(0);
    expect(activeKey).toMatchObject({ keyPrefix: activeKey.key.slice(0, 12), expiresAt: expiresAt.toISOString(), lastUsedAt: null });
    expect(await client.revokeProfileApiKey(user.id + 1, activeKey.id)).toBe(false);
    const originalKeyList = apiKeys.find;
    let bunKeyLists = 0;
    apiKeys.find = function (...args) {
      bunKeyLists++;
      return originalKeyList.apply(this, args);
    };
    try {
      const responses = await Promise.all(apps.map((app) => app.handle(new Request(keyUrl, { headers }))));
      for (const response of responses) expect(response.status).toBe(200);
      const [bunList, rustList] = await Promise.all(responses.map(async (response) => (await response.json()).data));
      expect(rustList).toEqual(bunList);
      expect(rustList).toHaveLength(2);
      expect(rustList.map((key: object) => Object.keys(key).sort())).toEqual(Array(2).fill([
        "createdAt", "expiresAt", "id", "keyPrefix", "lastUsedAt", "name",
      ]));
      expect(bunKeyLists).toBe(1);
      expect(await client.listProfileApiKeys(user.id + 1)).toEqual([]);
    } finally {
      apiKeys.find = originalKeyList;
    }
    const apiSession = (key: string) => apps[1]!.handle(new Request(sessionUrl, { headers: { Authorization: `Bearer ${key}` } }));
    const originalKeyFind = apiKeys.findOne;
    const originalKeyUpdate = apiKeys.update;
    let bunKeyLookups = 0;
    let bunKeyTouches = 0;
    apiKeys.findOne = function (...args) {
      bunKeyLookups++;
      return originalKeyFind.apply(this, args);
    };
    apiKeys.update = function (...args) {
      bunKeyTouches++;
      return originalKeyUpdate.apply(this, args);
    };
    try {
      const authenticated = await apiSession(activeKey.key);
      expect(authenticated.status).toBe(200);
      expect(await authenticated.json()).toMatchObject({ data: { user: { email: credentials.email, role: "admin" } } });
      expect((await apiSession(expiredKey.key)).status).toBe(401);
      const stored = await apiKeys.find({ where: { userId: user.id }, order: { id: "ASC" } });
      expect(stored.find((key) => key.id === activeKey.id)?.lastUsedAt).toBeInstanceOf(Date);
      expect(stored.find((key) => key.id === expiredKey.id)?.lastUsedAt).toBeNull();
      expect(bunKeyLookups).toBe(0);
      expect(bunKeyTouches).toBe(0);
      const latestTouch = stored.find((key) => key.id === activeKey.id)?.lastUsedAt ?? null;
      expect(await client.touchApiKey(activeKey.id, "0".repeat(64), new Date("2024-01-01T00:00:00Z"))).toBe(false);
      expect((await apiKeys.find({ where: { id: activeKey.id } }))[0]?.lastUsedAt).toEqual(latestTouch);

      const rustReadOnly = await createServices({ ...rustServices.config, rustAuthApiKeyTouchesEnabled: false }, db);
      expect((await createTestApp({ services: rustReadOnly }).handle(new Request(sessionUrl, {
        headers: { Authorization: `Bearer ${activeKey.key}` },
      }))).status).toBe(200);
      expect(bunKeyLookups).toBe(0);
      expect(bunKeyTouches).toBe(1);
      const revoked = await apps[1]!.handle(new Request(`${keyUrl}/${activeKey.id}`, { method: "DELETE", headers }));
      expect(revoked.status).toBe(200);
      expect(bunKeyLookups).toBe(0);
      expect((await apps[1]!.handle(new Request(`${keyUrl}/${activeKey.id}`, { method: "DELETE", headers }))).status).toBe(403);
      const lookupsAfterRevoke = bunKeyLookups;
      expect((await apiSession(activeKey.key)).status).toBe(401);
      expect(bunKeyLookups).toBe(lookupsAfterRevoke);
    } finally {
      apiKeys.findOne = originalKeyFind;
      apiKeys.update = originalKeyUpdate;
    }

    const originalUserSave = users.save;
    let bunProfileWrites = 0;
    users.save = ((...args: Parameters<typeof originalUserSave>) => {
      bunProfileWrites++;
      return originalUserSave.apply(users, args);
    }) as typeof originalUserSave;
    try {
      const renamed = await apps[1]!.handle(new Request("http://localhost/api/v1/me", {
        method: "PUT", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify({ name: " Synthetic renamed user " }),
      }));
      expect(renamed.status).toBe(200);
      expect(await renamed.json()).toMatchObject({ data: { name: "Synthetic renamed user", role: "admin" } });
      expect(bunProfileWrites).toBe(0);
      expect((await users.findOneByOrFail({ id: user.id })).name).toBe("Synthetic renamed user");
    } finally {
      users.save = originalUserSave;
    }
    const otherProject = await bunServices.projects.createProject({ name: "Synthetic private project" });
    const archivedProject = await bunServices.projects.createProject({ name: "Synthetic archived project" });
    await db.getRepository(Project).update(archivedProject.id, { isArchived: true });
    const projectListUrl = "http://localhost/api/v1/projects";
    const getProjects = (mode: number, query = "") => apps[mode]!.handle(new Request(`${projectListUrl}${query}`, { headers }));
    const listProjects = client.listProjects.bind(client);
    let nativeProjectLists = 0;
    client.listProjects = async (...args) => {
      const result = await listProjects(...args);
      expect(result).toBeDefined();
      nativeProjectLists++;
      return result;
    };
    for (const includeArchived of [false, true]) {
      const query = `?includeArchived=${includeArchived}`;
      const responses = await Promise.all([getProjects(0, query), getProjects(1, query)]);
      for (const response of responses) expect(response.status).toBe(200);
      const [bunProjects, rustProjects] = await Promise.all(responses.map(async (response) => (await response.json()).data));
      expect(rustProjects).toEqual(bunProjects);
      expect(rustProjects.map((project: { id: string }) => project.id)).toEqual(includeArchived
        ? ["default", archivedProject.id, otherProject.id] : ["default", otherProject.id]);
    }
    expect(nativeProjectLists).toBe(2);
    const createProject = (mode: number, name: string, key: string, isDefault = false) => apps[mode]!.handle(new Request(projectListUrl, {
      method: "POST", headers: { ...headers, "Content-Type": "application/json" },
      body: JSON.stringify({ name, key, description: " Synthetic project description ", ...(isDefault ? { isDefault: true } : {}) }),
    }));
    const submitProject = client.createProject.bind(client);
    let nativeProjectWrites = 0;
    client.createProject = async (...args) => {
      nativeProjectWrites++;
      await submitProject(...args);
    };
    const [legacyProject, nativeProject] = await Promise.all([
      createProject(0, " Synthetic creation ", " Fixture old "), createProject(1, " Synthetic creation ", " Fixture new "),
    ]);
    expect(legacyProject.status).toBe(200);
    expect(nativeProject.status).toBe(200);
    const legacyProjectBody = (await legacyProject.json()).data;
    const nativeProjectBody = (await nativeProject.json()).data;
    expect(nativeProjectBody).toEqual({ ...legacyProjectBody, id: expect.any(String), key: "fixture-new", createdAt: expect.any(String), updatedAt: expect.any(String) });
    const projectRepo = db.getRepository(Project);
    const storedProject = await projectRepo.findOneByOrFail({ id: nativeProjectBody.id });
    expect(storedProject.createdAt.toISOString()).toBe(nativeProjectBody.createdAt);
    expect(storedProject.updatedAt.toISOString()).toBe(nativeProjectBody.updatedAt);
    const collisions = await Promise.all(Array.from({ length: 5 }, () => createProject(1, "Concurrent fixture", "Fixture new")));
    for (const response of collisions) expect(response.status).toBe(200);
    const allocated = await Promise.all(collisions.map(async (response) => (await response.json()).data.key));
    expect(allocated.sort()).toEqual(["fixture-new-1", "fixture-new-2", "fixture-new-3", "fixture-new-4", "fixture-new-5"]);
    expect(nativeProjectWrites).toBe(6);
    const lossName = "Synthetic creation without receipt";
    client.createProject = async (...args) => {
      await submitProject(...args);
      throw new Error("Synthetic lost project receipt");
    };
    try {
      expect((await createProject(1, lossName, "Lost fixture")).status).toBe(500);
      expect(await projectRepo.countBy({ name: lossName })).toBe(1);
    } finally {
      client.createProject = submitProject;
    }
    const patchProject = (mode: number, id: string, patch: object) => apps[mode]!.handle(new Request(`${projectListUrl}/${id}`, {
      method: "PATCH", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify(patch),
    }));
    const edit = { name: " Synthetic renamed project ", description: "  " };
    const [legacyEdit, nativeEdit] = await Promise.all([
      patchProject(0, legacyProjectBody.id, edit), patchProject(1, nativeProjectBody.id, edit),
    ]);
    expect(legacyEdit.status).toBe(200);
    expect(nativeEdit.status).toBe(200);
    const legacyEdited = (await legacyEdit.json()).data;
    const nativeEdited = (await nativeEdit.json()).data;
    expect(nativeEdited).toEqual({ ...legacyEdited, id: nativeProjectBody.id, key: nativeProjectBody.key,
      name: "Synthetic renamed project", description: null, createdAt: nativeProjectBody.createdAt, updatedAt: expect.any(String) });
    const unchangedEdit = await patchProject(1, nativeProjectBody.id, edit);
    expect(unchangedEdit.status).toBe(200);
    expect((await unchangedEdit.json()).data).toEqual(nativeEdited);
    expect((await patchProject(1, nativeProjectBody.id, { name: "  " })).status).toBe(400);
    const memberships = db.getRepository(ProjectMembership);
    const keyBase = `synthetic-key-${crypto.randomUUID().slice(0, 8)}`;
    const requestedKey = keyBase.replace(/-/g, " ").toUpperCase();
    const reservedKeys = await projectRepo.save([
      projectRepo.create({ id: crypto.randomUUID(), name: "Synthetic reserved key", key: keyBase,
        description: "fixture", isDefault: false, isArchived: false }),
      projectRepo.create({ id: crypto.randomUUID(), name: "Synthetic reserved key suffix", key: `${keyBase}-1`,
        description: "fixture", isDefault: false, isArchived: false }),
    ]);
    const updateProjectDetails = client.updateProjectDetails.bind(client);
    const rustDetailsGate = rustServices.config.rustProjectDetailsWriteEnabled;
    let rustKeyWrites = 0;
    let forwardedKey: string | undefined;
    client.updateProjectDetails = async (...args) => {
      rustKeyWrites++;
      forwardedKey = args[2].key;
      await updateProjectDetails(...args);
    };
    try {
      const renamedKey = await patchProject(1, nativeProjectBody.id, { key: requestedKey });
      expect(renamedKey.status).toBe(200);
      const nativeKey = (await renamedKey.json()).data;
      expect(nativeKey).toMatchObject({ id: nativeProjectBody.id, key: `${keyBase}-2` });
      expect(forwardedKey).toBe(requestedKey);
      expect(rustKeyWrites).toBe(1);
      const unchangedKeyResponse = await patchProject(1, nativeProjectBody.id, { key: requestedKey });
      expect(unchangedKeyResponse.status).toBe(200);
      expect((await unchangedKeyResponse.json()).data.updatedAt).toBe(nativeKey.updatedAt);
      expect(rustKeyWrites).toBe(2);

      await projectRepo.update(nativeProjectBody.id, { key: nativeProjectBody.key });
      const legacyKeyResponse = await patchProject(0, legacyProjectBody.id, { key: requestedKey });
      expect(legacyKeyResponse.status).toBe(200);
      const legacyKey = (await legacyKeyResponse.json()).data;
      expect(legacyKey.key).toBe(`${keyBase}-2`);
      expect(nativeKey.key).toBe(legacyKey.key);
      await projectRepo.update(legacyProjectBody.id, { key: legacyProjectBody.key });
      await projectRepo.update(nativeProjectBody.id, { key: nativeProjectBody.key });

      const rustWritesBeforeRollback = rustKeyWrites;
      rustServices.config.rustProjectDetailsWriteEnabled = false;
      const fallback = await patchProject(1, nativeProjectBody.id, { key: requestedKey });
      expect(fallback.status).toBe(200);
      expect((await fallback.json()).data.key).toBe(`${keyBase}-2`);
      expect(rustKeyWrites).toBe(rustWritesBeforeRollback);
    } finally {
      rustServices.config.rustProjectDetailsWriteEnabled = rustDetailsGate;
      client.updateProjectDetails = updateProjectDetails;
      await projectRepo.delete(reservedKeys.map((project) => project.id));
    }

    const setProjectDefault = client.setProjectDefault.bind(client);
    const createProjectOnRust = client.createProject.bind(client);
    const defaultGate = rustServices.config.rustProjectDefaultWriteEnabled;
    let rustDefaultWrites = 0;
    client.setProjectDefault = async (...args) => {
      rustDefaultWrites++;
      await setProjectDefault(...args);
    };
    const resetDefaultProject = async () => {
      await db.query(`UPDATE public.project SET "isDefault" = FALSE WHERE id <> 'default'`);
      await db.query(`UPDATE public.project SET "isDefault" = TRUE, "isArchived" = FALSE WHERE id = 'default'`);
    };
    try {
      await resetDefaultProject();
      const nativeDefaultResponse = await patchProject(1, nativeProjectBody.id, { isDefault: true });
      expect(nativeDefaultResponse.status).toBe(200);
      expect((await nativeDefaultResponse.json()).data.isDefault).toBe(true);
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      expect((await projectRepo.findOneByOrFail({ id: "default" })).isDefault).toBe(false);

      const unchangedDefaultResponse = await patchProject(1, nativeProjectBody.id, { isDefault: true });
      expect(unchangedDefaultResponse.status).toBe(200);
      expect((await unchangedDefaultResponse.json()).data.updatedAt)
        .toBe((await projectRepo.findOneByOrFail({ id: nativeProjectBody.id })).updatedAt.toISOString());

      await resetDefaultProject();
      const concurrentDefaults = await Promise.all([
        patchProject(1, legacyProjectBody.id, { isDefault: true }),
        patchProject(1, nativeProjectBody.id, { isDefault: true }),
      ]);
      expect(concurrentDefaults.map((response) => response.status)).toEqual([200, 200]);
      const selectedDefaults = await projectRepo.findBy({ isDefault: true });
      expect(selectedDefaults).toHaveLength(1);
      expect([legacyProjectBody.id, nativeProjectBody.id]).toContain(selectedDefaults[0]!.id);

      await resetDefaultProject();
      const legacyDefaultResponse = await patchProject(0, legacyProjectBody.id, { isDefault: true });
      expect(legacyDefaultResponse.status).toBe(200);
      expect((await legacyDefaultResponse.json()).data.isDefault).toBe(true);
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      expect((await projectRepo.findOneByOrFail({ id: "default" })).isDefault).toBe(false);

      await resetDefaultProject();
      const userRepo = db.getRepository(User);
      const defaultOwner = await userRepo.save(userRepo.create({
        name: "Synthetic default owner", email: `synthetic-default-owner-${crypto.randomUUID()}@example.test`,
        password: "synthetic-only", role: "user", sessionVersion: 0,
      }));
      await memberships.insert({ projectId: nativeProjectBody.id, userId: defaultOwner.id, projectRole: "owner" });
      try {
        const ownerApp = createTestApp({
          services: rustServices,
          auth: { verify: async () => ({ ...defaultAuthUser, sub: String(defaultOwner.id), role: "user" }) },
        });
        const ownerResponse = await ownerApp.handle(new Request(`${projectListUrl}/${nativeProjectBody.id}`, {
          method: "PATCH", headers: { ...headers, "Content-Type": "application/json" },
          body: JSON.stringify({ isDefault: true }),
        }));
        expect(ownerResponse.status).toBe(200);
        expect((await ownerResponse.json()).data.isDefault).toBe(true);
        expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
        await resetDefaultProject();
        await expect(setProjectDefault(defaultOwner.id + 1000, nativeProjectBody.id, true))
          .rejects.toThrow("Project access denied");
        expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      } finally {
        await memberships.delete({ projectId: nativeProjectBody.id, userId: defaultOwner.id });
      }

      const rustWritesBeforeRollback = rustDefaultWrites;
      rustServices.config.rustProjectDefaultWriteEnabled = false;
      const fallbackDefaultResponse = await patchProject(1, nativeProjectBody.id, { isDefault: true });
      expect(fallbackDefaultResponse.status).toBe(200);
      expect((await fallbackDefaultResponse.json()).data.isDefault).toBe(true);
      expect(rustDefaultWrites).toBe(rustWritesBeforeRollback);
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);

      await resetDefaultProject();
      let rustDefaultCreates = 0;
      client.createProject = async (...args) => {
        rustDefaultCreates++;
        await createProjectOnRust(...args);
      };
      rustServices.config.rustProjectDefaultWriteEnabled = true;
      const nativeDefaultCreate = await createProject(1, "Synthetic Rust default", "Synthetic Rust default key", true);
      expect(nativeDefaultCreate.status).toBe(200);
      const nativeDefaultProject = (await nativeDefaultCreate.json()).data;
      expect(nativeDefaultProject).toMatchObject({ key: "synthetic-rust-default-key", isDefault: true });
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      expect((await projectRepo.findOneByOrFail({ id: "default" })).isDefault).toBe(false);
      expect(rustDefaultCreates).toBe(1);

      await resetDefaultProject();
      const legacyDefaultCreate = await createProject(0, "Synthetic Bun default", "Synthetic Bun default key", true);
      expect(legacyDefaultCreate.status).toBe(200);
      expect((await legacyDefaultCreate.json()).data).toMatchObject({ key: "synthetic-bun-default-key", isDefault: true });
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      expect(rustDefaultCreates).toBe(1);

      await resetDefaultProject();
      rustServices.config.rustProjectDefaultWriteEnabled = false;
      const fallbackDefaultCreate = await createProject(1, "Synthetic fallback default", "Synthetic fallback default key", true);
      expect(fallbackDefaultCreate.status).toBe(200);
      expect((await fallbackDefaultCreate.json()).data).toMatchObject({ key: "synthetic-fallback-default-key", isDefault: true });
      expect(await projectRepo.countBy({ isDefault: true })).toBe(1);
      expect(rustDefaultCreates).toBe(1);
    } finally {
      rustServices.config.rustProjectDefaultWriteEnabled = defaultGate;
      client.setProjectDefault = setProjectDefault;
      client.createProject = createProjectOnRust;
      await resetDefaultProject();
    }

    const permanentDeleteGate = rustServices.config.rustProjectPermanentDeleteEnabled;
    const deleteProjectOnRust = client.deleteProjectPermanently.bind(client);
    let nativePermanentDeletes = 0;
    client.deleteProjectPermanently = async (...args) => {
      nativePermanentDeletes++;
      return await deleteProjectOnRust(...args);
    };
    const requestProjectDelete = (mode: number, projectId: string, query: "hardDelete=true" | "permanent=true") =>
      apps[mode]!.handle(new Request(`${projectListUrl}/${projectId}?${query}`, { method: "DELETE", headers }));
    const rustDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic permanent delete", key: "synthetic-permanent-rust" });
    const bunDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic permanent delete", key: "synthetic-permanent-bun" });
    const historyRustDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic history delete", key: "synthetic-history-rust" });
    const historyBunDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic history delete", key: "synthetic-history-bun" });
    const restrictedRustDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic restricted delete", key: "synthetic-restricted-rust" });
    const restrictedBunDeleteTarget = await bunServices.projects.createProject({ name: "Synthetic restricted delete", key: "synthetic-restricted-bun" });
    const restrictedProjectIds = [restrictedRustDeleteTarget.id, restrictedBunDeleteTarget.id];
    const insertDeleteRecords = async (projectId: string, includeResult = false) => {
      const [run] = await db.query(
        `INSERT INTO "test_run" ("uuid", "name", "status", "projectId", "startTime", "endTime")
         VALUES ($1, 'Synthetic delete run', 'completed', $2, now(), now()) RETURNING id`,
        [crypto.randomUUID(), projectId],
      );
      const runId = Number(run.id);
      const resultId = includeResult ? crypto.randomUUID() : undefined;
      if (resultId) {
        await db.query(
          `INSERT INTO "test_result" (id, uuid, name, status, duration, "testRunId", "startTime", "endTime")
           VALUES ($1, $2, 'Synthetic delete result', 'failed', 10, $3, now(), now())`,
          [resultId, crypto.randomUUID(), runId],
        );
      }
      await db.query(
        `INSERT INTO "notification_delivery" ("projectId", event, "destinationId", "destinationType", status, attempt, "dedupeKey", "runId")
         VALUES ($1, 'run-failed', 'synthetic', 'webhook', 'failed', 1, $2, $3)`,
        [projectId, `delete-${crypto.randomUUID()}`, runId],
      );
      await db.query(
        `INSERT INTO "settings" (key, value) VALUES
         ($1, 'synthetic'), ($2, 'synthetic'), ($3, 'synthetic'), ($4, 'synthetic')`,
        [
          `dashboards:${projectId}:main`, `notifications:destinations:${projectId}`,
          `notifications:rules:${projectId}`, `notifications:templates:${projectId}`,
        ],
      );
      return { runId, resultId };
    };
    const countRows = async (sql: string, values: unknown[] = []) => Number((await db.query(sql, values))[0].count);
    const rustDeleteRows = await insertDeleteRecords(rustDeleteTarget.id);
    const bunDeleteRows = await insertDeleteRecords(bunDeleteTarget.id);
    const historyRustDeleteRows = await insertDeleteRecords(historyRustDeleteTarget.id, true);
    const historyBunDeleteRows = await insertDeleteRecords(historyBunDeleteTarget.id, true);
    const restrictedRustDeleteRows = await insertDeleteRecords(restrictedRustDeleteTarget.id);
    const restrictedBunDeleteRows = await insertDeleteRecords(restrictedBunDeleteTarget.id);
    await db.query(`CREATE TABLE IF NOT EXISTS public.synthetic_project_delete_restriction (
      id serial PRIMARY KEY,
      "projectId" varchar(64) NOT NULL REFERENCES public.project(id) ON DELETE RESTRICT
    )`);
    await db.query(`DELETE FROM public.synthetic_project_delete_restriction WHERE "projectId" = ANY($1::varchar[])`, [restrictedProjectIds]);
    await db.query(
      `INSERT INTO public.synthetic_project_delete_restriction ("projectId") VALUES ($1), ($2)`,
      restrictedProjectIds,
    );
    await db.query(`INSERT INTO "settings" (key, value) VALUES ('dashboards:synthetic-delete-unrelated:keep', 'synthetic')`);
    let fallbackTarget: Project | undefined;
    try {
      const rustDefaultDelete = await requestProjectDelete(1, "default", "hardDelete=true");
      const bunDefaultDelete = await requestProjectDelete(0, "default", "hardDelete=true");
      for (const response of [rustDefaultDelete, bunDefaultDelete]) {
        expect(response.status).toBe(400);
        expect((await response.json()).error.code).toBe("PROJECT_VALIDATION");
      }
      await expect(deleteProjectOnRust(user.id + 1000, rustDeleteTarget.id)).rejects.toThrow("Project access denied");
      expect(await projectRepo.findOneBy({ id: rustDeleteTarget.id })).not.toBeNull();
      await expect(deleteProjectOnRust(user.id, "synthetic-permanent-delete-missing"))
        .rejects.toThrow("Project not found");

      const [bunDeleted, rustDeleted] = await Promise.all([
        requestProjectDelete(0, bunDeleteTarget.id, "hardDelete=true"),
        requestProjectDelete(1, rustDeleteTarget.id, "permanent=true"),
      ]);
      expect(bunDeleted.status).toBe(200);
      expect(rustDeleted.status).toBe(200);
      const [bunDeletedData, rustDeletedData] = await Promise.all([bunDeleted.json(), rustDeleted.json()]).then((rows) => rows.map((row) => row.data));
      const normalizeDeletedProject = (value: Record<string, unknown>) => ({
        ...value,
        id: "synthetic-project-id",
        key: "synthetic-project-key",
        createdAt: "<creation timestamp>",
        updatedAt: "<update timestamp>",
      });
      expect(normalizeDeletedProject(rustDeletedData)).toEqual(normalizeDeletedProject(bunDeletedData));
      expect(bunDeletedData).toMatchObject({
        id: bunDeleteTarget.id, key: bunDeleteTarget.key, isDefault: false, isArchived: false,
        createdAt: bunDeleteTarget.createdAt.toISOString(), updatedAt: bunDeleteTarget.updatedAt.toISOString(),
      });
      expect(rustDeletedData).toMatchObject({
        id: rustDeleteTarget.id, key: rustDeleteTarget.key, isDefault: false, isArchived: false,
        createdAt: rustDeleteTarget.createdAt.toISOString(), updatedAt: rustDeleteTarget.updatedAt.toISOString(),
      });
      expect(nativePermanentDeletes).toBe(2);
      for (const [project, rows] of [[bunDeleteTarget, bunDeleteRows], [rustDeleteTarget, rustDeleteRows]] as const) {
        expect(await projectRepo.findOneBy({ id: project.id })).toBeNull();
        expect(await countRows(`SELECT count(*) FROM "test_run" WHERE "projectId" = $1`, [project.id])).toBe(0);
        expect(await countRows(`SELECT count(*) FROM "test_result" WHERE "testRunId" = $1`, [rows.runId])).toBe(0);
        expect(await countRows(`SELECT count(*) FROM "notification_delivery" WHERE "projectId" = $1`, [project.id])).toBe(0);
        expect(await countRows(`SELECT count(*) FROM "settings" WHERE key LIKE $1 OR key = $2 OR key = $3 OR key = $4`, [
          `dashboards:${project.id}:%`, `notifications:destinations:${project.id}`,
          `notifications:rules:${project.id}`, `notifications:templates:${project.id}`,
        ])).toBe(0);
      }
      expect(await countRows(`SELECT count(*) FROM "settings" WHERE key = 'dashboards:synthetic-delete-unrelated:keep'`)).toBe(1);
      expect(await countRows(`SELECT count(*) FROM "project" WHERE id = $1`, [otherProject.id])).toBe(1);

      const [bunHistoryBlockedDelete, rustHistoryBlockedDelete] = await Promise.all([
        requestProjectDelete(0, historyBunDeleteTarget.id, "hardDelete=true"),
        requestProjectDelete(1, historyRustDeleteTarget.id, "permanent=true"),
      ]);
      for (const response of [bunHistoryBlockedDelete, rustHistoryBlockedDelete]) {
        expect(response.status).toBe(500);
        expect((await response.json()).error.code).toBe("INTERNAL_ERROR");
      }
      for (const [project, rows] of [
        [historyBunDeleteTarget, historyBunDeleteRows], [historyRustDeleteTarget, historyRustDeleteRows],
      ] as const) {
        expect(await projectRepo.findOneBy({ id: project.id })).not.toBeNull();
        expect(await countRows(`SELECT count(*) FROM "test_run" WHERE "projectId" = $1`, [project.id])).toBe(1);
        expect(await countRows(`SELECT count(*) FROM "test_result" WHERE "testRunId" = $1`, [rows.runId])).toBe(1);
        expect(await countRows(`SELECT count(*) FROM "notification_delivery" WHERE "projectId" = $1`, [project.id])).toBe(1);
        expect(await countRows(`SELECT count(*) FROM "settings" WHERE key LIKE $1`, [`dashboards:${project.id}:%`])).toBe(1);
      }
      await db.query(`DELETE FROM "test_result" WHERE "testRunId" = ANY($1::int[])`, [[historyBunDeleteRows.runId, historyRustDeleteRows.runId]]);
      const historyRetryDeletes = await Promise.all([
        requestProjectDelete(0, historyBunDeleteTarget.id, "hardDelete=true"),
        requestProjectDelete(1, historyRustDeleteTarget.id, "permanent=true"),
      ]);
      expect(historyRetryDeletes.map((response) => response.status)).toEqual([200, 200]);

      const [bunRestrictedDelete, rustRestrictedDelete] = await Promise.all([
        requestProjectDelete(0, restrictedBunDeleteTarget.id, "hardDelete=true"),
        requestProjectDelete(1, restrictedRustDeleteTarget.id, "permanent=true"),
      ]);
      for (const response of [bunRestrictedDelete, rustRestrictedDelete]) {
        expect(response.status).toBe(500);
        expect((await response.json()).error.code).toBe("INTERNAL_ERROR");
      }
      for (const [mode, project, rows] of [
        ["Bun", restrictedBunDeleteTarget, restrictedBunDeleteRows],
        ["Rust", restrictedRustDeleteTarget, restrictedRustDeleteRows],
      ] as const) {
        const state = {
          project: await countRows(`SELECT count(*) FROM "project" WHERE id = $1`, [project.id]),
          run: await countRows(`SELECT count(*) FROM "test_run" WHERE "projectId" = $1`, [project.id]),
          result: await countRows(`SELECT count(*) FROM "test_result" WHERE "testRunId" = $1`, [rows.runId]),
          delivery: await countRows(`SELECT count(*) FROM "notification_delivery" WHERE "projectId" = $1`, [project.id]),
          dashboard: await countRows(`SELECT count(*) FROM "settings" WHERE key LIKE $1`, [`dashboards:${project.id}:%`]),
        };
        if (state.project !== 1 || state.run !== 1 || state.result !== 0 || state.delivery !== 1 || state.dashboard !== 1) {
          throw new Error(`${mode} project-delete rollback mismatch for ${project.id}: ${JSON.stringify(state)}`);
        }
        expect(await projectRepo.findOneBy({ id: project.id })).not.toBeNull();
        expect(state.run).toBe(1);
        expect(state.result).toBe(0);
        expect(state.delivery).toBe(1);
        expect(state.dashboard).toBe(1);
      }
      await db.query(`DELETE FROM public.synthetic_project_delete_restriction WHERE "projectId" = ANY($1::varchar[])`, [restrictedProjectIds]);
      const restrictedRetryDeletes = await Promise.all([
        requestProjectDelete(0, restrictedBunDeleteTarget.id, "hardDelete=true"),
        requestProjectDelete(1, restrictedRustDeleteTarget.id, "permanent=true"),
      ]);
      expect(restrictedRetryDeletes.map((response) => response.status)).toEqual([200, 200]);
      expect(nativePermanentDeletes).toBe(6);

      fallbackTarget = await bunServices.projects.createProject({ name: "Synthetic Bun delete fallback", key: "synthetic-bun-delete-fallback" });
      const callsBeforeFallback = nativePermanentDeletes;
      rustServices.config.rustProjectPermanentDeleteEnabled = false;
      const fallbackDelete = await requestProjectDelete(1, fallbackTarget.id, "permanent=true");
      expect(fallbackDelete.status).toBe(200);
      expect(nativePermanentDeletes).toBe(callsBeforeFallback);
      expect(await projectRepo.findOneBy({ id: fallbackTarget.id })).toBeNull();
    } finally {
      rustServices.config.rustProjectPermanentDeleteEnabled = permanentDeleteGate;
      client.deleteProjectPermanently = deleteProjectOnRust;
      await db.query(`DROP TABLE IF EXISTS public.synthetic_project_delete_restriction`);
      const survivingProjectIds = [
        rustDeleteTarget.id, bunDeleteTarget.id, historyRustDeleteTarget.id, historyBunDeleteTarget.id,
        restrictedRustDeleteTarget.id, restrictedBunDeleteTarget.id, ...(fallbackTarget ? [fallbackTarget.id] : []),
      ];
      await db.query(`DELETE FROM "test_result" WHERE "testRunId" IN (SELECT id FROM "test_run" WHERE "projectId" = ANY($1::varchar[]))`, [survivingProjectIds]);
      await db.query(`DELETE FROM "notification_delivery" WHERE "projectId" = ANY($1::varchar[])`, [survivingProjectIds]);
      await db.query(`DELETE FROM "test_run" WHERE "projectId" = ANY($1::varchar[])`, [survivingProjectIds]);
      await db.query(`DELETE FROM "settings" WHERE key LIKE ANY($1::varchar[]) OR key = ANY($2::varchar[])`, [
        survivingProjectIds.map((id) => `dashboards:${id}:%`),
        survivingProjectIds.flatMap((id) => [
          `notifications:destinations:${id}`, `notifications:rules:${id}`, `notifications:templates:${id}`,
        ]),
      ]);
      await db.query(`DELETE FROM "project" WHERE id = ANY($1::varchar[])`, [survivingProjectIds]);
      await db.query(`DELETE FROM "settings" WHERE key = 'dashboards:synthetic-delete-unrelated:keep'`);
    }

    const fixtureMember = await bunServices.users.create({
      email: "synthetic-member@example.test", name: "Synthetic project member", password: crypto.randomUUID(),
    });
    const membershipUrl = `http://localhost/api/v1/projects/${otherProject.id}/members`;
    const assign = (mode: number, userId: number, projectRole: "owner" | "maintainer" | "viewer") => apps[mode]!.handle(new Request(membershipUrl, {
      method: "POST", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify({ userId, projectRole }),
    }));
    const assigned = await assign(1, fixtureMember.id, "maintainer");
    if (assigned.status !== 200) throw new Error(`Rust membership assignment returned ${assigned.status}: ${await assigned.text()}`);
    const assignedMember = (await assigned.json()).data;
    expect(assignedMember).toMatchObject({ userId: fixtureMember.id, projectRole: "maintainer", projectId: otherProject.id });
    const unchanged = await assign(0, fixtureMember.id, "maintainer");
    expect(unchanged.status).toBe(200);
    expect((await unchanged.json()).data).toEqual(assignedMember);
    expect((await assign(1, user.id, "owner")).status).toBe(200);
    await expect(client.assignProjectMember(otherProject.id, fixtureMember.id, user.id, "viewer")).rejects.toThrow("Project access denied");
    await expect(client.removeProjectMember(otherProject.id, fixtureMember.id, user.id)).rejects.toThrow("Project access denied");
    expect((await memberships.findOneByOrFail({ projectId: otherProject.id, userId: user.id })).projectRole).toBe("owner");
    const remove = (id: number) => apps[1]!.handle(new Request(`${membershipUrl}/${id}`, { method: "DELETE", headers }));
    expect((await remove(fixtureMember.id)).status).toBe(200);
    expect((await remove(fixtureMember.id)).status).toBe(404);
    expect((await remove(user.id)).status).toBe(200);
    expect(await memberships.countBy({ projectId: otherProject.id })).toBe(0);

    await memberships.insert({ projectId: archivedProject.id, userId: fixtureMember.id, projectRole: "viewer" });
    const accessReport = (mode: number, query = "") => apps[mode]!.handle(new Request(`${projectListUrl}/access/users${query}`, { headers }));
    const readUserAccess = client.listUserProjectAccess.bind(client);
    let nativeAccessReports = 0;
    client.listUserProjectAccess = async (...args) => {
      const result = await readUserAccess(...args);
      expect(result).toBeDefined();
      nativeAccessReports++;
      return result;
    };
    for (const query of ["", `?userId=${fixtureMember.id}`, "?userId=2147483647"]) {
      const responses = await Promise.all([accessReport(0, query), accessReport(1, query)]);
      for (const response of responses) expect(response.status).toBe(200);
      const [bunReport, nativeReport] = await Promise.all(responses.map(async (response) => (await response.json()).data));
      expect(nativeReport).toEqual(bunReport);
      if (query === `?userId=${fixtureMember.id}`) expect(nativeReport).toEqual([{
        userId: fixtureMember.id, userName: fixtureMember.name, userEmail: fixtureMember.email, platformRole: fixtureMember.role,
        memberships: [{ projectId: archivedProject.id, projectName: archivedProject.name, projectRole: "viewer", isArchived: true }],
      }]);
    }
    expect(nativeAccessReports).toBe(3);
    client.listUserProjectAccess = async () => undefined;
    try {
      const fallback = await accessReport(1);
      expect(fallback.status).toBe(200);
      expect((await fallback.json()).data).toEqual((await (await accessReport(0)).json()).data);
    } finally {
      client.listUserProjectAccess = readUserAccess;
    }

    await users.update(user.id, { role: "kb_viewer" });
    await memberships.update({ projectId: "default", userId: user.id }, { projectRole: "viewer" });
    const deniedName = "Synthetic project without admin";
    expect((await createProject(1, deniedName, "Forbidden fixture")).status).toBe(403);
    await expect(submitProject(user.id, { id: crypto.randomUUID(), name: deniedName, key: "forbidden-fixture", description: null }))
      .rejects.toThrow("Administrator access required");
    expect(await projectRepo.countBy({ name: deniedName })).toBe(0);
    expect((await patchProject(1, nativeProjectBody.id, { name: deniedName })).status).toBe(403);
    await expect(client.updateProjectDetails(user.id, nativeProjectBody.id, { name: deniedName })).rejects.toThrow("Project access denied");
    await memberships.insert({ projectId: nativeProjectBody.id, userId: user.id, projectRole: "maintainer" });
    try {
      const allowed = await patchProject(1, nativeProjectBody.id, { description: "Maintainer edited only this project" });
      expect(allowed.status).toBe(200);
      expect((await allowed.json()).data).toMatchObject({ id: nativeProjectBody.id, name: "Synthetic renamed project", description: "Maintainer edited only this project" });
      expect((await patchProject(1, otherProject.id, { name: deniedName })).status).toBe(403);
      expect((await projectRepo.findOneByOrFail({ id: otherProject.id })).name).toBe(otherProject.name);
    } finally {
      await memberships.delete({ projectId: nativeProjectBody.id, userId: user.id });
    }
    for (const mode of [0, 1]) {
      const forbidden = await accessReport(mode);
      expect(forbidden.status).toBe(403);
      expect((await forbidden.json()).error.code).toBe("ADMIN_REQUIRED");
    }
    await expect(client.listUserProjectAccess(user.id, fixtureMember.id)).rejects.toThrow("Administrator access required");
    const [bunList, rustList] = await Promise.all([getProjects(0), getProjects(1)]);
    expect(bunList.status).toBe(200);
    expect(rustList.status).toBe(200);
    const visibleProjects = (await bunList.json()).data;
    expect((await rustList.json()).data).toEqual(visibleProjects);
    expect(visibleProjects).toEqual([expect.objectContaining({ id: "default" })]);
    for (const mode of [0, 1]) {
      const archivedList = await getProjects(mode, "?includeArchived=true");
      expect(archivedList.status).toBe(400);
      expect((await archivedList.json()).error.code).toBe("PROJECT_ARCHIVED");
    }
    expect(nativeProjectLists).toBe(3);
    expect(await listProjects(user.id, true)).toEqual(visibleProjects);
    client.listProjects = async () => undefined;
    try {
      const fallback = await getProjects(1);
      expect(fallback.status).toBe(200);
      expect((await fallback.json()).data).toEqual(visibleProjects);
    } finally {
      client.listProjects = listProjects;
    }
    const originalMembershipsFind = memberships.find;
    let bunMembershipLists = 0;
    memberships.find = function (...args) {
      bunMembershipLists++;
      return originalMembershipsFind.apply(this, args);
    };
    try {
      const responses = await Promise.all(apps.map((app) => app.handle(new Request(`${prefix}/members`, { headers }))));
      for (const response of responses) expect(response.status).toBe(200);
      const [bunMembers, rustMembers] = await Promise.all(responses.map(async (response) => (await response.json()).data));
      expect(rustMembers).toEqual(bunMembers);
      expect(rustMembers).toEqual([expect.objectContaining({ userId: user.id, projectId: "default", projectRole: "viewer" })]);
      expect(bunMembershipLists).toBe(1);
      expect(await client.listProjectMembers(otherProject.id)).toEqual([]);
      expect((await apps[1]!.handle(new Request(`http://localhost/api/v1/projects/${otherProject.id}/members`, { headers }))).status).toBe(403);
    } finally {
      memberships.find = originalMembershipsFind;
    }
    const access = client.checkProjectAccess.bind(client);
    const decisions: Array<boolean | undefined> = [];
    client.checkProjectAccess = async (...args) => {
      const decision = await access(...args);
      decisions.push(decision);
      return decision;
    };
    for (const app of apps) {
      expect((await app.handle(new Request(`${prefix}/runs/${runIds[1]}`, { headers }))).status).toBe(200);
      const forbidden = await app.handle(new Request(`${prefix}/runs`, {
        method: "POST", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify({ name: "unauthorized synthetic run" }),
      }));
      expect(forbidden.status).toBe(403);
      expect((await forbidden.json()).error.code).toBe("PROJECT_FORBIDDEN");
      expect((await app.handle(new Request(`http://localhost/api/v1/projects/${otherProject.id}/runs/${runIds[1]}`, { headers }))).status).toBe(403);
      expect((await app.handle(new Request(`http://localhost/api/v1/projects/missing-project/runs/${runIds[1]}`, { headers }))).status).toBe(404);
    }
    expect(decisions).toEqual([true, false, false]);

    const subscriptionReady = Promise.withResolvers<void>();
    const receivedLast = Promise.withResolvers<void>();
    const projectSubscriptions = client.getProjectSubscriptions.bind(client);
    const subscriptions: Array<string[] | undefined> = [];
    client.getProjectSubscriptions = async (...args) => {
      const projects = await projectSubscriptions(...args);
      subscriptions.push(projects);
      setTimeout(subscriptionReady.resolve, 0);
      return projects;
    };
    const socketApp = createTestApp({ services: rustServices }).listen({ hostname: "127.0.0.1", port: 0 });
    const BunWebSocket = WebSocket as unknown as new (url: string, options: { headers: Record<string, string> }) => WebSocket;
    const socket = new BunWebSocket(`ws://127.0.0.1:${socketApp.server!.port}/ws`, { headers });
    const events: unknown[] = [];
    socket.addEventListener("message", (event) => {
      const data = JSON.parse(String(event.data));
      events.push(data);
      if (data.event === "testRunFinished") receivedLast.resolve();
    });
    const connectionError = Promise.withResolvers<never>();
    socket.addEventListener("error", () => connectionError.reject(new Error("Synthetic WebSocket connection failed")));
    try {
      await Promise.race([subscriptionReady.promise, connectionError.promise, Bun.sleep(5000).then(() => { throw new Error("WebSocket subscription timed out"); })]);
      expect(subscriptions).toEqual([["default"]]);
      broadcastRunEvent("testRunStarted", { id: runIds[1], projectId: "default" });
      broadcastRunEvent("testRunUpdated", { id: runIds[1], projectId: otherProject.id });
      broadcastRunEvent("testRunFinished", { id: runIds[1], projectId: "default" });
      await Promise.race([receivedLast.promise, connectionError.promise, Bun.sleep(5000).then(() => { throw new Error("WebSocket result timed out"); })]);
      expect(events).toEqual([
        { event: "testRunStarted", data: { id: runIds[1], projectId: "default" } },
        { event: "testRunFinished", data: { id: runIds[1], projectId: "default" } },
      ]);
    } finally {
      socket.close();
      await socketApp.stop(true);
      client.getProjectSubscriptions = projectSubscriptions;
    }

    const originalFindOne = users.findOne;
    let bunLookups = 0;
    users.findOne = function (...args) {
      bunLookups++;
      return originalFindOne.apply(this, args);
    };
    try {
      const rustSession = await apps[1]!.handle(new Request(sessionUrl, { headers }));
      expect(rustSession.status).toBe(200);
      expect(bunLookups).toBe(0);
      expect(await rustSession.json()).toMatchObject({ data: { user: { name: "Synthetic renamed user", role: "user" } } });
      expect(await client.getSessionUser(user.id, user.sessionVersion)).toMatchObject({ role: "kb_viewer" });
      const fallback = await createServices({
        ...config, rustAuthJwtEnabled: true, rustRunsUrl: rustUrl, rustRunsToken: "invalid-synthetic-token",
      }, db);
      const fallbackResponse = await createTestApp({ services: fallback }).handle(new Request(sessionUrl, { headers }));
      expect(fallbackResponse.status).toBe(200);
      expect(bunLookups).toBe(1);
      const originalIncrement = users.increment;
      let bunRevocations = 0;
      users.increment = function (...args) {
        bunRevocations++;
        return originalIncrement.apply(this, args);
      };
      try {
        const logout = await apps[1]!.handle(new Request(sessionUrl, { method: "DELETE", headers }));
        expect(logout.status).toBe(200);
        expect(bunRevocations).toBe(0);
      } finally {
        users.increment = originalIncrement;
      }
      expect((await users.findOneByOrFail({ id: user.id })).sessionVersion).toBe(user.sessionVersion + 1);
      expect((await apps[1]!.handle(new Request(sessionUrl, { headers }))).status).toBe(401);
      expect(bunLookups).toBe(1);
      expect((await apps[0]!.handle(new Request(sessionUrl, { headers }))).status).toBe(401);
      expect(await client.getSessionUser(user.id, user.sessionVersion)).toBeNull();
      expect(await verifyJwt(rawSessionToken)).toBeNull();
    } finally {
      users.findOne = originalFindOne;
    }

    const login = (password: string) => apps[0]!.handle(new Request(sessionUrl, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ email: credentials.email, password }),
    }));
    const reauthenticated = await login(credentials.password);
    expect(reauthenticated.status).toBe(200);
    const passwordCookie = reauthenticated.headers.get("Set-Cookie")?.split(";", 1)[0];
    if (!passwordCookie) throw new Error("Synthetic password update session returned no cookie");
    const newPassword = `Strong-Synthetic-1-${crypto.randomUUID()}`;
    const changePassword = (currentPassword: string) => apps[1]!.handle(new Request("http://localhost/api/v1/me/password", {
      method: "POST", headers: { Cookie: passwordCookie, "Content-Type": "application/json" },
      body: JSON.stringify({ currentPassword, newPassword }),
    }));
    expect((await changePassword("synthetic wrong password")).status).toBe(400);
    users.save = ((...args: Parameters<typeof originalUserSave>) => {
      bunProfileWrites++;
      return originalUserSave.apply(users, args);
    }) as typeof originalUserSave;
    try {
      const changed = await changePassword(credentials.password);
      expect(changed.status).toBe(200);
      expect(await changed.json()).toMatchObject({ data: { success: true } });
      expect(bunProfileWrites).toBe(0);
    } finally {
      users.save = originalUserSave;
    }
    expect((await users.findOneByOrFail({ id: user.id })).sessionVersion).toBe(user.sessionVersion + 2);
    expect((await apps[1]!.handle(new Request(sessionUrl, { headers: { Cookie: passwordCookie } }))).status).toBe(401);
    expect((await login(credentials.password)).status).toBe(401);
    expect((await login(newPassword)).status).toBe(200);
    const passwordReadAccess = await db.query(`SELECT has_column_privilege('veriqorn_rust_writer', 'public."user"', 'password', 'SELECT') AS allowed`);
    expect(passwordReadAccess[0].allowed).toBe(false);
  } finally {
    if (db.isInitialized) await db.destroy();
    await rm(dir, { recursive: true, force: true });
  }
}, 60_000);
