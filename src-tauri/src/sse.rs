use futures_util::StreamExt;
use log::{error, info, warn};
use reqwest::Client;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

use crate::api::API_BASE_URL;

/// The backend writes a heartbeat every 10 s. Nothing for this long means the connection
/// is dead even if the socket never said so (Wi-Fi drop, router reboot), so reconnect.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Longest wait between reconnect attempts. The booth never gives up: it used to stop
/// after 100 attempts (about 1.5 h offline) and then ignored every command until restarted.
const MAX_RECONNECT_DELAY_SECS: u64 = 60;

/// Command ids already handled. The backend re-sends a command it has no ack for when the
/// booth reconnects, so the same id can arrive twice; it must not run twice.
static SEEN_COMMANDS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const SEEN_COMMANDS_KEPT: usize = 200;

/// Up to 1 s of jitter, so booths do not all reconnect in the same second after a deploy.
fn reconnect_jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    Duration::from_millis(u64::from(nanos % 1000))
}

/// SSE Client that runs in the Rust backend.
/// Maintains a persistent HTTP connection to the backend SSE endpoint.
/// When the connection drops (app close/crash), the backend detects it
/// and sends a Telegram notification automatically.
pub struct SseClient {
    connected: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    running: Arc<AtomicBool>,
    destroyed: Arc<AtomicBool>,
    app_handle: Arc<Mutex<Option<AppHandle>>>,
}

impl SseClient {
    pub fn new() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(Notify::new()),
            running: Arc::new(AtomicBool::new(false)),
            destroyed: Arc::new(AtomicBool::new(false)),
            app_handle: Arc::new(Mutex::new(None)),
        }
    }

    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Start the SSE connection in a background task.
    /// Will auto-reconnect with exponential backoff on disconnect.
    pub fn connect(&self, app: AppHandle, machine_id: String, machine_port: String) {
        // Prevent multiple connections
        if self.running.load(Ordering::Relaxed) {
            info!("[SSE] Already running, disconnecting first...");
            self.disconnect();
        }

        // Store app handle for disconnect event emission
        *self.app_handle.lock().unwrap() = Some(app.clone());

        self.running.store(true, Ordering::Relaxed);
        let connected = self.connected.clone();
        let shutdown = self.shutdown.clone();
        let running = self.running.clone();

        tauri::async_runtime::spawn(async move {
            let client = Client::new();
            let mut reconnect_delay: u64 = 5;
            let mut reconnect_attempts: u32 = 0;

            loop {
                if !running.load(Ordering::Relaxed) {
                    info!("[SSE] Stopped (manual disconnect)");
                    break;
                }

                // ack=1: this app acks commands (POST /api/sse/machine/ack) and skips repeats,
                // so the backend may re-send ones it has no ack for when we reconnect.
                let url = format!(
                    "{}/api/sse/machine/connect?machineId={}&ack=1",
                    API_BASE_URL, machine_id
                );
                info!("[SSE] Connecting to: {}", url);

                match client
                    .get(&url)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .header("Connection", "keep-alive")
                    .header("X-Machine-Port", &machine_port)
                    .send()
                    .await
                {
                    Ok(response) => {
                        let status = response.status();
                        if status == reqwest::StatusCode::BAD_GATEWAY
                            || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                        {
                            warn!("[SSE] Server returned {}, will retry...", status);
                            let _ = app.emit("sse-status", serde_json::json!({
                                "connected": false,
                                "status502": status.as_u16() == 502
                            }));
                        } else if !status.is_success() {
                            warn!("[SSE] Server returned {}, will retry...", status);
                        } else {
                            // Connected successfully
                            connected.store(true, Ordering::Relaxed);
                            reconnect_delay = 5;
                            reconnect_attempts = 0;
                            info!("[SSE] Connected successfully");

                            let _ = app.emit("sse-status", serde_json::json!({
                                "connected": true
                            }));

                            // Process the stream
                            let mut stream = response.bytes_stream();
                            let mut buffer = String::new();
                            let mut current_event = String::new();
                            let mut current_data = String::new();

                            loop {
                                tokio::select! {
                                    chunk = tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next()) => {
                                        let chunk = match chunk {
                                            Ok(chunk) => chunk,
                                            Err(_) => {
                                                warn!(
                                                    "[SSE] Nothing received for {}s (heartbeat is every 10s) - reconnecting",
                                                    READ_IDLE_TIMEOUT.as_secs()
                                                );
                                                break;
                                            }
                                        };
                                        match chunk {
                                            Some(Ok(bytes)) => {
                                                let text = String::from_utf8_lossy(&bytes);
                                                buffer.push_str(&text);

                                                // Process complete lines
                                                while let Some(line_end) = buffer.find('\n') {
                                                    let line = buffer[..line_end].trim_end_matches('\r').to_string();
                                                    buffer = buffer[line_end + 1..].to_string();

                                                    if line.is_empty() {
                                                        // Empty line = end of event
                                                        if !current_data.is_empty() {
                                                            process_sse_event(
                                                                &app,
                                                                &client,
                                                                &machine_id,
                                                                &machine_port,
                                                                &current_event,
                                                                &current_data,
                                                            );
                                                        }
                                                        current_event.clear();
                                                        current_data.clear();
                                                    } else if let Some(value) = line.strip_prefix("event:") {
                                                        current_event = value.trim().to_string();
                                                    } else if let Some(value) = line.strip_prefix("data:") {
                                                        if !current_data.is_empty() {
                                                            current_data.push('\n');
                                                        }
                                                        current_data.push_str(value.trim());
                                                    } else if line.starts_with(':') {
                                                        // Comment/heartbeat - ignore but log
                                                        // (heartbeat keeps connection alive)
                                                    }
                                                }
                                            }
                                            Some(Err(e)) => {
                                                warn!("[SSE] Stream error: {}", e);
                                                break;
                                            }
                                            None => {
                                                info!("[SSE] Stream ended");
                                                break;
                                            }
                                        }
                                    }
                                    _ = shutdown.notified() => {
                                        info!("[SSE] Shutdown signal received");
                                        connected.store(false, Ordering::Relaxed);
                                        running.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                }
                            }

                            // Stream ended or errored - mark disconnected
                            connected.store(false, Ordering::Relaxed);
                            let _ = app.emit("sse-status", serde_json::json!({
                                "connected": false
                            }));
                        }
                    }
                    Err(e) => {
                        error!("[SSE] Connection error: {}", e);
                    }
                }

                // Check if we should stop
                if !running.load(Ordering::Relaxed) {
                    break;
                }

                // Reconnect with exponential backoff, forever (see MAX_RECONNECT_DELAY_SECS)
                reconnect_attempts = reconnect_attempts.saturating_add(1);
                let delay = Duration::from_secs(std::cmp::min(reconnect_delay, MAX_RECONNECT_DELAY_SECS))
                    + reconnect_jitter();
                warn!(
                    "[SSE] Reconnecting in {:.1}s (attempt {})",
                    delay.as_secs_f32(),
                    reconnect_attempts
                );

                // Wait for delay or shutdown signal
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = shutdown.notified() => {
                        info!("[SSE] Shutdown during reconnect wait");
                        connected.store(false, Ordering::Relaxed);
                        running.store(false, Ordering::Relaxed);
                        return;
                    }
                }

                reconnect_delay = std::cmp::min(reconnect_delay * 2, MAX_RECONNECT_DELAY_SECS);
            }

            connected.store(false, Ordering::Relaxed);
            running.store(false, Ordering::Relaxed);
        });
    }

    /// Disconnect the SSE connection gracefully.
    pub fn disconnect(&self) {
        info!("[SSE] Disconnecting...");

        // Emit SSE_DISCONNECTED event if was connected
        if self.connected.load(Ordering::Relaxed) {
            if let Some(app) = self.app_handle.lock().unwrap().as_ref() {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                let _ = app.emit(
                    "sse-event",
                    serde_json::json!({
                        "type": "sse-disconnected",
                        "data": {
                            "timestamp": timestamp as u64,
                            "reason": "manual-disconnect"
                        }
                    }),
                );
            }
        }

        self.running.store(false, Ordering::Relaxed);
        self.connected.store(false, Ordering::Relaxed);
        self.shutdown.notify_waiters();
    }

    /// Destroy the SSE client instance (idempotent).
    /// Calls disconnect() and marks the client as destroyed.
    /// Safe to call multiple times.
    pub fn destroy(&self) {
        if self.destroyed.load(Ordering::Relaxed) {
            info!("[SSE] Already destroyed, skipping.");
            return;
        }
        self.destroyed.store(true, Ordering::Relaxed);
        info!("[SSE] Destroying instance...");
        self.disconnect();
        info!("[SSE] Instance destroyed");
    }
}

