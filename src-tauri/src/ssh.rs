use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use russh::client::{self, Handle};
use russh::keys::*;
use russh::{ChannelMsg, ChannelWriteHalf, Disconnect};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::Mutex;

pub struct SshClientHandler {
    host: String,
    port: u16,
    verification_error: Arc<Mutex<Option<String>>>,
}

impl SshClientHandler {
    pub fn new(host: String, port: u16, verification_error: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            host,
            port,
            verification_error,
        }
    }
}

fn known_hosts_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| "Could not determine user home directory for known_hosts".to_string())?;
    Ok(home.join(".ssh").join("known_hosts"))
}

impl client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_public_key: &PublicKey) -> Result<bool, Self::Error> {
        let kh_path = match known_hosts_path() {
            Ok(p) => p,
            Err(e) => {
                *self.verification_error.lock().await = Some(e);
                return Ok(false);
            }
        };

        let target = if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        };

        match check_known_hosts_path(&self.host, self.port, server_public_key, &kh_path) {
            Ok(true) => Ok(true),
            Ok(false) => {
                // Trust On First Use (TOFU): record the host key on first connection
                // so subsequent connections are verified against it.
                if let Err(e) = russh::keys::known_hosts::learn_known_hosts_path(&self.host, self.port, server_public_key, &kh_path) {
                    *self.verification_error.lock().await = Some(format!(
                        "Failed to record SSH host key for {} in {}: {}",
                        target,
                        kh_path.display(),
                        e
                    ));
                    return Ok(false);
                }
                Ok(true)
            }
            Err(russh::keys::Error::KeyChanged { line }) => {
                let fp = server_public_key.fingerprint(HashAlg::Sha256).to_string();
                let alg = server_public_key.algorithm();
                *self.verification_error.lock().await = Some(format!(
                    "REMOTE HOST IDENTIFICATION HAS CHANGED for {} ({}: line {}). Presented {} key fingerprint: {}. Connection aborted to protect against a potential man-in-the-middle attack.",
                    target,
                    kh_path.display(),
                    line,
                    alg.as_str(),
                    fp
                ));
                Ok(false)
            }
            Err(e) => {
                *self.verification_error.lock().await = Some(format!(
                    "SSH host key verification failed for {} ({}): {}",
                    target,
                    kh_path.display(),
                    e
                ));
                Ok(false)
            }
        }
    }
}

struct SshSession {
    write_half: ChannelWriteHalf<client::Msg>,
    handle: Handle<SshClientHandler>,
}

#[derive(Default)]
pub struct SshState {
    sessions: Mutex<HashMap<u32, SshSession>>,
    next_id: AtomicU32,
}

#[derive(Clone, Serialize)]
struct SshOutputPayload {
    id: u32,
    data: String,
}

#[derive(Clone, Serialize)]
struct SshExitPayload {
    id: u32,
}

#[tauri::command]
pub async fn ssh_connect(
    app: AppHandle,
    state: State<'_, SshState>,
    host: String,
    port: u16,
    username: String,
    auth_method: String,
    password: Option<String>,
    key_path: Option<String>,
    key_data: Option<String>,
    passphrase: Option<String>,
    cols: u16,
    rows: u16,
) -> Result<u32, String> {
    connect_ssh(app, state, host, port, username, auth_method, password, key_path, key_data, passphrase, cols, rows).await
}

