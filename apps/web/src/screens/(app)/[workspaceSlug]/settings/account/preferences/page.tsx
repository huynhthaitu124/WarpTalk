"use client";

import { useCallback, useEffect, useRef } from "react";
import { useForm } from "react-hook-form";
import { zodResolver } from "@hookform/resolvers/zod";
import { z } from "zod";
import { toast } from "sonner";
import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { Spinner } from "@phosphor-icons/react";
import { useTranslations } from "next-intl";

import { useTheme } from "next-themes";

import { languagesInScope } from "@/lib/language/languages";
import { authService } from "@/services/auth.service";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { LanguageLabel } from "@/components/language/language-label";
import { Switch } from "@/components/ui/switch";
import type { UpdateUserSettingsRequest } from "@/types/auth";
import { useAutoSaveQueue } from "@/hooks/use-auto-save";
import { AutoSaveStatusBadge } from "@/components/features/settings/auto-save-status-badge";
import { AudioBridgePanel } from "@/components/desktop/audio-bridge-panel";
import { ProjectFoldersPanel } from "@/components/desktop/project-folders-panel";
import { parseIntegerInRange } from "@/lib/workspace/settings-validation";

const preferencesSchema = z.object({
  defaultSpeakLanguage: z.string().min(1, "Required"),
  defaultListenLanguage: z.string().min(1, "Required"),
  voiceCloneEnabled: z.boolean(),
  micNoiseSuppression: z.boolean(),
  defaultTranslationRoomType: z.string().min(1, "Required"),
  autoRecordTranslationRooms: z.boolean(),
  autoGenerateSummary: z.boolean(),
  defaultMaxParticipants: z.number().int("Must be a whole number").min(1, "At least 1 participant").max(500, "Max 500"),
  theme: z.string().min(1, "Required"),
});

type PreferencesFormData = z.infer<typeof preferencesSchema>;

// Default speak/listen language — meeting languages, so they come from the registry.
const languages = languagesInScope("meeting").map((language) => ({
  code: language.code,
  label: language.name,
}));

