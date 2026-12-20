//! Chat Completions wire (fork addition): request building and streaming
//! dispatch for `WireApi::Chat` providers, adapted from PR #12234.

use codex_api::ApiError;
use codex_api::ChatCompletionsClient as ApiChatCompletionsClient;
use codex_api::ChatCompletionsOptions as ApiChatCompletionsOptions;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_otel::SessionTelemetry;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_response_debug_context::extract_response_debug_context;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_rollout_trace::InferenceTraceContext;
use codex_tools::create_tools_json_for_chat_completions;
use serde_json::json;
use std::sync::Arc;
use tracing::debug;

use super::content_items_to_text;
use super::preempted_tool_call_result;
use crate::client::AuthRequestTelemetryContext;
use crate::client::CHAT_COMPLETIONS_ENDPOINT;
use crate::client::ClientRouting;
use crate::client::ModelClientSession;
use crate::client::OpenedModelResponse;
use crate::client::PendingUnauthorizedRetry;
use crate::client::RequestRouteTelemetry;
use crate::client::handle_unauthorized;
use crate::client_common::Prompt;
use crate::responses_metadata::CodexResponsesMetadata;

impl ModelClientSession {
    #[allow(clippy::too_many_arguments)]
    /// Streams a turn via the Chat Completions API.
    ///
    /// Fork addition: upstream codex removed this wire; this is the PR #12234
    /// blueprint adapted to the current client surface so chat-only providers
    /// work in-process without an external translation layer.
    pub(crate) async fn stream_chat_completions(
        &self,
        prompt: &Arc<Prompt>,
        effort: Option<ReasoningEffortConfig>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
        inference_trace: &InferenceTraceContext,
    ) -> Result<OpenedModelResponse> {
        let auth_manager = self.client.state.provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut provider_auth_recovery_attempted = false;
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            let client_setup = self
                .client
                .current_client_setup(ClientRouting::Workspace)
                .await?;
            let transport = client_setup.http_transport(CHAT_COMPLETIONS_ENDPOINT)?;
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            )
            .map_err(|error| self.client.state.provider.map_api_error(error))?;
            let (request_telemetry, sse_telemetry) = Self::build_streaming_telemetry(
                session_telemetry,
                request_auth_context,
                RequestRouteTelemetry::for_endpoint(CHAT_COMPLETIONS_ENDPOINT),
                self.client.state.auth_env_telemetry.clone(),
            );
            let executor = crate::client::ResponsesHttpExecutor::new(&self.client);
            let compression = executor.responses_request_compression(client_setup.auth.as_ref());
            let responses_options = executor
                .build_responses_options(
                    &self.turn_state.token,
                    responses_metadata,
                    compression,
                    /*use_responses_lite*/ false,
                )
                .await;
            let mut options = ApiChatCompletionsOptions {
                session_id: responses_options.session_id,
                thread_id: responses_options.thread_id,
                session_source: responses_options.session_source,
                extra_headers: responses_options.extra_headers,
                compression: responses_options.compression,
            };

            let request = self.build_chat_request(prompt.as_ref(), model_info, effort.clone())?;
            let client = ApiChatCompletionsClient::new(
                transport,
                client_setup.api_provider,
                client_setup.api_auth,
            )
            .with_telemetry(Some(request_telemetry), Some(sse_telemetry));
            let inference_trace_attempt = inference_trace.start_attempt();
            inference_trace_attempt.add_request_headers(&mut options.extra_headers);
            let request_body = serde_json::to_vec(&request).map_err(CodexErr::from)?;
            inference_trace_attempt.record_started(
                request_body,
                Arc::clone(prompt),
                /*stripped_tool_output_ids*/ Vec::new(),
                || Ok(None),
            );

