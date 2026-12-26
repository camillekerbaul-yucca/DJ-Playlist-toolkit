mod beatport;
mod clock_tls;
mod sources;
mod tools;
mod update;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;

use sources::{Playlist, Track};
use tools::Tool;

/// The running child process (sldl, yt-dlp or ffmpeg) and a cancel flag for
/// the multi-file steps, so the Stop button can end whatever is in progress.
#[derive(Default)]
struct Job {
    pid: Mutex<Option<u32>>,
    cancelled: AtomicBool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AppConfig {
    pub username: String,
    pub password: String,
    pub output_dir: String,
    /// SoundCloud oauth token: only logged-in users get artists' original files (FLAC/WAV).
    #[serde(default)]
    pub sc_token: String,
}

// ─── Tools ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ToolStatus {
    sldl: bool,
    ffmpeg: bool,
    ytdlp: bool,
}

#[tauri::command]
fn check_tools(app: AppHandle) -> ToolStatus {
    ToolStatus {
        // sldl --version catches .NET-missing or corrupt installs
        sldl: tools::find(&app, Tool::Sldl).is_some_and(|p| tools::runs(&p, "--version")),
        ffmpeg: tools::find(&app, Tool::Ffmpeg).is_some(),
        ytdlp: tools::find(&app, Tool::YtDlp).is_some_and(|p| tools::runs(&p, "--version")),
    }
}

#[tauri::command]
async fn install_tool(app: AppHandle, tool: String) -> Result<(), String> {
    match tool.as_str() {
        "sldl" => tools::install_sldl(&app).await,
        "ffmpeg" => tools::install_ffmpeg(&app).await,
        "ytdlp" => tools::install_ytdlp(&app).await,
        other => Err(format!("Outil inconnu : {other}")),
    }
}

// ─── Sources ──────────────────────────────────────────────────────────────────

#[tauri::command]
async fn resolve_playlist(app: AppHandle, url: String) -> Result<Playlist, String> {
    sources::resolve(&app, &url).await
}

fn csv_field(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Characters Windows refuses in file names, plus trailing dots/spaces.
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if trimmed.is_empty() { "playlist".into() } else { trimmed.chars().take(120).collect() }
}

/// Writes the selected tracks as the CSV sldl reads (lengths in seconds).
/// The file is named after the playlist because sldl uses it as the list name.
#[tauri::command]
fn write_track_csv(name: String, tracks: Vec<Track>) -> Result<String, String> {
    let dir = std::env::temp_dir().join("dj-playlist-toolkit");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.csv", sanitize_filename(&name)));
    let mut out = String::from("Artist,Title,Album,Length,YT Id\n");
    for t in &tracks {
        out += &[
            csv_field(&t.artist),
            csv_field(&t.title),
            csv_field(&t.album),
            t.length.map(|l| l.to_string()).unwrap_or_default(),
            csv_field(t.yt_id.as_deref().unwrap_or("")),
        ]
        .join(",");
        out.push('\n');
    }
    std::fs::write(&path, out.as_bytes()).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

// ─── Running sldl ─────────────────────────────────────────────────────────────

/// Reads a stream in chunks, emitting a log event on every \n or \r.
/// This avoids pipe-buffer deadlocks caused by \r-based progress bars.
async fn stream_to_logs<R: tokio::io::AsyncRead + Unpin>(mut reader: R, app: AppHandle, skip: fn(&str) -> bool) {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 1024];
    let flush = |buf: &mut Vec<u8>| {
        let line = String::from_utf8_lossy(buf).trim().to_string();
        if !line.is_empty() && !skip(&line) {
            app.emit("sldl-log", &line).ok();
        }
        buf.clear();
    };
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !buf.is_empty() {
                            flush(&mut buf);
                        }
                    } else {
                        buf.push(b);
                    }
                }
            }
        }
    }
    if !buf.is_empty() {
        flush(&mut buf);
    }
}

fn no_skip(_: &str) -> bool {
    false
}

/// sldl's default Soulseek listening port.
const SLDL_PORT: u16 = 49998;

/// A port sldl can listen on: its default one when free, else one the system
/// hands out. The default can be held for a while by an sldl that has not let
/// go of it yet, another Soulseek client, or a range Windows reserves (WSL,
/// Hyper-V), and sldl then stops before logging in.
///
/// The ports are only bound, never listened on: listening would make Windows
/// ask to let the app itself through the firewall.
fn free_listen_port() -> u16 {
    use socket2::{Domain, Socket, Type};
    let bind = |port: u16| -> Option<u16> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).ok()?;
        let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
        socket.bind(&addr.into()).ok()?;
        socket.local_addr().ok()?.as_socket().map(|a| a.port())
    };
    bind(SLDL_PORT).or_else(|| bind(0)).unwrap_or(SLDL_PORT)
}

