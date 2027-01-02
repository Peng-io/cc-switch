import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@testing-library/jest-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { forwardRef, isValidElement, type ReactNode } from "react";

import {
  SYNC_EXTRA_ROOTS,
  SyncExtraPathsSection,
} from "@/components/settings/SyncExtraPathsSection";
import { APP_IDS } from "@/config/appSpecs";
import type {
  SyncExtraBrowseResult,
  SyncExtraJsonInspectResult,
  SyncExtraPathEntry,
  SyncExtraRootInfo,
} from "@/types";
import zhLocale from "@/i18n/locales/zh.json";
import zhTwLocale from "@/i18n/locales/zh-TW.json";
import enLocale from "@/i18n/locales/en.json";
import deLocale from "@/i18n/locales/de.json";
import jaLocale from "@/i18n/locales/ja.json";
import koLocale from "@/i18n/locales/ko.json";
import ptBrLocale from "@/i18n/locales/pt-BR.json";
import ruLocale from "@/i18n/locales/ru.json";
import trLocale from "@/i18n/locales/tr.json";

const toastSuccessMock = vi.fn();
const toastErrorMock = vi.fn();

vi.mock("sonner", () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccessMock(...args),
    error: (...args: unknown[]) => toastErrorMock(...args),
  },
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, params?: Record<string, unknown>) => {
      if (params?.dir) return `${key}:${params.dir}`;
      if (params?.name) return `${key}:${params.name}`;
      if (params?.error && key.endsWith(".toggleLocalActiveFailed")) {
        return `${key}:${params.error}`;
      }
      if (
        params?.path &&
        (key.includes(".jsonFilter.") ||
          key.endsWith(".configureJsonFilter") ||
          key.endsWith(".toggleItem"))
      ) {
        return `${key}:${params.path}`;
      }
      if (
        params?.count !== undefined &&
        (key.includes(".jsonFilter.") ||
          key.endsWith(".filterBadgeExclude") ||
          key.endsWith(".filterBadgeInclude"))
      ) {
        return `${key}:${params.count}`;
      }
      return key;
    },
  }),
}));

vi.mock("@/components/shell/AppGlyph", () => ({
  AppGlyph: ({ app }: { app: string }) => (
    <span data-testid={`app-glyph-${app}`} />
  ),
}));

vi.mock("@/components/ui/button", () => ({
  Button: forwardRef<HTMLButtonElement, any>(({ children, ...props }, ref) => (
    <button ref={ref} {...props}>
      {children}
    </button>
  )),
}));

vi.mock("@/components/ui/input", () => ({
  Input: (props: any) => <input {...props} />,
}));

function extractText(node: ReactNode): string {
  if (typeof node === "string" || typeof node === "number") {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map(extractText).filter(Boolean).join(" ");
  }
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return extractText(node.props.children);
  }
  return "";
}

vi.mock("@/components/ui/select", () => ({
  Select: ({ value, onValueChange, children }: any) => (
    <select
      data-testid="sync-extra-root-select"
      value={value}
      onChange={(event) => onValueChange?.(event.target.value)}
    >
      {children}
    </select>
  ),
  SelectTrigger: ({ children }: any) => <>{children}</>,
  SelectValue: () => null,
  SelectContent: ({ children }: any) => <>{children}</>,
  SelectItem: ({ value, children }: any) => (
    <option value={value}>{extractText(children)}</option>
  ),
}));

vi.mock("@/components/ui/dialog", () => ({
  Dialog: ({ open, children }: any) =>
    open ? <div role="dialog">{children}</div> : null,
  DialogContent: ({ children }: any) => <div>{children}</div>,
  DialogHeader: ({ children }: any) => <div>{children}</div>,
  DialogTitle: ({ children }: any) => <h2>{children}</h2>,
  DialogDescription: ({ children }: any) => <p>{children}</p>,
  DialogFooter: ({ children }: any) => <div>{children}</div>,
}));

const { settingsApiMock } = vi.hoisted(() => ({
  settingsApiMock: {
    getSyncExtraPaths: vi.fn(),
    setSyncExtraPaths: vi.fn(),
    getDisabledSyncExtraPaths: vi.fn(),
    setSyncExtraPathLocalActive: vi.fn(),
    getSyncExtraRoots: vi.fn(),
    listSyncExtraRootEntries: vi.fn(),
    inspectSyncExtraJsonFields: vi.fn(),
  },
}));

vi.mock("@/lib/api", () => ({
  settingsApi: settingsApiMock,
}));

const ALL_MOCK_ROOTS: SyncExtraRootInfo[] = [
  { id: "claude", resolvedDir: "/home/user/.claude" },
  {
    id: "claude_desktop",
    resolvedDir: "/home/user/.config/Claude-3p/configLibrary",
  },
  { id: "codex", resolvedDir: "/home/user/.codex" },
  { id: "gemini", resolvedDir: "/home/user/.gemini" },
  { id: "grokbuild", resolvedDir: "/home/user/.grok" },
  { id: "grokbuild_desktop", resolvedDir: "/home/user/.cursor" },
  { id: "opencode", resolvedDir: "/home/user/.config/opencode" },
  { id: "openclaw", resolvedDir: "/home/user/.openclaw" },
  { id: "hermes", resolvedDir: "/home/user/.hermes" },
  { id: "pi", resolvedDir: "/home/user/.pi/agent" },
  { id: "mcode", resolvedDir: "/home/user/.minimax" },
  { id: "kimi", resolvedDir: "/home/user/.kimi-code" },
  { id: "dsh", resolvedDir: "/home/user/.dsh" },
  { id: "agy_cli", resolvedDir: "/home/user/.gemini/antigravity-cli" },
  { id: "agy_config", resolvedDir: "/home/user/.gemini/config" },
  { id: "agy_desktop", resolvedDir: "/home/user/.gemini/antigravity" },
  { id: "omp", resolvedDir: "/home/user/.omp/agent" },
  { id: "copilot", resolvedDir: "/home/user/.copilot" },
  { id: "workbuddy", resolvedDir: "/home/user/.workbuddy" },
  { id: "workbuddy_ai", resolvedDir: "/home/user/.workbuddy-ai" },
  { id: "codebuddy", resolvedDir: "/home/user/.codebuddy" },
  { id: "zcode", resolvedDir: "/home/user/.zcode" },
  { id: "qoder", resolvedDir: "/home/user/.qoder" },
  { id: "qoder_cn", resolvedDir: "/home/user/.qoder-cn" },
  { id: "stepcode", resolvedDir: "/home/user/.stepcode" },
];

