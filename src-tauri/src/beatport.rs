//! Beatport playlists. beatport.com sits behind a Cloudflare check that only a
//! real browser passes, and a library playlist may need the user's login: the
//! page is opened in a visible app window, where the user answers the check or
//! logs in if asked. A script then reads the track list off the page and hands
//! it back by navigating to a fake address that the window intercepts (the
//! Beatport window gets no access to the app's commands).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::sources::{Playlist, Track};

const LABEL: &str = "beatport";
const RESULT_HOST: &str = "dj-playlist-toolkit.invalid";

/// Runs in the Beatport window on every page. On the wanted playlist it
/// scrolls through the list (it may only render the rows in view), collects
/// the tracks until no new one shows up, follows a "next page" link if the
/// list is paginated, then sends everything back.
const SCRIPT: &str = r#"
(() => {
  if (window.top !== window) return;
  const WANT = "__ID__";
  const KEY = "djpt-beatport-" + WANT;
  const here = () => (location.pathname.match(/\/playlists\/(?:[^/]+\/)?(\d+)/) || [])[1];
  const saved = () => { try { return JSON.parse(sessionStorage.getItem(KEY)) || {}; } catch (e) { return {}; } };
  const info = () => {
    try {
      const d = JSON.parse(document.getElementById("__NEXT_DATA__").textContent);
      const q = (d.props.pageProps.dehydratedState.queries || [])
        .map((x) => x.state && x.state.data).find((x) => x && x.track_count != null) || {};
      return { name: q.name || d.props.pageProps.name || "", total: q.track_count == null ? null : q.track_count };
    } catch (e) { return { name: "", total: null }; }
  };
  const read = (a) => {
    const cell = a.closest('[class*="DetailsCell-style__Stylized"]') || a.parentElement.parentElement;
    const mixEl = a.querySelector('[class*="MixName"]');
    const mix = mixEl ? mixEl.textContent.trim() : "";
    const title = (a.getAttribute("title") || a.textContent.replace(mix, "")).trim();
    const artists = [];
    cell.querySelectorAll('a[href*="/artist/"]').forEach((x) => {
      const n = (x.getAttribute("title") || x.textContent).trim();
      if (n && !artists.includes(n)) artists.push(n);
    });
    const label = cell.querySelector('a[href*="/label/"]');
    return { id: a.getAttribute("href").split("/").pop(), title, mix, artists,
             label: label ? (label.getAttribute("title") || label.textContent).trim() : "" };
  };
  let quiet = 0;
  const tick = () => {
    if (here() !== WANT) return;
    const s = saved();
    s.tracks = s.tracks || [];
    const seen = new Set(s.tracks.map((t) => t.id));
    let added = 0;
    document.querySelectorAll('main a[href*="/track/"]').forEach((a) => {
      const t = read(a);
      if (t.title && !seen.has(t.id)) { seen.add(t.id); s.tracks.push(t); added++; }
    });
    const i = info();
    s.name = s.name || i.name;
    if (i.total != null) s.total = i.total;
    sessionStorage.setItem(KEY, JSON.stringify(s));
    if (added || s.tracks.length === 0) { quiet = 0; window.scrollBy(0, window.innerHeight); return; }
    window.scrollBy(0, window.innerHeight);
    if (++quiet < 4) return;
    clearInterval(timer);
    if (s.total != null && s.tracks.length < s.total) {
      const page = Number(new URLSearchParams(location.search).get("page") || 1) + 1;
      const next = [...document.querySelectorAll('a[href*="page="]')]
        .find((x) => new URL(x.href, location.href).searchParams.get("page") === String(page));
      if (next) { location.href = next.href; return; }
    }
    sessionStorage.removeItem(KEY);
    location.href = "https://__HOST__/beatport?d=" + encodeURIComponent(JSON.stringify(s));
  };
  const timer = setInterval(tick, 700);
})();
"#;

#[derive(Deserialize, Default)]
struct Scraped {
    #[serde(default)]
    name: String,
    total: Option<usize>,
    #[serde(default)]
    tracks: Vec<ScrapedTrack>,
}

#[derive(Deserialize)]
struct ScrapedTrack {
    title: String,
    #[serde(default)]
    mix: String,
    #[serde(default)]
    artists: Vec<String>,
    #[serde(default)]
    label: String,
}

/// The playlist id of a Beatport playlist link (library or shared page).
pub fn playlist_id(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    parts.position(|p| p == "playlists")?;
    parts.filter(|p| p.chars().all(|c| c.is_ascii_digit())).next().map(str::to_string)
}

fn to_playlist(s: Scraped) -> Playlist {
    let tracks: Vec<Track> = s
        .tracks
        .into_iter()
        .map(|t| {
            // Remixers are listed with the artists; their name is already in the mix name.
            let mix_lc = t.mix.to_lowercase();
            let mut artists: Vec<String> =
                t.artists.iter().filter(|a| !mix_lc.contains(&a.to_lowercase())).cloned().collect();
            if artists.is_empty() {
                artists = t.artists;
            }
            let title = if t.mix.is_empty() || t.mix.eq_ignore_ascii_case("original mix") {
                t.title
            } else {
                format!("{} ({})", t.title, t.mix)
            };
            Track { artist: artists.join(", "), title, album: t.label, length: None, url: None, yt_id: None }
        })
        .collect();
    let truncated = s.total.is_some_and(|n| tracks.len() < n);
    let name = if s.name.trim().is_empty() { "Playlist Beatport".to_string() } else { s.name };
    Playlist { name, source: "beatport".into(), tracks, truncated }
}

