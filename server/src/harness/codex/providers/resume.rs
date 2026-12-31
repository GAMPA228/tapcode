//! FarDock: Codex pins the provider ID at thread creation. Route that ID for this
//! process only. Neither the rollout nor a session's saved arguments hold the key.
use super::super::rollout;
use super::identifier;
use anyhow::{bail, ensure, Context, Result};
use std::{fs, io::ErrorKind, path::Path};
use toml::{Table, Value};
use toml_edit::InlineTable;

#[cfg(test)]
mod tests;

fn config(path: &Path) -> Result<Option<Table>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("无法读取 Codex 设置，未切换供应者"),
    };
    // TOML errors may contain lines with credentials.
    Ok(Some(
        text.parse()
            .ok()
            .context("Codex 设置格式错误，未切换供应者")?,
    ))
}

fn field<'a>(table: &'a Table, key: &str) -> Option<&'a str> {
    table.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

// Mobile profile arguments override the current provider in config.toml.
// Leave external CLI profiles, explicit provider tables and OSS launches alone.
fn selected<'a>(doc: &'a Table, args: &'a [String]) -> Option<(&'a str, Vec<usize>)> {
    let mut choice = None;
    let mut overrides = Vec::new();
    let mut it = args.iter().enumerate();
    while let Some((mut index, arg)) = it.next() {
        let pair = match arg.as_str() {
            "--" => break,
            "--oss" | "--profile" | "-p" | "--local-provider" => return None,
            "-c" | "--config" => {
                let (position, value) = it.next()?;
                index = position;
                value.as_str()
            }
            a if a.starts_with("--profile=") || a.starts_with("-p=") => return None,
            a => match a
                .strip_prefix("--config=")
                .or_else(|| a.strip_prefix("-c="))
            {
                Some(s) => s,
                None => continue,
            },
        };
        if let Some((key, value)) = pair.split_once('=') {
            match key.trim() {
                "model_provider" => {
                    choice = Some(value.trim().trim_matches(['"', '\'']));
                    overrides.push(index);
                }
                k if k.starts_with("model_providers") || k == "profile" => return None,
                _ => {}
            }
        }
    }
    choice
        .or_else(|| {
            let name = field(doc, "profile")?;
            doc.get("profiles")?
                .get(name)?
                .get("model_provider")?
                .as_str()
        })
        .or_else(|| field(doc, "model_provider"))
        .map(|id| (id, overrides))
}

fn simple(table: &Table) -> bool {
    ![
        "auth",
        "gateway_oauth",
        "aws",
        "credential_file",
        "http_headers",
        "env_http_headers",
        "query_params",
        "project_id",
        "location",
    ]
    .iter()
    .any(|k| table.contains_key(*k))
}

