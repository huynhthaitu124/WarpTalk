"use client";

import { useCallback, useEffect, useState } from "react";
import { CheckCircle, WarningCircle } from "@phosphor-icons/react/dist/ssr";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { useNative, type PermissionKind, type Permissions } from "@v2/lib/native";

/** "Later" holds for this app launch only: the next launch asks again while anything is missing. */
const DISMISS_KEY = "warptalk.permission-gate.dismissed";

/**
 * Required before a meeting can be captured. `audioCapture` is not here: macOS has no status API for
 * it (the app only learns it once a capture runs), and on macOS 14.2+ it is the "System Audio
 * Recording" section of the same Screen Recording pane, which the screen row already opens.
 */
const REQUIRED: PermissionKind[] = ["microphone", "screenRecording"];

const ROWS: { kind: PermissionKind; label: string; hint: string; requestable: boolean }[] = [
  {
    kind: "microphone",
    label: "Microphone",
    hint: "Your own voice in the meeting.",
    requestable: true,
  },
  {
    kind: "screenRecording",
    label: "Screen & System Audio Recording",
    hint: "Hear the other people in the call (Zoom, Meet, Teams). Turn on WarpTalk in both sections, then reopen the app.",
    requestable: true,
  },
];

function readDismissed(): boolean {
  try {
    return sessionStorage.getItem(DISMISS_KEY) === "1";
  } catch {
    return false;
  }
}

/**
 * Desktop app only: right after sign-in, if macOS has not granted the permissions a meeting needs,
 * a modal lists them with a button each. Rechecks whenever the app comes back to the front (the
 * user is returning from System Settings) and closes itself once everything is granted.
 */
export function PermissionGate() {
  const native = useNative();
  const [perms, setPerms] = useState<Permissions | null>(null);
  const [dismissed, setDismissed] = useState(readDismissed);
  const [busy, setBusy] = useState<PermissionKind | null>(null);

  const refresh = useCallback(async () => {
    if (!native) return;
    try {
      setPerms(await native.permissions());
    } catch {
      /* old app build without the bridge method: never block */
    }
  }, [native]);

  useEffect(() => {
    if (!native) return;
    void refresh();
    const onFocus = () => void refresh();
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [native, refresh]);

  if (!native || !perms) return null;
  const missing = REQUIRED.filter((k) => perms[k] !== "granted");
  const open = missing.length > 0 && !dismissed;

  async function request(kind: PermissionKind) {
    if (!native) return;
    setBusy(kind);
    try {
      const next = await native.requestPermission(kind);
      setPerms(next);
      // macOS prompts only once: after a "Don't Allow" the request does nothing, so go to Settings.
      if (next[kind] !== "granted") await native.openSystemSettings(kind);
    } catch {
      await native.openSystemSettings(kind).catch(() => null);
    } finally {
      setBusy(null);
    }
  }

  function later() {
    try {
      sessionStorage.setItem(DISMISS_KEY, "1");
    } catch {
      /* no storage: dismiss for this render tree only */
    }
    setDismissed(true);
  }

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next) later(); }}>
      <DialogContent className="sm:max-w-md" showCloseButton={false} data-testid="permission-gate">
        <DialogHeader>
          <DialogTitle>WarpTalk needs a few permissions</DialogTitle>
          <DialogDescription>
            Without them the meeting transcript misses your voice or the other people in the call.
          </DialogDescription>
        </DialogHeader>
        <ul className="divide-y divide-border rounded-lg ring-1 ring-foreground/10">
          {ROWS.map(({ kind, label, hint, requestable }) => {
            const granted = perms[kind] === "granted";
            return (
              <li key={kind} data-testid={`permission-gate-${kind}`} data-state={perms[kind]} className="flex items-start gap-3 p-3">
                {granted ? (
                  <CheckCircle weight="fill" className="mt-0.5 size-5 shrink-0 text-emerald-500" />
                ) : (
                  <WarningCircle weight="fill" className="mt-0.5 size-5 shrink-0 text-amber-500" />
                )}
                <div className="min-w-0 flex-1">
                  <p className="font-medium">{label}</p>
                  <p className="text-xs text-muted-foreground">{hint}</p>
                </div>
                {!granted && (
                  <Button
                    size="sm"
                    disabled={busy !== null}
                    onClick={() => void (requestable && perms[kind] === "notDetermined" ? request(kind) : native.openSystemSettings(kind))}
                  >
                    {requestable && perms[kind] === "notDetermined" ? "Allow" : "Open Settings"}
                  </Button>
                )}
              </li>
            );
          })}
        </ul>
        <DialogFooter>
          <Button variant="ghost" onClick={later}>Later</Button>
          <Button variant="outline" onClick={() => void refresh()}>Check again</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
