//! Wire shape of `POST /v1/api` request and response types.

use tug_protocol::{ApiCallRequest, ApiCallResponse, ApiHeader, Provider, Text};

use crate::{line, shape};

#[test]
fn api_call_request_and_response_round_trip() {
    let req = ApiCallRequest {
        path: "/v1/models".to_owned(),
        method: Some("POST".to_owned()),
        account: Some(42),
        data: Some(r#"{"ping":true}"#.to_owned()),
    };
    shape(
        &req,
        r#"{
  "path": "/v1/models",
  "method": "POST",
  "account": 42,
  "data": "{\"ping\":true}"
}"#,
    );

    let minimal = ApiCallRequest {
        path: "/v1/models".to_owned(),
        method: None,
        account: None,
        data: None,
    };
    line(&minimal, r#"{"path":"/v1/models"}"#);

    let resp = ApiCallResponse {
        account: 42,
        provider: Provider::Anthropic,
        status: 200,
        reason: Text::new("OK"),
        headers: vec![ApiHeader {
            name: Text::new("content-type"),
            value: Text::new("application/json"),
        }],
        body: r#"{"data":[]}"#.to_owned(),
        routing: None,
    };
    shape(
        &resp,
        r#"{
  "account": 42,
  "provider": "anthropic",
  "status": 200,
  "reason": "OK",
  "headers": [
    {
      "name": "content-type",
      "value": "application/json"
    }
  ],
  "body": "{\"data\":[]}"
}"#,
    );
}
