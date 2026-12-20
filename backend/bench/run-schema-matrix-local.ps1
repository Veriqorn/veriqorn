[CmdletBinding()]
param(
  [string]$PostgresBin = "C:\Program Files\PostgreSQL\17\bin",
  [switch]$KeepArtifacts,
  [switch]$Benchmark,
  [switch]$VerifyDatabaseRestore,
  [switch]$VerifyCleanSchema,
  [switch]$VerifyPilotArchive,
  [switch]$VerifyRustChat,
  [switch]$VerifyEnterpriseIndexTokens,
  [switch]$VerifyEnterpriseAiPrompt,
  [switch]$VerifyDatabaseTls,
  [string]$OpenSslPath = "C:\Program Files\Git\usr\bin\openssl.exe",
  [int]$ResultCount = 10000,
  [int]$Concurrency = 8,
  [int]$Batches = 10,
  [int]$Repeats = 4
)

$ErrorActionPreference = "Stop"
$backendRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
$repositoryRoot = [System.IO.Path]::GetFullPath((Join-Path $backendRoot ".."))
$rustRoot = Join-Path $repositoryRoot "backend-rust"
$temporaryBase = [System.IO.Path]::GetFullPath($repositoryRoot) + [System.IO.Path]::DirectorySeparatorChar
$workDirectory = Join-Path $repositoryRoot (".veriqorn-rust-results-parity-" + [guid]::NewGuid().ToString("N"))
$databaseDirectory = Join-Path $workDirectory "postgres-data"
$postgresStdout = Join-Path $workDirectory "postgres.stdout.log"
$postgresStderr = Join-Path $workDirectory "postgres.stderr.log"
$rustStdout = Join-Path $workDirectory "rust.stdout.log"
$rustStderr = Join-Path $workDirectory "rust.stderr.log"
$schemaFile = Join-Path $workDirectory "schema-and-fixture.sql"
$benchmarkPhaseFile = Join-Path $workDirectory "benchmark-phase.json"
$benchmarkTemporaryResult = Join-Path $workDirectory "benchmark-result.json"
$benchmarkStdout = Join-Path $workDirectory "benchmark.stdout.log"
$benchmarkStderr = Join-Path $workDirectory "benchmark.stderr.log"
$benchmarkResultId = [guid]::NewGuid().ToString("N")
$benchmarkResultsDirectory = Join-Path $backendRoot "bench\results"
$benchmarkResultPath = Join-Path $benchmarkResultsDirectory ("rust-results-http-" + (Get-Date -Format "yyyyMMdd-HHmmss") + "-" + $benchmarkResultId.Substring(0, 8) + ".json")
$databaseName = "veriqorn_rust_results_test"
$readerRole = "veriqorn_rust_reader"
$rustProcess = $null
$postgresProcess = $null
$benchmarkProcess = $null
$postgresStarted = $false
$environmentNames = @(
  "RUST_READONLY_DATABASE_URL",
  "RUST_WRITER_DATABASE_URL",
  "RUST_POSTGRES_CA_FILE",
  "OPENSSL_CONF",
  "RUST_RUNS_TOKEN",
  "RUST_AI_INDEX_JOB_LEASES_ENABLED",
  "RUST_AI_INDEX_JOB_TERMINAL_ENABLED",
  "RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED",
  "RUST_SESSION_JWT_SECRET",
  "RUST_SESSION_JWT_ISSUE_ENABLED",
  "RUST_SESSION_JWT_ISSUER",
  "RUST_SESSION_JWT_AUDIENCE",
  "VERIQORN_CLEAN_SESSION_TEST_SECRET",
  "VERIQORN_RUST_RESULTS_TEST_DATABASE_URL",
  "VERIQORN_RUST_RESULTS_TEST_WRITER_URL",
  "VERIQORN_RUST_RESULTS_TEST_RUST_URL",
  "VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN",
  "VERIQORN_RUST_BENCH_DATABASE_URL",
  "VERIQORN_RUST_BENCH_RUST_URL",
  "VERIQORN_RUST_BENCH_RUST_TOKEN",
  "VERIQORN_RUST_BENCH_RESULT_COUNT",
  "VERIQORN_RUST_BENCH_CONCURRENCY",
  "VERIQORN_RUST_BENCH_BATCHES",
  "VERIQORN_RUST_BENCH_REPEATS",
  "VERIQORN_RUST_BENCH_PHASE_PATH",
  "VERIQORN_RUST_BENCH_OUTPUT_PATH",
  "VERIQORN_CLEAN_SCHEMA_TEST_URL",
  "VERIQORN_CLEAN_SCHEMA_OUTPUT"
)
$previousEnvironment = @{}
foreach ($name in $environmentNames) {
  $previousEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}

function Get-RustDatabaseUrl([string]$role, [string]$database, [string]$tlsHost = "veriqorn-postgres.test") {
  if (-not $VerifyDatabaseTls) { return "postgresql://$role@127.0.0.1:$databasePort/$database" }
  $login = if ($role -eq "veriqorn_rust_writer") { "${role}:$tlsWriterPassword" } else { $role }
  $appName = if ($role -eq "veriqorn_rust_writer") { "veriqorn-rust-writer-tls" } else { "veriqorn-rust-reader-tls" }
  return "postgresql://$login@${tlsHost}:$databasePort/${database}?hostaddr=127.0.0.1&sslmode=require&application_name=$appName"
}

function Invoke-FixtureOpenSsl([string[]]$arguments) {
  & $OpenSslPath @arguments
  if ($LASTEXITCODE -ne 0) { throw "Unable to prepare the synthetic PostgreSQL TLS fixture" }
}

