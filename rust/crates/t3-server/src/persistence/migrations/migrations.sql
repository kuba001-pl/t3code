--- 1 OrchestrationEvents
CREATE TABLE IF NOT EXISTS orchestration_events (
      sequence INTEGER PRIMARY KEY AUTOINCREMENT,
      event_id TEXT NOT NULL UNIQUE,
      aggregate_kind TEXT NOT NULL,
      stream_id TEXT NOT NULL,
      stream_version INTEGER NOT NULL,
      event_type TEXT NOT NULL,
      occurred_at TEXT NOT NULL,
      command_id TEXT,
      causation_event_id TEXT,
      correlation_id TEXT,
      actor_kind TEXT NOT NULL,
      payload_json TEXT NOT NULL,
      metadata_json TEXT NOT NULL
    )
  
--;
CREATE UNIQUE INDEX IF NOT EXISTS idx_orch_events_stream_version
    ON orchestration_events(aggregate_kind, stream_id, stream_version)
  
--;
CREATE INDEX IF NOT EXISTS idx_orch_events_stream_sequence
    ON orchestration_events(aggregate_kind, stream_id, sequence)
  
--;
CREATE INDEX IF NOT EXISTS idx_orch_events_command_id
    ON orchestration_events(command_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_orch_events_correlation_id
    ON orchestration_events(correlation_id)
  

--- 2 OrchestrationCommandReceipts
CREATE TABLE IF NOT EXISTS orchestration_command_receipts (
      command_id TEXT PRIMARY KEY,
      aggregate_kind TEXT NOT NULL,
      aggregate_id TEXT NOT NULL,
      accepted_at TEXT NOT NULL,
      result_sequence INTEGER NOT NULL,
      status TEXT NOT NULL,
      error TEXT
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_orch_command_receipts_aggregate
    ON orchestration_command_receipts(aggregate_kind, aggregate_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_orch_command_receipts_sequence
    ON orchestration_command_receipts(result_sequence)
  

--- 3 CheckpointDiffBlobs
CREATE TABLE IF NOT EXISTS checkpoint_diff_blobs (
      thread_id TEXT NOT NULL,
      from_turn_count INTEGER NOT NULL,
      to_turn_count INTEGER NOT NULL,
      diff TEXT NOT NULL,
      created_at TEXT NOT NULL,
      UNIQUE (thread_id, from_turn_count, to_turn_count)
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_checkpoint_diff_blobs_thread_to_turn
    ON checkpoint_diff_blobs(thread_id, to_turn_count)
  

--- 4 ProviderSessionRuntime
CREATE TABLE IF NOT EXISTS provider_session_runtime (
      thread_id TEXT PRIMARY KEY,
      provider_name TEXT NOT NULL,
      adapter_key TEXT NOT NULL,
      runtime_mode TEXT NOT NULL DEFAULT 'full-access',
      status TEXT NOT NULL,
      last_seen_at TEXT NOT NULL,
      resume_cursor_json TEXT,
      runtime_payload_json TEXT
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_status
    ON provider_session_runtime(status)
  
--;
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_provider
    ON provider_session_runtime(provider_name)
  

--- 5 Projections
CREATE TABLE IF NOT EXISTS projection_projects (
      project_id TEXT PRIMARY KEY,
      title TEXT NOT NULL,
      workspace_root TEXT NOT NULL,
      default_model TEXT,
      scripts_json TEXT NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      deleted_at TEXT
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_threads (
      thread_id TEXT PRIMARY KEY,
      project_id TEXT NOT NULL,
      title TEXT NOT NULL,
      model TEXT NOT NULL,
      branch TEXT,
      worktree_path TEXT,
      latest_turn_id TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      deleted_at TEXT
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_thread_messages (
      message_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      turn_id TEXT,
      role TEXT NOT NULL,
      text TEXT NOT NULL,
      is_streaming INTEGER NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_thread_activities (
      activity_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      turn_id TEXT,
      tone TEXT NOT NULL,
      kind TEXT NOT NULL,
      summary TEXT NOT NULL,
      payload_json TEXT NOT NULL,
      created_at TEXT NOT NULL
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_thread_sessions (
      thread_id TEXT PRIMARY KEY,
      status TEXT NOT NULL,
      provider_name TEXT,
      provider_session_id TEXT,
      provider_thread_id TEXT,
      active_turn_id TEXT,
      last_error TEXT,
      updated_at TEXT NOT NULL
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_turns (
      row_id INTEGER PRIMARY KEY AUTOINCREMENT,
      thread_id TEXT NOT NULL,
      turn_id TEXT,
      pending_message_id TEXT,
      assistant_message_id TEXT,
      state TEXT NOT NULL,
      requested_at TEXT NOT NULL,
      started_at TEXT,
      completed_at TEXT,
      checkpoint_turn_count INTEGER,
      checkpoint_ref TEXT,
      checkpoint_status TEXT,
      checkpoint_files_json TEXT NOT NULL,
      UNIQUE (thread_id, turn_id),
      UNIQUE (thread_id, checkpoint_turn_count)
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_pending_approvals (
      request_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      turn_id TEXT,
      status TEXT NOT NULL,
      decision TEXT,
      created_at TEXT NOT NULL,
      resolved_at TEXT
    )
  
--;
CREATE TABLE IF NOT EXISTS projection_state (
      projector TEXT PRIMARY KEY,
      last_applied_sequence INTEGER NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_projects_updated_at
    ON projection_projects(updated_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_threads_project_id
    ON projection_threads(project_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created
    ON projection_thread_messages(thread_id, created_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_created
    ON projection_thread_activities(thread_id, created_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_sessions_provider_session
    ON projection_thread_sessions(provider_session_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_requested
    ON projection_turns(thread_id, requested_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_checkpoint_completed
    ON projection_turns(thread_id, checkpoint_turn_count, completed_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_pending_approvals_thread_status
    ON projection_pending_approvals(thread_id, status)
  

--- 6 ProjectionThreadSessionRuntimeModeColumns
ALTER TABLE projection_thread_sessions
      ADD COLUMN runtime_mode TEXT NOT NULL DEFAULT 'full-access'
    
--;
UPDATE projection_thread_sessions
    SET runtime_mode = 'full-access'
    WHERE runtime_mode IS NULL
  

--- 7 ProjectionThreadMessageAttachments
ALTER TABLE projection_thread_messages
    ADD COLUMN attachments_json TEXT
  

--- 8 ProjectionThreadActivitySequence
ALTER TABLE projection_thread_activities
    ADD COLUMN sequence INTEGER
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_sequence
    ON projection_thread_activities(thread_id, sequence)
  

--- 9 ProviderSessionRuntimeMode


--- 10 ProjectionThreadsRuntimeMode
ALTER TABLE projection_threads
    ADD COLUMN runtime_mode TEXT NOT NULL DEFAULT 'full-access'
  
--;
UPDATE projection_threads
    SET runtime_mode = 'full-access'
    WHERE runtime_mode IS NULL
  

--- 11 OrchestrationThreadCreatedRuntimeMode
UPDATE orchestration_events
    SET payload_json = json_set(payload_json, '$.runtimeMode', 'full-access')
    WHERE event_type = 'thread.created'
      AND json_type(payload_json, '$.runtimeMode') IS NULL
  

--- 12 ProjectionThreadsInteractionMode
ALTER TABLE projection_threads
    ADD COLUMN interaction_mode TEXT NOT NULL DEFAULT 'default'
  

--- 13 ProjectionThreadProposedPlans
CREATE TABLE IF NOT EXISTS projection_thread_proposed_plans (
      plan_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      turn_id TEXT,
      plan_markdown TEXT NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_proposed_plans_thread_created
    ON projection_thread_proposed_plans(thread_id, created_at)
  

--- 14 ProjectionThreadProposedPlanImplementation
ALTER TABLE projection_thread_proposed_plans
    ADD COLUMN implemented_at TEXT
  
--;
ALTER TABLE projection_thread_proposed_plans
    ADD COLUMN implementation_thread_id TEXT
  

--- 15 ProjectionTurnsSourceProposedPlan
ALTER TABLE projection_turns
    ADD COLUMN source_proposed_plan_thread_id TEXT
  
--;
ALTER TABLE projection_turns
    ADD COLUMN source_proposed_plan_id TEXT
  

--- 16 CanonicalizeModelSelections
ALTER TABLE projection_projects
    ADD COLUMN default_model_selection_json TEXT
  
--;
UPDATE projection_projects
    SET default_model_selection_json = CASE
      WHEN default_model IS NULL THEN NULL
      ELSE json_object(
        'provider',
        CASE
          WHEN lower(default_model) LIKE '%claude%' THEN 'claudeAgent'
          ELSE 'codex'
        END,
        'model',
        default_model
      )
    END
    WHERE default_model_selection_json IS NULL
  
--;
ALTER TABLE projection_threads
    ADD COLUMN model_selection_json TEXT
  
--;
UPDATE projection_threads
    SET model_selection_json = json_object(
      'provider',
      COALESCE(
        (
          SELECT provider_name
          FROM projection_thread_sessions
          WHERE projection_thread_sessions.thread_id = projection_threads.thread_id
        ),
        CASE
          WHEN lower(model) LIKE '%claude%' THEN 'claudeAgent'
          ELSE 'codex'
        END,
        'codex'
      ),
      'model',
      model
    )
    WHERE model_selection_json IS NULL
  
--;
ALTER TABLE projection_projects
    DROP COLUMN default_model
  
--;
ALTER TABLE projection_threads
    DROP COLUMN model
  
--;
UPDATE orchestration_events
    SET payload_json = CASE
      WHEN json_type(payload_json, '$.defaultModel') = 'null' THEN json_remove(
        json_set(payload_json, '$.defaultModelSelection', json('null')),
        '$.defaultProvider',
        '$.defaultModel',
        '$.defaultModelOptions'
      )
      ELSE json_remove(
        json_set(
          payload_json,
          '$.defaultModelSelection',
          json_patch(
            json_object(
              'provider',
              CASE
                WHEN json_extract(payload_json, '$.defaultProvider') IS NOT NULL
                THEN json_extract(payload_json, '$.defaultProvider')
                WHEN lower(json_extract(payload_json, '$.defaultModel')) LIKE '%claude%'
                THEN 'claudeAgent'
                ELSE 'codex'
              END,
              'model',
              json_extract(payload_json, '$.defaultModel')
            ),
              CASE
                WHEN json_type(payload_json, '$.defaultModelOptions') IS NULL THEN '{}'
                WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
                  OR json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
                THEN CASE
                  WHEN (
                  CASE
                    WHEN json_extract(payload_json, '$.defaultProvider') IS NOT NULL
                    THEN json_extract(payload_json, '$.defaultProvider')
                    WHEN lower(json_extract(payload_json, '$.defaultModel')) LIKE '%claude%'
                    THEN 'claudeAgent'
                    ELSE 'codex'
                    END
                  ) = 'claudeAgent'
                  THEN CASE
                    WHEN json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
                    THEN json_object(
                      'options',
                      json(json_extract(payload_json, '$.defaultModelOptions.claudeAgent'))
                    )
                    WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
                    THEN json_object(
                      'options',
                      json(json_extract(payload_json, '$.defaultModelOptions.codex'))
                    )
                    ELSE '{}'
                  END
                  ELSE CASE
                    WHEN json_type(payload_json, '$.defaultModelOptions.codex') IS NOT NULL
                    THEN json_object(
                      'options',
                      json(json_extract(payload_json, '$.defaultModelOptions.codex'))
                    )
                    WHEN json_type(payload_json, '$.defaultModelOptions.claudeAgent') IS NOT NULL
                    THEN json_object(
                      'options',
                      json(json_extract(payload_json, '$.defaultModelOptions.claudeAgent'))
                    )
                    ELSE '{}'
                  END
                END
              ELSE json_object(
                'options',
                json(json_extract(payload_json, '$.defaultModelOptions'))
              )
            END
          )
        ),
        '$.defaultProvider',
        '$.defaultModel',
        '$.defaultModelOptions'
      )
    END
    WHERE event_type IN ('project.created', 'project.meta-updated')
      AND json_type(payload_json, '$.defaultModelSelection') IS NULL
      AND json_type(payload_json, '$.defaultModel') IS NOT NULL
  
--;
UPDATE orchestration_events
    SET payload_json = json_remove(
      json_set(
        payload_json,
        '$.modelSelection',
        json_patch(
          json_object(
            'provider',
            CASE
              WHEN json_extract(payload_json, '$.provider') IS NOT NULL
              THEN json_extract(payload_json, '$.provider')
              WHEN lower(json_extract(payload_json, '$.model')) LIKE '%claude%'
              THEN 'claudeAgent'
              ELSE 'codex'
            END,
            'model',
            json_extract(payload_json, '$.model')
          ),
          CASE
            WHEN json_type(payload_json, '$.modelOptions') IS NULL THEN '{}'
            WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
              OR json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
            THEN CASE
              WHEN (
                CASE
                  WHEN json_extract(payload_json, '$.provider') IS NOT NULL
                  THEN json_extract(payload_json, '$.provider')
                  WHEN lower(json_extract(payload_json, '$.model')) LIKE '%claude%'
                  THEN 'claudeAgent'
                  ELSE 'codex'
                  END
              ) = 'claudeAgent'
              THEN CASE
                WHEN json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.modelOptions.claudeAgent'))
                )
                WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.modelOptions.codex'))
                )
                ELSE '{}'
              END
              ELSE CASE
                WHEN json_type(payload_json, '$.modelOptions.codex') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.modelOptions.codex'))
                )
                WHEN json_type(payload_json, '$.modelOptions.claudeAgent') IS NOT NULL
                THEN json_object(
                  'options',
                  json(json_extract(payload_json, '$.modelOptions.claudeAgent'))
                )
                ELSE '{}'
              END
            END
            ELSE json_object('options', json(json_extract(payload_json, '$.modelOptions')))
          END
        )
      ),
      '$.provider',
      '$.model',
      '$.modelOptions'
    )
    WHERE event_type IN ('thread.created', 'thread.meta-updated', 'thread.turn-start-requested')
      AND json_type(payload_json, '$.modelSelection') IS NULL
      AND json_type(payload_json, '$.model') IS NOT NULL
  
--;
UPDATE orchestration_events
    SET payload_json = json_set(
      payload_json,
      '$.modelSelection',
      json(json_object('provider', 'codex', 'model', 'gpt-5.4'))
    )
    WHERE event_type = 'thread.created'
      AND json_type(payload_json, '$.modelSelection') IS NULL
      AND json_type(payload_json, '$.model') IS NULL
  

--- 17 ProjectionThreadsArchivedAt
ALTER TABLE projection_threads
    ADD COLUMN archived_at TEXT
  

--- 18 ProjectionThreadsArchivedAtIndex
CREATE INDEX IF NOT EXISTS idx_projection_threads_project_archived_at
    ON projection_threads(project_id, archived_at)
  

--- 19 ProjectionSnapshotLookupIndexes
CREATE INDEX IF NOT EXISTS idx_projection_projects_workspace_root_deleted_at
    ON projection_projects(workspace_root, deleted_at)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_threads_project_deleted_created
    ON projection_threads(project_id, deleted_at, created_at)
  

--- 20 AuthAccessManagement
CREATE TABLE IF NOT EXISTS auth_pairing_links (
      id TEXT PRIMARY KEY,
      credential TEXT NOT NULL UNIQUE,
      method TEXT NOT NULL,
      role TEXT NOT NULL,
      subject TEXT NOT NULL,
      created_at TEXT NOT NULL,
      expires_at TEXT NOT NULL,
      consumed_at TEXT,
      revoked_at TEXT
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_auth_pairing_links_active
    ON auth_pairing_links(revoked_at, consumed_at, expires_at)
  
--;
CREATE TABLE IF NOT EXISTS auth_sessions (
      session_id TEXT PRIMARY KEY,
      subject TEXT NOT NULL,
      role TEXT NOT NULL,
      method TEXT NOT NULL,
      issued_at TEXT NOT NULL,
      expires_at TEXT NOT NULL,
      revoked_at TEXT
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_auth_sessions_active
    ON auth_sessions(revoked_at, expires_at, issued_at)
  

--- 21 AuthSessionClientMetadata
ALTER TABLE auth_pairing_links
      ADD COLUMN label TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_label TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_ip_address TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_user_agent TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_device_type TEXT NOT NULL DEFAULT 'unknown'
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_os TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_browser TEXT
    

--- 22 AuthSessionLastConnectedAt
ALTER TABLE auth_sessions
      ADD COLUMN last_connected_at TEXT
    

--- 23 ProjectionThreadShellSummary
ALTER TABLE projection_threads
    ADD COLUMN latest_user_message_at TEXT
  
--;
ALTER TABLE projection_threads
    ADD COLUMN pending_approval_count INTEGER NOT NULL DEFAULT 0
  
--;
ALTER TABLE projection_threads
    ADD COLUMN pending_user_input_count INTEGER NOT NULL DEFAULT 0
  
--;
ALTER TABLE projection_threads
    ADD COLUMN has_actionable_proposed_plan INTEGER NOT NULL DEFAULT 0
  

--- 24 BackfillProjectionThreadShellSummary
INSERT OR IGNORE INTO projection_pending_approvals (
      request_id,
      thread_id,
      turn_id,
      status,
      decision,
      created_at,
      resolved_at
    )
    SELECT
      requested.request_id,
      requested.thread_id,
      requested.turn_id,
      'pending',
      NULL,
      requested.created_at,
      NULL
    FROM (
      SELECT
        json_extract(payload_json, '$.requestId') AS request_id,
        thread_id,
        turn_id,
        created_at,
        ROW_NUMBER() OVER (
          PARTITION BY json_extract(payload_json, '$.requestId')
          ORDER BY created_at ASC, activity_id ASC
        ) AS row_number
      FROM projection_thread_activities
      WHERE kind = 'approval.requested'
        AND json_extract(payload_json, '$.requestId') IS NOT NULL
    ) AS requested
    WHERE requested.row_number = 1
  
--;
WITH latest_resolutions AS (
      SELECT
        resolved.request_id,
        resolved.resolved_at,
        resolved.decision
      FROM (
        SELECT
          json_extract(payload_json, '$.requestId') AS request_id,
          created_at AS resolved_at,
          CASE
            WHEN json_extract(payload_json, '$.decision') IN (
              'accept',
              'acceptForSession',
              'decline',
              'cancel'
            )
            THEN json_extract(payload_json, '$.decision')
            ELSE NULL
          END AS decision,
          ROW_NUMBER() OVER (
            PARTITION BY json_extract(payload_json, '$.requestId')
            ORDER BY created_at DESC, activity_id DESC
          ) AS row_number
        FROM projection_thread_activities
        WHERE kind = 'approval.resolved'
          AND json_extract(payload_json, '$.requestId') IS NOT NULL
      ) AS resolved
      WHERE resolved.row_number = 1
    )
    UPDATE projection_pending_approvals
    SET
      status = 'resolved',
      decision = (
        SELECT latest_resolutions.decision
        FROM latest_resolutions
        WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
      ),
      resolved_at = (
        SELECT latest_resolutions.resolved_at
        FROM latest_resolutions
        WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
      )
    WHERE EXISTS (
      SELECT 1
      FROM latest_resolutions
      WHERE latest_resolutions.request_id = projection_pending_approvals.request_id
    )
  
--;
WITH latest_response_events AS (
      SELECT
        response.request_id,
        response.resolved_at,
        response.decision
      FROM (
        SELECT
          json_extract(payload_json, '$.requestId') AS request_id,
          occurred_at AS resolved_at,
          CASE
            WHEN json_extract(payload_json, '$.decision') IN (
              'accept',
              'acceptForSession',
              'decline',
              'cancel'
            )
            THEN json_extract(payload_json, '$.decision')
            ELSE NULL
          END AS decision,
          ROW_NUMBER() OVER (
            PARTITION BY json_extract(payload_json, '$.requestId')
            ORDER BY occurred_at DESC, sequence DESC
          ) AS row_number
        FROM orchestration_events
        WHERE event_type = 'thread.approval-response-requested'
          AND json_extract(payload_json, '$.requestId') IS NOT NULL
      ) AS response
      WHERE response.row_number = 1
    )
    UPDATE projection_pending_approvals
    SET
      status = 'resolved',
      decision = (
        SELECT latest_response_events.decision
        FROM latest_response_events
        WHERE latest_response_events.request_id = projection_pending_approvals.request_id
      ),
      resolved_at = (
        SELECT latest_response_events.resolved_at
        FROM latest_response_events
        WHERE latest_response_events.request_id = projection_pending_approvals.request_id
      )
    WHERE EXISTS (
      SELECT 1
      FROM latest_response_events
      WHERE latest_response_events.request_id = projection_pending_approvals.request_id
    )
  
--;
WITH latest_stale_failures AS (
      SELECT
        failure.request_id,
        failure.resolved_at
      FROM (
        SELECT
          json_extract(payload_json, '$.requestId') AS request_id,
          created_at AS resolved_at,
          ROW_NUMBER() OVER (
            PARTITION BY json_extract(payload_json, '$.requestId')
            ORDER BY created_at DESC, activity_id DESC
          ) AS row_number
        FROM projection_thread_activities
        WHERE kind = 'provider.approval.respond.failed'
          AND json_extract(payload_json, '$.requestId') IS NOT NULL
          AND (
            lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
              LIKE '%stale pending approval request%'
            OR lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
              LIKE '%unknown pending approval request%'
            OR lower(COALESCE(json_extract(payload_json, '$.detail'), ''))
              LIKE '%unknown pending permission request%'
          )
      ) AS failure
      WHERE failure.row_number = 1
    )
    UPDATE projection_pending_approvals
    SET
      status = 'resolved',
      decision = NULL,
      resolved_at = (
        SELECT latest_stale_failures.resolved_at
        FROM latest_stale_failures
        WHERE latest_stale_failures.request_id = projection_pending_approvals.request_id
      )
    WHERE status = 'pending'
      AND EXISTS (
        SELECT 1
        FROM latest_stale_failures
        WHERE latest_stale_failures.request_id = projection_pending_approvals.request_id
      )
  
--;
UPDATE projection_threads
    SET
      latest_user_message_at = (
        SELECT MAX(message.created_at)
        FROM projection_thread_messages AS message
        WHERE message.thread_id = projection_threads.thread_id
          AND message.role = 'user'
      ),
      pending_approval_count = COALESCE((
        SELECT COUNT(*)
        FROM projection_pending_approvals
        WHERE projection_pending_approvals.thread_id = projection_threads.thread_id
          AND projection_pending_approvals.status = 'pending'
      ), 0),
      pending_user_input_count = COALESCE((
        WITH latest_user_input_states AS (
          SELECT
            latest.request_id,
            latest.kind,
            latest.detail
          FROM (
            SELECT
              json_extract(activity.payload_json, '$.requestId') AS request_id,
              activity.kind,
              lower(COALESCE(json_extract(activity.payload_json, '$.detail'), '')) AS detail,
              ROW_NUMBER() OVER (
                PARTITION BY json_extract(activity.payload_json, '$.requestId')
                ORDER BY activity.created_at DESC, activity.activity_id DESC
              ) AS row_number
            FROM projection_thread_activities AS activity
            WHERE activity.thread_id = projection_threads.thread_id
              AND json_extract(activity.payload_json, '$.requestId') IS NOT NULL
              AND activity.kind IN (
                'user-input.requested',
                'user-input.resolved',
                'provider.user-input.respond.failed'
              )
          ) AS latest
          WHERE latest.row_number = 1
        )
        SELECT COUNT(*)
        FROM latest_user_input_states
        WHERE latest_user_input_states.kind = 'user-input.requested'
          OR (
            latest_user_input_states.kind = 'provider.user-input.respond.failed'
            AND latest_user_input_states.detail NOT LIKE '%stale pending user-input request%'
            AND latest_user_input_states.detail NOT LIKE '%unknown pending user-input request%'
          )
      ), 0),
      has_actionable_proposed_plan = COALESCE((
        SELECT CASE
          WHEN projection_threads.latest_turn_id IS NOT NULL
            AND EXISTS (
              SELECT 1
              FROM projection_thread_proposed_plans AS latest_turn_plan_exists
              WHERE latest_turn_plan_exists.thread_id = projection_threads.thread_id
                AND latest_turn_plan_exists.turn_id = projection_threads.latest_turn_id
            )
            THEN CASE
              WHEN (
                SELECT latest_turn_plan.implemented_at
                FROM projection_thread_proposed_plans AS latest_turn_plan
                WHERE latest_turn_plan.thread_id = projection_threads.thread_id
                  AND latest_turn_plan.turn_id = projection_threads.latest_turn_id
                ORDER BY latest_turn_plan.updated_at DESC, latest_turn_plan.plan_id DESC
                LIMIT 1
              ) IS NULL
                THEN 1
                ELSE 0
              END
          WHEN EXISTS (
            SELECT 1
            FROM projection_thread_proposed_plans AS any_plan
            WHERE any_plan.thread_id = projection_threads.thread_id
          )
            THEN CASE
              WHEN (
                SELECT latest_plan.implemented_at
                FROM projection_thread_proposed_plans AS latest_plan
                WHERE latest_plan.thread_id = projection_threads.thread_id
                ORDER BY latest_plan.updated_at DESC, latest_plan.plan_id DESC
                LIMIT 1
              ) IS NULL
                THEN 1
                ELSE 0
              END
          ELSE 0
        END
      ), 0)
  

--- 25 CleanupInvalidProjectionPendingApprovals
DELETE FROM projection_pending_approvals
    WHERE NOT EXISTS (
      SELECT 1
      FROM projection_thread_activities AS activity
      WHERE activity.kind = 'approval.requested'
        AND json_extract(activity.payload_json, '$.requestId')
          = projection_pending_approvals.request_id
    )
  
--;
UPDATE projection_threads
    SET pending_approval_count = COALESCE((
      SELECT COUNT(*)
      FROM projection_pending_approvals
      WHERE projection_pending_approvals.thread_id = projection_threads.thread_id
        AND projection_pending_approvals.status = 'pending'
    ), 0)
  

--- 26 CanonicalizeModelSelectionOptions
UPDATE projection_threads
    SET model_selection_json = json_set(
      model_selection_json,
      '$.options',
      json((
        SELECT json_group_array(
          json_object(
            'id', key,
            'value',
            CASE type
              WHEN 'true' THEN json('true')
              WHEN 'false' THEN json('false')
              ELSE atom
            END
          )
        )
        FROM json_each(json_extract(model_selection_json, '$.options'))
        WHERE (type = 'text' AND trim(coalesce(atom, '')) != '')
           OR type IN ('true', 'false')
      ))
    )
    WHERE model_selection_json IS NOT NULL
      AND json_type(model_selection_json, '$.options') = 'object'
  
--;
UPDATE projection_projects
    SET default_model_selection_json = json_set(
      default_model_selection_json,
      '$.options',
      json((
        SELECT json_group_array(
          json_object(
            'id', key,
            'value',
            CASE type
              WHEN 'true' THEN json('true')
              WHEN 'false' THEN json('false')
              ELSE atom
            END
          )
        )
        FROM json_each(json_extract(default_model_selection_json, '$.options'))
        WHERE (type = 'text' AND trim(coalesce(atom, '')) != '')
           OR type IN ('true', 'false')
      ))
    )
    WHERE default_model_selection_json IS NOT NULL
      AND json_type(default_model_selection_json, '$.options') = 'object'
  
--;
UPDATE orchestration_events
    SET payload_json = json_set(
      payload_json,
      '$.modelSelection.options',
      json((
        SELECT json_group_array(
          json_object(
            'id', key,
            'value',
            CASE type
              WHEN 'true' THEN json('true')
              WHEN 'false' THEN json('false')
              ELSE atom
            END
          )
        )
        FROM json_each(json_extract(payload_json, '$.modelSelection.options'))
        WHERE (type = 'text' AND trim(coalesce(atom, '')) != '')
           OR type IN ('true', 'false')
      ))
    )
    WHERE event_type IN (
      'thread.created',
      'thread.meta-updated',
      'thread.turn-start-requested'
    )
      AND json_type(payload_json, '$.modelSelection.options') = 'object'
  
--;
UPDATE orchestration_events
    SET payload_json = json_set(
      payload_json,
      '$.defaultModelSelection.options',
      json((
        SELECT json_group_array(
          json_object(
            'id', key,
            'value',
            CASE type
              WHEN 'true' THEN json('true')
              WHEN 'false' THEN json('false')
              ELSE atom
            END
          )
        )
        FROM json_each(json_extract(payload_json, '$.defaultModelSelection.options'))
        WHERE (type = 'text' AND trim(coalesce(atom, '')) != '')
           OR type IN ('true', 'false')
      ))
    )
    WHERE event_type IN ('project.created', 'project.meta-updated')
      AND json_type(payload_json, '$.defaultModelSelection.options') = 'object'
  

--- 27 ProviderSessionRuntimeInstanceId
ALTER TABLE provider_session_runtime
      ADD COLUMN provider_instance_id TEXT
    
--;
CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_instance
    ON provider_session_runtime(provider_instance_id)
  

--- 28 ProjectionThreadSessionInstanceId
ALTER TABLE projection_thread_sessions
      ADD COLUMN provider_instance_id TEXT
    
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_sessions_instance
    ON projection_thread_sessions(provider_instance_id)
  

--- 29 ProjectionThreadDetailOrderingIndexes
CREATE INDEX IF NOT EXISTS idx_projection_thread_activities_thread_sequence_created_id
    ON projection_thread_activities(thread_id, sequence, created_at, activity_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_messages_thread_created_id
    ON projection_thread_messages(thread_id, created_at, message_id)
  

--- 30 ProjectionThreadShellArchiveIndexes
CREATE INDEX IF NOT EXISTS idx_projection_threads_shell_active
    ON projection_threads(deleted_at, archived_at, project_id, created_at, thread_id)
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_threads_shell_archived
    ON projection_threads(deleted_at, archived_at, project_id, thread_id)
  

--- 31 AuthAuthorizationScopes
DROP TABLE IF EXISTS auth_pairing_links
--;
DROP TABLE IF EXISTS auth_sessions
--;
CREATE TABLE auth_pairing_links (
      id TEXT PRIMARY KEY,
      credential TEXT NOT NULL UNIQUE,
      method TEXT NOT NULL,
      scopes TEXT NOT NULL,
      subject TEXT NOT NULL,
      label TEXT,
      created_at TEXT NOT NULL,
      expires_at TEXT NOT NULL,
      consumed_at TEXT,
      revoked_at TEXT
    )
  
--;
CREATE INDEX idx_auth_pairing_links_active
    ON auth_pairing_links(revoked_at, consumed_at, expires_at)
  
--;
CREATE TABLE auth_sessions (
      session_id TEXT PRIMARY KEY,
      subject TEXT NOT NULL,
      scopes TEXT NOT NULL,
      method TEXT NOT NULL,
      client_label TEXT,
      client_ip_address TEXT,
      client_user_agent TEXT,
      client_device_type TEXT NOT NULL DEFAULT 'unknown',
      client_os TEXT,
      client_browser TEXT,
      issued_at TEXT NOT NULL,
      expires_at TEXT NOT NULL,
      last_connected_at TEXT,
      revoked_at TEXT
    )
  
--;
CREATE INDEX idx_auth_sessions_active
    ON auth_sessions(revoked_at, expires_at, issued_at)
  

--- 32 AuthPairingProofKeyThumbprint
ALTER TABLE auth_pairing_links
      ADD COLUMN proof_key_thumbprint TEXT
    

--- 33 ProjectionThreadsSettled
ALTER TABLE projection_threads
      ADD COLUMN settled_override TEXT
    
--;
ALTER TABLE projection_threads
      ADD COLUMN settled_at TEXT
    

--- 34 ProjectionThreadsSnoozed
ALTER TABLE projection_threads
      ADD COLUMN snoozed_until TEXT
    
--;
ALTER TABLE projection_threads
      ADD COLUMN snoozed_at TEXT
    

--- 35 ProjectionThreadTitleRegeneration
ALTER TABLE projection_threads
      ADD COLUMN title_regeneration_request_id TEXT
    
--;
ALTER TABLE projection_threads
      ADD COLUMN title_regeneration_started_at TEXT
    

--- 36 ProjectionThreadsPinned
ALTER TABLE projection_threads
      ADD COLUMN pinned_at TEXT
    

--- 37 ProjectionTurnsKeysetIndex
CREATE INDEX IF NOT EXISTS idx_projection_turns_thread_keyset
    ON projection_turns(thread_id, requested_at, turn_id)
  

--- 38 ProjectionThreadsPinOrderKey
ALTER TABLE projection_threads
      ADD COLUMN pin_order_key TEXT
    

--- 39 ProjectionProjectsDefaultThreadEnvMode
ALTER TABLE projection_projects
      ADD COLUMN default_thread_env_mode TEXT
    

--- 40 ProjectionProjectFaviconPath
ALTER TABLE projection_projects
      ADD COLUMN favicon_path TEXT
    

--- 41 AuthSessionClientConnection
ALTER TABLE auth_sessions
      ADD COLUMN client_surface TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN client_app_version TEXT
    

--- 42 ProjectionThreadLinkedPullRequest
ALTER TABLE projection_threads
      ADD COLUMN linked_pull_request_json TEXT
    

--- 43 ProjectionThreadsUnsettledAt
ALTER TABLE projection_threads
      ADD COLUMN unsettled_at TEXT
    

--- 44 ClearAutomaticProjectModelDefaults
WITH automatically_seeded_projects AS (
      SELECT created.stream_id AS project_id
      FROM orchestration_events AS created
      WHERE created.aggregate_kind = 'project'
        AND created.event_type = 'project.created'
        AND json_type(created.payload_json, '$.defaultModelSelection') IS NOT NULL
        AND json_type(created.payload_json, '$.defaultModelSelection') <> 'null'
        AND NOT EXISTS (
          SELECT 1
          FROM orchestration_events AS configured
          WHERE configured.aggregate_kind = 'project'
            AND configured.stream_id = created.stream_id
            AND configured.event_type = 'project.meta-updated'
            AND json_type(configured.payload_json, '$.defaultModelSelection') IS NOT NULL
        )
    )
    UPDATE projection_projects
    SET default_model_selection_json = NULL
    WHERE project_id IN (SELECT project_id FROM automatically_seeded_projects)
  
--;
UPDATE orchestration_events AS created
    SET payload_json = json_set(
      created.payload_json,
      '$.defaultModelSelection',
      json('null')
    )
    WHERE created.aggregate_kind = 'project'
      AND created.event_type = 'project.created'
      AND json_type(created.payload_json, '$.defaultModelSelection') IS NOT NULL
      AND json_type(created.payload_json, '$.defaultModelSelection') <> 'null'
      AND NOT EXISTS (
        SELECT 1
        FROM orchestration_events AS configured
        WHERE configured.aggregate_kind = 'project'
          AND configured.stream_id = created.stream_id
          AND configured.event_type = 'project.meta-updated'
          AND json_type(configured.payload_json, '$.defaultModelSelection') IS NOT NULL
      )
  

--- 45 ProjectionProjectsAutoPull
ALTER TABLE projection_projects
      ADD COLUMN auto_pull INTEGER NOT NULL DEFAULT 0
    

--- 46 RepairAutomaticSettlementTimestamps
WITH activity_timestamps AS (
      SELECT thread_id, created_at AS activity_at
      FROM projection_thread_messages
      WHERE role = 'user'
      UNION ALL
      SELECT thread_id, requested_at
      FROM projection_turns
      UNION ALL
      SELECT thread_id, started_at
      FROM projection_turns
      WHERE started_at IS NOT NULL
      UNION ALL
      SELECT thread_id, completed_at
      FROM projection_turns
      WHERE completed_at IS NOT NULL
    ),
    automatic_settlements AS (
      SELECT
        stream_id AS thread_id,
        occurred_at,
        json_extract(payload_json, '$.settledAt') AS settled_at
      FROM orchestration_events
      WHERE aggregate_kind = 'thread'
        AND event_type = 'thread.settled'
        AND actor_kind = 'server'
        AND command_id LIKE 'server:auto-settle:%'
        AND json_type(payload_json, '$.settledAt') = 'text'
        AND json_extract(payload_json, '$.settledAt') = occurred_at
    )
    UPDATE projection_threads AS thread
    SET settled_at = (
      SELECT COALESCE(
        (
          SELECT activity.activity_at
          FROM activity_timestamps AS activity
          WHERE activity.thread_id = thread.thread_id
            AND julianday(activity.activity_at) IS NOT NULL
            AND julianday(activity.activity_at) <= julianday(automatic.occurred_at)
          ORDER BY julianday(activity.activity_at) DESC
          LIMIT 1
        ),
        thread.created_at
      )
      FROM automatic_settlements AS automatic
      WHERE automatic.thread_id = thread.thread_id
        AND automatic.settled_at = thread.settled_at
      LIMIT 1
    )
    WHERE thread.settled_override = 'settled'
      AND EXISTS (
        SELECT 1
        FROM automatic_settlements AS automatic
        WHERE automatic.thread_id = thread.thread_id
          AND automatic.settled_at = thread.settled_at
      )
  

--- 47 ProjectionProjectIcon
ALTER TABLE projection_projects
      ADD COLUMN project_icon_json TEXT
    

--- 48 ProjectionThreadBranchPullRequest
ALTER TABLE projection_threads
      ADD COLUMN branch_pull_request_json TEXT
    

--- 49 ProjectionThreadsActiveOrderKey
ALTER TABLE projection_threads
      ADD COLUMN active_order_key TEXT
    

--- 50 ProjectionThreadPullRequests
CREATE TABLE IF NOT EXISTS projection_thread_pull_requests (
      thread_id TEXT NOT NULL,
      host TEXT NOT NULL,
      repository TEXT NOT NULL,
      number INTEGER NOT NULL,
      url TEXT NOT NULL,
      source TEXT NOT NULL,
      linked_at TEXT NOT NULL,
      snapshot_json TEXT,
      stack_json TEXT,
      PRIMARY KEY (thread_id, host, repository, number)
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_projection_thread_pull_requests_pr
    ON projection_thread_pull_requests(host, repository, number)
  

--- 51 ProjectionThreadMessageContext
ALTER TABLE projection_thread_messages
      ADD COLUMN context_json TEXT
    

--- 52 ProjectionThreadTitleState
ALTER TABLE projection_threads ADD COLUMN title_state_json TEXT

--- 53 PullRequestFilesViewed
CREATE TABLE IF NOT EXISTS pull_request_files_viewed (
      provider TEXT NOT NULL,
      host TEXT NOT NULL,
      repository TEXT NOT NULL,
      number INTEGER NOT NULL,
      viewer TEXT NOT NULL,
      path TEXT NOT NULL,
      revision TEXT,
      viewed_at TEXT NOT NULL,
      PRIMARY KEY (provider, host, repository, number, viewer, path)
    ) WITHOUT ROWID
  

--- 54 ProjectionThreadsAutoSettleDisabledAt
ALTER TABLE projection_threads
      ADD COLUMN auto_settle_disabled_at TEXT
    

--- 55 OrchestrationV2
CREATE TABLE orchestration_v2_events (
      sequence INTEGER PRIMARY KEY AUTOINCREMENT,
      event_id TEXT NOT NULL UNIQUE,
      command_id TEXT,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT,
      provider TEXT,
      raw_event_id TEXT,
      event_type TEXT NOT NULL,
      occurred_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_events_command_idx ON orchestration_v2_events(command_id, sequence)
--;
CREATE INDEX orchestration_v2_events_thread_sequence_idx ON orchestration_v2_events(thread_id, sequence)
--;
CREATE INDEX orchestration_v2_events_thread_type_sequence_idx ON orchestration_v2_events(thread_id, event_type, sequence)
--;
CREATE INDEX orchestration_v2_events_run_sequence_idx ON orchestration_v2_events(run_id, sequence)
--;
CREATE INDEX orchestration_v2_events_node_sequence_idx ON orchestration_v2_events(node_id, sequence)
--;
CREATE INDEX orchestration_v2_events_raw_event_idx ON orchestration_v2_events(raw_event_id)
--;
CREATE TABLE orchestration_v2_command_receipts (
      command_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      command_type TEXT NOT NULL,
      accepted_at TEXT NOT NULL,
      result_sequence INTEGER NOT NULL,
      status TEXT NOT NULL,
      error TEXT
    )
  
--;
CREATE INDEX orchestration_v2_command_receipts_thread_sequence_idx ON orchestration_v2_command_receipts(thread_id, result_sequence)
--;
CREATE TABLE orchestration_v2_projection_threads (
      thread_id TEXT PRIMARY KEY,
      project_id TEXT NOT NULL,
      title TEXT NOT NULL,
      default_provider TEXT NOT NULL,
      runtime_mode TEXT NOT NULL,
      interaction_mode TEXT NOT NULL,
      active_provider_thread_id TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      archived_at TEXT,
      deleted_at TEXT,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_threads_project_updated_idx ON orchestration_v2_projection_threads(project_id, updated_at)
--;
CREATE TABLE orchestration_v2_projection_runs (
      run_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      ordinal INTEGER NOT NULL,
      provider TEXT NOT NULL,
      provider_thread_id TEXT,
      status TEXT NOT NULL,
      requested_at TEXT NOT NULL,
      completed_at TEXT,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE UNIQUE INDEX orchestration_v2_projection_runs_thread_ordinal_idx ON orchestration_v2_projection_runs(thread_id, ordinal)
--;
CREATE INDEX orchestration_v2_projection_runs_provider_thread_idx ON orchestration_v2_projection_runs(provider_thread_id)
--;
CREATE INDEX orchestration_v2_projection_runs_thread_status_idx ON orchestration_v2_projection_runs(thread_id, status)
--;
CREATE TABLE orchestration_v2_projection_run_attempts (
      attempt_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT NOT NULL,
      attempt_ordinal INTEGER NOT NULL,
      root_node_id TEXT NOT NULL,
      provider TEXT NOT NULL,
      provider_thread_id TEXT NOT NULL,
      provider_turn_id TEXT,
      status TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE UNIQUE INDEX orchestration_v2_projection_run_attempts_run_ordinal_idx ON orchestration_v2_projection_run_attempts(run_id, attempt_ordinal)
--;
CREATE INDEX orchestration_v2_projection_run_attempts_thread_idx ON orchestration_v2_projection_run_attempts(thread_id, run_id)
--;
CREATE TABLE orchestration_v2_projection_nodes (
      node_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      parent_node_id TEXT,
      root_node_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      status TEXT NOT NULL,
      provider_thread_id TEXT,
      provider_turn_id TEXT,
      runtime_request_id TEXT,
      checkpoint_scope_id TEXT,
      started_at TEXT,
      completed_at TEXT,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_nodes_thread_run_idx ON orchestration_v2_projection_nodes(thread_id, run_id)
--;
CREATE INDEX orchestration_v2_projection_nodes_parent_idx ON orchestration_v2_projection_nodes(parent_node_id)
--;
CREATE INDEX orchestration_v2_projection_nodes_provider_turn_idx ON orchestration_v2_projection_nodes(provider_turn_id)
--;
CREATE TABLE orchestration_v2_projection_provider_sessions (
      provider_session_id TEXT PRIMARY KEY,
      thread_id TEXT,
      provider TEXT NOT NULL,
      status TEXT NOT NULL,
      model TEXT,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_provider_sessions_thread_idx ON orchestration_v2_projection_provider_sessions(thread_id)
--;
CREATE INDEX orchestration_v2_projection_provider_sessions_provider_status_idx ON orchestration_v2_projection_provider_sessions(provider, status)
--;
CREATE TABLE orchestration_v2_projection_provider_threads (
      provider_thread_id TEXT PRIMARY KEY,
      thread_id TEXT,
      owner_node_id TEXT,
      provider TEXT NOT NULL,
      provider_session_id TEXT,
      status TEXT NOT NULL,
      first_run_ordinal INTEGER,
      last_run_ordinal INTEGER,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_provider_threads_thread_idx ON orchestration_v2_projection_provider_threads(thread_id)
--;
CREATE INDEX orchestration_v2_projection_provider_threads_session_idx ON orchestration_v2_projection_provider_threads(provider_session_id)
--;
CREATE INDEX orchestration_v2_projection_provider_threads_owner_idx ON orchestration_v2_projection_provider_threads(owner_node_id)
--;
CREATE TABLE orchestration_v2_projection_provider_turns (
      provider_turn_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      provider_thread_id TEXT NOT NULL,
      node_id TEXT NOT NULL,
      run_attempt_id TEXT,
      ordinal INTEGER NOT NULL,
      status TEXT NOT NULL,
      started_at TEXT,
      completed_at TEXT,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_provider_turns_thread_idx ON orchestration_v2_projection_provider_turns(thread_id)
--;
CREATE UNIQUE INDEX orchestration_v2_projection_provider_turns_thread_ordinal_idx ON orchestration_v2_projection_provider_turns(provider_thread_id, ordinal)
--;
CREATE TABLE orchestration_v2_projection_runtime_requests (
      runtime_request_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      node_id TEXT NOT NULL,
      provider_turn_id TEXT,
      kind TEXT NOT NULL,
      status TEXT NOT NULL,
      created_at TEXT NOT NULL,
      resolved_at TEXT,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_runtime_requests_thread_status_idx ON orchestration_v2_projection_runtime_requests(thread_id, status)
--;
CREATE INDEX orchestration_v2_projection_runtime_requests_provider_turn_idx ON orchestration_v2_projection_runtime_requests(provider_turn_id)
--;
CREATE TABLE orchestration_v2_projection_messages (
      message_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT,
      role TEXT NOT NULL,
      streaming INTEGER NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
--;
CREATE INDEX orchestration_v2_projection_messages_run_idx ON orchestration_v2_projection_messages(run_id)
--;
CREATE INDEX orchestration_v2_projection_messages_node_idx ON orchestration_v2_projection_messages(node_id)
--;
CREATE TABLE orchestration_v2_projection_plans (
      plan_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      status TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_plans_thread_idx ON orchestration_v2_projection_plans(thread_id)
--;
CREATE INDEX orchestration_v2_projection_plans_run_idx ON orchestration_v2_projection_plans(run_id)
--;
CREATE TABLE orchestration_v2_projection_turn_items (
      turn_item_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT,
      provider_thread_id TEXT,
      provider_turn_id TEXT,
      parent_item_id TEXT,
      ordinal INTEGER NOT NULL,
      type TEXT NOT NULL,
      status TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_turn_items_thread_ordinal_idx ON orchestration_v2_projection_turn_items(thread_id, ordinal, turn_item_id)
--;
CREATE INDEX orchestration_v2_projection_turn_items_run_ordinal_idx ON orchestration_v2_projection_turn_items(run_id, ordinal)
--;
CREATE INDEX orchestration_v2_projection_turn_items_node_ordinal_idx ON orchestration_v2_projection_turn_items(node_id, ordinal)
--;
CREATE INDEX orchestration_v2_projection_turn_items_provider_turn_idx ON orchestration_v2_projection_turn_items(provider_turn_id)
--;
CREATE TABLE orchestration_v2_projection_checkpoint_scopes (
      scope_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT NOT NULL,
      parent_scope_id TEXT,
      provider_thread_id TEXT,
      kind TEXT NOT NULL,
      ordinal_within_parent INTEGER NOT NULL,
      advances_app_run_count INTEGER NOT NULL,
      created_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_checkpoint_scopes_thread_idx ON orchestration_v2_projection_checkpoint_scopes(thread_id)
--;
CREATE INDEX orchestration_v2_projection_checkpoint_scopes_parent_idx ON orchestration_v2_projection_checkpoint_scopes(parent_scope_id)
--;
CREATE TABLE orchestration_v2_projection_checkpoints (
      checkpoint_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      scope_id TEXT NOT NULL,
      run_id TEXT,
      node_id TEXT NOT NULL,
      parent_checkpoint_id TEXT,
      ordinal_within_scope INTEGER NOT NULL,
      app_run_ordinal INTEGER,
      status TEXT NOT NULL,
      captured_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE UNIQUE INDEX orchestration_v2_projection_checkpoints_scope_ordinal_idx ON orchestration_v2_projection_checkpoints(scope_id, ordinal_within_scope)
--;
CREATE INDEX orchestration_v2_projection_checkpoints_thread_idx ON orchestration_v2_projection_checkpoints(thread_id)
--;
CREATE INDEX orchestration_v2_projection_checkpoints_parent_idx ON orchestration_v2_projection_checkpoints(parent_checkpoint_id)
--;
CREATE TABLE orchestration_v2_projection_context_handoffs (
      context_handoff_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      target_run_id TEXT NOT NULL,
      to_provider_thread_id TEXT NOT NULL,
      strategy TEXT NOT NULL,
      status TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_context_handoffs_thread_idx ON orchestration_v2_projection_context_handoffs(thread_id)
--;
CREATE INDEX orchestration_v2_projection_context_handoffs_target_run_idx ON orchestration_v2_projection_context_handoffs(target_run_id)
--;
CREATE TABLE orchestration_v2_projection_context_transfers (
      context_transfer_id TEXT PRIMARY KEY,
      source_thread_id TEXT NOT NULL,
      target_thread_id TEXT NOT NULL,
      target_run_id TEXT,
      type TEXT NOT NULL,
      status TEXT NOT NULL,
      source_provider TEXT,
      target_provider TEXT,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_context_transfers_source_thread_idx ON orchestration_v2_projection_context_transfers(source_thread_id)
--;
CREATE INDEX orchestration_v2_projection_context_transfers_target_thread_idx ON orchestration_v2_projection_context_transfers(target_thread_id, status)
--;
CREATE INDEX orchestration_v2_projection_context_transfers_target_run_idx ON orchestration_v2_projection_context_transfers(target_run_id)
--;
CREATE TABLE orchestration_v2_projection_subagents (
      subagent_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      run_id TEXT,
      parent_node_id TEXT NOT NULL,
      provider TEXT NOT NULL,
      provider_thread_id TEXT,
      child_thread_id TEXT,
      origin TEXT NOT NULL,
      status TEXT NOT NULL,
      started_at TEXT,
      completed_at TEXT,
      updated_at TEXT NOT NULL,
      payload_json TEXT NOT NULL
    )
  
--;
CREATE INDEX orchestration_v2_projection_subagents_thread_idx ON orchestration_v2_projection_subagents(thread_id, started_at, subagent_id)
--;
CREATE INDEX orchestration_v2_projection_subagents_parent_node_idx ON orchestration_v2_projection_subagents(parent_node_id)
--;
CREATE INDEX orchestration_v2_projection_subagents_provider_thread_idx ON orchestration_v2_projection_subagents(provider_thread_id)
--;
CREATE INDEX orchestration_v2_projection_subagents_child_thread_idx ON orchestration_v2_projection_subagents(child_thread_id)
--;
ALTER TABLE orchestration_v2_events ADD COLUMN driver TEXT
--;
ALTER TABLE orchestration_v2_events ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_events
    SET
      driver = COALESCE(json_extract(payload_json, '$.driver'), provider),
      provider_instance_id = COALESCE(
        json_extract(payload_json, '$.providerInstanceId'),
        provider
      )
  
--;
CREATE INDEX orchestration_v2_events_instance_sequence_idx ON orchestration_v2_events(provider_instance_id, sequence)
--;
ALTER TABLE orchestration_v2_projection_threads ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_threads
    SET provider_instance_id = COALESCE(
      json_extract(payload_json, '$.providerInstanceId'),
      default_provider
    )
  
--;
ALTER TABLE orchestration_v2_projection_runs ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_runs
    SET provider_instance_id = COALESCE(
      json_extract(payload_json, '$.providerInstanceId'),
      provider
    )
  
--;
ALTER TABLE orchestration_v2_projection_run_attempts ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_run_attempts
    SET provider_instance_id = COALESCE(
      json_extract(payload_json, '$.providerInstanceId'),
      provider
    )
  
--;
ALTER TABLE orchestration_v2_projection_provider_sessions ADD COLUMN driver TEXT
--;
ALTER TABLE orchestration_v2_projection_provider_sessions ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_provider_sessions
    SET
      driver = COALESCE(json_extract(payload_json, '$.driver'), provider),
      provider_instance_id = COALESCE(
        json_extract(payload_json, '$.providerInstanceId'),
        provider
      )
  
--;
CREATE INDEX orchestration_v2_projection_provider_sessions_instance_status_idx ON orchestration_v2_projection_provider_sessions(provider_instance_id, status)
--;
ALTER TABLE orchestration_v2_projection_provider_threads ADD COLUMN driver TEXT
--;
ALTER TABLE orchestration_v2_projection_provider_threads ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_provider_threads
    SET
      driver = COALESCE(json_extract(payload_json, '$.driver'), provider),
      provider_instance_id = COALESCE(
        json_extract(payload_json, '$.providerInstanceId'),
        provider
      )
  
--;
CREATE INDEX orchestration_v2_projection_provider_threads_instance_status_idx ON orchestration_v2_projection_provider_threads(provider_instance_id, status)
--;
ALTER TABLE orchestration_v2_projection_subagents ADD COLUMN driver TEXT
--;
ALTER TABLE orchestration_v2_projection_subagents ADD COLUMN provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_subagents
    SET
      driver = json_extract(payload_json, '$.driver'),
      provider_instance_id = COALESCE(
        json_extract(payload_json, '$.providerInstanceId'),
        provider
      )
  
--;
ALTER TABLE orchestration_v2_projection_context_transfers ADD COLUMN source_provider_instance_id TEXT
--;
ALTER TABLE orchestration_v2_projection_context_transfers ADD COLUMN target_provider_instance_id TEXT
--;
UPDATE orchestration_v2_projection_context_transfers
    SET
      source_provider_instance_id = COALESCE(
        json_extract(payload_json, '$.sourceProviderInstanceId'),
        source_provider
      ),
      target_provider_instance_id = COALESCE(
        json_extract(payload_json, '$.targetProviderInstanceId'),
        target_provider
      )
  
--;
CREATE TABLE orchestration_v2_effect_outbox (
      effect_id TEXT PRIMARY KEY,
      command_id TEXT NOT NULL,
      thread_id TEXT NOT NULL,
      effect_type TEXT NOT NULL,
      payload_json TEXT NOT NULL,
      status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'succeeded', 'failed')),
      attempt_count INTEGER NOT NULL DEFAULT 0,
      available_at TEXT NOT NULL,
      lease_owner TEXT,
      lease_expires_at TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      completed_at TEXT,
      last_error TEXT
    )
  
--;
CREATE INDEX orchestration_v2_effect_outbox_claim_idx ON orchestration_v2_effect_outbox(status, available_at, lease_expires_at, created_at)
--;
CREATE INDEX orchestration_v2_effect_outbox_command_idx ON orchestration_v2_effect_outbox(command_id, effect_id)
--;
CREATE TABLE orchestration_v2_turn_item_positions (
      thread_id TEXT NOT NULL,
      turn_item_id TEXT NOT NULL,
      ordinal INTEGER NOT NULL,
      PRIMARY KEY (thread_id, turn_item_id),
      UNIQUE (thread_id, ordinal)
    )
  
--;
INSERT INTO orchestration_v2_turn_item_positions (
      thread_id,
      turn_item_id,
      ordinal
    )
    SELECT
      item.thread_id,
      item.turn_item_id,
      COALESCE(run.ordinal, 0) * 1000000 + ROW_NUMBER() OVER (
        PARTITION BY item.thread_id, COALESCE(run.ordinal, 0)
        ORDER BY item.ordinal, item.turn_item_id
      )
    FROM orchestration_v2_projection_turn_items AS item
    LEFT JOIN orchestration_v2_projection_runs AS run
      ON run.thread_id = item.thread_id
      AND run.run_id = item.run_id
  
--;
CREATE TABLE orchestration_v2_projection_metadata (
      projection_name TEXT PRIMARY KEY,
      schema_version INTEGER NOT NULL,
      last_sequence INTEGER NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
INSERT INTO orchestration_v2_projection_metadata (
      projection_name,
      schema_version,
      last_sequence,
      updated_at
    )
    VALUES (
      'thread-projections',
      1,
      COALESCE((SELECT MAX(sequence) FROM orchestration_v2_events), 0),
      strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    )
  
--;
CREATE TABLE orchestration_v2_projection_provider_session_bindings (
      provider_session_id TEXT NOT NULL,
      thread_id TEXT NOT NULL,
      PRIMARY KEY (provider_session_id, thread_id)
    )
  
--;
INSERT OR IGNORE INTO orchestration_v2_projection_provider_session_bindings (
      provider_session_id,
      thread_id
    )
    SELECT provider_session_id, thread_id
    FROM orchestration_v2_projection_provider_sessions
    WHERE thread_id IS NOT NULL
  
--;
CREATE INDEX orchestration_v2_projection_provider_session_bindings_thread_idx
    ON orchestration_v2_projection_provider_session_bindings(thread_id)
  
--;
CREATE TABLE IF NOT EXISTS orchestration_v2_thread_launch_workflows (
      command_id TEXT PRIMARY KEY,
      thread_id TEXT NOT NULL,
      project_id TEXT NOT NULL,
      status TEXT NOT NULL,
      title TEXT NOT NULL,
      worktree_path TEXT,
      branch TEXT,
      setup_committed INTEGER NOT NULL DEFAULT 0,
      thread_committed INTEGER NOT NULL DEFAULT 0,
      message_committed INTEGER NOT NULL DEFAULT 0,
      last_error TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
ALTER TABLE orchestration_events
    ADD COLUMN application_event_version INTEGER NOT NULL DEFAULT 1
  
--;
CREATE INDEX idx_orchestration_events_application_sequence
    ON orchestration_events(application_event_version, sequence)
  
--;
ALTER TABLE orchestration_command_receipts
    ADD COLUMN command_type TEXT NOT NULL DEFAULT 'legacy'
  
--;
INSERT INTO orchestration_command_receipts (
      command_id,
      aggregate_kind,
      aggregate_id,
      accepted_at,
      result_sequence,
      status,
      error,
      command_type
    )
    SELECT
      command_id,
      'thread',
      thread_id,
      accepted_at,
      COALESCE(
        (
          SELECT MAX(events.sequence)
          FROM orchestration_events events
          WHERE events.application_event_version = 2
            AND events.command_id = receipts.command_id
        ),
        0
      ),
      status,
      error,
      command_type
    FROM orchestration_v2_command_receipts receipts
    WHERE TRUE
    ON CONFLICT(command_id) DO NOTHING
  
--;
CREATE TABLE orchestration_v2_effect_outbox_next (
      effect_id TEXT PRIMARY KEY,
      command_id TEXT NOT NULL,
      thread_id TEXT NOT NULL,
      effect_type TEXT NOT NULL,
      payload_json TEXT NOT NULL,
      status TEXT NOT NULL CHECK (
        status IN ('pending', 'running', 'succeeded', 'failed', 'cancelled')
      ),
      attempt_count INTEGER NOT NULL DEFAULT 0,
      available_at TEXT NOT NULL,
      lease_owner TEXT,
      lease_expires_at TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      completed_at TEXT,
      last_error TEXT
    )
  
--;
INSERT INTO orchestration_v2_effect_outbox_next (
      effect_id,
      command_id,
      thread_id,
      effect_type,
      payload_json,
      status,
      attempt_count,
      available_at,
      lease_owner,
      lease_expires_at,
      created_at,
      updated_at,
      completed_at,
      last_error
    )
    SELECT
      effect_id,
      command_id,
      thread_id,
      effect_type,
      payload_json,
      status,
      attempt_count,
      available_at,
      lease_owner,
      lease_expires_at,
      created_at,
      updated_at,
      completed_at,
      last_error
    FROM orchestration_v2_effect_outbox
  
--;
DROP TABLE orchestration_v2_effect_outbox
--;
ALTER TABLE orchestration_v2_effect_outbox_next
    RENAME TO orchestration_v2_effect_outbox
  
--;
CREATE INDEX orchestration_v2_effect_outbox_claim_idx
    ON orchestration_v2_effect_outbox(status, available_at, lease_expires_at, created_at)
  
--;
CREATE INDEX orchestration_v2_effect_outbox_command_idx
    ON orchestration_v2_effect_outbox(command_id, effect_id)
  
--;
CREATE INDEX orchestration_v2_effect_outbox_thread_status_idx
    ON orchestration_v2_effect_outbox(thread_id, status, effect_type)
  
--;
CREATE TABLE IF NOT EXISTS scheduled_tasks (
      task_id TEXT PRIMARY KEY,
      title TEXT NOT NULL,
      prompt TEXT NOT NULL,
      enabled INTEGER NOT NULL,
      schedule_json TEXT NOT NULL,
      project_id TEXT NOT NULL,
      thread_id TEXT,
      workspace_strategy_json TEXT NOT NULL,
      model_selection_json TEXT NOT NULL,
      runtime_mode TEXT NOT NULL,
      interaction_mode TEXT NOT NULL,
      created_by TEXT NOT NULL,
      creation_source TEXT NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      next_run_at TEXT,
      last_run_at TEXT,
      last_run_status TEXT NOT NULL,
      last_run_error TEXT,
      run_count INTEGER NOT NULL
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_due
    ON scheduled_tasks(enabled, next_run_at)
    WHERE enabled = 1 AND next_run_at IS NOT NULL
  
--;
CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_project
    ON scheduled_tasks(project_id, updated_at)
  
--;
CREATE TABLE orchestration_v2_legacy_imports (
      thread_id TEXT PRIMARY KEY,
      source_updated_at TEXT NOT NULL,
      shell_imported_at TEXT NOT NULL,
      transcript_imported_at TEXT,
      imported_message_count INTEGER NOT NULL DEFAULT 0,
      last_error TEXT
    )
  
--;
CREATE INDEX orchestration_v2_legacy_imports_pending_transcript_idx
    ON orchestration_v2_legacy_imports(transcript_imported_at, shell_imported_at, thread_id)
  
--;
CREATE INDEX idx_orchestration_events_application_high_water
    ON orchestration_events(sequence)
    WHERE aggregate_kind = 'project'
      OR (application_event_version = 2 AND aggregate_kind = 'thread')
  
--;
CREATE INDEX idx_orchestration_events_agent_stream_sequence
    ON orchestration_events(stream_id, sequence)
    WHERE application_event_version = 2 AND aggregate_kind = 'thread'
  
--;
CREATE INDEX orchestration_events_v2_created_threads_idx
    ON orchestration_events(stream_id)
    WHERE application_event_version = 2
      AND aggregate_kind = 'thread'
      AND event_type = 'thread.created'
  
--;
CREATE INDEX orchestration_v2_projection_runs_recovery_idx
    ON orchestration_v2_projection_runs(status, thread_id)
    WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting')
  
--;
CREATE INDEX orchestration_v2_projection_requests_recovery_idx
    ON orchestration_v2_projection_runtime_requests(thread_id)
    WHERE status = 'pending'
  
--;
CREATE INDEX orchestration_v2_projection_turn_items_recovery_idx
    ON orchestration_v2_projection_turn_items(thread_id)
    WHERE type IN ('command_execution', 'dynamic_tool', 'subagent')
      AND status IN ('pending', 'running', 'waiting')
  
--;
CREATE INDEX orchestration_v2_projection_turn_items_thread_run_idx
    ON orchestration_v2_projection_turn_items(thread_id, run_id)
  
--;
CREATE INDEX orchestration_v2_projection_turn_items_shell_pending_idx
    ON orchestration_v2_projection_turn_items(thread_id, run_id)
    WHERE type IN ('command_execution', 'dynamic_tool', 'subagent')
      AND status NOT IN ('completed', 'interrupted', 'failed', 'cancelled')
  
--;
CREATE INDEX orchestration_v2_projection_messages_latest_user_idx
    ON orchestration_v2_projection_messages(thread_id, updated_at DESC, message_id DESC)
    WHERE role = 'user'
  

--- 56 RemoveRedundantProjectionIndexes
DROP INDEX IF EXISTS idx_projection_threads_project_id
--;
DROP INDEX IF EXISTS idx_projection_thread_messages_thread_created
--;
DROP INDEX IF EXISTS idx_projection_thread_activities_thread_sequence
--;
DROP INDEX IF EXISTS idx_projection_turns_thread_requested

--- 57 ScheduledTaskWebhooks
ALTER TABLE scheduled_tasks ADD COLUMN webhook_token TEXT
--;
ALTER TABLE scheduled_tasks ADD COLUMN webhook_secret TEXT
--;
CREATE TABLE IF NOT EXISTS scheduled_task_webhook_deliveries (
      delivery_id TEXT PRIMARY KEY,
      task_id TEXT NOT NULL,
      received_at TEXT NOT NULL,
      method TEXT NOT NULL,
      query TEXT NOT NULL,
      headers_json TEXT NOT NULL,
      body TEXT NOT NULL,
      body_bytes INTEGER NOT NULL,
      body_truncated INTEGER NOT NULL,
      outcome TEXT NOT NULL,
      signature_verified INTEGER NOT NULL,
      missing_fields_json TEXT NOT NULL,
      rendered_prompt TEXT,
      error TEXT
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_scheduled_task_webhook_deliveries_task
    ON scheduled_task_webhook_deliveries(task_id, received_at)
  

--- 58 WebhookRelayDeliveries
CREATE TABLE IF NOT EXISTS scheduled_task_webhook_relay_deliveries (
      relay_delivery_id TEXT PRIMARY KEY,
      task_id TEXT NOT NULL,
      seen_at TEXT NOT NULL
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_scheduled_task_webhook_relay_deliveries_seen
    ON scheduled_task_webhook_relay_deliveries(seen_at)
  

--- 59 McpAppModelContext
CREATE TABLE IF NOT EXISTS mcp_app_model_context (
      thread_id TEXT NOT NULL,
      item_id TEXT NOT NULL,
      server TEXT NOT NULL,
      tool TEXT NOT NULL,
      text TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      PRIMARY KEY (thread_id, item_id)
    )
  

--- 60 ThreadSnapshotWindowIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_user_message_idx
    ON orchestration_v2_projection_turn_items(thread_id, ordinal, turn_item_id)
    WHERE type = 'user_message'
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_nodes_live_idx
    ON orchestration_v2_projection_nodes(thread_id)
    WHERE status IN ('pending', 'starting', 'running', 'waiting')
  

--- 61 PullRequestReviewGuides
CREATE TABLE IF NOT EXISTS pull_request_review_guides (
      host TEXT NOT NULL,
      repository TEXT NOT NULL,
      number INTEGER NOT NULL,
      guide_json TEXT NOT NULL,
      PRIMARY KEY (host, repository, number)
    ) WITHOUT ROWID
  

--- 62 ThreadFailureLookupIndex
CREATE INDEX orchestration_v2_projection_turn_items_failed_error_idx
    ON orchestration_v2_projection_turn_items(
      thread_id, run_id, node_id, updated_at DESC, ordinal DESC, turn_item_id DESC
    )
    WHERE type = 'error' AND status = 'failed'
  

--- 63 DropUnusedV1Projections
DROP TABLE IF EXISTS projection_thread_activities
--;
DROP TABLE IF EXISTS projection_turns
--;
DROP TABLE IF EXISTS projection_thread_proposed_plans
--;
DROP TABLE IF EXISTS projection_pending_approvals
--;
DROP TABLE IF EXISTS projection_state
--;
DROP TABLE IF EXISTS checkpoint_diff_blobs

--- 64 CanonicalizeThreadPullRequestLinks


--- 65 CodexUsageNativeTurnIndex
CREATE INDEX orchestration_v2_provider_turns_codex_native_id_idx
    ON orchestration_v2_projection_provider_turns (
      json_extract(payload_json, '$.nativeTurnRef.nativeId')
    )
    WHERE json_extract(payload_json, '$.nativeTurnRef.driver') = 'codex'
  

--- 66 RepairClientSettlementTimestamps


--- 67 WebhookDedupe
ALTER TABLE scheduled_tasks ADD COLUMN last_run_webhook_delivery_id TEXT
--;
CREATE TABLE scheduled_task_webhook_replay_keys (
    task_id TEXT NOT NULL REFERENCES scheduled_tasks(task_id) ON DELETE CASCADE,
    replay_key TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (task_id, replay_key)
  )
--;
CREATE INDEX idx_webhook_replay_expiry ON scheduled_task_webhook_replay_keys(expires_at)
--;
CREATE INDEX idx_webhook_replay_delivery ON scheduled_task_webhook_replay_keys(delivery_id)
--;
CREATE TABLE scheduled_task_webhook_pending (
    delivery_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES scheduled_tasks(task_id) ON DELETE CASCADE,
    coalesce_key TEXT NOT NULL,
    due_at INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    task_json TEXT NOT NULL,
    request_json TEXT NOT NULL,
    delivery_ids_json TEXT NOT NULL
  )
--;
CREATE INDEX idx_webhook_pending_due ON scheduled_task_webhook_pending(state, due_at)
--;
CREATE UNIQUE INDEX idx_webhook_pending_key
    ON scheduled_task_webhook_pending(task_id, coalesce_key) WHERE state = 'pending'

--- 68 ShellStopRequestIndex
CREATE INDEX orchestration_v2_projection_turn_items_stop_request_idx
    ON orchestration_v2_projection_turn_items(thread_id, run_id)
    WHERE type = 'run_interrupt_request'
  

--- 69 ThreadMessageSearch
CREATE VIRTUAL TABLE orchestration_v2_message_search USING fts5(
      text,
      content = '',
      contentless_delete = 1,
      tokenize = 'trigram remove_diacritics 1'
    )
  
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_insert
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_update
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_delete
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_exclude
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_include
--;
CREATE TRIGGER orchestration_v2_message_search_insert
      AFTER INSERT ON orchestration_v2_projection_messages
      WHEN 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


      BEGIN
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
        WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_update
      AFTER UPDATE ON orchestration_v2_projection_messages
      WHEN (old.streaming = 0 OR new.streaming = 0)
        AND (
          old.streaming IS NOT new.streaming
          OR old.role IS NOT new.role
          OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
          OR replace(replace(json_extract(old.payload_json, '$.text'), '’', ''''), '‘', '''') IS NOT replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
          OR json_extract(old.payload_json, '$.createdBy')
            IS NOT json_extract(new.payload_json, '$.createdBy')
        )
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
        WHERE 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_delete
      AFTER DELETE ON orchestration_v2_projection_messages
      WHEN old.streaming = 0
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_exclude
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN NOT (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_include
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND NOT (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, replace(replace(json_extract(messages.payload_json, '$.text'), '’', ''''), '‘', '''')
        FROM orchestration_v2_projection_messages AS messages
        WHERE messages.thread_id = new.thread_id
          AND 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
      END
    
--;
INSERT INTO orchestration_v2_message_search (rowid, text)
    SELECT messages.rowid, replace(replace(json_extract(messages.payload_json, '$.text'), '’', ''''), '‘', '''')
    FROM orchestration_v2_projection_messages AS messages
    WHERE 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


      AND json_extract(messages.payload_json, '$.text') IS NOT NULL
  

--- 70 PeerLinks
CREATE TABLE IF NOT EXISTS peer_environment_links (
      environment_id TEXT PRIMARY KEY,
      secret_name TEXT NOT NULL,
      label TEXT NOT NULL,
      urls_json TEXT NOT NULL,
      access TEXT NOT NULL,
      linked_at TEXT NOT NULL,
      expires_at TEXT NOT NULL,
      last_reached_at TEXT,
      last_error TEXT
    )
  

--- 71 PeerLinkFence
ALTER TABLE peer_environment_links ADD COLUMN fenced INTEGER NOT NULL DEFAULT 0
    

--- 72 WaitingLinkRequestIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_waiting_link_idx
    ON orchestration_v2_projection_turn_items(thread_id, updated_at DESC, turn_item_id DESC)
    WHERE type = 'link_request' AND status = 'waiting'
  

--- 73 ActiveTurnItemIndexes
CREATE INDEX orchestration_v2_projection_turn_items_active_ordinal_idx
    ON orchestration_v2_projection_turn_items(thread_id, ordinal, turn_item_id)
    WHERE status IN ('pending', 'running', 'waiting')
  
--;
CREATE INDEX orchestration_v2_projection_turn_items_active_run_idx
    ON orchestration_v2_projection_turn_items(thread_id, run_id)
    WHERE status IN ('pending', 'running', 'waiting')
  

--- 74 ExcludeAttachmentPlaceholdersFromSearch
DROP TRIGGER orchestration_v2_message_search_insert
--;
DROP TRIGGER orchestration_v2_message_search_update
--;
DROP TRIGGER orchestration_v2_message_search_delete
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_insert
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_update
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_delete
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_exclude
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_include
--;
CREATE TRIGGER orchestration_v2_message_search_insert
      AFTER INSERT ON orchestration_v2_projection_messages
      WHEN 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


      BEGIN
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
        WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_update
      AFTER UPDATE ON orchestration_v2_projection_messages
      WHEN (old.streaming = 0 OR new.streaming = 0)
        AND (
          old.streaming IS NOT new.streaming
          OR old.role IS NOT new.role
          OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
          OR replace(replace(json_extract(old.payload_json, '$.text'), '’', ''''), '‘', '''') IS NOT replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
          OR json_extract(old.payload_json, '$.createdBy')
            IS NOT json_extract(new.payload_json, '$.createdBy')
        )
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(json_extract(new.payload_json, '$.text'), '’', ''''), '‘', '''')
        WHERE 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_delete
      AFTER DELETE ON orchestration_v2_projection_messages
      WHEN old.streaming = 0
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_exclude
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN NOT (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_include
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND NOT (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, replace(replace(json_extract(messages.payload_json, '$.text'), '’', ''''), '‘', '''')
        FROM orchestration_v2_projection_messages AS messages
        WHERE messages.thread_id = new.thread_id
          AND 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
      END
    

--- 75 SubagentDeliveryState
ALTER TABLE orchestration_v2_projection_subagents ADD COLUMN completion_delivery_state TEXT
--;
UPDATE orchestration_v2_projection_subagents
    SET completion_delivery_state = json_extract(payload_json, '$.completionDelivery.state')
    WHERE CASE WHEN json_valid(payload_json)
      THEN json_type(payload_json, '$.completionDelivery') IS NOT NULL
      ELSE 0 END
  
--;
CREATE INDEX orchestration_v2_projection_subagents_settled_idx
    ON orchestration_v2_projection_subagents(thread_id, status, completion_delivery_state, run_id)
  

--- 76 ProjectionProjectsPinArchive
ALTER TABLE projection_projects ADD COLUMN pinned_at TEXT
--;
ALTER TABLE projection_projects ADD COLUMN archived_at TEXT

--- 77 RepairBooleanSettledOverride
UPDATE orchestration_v2_projection_threads
    SET payload_json = json_set(payload_json, '$.settledOverride',
      IIF(json_type(payload_json, '$.settledOverride') = 'true', 'settled', NULL))
    WHERE json_valid(payload_json)
      AND json_type(payload_json, '$.settledOverride') IN ('true', 'false')
  

--- 78 DropOrchestrationEventCorrelationIndex
DROP INDEX IF EXISTS idx_orch_events_correlation_id

--- 79 DelegatedRecoveryIndexes
CREATE INDEX orchestration_v2_projection_threads_subagent_result_idx
    ON orchestration_v2_projection_threads(
      thread_id, json_extract(payload_json, '$.lineage.parentThreadId')
    )
    WHERE CASE WHEN json_valid(payload_json) THEN
      json_extract(payload_json, '$.lineage.relationshipToParent') = 'subagent'
      AND json_extract(payload_json, '$.lineage.parentThreadId') IS NOT NULL
      AND json_extract(payload_json, '$.forkedFrom.type') = 'node'
      ELSE 0 END
  
--;
CREATE INDEX orchestration_v2_projection_runs_delegated_delivery_idx
    ON orchestration_v2_projection_runs(thread_id)
    WHERE CASE WHEN json_valid(payload_json)
      THEN json_type(payload_json, '$.delegatedCompletion.delivery') = 'object'
      ELSE 0 END
  

--- 80 ScheduledTaskThreadMode
ALTER TABLE scheduled_tasks ADD COLUMN thread_mode TEXT NOT NULL DEFAULT 'new_thread'
--;
UPDATE scheduled_tasks SET thread_mode = 'continue' WHERE thread_id IS NOT NULL

--- 81 ProjectionMessageSearchText
ALTER TABLE orchestration_v2_projection_messages ADD COLUMN search_text TEXT
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_insert
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_update
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_delete
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_exclude
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_include
--;
CREATE TRIGGER orchestration_v2_message_search_insert
      AFTER INSERT ON orchestration_v2_projection_messages
      WHEN 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


      BEGIN
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
        WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_update
      AFTER UPDATE ON orchestration_v2_projection_messages
      WHEN (old.streaming = 0 OR new.streaming = 0)
        AND (
          old.streaming IS NOT new.streaming
          OR old.role IS NOT new.role
          OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
          OR replace(replace(COALESCE(old.search_text, json_extract(old.payload_json, '$.text')), '’', ''''), '‘', '''') IS NOT replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
          OR json_extract(old.payload_json, '$.createdBy')
            IS NOT json_extract(new.payload_json, '$.createdBy')
        )
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
        WHERE 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_delete
      AFTER DELETE ON orchestration_v2_projection_messages
      WHEN old.streaming = 0
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_exclude
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN NOT (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_include
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND NOT (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, replace(replace(COALESCE(messages.search_text, json_extract(messages.payload_json, '$.text')), '’', ''''), '‘', '''')
        FROM orchestration_v2_projection_messages AS messages
        WHERE messages.thread_id = new.thread_id
          AND 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
      END
    

--- 82 TurnItemConversationIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_conversation_idx
    ON orchestration_v2_projection_turn_items(thread_id, ordinal, type, run_id)
    WHERE type NOT IN (
      'command_execution', 'reasoning', 'file_change', 'file_search', 'web_search', 'dynamic_tool'
    )
  

--- 83 CommandReadIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_nodes_settled_leaf_idx
    ON orchestration_v2_projection_nodes(
      thread_id,
      (kind IN ('tool_call', 'assistant_message', 'reasoning')
        AND status IN ('completed', 'interrupted', 'failed', 'cancelled', 'rolled_back')
        AND run_id IS NOT NULL)
    )
  
--;
DROP INDEX IF EXISTS orchestration_v2_projection_context_transfers_source_thread_idx
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_context_transfers_source_thread_status_idx
    ON orchestration_v2_projection_context_transfers(source_thread_id, status)
  

--- 84 LastExecutedRunIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_runs_last_executed_idx
    ON orchestration_v2_projection_runs(
      thread_id, (completed_at IS NULL) DESC, completed_at DESC, ordinal DESC, run_id DESC
    )
    WHERE status <> 'queued'
      AND NOT (status = 'cancelled' AND json_extract(payload_json, '$.startedAt') IS NULL)
  

--- 85 TurnItemCounts
CREATE TABLE orchestration_v2_projection_turn_item_counts (
      thread_id TEXT NOT NULL,
      run_key TEXT NOT NULL,
      item_count INTEGER NOT NULL,
      PRIMARY KEY (thread_id, run_key)
    ) WITHOUT ROWID
  
--;
INSERT INTO orchestration_v2_projection_turn_item_counts (thread_id, run_key, item_count)
    SELECT thread_id, COALESCE(run_id, ''), COUNT(*)
    FROM orchestration_v2_projection_turn_items
    GROUP BY thread_id, run_id
  
--;
CREATE TRIGGER orchestration_v2_turn_item_counts_insert
    AFTER INSERT ON orchestration_v2_projection_turn_items
    BEGIN
      INSERT INTO orchestration_v2_projection_turn_item_counts (thread_id, run_key, item_count)
      VALUES (new.thread_id, COALESCE(new.run_id, ''), 1)
      ON CONFLICT (thread_id, run_key) DO UPDATE SET item_count = item_count + 1;
    END
  
--;
CREATE TRIGGER orchestration_v2_turn_item_counts_update
    AFTER UPDATE OF thread_id, run_id ON orchestration_v2_projection_turn_items
    WHEN old.thread_id IS NOT new.thread_id OR old.run_id IS NOT new.run_id
    BEGIN
      UPDATE orchestration_v2_projection_turn_item_counts SET item_count = item_count - 1
      WHERE thread_id = old.thread_id AND run_key = COALESCE(old.run_id, '');
      DELETE FROM orchestration_v2_projection_turn_item_counts
      WHERE thread_id = old.thread_id AND run_key = COALESCE(old.run_id, '') AND item_count <= 0;
      INSERT INTO orchestration_v2_projection_turn_item_counts (thread_id, run_key, item_count)
      VALUES (new.thread_id, COALESCE(new.run_id, ''), 1)
      ON CONFLICT (thread_id, run_key) DO UPDATE SET item_count = item_count + 1;
    END
  
--;
CREATE TRIGGER orchestration_v2_turn_item_counts_delete
    AFTER DELETE ON orchestration_v2_projection_turn_items
    BEGIN
      UPDATE orchestration_v2_projection_turn_item_counts SET item_count = item_count - 1
      WHERE thread_id = old.thread_id AND run_key = COALESCE(old.run_id, '');
      DELETE FROM orchestration_v2_projection_turn_item_counts
      WHERE thread_id = old.thread_id AND run_key = COALESCE(old.run_id, '') AND item_count <= 0;
    END
  

--- 86 QueuedTurnInputIndex
CREATE INDEX orchestration_v2_projection_turn_items_queued_input_idx
    ON orchestration_v2_projection_turn_items(run_id)
    WHERE type = 'user_message'
      AND json_valid(payload_json)
      AND json_extract(payload_json, '$.inputIntent') = 'queued_turn'
  

--- 87 ProjectionProjectsCustomTitle
ALTER TABLE projection_projects
      ADD COLUMN has_custom_title INTEGER NOT NULL DEFAULT 0
    
--;
UPDATE projection_projects
    SET has_custom_title = 1
    WHERE project_id IN (
      SELECT stream_id FROM orchestration_events
      WHERE aggregate_kind = 'project'
        AND event_type = 'project.meta-updated'
        AND json_type(payload_json, '$.title') = 'text'
    )
  

--- 88 TurnItemTypeStatusIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_thread_type_idx
    ON orchestration_v2_projection_turn_items(thread_id, type, status)
  

--- 89 ShellThreadReadIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_worktree_path_idx
    ON orchestration_v2_projection_threads(
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.worktreePath') END
    )
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_root_thread_idx
    ON orchestration_v2_projection_threads(
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.rootThreadId') END
    )
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_runs_run_status_idx
    ON orchestration_v2_projection_runs(run_id, status)
  

--- 90 AuthConnectDevices
ALTER TABLE auth_pairing_links
      ADD COLUMN requires_connect_approval INTEGER NOT NULL DEFAULT 0
    
--;
ALTER TABLE auth_pairing_links
      ADD COLUMN requested_client_json TEXT
    
--;
ALTER TABLE auth_sessions
      ADD COLUMN proof_key_thumbprint TEXT
    
--;
CREATE TABLE IF NOT EXISTS auth_connect_devices (
      proof_key_thumbprint TEXT PRIMARY KEY,
      client_json TEXT,
      approved_at TEXT NOT NULL
    )
  

--- 91 AuthConnectDeniedRequests
ALTER TABLE auth_pairing_links
      ADD COLUMN connect_denied INTEGER NOT NULL DEFAULT 0
    

--- 92 QueuedTurnInputIndexJsonValid
DROP INDEX IF EXISTS orchestration_v2_projection_turn_items_queued_input_idx
--;
CREATE INDEX orchestration_v2_projection_turn_items_queued_input_idx
    ON orchestration_v2_projection_turn_items(run_id)
    WHERE type = 'user_message'
      AND json_valid(payload_json)
      AND json_extract(payload_json, '$.inputIntent') = 'queued_turn'
  

--- 93 ProviderTurnAttemptIndex
CREATE INDEX orchestration_v2_projection_provider_turns_attempt_idx
    ON orchestration_v2_projection_provider_turns(run_attempt_id)
  

--- 94 TurnItemMessageOrdinalIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_message_ordinal_idx
    ON orchestration_v2_projection_turn_items(
      thread_id, json_extract(payload_json, '$.messageId'), ordinal
    )
    WHERE type IN ('user_message', 'assistant_message') AND json_valid(payload_json)
  

--- 95 TurnItemInlineWorkOutput
ALTER TABLE orchestration_v2_projection_turn_items
    ADD COLUMN inline_work_output INTEGER NOT NULL DEFAULT 0
  
--;
UPDATE orchestration_v2_projection_turn_items
    SET inline_work_output = 1
    WHERE type = 'dynamic_tool' AND (
      payload_json LIKE '%htmlRender%' OR payload_json LIKE '%t3McpApp%'
      OR payload_json LIKE '%"viewedImagePath"%'
      OR payload_json LIKE '%"toolName":"%delegate_task"%'
      OR payload_json LIKE '%"toolName":"%send_to_user"%'
      OR payload_json LIKE '%sentMessage%')
  

--- 96 RepairStaleTitleRegeneration
UPDATE orchestration_v2_projection_threads
    SET payload_json = json_set(payload_json, '$.titleRegeneration', json('null'))
    WHERE json_valid(payload_json)
      AND json_type(payload_json, '$.titleRegeneration') = 'object'
      AND NOT EXISTS (
        SELECT 1 FROM orchestration_v2_effect_outbox AS job
        WHERE job.effect_type = 'thread-title.generate'
          AND job.thread_id = orchestration_v2_projection_threads.thread_id
          AND job.command_id =
            json_extract(orchestration_v2_projection_threads.payload_json, '$.titleRegeneration.requestId')
          AND job.status IN ('pending', 'running')
      )
  

--- 97 IssueTrackerBindings
CREATE TABLE IF NOT EXISTS issue_tracker_bindings (
      project_id TEXT PRIMARY KEY,
      tracker TEXT NOT NULL,
      scope TEXT NOT NULL,
      updated_at TEXT NOT NULL
    ) WITHOUT ROWID
  

--- 98 ActiveShellIndexIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_active_shell_idx
    ON orchestration_v2_projection_threads(
      updated_at,
      thread_id,
      project_id,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.relationshipToParent') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.parentThreadId') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.rootThreadId') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.sideChat') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledOverride') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledAt') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.pinnedAt') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.pinOrderKey') END,
      CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.snoozedUntil') END,
      CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END
    )
    WHERE deleted_at IS NULL AND archived_at IS NULL
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_provider_threads_pending_tasks_idx
    ON orchestration_v2_projection_provider_threads(thread_id)
    WHERE CASE WHEN json_valid(payload_json)
      THEN json_array_length(payload_json, '$.pendingBackgroundTasks') > 0
      ELSE 0 END
  

--- 99 BackgroundRecoveryIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_usage_limit_idx
    ON orchestration_v2_projection_turn_items(thread_id)
    WHERE type = 'error' AND status = 'failed'
      AND CASE WHEN json_valid(payload_json) THEN
        json_extract(payload_json, '$.failure.class') = 'usage_limit'
        ELSE 0 END
  

--- 100 TurnStartReadIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_messages_deferred_command_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
    WHERE role = 'user' AND json_valid(payload_json) AND trim(json_extract(payload_json, '$.text'), ' 	
                 　﻿') GLOB '/*'
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_subagents_routable_idx
    ON orchestration_v2_projection_subagents(thread_id, subagent_id)
    WHERE origin = 'provider_native' AND status = 'completed'
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_context_transfers_fork_idx
    ON orchestration_v2_projection_context_transfers(target_thread_id)
    WHERE type = 'fork'
  

--- 101 DelegatedTaskReadIndexes
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_runs_delegated_task_idx
    ON orchestration_v2_projection_runs(thread_id, json_extract(payload_json, '$.delegatedTaskId'))
    WHERE json_valid(payload_json) AND json_extract(payload_json, '$.delegatedTaskId') IS NOT NULL
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_messages_delegated_task_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
    WHERE role = 'user' AND json_valid(payload_json) AND (
  json_extract(payload_json, '$.notification.source.kind') = 'monitor'
  OR json_extract(payload_json, '$.delegatedCompletion') IS NOT NULL
)
  

--- 102 ThreadItemCounts
CREATE TABLE orchestration_v2_projection_thread_item_counts (
      thread_id TEXT PRIMARY KEY,
      item_count INTEGER NOT NULL
    ) WITHOUT ROWID
  
--;
INSERT INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count)
    SELECT counts.thread_id, SUM(counts.item_count)
    FROM orchestration_v2_projection_turn_item_counts counts
    WHERE counts.run_key = ''
      OR EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = counts.run_key)
    GROUP BY counts.thread_id
  
--;
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_runs_hidden_items_idx
    ON orchestration_v2_projection_runs(thread_id, status, run_id)
    WHERE status IN ('rolled_back', 'queued', 'cancelled')
  
--;
CREATE TRIGGER orchestration_v2_thread_item_counts_count_insert
    AFTER INSERT ON orchestration_v2_projection_turn_item_counts
    WHEN new.run_key = ''
      OR EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = new.run_key)
    BEGIN
      INSERT INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count)
      VALUES (new.thread_id, new.item_count)
      ON CONFLICT (thread_id) DO UPDATE SET item_count = item_count + excluded.item_count;
    END
  
--;
CREATE TRIGGER orchestration_v2_thread_item_counts_count_update
    AFTER UPDATE ON orchestration_v2_projection_turn_item_counts
    BEGIN
      UPDATE orchestration_v2_projection_thread_item_counts
      SET item_count = item_count - old.item_count
      WHERE thread_id = old.thread_id
        AND (old.run_key = ''
          OR EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = old.run_key));
      INSERT INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count)
      SELECT new.thread_id, new.item_count
      WHERE new.run_key = ''
        OR EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = new.run_key)
      ON CONFLICT (thread_id) DO UPDATE SET item_count = item_count + excluded.item_count;
      DELETE FROM orchestration_v2_projection_thread_item_counts
      WHERE thread_id = old.thread_id AND item_count <= 0;
    END
  
--;
CREATE TRIGGER orchestration_v2_thread_item_counts_count_delete
    AFTER DELETE ON orchestration_v2_projection_turn_item_counts
    WHEN old.run_key = ''
      OR EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = old.run_key)
    BEGIN
      UPDATE orchestration_v2_projection_thread_item_counts
      SET item_count = item_count - old.item_count
      WHERE thread_id = old.thread_id;
      DELETE FROM orchestration_v2_projection_thread_item_counts
      WHERE thread_id = old.thread_id AND item_count <= 0;
    END
  
--;
CREATE TRIGGER orchestration_v2_thread_item_counts_run_insert
    AFTER INSERT ON orchestration_v2_projection_runs
    BEGIN
      INSERT INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count)
      SELECT thread_id, COUNT(*)
      FROM orchestration_v2_projection_turn_items
      WHERE run_id = new.run_id
      GROUP BY thread_id
      ON CONFLICT (thread_id) DO UPDATE SET item_count = item_count + excluded.item_count;
    END
  
--;
CREATE TRIGGER orchestration_v2_thread_item_counts_run_delete
    AFTER DELETE ON orchestration_v2_projection_runs
    BEGIN
      UPDATE orchestration_v2_projection_thread_item_counts
      SET item_count = item_count - (
        SELECT COUNT(*)
        FROM orchestration_v2_projection_turn_items item
        WHERE item.run_id = old.run_id
          AND item.thread_id = orchestration_v2_projection_thread_item_counts.thread_id
      )
      WHERE thread_id IN (
        SELECT thread_id FROM orchestration_v2_projection_turn_items WHERE run_id = old.run_id
      );
      DELETE FROM orchestration_v2_projection_thread_item_counts
      WHERE item_count <= 0 AND thread_id IN (
        SELECT thread_id FROM orchestration_v2_projection_turn_items WHERE run_id = old.run_id
      );
    END
  

--- 103 IssueTrackerAdditionalScopes
ALTER TABLE issue_tracker_bindings ADD COLUMN additional_scopes TEXT NOT NULL DEFAULT '[]'
  

--- 104 ProjectionProjectsTrackedFolders
ALTER TABLE projection_projects
    ADD COLUMN tracked_folders_json TEXT NOT NULL DEFAULT '[]'
  

--- 105 TaskFolders
CREATE TABLE IF NOT EXISTS task_folders (
      root TEXT PRIMARY KEY,
      real_root TEXT NOT NULL,
      project_id TEXT NOT NULL,
      project_root TEXT NOT NULL,
      anchor TEXT NOT NULL,
      project_path TEXT NOT NULL,
      project_is_worktree INTEGER NOT NULL,
      repositories_json TEXT NOT NULL DEFAULT '[]',
      created_at TEXT NOT NULL
    )
  
--;
CREATE INDEX IF NOT EXISTS idx_task_folders_real_root ON task_folders (real_root)

--- 106 WorktreePathKeyIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_worktree_path_key_idx
    ON orchestration_v2_projection_threads(
      CASE WHEN json_valid(payload_json)
        THEN lower(rtrim(replace(trim(json_extract(payload_json, '$.worktreePath')), '\', '/'), '/'))
      END
    )
  

--- 107 DeferredSlashCommandIndex
DROP INDEX IF EXISTS orchestration_v2_projection_messages_deferred_command_idx
--;
CREATE INDEX orchestration_v2_projection_messages_deferred_command_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
    WHERE role = 'user' AND json_valid(payload_json) AND trim(json_extract(payload_json, '$.text'), ' 	
                 　﻿') GLOB '/*'
  

--- 108 AgentFeedback
CREATE TABLE agent_feedback (
    id TEXT PRIMARY KEY, thread_id TEXT, run_id TEXT, created_at TEXT NOT NULL,
    kind TEXT NOT NULL, subject TEXT NOT NULL, expected TEXT NOT NULL,
    actual TEXT NOT NULL, workaround TEXT NOT NULL,
    user_requested INTEGER NOT NULL DEFAULT 0, trace TEXT, source TEXT NOT NULL,
    sent INTEGER NOT NULL DEFAULT 0
  )
--;
CREATE INDEX agent_feedback_run_idx ON agent_feedback(run_id, user_requested)

--- 109 IssueTrackerAccounts
CREATE TABLE IF NOT EXISTS issue_tracker_accounts (
      tracker TEXT NOT NULL,
      account_id TEXT NOT NULL,
      created_at TEXT NOT NULL,
      PRIMARY KEY (tracker, account_id)
    ) WITHOUT ROWID
  
--;
ALTER TABLE issue_tracker_bindings ADD COLUMN account_id TEXT

--- 110 Workflows
CREATE TABLE workflow_runs (
      run_id TEXT PRIMARY KEY,
      workflow TEXT NOT NULL,
      version INTEGER NOT NULL,
      engine_tag TEXT NOT NULL,
      idempotency_key TEXT NOT NULL,
      title TEXT NOT NULL,
      status TEXT NOT NULL,
      detail TEXT,
      result_json TEXT,
      pauses INTEGER NOT NULL DEFAULT 0,
      started_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      ended_at TEXT,
      -- What a run was started with, for the cleanup of a cancelled run whose body is gone.
      input_json TEXT,
      -- The run that invoked this one and the wait it sits in, so it hears how this one ended.
      parent_run_id TEXT,
      parent_wait TEXT,
      -- A run its agent gave up on waits for a person: resuming starts the agent's whole job again.
      held INTEGER NOT NULL DEFAULT 0,
      -- When an ended run's engine journal was deleted; the run's own rows stay.
      engine_pruned_at TEXT
    )
  
--;
CREATE INDEX workflow_runs_status ON workflow_runs (status, updated_at)
--;
CREATE INDEX workflow_runs_parent ON workflow_runs (parent_run_id)
--;
CREATE UNIQUE INDEX workflow_runs_key ON workflow_runs (workflow, idempotency_key)
--;
CREATE INDEX workflow_runs_unpruned ON workflow_runs (ended_at)
    WHERE ended_at IS NOT NULL AND engine_pruned_at IS NULL
  
--;
CREATE TABLE workflow_steps (
      run_id TEXT NOT NULL,
      name TEXT NOT NULL,
      kind TEXT NOT NULL,
      status TEXT NOT NULL,
      attempts INTEGER NOT NULL DEFAULT 0,
      detail TEXT,
      thread_id TEXT,
      started_at TEXT NOT NULL,
      ended_at TEXT,
      -- The linked environment an agent step's thread is in; null for this one.
      environment_id TEXT,
      -- What a step produced, for a person reading the run. The engine keeps its own copy to replay.
      result_json TEXT,
      -- An agent that returns data also says something at the end; a person reads that first.
      said TEXT,
      -- The agent step's own turn, so cancelling its run stops that turn and not the whole thread.
      turn_id TEXT,
      PRIMARY KEY (run_id, name)
    )
  
--;
CREATE TABLE workflow_waits (
      run_id TEXT NOT NULL,
      name TEXT NOT NULL,
      workflow TEXT NOT NULL,
      token TEXT NOT NULL,
      key TEXT,
      schema_json TEXT NOT NULL,
      request_json TEXT,
      deadline TEXT,
      opened_at TEXT NOT NULL,
      signalled_at TEXT,
      -- What the engine itself looks at to end this wait, such as a pull request's checks.
      watch_json TEXT,
      -- What a wait was woken with, kept until the run is past it, so a wake lost to a crash is redone.
      woke_json TEXT,
      PRIMARY KEY (run_id, name)
    )
  
--;
CREATE INDEX workflow_waits_key ON workflow_waits (workflow, key)
--;
CREATE TABLE workflow_mail (
      signal_id TEXT PRIMARY KEY,
      address TEXT NOT NULL,
      value_json TEXT NOT NULL,
      expires_at TEXT NOT NULL
    )
  
--;
CREATE INDEX workflow_mail_address ON workflow_mail (address)
--;
CREATE TABLE workflow_marks (
      run_id TEXT NOT NULL,
      name TEXT NOT NULL,
      count INTEGER NOT NULL,
      PRIMARY KEY (run_id, name)
    )
  
--;
CREATE TABLE workflow_signals (
      signal_id TEXT PRIMARY KEY,
      kept_until TEXT NOT NULL
    )
  
--;
CREATE TABLE workflow_triggers (
      trigger_id TEXT PRIMARY KEY,
      next_at TEXT NOT NULL
    )
  
--;
CREATE TABLE workflow_hooks (
      hook_id TEXT PRIMARY KEY,
      token TEXT NOT NULL
    )
  
--;
CREATE TABLE workflow_store (
      key TEXT PRIMARY KEY,
      value_json TEXT NOT NULL,
      updated_at TEXT NOT NULL
    )
  
--;
CREATE TABLE workflow_run_references (
      run_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      key TEXT NOT NULL,
      address_json TEXT NOT NULL,
      title TEXT NOT NULL,
      url TEXT,
      state TEXT,
      steps_json TEXT NOT NULL,
      origin TEXT NOT NULL,
      noted_at TEXT NOT NULL,
      PRIMARY KEY (run_id, kind, key)
    )
  

--- 111 SupersededRunAttemptIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_run_attempts_superseded_idx
    ON orchestration_v2_projection_run_attempts(thread_id, run_id, root_node_id)
    WHERE status = 'superseded'
  

--- 112 LayoutCommandApprovals
CREATE TABLE IF NOT EXISTS layout_command_approvals (
      project_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      command_hash TEXT NOT NULL,
      approved_at TEXT NOT NULL,
      PRIMARY KEY (project_id, kind)
    )
  

--- 113 WorkflowSkippedRuns
CREATE INDEX IF NOT EXISTS workflow_runs_skipped
    ON workflow_runs (workflow, started_at)
    WHERE status = 'skipped' AND parent_run_id IS NULL
  
--;
UPDATE workflow_runs SET input_json = NULL
    WHERE status = 'skipped' AND parent_run_id IS NULL AND input_json IS NOT NULL
  

--- 114 WorkflowRunIndexes
DROP INDEX IF EXISTS workflow_runs_status
--;
CREATE INDEX IF NOT EXISTS workflow_runs_status_started ON workflow_runs (status, started_at)
  
--;
CREATE INDEX IF NOT EXISTS workflow_runs_listed ON workflow_runs (started_at)
    WHERE NOT (status = 'skipped' AND parent_run_id IS NULL)
  
--;
CREATE INDEX IF NOT EXISTS workflow_runs_unfinished ON workflow_runs (workflow, version)
    WHERE ended_at IS NULL
  

--- 115 WorkflowRunTags
ALTER TABLE workflow_runs ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]'

--- 116 ForkHistoryMembership
ALTER TABLE orchestration_v2_projection_threads ADD COLUMN fork_run_ids_json TEXT

--- 117 WorkflowMailSender
ALTER TABLE workflow_mail ADD COLUMN sender_json TEXT

--- 118 WorkflowPools
CREATE TABLE workflow_pool_places (
      seq INTEGER PRIMARY KEY AUTOINCREMENT,
      pool TEXT NOT NULL,
      size INTEGER NOT NULL,
      run_id TEXT NOT NULL,
      name TEXT NOT NULL,
      state TEXT NOT NULL,
      UNIQUE (run_id, name)
    )
  
--;
CREATE INDEX workflow_pool_places_pool ON workflow_pool_places (pool, state, seq)

--- 119 WorkflowRunSubject
ALTER TABLE workflow_runs ADD COLUMN subject_kind TEXT
--;
ALTER TABLE workflow_runs ADD COLUMN subject_key TEXT
--;
ALTER TABLE workflow_runs ADD COLUMN subject_url TEXT
--;
ALTER TABLE workflow_runs ADD COLUMN subject_json TEXT
--;
CREATE INDEX IF NOT EXISTS workflow_runs_subject ON workflow_runs (subject_key)
    WHERE subject_key IS NOT NULL
  
--;
CREATE INDEX IF NOT EXISTS workflow_runs_subject_url ON workflow_runs (subject_url)
    WHERE subject_url IS NOT NULL
  

--- 120 PeerLinkReachabilityErrors
UPDATE peer_environment_links SET last_error = NULL
    WHERE last_error LIKE '% did not answer%'
      OR last_error LIKE 'Transport error (%'
      OR last_error LIKE 'Transport: %'
      OR last_error LIKE 'Operation timed out after %'
  

--- 121 AgentFeedbackErrorCode
ALTER TABLE agent_feedback ADD COLUMN error_code TEXT
--;
CREATE INDEX agent_feedback_problem_idx ON agent_feedback(subject, created_at)

--- 122 WorkflowOpenedRunReceipts
CREATE TABLE workflow_opened_run_receipts (
      workflow TEXT NOT NULL,
      idempotency_key TEXT NOT NULL,
      PRIMARY KEY (workflow, idempotency_key)
    ) WITHOUT ROWID
  

--- 123 WorkflowRunTagIndex
CREATE INDEX IF NOT EXISTS workflow_runs_status_tags
    ON workflow_runs (status, started_at, tags_json)
  

--- 124 PullRequestThreadIndex
CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_pull_requests_idx
    ON orchestration_v2_projection_threads(updated_at, thread_id, archived_at)
    WHERE deleted_at IS NULL
      AND (CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END) IS NOT NULL
  

--- 125 WorkflowRunReferenceLookup
CREATE INDEX IF NOT EXISTS workflow_run_references_key ON workflow_run_references (key)
  
--;
CREATE INDEX IF NOT EXISTS workflow_run_references_url ON workflow_run_references (url)
    WHERE url IS NOT NULL
  

--- 126 ScheduledTaskPendingOutcome
ALTER TABLE scheduled_tasks ADD COLUMN pending_outcome_thread_id TEXT
--;
ALTER TABLE scheduled_tasks ADD COLUMN pending_outcome_message_id TEXT

--- 127 ScheduledRunPromptIndex
CREATE INDEX orchestration_v2_projection_runs_scheduled_prompt_idx
    ON orchestration_v2_projection_runs(thread_id, json_extract(payload_json, '$.userMessageId'), ordinal)
    WHERE json_valid(payload_json)
      AND json_extract(payload_json, '$.userMessageId') GLOB 'scheduled-task-message:*'
  

--- 128 RunRestartContinuationIndex
CREATE INDEX orchestration_v2_projection_runs_restart_continuation_idx
    ON orchestration_v2_projection_runs(
      thread_id, json_extract(payload_json, '$.restartContinuationOfRunId'), ordinal
    )
    WHERE json_valid(payload_json)
      AND json_extract(payload_json, '$.restartContinuationOfRunId') IS NOT NULL
  

--- 129 PendingSettleScripts
CREATE TABLE pending_settle_scripts (
      thread_id TEXT PRIMARY KEY,
      settled_at TEXT NOT NULL
    )
  

--- 130 CleanMessageSearchIndex
DROP TRIGGER IF EXISTS orchestration_v2_message_search_insert
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_update
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_delete
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_exclude
--;
DROP TRIGGER IF EXISTS orchestration_v2_message_search_thread_include
--;
CREATE TRIGGER orchestration_v2_message_search_insert
      AFTER INSERT ON orchestration_v2_projection_messages
      WHEN 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


      BEGIN
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
        WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_update
      AFTER UPDATE ON orchestration_v2_projection_messages
      WHEN (old.streaming = 0 OR new.streaming = 0)
        AND (
          old.streaming IS NOT new.streaming
          OR old.role IS NOT new.role
          OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
          OR replace(replace(COALESCE(old.search_text, json_extract(old.payload_json, '$.text')), '’', ''''), '‘', '''') IS NOT replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
          OR json_extract(old.payload_json, '$.createdBy')
            IS NOT json_extract(new.payload_json, '$.createdBy')
        )
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, replace(replace(COALESCE(new.search_text, json_extract(new.payload_json, '$.text')), '’', ''''), '‘', '''')
        WHERE 
  
  new.streaming = 0
  AND json_valid(new.payload_json)
  AND (
    new.role = 'assistant'
    OR (
      new.role = 'user'
      AND COALESCE(json_extract(new.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = new.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(new.payload_json) THEN NULL
    WHEN substr(json_extract(new.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(new.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(new.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(new.payload_json, '$.text') IS NOT NULL;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_delete
      AFTER DELETE ON orchestration_v2_projection_messages
      WHEN old.streaming = 0
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_exclude
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN NOT (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
      END
    
--;
CREATE TRIGGER orchestration_v2_message_search_thread_include
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN (
  old.deleted_at IS NOT NULL
  OR old.archived_at IS NOT NULL
  OR (
    json_valid(old.payload_json) IS 1
    AND (
      json_extract(old.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(old.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(old.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(old.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(old.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
        AND NOT (
  new.deleted_at IS NOT NULL
  OR new.archived_at IS NOT NULL
  OR (
    json_valid(new.payload_json) IS 1
    AND (
      json_extract(new.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(new.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(new.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(new.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(new.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, replace(replace(COALESCE(messages.search_text, json_extract(messages.payload_json, '$.text')), '’', ''''), '‘', '''')
        FROM orchestration_v2_projection_messages AS messages
        WHERE messages.thread_id = new.thread_id
          AND 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
      END
    
--;
SAVEPOINT effect_sql_1
--;
INSERT INTO orchestration_v2_message_search (orchestration_v2_message_search)
        VALUES ('delete-all')
      
--;
INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, replace(replace(COALESCE(messages.search_text, json_extract(messages.payload_json, '$.text')), '’', ''''), '‘', '''')
        FROM orchestration_v2_projection_messages AS messages
        WHERE 
  
  messages.streaming = 0
  AND json_valid(messages.payload_json)
  AND (
    messages.role = 'assistant'
    OR (
      messages.role = 'user'
      AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = messages.thread_id
      AND (
  excluded_threads.deleted_at IS NOT NULL
  OR excluded_threads.archived_at IS NOT NULL
  OR (
    json_valid(excluded_threads.payload_json) IS 1
    AND (
      json_extract(excluded_threads.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract(excluded_threads.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract(excluded_threads.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type(excluded_threads.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract(excluded_threads.payload_json, '$.handoff.state') IS 'departed'
    )
  )
)
  )

  AND 
  CASE
    WHEN NOT json_valid(messages.payload_json) THEN NULL
    WHEN substr(json_extract(messages.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract(messages.payload_json, '$.text'), 12), '	
                  　﻿')
    ELSE json_extract(messages.payload_json, '$.text')
  END COLLATE BINARY <> '[User attached one or more files without additional text. Respond using the conversation context and the attached files.]'


          AND json_extract(messages.payload_json, '$.text') IS NOT NULL
      

--- 131 WorkflowRunResultPreviews
CREATE TABLE workflow_run_result_previews (
      run_id TEXT PRIMARY KEY NOT NULL REFERENCES workflow_runs(run_id) ON DELETE CASCADE,
      preview_json TEXT NOT NULL
    ) WITHOUT ROWID
  

--- 132 DropCommandReceiptSequenceIndex
DROP INDEX IF EXISTS idx_orch_command_receipts_sequence

--- 133 StripStoredToolOutputImageBytes


--- 134 RefreshLinkLabelSearchText


--- 135 ScheduledTaskGateScript
ALTER TABLE scheduled_tasks ADD COLUMN gate_script TEXT
