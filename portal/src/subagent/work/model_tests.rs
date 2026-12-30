use super::*;
use crate::{config::PortalConfig, subagent::profiles::ModelSelection};
use axum::response::IntoResponse;

#[test]
fn request_distinguishes_omission_reset_and_selection_and_rejects_routes() {
    let profile = ModelSelection {
        provider: "saved".into(),
        model: "small".into(),
    };
    let read = |body| {
        serde_json::from_value::<FollowUp>(body)
            .map(|request| request.model.resolve(Some(&profile)))
    };
    assert_eq!(
        read(json!({"message":"next"})).unwrap().as_ref(),
        Some(&profile)
    );
    assert_eq!(
        read(json!({"message":"next","modelSelection":null})).unwrap(),
        None
    );
    let explicit = json!({"provider":"other", "model":"large"});
    let result = read(json!({"message":"next","modelSelection":explicit})).unwrap();
    assert_eq!(json!(result), explicit);
    for key in [
        "api_key", "apiKey", "base_url", "baseUrl", "api", "endpoint", "heartEnv",
    ] {
        let mut unsafe_profile = explicit.clone();
        unsafe_profile[key] = json!("untrusted");
        assert!(read(json!({"message":"next","modelSelection":unsafe_profile})).is_err());
        assert!(serde_json::from_value::<Retry>(json!({"modelSelection":unsafe_profile})).is_err());
        assert!(serde_json::from_value::<NewWork>(
            json!({"brief":"start","scene_id":"s","workdir":"/","modelSelection":unsafe_profile})
        )
        .is_err());
    }
}

#[test]
fn resolves_only_an_exact_live_profile_and_persists_just_its_identity() {
    let path = std::env::temp_dir().join(format!("profiles-{}.toml", Uuid::new_v4()));
    let config = r#"[[subagent.profiles]]
id = "saved"
provider = "portal-custom"
model = "small"
base_url = "http://localhost:9876/v1"
api = "openai-completions"
api_key = "test-private-key"
"#;
    fs::write(&path, config).unwrap();
    let load = |profile: &ModelSelection| {
        PortalConfig::load_with_catalog(path.to_str().unwrap())
            .unwrap()
            .1
            .resolve(Some(profile))
    };
    let mut profile = ModelSelection {
        provider: "saved".into(),
        model: "large".into(),
    };
    assert!(load(&profile).is_err());
    profile.model = "small".into();
    assert_eq!(
        load(&profile).unwrap().api_key.as_deref(),
        Some("test-private-key")
    );
    assert!(json!(load(&profile).unwrap().profile)
        .get("heartEnv")
        .is_none());
    let task = TaskRecord {
        model_selection: Some(profile.clone()),
        ..Default::default()
    };
    let saved = json!(task);
    assert_eq!(
        saved["modelSelection"],
        json!({"provider":"saved","model":"small"})
    );
    assert!(!saved.to_string().contains("test-private-key"));
    assert_eq!(
        serde_json::from_value::<TaskRecord>(saved)
            .unwrap()
            .model_selection
            .as_ref(),
        Some(&profile)
    );
    assert!(json!(TaskRecord::default()).get("modelSelection").is_none());
    fs::write(&path, config.repeat(2)).unwrap();
    assert!(load(&profile).is_err());
    fs::write(&path, config.replace("saved", "removed")).unwrap();
    assert!(load(&profile).is_err());
    fs::remove_file(path).unwrap();
}

#[test]
fn empty_model_id_is_only_valid_for_the_saved_gateway_default() {
    let config = r#"
default_profile = "saved"
[[profiles]]
id = "saved"
self_hosted = true
provider = "portal-custom"
model = ""
base_url = "http://localhost:9876/v1"
api = "openai-completions"
api_key = "test-key"
"#;
    let catalog = |text: &str| toml::from_str::<crate::config::SubagentCatalog>(text).unwrap();
    let choice = catalog(config).resolve(None).unwrap();
    assert!(choice.managed_default);
    assert_eq!(choice.model.as_deref(), Some(""));
    assert!(json!(choice.profile)["heartEnv"].is_string());
    for provider in ["saved", "self-hosted"] {
        assert!(catalog(config)
            .resolve(Some(&ModelSelection {
                provider: provider.into(),
                model: String::new(),
            }))
            .is_err());
    }
    for invalid in [
        config.replace("self_hosted = true", "self_hosted = false"),
        config.replace("portal-custom", "openai"),
        config.replace("openai-completions", "openai-responses"),
        config.replace("test-key", ""),
        config.replace("model = \"\"", ""),
        config.replace("model = \"\"", "model = \" \""),
    ] {
        assert!(catalog(&invalid).resolve(None).is_err());
    }
}