            let interceptors = crate::model_request::prepare(
                &self.client.request_contributors,
                &self.client.state.thread_id.to_string(),
                &model_info.slug,
                codex_extension_api::ModelRequestKind::Generation,
                &mut None,
            );
            match client.stream_request(request, options).await {
                Ok(stream) => {
                    let opened = OpenedModelResponse {
                        stream,
                        telemetry: session_telemetry.clone(),
                        trace: inference_trace_attempt,
                        client: std::sync::Arc::clone(&self.client.state),
                        interceptors,
                        continuation: None,
                        http_completed: None,
                        // The handle only means something paired with this wire's
                        // own reconciler (ADR-0013); `deliver` assembles the seam.
                        preempt_reconciler: Some(reconcile_preempted),
                        wait_for_output: false,
                    };
                    return Ok(opened);
                }
                Err(ApiError::Transport(unauthorized_transport))
                    if self
                        .client
                        .state
                        .provider
                        .is_recoverable_auth_error(&unauthorized_transport) =>
                {
                    let response_debug_context =
                        extract_response_debug_context(&unauthorized_transport);
                    inference_trace_attempt.record_failed(
                        &unauthorized_transport,
                        response_debug_context.request_id.as_deref(),
                        /*output_items*/ &[],
                    );
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &mut provider_auth_recovery_attempted,
                            session_telemetry,
                            &self.client.state.provider,
                            self.client.event_sender.as_ref(),
                            responses_metadata.turn_id.as_deref(),
                        )
                        .await?,
                    );
                    continue;
                }
                Err(err) => {
                    let response_debug_context =
                        extract_response_debug_context_from_api_error(&err);
                    let err = self.client.state.provider.map_api_error(err);
                    inference_trace_attempt.record_failed(
                        &err,
                        response_debug_context.request_id.as_deref(),
                        /*output_items*/ &[],
                    );
                    return Err(err);
                }
            }
        }
    }

    /// Builds a request body for Chat Completions-style providers from the
    /// Responses-shaped prompt.
    ///
    /// Chat Completions has no Responses-only controls (store, prompt-cache,
    /// reasoning, include); those degrade away per CONTEXT.md's degradation
    /// table. The chat-native `reasoning_effort` knob (ticket 11) is the
    /// one exception: it is emitted when the session sets an effort; the
    /// Responses `reasoning` object itself still degrades away.
    /// table.
    pub(crate) fn build_chat_request(
        &self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
    ) -> Result<serde_json::Value> {
        let instructions = &prompt.base_instructions.text;
        let input = prompt.get_formatted_input_for_request(model_info);
        let messages = build_chat_messages(instructions, input);
        let tools = create_tools_json_for_chat_completions(&prompt.tools)?;

        let mut request = json!({
            "model": model_info.slug.clone(),
            "messages": messages,
            "stream": true,
            "stream_options": {
                "include_usage": true,
            }
        });

        if !tools.is_empty()
            && let Some(obj) = request.as_object_mut()
        {
            obj.insert("tools".to_string(), serde_json::Value::Array(tools));
            obj.insert(
                "tool_choice".to_string(),
                serde_json::Value::String("auto".to_string()),
            );
            obj.insert(
                "parallel_tool_calls".to_string(),
                serde_json::Value::Bool(prompt.parallel_tool_calls),
            );
        }

        // Reasoning effort (ticket 11 / ADR-0005): emit the chat-native knob
        // only when the session set an effort that has a portable spelling.
        if let Some(effort) = effort.as_ref()
            && let Some(value) = super::reasoning_effort::chat_reasoning_effort(effort)
            && let Some(obj) = request.as_object_mut()
        {
            obj.insert(
                "reasoning_effort".to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }

        Ok(request)
    }
}

