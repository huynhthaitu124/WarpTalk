"use client";

import {
  Check,
  CircleNotch,
  FileText,
  Files,
  Folder,
  FolderPlus,
  Plus,
  UploadSimple,
} from "@phosphor-icons/react/dist/ssr";
import { useTranslations } from "next-intl";
import { useRef, useState } from "react";
import { toast } from "sonner";

import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import {
  WORKSPACE_DOCUMENT_CONFIDENTIALITY_LEVEL,
  WORKSPACE_DOCUMENT_SOURCE_TYPE,
} from "@/constants/workspace-document";
import {
  useUploadWorkspaceDocument,
  useWorkspaceDocuments,
} from "@/hooks/use-workspace";
import { parseDuplicateConflict } from "@/lib/documents/document-review";
import { cn } from "@/lib/utils";
import type { ContextFolder } from "@v2/lib/native";

/** Same types and size limit as the Documents page upload. */
const ACCEPTED_FILE_TYPES =
  ".pdf,.docx,.xlsx,.md,.png,.jpg,.jpeg,.webp,.bmp,.gif";
const MAX_UPLOAD_BYTES = 10 * 1024 * 1024;

/**
 * "+" next to the meeting's language chip: a small dropdown (like the language picker) for what the
 * meeting can draw on. Folder = a project folder indexed on this Mac (macOS app only; one already
 * indexed is just picked). Documents = which workspace documents WarpBot searches: all (default) or a few.
 */
