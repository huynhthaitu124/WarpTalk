// Project folder as meeting context (docs/architecture/local-folder-context.md).
// The Mac indexes the folder; only the few snippets `contextSearch` returns are sent, as
// `label/relative/path` + a short excerpt (the server sanitises again). Nothing here reads files.
import { useCallback, useEffect, useRef, useState } from 'react';
import { api } from './api';
import type { CaptionLine } from './captions';
import type { ContextFolder, ContextSnippet, WarptalkNative } from './native';

/** Shape of `localContext` in `POST /meetings/{room}/ask` and of `snippets` in `context-snippets`. */
export interface LocalSnippet { path: string; lineStart: number; lineEnd: number; language: string; text: string }

const MIN_WORDS = 3;
/** Folder chosen per meeting (room id -> folder id), so reopening a meeting keeps its folder. */
const ROOM_FOLDERS_KEY = 'warptalk.contextFolderByRoom';
const ROOM_FOLDERS_MAX = 200;
/** `context` overlay command value that opens the folder picker instead of selecting a folder. */
export const ADD_FOLDER = '__add__';

function roomFolders(): Record<string, string> {
  try { return JSON.parse(localStorage.getItem(ROOM_FOLDERS_KEY) ?? '{}') as Record<string, string>; } catch { return {}; }
}
/** Records the folder chosen for a meeting (also used by the "Join a meeting" dialog before the room opens). */
export function rememberRoomFolder(roomId: string, folderId: string | null) {
  try {
    const m = roomFolders();
    delete m[roomId];
    if (folderId) m[roomId] = folderId;
    const keys = Object.keys(m);
    for (const k of keys.slice(0, Math.max(0, keys.length - ROOM_FOLDERS_MAX))) delete m[k];
    localStorage.setItem(ROOM_FOLDERS_KEY, JSON.stringify(m));
  } catch { /* per-viewer convenience only */ }
}
const TURN_K = 3;
const ASK_K = 4;

export function toLocal(s: ContextSnippet[]): LocalSnippet[] {
  return s.map(({ path, lineStart, lineEnd, language, text }) => ({ path, lineStart, lineEnd, language, text }));
}

function words(t: string) {
  return t.trim().split(/\s+/).filter(Boolean).length;
}

/**
 * Runs on the page that drives the meeting (External.tsx). The folder is chosen per meeting: a new
 * meeting starts with none, a reopened one gets the folder it had. `add` opens the Mac's folder picker
 * (a folder that is already indexed comes back as the existing entry, so it is only selected). It tells
 * the server the label, and after every final caption pushes the matching
 * snippets so live suggestions and the summary can use them. `forAsk` returns snippets for a WarpBot question.
 */
export function useProjectContext(native: WarptalkNative | undefined, roomId: string | null, lines: CaptionLine[], listen: string) {
  const supported = !!native?.contextSearch;
  const [folders, setFolders] = useState<ContextFolder[]>([]);
  const [attached, setAttached] = useState<{ id: string; label: string } | null>(null);
  const attachedFor = useRef<string | null>(null);
  const seen = useRef(new Set<string>());

  const refresh = useCallback(async () => {
    if (!native?.contextFolders) return [];
    try { const list = await native.contextFolders(); setFolders(list); return list; } catch { return []; }
  }, [native]);

  useEffect(() => { void refresh(); }, [refresh]);

  const select = useCallback(async (id: string | null) => {
    if (!native?.attachContext || !roomId) return;
    try {
      const a = await native.attachContext({ id });
      setAttached(a);
      rememberRoomFolder(roomId, a?.id ?? null);
      await api(`/meetings/${roomId}/context`, { method: 'PUT', body: { label: a?.label ?? null } });
    } catch { /* context is best effort; the meeting goes on without it */ }
  }, [native, roomId]);

  /** Folder picker on the Mac; an already-indexed folder is returned as is and just selected. */
  const add = useCallback(async () => {
    if (!native?.addContextFolder) return;
    try {
      const f = await native.addContextFolder();
      await refresh();
      if (f) await select(f.id);
    } catch { /* cancelled or unavailable: keep the current folder */ }
  }, [native, refresh, select]);

  // Meeting opened: restore the folder this meeting had, else none (folders are per meeting).
  useEffect(() => {
    if (!supported || !roomId || attachedFor.current === roomId) return;
    attachedFor.current = roomId;
    seen.current = new Set();
    void (async () => {
      const list = await refresh();
      const mine = roomFolders()[roomId];
      const f = mine ? list.find((x) => x.id === mine) : undefined;
      if (f) await select(f.id);
      else if (list.some((x) => x.attached)) await select(null);
      else setAttached(null);
    })();
  }, [supported, roomId, refresh, select]);

  // Each final turn: search the folder, push the hits for the live retriever + summary.
  useEffect(() => {
    if (!supported || !roomId || !attached || !native?.contextSearch) return;
    for (const l of lines) {
      if (!l.final || seen.current.has(l.id)) continue;
      seen.current.add(l.id);
      const tr = l.translations?.[listen];
      const text = tr && tr !== l.text ? `${l.text}\n${tr}` : l.text;
      if (words(l.text) < MIN_WORDS) continue;
      void native.contextSearch({ text, k: TURN_K })
        .then((hits) => (hits.length
          ? api(`/meetings/${roomId}/context-snippets`, { method: 'POST', body: { query: l.text.slice(0, 500), snippets: toLocal(hits) } })
          : undefined))
        .catch(() => undefined);
    }
  }, [lines, supported, roomId, attached, native, listen]);

  /** Snippets for a WarpBot question (+ the last two turns for context); `[]` when no folder is attached. */
  const forAsk = useCallback(async (question: string): Promise<LocalSnippet[]> => {
    if (!attached || !native?.contextSearch) return [];
    const recent = lines.filter((l) => l.final).slice(-2).map((l) => l.text).join('\n');
    try { return toLocal(await native.contextSearch({ text: `${question}\n${recent}`.trim(), k: ASK_K })); } catch { return []; }
  }, [attached, native, lines]);

  return { supported, canAdd: supported && !!native?.addContextFolder, folders, attached, select, add, forAsk, refresh };
}
