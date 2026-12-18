#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod accounts;
#[cfg(target_os = "windows")]
mod desktop;
mod memory;
mod models;
mod providers;
mod sessions;
mod skills;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use chrono::Utc;
use memory::{EDITABLE, GLOBAL_NOTE, GitView, Memory, NOTE_LIMIT, clip, inspect, split_checkpoint};
use providers::{IDS, Outcome, SPECS};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sessions::{MAX_OPEN, Session, SessionStore};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc, watch},
};

type Api<T> = Result<T, ApiError>;
type ApiJson = Api<Json<Value>>;

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
fn error(code: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError(code, message.into())
}
fn internal(message: String) -> ApiError {
    error(StatusCode::INTERNAL_SERVER_ERROR, message)
}
fn conflict() -> ApiError {
    error(
        StatusCode::CONFLICT,
        "Wait for the current operation to finish.",
    )
}

#[derive(Clone, Deserialize, Serialize)]
struct Settings {
    order: Vec<String>,
    selected: String,
    enabled: Vec<String>,
    fallback: bool,
    model: String,
    #[serde(default)]
    models: BTreeMap<String, String>,
    #[serde(default)]
    accounts: BTreeMap<String, String>,
    #[serde(default, rename = "accountRouting")]
    account_routing: BTreeMap<String, AccountRouting>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct AccountRouting {
    automatic: bool,
    start_with_priority: bool,
    priority: Vec<AccountRoute>,
}

#[derive(Clone, Deserialize, Serialize)]
struct AccountRoute {
    name: String,
    eligible: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            order: IDS.map(str::to_owned).into(),
            selected: IDS[0].into(),
            enabled: Vec::new(),
            fallback: false,
            model: String::new(),
            models: BTreeMap::new(),
            accounts: BTreeMap::new(),
            account_routing: BTreeMap::new(),
        }
    }
}

impl Settings {
    fn valid(&self) -> bool {
        let order: HashSet<_> = self.order.iter().map(String::as_str).collect();
        let enabled: HashSet<_> = self.enabled.iter().map(String::as_str).collect();
        self.order.len() == IDS.len()
            && IDS.iter().all(|id| order.contains(id))
            && order.contains(self.selected.as_str())
            && enabled.len() == self.enabled.len()
            && enabled.is_subset(&order)
            && Self::valid_model(&self.model)
            && self
                .models
                .iter()
                .all(|(agent, model)| IDS.contains(&agent.as_str()) && Self::valid_model(model))
            && self.accounts.iter().all(|(agent, name)| {
                accounts::supported(agent) && (name.is_empty() || accounts::valid_name(name))
            })
            && self.account_routing.iter().all(|(agent, routing)| {
                let mut names = HashSet::new();
                accounts::supported(agent)
                    && routing.priority.len() <= 30
                    && routing
                        .priority
                        .iter()
                        .all(|item| accounts::valid_name(&item.name) && names.insert(&item.name))
            })
    }

    fn valid_model(model: &str) -> bool {
        model.len() <= 128
            && !model.starts_with('-')
            && model
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "_.:/-".contains(ch))
    }

    fn model_for(&self, agent: &str) -> &str {
        self.models.get(agent).map_or_else(
            || if agent == "ollama" { &self.model } else { "" },
            String::as_str,
        )
    }

    fn account_for(&self, agent: &str) -> &str {
        self.accounts.get(agent).map_or("", String::as_str)
    }

    fn eligible_accounts<'a>(
        &'a self,
        dir: &'a Option<PathBuf>,
        agent: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.account_routing
            .get(agent)
            .into_iter()
            .filter(|routing| routing.automatic)
            .flat_map(|routing| &routing.priority)
            .filter(|item| {
                item.eligible
                    && accounts::resolve(dir.as_deref(), agent, &item.name)
                        .is_some_and(|account| account.ready())
            })
            .map(|item| item.name.as_str())
    }

    fn first_account<'a>(&'a self, dir: &'a Option<PathBuf>, agent: &'a str) -> &'a str {
        if self
            .account_routing
            .get(agent)
            .is_some_and(|routing| routing.start_with_priority)
        {
            if let Some(first) = self.eligible_accounts(dir, agent).next() {
                return first;
            }
        }
        self.account_for(agent)
    }
}

struct RunTarget {
    agent: String,
    account: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Attempt {
    agent: String,
    outcome: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    account: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Run {
    status: String,
    task: String,
    agent: String,
    attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    detail: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    response: String,
}

struct Runtime {
    config: Settings,
    sessions: Vec<Session>,
    selected_session: i64,
    active_session: Option<i64>,
    cancel: Option<watch::Sender<bool>>,
    memory_error: String,
}

struct GitDisplay {
    latest: Option<(Instant, GitView)>,
    refresh_after: Instant,
    refreshing: bool,
    notice: Option<String>,
}

impl GitDisplay {
    fn new() -> Self {
        Self {
            latest: None,
            refresh_after: Instant::now(),
            refreshing: false,
            notice: None,
        }
    }

    fn update(&mut self, started: Instant, result: Result<GitView, String>) {
        if self
            .latest
            .as_ref()
            .is_some_and(|(observed, _)| *observed > started)
        {
            return;
        }
        self.refresh_after = Instant::now() + Duration::from_secs(3);
        match result {
            Ok(view) => {
                self.latest = Some((started, view));
                self.notice = None;
            }
            Err(detail) => {
                self.notice = Some(detail);
            }
        }
    }
}

struct App {
    root: PathBuf,
    git: Option<PathBuf>,
    host: String,
    origin: String,
    key: String,
    paths: RwLock<[Option<PathBuf>; 4]>,
    sign_in: Mutex<Option<SignIn>>,
    store: Memory,
    global_dir: Option<PathBuf>,
    accounts_dir: Option<PathBuf>,
    session_store: SessionStore,
    skills: skills::Skills,
    runtime: Mutex<Runtime>,
    display_git: Mutex<GitDisplay>,
}
type Shared = Arc<App>;

#[derive(Serialize)]
struct SignIn {
    name: String,
    status: &'static str,
}

fn provider_path(app: &App, agent: &str) -> Option<PathBuf> {
    let index = provider_index(agent)?;
    app.paths
        .read()
        .expect("provider registry")
        .get(index)?
        .clone()
}

fn provider_index(agent: &str) -> Option<usize> {
    IDS.iter().position(|id| *id == agent)
}
fn available(app: &App, config: &Settings, agent: &str) -> bool {
    provider_index(agent).is_some_and(|_| {
        if agent == "ollama" {
            !config.model_for(agent).is_empty()
        } else {
            provider_path(app, agent).is_some()
        }
    })
}

fn permitted(app: &App, request: &Request) -> bool {
    let read = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|text| text.to_str().ok())
    };
    let is_api = request.uri().path().starts_with("/api/");
    read("host") == Some(app.host.as_str())
        && (!is_api
            || (read("x-relay-key") == Some(app.key.as_str())
                && read("origin").is_none_or(|origin| origin == app.origin)))
}

