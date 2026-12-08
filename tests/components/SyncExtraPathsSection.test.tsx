import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@testing-library/jest-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { isValidElement, type ReactNode } from "react";

import {
  SYNC_EXTRA_ROOTS,
  SyncExtraPathsSection,
} from "@/components/settings/SyncExtraPathsSection";
import { APP_IDS } from "@/config/appSpecs";
import type { SyncExtraPathEntry, SyncExtraRootInfo } from "@/types";
import zhLocale from "@/i18n/locales/zh.json";
import zhTwLocale from "@/i18n/locales/zh-TW.json";
import enLocale from "@/i18n/locales/en.json";
import deLocale from "@/i18n/locales/de.json";
import jaLocale from "@/i18n/locales/ja.json";
import koLocale from "@/i18n/locales/ko.json";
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
    t: (key: string, params?: Record<string, unknown>) =>
      params?.dir ? `${key}:${params.dir}` : key,
  }),
}));

vi.mock("@/components/shell/AppGlyph", () => ({
  AppGlyph: ({ app }: { app: string }) => (
    <span data-testid={`app-glyph-${app}`} />
  ),
}));

vi.mock("@/components/ui/button", () => ({
  Button: ({ children, ...props }: any) => (
    <button {...props}>{children}</button>
  ),
}));

vi.mock("@/components/ui/input", () => ({
  Input: (props: any) => <input {...props} />,
}));

vi.mock("@/components/ui/switch", () => ({
  Switch: ({ checked, onCheckedChange, ...props }: any) => (
    <button
      role="switch"
      aria-checked={checked}
      onClick={() => onCheckedChange?.(!checked)}
      {...props}
    />
  ),
}));

function extractText(node: ReactNode): string {
  if (typeof node === "string" || typeof node === "number") {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map(extractText).join("");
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

const { settingsApiMock } = vi.hoisted(() => ({
  settingsApiMock: {
    getSyncExtraPaths: vi.fn(),
    setSyncExtraPaths: vi.fn(),
    getSyncExtraRoots: vi.fn(),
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
  { id: "codebuddy", resolvedDir: "/home/user/.codebuddy" },
  { id: "zcode", resolvedDir: "/home/user/.zcode" },
  { id: "qoder", resolvedDir: "/home/user/.qoder" },
  { id: "qoder_cn", resolvedDir: "/home/user/.qoder-cn" },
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
    settingsApiMock.getSyncExtraRoots.mockReset();

    settingsApiMock.getSyncExtraPaths.mockResolvedValue([]);
    settingsApiMock.setSyncExtraPaths.mockImplementation(
      async (paths: SyncExtraPathEntry[]) => paths,
    );
    settingsApiMock.getSyncExtraRoots.mockResolvedValue(ALL_MOCK_ROOTS);
  });

  it("covers every AppId in order and defines i18n labels in all 8 locales", () => {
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
      ruLocale,
      trLocale,
    ];
    for (const locale of locales) {
      const rootLabels = locale.settings.syncExtraPaths.roots as Record<
        string,
        string
      >;
      for (const root of SYNC_EXTRA_ROOTS) {
        const key = root.labelKey.split(".").pop() ?? "";
        expect(rootLabels[key]).toBeTruthy();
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

  it("toggles and removes entries", async () => {
    settingsApiMock.getSyncExtraPaths.mockResolvedValue([
      { root: "agy_desktop", path: "global_workflows", enabled: true },
    ]);
    renderSection();

    await screen.findByText("global_workflows");
    fireEvent.click(screen.getByRole("switch"));

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "agy_desktop", path: "global_workflows", enabled: false },
      ]);
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.syncExtraPaths.removeItem",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenLastCalledWith([]);
    });
  });
});
