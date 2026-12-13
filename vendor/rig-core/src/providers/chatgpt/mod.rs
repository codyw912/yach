//! ChatGPT subscription OAuth provider.
//!
//! This provider targets the ChatGPT subscription backend exposed at
//! `https://chatgpt.com/backend-api/codex`.
//!
//! # Example
//! ```no_run
//! use rig_core::client::{CompletionClient, ProviderClient};
//! use rig_core::providers::chatgpt;
//!
//! # fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = chatgpt::Client::from_env()?;
//! let model = client.completion_model(chatgpt::GPT_5_3_CODEX);
//! # let _ = model;
//! # Ok(())
//! # }
//! ```

pub mod auth;
pub mod model_listing;

use crate::client::{
    self, ApiKey, Capabilities, Capable, DebugExt, Nothing, Provider, ProviderBuilder,
    ProviderClient, Transport,
};
use crate::completion::{self, CompletionError};
use crate::http_client::{self, HttpClientExt};
use crate::providers::openai::responses_api::{
    self, CompletionRequest as ResponsesRequest, Include,
};
use crate::streaming::StreamingCompletionResponse;
use crate::telemetry::{CompletionOperation, CompletionSpanBuilder};
use crate::wasm_compat::{WasmCompatSend, WasmCompatSync};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use tracing::{Level, enabled};

const CHATGPT_API_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const DEFAULT_ORIGINATOR: &str = "rig";
const DEFAULT_INSTRUCTIONS: &str = "You are ChatGPT, a helpful AI assistant.";

/// `gpt-5.4`
pub const GPT_5_4: &str = "gpt-5.4";
/// `gpt-5.4-pro`
pub const GPT_5_4_PRO: &str = "gpt-5.4-pro";
/// `gpt-5.3-codex`
pub const GPT_5_3_CODEX: &str = "gpt-5.3-codex";
/// `gpt-5.3-codex-spark`
pub const GPT_5_3_CODEX_SPARK: &str = "gpt-5.3-codex-spark";
/// `gpt-5.3-instant`
pub const GPT_5_3_INSTANT: &str = "gpt-5.3-instant";
/// `gpt-5.3-chat-latest`
pub const GPT_5_3_CHAT_LATEST: &str = "gpt-5.3-chat-latest";

#[derive(Clone)]
pub enum ChatGPTAuth {
    AccessToken {
        access_token: String,
        account_id: Option<String>,
    },
    OAuth,
}

impl ApiKey for ChatGPTAuth {}

impl<S> From<S> for ChatGPTAuth
where
    S: Into<String>,
{
    fn from(value: S) -> Self {
        Self::AccessToken {
            access_token: value.into(),
            account_id: None,
        }
    }
}

impl Debug for ChatGPTAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccessToken { .. } => f.write_str("AccessToken(<redacted>)"),
            Self::OAuth => f.write_str("OAuth"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatGPTBuilder {
    auth_file: Option<PathBuf>,
    default_instructions: Option<String>,
    device_code_handler: auth::DeviceCodeHandler,
    allow_device_flow: bool,
    auth_base_url: Option<String>,
    originator: String,
    user_agent: Option<String>,
    catalog_client_version: Option<String>,
}

#[derive(Clone)]
pub struct ChatGPTExt {
    auth: auth::Authenticator,
    default_instructions: Option<String>,
    originator: String,
    user_agent: String,
    pub catalog_client_version: Option<String>,
}

impl Debug for ChatGPTExt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatGPTExt")
            .field("auth", &self.auth)
            .field("default_instructions", &self.default_instructions)
            .field("originator", &self.originator)
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl ChatGPTExt {
    pub async fn auth_context(&self) -> Result<auth::AuthContext, auth::AuthError> {
        self.auth.auth_context().await
    }
}


pub type Client<H = reqwest::Client> = client::Client<ChatGPTExt, H>;
pub type ClientBuilder<H = crate::markers::Missing> =
    client::ClientBuilder<ChatGPTBuilder, ChatGPTAuth, H>;

impl Default for ChatGPTBuilder {
    fn default() -> Self {
        Self {
            auth_file: default_auth_file(),
            default_instructions: Some(
                std::env::var("CHATGPT_DEFAULT_INSTRUCTIONS")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_string()),
            ),
            device_code_handler: auth::DeviceCodeHandler::default(),
            allow_device_flow: true,
            auth_base_url: None,
            originator: std::env::var("CHATGPT_ORIGINATOR")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_ORIGINATOR.to_string()),
            user_agent: std::env::var("CHATGPT_USER_AGENT")
                .ok()
                .filter(|value| !value.is_empty()),
            catalog_client_version: None,
        }
    }
}