async fn security(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let mut response = if permitted(&app, &request) {
        next.run(request).await
    } else {
        error(
            StatusCode::FORBIDDEN,
            "Open Relay using the full loopback URL printed at launch.",
        )
        .into_response()
    };
    headers(response.headers_mut());
    response
}

fn headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("cache-control", "no-store"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

fn asset(mime: &'static str, contents: &'static str) -> Response {
    ([(axum::http::header::CONTENT_TYPE, mime)], contents).into_response()
}
async fn index() -> Response {
    asset("text/html; charset=utf-8", include_str!("../ui/index.html"))
}
async fn script() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_str!("../ui/app.js"),
    )
}
async fn css() -> Response {
    asset("text/css; charset=utf-8", include_str!("../ui/style.css"))
}

#[derive(Deserialize)]
struct SessionQuery {
    session: Option<i64>,
}

#[derive(Deserialize)]
struct ChatQuery {
    session: i64,
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: i64,
}

async fn session_catalog(State(app): State<Shared>) -> ApiJson {
    Ok(Json(json!(
        app.session_store.summaries().await.map_err(internal)?
    )))
}

async fn chat_history(State(app): State<Shared>, Query(query): Query<ChatQuery>) -> ApiJson {
    if query.q.len() > 250 || query.offset < 0 || query.session < 1 {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid history request."));
    }
    let mut turns = app
        .session_store
        .history(query.session, &query.q, query.offset)
        .await
        .map_err(internal)?;
    let mut bytes = 0;
    let mut count = 0;
    for turn in turns.iter().take(10) {
        bytes += turn.task.len() + turn.response.len() + turn.detail.len();
        if count > 0 && bytes > 2_000_000 {
            break;
        }
        count += 1;
    }
    let more = turns.len() > count;
    turns.truncate(count);
    Ok(Json(json!({"turns":turns,"more":more})))
}

async fn list_skills(State(app): State<Shared>) -> ApiJson {
    Ok(Json(json!(app.skills.list().await.map_err(internal)?)))
}

async fn save_skill(State(app): State<Shared>, Json(skill): Json<skills::Skill>) -> ApiJson {
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    app.skills
        .save(&skill)
        .await
        .map_err(|detail| error(StatusCode::BAD_REQUEST, detail))?;
    Ok(Json(json!({"saved":true})))
}

#[derive(Deserialize)]
struct SkillKey {
    scope: String,
    name: String,
}

async fn remove_skill(State(app): State<Shared>, Json(key): Json<SkillKey>) -> ApiJson {
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    app.skills
        .remove(&key.scope, &key.name)
        .await
        .map_err(|detail| error(StatusCode::BAD_REQUEST, detail))?;
    Ok(Json(json!({"removed":true})))
}

async fn displayed_git(app: &Shared) -> (Option<GitView>, Option<String>) {
    let Some(binary) = app.git.clone() else {
        return (None, None);
    };
    let busy = app.runtime.lock().await.active_session.is_some();
    let mut cache = app.display_git.lock().await;
    let now = Instant::now();
    if !busy && !cache.refreshing && now >= cache.refresh_after {
        cache.refreshing = true;
        let app = app.clone();
        tokio::spawn(async move {
            let result = inspect(&binary, &app.root).await;
            let mut cache = app.display_git.lock().await;
            cache.refreshing = false;
            cache.update(now, result);
        });
    }
    (
        cache.latest.as_ref().map(|(_, view)| view.clone()),
        cache.notice.clone(),
    )
}

async fn state(State(app): State<Shared>, Query(query): Query<SessionQuery>) -> ApiJson {
    let (git, git_notice) = displayed_git(&app).await;
    let mut memory = app.store.stats().await.map_err(internal)?;
    let sign_in = json!(*app.sign_in.lock().await);
    let runtime = app.runtime.lock().await;
    memory["error"] = json!(runtime.memory_error);
    let providers: Vec<_> = IDS
        .iter()
        .zip(SPECS)
        .map(|(id, (name, engine, _))| {
            json!({
                "id":id,"name":name,"engine":engine,"available":available(&app,&runtime.config,id),
                "detected":provider_path(&app,id).is_some(),
                "accountProfiles":accounts::list(app.accounts_dir.as_deref(), id),
                "supportsAccounts":accounts::supported(id),
                "firstAccount":runtime.config.first_account(&app.accounts_dir, id)
            })
        })
        .collect();
    let id = query.session.unwrap_or(runtime.selected_session);
    let session = runtime
        .sessions
        .iter()
        .find(|session| session.id == id)
        .or_else(|| runtime.sessions.first())
        .ok_or_else(|| internal("No sessions are open.".into()))?;
    memory["sessionTurns"] = json!(
        app.session_store
            .context_counts(session.id)
            .await
            .map_err(internal)?
    );
    let tabs = runtime
        .sessions
        .iter()
        .map(Session::summary)
        .collect::<Vec<_>>();
    let current = session.run.as_ref().map(|run| {
        let mut visible = run.clone();
        if visible.response.len() > 32000 {
            visible.response = format!(
                "{}\n\n[Full response available in Chat history]",
                clip(&visible.response, 32000)
            );
        }
        visible
    });
    Ok(Json(
        json!({"project":app.root.file_name().unwrap_or_default().to_string_lossy(), "root":app.root,
        "config":runtime.config, "current":current, "session":session.id, "sessions":tabs,
        "turns":session.turns, "activity":session.activity, "started":session.started, "finished":session.finished,
        "activeSession":runtime.active_session,"busy":runtime.cancel.is_some(), "providers":providers,"signIn":sign_in,"memory":memory,"git":git,"gitNotice":git_notice,"gitEnabled":app.git.is_some()}),
    ))
}