export function MeetingContextPicker({
  workspaceId,
  folders,
  folderId,
  onFolderChange,
  onChooseFolder,
  documentIds,
  onDocumentIdsChange,
}: {
  workspaceId: string | null;
  /** null: not the macOS app (no folder section). */
  folders: ContextFolder[] | null;
  folderId: string;
  onFolderChange(id: string): void;
  onChooseFolder(): void;
  /** null = all documents. */
  documentIds: string[] | null;
  onDocumentIdsChange(ids: string[] | null): void;
}) {
  const t = useTranslations("rooms.create.context");
  const [open, setOpen] = useState(false);
  const docs = useWorkspaceDocuments(
    open && workspaceId ? workspaceId : "",
    1,
    100,
  );
  const items = (docs.data?.items ?? []) as {
    id: string;
    title?: string;
    fileName?: string;
    aiRetrievalAllowed?: boolean;
  }[];

  const upload = useUploadWorkspaceDocument(workspaceId ?? "");
  const fileInput = useRef<HTMLInputElement>(null);
  /** Uploaded (or already-present) documents are picked for this meeting. */
  const selectDoc = (id: string) => {
    const cur = documentIds ?? [];
    if (!cur.includes(id)) onDocumentIdsChange([...cur, id]);
  };
  const onFile = async (file: File | undefined) => {
    if (!file || !workspaceId) return;
    if (file.size > MAX_UPLOAD_BYTES) {
      toast.error(t("fileTooLarge"));
      return;
    }
    try {
      const doc = await upload.mutateAsync({
        name: file.name,
        sourceType: WORKSPACE_DOCUMENT_SOURCE_TYPE.UPLOAD,
        sourceId: null,
        confidentialityLevel: WORKSPACE_DOCUMENT_CONFIDENTIALITY_LEVEL.GENERAL,
        isAiAllowed: true,
        file,
      });
      selectDoc(doc.id);
    } catch (err) {
      const dup = parseDuplicateConflict(err);
      if (dup?.duplicate) {
        selectDoc(dup.duplicate.documentId);
        toast.info(t("uploadDuplicate"));
      } else {
        toast.error(dup?.message || t("uploadFailed"));
      }
    }
  };

  const toggleDoc = (id: string) => {
    const cur = documentIds ?? [];
    const next = cur.includes(id) ? cur.filter((x) => x !== id) : [...cur, id];
    // Nothing ticked: back to all documents.
    onDocumentIdsChange(next.length ? next : null);
  };
  const row =
    "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-[13px] hover:bg-surface-2";
  const heading = "px-2 pb-1 pt-1.5 text-[11px] font-medium text-ink-muted";
  return (
    <>
      {/* Outside the popover so it survives the popover closing while the system file picker has focus. */}
      <input
        ref={fileInput}
        type="file"
        accept={ACCEPTED_FILE_TYPES}
        className="hidden"
        onChange={(e) => {
          const file = e.target.files?.[0];
          e.target.value = "";
          void onFile(file);
        }}
      />
      <Popover open={open} onOpenChange={setOpen}>
        <PopoverTrigger
          aria-label={t("title")}
          title={t("title")}
          data-testid="new-meeting-context"
          className="flex h-[34px] w-[34px] cursor-pointer items-center justify-center rounded-full border border-border/60 text-ink-muted outline-none hover:bg-surface-2 hover:text-ink"
        >
          <Plus size={14} weight="bold" />
        </PopoverTrigger>
        <PopoverContent
          align="start"
          className="z-[100] w-[240px] rounded-xl border-border/50 bg-surface-1 p-1.5 shadow-xl"
        >
          <div className="max-h-[320px] overflow-y-auto">
            {folders ? (
              <>
                <div className={heading} title={t("folderHint")}>
                  {t("folderTab")}
                </div>
                <ul role="listbox" aria-label={t("folderTab")}>
                  {[
                    { id: "", label: t("folderNone"), path: "" },
                    ...folders,
                  ].map((f) => (
                    <li
                      key={f.id || "-"}
                      role="option"
                      aria-selected={f.id === folderId}
                    >
                      <button
                        type="button"
                        className={row}
                        title={f.path || undefined}
                        onClick={() => {
                          onFolderChange(f.id);
                          setOpen(false);
                        }}
                      >
                        <Folder
                          size={14}
                          weight={
                            f.id && f.id === folderId ? "fill" : "regular"
                          }
                          className="shrink-0 text-ink-muted"
                        />
                        <span
                          className={cn(
                            "min-w-0 flex-1 truncate",
                            f.id === folderId ? "text-ink" : "text-ink-muted",
                          )}
                        >
                          {f.label}
                        </span>
                        {f.id === folderId ? (
                          <Check size={12} weight="bold" className="shrink-0" />
                        ) : null}
                      </button>
                    </li>
                  ))}
                </ul>
                <button
                  type="button"
                  className={cn(row, "text-ink-muted hover:text-ink")}
                  onClick={() => {
                    setOpen(false);
                    onChooseFolder();
                  }}
                  data-testid="meeting-context-choose-folder"
                >
                  <FolderPlus size={14} className="shrink-0" />
                  <span>{t("folderChoose")}</span>
                </button>
                <div className="mx-2 my-1 border-t border-border/60" />
              </>
            ) : null}
            <div className={heading} title={t("documentsHint")}>
              {t("documentsTab")}
            </div>
            {items.length ? (
              <ul aria-label={t("documentsTab")}>
                <li>
                  <button
                    type="button"
                    className={row}
                    onClick={() => onDocumentIdsChange(null)}
                    data-testid="meeting-context-all-docs"
                  >
                    <Files
                      size={14}
                      weight={documentIds === null ? "fill" : "regular"}
                      className="shrink-0 text-ink-muted"
                    />
                    <span
                      className={cn(
                        "min-w-0 flex-1 truncate",
                        documentIds === null ? "text-ink" : "text-ink-muted",
                      )}
                    >
                      {t("documentsAll")}
                    </span>
                    {documentIds === null ? (
                      <Check size={12} weight="bold" className="shrink-0" />
                    ) : null}
                  </button>
                </li>
                {items.map((d) => {
                  const on = !!documentIds?.includes(d.id);
                  const off = d.aiRetrievalAllowed === false;
                  return (
                    <li key={d.id}>
                      <button
                        type="button"
                        className={cn(row, off && "opacity-60")}
                        disabled={off}
                        onClick={() => toggleDoc(d.id)}
                        aria-pressed={on}
                        title={off ? t("docNotForAi") : undefined}
                      >
                        <FileText
                          size={14}
                          className="shrink-0 text-ink-muted"
                        />
                        <span
                          className={cn(
                            "min-w-0 flex-1 truncate",
                            on ? "text-ink" : "text-ink-muted",
                          )}
                        >
                          {d.title || d.fileName}
                        </span>
                        {on ? (
                          <Check size={12} weight="bold" className="shrink-0" />
                        ) : null}
                      </button>
                    </li>
                  );
                })}
              </ul>
            ) : (
              <p className="px-2 py-1.5 text-[12px] text-ink-muted">
                {docs.isLoading ? "…" : t("documentsEmpty")}
              </p>
            )}
            {workspaceId ? (
              <button
                type="button"
                className={cn(row, "text-ink-muted hover:text-ink")}
                disabled={upload.isPending}
                onClick={() => fileInput.current?.click()}
                data-testid="meeting-context-upload"
              >
                {upload.isPending ? (
                  <CircleNotch size={14} className="shrink-0 animate-spin" />
                ) : (
                  <UploadSimple size={14} className="shrink-0" />
                )}
                <span>
                  {upload.isPending ? t("uploading") : t("documentsUpload")}
                </span>
              </button>
            ) : null}
          </div>
        </PopoverContent>
      </Popover>
    </>
  );
}
