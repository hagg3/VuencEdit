/**
 * The Eden CE world list (37.10), shared by the splash's "Eden CE Worlds" pane and `EmodWorldsModal`.
 * Lists what `list_emod_worlds` returns (header-only probe, never a full open); the empty state
 * explains Eden CE and offers "Choose Eden CE worlds folder…" (persisted as `emodWorldsDir`).
 */
import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { Icon } from "./ribbon/icons";
import { BORDER, FONT, ICON, RADIUS, SPACE, SURFACE, TEXT, TEXT_DIM, TEXT_LABEL, TEXT_META, FOCUS_RING, GRAD_HOVER, GRAD_PRESSED } from "./ribbon/tokens";
import { DialogButton } from "./ui/Dialog";
import { loadSettings, saveSettings } from "./SettingsModal";
import {
  EMOD_SITE_URL, emodListIsEmpty, emodRowMeta, type EmodWorldEntry, type EmodWorldList as ListData,
} from "./emodWorlds";

const THUMB_W = 64;
const THUMB_H = 48;

const EMW_CSS = `
.emw-row {
  display: flex; align-items: center; gap: ${SPACE.lg}px;
  width: 100%; padding: ${SPACE.md}px ${SPACE.lg}px;
  background: ${SURFACE.raised}; border: none; border-radius: ${RADIUS.md}px;
  box-shadow: inset 0 0 0 1px ${BORDER.outline}, inset 0 1px 0 ${BORDER.bevel};
  color: ${TEXT}; text-align: left; cursor: default; outline: none;
}
.emw-row:hover:not([aria-disabled="true"]) { background: ${GRAD_HOVER}; }
.emw-row:active:not([aria-disabled="true"]) { background: ${GRAD_PRESSED}; }
.emw-row:focus-visible { box-shadow: inset 0 0 0 2px ${FOCUS_RING}; }
.emw-row[aria-disabled="true"] { opacity: .45; }
.emw-link { background: none; border: none; padding: 0; color: ${TEXT_LABEL}; text-decoration: underline;
  cursor: default; font: inherit; }
`;

/** `photo.png` as a Blob URL (raw bytes over IPC, never base64), revoked on unmount. */
function Thumb({ entry }: { entry: EmodWorldEntry }) {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!entry.hasPhoto) return;
    let alive = true;
    let made: string | null = null;
    const photo = entry.path.replace(/[^/\\]*$/, "photo.png");
    invoke<ArrayBuffer>("read_emod_photo", { path: photo })
      .then((buf) => {
        if (!alive) return;
        made = URL.createObjectURL(new Blob([buf], { type: "image/png" }));
        setUrl(made);
      })
      .catch(() => {});
    return () => { alive = false; if (made) URL.revokeObjectURL(made); };
  }, [entry.path, entry.hasPhoto]);
  return (
    <div style={{
      width: THUMB_W, height: THUMB_H, flexShrink: 0, borderRadius: RADIUS.sm, overflow: "hidden",
      background: SURFACE.body, boxShadow: `inset 0 0 0 1px ${BORDER.outline}`,
      display: "flex", alignItems: "center", justifyContent: "center", color: TEXT_META,
    }}>
      {url
        ? <img src={url} alt="" style={{ width: "100%", height: "100%", objectFit: "cover" }} />
        : <Icon name="world" size={ICON.lg} strokeWidth={1.5} />}
    </div>
  );
}

export default function EmodWorldList({ onOpen, disabled }: {
  /** Open a world. The caller owns the unsaved-changes guard (`openFileAt`). */
  onOpen: (path: string) => void;
  disabled?: boolean;
}) {
  const [dir, setDir] = useState<string | null>(() => loadSettings().emodWorldsDir);
  const [list, setList] = useState<ListData | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(() => {
    let alive = true;
    invoke<ListData>("list_emod_worlds", { dir })
      .then((l) => { if (alive) { setList(l); setError(null); } })
      .catch((e) => { if (alive) setError(String(e)); });
    return () => { alive = false; };
  }, [dir]);
  useEffect(() => refresh(), [refresh]);

  async function chooseDir() {
    const picked = await open({ directory: true, title: "Choose Eden CE worlds folder" });
    if (picked && !Array.isArray(picked)) {
      saveSettings({ emodWorldsDir: picked });
      setDir(picked);
    }
  }
  function resetDir() {
    saveSettings({ emodWorldsDir: null });
    setDir(null);
  }

  return (
    <div style={{ flex: 1, minHeight: 0, display: "flex", flexDirection: "column", gap: SPACE.md }}>
      <style>{EMW_CSS}</style>
      {error && <div style={{ color: TEXT_DIM, fontSize: FONT.body }}>Couldn't read the Eden CE folder: {error}</div>}

      {emodListIsEmpty(list) ? (
        <div style={{
          flex: 1, display: "flex", flexDirection: "column", alignItems: "flex-start", justifyContent: "center",
          gap: SPACE.lg, padding: `0 ${SPACE.lg}px`, color: TEXT_DIM, fontSize: FONT.tab, lineHeight: 1.5,
        }}>
          <div style={{ color: TEXT, fontWeight: 600 }}>
            {list === null ? "Looking for Eden CE worlds…" : list.exists ? "No Eden CE worlds found" : "The Eden CE worlds folder wasn't found"}
          </div>
          <div>
            Eden Community Edition (Eden CE) is a community-run continuation of Eden that keeps its worlds in its own
            .emod format. VuencEdit can open those worlds directly. Once you've played or created one, it shows up here.
          </div>
          <div>
            Learn more at{" "}
            <button className="emw-link" onClick={() => { void openUrl(EMOD_SITE_URL); }}>{EMOD_SITE_URL}</button>.
          </div>
          {list && <div style={{ color: TEXT_META, fontSize: FONT.label }}>Looked in {list.dir || "(no default folder on this system)"}</div>}
          <DialogButton onClick={() => { void chooseDir(); }}>Choose Eden CE worlds folder…</DialogButton>
        </div>
      ) : (
        <>
          <div style={{ flex: 1, minHeight: 0, overflowY: "auto", display: "flex", flexDirection: "column", gap: SPACE.xs }}>
            {list!.entries.map((w) => (
              <button
                key={w.path}
                className="emw-row"
                aria-disabled={disabled || undefined}
                tabIndex={disabled ? -1 : 0}
                onClick={() => { if (!disabled) onOpen(w.path); }}
                title={w.path}
              >
                <Thumb entry={w} />
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div style={{ fontSize: FONT.tab, fontWeight: 600, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                    {w.name}
                  </div>
                  <div style={{ fontSize: FONT.label, color: TEXT_DIM, marginTop: 1 }}>{emodRowMeta(w)}</div>
                </div>
              </button>
            ))}
          </div>
          <div style={{ flexShrink: 0, fontSize: FONT.label, color: TEXT_META, lineHeight: 1.5 }}>
            Close a world in Eden CE before editing it here: VuencEdit won't save over a world Eden CE has changed since you opened it.
          </div>
          <div style={{ flexShrink: 0, display: "flex", alignItems: "center", gap: SPACE.lg, fontSize: FONT.label, color: TEXT_META }}>
            <span style={{ flex: 1, minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", direction: "rtl", textAlign: "left" }} title={list!.dir}>
              {list!.dir}
            </span>
            <button className="emw-link" onClick={() => { void chooseDir(); }}>Change…</button>
            {dir && <button className="emw-link" onClick={resetDir}>Use default</button>}
            <button className="emw-link" onClick={refresh}>Refresh</button>
          </div>
        </>
      )}
    </div>
  );
}