/// Process a parsed SSE event and emit it to the frontend via Tauri events.
/// Also handles shutdown/maintenance events directly from the Rust backend.
fn process_sse_event(
    app: &AppHandle,
    client: &Client,
    machine_id: &str,
    machine_port: &str,
    event_type: &str,
    data: &str,
) {
    // Try to parse data as JSON
    let parsed: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => {
            // Non-JSON data (like heartbeat)
            Value::String(data.to_string())
        }
    };

    let event_name = if event_type.is_empty() {
        // Default message event - check for "type" field in data
        if let Some(t) = parsed.get("type").and_then(|v| v.as_str()) {
            t.to_string()
        } else {
            "message".to_string()
        }
    } else {
        event_type.to_string()
    };

    info!("[SSE] Event: {} -> {:?}", event_name, parsed);

    // A command the backend wants acked: ack it at once (even a repeat, so the backend stops
    // re-sending it), then handle it only the first time its id is seen.
    if let Some(command_id) = parsed.get("commandId").and_then(|v| v.as_str()) {
        send_ack(client, machine_id, machine_port, command_id);
        if !first_time_seen(command_id) {
            info!("[SSE] {} {} already handled - skipping repeat", event_name, command_id);
            return;
        }
    }

    // Emit to frontend
    let _ = app.emit(
        "sse-event",
        serde_json::json!({
            "type": event_name,
            "data": parsed
        }),
    );

    // Handle shutdown events directly in Rust backend
    match event_name.as_str() {
        "shutdown-scheduled" | "shutdown" => {
            // Extract countdown minutes from data
            let minutes = parsed
                .get("countdownMinutes")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let reason = parsed
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("manual");
            let shutdown_type = parsed
                .get("shutdownType")
                .and_then(|v| v.as_str())
                .map(|s| {
                    if s == "close-app" {
                        crate::shutdown::ShutdownType::CloseApp
                    } else {
                        crate::shutdown::ShutdownType::Shutdown
                    }
                });

            info!(
                "[SSE] Shutdown scheduled: {:?} minutes, reason: {}, type: {:?}",
                minutes, reason, shutdown_type
            );

            // Trigger shutdown manager
            if let Some(shutdown_mgr) = app.try_state::<std::sync::Arc<crate::shutdown::ShutdownManager>>() {
                let reason = if reason == "timer" {
                    crate::shutdown::ShutdownReason::Timer
                } else {
                    crate::shutdown::ShutdownReason::Manual
                };
                shutdown_mgr.start_countdown(minutes, reason, shutdown_type);
            }
        }
        "shutdown-immediate" => {
            info!("[SSE] Immediate shutdown received");
            if let Some(shutdown_mgr) = app.try_state::<std::sync::Arc<crate::shutdown::ShutdownManager>>() {
                shutdown_mgr.execute_immediate_shutdown();
            }
        }
        "cancel-shutdown" | "shutdown-cancel" => {
            info!("[SSE] Shutdown cancelled");
            if let Some(shutdown_mgr) = app.try_state::<std::sync::Arc<crate::shutdown::ShutdownManager>>() {
                shutdown_mgr.cancel_shutdown();
            }
        }
        "close-app" => {
            info!("[SSE] Close-app event received, notifying backend and exiting...");
            // ปิดถาวรตามที่ backend สั่ง: supervisor ไม่ต้องเปิดใหม่
            crate::supervisor::quit_for_good();
            // Notify backend before exit
            if let Some(state) = app.try_state::<crate::api::AppState>() {
                let machine_id = state.machine_id.lock().unwrap().clone();
                let machine_port = state.machine_port.lock().unwrap().clone();
                if !machine_id.is_empty() {
                    let app_clone = app.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::api::notify_going_offline_internal(&machine_id, &machine_port).await;
                        // Destroy SSE
                        if let Some(sse_client) = app_clone.try_state::<std::sync::Mutex<crate::sse::SseClient>>() {
                            sse_client.lock().unwrap().destroy();
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        app_clone.exit(0);
                    });
                    return; // Don't exit synchronously, the async task will do it
                }
            }
            app.exit(0);
        }
        "config-updated" => {
            info!("[SSE] Config updated event received: {:?}", parsed);
            // Already emitted to frontend above via sse-event
            // Frontend useSSE.ts will handle the onConfigUpdated callback
        }
        _ => {}
    }
}

