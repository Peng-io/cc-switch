import { useEffect, useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ArrowUp,
  ChevronRight,
  File,
  Folder,
  FolderOpen,
  Link2,
  Loader2,
  RefreshCw,
  X,
} from "lucide-react";
import { settingsApi, type AppId } from "@/lib/api";
import { AppGlyph, type AppGlyphBadge } from "@/components/shell/AppGlyph";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { cn } from "@/lib/utils";
import type {
  SyncExtraBrowseEntry,
  SyncExtraPathEntry,
  SyncExtraRoot,
} from "@/types";

interface SyncExtraPathPickerDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  root: SyncExtraRoot;
  rootLabel: string;
  rootApp: AppId;
  rootBadge?: AppGlyphBadge;
  resolvedRootDir?: string;
  existingPaths: SyncExtraPathEntry[];
  maxPaths: number;
  isSaving: boolean;
  onConfirm: (relativePaths: string[]) => Promise<void>;
}

function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(kb < 10 ? 1 : 0)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(mb < 10 ? 1 : 0)} MB`;
  return `${(mb / 1024).toFixed(1)} GB`;
}

function isParentOf(parentLower: string, childLower: string): boolean {
  return childLower.startsWith(`${parentLower}/`);
}

export function SyncExtraPathPickerDialog({
  open,
  onOpenChange,
  root,
  rootLabel,
  rootApp,
  rootBadge,
  resolvedRootDir,
  existingPaths,
  maxPaths,
  isSaving,
  onConfirm,
}: SyncExtraPathPickerDialogProps) {
  const { t } = useTranslation();
  const [pickerState, setPickerState] = useState<{
    root: SyncExtraRoot;
    currentDir: string;
    selectedPaths: string[];
    submitError: string | null;
  }>({
    root,
    currentDir: "",
    selectedPaths: [],
    submitError: null,
  });

  // 关闭态或切换根目录后的首帧立即派生干净状态，避免闪现旧路径并触发针对旧子目录的误请求。
  const isStateAligned = open && pickerState.root === root;
  const currentDir = isStateAligned ? pickerState.currentDir : "";
  const selectedPaths = isStateAligned ? pickerState.selectedPaths : [];
  const submitError = isStateAligned ? pickerState.submitError : null;

  useEffect(() => {
    if (!open || pickerState.root !== root) {
      setPickerState({
        root,
        currentDir: "",
        selectedPaths: [],
        submitError: null,
      });
    }
  }, [open, root, pickerState.root]);

  const handleDialogOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && isSaving) return;
    if (!nextOpen) {
      setPickerState({
        root,
        currentDir: "",
        selectedPaths: [],
        submitError: null,
      });
    }
    onOpenChange(nextOpen);
  };

  const {
    data: browseResult,
    isLoading,
    isFetching,
    error: browseError,
    refetch,
  } = useQuery({
    queryKey: ["syncExtraBrowse", root, currentDir],
    queryFn: () =>
      settingsApi.listSyncExtraRootEntries(root, currentDir || undefined),
    enabled: open,
    staleTime: 0,
  });

  const existingLowerForRoot = useMemo(
    () =>
      existingPaths
        .filter((item) => item.root === root)
        .map((item) => item.path.toLowerCase()),
    [existingPaths, root],
  );

  const selectedLowerList = useMemo(
    () => selectedPaths.map((item) => item.toLowerCase()),
    [selectedPaths],
  );

  const remainingCapacity = Math.max(0, maxPaths - existingPaths.length);

  const breadcrumbs = useMemo(
    () => (currentDir ? currentDir.split("/") : []),
    [currentDir],
  );

  const handleNavigate = (nextDir: string) => {
    setPickerState((prev) => ({
      root,
      currentDir: nextDir,
      selectedPaths: prev.root === root ? prev.selectedPaths : [],
      submitError: null,
    }));
  };

  const handleGoUp = () => {
    if (!currentDir) return;
    const idx = currentDir.lastIndexOf("/");
    handleNavigate(idx === -1 ? "" : currentDir.slice(0, idx));
  };

  const handleToggleSelect = (relativePath: string) => {
    const lower = relativePath.toLowerCase();
    const alreadySelected = selectedPaths.some(
      (item) => item.toLowerCase() === lower,
    );

    if (alreadySelected) {
      setPickerState((prev) => ({
        root,
        currentDir: prev.root === root ? prev.currentDir : "",
        selectedPaths: (prev.root === root ? prev.selectedPaths : []).filter(
          (item) => item.toLowerCase() !== lower,
        ),
        submitError: null,
      }));
      return;
    }

    // 勾选父目录时自动移除已暂选的子路径，避免提交时出现同根父子嵌套冲突。
    const kept = selectedPaths.filter(
      (item) => !isParentOf(lower, item.toLowerCase()),
    );
    if (kept.length + 1 > remainingCapacity) {
      setPickerState((prev) => ({
        root,
        currentDir: prev.root === root ? prev.currentDir : "",
        selectedPaths: prev.root === root ? prev.selectedPaths : [],
        submitError: t("settings.syncExtraPaths.errors.tooMany", {
          max: maxPaths,
        }),
      }));
      return;
    }

    setPickerState((prev) => ({
      root,
      currentDir: prev.root === root ? prev.currentDir : "",
      selectedPaths: [...kept, relativePath],
      submitError: null,
    }));
  };

  const handleConfirm = async () => {
    if (selectedPaths.length === 0 || isSaving) return;
    setPickerState((prev) => ({
      root,
      currentDir: prev.root === root ? prev.currentDir : "",
      selectedPaths: prev.root === root ? prev.selectedPaths : [],
      submitError: null,
    }));
    try {
      await onConfirm(selectedPaths);
      setPickerState({
        root,
        currentDir: "",
        selectedPaths: [],
        submitError: null,
      });
      onOpenChange(false);
    } catch (error) {
      setPickerState((prev) => ({
        root,
        currentDir: prev.root === root ? prev.currentDir : "",
        selectedPaths: prev.root === root ? prev.selectedPaths : [],
        submitError: (error as Error)?.message ?? String(error),
      }));
    }
  };

  const getEntryUiState = (entry: SyncExtraBrowseEntry) => {
    const lower = entry.relativePath.toLowerCase();
    const isAlreadyAdded = existingLowerForRoot.includes(lower);
    const coveredByExistingParent = existingLowerForRoot.some((existing) =>
      isParentOf(existing, lower),
    );
    const hasExistingChild = existingLowerForRoot.some((existing) =>
      isParentOf(lower, existing),
    );
    const isSelected = selectedLowerList.includes(lower);
    const coveredBySelectedParent = selectedLowerList.some((selected) =>
      isParentOf(selected, lower),
    );

    const canEnterDir =
      entry.kind === "dir" &&
      entry.disabledReason !== "invalid_name" &&
      entry.disabledReason !== "skills_ssot";

    const managedHint =
      entry.managedHint === "prompts"
        ? {
            label: t("settings.syncExtraPaths.picker.hintPrompts"),
            tooltip: t("settings.syncExtraPaths.picker.hintPromptsTooltip"),
            tone: "amber" as const,
          }
        : entry.managedHint === "mcp"
          ? {
              label: t("settings.syncExtraPaths.picker.hintMcp"),
              tooltip: t("settings.syncExtraPaths.picker.hintMcpTooltip"),
              tone: "amber" as const,
            }
          : entry.managedHint === "user_fields_only"
            ? {
                label: t("settings.syncExtraPaths.picker.hintUserFieldsOnly"),
                tooltip: t(
                  "settings.syncExtraPaths.picker.hintUserFieldsOnlyTooltip",
                ),
                tone: "sky" as const,
              }
            : entry.managedHint === "builtin_config"
              ? {
                  label: t("settings.syncExtraPaths.picker.hintBuiltinConfig"),
                  tooltip: t(
                    "settings.syncExtraPaths.picker.hintBuiltinConfigTooltip",
                  ),
                  tone: "amber" as const,
                }
              : null;

    if (!entry.selectable) {
      const badgeKey =
        entry.disabledReason === "symlink"
          ? "settings.syncExtraPaths.picker.badgeSymlink"
          : entry.disabledReason === "skills_ssot"
            ? "settings.syncExtraPaths.picker.badgeSkillsSsot"
            : entry.disabledReason === "contains_skills"
              ? "settings.syncExtraPaths.picker.badgeContainsSkills"
              : "settings.syncExtraPaths.picker.badgeInvalidName";
      const badgeTooltip =
        entry.disabledReason === "skills_ssot"
          ? t("settings.syncExtraPaths.picker.badgeSkillsSsotTooltip")
          : entry.disabledReason === "contains_skills"
            ? t("settings.syncExtraPaths.picker.badgeContainsSkillsTooltip")
            : undefined;
      return {
        checked: false,
        checkboxDisabled: true,
        badge: t(badgeKey),
        badgeTooltip,
        managedHint: null,
        muted: true,
        canEnterDir,
      };
    }

    if (isAlreadyAdded) {
      return {
        checked: true,
        checkboxDisabled: true,
        badge: t("settings.syncExtraPaths.picker.badgeAdded"),
        badgeTooltip: undefined,
        managedHint,
        muted: false,
        canEnterDir,
      };
    }

    if (coveredByExistingParent) {
      return {
        checked: true,
        checkboxDisabled: true,
        badge: t("settings.syncExtraPaths.picker.badgeCoveredByParent"),
        badgeTooltip: undefined,
        managedHint,
        muted: true,
        canEnterDir,
      };
    }

    if (hasExistingChild) {
      return {
        checked: false,
        checkboxDisabled: true,
        badge: t("settings.syncExtraPaths.picker.badgeHasChild"),
        badgeTooltip: undefined,
        managedHint: null,
        muted: true,
        canEnterDir,
      };
    }

    if (coveredBySelectedParent) {
      return {
        checked: true,
        checkboxDisabled: true,
        badge: t("settings.syncExtraPaths.picker.badgeSelectedParent"),
        badgeTooltip: undefined,
        managedHint,
        muted: true,
        canEnterDir,
      };
    }

    return {
      checked: isSelected,
      checkboxDisabled: isSaving,
      badge: null as string | null,
      badgeTooltip: undefined,
      managedHint,
      muted: false,
      canEnterDir,
    };
  };

  const displayRootDir = browseResult?.resolvedRootDir || resolvedRootDir || "";

  return (
    <Dialog open={open} onOpenChange={handleDialogOpenChange}>
      <DialogContent
        zIndex="alert"
        className="max-w-xl max-h-[82vh] overflow-hidden"
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <AppGlyph
              app={rootApp}
              size={16}
              badge={rootBadge}
              badgeClassName="bg-surface"
            />
            <span className="truncate">
              {t("settings.syncExtraPaths.picker.title", { root: rootLabel })}
            </span>
          </DialogTitle>
          <DialogDescription className="space-y-1">
            <span className="block">
              {t("settings.syncExtraPaths.picker.description")}
            </span>
            {displayRootDir && (
              <code className="block truncate rounded bg-subtle px-2 py-1 text-[11px] text-fg-2">
                {displayRootDir}
              </code>
            )}
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-shrink-0 items-center gap-1.5 border-y border-border bg-subtle/60 px-6 py-2">
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="h-7 w-7 shrink-0"
            onClick={handleGoUp}
            disabled={!currentDir || isFetching}
            aria-label={t("settings.syncExtraPaths.picker.goUp")}
          >
            <ArrowUp className="h-3.5 w-3.5" />
          </Button>

          <nav
            aria-label={t("settings.syncExtraPaths.picker.breadcrumbLabel")}
            className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto text-xs"
          >
            <button
              type="button"
              onClick={() => handleNavigate("")}
              className={cn(
                "shrink-0 rounded px-1.5 py-0.5 font-medium transition-colors",
                currentDir
                  ? "text-fg-2 hover:bg-surface hover:text-fg-1"
                  : "bg-surface text-fg-1",
              )}
            >
              {t("settings.syncExtraPaths.picker.rootBreadcrumb")}
            </button>
            {breadcrumbs.map((segment, index) => {
              const targetDir = breadcrumbs.slice(0, index + 1).join("/");
              const isLast = index === breadcrumbs.length - 1;
              return (
                <span
                  key={targetDir}
                  className="inline-flex shrink-0 items-center gap-1"
                >
                  <ChevronRight className="h-3 w-3 text-fg-2" />
                  <button
                    type="button"
                    onClick={() => handleNavigate(targetDir)}
                    className={cn(
                      "max-w-[160px] truncate rounded px-1.5 py-0.5 font-mono transition-colors",
                      isLast
                        ? "bg-surface font-medium text-fg-1"
                        : "text-fg-2 hover:bg-surface hover:text-fg-1",
                    )}
                    title={targetDir}
                  >
                    {segment}
                  </button>
                </span>
              );
            })}
          </nav>

          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="h-7 w-7 shrink-0"
            onClick={() => void refetch()}
            disabled={isFetching}
            aria-label={t("settings.syncExtraPaths.picker.refresh")}
          >
            <RefreshCw
              className={cn("h-3.5 w-3.5", isFetching && "animate-spin")}
            />
          </Button>
        </div>

        {/* WebKit 在 h-fit 弹窗内需要 flex-auto + min-h-0 避免列表区被压扁 */}
        <div className="flex-auto min-h-0 overflow-y-auto px-6 py-3">
          {isLoading ? (
            <div className="flex min-h-[220px] items-center justify-center">
              <Loader2 className="h-5 w-5 animate-spin text-fg-2" />
            </div>
          ) : browseError ? (
            <div
              role="alert"
              className="flex min-h-[220px] flex-col items-center justify-center gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-4 py-6 text-center text-xs text-destructive"
            >
              <AlertCircle className="h-5 w-5 shrink-0" />
              <p>
                {t("settings.syncExtraPaths.picker.loadFailed", {
                  error: (browseError as Error)?.message ?? String(browseError),
                })}
              </p>
            </div>
          ) : !browseResult?.exists ? (
            <div className="flex min-h-[220px] flex-col items-center justify-center gap-2 rounded-lg border border-dashed border-border px-4 py-6 text-center text-xs text-fg-2">
              <FolderOpen className="h-6 w-6 opacity-60" />
              <p>{t("settings.syncExtraPaths.picker.rootNotFound")}</p>
            </div>
          ) : browseResult.entries.length === 0 ? (
            <div className="flex min-h-[220px] flex-col items-center justify-center gap-2 rounded-lg border border-dashed border-border px-4 py-6 text-center text-xs text-fg-2">
              <FolderOpen className="h-6 w-6 opacity-60" />
              <p>{t("settings.syncExtraPaths.picker.emptyDir")}</p>
            </div>
          ) : (
            <div className="space-y-2">
              {browseResult.truncated && (
                <p className="rounded-md border border-border bg-subtle px-3 py-1.5 text-[11px] text-fg-2">
                  {t("settings.syncExtraPaths.picker.truncatedNotice")}
                </p>
              )}
              <ul className="divide-y divide-border rounded-lg border border-border bg-subtle/40">
                {browseResult.entries.map((entry) => {
                  const state = getEntryUiState(entry);
                  return (
                    <li
                      key={entry.relativePath}
                      className="flex items-center gap-2.5 px-3 py-2 text-xs transition-colors hover:bg-subtle"
                    >
                      <Checkbox
                        checked={state.checked}
                        disabled={state.checkboxDisabled}
                        onCheckedChange={() =>
                          handleToggleSelect(entry.relativePath)
                        }
                        aria-label={t(
                          "settings.syncExtraPaths.picker.selectItem",
                          {
                            name: entry.name,
                          },
                        )}
                      />

                      {state.canEnterDir ? (
                        <button
                          type="button"
                          onClick={() => handleNavigate(entry.relativePath)}
                          className="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
                        >
                          <span className="flex min-w-0 items-center gap-2">
                            <Folder className="h-4 w-4 shrink-0 text-amber-500/90 dark:text-amber-400/90" />
                            <span
                              className={cn(
                                "truncate font-mono",
                                state.muted ? "text-fg-2" : "text-fg-1",
                              )}
                              title={entry.relativePath}
                            >
                              {entry.name}
                            </span>
                          </span>
                          <span className="flex shrink-0 items-center gap-2">
                            {state.badge && (
                              <span
                                className="rounded border border-border bg-surface px-1.5 py-0.5 text-[10px] text-fg-2"
                                title={state.badgeTooltip}
                              >
                                {state.badge}
                              </span>
                            )}
                            <ChevronRight className="h-3.5 w-3.5 text-fg-2" />
                          </span>
                        </button>
                      ) : (
                        <button
                          type="button"
                          disabled={state.checkboxDisabled}
                          onClick={() => handleToggleSelect(entry.relativePath)}
                          className="flex min-w-0 flex-1 items-center justify-between gap-2 text-left disabled:cursor-default"
                        >
                          <span className="flex min-w-0 items-center gap-2">
                            {entry.kind === "symlink" ? (
                              <Link2 className="h-4 w-4 shrink-0 text-fg-2" />
                            ) : entry.kind === "dir" ? (
                              <Folder className="h-4 w-4 shrink-0 text-fg-2" />
                            ) : (
                              <File className="h-4 w-4 shrink-0 text-fg-2" />
                            )}
                            <span
                              className={cn(
                                "truncate font-mono",
                                state.muted ? "text-fg-2" : "text-fg-1",
                              )}
                              title={entry.relativePath}
                            >
                              {entry.name}
                            </span>
                          </span>
                          <span className="flex shrink-0 items-center gap-1.5">
                            {state.managedHint && (
                              <span
                                className={cn(
                                  "rounded border px-1.5 py-0.5 text-[10px]",
                                  state.managedHint.tone === "sky"
                                    ? "border-sky-500/35 bg-sky-500/10 text-sky-700 dark:text-sky-300"
                                    : "border-amber-500/35 bg-amber-500/10 text-amber-700 dark:text-amber-300",
                                )}
                                title={state.managedHint.tooltip}
                              >
                                {state.managedHint.label}
                              </span>
                            )}
                            {state.badge ? (
                              <span
                                className="rounded border border-border bg-surface px-1.5 py-0.5 text-[10px] text-fg-2"
                                title={state.badgeTooltip}
                              >
                                {state.badge}
                              </span>
                            ) : entry.kind === "file" &&
                              entry.sizeBytes !== null ? (
                              <span className="text-[11px] tabular-nums text-fg-2">
                                {formatFileSize(entry.sizeBytes)}
                              </span>
                            ) : null}
                          </span>
                        </button>
                      )}
                    </li>
                  );
                })}
              </ul>
            </div>
          )}
        </div>

        {selectedPaths.length > 0 && (
          <div className="flex-shrink-0 border-t border-border bg-subtle/40 px-6 py-2">
            <div className="flex flex-wrap gap-1.5 max-h-20 overflow-y-auto">
              {selectedPaths.map((relPath) => (
                <span
                  key={relPath}
                  className="inline-flex max-w-full items-center gap-1 rounded border border-border bg-surface px-2 py-0.5 font-mono text-[11px] text-fg-1"
                >
                  <span className="truncate" title={relPath}>
                    {relPath}
                  </span>
                  <button
                    type="button"
                    onClick={() => handleToggleSelect(relPath)}
                    disabled={isSaving}
                    className="shrink-0 text-fg-2 hover:text-fg-1"
                    aria-label={t("settings.syncExtraPaths.picker.removeChip", {
                      path: relPath,
                    })}
                  >
                    <X className="h-3 w-3" />
                  </button>
                </span>
              ))}
            </div>
          </div>
        )}

        {submitError && (
          <div className="flex-shrink-0 px-6 pt-2">
            <p
              role="alert"
              className="rounded-md border border-destructive/30 bg-destructive/5 px-3 py-1.5 text-xs text-destructive"
            >
              {submitError}
            </p>
          </div>
        )}

        <DialogFooter className="border-t border-border justify-between">
          <div className="flex items-center gap-2 text-xs text-fg-2">
            <span>
              {t("settings.syncExtraPaths.picker.selectedCount", {
                count: selectedPaths.length,
              })}
            </span>
            {selectedPaths.length > 0 && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-6 px-2 text-xs"
                onClick={() => {
                  setPickerState((prev) => ({
                    root,
                    currentDir: prev.root === root ? prev.currentDir : "",
                    selectedPaths: [],
                    submitError: null,
                  }));
                }}
                disabled={isSaving}
              >
                {t("settings.syncExtraPaths.picker.clearSelection")}
              </Button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => handleDialogOpenChange(false)}
              disabled={isSaving}
            >
              {t("common.cancel")}
            </Button>
            <Button
              type="button"
              size="sm"
              onClick={() => void handleConfirm()}
              disabled={selectedPaths.length === 0 || isSaving}
            >
              {isSaving && (
                <Loader2 className="h-3.5 w-3.5 animate-spin mr-1.5" />
              )}
              {t("settings.syncExtraPaths.picker.confirmAdd", {
                count: selectedPaths.length,
              })}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
