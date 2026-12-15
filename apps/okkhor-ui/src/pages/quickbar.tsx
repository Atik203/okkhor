import * as React from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { listen } from "@tauri-apps/api/event";
import {
  PhysicalPosition,
  LogicalSize,
  getCurrentWindow,
} from "@tauri-apps/api/window";
import {
  ChevronRight,
  EyeOff,
  Keyboard as KeyboardIcon,
  Languages,
  Pause,
  Play,
  Plus,
  Power,
  RotateCw,
  Settings,
} from "lucide-react";
import { api, type QuickbarSnapshot } from "../lib/ipc";
import { describeError, isDaemonUnavailable } from "../lib/errors";
import { cn } from "../lib/utils";

/**
 * Compact quick control bar (`#/quickbar`, ADR 0014 §5). Lives in the second
 * Tauri window: a horizontal pill, collapsible to a 44x44 orb, resizable
 * 320-720 px, and hideable to the tray. Never renders user text - only static
 * mode/encoding labels - and never captures keystrokes.
 *
 * Dragging is manual (pointer capture + setPosition) rather than
 * `data-tauri-drag-region`: Windows' modal move loop does not start reliably
 * for a `WS_EX_NOACTIVATE` window, but explicit positioning does and never
 * activates the bar. Every control is a real button; only the grip and the
 * empty spacer start a drag.
 */

const WIDTH_KEY = "okkhor.quickbar.width";
const MIN_WIDTH = 440;
const MAX_WIDTH = 600;
const DEFAULT_WIDTH = 480;
const BAR_HEIGHT = 52;

/** Remembered bar width, clamped to the resizable range. */
function storedBarWidth(): number {
  try {
    const raw = window.localStorage.getItem(WIDTH_KEY);
    const value = Number(raw);
    if (raw && Number.isFinite(value)) {
      // The bar gained encoding/keyboard/hide controls in 1.0.3: widen
      // narrower saved widths once instead of clipping them.
      if (value < 440) {
        return DEFAULT_WIDTH;
      }
      return Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, Math.round(value)));
    }
  } catch {
    // Storage disabled: the default width still applies.
  }
  return DEFAULT_WIDTH;
}

/** Resize the expanded bar back to the remembered width (after mount or
 * after the shell re-expanded it at the default size). */
function applyStoredBarWidth(): Promise<void> {
  const stored = storedBarWidth();
  if (Math.abs(window.innerWidth - stored) <= 1) {
    return Promise.resolve();
  }
  return getCurrentWindow()
    .setSize(new LogicalSize(stored, BAR_HEIGHT))
    .catch(() => undefined);
}
function useSnapshot() {
  const query = useQuery({
    queryKey: ["quickbar"],
    // A hung pipe must never leave the bar as an empty grey shell: fail fast
    // and show the offline state, then keep retrying on the interval below.
    queryFn: () =>
      Promise.race([
        api.quickbarState(),
        new Promise<never>((_, reject) =>
          window.setTimeout(
            () => reject(new Error("quickbar_state timeout")),
            2_000,
          ),
        ),
      ]),
    retry: false,
    refetchOnWindowFocus: false,
    staleTime: 5_000,
    // Mode can change outside the bar (F9 hotkey, tray); re-sync cheaply.
    // While the engine is starting, retry faster so the bar lights up as soon
    // as the pipe answers (it is a local connect, not a network call).
    refetchInterval: (probe) => (probe.state.status === "error" ? 1_500 : 5_000),
  });

  // The settings window normally starts the engine; a bar-only launch can
  // arrive first. Ask the shell to start it once, then let the probe above
  // recover the bar without a click.
  const ensured = React.useRef(false);
  const refetch = query.refetch;
  React.useEffect(() => {
    if (ensured.current || !query.isError) {
      return;
    }
    ensured.current = true;
    if (!isDaemonUnavailable(query.error)) {
      return;
    }
    void api
      .ensureDaemon()
      .catch(() => undefined)
      .finally(() => void refetch());
  }, [query.isError, query.error, refetch]);

  return query;
}

function useApplySnapshot() {
  const queryClient = useQueryClient();
  return (snapshot: QuickbarSnapshot) => {
    queryClient.setQueryData(["quickbar"], snapshot);
  };
}

/**
 * Lock the page canvas to the window while the bar is mounted: full-bleed,
 * no margin/padding, no scrollbars, transparent background. Restored on
 * unmount so the normal Settings UI is untouched.
 */
