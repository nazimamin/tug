//! A credential goes in and never comes out.

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tug_protocol::{Account, AddAccount, Launch};

use crate::bench::{Bench, PATIENCE, Raw, Setup, new_account, request};

/// The marks every made-up secret of this test carries (including API-key
/// and proxy/client-key prefixes so no partial key ever leaks either).
const MARKS: [&str; 11] = [
    "MARKED-ACCESS",
    "MARKED-REFRESH",
    "MARKED-APIKEY",
    "MARKED-ROTATED",
    "MARKED-PROXYKEY",
    "MARKED-CLIENTKEY",
    "MARKED-ROUTINGPASS",
    "MARKED-UPSTREAMPASS",
    "MARKED-SXKEY",
    "MARKED-ADMINKEY",
    "marked@example.com",
];

fn marked(name: &str) -> AddAccount {
    let mut new = new_account(
        name,
        &format!("MARKED-ACCESS-{name}"),
        &format!("MARKED-REFRESH-{name}"),
    );
    if let Some(identity) = new.identity.as_mut() {
        identity.email = Some("marked@example.com".to_owned());
    }
    new
}

fn body(new: &AddAccount) -> String {
    serde_json::to_string(new).unwrap()
}

/// `reply`'s bytes, with the email address taken out of each account's
/// `identity`, the one place a reply may hold it: who the account is, as
/// its own credential states it.
fn searched(reply: &Raw) -> String {
    let head = String::from_utf8_lossy(&reply.bytes[..reply.bytes.len() - reply.body.len()]);
    let Ok(mut json) = serde_json::from_slice::<Value>(&reply.body) else {
        return String::from_utf8_lossy(&reply.bytes).into_owned();
    };
    forget_identity_emails(&mut json);
    format!("{head}{json}")
}

