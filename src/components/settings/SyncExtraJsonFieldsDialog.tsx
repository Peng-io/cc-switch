import { useEffect, useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ChevronDown,
  ChevronRight,
  ChevronsDownUp,
  ChevronsUpDown,
  Info,
  Loader2,
  Lock,
  RefreshCw,
  X,
} from "lucide-react";
import { settingsApi, type AppId } from "@/lib/api";
import { AppGlyph, type AppGlyphBadge } from "@/components/shell/AppGlyph";
import { Button } from "@/components/ui/button";
import { Checkbox, type CheckedState } from "@/components/ui/checkbox";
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
  SyncExtraJsonFieldNode,
  SyncExtraJsonFilter,
  SyncExtraJsonFilterMode,
  SyncExtraPathEntry,
  SyncExtraRoot,
} from "@/types";

interface SyncExtraJsonFieldsDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  entry: SyncExtraPathEntry | null;
  rootLabel: string;
  rootApp: AppId;
  rootBadge?: AppGlyphBadge;
  isSaving: boolean;
  onSave: (nextFilter: SyncExtraJsonFilter | undefined) => Promise<void>;
}

interface DisplayJsonNode extends SyncExtraJsonFieldNode {
  missingLocally?: boolean;
  children?: DisplayJsonNode[];
}

function encodeJsonPath(path: readonly string[]): string {
  return JSON.stringify(path);
}

function formatJsonPath(path: readonly string[]): string {
  return path.join(" / ");
}

function compareJsonPaths(a: readonly string[], b: readonly string[]): number {
  const len = Math.min(a.length, b.length);
  for (let i = 0; i < len; i += 1) {
    if (a[i] !== b[i]) {
      return a[i] < b[i] ? -1 : 1;
    }
  }
  return a.length - b.length;
}

function isPathPrefix(
  prefix: readonly string[],
  target: readonly string[],
): boolean {
  if (prefix.length > target.length) return false;
  for (let i = 0; i < prefix.length; i += 1) {
    if (prefix[i] !== target[i]) return false;
  }
  return true;
}

function isStrictPathPrefix(
  prefix: readonly string[],
  target: readonly string[],
): boolean {
  return prefix.length < target.length && isPathPrefix(prefix, target);
}

function canonicalizeJsonPaths(paths: readonly string[][]): string[][] {
  const sorted = paths
    .filter((p) => p.length > 0)
    .map((p) => [...p])
    .sort(compareJsonPaths);
  const result: string[][] = [];
  for (const path of sorted) {
    const prev = result[result.length - 1];
    if (prev && isPathPrefix(prev, path)) {
      continue;
    }
    result.push(path);
  }
  return result;
}

function mergeVirtualPathsIntoTree(
  baseNodes: readonly SyncExtraJsonFieldNode[],
  virtualPaths: readonly string[][],
): DisplayJsonNode[] {
  const cloneNode = (node: SyncExtraJsonFieldNode): DisplayJsonNode => ({
    ...node,
    children: node.children ? node.children.map(cloneNode) : undefined,
  });

  const roots = baseNodes.map(cloneNode);

  for (const targetPath of virtualPaths) {
    if (targetPath.length === 0) continue;
    let level = roots;
    for (let depth = 0; depth < targetPath.length; depth += 1) {
      const segment = targetPath[depth];
      const isLeaf = depth === targetPath.length - 1;
      let existing = level.find((node) => node.key === segment);
      if (!existing) {
        existing = {
          key: segment,
          path: targetPath.slice(0, depth + 1),
          valueKind: isLeaf ? "null" : "object",
          managed: false,
          missingLocally: true,
          children: [],
        };
        level.push(existing);
      }
      if (!isLeaf) {
        if (existing.managed) {
          break;
        }
        if (!existing.children) {
          existing.children = [];
        }
        level = existing.children;
      }
    }
  }

  return roots;
}

function collectExpandableKeys(nodes: readonly DisplayJsonNode[]): string[] {
  const keys: string[] = [];
  const walk = (list: readonly DisplayJsonNode[]) => {
    for (const node of list) {
      if (node.children && node.children.length > 0) {
        keys.push(encodeJsonPath(node.path));
        walk(node.children);
      }
    }
  };
  walk(nodes);
  return keys;
}

