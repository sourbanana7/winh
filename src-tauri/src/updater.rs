use crate::smtc::now_unix_ms;
use crate::window_manager::{shutdown_app, AppState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

const RELEASES_API: &str = "https://api.github.com/repos/sourbanana7/winh/releases/latest";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const FIRST_CHECK_DELAY_SECS: u64 = 6;
const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;
const NOTES_LIMIT: usize = 1500;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub current_version: String,
    pub status: String,
    pub latest_version: Option<String>,
    pub notes: Option<String>,
    pub error: Option<String>,
    pub checked_at: Option<i64>,
}

#[derive(Clone)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
    sha256: Option<String>,
}

#[derive(Clone)]
struct PendingRelease {
    version: String,
    setup: Option<ReleaseAsset>,
    portable: Option<ReleaseAsset>,
}

pub struct Updater {
    state: Mutex<UpdateState>,
    pending: Mutex<Option<PendingRelease>>,
    update_dir: PathBuf,
    busy: AtomicBool,
    client: reqwest::Client,
}

impl Updater {
    pub fn new(update_dir: PathBuf) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(format!(
                "Winh/{} (https://github.com/sourbanana7/winh)",
                CURRENT_VERSION
            ))
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            state: Mutex::new(UpdateState {
                current_version: CURRENT_VERSION.to_string(),
                status: "idle".to_string(),
                latest_version: None,
                notes: None,
                error: None,
                checked_at: None,
            }),
            pending: Mutex::new(None),
            update_dir,
            busy: AtomicBool::new(false),
            client,
        }
    }

    pub fn snapshot(&self) -> UpdateState {
        self.state.lock().unwrap().clone()
    }

    fn emit_state(app: &AppHandle, state: &UpdateState) {
        if app.get_webview_window("settings").is_some() {
            let _ = app.emit_to("settings", "update-state", state);
        }
    }

    fn update<F: FnOnce(&mut UpdateState)>(&self, app: &AppHandle, mutate: F) -> UpdateState {
        let snapshot = {
            let mut guard = self.state.lock().unwrap();
            mutate(&mut guard);
            guard.clone()
        };
        Self::emit_state(app, &snapshot);
        snapshot
    }

    pub async fn check_now(&self, app: &AppHandle, manual: bool) -> UpdateState {
        if self.busy.swap(true, Ordering::SeqCst) {
            return self.snapshot();
        }
        if manual {
            self.update(app, |s| {
                s.status = "checking".to_string();
                s.error = None;
            });
        }
        let result = self.fetch_release().await;
        let now = now_unix_ms();
        match result {
            Ok(release) => self.apply_release(app, release, now, manual),
            Err(err) => {
                if manual {
                    self.update(app, |s| {
                        s.status = "error".to_string();
                        s.error = Some(err);
                        s.checked_at = Some(now);
                    });
                }
            }
        }
        self.busy.store(false, Ordering::SeqCst);
        self.snapshot()
    }

    fn apply_release(&self, app: &AppHandle, release: GhRelease, now: i64, manual: bool) {
        let latest = release
            .tag_name
            .trim()
                    .trim_start_matches(|c| c == 'v' || c == 'V')
            .to_string();
        if !latest.is_empty() && is_newer_version(&latest, CURRENT_VERSION) {
            let setup = pick_asset(&release.assets, true);
            let portable = pick_asset(&release.assets, false);
            if setup.is_none() && portable.is_none() {
                if manual {
                    self.update(app, |s| {
                        s.status = "error".to_string();
                        s.error = Some("No Windows download was found for this release".to_string());
                        s.checked_at = Some(now);
                    });
                }
                return;
            }
            let notes = release
                .body
                .clone()
                .unwrap_or_default()
                .trim()
                .chars()
                .take(NOTES_LIMIT)
                .collect::<String>();
            *self.pending.lock().unwrap() = Some(PendingRelease {
                version: latest.clone(),
                setup,
                portable,
            });
            self.update(app, |s| {
                s.status = "available".to_string();
                s.latest_version = Some(latest);
                s.notes = Some(notes);
                s.error = None;
                s.checked_at = Some(now);
            });
        } else {
            *self.pending.lock().unwrap() = None;
            self.update(app, |s| {
                s.status = "up_to_date".to_string();
                s.latest_version = None;
                s.notes = None;
                s.error = None;
                s.checked_at = Some(now);
            });
        }
    }

    async fn fetch_release(&self) -> Result<GhRelease, String> {
        let response = self
            .client
            .get(RELEASES_API)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("Could not reach GitHub: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "GitHub returned status {}",
                response.status().as_u16()
            ));
        }
        response
            .json::<GhRelease>()
            .await
            .map_err(|e| format!("Unexpected release data: {e}"))
    }

    pub async fn install_now(&self, app: &AppHandle) -> Result<(), String> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("An update check or install is already in progress".to_string());
        }
        let result = self.install_inner(app).await;
        self.busy.store(false, Ordering::SeqCst);
        if let Err(err) = &result {
                    let still_offered = self.pending.lock().unwrap().is_some();
            self.update(app, |s| {
                        s.status = if still_offered {
                            "available".to_string()
                        } else {
                            "error".to_string()
                        };
                s.error = Some(err.clone());
            });
        }
        result
    }

    async fn install_inner(&self, app: &AppHandle) -> Result<(), String> {
        let release = self
            .pending
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "No update is ready to install".to_string())?;
        if !is_newer_version(&release.version, CURRENT_VERSION) {
            return Err("The available update is no longer newer than this version".to_string());
        }

        let (kind, asset) = select_install_asset(&release, is_installed_build())?;

        self.update(app, |s| {
            s.status = "downloading".to_string();
            s.error = None;
        });

        let response = self
            .client
            .get(&asset.url)
            .send()
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Download failed with status {}",
                response.status().as_u16()
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| format!("Download failed: {e}"))?;
        if bytes.is_empty() {
            return Err("Downloaded update was empty".to_string());
        }
        if asset.size > 0 && bytes.len() as u64 != asset.size {
            return Err("Update download size did not match the release".to_string());
        }
        if let Some(expected) = &asset.sha256 {
            if !sha256_hex(&bytes).eq_ignore_ascii_case(expected) {
                return Err("Update failed its integrity check".to_string());
            }
        }

        fs::create_dir_all(&self.update_dir)
            .map_err(|e| format!("Could not create update folder: {e}"))?;
        if let Ok(entries) = fs::read_dir(&self.update_dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let dest = self.update_dir.join(safe_file_name(&asset.name));
        fs::write(&dest, &bytes).map_err(|e| format!("Could not save the update: {e}"))?;

        self.update(app, |s| {
            s.status = "installing".to_string();
        });

        if kind == "setup" {
            Command::new(&dest)
                .args(["/P", "/UPDATE", "/R"])
                .spawn()
                .map_err(|e| format!("Could not start the installer: {e}"))?;
        } else {
            let current = std::env::current_exe()
                .map_err(|e| format!("Could not locate the running app: {e}"))?;
            start_portable_swap(std::process::id(), &dest, &current)
                .map_err(|e| format!("Could not start the updater helper: {e}"))?;
        }

        quit_for_update(app);
        Ok(())
    }
}