/// True the first time a command id is seen, false for a repeat.
fn first_time_seen(command_id: &str) -> bool {
    let mut seen = SEEN_COMMANDS.lock().unwrap_or_else(|e| e.into_inner());
    if seen.iter().any(|id| id == command_id) {
        return false;
    }
    seen.push_back(command_id.to_string());
    while seen.len() > SEEN_COMMANDS_KEPT {
        seen.pop_front();
    }
    true
}

/// Tells the backend this command arrived, so it stops re-sending it. Best effort: if the
/// ack is lost the backend re-sends the command on the next reconnect and we skip it.
fn send_ack(client: &Client, machine_id: &str, machine_port: &str, command_id: &str) {
    let client = client.clone();
    let url = format!("{}/api/sse/machine/ack", API_BASE_URL);
    let body = serde_json::json!({ "machineId": machine_id, "commandId": command_id });
    let machine_id = machine_id.to_string();
    let machine_port = machine_port.to_string();
    let command_id = command_id.to_string();
    tauri::async_runtime::spawn(async move {
        let result = client
            .post(&url)
            .header("X-Machine-Id", &machine_id)
            .header("X-Machine-Port", &machine_port)
            .timeout(Duration::from_secs(10))
            .json(&body)
            .send()
            .await;
        match result {
            Ok(res) if res.status().is_success() => {}
            Ok(res) => warn!("[SSE] Ack {} answered {}", command_id, res.status()),
            Err(e) => warn!("[SSE] Ack {} failed: {}", command_id, e),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_id_runs_once() {
        assert!(first_time_seen("cmd-a"));
        assert!(!first_time_seen("cmd-a"));
        assert!(first_time_seen("cmd-b"));
    }

    #[test]
    fn only_the_latest_ids_are_kept() {
        for i in 0..(SEEN_COMMANDS_KEPT + 5) {
            first_time_seen(&format!("bulk-{}", i));
        }
        assert!(first_time_seen("bulk-0"), "the oldest id was dropped");
        assert!(!first_time_seen(&format!("bulk-{}", SEEN_COMMANDS_KEPT + 4)));
    }

    #[test]
    fn jitter_stays_under_a_second() {
        assert!(reconnect_jitter() < Duration::from_secs(1));
    }
}
