import { useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ChevronDown,
  FolderOpen,
  FolderPlus,
  Info,
  Loader2,
  SlidersHorizontal,
  Trash2,
} from "lucide-react";
import { toast } from "@/lib/toast";
import { settingsApi, type AppId } from "@/lib/api";
import { AppGlyph, type AppGlyphBadge } from "@/components/shell/AppGlyph";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { SyncExtraPathPickerDialog } from "./SyncExtraPathPickerDialog";
import { SyncExtraJsonFieldsDialog } from "./SyncExtraJsonFieldsDialog";
import { cn } from "@/lib/utils";
import type {
  SyncExtraJsonFilter,
  SyncExtraPathEntry,
  SyncExtraRoot,
} from "@/types";

const MAX_SYNC_EXTRA_PATHS = 128;

interface SyncExtraRootOption {
  id: SyncExtraRoot;
  app: AppId;
  labelKey: string;
  badge?: AppGlyphBadge;
}

export const SYNC_EXTRA_ROOTS = [
  {
    id: "claude",
    app: "claude",
    labelKey: "settings.syncExtraPaths.roots.claude",
  },
  {
    id: "claude_desktop",
    app: "claude-desktop",
    labelKey: "settings.syncExtraPaths.roots.claudeDesktop",
  },
  {
    id: "codex",
    app: "codex",
    labelKey: "settings.syncExtraPaths.roots.codex",
  },
  {
    id: "gemini",
    app: "gemini",
    labelKey: "settings.syncExtraPaths.roots.gemini",
  },
  {
    id: "grokbuild",
    app: "grokbuild",
    labelKey: "settings.syncExtraPaths.roots.grokbuild",
  },
  {
    id: "grokbuild_desktop",
    app: "grokbuild",
    badge: "desktop",
    labelKey: "settings.syncExtraPaths.roots.grokbuildDesktop",
  },
  {
    id: "opencode",
    app: "opencode",
    labelKey: "settings.syncExtraPaths.roots.opencode",
  },
  {
    id: "openclaw",
    app: "openclaw",
    labelKey: "settings.syncExtraPaths.roots.openclaw",
  },
  {
    id: "hermes",
    app: "hermes",
    labelKey: "settings.syncExtraPaths.roots.hermes",
  },
  {
    id: "pi",
    app: "pi",
    labelKey: "settings.syncExtraPaths.roots.pi",
  },
  {
    id: "mcode",
    app: "mcode",
    labelKey: "settings.syncExtraPaths.roots.mcode",
  },
  {
    id: "kimi",
    app: "kimi",
    labelKey: "settings.syncExtraPaths.roots.kimi",
  },
  {
    id: "dsh",
    app: "dsh",
    labelKey: "settings.syncExtraPaths.roots.dsh",
  },
  {
    id: "agy_cli",
    app: "agy",
    badge: "terminal",
    labelKey: "settings.syncExtraPaths.roots.agyCli",
  },
  {
    id: "agy_config",
    app: "agy",
    labelKey: "settings.syncExtraPaths.roots.agyConfig",
  },
  {
    id: "agy_desktop",
    app: "agy",
    badge: "desktop",
    labelKey: "settings.syncExtraPaths.roots.agyDesktop",
  },
  {
    id: "omp",
    app: "omp",
    labelKey: "settings.syncExtraPaths.roots.omp",
  },
  {
    id: "copilot",
    app: "copilot",
    labelKey: "settings.syncExtraPaths.roots.copilot",
  },
  {
    id: "workbuddy",
    app: "workbuddy",
    labelKey: "settings.syncExtraPaths.roots.workbuddy",
  },
  {
    id: "workbuddy_ai",
    app: "workbuddy",
    labelKey: "settings.syncExtraPaths.roots.workbuddyAi",
  },
  {
    id: "codebuddy",
    app: "codebuddy",
    labelKey: "settings.syncExtraPaths.roots.codebuddy",
  },
  {
    id: "zcode",
    app: "zcode",
    labelKey: "settings.syncExtraPaths.roots.zcode",
  },
  {
    id: "qoder",
    app: "qoder",
    labelKey: "settings.syncExtraPaths.roots.qoder",
  },
  {
    id: "qoder_cn",
    app: "qoder",
    labelKey: "settings.syncExtraPaths.roots.qoderCn",
  },
  {
    id: "stepcode",
    app: "stepcode",
    labelKey: "settings.syncExtraPaths.roots.stepcode",
  },
] as const satisfies readonly SyncExtraRootOption[];

