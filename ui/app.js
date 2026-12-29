(function () {
  "use strict";

  // =========================================================================
  // Downshift v3.3 — Arke UI, Surgical Patching & Hotkey Recorder
  // Strict V3UiSnapshot / V3UiCommand IPC contract
  // Zero external requests, zero AI-slop, persistent DOM for smooth CSS motion.
  // =========================================================================

  const ICONS = {
    app: `<svg class="arki-icon arki-icon-app" viewBox="0 0 24 24" aria-hidden="true"><path d="M4 18V12M10 18V5M16 18V9M22 18V3"/></svg>`,
    now: `<svg class="arki-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M2 12h5l3-8 4 16 3-8h5"/></svg>`,
    rules: `<svg class="arki-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M3 6h6m4 0h8M9 4v4h4V4zM3 17h11m4 0h3m-7-2v4h4v-4z"/></svg>`,
    settings: `<svg class="arki-icon" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.09a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.09a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>`,
    go: `<svg class="arki-icon arki-icon-sm" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 18L18 6M7 6h11v11"/></svg>`,
    min: `<svg width="10" height="10" viewBox="0 0 10 10" stroke="currentColor" stroke-width="1" aria-hidden="true"><line x1="1" y1="5" x2="9" y2="5"/></svg>`,
    max: `<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1" aria-hidden="true"><rect x="1.5" y="1.5" width="7" height="7" rx="0.5"/></svg>`,
    close: `<svg width="10" height="10" viewBox="0 0 10 10" stroke="currentColor" stroke-width="1.1" aria-hidden="true"><line x1="1.5" y1="1.5" x2="8.5" y2="8.5"/><line x1="8.5" y1="1.5" x2="1.5" y2="8.5"/></svg>`
  };

  const ACCENTS = [
    { key: "winBlue",     label: "System blue",  dark: "#91b6d5", light: "#315e84" },
    { key: "arkeCopper",  label: "Arke copper",  dark: "#dca17d", light: "#914825" },
    { key: "graphite",    label: "Graphite",     dark: "#b7b7b5", light: "#494b4c" },
    { key: "slateIndigo", label: "Slate indigo", dark: "#abaed2", light: "#505581" },
    { key: "deepPine",    label: "Deep pine",    dark: "#90b6a7", light: "#315f50" }
  ];

  const DEFAULT_HOTKEY = {
    modifiers: 0x0006, // MOD_CONTROL (0x0002) | MOD_SHIFT (0x0004)
    vk: 0x78,          // VK_F9 (120)
    label: "Ctrl + Shift + F9"
  };

  const MOD_ALT = 0x0001;
  const MOD_CONTROL = 0x0002;
  const MOD_SHIFT = 0x0004;

  const OS_NAV_SECURITY_KEYS = new Set([
    "Tab", "Enter", " ", "Space", "Spacebar", "Backspace", "Delete", "Del",
    "Home", "End", "PageUp", "PageDown", "Insert",
    "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
    "PrintScreen", "ScrollLock", "Pause", "ContextMenu", "Apps", "CapsLock", "NumLock"
  ]);

  const VALID_PAGES = new Set(["now", "rules", "settings"]);
  const VALID_SIGNALS = new Set(["idle", "active", "compute", "attention"]);
  const VALID_THEMES = new Set(["dark", "light"]);
  const VALID_GLASS = new Set(["acrylic", "mica", "solid"]);
  const VALID_ACCENTS = new Set(ACCENTS.map((a) => a.key));

  const sysColorQuery = (typeof window.matchMedia === "function")
    ? window.matchMedia("(prefers-color-scheme: light)")
    : null;

  const urlParams = new URLSearchParams(window.location.search || "");
  const isStandalone = !(window.ipc && typeof window.ipc.postMessage === "function");

  function resolveInitialSurface() {
    const qs = urlParams.get("surface");
    if (qs === "tray" || qs === "popover") return "tray";
    if (qs === "dashboard") return "dashboard";
    const injected = String(window.__PS_SURFACE__ || "").trim();
    if (injected === "tray" || injected === "popover") return "tray";
    if (injected === "dashboard") return "dashboard";
    return "dashboard";
  }

  function normalizePage(page) {
    if (!page) return null;
    const p = String(page).toLowerCase();
    if (VALID_PAGES.has(p)) return p;
    if (p === "home" || p === "live") return "now";
    if (p === "games" || p === "ai" || p === "profiler") return "rules";
    if (p === "safety" || p === "thermal" || p === "hardware") return "settings";
    return null;
  }

  const ui = {
    surface: resolveInitialSurface(),
    dashPage: normalizePage(urlParams.get("tab")) || "now",
    mountedSurface: null,
    lastRenderedPage: null,
    advancedOpen: false,
    hoveredRung: null,
    focusedRung: null,
    lastClamped: false,
    pendingAnnouncement: "",
    snap: null,
    hotkeyRec: {
      active: false,
      error: null,
      pendingCommit: null, // { modifiers, vk, label, primaryCode }
      draftText: null
    }
  };

  if (isStandalone) {
    document.body.classList.add("is-standalone");
    if (urlParams.get("compact") === "1") {
      document.body.classList.add("is-compact");
    }
  }
  document.body.dataset.surface = ui.surface;
  document.body.classList.toggle("surface-tray", ui.surface === "tray");
  document.body.classList.toggle("surface-dashboard", ui.surface === "dashboard");

  // =========================================================================
  // Helpers
  // =========================================================================
  function esc(str) {
    return String(str == null ? "" : str).replace(/[&<>"']/g, (c) => ({
      "&": "&amp;",
      "<": "&lt;",
      ">": "&gt;",
      "\"": "&quot;",
      "'": "&#39;"
    }[c]));
  }

  function fmtMetric(val, stale) {
    if (stale || val == null || typeof val !== "number" || !isFinite(val)) return "—";
    return Math.round(val).toLocaleString("en-US");
  }

  function titleCaseTier(tier) {
    const map = {
      auto: "Auto",
      competitive: "Competitive",
      smooth: "Smooth",
      heavy: "Heavy"
    };
    return map[tier] || "Auto";
  }

  function fpsQualityLabel(quality) {
    const map = {
      qualified: "",
      warming: "Warming",
      unavailable: "Unavailable",
      stale: "Stale",
      denied: "Denied",
      lost: "Lost"
    };
    return Object.prototype.hasOwnProperty.call(map, quality) ? map[quality] : "";
  }

  function resolvedThemeFor(s) {
    if (s && VALID_THEMES.has(s.resolvedTheme)) return s.resolvedTheme;
    const pref = s && s.settings ? s.settings.theme : "system";
    if (pref === "dark" || pref === "light") return pref;
    return (sysColorQuery && sysColorQuery.matches) ? "light" : "dark";
  }

  function applyRootAttributes(s) {
    const root = document.documentElement;
    const theme = resolvedThemeFor(s);
    const glass = (s && s.settings && VALID_GLASS.has(s.settings.glass)) ? s.settings.glass : "acrylic";
    const accent = (s && s.settings && VALID_ACCENTS.has(s.settings.accent)) ? s.settings.accent : "arkeCopper";
    const signal = (s && s.workload && VALID_SIGNALS.has(s.workload.signal)) ? s.workload.signal : "active";
    const phase = (s && s.rung && s.rung.phase) ? String(s.rung.phase) : "idle";
    const isManualHold = !!(s && s.rung && s.rung.controlMode === "manual" && !s.rung.isClamped);

    root.setAttribute("data-theme", theme);
    root.setAttribute("data-glass", glass);
    root.setAttribute("data-accent", accent);
    root.setAttribute("data-signal", signal);
    root.setAttribute("data-phase", phase);
    root.setAttribute("data-hold", isManualHold ? "yes" : "no");
  }

  function announce(msg) {
    const el = document.getElementById("sr-announcer");
    if (!el) return;
    el.textContent = "";
    if (msg) {
      window.setTimeout(() => { el.textContent = msg; }, 16);
    }
  }

  function parseChordToMeta(label) {
    if (!label || typeof label !== "string") return { ...DEFAULT_HOTKEY };
    const parts = label.split("+").map((p) => p.trim()).filter(Boolean);
    let modifiers = 0;
    let vk = 0;
    for (const part of parts) {
      const up = part.toUpperCase();
      if (up === "CTRL" || up === "CONTROL") modifiers |= MOD_CONTROL;
      else if (up === "SHIFT") modifiers |= MOD_SHIFT;
      else if (up === "ALT") modifiers |= MOD_ALT;
      else {
        const m = /^F([1-9]|1[0-1])$/.exec(up);
        if (m) vk = 0x70 + (parseInt(m[1], 10) - 1);
      }
    }
    if (modifiers === 0 || vk === 0) return { ...DEFAULT_HOTKEY };
    return { modifiers, vk, label: formatChord(modifiers, vk) };
  }

  function formatChord(modifiers, vk) {
    const parts = [];
    if (modifiers & MOD_CONTROL) parts.push("Ctrl");
    if (modifiers & MOD_SHIFT) parts.push("Shift");
    if (modifiers & MOD_ALT) parts.push("Alt");
    if (vk >= 0x70 && vk <= 0x7A) parts.push("F" + (vk - 0x6F));
    return parts.join(" + ");
  }

  // =========================================================================
  // IPC Dispatch + Standalone Preview Fallback Mutation
  // =========================================================================
  function postCmd(cmd) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(cmd));
      return;
    }
    if (isStandalone && ui.snap) {
      applyStandaloneCmd(cmd);
    }
  }

  function buildStandaloneSnapshot() {
    const wlParam = urlParams.get("workload") || "game";
    const liveParam = urlParams.get("live") === "1";
    const dryParam = urlParams.get("dry") === "1";
    const clampParam = urlParams.get("clamp") === "1";
    const themeParam = urlParams.get("theme") || "dark";
    const glassParam = urlParams.get("glass") || "acrylic";
    const accentParam = urlParams.get("accent") || "arkeCopper";
    const isDry = !liveParam || dryParam;

    const isGame = wlParam === "game";
    const isAi = wlParam === "localAi";
    const isIdle = wlParam === "idle";
    const isMedia = wlParam === "media";

    const workload = isAi
      ? { kind: "localAi", label: "Local AI · Efficiency", signal: "compute", modeGroup: "localAi", activeMode: "efficiency", foregroundApp: "ollama.exe", displayLabel: "Display 1 · 165 Hz" }
      : isIdle
        ? { kind: "idle", label: "Idle", signal: "idle", modeGroup: null, activeMode: null, foregroundApp: null, displayLabel: "Display 1 · 165 Hz" }
        : isMedia
          ? { kind: "media", label: "Media", signal: "active", modeGroup: null, activeMode: null, foregroundApp: "mpv.exe", displayLabel: "Display 1 · 165 Hz" }
          : !isGame
            ? { kind: "desktop", label: "Desktop", signal: "active", modeGroup: null, activeMode: null, foregroundApp: "explorer.exe", displayLabel: "Display 1 · 165 Hz" }
            : { kind: "game", label: "Gaming · Smooth", signal: clampParam ? "attention" : "active", modeGroup: "game", activeMode: "smooth", foregroundApp: "ExampleGame.exe", displayLabel: "Display 1 · 165 Hz" };

    const activeRung = isIdle ? 0 : isMedia ? 1 : isAi ? 3 : clampParam ? 3 : 4;
    const ceilingRung = clampParam ? 3 : null;
    const tempC = clampParam ? 76.0 : isIdle ? 37.0 : isMedia ? 49.0 : isAi ? 66.0 : 64.0;
    const powerW = clampParam ? 204.0 : isIdle ? 12.0 : isMedia ? 43.0 : isAi ? 162.0 : 158.0;
    const fps = isGame ? (clampParam ? 92.0 : 148.0) : null;
    const gpuUtilPct = isIdle ? 2.0 : isMedia ? 18.0 : isAi ? 91.0 : clampParam ? 97.0 : 64.0;
    const phase = clampParam ? "thermalLimit" : isGame ? "calibrating" : "idle";
    const phaseLabel = clampParam ? "Thermal limit" : isGame ? "Calibrating" : "";
    const targetFps = isGame ? 156.8 : null;

    return {
      schemaVersion: 3,
      mode: liveParam && !dryParam ? "live" : (liveParam ? "dryRun" : "observeOnly"),
      surface: ui.surface,
      resolvedTheme: themeParam === "light" ? "light" : "dark",
      busy: false,
      workload,
      rung: {
        controlMode: "auto",
        activeRung,
        proposedRung: activeRung,
        ceilingRung,
        isDryRun: isDry,
        isClamped: clampParam,
        isStabilized: false,
        phase,
        phaseLabel,
        targetFps,
        reason: clampParam
          ? "Thermal limit holding R3 at 76°C."
          : isGame
            ? (isDry ? "Would calibrate at R4 · targeting 157 fps on 165 Hz." : "Calibrating at R4 · targeting 157 fps on 165 Hz.")
            : isAi
              ? "R3 matches your Efficiency rule for local compute."
              : isIdle
                ? "R0 releases clocks after 2 minutes away."
                : "R1 keeps desktop and media playback responsive.",
        dryRunLine: isDry ? "Dry run · observing without changing clocks" : "Live control enabled",
        rungs: [
          { index: 0, code: "R0", label: "Idle quiet", detail: "R0 · Idle quiet · Release clocks when settled", available: true },
          { index: 1, code: "R1", label: "Cool", detail: "R1 · Cool · 50% clock cap", available: true },
          { index: 2, code: "R2", label: "Balanced", detail: "R2 · Balanced · 60% clock cap", available: true },
          { index: 3, code: "R3", label: "Efficiency", detail: "R3 · Efficiency · 70% clock cap", available: true },
          { index: 4, code: "R4", label: "High", detail: "R4 · High · 82% clock cap", available: true },
          { index: 5, code: "R5", label: "Unlocked", detail: "R5 · Unlocked · Full default envelope", available: true }
        ]
      },
      telemetry: {
        tempC,
        powerW,
        fps,
        fpsLowP99: isGame ? (clampParam ? 78.0 : 96.0) : null,
        fpsQuality: isGame ? "qualified" : "unavailable",
        gpuUtilPct,
        cpuTotalPct: isGame ? 42.0 : isAi ? 28.0 : 6.0,
        thirdMetricKind: isGame ? "fps" : "gpuLoad",
        stale: false
      },
      recentDecisions: [
        { time: "14:32:08", rung: `R${activeRung}`, simulated: true, reason: clampParam ? "Thermal limit proposed R3 at 76°C." : "Smooth selected for the active game." },
        { time: "14:31:55", rung: "R1", simulated: false, reason: "Returned to desktop power after playback ended." },
        { time: "14:28:16", rung: "R1", simulated: false, reason: "Kept R1 for video playback." },
        { time: "14:25:01", rung: "R0", simulated: false, reason: "Released clocks after two minutes away." }
      ],
      displays: [
        { id: "DISPLAY1", name: "Display 1", primary: true, width: 3840, height: 2160, refreshHz: 165.0, defaultTier: "smooth" },
        { id: "DISPLAY2", name: "Display 2", primary: false, width: 1440, height: 2560, refreshHz: 330.0, defaultTier: "smooth" }
      ],
      gameRules: [
        { id: "game-1", exe: "ExampleGame.exe", tier: "auto", hint: "CPU bound · try Smooth", learnedRung: 3 },
        { id: "game-2", exe: "ArenaShooter.exe", tier: "competitive", hint: null, learnedRung: null }
      ],
      capabilities: {
        gpuName: "Detected GPU (sample)",
        gpuStatus: "Detected",
        nvmlStatus: liveParam ? "Live (read/write)" : "Read-only",
        etwStatus: "Available",
        pdhStatus: "Available",
        cpuEppStatus: "Observe only",
        adminStatus: liveParam ? "Yes" : "No",
        hotkeyStatus: "Off",
        sameScreenPreviewStatus: "Borderless DWM (FSE -> 2nd display/hidden)"
      },
      settings: {
        islandBehavior: "hover",
        islandPlacement: "bottomRight",
        autoHideFullscreen: true,
        livingPresence: true,
        fullscreenHotkeyEnabled: false,
        fullscreenHotkeyChord: DEFAULT_HOTKEY.label,
        fullscreenHotkeyError: null,
        theme: themeParam === "light" ? "light" : themeParam === "system" ? "system" : "dark",
        accent: VALID_ACCENTS.has(accentParam) ? accentParam : "arkeCopper",
        glass: VALID_GLASS.has(glassParam) ? glassParam : "acrylic",
        thermalPreset: "balanced76",
        dryRun: isDry,
        dryRunLockedReason: liveParam ? null : "Run as administrator to enable live GPU control.",
        aiMode: "efficiency",
        idleDelaySecs: 120,
        p8SafeIdle: true,
        nvencStreamBonus: false,
        ioStabilityPack: false,
        wirelessReceiver: "None selected"
      },
      about: {
        version: "3.3.0",
        buildSha: "local",
        repo: "zacariec/downshift",
        repoUrl: "https://github.com/zacariec/downshift",
        updateStatus: "idle",
        latestVersion: null,
        releaseNotes: null,
        releaseUrl: null,
        downloadProgress: null,
        error: null,
        lastChecked: null,
        autoCheckUpdates: true
      },
      notice: null,
      requestedPage: null
    };
  }

  function applyStandaloneCmd(cmd) {
    const s = ui.snap;
    if (!s || !cmd) return;
    if (cmd.type === "setControlMode") {
      s.rung.controlMode = cmd.mode;
      s.rung.phase = cmd.mode === "manual" ? "locked" : (s.workload.kind === "game" ? "cruising" : "idle");
      s.rung.phaseLabel = cmd.mode === "manual" ? "Locked" : (s.workload.kind === "game" ? "Cruising" : "");
      s.rung.reason = cmd.mode === "manual"
        ? `${s.rung.isDryRun ? "Would hold" : "Holding"} R${s.rung.activeRung} · you chose this level.`
        : "Auto resumed for the current workload.";
      render();
    } else if (cmd.type === "selectRung") {
      const cap = s.rung.ceilingRung != null ? s.rung.ceilingRung : 5;
      const next = Math.max(0, Math.min(cap, cmd.rung));
      s.rung.controlMode = "manual";
      s.rung.activeRung = next;
      s.rung.proposedRung = next;
      s.rung.phase = s.rung.isClamped ? "thermalLimit" : "locked";
      s.rung.phaseLabel = s.rung.isClamped ? "Thermal limit" : "Locked";
      s.rung.reason = `${s.rung.isDryRun ? "Would hold" : "Holding"} R${next} · you chose this level.`;
      s.recentDecisions.unshift({ time: "Just now", rung: `R${next}`, simulated: s.rung.isDryRun, reason: s.rung.reason });
      s.recentDecisions = s.recentDecisions.slice(0, 4);
      render();
    } else if (cmd.type === "setGameMode") {
      s.workload.activeMode = cmd.mode;
      s.workload.label = "Gaming · " + titleCaseTier(cmd.mode);
      const map = { smooth: 3, competitive: 5, heavy: 4 };
      const cap = s.rung.ceilingRung != null ? s.rung.ceilingRung : 5;
      const r = Math.min(map[cmd.mode] || 3, cap);
      s.rung.activeRung = r;
      s.rung.proposedRung = r;
      s.rung.controlMode = "auto";
      s.rung.phase = cmd.mode === "competitive" ? "locked" : "cruising";
      s.rung.phaseLabel = cmd.mode === "competitive" ? "Locked" : "Cruising";
      s.rung.reason = `R${r} matches your ${titleCaseTier(cmd.mode)} goal.`;
      render();
    } else if (cmd.type === "setAiMode") {
      s.settings.aiMode = cmd.mode;
      if (s.workload.kind === "localAi") {
        s.workload.activeMode = cmd.mode;
        s.workload.label = "Local AI · " + (cmd.mode === "max" ? "Max" : cmd.mode === "whisper" ? "Whisper" : "Efficiency");
      }
      render();
    } else if (cmd.type === "setGameRuleTier") {
      const g = (s.gameRules || []).find((x) => x.exe === cmd.exe);
      if (g) g.tier = cmd.tier;
      render();
    } else if (cmd.type === "resetLearnedRung") {
      const g = (s.gameRules || []).find((x) => x.exe === cmd.exe);
      if (g) g.learnedRung = null;
      s.notice = { text: `Reset learned gear for ${cmd.exe}.`, warn: false };
      render();
    } else if (cmd.type === "reportIssueWithLogs") {
      s.notice = { text: "Opened GitHub issue · saved scrubbed logs (preview).", warn: false };
      render();
    } else if (cmd.type === "exportDiagnostics") {
      s.notice = { text: "Saved scrubbed diagnostics JSON (preview).", warn: false };
      render();
    } else if (cmd.type === "setIdleDelay") {
      s.settings.idleDelaySecs = cmd.seconds;
      render();
    } else if (cmd.type === "setIslandBehavior") {
      s.settings.islandBehavior = cmd.behavior;
      render();
    } else if (cmd.type === "setIslandPlacement") {
      s.settings.islandPlacement = cmd.placement;
      render();
    } else if (cmd.type === "setLivingPresence") {
      s.settings.livingPresence = !!cmd.enabled;
      render();
    } else if (cmd.type === "setFullscreenHotkey") {
      s.settings.fullscreenHotkeyEnabled = !!cmd.enabled;
      s.settings.fullscreenHotkeyChord = cmd.label || DEFAULT_HOTKEY.label;
      s.settings.fullscreenHotkeyError = null;
      s.capabilities.hotkeyStatus = cmd.enabled ? cmd.label : "Off";
      render();
    } else if (cmd.type === "clearFullscreenHotkey") {
      s.settings.fullscreenHotkeyEnabled = false;
      s.settings.fullscreenHotkeyChord = "";
      s.settings.fullscreenHotkeyError = null;
      s.capabilities.hotkeyStatus = "Off";
      render();
    } else if (cmd.type === "setTheme") {
      s.settings.theme = cmd.theme;
      s.resolvedTheme = cmd.theme === "system"
        ? ((sysColorQuery && sysColorQuery.matches) ? "light" : "dark")
        : cmd.theme;
      render();
    } else if (cmd.type === "setAccent") {
      s.settings.accent = cmd.accent;
      render();
    } else if (cmd.type === "setGlass") {
      s.settings.glass = cmd.glass;
      render();
    } else if (cmd.type === "setThermalPreset") {
      s.settings.thermalPreset = cmd.preset;
      const limit = cmd.preset === "cool72" ? 72 : cmd.preset === "high80" ? 80 : 76;
      const hot = s.telemetry.tempC != null && s.telemetry.tempC >= limit;
      s.rung.isClamped = hot;
      s.rung.ceilingRung = hot ? 3 : null;
      s.rung.phase = hot ? "thermalLimit" : (s.workload.kind === "game" ? "calibrating" : "idle");
      s.rung.phaseLabel = hot ? "Thermal limit" : (s.workload.kind === "game" ? "Calibrating" : "");
      s.workload.signal = hot ? "attention" : "active";
      render();
    } else if (cmd.type === "setDryRun") {
      if (!s.settings.dryRunLockedReason) {
        s.settings.dryRun = !!cmd.enabled;
        s.rung.isDryRun = !!cmd.enabled;
        s.mode = cmd.enabled ? "dryRun" : "live";
        s.rung.dryRunLine = cmd.enabled ? "Dry run · observing without changing clocks" : "Live control enabled";
        s.notice = cmd.enabled
          ? { text: "Dry run enabled · GPU restored to stock baseline.", warn: false }
          : { text: "Live GPU control enabled.", warn: false };
        render();
      }
    } else if (cmd.type === "restoreStock") {
      s.settings.dryRun = true;
      s.rung.isDryRun = true;
      s.mode = "dryRun";
      s.notice = { text: "GPU restored to stock baseline.", warn: false };
      render();
    } else if (cmd.type === "relaunchElevated") {
      s.notice = { text: "Launching administrator prompt…", warn: false };
      render();
    } else if (cmd.type === "checkForUpdates") {
      s.about = s.about || {};
      s.about.updateStatus = "checking";
      s.about.error = null;
      render();
      window.setTimeout(() => {
        if (!ui.snap || !ui.snap.about) return;
        ui.snap.about.updateStatus = "upToDate";
        ui.snap.about.lastChecked = "Just now";
        render();
      }, 300);
    } else if (cmd.type === "setAutoCheckUpdates") {
      if (s.about) s.about.autoCheckUpdates = !!cmd.enabled;
      render();
    } else if (cmd.type === "installUpdate") {
      if (s.about) {
        s.about.updateStatus = "downloading";
        s.about.downloadProgress = 42;
      }
      render();
    } else if (cmd.type === "openExternalUrl") {
      s.notice = { text: `Opening ${cmd.url || "GitHub"}`, warn: false };
      render();
    } else if (cmd.type === "setAdvancedOption") {
      s.settings[cmd.key] = cmd.value;
      render();
    } else if (cmd.type === "openDashboard") {
      const target = normalizePage(cmd.page);
      if (ui.surface === "tray") {
        ui.surface = "dashboard";
        document.body.dataset.surface = "dashboard";
        document.body.classList.remove("surface-tray");
        document.body.classList.add("surface-dashboard");
        if (target) ui.dashPage = target;
        render({ resetScroll: true });
      } else if (target) {
        const changed = target !== ui.dashPage;
        ui.dashPage = target;
        render({ resetScroll: changed });
      }
    }
  }

  // =========================================================================
  // Shared Rendering Primitives
  // =========================================================================
  function renderModeToggle(s) {
    const mode = s.rung.controlMode === "manual" ? "manual" : "auto";
    return `
      <div class="seg mode" role="group" aria-label="Control mode">
        <button type="button" data-action="set-control-mode" data-mode="auto" aria-pressed="${mode === "auto"}">Auto</button>
        <button type="button" data-action="set-control-mode" data-mode="manual" aria-pressed="${mode === "manual"}">Manual</button>
      </div>
    `;
  }

  function renderSeg(items, activeValue, action, label, extraClass, extraAttrs) {
    const attrs = extraAttrs ? " " + extraAttrs : "";
    const buttons = items.map((item) => {
      const val = item.value;
      const text = item.label;
      const pressed = String(activeValue) === String(val);
      return `<button type="button" data-action="${action}" data-value="${esc(val)}"${attrs} aria-pressed="${pressed}">${esc(text)}</button>`;
    }).join("");
    return `<div class="seg${extraClass ? " " + extraClass : ""}" role="group" aria-label="${esc(label)}">${buttons}</div>`;
  }

  function renderSwitch(checked, action, key, ariaLabel, disabled) {
    return `<button type="button" class="switch" role="switch" aria-checked="${checked ? "true" : "false"}" aria-label="${esc(ariaLabel)}" data-action="${action}" data-key="${esc(key || "")}"${disabled ? ` disabled aria-disabled="true"` : ""}></button>`;
  }

  function renderMetrics(s, compact) {
    const t = s.telemetry || {};
    const stale = !!t.stale;
    const isFps = t.thirdMetricKind === "fps";

    const tempVal = fmtMetric(t.tempC, stale);
    const powerVal = fmtMetric(t.powerW, stale);

    let thirdLabel = isFps ? (compact ? "FPS" : "Frame rate") : "GPU load";
    let thirdVal = "—";
    let thirdUnit = "";
    let thirdSub = "";
    let thirdWarn = false;

    if (isFps) {
      const qLabel = fpsQualityLabel(t.fpsQuality);
      if (!stale && t.fpsQuality === "qualified" && t.fps != null && isFinite(t.fps)) {
        thirdVal = fmtMetric(t.fps, false);
        thirdUnit = compact ? "" : "fps";
        if (!compact && t.fpsLowP99 != null && isFinite(t.fpsLowP99)) {
          thirdSub = `${Math.round(t.fpsLowP99)} low`;
        }
      } else {
        thirdVal = "—";
        if (qLabel) {
          thirdSub = qLabel;
          thirdWarn = t.fpsQuality === "denied" || t.fpsQuality === "lost";
        } else if (stale) {
          thirdSub = "Stale";
        }
      }
    } else {
      thirdVal = fmtMetric(t.gpuUtilPct, stale);
      thirdUnit = thirdVal === "—" ? "" : "%";
      if (stale) thirdSub = "Stale";
    }

    const tempUnit = tempVal === "—" ? "" : "°C";
    const powerUnit = powerVal === "—" ? "" : "W";

    return `
      <div class="metrics" aria-label="Live readings">
        <div class="metric-cell">
          <span class="metric-label">Temp</span>
          <div class="metric-value-row">
            <strong class="metric-value tnum">${tempVal}</strong>
            ${tempUnit ? `<span class="metric-unit">${tempUnit}</span>` : ""}
          </div>
        </div>
        <div class="metric-cell">
          <span class="metric-label">Power</span>
          <div class="metric-value-row">
            <strong class="metric-value tnum">${powerVal}</strong>
            ${powerUnit ? `<span class="metric-unit">${powerUnit}</span>` : ""}
          </div>
        </div>
        <div class="metric-cell">
          <span class="metric-label">${thirdLabel}</span>
          <div class="metric-value-row">
            <strong class="metric-value tnum">${thirdVal}</strong>
            ${thirdUnit ? `<span class="metric-unit">${thirdUnit}</span>` : ""}
          </div>
          ${thirdSub ? `<span class="metric-sub${thirdWarn ? " is-warn" : ""}">${esc(thirdSub)}</span>` : ""}
        </div>
      </div>
    `;
  }

  function defaultRungDetail(idx) {
    const labels = ["Idle quiet", "Cool", "Balanced", "Efficiency", "High", "Unlocked"];
    return `R${idx} · ${labels[idx] || "Level"}`;
  }

  function currentRungList(s) {
    const provided = (s.rung && Array.isArray(s.rung.rungs) && s.rung.rungs.length === 6) ? s.rung.rungs : null;
    if (provided) return provided;
    return [0, 1, 2, 3, 4, 5].map((index) => ({
      index,
      code: "R" + index,
      label: defaultRungDetail(index),
      detail: defaultRungDetail(index),
      available: true
    }));
  }

  function effectiveRungIndex(s) {
    const r = s.rung || {};
    const idx = r.isDryRun && r.proposedRung != null ? r.proposedRung : (r.activeRung != null ? r.activeRung : 0);
    return Math.max(0, Math.min(5, idx));
  }

  function rungDetailFor(s, idx) {
    const list = currentRungList(s);
    const item = list[idx];
    if (!item) return "";
    return item.detail || item.label || item.code;
  }

  function renderRungRail(s, withDetail) {
    const r = s.rung || {};
    const list = currentRungList(s);
    const isDry = !!r.isDryRun;
    const ceiling = (r.ceilingRung != null && isFinite(r.ceilingRung)) ? r.ceilingRung : null;
    const activeIdx = Math.max(0, Math.min(5, r.activeRung != null ? r.activeRung : 0));
    const proposedIdx = Math.max(0, Math.min(5, r.proposedRung != null ? r.proposedRung : activeIdx));
    const thumbIdx = isDry
      ? proposedIdx
      : Math.max(0, Math.min(5, ceiling != null ? Math.min(activeIdx, ceiling) : activeIdx));

    const firstDisabledByCeiling = ceiling != null && ceiling < 5 ? ceiling + 1 : -1;

    const buttons = list.map((item) => {
      const i = item.index;
      const clampedOut = ceiling != null && i > ceiling;
      const disabled = clampedOut || item.available === false;
      const isActive = isDry ? i === proposedIdx : i === activeIdx;
      const classes = ["rung-btn"];
      if (i === firstDisabledByCeiling) classes.push("is-ceiling");
      if (isDry && i === proposedIdx) classes.push("is-sim");

      return `<button type="button" class="${classes.join(" ")}" data-action="select-rung" data-rung="${i}" aria-label="Hold ${esc(item.code)}" aria-pressed="${isActive}"${disabled ? ` disabled aria-disabled="true"` : ""}${withDetail ? ` data-rung-detail="true"` : ""}>${esc(item.code)}</button>`;
    }).join("");

    // ALWAYS keep .rung-thumb mounted so CSS spring slide animates in both Live and Dry Run.
    const thumbHtml = `<span class="rung-thumb${isDry ? " is-sim-thumb" : ""}" aria-hidden="true" style="--thumb-pos:${thumbIdx};"></span>`;
    return `<div class="rung-rail" role="group" aria-label="Select a rung to hold">${thumbHtml}${buttons}</div>`;
  }

  function renderContextMode(s, fill) {
    const mg = s.workload && s.workload.modeGroup;
    if (mg === "game") {
      return renderSeg(
        [
          { value: "competitive", label: "Competitive" },
          { value: "smooth", label: "Smooth" },
          { value: "heavy", label: "Heavy" }
        ],
        s.workload.activeMode || "smooth",
        "set-game-mode",
        "Game goal",
        fill ? "seg-fill context-mode" : "context-mode"
      );
    }
    if (mg === "localAi") {
      return renderSeg(
        [
          { value: "efficiency", label: "Efficiency" },
          { value: "max", label: "Max" },
          { value: "whisper", label: "Whisper" }
        ],
        s.settings && s.settings.aiMode ? s.settings.aiMode : (s.workload.activeMode || "efficiency"),
        "set-ai-mode",
        "Local AI mode",
        fill ? "seg-fill context-mode" : "context-mode"
      );
    }
    return "";
  }

  function renderNoticeLine(s) {
    const n = s.notice;
    if (!n) return "";
    const text = typeof n === "string" ? n : (n.text || n.message || "");
    if (!text) return "";
    const isWarn = typeof n === "object" && !!n.warn;
    return `<div class="notice-line${isWarn ? " is-warn" : ""}" role="${isWarn ? "alert" : "status"}">${esc(text)}</div>`;
  }

  function renderDryLine(s) {
    if (!s.rung || !s.rung.isDryRun) return "";
    const line = s.rung.dryRunLine || "Dry run · observing without changing clocks";
    return `<div class="dry-line">${esc(line)}</div>`;
  }

  function phaseBadgeInfo(s) {
    const r = s && s.rung ? s.rung : {};
    const phase = r.phase || "idle";
    const label = r.phaseLabel || (phase === "idle" ? "" : phase);
    const hidden = phase === "idle" || !label;
    return { phase, label: hidden ? "" : label, hidden };
  }

  function formatContextLine(s) {
    const w = s && s.workload ? s.workload : {};
    const r = s && s.rung ? s.rung : {};
    const parts = [];
    if (w.foregroundApp) parts.push(w.foregroundApp);
    if (w.displayLabel) parts.push(w.displayLabel);
    if (r.targetFps != null && isFinite(r.targetFps)) {
      parts.push(`Target ${Math.round(r.targetFps)} fps`);
    }
    return parts.join(" · ");
  }

  // =========================================================================
  // Tray Surface (328 / 304 DIP) — Mounted ONCE, patched in place
  // =========================================================================
  function renderTray(s) {
    const label = (s.workload && s.workload.label) ? s.workload.label : "Downshift";
    const reason = (s.rung && s.rung.reason) ? s.rung.reason : "";
    const pb = phaseBadgeInfo(s);
    const mg = (s.workload && s.workload.modeGroup) ? s.workload.modeGroup : "";

    return `
      <section class="tray-flyout" aria-label="Downshift tray">
        <header class="tray-head">
          <div class="flex">
            <span class="led" aria-hidden="true"></span>
            <span class="tray-title truncate" id="tray-workload-label">${esc(label)}</span>
            <span class="phase-badge${pb.hidden ? " is-hidden" : ""}" id="tray-phase-badge" data-phase="${esc(pb.phase)}">${esc(pb.label)}</span>
          </div>
          <button type="button" class="icon-btn" data-action="open-dashboard" data-page="settings" aria-label="Settings" title="Settings">
            ${ICONS.settings}
          </button>
        </header>

        <div class="flyout-body arke-scroll">
          <div id="tray-notice-slot">${renderNoticeLine(s)}</div>
          <div class="reason-text" id="tray-reason">${esc(reason)}</div>
          <div id="tray-dry-slot">${renderDryLine(s)}</div>
          <div id="tray-metrics-slot">${renderMetrics(s, true)}</div>
          <div class="head rung-head">
            <strong>Rung</strong>
            ${renderModeToggle(s)}
          </div>
          ${renderRungRail(s, false)}
          <div id="tray-context-mode" data-mode-group="${esc(mg)}">${renderContextMode(s, true)}</div>
        </div>

        <footer class="tray-foot">
          <button type="button" data-action="open-dashboard" data-page="now">
            <span>Open dashboard</span>${ICONS.go}
          </button>
          <button type="button" data-action="open-dashboard" data-page="rules">Rules</button>
        </footer>
      </section>
    `;
  }

  // =========================================================================
  // Dashboard Pages: Now | Rules | Settings (+ collapsed Advanced)
  // =========================================================================
  function renderDecisionsListHtml(s) {
    const decisions = (Array.isArray(s.recentDecisions) ? s.recentDecisions : []).slice(0, 4);
    if (decisions.length === 0) {
      return `<div class="decision-row"><time>—</time><span class="decision-rung">—</span><span class="muted">No recent decisions recorded yet.</span></div>`;
    }
    return decisions.map((d) => {
      const isSim = !!d.simulated;
      const alreadyPrefixed = /^preview\b/i.test(String(d.reason || ""));
      const originTag = isSim
        ? (alreadyPrefixed ? "" : `<span class="decision-origin">Simulated</span>`)
        : `<span class="decision-origin">Applied</span>`;
      return `
        <div class="decision-row">
          <time>${esc(d.time || "—")}</time>
          <span class="decision-rung${isSim ? " is-sim" : ""}" title="${isSim ? "Simulated decision" : "Applied decision"}">${esc(d.rung || "—")}</span>
          <span class="decision-msg">${esc(d.reason || "")}${originTag}</span>
        </div>
      `;
    }).join("");
  }

  function renderUpdateNoticeHtml(s) {
    const about = s.about || {};
    const hasPrimaryNotice = !!(s.notice && (typeof s.notice === "string" ? s.notice : (s.notice.text || s.notice.message)));
    return (!hasPrimaryNotice && about.updateStatus === "available" && about.latestVersion)
      ? `<div class="notice-line" role="status">Update v${esc(about.latestVersion)} available in Settings → About.</div>`
      : "";
  }

  function renderNowPage(s) {
    const label = (s.workload && s.workload.label) ? s.workload.label : "Desktop";
    const contextMeta = formatContextLine(s);
    const pb = phaseBadgeInfo(s);

    const activeIdx = ui.focusedRung != null
      ? ui.focusedRung
      : (ui.hoveredRung != null ? ui.hoveredRung : effectiveRungIndex(s));

    const stabilizedNote = s.rung && s.rung.isStabilized
      ? ` <span class="muted">· Stabilized hold active</span>`
      : "";

    return `
      <div class="paper-head">
        <div style="min-width:0;flex:1 1 auto;">
          <h1 class="flex">
            <span class="led" aria-hidden="true"></span>
            <span class="truncate" id="now-workload-label">${esc(label)}</span>
            <span class="phase-badge${pb.hidden ? " is-hidden" : ""}" id="now-phase-badge" data-phase="${esc(pb.phase)}">${esc(pb.label)}</span>
          </h1>
          <div class="context-line" id="now-context-line"${contextMeta ? "" : ` style="display:none;"`}>${esc(contextMeta)}</div>
        </div>
        ${renderModeToggle(s)}
      </div>
      <div id="now-notice-slot">${renderNoticeLine(s)}</div>
      <div id="now-update-notice-slot">${renderUpdateNoticeHtml(s)}</div>
      <div id="now-dry-slot">${renderDryLine(s)}</div>
      <div id="now-metrics-slot">${renderMetrics(s, false)}</div>

      <h2>Why this rung</h2>
      <div class="reason-text" id="now-reason">${esc((s.rung && s.rung.reason) || "Observing current workload.")}${stabilizedNote}</div>

      <div class="head" style="margin-top: 8px;">
        <strong>Performance rung</strong>
        <span class="muted">Choose a rung to hold it</span>
      </div>
      ${renderRungRail(s, true)}
      <div class="rung-detail" id="rung-detail" aria-live="polite">${esc(rungDetailFor(s, activeIdx))}</div>

      <h2>Recent decisions</h2>
      <div class="decision-list" id="now-decision-list" role="list" aria-label="Recent decisions">${renderDecisionsListHtml(s)}</div>
    `;
  }

  function renderDisplaysRowsHtml(s) {
    const displays = Array.isArray(s.displays) ? s.displays : [];
    if (displays.length === 0) {
      return `<div class="row"><div class="row-copy"><span class="muted">No displays detected yet.</span></div></div>`;
    }
    return displays.map((d) => {
      const name = `${d.name || d.id}${d.primary ? " · Primary" : ""}`;
      const spec = (d.width && d.height)
        ? `${d.width} × ${d.height}${d.refreshHz ? ` · ${Math.round(d.refreshHz)} Hz` : ""}`
        : (d.refreshHz ? `${Math.round(d.refreshHz)} Hz` : "");
      return `
        <div class="row">
          <div class="row-copy">
            <span class="row-label">${esc(name)}</span>
            ${spec ? `<span class="row-sub tnum">${esc(spec)}</span>` : ""}
          </div>
          <div class="row-ctrl muted">Auto ${esc(titleCaseTier(d.defaultTier))}</div>
        </div>
      `;
    }).join("");
  }

  function renderGameRulesRowsHtml(s) {
    const gameRules = Array.isArray(s.gameRules) ? s.gameRules : [];
    if (gameRules.length === 0) {
      return `<div class="row"><div class="row-copy"><span class="muted">No game overrides configured.</span></div></div>`;
    }
    return gameRules.map((g) => {
      const learnedHtml = g.learnedRung != null
        ? `<span class="learned-chip" data-learned-chip="${esc(g.exe)}">Learned R${esc(g.learnedRung)}</span>`
        : "";
      const resetHtml = g.learnedRung != null
        ? `<button type="button" class="btn-quiet" data-action="reset-learned-rung" data-exe="${esc(g.exe)}">Reset</button>`
        : "";
      const seg = renderSeg(
        [
          { value: "auto", label: "Auto" },
          { value: "competitive", label: "Comp" },
          { value: "smooth", label: "Smooth" },
          { value: "heavy", label: "Heavy" }
        ],
        g.tier || "auto",
        "set-game-rule-tier",
        `Override for ${g.exe}`,
        "",
        `data-exe="${esc(g.exe)}"`
      );
      return `
        <div class="row" data-rule-exe="${esc(g.exe)}">
          <div class="row-copy">
            <span class="row-label mono">${esc(g.exe)}${learnedHtml}</span>
            ${g.hint ? `<span class="row-sub">${esc(g.hint)}</span>` : ""}
          </div>
          <div class="row-ctrl">${resetHtml}${seg}</div>
        </div>
      `;
    }).join("");
  }

  function gameRulesStructKey(s) {
    const gameRules = Array.isArray(s && s.gameRules) ? s.gameRules : [];
    return gameRules.map((g) => `${g.exe}:${g.learnedRung == null ? "" : g.learnedRung}:${g.hint || ""}`).join("|");
  }

  function renderRulesPage(s) {
    const aiMode = (s.settings && s.settings.aiMode) ? s.settings.aiMode : "efficiency";
    const idleSecs = (s.settings && s.settings.idleDelaySecs != null) ? s.settings.idleDelaySecs : 120;

    return `
      <h1>Rules</h1>
      <div id="rules-notice-slot">${renderNoticeLine(s)}</div>

      <h2>Detected displays</h2>
      <div id="rules-displays-list">${renderDisplaysRowsHtml(s)}</div>

      <h2>Games</h2>
      <div id="rules-games-list" data-struct-key="${esc(gameRulesStructKey(s))}">${renderGameRulesRowsHtml(s)}</div>

      <h2>Other workloads</h2>
      <div class="row">
        <div class="row-copy">
          <span class="row-label">Local AI</span>
        </div>
        <div class="row-ctrl">
          ${renderSeg(
            [
              { value: "efficiency", label: "Efficiency" },
              { value: "max", label: "Max" },
              { value: "whisper", label: "Whisper" }
            ],
            aiMode,
            "set-ai-mode",
            "Local AI"
          )}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Idle quiet</span>
          <span class="row-sub">Playback keeps the GPU awake.</span>
        </div>
        <div class="row-ctrl">
          <select id="idle-delay-select" data-action="set-idle-delay" aria-label="Idle quiet delay">
            <option value="60"${idleSecs === 60 ? " selected" : ""}>After 1 min</option>
            <option value="120"${idleSecs === 120 ? " selected" : ""}>After 2 min</option>
            <option value="300"${idleSecs === 300 ? " selected" : ""}>After 5 min</option>
            <option value="0"${idleSecs === 0 ? " selected" : ""}>Off</option>
          </select>
        </div>
      </div>
    `;
  }

  function renderHotkeyBlock(s) {
    const st = s.settings || {};
    const caps = s.capabilities || {};
    const enabled = !!st.fullscreenHotkeyEnabled;
    const savedChord = st.fullscreenHotkeyChord || "";
    const rec = ui.hotkeyRec;

    const fieldText = rec.active
      ? (rec.draftText || "Press 2 modifiers + F1–F11…")
      : (savedChord ? savedChord : "Off");

    const fieldCls = ["hotkey-field"];
    if (rec.active) fieldCls.push("is-recording");
    else if (!savedChord) fieldCls.push("is-empty");

    let statusText = "";
    let statusIsError = false;
    if (rec.error) {
      statusText = rec.error;
      statusIsError = true;
    } else if (st.fullscreenHotkeyError) {
      statusText = st.fullscreenHotkeyError;
      statusIsError = true;
    } else if (caps.sameScreenPreviewStatus) {
      statusText = caps.sameScreenPreviewStatus;
    }

    return `
      <div class="hotkey-block" data-hotkey-scope="true">
        <div class="hotkey-top">
          <div class="row-copy">
            <span class="row-label">Show in game</span>
            <span class="row-sub">Brief read-only view in supported borderless games. Exclusive fullscreen may need a second display.</span>
          </div>
          <div class="row-ctrl">
            ${renderSwitch(enabled, "toggle-fullscreen-hotkey", "fullscreenHotkey", "Show in game hotkey", false)}
          </div>
        </div>

        <div class="hotkey-controls">
          <button type="button" id="hotkey-capture" class="${fieldCls.join(" ")}" data-action="hotkey-capture-click" aria-label="${rec.active ? "Recording shortcut. Press two modifiers and F1 through F11, or Escape to cancel." : `Current shortcut: ${savedChord || "Off"}. Press Enter to record.`}" aria-pressed="${rec.active ? "true" : "false"}">${esc(fieldText)}</button>
          <button type="button" id="hotkey-record-btn" class="btn-outline${rec.active ? " is-active" : ""}" data-action="${rec.active ? "hotkey-cancel" : "hotkey-start"}">${rec.active ? "Cancel" : "Record"}</button>
          <button type="button" id="hotkey-clear-btn" class="btn-quiet" data-action="hotkey-clear"${!savedChord && !enabled && !rec.active ? ` disabled aria-disabled="true"` : ""}>Clear</button>
        </div>

        <div id="hotkey-status" class="hotkey-status${statusIsError ? " is-error" : ""}" aria-live="polite">${esc(statusText)}</div>
      </div>
    `;
  }

  function renderAboutSection(s) {
    const about = s.about || {};
    const version = about.version || "3.3.0";
    const buildSha = (about.buildSha && about.buildSha !== "local") ? ` · ${about.buildSha}` : "";
    const repo = about.repo || "zacariec/downshift";
    const repoUrl = about.repoUrl || "https://github.com/zacariec/downshift";
    const status = about.updateStatus || "idle";
    const latest = about.latestVersion || "";
    const pct = (about.downloadProgress != null && isFinite(about.downloadProgress)) ? Math.round(about.downloadProgress) : 0;
    const busy = status === "checking" || status === "downloading" || status === "verifying" || status === "installing";

    let statusText = "Not checked yet";
    let statusWarn = false;
    if (status === "checking") statusText = "Checking…";
    else if (status === "upToDate") statusText = "Up to date";
    else if (status === "available") statusText = latest ? `Update available · v${latest}` : "Update available";
    else if (status === "downloading") statusText = latest ? `Downloading v${latest}… ${pct}%` : `Downloading… ${pct}%`;
    else if (status === "verifying") statusText = "Verifying…";
    else if (status === "installing") statusText = "Installing…";
    else if (status === "error") {
      statusText = about.error || "Update check failed.";
      statusWarn = true;
    }

    if (about.error && status === "available") {
      statusText = about.error;
      statusWarn = true;
    }
    if (!statusWarn && about.lastChecked && (status === "upToDate" || status === "available" || status === "idle")) {
      statusText = `${statusText} · Checked ${about.lastChecked}`;
    }

    const releaseNotesBtn = about.releaseUrl
      ? `<button type="button" class="btn-quiet" data-action="open-external-url" data-url="${esc(about.releaseUrl)}">Release notes</button>`
      : "";

    const primaryActionBtn = status === "available"
      ? `<button type="button" class="btn-outline" data-action="install-update">Update &amp; restart</button>`
      : `<button type="button" class="btn-outline" data-action="check-for-updates"${busy ? ` disabled aria-disabled="true"` : ""}>Check for updates</button>`;

    return `
      <h2>About</h2>
      <div class="row">
        <div class="row-copy">
          <span class="row-label tnum" id="about-version-label">Downshift v${esc(version)}${esc(buildSha)}</span>
          <span class="row-sub" id="about-repo-label">${esc(repo)}</span>
        </div>
        <div class="row-ctrl">
          <button type="button" class="btn-outline" data-action="report-issue">Report issue</button>
          <button type="button" class="btn-outline" data-action="export-diagnostics">Save logs</button>
          <button type="button" class="btn-outline" data-action="open-external-url" data-url="${esc(repoUrl)}">GitHub</button>
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Updates</span>
          <span class="row-sub${statusWarn ? " is-warn" : ""}" id="about-update-status" aria-live="polite">${esc(statusText)}</span>
        </div>
        <div class="row-ctrl" id="about-update-ctrls">
          ${releaseNotesBtn}
          ${primaryActionBtn}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Check for updates automatically</span>
          <span class="row-sub">Checks GitHub Releases in the background. Never installs without your click.</span>
        </div>
        <div class="row-ctrl">
          ${renderSwitch(about.autoCheckUpdates !== false, "toggle-auto-check-updates", "autoCheckUpdates", "Check for updates automatically", false)}
        </div>
      </div>
    `;
  }

  function renderSettingsPage(s) {
    const st = s.settings || {};
    const caps = s.capabilities || {};
    const isLight = resolvedThemeFor(s) === "light";

    const themePref = st.theme || "system";
    const themeTiles = [
      { key: "system", label: "System", sample: "linear-gradient(90deg, #f5f1ed 50%, #302f30 50%)" },
      { key: "dark",   label: "Dark",   sample: "#302f30" },
      { key: "light",  label: "Light",  sample: "#f5f1ed" }
    ].map((t) => `
      <button type="button" class="tile" data-action="set-theme" data-value="${t.key}" aria-pressed="${themePref === t.key}">
        <span class="tile-swatch" style="--sample:${t.sample};" aria-hidden="true"></span>
        <span>${t.label}</span>
      </button>
    `).join("");

    const activeAccentKey = VALID_ACCENTS.has(st.accent) ? st.accent : "arkeCopper";
    const activeAccentObj = ACCENTS.find((a) => a.key === activeAccentKey) || ACCENTS[1];
    const swatchButtons = ACCENTS.map((a) => `
      <button type="button" class="swatch" style="--sw:${isLight ? a.light : a.dark};" data-action="set-accent" data-value="${a.key}" title="${esc(a.label)}" aria-label="${esc(a.label)}" aria-pressed="${activeAccentKey === a.key}"></button>
    `).join("");

    const dryLocked = !!st.dryRunLockedReason;
    const receiverVal = st.wirelessReceiver || "None selected";
    const receiverChoices = ["None selected", "USB receiver 1", "USB receiver 2"];
    if (!receiverChoices.includes(receiverVal)) receiverChoices.push(receiverVal);

    return `
      <h1>Settings</h1>
      <div id="settings-notice-slot">${renderNoticeLine(s)}</div>

      <h2>Dynamic Island</h2>
      <div class="row">
        <div class="row-copy">
          <span class="row-label">Behavior</span>
        </div>
        <div class="row-ctrl">
          ${renderSeg(
            [
              { value: "hover", label: "Hover peek + click" },
              { value: "click", label: "Click only" },
              { value: "off",   label: "Off" }
            ],
            st.islandBehavior || "hover",
            "set-island-behavior",
            "Island behavior"
          )}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Placement</span>
        </div>
        <div class="row-ctrl">
          ${renderSeg(
            [
              { value: "bottomRight", label: "Bottom-right" },
              { value: "topCenter",   label: "Top-center" }
            ],
            st.islandPlacement || "bottomRight",
            "set-island-placement",
            "Island placement"
          )}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Auto-hide in fullscreen games</span>
          <span class="row-sub">Keeps desktop surfaces out of fullscreen games.</span>
        </div>
        <div class="row-ctrl">
          ${renderSwitch(true, "auto-hide-locked", "autoHideFullscreen", "Auto-hide in fullscreen games (locked on)", true)}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Living presence</span>
          <span class="row-sub">Contact-only response on the desktop dot. No background polling.</span>
        </div>
        <div class="row-ctrl">
          ${renderSwitch(st.livingPresence !== false, "toggle-living-presence", "livingPresence", "Living presence", false)}
        </div>
      </div>

      ${renderHotkeyBlock(s)}

      <h2>Appearance</h2>
      <div class="row">
        <div class="row-copy">
          <span class="row-label">Theme</span>
        </div>
        <div class="row-ctrl">
          <div class="tile-row" role="group" aria-label="Theme">${themeTiles}</div>
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Accent</span>
          <span class="row-sub" id="settings-accent-label">${esc(activeAccentObj.label)}</span>
        </div>
        <div class="row-ctrl">
          <div class="swatch-group" role="group" aria-label="Accent color">${swatchButtons}</div>
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label">Window glass</span>
        </div>
        <div class="row-ctrl">
          ${renderSeg(
            [
              { value: "acrylic", label: "Acrylic" },
              { value: "mica",    label: "Mica" },
              { value: "solid",   label: "Solid" }
            ],
            st.glass || "acrylic",
            "set-glass",
            "Window glass"
          )}
        </div>
      </div>

      <h2>Safety</h2>
      <div class="row">
        <div class="row-copy">
          <span class="row-label">Thermal limit</span>
        </div>
        <div class="row-ctrl">
          ${renderSeg(
            [
              { value: "cool72",     label: "Cool 72°C" },
              { value: "balanced76", label: "Balanced 76°C" },
              { value: "high80",     label: "High 80°C" }
            ],
            st.thermalPreset || "balanced76",
            "set-thermal-preset",
            "Thermal limit"
          )}
        </div>
      </div>

      <div class="row">
        <div class="row-copy">
          <span class="row-label" id="settings-dryrun-label">${s.mode === "live" ? "Dry run" : "Dry run (observe only)"}</span>
          <span class="row-sub" id="settings-dryrun-sub">${dryLocked
            ? esc(st.dryRunLockedReason)
            : (s.mode === "live"
              ? "Live GPU control active. Turn on to restore stock and observe."
              : "Simulate decisions without changing hardware limits.")}</span>
        </div>
        <div class="row-ctrl">
          <span id="settings-dryrun-actions">${dryLocked && caps.adminStatus === "No"
            ? `<button type="button" class="btn-outline" data-action="relaunch-elevated">Restart as admin</button>`
            : ""}${s.mode === "live"
            ? `<button type="button" class="btn-outline" data-action="restore-stock">Restore stock</button>`
            : ""}</span>
          ${renderSwitch(!!st.dryRun, "toggle-dry-run", "dryRun", "Dry run", dryLocked)}
        </div>
      </div>

      ${renderAboutSection(s)}

      <details id="advanced-disclosure" class="adv-disclosure"${ui.advancedOpen ? " open" : ""}>
        <summary>Advanced</summary>

        <h2>Hardware capabilities</h2>
        <div class="row">
          <div class="row-copy">
            <span class="row-label">GPU</span>
            <span class="row-sub" id="cap-gpu-name"${caps.gpuName ? "" : ` style="display:none;"`}>${esc(caps.gpuName || "")}</span>
          </div>
          <span class="cap-val" id="cap-gpu-status">${esc(caps.gpuStatus || "Unavailable")}</span>
        </div>
        <div class="row">
          <div class="row-copy"><span class="row-label">NVML</span></div>
          <span class="cap-val" id="cap-nvml-status">${esc(caps.nvmlStatus || "Unavailable")}</span>
        </div>
        <div class="row">
          <div class="row-copy"><span class="row-label">ETW FPS</span></div>
          <span class="cap-val" id="cap-etw-status">${esc(caps.etwStatus || "Unavailable")}</span>
        </div>
        <div class="row">
          <div class="row-copy"><span class="row-label">WDDM PDH</span></div>
          <span class="cap-val" id="cap-pdh-status">${esc(caps.pdhStatus || "Unavailable")}</span>
        </div>
        <div class="row">
          <div class="row-copy"><span class="row-label">CPU PERFEPP</span></div>
          <span class="cap-val" id="cap-epp-status">${esc(caps.cpuEppStatus || "Observe only")}</span>
        </div>
        <div class="row">
          <div class="row-copy"><span class="row-label">Admin</span></div>
          <div class="row-ctrl">
            ${dryLocked && caps.adminStatus === "No"
              ? `<button type="button" class="btn-outline" data-action="relaunch-elevated">Restart as admin</button>`
              : ""}
            <span class="cap-val" id="cap-admin-status">${esc(caps.adminStatus || "No")}</span>
          </div>
        </div>
        <div class="row">
          <div class="row-copy">
            <span class="row-label">Fullscreen hotkey</span>
            <span class="row-sub" id="cap-preview-status"${caps.sameScreenPreviewStatus ? "" : ` style="display:none;"`}>${esc(caps.sameScreenPreviewStatus || "")}</span>
          </div>
          <span class="cap-val" id="cap-hotkey-status">${esc(caps.hotkeyStatus || "Off")}</span>
        </div>

        <div class="row">
          <div class="row-copy">
            <span class="row-label">P8-safe idle</span>
            <span class="row-sub">Release clock locks during deep idle.</span>
          </div>
          <div class="row-ctrl">
            ${renderSwitch(st.p8SafeIdle !== false, "toggle-adv", "p8SafeIdle", "P8-safe idle", false)}
          </div>
        </div>

        <div class="row">
          <div class="row-copy"><span class="row-label">NVENC stream +1 rung</span></div>
          <div class="row-ctrl">
            ${renderSwitch(!!st.nvencStreamBonus, "toggle-adv", "nvencStreamBonus", "NVENC stream +1 rung", false)}
          </div>
        </div>

        <div class="row">
          <div class="row-copy"><span class="row-label">USB / PCIe stability pack</span></div>
          <div class="row-ctrl">
            ${renderSwitch(!!st.ioStabilityPack, "toggle-adv", "ioStabilityPack", "USB / PCIe stability pack", false)}
          </div>
        </div>

        <div class="row">
          <div class="row-copy">
            <span class="row-label">Wireless dongle guard</span>
            <span class="row-sub">Only the selected receiver is guarded.</span>
          </div>
          <div class="row-ctrl">
            <select id="wireless-receiver-select" data-action="set-wireless-receiver" aria-label="Wireless dongle guard">
              ${receiverChoices.map((opt) => `<option value="${esc(opt)}"${receiverVal === opt ? " selected" : ""}>${esc(opt)}</option>`).join("")}
            </select>
          </div>
        </div>
      </details>
    `;
  }

  function renderDashboard(s) {
    let pageHtml = "";
    if (ui.dashPage === "rules") pageHtml = renderRulesPage(s);
    else if (ui.dashPage === "settings") pageHtml = renderSettingsPage(s);
    else pageHtml = renderNowPage(s);

    const navItems = [
      { key: "now", label: "Now" },
      { key: "rules", label: "Rules" },
      { key: "settings", label: "Settings" }
    ].map((item) => `
      <button type="button" class="nav-item" data-action="open-page" data-page="${item.key}" aria-current="${ui.dashPage === item.key ? "page" : "false"}">
        ${ICONS[item.key]}
        <span class="truncate">${item.label}</span>
      </button>
    `).join("");

    return `
      <section class="win-window" aria-label="Downshift">
        <header class="win-titlebar">
          <div class="titlebar-drag" data-drag-region="true">
            ${ICONS.app}
            <span class="titlebar-name truncate">Downshift</span>
          </div>
          <div class="caption-buttons" role="group" aria-label="Window controls">
            <button type="button" class="cap-btn" data-action="win-min" title="Minimize" aria-label="Minimize">${ICONS.min}</button>
            <button type="button" class="cap-btn" data-action="win-max" title="Maximize or restore" aria-label="Maximize">${ICONS.max}</button>
            <button type="button" class="cap-btn cap-close" data-action="win-close" title="Close to system tray" aria-label="Close to tray">${ICONS.close}</button>
          </div>
        </header>

        <nav class="nav-pane arke-scroll" aria-label="Main navigation">${navItems}</nav>

        <article class="paper-sheet arke-scroll" id="content-scroll">${pageHtml}</article>
      </section>
    `;
  }

  // =========================================================================
  // Scroll & Focus Preservation Across Live Snapshot Patches
  // =========================================================================
  function captureViewState() {
    const flyout = document.querySelector(".flyout-body");
    const content = document.getElementById("content-scroll");
    const nav = document.querySelector(".nav-pane");
    const root = document.getElementById("app");
    const active = document.activeElement;

    let focus = null;
    if (active && root && root.contains(active) && active !== document.body) {
      const ds = active.dataset || {};
      focus = {
        id: active.id || null,
        action: ds.action || null,
        value: ds.value != null ? String(ds.value) : null,
        page: ds.page || null,
        rung: ds.rung != null ? String(ds.rung) : null,
        exe: ds.exe || null,
        key: ds.key || null,
        mode: ds.mode || null
      };
    }

    const adv = document.getElementById("advanced-disclosure");
    if (adv) ui.advancedOpen = adv.open;

    return {
      flyoutTop: flyout ? flyout.scrollTop : 0,
      flyoutLeft: flyout ? flyout.scrollLeft : 0,
      contentTop: content ? content.scrollTop : 0,
      contentLeft: content ? content.scrollLeft : 0,
      navTop: nav ? nav.scrollTop : 0,
      navLeft: nav ? nav.scrollLeft : 0,
      focus
    };
  }

  function findFocusTarget(focus) {
    if (!focus) return null;
    if (focus.id) {
      const byId = document.getElementById(focus.id);
      if (byId) return byId;
    }
    if (!focus.action) return null;
    const escAttr = (v) => (typeof CSS !== "undefined" && typeof CSS.escape === "function") ? CSS.escape(v) : String(v);
    const list = document.querySelectorAll(`[data-action="${escAttr(focus.action)}"]`);
    for (const el of list) {
      const ds = el.dataset || {};
      if ((focus.value) !== (ds.value != null ? String(ds.value) : null)) continue;
      if ((focus.page) !== (ds.page || null)) continue;
      if ((focus.rung) !== (ds.rung != null ? String(ds.rung) : null)) continue;
      if ((focus.exe) !== (ds.exe || null)) continue;
      if ((focus.key) !== (ds.key || null)) continue;
      if ((focus.mode) !== (ds.mode || null)) continue;
      return el;
    }
    return null;
  }

  function restoreViewState(prev, resetContentScroll) {
    const flyout = document.querySelector(".flyout-body");
    if (flyout) {
      flyout.scrollTop = prev.flyoutTop;
      flyout.scrollLeft = prev.flyoutLeft;
    }
    const nav = document.querySelector(".nav-pane");
    if (nav) {
      nav.scrollTop = prev.navTop;
      nav.scrollLeft = prev.navLeft;
    }
    const content = document.getElementById("content-scroll");
    if (content) {
      if (resetContentScroll) {
        content.scrollTop = 0;
        content.scrollLeft = 0;
      } else {
        content.scrollTop = prev.contentTop;
        content.scrollLeft = prev.contentLeft;
      }
    }
    if (!resetContentScroll && prev.focus) {
      const target = findFocusTarget(prev.focus);
      if (target && !target.disabled) {
        try {
          target.focus({ preventScroll: true });
        } catch (_) {
          try { target.focus(); } catch (__) {}
        }
      }
    }
  }

  function updateRungDetailText() {
    const detailEl = document.getElementById("rung-detail");
    if (!detailEl || !ui.snap) return;
    const idx = ui.focusedRung != null
      ? ui.focusedRung
      : (ui.hoveredRung != null ? ui.hoveredRung : effectiveRungIndex(ui.snap));
    detailEl.textContent = rungDetailFor(ui.snap, idx);
  }

  function syncHotkeyDomOnly() {
    const s = ui.snap;
    if (!s) return;
    const st = s.settings || {};
    const caps = s.capabilities || {};
    const rec = ui.hotkeyRec;

    const field = document.getElementById("hotkey-capture");
    if (field) {
      const savedChord = st.fullscreenHotkeyChord || "";
      field.textContent = rec.active
        ? (rec.draftText || "Press 2 modifiers + F1–F11…")
        : (savedChord || "Off");
      field.classList.toggle("is-recording", rec.active);
      field.classList.toggle("is-empty", !rec.active && !savedChord);
      field.setAttribute("aria-pressed", rec.active ? "true" : "false");
    }

    const recBtn = document.getElementById("hotkey-record-btn");
    if (recBtn) {
      recBtn.textContent = rec.active ? "Cancel" : "Record";
      recBtn.dataset.action = rec.active ? "hotkey-cancel" : "hotkey-start";
      recBtn.classList.toggle("is-active", rec.active);
    }

    const clearBtn = document.getElementById("hotkey-clear-btn");
    if (clearBtn) {
      const canClear = !!(st.fullscreenHotkeyChord || st.fullscreenHotkeyEnabled || rec.active);
      clearBtn.disabled = !canClear;
      if (canClear) clearBtn.removeAttribute("aria-disabled");
      else clearBtn.setAttribute("aria-disabled", "true");
    }

    const status = document.getElementById("hotkey-status");
    if (status) {
      if (rec.error) {
        status.textContent = rec.error;
        status.classList.add("is-error");
      } else if (st.fullscreenHotkeyError) {
        status.textContent = st.fullscreenHotkeyError;
        status.classList.add("is-error");
      } else {
        status.textContent = caps.sameScreenPreviewStatus || "";
        status.classList.remove("is-error");
      }
    }
  }

  function setHtmlIfChanged(el, html) {
    if (!el) return;
    if (el.__lastHtml !== html) {
      el.__lastHtml = html;
      el.innerHTML = html;
    }
  }

  function setTextIfChanged(el, text) {
    if (!el) return;
    const str = String(text == null ? "" : text);
    if (el.textContent !== str) el.textContent = str;
  }

  function patchPhaseBadge(el, s) {
    if (!el) return;
    const pb = phaseBadgeInfo(s);
    el.setAttribute("data-phase", pb.phase);
    el.classList.toggle("is-hidden", pb.hidden);
    setTextIfChanged(el, pb.label);
  }

  function patchModeToggle(scope, s) {
    if (!scope) return;
    const mode = (s.rung && s.rung.controlMode === "manual") ? "manual" : "auto";
    scope.querySelectorAll('[data-action="set-control-mode"]').forEach((btn) => {
      const pressed = btn.dataset.mode === mode ? "true" : "false";
      if (btn.getAttribute("aria-pressed") !== pressed) {
        btn.setAttribute("aria-pressed", pressed);
      }
    });
  }

  function patchRungRail(scope, s) {
    if (!scope) return;
    const rail = scope.querySelector(".rung-rail");
    if (!rail) return;
    const r = s.rung || {};
    const list = currentRungList(s);
    const isDry = !!r.isDryRun;
    const ceiling = (r.ceilingRung != null && isFinite(r.ceilingRung)) ? r.ceilingRung : null;
    const activeIdx = Math.max(0, Math.min(5, r.activeRung != null ? r.activeRung : 0));
    const proposedIdx = Math.max(0, Math.min(5, r.proposedRung != null ? r.proposedRung : activeIdx));
    const thumbIdx = isDry
      ? proposedIdx
      : Math.max(0, Math.min(5, ceiling != null ? Math.min(activeIdx, ceiling) : activeIdx));
    const firstDisabledByCeiling = ceiling != null && ceiling < 5 ? ceiling + 1 : -1;

    const thumb = rail.querySelector(".rung-thumb");
    if (thumb) {
      thumb.style.setProperty("--thumb-pos", String(thumbIdx));
      thumb.classList.toggle("is-sim-thumb", isDry);
    }

    rail.querySelectorAll(".rung-btn").forEach((btn) => {
      const i = parseInt(btn.dataset.rung, 10);
      const item = list[i] || { code: "R" + i, available: true };
      const clampedOut = ceiling != null && i > ceiling;
      const disabled = clampedOut || item.available === false;
      const isActive = isDry ? i === proposedIdx : i === activeIdx;

      btn.setAttribute("aria-pressed", isActive ? "true" : "false");
      btn.disabled = disabled;
      if (disabled) btn.setAttribute("aria-disabled", "true");
      else btn.removeAttribute("aria-disabled");
      btn.classList.toggle("is-ceiling", i === firstDisabledByCeiling);
      btn.classList.toggle("is-sim", isDry && i === proposedIdx);
    });
  }

  function patchSegGroup(scope, action, activeValue, extraSelector) {
    if (!scope) return;
    const sel = `[data-action="${action}"]${extraSelector || ""}`;
    scope.querySelectorAll(sel).forEach((btn) => {
      const pressed = String(btn.dataset.value) === String(activeValue) ? "true" : "false";
      if (btn.getAttribute("aria-pressed") !== pressed) {
        btn.setAttribute("aria-pressed", pressed);
      }
    });
  }

  function patchSwitchEl(scope, key, checked, disabled) {
    if (!scope) return;
    const el = scope.querySelector(`.switch[data-key="${key}"]`);
    if (!el) return;
    const val = checked ? "true" : "false";
    if (el.getAttribute("aria-checked") !== val) el.setAttribute("aria-checked", val);
    if (typeof disabled === "boolean") {
      el.disabled = disabled;
      if (disabled) el.setAttribute("aria-disabled", "true");
      else el.removeAttribute("aria-disabled");
    }
  }

  function patchTray(s) {
    const label = (s.workload && s.workload.label) ? s.workload.label : "Downshift";
    const reason = (s.rung && s.rung.reason) ? s.rung.reason : "";
    setTextIfChanged(document.getElementById("tray-workload-label"), label);
    patchPhaseBadge(document.getElementById("tray-phase-badge"), s);
    setHtmlIfChanged(document.getElementById("tray-notice-slot"), renderNoticeLine(s));
    setTextIfChanged(document.getElementById("tray-reason"), reason);
    setHtmlIfChanged(document.getElementById("tray-dry-slot"), renderDryLine(s));
    setHtmlIfChanged(document.getElementById("tray-metrics-slot"), renderMetrics(s, true));

    const root = document.getElementById("app");
    patchModeToggle(root, s);
    patchRungRail(root, s);

    const ctxSlot = document.getElementById("tray-context-mode");
    if (ctxSlot) {
      const nextMg = (s.workload && s.workload.modeGroup) ? s.workload.modeGroup : "";
      if (ctxSlot.dataset.modeGroup !== nextMg) {
        ctxSlot.dataset.modeGroup = nextMg;
        ctxSlot.innerHTML = renderContextMode(s, true);
      } else if (nextMg === "game") {
        patchSegGroup(ctxSlot, "set-game-mode", s.workload.activeMode || "smooth");
      } else if (nextMg === "localAi") {
        patchSegGroup(ctxSlot, "set-ai-mode", (s.settings && s.settings.aiMode) ? s.settings.aiMode : (s.workload.activeMode || "efficiency"));
      }
    }
  }

  function patchDashboardNav() {
    document.querySelectorAll(".nav-item[data-action='open-page']").forEach((btn) => {
      const cur = btn.dataset.page === ui.dashPage ? "page" : "false";
      if (btn.getAttribute("aria-current") !== cur) btn.setAttribute("aria-current", cur);
    });
  }

  function patchNowPage(s) {
    const label = (s.workload && s.workload.label) ? s.workload.label : "Desktop";
    const contextMeta = formatContextLine(s);
    const content = document.getElementById("content-scroll");
    if (!content) return;

    setTextIfChanged(document.getElementById("now-workload-label"), label);
    patchPhaseBadge(document.getElementById("now-phase-badge"), s);

    const ctxEl = document.getElementById("now-context-line");
    if (ctxEl) {
      ctxEl.style.display = contextMeta ? "" : "none";
      setTextIfChanged(ctxEl, contextMeta);
    }

    setHtmlIfChanged(document.getElementById("now-notice-slot"), renderNoticeLine(s));
    setHtmlIfChanged(document.getElementById("now-update-notice-slot"), renderUpdateNoticeHtml(s));
    setHtmlIfChanged(document.getElementById("now-dry-slot"), renderDryLine(s));
    setHtmlIfChanged(document.getElementById("now-metrics-slot"), renderMetrics(s, false));

    const stabilizedNote = s.rung && s.rung.isStabilized
      ? ` <span class="muted">· Stabilized hold active</span>`
      : "";
    setHtmlIfChanged(
      document.getElementById("now-reason"),
      `${esc((s.rung && s.rung.reason) || "Observing current workload.")}${stabilizedNote}`
    );

    patchModeToggle(content, s);
    patchRungRail(content, s);
    updateRungDetailText();
    setHtmlIfChanged(document.getElementById("now-decision-list"), renderDecisionsListHtml(s));
  }

  function patchRulesPage(s) {
    const content = document.getElementById("content-scroll");
    if (!content) return;
    setHtmlIfChanged(document.getElementById("rules-notice-slot"), renderNoticeLine(s));

    const dispList = document.getElementById("rules-displays-list");
    setHtmlIfChanged(dispList, renderDisplaysRowsHtml(s));

    const gamesList = document.getElementById("rules-games-list");
    if (gamesList) {
      const gameRules = Array.isArray(s.gameRules) ? s.gameRules : [];
      const structKey = gameRulesStructKey(s);
      if (gamesList.dataset.structKey !== structKey) {
        gamesList.dataset.structKey = structKey;
        gamesList.innerHTML = renderGameRulesRowsHtml(s);
      } else {
        for (const g of gameRules) {
          const escExe = (typeof CSS !== "undefined" && typeof CSS.escape === "function") ? CSS.escape(g.exe) : g.exe;
          patchSegGroup(gamesList, "set-game-rule-tier", g.tier || "auto", `[data-exe="${escExe}"]`);
        }
      }
    }

    const aiMode = (s.settings && s.settings.aiMode) ? s.settings.aiMode : "efficiency";
    patchSegGroup(content, "set-ai-mode", aiMode);

    const idleSel = document.getElementById("idle-delay-select");
    if (idleSel && document.activeElement !== idleSel) {
      const target = String((s.settings && s.settings.idleDelaySecs != null) ? s.settings.idleDelaySecs : 120);
      if (idleSel.value !== target) idleSel.value = target;
    }
  }

  function patchSettingsPage(s) {
    const content = document.getElementById("content-scroll");
    if (!content) return;
    const st = s.settings || {};
    const caps = s.capabilities || {};
    const about = s.about || {};
    const isLight = resolvedThemeFor(s) === "light";

    setHtmlIfChanged(document.getElementById("settings-notice-slot"), renderNoticeLine(s));

    patchSegGroup(content, "set-island-behavior", st.islandBehavior || "hover");
    patchSegGroup(content, "set-island-placement", st.islandPlacement || "bottomRight");
    patchSwitchEl(content, "autoHideFullscreen", true, true);
    patchSwitchEl(content, "livingPresence", st.livingPresence !== false, false);
    patchSwitchEl(content, "fullscreenHotkey", !!st.fullscreenHotkeyEnabled, false);
    syncHotkeyDomOnly();

    patchSegGroup(content, "set-theme", st.theme || "system");
    const activeAccentKey = VALID_ACCENTS.has(st.accent) ? st.accent : "arkeCopper";
    const activeAccentObj = ACCENTS.find((a) => a.key === activeAccentKey) || ACCENTS[1];
    setTextIfChanged(document.getElementById("settings-accent-label"), activeAccentObj.label);
    content.querySelectorAll(".swatch[data-action='set-accent']").forEach((btn) => {
      const obj = ACCENTS.find((a) => a.key === btn.dataset.value);
      if (obj) btn.style.setProperty("--sw", isLight ? obj.light : obj.dark);
      const pressed = btn.dataset.value === activeAccentKey ? "true" : "false";
      if (btn.getAttribute("aria-pressed") !== pressed) btn.setAttribute("aria-pressed", pressed);
    });
    patchSegGroup(content, "set-glass", st.glass || "acrylic");
    patchSegGroup(content, "set-thermal-preset", st.thermalPreset || "balanced76");

    const dryLocked = !!st.dryRunLockedReason;
    setTextIfChanged(document.getElementById("settings-dryrun-label"), s.mode === "live" ? "Dry run" : "Dry run (observe only)");
    setTextIfChanged(
      document.getElementById("settings-dryrun-sub"),
      dryLocked
        ? st.dryRunLockedReason
        : (s.mode === "live"
          ? "Live GPU control active. Turn on to restore stock and observe."
          : "Simulate decisions without changing hardware limits.")
    );
    setHtmlIfChanged(
      document.getElementById("settings-dryrun-actions"),
      `${dryLocked && caps.adminStatus === "No"
        ? `<button type="button" class="btn-outline" data-action="relaunch-elevated">Restart as admin</button>`
        : ""}${s.mode === "live"
        ? `<button type="button" class="btn-outline" data-action="restore-stock">Restore stock</button>`
        : ""}`
    );
    patchSwitchEl(content, "dryRun", !!st.dryRun, dryLocked);

    // About section
    const version = about.version || "3.3.0";
    const buildSha = (about.buildSha && about.buildSha !== "local") ? ` · ${about.buildSha}` : "";
    setTextIfChanged(document.getElementById("about-version-label"), `Downshift v${version}${buildSha}`);
    setTextIfChanged(document.getElementById("about-repo-label"), about.repo || "zacariec/downshift");

    const status = about.updateStatus || "idle";
    const latest = about.latestVersion || "";
    const pct = (about.downloadProgress != null && isFinite(about.downloadProgress)) ? Math.round(about.downloadProgress) : 0;
    const busy = status === "checking" || status === "downloading" || status === "verifying" || status === "installing";
    let statusText = "Not checked yet";
    let statusWarn = false;
    if (status === "checking") statusText = "Checking…";
    else if (status === "upToDate") statusText = "Up to date";
    else if (status === "available") statusText = latest ? `Update available · v${latest}` : "Update available";
    else if (status === "downloading") statusText = latest ? `Downloading v${latest}… ${pct}%` : `Downloading… ${pct}%`;
    else if (status === "verifying") statusText = "Verifying…";
    else if (status === "installing") statusText = "Installing…";
    else if (status === "error") { statusText = about.error || "Update check failed."; statusWarn = true; }
    if (about.error && status === "available") { statusText = about.error; statusWarn = true; }
    if (!statusWarn && about.lastChecked && (status === "upToDate" || status === "available" || status === "idle")) {
      statusText = `${statusText} · Checked ${about.lastChecked}`;
    }
    const updEl = document.getElementById("about-update-status");
    if (updEl) {
      updEl.classList.toggle("is-warn", statusWarn);
      setTextIfChanged(updEl, statusText);
    }
    const releaseNotesBtn = about.releaseUrl
      ? `<button type="button" class="btn-quiet" data-action="open-external-url" data-url="${esc(about.releaseUrl)}">Release notes</button>`
      : "";
    const primaryActionBtn = status === "available"
      ? `<button type="button" class="btn-outline" data-action="install-update">Update &amp; restart</button>`
      : `<button type="button" class="btn-outline" data-action="check-for-updates"${busy ? ` disabled aria-disabled="true"` : ""}>Check for updates</button>`;
    setHtmlIfChanged(document.getElementById("about-update-ctrls"), `${releaseNotesBtn}${primaryActionBtn}`);
    patchSwitchEl(content, "autoCheckUpdates", about.autoCheckUpdates !== false, false);

    // Advanced disclosure (preserve open state)
    const adv = document.getElementById("advanced-disclosure");
    if (adv && adv.open !== ui.advancedOpen) adv.open = ui.advancedOpen;
    const gpuNameEl = document.getElementById("cap-gpu-name");
    if (gpuNameEl) {
      gpuNameEl.style.display = caps.gpuName ? "" : "none";
      setTextIfChanged(gpuNameEl, caps.gpuName || "");
    }
    setTextIfChanged(document.getElementById("cap-gpu-status"), caps.gpuStatus || "Unavailable");
    setTextIfChanged(document.getElementById("cap-nvml-status"), caps.nvmlStatus || "Unavailable");
    setTextIfChanged(document.getElementById("cap-etw-status"), caps.etwStatus || "Unavailable");
    setTextIfChanged(document.getElementById("cap-pdh-status"), caps.pdhStatus || "Unavailable");
    setTextIfChanged(document.getElementById("cap-epp-status"), caps.cpuEppStatus || "Observe only");
    setTextIfChanged(document.getElementById("cap-admin-status"), caps.adminStatus || "No");
    const prevEl = document.getElementById("cap-preview-status");
    if (prevEl) {
      prevEl.style.display = caps.sameScreenPreviewStatus ? "" : "none";
      setTextIfChanged(prevEl, caps.sameScreenPreviewStatus || "");
    }
    setTextIfChanged(document.getElementById("cap-hotkey-status"), caps.hotkeyStatus || "Off");

    patchSwitchEl(content, "p8SafeIdle", st.p8SafeIdle !== false, false);
    patchSwitchEl(content, "nvencStreamBonus", !!st.nvencStreamBonus, false);
    patchSwitchEl(content, "ioStabilityPack", !!st.ioStabilityPack, false);

    const recSel = document.getElementById("wireless-receiver-select");
    if (recSel && document.activeElement !== recSel) {
      const target = String(st.wirelessReceiver || "None selected");
      if (recSel.value !== target) recSel.value = target;
    }
  }

  function render(opts) {
    const s = ui.snap;
    const root = document.getElementById("app");
    if (!s || !root) return;

    const resetScroll = !!(opts && opts.resetScroll);
    applyRootAttributes(s);

    // Thermal ceiling transition announcement (single polite announcement)
    const nowClamped = !!(s.rung && s.rung.isClamped);
    if (nowClamped && !ui.lastClamped && s.rung.ceilingRung != null) {
      announce(`Thermal limit, maximum R${s.rung.ceilingRung}`);
    } else if (!nowClamped && ui.lastClamped) {
      announce("");
    }
    ui.lastClamped = nowClamped;

    // 1. Mount surface shell ONCE (never destroy DOM on live snapshot ticks!).
    if (ui.mountedSurface !== ui.surface || !root.firstElementChild) {
      root.innerHTML = ui.surface === "tray" ? renderTray(s) : renderDashboard(s);
      ui.mountedSurface = ui.surface;
      ui.lastRenderedPage = ui.surface === "tray" ? "tray" : ui.dashPage;
      if (ui.surface === "dashboard") {
        const content = document.getElementById("content-scroll");
        if (content) {
          content.classList.add("page-enter");
          if (resetScroll) {
            content.scrollTop = 0;
            content.scrollLeft = 0;
          }
        }
        if (ui.dashPage === "now") updateRungDetailText();
      }
      return;
    }

    // 2. Tray surface: surgical in-place patch only!
    if (ui.surface === "tray") {
      patchTray(s);
      return;
    }

    // 3. Dashboard surface: replace #content-scroll ONLY on tab switch; else patch in place!
    patchDashboardNav();
    const content = document.getElementById("content-scroll");
    if (!content) return;

    if (ui.lastRenderedPage !== ui.dashPage) {
      const html = ui.dashPage === "rules"
        ? renderRulesPage(s)
        : (ui.dashPage === "settings" ? renderSettingsPage(s) : renderNowPage(s));
      content.innerHTML = html;
      content.scrollTop = 0;
      content.scrollLeft = 0;
      content.classList.remove("page-enter");
      void content.offsetWidth;
      content.classList.add("page-enter");
      ui.lastRenderedPage = ui.dashPage;
      if (ui.dashPage === "now") updateRungDetailText();
      return;
    }

    if (ui.dashPage === "rules") patchRulesPage(s);
    else if (ui.dashPage === "settings") patchSettingsPage(s);
    else patchNowPage(s);
  }

  // =========================================================================
  // Hotkey Recorder (PREBUILD-SCRUTINY-V3.md §2)
  // 2 modifiers (Ctrl, Shift, Alt) + F1–F11; normalized order Ctrl + Shift + Alt;
  // rejects bare keys, modifier-only, Win, F12, OS nav/security chords, IME/dead
  // keys, AltGr text chords; requires key release; Esc cancels; Clear disables.
  // =========================================================================
  function startHotkeyRecording() {
    ui.hotkeyRec.active = true;
    ui.hotkeyRec.error = null;
    ui.hotkeyRec.pendingCommit = null;
    ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
    syncHotkeyDomOnly();
    const field = document.getElementById("hotkey-capture");
    if (field) field.focus({ preventScroll: true });
  }

  function cancelHotkeyRecording(restoreFocus) {
    if (!ui.hotkeyRec.active) return;
    ui.hotkeyRec.active = false;
    ui.hotkeyRec.error = null;
    ui.hotkeyRec.pendingCommit = null;
    ui.hotkeyRec.draftText = null;
    syncHotkeyDomOnly();
    if (restoreFocus) {
      const btn = document.getElementById("hotkey-record-btn");
      if (btn) btn.focus({ preventScroll: true });
    }
  }

  function isModifierKey(key) {
    return key === "Control" || key === "Shift" || key === "Alt" || key === "AltGraph" || key === "Meta" || key === "OS";
  }

  function parseFunctionKeyVk(e) {
    const code = String(e.code || "");
    const mCode = /^F([1-9]|1[0-2])$/.exec(code);
    if (mCode) {
      const n = parseInt(mCode[1], 10);
      return { num: n, vk: 0x70 + (n - 1) };
    }
    const key = String(e.key || "");
    const mKey = /^F([1-9]|1[0-2])$/i.exec(key);
    if (mKey) {
      const n = parseInt(mKey[1], 10);
      return { num: n, vk: 0x70 + (n - 1) };
    }
    return null;
  }

  function handleRecorderKeyDown(e) {
    if (!ui.hotkeyRec.active) return;

    const scope = document.querySelector("[data-hotkey-scope]");
    if (!scope || !scope.contains(document.activeElement)) {
      cancelHotkeyRecording(false);
      return;
    }

    // Consume all keys while recording inside focused Settings control
    e.preventDefault();
    e.stopPropagation();

    // Ignore auto-repeat
    if (e.repeat) return;

    // Reject IME / composition / dead keys
    if (e.isComposing || e.keyCode === 229 || e.key === "Process" || e.key === "Dead" || e.key === "Compose") {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "IME and dead keys cannot be bound.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    const hasCtrl = !!e.ctrlKey;
    const hasShift = !!e.shiftKey;
    const hasAlt = !!e.altKey;
    const hasMeta = !!e.metaKey;
    const hasAltGraph = typeof e.getModifierState === "function" && e.getModifierState("AltGraph");

    // Escape cancels recording when pressed alone
    if (e.key === "Escape" && !hasCtrl && !hasShift && !hasAlt && !hasMeta) {
      cancelHotkeyRecording(true);
      return;
    }

    // Reject Win / Meta chords
    if (hasMeta || e.key === "Meta" || e.key === "OS") {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "Win key chords are reserved by Windows.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    // Modifier-only press: show live held modifier preview without committing
    if (isModifierKey(e.key)) {
      const held = [];
      if (hasCtrl) held.push("Ctrl");
      if (hasShift) held.push("Shift");
      if (hasAlt) held.push("Alt");
      ui.hotkeyRec.error = null;
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.draftText = held.length ? (held.join(" + ") + " + …") : "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    const fn = parseFunctionKeyVk(e);

    // Reject F12 explicitly
    if (fn && fn.num === 12) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "F12 is reserved for system tools. Choose F1–F11.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    // Reject AltGr-like Ctrl+Alt text chords
    if ((hasAltGraph || (hasCtrl && hasAlt)) && !fn) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "Ctrl + Alt text chords conflict with AltGr. Use 2 modifiers + F1–F11.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    // Reject OS navigation / security chords
    if (OS_NAV_SECURITY_KEYS.has(e.key) || OS_NAV_SECURITY_KEYS.has(e.code)) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "OS navigation and security keys cannot be bound. Choose F1–F11.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    const modCount = (hasCtrl ? 1 : 0) + (hasShift ? 1 : 0) + (hasAlt ? 1 : 0);
    if (modCount === 0) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "Bare keys cannot be bound. Use 2 modifiers + F1–F11.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    if (modCount !== 2) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "Use exactly 2 modifiers (Ctrl, Shift, or Alt) plus F1–F11.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    if (!fn || fn.num < 1 || fn.num > 11) {
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = "Choose a function key from F1 to F11 with 2 modifiers.";
      ui.hotkeyRec.draftText = "Press 2 modifiers + F1–F11…";
      syncHotkeyDomOnly();
      return;
    }

    const modifiers = (hasCtrl ? MOD_CONTROL : 0) | (hasShift ? MOD_SHIFT : 0) | (hasAlt ? MOD_ALT : 0);
    const label = formatChord(modifiers, fn.vk);

    ui.hotkeyRec.error = null;
    ui.hotkeyRec.pendingCommit = {
      modifiers,
      vk: fn.vk,
      label,
      primaryCode: e.code || ("F" + fn.num)
    };
    ui.hotkeyRec.draftText = `Release to save ${label}…`;
    syncHotkeyDomOnly();
  }

  function handleRecorderKeyUp(e) {
    if (!ui.hotkeyRec.active) return;

    const pending = ui.hotkeyRec.pendingCommit;
    if (!pending) return;

    e.preventDefault();
    e.stopPropagation();

    // Commit once the primary function key (or any modifier) is released
    const fn = parseFunctionKeyVk(e);
    const matchesPrimary = (fn && fn.vk === pending.vk) || (e.code && e.code === pending.primaryCode);
    if (!matchesPrimary && !isModifierKey(e.key)) return;

    const commit = pending;
    ui.hotkeyRec.active = false;
    ui.hotkeyRec.pendingCommit = null;
    ui.hotkeyRec.error = null;
    ui.hotkeyRec.draftText = null;

    postCmd({
      type: "setFullscreenHotkey",
      enabled: true,
      modifiers: commit.modifiers,
      vk: commit.vk,
      label: commit.label
    });

    syncHotkeyDomOnly();
    const btn = document.getElementById("hotkey-record-btn");
    if (btn) btn.focus({ preventScroll: true });
  }

  // Cancel recording cleanly if focus leaves the recorder scope
  document.addEventListener("focusout", (e) => {
    if (!ui.hotkeyRec.active) return;
    const scope = document.querySelector("[data-hotkey-scope]");
    const next = e.relatedTarget;
    if (!scope || (next && scope.contains(next))) return;
    window.setTimeout(() => {
      if (!ui.hotkeyRec.active) return;
      const curScope = document.querySelector("[data-hotkey-scope]");
      if (!curScope || !curScope.contains(document.activeElement)) {
        cancelHotkeyRecording(false);
      }
    }, 0);
  });

  // =========================================================================
  // Event Wiring
  // =========================================================================
  document.addEventListener("keydown", (e) => {
    if (ui.hotkeyRec.active) {
      handleRecorderKeyDown(e);
      return;
    }

    if (e.key === "Escape" && ui.surface === "tray") {
      e.preventDefault();
      postCmd({ type: "dismissPopover" });
      return;
    }

    // Arrow / Home / End keyboard navigation inside segmented groups & rung rail
    const isNav = e.key === "ArrowRight" || e.key === "ArrowLeft" || e.key === "ArrowUp" || e.key === "ArrowDown" || e.key === "Home" || e.key === "End";
    if (!isNav) return;

    const group = e.target.closest(".seg, .rung-rail, .tile-row, .swatch-group");
    if (!group) return;

    const buttons = Array.from(group.querySelectorAll("button")).filter((b) => !b.disabled);
    const idx = buttons.indexOf(e.target);
    if (idx === -1 || buttons.length === 0) return;

    e.preventDefault();
    let nextIdx = idx;
    if (e.key === "ArrowRight" || e.key === "ArrowDown") nextIdx = (idx + 1) % buttons.length;
    else if (e.key === "ArrowLeft" || e.key === "ArrowUp") nextIdx = (idx - 1 + buttons.length) % buttons.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = buttons.length - 1;

    buttons[nextIdx].focus({ preventScroll: true });
    if (group.classList.contains("seg") || group.classList.contains("tile-row") || group.classList.contains("swatch-group")) {
      buttons[nextIdx].click();
    }
  }, true);

  document.addEventListener("keyup", (e) => {
    if (ui.hotkeyRec.active) {
      handleRecorderKeyUp(e);
    }
  }, true);

  // Rung hover/focus detail readout (returns to active/proposed rung on exit)
  document.addEventListener("mouseover", (e) => {
    const btn = e.target.closest(".rung-btn[data-rung-detail]");
    if (!btn) return;
    ui.hoveredRung = parseInt(btn.dataset.rung, 10);
    updateRungDetailText();
  });

  document.addEventListener("mouseout", (e) => {
    const btn = e.target.closest(".rung-btn[data-rung-detail]");
    if (!btn) return;
    if (e.relatedTarget && btn.contains(e.relatedTarget)) return;
    ui.hoveredRung = null;
    updateRungDetailText();
  });

  document.addEventListener("focusin", (e) => {
    const btn = e.target.closest(".rung-btn[data-rung-detail]");
    if (!btn) return;
    ui.focusedRung = parseInt(btn.dataset.rung, 10);
    updateRungDetailText();
  });

  document.addEventListener("focusout", (e) => {
    const btn = e.target.closest(".rung-btn[data-rung-detail]");
    if (!btn) return;
    ui.focusedRung = null;
    updateRungDetailText();
  });

  // Persist open/closed state of Advanced disclosure
  document.addEventListener("toggle", (e) => {
    if (e.target && e.target.id === "advanced-disclosure") {
      ui.advancedOpen = e.target.open;
    }
  }, true);

  // Native titlebar drag & double-click maximize
  document.addEventListener("mousedown", (e) => {
    if (e.button !== 0) return;
    if (e.target.closest("[data-drag-region='true']")) {
      postCmd({ type: "dragWindow" });
    }
  });

  document.addEventListener("dblclick", (e) => {
    if (e.target.closest("[data-drag-region='true']")) {
      postCmd({ type: "windowAction", action: "maximize" });
    }
  });

  // Click actions
  document.addEventListener("click", (e) => {
    const btn = e.target.closest("button");
    if (!btn || btn.disabled) return;
    const act = btn.dataset.action;
    if (!act) return;

    if (act === "set-control-mode") {
      postCmd({ type: "setControlMode", mode: btn.dataset.mode });
    } else if (act === "select-rung") {
      const rung = parseInt(btn.dataset.rung, 10);
      if (Number.isFinite(rung)) postCmd({ type: "selectRung", rung });
    } else if (act === "set-game-mode") {
      postCmd({ type: "setGameMode", mode: btn.dataset.value });
    } else if (act === "set-ai-mode") {
      postCmd({ type: "setAiMode", mode: btn.dataset.value });
    } else if (act === "set-game-rule-tier") {
      postCmd({ type: "setGameRuleTier", exe: btn.dataset.exe, tier: btn.dataset.value });
    } else if (act === "reset-learned-rung") {
      postCmd({ type: "resetLearnedRung", exe: btn.dataset.exe });
    } else if (act === "report-issue") {
      postCmd({ type: "reportIssueWithLogs" });
    } else if (act === "export-diagnostics") {
      postCmd({ type: "exportDiagnostics" });
    } else if (act === "set-island-behavior") {
      postCmd({ type: "setIslandBehavior", behavior: btn.dataset.value });
    } else if (act === "set-island-placement") {
      postCmd({ type: "setIslandPlacement", placement: btn.dataset.value });
    } else if (act === "toggle-living-presence") {
      const cur = ui.snap && ui.snap.settings ? ui.snap.settings.livingPresence !== false : true;
      postCmd({ type: "setLivingPresence", enabled: !cur });
    } else if (act === "toggle-fullscreen-hotkey") {
      const st = ui.snap && ui.snap.settings ? ui.snap.settings : {};
      const nextEnabled = !st.fullscreenHotkeyEnabled;
      const chord = st.fullscreenHotkeyChord ? parseChordToMeta(st.fullscreenHotkeyChord) : DEFAULT_HOTKEY;
      postCmd({
        type: "setFullscreenHotkey",
        enabled: nextEnabled,
        modifiers: chord.modifiers,
        vk: chord.vk,
        label: chord.label
      });
    } else if (act === "hotkey-start" || act === "hotkey-capture-click") {
      if (!ui.hotkeyRec.active) startHotkeyRecording();
    } else if (act === "hotkey-cancel") {
      cancelHotkeyRecording(true);
    } else if (act === "hotkey-clear") {
      ui.hotkeyRec.active = false;
      ui.hotkeyRec.pendingCommit = null;
      ui.hotkeyRec.error = null;
      ui.hotkeyRec.draftText = null;
      postCmd({ type: "clearFullscreenHotkey" });
      syncHotkeyDomOnly();
    } else if (act === "set-theme") {
      postCmd({ type: "setTheme", theme: btn.dataset.value });
    } else if (act === "set-accent") {
      postCmd({ type: "setAccent", accent: btn.dataset.value });
    } else if (act === "set-glass") {
      postCmd({ type: "setGlass", glass: btn.dataset.value });
    } else if (act === "set-thermal-preset") {
      postCmd({ type: "setThermalPreset", preset: btn.dataset.value });
    } else if (act === "toggle-dry-run") {
      const st = ui.snap && ui.snap.settings ? ui.snap.settings : {};
      if (st.dryRunLockedReason) return;
      postCmd({ type: "setDryRun", enabled: !st.dryRun });
    } else if (act === "relaunch-elevated") {
      postCmd({ type: "relaunchElevated" });
    } else if (act === "restore-stock") {
      postCmd({ type: "restoreStock" });
    } else if (act === "check-for-updates") {
      postCmd({ type: "checkForUpdates" });
    } else if (act === "install-update") {
      postCmd({ type: "installUpdate" });
    } else if (act === "toggle-auto-check-updates") {
      const cur = ui.snap && ui.snap.about ? ui.snap.about.autoCheckUpdates !== false : true;
      postCmd({ type: "setAutoCheckUpdates", enabled: !cur });
    } else if (act === "open-external-url") {
      if (btn.dataset.url) postCmd({ type: "openExternalUrl", url: btn.dataset.url });
    } else if (act === "toggle-adv") {
      const key = btn.dataset.key;
      if (!key) return;
      const st = ui.snap && ui.snap.settings ? ui.snap.settings : {};
      postCmd({ type: "setAdvancedOption", key, value: !st[key] });
    } else if (act === "open-dashboard") {
      const target = normalizePage(btn.dataset.page);
      if (ui.surface === "tray") {
        postCmd({ type: "openDashboard", page: target });
      } else if (target) {
        if (ui.hotkeyRec.active) cancelHotkeyRecording(false);
        const pageChanged = target !== ui.dashPage;
        ui.dashPage = target;
        ui.hoveredRung = null;
        ui.focusedRung = null;
        render({ resetScroll: pageChanged });
      }
    } else if (act === "open-page") {
      const target = normalizePage(btn.dataset.page);
      if (!target) return;
      if (ui.hotkeyRec.active) cancelHotkeyRecording(false);
      const pageChanged = target !== ui.dashPage;
      ui.dashPage = target;
      ui.hoveredRung = null;
      ui.focusedRung = null;
      render({ resetScroll: pageChanged });
    } else if (act === "win-min") {
      postCmd({ type: "windowAction", action: "minimize" });
    } else if (act === "win-max") {
      postCmd({ type: "windowAction", action: "maximize" });
    } else if (act === "win-close") {
      postCmd({ type: "windowAction", action: "close" });
    }
  });

  // Select changes
  document.addEventListener("change", (e) => {
    const el = e.target;
    const act = el && el.dataset ? el.dataset.action : null;
    if (!act) return;

    if (act === "set-idle-delay") {
      const seconds = parseInt(el.value, 10);
      if (seconds === 60 || seconds === 120 || seconds === 300 || seconds === 0) {
        postCmd({ type: "setIdleDelay", seconds });
      }
    } else if (act === "set-wireless-receiver") {
      postCmd({ type: "setAdvancedOption", key: "wirelessReceiver", value: String(el.value || "None selected") });
    }
  });

  // =========================================================================
  // Host Entry Points
  // =========================================================================
  window.__PS_RECEIVE__ = function (snapshot) {
    if (!snapshot || typeof snapshot !== "object") return;
    ui.snap = snapshot;

    const reqPage = normalizePage(snapshot.requestedPage);
    const pageChanged = ui.surface !== "tray" && reqPage != null && reqPage !== ui.dashPage;
    if (reqPage && ui.surface !== "tray") {
      if (ui.hotkeyRec.active && reqPage !== ui.dashPage) {
        cancelHotkeyRecording(false);
      }
      ui.dashPage = reqPage;
    }

    // Never interrupt an active hotkey recording on live telemetry ticks!
    if (ui.hotkeyRec.active) {
      applyRootAttributes(snapshot);
      return;
    }

    // Avoid rebuilding the DOM while user is interacting with a native <select>
    const active = document.activeElement;
    if (active && active.tagName === "SELECT" && !pageChanged && document.getElementById("app").firstElementChild) {
      applyRootAttributes(snapshot);
      return;
    }

    render({ resetScroll: pageChanged });
  };

  window.__PS_SET_PAGE__ = function (page) {
    const next = normalizePage(page);
    if (!next || ui.surface === "tray") return;
    if (ui.hotkeyRec.active && next !== ui.dashPage) cancelHotkeyRecording(false);
    const pageChanged = next !== ui.dashPage;
    ui.dashPage = next;
    render({ resetScroll: pageChanged });
  };

  if (sysColorQuery && typeof sysColorQuery.addEventListener === "function") {
    sysColorQuery.addEventListener("change", () => {
      if (ui.snap && ui.snap.settings && ui.snap.settings.theme === "system") {
        if (isStandalone) {
          ui.snap.resolvedTheme = sysColorQuery.matches ? "light" : "dark";
        }
        applyRootAttributes(ui.snap);
      }
    });
  }

  // Boot: notify host or hydrate standalone preview fixture
  if (isStandalone) {
    ui.snap = buildStandaloneSnapshot();
    render({ resetScroll: true });
  } else {
    postCmd({ type: "ready", surface: ui.surface });
  }
})();
