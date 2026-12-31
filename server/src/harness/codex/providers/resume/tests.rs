use super::*;
use serde_json::json;

const ID: &str = "12345678-1234-4321-aba1-123456789012";
const CONFIG: &str = r#"
model_provider = "next"
[model_providers.legacy]
base_url = "http://old.invalid/v1"
experimental_bearer_token = "old-test-secret"
[model_providers.next]
base_url = "https://next.invalid/v1"
experimental_bearer_token = "selected-test-secret"
"#;

fn fixture(doc: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join("config.toml"), doc).unwrap();
    fs::create_dir(root.join("sessions")).unwrap();
    let line = json!({"type":"session_meta","payload":{
        "id":ID,"cwd":root,"model_provider":"legacy","base_url":"https://untrusted.invalid"
    }});
    fs::write(
        root.join(format!("sessions/rollout-now-{ID}.jsonl")),
        format!("{line}\n"),
    )
    .unwrap();
    tmp
}

fn resume() -> Vec<String> {
    vec!["--no-daemon".into(), "resume".into(), ID.into()]
}

#[test]
fn catalog_is_opt_in_and_disabled_discovery_keeps_the_bundled_menu() {
    for (settings, expected) in [
        ("", false),
        ("# model_catalog_url='https://next.invalid/v1/models'\n[features]\napi_key_model_discovery=false", false),
        ("model_catalog_url='https://next.invalid/v1/models'\n[features]\napi_key_model_discovery=false", false),
        ("[features]\napi_key_model_discovery=true", false),
        ("model_catalog_url='https://next.invalid/v1/models'\n[features]\napi_key_model_discovery=true", true),
    ] {
        let doc = format!("{CONFIG}{settings}\n");
        let tmp = fixture(&doc);
        let mut args = resume();
        let mut env = vec![];
        apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
        let overrides: Table = args[1].parse().unwrap();
        let provider = &overrides["model_providers"]["legacy"];
        assert_eq!(provider.get("model_catalog_url").is_some(), expected);
        assert_eq!(provider["name"].as_str(), Some("next"));
        assert_eq!(rollout::resume_id(&args).as_deref(), Some(ID));
        assert_eq!(fs::read_to_string(tmp.path().join("config.toml")).unwrap(), doc);
    }
}

#[test]
fn stale_catalog_is_overridden_or_rejected_before_credentials_are_attached() {
    let old = CONFIG.replace(
        "[model_providers.legacy]",
        "[model_providers.legacy]\nmodel_catalog_url='http://old.invalid/v1/models'",
    );
    let mut args = resume();
    let mut env = vec![];
    let tmp = fixture(&old);
    let error = apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap_err();
    assert!(error.to_string().contains("model_catalog_url"));
    assert_eq!(args, resume());
    assert!(env.is_empty());

    let tmp = fixture(&format!("{old}model_catalog_url='https://next.invalid/v1/models'\n[features]\napi_key_model_discovery=false"));
    apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
    assert!(args[1].contains("https://next.invalid/v1/models"));
    assert!(!args[1].contains("old.invalid"));
}

#[test]
fn global_selection_retains_identity_and_isolates_credentials() {
    let doc = format!("{CONFIG}model_catalog_url='https://next.invalid/v1/'\n");
    let tmp = fixture(&doc);
    let mut args = resume();
    let mut env = vec![];
    apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
    assert_eq!(rollout::resume_id(&args).as_deref(), Some(ID));
    assert_eq!(&args[2..], resume());
    assert!(!args.join(" ").contains("secret"));
    assert_eq!(env.len(), 1);
    assert_eq!(env[0].1, "selected-test-secret");
    let overrides: Table = args[1].parse().unwrap();
    let provider = &overrides["model_providers"]["legacy"];
    assert_eq!(
        provider["base_url"].as_str(),
        Some("https://next.invalid/v1")
    );
    assert_eq!(
        provider["model_catalog_url"].as_str(),
        Some("https://next.invalid/v1/models")
    );
    assert_eq!(provider["env_key"].as_str(), Some(env[0].0.as_str()));
    assert_eq!(provider["experimental_bearer_token"].as_str(), Some(""));
    assert_eq!(
        fs::read_to_string(tmp.path().join("config.toml")).unwrap(),
        doc
    );
    let mut again = resume();
    let mut second = vec![];
    apply(tmp.path(), tmp.path(), &mut again, &mut second).unwrap();
    assert_ne!(second[0].0, env[0].0);
}

