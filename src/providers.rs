use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, watch},
    time::timeout,
};

const LIMIT: usize = 2_000_000;
pub const IDS: [&str; 4] = ["codex", "claude", "antigravity", "ollama"];
pub const SPECS: [(&str, &str, &str); 4] = [
    ("Codex", "OpenAI", "codex"),
    ("Claude Code", "Anthropic", "claude"),
    ("Antigravity", "Google", "agy"),
    ("Ollama", "Local model", ""),
];

pub fn executable(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", env::consts::EXE_SUFFIX);
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&file))
        .find_map(|path| path.is_file().then(|| path.canonicalize().ok()).flatten())
}

pub fn discover() -> [Option<PathBuf>; 4] {
    SPECS.map(|(_, engine, command)| {
        let command = if engine == "Local model" {
            "ollama"
        } else {
            command
        };
        executable(command).or_else(|| native_install(command))
    })
}

#[cfg(windows)]
fn native_install(command: &str) -> Option<PathBuf> {
    let file = format!("{command}.exe");
    if let Some(path) = env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join(".local/bin").join(&file))
        .filter(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
    {
        return Some(path);
    }
    let local = PathBuf::from(env::var_os("LOCALAPPDATA")?);
    if command == "codex" {
        let root = local.join("OpenAI/Codex/bin");
        let direct = root.join(&file);
        if direct.is_file() {
            return direct.canonicalize().ok();
        }
        return std::fs::read_dir(root)
            .ok()?
            .take(64)
            .filter_map(Result::ok)
            .map(|entry| entry.path().join(&file))
            .filter_map(|path| {
                Some((
                    path.metadata().ok()?.modified().ok()?,
                    path.canonicalize().ok()?,
                ))
            })
            .filter(|(_, path)| path.is_file())
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, path)| path);
    }
    let folder = match command {
        "agy" => "Antigravity",
        "ollama" => "Ollama",
        "claude" => "ClaudeCode",
        _ => return None,
    };
    let path = local.join("Programs").join(folder).join(file);
    path.is_file().then(|| path.canonicalize().ok()).flatten()
}

#[cfg(not(windows))]
fn native_install(_command: &str) -> Option<PathBuf> {
    None
}

pub struct Output {
    pub success: bool,
    pub code: Option<i32>,
    pub out: String,
    pub error: String,
}

pub async fn process(
    path: &Path,
    args: &[&str],
    cwd: &Path,
    input: String,
    limit: usize,
) -> Result<Output, String> {
    process_observed(path, args, cwd, input, limit, None, None).await
}

pub(crate) fn provider_command(
    path: &Path,
    cwd: &Path,
    account: Option<&crate::accounts::Account>,
) -> Result<Command, String> {
    let mut command = Command::new(path);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    for (key, _) in env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("RELAY_CLAUDE_")
        {
            command.env_remove(&key);
        }
    }
    if let Some(account) = account {
        account.apply(&mut command)?;
    }
    command.current_dir(cwd).kill_on_drop(true);
    Ok(command)
}