/// Runs sldl to completion and returns its exit code. Output goes to "sldl-log" events.
#[tauri::command]
async fn run_sldl(app: AppHandle, job: State<'_, Job>, mut args: Vec<String>) -> Result<i32, String> {
    let sldl = tools::find(&app, Tool::Sldl).ok_or("sldl introuvable. Relance l'application pour l'installer.")?;
    job.cancelled.store(false, Ordering::SeqCst);
    if !args.iter().any(|a| a == "--listen-port") {
        args.push("--listen-port".into());
        args.push(free_listen_port().to_string());
    }

    // With stdout piped, sldl skips its in-place progress bars and prints one
    // line per state change instead.
    let mut child = tools::hidden_command(&sldl)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Impossible de lancer sldl : {e}"))?;
    *job.pid.lock().map_err(|e| e.to_string())? = child.id();

    let out = tokio::spawn(stream_to_logs(child.stdout.take().expect("piped"), app.clone(), no_skip));
    let err = tokio::spawn(stream_to_logs(child.stderr.take().expect("piped"), app.clone(), no_skip));
    let status = child.wait().await.map_err(|e| e.to_string())?;
    out.await.ok();
    err.await.ok();
    *job.pid.lock().map_err(|e| e.to_string())? = None;
    // Say how sldl ended: a run that stops without a word (killed by the
    // system, crashed on start) would otherwise leave an empty log.
    if !status.success() && !job.cancelled.load(Ordering::SeqCst) {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        let line = match (status.code(), signal) {
            (_, Some(9)) => format!("sldl a été arrêté par le système (signal 9) : macOS l'a sans doute bloqué ({sldl})."),
            (_, Some(s)) => format!("sldl a été arrêté par le système (signal {s})."),
            (Some(c), _) => format!("sldl s'est terminé avec le code {c} ({sldl})."),
            _ => format!("sldl s'est terminé sans code de sortie ({sldl})."),
        };
        app.emit("sldl-log", &line).ok();
    }
    Ok(status.code().unwrap_or(-1))
}

