use crate::{Shared, workspace};
use rfd::{
    AsyncMessageDialog, FileDialog, MessageButtons, MessageDialog, MessageDialogResult,
    MessageLevel,
};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri::{
    Manager, Theme, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
    webview::NewWindowResponse, window::Color,
};
use tokio::{
    runtime::{Handle, Runtime},
    task::JoinHandle,
};

const CHOOSER_PATH: &str = "/_relay/open-project";
const FILE_CHOOSER_PATH: &str = "/_relay/open-file";
const PICKER_TITLE: &str = "Open a folder in Relay";
const WINDOW_LABEL: &str = "workbench";

struct Project {
    app: Shared,
    server: JoinHandle<()>,
    url: Url,
}

impl Project {
    async fn open(selection: PathBuf, port: u16) -> Result<Self, String> {
        let (root, file) = if selection.is_file() {
            let file = selection
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("The file name could not be opened.")?
                .to_owned();
            let parent = selection
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .or_else(|| env::current_dir().ok())
                .ok_or("The file's folder could not be opened.")?;
            (parent, Some(file))
        } else {
            (selection, None)
        };
        let (app, listener, router, url) = workspace(root, port).await?;
        let mut url = Url::parse(&url).map_err(|error| error.to_string())?;
        if let Some(file) = file {
            url.query_pairs_mut().append_pair("file", &file);
        }
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("{error}");
            }
        });
        Ok(Self { app, server, url })
    }

    fn title(&self) -> String {
        format!(
            "Relay · {}",
            self.app
                .root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        )
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Desktop {
    runtime: Handle,
    project: tokio::sync::Mutex<Project>,
    origin: Mutex<String>,
    dialog_open: AtomicBool,
}

impl Desktop {
    fn accepts(&self, url: &Url) -> bool {
        self.origin
            .lock()
            .is_ok_and(|origin| *origin == url.origin().ascii_serialization())
    }

    fn begin_dialog(&self) -> bool {
        self.dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

fn error_dialog(detail: &str, title: &str) -> MessageDialog {
    MessageDialog::new()
        .set_title(title)
        .set_description(detail)
        .set_level(MessageLevel::Error)
}

pub fn show_error(detail: &str) {
    error_dialog(detail, "Relay").show();
}

async fn show_notice(owner: &WebviewWindow, title: &str, detail: &str, level: MessageLevel) {
    AsyncMessageDialog::new()
        .set_parent(owner)
        .set_title(title)
        .set_description(detail)
        .set_level(level)
        .show()
        .await;
}

fn pick_project_folder(start: Option<&Path>, parent: Option<&WebviewWindow>) -> Option<PathBuf> {
    loop {
        let mut picker = FileDialog::new().set_title(PICKER_TITLE);
        if let Some(start) = start {
            picker = picker.set_directory(start);
        }
        if let Some(window) = parent {
            picker = picker.set_parent(window);
        }
        let selected = picker.pick_folder()?;
        let mut confirm = MessageDialog::new()
            .set_title("Open this folder?")
            .set_description(format!(
                "{}\n\nYes opens this folder. No returns to the folder picker.",
                selected.display()
            ))
            .set_buttons(MessageButtons::YesNoCancel);
        if let Some(window) = parent {
            confirm = confirm.set_parent(window);
        }
        match confirm.show() {
            MessageDialogResult::Yes => return Some(selected),
            MessageDialogResult::No => continue,
            _ => return None,
        }
    }
}

async fn switch_project(
    desktop: &Desktop,
    window: &WebviewWindow,
    open_file: bool,
) -> Result<(), String> {
    let start = {
        let current = desktop.project.lock().await;
        if current.app.runtime.lock().await.cancel.is_some() {
            return Err("Stop the active task before opening another project.".into());
        }
        let root = &current.app.root;
        if open_file {
            root.clone()
        } else {
            root.parent().unwrap_or(root).to_path_buf()
        }
    };
    let owner = window.clone();
    let Some(directory) = tokio::task::spawn_blocking(move || {
        if open_file {
            FileDialog::new()
                .set_title("Open a file in Relay")
                .set_directory(&start)
                .set_parent(&owner)
                .pick_file()
        } else {
            pick_project_folder(Some(&start), Some(&owner))
        }
    })
    .await
    .map_err(|_| "Could not open the picker.")?
    else {
        return Ok(());
    };
    let chosen = directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let mut current = desktop.project.lock().await;
    if current.app.runtime.lock().await.cancel.is_some() {
        return Err("Stop the active task before opening another project.".into());
    }
    if open_file && let Ok(relative) = chosen.strip_prefix(&current.app.root) {
        let relative = relative
            .to_str()
            .ok_or("The file name could not be opened.")?
            .replace('\\', "/");
        let mut target = current.url.clone();
        target.set_query(None);
        target.query_pairs_mut().append_pair("file", &relative);
        window.navigate(target).map_err(|error| error.to_string())?;
        return Ok(());
    }
    if chosen == current.app.root {
        return Ok(());
    }
    let next = Project::open(chosen, 0).await?;
    *desktop
        .origin
        .lock()
        .map_err(|_| "Could not update the project window.")? = next.app.origin.clone();
    if let Err(error) = window.navigate(next.url.clone()) {
        *desktop
            .origin
            .lock()
            .map_err(|_| "Could not restore the project window.")? = current.app.origin.clone();
        return Err(error.to_string());
    }
    let result = window
        .set_title(&next.title())
        .map_err(|error| error.to_string());
    *current = next;
    result
}

async fn close_project(desktop: &Desktop, window: &WebviewWindow) -> Result<(), String> {
    let current = desktop.project.lock().await;
    let cancel = current.app.runtime.lock().await.cancel.clone();
    if let Some(cancel) = cancel {
        let accepted = AsyncMessageDialog::new()
            .set_parent(window)
            .set_title("Stop the active task?")
            .set_description("Relay will request cancellation and record the latest working state.")
            .set_level(MessageLevel::Warning)
            .set_buttons(MessageButtons::OkCancel)
            .show()
            .await;
        if accepted != MessageDialogResult::Ok {
            return Ok(());
        }
        let _ = cancel.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(6), async {
            while current.app.runtime.lock().await.cancel.is_some() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }
    window.destroy().map_err(|error| error.to_string())
}

pub fn run(runtime: Runtime, supplied: Option<PathBuf>, port: u16) -> Result<(), String> {
    let welcome = supplied.is_none();
    let default_root = if welcome {
        let root = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir)
            .join("Relay")
            .join("WelcomeWorkspace");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        Some(root)
    } else {
        None
    };
    let mut next = supplied.or(default_root);
    let start = env::current_dir().ok();
    let initial = loop {
        let Some(root) = next
            .take()
            .or_else(|| pick_project_folder(start.as_deref(), None))
        else {
            return Ok(());
        };
        match runtime.block_on(Project::open(root, port)) {
            Ok(project) => break project,
            Err(error) => {
                if error_dialog(&error, "Could not open project")
                    .set_buttons(MessageButtons::OkCancel)
                    .show()
                    != MessageDialogResult::Ok
                {
                    return Ok(());
                }
            }
        }
    };
    let mut url = initial.url.clone();
    if welcome {
        url.query_pairs_mut().append_pair("welcome", "1");
    }
    let title = if welcome {
        "Relay".to_owned()
    } else {
        initial.title()
    };
    let desktop = Arc::new(Desktop {
        runtime: runtime.handle().clone(),
        origin: Mutex::new(initial.app.origin.clone()),
        project: tokio::sync::Mutex::new(initial),
        dialog_open: AtomicBool::new(false),
    });
    let data_dir = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("Relay")
        .join("TauriWebView2");
    tauri::Builder::default().setup(move |app| {
        let nav = desktop.clone();
        let owner = app.handle().clone();
        let window = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(url))
            .title(title).theme(Some(Theme::Dark))
            .inner_size(1250.0, 805.0).min_inner_size(560.0, 460.0)
            .data_directory(data_dir).browser_accelerator_keys(false)
            .background_color(Color(23, 31, 43, 255))
            .initialization_script("if (window === window.top && location.hostname === '127.0.0.1') Object.defineProperty(window, '__RELAY_DESKTOP__', { value: true });")
            .on_new_window(|_, _| NewWindowResponse::Deny)
            .on_navigation(move |url| {
                if !nav.accepts(url) { return false; }
                let open_file = url.path() == FILE_CHOOSER_PATH;
                if !open_file && url.path() != CHOOSER_PATH { return true; }
                // Treat the same-origin navigation as a single native action. No remote IPC capabilities are granted.
                if let Some(window) = owner.get_webview_window(WINDOW_LABEL) && nav.begin_dialog() {
                    let active = nav.clone();
                    nav.runtime.spawn(async move {
                        if let Err(error) = switch_project(&active, &window, open_file).await {
                            show_notice(&window, "Could not open project", &error, MessageLevel::Warning).await;
                        }
                        active.dialog_open.store(false, Ordering::Release);
                    });
                }
                false
            }).build()?;
        let close_window = window.clone();
        window.on_window_event(move |event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if !desktop.begin_dialog() { return; }
                let active = desktop.clone();
                let window = close_window.clone();
                desktop.runtime.spawn(async move {
                    if let Err(error) = close_project(&active, &window).await {
                        show_notice(&window, "Could not close Relay", &error, MessageLevel::Error).await;
                    }
                    active.dialog_open.store(false, Ordering::Release);
                });
            }
        });
        Ok(())
    }).run(tauri::generate_context!()).map_err(|error| format!("Relay could not open its Tauri window. {error}"))
}
