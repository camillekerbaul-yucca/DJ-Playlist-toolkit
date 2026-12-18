//! Beatport links: playlists, releases and single tracks. beatport.com sits
//! behind a Cloudflare check that only a real browser passes, and a library
//! playlist may need the user's login, so the page is loaded in an app window.
//! The window stays hidden while the page reads fine on its own; it is shown
//! only when the user has something to do (the check, a login). A script reads
//! the tracks off the page and hands them back by navigating to a fake address
//! that the window intercepts (the Beatport window gets no access to the app's
//! commands).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::sources::{Playlist, Track};

const LABEL: &str = "beatport";
const RESULT_HOST: &str = "dj-playlist-toolkit.invalid";

/// Runs in the Beatport window on every page, and acts on the wanted one only.
/// - track: the track's details are in the page data (with its length).
/// - playlist / release: the list is loaded by the page. It scrolls through it
///   (it may only render the rows in view) and collects tracks until no new one
///   shows up, follows a "next page" link if a playlist is paginated, then
///   sends everything back. A release keeps its first `track_count` rows: the
///   suggestions further down the page are other records.
const SCRIPT: &str = r#"
(() => {
  if (window.top !== window) return;
  const KIND = "__KIND__", WANT = "__ID__";
  const KEY = "djpt-beatport-" + KIND + "-" + WANT;
  const here = () => {
    const m = location.pathname.match(/\/(playlists|release|track)\/(?:[^/]+\/)?(\d+)(?:\/|$)/);
    return m && m[1] === KIND ? m[2] : null;
  };
  const data = () => { try { return JSON.parse(document.getElementById("__NEXT_DATA__").textContent).props.pageProps; } catch (e) { return null; } };
  const saved = () => { try { return JSON.parse(sessionStorage.getItem(KEY)) || {}; } catch (e) { return {}; } };
  const send = (s) => {
    sessionStorage.removeItem(KEY);
    location.href = "https://__HOST__/beatport?d=" + encodeURIComponent(JSON.stringify(s));
  };
  const info = () => {
    const pp = data() || {};
    const q = ((pp.dehydratedState || {}).queries || [])
      .map((x) => x.state && x.state.data).find((x) => x && x.track_count != null) || {};
    return { name: q.name || q.release_name || pp.name || "", total: q.track_count == null ? null : q.track_count };
  };
  const names = (list) => (list || []).map((a) => a && a.name).filter(Boolean);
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
    if (KIND === "track") {
      const t = (data() || {}).track;
      if (!t) return;
      clearInterval(timer);
      const artists = names(t.artists);
      send({ name: artists.join(", ") + " - " + (t.track_name || "").trim(), total: 1, tracks: [{
        id: String(t.track_id), title: (t.track_name || "").trim(), mix: (t.mix_name || "").trim(), artists,
        label: (t.label && t.label.name) || "", length_ms: t.track_length_ms || null }] });
      return;
    }
    const s = saved();
    s.tracks = s.tracks || [];
    const seen = new Set(s.tracks.map((t) => t.id));
    let added = 0;
    document.querySelectorAll('main [class*="DetailsCell-style__Stylized"] a[href*="/track/"]').forEach((a) => {
      const t = read(a);
      if (t.title && !seen.has(t.id)) { seen.add(t.id); s.tracks.push(t); added++; }
    });
    const i = info();
    s.name = s.name || i.name;
    if (i.total != null) s.total = i.total;
    sessionStorage.setItem(KEY, JSON.stringify(s));
    window.scrollBy(0, window.innerHeight);
    if (added || s.tracks.length === 0) { quiet = 0; return; }
    if (++quiet < 4) return;
    clearInterval(timer);
    if (KIND === "release" && s.total != null) s.tracks = s.tracks.slice(0, s.total);
    if (KIND === "playlists" && s.total != null && s.tracks.length < s.total) {
      const page = Number(new URLSearchParams(location.search).get("page") || 1) + 1;
      const next = [...document.querySelectorAll('a[href*="page="]')]
        .find((x) => new URL(x.href, location.href).searchParams.get("page") === String(page));
      if (next) { location.href = next.href; return; }
    }
    send(s);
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
    length_ms: Option<u64>,
}

/// What a Beatport link points to: ("playlists" | "release" | "track", id).
pub fn target(url: &str) -> Option<(&'static str, String)> {
    let path = url.split(['?', '#']).next()?;
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let (i, kind) = parts.iter().enumerate().find_map(|(i, p)| match *p {
        "playlists" => Some((i, "playlists")),
        "release" => Some((i, "release")),
        "track" => Some((i, "track")),
        _ => None,
    })?;
    // The id follows the kind, after an optional slug ("share" for shared
    // playlists, the title for a release or a track, which may be a number too).
    let id = parts[i + 1..].iter().take(2).rev().find(|p| p.chars().all(|c| c.is_ascii_digit()))?;
    Some((kind, id.to_string()))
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
            let length = t.length_ms.filter(|&ms| ms > 0).map(|ms| ((ms + 500) / 1000) as u32);
            Track { artist: artists.join(", "), title, album: t.label, length, url: None, yt_id: None }
        })
        .collect();
    let truncated = s.total.is_some_and(|n| tracks.len() < n);
    let name = if s.name.trim().is_empty() { "Beatport".to_string() } else { s.name.trim().to_string() };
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
        return Err("Beatport : aucun morceau trouvé sur cette page.".into());
    }
    Ok(to_playlist(s))
}

