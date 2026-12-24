//! Checks GitHub release metadata for Captu and downloads/installs updates.

use rustolonia::AppScope;
use serde::Deserialize;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LATEST_RELEASE: &str = "https://api.github.com/repos/sergioaldair21-design/captu/releases/latest";
const RELEASES: &str = "https://github.com/sergioaldair21-design/captu/releases";
const FIRST_CHECK: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(60 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_JSON: u64 = 1024 * 1024;
#[cfg(any(windows, test))]
const MAX_ASSET_BYTES: u64 = 200 * 1024 * 1024;
static BUSY: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UpdateInfo {
    tag: String,
    asset_name: Option<String>,
    asset_url: Option<String>,
}

fn version(text: &str) -> Option<[u32; 3]> {
    let mut parts = text.split('.');
    let mut next = || {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse::<u32>().ok()
    };
    let parsed = [next()?, next()?, next()?];
    parts.next().is_none().then_some(parsed)
}

fn is_trusted_download_url(url: &str) -> bool {
    url.starts_with("https://github.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
}

fn pick_windows_asset(assets: &[ReleaseAsset]) -> Option<(String, String)> {
    let preferred_zip = if cfg!(target_arch = "aarch64") {
        "captu-windows-arm64.zip"
    } else {
        "captu-windows-x64.zip"
    };
    if let Some(asset) = assets.iter().find(|a| {
        a.name.eq_ignore_ascii_case(preferred_zip)
            && is_trusted_download_url(&a.browser_download_url)
    }) {
        return Some((asset.name.clone(), asset.browser_download_url.clone()));
    }
    assets
        .iter()
        .find(|a| {
            a.name.eq_ignore_ascii_case("captu.exe")
                && is_trusted_download_url(&a.browser_download_url)
        })
        .map(|a| (a.name.clone(), a.browser_download_url.clone()))
}

#[cfg(any(windows, test))]
fn validate_pe_header(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == b'M' && bytes[1] == b'Z'
}

fn newer_release(json: &[u8], current: [u32; 3]) -> Result<Option<UpdateInfo>, String> {
    let release: Release = serde_json::from_slice(json)
        .map_err(|error| format!("GitHub returned an unexpected release description: {error}"))?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let number = release
        .tag_name
        .strip_prefix('v')
        .and_then(version)
        .ok_or_else(|| {
            format!(
                "GitHub returned an invalid release tag: {:?}",
                release.tag_name
            )
        })?;
    if number <= current {
        return Ok(None);
    }
    let (asset_name, asset_url) = match pick_windows_asset(&release.assets) {
        Some((name, url)) => (Some(name), Some(url)),
        None => (None, None),
    };
    Ok(Some(UpdateInfo {
        tag: release.tag_name,
        asset_name,
        asset_url,
    }))
}

fn fetch() -> Result<Option<UpdateInfo>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .max_redirects(0)
        .user_agent(concat!("Captu/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let response = match agent
        .get(LATEST_RELEASE)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if response.status() != 200 {
        return Err(format!(
            "GitHub returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut json = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_JSON + 1)
        .read_to_end(&mut json)
        .map_err(|error| error.to_string())?;
    if json.len() as u64 > MAX_JSON {
        return Err("GitHub's release response exceeded the size limit".into());
    }
    newer_release(
        &json,
        version(env!("CARGO_PKG_VERSION")).expect("the package version is X.Y.Z"),
    )
}

/// Packaged Windows copies receive updates from App Installer instead.
#[cfg(windows)]
pub(crate) fn enabled() -> bool {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_INSUFFICIENT_BUFFER};
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let mut length = 0;
        // SAFETY: size query with a valid length pointer and null buffer.
        match unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) } {
            APPMODEL_ERROR_NO_PACKAGE => true,
            ERROR_INSUFFICIENT_BUFFER => false,
            error => {
                eprintln!("Could not determine whether App Installer handles updates: {error}");
                false
            }
        }
    })
}

#[cfg(not(windows))]
pub(crate) fn enabled() -> bool {
    true
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|last| now < last || now - last >= CHECK_EVERY.as_secs())
}