async fn new_session(State(app): State<Shared>) -> ApiJson {
    let mut runtime = app.runtime.lock().await;
    if runtime.sessions.len() >= MAX_OPEN {
        return Err(error(
            StatusCode::CONFLICT,
            "Close a tab before opening another session.",
        ));
    }
    let session = app
        .session_store
        .insert(Session::default())
        .await
        .map_err(internal)?;
    let id = session.id;
    runtime.sessions.push(session);
    runtime.selected_session = id;
    Ok(Json(json!({"id":id})))
}

async fn close_session(State(app): State<Shared>, RoutePath(id): RoutePath<i64>) -> ApiJson {
    let mut runtime = app.runtime.lock().await;
    if runtime.active_session == Some(id) {
        return Err(error(
            StatusCode::CONFLICT,
            "Stop this session's task before closing its tab.",
        ));
    }
    let index = runtime
        .sessions
        .iter()
        .position(|item| item.id == id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "This session is already closed."))?;
    if runtime.sessions.len() == 1 {
        let replacement = app
            .session_store
            .insert(Session::default())
            .await
            .map_err(internal)?;
        runtime.sessions.push(replacement);
    }
    app.session_store.close(id).await.map_err(internal)?;
    runtime.sessions.remove(index);
    if runtime.selected_session == id {
        runtime.selected_session = runtime.sessions[index.min(runtime.sessions.len() - 1)].id;
    }
    Ok(Json(json!({"id":runtime.selected_session})))
}

async fn reopen_session(State(app): State<Shared>, Query(query): Query<SessionQuery>) -> ApiJson {
    let mut runtime = app.runtime.lock().await;
    if let Some(id) = query.session
        && runtime.sessions.iter().any(|session| session.id == id)
    {
        runtime.selected_session = id;
        return Ok(Json(json!({"id":id})));
    }
    if runtime.sessions.len() >= MAX_OPEN {
        return Err(error(
            StatusCode::CONFLICT,
            "Close a tab before reopening another session.",
        ));
    }
    let session = if let Some(id) = query.session {
        app.session_store.reopen_id(id).await
    } else {
        app.session_store.reopen().await
    }
    .map_err(internal)?
    .ok_or_else(|| error(StatusCode::NOT_FOUND, "There are no closed session tabs."))?;
    let id = session.id;
    runtime.sessions.push(session);
    runtime.selected_session = id;
    Ok(Json(json!({"id":id})))
}

#[derive(Deserialize)]
struct NoteQuery {
    name: String,
}
#[derive(Deserialize)]
struct Edit {
    value: String,
    revision: String,
}
#[derive(Deserialize)]
struct ArchiveQuery {
    q: String,
}

fn known(name: &str) -> bool {
    EDITABLE.contains(&name) || matches!(name, GLOBAL_NOTE | "JOURNAL.md" | "RELAY.md")
}

fn global_dir() -> Option<PathBuf> {
    env::var_os("LOCALAPPDATA")
        .or_else(|| env::var_os("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|base| base.join("Relay").join("Memory"))
}

fn global_note(dir: Option<&Path>) -> Result<memory::Note, String> {
    let dir = dir.ok_or("Relay could not locate the IDE memory folder.")?;
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !memory::is_link(&meta) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err("The IDE memory folder is unavailable.".into()),
    }
    memory::read_note_file(&dir.join(GLOBAL_NOTE))
}

async fn snapshot(app: &App, name: &str) -> ApiJson {
    if !known(name) {
        return Err(error(StatusCode::NOT_FOUND, "Unknown context file."));
    }
    let note = if name == GLOBAL_NOTE {
        global_note(app.global_dir.as_deref())
    } else {
        app.store.note(name).await
    }
    .map_err(internal)?;
    let mut result = json!(note);
    result["revision"] = Value::String(format!("{:x}", Sha256::digest(note.value.as_bytes())));
    Ok(Json(result))
}

async fn get_note(State(app): State<Shared>, Query(note): Query<NoteQuery>) -> ApiJson {
    snapshot(&app, &note.name).await
}

async fn put_note(
    State(app): State<Shared>,
    Query(note): Query<NoteQuery>,
    Json(edit): Json<Edit>,
) -> ApiJson {
    if !known(&note.name) {
        return Err(error(StatusCode::NOT_FOUND, "Unknown context file."));
    }
    if note.name != GLOBAL_NOTE && !EDITABLE.contains(&note.name.as_str()) {
        return Err(error(
            StatusCode::METHOD_NOT_ALLOWED,
            "Checkpoint views are generated by Relay.",
        ));
    }
    if edit.value.len() > NOTE_LIMIT {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Context files must be at most 128 KiB.",
        ));
    }
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    let global = app
        .global_dir
        .as_deref()
        .filter(|_| note.name == GLOBAL_NOTE);
    let _global_lock = if note.name == GLOBAL_NOTE {
        let dir = global
            .ok_or_else(|| internal("Relay could not locate the IDE memory folder.".into()))?;
        memory::ensure_regular_directory(dir).map_err(internal)?;
        let lock = dir.join("memory.lock");
        memory::file_safe(&lock).map_err(internal)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .map_err(|err| internal(err.to_string()))?;
        file.try_lock().map_err(|_| {
            error(
                StatusCode::CONFLICT,
                "IDE memory is being saved in another Relay window. Try again.",
            )
        })?;
        Some(file)
    } else {
        None
    };
    let Json(old) = snapshot(&app, &note.name).await?;
    if old["clipped"] == true || old["revision"] != edit.revision {
        return Err(error(
            StatusCode::CONFLICT,
            "The file changed on disk. Reload before saving.",
        ));
    }
    if let Some(dir) = global {
        memory::write_note_file(dir, GLOBAL_NOTE, &edit.value).map_err(internal)?;
    } else {
        app.store.write(&note.name, &edit.value).map_err(internal)?;
    }
    snapshot(&app, &note.name).await
}

async fn archive(State(app): State<Shared>, Query(query): Query<ArchiveQuery>) -> ApiJson {
    let query = query.q.trim();
    if query.is_empty() || query.chars().count() > 250 {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Enter a history query of 1 to 250 characters.",
        ));
    }
    let git = match &app.git {
        Some(binary) => inspect(binary, &app.root).await.map_err(internal)?,
        None => GitView::local_folder(),
    };
    Ok(Json(json!(
        app.store.archive(query, &git).await.map_err(internal)?
    )))
}

