use std::collections::BTreeMap;

use llm_clients::openai::{audio, completions, decisions, images, responses};
use llm_clients::openrouter;
use llm_clients::{EndpointOverride, LlmApiError, RequestAuth, ScopedBearer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

async fn one_request_server(
    body: &'static str,
) -> (
    String,
    oneshot::Receiver<String>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (sender, receiver) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let read = stream.read(&mut buffer).await.expect("read");
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(headers_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..headers_end + 4]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if bytes.len() >= headers_end + 4 + content_length {
                    break;
                }
            }
        }
        let request = String::from_utf8(bytes).expect("UTF-8 request");
        let _ = sender.send(request);
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.expect("write");
    });
    (format!("http://{address}/v1"), receiver, task)
}

#[tokio::test(flavor = "current_thread")]
async fn default_openai_headers_preserve_each_clients_path_and_content_type() {
    for (kind, body, path, content_type) in [
        (
            "audio",
            r#"{"text":"ok"}"#,
            "/v1/audio/transcriptions",
            "multipart/form-data; boundary=",
        ),
        (
            "completions",
            r#"{"id":"chatcmpl_test","object":"chat.completion","created":1,"model":"test","choices":[]}"#,
            "/v1/chat/completions",
            "application/json",
        ),
        (
            "decisions",
            r#"{"answers":[]}"#,
            "/v1/decisions",
            "application/json",
        ),
        (
            "images",
            r#"{"data":[]}"#,
            "/v1/images/generations",
            "application/json",
        ),
        (
            "responses",
            r#"{"id":"resp_test","object":"response","status":"completed","output":[]}"#,
            "/v1/responses",
            "application/json",
        ),
    ] {
        let (base_url, request, server) = one_request_server(body).await;
        match kind {
            "audio" => {
                let mut config = audio::Config::new("test-key");
                config.base_url = base_url;
                config.organization = Some("org-test".into());
                config.project = Some("project-test".into());
                audio::Client::new(config)
                    .expect("client")
                    .create_transcription(audio::CreateTranscriptionRequest::new(
                        audio::AudioFile {
                            filename: "test.wav".into(),
                            mime: "audio/wav".into(),
                            bytes: b"RIFF".to_vec(),
                        },
                    ))
                    .await
                    .expect("transcription");
            }
            "decisions" | "images" => {
                let mut config = decisions::Config::new("test-key");
                config.base_url = base_url;
                config.organization = Some("org-test".into());
                config.project = Some("project-test".into());
                if kind == "decisions" {
                    decisions::Client::new(config)
                        .expect("client")
                        .create(&question(), None, None)
                        .await
                        .expect("decision");
                } else {
                    images::Client::new(config)
                        .expect("client")
                        .generate(&images::ImageRequest::default(), None, None)
                        .await
                        .expect("images");
                }
            }
            "completions" => {
                let mut config = completions::Config::new("test-key");
                config.base_url = base_url;
                config.organization = Some("org-test".into());
                config.project = Some("project-test".into());
                completions::Client::new(config)
                    .expect("client")
                    .create(completions::CreateCompletionRequest::user_text(
                        "test", "hello",
                    ))
                    .await
                    .expect("completion");
            }
            "responses" => {
                let mut config = responses::Config::new("test-key");
                config.base_url = base_url;
                config.organization = Some("org-test".into());
                config.project = Some("project-test".into());
                responses::Client::new(config)
                    .expect("client")
                    .create(responses::CreateResponseRequest::text("test", "hello"))
                    .await
                    .expect("response");
            }
            _ => unreachable!(),
        }
        let request = request
            .await
            .expect("captured request")
            .to_ascii_lowercase();
        let headers = request.split_once("\r\n\r\n").expect("headers").0;
        assert!(
            headers.starts_with(&format!("post {path} http/1.1")),
            "{kind}"
        );
        for header in [
            "authorization: bearer test-key",
            "openai-organization: org-test",
            "openai-project: project-test",
        ] {
            assert!(
                headers.lines().any(|line| line == header),
                "{kind}: {header}"
            );
        }
        assert!(
            headers
                .lines()
                .any(|line| line.starts_with(&format!("content-type: {content_type}"))),
            "{kind}"
        );
        server.await.expect("server");
    }
}