pub fn spawn_update_checks(app: AppHandle, updater: Arc<Updater>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(FIRST_CHECK_DELAY_SECS)).await;
        loop {
            updater.check_now(&app, false).await;
            tokio::time::sleep(Duration::from_secs(CHECK_INTERVAL_SECS)).await;
        }
    });
}

fn quit_for_update(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        let state = app.state::<Arc<AppState>>().inner().clone();
        shutdown_app(&app, &state);
    });
}

fn is_installed_build() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    if exe
        .parent()
        .map(|dir| dir.join("uninstall.exe").is_file())
        .unwrap_or(false)
    {
        return true;
    }
    let exe_norm = exe.to_string_lossy().to_ascii_lowercase();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let prefix = PathBuf::from(&local).join("Winh");
        if exe_norm.starts_with(&prefix.to_string_lossy().to_ascii_lowercase()) {
            return true;
        }
    }
    for var in ["PROGRAMFILES", "PROGRAMW6432", "PROGRAMFILES(X86)"] {
        if let Ok(pf) = std::env::var(var) {
            let prefix = PathBuf::from(pf).join("Winh");
            if exe_norm.starts_with(&prefix.to_string_lossy().to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

fn select_install_asset(
    release: &PendingRelease,
    installed: bool,
) -> Result<(String, ReleaseAsset), String> {
    let primary = if installed {
        release.setup.as_ref()
    } else {
        release.portable.as_ref()
    };
    if let Some(asset) = primary {
        return Ok((
            if installed { "setup" } else { "portable" }.to_string(),
            asset.clone(),
        ));
    }
    let fallback = if installed {
        release.portable.as_ref()
    } else {
        release.setup.as_ref()
    };
    if let Some(asset) = fallback {
        return Ok((
            if installed { "portable" } else { "setup" }.to_string(),
            asset.clone(),
        ));
    }
    Err("No compatible download was found for this release".to_string())
}

fn pick_asset(assets: &[GhAsset], setup: bool) -> Option<ReleaseAsset> {
    let prefix = if setup { "winh-setup-" } else { "winh-portable-" };
    let chosen = assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        lower.starts_with(prefix) && lower.ends_with(".exe")
    })?;
    if chosen.browser_download_url.trim().is_empty() {
        return None;
    }
    let sha256 = chosen.digest.as_ref().and_then(|digest| {
        let trimmed = digest.trim();
        trimmed
            .strip_prefix("sha256:")
            .or_else(|| trimmed.strip_prefix("SHA256:"))
            .map(|value| value.to_ascii_lowercase())
    });
    Some(ReleaseAsset {
        name: chosen.name.clone(),
        url: chosen.browser_download_url.clone(),
        size: chosen.size,
        sha256,
    })
}

fn parse_version_parts(input: &str) -> [u64; 3] {
    let trimmed = input.trim().trim_start_matches(|c| c == 'v' || c == 'V');
    let core = trimmed
        .split(|c| c == '-' || c == '+')
        .next()
        .unwrap_or(trimmed);
    let mut parts = [0u64; 3];
    for (index, part) in core.split('.').take(3).enumerate() {
        parts[index] = part.trim().parse::<u64>().unwrap_or(0);
    }
    parts
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    parse_version_parts(latest) > parse_version_parts(current)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        "winh-update.exe".to_string()
    } else {
        cleaned
    }
}

