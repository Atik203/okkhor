import { beforeEach, describe, expect, test, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import SettingsPage from "../pages/settings";
import type { FontInfo } from "../lib/ipc";

const invokeMock = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const SETTINGS = {
  schema: 1,
  language: "bn",
  layout: "avro",
  input_mode: "bangla",
  output_encoding: "unicode",
  theme: "system",
  accent: "teal",
  font_scale: 1,
  font_family: null,
  font_unicode: "kalpurush",
  font_bijoy: "sutonnymj",
  popup_enabled: true,
  popup_max_items: 8,
  english_suggestions: true,
  inline_preedit: true,
  toggle_hotkey: "F9",
  pause_hotkey: "Ctrl+Alt+Shift+P",
  show_toggle_toast: true,
  toggle_sound: true,
  quickbar_visible: true,
  quickbar_collapsed: false,
  quickbar_x: null,
  quickbar_y: null,
  quickbar_opacity: 0.9,
  autostart: false,
  learning_enabled: true,
  word_manager_page_size: 50,
  ai_enabled: false,
  speech_enabled: false,
};

function renderPage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <SettingsPage readOnly={false} />
    </QueryClientProvider>,
  );
}

describe("fonts card", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  test("shows bundled font status and installs/uninstalls per user", async () => {
    const fonts: FontInfo[] = [
      {
        file_name: "kalpurush.ttf",
        family: "Kalpurush",
        role: "unicode-ui",
        staged: true,
        installed: false,
      },
      {
        file_name: "SutonnyMJ Regular.ttf",
        family: "SutonnyMJ",
        role: "bijoy-ansi",
        staged: true,
        installed: false,
      },
    ];
    invokeMock.mockImplementation((command: string, args?: Record<string, unknown>) => {
      switch (command) {
        case "ipc_get_settings":
          return Promise.resolve({ ...SETTINGS });
        case "ipc_list_layouts":
          return Promise.resolve([{ code: "avro", name: "Avro" }]);
        case "ipc_ai_status":
          return Promise.resolve({
            enabled: false,
            provider: "disabled",
            key_present: false,
            breaker_state: "closed",
            active_jobs: 0,
          });
        case "fonts_status":
          return Promise.resolve(fonts.map((font) => ({ ...font })));
        case "fonts_install":
          for (const font of fonts) {
            font.installed = true;
          }
          return Promise.resolve({ installed: 2, already_installed: 0, failed: [] });
        case "fonts_uninstall": {
          const target = fonts.find((font) => font.file_name === args?.name);
          if (target) {
            target.installed = false;
          }
          return Promise.resolve({
            removed_file: true,
            removed_registration: true,
            removed_resource: true,
          });
        }
        default:
          return Promise.reject({ code: "daemon_unavailable", message: "down" });
      }
    });
    renderPage();
    const list = await screen.findByRole("list", { name: "Bundled fonts" });
    expect(within(list).getByText("Kalpurush")).toBeInTheDocument();
    expect(within(list).getAllByText("Not installed")).toHaveLength(2);

    fireEvent.click(screen.getByRole("button", { name: "Install bundled fonts" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("fonts_install"),
    );
    await waitFor(() =>
      expect(within(list).getAllByText("Installed")).toHaveLength(2),
    );
    expect(screen.getByRole("button", { name: "Reinstall fonts" })).toBeInTheDocument();

    fireEvent.click(within(list).getAllByRole("button", { name: "Uninstall" })[0]);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("fonts_uninstall", {
        name: "kalpurush.ttf",
      }),
    );
    await waitFor(() =>
      expect(within(list).getAllByText("Not installed")).toHaveLength(1),
    );
  });
});