function useLockCanvas() {
  React.useEffect(() => {
    const html = document.documentElement;
    const body = document.body;
    const root = document.getElementById("root");
    const prev = {
      html: html.getAttribute("style") ?? "",
      body: body.getAttribute("style") ?? "",
      root: root?.getAttribute("style") ?? null,
    };
    const lock =
      "width:100%;height:100%;margin:0;padding:0;overflow:hidden;background:transparent;";
    html.setAttribute("style", `${prev.html};${lock}`);
    body.setAttribute("style", `${prev.body};${lock}`);
    root?.setAttribute("style", `${prev.root ?? ""};${lock}`);
    return () => {
      if (prev.html) {
        html.setAttribute("style", prev.html);
      } else {
        html.removeAttribute("style");
      }
      if (prev.body) {
        body.setAttribute("style", prev.body);
      } else {
        body.removeAttribute("style");
      }
      if (root) {
        if (prev.root) {
          root.setAttribute("style", prev.root);
        } else {
          root.removeAttribute("style");
        }
      }
    };
  }, []);
}

/** Manual window drag that works on a non-activating window. */
function useBarDrag() {
  const win = React.useMemo(() => getCurrentWindow(), []);
  const drag = React.useRef<{
    x0: number;
    y0: number;
    ox: number;
    oy: number;
    scale: number;
    ready: boolean;
    moved: boolean;
    last: number;
  } | null>(null);
  const [dragging, setDragging] = React.useState(false);

  const begin = React.useCallback(
    (event: React.PointerEvent<HTMLElement>) => {
      if (event.button !== 0 || !event.isPrimary) {
        return;
      }
      event.preventDefault();
      event.currentTarget.setPointerCapture?.(event.pointerId);
      drag.current = {
        x0: event.screenX,
        y0: event.screenY,
        ox: 0,
        oy: 0,
        scale: window.devicePixelRatio || 1,
        ready: false,
        moved: false,
        last: 0,
      };
      setDragging(true);
      void win
        .outerPosition()
        .then((position) => {
          if (drag.current) {
            drag.current.ox = position.x;
            drag.current.oy = position.y;
            drag.current.ready = true;
          }
        })
        .catch(() => {
          drag.current = null;
          setDragging(false);
        });
    },
    [win],
  );

  const move = React.useCallback(
    (event: React.PointerEvent<HTMLElement>) => {
      const state = drag.current;
      if (!state || !state.ready) {
        return;
      }
      const now = performance.now();
      if (now - state.last < 16) {
        return;
      }
      state.last = now;
      const dx = (event.screenX - state.x0) * state.scale;
      const dy = (event.screenY - state.y0) * state.scale;
      if (!state.moved && Math.hypot(dx, dy) < 3) {
        return;
      }
      state.moved = true;
      void win
        .setPosition(
          new PhysicalPosition(
            Math.round(state.ox + dx),
            Math.round(state.oy + dy),
          ),
        )
        .catch(() => undefined);
    },
    [win],
  );

  const end = React.useCallback((event: React.PointerEvent<HTMLElement>) => {
    const state = drag.current;
    drag.current = null;
    setDragging(false);
    try {
      event.currentTarget.releasePointerCapture(event.pointerId);
    } catch {
      // Capture may already be gone after a window move; nothing to release.
    }
    if (state?.moved) {
      void api.quickbarSavePosition().catch(() => undefined);
    }
  }, []);

  const cancel = React.useCallback(() => {
    drag.current = null;
    setDragging(false);
  }, []);

  return { dragging, begin, move, end, cancel };
}


function Chip({
  label,
  title,
  onClick,
  disabled,
  active,
  icon,
}: {
  label: string;
  title: string;
  onClick: () => void;
  disabled?: boolean;
  active?: boolean;
  icon: React.ReactNode;
}) {
  return (
    <button
      type="button"
      title={title}
      aria-label={title}
      disabled={disabled}
      onClick={onClick}
      className={cn(
        "flex h-8 shrink-0 items-center justify-center gap-1.5 whitespace-nowrap rounded-full px-3 font-semibold text-[13px]",
        "border border-neutral-300 bg-white text-neutral-800",
        "transition hover:bg-neutral-100 active:scale-95 disabled:cursor-not-allowed disabled:opacity-50 disabled:active:scale-100",
        "dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-100 dark:hover:bg-neutral-800",
        active &&
          "border-teal-600 bg-teal-50 text-teal-800 dark:border-teal-500 dark:bg-teal-950/60 dark:text-teal-100",
      )}
    >
      <span className="[&>svg]:size-4">{icon}</span>
      <span>{label}</span>
    </button>
  );
}