fn ps_single_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

fn start_portable_swap(pid: u32, new_path: &Path, current: &Path) -> std::io::Result<()> {
    let new_arg = ps_single_quote(new_path);
    let cur_arg = ps_single_quote(current);
    let script = format!(
        "$ErrorActionPreference='SilentlyContinue'; Wait-Process -Id {pid} -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 300; $ok=$false; for($i=0;$i -lt 80 -and -not $ok;$i++){{ try {{ Copy-Item -LiteralPath '{new_arg}' -Destination '{cur_arg}' -Force -ErrorAction Stop; $ok=$true }} catch {{ Start-Sleep -Milliseconds 250 }} }}; if($ok){{ Start-Process -FilePath '{cur_arg}' }} else {{ Start-Process -FilePath '{new_arg}' }}"
    );
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW);
    command.spawn().map(|_| ())
}

#[tauri::command]
pub async fn update_state(updater: State<'_, Arc<Updater>>) -> Result<UpdateState, String> {
    Ok(updater.snapshot())
}

#[tauri::command]
pub async fn update_check(
    app: AppHandle,
    updater: State<'_, Arc<Updater>>,
) -> Result<UpdateState, String> {
    let updater = Arc::clone(updater.inner());
    Ok(updater.check_now(&app, true).await)
}

#[tauri::command]
pub async fn update_install(
    app: AppHandle,
    updater: State<'_, Arc<Updater>>,
) -> Result<(), String> {
    let updater = Arc::clone(updater.inner());
    updater.install_now(&app).await
}