function collectAncestorKeysForPaths(paths: readonly string[][]): string[] {
  const keys = new Set<string>();
  for (const path of paths) {
    for (let depth = 1; depth < path.length; depth += 1) {
      keys.add(encodeJsonPath(path.slice(0, depth)));
    }
  }
  return Array.from(keys);
}

function findNodeByPath(
  nodes: readonly DisplayJsonNode[],
  path: readonly string[],
): DisplayJsonNode | undefined {
  let currentList = nodes;
  let found: DisplayJsonNode | undefined;
  for (const segment of path) {
    found = currentList.find((node) => node.key === segment);
    if (!found) return undefined;
    currentList = found.children ?? [];
  }
  return found;
}

function addPathToRuleSet(
  currentPaths: readonly string[][],
  targetPath: readonly string[],
): string[][] {
  const kept = currentPaths.filter((p) => !isPathPrefix(targetPath, p));
  return canonicalizeJsonPaths([...kept, [...targetPath]]);
}

function removePathFromRuleSet(
  currentPaths: readonly string[][],
  targetPath: readonly string[],
  treeNodes: readonly DisplayJsonNode[],
): string[][] {
  const coveringAncestor = currentPaths.find((p) =>
    isStrictPathPrefix(p, targetPath),
  );
  if (!coveringAncestor) {
    return canonicalizeJsonPaths(
      currentPaths.filter((p) => !isPathPrefix(targetPath, p)),
    );
  }

  const next = currentPaths.filter((p) => !isPathPrefix(coveringAncestor, p));
  // 展开被父路径覆盖的区间：沿祖先链向下把除目标分支外的非托管兄弟路径显式保留。
  for (
    let depth = coveringAncestor.length;
    depth < targetPath.length;
    depth += 1
  ) {
    const parentPath = targetPath.slice(0, depth);
    const targetSegment = targetPath[depth];
    const siblings =
      depth === 0
        ? treeNodes
        : (findNodeByPath(treeNodes, parentPath)?.children ?? []);
    for (const sibling of siblings) {
      if (!sibling.managed && sibling.key !== targetSegment) {
        next.push([...sibling.path]);
      }
    }
  }

  return canonicalizeJsonPaths(next);
}

function getNodeCheckedState(
  node: DisplayJsonNode,
  mode: SyncExtraJsonFilterMode,
  rulePaths: readonly string[][],
): CheckedState {
  if (node.managed) {
    return false;
  }

  const coveredByRule = rulePaths.some((p) => isPathPrefix(p, node.path));
  const hasDescendantRule = rulePaths.some((p) =>
    isStrictPathPrefix(node.path, p),
  );

  if (mode === "exclude") {
    if (coveredByRule) return false;
    if (hasDescendantRule) return "indeterminate";
    return true;
  }

  if (coveredByRule) return true;
  if (hasDescendantRule) return "indeterminate";
  return false;
}

