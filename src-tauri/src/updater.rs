use std::process::Command;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: f64,
    pub speed_bytes_per_sec: u64,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DownloadInstallParams {
    pub asset_url: String,
    pub version: String,
    pub passive: Option<bool>,
}

#[tauri::command]
pub async fn app_download_and_install_update(
    app: AppHandle,
    params: DownloadInstallParams,
) -> Result<(), String> {
    // 1. Resolve temp destination path: %TEMP%\termizen_setup_<version>.<ext>
    let temp_dir = std::env::temp_dir();
    let clean_version = params.version.trim().trim_start_matches('v');
    let is_msi = params.asset_url.to_lowercase().ends_with(".msi");
    let ext = if is_msi { "msi" } else { "exe" };
    let file_name = format!("termizen_setup_{}.{}", clean_version, ext);
    let dest_path = temp_dir.join(file_name);

    // 2. Fetch the asset using reqwest (automatically follows redirects)
    let client = reqwest::Client::builder()
        .user_agent("termizen-updater")
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let response = client
        .get(&params.asset_url)
        .send()
        .await
        .map_err(|e| format!("Failed to connect to update asset: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("Download failed with HTTP status: {}", response.status()));
    }

    let total_bytes = response.content_length();

    // 3. Open temporary file for writing
    let mut file = tokio::fs::File::create(&dest_path)
        .await
        .map_err(|e| format!("Failed to create installer file: {}", e))?;

    let mut stream = response.bytes_stream();
    let mut downloaded_bytes = 0u64;
    let mut last_emit = std::time::Instant::now();
    let mut bytes_since_last_emit = 0u64;
    let mut current_speed = 0u64;

    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|e| format!("Error downloading chunk: {}", e))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Error writing chunk to disk: {}", e))?;

        downloaded_bytes += chunk.len() as u64;
        bytes_since_last_emit += chunk.len() as u64;

        if last_emit.elapsed().as_millis() >= 120 {
            let elapsed_secs = last_emit.elapsed().as_secs_f64();
            if elapsed_secs > 0.0 {
                current_speed = (bytes_since_last_emit as f64 / elapsed_secs) as u64;
            }
            bytes_since_last_emit = 0;
            last_emit = std::time::Instant::now();

            let percent = if let Some(tot) = total_bytes {
                if tot > 0 {
                    ((downloaded_bytes as f64 / tot as f64) * 100.0).min(99.9)
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let _ = app.emit(
                "update-download-progress",
                DownloadProgress {
                    downloaded_bytes,
                    total_bytes,
                    percent,
                    speed_bytes_per_sec: current_speed,
                },
            );
        }
    }

    // Flush and close file
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush installer file: {}", e))?;
    drop(file);

    // Final 100% progress emit
    let _ = app.emit(
        "update-download-progress",
        DownloadProgress {
            downloaded_bytes,
            total_bytes: Some(downloaded_bytes),
            percent: 100.0,
            speed_bytes_per_sec: 0,
        },
    );

    let _ = app.emit("update-download-complete", ());

    // 4. Launch the installer AFTER this process exits so file locks are released immediately.
    let is_passive = params.passive.unwrap_or(true);
    let dest_str = dest_path.to_string_lossy().to_string();

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let launch_cmd = if is_msi {
            let flag = if is_passive { " /passive" } else { "" };
            format!("ping -n 2 127.0.0.1 >nul & start \"\" msiexec /i \"{}\"{}", dest_str, flag)
        } else {
            // NSIS passive mode flag is /P
            let flag = if is_passive { " /P" } else { "" };
            format!("ping -n 2 127.0.0.1 >nul & start \"\" \"{}\"{}", dest_str, flag)
        };

        let mut cmd = Command::new("cmd.exe");
        cmd.raw_arg(format!("/C \"{}\"", launch_cmd));
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
            .map_err(|e| format!("Failed to launch installer ({}): {}", dest_path.display(), e))?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut cmd = Command::new(&dest_path);
        if is_passive {
            cmd.arg("/passive");
        }
        cmd.spawn()
            .map_err(|e| format!("Failed to launch installer ({}): {}", dest_path.display(), e))?;
    }

    // 5. Force-exit immediately instead of waiting on WebView2/tray/background-task shutdown
    // so the installer never hangs waiting for Termizen to close.
    std::process::exit(0);
}

