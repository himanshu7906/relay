use crate::memory::{ensure_regular_directory, file_safe, is_link};
use serde::Serialize;
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;

pub fn supported(agent: &str) -> bool {
    matches!(agent, "codex" | "claude" | "antigravity")
}

pub fn valid_name(name: &str) -> bool {
    (1..=30).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !matches!(
            name,
            "default"
                | "con"
                | "aux"
                | "prn"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        )
}

#[derive(Serialize)]
pub struct Choice {
    name: String,
    ready: bool,
    setup: String,
}

pub struct Account {
    agent: String,
    dir: PathBuf,
    key_env: String,
}

fn regular(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

pub fn create(base: &Path, agent: &str, name: &str) -> Result<(), String> {
    if !supported(agent) || !valid_name(name) {
        return Err("Use 1–30 lowercase letters, digits or hyphens for the profile name.".into());
    }
    if list(Some(base), agent).len() >= 30 {
        return Err("This provider already has 30 account profiles.".into());
    }
    ensure_regular_directory(base)?;
    let provider = base.join(agent);
    ensure_regular_directory(&provider)?;
    fs::create_dir(provider.join(name)).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            "That account profile already exists.".into()
        } else {
            "Could not create the account profile folder.".into()
        }
    })
}

pub fn list(base: Option<&Path>, agent: &str) -> Vec<Choice> {
    let Some(base) = base.filter(|path| regular(path)) else {
        return Vec::new();
    };
    if !supported(agent) {
        return Vec::new();
    }
    let provider = base.join(agent);
    if !regular(&provider) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(provider) else {
        return Vec::new();
    };
    let mut choices = entries
        .take(100)
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| {
            resolve(Some(base), agent, &name).map(|account| Choice {
                ready: account.auth().is_ok(),
                setup: account.setup(),
                name,
            })
        })
        .collect::<Vec<_>>();
    choices.sort_by(|a, b| a.name.cmp(&b.name));
    choices
}

pub fn resolve(base: Option<&Path>, agent: &str, name: &str) -> Option<Account> {
    let base = base?;
    if !supported(agent) || !valid_name(name) || !regular(base) {
        return None;
    }
    let provider = base.join(agent);
    let dir = provider.join(name);
    if !regular(&provider) || !regular(&dir) {
        return None;
    }
    Some(Account {
        agent: agent.into(),
        dir,
        key_env: format!(
            "RELAY_CLAUDE_{}_KEY",
            name.replace('-', "_").to_ascii_uppercase()
        ),
    })
}

impl Account {
    pub fn lease(&self, exclusive: bool) -> Result<fs::File, String> {
        let base = self
            .dir
            .parent()
            .and_then(Path::parent)
            .ok_or("Profile directory unavailable.")?;
        let locks = base.join(".locks");
        ensure_regular_directory(&locks)?;
        let name = self
            .dir
            .file_name()
            .ok_or("Profile name unavailable.")?
            .to_string_lossy();
        let path = locks.join(format!("{}-{name}.lock", self.agent));
        file_safe(&path)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|_| "Could not open the account lock.")?;
        if exclusive {
            lock.try_lock()
        } else {
            lock.try_lock_shared()
        }
        .map_err(|_| "This account is in use. Finish the run or sign-in first.")?;
        if !regular(&self.dir) {
            return Err("The account was removed.".into());
        }
        Ok(lock)
    }

    pub fn archive(&self) -> Result<PathBuf, String> {
        let base = self
            .dir
            .parent()
            .and_then(Path::parent)
            .ok_or("Profile directory unavailable.")?;
        let removed = base.join("Removed");
        ensure_regular_directory(&removed)?;
        let name = self
            .dir
            .file_name()
            .ok_or("Profile name unavailable.")?
            .to_string_lossy();
        let record = tempfile::Builder::new()
            .prefix(&format!("{}-{name}-", self.agent))
            .tempdir_in(removed)
            .map_err(|_| "Could not create the account recovery folder.")?;
        crate::move_item(&self.dir, &record.path().join("profile"))
            .map_err(|_| "Could not move the account to recovery.")?;
        Ok(record.keep().join("profile"))
    }

    pub fn restore(&self, archived: &Path) -> Result<(), String> {
        crate::move_item(archived, &self.dir)
            .map_err(|_| "Restore the profile from the Relay recovery folder.".into())
    }

    pub fn ready(&self) -> bool {
        self.auth().is_ok()
    }

    pub fn codex_sign_in(&self, executable: &Path) -> Result<tokio::process::Child, String> {
        if self.agent != "codex" {
            return Err("Use the setup instructions for this agent.".into());
        }
        let mut command = Command::new(executable);
        #[cfg(windows)]
        command.creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
        command
            .args(["-c", "cli_auth_credentials_store=\"file\"", "login"])
            .env("CODEX_HOME", &self.dir)
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .env_remove("CODEX_ACCESS_TOKEN")
            .current_dir(&self.dir)
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Could not launch Codex sign-in.".into())
    }

    fn credential_file(&self) -> PathBuf {
        self.dir.join(if self.agent == "codex" {
            "auth.json"
        } else {
            "application_default_credentials.json"
        })
    }

    fn auth(&self) -> Result<Option<OsString>, String> {
        if self.agent == "claude" {
            return env::var_os(&self.key_env)
                .filter(|key| !key.is_empty())
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "Set {} in the environment that launches Relay.",
                        self.key_env
                    )
                });
        }
        if !file_safe(&self.credential_file()).unwrap_or(false) {
            return Err(if self.agent == "codex" {
                "Sign in with Codex CLI in this profile first.".into()
            } else {
                "Set up Google Cloud Application Default Credentials for this profile first.".into()
            });
        }
        Ok(None)
    }

    fn setup(&self) -> String {
        match self.agent.as_str() {
            "codex" => {
                format!(
                    r#"In a separate terminal, set CODEX_HOME to {} and run codex -c 'cli_auth_credentials_store="file"' login."#,
                    self.dir.display()
                )
            }
            "claude" => format!(
                "Set {} to your Anthropic Console API key in the environment that launches Relay, then restart Relay.",
                self.key_env
            ),
            _ => format!(
                "Set CLOUDSDK_CONFIG to {} and generate this profile’s Google Cloud Application Default Credentials with gcloud auth application-default login. Use a Google Cloud project with Antigravity access.",
                self.dir.display()
            ),
        }
    }

    pub fn apply(&self, command: &mut Command) -> Result<(), String> {
        let auth = self.auth()?;
        match self.agent.as_str() {
            "codex" => {
                command.env("CODEX_HOME", &self.dir);
                for key in ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"] {
                    command.env_remove(key);
                }
            }
            "claude" => {
                command.env("CLAUDE_CONFIG_DIR", &self.dir);
                command.env(
                    "ANTHROPIC_API_KEY",
                    auth.ok_or("Claude account credentials are unavailable.")?,
                );
                for key in [
                    "ANTHROPIC_AUTH_TOKEN",
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                ] {
                    command.env_remove(key);
                }
            }
            _ => {
                command
                    .env("AGY_ADC_AUTH", "true")
                    .env("GOOGLE_APPLICATION_CREDENTIALS", self.credential_file());
                for key in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
                    command.env_remove(key);
                }
            }
        }
        Ok(())
    }
}