try {
  Remove-Item Env:RUST_POSTGRES_CA_FILE -ErrorAction SilentlyContinue
  Remove-Item Env:RUST_SESSION_JWT_SECRET, Env:RUST_SESSION_JWT_ISSUE_ENABLED, Env:RUST_SESSION_JWT_ISSUER, Env:RUST_SESSION_JWT_AUDIENCE, Env:VERIQORN_CLEAN_SESSION_TEST_SECRET -ErrorAction SilentlyContinue
  if ($Benchmark -and ($ResultCount -lt 1 -or $Concurrency -lt 1 -or $Concurrency -gt 64 -or $Batches -lt 1 -or $Batches -gt 100 -or $Repeats -lt 2 -or $Repeats -gt 20)) {
    throw "Benchmark workload values are out of range"
  }

  $requiredBinaries = @("initdb.exe", "pg_ctl.exe", "pg_isready.exe", "psql.exe")
  if ($VerifyDatabaseRestore) { $requiredBinaries += @("pg_dump.exe", "pg_restore.exe") }
  foreach ($binary in $requiredBinaries) {
    if (-not (Test-Path -LiteralPath (Join-Path $PostgresBin $binary))) {
      throw "PostgreSQL binary not found: $(Join-Path $PostgresBin $binary)"
    }
  }

  $portProbe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 7801)
  try {
    $portProbe.Start()
  } catch {
    throw "Port 7801 is already in use; refusing to contact an existing Rust service"
  } finally {
    $portProbe.Stop()
  }

  $databasePortProbe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
  $databasePortProbe.Start()
  $databasePort = ([System.Net.IPEndPoint]$databasePortProbe.LocalEndpoint).Port
  $databasePortProbe.Stop()

  New-Item -ItemType Directory -Path $workDirectory | Out-Null
  New-Item -ItemType Directory -Path $databaseDirectory | Out-Null
  & (Join-Path $PostgresBin "initdb.exe") -D $databaseDirectory -U postgres --auth-local=trust --auth-host=trust --encoding=UTF8 --no-locale
  if ($LASTEXITCODE -ne 0) { throw "initdb failed with exit code $LASTEXITCODE" }

  $postgresArgs = @("-D", $databaseDirectory, "-h", "127.0.0.1", "-p", "$databasePort")
  if ($VerifyDatabaseTls) {
    if (-not (Test-Path -LiteralPath $OpenSslPath -PathType Leaf)) { throw "OpenSSL path not found: $OpenSslPath" }
    $tlsWriterPassword = [guid]::NewGuid().ToString("N")
    $tlsCaFile = Join-Path $workDirectory "ca.crt"
    $tlsCaKey = Join-Path $workDirectory "ca.key"
    $tlsBadCaFile = Join-Path $workDirectory "untrusted-ca.crt"
    $tlsBadCaKey = Join-Path $workDirectory "untrusted-ca.key"
    $tlsServerKey = Join-Path $databaseDirectory "server.key"
    $tlsServerCert = Join-Path $databaseDirectory "server.crt"
    $tlsCsr = Join-Path $workDirectory "server.csr"
    $tlsExtensions = Join-Path $workDirectory "tls-extensions.cnf"
    $env:OPENSSL_CONF = Join-Path $workDirectory "openssl.cnf"
    [System.IO.File]::WriteAllLines($env:OPENSSL_CONF, @("[req]", "distinguished_name=dn", "[dn]"), [System.Text.UTF8Encoding]::new($false))
    foreach ($key in @($tlsCaKey, $tlsBadCaKey, $tlsServerKey)) {
      Invoke-FixtureOpenSsl @("genpkey", "-algorithm", "RSA", "-quiet", "-pkeyopt", "rsa_keygen_bits:2048", "-out", $key)
    }
    foreach ($ca in @(@($tlsCaKey, $tlsCaFile, "fixture-ca"), @($tlsBadCaKey, $tlsBadCaFile, "untrusted-fixture-ca"))) {
      Invoke-FixtureOpenSsl @("req", "-x509", "-new", "-key", $ca[0], "-out", $ca[1], "-days", "1", "-subj", "/CN=$($ca[2])", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    }
    Invoke-FixtureOpenSsl @("req", "-new", "-key", $tlsServerKey, "-out", $tlsCsr, "-subj", "/CN=veriqorn-postgres.test")
    [System.IO.File]::WriteAllLines($tlsExtensions, @("subjectAltName=DNS:veriqorn-postgres.test", "extendedKeyUsage=serverAuth"), [System.Text.UTF8Encoding]::new($false))
    Invoke-FixtureOpenSsl @("x509", "-req", "-in", $tlsCsr, "-CA", $tlsCaFile, "-CAkey", $tlsCaKey, "-CAcreateserial", "-out", $tlsServerCert, "-days", "1", "-extfile", $tlsExtensions)
    $hba = Join-Path $databaseDirectory "pg_hba.conf"
    $rules = "hostssl all veriqorn_rust_writer 127.0.0.1/32 scram-sha-256`nhostnossl all veriqorn_rust_writer 127.0.0.1/32 reject`n"
    [System.IO.File]::WriteAllText($hba, $rules + [System.IO.File]::ReadAllText($hba), [System.Text.UTF8Encoding]::new($false))
    $postgresArgs += @("-c", "ssl=on")
  }
  $postgresProcess = Start-Process `
    -FilePath (Join-Path $PostgresBin "postgres.exe") `
    -WorkingDirectory $databaseDirectory `
    -ArgumentList $postgresArgs `
    -WindowStyle Hidden `
    -RedirectStandardOutput $postgresStdout `
    -RedirectStandardError $postgresStderr `
    -PassThru
  $postgresStarted = $true

  $postgresReady = $false
  for ($attempt = 0; $attempt -lt 40; $attempt++) {
    if ($postgresProcess.HasExited) {
      throw "Synthetic PostgreSQL exited during startup; inspect the temporary stderr log"
    }
    & (Join-Path $PostgresBin "pg_isready.exe") -h 127.0.0.1 -p $databasePort -q
    if ($LASTEXITCODE -eq 0) {
      $postgresReady = $true
      break
    }
    Start-Sleep -Milliseconds 250
  }
  if (-not $postgresReady) { throw "Synthetic PostgreSQL did not become ready" }

  & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d postgres -v ON_ERROR_STOP=1 -c "CREATE ROLE $readerRole LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;"
  if ($LASTEXITCODE -ne 0) { throw "Unable to create the synthetic read-only role" }
  & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d postgres -v ON_ERROR_STOP=1 -c "CREATE DATABASE $databaseName;"
  if ($LASTEXITCODE -ne 0) { throw "Unable to create the isolated synthetic database" }

  $schema = @'
CREATE TABLE public."user" (
  id integer PRIMARY KEY,
  email varchar(255) NOT NULL UNIQUE,
  name varchar(255) NOT NULL,
  password text NOT NULL,
  role varchar(32) NOT NULL,
  "sessionVersion" integer NOT NULL DEFAULT 0
);
INSERT INTO public."user" (id, email, name, password, role)
VALUES (1, 'synthetic-admin@example.test', 'Synthetic admin', 'synthetic-only', 'admin');

CREATE TABLE public.project (
  id varchar(64) PRIMARY KEY,
  key varchar(120) NOT NULL UNIQUE,
  name varchar(120) NOT NULL,
  description text,
  "isDefault" boolean NOT NULL DEFAULT false,
  "isArchived" boolean NOT NULL DEFAULT false,
  "createdAt" timestamp without time zone NOT NULL DEFAULT CURRENT_TIMESTAMP,
  "updatedAt" timestamp without time zone NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE public.project_membership (
  id serial PRIMARY KEY,
  "userId" integer NOT NULL,
  "projectId" varchar(64) NOT NULL,
  "projectRole" varchar(32) NOT NULL DEFAULT 'viewer',
  "createdAt" timestamp without time zone NOT NULL DEFAULT CURRENT_TIMESTAMP,
  "updatedAt" timestamp without time zone NOT NULL DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO public.project (id, key, name) VALUES
  ('project-a', 'project-a', 'Synthetic project A'),
  ('project-b', 'project-b', 'Synthetic project B');

CREATE TABLE public.test_run (
  id serial PRIMARY KEY,
  uuid varchar,
  name text NOT NULL,
  status text NOT NULL,
  "projectId" varchar(64),
  "startTime" timestamp without time zone,
  "endTime" timestamp without time zone,
  branch text,
  environment text,
  tags json
);

CREATE EXTENSION IF NOT EXISTS "uuid-ossp";
CREATE TABLE public.test_case_id_registry (
  id uuid PRIMARY KEY DEFAULT uuid_generate_v4(), "projectId" varchar(64) NOT NULL, "testCaseId" varchar(128) NOT NULL,
  "testIdentity" varchar(400) NOT NULL, "testName" varchar(400), status varchar(16) NOT NULL,
  "reservedBy" varchar(128), "claimedAt" timestamp, "lastSeenAt" timestamp NOT NULL,
  "conflictCount" int NOT NULL, "lastConflictingIdentity" varchar(400), "lastConflictingName" varchar(400),
  "lastConflictAt" timestamp, "createdAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP, "updatedAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE UNIQUE INDEX test_case_registry_project_id ON public.test_case_id_registry ("projectId", "testCaseId");
CREATE TABLE public.test_case_id_sequence ("projectId" varchar(64) PRIMARY KEY, "nextValue" bigint NOT NULL);
CREATE TABLE public.test_rerun_job (id uuid PRIMARY KEY DEFAULT uuid_generate_v4(), "parentRunId" integer NOT NULL, "childRunId" integer, "projectId" varchar(64) NOT NULL, "requestedByUserId" varchar(64) NOT NULL, status varchar(16) NOT NULL, framework varchar(32) NOT NULL, "executionMode" varchar(32) NOT NULL, "selectionMode" varchar(32) NOT NULL, "executionProfileId" varchar(64), "triggerMode" varchar(32) NOT NULL, selectors json, metadata json, message text, "startedAt" timestamp, "completedAt" timestamp, "createdAt" timestamp NOT NULL, "updatedAt" timestamp NOT NULL);
INSERT INTO public.test_rerun_job VALUES ('a0000000-0000-4000-8000-000000000001', 7, NULL, 'project-a', 'private-user', 'queued', 'playwright', 'agent', 'single', 'private-profile', 'tests_only', '[{"kind":"testName","value":"checkout"}]', '{"private":true}', NULL, NULL, NULL, '2026-12-17 09:00:00', '2026-12-17 10:00:00');
CREATE TABLE public.test_rerun_job_item (
  id uuid PRIMARY KEY DEFAULT uuid_generate_v4(), "rerunJobId" uuid NOT NULL REFERENCES public.test_rerun_job(id) ON DELETE CASCADE,
  "selectorKind" varchar(32) NOT NULL, "selectorValue" varchar(400) NOT NULL, "testResultId" uuid,
  status varchar(16) NOT NULL, message text, "createdAt" timestamp NOT NULL, "updatedAt" timestamp NOT NULL
);
INSERT INTO public.test_rerun_job SELECT
  ('a1000000-0000-4000-8000-' || lpad(i::text, 12, '0'))::uuid, "parentRunId", "childRunId",
  "projectId", "requestedByUserId", status, framework, "executionMode", "selectionMode", "executionProfileId",
  "triggerMode", selectors, metadata, message, "startedAt", "completedAt", "createdAt", "updatedAt"
FROM public.test_rerun_job CROSS JOIN generate_series(1, 8) s(i)
WHERE id = 'a0000000-0000-4000-8000-000000000001';
INSERT INTO public.test_rerun_job_item
SELECT uuid_generate_v4(), j.id, 'testName', sample.status, NULL, sample.status, 'initial item message', j."createdAt", j."updatedAt"
FROM public.test_rerun_job j CROSS JOIN (VALUES ('queued'), ('running'), ('completed')) sample(status)
WHERE j.id <> 'a0000000-0000-4000-8000-000000000001';
CREATE FUNCTION public.reject_fixture_rerun_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.message = 'synthetic parent save failure' THEN
    RAISE EXCEPTION 'synthetic parent save failure';
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER rerun_fixture_parent_failure BEFORE UPDATE ON public.test_rerun_job
  FOR EACH ROW EXECUTE FUNCTION public.reject_fixture_rerun_update();
CREATE FUNCTION public.reject_fixture_cancel_item_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.message = 'Canceled by synthetic item failure' THEN
    RAISE EXCEPTION 'synthetic rerun item save failure';
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER rerun_fixture_cancel_item_failure BEFORE UPDATE ON public.test_rerun_job_item
  FOR EACH ROW EXECUTE FUNCTION public.reject_fixture_cancel_item_update();
INSERT INTO public.test_case_id_registry VALUES
 ('90000000-0000-4000-8000-000000000002', 'project-a', '2', 'identity-2', NULL, 'claimed', NULL, NULL, '2026-12-17 10:00:00', 0, NULL, NULL, NULL, '2026-12-17 09:00:00', '2026-12-17 10:00:00'),
 ('90000000-0000-4000-8000-000000000001', 'project-a', '1', 'identity-1', 'name', 'claimed', 'user', '2026-12-17 09:30:00', '2026-12-17 10:00:00', 1, 'other', 'other name', '2026-12-17 09:45:00', '2026-12-17 09:00:00', '2026-12-17 10:00:00'),
 ('90000000-0000-4000-8000-000000000003', 'project-b', '3', 'foreign', NULL, 'reserved', NULL, NULL, '2026-12-17 10:00:00', 0, NULL, NULL, NULL, '2026-12-17 09:00:00', '2026-12-17 10:00:00');

CREATE TABLE public.test_result (
  id uuid PRIMARY KEY,
  uuid uuid NOT NULL,
  name text NOT NULL,
  status text NOT NULL,
  duration integer NOT NULL,
  "testRunId" integer NOT NULL REFERENCES public.test_run(id),
  "startTime" timestamp without time zone NOT NULL,
  "endTime" timestamp without time zone,
  labels jsonb NOT NULL DEFAULT '[]'::jsonb,
  parameters jsonb NOT NULL DEFAULT '[]'::jsonb
);

CREATE TABLE public.test_step (
  id uuid PRIMARY KEY,
  "testResultId" uuid NOT NULL REFERENCES public.test_result(id),
  "parentStepId" uuid,
  name text NOT NULL,
  status text NOT NULL,
  stage text,
  "startTime" timestamp without time zone NOT NULL,
  "endTime" timestamp without time zone,
  "statusDetails" jsonb,
  parameters jsonb NOT NULL DEFAULT '[]'::jsonb
);

CREATE TABLE public.test_attachment (
  id uuid PRIMARY KEY,
  "testResultId" uuid REFERENCES public.test_result(id),
  "stepId" uuid REFERENCES public.test_step(id),
  name text NOT NULL,
  type text NOT NULL,
  source text NOT NULL
);

CREATE TABLE public.test_step_attachment (
  id uuid PRIMARY KEY,
  "stepId" uuid NOT NULL REFERENCES public.test_step(id),
  name text NOT NULL,
  type text NOT NULL,
  source text NOT NULL
);

SELECT setval('public.test_run_id_seq', 100, true);
INSERT INTO public.test_run (id, uuid, name, status, "projectId", "startTime", "endTime") VALUES
  (6, '00000000-0000-4000-8000-000000000006', 'previous synthetic run', 'completed', 'project-a', '2026-12-17 09:00:00', '2026-12-17 09:01:00'),
  (7, '00000000-0000-4000-8000-000000000007', 'current synthetic run', 'completed', 'project-a', '2026-12-17 10:00:00', '2026-12-17 10:01:00'),
  (8, '00000000-0000-4000-8000-000000000008', 'foreign synthetic run', 'completed', 'project-b', '2026-12-17 10:30:00', '2026-12-17 10:31:00');

INSERT INTO public.test_result (id, uuid, name, status, duration, "testRunId", "startTime", "endTime", labels, parameters) VALUES
  ('10000000-0000-4000-8000-000000000006', '20000000-0000-4000-8000-000000000077', 'checkout', 'passed', 1000, 6, '2026-12-17 09:00:00', '2026-12-17 09:00:01', '[{"name":"ALLURE_ID","value":42}]', '[]'),
  ('10000000-0000-4000-8000-000000000007', '20000000-0000-4000-8000-000000000077', 'checkout', 'failed', 1000, 7, '2026-12-17 10:00:00', '2026-12-17 10:00:01', '[{"name":"ALLURE_ID","value":42}]', '[]'),
  ('10000000-0000-4000-8000-000000000008', '20000000-0000-4000-8000-000000000077', 'checkout', 'passed', 1000, 8, '2026-12-17 10:30:00', '2026-12-17 10:30:01', '[{"name":"ALLURE_ID","value":42}]', '[]');

INSERT INTO public.test_step (id, "testResultId", "parentStepId", name, status, stage, "startTime", "endTime", "statusDetails", parameters) VALUES
  ('30000000-0000-4000-8000-000000000021', '10000000-0000-4000-8000-000000000007', NULL, 'checkout', 'passed', 'finished', '2026-12-17 10:00:00', '2026-12-17 10:00:01', NULL, '[]'),
  ('30000000-0000-4000-8000-000000000022', '10000000-0000-4000-8000-000000000007', '30000000-0000-4000-8000-000000000021', 'confirm', 'failed', 'finished', '2026-12-17 10:00:00.100', '2026-12-17 10:00:00.900', '{"message":"synthetic timeout","trace":"synthetic stack"}', '[]');

INSERT INTO public.test_attachment (id, "testResultId", "stepId", name, type, source) VALUES
  ('40000000-0000-4000-8000-000000000031', NULL, '30000000-0000-4000-8000-000000000021', 'log', 'text/plain', 'log.txt');
INSERT INTO public.test_step_attachment (id, "stepId", name, type, source) VALUES
  ('40000000-0000-4000-8000-000000000032', '30000000-0000-4000-8000-000000000022', 'trace', 'application/zip', 'trace.zip');

CREATE TABLE public.notification_delivery (
 id uuid PRIMARY KEY DEFAULT uuid_generate_v4(), "projectId" varchar(64) NOT NULL, event varchar(64) NOT NULL,
 "destinationId" varchar(64) NOT NULL, "destinationType" varchar(32) NOT NULL,
 status varchar(16) NOT NULL, attempt integer NOT NULL DEFAULT 1, "dedupeKey" varchar(255) NOT NULL,
 "runId" integer, "responseCode" integer, "requestPayload" text, "responseBody" text,
 "errorMessage" text, "triggeredBy" varchar(32) NOT NULL DEFAULT 'run-completion', "deliveredAt" timestamp, "createdAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO public.notification_delivery VALUES
 ('b0000000-0000-4000-8000-000000000001', 'project-a', 'run-failed', 'synthetic-1', 'webhook', 'failed', 2, 'synthetic-1', 7, 500, '{}', 'error', 'failed', 'run-completion', NULL, '2026-12-17 10:01:00'),
 ('b0000000-0000-4000-8000-000000000002', 'project-a', 'run-completion', 'synthetic-2', 'email', 'sent', 1, 'synthetic-2', NULL, NULL, NULL, NULL, NULL, 'manual-test', '2026-12-17 10:00:30', '2026-12-17 10:00:00'),
 ('b0000000-0000-4000-8000-000000000003', 'project-b', 'run-failed', 'synthetic-3', 'slack', 'skipped', 1, 'synthetic-3', 8, NULL, NULL, NULL, NULL, 'run-completion', NULL, '2026-12-17 10:02:00');

CREATE TABLE public.settings (id serial PRIMARY KEY, key varchar(255) UNIQUE NOT NULL, value text NOT NULL, "updatedAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP);
ALTER TABLE public.settings ADD CONSTRAINT test_reject_terminal_full_catalog
  CHECK (key NOT LIKE 'aiAnalysisIndexCatalogFull:%' OR position('RUST101_TEST_REJECT_FULL' IN value) = 0);
CREATE TABLE public.kb_article (
  id serial PRIMARY KEY, "projectId" varchar(64) NOT NULL, slug varchar(255) NOT NULL,
  title varchar(500) NOT NULL, content text NOT NULL, category varchar(100) NOT NULL,
  "order" integer NOT NULL DEFAULT 0, "generatedAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP,
  "indexVersion" varchar(100), metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
  "createdAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP, "updatedAt" timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE ("projectId", slug)
);
INSERT INTO public.kb_article ("projectId", slug, title, content, category, "order", "generatedAt", "indexVersion", metadata, "createdAt", "updatedAt") VALUES
  ('project-a', 'installation', 'Install A', 'Synthetic project A article', 'setup', 3, '2026-12-17 09:00:00', NULL, '{"source":"fixture-a"}', '2026-12-17 09:00:00', '2026-12-17 09:01:00'),
  ('project-a', 'quick-start', 'Quick start A', 'Synthetic project A quick start', 'setup', 4, '2026-12-17 09:00:00', NULL, '{"source":"fixture-a"}', '2026-12-17 09:00:00', '2026-12-17 09:01:00'),
  ('project-a', 'troubleshooting', 'Troubleshooting A', 'Synthetic project A troubleshooting', 'troubleshooting', 5, '2026-12-17 09:00:00', NULL, '{"source":"fixture-a"}', '2026-12-17 09:00:00', '2026-12-17 09:01:00'),
  ('project-b', 'installation', 'Install B', 'Synthetic project B article', 'setup', 3, '2026-12-17 09:00:00', NULL, '{"source":"fixture-b"}', '2026-12-17 09:00:00', '2026-12-17 09:01:00');
GRANT CONNECT ON DATABASE veriqorn_rust_results_test TO veriqorn_rust_reader;
GRANT USAGE ON SCHEMA public TO veriqorn_rust_reader;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO veriqorn_rust_reader;
CREATE ROLE veriqorn_rust_writer LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
GRANT USAGE ON SCHEMA public TO veriqorn_rust_writer;
GRANT SELECT, INSERT, UPDATE ON public.test_case_id_sequence, public.test_case_id_registry TO veriqorn_rust_writer;
GRANT SELECT, INSERT, UPDATE ON public.test_rerun_job, public.test_rerun_job_item TO veriqorn_rust_writer;
GRANT INSERT ON public.notification_delivery TO veriqorn_rust_writer;
GRANT INSERT, SELECT (id, "projectId"), UPDATE (status, "endTime") ON public.test_run TO veriqorn_rust_writer;
GRANT USAGE, SELECT ON SEQUENCE public.test_run_id_seq TO veriqorn_rust_writer;
GRANT SELECT, INSERT, UPDATE ON public.settings TO veriqorn_rust_writer;
GRANT USAGE, SELECT ON SEQUENCE public.settings_id_seq TO veriqorn_rust_writer;
GRANT SELECT (id, role) ON public."user" TO veriqorn_rust_writer;
GRANT SELECT (id, key, name, description, "isDefault", "isArchived", "createdAt", "updatedAt"), UPDATE (key, name, description, "isArchived", "isDefault", "updatedAt") ON public.project TO veriqorn_rust_writer;
GRANT SELECT ("projectId", "userId", "projectRole") ON public.project_membership TO veriqorn_rust_writer;

-- Bun parity writes and fixture inspection/cleanup use a different role.
-- Keep the actual Rust writer limited to the privileges its SQL requires.
CREATE ROLE veriqorn_parity_fixture LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
GRANT USAGE ON SCHEMA public TO veriqorn_parity_fixture;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.test_run TO veriqorn_parity_fixture;
GRANT SELECT ON public.test_result TO veriqorn_parity_fixture;
GRANT USAGE, SELECT ON SEQUENCE public.test_run_id_seq TO veriqorn_parity_fixture;
GRANT SELECT, INSERT, UPDATE ON public.test_case_id_sequence, public.test_case_id_registry TO veriqorn_parity_fixture;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.test_rerun_job, public.test_rerun_job_item, public.notification_delivery, public.settings TO veriqorn_parity_fixture;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.project TO veriqorn_parity_fixture;
GRANT CREATE ON SCHEMA public TO veriqorn_parity_fixture;
GRANT REFERENCES ON public.project TO veriqorn_parity_fixture;
GRANT USAGE, SELECT ON SEQUENCE public.settings_id_seq TO veriqorn_parity_fixture;
'@
  [System.IO.File]::WriteAllText($schemaFile, $schema, [System.Text.UTF8Encoding]::new($false))
  & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -v ON_ERROR_STOP=1 -f $schemaFile
  if ($LASTEXITCODE -ne 0) { throw "Synthetic schema and fixture load failed" }
  if ($VerifyDatabaseTls) {
    & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -v ON_ERROR_STOP=1 -c "ALTER ROLE veriqorn_rust_writer PASSWORD '$tlsWriterPassword'"
    if ($LASTEXITCODE -ne 0) { throw "Unable to set synthetic PostgreSQL SCRAM credentials" }
    $env:RUST_POSTGRES_CA_FILE = $tlsCaFile
  }

  if ($Benchmark -and $ResultCount -gt 1) {
    $additionalResults = $ResultCount - 1
    $benchmarkSeedSql = @"
INSERT INTO public.test_result (id, uuid, name, status, duration, "testRunId", "startTime", "endTime", labels, parameters)
SELECT
  ('50000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  ('60000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  'synthetic-case-' || sequence_number::text,
  CASE WHEN sequence_number % 10 = 0 THEN 'failed' ELSE 'passed' END,
  100 + (sequence_number % 1000),
  7,
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond',
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond' + INTERVAL '1 second',
  '[{"name":"suite","value":"synthetic"}]'::jsonb,
  '[]'::jsonb
FROM generate_series(1, $additionalResults) AS sequence_number;

INSERT INTO public.test_step (id, "testResultId", "parentStepId", name, status, stage, "startTime", "endTime", "statusDetails", parameters)
SELECT
  ('70000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  ('50000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  NULL,
  'synthetic operation',
  CASE WHEN sequence_number % 10 = 0 THEN 'failed' ELSE 'passed' END,
  'finished',
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond',
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond' + INTERVAL '1 second',
  NULL,
  '[]'::jsonb
FROM generate_series(1, $additionalResults) AS sequence_number;

INSERT INTO public.test_step (id, "testResultId", "parentStepId", name, status, stage, "startTime", "endTime", "statusDetails", parameters)
SELECT
  ('80000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  ('50000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  ('70000000-0000-4000-8000-' || lpad(sequence_number::text, 12, '0'))::uuid,
  'synthetic assertion',
  CASE WHEN sequence_number % 10 = 0 THEN 'failed' ELSE 'passed' END,
  'finished',
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond' + INTERVAL '100 milliseconds',
  TIMESTAMP '2026-12-17 08:00:00' + sequence_number * INTERVAL '1 millisecond' + INTERVAL '900 milliseconds',
  CASE WHEN sequence_number % 10 = 0 THEN '{"message":"synthetic failure","trace":"synthetic stack"}'::jsonb ELSE NULL END,
  '[]'::jsonb
FROM generate_series(1, $additionalResults) AS sequence_number;
"@
    [System.IO.File]::WriteAllText($benchmarkPhaseFile, "{}", [System.Text.UTF8Encoding]::new($false))
    $seedFile = Join-Path $workDirectory "benchmark-seed.sql"
    [System.IO.File]::WriteAllText($seedFile, $benchmarkSeedSql, [System.Text.UTF8Encoding]::new($false))
    & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -v ON_ERROR_STOP=1 -f $seedFile
    if ($LASTEXITCODE -ne 0) { throw "Synthetic benchmark fixture load failed" }
  }

  Push-Location -LiteralPath $rustRoot
  try {
    & cargo build --release --locked --offline
    if ($LASTEXITCODE -ne 0) { throw "Rust release build failed with exit code $LASTEXITCODE" }
  } finally {
    Pop-Location
  }

  $internalToken = "synthetic-rust-results-" + [guid]::NewGuid().ToString("N") + [guid]::NewGuid().ToString("N")
  $databaseUrl = "postgresql://$readerRole@127.0.0.1:$databasePort/$databaseName"
  $rustUrl = "http://127.0.0.1:7801"
  $env:RUST_READONLY_DATABASE_URL = Get-RustDatabaseUrl $readerRole $databaseName
  $env:RUST_WRITER_DATABASE_URL = Get-RustDatabaseUrl "veriqorn_rust_writer" $databaseName
  $env:VERIQORN_RUST_RESULTS_TEST_WRITER_URL = "postgresql://veriqorn_parity_fixture@127.0.0.1:$databasePort/$databaseName"
  $env:RUST_RUNS_TOKEN = $internalToken
  $env:RUST_AI_INDEX_JOB_LEASES_ENABLED = "true"
  $env:RUST_AI_INDEX_JOB_TERMINAL_ENABLED = "true"
  $env:RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED = "true"
  $env:VERIQORN_RUST_RESULTS_TEST_DATABASE_URL = $databaseUrl
  $env:VERIQORN_RUST_RESULTS_TEST_RUST_URL = $rustUrl
  $env:VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN = $internalToken

  $rustExecutable = Join-Path $rustRoot "target\release\veriqorn-rust-runs-reader.exe"
  if ($VerifyDatabaseTls) {
    $originalReaderUrl = $env:RUST_READONLY_DATABASE_URL
    $probes = @(
      @{ Name = "host-mismatch"; Url = (Get-RustDatabaseUrl $readerRole $databaseName "different-host.test"); Ca = $tlsCaFile; Error = "NotValidForName|not valid for name" },
      @{ Name = "unknown-ca"; Url = $originalReaderUrl; Ca = $tlsBadCaFile; Error = "UnknownIssuer|unknown issuer" },
      @{ Name = "ssl-mode"; Url = $originalReaderUrl.Replace("sslmode=require", "sslmode=prefer"); Ca = $tlsCaFile; Error = "requires sslmode=require" }
    )
    foreach ($probe in $probes) {
      $env:RUST_READONLY_DATABASE_URL = $probe.Url
      $env:RUST_POSTGRES_CA_FILE = $probe.Ca
      $probeOut = Join-Path $workDirectory ("tls-" + $probe.Name + ".stdout.log")
      $probeErr = Join-Path $workDirectory ("tls-" + $probe.Name + ".stderr.log")
      $probeProcess = Start-Process -FilePath $rustExecutable -WorkingDirectory $rustRoot -WindowStyle Hidden -RedirectStandardOutput $probeOut -RedirectStandardError $probeErr -PassThru
      try {
        if (-not $probeProcess.WaitForExit(10000)) {
          Stop-Process -Id $probeProcess.Id -Force
          throw "TLS negative probe unexpectedly remained active: $($probe.Name)"
        }
        $output = Get-Content -Raw -LiteralPath $probeErr
        if ($probeProcess.ExitCode -eq 0 -or $output -notmatch $probe.Error) {
          throw "TLS probe did not reject $($probe.Name) as expected: $output"
        }
        Write-Output "TLS negative probe rejected $($probe.Name)"
      } finally {
        $probeProcess.Dispose()
      }
    }
    $env:RUST_READONLY_DATABASE_URL = $originalReaderUrl
    $env:RUST_POSTGRES_CA_FILE = $tlsCaFile
  }
  $rustProcess = Start-Process `
    -FilePath $rustExecutable `
    -WorkingDirectory $rustRoot `
    -WindowStyle Hidden `
    -RedirectStandardOutput $rustStdout `
    -RedirectStandardError $rustStderr `
    -PassThru

  $ready = $false
  $lastReadinessError = "No response received"
  for ($attempt = 0; $attempt -lt 30; $attempt++) {
    if ($rustProcess.HasExited) {
      throw "Rust test server exited during startup; inspect the temporary stderr log"
    }
    try {
      $null = Invoke-WebRequest `
        -Uri "$rustUrl/internal/v1/projects/project-a/runs/7/results-snapshot" `
        -Headers @{ Authorization = "Bearer $internalToken" } `
        -UseBasicParsing `
        -TimeoutSec 2
      $ready = $true
      break
    } catch {
      $lastReadinessError = $_.Exception.Message
      Start-Sleep -Milliseconds 250
    }
  }
  if (-not $ready) {
    $serverErrorLog = if (Test-Path -LiteralPath $rustStderr) { (Get-Content -LiteralPath $rustStderr -Tail 30) -join "`n" } else { "Rust stderr log is unavailable" }
    throw "Rust test server did not become ready: $lastReadinessError`n$serverErrorLog"
  }

  if ($VerifyDatabaseTls) {
    $tlsStatus = & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -t -A -v ON_ERROR_STOP=1 -c "SELECT application_name || '|' || version || '|' || cipher FROM pg_stat_activity JOIN pg_stat_ssl USING (pid) WHERE application_name IN ('veriqorn-rust-reader-tls', 'veriqorn-rust-writer-tls') AND ssl ORDER BY application_name"
    if ($LASTEXITCODE -ne 0 -or @($tlsStatus).Count -ne 2 -or $tlsStatus[0] -notlike "veriqorn-rust-reader-tls|*" -or $tlsStatus[1] -notlike "veriqorn-rust-writer-tls|*") {
      throw "Both Rust connections must use PostgreSQL TLS"
    }
    $tlsStatus | ForEach-Object { Write-Output "Verified PostgreSQL TLS: $_" }
  }

  Push-Location -LiteralPath $backendRoot
  try {
    $env:VERIQORN_SCHEMA_MIGRATION_TEST_DATABASE_URL = "postgresql://postgres@127.0.0.1:$databasePort/postgres"
    & bun test test/schema-migration-matrix.spec.ts
    if ($LASTEXITCODE -ne 0) {
      $testExitCode = $LASTEXITCODE
      Get-Content -LiteralPath $rustStderr -Tail 30 -ErrorAction SilentlyContinue
      Get-Content -LiteralPath $postgresStderr -Tail 30 -ErrorAction SilentlyContinue
      throw "Live Bun/Rust parity test failed with exit code $testExitCode"
    }
  } finally {
    Pop-Location
  }

  if ($VerifyEnterpriseIndexTokens) {
    $enterpriseRoot = Join-Path (Split-Path -Parent $repositoryRoot) "veriqorn-enterprise"
    Push-Location -LiteralPath $enterpriseRoot
    try {
      & bun test test/indexing-project-scope.test.ts
      if ($LASTEXITCODE -ne 0) { throw "Enterprise index token parity failed with exit code $LASTEXITCODE" }
    } finally {
      Pop-Location
    }
  }

  if ($VerifyEnterpriseAiPrompt) {
    $enterpriseRoot = Join-Path (Split-Path -Parent $repositoryRoot) "veriqorn-enterprise"
    Push-Location -LiteralPath $enterpriseRoot
    try {
      $promptTestStdout = Join-Path $workDirectory "enterprise-ai-prompt.stdout.log"
      $promptTestStderr = Join-Path $workDirectory "enterprise-ai-prompt.stderr.log"
      $promptTest = Start-Process `
        -FilePath (Get-Command bun -ErrorAction Stop).Source `
        -ArgumentList @("test", "test/failure-analysis-core-synthesis.test.ts") `
        -WorkingDirectory $enterpriseRoot `
        -WindowStyle Hidden `
        -RedirectStandardOutput $promptTestStdout `
        -RedirectStandardError $promptTestStderr `
        -Wait `
        -PassThru
      $promptTestExitCode = $promptTest.ExitCode
      $promptTestLogStem = Join-Path $repositoryRoot "backend/bench/results/rust85-prompt-enterprise-live-20261219"
      Copy-Item -LiteralPath $promptTestStdout -Destination "$promptTestLogStem.stdout.log" -Force
      Copy-Item -LiteralPath $promptTestStderr -Destination "$promptTestLogStem.stderr.log" -Force
      Get-Content -LiteralPath $promptTestStdout | ForEach-Object { Write-Output $_ }
      Get-Content -LiteralPath $promptTestStderr | ForEach-Object { Write-Output $_ }
      if ($promptTestExitCode -ne 0) { throw "Enterprise AI prompt parity failed with exit code $promptTestExitCode" }
      Write-Output "Enterprise AI prompt live parity passed."
    } finally {
      Pop-Location
    }
  }

  if ($VerifyDatabaseRestore) {
    # Both databases belong to the freshly initialized loopback instance.
    $restoreDatabase = "veriqorn_rust_results_restore_test"
    $archivePath = Join-Path $workDirectory "fixture-backup.dump"
    $fingerprintSql = Join-Path $workDirectory "fixture-fingerprint.sql"
    $sourceFingerprint = Join-Path $workDirectory "fixture-source.fingerprint"
    $restoredFingerprint = Join-Path $workDirectory "fixture-restored.fingerprint"
    $restoreEvidence = Join-Path $workDirectory "database-restore-evidence.log"
    $fingerprintQuery = @'
SELECT format('SELECT %L AS object, count(*) AS rows, md5(COALESCE(string_agg(md5(row_to_json(t)::text), '''' ORDER BY md5(row_to_json(t)::text)), '''')) AS fingerprint FROM %I.%I t;', 'table:' || schemaname || '.' || tablename, schemaname, tablename)
FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename
\gexec
SELECT 'column:' || c.relname || '.' || a.attnum || ':' || a.attname || ':' || format_type(a.atttypid,a.atttypmod) || ':' || a.attnotnull || ':' || COALESCE(pg_get_expr(d.adbin,d.adrelid),'')
FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
WHERE n.nspname = 'public' AND c.relkind IN ('r','p') AND a.attnum > 0 AND NOT a.attisdropped ORDER BY c.relname, a.attnum;
SELECT format('SELECT %L, last_value, is_called FROM %I.%I;', 'sequence:' || schemaname || '.' || sequencename, schemaname, sequencename)
FROM pg_sequences WHERE schemaname = 'public' ORDER BY sequencename
\gexec
'@
    [System.IO.File]::WriteAllText($fingerprintSql, $fingerprintQuery, [System.Text.UTF8Encoding]::new($false))
    $restoreTimer = [System.Diagnostics.Stopwatch]::StartNew()
    & (Join-Path $PostgresBin "pg_dump.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName --format=custom --no-owner --no-acl --file $archivePath
    if ($LASTEXITCODE -ne 0) { throw "Isolated fixture pg_dump failed: $LASTEXITCODE" }
    & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d postgres -v ON_ERROR_STOP=1 -c "CREATE DATABASE $restoreDatabase"
    if ($LASTEXITCODE -ne 0) { throw "Unable to create isolated restore database" }
    & (Join-Path $PostgresBin "pg_restore.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $restoreDatabase --no-owner --no-acl --exit-on-error --single-transaction $archivePath
    if ($LASTEXITCODE -ne 0) { throw "Isolated fixture pg_restore failed: $LASTEXITCODE" }
    foreach ($target in @(@($databaseName, $sourceFingerprint), @($restoreDatabase, $restoredFingerprint))) {
      $fingerprint = & (Join-Path $PostgresBin "psql.exe") -X -h 127.0.0.1 -p $databasePort -U postgres -d $target[0] -v ON_ERROR_STOP=1 -t -A -F "|" -f $fingerprintSql
      if ($LASTEXITCODE -ne 0) { throw "Unable to fingerprint isolated database $($target[0])" }
      [System.IO.File]::WriteAllLines($target[1], [string[]]$fingerprint, [System.Text.UTF8Encoding]::new($false))
    }
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $sourceFingerprint).Hash -ne (Get-FileHash -Algorithm SHA256 -LiteralPath $restoredFingerprint).Hash) {
      throw "Fixture restore fingerprints differ; inspect $sourceFingerprint and $restoredFingerprint"
    }
    $restoreTimer.Stop()
    $archiveHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $archivePath).Hash
    $tableCount = @(Get-Content -LiteralPath $sourceFingerprint | Where-Object { $_.StartsWith("table:") }).Count
    $sequenceCount = @(Get-Content -LiteralPath $sourceFingerprint | Where-Object { $_.StartsWith("sequence:") }).Count
    $versions = & (Join-Path $PostgresBin "pg_dump.exe") --version
    $evidence = @("Scope: isolated PostgreSQL synthetic fixture only", "Archive SHA256: $archiveHash", "Tables compared: $tableCount", "Sequences compared: $sequenceCount", "Elapsed milliseconds: $($restoreTimer.ElapsedMilliseconds)", "pg_dump: $versions", "Fingerprint SHA256: $((Get-FileHash -Algorithm SHA256 -LiteralPath $sourceFingerprint).Hash)")
    [System.IO.File]::WriteAllLines($restoreEvidence, [string[]]$evidence, [System.Text.UTF8Encoding]::new($false))
    $evidence | ForEach-Object { Write-Output $_ }
    Write-Output "Restore evidence: $restoreEvidence (retained only with -KeepArtifacts)"
  }

  if ($VerifyCleanSchema -or $VerifyPilotArchive -or $VerifyRustChat) {
    $cleanDatabase = "veriqorn_rust_clean_schema_test"
    $catalogPath = Join-Path $workDirectory "clean-bootstrap-catalog.json"
    & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d postgres -v ON_ERROR_STOP=1 -c "CREATE DATABASE $cleanDatabase"
    if ($LASTEXITCODE -ne 0) { throw "Unable to create isolated clean bootstrap database" }
    $env:VERIQORN_CLEAN_SCHEMA_TEST_URL = "postgresql://postgres@127.0.0.1:$databasePort/$cleanDatabase"
    $env:VERIQORN_CLEAN_SCHEMA_OUTPUT = $catalogPath
    Push-Location -LiteralPath $backendRoot
    try {
      & bun test/clean-schema-catalog.ts
      if ($LASTEXITCODE -ne 0) { throw "Isolated clean bootstrap catalog failed with exit code $LASTEXITCODE" }
    } finally { Pop-Location }
    Write-Output "Clean bootstrap catalog: $catalogPath (retained only with -KeepArtifacts)"
    $cleanGrantsPath = Join-Path $workDirectory "clean-bootstrap-grants.sql"
    $cleanGrants = @'
GRANT USAGE ON SCHEMA public TO veriqorn_rust_reader, veriqorn_rust_writer;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO veriqorn_rust_reader;
REVOKE SELECT ON public."user" FROM veriqorn_rust_reader;
GRANT SELECT (id, email, name, role, "sessionVersion") ON public."user" TO veriqorn_rust_reader;
REVOKE SELECT ON public.api_key FROM veriqorn_rust_reader;
GRANT SELECT (id, "userId", "keyHash", "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt") ON public.api_key TO veriqorn_rust_reader;
GRANT SELECT (id, "keyHash"), UPDATE ("lastUsedAt") ON public.api_key TO veriqorn_rust_writer;
GRANT SELECT ("userId", "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt"), INSERT, DELETE ON public.api_key TO veriqorn_rust_writer;
GRANT SELECT (id) ON public."user" TO veriqorn_rust_writer;
GRANT SELECT (name, email, role, "sessionVersion"), UPDATE (name, "sessionVersion", password) ON public."user" TO veriqorn_rust_writer;
GRANT SELECT (id, key, name, description, "isDefault", "isArchived", "createdAt", "updatedAt"), INSERT (id, key, name, description, "isDefault", "isArchived"), UPDATE (key, name, description, "isArchived", "isDefault", "updatedAt") ON public.project TO veriqorn_rust_writer;
GRANT DELETE ON public.project TO veriqorn_rust_writer;
GRANT SELECT, INSERT, DELETE, UPDATE ("projectRole", "updatedAt") ON public.project_membership TO veriqorn_rust_writer;
GRANT USAGE ON SEQUENCE public.project_membership_id_seq TO veriqorn_rust_writer;
GRANT USAGE ON SEQUENCE public.api_key_id_seq TO veriqorn_rust_writer;
GRANT INSERT, SELECT (id, "projectId"), UPDATE (status, "endTime") ON public.test_run TO veriqorn_rust_writer;
GRANT DELETE ON public.test_run TO veriqorn_rust_writer;
GRANT SELECT ("projectId"), DELETE ON public.notification_delivery TO veriqorn_rust_writer;
GRANT SELECT (key), DELETE ON public.settings TO veriqorn_rust_writer;
GRANT USAGE, SELECT ON SEQUENCE public.test_run_id_seq TO veriqorn_rust_writer;
GRANT INSERT, SELECT (id, "testRunId") ON public.test_result TO veriqorn_rust_writer;
GRANT INSERT, SELECT (id, "testResultId") ON public.test_step TO veriqorn_rust_writer;
GRANT INSERT, SELECT (id) ON public.test_attachment, public.test_step_attachment TO veriqorn_rust_writer;
GRANT USAGE ON SEQUENCE public.test_step_attachment_id_seq TO veriqorn_rust_writer;
GRANT SELECT ("testResultId", "stepId"), UPDATE (content, type, "storageType", "storageConnectionId", "storageBucket", "objectKey", size, checksum) ON public.test_attachment TO veriqorn_rust_writer;
GRANT SELECT ("stepId"), UPDATE (content, type) ON public.test_step_attachment TO veriqorn_rust_writer;
GRANT SELECT (name), DELETE ON public.test_result TO veriqorn_rust_writer;
GRANT DELETE ON public.test_step, public.test_attachment, public.test_step_attachment, public.test_artifact TO veriqorn_rust_writer;
GRANT SELECT ("testResultId") ON public.test_artifact TO veriqorn_rust_writer;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.chat_conversation, public.chat_message TO veriqorn_rust_writer;
GRANT USAGE, SELECT ON SEQUENCE public.chat_conversation_id_seq, public.chat_message_id_seq TO veriqorn_rust_writer;
'@
    [System.IO.File]::WriteAllText($cleanGrantsPath, $cleanGrants, [System.Text.UTF8Encoding]::new($false))
    & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $cleanDatabase -v ON_ERROR_STOP=1 -f $cleanGrantsPath
    if ($LASTEXITCODE -ne 0) { throw "Unable to grant clean synthetic test privileges" }
    Stop-Process -Id $rustProcess.Id -Force
    $rustProcess.WaitForExit()
    $rustProcess.Dispose()
    $env:RUST_READONLY_DATABASE_URL = Get-RustDatabaseUrl $readerRole $cleanDatabase
    $env:RUST_WRITER_DATABASE_URL = Get-RustDatabaseUrl "veriqorn_rust_writer" $cleanDatabase
    if ($VerifyPilotArchive) {
      $env:VERIQORN_CLEAN_SESSION_TEST_SECRET = [guid]::NewGuid().ToString("N") + [guid]::NewGuid().ToString("N")
      $env:RUST_SESSION_JWT_SECRET = $env:VERIQORN_CLEAN_SESSION_TEST_SECRET
      $env:RUST_SESSION_JWT_ISSUE_ENABLED = "true"
      $env:RUST_SESSION_JWT_ISSUER = "veriqorn-platform"
      $env:RUST_SESSION_JWT_AUDIENCE = "veriqorn-api"
    }
    $rustProcess = Start-Process -FilePath $rustExecutable -WorkingDirectory $rustRoot -WindowStyle Hidden -RedirectStandardOutput (Join-Path $workDirectory "rust-clean.stdout.log") -RedirectStandardError (Join-Path $workDirectory "rust-clean.stderr.log") -PassThru
    $cleanReady = $false
    for ($attempt = 0; $attempt -lt 30; $attempt++) {
      if ($rustProcess.HasExited) { throw "Rust clean-schema server exited during startup" }
      try {
        $null = Invoke-WebRequest -Uri "$rustUrl/internal/v1/projects/default/notification-event" -Method Post -Headers @{ Authorization = "Bearer $internalToken" } -ContentType "application/json" -Body '{"projectId":"default","events":["run-completion"],"failed":0,"broken":0}' -UseBasicParsing -TimeoutSec 2
        $cleanReady = $true
        break
      } catch { Start-Sleep -Milliseconds 250 }
    }
    if (-not $cleanReady) { throw "Rust clean-schema server was not ready" }
    Push-Location -LiteralPath $backendRoot
    try {
      & bun test test/clean-allure-result.integration.spec.ts
      if ($LASTEXITCODE -ne 0) { throw "Clean-bootstrap Allure parity failed with exit code $LASTEXITCODE" }
      if ($VerifyPilotArchive) {
        & bun test test/pilot-allure-archive.integration.spec.ts
        if ($LASTEXITCODE -ne 0) { throw "Pilot Allure archive verification failed with exit code $LASTEXITCODE" }
      }
      if ($VerifyRustChat) {
        & bun test test/rust-chat.integration.spec.ts
        if ($LASTEXITCODE -ne 0) { throw "Native chat Bun/Rust parity failed with exit code $LASTEXITCODE" }
      }
    } finally { Pop-Location }
    Stop-Process -Id $rustProcess.Id -Force
    $rustProcess.WaitForExit()
    $rustProcess.Dispose()
    Remove-Item Env:RUST_SESSION_JWT_SECRET, Env:RUST_SESSION_JWT_ISSUE_ENABLED, Env:RUST_SESSION_JWT_ISSUER, Env:RUST_SESSION_JWT_AUDIENCE, Env:VERIQORN_CLEAN_SESSION_TEST_SECRET -ErrorAction SilentlyContinue
    $env:RUST_READONLY_DATABASE_URL = Get-RustDatabaseUrl $readerRole $databaseName
    $env:RUST_WRITER_DATABASE_URL = Get-RustDatabaseUrl "veriqorn_rust_writer" $databaseName
    $rustProcess = Start-Process -FilePath $rustExecutable -WorkingDirectory $rustRoot -WindowStyle Hidden -RedirectStandardOutput (Join-Path $workDirectory "rust-after-clean.stdout.log") -RedirectStandardError (Join-Path $workDirectory "rust-after-clean.stderr.log") -PassThru
  }

  # Verify a missing rerun table does not prevent unrelated reader routes.
  & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -v ON_ERROR_STOP=1 -c "DROP TABLE public.test_rerun_job_item, public.test_rerun_job"
  if ($LASTEXITCODE -ne 0) { throw "Unable to remove rerun table from compatibility fixture" }
  Stop-Process -Id $rustProcess.Id -Force
  $rustProcess.WaitForExit()
  $rustProcess.Dispose()
  Remove-Item Env:RUST_AI_INDEX_JOB_TERMINAL_ENABLED -ErrorAction SilentlyContinue
  Remove-Item Env:RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED -ErrorAction SilentlyContinue
  $rustProcess = Start-Process -FilePath $rustExecutable -WorkingDirectory $rustRoot -WindowStyle Hidden -RedirectStandardOutput (Join-Path $workDirectory "rust-no-rerun.stdout.log") -RedirectStandardError (Join-Path $workDirectory "rust-no-rerun.stderr.log") -PassThru
  $rerunLegacyReady = $false
  for ($attempt = 0; $attempt -lt 30; $attempt++) {
    if ($rustProcess.HasExited) { throw "Rust exited without rerun table" }
    try {
      foreach ($path in @("/internal/v1/projects/project-a/runs/7", "/internal/v1/projects/project-a/runs/7/results-snapshot", "/internal/v1/projects/project-a/test-case-ids")) {
        $probe = Invoke-WebRequest -Uri "$rustUrl$path" -Headers @{ Authorization = "Bearer $internalToken" } -UseBasicParsing -TimeoutSec 2
        if ([int]$probe.StatusCode -ne 200) { throw "Unexpected status for $path" }
      }
      $rerunLegacyReady = $true
      break
    } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $rerunLegacyReady) { throw "Rust unrelated routes did not start without rerun table" }
  try {
    $null = Invoke-WebRequest -Uri "$rustUrl/internal/v1/projects/project-a/reruns/a0000000-0000-4000-8000-000000000001" -Headers @{ Authorization = "Bearer $internalToken" } -UseBasicParsing -TimeoutSec 2
    throw "Rerun unexpectedly succeeded without table"
  } catch {
    $statusCode = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
    if ($statusCode -ne 500) { throw "Expected rerun HTTP 500 without table; received $statusCode" }
  }
  Write-Output "Legacy rerun schema compatibility passed"

  function Get-HttpStatusOrNull([hashtable]$Request) {
    try {
      $response = Invoke-WebRequest @Request
      return @{ Status = [int]$response.StatusCode; Error = $null }
    } catch {
      if ($_.Exception.Response) { return @{ Status = [int]$_.Exception.Response.StatusCode; Error = $null } }
      return @{ Status = $null; Error = $_.Exception.Message }
    }
  }

  foreach ($method in @('GET', 'POST')) {
    $terminalRequest = @{
      Uri = "$rustUrl/internal/v1/projects/project-a/ai/index-jobs/synthetic-gate-off/terminal"
      Headers = @{ Authorization = "Bearer $internalToken" }
      UseBasicParsing = $true
      Method = $method
      TimeoutSec = 2
    }
    $statusCode = $null
    $lastTransportError = "No response received"
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
      if ($rustProcess.HasExited) { throw "Rust exited during the terminal $method default-off probe" }
      $probeResult = Get-HttpStatusOrNull $terminalRequest
      $statusCode = $probeResult.Status
      if ($null -ne $statusCode) { break }
      $lastTransportError = $probeResult.Error
      Start-Sleep -Milliseconds 250
    }
    if ($null -eq $statusCode) { throw "Terminal $method default-off probe received no HTTP response: $lastTransportError" }
    if ($statusCode -ne 503) { throw "Expected terminal $method HTTP 503 with the gate off; received HTTP $statusCode" }
  }
  Write-Output "IndexJob terminal GET/POST reject the default-off gate"

  $pairReadRequest = @{
    Uri = "$rustUrl/internal/v1/projects/project-a/ai/index-catalog-pair"
    Headers = @{ Authorization = "Bearer $internalToken" }
    UseBasicParsing = $true
    Method = 'GET'
    TimeoutSec = 2
  }
  $pairReadStatus = $null
  $lastPairTransportError = "No response received"
  for ($attempt = 0; $attempt -lt 20; $attempt++) {
    if ($rustProcess.HasExited) { throw "Rust exited during the AI catalog pair default-off probe" }
    $pairProbeResult = Get-HttpStatusOrNull $pairReadRequest
    $pairReadStatus = $pairProbeResult.Status
    if ($null -ne $pairReadStatus) { break }
    $lastPairTransportError = $pairProbeResult.Error
    Start-Sleep -Milliseconds 250
  }
  if ($null -eq $pairReadStatus) { throw "AI catalog pair default-off probe received no HTTP response: $lastPairTransportError" }
  if ($pairReadStatus -ne 503) { throw "Expected AI catalog pair HTTP 503 with the gate off; received HTTP $pairReadStatus" }
  Write-Output "AI catalog pair GET rejects the default-off gate"

  # Older installations may not have the optional registry table. It must not
  # be prepared at startup or prevent unrelated Rust read routes from serving.
  & (Join-Path $PostgresBin "psql.exe") -h 127.0.0.1 -p $databasePort -U postgres -d $databaseName -v ON_ERROR_STOP=1 -c "DROP TABLE public.test_case_id_registry"
  if ($LASTEXITCODE -ne 0) { throw "Unable to remove the optional registry table from the isolated compatibility fixture" }
  if ($rustProcess -and -not $rustProcess.HasExited) {
    Stop-Process -Id $rustProcess.Id -Force
    $rustProcess.WaitForExit()
    $rustProcess.Dispose()
  }
  $legacyRustStdout = Join-Path $workDirectory "rust-legacy-schema.stdout.log"
  $legacyRustStderr = Join-Path $workDirectory "rust-legacy-schema.stderr.log"
  $rustProcess = Start-Process `
    -FilePath $rustExecutable `
    -WorkingDirectory $rustRoot `
    -WindowStyle Hidden `
    -RedirectStandardOutput $legacyRustStdout `
    -RedirectStandardError $legacyRustStderr `
    -PassThru
  $legacySchemaReady = $false
  $lastReadinessError = "No response received"
  for ($attempt = 0; $attempt -lt 30; $attempt++) {
    if ($rustProcess.HasExited) {
      throw "Rust reader failed to start without the optional registry table; inspect the temporary stderr log"
    }
    try {
      $snapshotProbe = Invoke-WebRequest `
        -Uri "$rustUrl/internal/v1/projects/project-a/runs/7/results-snapshot" `
        -Headers @{ Authorization = "Bearer $internalToken" } `
        -UseBasicParsing `
        -TimeoutSec 2
      if ([int]$snapshotProbe.StatusCode -ne 200) { throw "Rust snapshot probe returned HTTP $($snapshotProbe.StatusCode)" }
      $legacySchemaReady = $true
      break
    } catch {
      $lastReadinessError = $_.Exception.Message
      Start-Sleep -Milliseconds 250
    }
  }
  if (-not $legacySchemaReady) {
    $serverErrorLog = if (Test-Path -LiteralPath $legacyRustStderr) { (Get-Content -LiteralPath $legacyRustStderr -Tail 30) -join "`n" } else { "Rust stderr log is unavailable" }
    throw "Rust reader did not serve its results route without the registry table: $lastReadinessError`n$serverErrorLog"
  }
  try {
    $null = Invoke-WebRequest `
      -Uri "$rustUrl/internal/v1/projects/project-a/test-case-ids" `
      -Headers @{ Authorization = "Bearer $internalToken" } `
      -UseBasicParsing `
      -TimeoutSec 2
    throw "Rust test-case ID route unexpectedly succeeded without its optional table"
  } catch {
    $registryStatusCode = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
    if ($registryStatusCode -ne 500) { throw "Expected the lazy registry query to return HTTP 500 without its table; received $registryStatusCode. $($_.Exception.Message)" }
  }
  Write-Output "Legacy-schema Rust startup compatibility passed"

  if ($Benchmark) {
    if (-not (Get-Command bun -ErrorAction SilentlyContinue)) { throw "Bun is required for the benchmark" }
    $rustVersion = & rustc --version
    $cargoVersion = & cargo --version
    $bunVersion = & bun --version
    $postgresVersion = & (Join-Path $PostgresBin "postgres.exe") --version
    $env:VERIQORN_RUST_BENCH_DATABASE_URL = $databaseUrl
    $env:VERIQORN_RUST_BENCH_RUST_URL = $rustUrl
    $env:VERIQORN_RUST_BENCH_RUST_TOKEN = $internalToken
    $env:VERIQORN_RUST_BENCH_RESULT_COUNT = "$ResultCount"
    $env:VERIQORN_RUST_BENCH_CONCURRENCY = "$Concurrency"
    $env:VERIQORN_RUST_BENCH_BATCHES = "$Batches"
    $env:VERIQORN_RUST_BENCH_REPEATS = "$Repeats"
    $env:VERIQORN_RUST_BENCH_PHASE_PATH = $benchmarkPhaseFile
    $env:VERIQORN_RUST_BENCH_OUTPUT_PATH = $benchmarkTemporaryResult

    $bunCommand = (Get-Command bun).Source
    $benchmarkStartInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $benchmarkStartInfo.FileName = $bunCommand
    $benchmarkStartInfo.Arguments = "bench/rust-results-http-benchmark.ts"
    $benchmarkStartInfo.WorkingDirectory = $backendRoot
    $benchmarkStartInfo.UseShellExecute = $false
    $benchmarkStartInfo.CreateNoWindow = $true
    $benchmarkStartInfo.RedirectStandardOutput = $true
    $benchmarkStartInfo.RedirectStandardError = $true
    $benchmarkProcess = [System.Diagnostics.Process]::Start($benchmarkStartInfo)
    $benchmarkStdoutTask = $benchmarkProcess.StandardOutput.ReadToEndAsync()
    $benchmarkStderrTask = $benchmarkProcess.StandardError.ReadToEndAsync()

    $phaseResources = @{
      "bun-route" = @{ cpuSeconds = 0.0; peakWorkingSetBytes = [long]0; processPeaks = @{} }
      "rust-snapshot-route" = @{ cpuSeconds = 0.0; peakWorkingSetBytes = [long]0; processPeaks = @{} }
    }
    $previousCpu = @{}
    $peakTotalWorkingSetBytes = [long]0
    $sampleCount = 0
    $postgresProcessIds = @($postgresProcess.Id)
    $observedPostgresIds = [System.Collections.Generic.HashSet[int]]::new()
    $reportedPostgresIds = [System.Collections.Generic.HashSet[int]]::new()
    $phase = $null
    while (-not $benchmarkProcess.HasExited) {
      try {
        $phaseData = Get-Content -LiteralPath $benchmarkPhaseFile -Raw -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
        if ($phaseData.engine) {
          $phase = $phaseData.engine
          $postgresProcessIds = @(@($postgresProcess.Id) + @($phaseData.postgresPids | Where-Object { $_ -gt 0 }) | Sort-Object -Unique)
          foreach ($pidValue in $postgresProcessIds) { $null = $reportedPostgresIds.Add([int]$pidValue) }
        }
      } catch { }

      $trackedIds = @($benchmarkProcess.Id, $rustProcess.Id) + $postgresProcessIds | Sort-Object -Unique
      $snapshots = @()
      foreach ($processId in $trackedIds) {
        $process = Get-Process -Id $processId -ErrorAction SilentlyContinue
        if ($process -and ($processId -in @($benchmarkProcess.Id, $rustProcess.Id) -or $process.ProcessName -eq "postgres")) {
          if ($process.ProcessName -eq "postgres" -and $null -ne $process.CPU -and $process.WorkingSet64 -gt 0) {
            $null = $observedPostgresIds.Add([int]$processId)
          }
          $snapshots += [pscustomobject]@{
            Id = [int]$process.Id
            Name = $process.ProcessName
            CpuSeconds = if ($null -ne $process.CPU) { [double]$process.CPU } else { 0.0 }
            WorkingSetBytes = [long]$process.WorkingSet64
          }
        }
      }

      if ($phase -and $phaseResources.ContainsKey($phase)) {
        $totalWorkingSet = [long](($snapshots | Measure-Object -Property WorkingSetBytes -Sum).Sum)
        if ($totalWorkingSet -gt $peakTotalWorkingSetBytes) { $peakTotalWorkingSetBytes = $totalWorkingSet }
        if ($totalWorkingSet -gt $phaseResources[$phase].peakWorkingSetBytes) { $phaseResources[$phase].peakWorkingSetBytes = $totalWorkingSet }
        foreach ($snapshot in $snapshots) {
          $processKey = "$($snapshot.Name):$($snapshot.Id)"
          if (-not $phaseResources[$phase].processPeaks.ContainsKey($processKey) -or $snapshot.WorkingSetBytes -gt $phaseResources[$phase].processPeaks[$processKey]) {
            $phaseResources[$phase].processPeaks[$processKey] = $snapshot.WorkingSetBytes
          }
          if ($previousCpu.ContainsKey($snapshot.Id)) {
            $cpuDelta = [Math]::Max(0.0, $snapshot.CpuSeconds - [double]$previousCpu[$snapshot.Id])
            $phaseResources[$phase].cpuSeconds += $cpuDelta
          }
        }
        $sampleCount++
      }
      foreach ($snapshot in $snapshots) { $previousCpu[$snapshot.Id] = $snapshot.CpuSeconds }
      Start-Sleep -Milliseconds 100
      $benchmarkProcess.Refresh()
    }
    $benchmarkProcess.WaitForExit()
    $benchmarkProcess.Refresh()
    $benchmarkExitCode = $benchmarkProcess.ExitCode
    $benchmarkOutputText = $benchmarkStdoutTask.GetAwaiter().GetResult()
    $benchmarkErrorText = $benchmarkStderrTask.GetAwaiter().GetResult()
    [System.IO.File]::WriteAllText($benchmarkStdout, $benchmarkOutputText, [System.Text.UTF8Encoding]::new($false))
    [System.IO.File]::WriteAllText($benchmarkStderr, $benchmarkErrorText, [System.Text.UTF8Encoding]::new($false))
    if (-not (Test-Path -LiteralPath $benchmarkTemporaryResult)) { throw "Benchmark did not produce its raw result JSON" }

    New-Item -ItemType Directory -Path $benchmarkResultsDirectory -Force | Out-Null
    $report = Get-Content -LiteralPath $benchmarkTemporaryResult -Raw | ConvertFrom-Json
    $expectedRequests = $Concurrency * $Batches * $Repeats
    $requestCountsMatch = $report.measurements.'bun-route'.requests -eq $expectedRequests -and $report.measurements.'rust-snapshot-route'.requests -eq $expectedRequests
    $report | Add-Member -Force -NotePropertyName benchmarkRunnerExitCode -NotePropertyValue $(if ($null -eq $benchmarkExitCode) { "unavailable" } else { [int]$benchmarkExitCode })
    $report | Add-Member -Force -NotePropertyName benchmarkRunnerStderr -NotePropertyValue $benchmarkErrorText
    $report | Add-Member -Force -NotePropertyName validation -NotePropertyValue @{
      preLoadHttpResponseParityPassed = [bool]$report.workload.requestedResponseParityVerified
      expectedMeasuredRequestsPerEngine = $expectedRequests
      measuredRequestCountsMatch = $requestCountsMatch
      loadErrorsAreRecordedRatherThanDiscarded = $true
    }
    $report.command = "powershell -ExecutionPolicy Bypass -File .\bench\run-rust-results-postgres-parity.ps1 -Benchmark -ResultCount $ResultCount -Concurrency $Concurrency -Batches $Batches -Repeats $Repeats"
    $report | Add-Member -Force -NotePropertyName rustPostgresVerifiedTls -NotePropertyValue ([bool]$VerifyDatabaseTls)
    if ($VerifyDatabaseTls) { $report.command += " -VerifyDatabaseTls" }
    $report | Add-Member -Force -NotePropertyName host -NotePropertyValue @{
      os = [System.Runtime.InteropServices.RuntimeInformation]::OSDescription
      powershell = $PSVersionTable.PSVersion.ToString()
      rustc = ($rustVersion -join " ").Trim()
      cargo = ($cargoVersion -join " ").Trim()
      postgres = ($postgresVersion -join " ").Trim()
    }
    $report | Add-Member -Force -NotePropertyName processResources -NotePropertyValue @{
      samplingIntervalMs = 100
      samplesInMeasuredPhases = $sampleCount
      peakWorkingSetBytesAcrossMeasuredPhases = $peakTotalWorkingSetBytes
      postgresProcessIds = @($observedPostgresIds | Sort-Object)
      postgresReportedProcessIds = @($reportedPostgresIds | Sort-Object)
      postgresUnobservedProcessIds = @($reportedPostgresIds | Where-Object { -not $observedPostgresIds.Contains($_) } | Sort-Object)
      phases = $phaseResources
      measuredProcesses = @("Bun benchmark HTTP server", "Rust results reader", "isolated PostgreSQL postmaster and observed backends")
    }
    $rawJson = ConvertTo-Json -InputObject $report -Depth 30
    [System.IO.File]::WriteAllText($benchmarkResultPath, $rawJson + [Environment]::NewLine, [System.Text.UTF8Encoding]::new($false))
    Write-Output "Raw synthetic benchmark saved to $benchmarkResultPath"
    Get-Content -LiteralPath $benchmarkStdout -ErrorAction SilentlyContinue
    if (-not $report.validation.preLoadHttpResponseParityPassed -or -not $requestCountsMatch) {
      throw "Benchmark parity or requested sample counts did not pass; raw report saved at $benchmarkResultPath"
    }
    if ($null -ne $benchmarkExitCode -and [int]$benchmarkExitCode -ne 0) {
      throw "Synthetic HTTP benchmark exited with code $benchmarkExitCode; raw report saved at $benchmarkResultPath. stderr: $benchmarkErrorText stdout: $benchmarkOutputText"
    }
  }
} finally {
  foreach ($name in $environmentNames) {
    [Environment]::SetEnvironmentVariable($name, $previousEnvironment[$name], "Process")
  }
  if ($rustProcess -and -not $rustProcess.HasExited) {
    Stop-Process -Id $rustProcess.Id -Force -ErrorAction SilentlyContinue
  }
  if ($postgresStarted) {
    & (Join-Path $PostgresBin "pg_ctl.exe") -D $databaseDirectory -m fast -w stop | Out-Null
    if ($LASTEXITCODE -ne 0 -and $postgresProcess -and -not $postgresProcess.HasExited) {
      Stop-Process -Id $postgresProcess.Id -Force -ErrorAction SilentlyContinue
    }
  }
  $resolvedWorkDirectory = [System.IO.Path]::GetFullPath($workDirectory)
  if (-not $KeepArtifacts -and (Test-Path -LiteralPath $resolvedWorkDirectory)) {
    if (
      $resolvedWorkDirectory.StartsWith($temporaryBase, [System.StringComparison]::OrdinalIgnoreCase) -and
      (Split-Path -Leaf $resolvedWorkDirectory).StartsWith(".veriqorn-rust-results-parity-", [System.StringComparison]::Ordinal)
    ) {
      Remove-Item -LiteralPath $resolvedWorkDirectory -Recurse -Force
    } else {
      throw "Refusing to remove an unexpected temporary path: $resolvedWorkDirectory"
    }
  } elseif ($KeepArtifacts -and (Test-Path -LiteralPath $resolvedWorkDirectory)) {
    "Synthetic parity artifacts retained at $resolvedWorkDirectory"
  }
}
