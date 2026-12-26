//! Updates the app itself from its GitHub releases. Each release carries a
//! `latest.json` (version, one signed bundle per platform); a bundle is only
//! installed when its signature matches the public key in tauri.conf.json.

use std::sync::Mutex;
use std::time::Duration;

use tauri::{AppHandle, Runtime, State};
use tauri_plugin_updater::{Update, UpdaterBuilder, UpdaterExt};

use crate::tools::{emit_progress, net_err};

/// The update found at startup, then its downloaded bundle.
#[derive(Default)]
pub struct Pending {
    update: Mutex<Option<Update>>,
    bundle: Mutex<Option<Vec<u8>>>,
}

/// The updater with the app's own TLS, so it also works with a wrong clock.
fn builder<R: Runtime>(app: &AppHandle<R>) -> Result<UpdaterBuilder, String> {
    let tls = crate::clock_tls::client_config()?;
    Ok(app.updater_builder().configure_client(move |c| {
        c.connect_timeout(Duration::from_secs(10)).tls_backend_preconfigured(tls.clone())
    }))
}

/// The version of the newer release, if there is one.
#[tauri::command]
pub async fn check_update(app: AppHandle, pending: State<'_, Pending>) -> Result<Option<String>, String> {
    if cfg!(debug_assertions) {
        return Ok(None); // `tauri dev` is not an installed app
    }
    let updater = builder(&app)?.build().map_err(|e| net_err(&e))?;
    let found = tokio::time::timeout(Duration::from_secs(20), updater.check())
        .await
        .map_err(|_| "Recherche de mise à jour : délai dépassé.".to_string())?
        .map_err(|e| net_err(&e))?;
    let version = found.as_ref().map(|u| u.version.clone());
    *pending.update.lock().map_err(|e| e.to_string())? = found;
    Ok(version)
}

/// Downloads the update and checks its signature. Progress goes to "update-progress".
#[tauri::command]
pub async fn download_update(app: AppHandle, pending: State<'_, Pending>) -> Result<(), String> {
    let update = pending.update.lock().map_err(|e| e.to_string())?.clone().ok_or("Aucune mise à jour à installer.")?;
    let (mut done, mut last) = (0u64, 0u32);
    let bundle = update
        .download(
            |chunk, total| {
                done += chunk as u64;
                let percent = total.filter(|&t| t > 0).map_or(0, |t| (done * 100 / t).min(100) as u32);
                if percent != last {
                    last = percent;
                    emit_progress(&app, "update-progress", "downloading", percent, "");
                }
            },
            || {},
        )
        .await
        .map_err(|e| net_err(&e))?;
    *pending.bundle.lock().map_err(|e| e.to_string())? = Some(bundle);
    Ok(())
}

/// Installs the downloaded update and restarts the app. On Windows the
/// installer closes the app and reopens it.
#[tauri::command]
pub async fn install_update(app: AppHandle, pending: State<'_, Pending>) -> Result<(), String> {
    let update = pending.update.lock().map_err(|e| e.to_string())?.clone().ok_or("Aucune mise à jour à installer.")?;
    let bundle = pending.bundle.lock().map_err(|e| e.to_string())?.take().ok_or("Mise à jour non téléchargée.")?;
    update.install(bundle).map_err(|e| net_err(&e))?;
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    // Tauri's dialogs need version 6 of comctl32, which Windows only loads for a
    // program whose manifest asks for it; test programs have none by default.
    #[cfg(all(windows, target_env = "msvc"))]
    #[used]
    #[link_section = ".drectve"]
    static MANIFEST: [u8; MANIFEST_ARG.len()] = *MANIFEST_ARG;
    #[cfg(all(windows, target_env = "msvc"))]
    const MANIFEST_ARG: &[u8; 168] = b" /MANIFESTDEPENDENCY:\"type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'\" ";

    // A throwaway key pair, and its signature of b"fake bundle".
    const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IERDNDYzRjU2Q0RCOEU4ODQKUldTRTZMak5WajlHM0lxQjBvNWRKbG0xc3M0dGcxU0I5SzlPWFNEWUZxMHRLZW5jc0tTYzBXb3UK";
    const SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVTRTZMak5WajlHM01EY3JrQWpackpFNnFaei9BTjk5T1d6QkIySGx4Wkd1SVU5N05iaWZ6QjNTaTBaclg4dHloN0pQeWFoR0NzQzlhbkQrYWtXcDlEL1k1ZVZGU1UwUVE4PQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk4Mjg4MTQ4CWZpbGU6Yi5iaW4KaXZVZVFUQ0VWcVZOUTRPZWdKaWhQN09uNG83ZzVacFFwcUtHZEY1ejJVV0VrQ0g0T1JxbklLenN0c09DSFpMUWZuSXZDS0xGZ0UzK3daRGkvZklaQXc9PQo=";

    /// Serves latest.json, then the bundle, over plain HTTP on loopback.
    fn serve(version: &str, bundle: &'static [u8]) -> tauri::Url {
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let platform = serde_json::json!({ "url": format!("{base}/bundle"), "signature": SIGNATURE });
        let latest = serde_json::json!({ "version": version, "platforms": {
            "windows-x86_64": platform, "darwin-aarch64": platform, "darwin-x86_64": platform, "linux-x86_64": platform,
        }})
        .to_string();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let body = if buf[..n].starts_with(b"GET /bundle") { bundle } else { latest.as_bytes() };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        format!("{base}/latest.json").parse().unwrap()
    }

    async fn check(version: &str, bundle: &'static [u8]) -> Option<Update> {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.package_info_mut().version = "0.2.11".parse().unwrap();
        context.config_mut().plugins.0.insert("updater".into(), serde_json::json!({ "pubkey": PUBKEY }));
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context)
            .unwrap();
        let updater = builder(app.handle()).unwrap().endpoints(vec![serve(version, bundle)]).unwrap().build().unwrap();
        updater.check().await.unwrap()
    }

    #[tokio::test]
    async fn only_a_newer_signed_release_is_accepted() {
        assert!(check("0.2.11", b"fake bundle").await.is_none());
        assert!(check("0.2.9", b"fake bundle").await.is_none());

        let update = check("0.2.12", b"fake bundle").await.expect("newer version");
        assert_eq!(update.version, "0.2.12");
        assert_eq!(update.download(|_, _| {}, || {}).await.unwrap(), b"fake bundle");

        let tampered = check("0.2.12", b"evil bundle").await.expect("newer version");
        assert!(tampered.download(|_, _| {}, || {}).await.is_err());
    }

    /// The published latest.json, seen from an older version: the bundle for this
    /// platform downloads and matches the public key shipped in tauri.conf.json.
    #[tokio::test]
    #[ignore]
    async fn live_published_update() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.package_info_mut().version = "0.2.11".parse().unwrap();
        context.config_mut().plugins.0.insert("updater".into(), conf["plugins"]["updater"].clone());
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context)
            .unwrap();
        let update = builder(app.handle()).unwrap().build().unwrap().check().await.unwrap().expect("newer version");
        println!("{} {}", update.version, update.download_url);
        println!("{} bytes", update.download(|_, _| {}, || {}).await.unwrap().len());
    }
}
