mod claude_subscription;
mod mcp_server;

use axum::Router;
use st_core::AppState;
use std::sync::Arc;
use tokio::{sync::{Mutex, watch}, task::JoinHandle};

pub struct PluginHandle {
    stop: watch::Sender<bool>,
    listener: Mutex<Option<JoinHandle<()>>>,
    mcp: Option<Arc<mcp_server::Mcp>>,
}

impl PluginHandle {
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        if let Some(mcp) = &self.mcp {
            mcp.shutdown().await;
        }
        if let Some(task) = self.listener.lock().await.take() {
            let _ = task.await;
        }
    }
}

pub async fn init_plugins(state: AppState) -> (Router<AppState>, PluginHandle) {
    let (stop, signal) = watch::channel(false);
    let mut handle = PluginHandle { stop, listener: Mutex::new(None), mcp: None };
    let mut router = Router::new();
    if state.config.enable_server_plugins() {
        let (claude, listener) = claude_subscription::init(&state, signal.clone()).await;
        let (mcp, clients) = mcp_server::init(state.http_client.clone(), signal);
        *handle.listener.get_mut() = listener;
        handle.mcp = Some(clients);
        router = router.nest("/api/plugins/claude-subscription", claude)
            .nest("/api/plugins/mcp", mcp);
    }
    (router, handle)
}

async fn stopped(mut signal: watch::Receiver<bool>) {
    let _ = signal.wait_for(|stop| *stop).await;
}
