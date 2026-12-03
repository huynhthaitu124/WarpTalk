"use client";

/**
 * Project folders used as meeting context — macOS app only, invisible elsewhere.
 *
 * The Mac indexes each folder locally (secrets, .env, ignored, binary and lock files are skipped);
 * during a meeting only the few snippets that match what is being said are sent. This panel lists
 * the folders, adds/removes them and shows what was indexed and what was left out (and why).
 */

import { CaretDown, CircleNotch, Folder, FolderPlus, Trash, Warning } from "@phosphor-icons/react";
import { useCallback, useEffect, useState } from "react";

import { useNative, type ContextFolder, type ContextSkipReason, type ContextStatus, type NativeEvent } from "@v2/lib/native";

const REASON: Record<ContextSkipReason, string> = {
  secret: "secret / credentials",
  ignored: "ignored (.gitignore / build output)",
  binary: "binary",
  too_large: "too large",
  minified: "minified",
  lockfile: "lock file",
  limit: "over the folder limit",
};

function Row({ folder, status, indexing, onRemove }: { folder: ContextFolder; status?: ContextStatus; indexing: boolean; onRemove(): void }) {
  const [open, setOpen] = useState(false);
  const excluded = status?.excluded ?? [];
  return (
    <div className="px-4 py-3" data-testid="context-folder">
      <div className="flex items-center gap-3">
        <Folder size={16} className="shrink-0 text-ink-muted" />
        <div className="min-w-0 flex-1">
          <div className="truncate text-xs font-semibold text-ink">{folder.label}</div>
          <div className="truncate text-[11px] text-ink-muted" title={folder.path}>{folder.path}</div>
          <div className="mt-0.5 flex items-center gap-1.5 text-[11px] text-ink-subtle">
            {indexing && <CircleNotch size={11} className="animate-spin" />}
            {status
              ? <span>{status.files} files · {status.chunks} chunks · {status.embedder ? `${status.embedded} embedded` : "keyword search only"}{status.truncated ? " · truncated" : ""}</span>
              : <span>{indexing ? "Indexing…" : "Not indexed yet"}</span>}
          </div>
        </div>
        <button type="button" onClick={onRemove} title="Remove folder (deletes its local index)"
          className="grid h-7 w-7 shrink-0 place-items-center rounded-md text-ink-muted hover:bg-surface-2 hover:text-danger-text">
          <Trash size={14} />
        </button>
      </div>
      {excluded.length > 0 && (
        <div className="mt-2 pl-7">
          <button type="button" onClick={() => setOpen((o) => !o)} className="flex items-center gap-1 text-[11px] text-ink-muted hover:text-ink">
            <CaretDown size={10} weight="bold" className={open ? "rotate-180 transition-transform" : "transition-transform"} />
            {excluded.length} file{excluded.length === 1 ? "" : "s"} left out (never sent)
          </button>
          {open && (
            <ul className="mt-1 max-h-40 overflow-y-auto rounded-md bg-surface-2 px-2 py-1.5 text-[11px]">
              {excluded.map((x) => (
                <li key={x.path} className="flex justify-between gap-3 py-0.5">
                  <span className="truncate text-ink">{x.path}</span>
                  <span className="shrink-0 text-ink-subtle">{REASON[x.reason] ?? x.reason}</span>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </div>
  );
}

export function ProjectFoldersPanel() {
  const native = useNative();
  const supported = !!native?.contextFolders;
  const [folders, setFolders] = useState<ContextFolder[]>([]);
  const [status, setStatus] = useState<Record<string, ContextStatus>>({});
  const [indexing, setIndexing] = useState<Record<string, boolean>>({});
  const [error, setError] = useState<string | null>(null);

  const loadStatus = useCallback(async (id: string) => {
    if (!native?.contextStatus) return;
    try {
      const s = await native.contextStatus({ id });
      setStatus((m) => ({ ...m, [id]: s }));
    } catch { /* not indexed yet */ }
  }, [native]);

  const refresh = useCallback(async () => {
    if (!native?.contextFolders) return;
    try {
      const list = await native.contextFolders();
      setFolders(list);
      list.forEach((f) => void loadStatus(f.id));
    } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  }, [native, loadStatus]);

  useEffect(() => { void refresh(); }, [refresh]);

  useEffect(() => {
    if (!supported) return;
    const on = (e: Event) => {
      const d = (e as CustomEvent<NativeEvent>).detail;
      if (d?.type !== "context-status") return;
      setIndexing((m) => ({ ...m, [d.id]: d.state === "indexing" }));
      if (d.state === "error") setError(d.message ?? "Indexing failed");
      else if (d.state === "ready") void loadStatus(d.id);
    };
    window.addEventListener("warptalk-native", on);
    return () => window.removeEventListener("warptalk-native", on);
  }, [supported, loadStatus]);

  if (!supported) return null;

  async function add() {
    setError(null);
    try {
      const f = await native?.addContextFolder?.();
      if (f) { setIndexing((m) => ({ ...m, [f.id]: true })); await refresh(); }
    } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  }

  async function remove(id: string) {
    setError(null);
    try { await native?.removeContextFolder?.({ id }); await refresh(); } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  }

  return (
    <div className="flex flex-col gap-3" data-testid="project-folders">
      <div className="flex items-center justify-between">
        <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-subtle">Project folders</div>
        <button type="button" onClick={() => void add()}
          className="flex items-center gap-1.5 rounded-md border border-hairline bg-surface-2 px-2.5 py-1 text-xs text-ink hover:bg-surface-1">
          <FolderPlus size={14} /> Add folder
        </button>
      </div>
      <div className="overflow-hidden rounded-lg border border-hairline bg-surface-1 divide-y divide-hairline">
        <p className="px-4 py-3 text-[11px] text-ink-muted">
          Each meeting picks its own folder in the pill (or adds a new one there); an indexed folder is only selected, not indexed again.
          It is indexed on this Mac; only short snippets that match the conversation are sent.
          Secrets, <code>.env</code>, ignored, binary and lock files are never read.
        </p>
        {folders.map((f) => (
          <Row key={f.id} folder={f} status={status[f.id]} indexing={!!indexing[f.id]} onRemove={() => void remove(f.id)} />
        ))}
        {error && (
          <div className="flex items-center gap-2 px-4 py-2.5 text-[11px] text-danger-text"><Warning size={13} />{error}</div>
        )}
      </div>
    </div>
  );
}
