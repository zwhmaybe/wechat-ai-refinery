mod api;
mod settings;
#[cfg(test)]
mod tests;

use std::{
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use serde::Serialize;
use tokio::{sync::Mutex, task::JoinHandle};

use crate::config;
use api::Api;
use settings::Options;

type LoadConfig = Arc<dyn Fn() -> config::AppConfig + Send + Sync>;
type State<'a> = tauri::State<'a, Mutex<Server>>;

#[derive(Serialize)]
pub(crate) struct Status {
    options: Options,
    running: bool,
    shared: bool,
    error: Option<String>,
}

struct Running {
    socket: TcpListener,
    api: Arc<Api>,
    task: JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.api.cancel.cancel();
        self.task.abort();
    }
}

pub(crate) struct Server {
    path: PathBuf,
    load: LoadConfig,
    options: Options,
    token: String,
    active: Option<Running>,
    error: Option<String>,
}

impl Server {
    fn new(path: PathBuf, load: LoadConfig) -> Self {
        Self {
            path,
            load,
            options: Options::default(),
            token: String::new(),
            active: None,
            error: None,
        }
    }

    async fn restore(path: PathBuf, load: LoadConfig) -> Self {
        let mut server = Self::new(path, load);
        match settings::read(&server.path) {
            Ok(Some((options, token))) => {
                server.options = options;
                server.token = token;
                if server.options.enabled {
                    match server.prepare(server.options.port) {
                        Ok((socket, listener)) => server.start(socket, listener),
                        Err(e) => server.error = Some(e),
                    }
                }
            }
            Ok(None) => (),
            Err(e) => server.error = Some(e),
        }
        server
    }

    fn status(&self) -> Status {
        let running = self.active.as_ref().is_some_and(|r| !r.task.is_finished());
        let shared = running
            && self
                .active
                .as_ref()
                .is_some_and(|r| r.api.shared.borrow().is_some());
        let error = if !running && self.active.is_some() {
            Some("服务已意外停止，请尝试重新启动".into())
        } else {
            self.error.clone()
        };
        Status {
            options: self.options.clone(),
            running,
            shared,
            error,
        }
    }

    // 先取得新监听句柄再提交设置。同端口更新复用套接字，避免释放与重绑之间被占用。
    fn prepare(&self, port: u16) -> Result<(TcpListener, tokio::net::TcpListener), String> {
        let open = || -> std::io::Result<_> {
            let socket = match &self.active {
                Some(r) if port == self.options.port => r.socket.try_clone()?,
                _ => TcpListener::bind((Ipv4Addr::LOCALHOST, port))?,
            };
            // Windows 下直接设置交给 Tokio 的句柄，避免 accept 阻塞整个运行时。
            let listener = socket.try_clone()?;
            listener.set_nonblocking(true)?;
            let listener = tokio::net::TcpListener::from_std(listener)?;
            Ok((socket, listener))
        };
        open().map_err(|e| format!("本机端口 {port} 不可用，请换一个端口。{e}"))
    }

    fn start(&mut self, socket: TcpListener, listener: tokio::net::TcpListener) {
        let api = Arc::new(Api::new(self.load.clone()));
        let router = api::router(api.clone(), &self.options, self.token.clone());
        let stop = api.cancel.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
            {
                log::warn!("MCP 服务停止：{e}");
            }
        });
        self.active = Some(Running { socket, api, task });
    }

    async fn stop(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.api.cancel.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut active.task).await;
        }
    }

    async fn apply(&mut self, options: Options, rotate: bool) -> Result<Status, String> {
        let options = options.validate()?;
        let token = if rotate || self.token.is_empty() {
            settings::new_token()?
        } else {
            self.token.clone()
        };
        if !rotate
            && self.options == options
            && self.status().running == options.enabled
            && self.error.is_none()
            && !self.token.is_empty()
        {
            return Ok(self.status());
        }
        let next = options
            .enabled
            .then(|| self.prepare(options.port))
            .transpose()?;
        settings::save(&self.path, &options, &token)?;
        self.stop().await;
        self.options = options;
        self.token = token;
        self.error = None;
        if let Some((socket, listener)) = next {
            self.start(socket, listener);
        }
        Ok(self.status())
    }

    fn share(&self, text: Option<String>) -> Result<Status, String> {
        let active = self
            .active
            .as_ref()
            .filter(|r| !r.task.is_finished())
            .ok_or("请先在设置中启动 MCP 外部调用")?;
        if text
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.len() > 1024 * 1024)
        {
            return Err("共享结果应为非空文本，最多 1 MiB".into());
        }
        active.api.shared.send_replace(text);
        Ok(self.status())
    }
}

pub(crate) fn init() -> Mutex<Server> {
    let path = config::config_dir().join("mcp.json");
    Mutex::new(tauri::async_runtime::block_on(Server::restore(
        path,
        Arc::new(config::load),
    )))
}

#[tauri::command]
pub(crate) async fn mcp_status(state: State<'_>) -> Result<Status, String> {
    Ok(state.lock().await.status())
}

#[tauri::command]
pub(crate) async fn mcp_apply(
    state: State<'_>,
    options: Options,
    rotate: bool,
) -> Result<Status, String> {
    state.lock().await.apply(options, rotate).await
}

#[tauri::command]
pub(crate) async fn mcp_token(state: State<'_>) -> Result<String, String> {
    let server = state.lock().await;
    if !server.status().running {
        return Err("请先启动 MCP 服务".into());
    }
    Ok(server.token.clone())
}

#[tauri::command]
pub(crate) async fn mcp_share(state: State<'_>, text: Option<String>) -> Result<Status, String> {
    state.lock().await.share(text)
}