function IconButton({
  title,
  onClick,
  disabled,
  children,
  pressed,
  danger,
}: {
  title: string;
  onClick: () => void;
  disabled?: boolean;
  children: React.ReactNode;
  pressed?: boolean;
  danger?: boolean;
}) {
  return (
    <button
      type="button"
      title={title}
      aria-label={title}
      aria-pressed={pressed}
      disabled={disabled}
      onClick={onClick}
      className={cn(
        "flex size-8 shrink-0 items-center justify-center rounded-full",
        "border border-neutral-300 bg-white text-neutral-700",
        "transition hover:bg-neutral-100 active:scale-95 disabled:cursor-not-allowed disabled:opacity-50 disabled:active:scale-100",
        "dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-200 dark:hover:bg-neutral-800",
        pressed &&
          "border-teal-600 bg-teal-50 text-teal-800 dark:border-teal-500 dark:bg-teal-950/50 dark:text-teal-200",
        danger &&
          "border-red-500 bg-red-50 text-red-700 hover:bg-red-100 dark:border-red-500 dark:bg-red-950/60 dark:text-red-200 dark:hover:bg-red-900/60",
        "[&>svg]:size-4",
      )}
    >
      {children}
    </button>
  );
}

/** Dedicated drag surfaces: the grip strip and the empty spacer. */
function DragGrip({
  dragging,
  handlers,
  onCollapse,
}: {
  dragging: boolean;
  handlers: Pick<ReturnType<typeof useBarDrag>, "begin" | "move" | "end" | "cancel">;
  onCollapse: () => void;
}) {
  return (
    <div
      role="button"
      tabIndex={-1}
      aria-label="Drag to move quick bar"
      title="Drag to move; double-click to collapse"
      onPointerDown={handlers.begin}
      onPointerMove={handlers.move}
      onPointerUp={handlers.end}
      onPointerCancel={handlers.cancel}
      onDoubleClick={onCollapse}
      className={cn(
        "flex h-full w-[18px] shrink-0 touch-none items-center justify-center rounded-l-xl",
        "text-neutral-400 transition hover:bg-neutral-100 hover:text-neutral-600",
        "dark:text-neutral-500 dark:hover:bg-neutral-800 dark:hover:text-neutral-300",
        dragging ? "cursor-grabbing bg-neutral-100 dark:bg-neutral-800" : "cursor-grab",
      )}
    >
      <span className="flex flex-col gap-[3px]">
        {[0, 1, 2, 3, 4].map((dot) => (
          <span
            key={dot}
            className="size-[3px] rounded-full bg-current"
            aria-hidden="true"
          />
        ))}
      </span>

    </div>
  );
}

