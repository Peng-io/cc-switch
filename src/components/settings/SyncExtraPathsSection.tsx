import { useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { FolderPlus, Info, Loader2, Trash2 } from "lucide-react";
import { toast } from "@/lib/toast";
import { settingsApi } from "@/lib/api";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import type { SyncExtraPathEntry, SyncExtraRoot } from "@/types";

const MAX_SYNC_EXTRA_PATHS = 64;

const SYNC_EXTRA_ROOTS: { id: SyncExtraRoot; labelKey: string }[] = [
  { id: "claude", labelKey: "settings.syncExtraPaths.roots.claude" },
  { id: "agy_cli", labelKey: "settings.syncExtraPaths.roots.agyCli" },
  { id: "agy_config", labelKey: "settings.syncExtraPaths.roots.agyConfig" },
  { id: "codebuddy", labelKey: "settings.syncExtraPaths.roots.codebuddy" },
  { id: "qoder", labelKey: "settings.syncExtraPaths.roots.qoder" },
];

const WINDOWS_RESERVED_NAMES = new Set([
  "CON",
  "PRN",
  "AUX",
  "NUL",
  "COM1",
  "COM2",
  "COM3",
  "COM4",
  "COM5",
  "COM6",
  "COM7",
  "COM8",
  "COM9",
  "LPT1",
  "LPT2",
  "LPT3",
  "LPT4",
  "LPT5",
  "LPT6",
  "LPT7",
  "LPT8",
  "LPT9",
]);

function normalizeRelativePath(raw: string): string {
  return raw.trim().replace(/\\/g, "/").replace(/\/+$/, "");
}

function isNested(a: string, b: string): boolean {
  return a.startsWith(`${b}/`) || b.startsWith(`${a}/`);
}

function validateNewEntry(
  root: SyncExtraRoot,
  rawPath: string,
  existing: SyncExtraPathEntry[],
): { normalized?: string; errorKey?: string } {
  if (existing.length >= MAX_SYNC_EXTRA_PATHS) {
    return { errorKey: "settings.syncExtraPaths.errors.tooMany" };
  }

  const trimmed = rawPath.trim();
  if (!trimmed) {
    return { errorKey: "settings.syncExtraPaths.errors.empty" };
  }

  for (let i = 0; i < trimmed.length; i += 1) {
    const code = trimmed.charCodeAt(i);
    if (code < 32 || code === 127) {
      return { errorKey: "settings.syncExtraPaths.errors.invalidChar" };
    }
  }

  const unified = trimmed.replace(/\\/g, "/");
  if (
    unified.startsWith("/") ||
    unified.startsWith("~") ||
    /^[a-zA-Z]:/.test(unified)
  ) {
    return { errorKey: "settings.syncExtraPaths.errors.mustBeRelative" };
  }

  const normalized = normalizeRelativePath(trimmed);
  if (!normalized) {
    return { errorKey: "settings.syncExtraPaths.errors.empty" };
  }

  for (const segment of normalized.split("/")) {
    if (!segment) {
      return { errorKey: "settings.syncExtraPaths.errors.emptySegment" };
    }
    if (segment === "." || segment === "..") {
      return { errorKey: "settings.syncExtraPaths.errors.traversal" };
    }
    if (segment.endsWith(" ") || segment.endsWith(".")) {
      return { errorKey: "settings.syncExtraPaths.errors.trailingDotOrSpace" };
    }
    if (/[<>:"|?*]/.test(segment)) {
      return { errorKey: "settings.syncExtraPaths.errors.invalidChar" };
    }
    const stem = segment.split(".")[0]?.toUpperCase() ?? "";
    if (WINDOWS_RESERVED_NAMES.has(stem)) {
      return { errorKey: "settings.syncExtraPaths.errors.reservedName" };
    }
  }

  const lower = normalized.toLowerCase();
  for (const item of existing) {
    if (item.root !== root) continue;
    const prevLower = item.path.toLowerCase();
    if (prevLower === lower) {
      return { errorKey: "settings.syncExtraPaths.errors.duplicate" };
    }
    if (isNested(prevLower, lower)) {
      return { errorKey: "settings.syncExtraPaths.errors.nested" };
    }
  }

  return { normalized };
}

export function SyncExtraPathsSection() {
  const { t } = useTranslation();
  const queryClient = useQueryClient();

  const [selectedRoot, setSelectedRoot] = useState<SyncExtraRoot>("claude");
  const [inputPath, setInputPath] = useState("");
  const [inputError, setInputError] = useState<string | null>(null);

  const { data: paths = [], isLoading } = useQuery({
    queryKey: ["syncExtraPaths"],
    queryFn: () => settingsApi.getSyncExtraPaths(),
  });

  const { data: roots = [] } = useQuery({
    queryKey: ["syncExtraRoots"],
    queryFn: () => settingsApi.getSyncExtraRoots(),
  });

  const rootDirMap = useMemo(() => {
    const map = new Map<SyncExtraRoot, string>();
    for (const item of roots) {
      map.set(item.id, item.resolvedDir);
    }
    return map;
  }, [roots]);

  const rootLabelMap = useMemo(() => {
    const map = new Map<SyncExtraRoot, string>();
    for (const item of SYNC_EXTRA_ROOTS) {
      map.set(item.id, t(item.labelKey));
    }
    return map;
  }, [t]);

  const saveMutation = useMutation({
    mutationFn: (nextPaths: SyncExtraPathEntry[]) =>
      settingsApi.setSyncExtraPaths(nextPaths),
    onSuccess: (saved) => {
      queryClient.setQueryData(["syncExtraPaths"], saved);
    },
    onError: (error) => {
      toast.error(
        t("settings.syncExtraPaths.saveFailed", {
          error: (error as Error)?.message ?? String(error),
        }),
      );
    },
  });

  const handleAdd = async () => {
    const validation = validateNewEntry(selectedRoot, inputPath, paths);
    if (validation.errorKey || !validation.normalized) {
      setInputError(
        t(validation.errorKey ?? "settings.syncExtraPaths.errors.empty", {
          max: MAX_SYNC_EXTRA_PATHS,
        }),
      );
      return;
    }

    setInputError(null);
    const next: SyncExtraPathEntry[] = [
      ...paths,
      { root: selectedRoot, path: validation.normalized, enabled: true },
    ];
    try {
      await saveMutation.mutateAsync(next);
      setInputPath("");
      toast.success(t("settings.syncExtraPaths.saved"));
    } catch {
      // onError already displays toast
    }
  };

  const handleToggle = async (index: number, enabled: boolean) => {
    const next = paths.map((entry, idx) =>
      idx === index ? { ...entry, enabled } : entry,
    );
    try {
      await saveMutation.mutateAsync(next);
    } catch {
      // onError already displays toast
    }
  };

  const handleRemove = async (index: number) => {
    const next = paths.filter((_, idx) => idx !== index);
    try {
      await saveMutation.mutateAsync(next);
      toast.success(t("settings.syncExtraPaths.saved"));
    } catch {
      // onError already displays toast
    }
  };

  const selectedResolvedDir = rootDirMap.get(selectedRoot);

  return (
    <div className="space-y-4">
      <div className="space-y-2">
        <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
          <div className="sm:w-52 shrink-0">
            <Select
              value={selectedRoot}
              onValueChange={(value) => {
                setSelectedRoot(value as SyncExtraRoot);
                setInputError(null);
              }}
              disabled={saveMutation.isPending}
            >
              <SelectTrigger
                className="text-xs"
                aria-label={t("settings.syncExtraPaths.rootLabel")}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SYNC_EXTRA_ROOTS.map((item) => (
                  <SelectItem key={item.id} value={item.id}>
                    {t(item.labelKey)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <Input
            value={inputPath}
            onChange={(e) => {
              setInputPath(e.target.value);
              if (inputError) setInputError(null);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !saveMutation.isPending) {
                e.preventDefault();
                void handleAdd();
              }
            }}
            placeholder={t("settings.syncExtraPaths.pathPlaceholder")}
            className="text-xs flex-1 font-mono"
            disabled={saveMutation.isPending}
          />
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleAdd()}
            disabled={saveMutation.isPending}
            className="shrink-0"
          >
            {saveMutation.isPending ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin mr-1.5" />
            ) : (
              <FolderPlus className="h-3.5 w-3.5 mr-1.5" />
            )}
            {t("settings.syncExtraPaths.add")}
          </Button>
        </div>

        {selectedResolvedDir && (
          <p className="text-xs text-fg-2 break-all">
            {t("settings.syncExtraPaths.resolvedRoot", {
              dir: selectedResolvedDir,
            })}
          </p>
        )}

        {inputError && (
          <p className="text-xs text-destructive" role="alert">
            {inputError}
          </p>
        )}
      </div>

      {isLoading ? (
        <div className="flex items-center justify-center py-4">
          <Loader2 className="h-4 w-4 animate-spin text-fg-2" />
        </div>
      ) : paths.length === 0 ? (
        <div className="rounded-lg border border-dashed border-border px-4 py-5 text-center text-xs text-fg-2">
          {t("settings.syncExtraPaths.empty")}
        </div>
      ) : (
        <ul className="divide-y divide-border rounded-lg border border-border bg-subtle">
          {paths.map((item, idx) => (
            <li
              key={`${item.root}:${item.path}`}
              className="flex items-center justify-between gap-3 px-3 py-2.5"
            >
              <div className="flex min-w-0 flex-1 items-center gap-2">
                <span className="shrink-0 rounded bg-surface px-2 py-0.5 text-[11px] font-medium text-fg-1 border border-border">
                  {rootLabelMap.get(item.root) ?? item.root}
                </span>
                <code className="truncate text-xs text-fg-1">{item.path}</code>
              </div>
              <div className="flex shrink-0 items-center gap-2">
                <Switch
                  checked={item.enabled}
                  onCheckedChange={(checked) => void handleToggle(idx, checked)}
                  disabled={saveMutation.isPending}
                  aria-label={t("settings.syncExtraPaths.toggleItem", {
                    path: item.path,
                  })}
                />
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  className="h-7 w-7 text-fg-2 hover:text-destructive"
                  onClick={() => void handleRemove(idx)}
                  disabled={saveMutation.isPending}
                  aria-label={t("settings.syncExtraPaths.removeItem", {
                    path: item.path,
                  })}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </Button>
              </div>
            </li>
          ))}
        </ul>
      )}

      <div className="flex items-start gap-2 text-xs text-fg-2">
        <Info className="h-3.5 w-3.5 shrink-0 mt-0.5" />
        <p>{t("settings.syncExtraPaths.hint")}</p>
      </div>
    </div>
  );
}
