//! The sentences the contract's error classes build themselves (`get message()`): the wire carries
//! only the fields, so a client has to put the words together again.

use serde_json::Value;

/// The sentence of a tagged error whose class computes one. `None` for the rest, which carry
/// their own `message`, as does an error whose server already worded it.
pub fn computed(error: &Value) -> Option<String> {
    if error["message"].is_string() {
        return None;
    }
    let tag = error["_tag"].as_str()?;
    let reason = error["reason"].as_str().unwrap_or_default();
    let has = |name: &str| !error[name].is_null();
    let template = match tag {
        // The class says no more than one of its fields does.
        "ProviderSetupError"
        | "ProviderMcpSignInError"
        | "UsageLimitSourceError"
        | "TextGeneratorError"
        | "SourceControlSignInError"
        | "TaskFolderError"
        | "WorkspaceFoldersError" => "{detail}",
        "DeviceSimlockIdentityError"
        | "DeviceEasAccountError"
        | "DeviceToolUnavailableError"
        | "DatabaseReclaimError" => "{reason}",

        "AgentSessionImportProjectNotFoundError" => "Project '{projectId}' does not exist.",
        "AgentSessionImportProjectChangedError" => {
            "Project '{projectId}' changed directories. Scan for projects again before importing history."
        }
        "AgentSessionScanError" => "Failed to scan agent sessions during {operation}.",
        "AgentFeedbackRequestError" => match reason {
            "load_failed" => "Could not load the feedback report.",
            "not_found" => "This feedback report no longer exists.",
            "already_answered" => "This feedback report was already answered.",
            "feedback_off" => "Agent feedback is off, so this report was not sent.",
            _ => "Could not record your answer.",
        },

        "AttachmentUploadSigningKeyError" => "Failed to load the attachment upload signing key.",
        "AssetWorkspaceContextNotFoundError" => "Workspace context was not found.",
        "AssetWorkspaceContextResolutionError" => "Failed to resolve workspace context.",
        "AssetWorkspaceRootNormalizationError" => "Failed to normalize the workspace root.",
        "AssetWorkspacePathValidationError" => {
            "Workspace file path must be relative to the project root."
        }
        "AssetPreviewTypeValidationError" => match resource(error) {
            "media-file" | "draft-workspace-file" => {
                "Only images, videos, audio, HTML, and PDF files can be previewed."
            }
            _ => "Only browser documents and images can be previewed.",
        },
        "AssetWorkspaceAssetInspectionError" => match resource(error) {
            "media-file" => "Failed to inspect the media file.",
            _ => "Failed to inspect the workspace asset.",
        },
        "AssetWorkspaceAssetNotFoundError" => match resource(error) {
            "media-file" => "Media file was not found.",
            "tool-output-image" => "Tool output image was not found.",
            _ => "Workspace asset was not found.",
        },
        "AssetWorkspaceResolutionError" => "Failed to resolve workspace.",
        "AssetAttachmentNotFoundError" => "Attachment was not found.",
        "AssetProjectFaviconResolutionError" => "Failed to resolve project favicon.",
        "AssetProjectFaviconInspectionError" => "Failed to inspect the project favicon.",
        "AssetProjectFaviconNotFoundError" => "Project favicon was not found.",
        "AssetSigningKeyLoadError" => "Failed to load the asset signing key.",
        "AssetGitHubMediaUrlValidationError" => {
            "Only media a source control host keeps behind a credential can be fetched with one."
        }

        "DeviceHostUnavailableError" if has("hostLabel") => "{hostLabel} is unavailable: {reason}",
        "DeviceHostUnavailableError" => "Device host {hostId} is unavailable: {reason}",
        "DevicePlatformUnavailableError" => {
            "{platform} devices are unavailable on host {hostId}: {reason}"
        }
        "DeviceNotFoundError" => "Device {deviceId} was not found on host {hostId}.",
        "DeviceBootError" => return Some(device_boot(error, reason)),
        "DeviceOperationError" => match reason {
            "command_failed" if has("exitCode") => {
                "Device {operation} failed: The device command failed (exit code {exitCode})."
            }
            "command_failed" => "Device {operation} failed: The device command failed.",
            "request_failed" => {
                "Device {operation} failed: Could not communicate with device support. Try refreshing devices."
            }
            "invalid_payload" => {
                "Device {operation} failed: The device request could not be encoded."
            }
            "settings_failed" => {
                "Device {operation} failed: Could not read or save device settings."
            }
            "package_manager_missing" => {
                "Device {operation} failed: Device support needs npm, which is not on the T3 server's PATH. Install npm (it comes with Node.js from nodejs.org), restart T3 Code, then retry."
            }
            _ => "Device {operation} failed: The device hub could not complete the request.",
        },
        "DeviceActionUnavailableError" => match reason {
            "helper_missing" => {
                "Device {operation} requires a helper missing from this install. Set up device support again."
            }
            _ => "Device {operation} is not supported on {platform}.",
        },

        "ExternalLauncherUnknownEditorError" => "Unknown editor: {editor}",
        "ExternalLauncherUnsupportedEditorError" => "Unsupported editor: {editor}",
        "ExternalLauncherCommandNotFoundError" => "Editor command not found: {command}",
        "ExternalLauncherUnsupportedTargetError" => {
            "{editor} cannot open a path containing line breaks or double quotes"
        }
        "ExternalLauncherRevealTargetMissingError" => "No file or folder exists at {target}",
        "ExternalLauncherBrowserSpawnError" => {
            "Failed to launch browser target '{target}' with '{command} {args}'"
        }
        "ExternalLauncherEditorSpawnError" => {
            "Failed to launch '{target}' in {editor} with '{command} {args}'"
        }

        "GitCommandError" if has("reason") => {
            "Git command failed in {operation} ({cwd}): {detail} ({reason})"
        }
        "GitCommandError" => "Git command failed in {operation} ({cwd}): {detail}",
        "TextGenerationError" => "Text generation failed in {operation}: {detail}",
        "GitManagerError" => "Git manager failed in {operation}: {detail}",
        "GitPullRequestMaterializationError" => {
            "Failed to materialize pull request #{pullRequestNumber} branch {headBranch} as {localBranch}."
        }
        "GuestShareCreateError" => match reason {
            "disabled" => "Guest links are off. Turn them on in Settings > Labs.",
            "connect_unavailable" => "Guest links need a running T3 Connect tunnel.",
            "thread_unavailable" => "This thread cannot be shared.",
            "read_failed" => "Failed to read the shared thread.",
            _ => "The guest link changed while it was being created.",
        },

        "IssueUnavailableError" => match reason {
            "tool-missing" => "The tool this tracker is read through is not installed or set up.",
            "unauthenticated" => "This tracker has no working credentials.",
            _ => "Issues cannot be browsed for this project yet.",
        },
        "IssueOperationError" => "Issue operation {operation} failed: {detail}",
        "IssueTrackerConnectionError" => "{tracker} connection failed: {detail}",
        "PullRequestUnavailableError" => match reason {
            "cli-missing" | "cli-unauthenticated" if has("requirement") => "{requirement}",
            "cli-missing" => "The tool this host is read through is not installed or set up.",
            "cli-unauthenticated" => "This host has no working credentials.",
            "provider-unsupported" => {
                "Change requests cannot be browsed for this project's host yet."
            }
            _ if has("host") => {
                "No project in T3 Code is on {host}. Add any {host} project to read its change requests."
            }
            _ if has("repository") => {
                "{repository} is not a project in T3 Code. Add it as a project to read its change requests."
            }
            _ => {
                "This repository is not a project in T3 Code. Add it as a project to read its change requests."
            }
        },
        "PullRequestOperationError" => "Pull request operation {operation} failed: {detail}",
        "SourceControlProviderError" => {
            "Source control provider {provider} failed in {operation}: {detail}"
        }
        "SourceControlRepositoryError" => {
            "Source control repository operation {operation} failed for {provider}: {detail}"
        }

        "KeybindingsConfigParseError" => {
            "Unable to parse keybindings config at {configPath}: {detail}"
        }
        "ServerSettingsError" => return Some(server_settings(error)),
        "SettingsSecretUnresolvedError" => {
            "Could not read the credential from the secret provider \"{provider}\". Unlock or fix it in Settings, then try again."
        }
        "SecretRequestError" => match reason {
            "load_failed" => "Could not load the secret request.",
            "not_found" => "This secret request no longer exists.",
            "already_answered" => "This secret request was already answered.",
            "fields_mismatch" => {
                "This request asks for different values. Update the app and try again."
            }
            "agent_stopped" => "The agent that asked has stopped, so this secret can't be used.",
            "store_failed" => "Could not store the secret.",
            "reference_unreadable" if has("provider") => {
                "Could not read the secret from the secret provider \"{provider}\". Unlock it and try again, or enter the value."
            }
            "reference_unreadable" => "Could not read the secret from the secret provider.",
            "record_failed" => "Saved the secret, but could not update the request.",
            "invalid_ref" => "That secretRef is not valid.",
            _ => "Could not read the secret.",
        },
        "McpAppRequestError" => match reason {
            "not-an-app" => "This tool call has no MCP app.",
            "provider-unsupported" => "This thread's provider cannot run MCP app requests.",
            "session-stopped" => {
                "The app's thread is not running. Send a message in the thread that created it to use the app again."
            }
            "tool-not-callable" => "This app cannot call that tool.",
            "unsupported-content" => "Only text and structured content are supported.",
            _ => "The app's MCP server request failed.",
        },

        "OrchestrationV2CheckpointUnavailableError" => {
            "Rollback target {target} is unavailable for thread {threadId}."
        }
        "OrchestrationV2StopWorkflowError" => match reason {
            "not-running" => "This workflow is no longer running.",
            "unsupported" => "This provider cannot stop a workflow.",
            "unavailable" => "This workflow has no live provider task.",
            _ => "Failed to stop the workflow.",
        },
        "OrchestrationV2ForceStopThreadError" => match reason {
            "superseded" => "A new turn started, so nothing was force stopped.",
            _ => "Failed to force stop the agent.",
        },
        "OrchestrationV2GetNativeChildWorkError" => "Failed to read the subagent's work.",
        "OrchestrationV2SearchThreadError" => "Could not search this thread. Please retry.",
        "OrchestrationWorkflowFileError" => match reason {
            "invalid-path" => "Workflow files must be absolute paths with the expected extension.",
            "root-unavailable" => "Workflow file root unavailable.",
            "not-found" => "Workflow file not found.",
            "outside-root" => "Path is outside the workflow files root.",
            "wrong-extension" => "Resolved file has the wrong extension.",
            "not-regular-file" => "Workflow file is not a regular file.",
            "changed-during-read" => "Workflow file changed between resolution and open.",
            _ => "Workflow file read failed.",
        },
        "OrchestrationGetWorkflowScriptError" => match reason {
            "invalid-path" => "Workflow scripts must be absolute .js paths.",
            "root-unavailable" => "Script root unavailable.",
            "not-found" => "Script not found.",
            "outside-root" => "Script path is outside the workflow scripts root.",
            "not-js" => "Resolved script is not a .js file.",
            "not-regular-file" => "Script is not a regular file.",
            "changed-during-read" => "Script changed between resolution and open.",
            _ => "Script read failed.",
        },
        // The thread error carries its own message as well.
        "PeerLinkRequestError" => match reason {
            "load_failed" => "Could not load the link request.",
            "not_found" => "This link request no longer exists.",
            "already_answered" => "This link request was already answered.",
            _ => "Could not update the link request.",
        },

        "PreviewStopLocalServerError" => match reason {
            "not-found" => "This server is no longer running.",
            "shared-group" => {
                "This server shares a process group with T3 Code, an agent, or a terminal shell, so it can't be stopped on its own."
            }
            "unsupported" => "Stopping servers is not supported on this environment's platform.",
            _ => "The server's processes could not be signaled.",
        },
        "PreviewSessionLookupError" => "Unknown preview session: thread={threadId}, tab={tabId}",
        "PreviewControlRequiredError" => {
            "Take control of the server browser and use its viewer controls."
        }
        "PreviewClearProfileError" => {
            "The environment could not delete this browser profile's data."
        }

        "ProviderUploadFeedbackError" => "Failed to upload feedback for thread {threadId}.",
        "ServerPrepareTriageError" => "Could not write the triage session files.",
        "ServerProviderUpdateError" => "Provider update failed for {provider}: {reason}",
        "ServerNpmReleaseError" => "Could not check the configured npm registry: {reason}",
        "ServerSelfUpdateError" => "Server update failed: {reason}",
        "UsageReadError" => "Usage read failed ({reason}): {detail}",

        "TerminalCwdNotFoundError" => {
            "Terminal folder does not exist: {cwd}. Restore the folder at this path before retrying."
        }
        "TerminalCwdNotDirectoryError" => "Terminal cwd is not a directory: {cwd}",
        "TerminalCwdStatError" => "Failed to access terminal cwd: {cwd}",
        "TerminalHistoryError" => {
            "Failed to {operation} terminal history for thread: {threadId}, terminal: {terminalId}"
        }
        "TerminalSessionLookupError" => {
            "Unknown terminal thread: {threadId}, terminal: {terminalId}"
        }
        "TerminalProviderInstanceNotFoundError" => {
            "Provider instance is not available: {providerInstanceId}"
        }
        "TerminalProviderEnvironmentError" => {
            "Could not prepare the terminal environment for provider instance: {providerInstanceId}"
        }
        "TerminalNotRunningError" => {
            "Terminal is not running for thread: {threadId}, terminal: {terminalId}"
        }
        "TerminalWriteError" => {
            "Failed to write to terminal for thread: {threadId}, terminal: {terminalId}, PID: {terminalPid}"
        }
        "TerminalResizeError" => {
            "Failed to resize terminal for thread: {threadId}, terminal: {terminalId}, PID: {terminalPid} to {cols}x{rows}"
        }

        "VcsProcessSpawnError" => "VCS process failed to spawn in {operation}: {command} ({cwd})",
        "VcsProcessExitError" => {
            "VCS process failed in {operation}: {command} ({cwd}) exited with {exitCode} - {detail}"
        }
        "VcsProcessTimeoutError" => {
            "VCS process timed out in {operation}: {command} ({cwd}) after {timeoutMs}ms"
        }
        "VcsProcessStdinWriteError" => {
            "VCS process failed to write {stdinBytes} bytes to stdin in {operation}: {command} ({cwd})"
        }
        "VcsProcessOutputReadError" => {
            "VCS process failed to read {stream} in {operation}: {command} ({cwd})"
        }
        "VcsProcessOutputLimitError" => {
            "VCS process {stream} produced {observedBytes} bytes in {operation}: {command} ({cwd}), exceeding the {maxBytes} byte limit"
        }
        "VcsProcessMissingExitCodeError" => {
            "VCS process completed without an exit code in {operation}: {command} ({cwd})"
        }
        "VcsRepositoryDetectionError" => {
            "VCS repository detection failed in {operation}: {cwd} - {detail}"
        }
        "VcsUnsupportedOperationError" => {
            "VCS operation is unsupported for {kind} in {operation}: {detail}"
        }
        "VcsCheckpointStorageError" => "Could not {stage} checkpoint objects.",

        "OpenRouterSignInError" => match reason {
            "expired" => "This OpenRouter sign-in expired. Sign in again.",
            "rejected" => "OpenRouter didn’t accept this sign-in. Sign in again.",
            _ => "Couldn’t reach OpenRouter. Try again.",
        },
        _ => return None,
    };
    Some(fill(template, error))
}

