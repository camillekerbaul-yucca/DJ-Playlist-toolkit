import { openUrl } from "@tauri-apps/plugin-opener";
import type { useUpdate } from "../lib/update";

const RELEASES = "https://github.com/camillekerbaul-yucca/DJ-Playlist-toolkit/releases/latest";

/** Covers the app while an update downloads and installs. */
export function UpdateDialog({ update }: { update: ReturnType<typeof useUpdate> }) {
  const { phase, version, percent, error, install, later } = update;
  if (phase === "idle" || phase === "available") return null;
  const failed = phase === "error";
  return (
    <div className="scrim">
      <div className="dialog" role="dialog" aria-modal="true" aria-labelledby="update-title">
        <h2 id="update-title" style={{ margin: 0, font: "600 20px var(--display)" }}>
          {failed ? "La mise à jour a échoué" : `Mise à jour vers la version ${version}`}
        </h2>
        {failed ? (
          <>
            <p className="notice error" style={{ wordBreak: "break-word" }}>{error}</p>
            <p className="small" style={{ margin: 0 }}>Tu peux continuer avec la version actuelle, ou installer la nouvelle à la main.</p>
            <div className="row gap-8">
              <button className="btn primary" onClick={install}>Réessayer</button>
              <button className="btn" onClick={() => openUrl(RELEASES)}>Page de téléchargement</button>
              <button className="btn" onClick={later}>Plus tard</button>
            </div>
          </>
        ) : (
          <>
            <div className="bar" role="progressbar" aria-valuenow={percent} aria-valuemin={0} aria-valuemax={100}>
              <div style={{ width: `${phase === "installing" ? 100 : percent}%` }} />
            </div>
            <p className="small" style={{ margin: 0 }}>
              {phase === "installing" ? "Installation… L'application va redémarrer." : `Téléchargement… ${percent} %. L'application redémarrera toute seule.`}
            </p>
            {phase === "downloading" && <button className="btn" style={{ alignSelf: "flex-start" }} onClick={later}>Plus tard</button>}
          </>
        )}
      </div>
    </div>
  );
}
