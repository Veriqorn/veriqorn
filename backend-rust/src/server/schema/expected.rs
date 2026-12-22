//! What must exist after the migrations. More tables, columns, keys and indexes
//! are fine: an installation can have its own.

/// Tables and columns.
#[rustfmt::skip]
pub(super) const EXPECTED_COLUMNS: &[(&str, &str)] = &[
    ("ai_analysis_chat_message", "id testResultId testRunId role content authorName createdAt userId"),
    ("ai_analysis_result", "id testResultId allureId testRunId summary likelyRootCauses confidence evidence warnings model generatedAt"),
    ("api_key", "id userId keyHash keyPrefix name lastUsedAt createdAt expiresAt"),
    ("chat_conversation", "id title userId projectId createdAt updatedAt"),
    ("chat_message", "id conversationId role content codeReferences tokenUsage model createdAt"),
    ("enterprise_ai_index_job_catalog_watermark", "project_id created_order"),
    ("enterprise_ai_index_job_queue", "project_id job_id created_order repository_ids job_state started_at status execution_mode accepted_at lease_claim_id lease_owner lease_expires_at fencing_token attempt_count"),
    ("enterprise_ai_index_job_shadow_state", "project_id job_id initial_state sequence before_state event after_state updated_at"),
    ("enterprise_ai_index_job_terminal_receipt", "project_id job_id request_digest receipt"),
    ("index_job", "jobId sequence projectId repositoryIds status createdAt finishedAt updatedAt message catalogChunks progressCurrent progressTotal progressPhase progressRepository attempts leaseToken"),
    ("kb_article", "id projectId slug title content category order generatedAt indexVersion metadata createdAt updatedAt"),
    ("kb_generation_job", "projectId jobId status enqueuedAt startedAt finishedAt updatedAt message progressCurrent progressTotal progressTopic attempts leaseToken"),
    ("notification_delivery", "id projectId event destinationId destinationType status attempt dedupeKey runId responseCode requestPayload responseBody errorMessage triggeredBy deliveredAt createdAt"),
    ("project", "id name key description isDefault isArchived createdAt updatedAt"),
    ("project_membership", "id userId projectId projectRole createdAt updatedAt"),
    ("running_import", "runId seenAt importId kind tests repeated statusBefore"),
    ("running_import_result", "importId resultId"),
    ("settings", "id key value updatedAt"),
    ("test_artifact", "id name type path uploadedAt testResultId"),
    ("test_attachment", "id name type source content storageType storageConnectionId storageBucket objectKey size checksum testResultId stepId"),
    ("test_case_id_registry", "id projectId testCaseId testIdentity testName status reservedBy claimedAt lastSeenAt conflictCount lastConflictingIdentity lastConflictingName lastConflictAt createdAt updatedAt"),
    ("test_case_id_sequence", "projectId nextValue"),
    ("test_rerun_job", "id parentRunId childRunId projectId requestedByUserId status framework executionMode selectionMode executionProfileId triggerMode selectors metadata message startedAt completedAt createdAt updatedAt dispatchState dispatchClaimedAt"),
    ("test_rerun_job_item", "id rerunJobId selectorKind selectorValue testResultId status message createdAt updatedAt"),
    ("test_result", "id uuid name status startTime endTime duration testRunId labels parameters"),
    ("test_run", "id uuid name status tags environment branch projectId startTime endTime"),
    ("test_step", "id name status statusDetails stage startTime endTime parameters testResultId parentStepId"),
    ("test_step_attachment", "id name type source content stepId"),
    ("user", "id name email password role sessionVersion"),
];

