//! Checks `capabilities/default.json` through Tauri's runtime ACL: the context comes from
//! `generate_context!()`, so these tests read the same compiled authority the app ships.

use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Manager, WebviewWindow};

#[tauri::command]
fn probe_app_command() -> &'static str {
    "ok"
}

mod dialog_stub {
    #[tauri::command]
    pub fn message() -> &'static str {
        "Ok"
    }
}

/// Mock app plus its `main` window. The window gets a throwaway data directory: on Linux and
/// Windows Tauri otherwise creates the real app-local data directory of `com.azyu.noveltr`.
struct MainWindow {
    _app: tauri::App<MockRuntime>,
    window: WebviewWindow<MockRuntime>,
    data_dir: std::path::PathBuf,
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn main_window() -> MainWindow {
    // Stub in place of tauri-plugin-dialog: a real `message` would open a native dialog.
    let dialog_stub = tauri::plugin::Builder::<MockRuntime>::new("dialog")
        .invoke_handler(tauri::generate_handler![dialog_stub::message])
        .build();
    let app = mock_builder()
        .plugin(dialog_stub)
        .invoke_handler(tauri::generate_handler![probe_app_command])
        .build(tauri::generate_context!())
        .expect("build mock app");
    // Config windows are created only when the app runs; a window that already exists here
    // would use the default (real) data directory.
    assert!(app.get_webview_window("main").is_none());
    let data_dir =
        std::env::temp_dir().join(format!("transnovel-capability-{}", uuid::Uuid::new_v4()));
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .data_directory(data_dir.clone())
        .build()
        .expect("create main window");
    assert!(
        data_dir.is_dir(),
        "webview data directory was not the isolated one"
    );
    MainWindow {
        _app: app,
        window,
        data_dir,
    }
}

fn invoke(
    window: &WebviewWindow<MockRuntime>,
    cmd: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, String> {
    #[cfg(windows)]
    let url = "http://tauri.localhost";
    #[cfg(not(windows))]
    let url = "tauri://localhost";
    get_ipc_response(
        window,
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .map(|body| body.deserialize::<serde_json::Value>().unwrap())
    .map_err(|err| err.to_string())
}

fn is_acl_rejection(error: &str) -> bool {
    error.contains("not allowed")
}

#[test]
fn main_window_reaches_every_plugin_command_the_frontend_sends() {
    let main = main_window();
    let window = &main.window;

    // getVersion() in AboutSettings.
    let version = invoke(window, "plugin:app|version", serde_json::json!({}));
    assert!(version.is_ok(), "version rejected: {version:?}");

    // listen() and its unlisten cleanup in useTauriEvents and useTranslation.
    let event_id = invoke(
        window,
        "plugin:event|listen",
        serde_json::json!({ "event": "translation-chunk", "target": { "kind": "Any" }, "handler": 7 }),
    )
    .expect("listen allowed");
    let unlisten = invoke(
        window,
        "plugin:event|unlisten",
        serde_json::json!({ "event": "translation-chunk", "eventId": event_id }),
    );
    assert!(unlisten.is_ok(), "unlisten rejected: {unlisten:?}");

    // ask() and message() from @tauri-apps/plugin-dialog both send `message`.
    let message = invoke(
        window,
        "plugin:dialog|message",
        serde_json::json!({ "message": "x" }),
    );
    assert_eq!(message, Ok(serde_json::json!("Ok")));

    // App commands are not ACL-gated while the app defines no ACL manifest.
    let app_command = invoke(window, "probe_app_command", serde_json::json!({}));
    assert_eq!(app_command, Ok(serde_json::json!("ok")));
}

#[cfg(all(debug_assertions, desktop))]
#[test]
fn main_window_keeps_the_debug_devtools_hotkey() {
    // Tauri injects a Cmd+Alt+I / Ctrl+Shift+I listener into debug builds that sends this command.
    let main = main_window();
    let result = invoke(
        &main.window,
        "plugin:webview|internal_toggle_devtools",
        serde_json::json!({}),
    );
    assert_eq!(result, Ok(serde_json::Value::Null));
}

#[test]
fn channel_fetch_reaches_its_handler_without_a_grant() {
    // Channel payloads of 8192 bytes or more are fetched through this command. A request
    // without a channel id must reach the handler, which rejects it; the ACL must not.
    let main = main_window();
    let result = invoke(
        &main.window,
        "plugin:__TAURI_CHANNEL__|fetch",
        serde_json::json!({}),
    );
    assert_eq!(result, Err("\"missing channel id header\"".to_string()));
}

#[test]
fn main_window_rejects_plugin_commands_without_a_frontend_consumer() {
    let main = main_window();
    let window = &main.window;
    let unused = [
        "plugin:dialog|open",
        "plugin:dialog|save",
        "plugin:http|fetch",
        "plugin:http|fetch_send",
        "plugin:http|fetch_read_body",
        "plugin:http|fetch_cancel",
        "plugin:log|log",
        // Never granted: updates run through the `check_for_update` and `install_update` commands.
        "plugin:updater|check",
        "plugin:event|emit",
        "plugin:event|emit_to",
        "plugin:window|start_dragging",
        "plugin:window|internal_toggle_maximize",
        "plugin:window|minimize",
        "plugin:window|maximize",
        "plugin:window|unmaximize",
        "plugin:window|inner_size",
        "plugin:webview|get_all_webviews",
        "plugin:app|name",
        "plugin:app|tauri_version",
        "plugin:path|resolve_directory",
        "plugin:menu|new",
        "plugin:tray|new",
        "plugin:image|new",
        "plugin:resources|close",
        // Last: if granted, it closes the mock window.
        "plugin:window|close",
    ];

    let reachable: Vec<String> = unused
        .iter()
        .filter_map(|cmd| match invoke(window, cmd, serde_json::json!({})) {
            Err(error) if is_acl_rejection(&error) => None,
            other => Some(format!("{cmd} -> {other:?}")),
        })
        .collect();
    assert!(
        reachable.is_empty(),
        "granted without a consumer:\n{}",
        reachable.join("\n")
    );
}