fn forget_identity_emails(json: &mut Value) {
    match json {
        Value::Object(fields) => {
            if let Some(Value::Object(identity)) = fields.get_mut("identity") {
                identity.remove("email");
            }
            fields.values_mut().for_each(forget_identity_emails);
        }
        Value::Array(items) => items.iter_mut().for_each(forget_identity_emails),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Sends `method` on `path` with `body`, and keeps the reply under the
/// route's name.
async fn send(
    bench: &Bench,
    replies: &mut Vec<(String, Raw)>,
    method: &str,
    path: &str,
    body: Option<&str>,
) {
    let reply = bench.raw(&request(method, path, body)).await;
    replies.push((format!("{method} {path}"), reply));
}

#[tokio::test]
async fn no_reply_holds_a_token() {
    // Scan responses from every non-sign-in control route and the event stream
    // to confirm no secret tokens or email addresses leak.
    let bench = Setup::new()
        .config(
            "[accounts.one]\npriority = 1\n\
             [proxy]\napi_key = \"MARKED-PROXYKEY-9999\"\n\
             [[proxy.client_keys]]\nname = \"alice\"\nkey = \"MARKED-CLIENTKEY-8888\"\nscope = \"full\"\nweekly_usd = 25.0\n",
        )
        .start()
        .await;
    let mut stream = UnixStream::connect(&bench.socket).await.unwrap();
    stream
        .write_all(b"GET /v1/events HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    let following = tokio::spawn(async move {
        let mut read = Vec::new();
        let _ = stream.read_to_end(&mut read).await;
        read
    });

    let mut replies: Vec<(String, Raw)> = Vec::new();
    let replies = &mut replies;
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&marked("one"))),
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&marked("two"))),
    )
    .await;
    // Refusals of a body that holds a token: a name taken, a name refused,
    // a credential refused, a body that is not the route's, a route that
    // does not take the method, and a method no route takes.
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&marked("one"))),
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&marked("bad\nname"))),
    )
    .await;
    let mut unreadable = marked("three");
    unreadable.credential.access_token = tug_protocol::Secret::new("MARKED-ACCESS with spaces");
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&unreadable)),
    )
    .await;
    let wrong = body(&marked("four")).replacen("\"anthropic\"", "\"MARKED-ACCESS\"", 1);
    send(&bench, replies, "POST", "/v1/accounts", Some(&wrong)).await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts/MARKED-ACCESS",
        Some(&body(&marked("five"))),
    )
    .await;
    send(
        &bench,
        replies,
        "PUT",
        "/v1/accounts",
        Some(&body(&marked("six"))),
    )
    .await;
    send(&bench, replies, "GET", "/v1/accounts", None).await;
    send(&bench, replies, "GET", "/v1/server", None).await;
    let launch = r#"{"client":"claude-code","cwd":"/work","pid":1,"mode":"mitm"}"#;
    send(&bench, replies, "POST", "/v1/launches", Some(launch)).await;
    send(&bench, replies, "POST", "/v1/launches", Some(launch)).await;
    send(&bench, replies, "POST", "/v1/launches/1/end", Some("{}")).await;

    // Exercise account, session, quota, and settings routes on both accounts.
    let id = |reply: &Raw| -> u64 {
        let account: Account = serde_json::from_slice(&reply.body).unwrap();
        account.id
    };
    let (one, two) = (id(&replies[0].1), id(&replies[1].1));
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/disable"),
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/enable"),
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{two}/switch"),
        None,
    )
    .await;
    let taken = r#"{"name":"one"}"#;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{two}/rename"),
        Some(taken),
    )
    .await;
    let first = r#"{"name":"first"}"#;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/rename"),
        Some(first),
    )
    .await;
    send(&bench, replies, "GET", "/v1/sessions", None).await;
    send(
        &bench,
        replies,
        "GET",
        &format!("/v1/sessions?account={one}"),
        None,
    )
    .await;
    send(&bench, replies, "GET", "/v1/quota", None).await;
    send(&bench, replies, "GET", "/v1/settings", None).await;
    let edits = format!(
        r#"{{"edits":[{{"edit":"priority","account":{two},"place":"first"}},{{"edit":"switch_threshold","ratio":0.9}}]}}"#
    );
    send(&bench, replies, "PATCH", "/v1/settings", Some(&edits)).await;
    send(&bench, replies, "POST", "/v1/server/reload", None).await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/cordon"),
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/release"),
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{one}/uncordon"),
        None,
    )
    .await;
    send(&bench, replies, "GET", "/v1/rules", None).await;
    send(&bench, replies, "GET", "/v1/reservations", None).await;
    send(&bench, replies, "GET", "/v1/routes/preview", None).await;
    let mut codex = marked("codex-one");
    codex.provider = tug_protocol::Provider::Codex;
    if let Some(identity) = codex.identity.as_mut() {
        identity.account_uuid = None;
        identity.org_uuid = None;
        identity.org_name = None;
        identity.codex_account_id = Some("acct-codex-1".to_owned());
        identity.codex_user_id = Some("user-codex-1".to_owned());
        identity.codex_plan_type = Some("plus".to_owned());
    }
    send(&bench, replies, "POST", "/v1/accounts", Some(&body(&codex))).await;
    // API-key account add and in-place key rotation: neither full key nor
    // prefix may appear in any reply or SSE event.
    let mut api_acct = new_account("api-one", "sk-ant-MARKED-APIKEY-1234567890", "");
    api_acct.auth_kind = tug_protocol::AuthKind::ApiKey;
    api_acct.credential.refresh_token = None;
    api_acct.credential.refresh_expires_at = None;
    api_acct.identity = None;
    api_acct.priority = Some(100);
    send(
        &bench,
        replies,
        "POST",
        "/v1/accounts",
        Some(&body(&api_acct)),
    )
    .await;
    let api_id = id(&replies.last().unwrap().1);
    let rotate_body = r#"{"api_key":"sk-ant-MARKED-ROTATED-9876543210"}"#;
    send(
        &bench,
        replies,
        "PUT",
        &format!("/v1/accounts/{api_id}/credential"),
        Some(rotate_body),
    )
    .await;
    send(
        &bench,
        replies,
        "PUT",
        &format!("/v1/accounts/{one}/credential"),
        Some(rotate_body),
    )
    .await;
    send(&bench, replies, "GET", "/v1/accounts", None).await;
    // Per-account routing, fleet upstream_proxy, and sx.api_key: passwords and
    // keys go in and never come out on success, refusal, settings, server, or
    // events. Loopback port 1 refuses immediately so nothing waits on a timer.
    send(
        &bench,
        replies,
        "PUT",
        &format!("/v1/accounts/{one}/routing"),
        Some(r#"{"routing":"socks5h://u:MARKED-ROUTINGPASS@127.0.0.1:1"}"#),
    )
    .await;
    send(
        &bench,
        replies,
        "PUT",
        &format!("/v1/accounts/{one}/routing"),
        Some(r#"{"routing":"https://u:MARKED-ROUTINGPASS@127.0.0.1:1"}"#),
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/routing/check",
        Some(r#"{"routing":"https://u:MARKED-ROUTINGPASS@127.0.0.1:1"}"#),
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/routing/check",
        Some(r#"{"routing":"socks5h://u:MARKED-ROUTINGPASS@127.0.0.1:1"}"#),
    )
    .await;
    send(
        &bench,
        replies,
        "PATCH",
        "/v1/settings",
        Some(
            r#"{"edits":[
                {"edit":"upstream_proxy","proxy":"http://corp:MARKED-UPSTREAMPASS@127.0.0.1:1"},
                {"edit":"sx_api_key","api_key":"MARKED-SXKEY-12345"},
                {"edit":"sx_mode","mode":"off"}
            ]}"#,
        ),
    )
    .await;
    send(&bench, replies, "GET", "/v1/accounts", None).await;
    send(&bench, replies, "GET", "/v1/settings", None).await;
    send(&bench, replies, "GET", "/v1/server", None).await;
    // Direct API calls (rejected host + unreachable upstream) must never leak
    // stored credentials, prefixes, or account secrets in problem replies.
    send(
        &bench,
        replies,
        "POST",
        "/v1/api",
        Some(r#"{"path":"https://evil.example/v1/models"}"#),
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        "/v1/api",
        Some(&format!(r#"{{"path":"/v1/models","account":{api_id}}}"#)),
    )
    .await;
    send(&bench, replies, "GET", "/v1/callback", None).await;
    send(&bench, replies, "POST", "/v1/callback/sync", None).await;
    send(&bench, replies, "POST", "/v1/callback/logout", None).await;
    send(&bench, replies, "GET", "/v1/clients", None).await;
    send(&bench, replies, "POST", "/v1/server/drain", None).await;
    send(&bench, replies, "POST", "/v1/server/undrain", None).await;
    send(
        &bench,
        replies,
        "GET",
        "/v1/usage?by=account&window=7d",
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "DELETE",
        &format!("/v1/accounts/{two}"),
        None,
    )
    .await;
    send(
        &bench,
        replies,
        "POST",
        &format!("/v1/accounts/{two}/enable"),
        None,
    )
    .await;

    let replies = &*replies;
    let statuses: Vec<u16> = replies.iter().map(|(_, reply)| reply.status).collect();
    assert_eq!(
        statuses,
        [
            201, 201, 409, 400, 400, 400, 405, 405, 200, 200, 201, 201, 404, 200, 200, 200, 409,
            200, 200, 200, 200, 200, 200, 200, 200, 200, 200, 200, 200, 200, 201, 201, 200, 409,
            200, 200, 400, 400, 200, 200, 200, 200, 200, 400, 502, 200, 200, 200, 200, 200, 200,
            200, 200, 404
        ]
    );
    for (route, reply) in replies {
        let text = searched(reply);
        for mark in MARKS {
            assert!(!text.contains(mark), "{route} gave {mark}: {text}");
        }
    }
    // The address is in an account's identity, where it belongs.
    assert!(String::from_utf8_lossy(&replies[0].1.body).contains("marked@example.com"));

    // Each launch's token is in the reply that registers it, and in no
    // other.
    let launches: Vec<(usize, Launch)> = replies
        .iter()
        .enumerate()
        .filter(|(_, (route, _))| route == "POST /v1/launches")
        .map(|(index, (_, reply))| (index, serde_json::from_slice(&reply.body).unwrap()))
        .collect();
    assert_eq!(launches.len(), 2);
    for (given, launch) in &launches {
        let token = launch.token.expose();
        for (index, (route, reply)) in replies.iter().enumerate() {
            let held = String::from_utf8_lossy(&reply.bytes).contains(token);
            assert_eq!(held, index == *given, "{route}");
        }
    }
    let end = format!("/v1/launches/{}/end", launches[0].1.id);
    let reply = bench.raw(&request("POST", &end, Some("{}"))).await;
    assert_eq!(reply.status, 204);
    assert!(reply.bytes.windows(4).all(|w| w != b"MARK"));

    // The stream ends with the API. It told of every change, and held no
    // secret and no address.
    bench.stop().await;
    let read = tokio::time::timeout(PATIENCE, following)
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&read);
    let kinds = [
        "account.added",
        "account.disabled",
        "account.renamed",
        "account.removed",
        "launch.registered",
        "settings.reloaded",
    ];
    for kind in kinds {
        assert!(
            text.contains(&format!("event: {kind}\n")),
            "no {kind}: {text}"
        );
    }
    for mark in MARKS {
        assert!(!text.contains(mark), "the stream gave {mark}: {text}");
    }
    for (_, launch) in &launches {
        assert!(!text.contains(launch.token.expose()));
    }
}

#[tokio::test]
async fn credit_admin_key_never_leaks_even_when_cost_report_401_echoes_it() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 2048];
        let _ = stream.read(&mut req_buf).await;
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"rejected MARKED-ADMINKEY-7777 in header"}}"#;
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let cfg = format!(
        "testing = true\n\
         [test]\n\
         cost_report_upstream = \"http://{addr}\"\n\
         [accounts.billing]\n\
         priority = 100\n\
         [accounts.billing.credit]\n\
         amount = 200\n\
         cycle_start = \"2026-11-01\"\n\
         admin_key = \"MARKED-ADMINKEY-7777\"\n"
    );
    let bench = Setup::new().config(&cfg).start().await;
    let api_add = AddAccount {
        name: "billing".to_owned(),
        provider: tug_protocol::Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::ApiKey,
        credential: tug_protocol::NewCredential {
            access_token: tug_protocol::Secret::new("sk-ant-MARKED-APIKEY-1"),
            refresh_token: None,
            expires_at: tug_protocol::Timestamp::from_unix_millis(0).unwrap(),
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        priority: Some(100),
        routing: None,
        upstream: None,
    };
    let created = bench
        .raw(&request("POST", "/v1/accounts", Some(&body(&api_add))))
        .await;
    assert_eq!(created.status, 201);

    bench.core.poll_credit_now().await;
    let _ = server.await;

    let mut replies = Vec::new();
    send(&bench, &mut replies, "GET", "/v1/accounts", None).await;
    send(&bench, &mut replies, "GET", "/v1/quota", None).await;
    send(&bench, &mut replies, "GET", "/v1/settings", None).await;
    send(&bench, &mut replies, "GET", "/v1/server", None).await;
    for (route, reply) in &replies {
        assert_eq!(reply.status, 200, "{route}");
        let raw = String::from_utf8_lossy(&reply.bytes);
        assert!(
            !raw.contains("MARKED-ADMINKEY"),
            "{route} leaked admin_key: {raw}"
        );
        assert!(
            !raw.contains("MARKED-APIKEY"),
            "{route} leaked api_key: {raw}"
        );
    }
    let accounts_json = String::from_utf8_lossy(&replies[0].1.body);
    assert!(
        accounts_json.contains("[admin key]"),
        "expected scrubbed admin key marker in error message: {accounts_json}"
    );
    bench.stop().await;
}