/// Keys, checks, indexes, functions and triggers, as [`STRUCTURE_SQL`] writes
/// them. Names appear only where nothing else identifies the object, because
/// the Bun backend did not always use the same ones.
#[rustfmt::skip]
pub(super) const EXPECTED_STRUCTURE: &[&str] = &[
    "PRIMARY KEY ai_analysis_chat_message (id)",
    "PRIMARY KEY ai_analysis_result (id)",
    "PRIMARY KEY api_key (id)",
    "PRIMARY KEY chat_conversation (id)",
    "PRIMARY KEY chat_message (id)",
    "PRIMARY KEY enterprise_ai_index_job_catalog_watermark (project_id)",
    "PRIMARY KEY enterprise_ai_index_job_queue (project_id, job_id)",
    "PRIMARY KEY enterprise_ai_index_job_shadow_state (project_id, job_id)",
    "PRIMARY KEY enterprise_ai_index_job_terminal_receipt (project_id, job_id)",
    "PRIMARY KEY index_job (jobId)",
    "PRIMARY KEY kb_article (id)",
    "PRIMARY KEY kb_generation_job (projectId)",
    "PRIMARY KEY notification_delivery (id)",
    "PRIMARY KEY project (id)",
    "PRIMARY KEY project_membership (id)",
    "PRIMARY KEY running_import (importId)",
    "PRIMARY KEY running_import_result (importId, resultId)",
    "PRIMARY KEY settings (id)",
    "PRIMARY KEY test_artifact (id)",
    "PRIMARY KEY test_attachment (id)",
    "PRIMARY KEY test_case_id_registry (id)",
    "PRIMARY KEY test_case_id_sequence (projectId)",
    "PRIMARY KEY test_rerun_job (id)",
    "PRIMARY KEY test_rerun_job_item (id)",
    "PRIMARY KEY test_result (id)",
    "PRIMARY KEY test_run (id)",
    "PRIMARY KEY test_step (id)",
    "PRIMARY KEY test_step_attachment (id)",
    "PRIMARY KEY user (id)",
    "UNIQUE api_key (keyHash)",
    "UNIQUE enterprise_ai_index_job_queue (created_order)",
    r#"UNIQUE index_job (projectId) WHERE ((status)::text = 'running'::text)"#,
    "UNIQUE kb_article (projectId, slug)",
    r#"UNIQUE project (isDefault) WHERE "isDefault""#,
    "UNIQUE project (key)",
    "UNIQUE project_membership (userId, projectId)",
    "UNIQUE settings (key)",
    "UNIQUE test_case_id_registry (projectId, testCaseId)",
    "UNIQUE test_step (id, testResultId)",
    "UNIQUE user (email)",
    "FOREIGN KEY chat_message (conversationId) TO chat_conversation (id) CASCADE",
    "FOREIGN KEY enterprise_ai_index_job_catalog_watermark (project_id) TO project (id) CASCADE",
    "FOREIGN KEY enterprise_ai_index_job_queue (project_id) TO project (id) CASCADE",
    "FOREIGN KEY enterprise_ai_index_job_shadow_state (project_id) TO project (id) CASCADE",
    "FOREIGN KEY enterprise_ai_index_job_terminal_receipt (project_id, job_id) TO enterprise_ai_index_job_queue (project_id, job_id) CASCADE",
    "FOREIGN KEY index_job (projectId) TO project (id) CASCADE",
    "CHECK index_job CHK_index_job_status",
    "FOREIGN KEY kb_article (projectId) TO project (id) RESTRICT",
    "FOREIGN KEY kb_generation_job (projectId) TO project (id) CASCADE",
    "CHECK kb_generation_job CHK_kb_generation_job_status",
    "FOREIGN KEY project_membership (projectId) TO project (id) CASCADE",
    "FOREIGN KEY project_membership (userId) TO user (id) CASCADE",
    "CHECK running_import CHK_running_import_kind",
    "FOREIGN KEY running_import (runId) TO test_run (id) CASCADE",
    "FOREIGN KEY running_import_result (importId) TO running_import (importId) CASCADE",
    "FOREIGN KEY test_artifact (testResultId) TO test_result (id) CASCADE",
    "FOREIGN KEY test_attachment (stepId) TO test_step (id) CASCADE",
    "FOREIGN KEY test_attachment (stepId, testResultId) TO test_step (id, testResultId) CASCADE",
    "FOREIGN KEY test_attachment (testResultId) TO test_result (id) CASCADE",
    "FOREIGN KEY test_rerun_job_item (rerunJobId) TO test_rerun_job (id) CASCADE",
    "FOREIGN KEY test_result (testRunId) TO test_run (id) CASCADE",
    "FOREIGN KEY test_step (parentStepId) TO test_step (id) CASCADE",
    "FOREIGN KEY test_step (parentStepId, testResultId) TO test_step (id, testResultId) CASCADE",
    "FOREIGN KEY test_step (testResultId) TO test_result (id) CASCADE",
    "FOREIGN KEY test_step_attachment (stepId) TO test_step (id) CASCADE",
    "CHECK enterprise_ai_index_job_catalog_watermark enterprise_ai_index_job_catalog_watermark_created_order_check",
    "CHECK enterprise_ai_index_job_queue CHK_ai_index_job_claim_id",
    "CHECK enterprise_ai_index_job_queue CHK_ai_index_job_execution_mode",
    "CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_fencing",
    "CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_lease",
    "CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_repository_ids",
    "CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_state",
    "CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_status",
    "CHECK enterprise_ai_index_job_shadow_state CHK_enterprise_ai_index_job_shadow_sequence",
    "CHECK enterprise_ai_index_job_terminal_receipt enterprise_ai_index_job_terminal_receipt_receipt_check",
    "CHECK enterprise_ai_index_job_terminal_receipt enterprise_ai_index_job_terminal_receipt_request_digest_check",
    "FUNCTION finish_enterprise_ai_index_job(text, text, text, text, bigint, text, bytea, text, text, text, text, jsonb, jsonb) jsonb",
    "FUNCTION veriqorn_clear_other_default_projects() trigger",
    "TRIGGER project veriqorn_one_default_project",
    "FUNCTION veriqorn_delete_chat_of_removed_runs() trigger",
    "TRIGGER test_run veriqorn_run_chat_cleanup",
    "INDEX ai_analysis_chat_message (testResultId)",
    "INDEX ai_analysis_result (allureId)",
    "INDEX ai_analysis_result (testResultId)",
    "INDEX chat_conversation (projectId)",
    "INDEX chat_conversation (userId)",
    "INDEX chat_message (conversationId)",
    "INDEX enterprise_ai_index_job_queue (started_at, created_order)",
    "INDEX enterprise_ai_index_job_queue (status, created_order)",
    "INDEX enterprise_ai_index_job_queue (status, lease_expires_at, created_order)",
    "INDEX enterprise_ai_index_job_shadow_state (updated_at)",
    "INDEX kb_article (category)",
    "INDEX kb_article (projectId)",
    "INDEX kb_article (projectId, category, order)",
    "INDEX notification_delivery (dedupeKey)",
    "INDEX notification_delivery (projectId, createdAt)",
    "INDEX running_import (runId)",
    "INDEX settings (key)",
    "INDEX test_artifact (testResultId)",
    r#"INDEX test_attachment (objectKey) WHERE ("objectKey" IS NOT NULL)"#,
    "INDEX test_attachment (stepId)",
    "INDEX test_attachment (testResultId)",
    "INDEX test_case_id_registry (projectId, status)",
    "INDEX test_rerun_job (parentRunId)",
    "INDEX test_rerun_job (projectId, createdAt)",
    "INDEX test_rerun_job (status)",
    r#"INDEX test_rerun_job (dispatchState) WHERE ("dispatchState" IS NOT NULL)"#,
    "INDEX test_rerun_job_item (rerunJobId)",
    "INDEX test_rerun_job_item (status)",
    "INDEX test_result (testRunId, status)",
    "INDEX test_run (projectId)",
    "INDEX test_run (projectId, startTime)",
    "INDEX test_step (parentStepId)",
    "INDEX test_step (testResultId)",
    "INDEX test_step_attachment (stepId)",
];