fn resource(error: &Value) -> &str {
    error["resource"]["_tag"].as_str().unwrap_or_default()
}

/// `{name}` becomes the field's value; an array's items are joined with spaces.
fn fill(template: &str, error: &Value) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        let (name, tail) = after.split_once('}').unwrap_or((after, ""));
        out.push_str(before);
        match &error[name] {
            Value::String(text) => out.push_str(text),
            Value::Array(items) => {
                let words: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                out.push_str(&words.join(" "));
            }
            Value::Null => {}
            other => out.push_str(&other.to_string()),
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn device_boot(error: &Value, reason: &str) -> String {
    let why = match reason {
        "disk_space" => "There is not enough free disk space on its device host.",
        "timeout" => "The device did not become ready in time.",
        _ => "The simulator or emulator could not start.",
    };
    let summary = fill(&format!("Device {{deviceId}} failed to boot: {why}"), error);
    match error["diagnostics"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        Some(diagnostics) => format!("{summary}\n\n{diagnostics}"),
        None => format!(
            "{summary} The device host sent no details. Try again or open another device; if it keeps failing, check the device on that host."
        ),
    }
}

fn server_settings(error: &Value) -> String {
    let field = |name: &str| error[name].as_str();
    match field("operation") {
        Some("write-managed-setting") => {
            let setting = field("managedSetting").unwrap_or("This setting");
            let manager = field("managedBy").unwrap_or("your organization");
            format!("{setting} is managed by {manager} and cannot be changed.")
        }
        Some("use-disallowed-provider") => {
            let provider = field("providerLabel")
                .or_else(|| field("providerInstanceId"))
                .unwrap_or("this");
            let whose = field("managedBy")
                .map_or("Your organization".to_owned(), |name| format!("{name}'s"));
            format!("{whose} policy does not allow the {provider} provider.")
        }
        _ => {
            let mut text = fill("Server settings {operation} failed", error);
            if let Some(provider) = field("providerInstanceId") {
                text.push_str(&format!(" for provider {provider}"));
            }
            if let Some(variable) = field("environmentVariable") {
                text.push_str(&format!(" and environment variable {variable}"));
            }
            text.push_str(&fill(" at {settingsPath}.", error));
            text
        }
    }
}