// Shared by connect_ssh (interactive tab) and macro_exec::run (exec-mode
// macros) -- both need a fresh, authenticated SSH connection before doing
// anything channel-specific.
pub async fn authenticate(
    host: &str,
    port: u16,
    username: String,
    auth_method: &str,
    password: Option<String>,
    key_path: Option<String>,
    key_data: Option<String>,
    passphrase: Option<String>,
) -> Result<Handle<SshClientHandler>, String> {
    let mut config = client::Config::default();
    // Native SSH keepalive: sends keepalive message every 20s if no data received;
    // drops dead session after 3 missed replies (60s total)
    config.keepalive_interval = Some(std::time::Duration::from_secs(20));
    config.keepalive_max = 3;
    let config = Arc::new(config);
    let verification_error = Arc::new(Mutex::new(None));
    let handler = SshClientHandler::new(host.to_string(), port, verification_error.clone());
    let connect_res = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        client::connect(config, (host, port), handler),
    )
    .await
    .map_err(|_| "Connection timed out after 20 seconds".to_string())?;

    let mut handle = match connect_res {
        Ok(h) => h,
        Err(e) => {
            if let Some(reason) = verification_error.lock().await.take() {
                return Err(reason);
            }
            return Err(e.to_string());
        }
    };

    let authenticated = match auth_method {
        "password" => {
            let password = password.ok_or("password required for password auth")?;
            tokio::time::timeout(
                std::time::Duration::from_secs(20),
                handle.authenticate_password(username, password)
            )
            .await
            .map_err(|_| "Password authentication timed out after 20 seconds".to_string())?
            .map_err(|e| e.to_string())?
            .success()
        }
        "key" => {
            let key_pair = if let Some(ref data) = key_data {
                decode_secret_key(data, passphrase.as_deref()).map_err(|e| e.to_string())?
            } else if let Some(ref path) = key_path {
                load_secret_key(path, passphrase.as_deref()).map_err(|e| e.to_string())?
            } else {
                return Err("key data or key path required for key auth".into());
            };

            let hash_alg = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|e| e.to_string())?
                .flatten();
            tokio::time::timeout(
                std::time::Duration::from_secs(20),
                handle.authenticate_publickey(username, PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg))
            )
            .await
            .map_err(|_| "Key authentication timed out after 20 seconds".to_string())?
            .map_err(|e| e.to_string())?
            .success()
        }
        other => return Err(format!("unknown auth method: {other}")),
    };

    if !authenticated {
        let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "English").await;
        return Err("SSH authentication failed".into());
    }

    Ok(handle)
}

// Shared by the ad-hoc connect form (ssh_connect) and saved profiles
// (vault::profile_connect) -- profiles decrypt their secrets and call
// straight into this, so plaintext credentials never round-trip back out
// to the frontend just to reconnect.
pub async fn connect_ssh(
    app: AppHandle,
    state: State<'_, SshState>,
    host: String,
    port: u16,
    username: String,
    auth_method: String,
    password: Option<String>,
    key_path: Option<String>,
    key_data: Option<String>,
    passphrase: Option<String>,
    cols: u16,
    rows: u16,
) -> Result<u32, String> {
    let handle = authenticate(&host, port, username, &auth_method, password, key_path, key_data, passphrase).await?;

    let channel = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    channel
        .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
        .await
        .map_err(|e| e.to_string())?;
    channel.request_shell(false).await.map_err(|e| e.to_string())?;

    let (mut read_half, write_half) = channel.split();

    let id = state.next_id.fetch_add(1, Ordering::SeqCst);
    state
        .sessions
        .lock()
        .await
        .insert(id, SshSession { write_half, handle });

    tauri::async_runtime::spawn(async move {
        while let Some(msg) = read_half.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    let data = String::from_utf8_lossy(&data).into_owned();
                    if app.emit("ssh-output", SshOutputPayload { id, data }).is_err() {
                        break;
                    }
                }
                ChannelMsg::Close | ChannelMsg::Eof => break,
                _ => {}
            }
        }
        let _ = app.emit("ssh-exit", SshExitPayload { id });
    });

    Ok(id)
}

#[tauri::command]
pub async fn ssh_write(state: State<'_, SshState>, id: u32, data: String) -> Result<(), String> {
    let sessions = state.sessions.lock().await;
    let session = sessions.get(&id).ok_or("no such ssh session")?;
    session.write_half.data(data.as_bytes()).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ssh_resize(state: State<'_, SshState>, id: u32, cols: u16, rows: u16) -> Result<(), String> {
    let sessions = state.sessions.lock().await;
    let session = sessions.get(&id).ok_or("no such ssh session")?;
    session
        .write_half
        .window_change(cols as u32, rows as u32, 0, 0)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ssh_kill(state: State<'_, SshState>, id: u32) -> Result<(), String> {
    let session = state.sessions.lock().await.remove(&id);
    if let Some(session) = session {
        let _ = session.handle.disconnect(Disconnect::ByApplication, "", "English").await;
    }
    Ok(())
}