pub(crate) fn start(scope: &AppScope) {
    if !enabled() || std::env::var_os("JIFFSHOT_UITEST").is_some() {
        return;
    }
    let timer = scope.clone();
    if let Err(error) = scope.spawn(async move {
        let mut interval = FIRST_CHECK;
        loop {
            match timer.delay(interval) {
                Ok(wait) => {
                    if wait.await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    eprintln!("Could not schedule an update check: {error}");
                    break;
                }
            }
            interval = TICK;
            if crate::app::with(|app| {
                app.settings.updates.automatic && check_due(app.settings.updates.last_check, now())
            }) == Some(true)
            {
                check(&timer, false);
            }
        }
    }) {
        eprintln!("Could not start automatic update checks: {error}");
    }
}

pub(crate) fn check_now(scope: &AppScope) {
    if enabled() {
        check(scope, true);
    }
}

fn check(scope: &AppScope, manual: bool) {
    if BUSY.swap(true, Ordering::AcqRel) {
        if manual {
            toast(
                jiffshot_i18n::t("update.title"),
                jiffshot_i18n::t("update.busy"),
                false,
            );
        }
        return;
    }
    crate::app::with(|app| {
        app.settings.updates.last_check = Some(now());
        if let Err(error) = app.settings.try_save() {
            eprintln!("Could not save the update check time: {error}");
        }
    });
    let ui = scope.clone();
    let thread = std::thread::Builder::new()
        .name("captu-update-check".into())
        .spawn(move || {
            let result = fetch();
            let dialog = ui.clone();
            if let Err(error) = ui.post(move || {
                BUSY.store(false, Ordering::Release);
                match result {
                    Ok(Some(info)) if manual => offer(&dialog, info),
                    Ok(Some(info)) => {
                        if crate::app::with(|app| app.settings.updates.automatic) == Some(true) {
                            announce(&info.tag);
                        }
                    }
                    Ok(None) if manual => toast(
                        jiffshot_i18n::t("update.up_to_date"),
                        &jiffshot_i18n::tf(
                            "update.up_to_date_detail",
                            &[("version", env!("CARGO_PKG_VERSION"))],
                        ),
                        false,
                    ),
                    Ok(None) => {}
                    Err(error) => check_failed(&error, manual),
                }
            }) {
                BUSY.store(false, Ordering::Release);
                eprintln!("Could not return the update check result to the UI: {error}");
            }
        });
    if let Err(error) = thread {
        BUSY.store(false, Ordering::Release);
        check_failed(&error.to_string(), manual);
    }
}

fn toast(title: &str, detail: &str, problem: bool) {
    crate::app::with(|app| app.toast(title, detail, problem));
}

fn announce(tag: &str) {
    let path = format!(
        "{} > {}",
        jiffshot_i18n::t("menu.help").replace('_', ""),
        jiffshot_i18n::t("menu.help.check_updates").replace('_', ""),
    );
    toast(&available_title(tag), &path, false);
}

fn available_title(tag: &str) -> String {
    jiffshot_i18n::tf("update.available", &[("version", &tag[1..])])
}

fn offer(scope: &AppScope, info: UpdateInfo) {
    crate::app::with(|app| app.show_editor());
    let Some(owner) = scope.main_window() else {
        announce(&info.tag);
        return;
    };
    let url = format!("{RELEASES}/tag/{}", info.tag);
    #[cfg(windows)]
    let (install_label, install_scope) = if info.asset_url.is_some() {
        (Some("Descargar e instalar"), Some(scope.clone()))
    } else {
        (None, None)
    };
    #[cfg(not(windows))]
    let install_label: Option<&str> = None;

    let tag = info.tag.clone();
    let result = crate::ui::dialogs::update_available(
        scope,
        &owner,
        env!("CARGO_PKG_VERSION"),
        &tag[1..],
        &url,
        install_label,
        move || {
            #[cfg(windows)]
            if let Some(install_scope) = install_scope {
                download_and_install(&install_scope, info);
            }
            #[cfg(not(windows))]
            let _ = info;
        },
    );
    if let Err(error) = result {
        eprintln!("Could not display the update dialog: {error}");
        announce(&tag);
    }
}

