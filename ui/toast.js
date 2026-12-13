(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const APP_THEME_STORAGE_KEY = "vibebar.appTheme";
  const AUTO_DISMISS_MS = 8000;
  let dismissTimer = null;
  let remainingMs = AUTO_DISMISS_MS;
  let startedAt = Date.now();
  let activeSeq = null;
  let revealingSeq = null;
  let isActive = false;
  let currentThemePref = normalizeThemePref(
    document.documentElement?.dataset?.themePref
  );

  function normalizeThemePref(raw) {
    const v = String(raw || "").trim().toLowerCase();
    if (v === "light" || v === "dark" || v === "system") return v;
    return "system";
  }

  function getSystemResolvedTheme() {
    if (
      typeof window !== "undefined" &&
      window.matchMedia &&
      window.matchMedia("(prefers-color-scheme: dark)").matches
    ) {
      return "dark";
    }
    return "light";
  }

  function normalizeResolvedTheme(raw) {
    const value = String(raw || "").trim().toLowerCase();
    return value === "dark" || value === "light" ? value : null;
  }

  function applyToastTheme(pref, fallbackResolved) {
    const rawPref = typeof pref === "string" ? pref.trim().toLowerCase() : "";
    const hasPref = rawPref === "system" || rawPref === "light" || rawPref === "dark";
    const normPref = hasPref ? normalizeThemePref(rawPref) : currentThemePref;
    const normFallback = normalizeResolvedTheme(fallbackResolved);
    currentThemePref = normPref;

    let resolved;
    if (normPref === "light" || normPref === "dark") {
      resolved = normPref;
    } else if (normFallback) {
      resolved = normFallback;
    } else {
      resolved = getSystemResolvedTheme();
    }

    document.documentElement.dataset.theme = resolved;
    document.documentElement.dataset.themePref = normPref;
    if (hasPref) {
      try {
        window.localStorage?.setItem(APP_THEME_STORAGE_KEY, normPref);
      } catch (_) {}
    }
  }

  const $ = (id) => document.getElementById(id);

  const PROVIDER_NAMES = {
    antigravity: "Antigravity",
    codex: "Codex",
    claude: "Claude Code",
    grok: "Grok",
    kimi: "Kimi Code",
    minimax: "MiniMax",
    codebuddy: "CodeBuddy",
    qoder: "Qoder",
    trae: "TRAE CLI",
    commandcode: "Command Code",
  };

  const TEXT = {
    en: {
      warningTitle: (th) => `Low Quota · ≤${th}%`,
      criticalTitle: (th) => `Critical Quota · ≤${th}%`,
      testTag: "Preview",
      win5h: "5H",
      winWeekly: "Weekly",
      resetsIn: (t) => `Resets in ${t}`,
      moreSuffix: (n) => `+${n} more pool${n > 1 ? "s" : ""} low`,
      clickHint: "Click to inspect quota details",
      dismiss: "Dismiss",
    },
    zh: {
      warningTitle: (th) => `余额预警 · ≤${th}%`,
      criticalTitle: (th) => `余额告急 · ≤${th}%`,
      testTag: "演示",
      win5h: "5小时额度",
      winWeekly: "每周额度",
      resetsIn: (t) => `${t} 后重置`,
      moreSuffix: (n) => `另有 ${n} 项额度偏低`,
      clickHint: "点击查看模型额度明细",
      dismiss: "关闭",
    },
  };

  function formatCompactPct(v) {
    const n = Math.max(0, Math.min(100, Number(v) || 0));
    if (n <= 0) return "0%";
    if (n >= 100) return "100%";
    if (n > 99.9) return "99.9%";
    if (n < 0.1) return "<0.1%";
    return `${n.toFixed(1)}%`;
  }

  function clearTimer() {
    if (dismissTimer) {
      clearTimeout(dismissTimer);
      dismissTimer = null;
    }
  }

  function deactivate() {
    isActive = false;
    activeSeq = null;
    revealingSeq = null;
    clearTimer();
  }

  function startTimer() {
    clearTimer();
    if (!isActive) return;
    const seq = activeSeq;
    startedAt = Date.now();
    dismissTimer = setTimeout(() => {
      if (!isActive || activeSeq !== seq) return;
      deactivate();
      invoke("dismiss_alert_toast", { seq }).catch(() => {});
    }, remainingMs);
  }

  function pauseTimer() {
    if (dismissTimer) {
      clearTimeout(dismissTimer);
      dismissTimer = null;
      remainingMs = Math.max(400, remainingMs - (Date.now() - startedAt));
    }
  }

  function renderAlert(payload) {
    if (!payload || !Array.isArray(payload.items) || !payload.items.length) return false;
    const dict = payload.language === "zh" ? TEXT.zh : TEXT.en;
    const primary = payload.items[0];
    const extraCount = payload.items.length - 1;
    const isCritical = primary.severity === "critical";

    const root = $("desktop-toast");
    root.classList.toggle("severity-critical", isCritical);
    root.classList.toggle("severity-warning", !isCritical);

    $("dt-icon").innerHTML = isCritical
      ? `<svg viewBox="0 0 16 16" width="17" height="17" fill="none"><path d="M8 2.2 14 13H2L8 2.2Z" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/><path d="M8 6.2v3.1M8 11.1v.3" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>`
      : `<svg viewBox="0 0 16 16" width="17" height="17" fill="none"><circle cx="8" cy="8" r="5.8" stroke="currentColor" stroke-width="1.5"/><path d="M8 4.9v3.4M8 10.6v.3" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>`;

    $("dt-title").textContent = isCritical
      ? dict.criticalTitle(primary.threshold_percent)
      : dict.warningTitle(primary.threshold_percent);
    $("dt-pct").textContent = formatCompactPct(primary.remaining_percent);

    const testTagEl = $("dt-test-tag");
    if (testTagEl) {
      testTagEl.textContent = dict.testTag;
      testTagEl.classList.toggle("hidden", !payload.is_test);
    }

    const winLabel = primary.window === "weekly" ? dict.winWeekly : dict.win5h;
    const groupLabel = primary.group_short_name || primary.group_name || "";
    const subParts = [];
    const provName = primary.provider ? PROVIDER_NAMES[primary.provider] : null;
    if (provName && !groupLabel.toLowerCase().includes(provName.toLowerCase())) {
      subParts.push(provName);
    }
    if (groupLabel) {
      subParts.push(groupLabel);
    }
    subParts.push(winLabel);
    if (primary.resets_in) {
      subParts.push(dict.resetsIn(primary.resets_in));
    }
    $("dt-sub").textContent = subParts.join(" · ");

    $("dt-meta").textContent =
      extraCount > 0
        ? `${dict.moreSuffix(extraCount)} · ${dict.clickHint}`
        : dict.clickHint;

    $("dt-close").title = dict.dismiss;
    $("dt-close").setAttribute("aria-label", dict.dismiss);

    const progress = $("dt-progress");
    progress.style.setProperty("--dt-duration", `${AUTO_DISMISS_MS}ms`);
    progress.classList.remove("running");
    void progress.offsetWidth;
    progress.classList.add("running");

    activeSeq = typeof payload.seq === "number" ? payload.seq : null;
    isActive = true;
    remainingMs = AUTO_DISMISS_MS;
    clearTimer();
    if (!root.matches(":hover")) {
      startTimer();
    }
    return true;
  }

  function waitForPaintOrTimeout(ms = 60) {
    return Promise.race([
      new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(resolve))
      ),
      new Promise((resolve) => setTimeout(resolve, ms)),
    ]);
  }

  async function presentAlert(payload) {
    if (payload) {
      applyToastTheme(payload.theme, payload.resolved_theme);
    }
    if (!renderAlert(payload)) return;
    const seq = activeSeq;
    revealingSeq = seq;
    await waitForPaintOrTimeout(50);
    if (!isActive || activeSeq !== seq) {
      if (revealingSeq === seq) revealingSeq = null;
      return;
    }
    try {
      await invoke("show_alert_toast_window", { seq });
    } catch (_) {
      // Ignore transient IPC errors during window lifecycle transitions.
    } finally {
      if (revealingSeq === seq) revealingSeq = null;
    }
  }

  async function init() {
    const root = $("desktop-toast");
    root.addEventListener("mouseenter", pauseTimer);
    root.addEventListener("mouseleave", startTimer);
    document.addEventListener("visibilitychange", () => {
      // Ignore stale hidden transitions while a new toast reveal is in flight.
      if (document.hidden && revealingSeq === null) {
        deactivate();
      }
    });

    $("dt-close").addEventListener("click", (e) => {
      e.stopPropagation();
      const seq = activeSeq;
      deactivate();
      invoke("dismiss_alert_toast", { seq }).catch(() => {});
    });

    root.addEventListener("click", () => {
      deactivate();
      invoke("open_main_from_toast").catch(() => {});
    });

    const handleSystemThemeChange = () => {
      if (currentThemePref !== "system") return;
      document.documentElement.dataset.theme = getSystemResolvedTheme();
    };
    if (window.matchMedia) {
      const darkMql = window.matchMedia("(prefers-color-scheme: dark)");
      if (typeof darkMql.addEventListener === "function") {
        darkMql.addEventListener("change", handleSystemThemeChange);
      } else if (typeof darkMql.addListener === "function") {
        darkMql.addListener(handleSystemThemeChange);
      }
    }

    await listen("quota-state-updated", (event) => {
      const payload = event?.payload;
      if (!payload) return;
      const pref = payload.settings?.theme;
      if (pref || payload.resolved_theme) {
        applyToastTheme(pref, payload.resolved_theme);
      }
    });

    await listen("tauri://theme-changed", (event) => {
      if (currentThemePref !== "system") return;
      applyToastTheme("system", event?.payload);
    });

    await listen("quota-alert-toast-hide", (event) => {
      const hideSeq = event?.payload?.seq;
      if (typeof hideSeq === "number" && activeSeq !== null && hideSeq !== activeSeq) {
        return;
      }
      deactivate();
    });

    await listen("quota-alert-toast", async (event) => {
      if (event && event.payload) {
        await presentAlert(event.payload);
      }
    });

    const pending = await invoke("get_pending_alert");
    if (pending) {
      await presentAlert(pending);
    }
  }

  init().catch(() => {});
})();