fn question() -> decisions::CreateDecisionRequest {
    decisions::CreateDecisionRequest {
        model: "test".into(),
        input: Vec::new(),
        questions: Vec::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn decisions_and_images_never_leave_the_route_or_its_credential() {
    let mut config = decisions::Config::new("must-not-leak");
    config.organization = Some("org-must-not-leak".to_owned());
    let openai = decisions::Client::new(config).expect("client");
    let router =
        openrouter::images::Client::new(openrouter::Config::new("must-not-leak")).expect("client");
    for (path, body) in [
        ("decisions", r#"{"answers":[]}"#),
        ("images", r#"{"data":[]}"#),
    ] {
        for auth in [RequestAuth::None, RequestAuth::Bearer("route-key")] {
            let (base_url, request, server) = one_request_server(body).await;
            let endpoint =
                EndpointOverride::from_parts(&base_url, &BTreeMap::new()).expect("endpoint");
            if path == "decisions" {
                openai
                    .create(&question(), Some(auth), Some(&endpoint))
                    .await
                    .expect("decision");
            } else {
                router
                    .create(&Default::default(), Some(auth), Some(&endpoint))
                    .await
                    .expect("images");
            }
            let request = request.await.expect("request").to_ascii_lowercase();
            assert!(request.starts_with(&format!("post /v1/{path} http/1.1")));
            assert!(!request.contains("must-not-leak"));
            assert_eq!(
                request.contains("authorization: bearer route-key"),
                auth != RequestAuth::None
            );
            assert_eq!(
                request.contains("authorization:"),
                auth != RequestAuth::None
            );
            server.await.expect("server");
        }
    }

    // Nothing goes to the default address without a credential for it.
    let keyless = decisions::Client::new(decisions::Config::without_api_key()).expect("client");
    for auth in [
        None,
        Some(RequestAuth::None),
        Some(RequestAuth::ScopedBearer(ScopedBearer::new(
            "token",
            "https://router.example/v1",
        ))),
    ] {
        assert!(matches!(
            keyless.create(&question(), auth, None).await,
            Err(LlmApiError::Configuration(_))
        ));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn completions_override_routes_auth_and_custom_headers_without_openai_defaults() {
    let (base_url, request, server) = one_request_server(
        r#"{"id":"chatcmpl_test","object":"chat.completion","created":1,"model":"router-model","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#,
    )
    .await;
    let mut config = completions::Config::new("deployment-openai-key");
    config.organization = Some("org-must-not-leak".to_owned());
    config.project = Some("project-must-not-leak".to_owned());
    let client = completions::Client::new(config).expect("client");
    let endpoint = EndpointOverride::from_parts(
        &base_url,
        &BTreeMap::from([("x-title".to_owned(), "Lightspeed".to_owned())]),
    )
    .expect("endpoint");

    client
        .create_with_transport(
            completions::CreateCompletionRequest::user_text("router-model", "hello"),
            Some(RequestAuth::ApiKey("universe-router-key")),
            Some(&endpoint),
        )
        .await
        .expect("completion");
    let request = request
        .await
        .expect("captured request")
        .to_ascii_lowercase();
    assert!(request.starts_with("post /v1/chat/completions http/1.1"));
    assert!(request.contains("authorization: bearer universe-router-key"));
    assert!(request.contains("x-title: lightspeed"));
    assert!(!request.contains("org-must-not-leak"));
    assert!(!request.contains("project-must-not-leak"));
    server.await.expect("server");
}

#[tokio::test(flavor = "current_thread")]
async fn anonymous_override_does_not_fall_back_to_the_client_api_key() {
    let (base_url, request, server) = one_request_server(
        r#"{"object":"list","data":[{"id":"local-model","object":"model","created":1,"owned_by":"local"}]}"#,
    )
    .await;
    let client =
        completions::Client::new(completions::Config::new("must-not-leak")).expect("client");
    let endpoint = EndpointOverride::from_parts(&base_url, &BTreeMap::new()).expect("endpoint");

    let models = client
        .list_models_with_transport(Some(RequestAuth::None), Some(&endpoint))
        .await
        .expect("models");
    assert_eq!(models.parsed.data[0].id, "local-model");
    let request = request
        .await
        .expect("captured request")
        .to_ascii_lowercase();
    assert!(request.starts_with("get /v1/models http/1.1"));
    assert!(!request.contains("authorization:"));
    assert!(!request.contains("must-not-leak"));
    server.await.expect("server");
}

#[tokio::test(flavor = "current_thread")]
async fn responses_override_uses_the_responses_path() {
    let (base_url, request, server) = one_request_server(
        r#"{"id":"resp_test","object":"response","status":"completed","output":[]}"#,
    )
    .await;
    let client = responses::Client::new(responses::Config::without_api_key()).expect("client");
    let endpoint = EndpointOverride::from_parts(&base_url, &BTreeMap::new()).expect("endpoint");
    let response = client
        .create_with_transport(
            responses::CreateResponseRequest::text("router-model", "hello"),
            Some(RequestAuth::ScopedBearer(ScopedBearer::new(
                "oauth-token",
                &base_url,
            ))),
            Some(&endpoint),
        )
        .await
        .expect("response");
    assert_eq!(response.parsed.id, "resp_test");
    let request = request
        .await
        .expect("captured request")
        .to_ascii_lowercase();
    assert!(request.starts_with("post /v1/responses http/1.1"));
    assert!(request.contains("authorization: bearer oauth-token"));
    server.await.expect("server");
}

#[tokio::test(flavor = "current_thread")]
async fn discovery_checks_the_actual_endpoint_before_using_a_scoped_bearer() {
    let mut config = responses::Config::without_api_key();
    config.base_url = "http://127.0.0.1:1/approved".to_owned();
    let openai = responses::Client::new(config).expect("OpenAI client");
    let auth = RequestAuth::ScopedBearer(ScopedBearer::new("token", "http://127.0.0.1:1/approved"));
    for url in [
        "http://127.0.0.1:2/approved",
        "http://127.0.0.1:1/approved-sibling",
        "http://127.0.0.1:1/approved/../outside",
    ] {
        let endpoint = EndpointOverride::from_parts(url, &BTreeMap::new()).expect("endpoint");
        assert!(
            matches!(
                openai
                    .list_models_with_transport(Some(auth), Some(&endpoint))
                    .await,
                Err(LlmApiError::Configuration(_))
            ),
            "{url}"
        );
    }

    let mut config = llm_clients::anthropic::messages::Config::without_api_key();
    config.base_url = "http://127.0.0.1:1/other".to_owned();
    let anthropic =
        llm_clients::anthropic::messages::Client::new(config).expect("Anthropic client");
    assert!(matches!(
        anthropic.list_models_with_auth(Some(auth)).await,
        Err(LlmApiError::Configuration(_))
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn model_requests_stop_at_redirects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let mut config = responses::Config::without_api_key();
    config.base_url = format!(
        "http://{}/models-api",
        listener.local_addr().expect("address")
    );
    let audience = config.base_url.clone();
    let client = responses::Client::new(config).expect("client");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("connection");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.expect("request headers"));
        }
        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /another-service\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.expect("redirect");
    });
    let error = client
        .list_models_with_auth(Some(RequestAuth::ScopedBearer(ScopedBearer::new(
            "token", &audience,
        ))))
        .await
        .expect_err("redirect is a provider response");
    assert!(matches!(error, LlmApiError::HttpStatus(ref error) if error.status == 302));
    server.await.expect("server");
}

#[tokio::test(flavor = "current_thread")]
async fn anonymous_auth_without_an_endpoint_is_rejected_before_io() {
    let completions = completions::Client::new(completions::Config::new("deployment-key"))
        .expect("completions client");
    let error = completions
        .list_models_with_transport(Some(RequestAuth::None), None)
        .await
        .expect_err("anonymous default OpenAI request must fail");
    assert!(matches!(error, llm_clients::LlmApiError::Configuration(_)));

    let responses =
        responses::Client::new(responses::Config::without_api_key()).expect("responses client");
    let error = responses
        .list_models_with_transport(Some(RequestAuth::None), None)
        .await
        .expect_err("anonymous default OpenAI request must fail");
    assert!(matches!(error, llm_clients::LlmApiError::Configuration(_)));
}

#[test]
fn endpoint_override_rejects_public_http_credentials_and_reserved_headers() {
    EndpointOverride::from_parts("http://[::1]:11434/v1", &BTreeMap::new())
        .expect("IPv6 loopback endpoint");
    for url in [
        "http://router.example/v1",
        "https://user:secret@router.example/v1",
        "https://router.example/v1?api-version=1",
    ] {
        assert!(
            EndpointOverride::from_parts(url, &BTreeMap::new()).is_err(),
            "{url}"
        );
    }
    assert!(
        EndpointOverride::from_parts(
            "https://router.example/v1",
            &BTreeMap::from([("authorization".to_owned(), "secret".to_owned())]),
        )
        .is_err()
    );
}