#[cfg(windows)]
fn download_and_install(scope: &AppScope, info: UpdateInfo) {
    let (Some(asset_name), Some(asset_url)) = (info.asset_name, info.asset_url) else {
        return;
    };
    if !is_trusted_download_url(&asset_url) {
        toast(
            jiffshot_i18n::t("update.install_failed"),
            "La URL de descarga no pertenece a GitHub.",
            true,
        );
        return;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        toast(
            jiffshot_i18n::t("update.title"),
            jiffshot_i18n::t("update.busy"),
            false,
        );
        return;
    }
    toast(
        jiffshot_i18n::t("update.title"),
        &jiffshot_i18n::tf("update.downloading", &[("version", &info.tag[1..])]),
        false,
    );

    let ui = scope.clone();
    let spawned = std::thread::Builder::new()
        .name("captu-update-install".into())
        .spawn(move || {
            let result = stage_and_launch_updater(&asset_name, &asset_url);
            if let Err(error) = ui.post(move || {
                BUSY.store(false, Ordering::Release);
                match result {
                    Ok(()) => {
                        toast(
                            jiffshot_i18n::t("update.done_title"),
                            "Reiniciando Captu para aplicar la actualización…",
                            false,
                        );
                        jiffshot_workflow::TrayAction::Exit.post();
                    }
                    Err(error) => {
                        toast(jiffshot_i18n::t("update.install_failed"), &error, true);
                    }
                }
            }) {
                BUSY.store(false, Ordering::Release);
                eprintln!("Could not finish update installation: {error}");
            }
        });
    if let Err(error) = spawned {
        BUSY.store(false, Ordering::Release);
        toast(
            jiffshot_i18n::t("update.install_failed"),
            &error.to_string(),
            true,
        );
    }
}

#[cfg(windows)]
fn stage_and_launch_updater(asset_name: &str, asset_url: &str) -> Result<(), String> {
    use std::io::Cursor;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .max_redirects(5)
        .user_agent(concat!("Captu/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let response = agent
        .get(asset_url)
        .call()
        .map_err(|error| format!("No se pudo descargar la actualización: {error}"))?;
    if response.status() != 200 {
        return Err(format!(
            "GitHub devolvió HTTP {} al descargar la actualización.",
            response.status().as_u16()
        ));
    }
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_ASSET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Error al leer la descarga: {error}"))?;
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err("El archivo de actualización excede el límite permitido.".into());
    }

    let local_dir = jiffshot_capture::paths::local_dir();
    let staging = local_dir.join("update-staging");
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("No se pudo preparar la carpeta temporal: {error}"))?;

    if asset_name.to_ascii_lowercase().ends_with(".zip") {
        let cursor = Cursor::new(&bytes);
        let mut archive = zip::ZipArchive::new(cursor)
            .map_err(|error| format!("El ZIP de actualización no es válido: {error}"))?;
        let mut found_exe = false;
        for i in 0..archive.len() {
            let file = archive
                .by_index(i)
                .map_err(|error| format!("Error al abrir entrada del ZIP: {error}"))?;
            let Some(rel_path) = file.enclosed_name().map(|p| p.to_path_buf()) else {
                return Err("El ZIP de actualización contiene una ruta no válida.".into());
            };
            let dest = staging.join(&rel_path);
            if file.is_dir() {
                std::fs::create_dir_all(&dest)
                    .map_err(|error| format!("Error al crear carpeta extraída: {error}"))?;
                continue;
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("Error al crear carpeta padre: {error}"))?;
            }
            let mut data = Vec::new();
            file.take(MAX_ASSET_BYTES)
                .read_to_end(&mut data)
                .map_err(|error| format!("Error al extraer {}: {error}", rel_path.display()))?;
            if rel_path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("captu.exe"))
            {
                if !validate_pe_header(&data) {
                    return Err("El captu.exe descargado no es un ejecutable válido.".into());
                }
                found_exe = true;
            }
            std::fs::write(&dest, &data)
                .map_err(|error| format!("Error al escribir {}: {error}", dest.display()))?;
        }
        if !found_exe {
            return Err("El paquete ZIP no contiene captu.exe.".into());
        }
    } else if asset_name.eq_ignore_ascii_case("captu.exe") {
        if !validate_pe_header(&bytes) {
            return Err("El ejecutable descargado no tiene una cabecera válida.".into());
        }
        std::fs::write(staging.join("captu.exe"), &bytes)
            .map_err(|error| format!("Error al guardar captu.exe: {error}"))?;
    } else {
        return Err(format!("Formato de actualización no soportado: {asset_name}"));
    }

    let exe = std::env::current_exe()
        .map_err(|error| format!("No se pudo ubicar el ejecutable actual: {error}"))?;
    let target_dir = exe
        .parent()
        .ok_or_else(|| "No se pudo determinar la carpeta de instalación.".to_owned())?;
    let pid = std::process::id();
    let script_path = local_dir.join("apply-update.ps1");
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$procId = {pid}
$deadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt $deadline) {{
    if (-not (Get-Process -Id $procId -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}
$staging = '{staging}'
$targetDir = '{target_dir}'
$targetExe = '{target_exe}'
$backupExe = "$targetExe.bak"
try {{
    if (Test-Path $targetExe) {{
        Copy-Item -Path $targetExe -Destination $backupExe -Force
    }}
    Copy-Item -Path (Join-Path $staging '*') -Destination $targetDir -Recurse -Force
    if (Test-Path $backupExe) {{
        Remove-Item $backupExe -Force -ErrorAction SilentlyContinue
    }}
    Remove-Item $staging -Recurse -Force -ErrorAction SilentlyContinue
    Start-Process -FilePath $targetExe
}} catch {{
    if (Test-Path $backupExe) {{
        Copy-Item -Path $backupExe -Destination $targetExe -Force -ErrorAction SilentlyContinue
    }}
    Start-Process -FilePath $targetExe -ErrorAction SilentlyContinue
}}
"#,
        pid = pid,
        staging = staging.display().to_string().replace('\'', "''"),
        target_dir = target_dir.display().to_string().replace('\'', "''"),
        target_exe = exe.display().to_string().replace('\'', "''"),
    );
    std::fs::write(&script_path, script)
        .map_err(|error| format!("No se pudo crear el script de actualización: {error}"))?;

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("No se pudo iniciar el actualizador: {error}"))?;
    Ok(())
}

