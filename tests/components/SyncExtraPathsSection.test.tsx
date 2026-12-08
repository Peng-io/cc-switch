import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@testing-library/jest-dom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";

import { SyncExtraPathsSection } from "@/components/settings/SyncExtraPathsSection";
import type { SyncExtraPathEntry } from "@/types";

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
    <option value={value}>{children}</option>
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
    settingsApiMock.getSyncExtraRoots.mockResolvedValue([
      { id: "claude", resolvedDir: "/home/user/.claude" },
      { id: "agy_cli", resolvedDir: "/home/user/.gemini/antigravity-cli" },
      { id: "agy_config", resolvedDir: "/home/user/.gemini/config" },
      { id: "codebuddy", resolvedDir: "/home/user/.codebuddy" },
      { id: "qoder", resolvedDir: "/home/user/.qoder" },
    ]);
  });

  it("renders all five roots and adds normalized entries", async () => {
    renderSection();

    expect(
      await screen.findByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.claude",
      ),
    ).toBeInTheDocument();

    const select = screen.getByTestId(
      "sync-extra-root-select",
    ) as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "qoder" } });
    expect(
      screen.getByText(
        "settings.syncExtraPaths.resolvedRoot:/home/user/.qoder",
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
        { root: "qoder", path: "hooks/guard.sh", enabled: true },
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
      { root: "agy_cli", path: "statusline.exe", enabled: true },
    ]);
    renderSection();

    await screen.findByText("statusline.exe");
    fireEvent.click(screen.getByRole("switch"));

    await waitFor(() => {
      expect(settingsApiMock.setSyncExtraPaths).toHaveBeenCalledWith([
        { root: "agy_cli", path: "statusline.exe", enabled: false },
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