impl Provider for ChatGPTExt {
    type Builder = ChatGPTBuilder;

    const VERIFY_PATH: &'static str = "";

    fn with_custom(&self, req: http_client::Builder) -> http_client::Result<http_client::Builder> {
        Ok(req
            .header("originator", &self.originator)
            .header("user-agent", &self.user_agent)
            .header(http::header::ACCEPT, "text/event-stream"))
    }

    fn build_uri(&self, base_url: &str, path: &str, _transport: Transport) -> String {
        format!(
            "{}/{}",
            base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

impl responses_api::ResponsesProviderExt for ChatGPTExt {
    // The ChatGPT backend rejects the `system` role in `input`, so every
    // system message — including mid-conversation ones — is lifted into the
    // top-level `instructions` field.
    fn system_instructions_placement(&self) -> responses_api::SystemInstructionsPlacement {
        responses_api::SystemInstructionsPlacement::AllInstructions
    }
}

impl<H> Capabilities<H> for ChatGPTExt {
    type Completion = Capable<ResponsesCompletionModel<H>>;
    type Embeddings = Nothing;
    type Transcription = Nothing;
    type ModelListing = Capable<model_listing::ChatGptModelLister<H>>;
    #[cfg(feature = "image")]
    type ImageGeneration = Nothing;
    #[cfg(feature = "audio")]
    type AudioGeneration = Nothing;
    type Rerank = Nothing;
}

impl DebugExt for ChatGPTExt {}

impl ProviderBuilder for ChatGPTBuilder {
    type Extension<H>
        = ChatGPTExt
    where
        H: HttpClientExt;
    type ApiKey = ChatGPTAuth;

    const BASE_URL: &'static str = CHATGPT_API_BASE_URL;

    fn build<H>(
        builder: &client::ClientBuilder<Self, Self::ApiKey, H>,
    ) -> http_client::Result<Self::Extension<H>>
    where
        H: HttpClientExt,
    {
        let auth = match builder.get_api_key() {
            ChatGPTAuth::AccessToken {
                access_token,
                account_id,
            } => auth::AuthSource::AccessToken {
                access_token: access_token.clone(),
                account_id: account_id.clone(),
            },
            ChatGPTAuth::OAuth => auth::AuthSource::OAuth,
        };

        let ext = builder.ext();

        Ok(ChatGPTExt {
            auth: auth::Authenticator::new(
                auth,
                ext.auth_file.clone(),
                ext.device_code_handler.clone(),
                ext.allow_device_flow,
                ext.auth_base_url.clone(),
            ),
            default_instructions: ext.default_instructions.clone(),
            originator: ext.originator.clone(),
            user_agent: ext.user_agent.clone().unwrap_or_else(default_user_agent),
            catalog_client_version: ext.catalog_client_version.clone(),
        })
    }
}

impl ProviderClient for Client {
    type Input = ChatGPTAuth;
    type Error = crate::client::ProviderClientError;

    fn from_env() -> Result<Self, Self::Error> {
        let mut builder = Self::builder();

        if let Some(base_url) = crate::client::optional_env_var("CHATGPT_API_BASE")?
            .or(crate::client::optional_env_var("OPENAI_CHATGPT_API_BASE")?)
        {
            builder = builder.base_url(base_url);
        }

        if let Some(access_token) = crate::client::optional_env_var("CHATGPT_ACCESS_TOKEN")? {
            let account_id = crate::client::optional_env_var("CHATGPT_ACCOUNT_ID")?;
            builder
                .api_key(ChatGPTAuth::AccessToken {
                    access_token,
                    account_id,
                })
                .build()
                .map_err(Into::into)
        } else {
            builder.oauth().build().map_err(Into::into)
        }
    }

    fn from_val(input: Self::Input) -> Result<Self, Self::Error> {
        Self::builder().api_key(input).build().map_err(Into::into)
    }
}

impl<H> client::ClientBuilder<ChatGPTBuilder, crate::markers::Missing, H> {
    pub fn oauth(self) -> client::ClientBuilder<ChatGPTBuilder, ChatGPTAuth, H> {
        self.api_key(ChatGPTAuth::OAuth)
    }
}

impl<H> ClientBuilder<H> {
    pub fn on_device_code<F>(self, handler: F) -> Self
    where
        F: Fn(auth::DeviceCodePrompt) + Send + Sync + 'static,
    {
        self.over_ext(|mut ext| {
            ext.device_code_handler = auth::DeviceCodeHandler::new(handler);
            ext
        })
    }

    /// Control whether OAuth may fall back to an interactive device-code login
    /// when the cached token is missing or cannot be refreshed.
    ///
    /// Default is `true` for CLI-style interactive use. Long-running services
    /// should set this to `false` so a stale refresh token returns an actionable
    /// auth error instead of printing a device code and waiting unattended.
    pub fn allow_device_flow(self, allow: bool) -> Self {
        self.over_ext(|mut ext| {
            ext.allow_device_flow = allow;
            ext
        })
    }

    pub fn token_dir(self, path: impl AsRef<Path>) -> Self {
        let auth_file = path.as_ref().join("auth.json");
        self.over_ext(|mut ext| {
            ext.auth_file = Some(auth_file);
            ext
        })
    }

    pub fn auth_file(self, path: impl AsRef<Path>) -> Self {
        let auth_file = path.as_ref().to_path_buf();
        self.over_ext(|mut ext| {
            ext.auth_file = Some(auth_file);
            ext
        })
    }

    /// Override the ChatGPT OAuth host. Production never sets this.
    pub fn auth_base_url(self, url: impl Into<String>) -> Self {
        let url = url.into();
        self.over_ext(|mut ext| {
            ext.auth_base_url = Some(url);
            ext
        })
    }

    pub fn default_instructions(self, instructions: impl Into<String>) -> Self {
        let instructions = instructions.into();
        self.over_ext(|mut ext| {
            ext.default_instructions = Some(instructions);
            ext
        })
    }

    pub fn originator(self, originator: impl Into<String>) -> Self {
        let originator = originator.into();
        self.over_ext(|mut ext| {
            ext.originator = originator;
            ext
        })
    }

    pub fn user_agent(self, user_agent: impl Into<String>) -> Self {
        let user_agent = user_agent.into();
        self.over_ext(|mut ext| {
            ext.user_agent = Some(user_agent);
            ext
        })
    }

    /// Codex `/models` compatibility version (`client_version` query).
    pub fn catalog_client_version(self, version: impl Into<String>) -> Self {
        let version = version.into();
        self.over_ext(|mut ext| {
            ext.catalog_client_version = Some(version);
            ext
        })
    }
}

#[derive(Clone)]
pub struct ResponsesCompletionModel<H = reqwest::Client> {
    client: Client<H>,
    pub model: String,
    pub tools: Vec<responses_api::ResponsesToolDefinition>,
    pub strict_tools: bool,
}

impl<H> ResponsesCompletionModel<H>
where
    Client<H>: HttpClientExt + Clone + Debug + 'static,
    H: Clone + Default + Debug + WasmCompatSend + WasmCompatSync + 'static,
{
    pub fn new(client: Client<H>, model: impl Into<String>) -> Self {
        Self {
            client,
            model: model.into(),
            tools: Vec::new(),
            strict_tools: false,
        }
    }

    /// Enable strict mode for function tool schemas.
    pub fn with_strict_tools(mut self) -> Self {
        self.strict_tools = true;
        self
    }

    pub fn with_tool(mut self, tool: impl Into<responses_api::ResponsesToolDefinition>) -> Self {
        self.tools.push(tool.into());
        self
    }

    pub fn with_tools<I, Tool>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Tool>,
        Tool: Into<responses_api::ResponsesToolDefinition>,
    {
        self.tools.extend(tools.into_iter().map(Into::into));
        self
    }

    fn openai_model(&self) -> responses_api::GenericResponsesCompletionModel<ChatGPTExt, H> {
        let mut model = responses_api::GenericResponsesCompletionModel::new(
            self.client.clone(),
            self.model.clone(),
        );
        model.tools = self.tools.clone();
        model.strict_tools = self.strict_tools;
        model
    }

    fn create_request(
        &self,
        request: completion::CompletionRequest,
    ) -> Result<ResponsesRequest, CompletionError> {
        let mut request = self.openai_model().create_completion_request(request)?;

        if let Some(default_instructions) = &self.client.ext().default_instructions {
            request.instructions = Some(merge_instructions(
                default_instructions,
                request.instructions.as_deref(),
            ));
        }

        request.temperature = None;
        request.max_output_tokens = None;
        request.stream = Some(true);

        let include = request
            .additional_parameters
            .include
            .get_or_insert_with(Vec::new);
        if !include
            .iter()
            .any(|item| matches!(item, Include::ReasoningEncryptedContent))
        {
            include.push(Include::ReasoningEncryptedContent);
        }

        request.additional_parameters.background = None;
        request.additional_parameters.metadata.clear();
        request.additional_parameters.parallel_tool_calls = None;
        request.additional_parameters.service_tier = None;
        request.additional_parameters.store = Some(false);
        request.additional_parameters.text = None;
        request.additional_parameters.top_p = None;
        request.additional_parameters.user = None;

        Ok(request)
    }

    fn add_auth_headers(
        &self,
        req: http_client::Builder,
        context: &auth::AuthContext,
    ) -> http_client::Builder {
        let req = req
            .header(
                http::header::AUTHORIZATION,
                format!("Bearer {}", context.access_token),
            )
            .header("session_id", crate::id::generate());

        if let Some(account_id) = &context.account_id {
            req.header("ChatGPT-Account-Id", account_id)
        } else {
            req
        }
    }

    async fn completion_from_sse(
        &self,
        request: ResponsesRequest,
    ) -> Result<completion::CompletionResponse<responses_api::CompletionResponse>, CompletionError>
    {
        let body = serde_json::to_vec(&request)?;
        let auth = self
            .client
            .ext()
            .auth
            .auth_context()
            .await
            .map_err(CompletionError::Auth)?;

        let req = self
            .add_auth_headers(self.client.post("/responses")?, &auth)
            .body(body)
            .map_err(|err| CompletionError::HttpError(err.into()))?;

        let response = self.client.send(req).await?;
        if !response.status().is_success() {
            return Err(CompletionError::HttpError(
                http_client::error_from_response(response).await,
            ));
        }
        let text = http_client::text(response).await?;

        let raw_response = responses_api::streaming::parse_sse_completion_body(&text, "ChatGPT")?;

        match raw_response.clone().try_into() {
            Ok(response) => Ok(response),
            Err(CompletionError::ResponseError(_)) if raw_response.output.is_empty() => {
                responses_api::streaming::completion_response_from_sse_body(&text, raw_response)
                    .await
            }
            Err(error) => Err(error),
        }
    }
}

impl<H> Client<H>
where
    H: HttpClientExt + Clone + Debug + Default + WasmCompatSend + WasmCompatSync + 'static,
{
    pub async fn authorize(&self) -> Result<(), auth::AuthError> {
        self.ext().auth.auth_context().await.map(|_| ())
    }
}

impl<H> completion::CompletionModel for ResponsesCompletionModel<H>
where
    Client<H>: HttpClientExt + Clone + Debug + 'static,
    H: Clone + Default + Debug + WasmCompatSend + WasmCompatSync + 'static,
{
    type Response = responses_api::CompletionResponse;
    type StreamingResponse = responses_api::streaming::StreamingCompletionResponse;
    type Client = Client<H>;

    fn make(client: &Self::Client, model: impl Into<String>) -> Self {
        Self::new(client.clone(), model)
    }

    async fn completion(
        &self,
        completion_request: completion::CompletionRequest,
    ) -> Result<completion::CompletionResponse<Self::Response>, CompletionError> {
        let record_telemetry_content = completion_request.record_telemetry_content;
        let request = self.create_request(completion_request)?;

        let span = CompletionSpanBuilder::new("chatgpt", &request.model, CompletionOperation::Chat)
            .system_instructions(request.instructions.as_deref(), record_telemetry_content)
            .build();

        tracing_futures::Instrument::instrument(
            async move {
                let response = self.completion_from_sse(request).await?;
                let span = tracing::Span::current();
                span.record("gen_ai.response.id", &response.raw_response.id);
                span.record("gen_ai.response.model", &response.raw_response.model);
                span.record("gen_ai.usage.output_tokens", response.usage.output_tokens);
                span.record("gen_ai.usage.input_tokens", response.usage.input_tokens);
                span.record(
                    "gen_ai.usage.cache_read.input_tokens",
                    response.usage.cached_input_tokens,
                );
                Ok(response)
            },
            span,
        )
        .await
    }

    async fn stream(
        &self,
        completion_request: completion::CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        Self::stream(self, completion_request).await
    }
}

impl<H> ResponsesCompletionModel<H>
where
    Client<H>: HttpClientExt + Clone + Debug + 'static,
    H: Clone + Default + Debug + WasmCompatSend + WasmCompatSync + 'static,
{
    pub async fn stream(
        &self,
        completion_request: completion::CompletionRequest,
    ) -> Result<
        StreamingCompletionResponse<responses_api::streaming::StreamingCompletionResponse>,
        CompletionError,
    > {
        let record_telemetry_content = completion_request.record_telemetry_content;
        let request = self.create_request(completion_request)?;

        if enabled!(Level::TRACE) {
            tracing::trace!(
                target: "rig::completions",
                "ChatGPT Responses streaming completion request: {}",
                serde_json::to_string_pretty(&request)?
            );
        }

        let body = serde_json::to_vec(&request)?;
        let auth = self
            .client
            .ext()
            .auth
            .auth_context()
            .await
            .map_err(CompletionError::Auth)?;

        let req = self
            .add_auth_headers(self.client.post("/responses")?, &auth)
            .body(body)
            .map_err(|err| CompletionError::HttpError(err.into()))?;

        let span = CompletionSpanBuilder::new(
            "chatgpt",
            &request.model,
            CompletionOperation::ChatStreaming,
        )
        .system_instructions(request.instructions.as_deref(), record_telemetry_content)
        .build();

        let client = self.client.clone();
        let event_source = crate::http_client::sse::GenericEventSource::new(client, req)
            .allow_missing_content_type()
            .allow_text_plain_content_type();

        Ok(responses_api::streaming::stream_from_event_source(
            event_source,
            span,
        ))
    }
}

fn default_user_agent() -> String {
    format!(
        "rig/{} ({} {}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        DEFAULT_ORIGINATOR
    )
}

fn default_auth_file() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("chatgpt").join("auth.json"))
}

fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }

    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    }
}