pub(crate) fn apply(
    home: &Path,
    cwd: &Path,
    args: &mut Vec<String>,
    env: &mut Vec<(String, String)>,
) -> Result<()> {
    let Some(id) = rollout::resume_id(args) else {
        return Ok(());
    };
    if env
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("CODEX_HOME"))
    {
        return Ok(());
    }
    let Some(doc) = config(&home.join("config.toml"))? else {
        return Ok(());
    };
    let Some((target, overrides)) = selected(&doc, args) else {
        return Ok(());
    };
    if identifier(target).is_err() {
        return Ok(());
    }
    let Some(providers) = doc.get("model_providers").and_then(Value::as_table) else {
        return Ok(());
    };
    let Some(source) = providers.get(target).and_then(Value::as_table) else {
        return Ok(());
    };
    let Some(path) = rollout::locate(home, &id) else {
        return Ok(());
    };
    let Some(meta) = rollout::session_meta(&path) else {
        return Ok(());
    };
    let Some(old) = meta["model_provider"].as_str() else {
        return Ok(());
    };
    if old == target || identifier(old).is_err() || rollout::side_thread(&meta) {
        return Ok(());
    }
    ensure!(
        meta["id"]
            .as_str()
            .and_then(crate::native::session_uuid)
            .as_ref()
            == Some(&id),
        "Codex 历史会话编号不符，未切换供应者"
    );
    let original = meta["cwd"].as_str().context("无法核对历史会话目录")?;
    ensure!(
        Path::new(original) == cwd
            || fs::canonicalize(original)
                .is_ok_and(|dir| fs::canonicalize(cwd).is_ok_and(|expected| dir == expected)),
        "历史会话目录与项目不符，未切换供应者"
    );

    // Codex deep-merges tables. Never inherit authentication headers, query
    // parameters or a second credential mechanism across different endpoints.
    ensure!(
        simple(source)
            && providers
                .get(old)
                .and_then(Value::as_table)
                .is_none_or(simple),
        "供应者含高级认证、请求头或查询参数，不能安全切换，请选原供应者或新建会话"
    );
    for dir in cwd.ancestors() {
        let project = dir.join(".codex");
        if project != home {
            if let Some(local) = config(&project.join("config.toml"))? {
                ensure!(
                    !local.contains_key("model_provider")
                        && local
                            .get("model_providers")
                            .is_none_or(|t| t.get(old).is_none() && t.get(target).is_none()),
                    "项目另有 Codex 供应者配置，未切换供应者"
                );
            }
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    let base = field(source, "base_url")
        .context("所选供应者没有 API 地址")?
        .trim_end_matches('/');
    let url = reqwest::Url::parse(base)
        .ok()
        .context("供应者 API 地址无效")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !base.chars().any(char::is_control)
            && field(source, "wire_api").is_none_or(|v| v == "responses"),
        "切换仅支持不含凭据、查询参数的 Responses 地址"
    );
    // Some mobile edits put the API root in both fields. Normalize that case
    // without ever forwarding the selected key to a different catalog host.
    let catalog = field(source, "model_catalog_url");
    if let Some(value) = catalog {
        let value = value.trim_end_matches('/');
        ensure!(
            value == base || value == format!("{base}/models"),
            "所选供应者另有模型目录地址，未切换供应者"
        );
    }
    // Codex merges the override into the pinned provider. Omitting this key
    // cannot erase an old endpoint, and an empty string is still a custom URL.
    let inherited_catalog = providers
        .get(old)
        .is_some_and(|provider| provider.get("model_catalog_url").is_some());
    ensure!(
        !inherited_catalog || catalog.is_some(),
        "原供应者仍配置了 model_catalog_url，续聊会继承旧地址。请先移除原供应者的该字段，或为所选供应者明确配置同源模型目录"
    );
    let discovery_disabled = doc
        .get("features")
        .and_then(|features| features.get("api_key_model_discovery"))
        .and_then(Value::as_bool)
        == Some(false);
    let bearer = field(source, "experimental_bearer_token");
    let var = field(source, "env_key");
    ensure!(
        source.get("requires_openai_auth").and_then(Value::as_bool) != Some(true)
            && bearer.is_some() != var.is_some(),
        "跨供应者续聊需要为所选供应者单独配置密钥或密钥环境变量"
    );
    let key = if let Some(name) = var {
        ensure!(
            name.bytes().enumerate().all(|(i, c)| c == b'_'
                || c.is_ascii_alphabetic()
                || (i > 0 && c.is_ascii_digit())),
            "密钥环境变量名无效"
        );
        name.to_owned()
    } else {
        format!("CODEX_RESUME_{}_API_KEY", uuid::Uuid::new_v4().simple())
    };
    let mut table = InlineTable::new();
    table.insert("name", target.into());
    table.insert("base_url", base.into());
    // Even with discovery disabled, the presence of a custom URL suppresses
    // Codex's bundled model list. Only override a stale URL when necessary.
    if catalog.is_some() && (!discovery_disabled || inherited_catalog) {
        table.insert("model_catalog_url", format!("{base}/models").into());
    }
    table.insert("wire_api", "responses".into());
    table.insert("requires_openai_auth", false.into());
    table.insert(
        "supports_websockets",
        source
            .get("supports_websockets")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .into(),
    );
    table.insert("experimental_bearer_token", "".into());
    table.insert("env_key", key.as_str().into());
    if let Some(secret) = bearer {
        env.push((key, secret.to_owned()));
    }
    // The TUI forwards explicit -c model_provider as a thread/resume selector.
    // It must also use the pinned ID or Codex rejects this request (-32600).
    for index in overrides {
        let prefix = if args[index].starts_with("--config=") {
            "--config="
        } else if args[index].starts_with("-c=") {
            "-c="
        } else {
            ""
        };
        args[index] = format!("{prefix}model_provider=\"{old}\"");
    }
    args.splice(
        0..0,
        ["-c".to_owned(), format!("model_providers.{old}={table}")],
    );
    Ok(())
}