// 编译期保证全部 AppId 与全部 SyncExtraRoot 均已覆盖。
type _AssertAllAppsCovered =
  Exclude<AppId, (typeof SYNC_EXTRA_ROOTS)[number]["app"]> extends never
    ? true
    : never;
type _AssertAllRootsCovered =
  Exclude<SyncExtraRoot, (typeof SYNC_EXTRA_ROOTS)[number]["id"]> extends never
    ? true
    : never;
const _ALL_SYNC_EXTRA_APPS_COVERED: _AssertAllAppsCovered = true;
const _ALL_SYNC_EXTRA_ROOTS_COVERED: _AssertAllRootsCovered = true;
void _ALL_SYNC_EXTRA_APPS_COVERED;
void _ALL_SYNC_EXTRA_ROOTS_COVERED;

const SYNC_EXTRA_ROOT_MAP = new Map<SyncExtraRoot, SyncExtraRootOption>(
  SYNC_EXTRA_ROOTS.map((item) => [item.id, item]),
);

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

function isFilterableConfigPath(path: string): boolean {
  const normalized = path.replace(/\\/g, "/");
  const fileName = normalized.split("/").pop()?.toLowerCase() ?? "";
  if (!fileName) return false;
  if (
    fileName === ".env" ||
    fileName.startsWith(".env.") ||
    fileName.endsWith(".env")
  ) {
    return true;
  }
  const lastDot = fileName.lastIndexOf(".");
  if (lastDot <= 0) {
    return false;
  }
  const ext = fileName.slice(lastDot + 1);
  return (
    ext === "json" ||
    ext === "jsonc" ||
    ext === "json5" ||
    ext === "toml" ||
    ext === "yaml" ||
    ext === "yml"
  );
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
  const [pickerOpen, setPickerOpen] = useState(false);
  const [filterTargetKey, setFilterTargetKey] = useState<string | null>(null);

  const {
    data: paths = [],
    isLoading,
    isError,
    error: loadError,
    refetch,
  } = useQuery({
    queryKey: ["syncExtraPaths"],
    queryFn: () => settingsApi.getSyncExtraPaths(),
  });

  const { data: roots = [] } = useQuery({
    queryKey: ["syncExtraRoots"],
    queryFn: () => settingsApi.getSyncExtraRoots(),
  });

  const { data: disabledPathsMap = {}, isLoading: isLoadingDisabled } =
    useQuery({
      queryKey: ["disabledSyncExtraPaths"],
      queryFn: () =>
        typeof settingsApi.getDisabledSyncExtraPaths === "function"
          ? settingsApi.getDisabledSyncExtraPaths()
          : Promise.resolve({} as Record<string, string[]>),
    });

  const disabledKeySet = useMemo(() => {
    const set = new Set<string>();
    for (const [rootId, list] of Object.entries(disabledPathsMap)) {
      if (!Array.isArray(list)) continue;
      for (const relPath of list) {
        if (typeof relPath === "string") {
          set.add(`${rootId}:${relPath.toLowerCase()}`);
        }
      }
    }
    return set;
  }, [disabledPathsMap]);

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

  const rootCountsMap = useMemo(() => {
    const map = new Map<SyncExtraRoot, { enabled: number; total: number }>();
    for (const entry of paths) {
      const current = map.get(entry.root) ?? { enabled: 0, total: 0 };
      current.total += 1;
      if (entry.enabled) {
        current.enabled += 1;
      }
      map.set(entry.root, current);
    }
    return map;
  }, [paths]);

  const visiblePaths = useMemo(
    () => paths.filter((entry) => entry.root === selectedRoot),
    [paths, selectedRoot],
  );

  const saveMutation = useMutation({
    mutationFn: (nextPaths: SyncExtraPathEntry[]) =>
      settingsApi.setSyncExtraPaths(nextPaths),
    onSuccess: (saved) => {
      queryClient.setQueryData(["syncExtraPaths"], saved);
      if (typeof settingsApi.getDisabledSyncExtraPaths === "function") {
        void queryClient.invalidateQueries({
          queryKey: ["disabledSyncExtraPaths"],
        });
      }
    },
    onError: (error) => {
      toast.error(
        t("settings.syncExtraPaths.saveFailed", {
          error: (error as Error)?.message ?? String(error),
        }),
      );
    },
  });

  const localActiveMutation = useMutation({
    mutationFn: ({
      root,
      path,
      active,
    }: {
      root: SyncExtraRoot;
      path: string;
      active: boolean;
    }) => settingsApi.setSyncExtraPathLocalActive(root, path, active),
    onSuccess: (updatedMap, variables) => {
      queryClient.setQueryData(["disabledSyncExtraPaths"], updatedMap);
      void queryClient.invalidateQueries({
        queryKey: ["syncExtraJsonFields", variables.root, variables.path],
      });
    },
    onError: (error) => {
      toast.error(
        t("settings.syncExtraPaths.toggleLocalActiveFailed", {
          error: (error as Error)?.message ?? String(error),
        }),
      );
    },
  });

  const isMutating = saveMutation.isPending || localActiveMutation.isPending;
  const canMutate = !isLoading && !isLoadingDisabled && !isError && !isMutating;

  const handleAdd = async () => {
    if (!canMutate) return;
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

  const handleAddBatch = async (relativePaths: string[]) => {
    if (isLoading || isError) {
      throw new Error(
        t("settings.syncExtraPaths.loadFailed", {
          error: (loadError as Error)?.message ?? String(loadError ?? ""),
        }),
      );
    }
    const next: SyncExtraPathEntry[] = [...paths];
    for (const rawPath of relativePaths) {
      const validation = validateNewEntry(selectedRoot, rawPath, next);
      if (validation.errorKey || !validation.normalized) {
        throw new Error(
          t(validation.errorKey ?? "settings.syncExtraPaths.errors.empty", {
            max: MAX_SYNC_EXTRA_PATHS,
          }),
        );
      }
      next.push({
        root: selectedRoot,
        path: validation.normalized,
        enabled: true,
      });
    }

    await saveMutation.mutateAsync(next);
    toast.success(t("settings.syncExtraPaths.saved"));
  };

  const handleToggle = async (target: SyncExtraPathEntry, enabled: boolean) => {
    if (!canMutate) return;
    const next = paths.map((entry) =>
      entry.root === target.root && entry.path === target.path
        ? { ...entry, enabled }
        : entry,
    );
    try {
      await saveMutation.mutateAsync(next);
    } catch {
      // onError already displays toast
    }
  };

  const handleToggleLocalActive = async (
    target: SyncExtraPathEntry,
    active: boolean,
  ) => {
    if (!canMutate) return;
    try {
      await localActiveMutation.mutateAsync({
        root: target.root,
        path: target.path,
        active,
      });
    } catch {
      // onError already displays toast
    }
  };

  const handleRemove = async (target: SyncExtraPathEntry) => {
    if (!canMutate) return;
    const next = paths.filter(
      (entry) => !(entry.root === target.root && entry.path === target.path),
    );
    try {
      await saveMutation.mutateAsync(next);
      toast.success(t("settings.syncExtraPaths.saved"));
    } catch {
      // onError already displays toast
    }
  };

  const handleSaveJsonFilter = async (
    target: SyncExtraPathEntry,
    nextFilter: SyncExtraJsonFilter | undefined,
  ) => {
    const next = paths.map((entry) => {
      if (entry.root !== target.root || entry.path !== target.path) {
        return entry;
      }
      if (!nextFilter) {
        const { jsonFilter: _removed, ...rest } = entry;
        return rest;
      }
      return { ...entry, jsonFilter: nextFilter };
    });
    await saveMutation.mutateAsync(next);
    toast.success(t("settings.syncExtraPaths.saved"));
  };

  const selectedResolvedDir = rootDirMap.get(selectedRoot);
  const selectedRootMeta =
    SYNC_EXTRA_ROOT_MAP.get(selectedRoot) ?? SYNC_EXTRA_ROOTS[0];
  const selectedRootLabel =
    rootLabelMap.get(selectedRoot) ?? t(selectedRootMeta.labelKey);

  const filterTargetEntry = useMemo(
    () =>
      filterTargetKey
        ? (paths.find(
            (entry) => `${entry.root}:${entry.path}` === filterTargetKey,
          ) ?? null)
        : null,
    [filterTargetKey, paths],
  );
  const filterTargetRootMeta = filterTargetEntry
    ? (SYNC_EXTRA_ROOT_MAP.get(filterTargetEntry.root) ?? SYNC_EXTRA_ROOTS[0])
    : selectedRootMeta;
  const filterTargetRootLabel = filterTargetEntry
    ? (rootLabelMap.get(filterTargetEntry.root) ?? filterTargetEntry.root)
    : selectedRootLabel;

  return (
    <div className="space-y-4">
      <div className="space-y-2">
        <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
          <div className="sm:w-64 shrink-0">
            <Select
              value={selectedRoot}
              onValueChange={(value) => {
                setSelectedRoot(value as SyncExtraRoot);
                setInputError(null);
              }}
              disabled={saveMutation.isPending}
            >
              <SelectTrigger
                className="text-xs gap-1.5 [&>span]:flex [&>span]:min-w-0 [&>span]:flex-1 [&>span]:items-center [&>span]:overflow-visible [&>svg]:shrink-0"
                aria-label={t("settings.syncExtraPaths.rootLabel")}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SYNC_EXTRA_ROOTS.map((item) => {
                  const counts = rootCountsMap.get(item.id);
                  const countText =
                    counts && counts.total > 0
                      ? counts.enabled === counts.total
                        ? String(counts.enabled)
                        : `${counts.enabled}/${counts.total}`
                      : null;
                  return (
                    <SelectItem
                      key={item.id}
                      value={item.id}
                      className="[&>span:last-child]:flex [&>span:last-child]:min-w-0 [&>span:last-child]:flex-1 [&>span:last-child]:items-center"
                    >
                      <span className="flex w-full min-w-0 items-center justify-between gap-2">
                        <span className="inline-flex min-w-0 flex-1 items-center gap-2">
                          <AppGlyph
                            app={item.app}
                            size={14}
                            badge={"badge" in item ? item.badge : undefined}
                            badgeClassName="bg-popover"
                          />
                          <span className="truncate">{t(item.labelKey)}</span>
                        </span>
                        {countText && (
                          <span
                            data-testid={`sync-extra-root-count-${item.id}`}
                            className={cn(
                              "inline-flex min-w-[18px] shrink-0 items-center justify-center rounded-full border px-1.5 py-0.5 text-[10px] font-medium leading-none tabular-nums",
                              counts && counts.enabled > 0
                                ? "border-primary/30 bg-primary/10 text-primary"
                                : "border-border bg-subtle text-fg-2",
                            )}
                          >
                            {countText}
                          </span>
                        )}
                      </span>
                    </SelectItem>
                  );
                })}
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
              if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) {
                return;
              }
              if (e.key === "Enter" && canMutate) {
                e.preventDefault();
                void handleAdd();
              }
            }}
            placeholder={t("settings.syncExtraPaths.pathPlaceholder")}
            className="text-xs flex-1 font-mono"
            disabled={!canMutate}
          />
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => {
              setInputError(null);
              setPickerOpen(true);
            }}
            disabled={!canMutate || selectedResolvedDir === ""}
            className="shrink-0"
          >
            <FolderOpen className="h-3.5 w-3.5 mr-1.5" />
            {t("settings.syncExtraPaths.browse")}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleAdd()}
            disabled={!canMutate}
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
      ) : isError ? (
        <div
          role="alert"
          className="flex flex-col items-center justify-center gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-4 py-5 text-center text-xs text-destructive"
        >
          <div className="flex items-center gap-1.5">
            <AlertCircle className="h-4 w-4 shrink-0" />
            <span>
              {t("settings.syncExtraPaths.loadFailed", {
                error: (loadError as Error)?.message ?? String(loadError),
              })}
            </span>
          </div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void refetch()}
          >
            {t("common.retry")}
          </Button>
        </div>
      ) : visiblePaths.length === 0 ? (
        <div className="rounded-lg border border-dashed border-border px-4 py-5 text-center text-xs text-fg-2">
          {paths.length === 0
            ? t("settings.syncExtraPaths.empty")
            : t("settings.syncExtraPaths.emptyForRoot", {
                root: selectedRootLabel,
                otherCount: paths.length,
              })}
        </div>
      ) : (
        <ul className="divide-y divide-border rounded-lg border border-border bg-subtle">
          {visiblePaths.map((item) => {
            const rootMeta = SYNC_EXTRA_ROOT_MAP.get(item.root);
            const itemKey = `${item.root}:${item.path}`;
            const isLocalActive = !disabledKeySet.has(
              `${item.root}:${item.path.toLowerCase()}`,
            );
            const statusLabel = isLocalActive
              ? item.enabled
                ? t("settings.syncExtraPaths.statusActiveAndSync")
                : t("settings.syncExtraPaths.statusLocalOnly")
              : item.enabled
                ? t("settings.syncExtraPaths.statusSyncOnly")
                : t("settings.syncExtraPaths.statusPaused");
            const statusDotClass = isLocalActive
              ? item.enabled
                ? "bg-emerald-500"
                : "bg-amber-500"
              : item.enabled
                ? "bg-sky-500"
                : "bg-fg-2/40";
            const canFilterFields = isFilterableConfigPath(item.path);
            const filterCount = item.jsonFilter?.paths.length ?? 0;
            const filterButtonLabel =
              item.jsonFilter && filterCount > 0
                ? item.jsonFilter.mode === "exclude"
                  ? t("settings.syncExtraPaths.filterBadgeExclude", {
                      count: filterCount,
                    })
                  : t("settings.syncExtraPaths.filterBadgeInclude", {
                      count: filterCount,
                    })
                : t("settings.syncExtraPaths.filterFields");
            return (
              <li
                key={itemKey}
                className="flex items-center justify-between gap-3 px-3 py-2.5"
              >
                <div className="flex min-w-0 flex-1 items-center gap-2">
                  <span className="inline-flex shrink-0 items-center gap-1.5 rounded bg-surface px-2 py-0.5 text-[11px] font-medium text-fg-1 border border-border">
                    {rootMeta && (
                      <AppGlyph
                        app={rootMeta.app}
                        size={13}
                        badge={rootMeta.badge}
                        badgeClassName="bg-surface"
                      />
                    )}
                    <span>{rootLabelMap.get(item.root) ?? item.root}</span>
                  </span>
                  <code
                    className={cn(
                      "truncate text-xs",
                      isLocalActive ? "text-fg-1" : "text-fg-2",
                    )}
                  >
                    {item.path}
                  </code>
                </div>
                <div className="flex shrink-0 items-center gap-2">
                  {canFilterFields && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      className={cn(
                        "h-7 gap-1 px-2 text-[11px]",
                        item.jsonFilter && filterCount > 0
                          ? item.jsonFilter.mode === "exclude"
                            ? "border-amber-500/40 bg-amber-500/10 text-amber-800 hover:bg-amber-500/20 dark:text-amber-200"
                            : "border-orange-500/40 bg-action-soft text-action-text hover:bg-orange-500/20"
                          : "text-fg-2 hover:text-fg-1",
                      )}
                      onClick={() => setFilterTargetKey(itemKey)}
                      disabled={!canMutate}
                      aria-label={t(
                        "settings.syncExtraPaths.configureJsonFilter",
                        { path: item.path },
                      )}
                    >
                      <SlidersHorizontal className="h-3 w-3" />
                      <span>{filterButtonLabel}</span>
                    </Button>
                  )}
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        className={cn(
                          "h-7 gap-1.5 px-2.5 text-[11px]",
                          !isLocalActive && !item.enabled && "text-fg-2",
                        )}
                        disabled={!canMutate}
                        aria-label={t("settings.syncExtraPaths.toggleItem", {
                          path: item.path,
                        })}
                      >
                        <span
                          className={cn(
                            "h-1.5 w-1.5 shrink-0 rounded-full",
                            statusDotClass,
                          )}
                        />
                        <span>{statusLabel}</span>
                        <ChevronDown className="h-3 w-3 shrink-0 opacity-60" />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end" className="w-60 p-1">
                      <DropdownMenuCheckboxItem
                        checked={isLocalActive}
                        disabled={!canMutate}
                        onSelect={(event) => event.preventDefault()}
                        onCheckedChange={(checked) =>
                          void handleToggleLocalActive(item, checked === true)
                        }
                        className="items-start py-2"
                      >
                        <div className="flex flex-col gap-0.5">
                          <span className="text-xs font-medium leading-none">
                            {t("settings.syncExtraPaths.optionLocalActive")}
                          </span>
                          <span className="text-[11px] leading-snug text-fg-2">
                            {t("settings.syncExtraPaths.optionLocalActiveDesc")}
                          </span>
                        </div>
                      </DropdownMenuCheckboxItem>
                      <DropdownMenuCheckboxItem
                        checked={item.enabled}
                        disabled={!canMutate}
                        onSelect={(event) => event.preventDefault()}
                        onCheckedChange={(checked) =>
                          void handleToggle(item, checked === true)
                        }
                        className="items-start py-2"
                      >
                        <div className="flex flex-col gap-0.5">
                          <span className="text-xs font-medium leading-none">
                            {t("settings.syncExtraPaths.optionCloudSync")}
                          </span>
                          <span className="text-[11px] leading-snug text-fg-2">
                            {t("settings.syncExtraPaths.optionCloudSyncDesc")}
                          </span>
                        </div>
                      </DropdownMenuCheckboxItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7 text-fg-2 hover:text-destructive"
                    onClick={() => void handleRemove(item)}
                    disabled={!canMutate}
                    aria-label={t("settings.syncExtraPaths.removeItem", {
                      path: item.path,
                    })}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      <div className="flex items-start gap-2 text-xs text-fg-2">
        <Info className="h-3.5 w-3.5 shrink-0 mt-0.5" />
        <p>{t("settings.syncExtraPaths.hint")}</p>
      </div>

      <SyncExtraPathPickerDialog
        open={pickerOpen}
        onOpenChange={setPickerOpen}
        root={selectedRoot}
        rootLabel={selectedRootLabel}
        rootApp={selectedRootMeta.app}
        rootBadge={
          "badge" in selectedRootMeta ? selectedRootMeta.badge : undefined
        }
        resolvedRootDir={selectedResolvedDir}
        existingPaths={paths}
        maxPaths={MAX_SYNC_EXTRA_PATHS}
        isSaving={saveMutation.isPending}
        onConfirm={handleAddBatch}
      />

      <SyncExtraJsonFieldsDialog
        open={filterTargetEntry !== null}
        onOpenChange={(nextOpen) => {
          if (!nextOpen) {
            setFilterTargetKey(null);
          }
        }}
        entry={filterTargetEntry}
        rootLabel={filterTargetRootLabel}
        rootApp={filterTargetRootMeta.app}
        rootBadge={
          "badge" in filterTargetRootMeta
            ? filterTargetRootMeta.badge
            : undefined
        }
        isSaving={saveMutation.isPending}
        onSave={async (nextFilter) => {
          if (!filterTargetEntry) return;
          await handleSaveJsonFilter(filterTargetEntry, nextFilter);
        }}
      />
    </div>
  );
}
