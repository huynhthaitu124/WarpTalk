"use client";

import { useTranslations } from "next-intl";
import { toast } from "sonner";

import { getErrorMessage } from "@/lib/api/errors";
import { cn } from "@/lib/utils";
import { MEETING_BOTS_ENABLED, botIsActive, useLeaveBot, useSessionBots, type BotStatus } from "@v2/lib/copilot";

const TONE: Record<BotStatus, string> = {
  queued: "bg-amber-400",
  joining: "bg-amber-400",
  waiting_admission: "bg-amber-400 animate-pulse",
  in_call: "bg-emerald-500",
  leaving: "bg-ink-muted",
  ended: "bg-ink-muted",
  failed: "bg-red-500",
};

/**
 * WarpBot's state in the meeting it was sent to: a chip with the status (and why it failed),
 * plus "Remove from call" while it is live. Renders nothing for rooms without a bot.
 */
export function WarpBotStatus({ roomId }: { roomId: string }) {
  const t = useTranslations("rooms.warpbot");
  const bots = useSessionBots(MEETING_BOTS_ENABLED ? roomId : undefined);
  const leave = useLeaveBot(roomId);
  const bot = bots.data?.[0];
  if (!MEETING_BOTS_ENABLED || !bot) return null;

  const live = botIsActive(bot);
  const label = t(`status.${bot.status}`, { name: bot.botName });
  const detail = bot.status === "failed" ? failureReason(bot.statusDetail) : null;

  // Workers report `code: free text` (e.g. "admission_timeout: host did not admit..."); show the
  // translated code only. The raw text stays in the tooltip for support.
  function failureReason(raw: string | null | undefined): string {
    const code = (raw ?? "").split(":")[0].trim();
    const key = code.startsWith("worker_child_exit") ? "worker_error" : code;
    return key && t.has(`reason.${key}`) ? t(`reason.${key}`) : t("reason.join_error");
  }

  return (
    <div className="flex items-center gap-2 rounded-lg bg-surface-2 px-2.5 py-1.5 text-[12px] text-ink" role="status">
      <span className={cn("size-2 shrink-0 rounded-full", TONE[bot.status])} aria-hidden />
      <span>{label}</span>
      {detail ? (
        <span className="text-ink-muted" title={bot.statusDetail ?? undefined}>
          · {detail}
        </span>
      ) : null}
      {live && bot.status !== "leaving" ? (
        <button
          type="button"
          disabled={leave.isPending || bot.leaveRequested}
          onClick={() =>
            leave.mutate(bot.id, {
              onError: (e) => toast.error(getErrorMessage(e, t("leaveFailed"))),
            })
          }
          className="ml-1 rounded-md px-1.5 py-0.5 text-ink-muted transition-colors hover:bg-surface-1 hover:text-ink disabled:opacity-50"
        >
          {t("leave")}
        </button>
      ) : null}
    </div>
  );
}