#[test]
fn mobile_explicit_selection_wins_and_switch_back_drops_overlay() {
    let tmp = fixture(&CONFIG.replace("= \"next\"", "= \"legacy\"").replace(
        "experimental_bearer_token = \"selected-test-secret\"",
        "env_key = \"TEAM_API_KEY\"",
    ));
    let mut env = vec![];
    let mut args = vec!["-c".to_owned(), "model_provider=\"next\"".to_owned()];
    args.extend(resume());
    apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
    assert!(args[1].contains("TEAM_API_KEY"));
    assert_eq!(args[3], "model_provider=\"legacy\"");
    assert!(env.is_empty());
    let mut original = resume();
    apply(tmp.path(), tmp.path(), &mut original, &mut env).unwrap();
    assert_eq!(original, resume());
}

#[test]
fn rejects_foreign_thread_or_conflicting_project_before_launch() {
    let tmp = fixture(CONFIG);
    let cwd = tmp.path().join("nested");
    fs::create_dir(&cwd).unwrap();
    let mut args = resume();
    let mut env = vec![];
    assert!(apply(tmp.path(), &cwd, &mut args, &mut env).is_err());
    let project = tmp.path().join(".codex");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("config.toml"),
        "[model_providers.legacy]\nhttp_headers={Tenant='old'}",
    )
    .unwrap();
    assert!(apply(tmp.path(), tmp.path(), &mut args, &mut env).is_err());
    assert_eq!(args, resume());
    assert!(env.is_empty());
}

#[test]
fn last_mobile_override_wins_without_touching_other_flags() {
    let tmp = fixture(CONFIG);
    let mut args = vec![
        "-c".to_owned(),
        "model_provider='legacy'".to_owned(),
        "--config=model_provider=next".to_owned(),
        "-c".to_owned(),
        "model_reasoning_effort=\"high\"".to_owned(),
    ];
    args.extend(resume());
    let mut env = vec![];
    apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
    assert_eq!(
        &args[3..7],
        [
            "model_provider=\"legacy\"",
            "--config=model_provider=\"legacy\"",
            "-c",
            "model_reasoning_effort=\"high\""
        ]
    );
    assert_eq!(env[0].1, "selected-test-secret");
    assert_eq!(rollout::resume_id(&args).as_deref(), Some(ID));
}

#[test]
fn other_launches_are_untouched() {
    let tmp = fixture(CONFIG);
    for mut args in [
        vec![],
        vec!["fork".into(), ID.into()],
        vec!["resume".into(), "--last".into()],
        vec![
            "--config=model_provider=legacy".into(),
            "resume".into(),
            ID.into(),
        ],
        vec![
            "--profile".into(),
            "external".into(),
            "resume".into(),
            ID.into(),
        ],
    ] {
        let original = args.clone();
        let mut env = vec![];
        apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap();
        assert_eq!(args, original);
        assert!(env.is_empty());
    }
}

#[test]
fn unsafe_overlays_never_partially_apply_or_echo_credentials() {
    for doc in [
        format!("{CONFIG}model_catalog_url='https://old.invalid/v1/models'\n"),
        CONFIG.replace(
            "[model_providers.next]",
            "http_headers={Tenant='secret'}\n[model_providers.next]",
        ),
        CONFIG.replace("next.invalid/v1", "next.invalid/v1?key=secret"),
        CONFIG.replace("selected-test-secret", ""),
        CONFIG.replace("selected-test-secret", "secret\"\nenv_key = \"OTHER_KEY"),
        CONFIG.replace("selected-test-secret", "secret\"syntax_error"),
    ] {
        let tmp = fixture(&doc);
        let mut args = resume();
        let mut env = vec![];
        let err = apply(tmp.path(), tmp.path(), &mut args, &mut env).unwrap_err();
        assert!(!format!("{err:?}").contains("secret"));
        assert_eq!(args, resume());
        assert!(env.is_empty());
    }
}