fn parse_result(url: &tauri::Url) -> Result<Playlist, String> {
    let data = url
        .query_pairs()
        .find(|(k, _)| k == "d")
        .map(|(_, v)| v.into_owned())
        .ok_or("Beatport : réponse vide.")?;
    let s: Scraped = serde_json::from_str(&data).map_err(|e| format!("Beatport : {e}"))?;
    if s.tracks.is_empty() {
        return Err("Beatport : aucun morceau trouvé dans cette playlist.".into());
    }
    Ok(to_playlist(s))
}

type Reply = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<Playlist, String>>>>>;

fn answer(reply: &Reply, r: Result<Playlist, String>) {
    if let Some(tx) = reply.lock().ok().and_then(|mut g| g.take()) {
        let _ = tx.send(r);
    }
}

pub async fn playlist(app: &AppHandle, url: &str) -> Result<Playlist, String> {
    let id = playlist_id(url)
        .ok_or("Lien Beatport non reconnu : colle le lien d'une playlist (beatport.com/library/playlists/…).")?;
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.destroy();
    }
    let page: tauri::Url = url.trim().parse().map_err(|e| format!("Lien Beatport : {e}"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let reply: Reply = Arc::new(Mutex::new(Some(tx)));

    let on_nav = reply.clone();
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(page))
        .title("Beatport · coche la case ou connecte-toi si c'est demandé")
        .inner_size(1100.0, 800.0)
        .initialization_script(SCRIPT.replace("__ID__", &id).replace("__HOST__", RESULT_HOST))
        .on_navigation(move |u| {
            if u.host_str() == Some(RESULT_HOST) {
                answer(&on_nav, parse_result(u));
                false
            } else {
                true
            }
        })
        .build()
        .map_err(|e| format!("Fenêtre Beatport : {e}"))?;

    let on_close = reply.clone();
    window.on_window_event(move |e| {
        if matches!(e, tauri::WindowEvent::Destroyed) {
            answer(&on_close, Err("Fenêtre Beatport fermée avant la fin de la lecture.".into()));
        }
    });

    let result = match tokio::time::timeout(Duration::from_secs(600), rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("Fenêtre Beatport fermée avant la fin de la lecture.".into()),
        Err(_) => Err("Beatport : délai dépassé (10 min).".into()),
    };
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.destroy();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_ids() {
        assert_eq!(playlist_id("https://www.beatport.com/fr/library/playlists/11967392").as_deref(), Some("11967392"));
        assert_eq!(playlist_id("https://www.beatport.com/library/playlists/11967392?page=2").as_deref(), Some("11967392"));
        assert_eq!(playlist_id("https://www.beatport.com/playlists/share/123").as_deref(), Some("123"));
        assert_eq!(playlist_id("https://www.beatport.com/chart/x/123"), None);
    }

    #[test]
    fn builds_tracks() {
        let s: Scraped = serde_json::from_str(
            r#"{"name":"Test","total":3,"tracks":[
                {"id":"1","title":"Pass Me the Salsa","mix":"Original Mix","artists":["Kolter"],"label":"Koltrax"},
                {"id":"2","title":"Loco","mix":"Extended Mix","artists":["FONTI"],"label":"Nervous Records"},
                {"id":"3","title":"Rosas","mix":"NU Remix","artists":["Viken Arman","NU"],"label":"x"}]}"#,
        )
        .unwrap();
        let p = to_playlist(s);
        assert_eq!(p.name, "Test");
        assert_eq!(p.source, "beatport");
        assert!(!p.truncated);
        let t: Vec<(String, String)> = p.tracks.iter().map(|t| (t.artist.clone(), t.title.clone())).collect();
        assert_eq!(t[0], ("Kolter".into(), "Pass Me the Salsa".into()));
        assert_eq!(t[1], ("FONTI".into(), "Loco (Extended Mix)".into()));
        assert_eq!(t[2], ("Viken Arman".into(), "Rosas (NU Remix)".into()));
        assert_eq!(p.tracks[0].album, "Koltrax");
        assert!(p.tracks[0].url.is_none());
    }

    #[test]
    fn result_url_round_trip() {
        let u: tauri::Url = "https://dj-playlist-toolkit.invalid/beatport?d=%7B%22name%22%3A%22T%22%2C%22total%22%3A5%2C%22tracks%22%3A%5B%7B%22id%22%3A%221%22%2C%22title%22%3A%22A%22%2C%22artists%22%3A%5B%22B%22%5D%7D%5D%7D".parse().unwrap();
        let p = parse_result(&u).unwrap();
        assert_eq!(p.tracks.len(), 1);
        assert!(p.truncated);
    }
}