pub(crate) async fn process_observed(
    path: &Path,
    args: &[&str],
    cwd: &Path,
    input: String,
    limit: usize,
    observer: Option<(&str, mpsc::Sender<&'static str>)>,
    account: Option<&crate::accounts::Account>,
) -> Result<Output, String> {
    let mut command = provider_command(path, cwd, account)?;
    let mut child = command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| err.to_string())?;
    let mut stdin = child.stdin.take().ok_or("CLI stdin unavailable")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("CLI stdout unavailable")?
        .take(limit as u64 + 1);
    let mut stdout = BufReader::new(stdout);
    let mut stderr = child
        .stderr
        .take()
        .ok_or("CLI stderr unavailable")?
        .take(limit as u64 + 1);
    let mut out = Vec::new();
    let mut error = Vec::new();
    let send = async move {
        if let Err(err) = stdin.write_all(input.as_bytes()).await {
            if !matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::InvalidInput
            ) {
                return Err(err);
            }
        }
        drop(stdin);
        Ok(())
    };
    let (_, (), ()) = tokio::try_join!(
        send,
        async {
            let mut previous = None;
            loop {
                let offset = out.len();
                if stdout.read_until(b'\n', &mut out).await? == 0 {
                    break;
                }
                if out.len() > limit {
                    return Err(std::io::Error::other("CLI output exceeded its limit"));
                }
                if let Some((agent, sender)) = &observer
                    && let Some(label) = activity_label(agent, &out[offset..])
                    && previous != Some(label)
                    && sender.try_send(label).is_ok()
                {
                    previous = Some(label);
                }
            }
            Ok(())
        },
        async {
            stderr.read_to_end(&mut error).await?;
            if error.len() > limit {
                return Err(std::io::Error::other(
                    "CLI diagnostics exceeded their limit",
                ));
            }
            Ok(())
        },
    )
    .map_err(|err| err.to_string())?;
    let status = child.wait().await.map_err(|err| err.to_string())?;
    Ok(Output {
        success: status.success(),
        code: status.code(),
        out: String::from_utf8_lossy(&out).into_owned(),
        error: String::from_utf8_lossy(&error).into_owned(),
    })
}

fn tool_activity(name: &str) -> &'static str {
    match name {
        "Read" | "Glob" | "Grep" | "read_file" | "view_file" | "list_dir" | "grep_search" => {
            "Inspecting project files"
        }
        "Edit" | "Write" | "MultiEdit" | "write_to_file" | "replace_file_content" => {
            "Editing project files"
        }
        "Bash" | "PowerShell" | "run_command" => "Running a command",
        _ => "Using a tool",
    }
}

