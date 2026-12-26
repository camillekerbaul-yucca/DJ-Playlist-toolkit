import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { InstallProgress } from "./types";

export type UpdatePhase = "idle" | "available" | "downloading" | "installing" | "error";

/**
 * Looks for a newer release once, when the app is `ready`. It installs by itself only when
 * `canInterrupt()` says nothing is under way; otherwise it stays "available"
 * until the user starts it.
 */
export function useUpdate(ready: boolean, canInterrupt: () => boolean) {
  const [phase, setPhase] = useState<UpdatePhase>("idle");
  const [version, setVersion] = useState("");
  const [percent, setPercent] = useState(0);
  const [error, setError] = useState("");
  // Changes when an install is started or put off, so an old download is dropped.
  const attempt = useRef(0);
  const interruptible = useRef(canInterrupt);
  interruptible.current = canInterrupt;

  const install = useCallback(async () => {
    const mine = ++attempt.current;
    setPercent(0); setError(""); setPhase("downloading");
    try {
      await invoke("download_update");
      if (attempt.current !== mine) return;
      setPhase("installing");
      await invoke("install_update");
    } catch (e) {
      if (attempt.current !== mine) return;
      setError(String(e)); setPhase("error");
    }
  }, []);

  const later = useCallback(() => { attempt.current++; setPhase("available"); }, []);

  useEffect(() => {
    if (!ready) return;
    let cancelled = false;
    let off: (() => void) | undefined;
    listen<InstallProgress>("update-progress", (e) => setPercent(e.payload.percent))
      .then((f) => { if (cancelled) f(); else off = f; });
    invoke<string | null>("check_update")
      .then((v) => {
        if (cancelled || !v) return;
        setVersion(v);
        if (interruptible.current()) install(); else setPhase("available");
      })
      // Offline, GitHub down, release still building: the app works without it.
      .catch((e) => console.warn("Mise à jour :", e));
    return () => { cancelled = true; off?.(); };
  }, [ready, install]);

  return { phase, version, percent, error, install, later };
}
