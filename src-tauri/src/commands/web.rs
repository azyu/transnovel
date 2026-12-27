use crate::services::web::{address, ServerInfo, WebServer};
use tauri::{AppHandle, State};

#[tauri::command]
pub async fn web_server_status(server: State<'_, WebServer>) -> Result<Option<ServerInfo>, String> {
    Ok(server.status().await)
}

#[tauri::command]
pub async fn start_web_server(
    app: AppHandle,
    server: State<'_, WebServer>,
    bind: String,
    listen: u16,
) -> Result<ServerInfo, String> {
    server.start(&app, address(&bind, listen)?).await
}

#[tauri::command]
pub async fn stop_web_server(server: State<'_, WebServer>) -> Result<(), String> {
    server.stop().await;
    Ok(())
}
