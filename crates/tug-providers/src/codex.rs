//! OpenAI Codex (ChatGPT backend) wire rules: `x-codex-*` quota headers,
//! reply classification (including model-unsupported `400`), OAuth PKCE sign-in
//! on loopback port 1455, token refresh against `auth.openai.com`, and
//! `~/.codex/auth.json` import.

pub(crate) mod auth;
pub(crate) mod quota;
pub(crate) mod reply;
pub(crate) mod resets;
pub(crate) mod usage;
pub(crate) mod websocket;

pub use auth::{
    CODEX_AUTHORIZE_URL, CODEX_CALLBACK_PATH, CODEX_CALLBACK_PORT, CODEX_CALLBACK_SIGNED_IN,
    CODEX_CLIENT_ID, CODEX_CONFIG_DIR, CODEX_REDIRECT_URI, CODEX_SCOPES, CODEX_STORED_LOGIN_FILE,
    CODEX_TOKEN_ENDPOINT, CodexAnswer, CodexCallback, CodexPaste, CodexPasteRefusal, CodexSignIn,
    CodexStoredLogin, CodexTokenReply, codex_refresh_request, codex_warmup_auth_json,
    read_codex_stored_login, read_codex_token_reply,
};
pub use quota::{CodexWindow, read_codex_quota, window_bucket};
pub use reply::{
    classify_codex_failed_body, classify_codex_reply, codex_unsupported_model, wants_codex_body,
};
pub use resets::{
    CODEX_RESET_CLAIM_TIMEOUT, CODEX_RESET_CREDITS_CONSUME_URL, CODEX_RESET_CREDITS_URL,
    CodexResetConsume, CodexResetConsumeReply, CodexResetDetails, CodexResetDetailsReply,
    codex_reset_consume_request, codex_reset_consume_url, codex_reset_credits_request,
    codex_reset_credits_url, read_codex_reset_consume_reply, read_codex_reset_details_reply,
};
pub use usage::{
    CODEX_USAGE_URL, CodexUsageReply, codex_usage_request, codex_usage_url,
    normalize_codex_usage_payload, read_codex_usage_reply,
};
pub use websocket::{
    CodexWsClientFrame, CodexWsErrorCode, CodexWsServerEvent, SEC_WEBSOCKET_ACCEPT_HEADER,
    SEC_WEBSOCKET_KEY_HEADER, X_CODEX_TURN_STATE_HEADER, codex_ws_error_frame,
    codex_ws_previous_response_not_found_frame, codex_ws_refusal_frame,
    inspect_codex_ws_server_frame, read_codex_ws_client_frame, read_codex_ws_handshake_facts,
    strip_codex_ws_turn_state,
};