fn merge_instructions(default_instructions: &str, existing_instructions: Option<&str>) -> String {
    match existing_instructions
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(existing) if existing.contains(default_instructions) => existing.to_string(),
        Some(existing) => format!("{default_instructions}\n\n{existing}"),
        None => default_instructions.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OneOrMany;

    #[test]
    fn test_parse_chatgpt_sse_completion() {
        let body = r#"data: {"type":"response.output_text.delta","delta":"hi"}
data: {"type":"response.completed","response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","error":null,"incomplete_details":null,"instructions":null,"max_output_tokens":null,"model":"gpt-5","usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":0},"output_tokens":1,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":2},"output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","annotations":[],"text":"hi"}]}],"tools":[]}}
data: [DONE]"#;

        let response = responses_api::streaming::parse_sse_completion_body(body, "ChatGPT")
            .expect("expected response");
        assert_eq!(response.id, "resp_1");
        assert_eq!(response.model, "gpt-5");
    }

    #[test]
    fn test_client_initialization() {
        let _client = crate::providers::chatgpt::Client::builder()
            .oauth()
            .build()
            .expect("Client::builder()");
    }

    #[test]
    fn test_merge_instructions_uses_default_when_missing() {
        assert_eq!(
            merge_instructions(DEFAULT_INSTRUCTIONS, None),
            DEFAULT_INSTRUCTIONS
        );
    }

    #[test]
    fn test_merge_instructions_appends_existing_request_instructions() {
        let merged = merge_instructions(DEFAULT_INSTRUCTIONS, Some("Respond tersely."));
        assert!(merged.starts_with(DEFAULT_INSTRUCTIONS));
        assert!(merged.ends_with("Respond tersely."));
    }

    #[test]
    fn test_merge_instructions_avoids_duplicate_default() {
        let merged = merge_instructions(
            DEFAULT_INSTRUCTIONS,
            Some("You are ChatGPT, a helpful AI assistant.\n\nRespond tersely."),
        );
        assert_eq!(
            merged,
            "You are ChatGPT, a helpful AI assistant.\n\nRespond tersely."
        );
    }

    fn chatgpt_conversion_request(
        chat_history: OneOrMany<completion::Message>,
    ) -> ResponsesRequest {
        let client = crate::providers::chatgpt::Client::builder()
            .oauth()
            .build()
            .expect("client");
        let model = ResponsesCompletionModel::new(client, GPT_5_3_CODEX);

        model
            .openai_model()
            .create_completion_request(completion::CompletionRequest {
                model: Some("gpt-5.4".to_string()),
                preamble: Some("System one".to_string()),
                chat_history,
                documents: Vec::new(),
                tools: Vec::new(),
                temperature: None,
                max_tokens: None,
                tool_choice: None,
                additional_params: None,
                output_schema: None,
                record_telemetry_content: false,
            })
            .expect("request")
    }

    #[test]
    fn test_conversion_lifts_leading_system_messages_into_instructions() {
        let request = chatgpt_conversion_request(
            OneOrMany::many(vec![
                completion::Message::system("System two"),
                completion::Message::user("hi"),
            ])
            .expect("history"),
        );

        assert_eq!(
            request.instructions.as_deref(),
            Some("System one\n\nSystem two")
        );
        assert_eq!(request.input.len(), 1);
    }

    #[test]
    fn test_conversion_lifts_mid_conversation_system_messages() {
        let request = chatgpt_conversion_request(
            OneOrMany::many(vec![
                completion::Message::user("hi"),
                completion::Message::system("Mid-conversation instruction"),
                completion::Message::user("again"),
            ])
            .expect("history"),
        );

        assert_eq!(
            request.instructions.as_deref(),
            Some("System one\n\nMid-conversation instruction")
        );
        assert_eq!(request.input.len(), 2);
    }

    #[test]
    fn test_create_request_merges_default_and_request_instructions() {
        let client = crate::providers::chatgpt::Client::builder()
            .oauth()
            .build()
            .expect("client");
        let model = ResponsesCompletionModel::new(client, GPT_5_3_CODEX);

        let request = model
            .create_request(completion::CompletionRequest {
                record_telemetry_content: false,
                model: None,
                preamble: Some("Respond tersely.".to_string()),
                chat_history: OneOrMany::one(completion::Message::user("hello")),
                documents: Vec::new(),
                tools: Vec::new(),
                temperature: None,
                max_tokens: None,
                tool_choice: None,
                additional_params: None,
                output_schema: None,
            })
            .expect("request");

        let expected = format!("{DEFAULT_INSTRUCTIONS}\n\nRespond tersely.");
        assert_eq!(request.instructions.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn gpt62_standard_responses_wire_characterization() {
        let client = crate::providers::chatgpt::Client::builder()
            .oauth()
            .build()
            .expect("client");
        for slug in ["gpt-6.2-sol", "gpt-6.2-astra"] {
            let model = ResponsesCompletionModel::new(client.clone(), slug);
            for effort in ["low", "medium", "high", "xhigh", "max"] {
                let request = model
                    .create_request(completion::CompletionRequest {
                        model: None,
                        preamble: Some("Respond tersely.".to_string()),
                        chat_history: OneOrMany::one(completion::Message::user("Read the fixture.")),
                        documents: Vec::new(),
                        tools: vec![completion::ToolDefinition {
                            name: "read_text_file".to_string(),
                            description: "Read a file.".to_string(),
                            parameters: serde_json::json!({
                                "type": "object",
                                "properties": {"path": {"type": "string"}},
                                "required": ["path"]
                            }),
                        }],
                        temperature: None,
                        max_tokens: Some(1024),
                        tool_choice: None,
                        additional_params: Some(serde_json::json!({
                            "reasoning": {"effort": effort}
                        })),
                        output_schema: None,
                        record_telemetry_content: false,
                    })
                    .expect("standard Responses request");
                let wire = serde_json::to_value(request).expect("serialize request");
                assert_eq!(wire["model"], slug);
                assert_eq!(wire["reasoning"]["effort"], effort);
                assert_eq!(wire["tools"][0]["type"], "function");
                assert_eq!(wire["tools"][0]["name"], "read_text_file");
                assert_eq!(wire["store"], false);
                assert_eq!(wire["stream"], true);
                assert!(wire.get("max_output_tokens").is_none());
                assert!(!wire["input"].as_array().expect("input array").iter()
                    .any(|item| item["type"] == "additional_tools"));
            }
        }
    }

    #[test]
    fn test_create_request_drops_temperature() {
        let client = crate::providers::chatgpt::Client::builder()
            .oauth()
            .build()
            .expect("client");
        let model = ResponsesCompletionModel::new(client, GPT_5_3_CODEX);

        let request = model
            .create_request(completion::CompletionRequest {
                model: None,
                preamble: None,
                chat_history: OneOrMany::one(completion::Message::user("hello")),
                documents: Vec::new(),
                tools: Vec::new(),
                temperature: Some(0.5),
                max_tokens: None,
                tool_choice: None,
                additional_params: None,
                output_schema: None,
                record_telemetry_content: false,
            })
            .expect("request");

        assert!(request.temperature.is_none());
    }

    #[tokio::test]
    async fn test_completion_response_from_sse_body_falls_back_to_streamed_text() {
        let body = r#"data: {"type":"response.output_text.delta","delta":"hi"}
data: {"type":"response.completed","response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","error":null,"incomplete_details":null,"instructions":null,"max_output_tokens":null,"model":"gpt-5","usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":0},"output_tokens":1,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":2},"output":[],"tools":[]}}
data: [DONE]"#;

        let raw_response = responses_api::streaming::parse_sse_completion_body(body, "ChatGPT")
            .expect("expected response");
        let response =
            responses_api::streaming::completion_response_from_sse_body(body, raw_response)
                .await
                .expect("fallback response");

        let text: String = response
            .choice
            .iter()
            .filter_map(|content| match content {
                completion::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(text, "hi");
        assert_eq!(response.usage.total_tokens, 2);
    }

    #[tokio::test]
    async fn completion_http_non_success_preserves_status_and_body() {
        use crate::client::CompletionClient;
        use crate::completion::CompletionModel;
        use crate::test_utils::RecordingHttpClient;

        let cases = [
            (
                http::StatusCode::UNAUTHORIZED,
                r#"{"error":{"message":"expired access token","type":"invalid_request_error"}}"#,
                "expired access token",
            ),
            (
                http::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
                "rate limited",
            ),
        ];

        for (status, body, message) in cases {
            let http_client = RecordingHttpClient::with_error_response(status, body);
            let client = crate::providers::chatgpt::Client::builder()
                .api_key(ChatGPTAuth::AccessToken {
                    access_token: "test-token".to_string(),
                    account_id: Some("account-id".to_string()),
                })
                .http_client(http_client)
                .build()
                .expect("client should build");
            let model = client.completion_model(GPT_5_4);
            let request = model.completion_request("hello").build();

            let error = model
                .completion(request)
                .await
                .expect_err("completion should fail with non-success status");

            assert!(matches!(&error, CompletionError::HttpError(_)));
            assert_eq!(error.provider_response_status(), Some(status));
            assert_eq!(error.provider_response_body(), Some(body));
            let display = error.to_string();
            let debug = format!("{error:?}");
            assert!(!display.contains(message), "Display must omit provider body: {display}");
            assert!(!debug.contains(message), "Debug must omit provider body: {debug}");
            assert!(!display.contains(body));
            assert!(!debug.contains(body));
        }
    }

    #[tokio::test]
    async fn lists_codex_models_with_oauth_headers() {
        use crate::client::ModelListingClient;
        use crate::test_utils::RecordingHttpClient;

        let http_client = RecordingHttpClient::new(
            r#"{"models":[{"slug":"gpt-test","display_name":"GPT Test","visibility":"list"},{"slug":"hidden","visibility":"hide"},{"slug":"none","visibility":"none"}]}"#,
        );
        let client = crate::providers::chatgpt::Client::builder()
            .api_key(ChatGPTAuth::AccessToken {
                access_token: "test-token".to_string(),
                account_id: Some("account-id".to_string()),
            })
            .catalog_client_version("0.144.0")
            .http_client(http_client.clone())
            .build()
            .expect("client should build");

        let models = client.list_models().await.expect("list models");
        assert_eq!(models.len(), 1);
        assert_eq!(models.data[0].id, "gpt-test");
        assert_eq!(models.data[0].name.as_deref(), Some("GPT Test"));

        let request = http_client.requests().pop().expect("captured listing request");
        assert!(
            request.uri.ends_with("/models?client_version=0.144.0"),
            "listing should send Codex client_version: {}",
            request.uri
        );
        assert_eq!(
            request
                .headers
                .get(http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-token")
        );
        assert_eq!(
            request
                .headers
                .get("chatgpt-account-id")
                .and_then(|value| value.to_str().ok()),
            Some("account-id")
        );
        assert_eq!(
            request
                .headers
                .get(http::header::ACCEPT)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
    }

    fn chatgpt_catalog_client(
        http_client: crate::test_utils::RecordingHttpClient,
    ) -> crate::providers::chatgpt::Client<crate::test_utils::RecordingHttpClient> {
        crate::providers::chatgpt::Client::builder()
            .api_key(ChatGPTAuth::AccessToken {
                access_token: "test-token".to_string(),
                account_id: Some("account-id".to_string()),
            })
            .http_client(http_client)
            .build()
            .expect("client should build")
    }

    #[tokio::test]
    async fn catalog_document_sends_if_none_match_and_returns_not_modified() {
        use crate::client::ModelLister;
        use crate::test_utils::{MockHttpResponse, RecordingHttpClient};

        let http_client = RecordingHttpClient::new("");
        http_client.set_response(MockHttpResponse::Http {
            status: http::StatusCode::NOT_MODIFIED,
            body: bytes::Bytes::new(),
            headers: http::HeaderMap::new(),
        });
        let client = chatgpt_catalog_client(http_client.clone());
        let lister = crate::providers::chatgpt::model_listing::ChatGptModelLister::new(client);

        let document = lister
            .fetch_catalog_document(Some("\"etag-1\""))
            .await
            .expect("304 should succeed");
        assert_eq!(
            document,
            crate::providers::chatgpt::model_listing::CodexCatalogDocument::NotModified
        );

        let request = http_client.requests().pop().expect("captured catalog request");
        assert!(request.uri.ends_with("/models"));
        assert_eq!(
            request
                .headers
                .get(http::header::IF_NONE_MATCH)
                .and_then(|value| value.to_str().ok()),
            Some("\"etag-1\"")
        );
    }

    #[tokio::test]
    async fn catalog_document_returns_etag_and_body_on_200() {
        use crate::client::ModelLister;
        use crate::test_utils::{MockHttpResponse, RecordingHttpClient};

        let body = r#"{"models":[{"slug":"gpt-5.4","visibility":"list","supported_in_api":true,"context_window":272000,"max_context_window":1000000}]}"#;
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::ETAG, http::HeaderValue::from_static("\"etag-2\""));
        let http_client = RecordingHttpClient::new("");
        http_client.set_response(MockHttpResponse::Http {
            status: http::StatusCode::OK,
            body: bytes::Bytes::from(body),
            headers,
        });
        let client = chatgpt_catalog_client(http_client);
        let lister = crate::providers::chatgpt::model_listing::ChatGptModelLister::new(client);

        let document = lister
            .fetch_catalog_document(None)
            .await
            .expect("200 should succeed");
        assert_eq!(
            document,
            crate::providers::chatgpt::model_listing::CodexCatalogDocument::Modified {
                body: String::from(body),
                etag: Some(String::from("\"etag-2\"")),
            }
        );
    }


}
