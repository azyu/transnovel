use tauri::{ipc::Channel, AppHandle};

use crate::services::translation_control::{Owner, TranslationGate};
use crate::services::updater::{AppUpdateEvent, AppUpdateInfo};

#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> Result<Option<AppUpdateInfo>, String> {
    crate::services::updater::check_for_update(&app).await
}

#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    gate: tauri::State<'_, TranslationGate>,
    expected_version: String,
    on_event: Channel<AppUpdateEvent>,
) -> Result<(), String> {
    let _job = gate.begin(Owner::Maintenance)?;
    let _updates = crate::services::openai_oauth::lock_token_updates().await;
    crate::services::updater::install_update(&app, &expected_version, on_event).await
}