#[derive(Deserialize)]
struct TreeQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    q: String,
}

async fn files(State(app): State<Shared>, Query(query): Query<TreeQuery>) -> ApiJson {
    if query.q.len() > 250 {
        return Err(error(StatusCode::BAD_REQUEST, "Use a shorter search."));
    }
    tokio::task::spawn_blocking(move || list_folder(&app.root, &query))
        .await
        .map_err(|_| internal("Could not read the folder.".into()))?
}

fn list_folder(root: &Path, query: &TreeQuery) -> ApiJson {
    let start = if query.path.is_empty() {
        root.to_path_buf()
    } else {
        workspace_path(root, &query.path, true)?
    };
    let needle = query.q.to_lowercase();
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let mut pending = vec![(start, query.path.clone())];
    let mut visited = 0;
    let budget = if needle.is_empty() { 4000 } else { 25_000 };
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut clipped = false;
    'scan: while let Some((path, relative)) = pending.pop() {
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(_) if relative != query.path => continue,
            Err(_) => return Err(error(StatusCode::FORBIDDEN, "Could not read this folder.")),
        };
        for entry in entries {
            visited += 1;
            if visited > budget || files.len() + folders.len() >= 4000 || Instant::now() >= deadline
            {
                clipped = true;
                break 'scan;
            }
            let Ok(entry) = entry else { continue };
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            let child = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if !preview_path(&child) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if memory::is_link(&meta) {
                continue;
            }
            let matches = needle.is_empty() || child.to_lowercase().contains(&needle);
            if meta.is_dir() {
                if !needle.is_empty() {
                    pending.push((entry.path(), child.clone()));
                }
                if matches {
                    folders.push(child);
                }
            } else if meta.is_file() && matches {
                files.push(child);
            }
        }
    }
    files.sort_unstable();
    folders.sort_unstable();
    Ok(Json(
        json!({"files":files,"folders":folders,"clipped":clipped}),
    ))
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

fn preview_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= 1024 && !path.contains(['\\', ':', '\0']) &&
        Path::new(path).components().all(|part| matches!(part, Component::Normal(name)
            if !name.to_string_lossy().eq_ignore_ascii_case(".git") && !name.to_string_lossy().eq_ignore_ascii_case(".relay")))
}

fn unavailable_file() -> ApiError {
    error(
        StatusCode::NOT_FOUND,
        "This file is unavailable in the workspace.",
    )
}

fn protected_path(path: &Path) -> bool {
    path.components().any(|part| match part {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".relay")
        }
        _ => false,
    })
}

fn workspace_path(root: &Path, requested: &str, directory: bool) -> Api<PathBuf> {
    if !preview_path(requested) {
        return Err(unavailable_file());
    }

    let mut candidate = root.to_path_buf();
    let mut parts = Path::new(requested).components().peekable();
    while let Some(part) = parts.next() {
        candidate.push(part.as_os_str());
        let meta = candidate
            .symlink_metadata()
            .map_err(|_| unavailable_file())?;
        if memory::is_link(&meta)
            || if directory || parts.peek().is_some() {
                !meta.is_dir()
            } else {
                !meta.is_file()
            }
        {
            return Err(unavailable_file());
        }
    }
    let path = candidate.canonicalize().map_err(|_| unavailable_file())?;
    if !path
        .strip_prefix(root)
        .is_ok_and(|relative| !protected_path(relative))
    {
        return Err(unavailable_file());
    }
    Ok(path)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum TreeEdit {
    Create {
        path: String,
        name: String,
        folder: bool,
    },
    Rename {
        path: String,
        name: String,
        folder: bool,
    },
    Delete {
        path: String,
        folder: bool,
    },
}

fn tree_name(name: &str) -> Api<&str> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].into_iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if !preview_path(name)
        || name.ends_with(['.', ' '])
        || name.encode_utf16().count() > 255
        || name.contains(['/', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
        || reserved
    {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Enter a valid file or folder name with no path separators.",
        ));
    }
    Ok(name)
}

fn tree_item(root: &Path, path: &str, folder: bool) -> Api<PathBuf> {
    if path
        .split('/')
        .any(|name| name.is_empty() || name == "." || name == "..")
    {
        return Err(unavailable_file());
    }
    workspace_path(root, path, folder)
}

fn tree_io(err: std::io::Error) -> ApiError {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => {
            error(StatusCode::CONFLICT, "That name already exists.")
        }
        std::io::ErrorKind::PermissionDenied => {
            error(StatusCode::FORBIDDEN, "Windows denied access to this item.")
        }
        std::io::ErrorKind::NotFound => unavailable_file(),
        _ => internal(format!("Could not change the item. {err}")),
    }
}

#[cfg(windows)]
fn move_item(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = wide(source);
    let target = wide(target);
    // Both paths are NUL-terminated. MoveFileW refuses to replace a destination.
    if unsafe { MoveFileW(source.as_ptr(), target.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_item(source: &Path, target: &Path) -> std::io::Result<()> {
    match target.symlink_metadata() {
        Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => fs::rename(source, target),
        Err(err) => Err(err),
    }
}

fn moved_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}/{name}")
    }
}

async fn edit_tree(State(app): State<Shared>, Json(edit): Json<TreeEdit>) -> ApiJson {
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    match edit {
        TreeEdit::Create { path, name, folder } => {
            let name = tree_name(&name)?;
            let parent = if path.is_empty() {
                app.root.clone()
            } else {
                tree_item(&app.root, &path, true)?
            };
            let target = parent.join(name);
            if folder {
                fs::create_dir(&target).map_err(tree_io)?;
            } else {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(tree_io)?;
            }
            Ok(Json(json!({"path":moved_path(&path, name)})))
        }
        TreeEdit::Rename { path, name, folder } => {
            let name = tree_name(&name)?;
            let source = tree_item(&app.root, &path, folder)?;
            let parent = source.parent().ok_or_else(unavailable_file)?;
            if source.file_name().is_none_or(|old| old != name) {
                move_item(&source, &parent.join(name)).map_err(tree_io)?;
            }
            let relative = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            Ok(Json(json!({"path":moved_path(relative, name)})))
        }
        TreeEdit::Delete { path, folder } => {
            let source = tree_item(&app.root, &path, folder)?;
            let trash = app.store.trash_folder().map_err(internal)?;
            let record = tempfile::Builder::new()
                .prefix("item-")
                .tempdir_in(&trash)
                .map_err(tree_io)?;
            let payload = record.path().join("contents");
            fs::create_dir(&payload).map_err(tree_io)?;
            fs::write(record.path().join("original-path.txt"), &path).map_err(tree_io)?;
            let name = source.file_name().ok_or_else(unavailable_file)?;
            move_item(&source, &payload.join(name)).map_err(tree_io)?;
            let saved = record.keep();
            let location = saved
                .strip_prefix(&app.root)
                .map_err(|_| unavailable_file())?;
            Ok(Json(
                json!({"recovery":location.to_string_lossy().replace('\\', "/")}),
            ))
        }
    }
}