type Reply = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<Playlist, String>>>>>;

fn answer(reply: &Reply, r: Result<Playlist, String>) {
    if let Some(tx) = reply.lock().ok().and_then(|mut g| g.take()) {
        let _ = tx.send(r);
    }
}

fn pending(reply: &Reply) -> bool {
    reply.lock().map(|g| g.is_some()).unwrap_or(false)
}

pub async fn playlist(app: &AppHandle, url: &str) -> Result<Playlist, String> {
    let (kind, id) = target(url).ok_or(
        "Lien Beatport non reconnu : colle le lien d'une playlist, d'une release ou d'un morceau.",
    )?;
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.destroy();
    }
    let page: tauri::Url = url.trim().parse().map_err(|e| format!("Lien Beatport : {e}"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let reply: Reply = Arc::new(Mutex::new(Some(tx)));

    let title = if kind == "playlists" {
        "Beatport · coche la case ou connecte-toi si c'est demandé"
    } else {
        "Beatport · coche la case si c'est demandé"
    };
    let on_nav = reply.clone();
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(page))
        .title(title)
        .inner_size(1100.0, 800.0)
        .visible(false)
        .initialization_script(SCRIPT.replace("__KIND__", kind).replace("__ID__", &id).replace("__HOST__", RESULT_HOST))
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

    // Most of the time the page reads on its own in a few seconds. Past that,
    // show the window: Cloudflare or the login page is waiting for the user.
    let show = reply.clone();
    let shown = window.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if pending(&show) {
            let _ = shown.show();
            let _ = shown.set_focus();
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
    fn link_targets() {
        let t = |u: &str| target(u).map(|(k, id)| format!("{k} {id}"));
        assert_eq!(t("https://www.beatport.com/fr/library/playlists/11967392").as_deref(), Some("playlists 11967392"));
        assert_eq!(t("https://www.beatport.com/library/playlists/11967392?page=2").as_deref(), Some("playlists 11967392"));
        assert_eq!(t("https://www.beatport.com/playlists/share/123").as_deref(), Some("playlists 123"));
        assert_eq!(t("https://www.beatport.com/release/the-party/7731002").as_deref(), Some("release 7731002"));
        assert_eq!(t("https://www.beatport.com/fr/track/the-party/31369427").as_deref(), Some("track 31369427"));
        assert_eq!(t("https://www.beatport.com/track/1999/31369427").as_deref(), Some("track 31369427"));
        assert_eq!(t("https://www.beatport.com/chart/x/123"), None);
        assert_eq!(t("https://www.beatport.com/release/the-party"), None);
    }

    #[test]
    fn builds_tracks() {
        let s: Scraped = serde_json::from_str(
            r#"{"name":"Test","total":3,"tracks":[
                {"id":"1","title":"Pass Me the Salsa","mix":"Original Mix","artists":["Kolter"],"label":"Koltrax"},
                {"id":"2","title":"Loco","mix":"Extended Mix","artists":["FONTI"],"label":"Nervous Records"},
                {"id":"3","title":"Rosas","mix":"NU Remix","artists":["Viken Arman","NU"],"label":"x","length_ms":319600}]}"#,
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
        assert_eq!(p.tracks[0].length, None);
        assert_eq!(p.tracks[2].length, Some(320));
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
