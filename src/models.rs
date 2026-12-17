use crate::{Settings, accounts::Account, providers};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_OUTPUT: usize = 512 * 1024;

#[derive(Serialize)]
struct Model {
    id: String,
    label: String,
}

#[derive(Serialize)]
pub struct Catalog {
    source: &'static str,
    models: Vec<Model>,
}

fn model(id: &str, label: &str) -> Option<Model> {
    (!id.is_empty() && Settings::valid_model(id)).then(|| Model {
        id: id.into(),
        label: label
            .chars()
            .filter(|ch| !ch.is_control())
            .take(120)
            .collect(),
    })
}

async fn codex(binary: &Path, cwd: &Path, account: Option<&Account>) -> Result<Vec<Model>, String> {
    let mut command = providers::provider_command(binary, cwd, account)?;
    if account.is_some() {
        command.args(["-c", "cli_auth_credentials_store=\"file\""]);
    }
    let mut child = command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Could not start the Codex model catalog.")?;
    let mut stdin = child.stdin.take().ok_or("Codex input is unavailable.")?;
    let stdout = child.stdout.take().ok_or("Codex output is unavailable.")?;
    let mut stdout = BufReader::new(stdout.take(MAX_OUTPUT as u64));
    let mut buffer = String::new();
    async fn send(stdin: &mut tokio::process::ChildStdin, message: Value) -> Result<(), String> {
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .map_err(|_| "Codex closed its model catalog.")?;
        stdin
            .flush()
            .await
            .map_err(|_| "Codex closed its model catalog.".into())
    }
    async fn receive(
        stdout: &mut (impl AsyncBufReadExt + Unpin),
        buffer: &mut String,
        id: u64,
    ) -> Result<Value, String> {
        loop {
            buffer.clear();
            if stdout
                .read_line(buffer)
                .await
                .map_err(|_| "Could not read the Codex model catalog.")?
                == 0
            {
                return Err("Codex closed or exceeded the model catalog limit.".into());
            }
            if let Ok(reply) = serde_json::from_str::<Value>(buffer)
                && reply["id"].as_u64() == Some(id)
            {
                return reply
                    .get("result")
                    .cloned()
                    .ok_or("Codex could not provide its model catalog.".into());
            }
        }
    }
    send(&mut stdin, json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"relay","title":"Relay","version":env!("CARGO_PKG_VERSION")}}})).await?;
    receive(&mut stdout, &mut buffer, 1).await?;
    send(&mut stdin, json!({"method":"initialized","params":{}})).await?;
    let mut models = Vec::new();
    let mut cursor = Value::Null;
    for id in 2..6 {
        send(&mut stdin, json!({"id":id,"method":"model/list","params":{"limit":50,"includeHidden":false,"cursor":cursor}})).await?;
        let result = receive(&mut stdout, &mut buffer, id).await?;
        let list = result["data"]
            .as_array()
            .ok_or("Codex returned an unreadable model catalog.")?;
        models.extend(list.iter().filter_map(|item| {
            if item["hidden"] == true {
                return None;
            }
            let id = item["model"].as_str().or_else(|| item["id"].as_str())?;
            model(id, item["displayName"].as_str().unwrap_or(id))
        }));
        cursor = result["nextCursor"].clone();
        if !cursor.is_string() {
            break;
        }
    }
    Ok(models)
}

async fn catalog(
    agent: &str,
    path: Option<&Path>,
    cwd: &Path,
    account: Option<&Account>,
) -> Result<Catalog, String> {
    let (source, mut models) = match agent {
        "codex" => (
            "Codex CLI catalog",
            codex(
                path.ok_or("Install Codex CLI, then scan for agents.")?,
                cwd,
                account,
            )
            .await?,
        ),
        "claude" => (
            "Claude Code aliases · availability depends on your account",
            [("sonnet", "Sonnet"), ("opus", "Opus"), ("haiku", "Haiku")]
                .into_iter()
                .filter_map(|(id, name)| model(id, name))
                .collect(),
        ),
        "antigravity" => {
            let output = providers::process_observed(
                path.ok_or("Install Antigravity CLI, then scan for agents.")?,
                &["models"],
                cwd,
                String::new(),
                MAX_OUTPUT,
                None,
                account,
            )
            .await?;
            if !output.success {
                return Err("Antigravity could not list models. Check the account setup.".into());
            }
            let options = output
                .out
                .lines()
                .filter_map(|line| {
                    let line = line.trim_start();
                    let split = line.find(char::is_whitespace)?;
                    let (id, label) = line.split_at(split);
                    (id.contains('-') && (label.starts_with("  ") || label.starts_with('\t')))
                        .then(|| model(id, label.trim()))
                        .flatten()
                })
                .collect();
            ("Antigravity CLI catalog", options)
        }
        "ollama" => {
            let curl = providers::executable("curl").ok_or("Ollama model discovery needs curl.")?;
            let output = providers::process(
                &curl,
                &[
                    "--disable",
                    "--silent",
                    "--fail",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "8",
                    "http://127.0.0.1:11434/api/tags",
                ],
                cwd,
                String::new(),
                MAX_OUTPUT,
            )
            .await?;
            if !output.success {
                return Err("Start Ollama, then load its models again.".into());
            }
            let result: Value = serde_json::from_str(&output.out)
                .map_err(|_| "Ollama returned an unreadable model list.")?;
            let list = result["models"]
                .as_array()
                .ok_or("Ollama returned an unreadable model list.")?;
            (
                "Installed in Ollama",
                list.iter()
                    .filter_map(|item| {
                        let id = item["name"].as_str()?;
                        model(id, id)
                    })
                    .collect(),
            )
        }
        _ => return Err("Unknown agent.".into()),
    };
    let mut seen = HashSet::new();
    models.retain(|item| seen.insert(item.id.clone()));
    models.truncate(200);
    Ok(Catalog { source, models })
}

pub async fn discover_models(
    agent: &str,
    path: Option<&Path>,
    cwd: &Path,
    account: Option<&Account>,
) -> Result<Catalog, String> {
    tokio::time::timeout(Duration::from_secs(12), catalog(agent, path, cwd, account))
        .await
        .map_err(|_| "The model list timed out. Try again.".to_owned())?
}