fn read_project_file(path: &Path) -> Api<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(NOTE_LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| unavailable_file())?;
    Ok(bytes)
}

fn file_snapshot(mut bytes: Vec<u8>) -> ApiJson {
    let clipped = bytes.len() > NOTE_LIMIT;
    bytes.truncate(NOTE_LIMIT);
    let text_only = || {
        error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "This file cannot be opened as UTF-8 text.",
        )
    };
    if bytes.contains(&0) {
        return Err(text_only());
    }
    let value = match std::str::from_utf8(&bytes) {
        Ok(value) => value,
        Err(err) if clipped && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).map_err(|_| text_only())?
        }
        Err(_) => return Err(text_only()),
    };
    let revision = (!clipped).then(|| format!("{:x}", Sha256::digest(&bytes)));
    Ok(Json(
        json!({"value":value,"clipped":clipped,"revision":revision}),
    ))
}

async fn preview(State(app): State<Shared>, Query(query): Query<FileQuery>) -> ApiJson {
    let path = workspace_path(&app.root, &query.path, false)?;
    file_snapshot(read_project_file(&path)?)
}

async fn save_file(
    State(app): State<Shared>,
    Query(query): Query<FileQuery>,
    Json(edit): Json<Edit>,
) -> ApiJson {
    if edit.value.len() > NOTE_LIMIT || edit.value.contains('\0') {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Files must be UTF-8 text of at most 128 KiB.",
        ));
    }
    let path = workspace_path(&app.root, &query.path, false)?;
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(error(
            StatusCode::CONFLICT,
            "Save after the active agent finishes.",
        ));
    }
    let save_error = || {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the file. Your edits are still in the editor.",
        )
    };
    let permissions = path
        .metadata()
        .map_err(|_| unavailable_file())?
        .permissions();
    if permissions.readonly() {
        return Err(error(
            StatusCode::FORBIDDEN,
            "This file is read-only on disk.",
        ));
    }
    let Json(snapshot) = file_snapshot(read_project_file(&path)?)?;
    if snapshot["revision"] != edit.revision {
        return Err(file_changed());
    }
    let mut replacement =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(unavailable_file)?)
            .map_err(|_| save_error())?;
    replacement
        .write_all(edit.value.as_bytes())
        .map_err(|_| save_error())?;
    replacement
        .as_file()
        .set_permissions(permissions)
        .map_err(|_| save_error())?;
    replacement.as_file().sync_all().map_err(|_| save_error())?;
    let latest = read_project_file(&path)?;
    if latest.len() > NOTE_LIMIT || format!("{:x}", Sha256::digest(&latest)) != edit.revision {
        return Err(file_changed());
    }
    replacement.persist(path).map_err(|_| save_error())?;
    file_snapshot(edit.value.into_bytes())
}

fn file_changed() -> ApiError {
    error(
        StatusCode::CONFLICT,
        "This file changed on disk. Copy any edits you want to keep before reloading.",
    )
}

async fn settings(State(app): State<Shared>, Json(next): Json<Settings>) -> ApiJson {
    if !next.valid() {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid provider settings."));
    }
    let mut runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    let record = json!(next);
    app.store
        .write("relay-settings.json", &record.to_string())
        .map_err(internal)?;
    runtime.config = next;
    Ok(Json(record))
}

#[derive(Deserialize)]
struct CreateAccount {
    agent: String,
    name: String,
}

async fn create_account(State(app): State<Shared>, Json(profile): Json<CreateAccount>) -> ApiJson {
    let dir = app
        .accounts_dir
        .as_deref()
        .ok_or_else(|| internal("Relay could not locate the account profile directory.".into()))?;
    accounts::create(dir, &profile.agent, &profile.name)
        .map_err(|detail| error(StatusCode::BAD_REQUEST, detail))?;
    Ok(Json(json!({"name":profile.name})))
}

async fn rescan_providers(State(app): State<Shared>) -> ApiJson {
    let paths = tokio::task::spawn_blocking(providers::discover)
        .await
        .map_err(|_| internal("Agent scan did not finish.".into()))?;
    let runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    *app.paths.write().expect("provider registry") = paths;
    Ok(Json(json!({"scanned":true})))
}

async fn model_catalog(State(app): State<Shared>, RoutePath(agent): RoutePath<String>) -> ApiJson {
    if provider_index(&agent).is_none() {
        return Err(error(StatusCode::NOT_FOUND, "Unknown agent."));
    }
    let name = app
        .runtime
        .lock()
        .await
        .config
        .first_account(&app.accounts_dir, &agent)
        .to_owned();
    let account = if name.is_empty() || agent == "claude" {
        None
    } else {
        Some(
            accounts::resolve(app.accounts_dir.as_deref(), &agent, &name).ok_or_else(|| {
                error(StatusCode::NOT_FOUND, "Set up the selected account first.")
            })?,
        )
    };
    let _lease = account
        .as_ref()
        .map(|profile| profile.lease(false))
        .transpose()
        .map_err(|message| error(StatusCode::CONFLICT, message))?;
    let binary = provider_path(&app, &agent);
    let result = models::discover_models(&agent, binary.as_deref(), &app.root, account.as_ref())
        .await
        .map_err(|message| error(StatusCode::BAD_GATEWAY, message))?;
    let mut json = json!(result);
    json["account"] = Value::String(name);
    Ok(Json(json))
}