#[tauri::command]
fn stop_job(job: State<'_, Job>) -> Result<(), String> {
    job.cancelled.store(true, Ordering::SeqCst);
    if let Some(pid) = job.pid.lock().map_err(|e| e.to_string())?.take() {
        #[cfg(windows)]
        tools::hidden_std_command("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output().ok();
        #[cfg(not(windows))]
        std::process::Command::new("kill").args(["-9", &pid.to_string()]).output().ok();
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IndexEntry {
    filepath: String,
    artist: String,
    title: String,
    /// sldl track state: 1 = downloaded, 3 = already there; anything else = not downloaded.
    state: u32,
    failure_reason: u32,
}

/// sldl's index of what it downloaded (and what it could not find).
#[tauri::command]
fn read_sldl_index(path: String) -> Result<Vec<IndexEntry>, String> {
    flatten_downloads(Path::new(&path))?;
    let mut rdr = csv::Reader::from_path(&path).map_err(|e| format!("Index sldl illisible : {e}"))?;
    let headers = rdr.headers().map_err(|e| e.to_string())?.clone();
    let col = |name: &str| headers.iter().position(|h| h == name);
    let (fp, ar, ti, st, fr) = (col("filepath"), col("artist"), col("title"), col("state"), col("failurereason"));
    let get = |r: &csv::StringRecord, i: Option<usize>| i.and_then(|i| r.get(i)).unwrap_or("").to_string();
    let base = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_default();
    Ok(rdr
        .records()
        .flatten()
        .map(|r| {
            let mut filepath = get(&r, fp);
            if filepath.starts_with("./") || filepath.starts_with(".\\") {
                filepath = base.join(&filepath[2..]).to_string_lossy().into_owned();
            }
            IndexEntry {
                filepath,
                artist: get(&r, ar),
                title: get(&r, ti),
                state: get(&r, st).parse().unwrap_or(0),
                failure_reason: get(&r, fr).parse().unwrap_or(0),
            }
        })
        .collect())
}

/// sldl sometimes skips --name-format (e.g. when it cannot read a file's tags)
/// and leaves the file under its original name in a "<playlist>/" subfolder.
/// Moves every indexed file that sits in a subfolder up to the playlist folder
/// as "Artist - Title.ext", updates the index, and removes emptied subfolders.
fn flatten_downloads(index: &Path) -> Result<usize, String> {
    let Some(base) = index.parent() else { return Ok(0) };
    // Flexible: an odd-length line must be kept as-is, not dropped on rewrite.
    let Ok(mut rdr) = csv::ReaderBuilder::new().flexible(true).from_path(index) else { return Ok(0) };
    let headers = rdr.headers().map_err(|e| e.to_string())?.clone();
    let col = |name: &str| headers.iter().position(|h| h == name);
    let (Some(fp), Some(ar), Some(ti)) = (col("filepath"), col("artist"), col("title")) else { return Ok(0) };
    let mut rows: Vec<csv::StringRecord> = rdr.records().flatten().collect();

    let mut moved = 0;
    let mut emptied = Vec::new();
    for row in rows.iter_mut() {
        let rel = row.get(fp).unwrap_or("");
        let rel = rel.strip_prefix("./").or_else(|| rel.strip_prefix(".\\")).unwrap_or(rel);
        if rel.is_empty() || !(rel.contains('/') || rel.contains('\\')) {
            continue;
        }
        let src = base.join(rel);
        if !src.is_file() {
            continue;
        }
        let ext = src.extension().and_then(|x| x.to_str()).unwrap_or("").to_string();
        let (artist, title) = (row.get(ar).unwrap_or("").trim(), row.get(ti).unwrap_or("").trim());
        let stem = match (artist.is_empty(), title.is_empty()) {
            (false, false) => format!("{artist} - {title}"),
            _ => src.file_stem().and_then(|x| x.to_str()).unwrap_or("track").to_string(),
        };
        let stem = sanitize_filename(&stem);
        let mut dst = base.join(format!("{stem}.{ext}"));
        let mut n = 2;
        while dst.exists() {
            dst = base.join(format!("{stem} ({n}).{ext}"));
            n += 1;
        }
        if std::fs::rename(&src, &dst).is_err() {
            continue;
        }
        if let Some(parent) = src.parent() {
            emptied.push(parent.to_path_buf());
        }
        let name = dst.file_name().and_then(|x| x.to_str()).unwrap_or("").to_string();
        let mut fields: Vec<String> = row.iter().map(String::from).collect();
        fields[fp] = format!("./{name}"); // fp < row.len(): row.get(fp) was non-empty
        *row = csv::StringRecord::from(fields);
        moved += 1;
    }
    if moved == 0 {
        return Ok(0);
    }

    let mut w = csv::WriterBuilder::new().flexible(true).from_path(index).map_err(|e| e.to_string())?;
    w.write_record(&headers).map_err(|e| e.to_string())?;
    for r in &rows {
        w.write_record(r).map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())?;
    // Deepest first; remove_dir only succeeds on folders that are now empty.
    emptied.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for d in emptied {
        let mut d = d.as_path();
        while d != base && d.starts_with(base) {
            if std::fs::remove_dir(d).is_err() {
                break;
            }
            match d.parent() {
                Some(p) => d = p,
                None => break,
            }
        }
    }
    Ok(moved)
}

// ─── SoundCloud fallback ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FallbackItem {
    key: String,
    /// Track page for SoundCloud / YouTube playlists; none for text lists (searched).
    url: Option<String>,
    artist: String,
    title: String,
}

#[derive(Serialize, Clone)]
struct FallbackResult {
    key: String,
    path: Option<String>,
    error: Option<String>,
}

/// The audio file yt-dlp wrote as `<base>.<ext>` (thumbnails are embedded and removed).
fn find_with_stem(base: &Path) -> Option<String> {
    let (dir, stem) = (base.parent()?, base.file_name()?);
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find_map(|p| {
        let ext = p.extension()?.to_str()?.to_lowercase();
        let audio = !["jpg", "jpeg", "png", "webp", "part", "ytdl", "tmp"].contains(&ext.as_str());
        (audio && p.file_stem()? == stem && p.is_file()).then(|| p.to_string_lossy().into_owned())
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Site {
    SoundCloud,
    YouTube,
}

struct Candidate {
    url: String,
    title: String,
    uploader: String,
    duration: Option<f64>,
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// Words that make a different version: a result carrying one the wanted title
/// does not have ("Maghreb (KHRMN Remix)" for "Maghreb") is another track.
const VERSION_WORDS: [&str; 12] = ["remix", "rmx", "edit", "rework", "bootleg", "vip", "dub", "live", "cover", "flip", "interpretation", "reinterpretation"];
/// Labels upload 1-2 minute previews of their releases: never the track.
const PREVIEW_WORDS: [&str; 6] = ["snippet", "snippets", "preview", "previews", "teaser", "excerpt"];
/// Words too common to prove anything about a match.
const FILLER_WORDS: [&str; 11] = ["original", "mix", "extended", "version", "feat", "ft", "featuring", "the", "a", "an", "and"];

/// Edit distance with adjacent swaps ("antsryev" / "antsyrev" = 1).
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=b.len() {
        d[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// Same word, allowing a typo in longer words (Antsryev / Antsyrev, Spectial / Spectral).
fn same_word(a: &str, b: &str) -> bool {
    let n = a.chars().count().min(b.chars().count());
    // Short words must match exactly: "ruina" is not "raina", "simao" is not "simak".
    a == b || (n >= 6 && edit_distance(a, b) <= 1) || (n >= 8 && edit_distance(a, b) <= 2)
}

/// A search result is the wanted track when:
/// - it lasts 3 to 20 min and is not labelled a snippet / preview;
/// - its title holds every significant word of the wanted title, and no
///   version word ("remix", "live"…) the wanted title does not have;
/// - the full name of one of the artists appears in its title or uploader
///   (one artist word is enough when the title itself is distinctive).
fn is_match(artist: &str, title: &str, c: &Candidate) -> bool {
    if let Some(d) = c.duration {
        if !(180.0..=1200.0).contains(&d) {
            return false;
        }
    }
    let result_title = words(&c.title);
    let everywhere = words(&format!("{} {}", c.title, c.uploader));
    let in_title = |w: &str| result_title.iter().any(|h| same_word(h, w));
    let anywhere = |w: &str| everywhere.iter().any(|h| same_word(h, w));

    if PREVIEW_WORDS.iter().any(|p| result_title.iter().any(|w| w == p)) {
        return false;
    }
    let wanted = words(title);
    let significant: Vec<&String> = wanted.iter().filter(|w| !FILLER_WORDS.contains(&w.as_str())).collect();
    if significant.is_empty() || !significant.iter().all(|w| in_title(w)) {
        return false;
    }
    if VERSION_WORDS.iter().any(|v| result_title.iter().any(|w| w == v) && !wanted.iter().any(|w| w == v)) {
        return false;
    }

    // "Jinger, Traumer" / "A & B" / "A feat. B": each artist on its own.
    let artists: Vec<Vec<String>> = artist
        .split([',', '&', '/', ';'])
        .flat_map(|a| a.split(" feat").flat_map(|a| a.split(" x ")))
        .map(|a| words(a).into_iter().filter(|w| w.len() > 1 && !FILLER_WORDS.contains(&w.as_str())).collect::<Vec<_>>())
        .filter(|a| !a.is_empty())
        .collect();
    if artists.is_empty() {
        return true;
    }
    let full_artist = artists.iter().any(|a| a.iter().all(|w| anywhere(w)));
    let distinctive_title = significant.iter().filter(|w| w.chars().count() >= 4).count() >= 2;
    let some_artist_word = artists.iter().flatten().any(|w| anywhere(w));
    full_artist || (distinctive_title && some_artist_word)
}

/// Runs yt-dlp, keeping its pid so "Arrêter" can kill it.
async fn run_ytdlp(job: &Job, mut cmd: tokio::process::Command) -> Result<std::process::Output, String> {
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("yt-dlp : {e}"))?;
    *job.pid.lock().map_err(|e| e.to_string())? = child.id();
    let out = child.wait_with_output().await.map_err(|e| e.to_string());
    *job.pid.lock().map_err(|e| e.to_string())? = None;
    out
}

async fn search(job: &Job, ytdlp: &str, site: Site, artist: &str, title: &str) -> Result<Vec<Candidate>, String> {
    let prefix = if site == Site::SoundCloud { "scsearch10" } else { "ytsearch10" };
    let mut cmd = tools::ytdlp_command(ytdlp).await;
    cmd.args(["--flat-playlist", "-J", "--no-warnings"]).arg(format!("{prefix}:{artist} {title}"));
    let out = run_ytdlp(job, cmd).await?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    Ok(v["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some(Candidate {
                        url: e["url"].as_str()?.to_string(),
                        title: e["title"].as_str().unwrap_or("").to_string(),
                        uploader: e["uploader"].as_str().or(e["channel"].as_str()).unwrap_or("").to_string(),
                        duration: e["duration"].as_f64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

const LOSSLESS: [&str; 4] = ["flac", "wav", "aiff", "aif"];

/// Downloads one track page into `dir` as "<name> (SC|YT).<ext>". A lossless
/// SoundCloud original (FLAC/WAV/AIFF) loses the suffix: it is as good as Soulseek.
#[allow(clippy::too_many_arguments)]
async fn fetch(
    job: &Job,
    ytdlp: &str,
    ffmpeg: Option<&String>,
    site: Site,
    url: &str,
    dir: &str,
    name: &str,
    sc_token: &str,
) -> Result<String, String> {
    let with_login = site == Site::SoundCloud && !sc_token.is_empty();
    match fetch_once(job, ytdlp, ffmpeg, site, url, dir, name, with_login.then_some(sc_token)).await {
        // An expired or wrong token must not cost the track: retry as a guest (160k stream).
        Err(_) if with_login && !job.cancelled.load(Ordering::SeqCst) => {
            fetch_once(job, ytdlp, ffmpeg, site, url, dir, name, None).await
        }
        r => r,
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_once(
    job: &Job,
    ytdlp: &str,
    ffmpeg: Option<&String>,
    site: Site,
    url: &str,
    dir: &str,
    name: &str,
    sc_token: Option<&str>,
) -> Result<String, String> {
    let suffix = if site == Site::YouTube { "(YT)" } else { "(SC)" };
    let base = Path::new(dir).join(sanitize_filename(&format!("{name} {suffix}")));
    let mut cmd = tools::ytdlp_command(ytdlp).await;
    cmd.args(["--no-playlist", "--no-progress", "--no-warnings"]);
    if site == Site::YouTube {
        // YouTube audio tops out around 160 kbps; MP3 320 so every CDJ reads it.
        cmd.args(["-f", "bestaudio", "-x", "--audio-format", "mp3", "--audio-quality", "320K", "--postprocessor-args", "ExtractAudio:-ar 44100"]);
    } else {
        // SoundCloud's own AAC/MP3 streams, or the original file when the artist allows downloads
        cmd.args(["--extractor-args", "soundcloud:formats=*_aac,*_mp3", "-f", "bestaudio"]);
        if let Some(token) = sc_token {
            cmd.args(["--username", "oauth", "--password", token]);
        }
    }
    cmd.args([
        "--embed-metadata", "--embed-thumbnail", "--convert-thumbnails", "jpg",
        // "Artist - Title" uploads: put the artist in the artist tag
        "--parse-metadata", "title:%(artist)s - %(title)s",
        "-o",
    ]);
    cmd.arg(format!("{}.%(ext)s", base.to_string_lossy()));
    if let Some(ff) = ffmpeg {
        cmd.arg("--ffmpeg-location").arg(ff);
    }
    cmd.arg(url);
    let out = run_ytdlp(job, cmd).await?;

    // yt-dlp prints the path in the console code page on Windows, which mangles
    // emojis and other characters of the folder name: look for the file instead.
    let found = out.status.success().then(|| find_with_stem(&base)).flatten();
    let Some(path) = found else {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().filter(|l| l.contains("ERROR")).last().unwrap_or("échec").to_string());
    };
    let p = Path::new(&path);
    let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase();
    if site == Site::SoundCloud && LOSSLESS.contains(&ext.as_str()) {
        let plain = Path::new(dir).join(format!("{}.{ext}", sanitize_filename(name)));
        if !plain.exists() && std::fs::rename(p, &plain).is_ok() {
            return Ok(plain.to_string_lossy().into_owned());
        }
    }
    Ok(path)
}

/// Sets the artist / title tags to the playlist's own values: uploads often read
/// "PREMIERE: Artist" / "Title [CAT001]". Audio and cover are copied untouched.
async fn retag(ffmpeg: &str, path: &str, artist: &str, title: &str) {
    let src = Path::new(path);
    let ext = src.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase();
    let tmp = src.with_extension(format!("retag.{ext}"));
    let mut cmd = tools::hidden_command(ffmpeg);
    cmd.args(["-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-map", "0", "-c", "copy", "-map_metadata", "0"])
        .arg("-metadata").arg(format!("artist={artist}"))
        .arg("-metadata").arg(format!("title={title}"));
    if ext == "mp3" {
        cmd.args(["-id3v2_version", "3"]);
    }
    cmd.arg(&tmp).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let ok = cmd.status().await.map(|s| s.success()).unwrap_or(false) && tmp.is_file();
    if ok && std::fs::remove_file(src).is_ok() {
        std::fs::rename(&tmp, src).ok();
    } else {
        std::fs::remove_file(&tmp).ok();
    }
}

/// Fetches tracks Soulseek did not have from SoundCloud or YouTube with yt-dlp.
/// Playlist tracks come with their page; text-list tracks are searched on
/// SoundCloud, then YouTube. Lossy files get "(SC)" / "(YT)" so their lower
/// quality stays visible in rekordbox.
#[tauri::command]
async fn web_fallback(
    app: AppHandle,
    job: State<'_, Job>,
    dir: String,
    source: String,
    items: Vec<FallbackItem>,
) -> Result<Vec<FallbackResult>, String> {
    let ytdlp = tools::find(&app, Tool::YtDlp).ok_or("yt-dlp introuvable. Relance l'application.")?;
    let ffmpeg = tools::find(&app, Tool::Ffmpeg);
    let sc_token = get_config(app.clone()).map(|c| c.sc_token).unwrap_or_default();
    let mut results = Vec::new();
    for item in items {
        if job.cancelled.load(Ordering::SeqCst) {
            break;
        }
        app.emit("fallback-progress", serde_json::json!({ "key": item.key, "status": "running" })).ok();
        let plain_name = if item.artist.is_empty() { item.title.clone() } else { format!("{} - {}", item.artist, item.title) };

        let outcome: Result<String, String> = match &item.url {
            Some(url) if source == "youtube" => {
                // YouTube playlist: the video title is usually "Artist - Title", the channel a label.
                let name = match sources::split_artist_title(&item.title) {
                    Some((a, t)) => format!("{a} - {t}"),
                    None => plain_name.clone(),
                };
                fetch(&job, &ytdlp, ffmpeg.as_ref(), Site::YouTube, url, &dir, &name, &sc_token).await
            }
            Some(url) => fetch(&job, &ytdlp, ffmpeg.as_ref(), Site::SoundCloud, url, &dir, &plain_name, &sc_token).await,
            None => {
                let mut outcome = Err("introuvable sur SoundCloud et YouTube".to_string());
                for site in [Site::SoundCloud, Site::YouTube] {
                    if job.cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    let found = search(&job, &ytdlp, site, &item.artist, &item.title).await?;
                    if let Some(c) = found.iter().find(|c| is_match(&item.artist, &item.title, c)) {
                        outcome = fetch(&job, &ytdlp, ffmpeg.as_ref(), site, &c.url, &dir, &plain_name, &sc_token).await;
                        if outcome.is_ok() {
                            break;
                        }
                    }
                }
                outcome
            }
        };

        // Playlist / text-list artist and title beat the uploader's tags. (A YouTube
        // playlist only knows the channel, so its yt-dlp tags stay.)
        if let (Ok(p), Some(ff)) = (&outcome, &ffmpeg) {
            if source != "youtube" && !item.artist.is_empty() {
                retag(ff, p, &item.artist, &item.title).await;
            }
        }
        let result = match outcome {
            Ok(p) => FallbackResult { key: item.key, path: Some(p), error: None },
            Err(e) => FallbackResult { key: item.key, path: None, error: Some(e) },
        };
        app.emit("fallback-progress", serde_json::json!({
            "key": result.key, "status": if result.path.is_some() { "ok" } else { "failed" }, "path": result.path
        }))
        .ok();
        results.push(result);
    }
    Ok(results)
}

// ─── AIFF conversion ─────────────────────────────────────────────────────────

/// Formats converted to AIFF. MP3 stays MP3: every CDJ reads it, and converting
/// it would only make the file bigger.
const AIFF_SOURCES: [&str; 8] = ["flac", "wav", "ogg", "opus", "m4a", "aac", "wma", "alac"];

fn ffmpeg_is_noise(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("ffmpeg version")
        || t.starts_with("built with")
        || t.starts_with("configuration:")
        || (t.starts_with("lib") && t.contains(" / "))
}

#[derive(Serialize, Clone)]
struct Converted {
    src: String,
    dst: String,
    ok: bool,
}

/// Converts the given files (or, if empty, every convertible file in `dir`) to
/// AIFF 16-bit / 44.1 kHz with tags and cover art, the format every Pioneer
/// CDJ and rekordbox read. Originals are removed once converted.
#[tauri::command]
async fn convert_to_aiff(
    app: AppHandle,
    job: State<'_, Job>,
    dir: String,
    files: Vec<String>,
) -> Result<Vec<Converted>, String> {
    let ffmpeg = tools::find(&app, Tool::Ffmpeg).ok_or("ffmpeg introuvable")?;
    let is_convertible = |p: &Path| {
        p.extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| AIFF_SOURCES.iter().any(|e| e.eq_ignore_ascii_case(x)))
    };
    let mut list: Vec<PathBuf> = files.iter().map(PathBuf::from).filter(|p| p.exists() && is_convertible(p)).collect();
    if files.is_empty() {
        for e in std::fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            if e.path().is_file() && is_convertible(&e.path()) {
                list.push(e.path());
            }
        }
    }

    let total = list.len();
    let mut done = Vec::new();
    for (i, src) in list.iter().enumerate() {
        if job.cancelled.load(Ordering::SeqCst) {
            break;
        }
        let dst = src.with_extension("aiff");
        app.emit("aiff-progress", serde_json::json!({ "index": i, "total": total, "src": src, "status": "running" })).ok();

        // Ogg/Opus keep their tags on the audio stream, not the container.
        let ext = src.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase();
        let tag_source = if ext == "ogg" || ext == "opus" { "0:s:a:0" } else { "0" };
        let mut child = tools::hidden_command(&ffmpeg)
            .args(["-loglevel", "error", "-y", "-i"])
            .arg(src)
            .args([
                "-map", "0:a:0", "-map", "0:v:0?",
                "-c:a", "pcm_s16be", "-af", "aresample=44100:dither_method=triangular",
                "-c:v", "copy", "-disposition:v:0", "attached_pic",
                "-map_metadata", tag_source,
                "-write_id3v2", "1", "-id3v2_version", "3",
                "-f", "aiff",
            ])
            .arg(&dst)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg : {e}"))?;
        *job.pid.lock().map_err(|e| e.to_string())? = child.id();
        let err = tokio::spawn(stream_to_logs(child.stderr.take().expect("piped"), app.clone(), ffmpeg_is_noise));
        let status = child.wait().await.map_err(|e| e.to_string())?;
        err.await.ok();
        *job.pid.lock().map_err(|e| e.to_string())? = None;

        let ok = status.success() && dst.exists();
        if ok {
            std::fs::remove_file(src).ok();
        } else {
            std::fs::remove_file(&dst).ok();
        }
        let c = Converted { src: src.to_string_lossy().into(), dst: dst.to_string_lossy().into(), ok };
        app.emit("aiff-progress", serde_json::json!({ "index": i, "total": total, "src": c.src, "dst": c.dst, "status": if ok { "ok" } else { "failed" } })).ok();
        done.push(c);
    }

    // Point sldl's index at the new files so a later run of the same playlist
    // recognises them and only fetches what is new.
    let index = Path::new(&dir).join("_index.csv");
    if let Ok(text) = std::fs::read_to_string(&index) {
        let mut text = text;
        for c in done.iter().filter(|c| c.ok) {
            let name_src = Path::new(&c.src).file_name().and_then(|n| n.to_str()).unwrap_or("");
            let name_dst = Path::new(&c.dst).file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name_src.is_empty() {
                text = text.replace(name_src, name_dst);
            }
        }
        std::fs::write(&index, text).ok();
    }
    Ok(done)
}

// ─── Files, folders, config ───────────────────────────────────────────────────

#[tauri::command]
fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog().file().blocking_pick_folder().map(|p| p.to_string())
}

#[tauri::command]
fn pick_csv(app: AppHandle) -> Option<String> {
    app.dialog().file().add_filter("CSV", &["csv"]).blocking_pick_file().map(|p| p.to_string())
}

#[tauri::command]
fn read_text_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_folder(app: AppHandle, path: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_config(app: AppHandle) -> Result<AppConfig, String> {
    use tauri_plugin_store::StoreExt;
    let store = app.store("config.json").map_err(|e| e.to_string())?;
    let default_output = dirs::audio_dir()
        .map(|p| p.join("SLDL").to_string_lossy().to_string())
        .unwrap_or_else(|| "~/Music/SLDL".to_string());
    let get = |k: &str| store.get(k).and_then(|v| v.as_str().map(String::from));
    Ok(AppConfig {
        username: get("username").unwrap_or_default(),
        password: get("password").unwrap_or_default(),
        output_dir: get("output_dir").filter(|s| !s.is_empty()).unwrap_or(default_output),
        sc_token: get("sc_token").unwrap_or_default(),
    })
}

#[tauri::command]
fn save_config(app: AppHandle, config: AppConfig) -> Result<(), String> {
    use tauri_plugin_store::StoreExt;
    let store = app.store("config.json").map_err(|e| e.to_string())?;
    store.set("username", serde_json::Value::String(config.username));
    store.set("password", serde_json::Value::String(config.password));
    store.set("output_dir", serde_json::Value::String(config.output_dir));
    store.set("sc_token", serde_json::Value::String(config.sc_token.trim().to_string()));
    store.save().map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Job::default())
        .manage(update::Pending::default())
        .invoke_handler(tauri::generate_handler![
            check_tools,
            install_tool,
            resolve_playlist,
            write_track_csv,
            run_sldl,
            stop_job,
            read_sldl_index,
            web_fallback,
            convert_to_aiff,
            pick_folder,
            pick_csv,
            read_text_file,
            open_folder,
            get_config,
            save_config,
            update::check_update,
            update::download_update,
            update::install_update,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    /// Live check of the text-list fallback search:
    /// DJPT_YTDLP=<yt-dlp> DJPT_LIST=<file of "artist<TAB>title" lines> cargo test --lib live_fallback_search -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_fallback_search() {
        let ytdlp = std::env::var("DJPT_YTDLP").expect("DJPT_YTDLP");
        let list = std::fs::read_to_string(std::env::var("DJPT_LIST").expect("DJPT_LIST")).unwrap();
        let job = Job::default();
        let (mut sc, mut yt, mut none) = (0, 0, 0);
        for line in list.lines().filter(|l| !l.trim().is_empty()) {
            let (artist, title) = line.split_once('\t').unwrap_or(("", line));
            let mut hit = None;
            for site in [Site::SoundCloud, Site::YouTube] {
                let found = search(&job, &ytdlp, site, artist, title).await.unwrap_or_default();
                if let Some(c) = found.into_iter().find(|c| is_match(artist, title, c)) {
                    hit = Some((site, c));
                    break;
                }
            }
            match hit {
                Some((site, c)) => {
                    if site == Site::SoundCloud { sc += 1 } else { yt += 1 }
                    let tag = if site == Site::SoundCloud { "SC" } else { "YT" };
                    println!("{tag}   {artist} - {title}  =>  {} [{}] {:.0}s  {}", c.title, c.uploader, c.duration.unwrap_or(0.0), c.url);
                }
                None => {
                    none += 1;
                    println!("--   {artist} - {title}");
                }
            }
        }
        println!("\nSoundCloud {sc} · YouTube {yt} · introuvables {none}");
    }

    /// Live run of the text-list fallback (search, download, retag) into a folder:
    /// DJPT_YTDLP=… DJPT_FFMPEG=… DJPT_LIST=<"artist<TAB>title" lines> DJPT_DIR=<folder>
    /// cargo test --lib live_fallback_download -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_fallback_download() {
        let ytdlp = std::env::var("DJPT_YTDLP").expect("DJPT_YTDLP");
        let ffmpeg = std::env::var("DJPT_FFMPEG").expect("DJPT_FFMPEG");
        let dir = std::env::var("DJPT_DIR").expect("DJPT_DIR");
        let list = std::fs::read_to_string(std::env::var("DJPT_LIST").expect("DJPT_LIST")).unwrap();
        let job = Job::default();
        for line in list.lines().filter(|l| !l.trim().is_empty()) {
            let (artist, title) = line.split_once('\t').unwrap_or(("", line));
            let name = if artist.is_empty() { title.to_string() } else { format!("{artist} - {title}") };
            let mut outcome = Err("introuvable".to_string());
            for site in [Site::SoundCloud, Site::YouTube] {
                let found = search(&job, &ytdlp, site, artist, title).await.unwrap_or_default();
                if let Some(c) = found.iter().find(|c| is_match(artist, title, c)) {
                    outcome = fetch(&job, &ytdlp, Some(&ffmpeg), site, &c.url, &dir, &name, "").await;
                    if outcome.is_ok() {
                        break;
                    }
                }
            }
            if let Ok(p) = &outcome {
                if !artist.is_empty() {
                    retag(&ffmpeg, p, artist, title).await;
                }
            }
            match outcome {
                Ok(p) => println!("OK   {}", Path::new(&p).file_name().unwrap().to_string_lossy()),
                Err(e) => println!("--   {name}  ({e})"),
            }
        }
    }

    #[test]
    fn search_match_rules() {
        let c = |title: &str, uploader: &str, duration: f64| Candidate { url: String::new(), title: title.into(), uploader: uploader.into(), duration: Some(duration) };
        // Right track, with or without "Original Mix", artist in the title or as uploader
        assert!(is_match("Bernstein", "Maghreb (Original Mix)", &c("Bernstein - Maghreb (Original Mix)", "Télér", 464.0)));
        assert!(is_match("Bernstein", "Maghreb (Original Mix)", &c("Maghreb", "Bernstein", 465.0)));
        assert!(is_match("Ninze & Okaxy", "Lom", &c("Ninze, Okaxy - Lom", "Custard", 451.0)));
        assert!(is_match("Firesc", "Anitab Paradise", &c("Anitab Paradise", "Firesc - Topic", 556.0)));
        // Typos between the list and the upload
        assert!(is_match("Casper Shultz", "Stop Talking", &c("PREMIERE: Casper Schulz - Stop Talking [SVRSR023]", "Verzila", 393.0)));
        assert!(is_match("Arkady Antsryev", "My Favela", &c("My Favela", "Arkady Antsyrev", 511.0)));
        assert!(is_match("Ada Kelah", "Palatul De Clestar", &c("Ada Kaleh - Palatul De Clestar", "Spiri:tual", 546.0)));
        // Another version, another track, a set, a preview
        assert!(!is_match("Bernstein", "Maghreb (Original Mix)", &c("Bernstein - Maghreb (KHRMN Remix)", "Les Unicorn", 262.0)));
        assert!(!is_match("Bernstein", "Maghreb", &c("Bernstein - Sahara", "Bernstein", 400.0)));
        assert!(!is_match("Bernstein", "Maghreb", &c("Bernstein - Maghreb live at Burning Man", "x", 400.0)));
        assert!(!is_match("Bernstein", "Maghreb", &c("Bernstein - Maghreb (DJ set)", "x", 3600.0)));
        assert!(!is_match("Swoy", "Life Is Love", &c("A1 Swoy - Life Is Love (snippet)", "juuz records", 300.0)));
        assert!(!is_match("SIMAO", "Ruina", &c("SIMAO (BR) - Ruina", "Solina", 120.0)));
        assert!(!is_match("Ada Kelah", "Palatul De Clestar", &c("A2 Ada Kaleh - Palatul de cleștar", "Supersanity", 150.0)));
        assert!(!is_match("Ada Kelah", "Palatul De Clestar", &c("Ada Kaleh - Palatul De Clestar (Spiri:tual re-interpretation)", "Spiri:tual", 546.0)));
        // Near-miss words on short names
        assert!(!is_match("SIMAO", "Ruina", &c("Raina Beete Jaaye.mp3", "Simak Naveed", 343.0)));
        assert!(is_match("Barac", "Spectial Processor", &c("PREMIERE: Barac - Spectral Processor [MNRVRDG003]", "Rayzeh", 610.0)));
        assert!(is_match("77 Mushrooms", "State Or Request", &c("Premiere: 77Mushrooms - State Or Request [MTRN006]", "Playform", 427.0)));
        // Same first name, or the title only in the channel name
        assert!(!is_match("Gianluca Pegoiani", "Come On", &c("Come On And Show 'Em", "Gianluca Vacchi", 222.0)));
        assert!(!is_match("DIN", "Biotopia", &c("Gör din egen tornseglarholk", "Biotopia Uppsala", 313.0)));
        assert!(!is_match("Bernstein", "Maghreb", &c("Maghreb", "Someone Else", 400.0)));
        // The wanted remix is fine
        assert!(is_match("Viken Arman", "Rosas (NU Remix)", &c("VIKEN ARMAN - Rosas (NU Remix)", "NU", 332.0)));
    }

    #[test]
    fn flattens_sldl_subfolder() {
        let dir = std::env::temp_dir().join("djpt-flatten acid house case");
        std::fs::remove_dir_all(&dir).ok();
        let sub = dir.join("acid house case");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("01 Nese Karabocek - Yali Yali (Todd Terje Edit).aiff"), b"x").unwrap();
        std::fs::write(dir.join("Boo Williams - Day and Night.aiff"), b"x").unwrap();
        let index = dir.join("_index.csv");
        std::fs::write(&index, "filepath,artist,album,title,length,tracktype,state,failurereason\n\
            ./Boo Williams - Day and Night.aiff,Boo Williams,,Day and Night,400,0,1,0\n\
            ./acid house case\\01 Nese Karabocek - Yali Yali (Todd Terje Edit).aiff,Nese Karabocek,,YALI YALI (Todd Terje Edit),356,0,1,0\n\
            ,disrupt303,,Bobby Konders Nervous Acid,301,0,2,3\n").unwrap();

        assert_eq!(flatten_downloads(&index).unwrap(), 1);
        assert!(dir.join("Nese Karabocek - YALI YALI (Todd Terje Edit).aiff").is_file());
        assert!(!sub.exists(), "emptied subfolder removed");
        let entries = read_sldl_index(index.to_string_lossy().into()).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries[1].filepath.ends_with("Nese Karabocek - YALI YALI (Todd Terje Edit).aiff"));
        assert!(Path::new(&entries[1].filepath).is_file());
        assert_eq!(entries[2].state, 2);
        assert_eq!(flatten_downloads(&index).unwrap(), 0, "idempotent");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn finds_fallback_file_in_emoji_folder() {
        let dir = std::env::temp_dir().join("djpt-test ⛵ SVP 🌞");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Nu - Maldidi (SC).jpg"), b"x").unwrap();
        std::fs::write(dir.join("Nu - Maldidi (SC).m4a"), b"x").unwrap();
        let found = find_with_stem(&dir.join("Nu - Maldidi (SC)")).unwrap();
        assert!(found.ends_with("Nu - Maldidi (SC).m4a") && Path::new(&found).exists());
        assert!(find_with_stem(&dir.join("Other (SC)")).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    use super::*;

    #[test]
    fn sanitizes_windows_names() {
        assert_eq!(sanitize_filename("AC/DC: Back?"), "AC_DC_ Back_");
        assert_eq!(sanitize_filename("  . "), "playlist");
    }

    #[test]
    fn listen_port_falls_back_when_taken() {
        // Hold the default port, as a lingering sldl would (bound without
        // listening, so the test itself triggers no firewall prompt).
        let held = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .and_then(|s| s.bind(&std::net::SocketAddr::from(([0, 0, 0, 0], SLDL_PORT)).into()).map(|_| s));
        let port = free_listen_port();
        assert_ne!(port, 0);
        if held.is_ok() {
            assert_ne!(port, SLDL_PORT);
            assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
            drop(held);
        }
    }

    #[test]
    fn csv_quotes() {
        assert_eq!(csv_field("say \"hi\", ok"), "\"say \"\"hi\"\", ok\"");
    }
}