function renderSection() {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });
  return render(
    <QueryClientProvider client={client}>
      <SyncExtraPathsSection />
    </QueryClientProvider>,
  );
}

describe("SyncExtraPathsSection", () => {
  beforeEach(() => {
    toastSuccessMock.mockReset();
    toastErrorMock.mockReset();
    settingsApiMock.getSyncExtraPaths.mockReset();
    settingsApiMock.setSyncExtraPaths.mockReset();
    settingsApiMock.getDisabledSyncExtraPaths.mockReset();
    settingsApiMock.setSyncExtraPathLocalActive.mockReset();
    settingsApiMock.getSyncExtraRoots.mockReset();
    settingsApiMock.listSyncExtraRootEntries.mockReset();
    settingsApiMock.inspectSyncExtraJsonFields.mockReset();

    settingsApiMock.getSyncExtraPaths.mockResolvedValue([]);
    settingsApiMock.setSyncExtraPaths.mockImplementation(
      async (paths: SyncExtraPathEntry[]) => paths,
    );
    settingsApiMock.getDisabledSyncExtraPaths.mockResolvedValue({});
    settingsApiMock.setSyncExtraPathLocalActive.mockResolvedValue({});
    settingsApiMock.getSyncExtraRoots.mockResolvedValue(ALL_MOCK_ROOTS);
    settingsApiMock.listSyncExtraRootEntries.mockResolvedValue({
      root: "claude",
      resolvedRootDir: "/home/user/.claude",
      currentDir: "",
      exists: true,
      truncated: false,
      entries: [],
    } satisfies SyncExtraBrowseResult);
    settingsApiMock.inspectSyncExtraJsonFields.mockResolvedValue({
      root: "claude",
      path: "settings.json",
      resolvedPath: "/home/user/.claude/settings.json",
      exists: true,
      hasManagedFields: false,
      truncated: false,
      nodes: [],
    } satisfies SyncExtraJsonInspectResult);
  });

  it("covers every AppId in order and defines i18n labels in all 9 locales", () => {
    const distinctAppsInOrder: string[] = [];
    for (const root of SYNC_EXTRA_ROOTS) {
      if (distinctAppsInOrder[distinctAppsInOrder.length - 1] !== root.app) {
        distinctAppsInOrder.push(root.app);
      }
    }
    expect(distinctAppsInOrder).toEqual(APP_IDS);
    expect(SYNC_EXTRA_ROOTS.map((r) => r.id)).toEqual(
      ALL_MOCK_ROOTS.map((r) => r.id),
    );

    const locales = [
      zhLocale,
      zhTwLocale,
      enLocale,
      deLocale,
      jaLocale,
      koLocale,
      ptBrLocale,
      ruLocale,
      trLocale,
    ];
    for (const locale of locales) {
      const syncExtra = locale.settings.syncExtraPaths as Record<
        string,
        unknown
      >;
      expect(syncExtra.browse).toBeTruthy();
      expect(syncExtra.emptyForRoot).toBeTruthy();
      expect(syncExtra.loadFailed).toBeTruthy();
      expect(syncExtra.toggleLocalActiveFailed).toBeTruthy();
      expect(syncExtra.statusActiveAndSync).toBeTruthy();
      expect(syncExtra.statusLocalOnly).toBeTruthy();
      expect(syncExtra.statusSyncOnly).toBeTruthy();
      expect(syncExtra.statusPaused).toBeTruthy();
      expect(syncExtra.optionLocalActive).toBeTruthy();
      expect(syncExtra.optionLocalActiveDesc).toBeTruthy();
      expect(syncExtra.optionCloudSync).toBeTruthy();
      expect(syncExtra.optionCloudSyncDesc).toBeTruthy();
      expect(syncExtra.filterFields).toBeTruthy();
      expect(syncExtra.filterBadgeExclude).toBeTruthy();
      expect(syncExtra.filterBadgeInclude).toBeTruthy();
      expect(syncExtra.configureJsonFilter).toBeTruthy();

      const rootLabels = syncExtra.roots as Record<string, string>;
      for (const root of SYNC_EXTRA_ROOTS) {
        const key = root.labelKey.split(".").pop() ?? "";
        expect(rootLabels[key]).toBeTruthy();
      }

      const pickerLabels = syncExtra.picker as Record<string, string>;
      for (const key of [
        "title",
        "description",
        "goUp",
        "breadcrumbLabel",
        "rootBreadcrumb",
        "refresh",
        "loadFailed",
        "rootNotFound",
        "emptyDir",
        "truncatedNotice",
        "selectItem",
        "removeChip",
        "selectedCount",
        "clearSelection",
        "confirmAdd",
        "badgeAdded",
        "badgeCoveredByParent",
        "badgeHasChild",
        "badgeSelectedParent",
        "badgeSymlink",
        "badgeInvalidName",
        "badgeSkillsSsot",
        "badgeSkillsSsotTooltip",
        "badgeContainsSkills",
        "badgeContainsSkillsTooltip",
        "hintPrompts",
        "hintPromptsTooltip",
        "hintMcp",
        "hintMcpTooltip",
        "hintUserFieldsOnly",
        "hintUserFieldsOnlyTooltip",
        "hintBuiltinConfig",
        "hintBuiltinConfigTooltip",
      ]) {
        expect(pickerLabels[key]).toBeTruthy();
      }

      const jsonFilterLabels = syncExtra.jsonFilter as Record<string, unknown>;
      for (const key of [
        "title",
        "description",
        "modeLabel",
        "modeExclude",
        "modeInclude",
        "modeExcludeHint",
        "modeIncludeHint",
        "selectAll",
        "selectNone",
        "expandAll",
        "collapseAll",
        "refresh",
        "managedNotice",
        "yamlTopLevelNotice",
        "truncatedNotice",
        "loadFailed",
        "fileNotFound",
        "emptyObject",
        "expandNode",
        "collapseNode",
        "toggleField",
        "badgeManaged",
        "managedTooltip",
        "badgeMissingLocally",
        "missingLocallyTooltip",
        "badgeLocalOnly",
        "typeObject",
        "typeArray",
        "summarySyncAll",
        "summaryExclude",
        "summaryInclude",
        "emptyIncludeError",
        "removeRule",
        "clearFilter",
        "save",
      ]) {
        expect(jsonFilterLabels[key]).toBeTruthy();
      }
      const jsonTypeLabels = jsonFilterLabels.type as Record<string, string>;
      for (const typeKey of ["string", "number", "boolean", "null"]) {
        expect(jsonTypeLabels[typeKey]).toBeTruthy();
      }
    }
  });

  it("renders all agent roots and adds normalized entries", async () => {
    renderSection();

    expect(
      await screen.findByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
      ),
    ).toBeInTheDocument();

    const select = screen.getByTestId(
      "sync-extra-root-select",
    ) as HTMLSelectElement;
    expect(select.options).toHaveLength(SYNC_EXTRA_ROOTS.length);

    fireEvent.change(select, { target: { value: "codex" } });
    expect(
      screen.getByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.codex",
      ),
    ).toBeInTheDocument();

    fireEvent.change(select, { target: { value: "workbuddy_ai" } });
    expect(
      screen.getByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.workbuddy-ai",
      ),
    ).toBeInTheDocument();

    fireEvent.change(select, { target: { value: "qoder_cn" } });
    expect(
      screen.getByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.qoder-cn",
      ),
    ).toBeInTheDocument();

    const input = screen.getByPlaceholderText(
      "settings.syncExtraPaths.pathPlaceholder",
    );
    fireEvent.change(input, { target: { value: "hooks\\guard.sh" } });
    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.add" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "qoder_cn", path: "hooks/guard.sh", enabled: true },
      ]);
    });
    expect(await screen.findByText("hooks/guard.sh")).toBeInTheDocument();
  });

  it("rejects traversal, absolute paths, and nested conflicts within the same root", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks", enabled: true },
    ]);
    renderSection();

    await screen.findByText("hooks");
    const input = screen.getByPlaceholderText(
      "settings.syncExtraPaths.pathPlaceholder",
    );
    const addButton = screen.getByRole("button", {
      name: "settings.syncExtraPaths.add",
    });

    fireEvent.change(input, { target: { value: "../secret" } });
    fireEvent.click(addButton);
    expect(
      screen.getByText("settings.syncExtraPaths.errors.traversal"),
    ).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "C:/Windows" } });
    fireEvent.click(addButton);
    expect(
      screen.getByText("settings.syncExtraPaths.errors.mustBeRelative"),
    ).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "hooks/guard.sh" } });
    fireEvent.click(addButton);
    expect(
      screen.getByText("settings.syncExtraPaths.errors.nested"),
    ).toBeInTheDocument();

    expect(settingsApiMock.setSyncExtraPaths).not.toHaveBeenCalled();
  });

  it("filters visible list by selected root and displays per-root counts in dropdown", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks", enabled: true },
      { root: "claude", path: ".mcp.json", enabled: true },
      { root: "codex", path: "rules", enabled: true },
      { root: "codex", path: "agents.md", enabled: false },
      { root: "agy_desktop", path: "global_workflows", enabled: false },
    ]);
    renderSection();

    // 默认选中 claude，仅显示 claude 下的条目
    expect(await screen.findByText("hooks")).toBeInTheDocument();
    expect(screen.getByText(".mcp.json")).toBeInTheDocument();
    expect(screen.queryByText("rules")).not.toBeInTheDocument();
    expect(screen.queryByText("global_workflows")).not.toBeInTheDocument();

    const select = screen.getByTestId(
      "sync-extra-root-select",
    ) as HTMLSelectElement;
    const optionTextByValue = new Map(
      Array.from(select.options).map((opt) => [opt.value, opt.textContent]),
    );
    expect(optionTextByValue.get("claude")).toBe(
      "settings.syncExtraPaths.roots.claude 2",
    );
    expect(optionTextByValue.get("codex")).toBe(
      "settings.syncExtraPaths.roots.codex 1/2",
    );
    expect(optionTextByValue.get("agy_desktop")).toBe(
      "settings.syncExtraPaths.roots.agyDesktop 0/1",
    );
    expect(optionTextByValue.get("gemini")).toBe(
      "settings.syncExtraPaths.roots.gemini",
    );

    // 切换到未配置任何路径的应用时显示该应用专属空态，不误报全局为空
    fireEvent.change(select, { target: { value: "gemini" } });
    expect(
      screen.getByText("settings.syncExtraPaths.emptyForRoot"),
    ).toBeInTheDocument();
    expect(screen.queryByText("hooks")).not.toBeInTheDocument();

    // 切换到 codex 仅显示 codex 的条目
    fireEvent.change(select, { target: { value: "codex" } });
    expect(screen.getByText("rules")).toBeInTheDocument();
    expect(screen.getByText("agents.md")).toBeInTheDocument();
    expect(screen.queryByText("hooks")).not.toBeInTheDocument();
  });

  it("toggles and removes entries in filtered view without affecting other roots", async () => {
    const user = userEvent.setup();
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks", enabled: true },
      { root: "agy_desktop", path: "global_workflows", enabled: true },
    ]);
    renderSection();

    expect(await screen.findByText("hooks")).toBeInTheDocument();
    expect(screen.queryByText("global_workflows")).not.toBeInTheDocument();

    const select = screen.getByTestId(
      "sync-extra-root-select",
    ) as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "agy_desktop" } });

    expect(await screen.findByText("global_workflows")).toBeInTheDocument();
    expect(screen.queryByText("hooks")).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:global_workflows",
      }),
    );
    const cloudCheckbox = await screen.findByRole("menuitemcheckbox", {
      name: /settings\.syncExtraPaths\.optionCloudSync/,
    });
    expect(cloudCheckbox).toHaveAttribute("aria-checked", "true");
    await user.click(cloudCheckbox);

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "claude", path: "hooks", enabled: true },
        { root: "agy_desktop", path: "global_workflows", enabled: false },
      ]);
    });

    await user.keyboard("{Escape}");

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.removeItem",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenLastCalledWith([
        { root: "claude", path: "hooks", enabled: true },
      ]);
    });
  });

  it("controls per-device local activation via dropdown checkboxes and renders all four status combinations", async () => {
    const user = userEvent.setup();
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks", enabled: true },
      { root: "claude", path: "local-notes.md", enabled: false },
      { root: "claude", path: "Hooks-Stashed/Guard.sh", enabled: true },
      { root: "claude", path: "paused.json", enabled: false },
    ]);
    settingsApiMock.getDisabledSyncExtraPaths.mockResolvedValue({
      claude: ["hooks-stashed/guard.sh", "paused.json"],
    });
    settingsApiMock.setSyncExtraPathLocalActive.mockImplementation(
      async (_root: string, path: string, active: boolean) => {
        if (path === "hooks" && !active) {
          return {
            claude: ["hooks", "hooks-stashed/guard.sh", "paused.json"],
          };
        }
        if (path === "hooks" && active) {
          return {
            claude: ["hooks-stashed/guard.sh", "paused.json"],
          };
        }
        throw new Error("File is locked by running process");
      },
    );

    renderSection();

    expect(await screen.findByText("hooks")).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:hooks",
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusActiveAndSync");
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:local-notes.md",
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusLocalOnly");
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:Hooks-Stashed/Guard.sh",
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusSyncOnly");
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:paused.json",
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusPaused");

    await user.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:hooks",
      }),
    );

    const localCheckbox = await screen.findByRole("menuitemcheckbox", {
      name: /settings\.syncExtraPaths\.optionLocalActive/,
    });
    const syncCheckbox = screen.getByRole("menuitemcheckbox", {
      name: /settings\.syncExtraPaths\.optionCloudSync/,
    });
    expect(localCheckbox).toHaveAttribute("aria-checked", "true");
    expect(syncCheckbox).toHaveAttribute("aria-checked", "true");

    // 取消勾选“本机生效”，菜单保持打开且勾选态立即更新为 false
    await user.click(localCheckbox);
    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPathLocalActive).toHaveBeenCalledWith(
        "claude",
        "hooks",
        false,
      );
    });
    await waitFor(() => {
      expect(localCheckbox).toHaveAttribute("aria-checked", "false");
    });
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:hooks",
        hidden: true,
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusSyncOnly");

    // 重新勾选“本机生效”，状态恢复为“已生效 · 云同步”
    await user.click(localCheckbox);
    await waitFor(() => {
      expect(
        settingsApiMock.setSyncExtraPathLocalActive,
      ).toHaveBeenLastCalledWith("claude", "hooks", true);
    });
    await waitFor(() => {
      expect(localCheckbox).toHaveAttribute("aria-checked", "true");
    });

    await user.keyboard("{Escape}");
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:hooks",
      }),
    ).toHaveTextContent("settings.syncExtraPaths.statusActiveAndSync");

    // 切换失败时展示错误提示且不篡改原有状态
    await user.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.toggleItem:local-notes.md",
      }),
    );
    await user.click(
      await screen.findByRole("menuitemcheckbox", {
        name: /settings\.syncExtraPaths\.optionLocalActive/,
      }),
    );
    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        "settings.syncExtraPaths.toggleLocalActiveFailed:File is locked by running process",
      );
    });
  });

  it("opens picker modal to browse folders, multi-select files/folders, and batch add", async () => {
    settingsApiMock.listSyncExtraRootEntries.mockImplementation(
      async (
        _root: string,
        subdir?: string,
      ): Promise<SyncExtraBrowseResult> => {
        if (subdir === "hooks") {
          return {
            root: "claude",
            resolvedRootDir: "/home/user/.claude",
            currentDir: "hooks",
            exists: true,
            truncated: false,
            entries: [
              {
                name: "guard.sh",
                relativePath: "hooks/guard.sh",
                kind: "file",
                sizeBytes: 256,
                selectable: true,
              },
            ],
          };
        }
        return {
          root: "claude",
          resolvedRootDir: "/home/user/.claude",
          currentDir: "",
          exists: true,
          truncated: false,
          entries: [
            {
              name: "hooks",
              relativePath: "hooks",
              kind: "dir",
              sizeBytes: null,
              selectable: true,
            },
            {
              name: "plugins",
              relativePath: "plugins",
              kind: "dir",
              sizeBytes: null,
              selectable: true,
            },
            {
              name: "skills",
              relativePath: "skills",
              kind: "dir",
              sizeBytes: null,
              selectable: false,
              disabledReason: "skills_ssot",
            },
            {
              name: ".mcp.json",
              relativePath: ".mcp.json",
              kind: "file",
              sizeBytes: 128,
              selectable: true,
            },
            {
              name: "linked-dir",
              relativePath: "linked-dir",
              kind: "symlink",
              sizeBytes: null,
              selectable: false,
              disabledReason: "symlink",
            },
          ],
        };
      },
    );

    renderSection();
    await screen.findByText(
      "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
    );

    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );

    expect(await screen.findByText(".mcp.json")).toBeInTheDocument();
    expect(
      screen.getByLabelText("settings.syncExtraPaths.picker.selectItem:skills"),
    ).toBeDisabled();
    expect(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:linked-dir",
      ),
    ).toBeDisabled();

    // 在根目录勾选文件
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:.mcp.json",
      ),
    );

    // 点击目录名进入 hooks 子目录并勾选子文件
    fireEvent.click(screen.getByRole("button", { name: "hooks" }));
    expect(await screen.findByText("guard.sh")).toBeInTheDocument();
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:guard.sh",
      ),
    );

    // 通过面包屑返回根目录，再勾选 plugins 和父目录 hooks（自动替代 hooks/guard.sh）
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.picker.rootBreadcrumb",
      }),
    );
    expect(await screen.findByText("plugins")).toBeInTheDocument();
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:plugins",
      ),
    );
    fireEvent.click(
      screen.getByLabelText("settings.syncExtraPaths.picker.selectItem:hooks"),
    );

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.picker.confirmAdd",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "claude", path: ".mcp.json", enabled: true },
        { root: "claude", path: "plugins", enabled: true },
        { root: "claude", path: "hooks", enabled: true },
      ]);
    });
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    });
    expect(screen.getByText(".mcp.json")).toBeInTheDocument();
    expect(screen.getByText("plugins")).toBeInTheDocument();
    expect(screen.getByText("hooks")).toBeInTheDocument();
  });

  it("disables existing or conflicting entries in picker and keeps modal open on save error", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks/guard.sh", enabled: true },
      { root: "claude", path: ".mcp.json", enabled: true },
    ]);
    settingsApiMock.listSyncExtraRootEntries.mockResolvedValue({
      root: "claude",
      resolvedRootDir: "/home/user/.claude",
      currentDir: "",
      exists: true,
      truncated: false,
      entries: [
        {
          name: "hooks",
          relativePath: "hooks",
          kind: "dir",
          sizeBytes: null,
          selectable: true,
        },
        {
          name: "plugins",
          relativePath: "plugins",
          kind: "dir",
          sizeBytes: null,
          selectable: true,
        },
        {
          name: ".mcp.json",
          relativePath: ".mcp.json",
          kind: "file",
          sizeBytes: 64,
          selectable: true,
        },
      ],
    } satisfies SyncExtraBrowseResult);
    settingsApiMock.setSyncExtraPaths.mockRejectedValueOnce(
      new Error("resolved overlap"),
    );

    renderSection();
    await screen.findByText("hooks/guard.sh");

    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );

    const hooksCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.picker.selectItem:hooks",
    );
    expect(hooksCheckbox).toBeDisabled();
    expect(
      screen.getByText("settings.syncExtraPaths.picker.badgeHasChild"),
    ).toBeInTheDocument();

    const mcpCheckbox = screen.getByLabelText(
      "settings.syncExtraPaths.picker.selectItem:.mcp.json",
    );
    expect(mcpCheckbox).toBeDisabled();
    expect(mcpCheckbox).toBeChecked();
    expect(
      screen.getByText("settings.syncExtraPaths.picker.badgeAdded"),
    ).toBeInTheDocument();

    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:plugins",
      ),
    );
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.picker.confirmAdd",
      }),
    );

    expect(await screen.findByText("resolved overlap")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  it("shows missing directory hint in picker when root does not exist locally", async () => {
    settingsApiMock.listSyncExtraRootEntries.mockResolvedValue({
      root: "claude",
      resolvedRootDir: "/home/user/.claude",
      currentDir: "",
      exists: false,
      truncated: false,
      entries: [],
    } satisfies SyncExtraBrowseResult);

    renderSection();
    await screen.findByText(
      "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
    );

    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );

    expect(
      await screen.findByText("settings.syncExtraPaths.picker.rootNotFound"),
    ).toBeInTheDocument();
  });

  it("disables mutations and displays retry alert when loading paths fails", async () => {
    settingsApiMock.getSyncExtraPaths
      .mockRejectedValueOnce(new Error("db locked"))
      .mockResolvedValueOnce([
        { root: "claude", path: "hooks", enabled: true },
      ]);

    renderSection();

    expect(
      await screen.findByText("settings.syncExtraPaths.loadFailed"),
    ).toBeInTheDocument();
    expect(
      screen.getByPlaceholderText("settings.syncExtraPaths.pathPlaceholder"),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "settings.syncExtraPaths.add" }),
    ).toBeDisabled();
    expect(settingsApiMock.setSyncExtraPaths).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "common.retry" }));

    expect(await screen.findByText("hooks")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "settings.syncExtraPaths.add" }),
    ).not.toBeDisabled();
  });

  it("resets picker state and does not fetch stale subdir after switching root", async () => {
    settingsApiMock.listSyncExtraRootEntries.mockImplementation(
      async (root: string, subdir?: string): Promise<SyncExtraBrowseResult> => {
        if (root === "claude" && subdir === "hooks") {
          return {
            root: "claude",
            resolvedRootDir: "/home/user/.claude",
            currentDir: "hooks",
            exists: true,
            truncated: false,
            entries: [
              {
                name: "guard.sh",
                relativePath: "hooks/guard.sh",
                kind: "file",
                sizeBytes: 64,
                selectable: true,
              },
            ],
          };
        }
        return {
          root: root as SyncExtraBrowseResult["root"],
          resolvedRootDir: `/home/user/.${root}`,
          currentDir: subdir ?? "",
          exists: true,
          truncated: false,
          entries: [
            {
              name: "hooks",
              relativePath: "hooks",
              kind: "dir",
              sizeBytes: null,
              selectable: true,
            },
          ],
        };
      },
    );

    renderSection();
    await screen.findByText(
      "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
    );

    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );
    fireEvent.click(await screen.findByRole("button", { name: "hooks" }));
    expect(await screen.findByText("guard.sh")).toBeInTheDocument();
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:guard.sh",
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "common.cancel" }));

    const select = screen.getByTestId(
      "sync-extra-root-select",
    ) as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "codex" } });

    settingsApiMock.listSyncExtraRootEntries.mockClear();
    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );

    expect(
      await screen.findByRole("button", { name: "hooks" }),
    ).toBeInTheDocument();
    expect(settingsApiMock.listSyncExtraRootEntries).toHaveBeenCalledWith(
      "codex",
      undefined,
    );
    expect(settingsApiMock.listSyncExtraRootEntries).not.toHaveBeenCalledWith(
      "codex",
      "hooks",
    );
    expect(screen.queryByText("hooks/guard.sh")).not.toBeInTheDocument();
  });

  it("displays built-in sync hints while keeping files selectable and allows entering contains_skills folders", async () => {
    settingsApiMock.listSyncExtraRootEntries.mockImplementation(
      async (
        _root: string,
        subdir?: string,
      ): Promise<SyncExtraBrowseResult> => {
        if (subdir === "config") {
          return {
            root: "claude",
            resolvedRootDir: "/home/user/.claude",
            currentDir: "config",
            exists: true,
            truncated: false,
            entries: [
              {
                name: "skills",
                relativePath: "config/skills",
                kind: "dir",
                sizeBytes: null,
                selectable: false,
                disabledReason: "skills_ssot",
              },
              {
                name: "mcp_config.json",
                relativePath: "config/mcp_config.json",
                kind: "file",
                sizeBytes: 256,
                selectable: true,
                managedHint: "mcp",
              },
            ],
          };
        }
        return {
          root: "claude",
          resolvedRootDir: "/home/user/.claude",
          currentDir: "",
          exists: true,
          truncated: false,
          entries: [
            {
              name: "config",
              relativePath: "config",
              kind: "dir",
              sizeBytes: null,
              selectable: false,
              disabledReason: "contains_skills",
            },
            {
              name: "CLAUDE.md",
              relativePath: "CLAUDE.md",
              kind: "file",
              sizeBytes: 512,
              selectable: true,
              managedHint: "prompts",
            },
            {
              name: "settings.json",
              relativePath: "settings.json",
              kind: "file",
              sizeBytes: 1024,
              selectable: true,
              managedHint: "user_fields_only",
            },
            {
              name: "auth.json",
              relativePath: "auth.json",
              kind: "file",
              sizeBytes: 256,
              selectable: true,
              managedHint: "builtin_config",
            },
          ],
        };
      },
    );

    renderSection();
    await screen.findByText(
      "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
    );

    fireEvent.click(
      screen.getByRole("button", { name: "settings.syncExtraPaths.browse" }),
    );

    const configCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.picker.selectItem:config",
    );
    expect(configCheckbox).toBeDisabled();
    expect(
      screen.getByText("settings.syncExtraPaths.picker.badgeContainsSkills"),
    ).toBeInTheDocument();

    const promptHint = screen.getByText(
      "settings.syncExtraPaths.picker.hintPrompts",
    );
    expect(promptHint).toHaveAttribute(
      "title",
      "settings.syncExtraPaths.picker.hintPromptsTooltip",
    );
    const userFieldsHint = screen.getByText(
      "settings.syncExtraPaths.picker.hintUserFieldsOnly",
    );
    expect(userFieldsHint).toHaveAttribute(
      "title",
      "settings.syncExtraPaths.picker.hintUserFieldsOnlyTooltip",
    );
    expect(
      screen.getByText("settings.syncExtraPaths.picker.hintBuiltinConfig"),
    ).toBeInTheDocument();

    const promptCheckbox = screen.getByLabelText(
      "settings.syncExtraPaths.picker.selectItem:CLAUDE.md",
    );
    expect(promptCheckbox).not.toBeDisabled();
    fireEvent.click(promptCheckbox);

    // 含 Skills 目录的父文件夹允许点击进入选择内部文件
    fireEvent.click(screen.getByRole("button", { name: /config/ }));
    expect(await screen.findByText("mcp_config.json")).toBeInTheDocument();
    expect(
      screen.getByText("settings.syncExtraPaths.picker.hintMcp"),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText("settings.syncExtraPaths.picker.selectItem:skills"),
    ).toBeDisabled();

    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.picker.selectItem:mcp_config.json",
      ),
    );
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.picker.confirmAdd",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "claude", path: "CLAUDE.md", enabled: true },
        { root: "claude", path: "config/mcp_config.json", enabled: true },
      ]);
    });
  });

  it("only offers JSON field filtering on .json entries and saves nested exclude rules", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "hooks", enabled: true },
      { root: "claude", path: "settings.json", enabled: true },
    ]);
    settingsApiMock.inspectSyncExtraJsonFields.mockResolvedValue({
      root: "claude",
      path: "settings.json",
      resolvedPath: "/home/user/.claude/settings.json",
      exists: true,
      hasManagedFields: false,
      truncated: false,
      nodes: [
        {
          key: "model",
          path: ["model"],
          valueKind: "string",
          preview: '"Gemini Pro"',
          managed: false,
        },
        {
          key: "trustedWorkspaces",
          path: ["trustedWorkspaces"],
          valueKind: "array",
          itemCount: 3,
          managed: false,
        },
        {
          key: "permissions",
          path: ["permissions"],
          valueKind: "object",
          itemCount: 2,
          managed: false,
          children: [
            {
              key: "allow",
              path: ["permissions", "allow"],
              valueKind: "array",
              itemCount: 1,
              managed: false,
            },
            {
              key: "localOnly",
              path: ["permissions", "localOnly"],
              valueKind: "array",
              itemCount: 1,
              managed: false,
            },
          ],
        },
      ],
    } satisfies SyncExtraJsonInspectResult);

    renderSection();
    await screen.findByText("settings.json");

    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:hooks",
      }),
    ).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:settings.json",
      }),
    );

    const trustedCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.jsonFilter.toggleField:trustedWorkspaces",
    );
    expect(trustedCheckbox).toBeChecked();
    fireEvent.click(trustedCheckbox);
    expect(trustedCheckbox).not.toBeChecked();

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.expandNode:permissions",
      }),
    );
    const localOnlyCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.jsonFilter.toggleField:permissions / localOnly",
    );
    fireEvent.click(localOnlyCheckbox);

    const permissionsCheckbox = screen.getByLabelText(
      "settings.syncExtraPaths.jsonFilter.toggleField:permissions",
    );
    expect(permissionsCheckbox).toHaveAttribute("aria-checked", "mixed");

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.save",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "claude", path: "hooks", enabled: true },
        {
          root: "claude",
          path: "settings.json",
          enabled: true,
          jsonFilter: {
            mode: "exclude",
            paths: [["permissions", "localOnly"], ["trustedWorkspaces"]],
          },
        },
      ]);
    });

    expect(
      await screen.findByText("settings.syncExtraPaths.filterBadgeExclude:2"),
    ).toBeInTheDocument();
  });

  it("locks managed fields, expands parent selections in include mode, and supports clearing filters", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      {
        root: "claude",
        path: "settings.json",
        enabled: true,
        jsonFilter: {
          mode: "exclude",
          paths: [["windowsOnlyKey"]],
        },
      },
    ]);
    settingsApiMock.inspectSyncExtraJsonFields.mockResolvedValue({
      root: "claude",
      path: "settings.json",
      resolvedPath: "/home/user/.claude/settings.json",
      exists: true,
      hasManagedFields: true,
      truncated: false,
      nodes: [
        {
          key: "env",
          path: ["env"],
          valueKind: "object",
          itemCount: 3,
          managed: false,
          children: [
            {
              key: "ANTHROPIC_AUTH_TOKEN",
              path: ["env", "ANTHROPIC_AUTH_TOKEN"],
              valueKind: "string",
              managed: true,
            },
            {
              key: "API_TIMEOUT_MS",
              path: ["env", "API_TIMEOUT_MS"],
              valueKind: "string",
              preview: '"3000000"',
              managed: false,
            },
            {
              key: "USE_BUILTIN_RIPGREP",
              path: ["env", "USE_BUILTIN_RIPGREP"],
              valueKind: "string",
              preview: '"0"',
              managed: false,
            },
          ],
        },
        {
          key: "hooks",
          path: ["hooks"],
          valueKind: "object",
          itemCount: 1,
          managed: false,
        },
      ],
    } satisfies SyncExtraJsonInspectResult);

    renderSection();
    await screen.findByText("settings.syncExtraPaths.filterBadgeExclude:1");

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:settings.json",
      }),
    );

    // 保留本地不存在的已保存规则键
    expect(
      await screen.findByText(
        "settings.syncExtraPaths.jsonFilter.badgeMissingLocally",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText("settings.syncExtraPaths.jsonFilter.managedNotice"),
    ).toBeInTheDocument();

    // 展开 env 验证托管字段被锁定
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.expandNode:env",
      }),
    );
    const managedCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.jsonFilter.toggleField:env / ANTHROPIC_AUTH_TOKEN",
    );
    expect(managedCheckbox).toBeDisabled();

    // 切换到仅同步模式：未选字段时保存按钮禁用
    fireEvent.click(
      screen.getByRole("radio", {
        name: "settings.syncExtraPaths.jsonFilter.modeInclude",
      }),
    );
    const saveButton = screen.getByRole("button", {
      name: "settings.syncExtraPaths.jsonFilter.save",
    });
    expect(saveButton).toBeDisabled();

    // 勾选父节点 env 后取消单个子键 USE_BUILTIN_RIPGREP，应自动展开为非托管兄弟键 API_TIMEOUT_MS
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.jsonFilter.toggleField:env",
      ),
    );
    fireEvent.click(
      screen.getByLabelText(
        "settings.syncExtraPaths.jsonFilter.toggleField:env / USE_BUILTIN_RIPGREP",
      ),
    );
    expect(saveButton).not.toBeDisabled();
    fireEvent.click(saveButton);

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        {
          root: "claude",
          path: "settings.json",
          enabled: true,
          jsonFilter: {
            mode: "include",
            paths: [["env", "API_TIMEOUT_MS"]],
          },
        },
      ]);
    });

    expect(
      await screen.findByText("settings.syncExtraPaths.filterBadgeInclude:1"),
    ).toBeInTheDocument();

    // 再次打开并清除筛选
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:settings.json",
      }),
    );
    fireEvent.click(
      await screen.findByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.clearFilter",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenLastCalledWith([
        { root: "claude", path: "settings.json", enabled: true },
      ]);
    });
  });

  it("does not attach virtual children under a managed parent node when legacy rules contain nested paths", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      {
        root: "qoder",
        path: "settings.json",
        enabled: true,
        jsonFilter: {
          mode: "exclude",
          paths: [["mcpServers", "example_server"], ["permissions"]],
        },
      },
    ]);
    settingsApiMock.inspectSyncExtraJsonFields.mockResolvedValue({
      root: "qoder",
      path: "settings.json",
      resolvedPath: "/home/user/.qoder/settings.json",
      exists: true,
      hasManagedFields: true,
      truncated: false,
      nodes: [
        {
          key: "mcpServers",
          path: ["mcpServers"],
          valueKind: "object",
          itemCount: 2,
          managed: true,
          children: [],
        },
        {
          key: "permissions",
          path: ["permissions"],
          valueKind: "object",
          itemCount: 1,
          managed: false,
          children: [],
        },
      ],
    } satisfies SyncExtraJsonInspectResult);

    renderSection();
    const select = await screen.findByTestId("sync-extra-root-select");
    fireEvent.change(select, { target: { value: "qoder" } });

    fireEvent.click(
      await screen.findByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:settings.json",
      }),
    );

    const managedCheckbox = await screen.findByLabelText(
      "settings.syncExtraPaths.jsonFilter.toggleField:mcpServers",
    );
    expect(managedCheckbox).toBeDisabled();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.expandNode:mcpServers",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(
        "settings.syncExtraPaths.jsonFilter.badgeMissingLocally",
      ),
    ).not.toBeInTheDocument();
  });

  it("enables field filtering for TOML, JSONC, YAML, and Dotenv files and displays YAML top-level notice", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: "config.toml", enabled: true },
      { root: "claude", path: "opencode.jsonc", enabled: true },
      { root: "claude", path: ".env", enabled: true },
      { root: "claude", path: "config.yaml", enabled: true },
      { root: "claude", path: "notes.md", enabled: true },
    ]);
    settingsApiMock.inspectSyncExtraJsonFields.mockResolvedValue({
      root: "claude",
      path: "config.yaml",
      resolvedPath: "/home/user/.claude/config.yaml",
      format: "yaml",
      supportsNested: false,
      exists: true,
      hasManagedFields: true,
      truncated: false,
      nodes: [
        {
          key: "mcp_servers",
          path: ["mcp_servers"],
          valueKind: "object",
          itemCount: 1,
          managed: true,
          children: [],
        },
        {
          key: "agent",
          path: ["agent"],
          valueKind: "object",
          itemCount: 2,
          managed: false,
          children: [],
        },
      ],
    } satisfies SyncExtraJsonInspectResult);

    renderSection();

    expect(
      await screen.findByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:config.toml",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:opencode.jsonc",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:.env",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:notes.md",
      }),
    ).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:config.yaml",
      }),
    );

    expect(
      await screen.findByText(
        "settings.syncExtraPaths.jsonFilter.yamlTopLevelNotice",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText(
        "settings.syncExtraPaths.jsonFilter.toggleField:mcp_servers",
      ),
    ).toBeDisabled();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.expandAll",
      }),
    ).not.toBeInTheDocument();
  });

  it("hides filter button for dot-only filenames, drops legacy nested paths on single-level formats, and guards mode switch and error states", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "claude", path: ".json", enabled: true },
      { root: "claude", path: "sub/.toml", enabled: true },
      {
        root: "claude",
        path: "settings.json",
        enabled: true,
        jsonFilter: {
          mode: "exclude",
          paths: [["windowsLocalSecret"]],
        },
      },
      {
        root: "claude",
        path: "config.yaml",
        enabled: true,
        jsonFilter: {
          mode: "exclude",
          paths: [["agent", "max_turns"], ["ui"]],
        },
      },
      { root: "claude", path: "broken.json", enabled: true },
    ]);
    settingsApiMock.setSyncExtraPaths.mockImplementation(async (next) => next);
    settingsApiMock.inspectSyncExtraJsonFields.mockImplementation(
      async (_root, path): Promise<SyncExtraJsonInspectResult> => {
        if (path === "broken.json") {
          throw new Error("parse error");
        }
        if (path === "config.yaml") {
          return {
            root: "claude",
            path,
            resolvedPath: "/home/user/.claude/config.yaml",
            format: "yaml",
            supportsNested: false,
            exists: true,
            hasManagedFields: false,
            truncated: false,
            nodes: [
              {
                key: "agent",
                path: ["agent"],
                valueKind: "object",
                itemCount: 1,
                managed: false,
                children: [],
              },
              {
                key: "ui",
                path: ["ui"],
                valueKind: "object",
                itemCount: 1,
                managed: false,
                children: [],
              },
            ],
          };
        }
        return {
          root: "claude",
          path,
          resolvedPath: "/home/user/.claude/settings.json",
          format: "json",
          supportsNested: true,
          exists: true,
          hasManagedFields: false,
          truncated: false,
          nodes: [
            {
              key: "theme",
              path: ["theme"],
              valueKind: "string",
              preview: '"dark"',
              managed: false,
              children: [],
            },
          ],
        };
      },
    );

    renderSection();

    // 纯后缀隐藏文件（.json / sub/.toml）不显示字段筛选按钮
    expect(await screen.findByText(".json")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:.json",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:sub/.toml",
      }),
    ).not.toBeInTheDocument();

    // 1. 切换模式后点「全选」，不会把原排除模式中的本地缺失键反向写入 include 白名单
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:settings.json",
      }),
    );
    expect(await screen.findByText("theme")).toBeInTheDocument();
    expect(screen.getAllByText("windowsLocalSecret").length).toBeGreaterThan(0);
    fireEvent.click(
      screen.getByRole("radio", {
        name: "settings.syncExtraPaths.jsonFilter.modeInclude",
      }),
    );
    expect(screen.queryByText("windowsLocalSecret")).not.toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.selectAll",
      }),
    );
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.save",
      }),
    );
    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalled();
    });
    const savedAfterSwitch =
      settingsApiMock.setSyncExtraPaths.mock.calls[0][0].find(
        (e: { path: string }) => e.path === "settings.json",
      );
    expect(savedAfterSwitch.jsonFilter).toEqual({
      mode: "include",
      paths: [["theme"]],
    });

    // 2. 单层格式（YAML supportsNested: false）不挂载历史嵌套路径，保存时仅保留顶层路径
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:config.yaml",
      }),
    );
    expect(
      await screen.findByText(
        "settings.syncExtraPaths.jsonFilter.yamlTopLevelNotice",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.expandNode:agent",
      }),
    ).not.toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.save",
      }),
    );
    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledTimes(2);
    });
    const savedYaml = settingsApiMock.setSyncExtraPaths.mock.calls[1][0].find(
      (e: { path: string }) => e.path === "config.yaml",
    );
    expect(savedYaml.jsonFilter).toEqual({
      mode: "exclude",
      paths: [["ui"]],
    });

    // 3. 检视失败时禁用保存与模式切换按钮
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.configureJsonFilter:broken.json",
      }),
    );
    expect(
      await screen.findByText("settings.syncExtraPaths.jsonFilter.loadFailed"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.jsonFilter.save",
      }),
    ).toBeDisabled();
    expect(
      screen.getByRole("radio", {
        name: "settings.syncExtraPaths.jsonFilter.modeInclude",
      }),
    ).toBeDisabled();
  });
});