fn activity_label(agent: &str, line: &[u8]) -> Option<&'static str> {
    let value = serde_json::from_slice::<Value>(line).ok()?;
    match agent {
        "codex" => match (value["type"].as_str()?, value["item"]["type"].as_str()) {
            ("turn.started", _) => Some("Provider started processing the task"),
            ("item.started", Some("command_execution")) => Some("Running a command"),
            ("item.completed", Some("command_execution")) => Some("Command finished"),
            ("item.started" | "item.completed", Some("file_change")) => {
                Some("Editing project files")
            }
            ("item.started", Some("mcp_tool_call" | "web_search")) => Some("Using a tool"),
            ("item.completed", Some("agent_message")) => Some("Provider is responding"),
            _ => None,
        },
        "claude" => match value["type"].as_str()? {
            "system" if value["subtype"] == "init" => Some("Provider started processing the task"),
            "assistant" => value["message"]["content"].as_array().and_then(|items| {
                items
                    .iter()
                    .find(|item| item["type"] == "tool_use")
                    .and_then(|item| item["name"].as_str().map(tool_activity))
                    .or_else(|| {
                        items
                            .iter()
                            .any(|item| item["type"] == "text")
                            .then_some("Provider is responding")
                    })
            }),
            _ => None,
        },
        "antigravity" => match value["event"].as_str()? {
            "init" => Some("Provider started processing the task"),
            "step_update" => {
                let step = &value["step_update"];
                match step["step_type"].as_str()? {
                    "tool" => step["tool_name"].as_str().map(tool_activity),
                    "agent_response" => Some("Provider is responding"),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

pub enum Outcome {
    Answer(String),
    Limit(String),
    Failure(String),
}

fn quota(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "usage_limit_reached",
        "rate_limit_error",
        "insufficient_quota",
        "resource_exhausted",
        "usage limit reached",
        "usage limit exceeded",
        "rate limit exceeded",
        "rate limit reached",
        "quota exceeded",
        "quota exhausted",
        "hit your limit",
        "hit your usage limit",
        "hit your plan limit",
        "you've hit your limit",
        "you've reached your usage limit",
        "you have reached your usage limit",
        "rate_limit_exceeded",
        "quota_exceeded",
        "too many requests",
        "http 429",
        "api error: 429",
        "status code 429",
    ]
    .iter()
    .any(|signal| value.contains(signal))
}

fn failure(detail: Option<&str>, output: &Output) -> Outcome {
    let text = format!(
        "{}\n{}",
        detail.unwrap_or(""),
        if output.success { "" } else { &output.error }
    );
    let summary: String = text.trim().chars().take(450).collect();
    if quota(&text) {
        Outcome::Limit(summary)
    } else if summary.is_empty() {
        Outcome::Failure("The CLI returned no usable result. Check sign-in and CLI version.".into())
    } else {
        Outcome::Failure(summary)
    }
}

fn interpret(agent: &str, output: Output) -> Outcome {
    let events = || {
        output
            .out
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    };
    if agent == "codex" {
        let mut answer = None;
        let mut failed = None;
        let mut completed = false;
        let mut limit_failure = None;
        for event in events() {
            match event["type"].as_str() {
                Some("item.completed") if event["item"]["type"] == "agent_message" => {
                    answer = event["item"]["text"].as_str().map(str::to_owned);
                }
                Some("turn.failed" | "error") => {
                    let detail = event["error"]["message"]
                        .as_str()
                        .or(event["message"].as_str())
                        .unwrap_or("");
                    let code = event["error"]["code"].as_str().unwrap_or("");
                    if quota(detail) || quota(code) {
                        limit_failure = Some(format!("{code} {detail}"));
                    }
                    failed = Some(detail.to_owned());
                }
                Some("turn.completed") => completed = true,
                _ => {}
            }
        }
        if output.success
            && completed
            && failed.is_none()
            && let Some(text) = answer.filter(|text| !text.trim().is_empty())
        {
            return Outcome::Answer(text);
        }
        return failure(limit_failure.as_deref().or(failed.as_deref()), &output);
    }
    let envelope = if agent == "antigravity" {
        events()
            .filter(|line| line["event"] == "result")
            .last()
            .map(|line| line["result"].clone())
    } else {
        events()
            .filter(|event| event["type"] == "result")
            .last()
            .or_else(|| serde_json::from_str(&output.out).ok())
    }
    .unwrap_or(Value::Null);
    if agent == "claude" {
        let error = envelope["is_error"] == true;
        let answer = envelope["result"].as_str();
        if output.success
            && envelope["type"] == "result"
            && !error
            && let Some(text) = answer.filter(|text| !text.trim().is_empty())
        {
            if envelope["num_turns"] == 0 && quota(text) {
                return Outcome::Limit(text.chars().take(450).collect());
            }
            return Outcome::Answer(text.to_owned());
        }
        return failure(answer.filter(|_| error), &output);
    }
    if output.success
        && envelope["status"] == "SUCCESS"
        && let Some(text) = envelope["response"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
    {
        return Outcome::Answer(text.to_owned());
    }
    failure(envelope["error"].as_str(), &output)
}

async fn ollama(model: &str, prompt: String, cwd: &Path) -> Result<Outcome, String> {
    let curl = executable("curl").ok_or("Ollama needs curl on PATH.")?;
    let payload = json!({"model":model, "stream":false, "options":{"num_predict":4096}, "messages":[{"role":"user", "content":prompt}]});
    let result = process(
        &curl,
        &[
            "--disable",
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--connect-timeout",
            "5",
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            "--write-out",
            "\n%{http_code}",
            "http://127.0.0.1:11434/api/chat",
        ],
        cwd,
        payload.to_string(),
        LIMIT,
    )
    .await?;
    if !result.success {
        return Ok(failure(None, &result));
    }
    let (body, status) = result
        .out
        .rsplit_once('\n')
        .ok_or("Ollama returned an invalid response.")?;
    if status == "429" {
        return Ok(Outcome::Limit("Ollama returned HTTP 429.".into()));
    }
    if status != "200" {
        return Ok(Outcome::Failure(format!("Ollama returned HTTP {status}.")));
    }
    let data: Value = serde_json::from_str(body).map_err(|err| err.to_string())?;
    data["message"]["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(|text| Outcome::Answer(text.to_owned()))
        .ok_or_else(|| "Ollama returned no usable result.".to_owned())
}

pub async fn execute(
    agent: &str,
    path: Option<&Path>,
    model: &str,
    prompt: String,
    cwd: &Path,
    cancel: &mut watch::Receiver<bool>,
    activity: mpsc::Sender<&'static str>,
    account: Option<&crate::accounts::Account>,
) -> Result<Outcome, String> {
    let action = async {
        if agent == "ollama" {
            return ollama(model, prompt, cwd).await;
        }
        let path = path.ok_or("Provider binary is unavailable.")?;
        let (mut args, input): (Vec<&str>, String) = match agent {
            "codex" => (
                vec![
                    "--ask-for-approval",
                    "never",
                    "exec",
                    "--json",
                    "--sandbox",
                    "workspace-write",
                ],
                prompt,
            ),
            "claude" => (
                vec![
                    "--print",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--permission-mode",
                    "acceptEdits",
                    "--restricted",
                ],
                prompt,
            ),
            "antigravity" => (
                vec![
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--mode",
                    "default",
                    "--sandbox",
                ],
                format!("{}\n", json!({"event":"user","message":{"content":prompt}})),
            ),
            _ => return Err("Unknown provider.".into()),
        };
        if !model.is_empty() {
            args.extend(["--model", model]);
        }
        if agent == "codex" {
            if account.is_some() {
                args.splice(0..0, ["-c", "cli_auth_credentials_store=\"file\""]);
            }
            // Relay explicitly opens and restricts work to the selected project folder.
            // Permit ordinary folders while retaining Codex's workspace-write sandbox.
            if !cwd
                .ancestors()
                .any(|directory| directory.join(".git").exists())
            {
                args.push("--skip-git-repo-check");
            }
            args.push("-");
        }
        Ok(interpret(
            agent,
            process_observed(
                path,
                &args,
                cwd,
                input,
                LIMIT,
                Some((agent, activity)),
                account,
            )
            .await?,
        ))
    };
    tokio::select! {
        biased;
        _ = cancel.wait_for(|stop| *stop) => Err("Stop requested. Review the working tree for partial edits.".into()),
        result = timeout(Duration::from_secs(8 * 60), action) => result.map_err(|_| "The provider reached its eight-minute timeout.".to_owned())?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_classification_respects_provider_envelopes() {
        let error = Output {
            success: false,
            code: Some(1),
            out: json!({"type":"turn.failed","error":{"message":"usage_limit_reached"}})
                .to_string(),
            error: String::new(),
        };
        assert!(matches!(interpret("codex", error), Outcome::Limit(_)));
        let multiple = Output {
            success: false,
            code: Some(1),
            error: String::new(),
            out: format!(
                "{}\n{}",
                json!({"type":"error","error":{"code":"usage_limit_reached","message":"Try later"}}),
                json!({"type":"turn.failed","error":{"message":"Request failed"}})
            ),
        };
        assert!(matches!(interpret("codex", multiple), Outcome::Limit(_)));
        let answer = Output {
            success: true,
            code: Some(0),
            out: json!({"type":"result","result":"Report the quota exceeded error","num_turns":1})
                .to_string(),
            error: String::new(),
        };
        assert!(matches!(interpret("claude", answer), Outcome::Answer(_)));
    }

    #[test]
    fn streaming_activity_reports_tools_without_their_arguments() {
        let sample = br#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"private.txt"}}]}}"#;
        assert_eq!(
            activity_label("claude", sample),
            Some("Editing project files")
        );
        let codex =
            br#"{"type":"item.started","item":{"type":"command_execution","command":"example"}}"#;
        assert_eq!(activity_label("codex", codex), Some("Running a command"));
        let output = Output {
            success: true,
            code: Some(0),
            error: String::new(),
            out: format!(
                "{}\n{}",
                String::from_utf8_lossy(sample),
                json!({"type":"result","result":"Complete","num_turns":1})
            ),
        };
        assert!(matches!(interpret("claude", output), Outcome::Answer(text) if text == "Complete"));
    }
}