export default function PersonalPreferencesPage() {
  const t = useTranslations("settingsPreferences");
  const queryClient = useQueryClient();
  const { setTheme } = useTheme();
  const initializedRef = useRef(false);
  const lastQueuedValuesRef = useRef<Record<string, string>>({});

  // Load preferences from Auth Service API
  const { data: settingsData, isLoading, error, refetch } = useQuery({
    queryKey: ["personal-settings"],
    queryFn: async () => {
      const res = await authService.getSettings();
      return res.data;
    },
  });

  // Save mutation
  const updateSettingsMutation = useMutation({
    mutationFn: async (data: Partial<UpdateUserSettingsRequest>) => {
      const res = await authService.updateSettings(data);
      return res.data;
    },
    onSuccess: (data) => {
      queryClient.setQueryData(["personal-settings"], data);
    },
  });

  const {
    register,
    setValue,
    watch,
    reset,
    formState: { isSubmitting, errors },
  } = useForm<PreferencesFormData>({
    resolver: zodResolver(preferencesSchema),
  });

  const watchAll = watch();

  const savePreference = useCallback(
    (patch: Partial<UpdateUserSettingsRequest>) => updateSettingsMutation.mutateAsync(patch),
    [updateSettingsMutation],
  );
  const autoSave = useAutoSaveQueue<Partial<UpdateUserSettingsRequest>>({
    save: savePreference,
    onError: () => toast.error(t("toasts.saveFailed")),
  });

  useEffect(() => {
    if (settingsData && !initializedRef.current) {
      const initialValues: PreferencesFormData = {
        defaultSpeakLanguage: settingsData.defaultSpeakLanguage || "en",
        defaultListenLanguage: settingsData.defaultListenLanguage || "en",
        // Off, not on, when the server did not say. This is biometric processing, and a
        // fallback that shows a switch ON while the stored value is OFF tells the user their
        // voice is being cloned when it is not (WT-401). AuthService's own default is false.
        voiceCloneEnabled: settingsData.voiceCloneEnabled ?? false,
        micNoiseSuppression: settingsData.micNoiseSuppression ?? true,
        defaultTranslationRoomType: settingsData.defaultTranslationRoomType || "instant",
        autoRecordTranslationRooms: settingsData.autoRecordTranslationRooms ?? false,
        autoGenerateSummary: settingsData.autoGenerateSummary ?? false,
        defaultMaxParticipants: settingsData.defaultMaxParticipants ?? 10,
        theme: settingsData.theme || "system",
      };
      reset(initialValues);
      lastQueuedValuesRef.current = Object.fromEntries(
        Object.entries(initialValues).map(([key, value]) => [key, JSON.stringify(value)]),
      );
      initializedRef.current = true;
    }
  }, [settingsData, reset]);

  if (isLoading) {
    return (
      <div className="flex h-[80vh] items-center justify-center">
        <Spinner className="h-8 w-8 animate-spin text-primary" />
      </div>
    );
  }

  if (error) {
    return (
      <div className="flex h-[80vh] items-center justify-center text-center text-ink">
        <div className="max-w-md border border-hairline bg-surface-1 p-6 rounded-lg shadow-sm flex flex-col items-center gap-3">
          <p className="text-sm font-semibold text-destructive">{t("error.message")}</p>
          <p className="text-xs text-ink-muted">{t("error.hint")}</p>
          <button
            type="button"
            onClick={() => refetch()}
            className="mt-2 px-4 py-1.5 text-xs font-medium text-white bg-primary hover:bg-primary/90 rounded-md transition-colors cursor-pointer"
          >
            {t("error.retry")}
          </button>
        </div>
      </div>
    );
  }

  const queuePreference = <K extends keyof PreferencesFormData>(field: K, value: PreferencesFormData[K]) => {
    setValue(field as never, value as never, { shouldDirty: true, shouldValidate: true });
    const serializedValue = JSON.stringify(value);
    if (lastQueuedValuesRef.current[String(field)] === serializedValue) return;
    lastQueuedValuesRef.current[String(field)] = serializedValue;
    autoSave.enqueue({ [field]: value } as Partial<UpdateUserSettingsRequest>);
  };

  const commitNumericField = (field: "defaultMaxParticipants", rawValue: string) => {
    const limits = [1, 500];
    const parsedInput = parseIntegerInRange(rawValue, limits[0], limits[1]);
    const value = parsedInput.value;
    setValue(field, value, { shouldDirty: true, shouldValidate: true });
    if (!parsedInput.ok) return;
    queuePreference(field, value);
  };

  return (
    <div className="w-full max-w-2xl mx-auto py-8 px-4 flex flex-col gap-8 text-ink">
      
      {/* Header */}
      <div className="flex items-start justify-between gap-4">
        <div className="flex flex-col gap-1">
          <h1 className="text-xl font-bold tracking-tight text-ink">{t("header.title")}</h1>
          <p className="text-xs text-ink-muted">{t("header.subtitle")}</p>
        </div>
        <AutoSaveStatusBadge
          status={autoSave.status}
          invalid={Object.keys(errors).length > 0}
          onRetry={Object.keys(errors).length === 0 ? autoSave.retry : undefined}
        />
      </div>

      <div className="flex flex-col gap-8">
        
        {/* Section 1: Translation & Languages */}
        <div className="flex flex-col gap-3">
          <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-subtle">
            {t("sections.translationLanguages")}
          </div>
          <div className="border border-hairline bg-surface-1 rounded-lg overflow-hidden divide-y divide-hairline">
            
            {/* Speak Lang */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.speakLanguage.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.speakLanguage.hint")}</span>
              </div>
              <Select
                value={watchAll.defaultSpeakLanguage}
                onValueChange={(val) => queuePreference("defaultSpeakLanguage", val || "")}
              >
                <SelectTrigger className="h-8 text-xs bg-surface-2 border-hairline w-[160px] md:w-[180px] cursor-pointer">
                  <SelectValue>
                    {(value) =>
                      value ? <LanguageLabel value={String(value)} /> : t("fields.speakLanguage.placeholder")
                    }
                  </SelectValue>
                </SelectTrigger>
                <SelectContent>
                  {languages.map((l) => (
                    <SelectItem key={l.code} value={l.code} className="text-xs cursor-pointer">
                      <LanguageLabel value={l.code} />
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>

            {/* Listen Lang */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.listenLanguage.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.listenLanguage.hint")}</span>
              </div>
              <Select
                value={watchAll.defaultListenLanguage}
                onValueChange={(val) => queuePreference("defaultListenLanguage", val || "")}
              >
                <SelectTrigger className="h-8 text-xs bg-surface-2 border-hairline w-[160px] md:w-[180px] cursor-pointer">
                  <SelectValue>
                    {(value) =>
                      value ? <LanguageLabel value={String(value)} /> : t("fields.listenLanguage.placeholder")
                    }
                  </SelectValue>
                </SelectTrigger>
                <SelectContent>
                  {languages.map((l) => (
                    <SelectItem key={l.code} value={l.code} className="text-xs cursor-pointer">
                      <LanguageLabel value={l.code} />
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>

          </div>
        </div>

        {/* Section 2: Audio Preferences */}
        <div className="flex flex-col gap-3">
          <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-subtle">
            {t("sections.audioSuppression")}
          </div>
          <div className="border border-hairline bg-surface-1 rounded-lg overflow-hidden divide-y divide-hairline">
            
            {/* Voice Clone */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.voiceClone.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.voiceClone.hint")}</span>
              </div>
              <Switch
                checked={watchAll.voiceCloneEnabled}
                onCheckedChange={(val) => queuePreference("voiceCloneEnabled", val)}
                disabled={isSubmitting}
              />
            </div>

            {/* Noise Suppression */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.noiseSuppression.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.noiseSuppression.hint")}</span>
              </div>
              <Switch
                checked={watchAll.micNoiseSuppression}
                onCheckedChange={(val) => queuePreference("micNoiseSuppression", val)}
                disabled={isSubmitting}
              />
            </div>

          </div>
        </div>

        {/*
          Section 2b: the desktop audio bridge.

          Renders nothing in a browser — including its own heading, which is why the label is a
          prop rather than markup here. Placed under Audio because that is where someone goes
          looking when a meeting has no sound, but kept out of the form above deliberately: every
          setting there is a server-persisted account preference, whereas this describes drivers
          installed on THIS machine and belongs to no account at all.
        */}
        <AudioBridgePanel label={t("audioBridge.label")} />
        <ProjectFoldersPanel />

        {/* Section 3: Meeting Defaults */}
        <div className="flex flex-col gap-3">
          <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-subtle">
            {t("sections.meetingPresets")}
          </div>
          <div className="border border-hairline bg-surface-1 rounded-lg overflow-hidden divide-y divide-hairline">
            
            {/* Room Type */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.roomType.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.roomType.hint")}</span>
              </div>
              <Select
                value={watchAll.defaultTranslationRoomType}
                onValueChange={(val) => queuePreference("defaultTranslationRoomType", val || "")}
              >
                <SelectTrigger className="h-8 text-xs bg-surface-2 border-hairline w-[160px] md:w-[180px] cursor-pointer">
                  <SelectValue placeholder={t("fields.roomType.placeholder")} />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="instant" className="text-xs cursor-pointer">{t("fields.roomType.instant")}</SelectItem>
                  <SelectItem value="scheduled" className="text-xs cursor-pointer">{t("fields.roomType.scheduled")}</SelectItem>
                </SelectContent>
              </Select>
            </div>

            {/* Auto Record */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.autoRecord.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.autoRecord.hint")}</span>
              </div>
              <Switch
                checked={watchAll.autoRecordTranslationRooms}
                onCheckedChange={(val) => queuePreference("autoRecordTranslationRooms", val)}
                disabled={isSubmitting}
              />
            </div>

            {/* Auto Summary */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.autoSummary.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.autoSummary.hint")}</span>
              </div>
              <Switch
                checked={watchAll.autoGenerateSummary}
                onCheckedChange={(val) => queuePreference("autoGenerateSummary", val)}
                disabled={isSubmitting}
              />
            </div>

            {/* Max Participants */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.maxParticipants.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.maxParticipants.hint")}</span>
              </div>
              <Input
                type="number"
                min={1}
                max={500}
                className="h-8 border-hairline focus:ring-1 focus:ring-primary text-xs bg-surface-2/40 w-[80px] text-right"
                {...register("defaultMaxParticipants", { valueAsNumber: true })}
                onBlur={(event) => commitNumericField("defaultMaxParticipants", event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter") {
                    event.preventDefault();
                    commitNumericField("defaultMaxParticipants", event.currentTarget.value);
                    event.currentTarget.blur();
                  }
                }}
                disabled={isSubmitting}
              />
              {errors.defaultMaxParticipants?.message && (
                <span className="text-[11px] text-destructive">{errors.defaultMaxParticipants.message}</span>
              )}
            </div>

          </div>
        </div>

        {/* Section 4: Appearance & Theme */}
        <div className="flex flex-col gap-3">
          <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-subtle">
            {t("sections.appearanceTheme")}
          </div>
          <div className="border border-hairline bg-surface-1 rounded-lg overflow-hidden divide-y divide-hairline">
            
            {/* Theme */}
            <div className="py-3.5 px-4 flex items-center justify-between gap-4">
              <div className="flex flex-col gap-0.5">
                <span className="text-xs font-semibold text-ink">{t("fields.theme.label")}</span>
                <span className="text-[11px] text-ink-muted">{t("fields.theme.hint")}</span>
              </div>
              <Select
                value={watchAll.theme}
                onValueChange={(val) => {
                  if (val) {
                    setTheme(val);
                    queuePreference("theme", val);
                  }
                }}
              >
                <SelectTrigger className="h-8 text-xs bg-surface-2 border-hairline w-[160px] md:w-[180px] cursor-pointer">
                  <SelectValue placeholder={t("fields.theme.placeholder")} />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="light" className="text-xs cursor-pointer">{t("fields.theme.light")}</SelectItem>
                  <SelectItem value="dark" className="text-xs cursor-pointer">{t("fields.theme.dark")}</SelectItem>
                  <SelectItem value="system" className="text-xs cursor-pointer">{t("fields.theme.system")}</SelectItem>
                </SelectContent>
              </Select>
            </div>

          </div>
        </div>

      </div>
    </div>
  );
}