#[test]
fn gateway_accepts_an_unsaved_id_without_reusing_custom_keys() {
    let custom = r#"[[subagent.profiles]]
id = "custom"
provider = "portal-custom"
model = "saved"
base_url = "http://localhost:9876/custom"
api = "openai-completions"
api_key = "custom-key"
"#;
    let gateway = r#"
provider = "portal-custom"
model = "initial"
base_url = "http://localhost:9876/loom"
api = "openai-completions"
api_key = "loom-key"
"#;
    let path = std::env::temp_dir().join(format!("gateway-{}.toml", Uuid::new_v4()));
    let resolve = |config: &str, id: &str| {
        fs::write(&path, config).unwrap();
        PortalConfig::load_with_catalog(path.to_str().unwrap())
            .unwrap()
            .1
            .resolve(Some(&ModelSelection {
                provider: "self-hosted".into(),
                model: id.into(),
            }))
    };
    assert!(resolve(custom, "other").is_err());
    for source in [
        "[subagent.self_hosted_gateway]",
        "[[subagent.profiles]]\nid='saved'\nself_hosted=true",
    ] {
        let config = format!("{custom}{source}{gateway}");
        let choice = resolve(&config, "other").unwrap();
        assert_eq!(choice.model.as_deref(), Some("other"));
        assert_eq!(choice.api_key.as_deref(), Some("loom-key"));
        let expected = if std::env::var("HEART_PORTAL_MODEL_ENV").as_deref() == Ok("cn") {
            "cn"
        } else {
            "pre"
        };
        assert_eq!(json!(choice.profile)["heartEnv"], expected);
        assert!(resolve(&config, " ").is_err());
        assert!(resolve(&config, "invalid id").is_err());
        assert!(resolve(&config, &"模".repeat(256)).is_ok());
        assert!(resolve(&config, &"模".repeat(257)).is_err());
    }
    fs::remove_file(path).unwrap();
}

async fn finished(host: &ToolHost, receipt: &Value, status: &str) -> String {
    let id = receipt["task_id"].as_str().unwrap();
    let outcome = host
        .subagent
        .wait(&[id], Duration::from_secs(25), true, None)
        .await
        .unwrap();
    assert_eq!(outcome["completed"][0]["status"], status, "{outcome}");
    id.to_owned()
}