async fn remove_account(State(app): State<Shared>, Json(profile): Json<CreateAccount>) -> ApiJson {
    let mut runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    let account = accounts::resolve(app.accounts_dir.as_deref(), &profile.agent, &profile.name)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "This account is no longer listed."))?;
    let _lease = account
        .lease(true)
        .map_err(|message| error(StatusCode::CONFLICT, message))?;
    let mut next = runtime.config.clone();
    if next.account_for(&profile.agent) == profile.name {
        next.accounts.remove(&profile.agent);
    }
    if let Some(routing) = next.account_routing.get_mut(&profile.agent) {
        routing.priority.retain(|entry| entry.name != profile.name);
    }
    let archived = account.archive().map_err(internal)?;
    let record = json!(next);
    if let Err(detail) = app.store.write("relay-settings.json", &record.to_string()) {
        let recovery = account.restore(&archived).err().unwrap_or_default();
        return Err(internal(format!(
            "Could not save the project’s account settings. {detail} {recovery}"
        )));
    }
    runtime.config = next;
    Ok(Json(json!({"removed":true,"config":record})))
}

async fn sign_in_account(State(app): State<Shared>, Json(profile): Json<CreateAccount>) -> ApiJson {
    if profile.agent != "codex" {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Use the setup instructions for this agent.",
        ));
    }
    let account = accounts::resolve(app.accounts_dir.as_deref(), "codex", &profile.name)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "Add the Codex account first."))?;
    let lease = account
        .lease(true)
        .map_err(|message| error(StatusCode::CONFLICT, message))?;
    let executable = provider_path(&app, "codex").ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "Install Codex CLI, then scan for agents.",
        )
    })?;
    let base = app
        .accounts_dir
        .as_deref()
        .ok_or_else(|| internal("Account directory is unavailable.".into()))?;
    let guard_path = base.join("codex-sign-in.lock");
    memory::file_safe(&guard_path).map_err(internal)?;
    let guard = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(guard_path)
        .map_err(|_| internal("Could not open the sign-in lock.".into()))?;
    guard.try_lock().map_err(|_| {
        error(
            StatusCode::CONFLICT,
            "Finish the Codex sign-in already in progress.",
        )
    })?;
    let mut status = app.sign_in.lock().await;
    let mut child = account.codex_sign_in(&executable).map_err(internal)?;
    *status = Some(SignIn {
        name: profile.name.clone(),
        status: "running",
    });
    drop(status);
    tokio::spawn(async move {
        let finished = tokio::time::timeout(Duration::from_secs(300), child.wait()).await;
        let complete = finished.is_ok_and(|status| status.is_ok_and(|result| result.success()))
            && account.ready();
        drop(child);
        *app.sign_in.lock().await = Some(SignIn {
            name: profile.name,
            status: if complete { "complete" } else { "incomplete" },
        });
        drop(guard);
        drop(lease);
    });
    Ok(Json(json!({"started":true})))
}
#[derive(Deserialize)]
struct Start {
    task: String,
    agent: String,
    session: Option<i64>,
}

fn persist(app: &App, run: &Run) -> Result<(), String> {
    let mut record = run.clone();
    record.detail.clear();
    record.response.clear();
    app.store
        .write("relay-run.json", &json!(record).to_string())
}

async fn start(
    State(app): State<Shared>,
    Json(request): Json<Start>,
) -> Api<(StatusCode, Json<Value>)> {
    let task = request.task.trim();
    if task.is_empty() || task.chars().count() > 8000 {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Enter a task of 1 to 8,000 characters.",
        ));
    }
    let mut runtime = app.runtime.lock().await;
    if runtime.cancel.is_some() {
        return Err(conflict());
    }
    let id = request.session.unwrap_or(runtime.selected_session);
    let config = runtime.config.clone();
    if !config.enabled.contains(&request.agent) || !available(&app, &config, &request.agent) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Enable an available provider first.",
        ));
    }
    let selected_skills = app.skills.context(task).await.map_err(internal)?;
    let mut provider_order = vec![request.agent.clone()];
    if config.fallback {
        provider_order.extend(
            config
                .order
                .iter()
                .skip_while(|id| *id != &request.agent)
                .skip(1)
                .filter(|id| config.enabled.contains(id) && available(&app, &config, id))
                .cloned(),
        );
    }
    let mut queue = Vec::new();
    for agent in provider_order {
        let first = config.first_account(&app.accounts_dir, &agent);
        for account in std::iter::once(first).chain(
            config
                .eligible_accounts(&app.accounts_dir, &agent)
                .filter(|name| *name != first),
        ) {
            queue.push(RunTarget {
                agent: agent.clone(),
                account: account.into(),
            });
        }
    }
    let run = Run {
        status: "running".into(),
        task: task.into(),
        model: config.model_for(&request.agent).into(),
        account: queue
            .first()
            .map_or_else(String::new, |target| target.account.clone()),
        agent: request.agent,
        attempts: Vec::new(),
        detail: String::new(),
        response: String::new(),
    };
    let (sender, receiver) = watch::channel(false);
    let previous = runtime
        .sessions
        .iter_mut()
        .find(|session| session.id == id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "This session is already closed."))?;
    let session = app
        .session_store
        .begin(previous, run.clone())
        .await
        .map_err(internal)?;
    if let Err(detail) = persist(&app, &run) {
        eprintln!("Could not update the legacy last-task record: {detail}");
    }
    let turns = session.turns.clone();
    *previous = session;
    runtime.selected_session = id;
    runtime.active_session = Some(id);
    runtime.cancel = Some(sender);
    drop(runtime);
    tokio::spawn(run_queue(
        app,
        id,
        run,
        queue,
        config,
        turns,
        selected_skills,
        receiver,
    ));
    Ok((StatusCode::ACCEPTED, Json(json!({"accepted":true}))))
}

async fn stop(State(app): State<Shared>) -> Json<Value> {
    let mut runtime = app.runtime.lock().await;
    let stopping = runtime
        .cancel
        .as_ref()
        .is_some_and(|sender| sender.send(true).is_ok());
    if stopping
        && let Some(id) = runtime.active_session
        && let Some(session) = runtime.sessions.iter_mut().find(|session| session.id == id)
    {
        session.event("", "Cancellation requested");
    }
    Json(json!({"stopping":stopping}))
}