export default function QuickbarPage() {
  const queryClient = useQueryClient();
  const snapshotQuery = useSnapshot();
  const applySnapshot = useApplySnapshot();
  useLockCanvas();
  const barDrag = useBarDrag();
  // Width is the only resizable axis: height stays 52 so the controls never
  // reflow. The native resize drag runs on the window itself (no poll loop),
  // and the width is remembered locally between launches.
  React.useEffect(() => {
    void applyStoredBarWidth();
    const onResize = () => {
      const actual = Math.round(window.innerWidth);
      if (actual < MIN_WIDTH || actual > MAX_WIDTH) {
        return;
      }
      try {
        window.localStorage.setItem(WIDTH_KEY, String(actual));
      } catch {
        // Storage disabled: the resize still applies for this session.
      }
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);
  const collapsed = snapshotQuery.data?.collapsed ?? false;
  const [notice, setNotice] = React.useState<string | null>(null);
  const noticeTimer = React.useRef<number | null>(null);

  // Inline status text in the bar. A sonner toast would cover the controls in
  // a 60px window, so feedback never overlays the bar.
  const showNotice = React.useCallback((message: string) => {
    setNotice(message);
    if (noticeTimer.current != null) {
      window.clearTimeout(noticeTimer.current);
    }
    noticeTimer.current = window.setTimeout(() => setNotice(null), 3500);
  }, []);

  // Tray "Show quick bar" wakes this hidden webview; the command applies the
  // no-activate styles and re-shows the window.
  React.useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen("okkhor:quickbar-show", () => {
      void api.quickbarShow().catch(() => undefined);
    }).then((stop) => {
      if (disposed) {
        stop();
      } else {
        unlisten = stop;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // Daemon pushes mode/pause/encoding changes; refetch the snapshot so the
  // language chip updates without waiting for the fallback poll.
  React.useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen("okkhor:state-changed", () => {
      void queryClient.invalidateQueries({ queryKey: ["quickbar"] });
      void queryClient.invalidateQueries({ queryKey: ["status"] });
    }).then((stop) => {
      if (disposed) {
        stop();
      } else {
        unlisten = stop;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [queryClient]);

  React.useEffect(
    () => () => {
      if (noticeTimer.current != null) {
        window.clearTimeout(noticeTimer.current);
      }
    },
    [],
  );

  const fail = (error: unknown) => showNotice(describeError(error));

  const toggleMode = useMutation({
    mutationFn: () => api.quickbarToggleMode(),
    onSuccess: applySnapshot,
    onError: fail,
  });
  const togglePause = useMutation({
    mutationFn: () => api.quickbarTogglePause(),
    onSuccess: (snapshot) => {
      applySnapshot(snapshot);
      queryClient.invalidateQueries({ queryKey: ["status"] });
      showNotice(snapshot.paused ? "Capture paused." : "Capture resumed.");
    },
    onError: fail,
  });

  const collapse = useMutation({
    mutationFn: () => api.quickbarCollapse(),
    onSuccess: applySnapshot,
    onError: fail,
  });
  const expand = useMutation({
    mutationFn: () => api.quickbarExpand(),
    onSuccess: (snapshot) => {
      applySnapshot(snapshot);
      // The shell expands at the default width; restore the user's width.
      void applyStoredBarWidth();
    },
    onError: fail,
  });
  const cycleEncoding = useMutation({
    mutationFn: () => api.quickbarCycleEncoding(),
    onSuccess: applySnapshot,
    onError: fail,
  });
  const openSettings = useMutation({
    mutationFn: () => api.quickbarOpenSettings(),
    onError: (error) => {
      openFallback(error);
    },
  });


  function openFallback(error: unknown) {
    // Outside Tauri (browser dev) there is no main window to show:
    // fall back to the in-page route instead of a dead button.
    if (isDaemonUnavailable(error)) {
      fail(error);
      return;
    }
    try {
      window.location.hash = "#/settings";
    } catch {
      fail(error);
    }
  }

  if (snapshotQuery.isPending) {
    return (
      <div
        aria-label="Loading quick bar"
        className="flex h-[52px] w-full items-center overflow-hidden px-4"
      >
        <div className="h-8 w-full animate-pulse rounded-full bg-neutral-200 dark:bg-neutral-800" />
      </div>
    );
  }

  const snapshot: QuickbarSnapshot | undefined = snapshotQuery.data;
  const queryFailed = snapshotQuery.isError;
  // Daemon down: local chrome (collapse/settings/hide/quit) stays enabled;
  // mode actions disable with an explanation. Never echo raw text.
  const available = snapshot?.available ?? false;
  const opacity = snapshot?.opacity ?? 0.9;
  const needsDaemon = !available;

  if (collapsed) {
    // 44x44 orb: the ring is the drag surface; the button fills the orb so a
    // click anywhere on it expands the bar again. The glyph mirrors the
    // current mode, with a dot while capture is paused.
    const orbBangla = snapshot?.input_mode !== "english";
    const orbPaused = snapshot?.paused ?? false;
    return (
      <div
        className="relative flex h-[44px] w-[44px] items-center justify-center overflow-hidden"
        style={{ opacity }}
      >
        <div
          aria-hidden="true"
          className="absolute inset-0 touch-none rounded-full ring-1 ring-black/10 dark:ring-white/15"
          onPointerDown={barDrag.begin}
          onPointerMove={barDrag.move}
          onPointerUp={barDrag.end}
          onPointerCancel={barDrag.cancel}
        />
        <button
          type="button"
          aria-label="Expand quick bar"
          title="Expand quick bar"
          onClick={() => void expand.mutate()}
          onDoubleClick={() => void expand.mutate()}
          className={cn(
            "relative flex size-11 items-center justify-center rounded-full text-sm font-bold text-white",
            "shadow-lg transition hover:brightness-110 active:scale-95",
            orbBangla
              ? "bg-teal-700 dark:bg-teal-600"
              : "bg-neutral-700 dark:bg-neutral-600",
          )}
        >
          <span aria-hidden="true">{orbBangla ? "অ" : "EN"}</span>
          {orbPaused ? (
            <span
              aria-hidden="true"
              className="absolute right-1 top-1 size-2 rounded-full bg-amber-400 ring-1 ring-black/20"
            />
          ) : null}
        </button>
      </div>
    );
  }

  const modeBangla = snapshot?.input_mode !== "english";
  const paused = snapshot?.paused ?? false;

  return (
    <div
      role="toolbar"
      aria-label="Okkhor quick bar"
      style={{ opacity }}
      className={cn(
        "relative flex h-[52px] w-full flex-nowrap items-center gap-1 overflow-hidden rounded-xl px-2",
        "border border-neutral-300 bg-white text-neutral-800",
        "shadow-lg shadow-black/10",
        "dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-100 dark:shadow-black/40",
      )}
    >
      <DragGrip
        dragging={barDrag.dragging}
        handlers={barDrag}
        onCollapse={() => void collapse.mutate()}
      />
      {(notice || queryFailed) && (
        <div
          role="status"
          aria-live="polite"
          className="pointer-events-none absolute inset-x-2 top-1/2 z-20 -translate-y-1/2 rounded-full bg-neutral-900/95 px-3 py-1 text-center text-[11px] font-medium text-white shadow-lg dark:bg-neutral-100/95 dark:text-neutral-900"
        >
          {notice ?? "Daemon offline — click ⟳ to retry"}
        </div>
      )}
      <span
        role="status"
        aria-label={available ? "Daemon connected" : "Daemon unavailable"}
        title={available ? "Daemon connected" : "Daemon unavailable"}
        className={cn(
          "size-2 shrink-0 rounded-full",
          available ? "bg-emerald-500" : "bg-amber-500",
        )}
      />
      <span className="sr-only">
        {available ? "Daemon connected." : "Daemon unavailable."}
      </span>

      <Chip
        icon={<Languages aria-hidden="true" />}
        label={modeBangla ? "বাংলা" : "EN"}
        title={
          modeBangla
            ? "Switch to English"
            : "Switch to Bangla"
        }
        disabled={needsDaemon || toggleMode.isPending}
        onClick={() => void toggleMode.mutate()}
        active={modeBangla}
      />
      <IconButton
        title={paused ? "Resume capture" : "Pause capture"}
        pressed={paused}
        disabled={needsDaemon || togglePause.isPending}
        onClick={() => void togglePause.mutate()}
      >
        {paused ? (
          <Play aria-hidden="true" />
        ) : (
          <Pause aria-hidden="true" />
        )}
      </IconButton>
      <IconButton
        title="Add a word"
        disabled={needsDaemon}
        onClick={() => void api.quickaddOpen().catch(() => undefined)}
      >
        <Plus aria-hidden="true" />
      </IconButton>
      {queryFailed && (
        <IconButton
          title="Retry daemon connection"
          onClick={() => void snapshotQuery.refetch()}
        >
          <RotateCw aria-hidden="true" />
        </IconButton>
      )}
      <div
        role="status"
        aria-live="polite"
        className="min-w-0 flex-1 touch-none self-stretch"
        title="Drag to move"
        onPointerDown={barDrag.begin}
        onPointerMove={barDrag.move}
        onPointerUp={barDrag.end}
        onPointerCancel={barDrag.cancel}
      />
      <IconButton
        title="Collapse quick bar"
        onClick={() => void collapse.mutate()}
      >
        <ChevronRight aria-hidden="true" />
      </IconButton>
      <IconButton
        title={
          snapshot?.output_encoding === "bijoy"
            ? "Switch output to Unicode"
            : "Switch output to Bijoy"
        }
        disabled={needsDaemon || cycleEncoding.isPending}
        onClick={() => void cycleEncoding.mutate()}
      >
        <span className="text-[11px] font-bold leading-none" aria-hidden="true">
          {snapshot?.output_encoding === "bijoy" ? "বি" : "U"}
        </span>
      </IconButton>
      <IconButton
        title="On-screen keyboard"
        onClick={() => void api.quickbarOpenKeyboard().catch(() => undefined)}
      >
        <KeyboardIcon aria-hidden="true" />
      </IconButton>
      <IconButton
        title="Hide quick bar"
        onClick={() => void api.quickbarHide().catch(() => undefined)}
      >
        <EyeOff aria-hidden="true" />
      </IconButton>
      <IconButton
        title="Open settings"
        onClick={() => void openSettings.mutate()}
      >
        <Settings aria-hidden="true" />
      </IconButton>
      <IconButton
        title="Exit Okkhor"
        onClick={() => void api.quickbarQuit().catch(() => undefined)}
        danger
      >
        <Power aria-hidden="true" />
      </IconButton>
      <div
        role="separator"
        aria-label="Resize quick bar"
        title="Drag to resize"
        onPointerDown={(event) => {
          if (event.button !== 0 || !event.isPrimary) {
            return;
          }
          event.preventDefault();
          void getCurrentWindow()
            .startResizeDragging("East")
            .catch(() => undefined);
        }}
        className={cn(
          "absolute inset-y-2 right-0 w-1.5 touch-none cursor-ew-resize rounded-full",
          "bg-neutral-300/0 transition hover:bg-teal-500/60 dark:bg-neutral-600/0",
        )}
      />
    </div>
  );
}
