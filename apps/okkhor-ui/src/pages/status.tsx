import { useEffect, useRef, useState, type ReactNode } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { listen } from "@tauri-apps/api/event";
import {
  BookOpenText,
  Download,
  Keyboard,
  Languages,
  Pause,
  Play,
  RefreshCw,
  Settings2,
} from "lucide-react";
import { toast } from "sonner";
import { api } from "../lib/ipc";
import { describeError, isDaemonUnavailable } from "../lib/errors";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "../components/ui/card";
import { Switch } from "../components/ui/switch";

function Row({ label, value }: { label: string; value: ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-4 py-2">
      <dt className="text-sm text-neutral-500 dark:text-neutral-400">{label}</dt>
      <dd className="text-sm font-medium">{value}</dd>
    </div>
  );
}

function LoadingSkeleton() {
  return (
    <div aria-label="Loading status" className="grid animate-pulse gap-3">
      {[0, 1, 2].map((key) => (
        <div
          key={key}
          className="h-20 rounded-lg bg-neutral-100 dark:bg-neutral-800"
        />
      ))}
    </div>
  );
}

function formatSize(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(0)} MB`;
}

function UpdateCard({ currentVersion }: { currentVersion: string }) {
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [progress, setProgress] = useState<{ downloaded: number; total: number } | null>(null);
  const [info, setInfo] = useState<import("../lib/ipc").UpdateInfo | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const unlisten = useRef<(() => void) | null>(null);

  useEffect(() => {
    let disposed = false;
    void listen<import("../lib/ipc").UpdateProgress>("okkhor:update-progress", (event) => {
      if (!disposed) setProgress(event.payload);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlisten.current = stop;
      })
      .catch(() => {
        // Outside Tauri (tests, browser preview) there is no event bridge.
      });
    return () => {
      disposed = true;
      unlisten.current?.();
    };
  }, []);

  const check = async () => {
    setChecking(true);
    setMessage(null);
    try {
      const latest = await api.checkUpdate();
      setInfo(latest);
    } catch (error) {
      toast.error(describeError(error));
    } finally {
      setChecking(false);
    }
  };

  const install = async () => {
    setInstalling(true);
    setProgress({ downloaded: 0, total: 1 });
    try {
      const text = await api.installUpdate();
      setMessage(text);
      toast.success(text);
    } catch (error) {
      toast.error(describeError(error));
    } finally {
      setInstalling(false);
    }
  };

  const percent =
    progress && progress.total > 0
      ? Math.min(100, Math.round((progress.downloaded / progress.total) * 100))
      : 0;

  return (
    <Card>
      <CardHeader>
        <CardTitle>Updates</CardTitle>
      </CardHeader>
      <CardContent className="grid gap-3">
        <dl className="divide-y divide-neutral-100 dark:divide-neutral-800">
          <Row label="Installed version" value={currentVersion} />
        </dl>
        {info?.update_available ? (
          <p className="text-sm text-neutral-600 dark:text-neutral-300">
            Version {info.latest_version} is available
            {(() => {
              const asset =
                info.install_kind === "installer"
                  ? info.models_present && info.installer_app
                    ? info.installer_app
                    : info.installer
                  : info.models_present && info.portable_app
                    ? info.portable_app
                    : info.portable;
              return asset ? ` (${formatSize(asset.size)})` : "";
            })()}
            . Updating keeps your learned words, settings and models on this PC.
          </p>
        ) : info && !info.update_available ? (
          <p className="text-sm text-neutral-600 dark:text-neutral-300">
            You are on the latest version.
          </p>
        ) : (
          <p className="text-sm text-neutral-600 dark:text-neutral-300">
            Checks GitHub Releases when you ask. Your learned words, settings
            and models stay on this PC across updates.
          </p>
        )}
        {installing && progress ? (
          <div className="grid gap-1" aria-label="Download progress">
            <div className="h-2 overflow-hidden rounded bg-neutral-200 dark:bg-neutral-800">
              <div
                className="h-full bg-teal-600 transition-[width]"
                style={{ width: `${percent}%` }}
              />
            </div>
            <p className="text-xs text-neutral-500 dark:text-neutral-400">
              Downloading… {percent}%
            </p>
          </div>
        ) : null}
        {message ? (
          <p className="text-sm text-neutral-600 dark:text-neutral-300">{message}</p>
        ) : null}
        <div className="flex flex-wrap gap-2">
          <Button
            variant="outline"
            disabled={checking || installing}
            onClick={() => void check()}
          >
            <RefreshCw aria-hidden="true" />
            {checking ? "Checking…" : "Check for updates"}
          </Button>
          {info?.update_available ? (
            <Button disabled={installing} onClick={() => void install()}>
              <Download aria-hidden="true" />
              {installing
                ? "Downloading…"
                : info.install_kind === "installer"
                  ? "Download and install"
                  : "Download portable update"}
            </Button>
          ) : null}
        </div>
      </CardContent>
    </Card>
  );
}

export default function StatusPage({ readOnly }: { readOnly: boolean }) {
  const queryClient = useQueryClient();
  const statusQuery = useQuery({
    queryKey: ["status"],
    queryFn: () => api.status(),
    retry: false,
  });

  const pauseMutation = useMutation({
    mutationFn: (paused: boolean) => api.setPaused(paused),
    onSuccess: (status) => {
      queryClient.setQueryData(["status"], status);
      toast.success(status.paused ? "Capture paused." : "Capture resumed.");
    },
    onError: (error) => toast.error(describeError(error)),
  });

  const modeMutation = useMutation({
    mutationFn: (next: "bangla" | "english") =>
      api.updateSettings({ input_mode: next }),
    onSuccess: (settings) => {
      queryClient.invalidateQueries({ queryKey: ["status"] });
      queryClient.invalidateQueries({ queryKey: ["settings"] });
      queryClient.invalidateQueries({ queryKey: ["quickbar"] });
      toast.success(
        settings.input_mode === "bangla"
          ? "Switched to Bangla."
          : "Switched to English.",
      );
    },
    onError: (error) => toast.error(describeError(error)),
  });

  if (statusQuery.isPending) {
    return <LoadingSkeleton />;
  }

  if (statusQuery.isError) {
    const unavailable = isDaemonUnavailable(statusQuery.error);
    return (
      <Card>
        <CardHeader>
          <CardTitle>Status unavailable</CardTitle>
        </CardHeader>
        <CardContent className="grid gap-3">
          <p className="text-sm text-neutral-600 dark:text-neutral-300">
            {unavailable
              ? "The daemon is not running, so live status cannot be shown. Typing in other apps is unaffected."
              : describeError(statusQuery.error)}
          </p>
          <div>
            <Button
              variant="outline"
              onClick={() => void statusQuery.refetch()}
              aria-label="Retry loading status"
            >
              Retry
            </Button>
          </div>
        </CardContent>
      </Card>
    );
  }

  const status = statusQuery.data;

  return (
    <div
      data-testid="page-status"
      className="grid min-w-0 items-start gap-4 md:grid-cols-2 [&>*]:min-w-0"
    >
      <div className="grid min-w-0 gap-4">
        <Card>
          <CardHeader>
            <CardTitle>Okkhor status</CardTitle>
          </CardHeader>
          <CardContent>
            <dl className="divide-y divide-neutral-100 dark:divide-neutral-800">
              <Row label="Daemon version" value={status.daemon_version} />
              <Row
                label="Capture"
                value={
                  <span className="flex items-center gap-2">
                    <Badge variant={status.paused ? "secondary" : "default"}>
                      {status.paused ? "Paused" : "Running"}
                    </Badge>
                    <Switch
                      checked={!status.paused}
                      disabled={readOnly || pauseMutation.isPending}
                      onCheckedChange={(checked) =>
                        pauseMutation.mutate(!checked)
                      }
                      aria-label={status.paused ? "Resume capture" : "Pause capture"}
                    />
                  </span>
                }
              />
              <Row
                label="Input mode"
                value={status.input_mode === "bangla" ? "Bangla" : "English"}
              />
              <Row label="Language / layout" value={`${status.language} / ${status.layout}`} />
              <Row
                label="Output encoding"
                value={status.output_encoding === "unicode" ? "Unicode" : "Bijoy"}
              />
            </dl>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Quick actions</CardTitle>
          </CardHeader>
          <CardContent className="grid grid-cols-2 gap-2">
            <Button
              variant="outline"
              className="justify-start"
              disabled={readOnly || pauseMutation.isPending}
              onClick={() => pauseMutation.mutate(!status.paused)}
            >
              {status.paused ? (
                <Play aria-hidden="true" />
              ) : (
                <Pause aria-hidden="true" />
              )}
              {status.paused ? "Resume capture" : "Pause capture"}
            </Button>
            <Button
              variant="outline"
              className="justify-start"
              disabled={readOnly || modeMutation.isPending}
              onClick={() =>
                modeMutation.mutate(
                  status.input_mode === "bangla" ? "english" : "bangla",
                )
              }
            >
              <Languages aria-hidden="true" />
              {status.input_mode === "bangla" ? "Switch to English" : "Switch to Bangla"}
            </Button>
            <Button
              variant="outline"
              className="justify-start"
              onClick={() => {
                window.location.hash = "#/words";
              }}
            >
              <BookOpenText aria-hidden="true" />
              Manage words
            </Button>
            <Button
              variant="outline"
              className="justify-start"
              onClick={() => {
                window.location.hash = "#/keyboard";
              }}
            >
              <Keyboard aria-hidden="true" />
              Keyboard map
            </Button>
            <Button
              variant="outline"
              className="col-span-2 justify-start"
              onClick={() => {
                window.location.hash = "#/settings";
              }}
            >
              <Settings2 aria-hidden="true" />
              Open settings
            </Button>
          </CardContent>
        </Card>
      </div>

      <div className="grid min-w-0 gap-4">
        <UpdateCard currentVersion={status.daemon_version} />

        <Card>
          <CardHeader>
            <CardTitle>Words and startup</CardTitle>
          </CardHeader>
          <CardContent>
            <dl className="divide-y divide-neutral-100 dark:divide-neutral-800">
              <Row label="Words stored" value={status.words_total} />
              <Row label="Autostart" value={status.autostart ? "On" : "Off"} />
            </dl>
          </CardContent>
        </Card>

        <Card>
          <CardContent className="flex items-start gap-3 pt-5 text-sm text-neutral-600 dark:text-neutral-300">
            {status.paused ? (
              <Pause className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            ) : (
              <Play className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            )}
            <p>
              This settings window is a separate process from typing. Closing it
              or losing the daemon connection never stops keystrokes in other
              apps.
            </p>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Getting started</CardTitle>
          </CardHeader>
          <CardContent className="grid gap-3 text-sm text-neutral-600 dark:text-neutral-300">
            <p>
              Type anywhere — the suggestion list follows the caret and never
              steals focus. The gestures that matter:
            </p>
            <dl className="grid gap-2">
              {[
                ["Space / Enter", "Commit the highlighted Bangla word (Enter adds no space)"],
                ["1–8 or ↑ ↓", "Pick a different candidate row"],
                ["Esc", "Cancel — your typed roman text stays untouched"],
                ["F9", "Switch Bangla / English"],
                ["Ctrl+Alt+Shift+P", "Pause or resume capture"],
                ["Tab", "Accept the English completion — or the grey next-word hint"],
                ["Click outside the card", "Dismiss it; typed text stays"],
              ].map(([key, action]) => (
                <div key={key} className="flex items-baseline gap-3">
                  <dt className="shrink-0 rounded border border-neutral-300 px-1.5 py-0.5 font-mono text-[11px] font-semibold dark:border-neutral-700">
                    {key}
                  </dt>
                  <dd>{action}</dd>
                </div>
              ))}
            </dl>
            <p>
              Full keyboard map is under <em>Keyboard map</em>. Bijoy output
              needs the SutonnyMJ font installed (see README-BETA §6) —
              Unicode works everywhere without it. Add your own roman → Bangla
              words in Words; they rank first and stay encrypted on this PC.
            </p>
          </CardContent>
        </Card>
      </div>
    </div>
  );
}