async fn activity(app: &App, id: i64, agent: &str, label: &str) {
    if let Some(session) = app
        .runtime
        .lock()
        .await
        .sessions
        .iter_mut()
        .find(|session| session.id == id)
    {
        session.event(agent, label);
    }
}

async fn inspect_for_run(app: &App, id: i64, agent: &str) -> Result<GitView, String> {
    let Some(binary) = &app.git else {
        return Ok(GitView::local_folder());
    };
    let started = Instant::now();
    let first = inspect(binary, &app.root).await;
    let result = match first {
        Err(detail) if detail == "Git timed out." => {
            activity(
                app,
                id,
                agent,
                "Git is taking longer than expected. Retrying the workspace check.",
            )
            .await;
            inspect(binary, &app.root).await
        }
        other => other,
    };
    app.display_git.lock().await.update(started, result.clone());
    result
}

async fn run_queue(
    app: Shared,
    id: i64,
    mut run: Run,
    queue: Vec<RunTarget>,
    config: Settings,
    turns: Vec<Run>,
    selected_skills: String,
    mut cancel: watch::Receiver<bool>,
) {
    for (position, target) in queue.into_iter().enumerate() {
        if *cancel.borrow() {
            run.status = "stopped".into();
            break;
        }
        let same_provider = position > 0 && run.agent == target.agent;
        run.agent = target.agent;
        run.model = config.model_for(&run.agent).into();
        run.account = target.account;
        run.status = "running".into();
        run.detail.clear();
        if let Some(session) = app
            .runtime
            .lock()
            .await
            .sessions
            .iter_mut()
            .find(|session| session.id == id)
        {
            session.run = Some(run.clone());
            if let Err(detail) = app.session_store.save(session).await {
                run.status = "failed".into();
                run.detail = format!("Could not persist the next attempt: {detail}");
                break;
            }
        }
        let phase = if position == 0 {
            "Reading project context"
        } else if same_provider {
            "Taking over with the next account. Reading the latest project state."
        } else {
            "Taking over. Reading the latest project state."
        };
        activity(&app, id, &run.agent, phase).await;
        if !run.account.is_empty() {
            activity(
                &app,
                id,
                &run.agent,
                &format!("Using account profile {}", run.account),
            )
            .await;
        }
        let mut checkpoint = None;
        let attempt = async {
            let git = inspect_for_run(&app, id, &run.agent).await?;
            let global = match global_note(app.global_dir.as_deref()) {
                Ok(note) => note.value,
                Err(_) => {
                    activity(
                        &app,
                        id,
                        &run.agent,
                        "IDE memory is unavailable. Continuing with project context.",
                    )
                    .await;
                    String::new()
                }
            };
            let recalled = app.session_store.recall(id, &run.task).await?;
            let prompt = app.store.brief(&run, &git, &turns, &global, &recalled, &selected_skills).await?;
            let account = if run.account.is_empty() { None } else {
                Some(accounts::resolve(app.accounts_dir.as_deref(), &run.agent, &run.account)
                    .ok_or("The selected account profile is unavailable. Select a configured profile.")?)
            };
            let _lease = account.as_ref().map(|profile| profile.lease(false)).transpose()?;
            let path = provider_path(&app, &run.agent);
            activity(&app, id, &run.agent, "Waiting for provider output").await;
            let (sender, mut events) = mpsc::channel(32);
            let event_app = app.clone();
            let agent = run.agent.clone();
            let forward = tokio::spawn(async move {
                while let Some(label) = events.recv().await {
                    activity(&event_app, id, &agent, label).await;
                }
            });
            let result = providers::execute(
                &run.agent,
                path.as_deref(),
                &run.model,
                prompt,
                &app.root,
                &mut cancel,
                sender,
                account.as_ref(),
            )
            .await;
            let _ = forward.await;
            result
        }
        .await;
        let outcome = match attempt {
            Ok(Outcome::Answer(text)) => {
                let (answer, captured) = split_checkpoint(&text);
                run.status = "answered".into();
                run.response = answer.to_owned();
                run.detail = if captured.is_some() {
                    String::new()
                } else {
                    "The agent returned a response without a usable checkpoint.".into()
                };
                checkpoint = captured;
                "ok"
            }
            Ok(Outcome::Limit(detail)) => {
                run.status = "limited".into();
                run.detail = detail;
                "quota"
            }
            Ok(Outcome::Failure(detail)) => {
                run.status = "failed".into();
                run.detail = detail;
                "error"
            }
            Err(detail) => {
                run.status = if *cancel.borrow() {
                    "stopped"
                } else {
                    "failed"
                }
                .into();
                run.detail = detail;
                "error"
            }
        };
        run.attempts.push(Attempt {
            agent: run.agent.clone(),
            outcome: outcome.into(),
            account: run.account.clone(),
        });
        let progress = match (outcome, run.status.as_str()) {
            ("ok", _) => "Response received. Saving checkpoint.",
            ("quota", _) => "Usage limit reached. Saving a handoff checkpoint.",
            (_, "stopped") => "Task stopped. Saving the working state.",
            _ => "Provider stopped with an error. Recording the outcome.",
        };
        activity(&app, id, &run.agent, progress).await;
        let saved = match inspect_for_run(&app, id, &run.agent).await {
            Ok(view) => {
                app.store
                    .record(&run, &view, checkpoint, Utc::now().timestamp_millis())
                    .await
            }
            Err(detail) => Err(detail),
        };
        if let Err(detail) = saved {
            run.detail
                .push_str(&format!(" Checkpoint write failed: {detail}"));
            break;
        }
        if outcome != "quota" || *cancel.borrow() {
            break;
        }
        let mut runtime = app.runtime.lock().await;
        if let Some(session) = runtime.sessions.iter_mut().find(|session| session.id == id) {
            session.run = Some(run.clone());
            if let Err(detail) = app.session_store.save(session).await {
                run.detail
                    .push_str(&format!(" Could not save the handoff: {detail}"));
                break;
            }
        }
    }
    if let Err(detail) = persist(&app, &run) {
        run.detail
            .push_str(&format!(" Could not save the last task: {detail}"));
    }
    let mut runtime = app.runtime.lock().await;
    if let Some(session) = runtime.sessions.iter_mut().find(|session| session.id == id) {
        let ending = match run.status.as_str() {
            "answered" => "Run finished",
            "limited" => "No further eligible account or provider in the queue",
            "stopped" => "Run stopped",
            _ => "Run failed",
        };
        session.event(&run.agent, ending);
        session.finished = Some(Utc::now().timestamp_millis());
        session.run = Some(run);
        if let Err(detail) = app.session_store.save(session).await
            && let Some(run) = &mut session.run
        {
            run.detail
                .push_str(&format!(" Could not save this session: {detail}"));
        }
    }
    runtime.active_session = None;
    runtime.cancel = None;
}