export function SyncExtraJsonFieldsDialog({
  open,
  onOpenChange,
  entry,
  rootLabel,
  rootApp,
  rootBadge,
  isSaving,
  onSave,
}: SyncExtraJsonFieldsDialogProps) {
  const { t } = useTranslation();

  const entryIdentity = entry ? `${entry.root}:${entry.path}` : "";

  const [draftState, setDraftState] = useState<{
    identity: string;
    mode: SyncExtraJsonFilterMode;
    paths: string[][];
    initialSavedPaths: string[][];
    expandedKeys: Set<string>;
    submitError: string | null;
  }>({
    identity: "",
    mode: "exclude",
    paths: [],
    initialSavedPaths: [],
    expandedKeys: new Set(),
    submitError: null,
  });

  const isStateAligned =
    open && entry !== null && draftState.identity === entryIdentity;

  const initialMode: SyncExtraJsonFilterMode =
    entry?.jsonFilter?.mode ?? "exclude";
  const serializedInitialFilter = useMemo(
    () =>
      entry?.jsonFilter
        ? JSON.stringify({
            mode: entry.jsonFilter.mode,
            paths: canonicalizeJsonPaths(entry.jsonFilter.paths),
          })
        : "",
    [entry?.jsonFilter],
  );
  const initialPaths: string[][] = useMemo(
    () =>
      entry?.jsonFilter?.paths
        ? canonicalizeJsonPaths(entry.jsonFilter.paths)
        : [],
    [serializedInitialFilter],
  );

  const mode = isStateAligned ? draftState.mode : initialMode;
  const draftPaths = isStateAligned ? draftState.paths : initialPaths;
  const initialSavedPaths = isStateAligned
    ? draftState.initialSavedPaths
    : initialPaths;
  const expandedKeys = isStateAligned
    ? draftState.expandedKeys
    : new Set(collectAncestorKeysForPaths(initialPaths));
  const submitError = isStateAligned ? draftState.submitError : null;

  useEffect(() => {
    if (!open || !entryIdentity) {
      setDraftState({
        identity: "",
        mode: "exclude",
        paths: [],
        initialSavedPaths: [],
        expandedKeys: new Set(),
        submitError: null,
      });
      return;
    }
    setDraftState({
      identity: entryIdentity,
      mode: initialMode,
      paths: initialPaths,
      initialSavedPaths: initialPaths,
      expandedKeys: new Set(collectAncestorKeysForPaths(initialPaths)),
      submitError: null,
    });
  }, [open, entryIdentity, initialMode, serializedInitialFilter]);

  const {
    data: inspectResult,
    isLoading,
    isFetching,
    error: inspectError,
    refetch,
  } = useQuery({
    queryKey: ["syncExtraJsonInspect", entry?.root ?? "", entry?.path ?? ""],
    queryFn: () =>
      settingsApi.inspectSyncExtraJsonFields(
        entry!.root as SyncExtraRoot,
        entry!.path,
      ),
    enabled: open && entry !== null,
    staleTime: 0,
  });

  const supportsNested = inspectResult?.supportsNested ?? true;
  const isInspectReady = !isLoading && !inspectError && Boolean(inspectResult);

  const effectiveDraftPaths = useMemo(
    () =>
      supportsNested
        ? draftPaths
        : canonicalizeJsonPaths(draftPaths.filter((path) => path.length === 1)),
    [draftPaths, supportsNested],
  );

  const virtualPathsPool = useMemo(() => {
    const savedForCurrentMode = mode === initialMode ? initialSavedPaths : [];
    const combined = canonicalizeJsonPaths([
      ...savedForCurrentMode,
      ...effectiveDraftPaths,
    ]);
    return supportsNested
      ? combined
      : combined.filter((path) => path.length === 1);
  }, [
    mode,
    initialMode,
    initialSavedPaths,
    effectiveDraftPaths,
    supportsNested,
  ]);

  const displayNodes = useMemo(
    () =>
      mergeVirtualPathsIntoTree(inspectResult?.nodes ?? [], virtualPathsPool),
    [inspectResult?.nodes, virtualPathsPool],
  );

  const allExpandableKeys = useMemo(
    () => collectExpandableKeys(displayNodes),
    [displayNodes],
  );

  const allExpanded =
    allExpandableKeys.length > 0 &&
    allExpandableKeys.every((key) => expandedKeys.has(key));

  const selectableTopPaths = useMemo(
    () =>
      displayNodes
        .filter((node) => !node.managed)
        .map((node) => [...node.path]),
    [displayNodes],
  );

  const handleDialogOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && isSaving) return;
    onOpenChange(nextOpen);
  };

  const updateDraft = (
    updater: (prev: {
      mode: SyncExtraJsonFilterMode;
      paths: string[][];
      expandedKeys: Set<string>;
    }) => {
      mode?: SyncExtraJsonFilterMode;
      paths?: string[][];
      expandedKeys?: Set<string>;
      submitError?: string | null;
    },
  ) => {
    setDraftState((prev) => {
      const baseMode =
        prev.identity === entryIdentity ? prev.mode : initialMode;
      const basePaths =
        prev.identity === entryIdentity ? prev.paths : initialPaths;
      const baseSaved =
        prev.identity === entryIdentity ? prev.initialSavedPaths : initialPaths;
      const baseExpanded =
        prev.identity === entryIdentity
          ? prev.expandedKeys
          : new Set(collectAncestorKeysForPaths(initialPaths));
      const patch = updater({
        mode: baseMode,
        paths: basePaths,
        expandedKeys: baseExpanded,
      });
      return {
        identity: entryIdentity,
        mode: patch.mode ?? baseMode,
        paths: patch.paths ?? basePaths,
        initialSavedPaths: baseSaved,
        expandedKeys: patch.expandedKeys ?? baseExpanded,
        submitError: patch.submitError === undefined ? null : patch.submitError,
      };
    });
  };

  const handleSwitchMode = (nextMode: SyncExtraJsonFilterMode) => {
    if (nextMode === mode) return;
    updateDraft(() => ({
      mode: nextMode,
      paths: [],
      submitError: null,
    }));
  };

  const handleToggleExpand = (pathKey: string) => {
    updateDraft(({ expandedKeys: prevExpanded }) => {
      const next = new Set(prevExpanded);
      if (next.has(pathKey)) {
        next.delete(pathKey);
      } else {
        next.add(pathKey);
      }
      return { expandedKeys: next };
    });
  };

  const handleToggleExpandAll = () => {
    updateDraft(() => ({
      expandedKeys: allExpanded ? new Set() : new Set(allExpandableKeys),
    }));
  };

  const handleSelectAll = () => {
    updateDraft(({ mode: currentMode }) => ({
      paths:
        currentMode === "exclude"
          ? []
          : canonicalizeJsonPaths(selectableTopPaths),
      submitError: null,
    }));
  };

  const handleSelectNone = () => {
    updateDraft(({ mode: currentMode }) => ({
      paths:
        currentMode === "include"
          ? []
          : canonicalizeJsonPaths(selectableTopPaths),
      submitError: null,
    }));
  };

  const handleToggleNode = (node: DisplayJsonNode, wantSynced: boolean) => {
    if (node.managed) return;
    updateDraft(({ mode: currentMode, paths: currentPaths }) => {
      const normalizedCurrent = supportsNested
        ? currentPaths
        : currentPaths.filter((path) => path.length === 1);
      const shouldBeInRuleSet =
        currentMode === "include" ? wantSynced : !wantSynced;
      const nextPaths = shouldBeInRuleSet
        ? addPathToRuleSet(normalizedCurrent, node.path)
        : removePathFromRuleSet(normalizedCurrent, node.path, displayNodes);
      return { paths: nextPaths, submitError: null };
    });
  };

  const handleRemoveRuleChip = (targetPath: readonly string[]) => {
    updateDraft(({ paths: currentPaths }) => ({
      paths: currentPaths.filter(
        (path) => encodeJsonPath(path) !== encodeJsonPath(targetPath),
      ),
      submitError: null,
    }));
  };

  const handleSave = async () => {
    if (!entry || isSaving || !isInspectReady) return;
    if (mode === "include" && effectiveDraftPaths.length === 0) {
      updateDraft(() => ({
        submitError: t("settings.syncExtraPaths.jsonFilter.emptyIncludeError"),
      }));
      return;
    }

    const nextFilter: SyncExtraJsonFilter | undefined =
      mode === "exclude" && effectiveDraftPaths.length === 0
        ? undefined
        : { mode, paths: canonicalizeJsonPaths(effectiveDraftPaths) };

    try {
      await onSave(nextFilter);
      onOpenChange(false);
    } catch (error) {
      updateDraft(() => ({
        submitError: (error as Error)?.message ?? String(error),
      }));
    }
  };

  const handleClearFilter = async () => {
    if (!entry || isSaving) return;
    try {
      await onSave(undefined);
      onOpenChange(false);
    } catch (error) {
      updateDraft(() => ({
        submitError: (error as Error)?.message ?? String(error),
      }));
    }
  };

  const renderTypeBadge = (node: DisplayJsonNode) => {
    if (node.missingLocally) {
      return null;
    }
    if (node.valueKind === "object") {
      return t("settings.syncExtraPaths.jsonFilter.typeObject", {
        count: node.itemCount ?? node.children?.length ?? 0,
      });
    }
    if (node.valueKind === "array") {
      return t("settings.syncExtraPaths.jsonFilter.typeArray", {
        count: node.itemCount ?? 0,
      });
    }
    return t(`settings.syncExtraPaths.jsonFilter.type.${node.valueKind}`);
  };

  const renderNodes = (nodes: readonly DisplayJsonNode[], depth: number) =>
    nodes.map((node) => {
      const pathKey = encodeJsonPath(node.path);
      const hasChildren = Boolean(node.children && node.children.length > 0);
      const isExpanded = hasChildren && expandedKeys.has(pathKey);
      const checkedState = getNodeCheckedState(node, mode, effectiveDraftPaths);
      const typeLabel = renderTypeBadge(node);
      const displayPath = formatJsonPath(node.path);

      return (
        <div key={pathKey}>
          <div
            className={cn(
              "flex items-center gap-1.5 rounded-md px-2 py-1.5 text-xs transition-colors",
              node.managed ? "opacity-65" : "hover:bg-subtle",
            )}
            style={{ paddingLeft: `${8 + depth * 18}px` }}
          >
            {hasChildren ? (
              <button
                type="button"
                onClick={() => handleToggleExpand(pathKey)}
                className="flex h-5 w-5 shrink-0 items-center justify-center rounded text-fg-2 hover:bg-surface hover:text-fg-1"
                aria-expanded={isExpanded}
                aria-label={
                  isExpanded
                    ? t("settings.syncExtraPaths.jsonFilter.collapseNode", {
                        path: displayPath,
                      })
                    : t("settings.syncExtraPaths.jsonFilter.expandNode", {
                        path: displayPath,
                      })
                }
              >
                {isExpanded ? (
                  <ChevronDown className="h-3.5 w-3.5" />
                ) : (
                  <ChevronRight className="h-3.5 w-3.5" />
                )}
              </button>
            ) : (
              <span className="h-5 w-5 shrink-0" aria-hidden="true" />
            )}

            <Checkbox
              checked={checkedState}
              disabled={node.managed || isSaving}
              onCheckedChange={(checked) => handleToggleNode(node, checked)}
              aria-label={t("settings.syncExtraPaths.jsonFilter.toggleField", {
                path: displayPath,
              })}
            />

            <button
              type="button"
              onClick={() => {
                if (hasChildren) {
                  handleToggleExpand(pathKey);
                } else if (!node.managed && !isSaving) {
                  handleToggleNode(node, checkedState !== true);
                }
              }}
              className="flex min-w-0 flex-1 items-center gap-2 text-left"
              title={displayPath}
            >
              <span
                className={cn(
                  "truncate font-mono font-medium",
                  checkedState === false && !node.managed
                    ? "text-fg-2 line-through decoration-fg-2/50"
                    : "text-fg-1",
                )}
              >
                {node.key}
              </span>

              {typeLabel && (
                <span className="shrink-0 rounded bg-subtle px-1.5 py-0.5 text-[10px] text-fg-2">
                  {typeLabel}
                </span>
              )}

              {node.preview && (
                <span className="min-w-0 truncate font-mono text-[11px] text-fg-2">
                  {node.preview}
                </span>
              )}
            </button>

            <div className="flex shrink-0 items-center gap-1.5">
              {node.managed && (
                <span
                  className="inline-flex items-center gap-1 rounded bg-sky-500/15 px-1.5 py-0.5 text-[10px] font-medium text-sky-700 dark:text-sky-300"
                  title={t("settings.syncExtraPaths.jsonFilter.managedTooltip")}
                >
                  <Lock className="h-2.5 w-2.5" />
                  {t("settings.syncExtraPaths.jsonFilter.badgeManaged")}
                </span>
              )}
              {node.missingLocally && (
                <span
                  className="rounded bg-subtle px-1.5 py-0.5 text-[10px] font-medium text-fg-2 border border-border"
                  title={t(
                    "settings.syncExtraPaths.jsonFilter.missingLocallyTooltip",
                  )}
                >
                  {t("settings.syncExtraPaths.jsonFilter.badgeMissingLocally")}
                </span>
              )}
              {!node.managed && checkedState === false && (
                <span className="rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:text-amber-300">
                  {t("settings.syncExtraPaths.jsonFilter.badgeLocalOnly")}
                </span>
              )}
            </div>
          </div>

          {hasChildren && isExpanded && node.children && (
            <div>{renderNodes(node.children, depth + 1)}</div>
          )}
        </div>
      );
    });

  const canSave =
    !isSaving &&
    isInspectReady &&
    !(mode === "include" && effectiveDraftPaths.length === 0);

  return (
    <Dialog open={open} onOpenChange={handleDialogOpenChange}>
      <DialogContent
        zIndex="alert"
        className="max-w-xl max-h-[84vh] overflow-hidden"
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
              {t("settings.syncExtraPaths.jsonFilter.title", {
                root: rootLabel,
                path: entry?.path ?? "",
              })}
            </span>
          </DialogTitle>
          <DialogDescription className="space-y-1">
            <span className="block">
              {t("settings.syncExtraPaths.jsonFilter.description")}
            </span>
            {inspectResult?.resolvedPath && (
              <code className="block truncate rounded bg-subtle px-2 py-1 text-[11px] text-fg-2">
                {inspectResult.resolvedPath}
              </code>
            )}
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-shrink-0 flex-wrap items-center justify-between gap-2 border-y border-border bg-subtle px-6 py-2">
          <div
            role="radiogroup"
            aria-label={t("settings.syncExtraPaths.jsonFilter.modeLabel")}
            className="inline-flex rounded-md border border-border bg-app p-0.5 text-xs"
          >
            <button
              type="button"
              role="radio"
              aria-checked={mode === "exclude"}
              onClick={() => handleSwitchMode("exclude")}
              disabled={isSaving || !isInspectReady}
              className={cn(
                "rounded px-2.5 py-1 font-medium transition-colors",
                mode === "exclude"
                  ? "bg-surface text-fg-1 shadow-sm"
                  : "text-fg-2 hover:text-fg-1",
              )}
            >
              {t("settings.syncExtraPaths.jsonFilter.modeExclude")}
            </button>
            <button
              type="button"
              role="radio"
              aria-checked={mode === "include"}
              onClick={() => handleSwitchMode("include")}
              disabled={isSaving || !isInspectReady}
              className={cn(
                "rounded px-2.5 py-1 font-medium transition-colors",
                mode === "include"
                  ? "bg-surface text-fg-1 shadow-sm"
                  : "text-fg-2 hover:text-fg-1",
              )}
            >
              {t("settings.syncExtraPaths.jsonFilter.modeInclude")}
            </button>
          </div>

          <div className="flex items-center gap-1">
            {isInspectReady && selectableTopPaths.length > 0 && (
              <>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs"
                  onClick={handleSelectAll}
                  disabled={isSaving || !isInspectReady}
                >
                  {t("settings.syncExtraPaths.jsonFilter.selectAll")}
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs"
                  onClick={handleSelectNone}
                  disabled={isSaving || !isInspectReady}
                >
                  {t("settings.syncExtraPaths.jsonFilter.selectNone")}
                </Button>
              </>
            )}
            {allExpandableKeys.length > 0 && (
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="h-7 w-7"
                onClick={handleToggleExpandAll}
                title={
                  allExpanded
                    ? t("settings.syncExtraPaths.jsonFilter.collapseAll")
                    : t("settings.syncExtraPaths.jsonFilter.expandAll")
                }
                aria-label={
                  allExpanded
                    ? t("settings.syncExtraPaths.jsonFilter.collapseAll")
                    : t("settings.syncExtraPaths.jsonFilter.expandAll")
                }
              >
                {allExpanded ? (
                  <ChevronsDownUp className="h-3.5 w-3.5" />
                ) : (
                  <ChevronsUpDown className="h-3.5 w-3.5" />
                )}
              </Button>
            )}
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="h-7 w-7"
              onClick={() => void refetch()}
              disabled={isFetching}
              aria-label={t("settings.syncExtraPaths.jsonFilter.refresh")}
            >
              <RefreshCw
                className={cn("h-3.5 w-3.5", isFetching && "animate-spin")}
              />
            </Button>
          </div>
        </div>

        <div className="flex-auto min-h-0 overflow-y-auto px-6 py-3 space-y-2">
          <p className="text-[11px] text-fg-2">
            {mode === "exclude"
              ? t("settings.syncExtraPaths.jsonFilter.modeExcludeHint")
              : t("settings.syncExtraPaths.jsonFilter.modeIncludeHint")}
          </p>

          {inspectResult?.hasManagedFields && (
            <div className="flex items-start gap-2 rounded-md border border-sky-500/30 bg-sky-500/10 px-3 py-2 text-xs text-sky-800 dark:text-sky-200">
              <Info className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>
                {t("settings.syncExtraPaths.jsonFilter.managedNotice")}
              </span>
            </div>
          )}

          {inspectResult?.format === "yaml" && (
            <div className="flex items-start gap-2 rounded-md border border-border bg-subtle px-3 py-2 text-xs text-fg-2">
              <Info className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>
                {t("settings.syncExtraPaths.jsonFilter.yamlTopLevelNotice")}
              </span>
            </div>
          )}

          {inspectResult?.truncated && (
            <div className="rounded-md border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-200">
              {t("settings.syncExtraPaths.jsonFilter.truncatedNotice")}
            </div>
          )}

          {isLoading ? (
            <div className="flex items-center justify-center py-10">
              <Loader2 className="h-5 w-5 animate-spin text-fg-2" />
            </div>
          ) : inspectError ? (
            <div
              role="alert"
              className="flex flex-col items-center justify-center gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-4 py-6 text-center text-xs text-destructive"
            >
              <div className="flex items-center gap-1.5">
                <AlertCircle className="h-4 w-4 shrink-0" />
                <span>
                  {t("settings.syncExtraPaths.jsonFilter.loadFailed", {
                    error:
                      (inspectError as Error)?.message ?? String(inspectError),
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
          ) : (
            <>
              {inspectResult && !inspectResult.exists && (
                <div className="rounded-md border border-dashed border-border px-3 py-2.5 text-xs text-fg-2">
                  {t("settings.syncExtraPaths.jsonFilter.fileNotFound")}
                </div>
              )}

              {displayNodes.length === 0 ? (
                <div className="rounded-lg border border-dashed border-border px-4 py-8 text-center text-xs text-fg-2">
                  {t("settings.syncExtraPaths.jsonFilter.emptyObject")}
                </div>
              ) : (
                <div className="rounded-lg border border-border bg-surface py-1">
                  {renderNodes(displayNodes, 0)}
                </div>
              )}
            </>
          )}
        </div>

        <div className="flex-shrink-0 border-t border-border bg-subtle px-6 py-2.5 space-y-1.5">
          <div className="text-xs text-fg-2">
            {effectiveDraftPaths.length === 0
              ? mode === "exclude"
                ? t("settings.syncExtraPaths.jsonFilter.summarySyncAll")
                : t("settings.syncExtraPaths.jsonFilter.emptyIncludeError")
              : mode === "exclude"
                ? t("settings.syncExtraPaths.jsonFilter.summaryExclude", {
                    count: effectiveDraftPaths.length,
                  })
                : t("settings.syncExtraPaths.jsonFilter.summaryInclude", {
                    count: effectiveDraftPaths.length,
                  })}
          </div>

          {effectiveDraftPaths.length > 0 && (
            <div className="flex max-h-20 flex-wrap gap-1.5 overflow-y-auto">
              {effectiveDraftPaths.map((rulePath) => {
                const formatted = formatJsonPath(rulePath);
                return (
                  <span
                    key={encodeJsonPath(rulePath)}
                    className={cn(
                      "inline-flex items-center gap-1 rounded-full border px-2 py-0.5 font-mono text-[11px]",
                      mode === "exclude"
                        ? "border-amber-500/35 bg-amber-500/10 text-amber-800 dark:text-amber-200"
                        : "border-orange-500/35 bg-action-soft text-action-text",
                    )}
                  >
                    <span className="max-w-[240px] truncate" title={formatted}>
                      {formatted}
                    </span>
                    <button
                      type="button"
                      onClick={() => handleRemoveRuleChip(rulePath)}
                      disabled={isSaving}
                      className="rounded-full p-0.5 hover:bg-black/10 dark:hover:bg-white/10"
                      aria-label={t(
                        "settings.syncExtraPaths.jsonFilter.removeRule",
                        { path: formatted },
                      )}
                    >
                      <X className="h-2.5 w-2.5" />
                    </button>
                  </span>
                );
              })}
            </div>
          )}

          {submitError && (
            <p className="text-xs text-destructive" role="alert">
              {submitError}
            </p>
          )}
        </div>

        <DialogFooter className="flex-shrink-0 sm:justify-between">
          <div>
            {entry?.jsonFilter && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => void handleClearFilter()}
                disabled={isSaving}
              >
                {t("settings.syncExtraPaths.jsonFilter.clearFilter")}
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
              onClick={() => void handleSave()}
              disabled={!canSave}
            >
              {isSaving && (
                <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />
              )}
              {t("settings.syncExtraPaths.jsonFilter.save")}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
