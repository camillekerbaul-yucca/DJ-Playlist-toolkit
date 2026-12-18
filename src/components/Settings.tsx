import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { AppConfig } from "../lib/types";
import { CloseIcon } from "./Icons";

export function Settings({ config, onSave, onClose }: {
  config: AppConfig;
  onSave: (c: AppConfig) => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState(config);
  // Forgets the saved account right away, and leaves the fields empty for another one.
  const logout = () => {
    const out = { ...config, username: "", password: "" };
    setDraft((d) => ({ ...d, username: "", password: "" }));
    onSave(out);
  };
  const pickFolder = async () => {
    const dir = await invoke<string | null>("pick_folder");
    if (dir) setDraft((d) => ({ ...d, output_dir: dir }));
  };
  return (
    <div className="scrim" onClick={(e) => e.target === e.currentTarget && onClose()}>
      <div className="dialog" role="dialog" aria-modal="true" aria-labelledby="settings-title">
        <div className="row" style={{ justifyContent: "space-between" }}>
          <h2 id="settings-title" style={{ margin: 0, font: "600 20px var(--display)" }}>Paramètres</h2>
          <button className="btn icon ghost" style={{ border: "none" }} onClick={onClose} aria-label="Fermer"><CloseIcon /></button>
        </div>
        {config.username ? (
          <div className="stack gap-6">
            <span className="label">Compte Soulseek</span>
            <div className="row gap-8" style={{ flexWrap: "nowrap" }}>
              <span className="dot" style={{ width: 8, height: 8, background: "#5bd98b" }} />
              <span className="ellipsis" style={{ flex: 1, fontWeight: 500 }}>{config.username}</span>
              <button className="btn" onClick={logout}>Se déconnecter</button>
            </div>
            <span className="small">Pour changer de compte : déconnecte-toi, puis entre l'autre pseudo et son mot de passe.</span>
          </div>
        ) : (
          <>
            <div className="stack gap-6">
              <label className="label" htmlFor="slsk-user">Pseudo Soulseek</label>
              <input id="slsk-user" className="input" value={draft.username} placeholder="ton_pseudo" autoComplete="off"
                onChange={(e) => setDraft({ ...draft, username: e.target.value })} />
            </div>
            <div className="stack gap-6">
              <label className="label" htmlFor="slsk-pass">Mot de passe Soulseek</label>
              <input id="slsk-pass" className="input" type="password" value={draft.password} placeholder="••••••••"
                onChange={(e) => setDraft({ ...draft, password: e.target.value })} />
              <span className="small">Pas de compte ? Un pseudo et un mot de passe inventés suffisent : Soulseek le crée à la première connexion. Le compte est utilisé au prochain téléchargement.</span>
            </div>
          </>
        )}
        <div className="stack gap-6">
          <label className="label" htmlFor="sc-token">Token SoundCloud (optionnel)</label>
          <input id="sc-token" className="input mono" type="password" value={draft.sc_token ?? ""} placeholder="2-123456-…" autoComplete="off"
            onChange={(e) => setDraft({ ...draft, sc_token: e.target.value })} />
          <span className="small">Pour le secours SoundCloud : connecté, tu récupères le fichier original (FLAC/WAV) quand l'artiste autorise le téléchargement. Sur soundcloud.com connecté : outils de développement (F12) › Application › Cookies › valeur de « oauth_token ».</span>
        </div>
        <div className="stack gap-6">
          <span className="label">Dossier musique</span>
          <div className="row gap-8" style={{ flexWrap: "nowrap" }}>
            <span className="mono ellipsis" style={{ flex: 1, color: "var(--text-2)" }}>{draft.output_dir}</span>
            <button className="btn" onClick={pickFolder}>Changer</button>
          </div>
        </div>
        <p className="small" style={{ margin: 0 }}>sldl, ffmpeg et yt-dlp sont installés automatiquement.</p>
        <button className="btn primary big" onClick={() => { onSave({ ...draft, username: draft.username.trim() }); onClose(); }}
          disabled={!config.username && !!draft.username.trim() && !draft.password}>
          {!config.username && draft.username.trim() ? "Se connecter et enregistrer" : "Enregistrer"}
        </button>
      </div>
    </div>
  );
}