async fn workspace(
    project: PathBuf,
    port: u16,
) -> Result<(Shared, TcpListener, Router, String), String> {
    let root = project.canonicalize().map_err(|err| err.to_string())?;
    if !root.is_dir() || protected_path(&root) {
        return Err("Select a folder to open.".into());
    }
    let git = root
        .join(".git")
        .exists()
        .then(|| providers::executable("git"))
        .flatten();
    let store = Memory::open(&root, git.as_deref()).await?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|err| err.to_string())?;
    let host = listener
        .local_addr()
        .map_err(|err| err.to_string())?
        .to_string();
    let origin = format!("http://{host}");
    let conf = store.read_file("relay-settings.json")?;
    let config: Settings = if conf.value.is_empty() {
        Settings::default()
    } else {
        serde_json::from_str(&conf.value).map_err(|err| err.to_string())?
    };
    if !config.valid() {
        return Err("Invalid saved provider settings.".into());
    }
    let last = store.read_file("relay-run.json")?;
    let current: Option<Run> = if last.value.is_empty() {
        None
    } else {
        Some(serde_json::from_str(&last.value).map_err(|err| err.to_string())?)
    };
    let (session_store, sessions) = SessionStore::open(store.session_pool(), current).await?;
    let skill_dir = global_dir().and_then(|path| path.parent().map(|parent| parent.join("Skills")));
    let skills = skills::Skills::open(store.session_pool(), skill_dir.as_deref()).await?;
    let selected_session = sessions
        .last()
        .ok_or("Could not open the first session.")?
        .id;
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|err| err.to_string())?;
    let key = random.map(|byte| format!("{byte:02x}")).concat();
    let app = Arc::new(App {
        root,
        git,
        host,
        origin: origin.clone(),
        key: key.clone(),
        store,
        global_dir: global_dir(),
        accounts_dir: global_dir()
            .and_then(|path| path.parent().map(|parent| parent.join("Profiles"))),
        session_store,
        skills,
        display_git: Mutex::new(GitDisplay::new()),
        paths: RwLock::new(providers::discover()),
        sign_in: Mutex::new(None),
        runtime: Mutex::new(Runtime {
            config,
            sessions,
            selected_session,
            active_session: None,
            cancel: None,
            memory_error: String::new(),
        }),
    });
    let maintenance = Arc::downgrade(&app);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15 * 60)).await;
            let Some(app) = maintenance.upgrade() else {
                break;
            };
            let mut runtime = app.runtime.lock().await;
            if runtime.cancel.is_none() {
                runtime.memory_error = app
                    .store
                    .maintain(Utc::now().timestamp_millis())
                    .await
                    .err()
                    .unwrap_or_default();
            }
        }
    });
    let router = Router::new()
        .route("/", get(index))
        .route("/app.js", get(script))
        .route("/style.css", get(css))
        .route("/api/state", get(state))
        .route("/api/history", get(archive))
        .route("/api/files", get(files))
        .route("/api/tree", post(edit_tree))
        .route(
            "/api/file",
            get(preview)
                .put(save_file)
                .layer(DefaultBodyLimit::max(NOTE_LIMIT * 6 + 256)),
        )
        .route("/api/note", get(get_note).put(put_note))
        .route("/api/settings", put(settings))
        .route("/api/profiles", post(create_account).delete(remove_account))
        .route("/api/providers/scan", post(rescan_providers))
        .route("/api/providers/{agent}/models", get(model_catalog))
        .route("/api/profiles/sign-in", post(sign_in_account))
        .route("/api/sessions", post(new_session))
        .route("/api/sessions/history", get(chat_history))
        .route("/api/sessions/catalog", get(session_catalog))
        .route(
            "/api/skills",
            get(list_skills).put(save_skill).delete(remove_skill),
        )
        .route("/api/sessions/reopen", post(reopen_session))
        .route("/api/sessions/{id}", axum::routing::delete(close_session))
        .route("/api/run", post(start))
        .route("/api/stop", post(stop))
        .layer(DefaultBodyLimit::max(140_000))
        .layer(middleware::from_fn_with_state(app.clone(), security))
        .with_state(app.clone());
    Ok((app, listener, router, format!("{origin}/#{key}")))
}

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1).peekable();
    let headless = args.peek().is_some_and(|value| value == "--headless");
    if headless {
        args.next();
    }
    let project = args.next().map(PathBuf::from);
    let port: u16 = args
        .next()
        .map_or(Ok(if headless { 4391 } else { 0 }), |part| {
            part.to_string_lossy().parse().map_err(|_| "Invalid port.")
        })?;
    if args.next().is_some() {
        return Err(
            "Usage: relay [project folder] [port], or relay --headless <project folder> [port]"
                .into(),
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    #[cfg(target_os = "windows")]
    if !headless {
        return desktop::run(runtime, project, port);
    }
    let project = project.ok_or("Provide the root of a Git project.")?;
    runtime.block_on(async {
        let (_, listener, router, url) = workspace(project, port).await?;
        println!("Relay is ready. Open {url}");
        axum::serve(listener, router)
            .await
            .map_err(|err| err.to_string())
    })
}

fn main() {
    if let Err(detail) = run() {
        #[cfg(target_os = "windows")]
        if !env::args_os()
            .nth(1)
            .is_some_and(|value| value == "--headless")
        {
            desktop::show_error(&detail);
        }
        eprintln!("{detail}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod path_tests {
    use super::preview_path;
    #[test]
    fn preview_rejects_paths_outside_the_git_workspace_and_internal_storage() {
        assert!(preview_path("src/main.rs"));
        for path in [
            "../outside",
            "/absolute",
            "C:/absolute",
            "file:stream",
            "path\\escape",
            ".git/config",
            ".relay/history.sqlite",
        ] {
            assert!(!preview_path(path), "{path}");
        }
    }
}