/// Use Desktop's actual bundled SDK with an ephemeral, loopback-only model server.
#[tokio::test]
#[ignore = "set PORTAL_TEST_RUNTIME to a prepared Desktop portal-runtime directory"]
async fn parallel_profiles_and_model_changes_use_private_pi_workers() {
    let runtime = PathBuf::from(std::env::var_os("PORTAL_TEST_RUNTIME").unwrap());
    let root = std::env::temp_dir().join(format!("pi-profiles-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let route_request = {
        let requests = requests.clone();
        let arrived = arrived.clone();
        let release = release.clone();
        move |Path(route): Path<String>, headers: HeaderMap, Json(body): Json<Value>| async move {
            let auth = headers["authorization"].to_str().unwrap().to_owned();
            requests
                .lock()
                .await
                .push((route.clone(), auth, body.clone()));
            if route == "default" {
                arrived.notify_one();
                release.notified().await;
            }
            if route == "reject" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {"message": "fixture failure for fixture-private-reject"}
                    })),
                )
                    .into_response();
            }
            let event = json!({"id":"fixture","object":"chat.completion.chunk","created":1,"model":body["model"],
                "choices":[{"index":0,"delta":{"role":"assistant","content":format!("## Result\nReply from {route}")},"finish_reason":"stop"}]});
            (
                [("Content-Type", "text/event-stream")],
                format!("data: {event}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    };
    let server = Router::new()
        .route("/{route}/v1/chat/completions", post(route_request))
        .route("/google/v1beta/models/shared-name:streamGenerateContent", post(|headers: HeaderMap| async move {
            assert_eq!(headers["x-goog-api-key"], "fixture-private-google");
            let event = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"## Result\nReply from Google"}]},"finishReason":"STOP"}]});
            ([("Content-Type", "text/event-stream")], format!("data: {event}\n\n"))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let path = root.join("portal.toml");
    let model = |route: &str| {
        format!("provider='portal-custom'\nmodel='shared-name'\nbase_url='http://{address}/{route}/v1'\napi='openai-completions'\napi_key='fixture-private-{route}'\nthinking='off'\n")
    };
    let configure = |default: &str| {
        let mut text = format!("[subagent]\ninherit_model=true\nmax_concurrent=3\ndefault_profile='{default}'\n[subagent.model]\n{}", model(default));
        for route in ["default", "left", "right", "reject"] {
            text.push_str(&format!(
                "[[subagent.profiles]]\nid='{route}'\n{}",
                model(route)
            ));
        }
        text.push_str(&format!(
            "[[subagent.profiles]]\nid='gateway'\nself_hosted=true\n{}",
            model("gateway")
        ));
        text.push_str(&format!(
            "[[subagent.profiles]]\nid='keyless'\nprovider='portal-custom'\nmodel='shared-name'\nbase_url='http://{address}/keyless/v1'\napi='openai-completions'\nthinking='off'\n"
        ));
        for (id, path) in [("google", "google"), ("versioned", "google/v1beta/")] {
            text.push_str(&format!(
                "[[subagent.profiles]]\nid='{id}'\nprovider='portal-custom'\nmodel='shared-name'\nbase_url='http://{address}/{path}'\napi='google-generative-ai'\napi_key='fixture-private-google'\nthinking='off'\n"
            ));
        }
        fs::write(&path, &text).unwrap();
        text
    };
    configure("default");
    let mut config = PortalConfig::load(path.to_str().unwrap()).unwrap();
    config.security.workspace_root = root.clone();
    config.kits_enabled = false;
    config.subagent.state_dir = Some(root.join("state").display().to_string());
    config.subagent.command = Some(vec![
        runtime
            .join(if cfg!(windows) {
                "node/bin/node.exe"
            } else {
                "node/bin/node"
            })
            .display()
            .to_string(),
        runtime
            .join("pi/node_modules/@mariozechner/pi-coding-agent/dist/cli.js")
            .display()
            .to_string(),
    ]);
    let state = WorkState {
        host: ToolHost::new(&config),
        token: "test-capability".into(),
        uploads: Default::default(),
    };
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer test-capability".parse().unwrap());
    let mut fallback = headers.clone();
    fallback.insert("x-work-gateway-default", "1".parse().unwrap());
    let selection = |id: &str| json!({"provider":id,"model":"shared-name"});
    let start = |route: &str| {
        let mut body =
            json!({"workdir":root,"scene_id":"main","brief":format!("private-work-{route}")});
        if route != "default" {
            body["modelSelection"] = selection(route);
        }
        create(
            State(state.clone()),
            fallback.clone(),
            Json(serde_json::from_value(body).unwrap()),
        )
    };
    let (left, right) = tokio::join!(start("left"), start("right"));
    let Json(left) = left.unwrap();
    let Json(right) = right.unwrap();
    let left_id = finished(&state.host, &left, "done").await;
    finished(&state.host, &right, "done").await;
    assert_ne!(left["session_file"], right["session_file"]);
    assert_eq!(left["modelSelection"], selection("left"));
    assert_eq!(right["modelSelection"], selection("right"));
    assert_eq!(state.host.subagent.model_config(), config.subagent.model);
    let next = |id: String, body| {
        follow_up(
            State(state.clone()),
            Path(id),
            fallback.clone(),
            Json(serde_json::from_value(body).unwrap()),
        )
    };
    let Json(switched) = next(
        left_id,
        json!({"message":"change model","modelSelection":selection("right")}),
    )
    .await
    .unwrap();
    let switched_id = finished(&state.host, &switched, "done").await;
    assert_eq!(switched["session_file"], left["session_file"]);
    let Json(inherited) = next(switched_id, json!({"message":"keep model"}))
        .await
        .unwrap();
    assert_eq!(inherited["modelSelection"], selection("right"));
    let inherited_id = finished(&state.host, &inherited, "done").await;
    // Hold an inference open on A. Both a new run and an explicit reset
    // must reach the new default B before the original worker can finish.
    let Json(held) = start("default").await.unwrap();
    assert!(held.get("modelSelection").is_none());
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .unwrap();
    let config_text = configure("right");
    let Json(fresh) = start("default").await.unwrap();
    assert!(fresh.get("modelSelection").is_none());
    finished(&state.host, &fresh, "done").await;
    let Json(reset) = next(
        inherited_id,
        json!({"message":"default model","modelSelection":null}),
    )
    .await
    .unwrap();
    assert!(reset.get("modelSelection").is_none());
    finished(&state.host, &reset, "done").await;
    assert_eq!(reset["session_file"], left["session_file"]);
    let held_id = held["task_id"].as_str().unwrap();
    assert!(state
        .host
        .subagent
        .ledger
        .lock()
        .await
        .task(held_id)
        .unwrap()
        .status()
        .is_open());
    release.notify_one();
    finished(&state.host, &held, "done").await;
    assert_eq!(state.host.subagent.model_config(), config.subagent.model);
    let Json(failed) = start("reject").await.unwrap();
    let failed_id = finished(&state.host, &failed, "failed").await;
    let status = state
        .host
        .subagent
        .status(Some(&failed_id), None, None)
        .await
        .unwrap();
    assert_eq!(status["error"], "400 fixture failure for [redacted]");
    let Json(repeated) = retry(
        State(state.clone()),
        Path(failed_id),
        headers.clone(),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(repeated["modelSelection"], selection("reject"));
    let failed_id = finished(&state.host, &repeated, "failed").await;
    let Json(retried) = retry(
        State(state.clone()),
        Path(failed_id),
        headers.clone(),
        json!({"modelSelection":selection("left")})
            .to_string()
            .into(),
    )
    .await
    .unwrap();
    finished(&state.host, &retried, "done").await;
    assert_eq!(retried["modelSelection"], selection("left"));
    for id in ["google", "versioned", "keyless"] {
        let Json(receipt) = start(id).await.unwrap();
        finished(&state.host, &receipt, "done").await;
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), config_text);
    let config_text = configure("gateway");
    let Json(gateway) = start("default").await.unwrap();
    assert!(gateway.get("modelSelection").is_none());
    finished(&state.host, &gateway, "done").await;
    let Json(explicit) = start("self-hosted").await.unwrap();
    let id = finished(&state.host, &explicit, "done").await;
    let Json(inherited) = next(id, json!({"message":"keep gateway ID"}))
        .await
        .unwrap();
    assert_eq!(inherited["modelSelection"], selection("self-hosted"));
    let id = finished(&state.host, &inherited, "done").await;
    let Json(reset) = next(id, json!({"message":"reset","modelSelection":null}))
        .await
        .unwrap();
    assert!(reset.get("modelSelection").is_none());
    let id = finished(&state.host, &reset, "done").await;
    // The catalog is available again. Do not inherit the previous turn's fallback.
    let Json(restored) = follow_up(
        State(state.clone()),
        Path(id),
        headers.clone(),
        Json(serde_json::from_value(json!({"message":"restored"})).unwrap()),
    )
    .await
    .unwrap();
    finished(&state.host, &restored, "done").await;
    let Json(rejected) = start("reject").await.unwrap();
    let id = finished(&state.host, &rejected, "failed").await;
    let Json(retried) = retry(
        State(state.clone()),
        Path(id),
        fallback,
        json!({"modelSelection":null}).to_string().into(),
    )
    .await
    .unwrap();
    assert!(retried.get("modelSelection").is_none());
    finished(&state.host, &retried, "done").await;
    let calls = requests.lock().await;
    assert_eq!(
        calls[11..]
            .iter()
            .map(|(route, _, body)| (route.as_str(), body["model"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        [
            ("gateway", ""),
            ("gateway", "shared-name"),
            ("gateway", "shared-name"),
            ("gateway", ""),
            ("gateway", "shared-name"),
            ("reject", "shared-name"),
            ("gateway", ""),
        ]
    );
    for (route, key, body) in calls.iter() {
        if route == "keyless" {
            assert_eq!(key, "Bearer portal-keyless");
        } else {
            assert_eq!(key, &format!("Bearer fixture-private-{route}"));
        }
        if route != "gateway" {
            assert_eq!(body["model"], "shared-name");
        }
        assert!(
            !(body.to_string().contains("private-work-left")
                && body.to_string().contains("private-work-right"))
        );
    }
    assert_eq!(calls[2].0, "right");
    assert!(calls[2].2.to_string().contains("private-work-left"));
    assert_eq!(calls[3].0, "right");
    assert_eq!(calls[4].0, "default");
    assert_eq!(calls[5].0, "right");
    assert_eq!(calls[6].0, "right");
    assert!(!calls[5].2.to_string().contains("private-work-left"));
    assert!(calls[6].2.to_string().contains("private-work-left"));
    assert_eq!(calls[8].0, "reject");
    assert_eq!(calls[9].0, "left");
    assert!(calls[9].2.to_string().contains("private-work-reject"));
    assert_eq!(fs::read_to_string(path).unwrap(), config_text);
    for file in walkdir::WalkDir::new(root.join("state"))
        .into_iter()
        .flatten()
        .filter(|f| f.file_type().is_file())
    {
        let body = fs::read(file.path()).unwrap();
        assert!(
            !String::from_utf8_lossy(&body).contains("fixture-private-"),
            "credential leaked in {:?}",
            file.path()
        );
    }
    state.host.subagent.shutdown().await;
    server.abort();
    fs::remove_dir_all(root).unwrap();
}