/// Lists the structure of the public schema. Objects that do not work are left
/// out: invalid indexes, constraints that were not validated, and triggers that
/// are off.
pub(super) const STRUCTURE_SQL: &str = r#"
    WITH relation AS (
        SELECT oid, relname::text AS name FROM pg_class
        WHERE relnamespace = 'public'::regnamespace AND relkind IN ('r', 'p')
    )
    SELECT CASE WHEN index.indisprimary THEN 'PRIMARY KEY ' WHEN index.indisunique THEN 'UNIQUE ' ELSE 'INDEX ' END
        || relation.name || ' (' || (
            SELECT string_agg(att.attname, ', ' ORDER BY key.position)
            FROM unnest(index.indkey::int2[]) WITH ORDINALITY AS key (attnum, position)
            JOIN pg_attribute AS att ON att.attrelid = index.indrelid AND att.attnum = key.attnum
            WHERE key.position <= index.indnkeyatts
        ) || ')' || COALESCE(' WHERE ' || pg_get_expr(index.indpred, index.indrelid), '')
    FROM pg_index AS index JOIN relation ON relation.oid = index.indrelid
    WHERE index.indisvalid AND index.indisready AND index.indexprs IS NULL
    UNION ALL
    SELECT 'FOREIGN KEY ' || relation.name || ' (' || (
            SELECT string_agg(att.attname, ', ' ORDER BY key.position)
            FROM unnest(con.conkey) WITH ORDINALITY AS key (attnum, position)
            JOIN pg_attribute AS att ON att.attrelid = con.conrelid AND att.attnum = key.attnum
        ) || ') TO ' || parent.name || ' (' || (
            SELECT string_agg(att.attname, ', ' ORDER BY key.position)
            FROM unnest(con.confkey) WITH ORDINALITY AS key (attnum, position)
            JOIN pg_attribute AS att ON att.attrelid = con.confrelid AND att.attnum = key.attnum
        ) || ')' || CASE con.confdeltype
            WHEN 'c' THEN ' CASCADE' WHEN 'r' THEN ' RESTRICT' WHEN 'a' THEN '' ELSE ' SET' END
    FROM pg_constraint AS con
    JOIN relation ON relation.oid = con.conrelid
    JOIN relation AS parent ON parent.oid = con.confrelid
    WHERE con.contype = 'f' AND con.convalidated
    UNION ALL
    SELECT 'CHECK ' || relation.name || ' ' || con.conname
    FROM pg_constraint AS con JOIN relation ON relation.oid = con.conrelid
    WHERE con.contype = 'c' AND con.convalidated
    UNION ALL
    SELECT 'FUNCTION ' || proname || '(' || oidvectortypes(proargtypes) || ') ' || prorettype::regtype
    FROM pg_proc WHERE pronamespace = 'public'::regnamespace AND prokind = 'f'
    UNION ALL
    SELECT 'TRIGGER ' || relation.name || ' ' || pg_trigger.tgname
    FROM pg_trigger JOIN relation ON relation.oid = pg_trigger.tgrelid
    WHERE NOT pg_trigger.tgisinternal AND pg_trigger.tgenabled IN ('O', 'A')
"#;