/// Converts Responses-shaped conversation items into Chat Completions
/// messages (fork addition, adapted from PR #12234).
///
/// Consecutive tool calls are coalesced into a single assistant `tool_calls`
/// array: strict OpenAI-compatible servers reject a replay that splits
/// parallel calls across multiple assistant messages (HTTP 400, "must be
/// followed by tool messages"), per the official function-calling guide.
///
/// A `tool` result must also directly follow its `tool_calls` message.
/// Messages (including per-turn developer context) and reasoning items that
/// land between a tool call and its output in the Responses input are
/// deferred until the next flush so the adjacency holds — NVIDIA NIM
/// hard-500s a separated result ("Failed to generate completions").
pub(crate) fn build_chat_messages(
    instructions: &str,
    input: Vec<ResponseItem>,
) -> Vec<serde_json::Value> {
    let mut messages = Vec::new();
    let mut pending_tool_calls: Vec<serde_json::Value> = Vec::new();
    // Messages that arrive while a tool call awaits its output item. They are
    // held here and flushed just before the assistant(tool_calls) message so
    // the tool results stay directly adjacent to the call that produced them.
    let mut deferred_messages: Vec<serde_json::Value> = Vec::new();

    if !instructions.trim().is_empty() {
        messages.push(json!({
            "role": "system",
            "content": instructions,
        }));
    }

    macro_rules! flush_tool_calls {
        () => {
            messages.append(&mut deferred_messages);
            if !pending_tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": std::mem::take(&mut pending_tool_calls),
                }));
            }
        };
    }

    for item in input {
        match item {
            ResponseItem::Message { role, content, .. } => {
                if let Some(text) = content_items_to_text(&content) {
                    let message = json!({
                        "role": map_chat_role(&role),
                        "content": text,
                    });
                    if pending_tool_calls.is_empty() {
                        messages.push(message);
                    } else {
                        // A message landed between a tool call and its output:
                        // emit it ahead of the eventual assistant(tool_calls)
                        // message instead of splitting the pair. Strict
                        // OpenAI-compatible backends (NVIDIA NIM: kimi,
                        // minimax) 500 a tool result that does not directly
                        // follow its tool_calls.
                        deferred_messages.push(message);
                    }
                }
            }
            ResponseItem::Reasoning { content, .. } => {
                // Thinking replay: DeepSeek (with tools) and Kimi
                // (Preserved Thinking) require historical reasoning_content
                // to be passed back or they 400 / degrade the follow-up turn.
                // Chat reasoning carries no signature, so unlike the
                // Anthropic wire there is no signature to preserve and none
                // may be fabricated.
                let reasoning: String = content
                    .unwrap_or_default()
                    .iter()
                    .map(|fragment| match fragment {
                        ReasoningItemContent::ReasoningText { text }
                        | ReasoningItemContent::Text { text } => text.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !reasoning.is_empty() {
                    let message = json!({
                        "role": "assistant",
                        "reasoning_content": reasoning,
                    });
                    if pending_tool_calls.is_empty() {
                        messages.push(message);
                    } else {
                        deferred_messages.push(message);
                    }
                }
            }
            ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }
            | ResponseItem::CustomToolCall {
                name,
                input: arguments,
                call_id,
                ..
            } => {
                pending_tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments,
                    }
                }));
            }
            ResponseItem::LocalShellCall {
                call_id,
                id,
                action,
                ..
            } => {
                flush_tool_calls!();
                let call_id = call_id.or_else(|| id.map(|id| id.to_string()));
                if let Some(call_id) = call_id {
                    messages.push(json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": "shell",
                                "arguments": serde_json::to_string(&action).unwrap_or_else(|_| "{}".to_string()),
                            }
                        }]
                    }));
                }
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } => {
                flush_tool_calls!();
                let call_id = call_id.unwrap_or_default();
                let text = output
                    .text_content()
                    .map(ToString::to_string)
                    .or_else(|| output.body.to_text())
                    .unwrap_or_default();
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": text,
                }));
            }
            ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => {
                flush_tool_calls!();
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output,
                }));
            }
            _ => {}
        }
    }
    flush_tool_calls!();

    messages
}

pub(crate) fn map_chat_role(role: &str) -> &str {
    match role {
        "developer" => "system",
        "user" | "assistant" | "system" | "tool" => role,
        _ => "user",
    }
}

/// Reconciles the items the chat stream still held in flight when the user
/// preempted it into the set that may enter history (spec S-03, S-04, S-06,
/// S-08, S-11).
///
/// Text that was received is kept as received; the interrupt marker tells the
/// model the last segment may be incomplete. A tool call whose argument JSON
/// arrived whole is kept and paired with the synthetic "never ran" result,
/// because an unpaired call makes every later replay a 400; a call cut
/// mid-JSON is dropped whole, since a fabricated argument object would corrupt
/// the agent loop. An open `reasoning_content` segment is dropped: chat has no
/// block boundary to prove it finished, and nothing may be sent back as if it
/// were complete.
pub(crate) fn reconcile_preempted(pending: Vec<ResponseItem>) -> Vec<ResponseItem> {
    let mut retained = Vec::new();
    for item in pending {
        match &item {
            ResponseItem::FunctionCall {
                call_id, arguments, ..
            } => {
                if chat_arguments_reached_completion(arguments) {
                    let result = preempted_tool_call_result(call_id);
                    retained.push(item);
                    retained.push(result);
                    continue;
                }
                debug!("chat preemption: dropping truncated tool call {call_id}");
            }
            ResponseItem::Message { role, content, .. }
                if role.as_str() == "assistant" && content_items_to_text(content).is_some() =>
            {
                retained.push(item);
            }
            ResponseItem::Reasoning { .. } => {
                debug!("chat preemption: dropping unfinished reasoning_content");
            }
            _ => {}
        }
    }
    retained
}

/// Chat Completions sends the argument JSON in pieces with no per-call end
/// marker, so parseability is the only completeness oracle available. An empty
/// buffer is a call that never received arguments — the same shape a finished
/// turn produces — while a non-empty buffer that fails to parse was cut off
/// mid-JSON.
fn chat_arguments_reached_completion(arguments: &str) -> bool {
    arguments.is_empty() || serde_json::from_str::<serde_json::Value>(arguments).is_ok()
}

#[cfg(test)]
#[path = "chat_tests.rs"]
mod tests;
