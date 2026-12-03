//! Antigravity headless adapter. An invocation-local agent profile scopes its tools.
use crate::{
    agent::{Invocation, dream_source_tools, source_tools},
    config::{Config, Project, Provider},
    github, process, vaultite,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

fn server(config: &Config, project: &Project) -> Result<Map<String, Value>> {
    let bytes = std::fs::read(&config.agents.agy_mcp_config)
        .context("read agents.agy_mcp_config (Antigravity MCP JSON)")?;
    let value: Value = serde_json::from_slice(&bytes).context("invalid Antigravity MCP JSON")?;
    let name = project.mcp_server(&config.agents);
    let mut server = value["mcpServers"][name]
        .as_object()
        .cloned()
        .with_context(|| {
            format!(
                "{}: configured Antigravity MCP server {name} missing or invalid",
                project.id
            )
        })?;
    ensure!(
        server.get("disabled") != Some(&Value::Bool(true)),
        "{}: Antigravity MCP server {name} is disabled",
        project.id
    );
    if let Some(url) = server.remove("serverUrl") {
        server.insert("url".into(), url);
    }
    ensure!(
        ["command", "url"]
            .iter()
            .filter(|key| server
                .get(**key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()))
            .count()
            == 1,
        "{}: Antigravity MCP server {name} requires a command or streamable HTTP URL",
        project.id
    );
    Ok(server)
}

pub(crate) fn validate_source(config: &Config, project: &Project) -> Result<()> {
    server(config, project).map(|_| ())
}

pub(crate) fn poll_config(config: &Config, project: &Project) -> Result<toml::Value> {
    let mut server = server(config, project)?;
    let mut transport = Map::new();
    for key in ["command", "args", "cwd", "env", "url"] {
        if let Some(value) = server.remove(key) {
            transport.insert(key.into(), value);
        }
    }
    if let Some(headers) = server.remove("headers") {
        transport.insert("http_headers".into(), headers);
    }
    let transport =
        toml::Value::try_from(transport).context("invalid Antigravity MCP transport")?;
    if project.is_vaultite() {
        vaultite::validate_connection(&transport)?;
    }
    Ok(transport)
}

pub(crate) async fn validate(config: &Config) -> Result<()> {
    let timeout = Duration::from_secs(15);
    let executable = &config.agents.agy;
    let mut cmd = Command::new(executable);
    cmd.arg("--help");
    let output = process::run(cmd, "", timeout, &CancellationToken::new(), None)
        .await
        .context("run Antigravity CLI --help")?;
    ensure!(
        output.code == 0,
        "Antigravity CLI --help exited {}",
        output.code
    );
    let help = format!("{}\n{}", output.stdout, output.stderr);
    for flag in [
        "--agent",
        "--add-dir",
        "--disable-slash-commands",
        "--input-format",
        "--output-format",
        "--json-schema",
        "--model",
        "--settings",
        "--dangerously-skip-permissions",
    ] {
        ensure!(
            help.contains(flag),
            "installed Antigravity CLI lacks {flag}"
        );
    }
    ensure!(
        !config.uses_effort(Provider::Agy) || help.contains("--effort"),
        "installed Antigravity CLI lacks --effort"
    );
    let mut cmd = Command::new(executable);
    cmd.arg("models");
    process::checked(cmd, timeout)
        .await
        .context("check Antigravity CLI login")?;
    Ok(())
}

fn tool_profile(
    config: &Config,
    invocation: Invocation<'_>,
    name: &str,
) -> Result<(Value, Vec<String>)> {
    let mut connections = std::collections::BTreeMap::new();
    let mut add =
        |project: &Project, (reads, writes): (&[&'static str], &[&'static str])| -> Result<()> {
            let name = project.mcp_server(&config.agents);
            let mut entry = server(config, project)?;
            let tools: Vec<_> = reads.iter().chain(writes).copied().collect();
            entry.insert("name".into(), json!(name));
            entry.insert("enabledTools".into(), json!(tools));
            entry.remove("disabledTools");
            connections.insert(name.to_owned(), (entry, tools));
            Ok(())
        };
    match invocation {
        Invocation::Coordinator(projects) => {
            let mut projects = projects.to_vec();
            // Legacy Shortcut tool lists contain the API-backed detail tools too.
            projects.sort_by_key(|project| !project.shortcut_api());
            for project in projects.into_iter().filter(|p| !p.is_vaultite()) {
                add(project, source_tools(project))?;
            }
        }
        Invocation::Dream(project) if !project.is_vaultite() => {
            add(project, dream_source_tools(project))?
        }
        _ => {}
    }
    let allow = connections
        .iter()
        .flat_map(|(name, (_, tools))| tools.iter().map(move |tool| format!("mcp({name}/{tool})")))
        .collect();
    let worker = invocation.project().is_some();
    let tools: &[&str] = if worker {
        &["read_file", "edit_file", "write_file", "run_command"]
    } else {
        &["send_message"]
    };
    let profile = json!({
        "name": name,
        "description": "Tools for this Maistro invocation",
        "mainAgent": true,
        "subagent": false,
        "inheritCustomizations": false,
        "inheritMcp": false,
        "commandExecutionPolicy": if worker { "eager" } else { "off" },
        "tools": tools,
        "mcpServers": connections.into_values().map(|(entry, _)| entry).collect::<Vec<_>>(),
    });
    Ok((profile, allow))
}

pub(crate) async fn invoke(
    config: &Config,
    invocation: Invocation<'_>,
    prompt: &str,
    schema: Option<Value>,
    cancel: &CancellationToken,
) -> Result<Value> {
    let runtime = &config.orchestrator.runtime_dir;
    let logs = runtime.join("logs");
    std::fs::create_dir_all(&logs)?;
    let temporary = tempfile::Builder::new()
        .prefix("invocation-")
        .tempdir_in(runtime)?;
    let path = temporary.path();
    let (role, model, effort, repo, timeout) = invocation.settings(config, path);
    let invocation_id = uuid::Uuid::new_v4().simple();
    let name = format!("maistro-{invocation_id}");
    let log = logs.join(format!("{role}-{invocation_id}.jsonl"));
    let profiles = path.join(".agents/agents");
    std::fs::create_dir_all(&profiles)?;
    let (profile, allow) = tool_profile(config, invocation, &name)?;
    // JSON is valid YAML frontmatter and keeps credentials out of process arguments.
    std::fs::write(
        profiles.join(format!("{name}.md")),
        format!("---\n{profile}\n---\nFollow the supplied Maistro instructions.\n"),
    )?;
    let mut cmd = Command::new(&config.agents.agy);
    cmd.current_dir(path).env("GIT_TERMINAL_PROMPT", "0").args([
        "--agent",
        &name,
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--disable-slash-commands",
    ]);
    let project = invocation.project();
    if project.is_some() {
        cmd.arg("--add-dir")
            .arg(repo)
            .arg("--dangerously-skip-permissions");
    }
    let settings = json!({
        "agentMode": "",
        "enableTerminalSandbox": false,
        "permissions": {"allow": allow},
        "trustedWorkspaces": if project.is_some() { vec![path, repo] } else { vec![path] },
    });
    cmd.arg("--settings").arg(settings.to_string());
    if let Some(model) = model {
        cmd.args(["--model", model]);
    }
    if let Some(effort) = effort {
        cmd.args(["--effort", effort]);
    }
    if let Some(schema) = &schema {
        let schema_path = path.join("schema.json");
        std::fs::write(&schema_path, serde_json::to_vec(schema)?)?;
        cmd.arg("--json-schema").arg(schema_path);
    }
    github::configure_agent(&mut cmd, project, &config.agents.github_token_file)?;
    let input = match project {
        Some(_) => format!(
            "Run repository commands from {}.\n\n{prompt}",
            repo.display()
        ),
        None => prompt.to_owned(),
    };
    let input = format!(
        "{}\n",
        json!({"event": "user", "message": {"content": input}})
    );
    tracing::info!(role, model, configured_effort=effort.unwrap_or("inherited/default"), provider="agy", log=%log.display(), "agent starting");
    let result = process::run(cmd, &input, timeout, cancel, Some(&log))
        .await
        .with_context(|| {
            format!(
                "{role}: Antigravity agent failed; inspect {}",
                log.display()
            )
        })?;
    ensure!(
        result.code == 0,
        "{role}: Antigravity exited {}; inspect {}",
        result.code,
        log.display()
    );
    parse_result(&result.stdout, schema.is_some()).with_context(|| {
        format!(
            "{role}: invalid Antigravity result; inspect {}",
            log.display()
        )
    })
}

fn parse_result(stdout: &str, structured: bool) -> Result<Value> {
    let mut result = None;
    for line in stdout.lines() {
        let mut event: Value =
            serde_json::from_str(line).context("invalid Antigravity JSON event")?;
        if event["event"] == "result" {
            ensure!(result.is_none(), "multiple Antigravity results");
            ensure!(
                event["result"]["status"] == "SUCCESS",
                "Antigravity turn failed"
            );
            result = Some(if structured {
                let output = event["result"]["structured_output"].take();
                ensure!(
                    output.is_object(),
                    "Antigravity did not produce a structured result"
                );
                output
            } else {
                Value::Null
            });
        }
    }
    result.context("Antigravity did not complete its turn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_reply_requires_one_successful_antigravity_result() {
        let success = json!({"event": "result", "result": {"status": "SUCCESS", "structured_output": {"outcome": "completed"}}});
        let failed = json!({"event": "result", "result": {"status": "ERROR", "structured_output": {"outcome": "completed"}}});
        let unstructured = json!({"event": "result", "result": {"status": "SUCCESS"}});
        assert_eq!(
            parse_result(&format!("{{\"event\":\"init\"}}\n{success}\n"), true).unwrap()["outcome"],
            "completed"
        );
        assert!(
            parse_result(&unstructured.to_string(), false)
                .unwrap()
                .is_null()
        );
        for invalid in [
            String::new(),
            failed.to_string(),
            unstructured.to_string(),
            format!("{success}\n{success}"),
        ] {
            assert!(parse_result(&invalid, true).is_err());
        }
    }
}