fn check_failed(error: &str, manual: bool) {
    eprintln!("Update check failed: {error}");
    if manual {
        toast(jiffshot_i18n::t("update.check_failed"), error, true);
    }
}

pub(crate) fn apply_preference(app: &mut crate::app::App, automatic: Option<bool>) {
    let Some(automatic) = automatic else { return };
    if automatic != app.settings.updates.automatic {
        app.settings.updates.automatic = automatic;
        if let Err(error) = app.settings.try_save() {
            let message = format!("Could not save the update preference: {error}");
            eprintln!("{message}");
            app.set_status(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, prerelease: bool, assets: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag,
            "draft": draft,
            "prerelease": prerelease,
            "assets": assets,
        }))
        .expect("serialize release fixture")
    }

    #[test]
    fn newer_stable_release_extracts_windows_asset_and_handles_no_assets() {
        let with_zip = release(
            "v1.10.0",
            false,
            false,
            serde_json::json!([
                {
                    "name": "captu-windows-x64.zip",
                    "browser_download_url": "https://github.com/sergioaldair21-design/captu/releases/download/v1.10.0/captu-windows-x64.zip",
                    "size": 12345
                }
            ]),
        );
        let info = newer_release(&with_zip, [1, 9, 0]).unwrap().unwrap();
        assert_eq!(info.tag, "v1.10.0");
        assert_eq!(info.asset_name.as_deref(), Some("captu-windows-x64.zip"));
        assert!(info.asset_url.is_some());

        let without_assets = release("v1.10.0", false, false, serde_json::json!([]));
        let info_no_asset = newer_release(&without_assets, [1, 9, 0]).unwrap().unwrap();
        assert_eq!(info_no_asset.tag, "v1.10.0");
        assert!(info_no_asset.asset_url.is_none());

        for tag in ["v1.8.9", "v1.9.0"] {
            assert_eq!(
                newer_release(&release(tag, false, false, serde_json::json!([])), [1, 9, 0]),
                Ok(None)
            );
        }
    }

    #[test]
    fn draft_prerelease_and_invalid_tags_cannot_produce_a_release_link() {
        for (draft, prerelease) in [(true, false), (false, true)] {
            assert_eq!(
                newer_release(&release("v2.0.0", draft, prerelease, serde_json::json!([])), [1, 9, 0]),
                Ok(None)
            );
        }
        for tag in ["v2.0", "v2.0.0/elsewhere", "v2.0.0-beta", "v2.0.0.1"] {
            assert!(
                newer_release(&release(tag, false, false, serde_json::json!([])), [1, 9, 0]).is_err(),
                "{tag}"
            );
        }
    }

    #[test]
    fn validate_pe_header_checks_mz_magic() {
        assert!(validate_pe_header(b"MZ\x90\x00"));
        assert!(!validate_pe_header(b"PK\x03\x04"));
        assert!(!validate_pe_header(b"M"));
    }

    #[test]
    fn pick_windows_asset_rejects_untrusted_hosts() {
        let assets = vec![ReleaseAsset {
            name: "captu.exe".into(),
            browser_download_url: "https://evil.example/captu.exe".into(),
            size: 100,
        }];
        assert!(pick_windows_asset(&assets).is_none());
    }
}
