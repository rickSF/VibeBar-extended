(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const $ = (id) => document.getElementById(id);

  const APP_THEME_STORAGE_KEY = "vibebar.appTheme";
  let activeSeq = null;
  let currentThemePref = normalizeThemePref(document.documentElement?.dataset?.themePref);

  function normalizeThemePref(raw) {
    const v = String(raw || "").trim().toLowerCase();
    if (v === "light" || v === "dark" || v === "system") return v;
    return "system";
  }

  function applyHoverTheme(pref, fallbackResolved) {
    const rawPref = typeof pref === "string" ? pref.trim().toLowerCase() : "";
    const hasPref = rawPref === "system" || rawPref === "light" || rawPref === "dark";
    const normPref = hasPref ? rawPref : currentThemePref;
    currentThemePref = normPref;
    const normResolved =
      fallbackResolved === "dark" || fallbackResolved === "light" ? fallbackResolved : null;

    let resolved;
    if (normPref === "light" || normPref === "dark") {
      resolved = normPref;
    } else if (normResolved) {
      resolved = normResolved;
    } else if (window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches) {
      resolved = "dark";
    } else {
      resolved = "light";
    }
    document.documentElement.dataset.theme = resolved;
    document.documentElement.dataset.themePref = normPref;
    if (hasPref) {
      try {
        window.localStorage?.setItem(APP_THEME_STORAGE_KEY, normPref);
      } catch (_) {}
    }
  }

  const PROVIDER_ICONS = {
    antigravity: "./icons/antigravity-color.svg",
    codex: "./icons/codex-color.svg",
    claude: "./icons/claude-color.svg",
    grok: "./icons/grok-color.svg",
    kimi: "./icons/kimi-color.svg",
    minimax: "./icons/minimax-color.svg",
    codebuddy: "./icons/codebuddy-color.svg",
    qoder: "./icons/qoder-color.svg",
    trae: "./icons/trae-color.svg",
    commandcode: "./icons/commandcode-color.svg",
  };

  const SHORT_NAMES = {
    antigravity: "Agy",
    codex: "Codex",
    claude: "Claude",
    grok: "Grok",
    kimi: "Kimi",
    minimax: "MiniMax",
    codebuddy: "Buddy",
    qoder: "Qoder",
    trae: "TRAE",
    commandcode: "Cmd",
  };

  const TEXT = {
    en: {
      weekly: "Weekly",
      fiveHour: "5H",
      left: "left",
      resetsIn: (t) => `Resets in ${t}`,
      syncing: "Syncing…",
      syncFailed: "Sync failed",
      staleShort: "Stale",
      notChecked: "Not checked",
      justNow: "just now",
      secsAgo: (n) => `${n}s ago`,
      minsAgo: (n) => `${n}m ago`,
      hoursAgo: (n) => `${n}h ago`,
      daysAgo: (n) => `${n}d ago`,
      apiKeyBadge: "API Key",
      apiKeyNote: "API Key mode · Offline local token analytics active",
      teamBadge: "Team",
      teamNote: "Team plan · Offline local token analytics active",
      localBadge: "Local",
      localNote: "Offline local token analytics active",
      refreshingNote: "Querying official local CLI…",
      uncheckedNote: "Click to open dashboard and check quota",
      errorNote: "Quota check failed · Click to view details",
      todayTokensLabel: "Today Tokens",
      cacheHitLabel: "Cache Hit",
      turnsCount: (n) => `${n} turns`,
      footerSubtitle: "Zero-OAuth · All CLIs offline",
      openFull: "Open",
      officialCli: (name) => `${name} Official CLI`,
    },
    zh: {
      weekly: "每周额度",
      fiveHour: "5小时",
      left: "剩余",
      resetsIn: (t) => `${t} 后重置`,
      syncing: "同步中…",
      syncFailed: "同步失败",
      staleShort: "旧数据",
      notChecked: "未查询",
      justNow: "刚刚",
      secsAgo: (n) => `${n}s 前`,
      minsAgo: (n) => `${n}m 前`,
      hoursAgo: (n) => `${n}h 前`,
      daysAgo: (n) => `${n}d 前`,
      apiKeyBadge: "API Key",
      apiKeyNote: "API Key 模式 · 本地离线 Token 统计正常运行",
      teamBadge: "Team",
      teamNote: "团队计划 · 本地离线 Token 统计正常运行",
      localBadge: "纯离线",
      localNote: "纯离线本地 Token 统计正常运行",
      refreshingNote: "正在通过本机官方 CLI 查询额度…",
      uncheckedNote: "点击展开完整面板并刷新额度",
      errorNote: "额度同步异常 · 点击查看详情",
      todayTokensLabel: "今日 Token",
      cacheHitLabel: "缓存命中率",
      turnsCount: (n) => `${n} 轮`,
      footerSubtitle: "零 OAuth · 全部 CLI 离线汇总",
      openFull: "点击展开",
      officialCli: (name) => `${name} 官方 CLI`,
    },
  };

  function levelClass(pct) {
    const n = Number(pct) || 0;
    if (n <= 10) return "level-critical";
    if (n <= 20) return "level-low";
    return "level-ok";
  }

  function formatPct(pct) {
    const n = Math.max(0, Math.min(100, Number(pct) || 0));
    if (n <= 0) return "0%";
    if (n >= 100) return "100%";
    if (n > 99.5) return "99%";
    if (n < 1) return "<1%";
    return `${Math.round(n)}%`;
  }

  function formatRelative(iso, dict) {
    if (!iso) return dict.notChecked;
    const ms = Date.parse(iso);
    if (!Number.isFinite(ms)) return dict.notChecked;
    const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
    if (diffSec < 15) return dict.justNow;
    if (diffSec < 60) return dict.secsAgo(diffSec);
    const mins = Math.floor(diffSec / 60);
    if (mins < 60) return dict.minsAgo(mins);
    const hours = Math.floor(mins / 60);
    if (hours < 24) return dict.hoursAgo(hours);
    return dict.daysAgo(Math.floor(hours / 24));
  }

  function escapeHtml(raw) {
    return String(raw ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function renderBarHtml(label, metric, dict) {
    const pct = Math.max(0, Math.min(100, Number(metric.remaining_percent) || 0));
    const lvl = levelClass(pct);
    const resetText = metric.resets_in ? dict.resetsIn(metric.resets_in) : "";
    return `
      <div class="hp-bar-box">
        <div class="hp-bar-top">
          <span class="hp-bar-label">${escapeHtml(label)}</span>
          <span class="hp-bar-pct ${lvl}">${formatPct(pct)}</span>
        </div>
        <div class="hp-bar-track">
          <div class="hp-bar-fill ${lvl}" style="width:${pct.toFixed(1)}%"></div>
        </div>
        ${resetText ? `<span class="hp-bar-reset">${escapeHtml(resetText)}</span>` : ""}
      </div>
    `;
  }

  function renderPreview(payload) {
    if (!payload) return false;
    applyHoverTheme(payload.theme, payload.resolved_theme);
    const dict = payload.language === "zh" ? TEXT.zh : TEXT.en;
    document.documentElement.lang = payload.language === "zh" ? "zh-CN" : "en";

    // Header updated badge
    const updatedWrap = $("hp-updated");
    const updatedText = $("hp-updated-text");
    updatedWrap.classList.remove("is-refreshing", "is-error", "is-muted");
    if (payload.refreshing) {
      updatedWrap.classList.add("is-refreshing");
      updatedText.textContent = dict.syncing;
    } else if (payload.mode_kind === "error") {
      updatedWrap.classList.add("is-error");
      updatedText.textContent = dict.syncFailed;
    } else if ((payload.stale || payload.error_hint) && payload.fetched_at) {
      updatedWrap.classList.add("is-error");
      updatedText.textContent = `${dict.staleShort} · ${formatRelative(payload.fetched_at, dict)}`;
    } else if (!payload.fetched_at) {
      updatedWrap.classList.add("is-muted");
      updatedText.textContent = dict.notChecked;
    } else {
      updatedText.textContent = formatRelative(payload.fetched_at, dict);
    }

    // Active provider header
    const iconEl = $("hp-prov-icon");
    iconEl.src = PROVIDER_ICONS[payload.provider] || PROVIDER_ICONS.antigravity;
    $("hp-prov-name").textContent = payload.provider_name || "VibeBar";

    const planEl = $("hp-plan-chip");
    if (payload.plan) {
      planEl.textContent = payload.plan;
      planEl.classList.remove("hidden");
    } else {
      planEl.classList.add("hidden");
    }

    $("hp-group-sub").textContent =
      payload.group_name || dict.officialCli(payload.provider_name || "");

    // Primary hero stat
    const valEl = $("hp-primary-val");
    const unitEl = $("hp-primary-unit");
    valEl.className = "hp-primary-val";
    unitEl.textContent = "";

    if (
      payload.mode_kind === "quota" &&
      typeof payload.primary_remaining_percent === "number"
    ) {
      const pct = payload.primary_remaining_percent;
      valEl.textContent = formatPct(pct);
      valEl.classList.add(levelClass(pct));
      unitEl.textContent = dict.left;
    } else if (payload.mode_kind === "api_key") {
      valEl.textContent = dict.apiKeyBadge;
      valEl.classList.add("level-tag");
    } else if (payload.mode_kind === "team") {
      valEl.textContent = dict.teamBadge;
      valEl.classList.add("level-tag");
    } else if (payload.mode_kind === "local_only") {
      valEl.textContent = dict.localBadge;
      valEl.classList.add("level-tag");
    } else if (payload.mode_kind === "error") {
      valEl.textContent = dict.syncFailed;
      valEl.classList.add("level-tag", "is-error");
    } else if (payload.mode_kind === "refreshing") {
      valEl.textContent = dict.syncing;
      valEl.classList.add("level-tag");
    } else {
      valEl.textContent = dict.notChecked;
      valEl.classList.add("level-tag");
    }

    // Metrics area
    const metricsEl = $("hp-metrics");
    metricsEl.classList.remove("dual");
    if (payload.mode_kind === "quota") {
      const blocks = [];
      if (payload.weekly) {
        blocks.push(renderBarHtml(dict.weekly, payload.weekly, dict));
      }
      if (payload.five_hour) {
        blocks.push(renderBarHtml(dict.fiveHour, payload.five_hour, dict));
      }
      if (blocks.length >= 2) {
        metricsEl.classList.add("dual");
      }
      metricsEl.innerHTML = blocks.join("");
    } else {
      let note = dict.uncheckedNote;
      let isErr = false;
      if (payload.mode_kind === "api_key") note = dict.apiKeyNote;
      else if (payload.mode_kind === "team") note = dict.teamNote;
      else if (payload.mode_kind === "local_only") note = dict.localNote;
      else if (payload.mode_kind === "refreshing") note = dict.refreshingNote;
      else if (payload.mode_kind === "error") {
        note = dict.errorNote;
        isErr = true;
      }
      metricsEl.innerHTML = `<div class="hp-note-box${isErr ? " is-error" : ""}">${escapeHtml(note)}</div>`;
    }

    // Today Tokens & Cache Hit Rate Bento Strip
    $("hp-today-tok-label").textContent = dict.todayTokensLabel;
    $("hp-cache-hit-label").textContent = dict.cacheHitLabel;

    const tokValEl = $("hp-today-tok-val");
    const turnsEl = $("hp-today-turns");
    if (payload.today_tokens_formatted) {
      tokValEl.textContent = payload.today_tokens_formatted;
      tokValEl.classList.remove("is-muted");
    } else {
      tokValEl.textContent = "--";
      tokValEl.classList.add("is-muted");
    }
    turnsEl.textContent =
      typeof payload.today_turns === "number" && payload.today_turns > 0
        ? dict.turnsCount(payload.today_turns)
        : "";

    const hitValEl = $("hp-cache-hit-val");
    const hitBarEl = $("hp-cache-hit-bar");
    hitValEl.classList.remove("is-muted", "hit-high", "hit-low");
    hitBarEl.classList.remove("hit-mid", "hit-low");
    if (
      typeof payload.today_cache_hit_percent === "number" &&
      payload.today_cache_hit_formatted
    ) {
      const rate = Math.max(0, Math.min(100, payload.today_cache_hit_percent));
      hitValEl.textContent = payload.today_cache_hit_formatted;
      hitBarEl.style.width = `${rate.toFixed(1)}%`;
      if (rate >= 50) {
        hitValEl.classList.add("hit-high");
      } else if (rate < 20) {
        hitValEl.classList.add("hit-low");
        hitBarEl.classList.add("hit-low");
      } else {
        hitBarEl.classList.add("hit-mid");
      }
    } else {
      hitValEl.textContent = "--";
      hitValEl.classList.add("is-muted");
      hitBarEl.style.width = "0%";
    }

    // Other installed CLIs quick strip
    const othersEl = $("hp-others");
    const others = Array.isArray(payload.other_providers)
      ? payload.other_providers
      : [];
    if (others.length > 0) {
      othersEl.classList.remove("hidden");
      othersEl.innerHTML = others
        .map((item) => {
          const icon = PROVIDER_ICONS[item.provider] || PROVIDER_ICONS.antigravity;
          const shortName = SHORT_NAMES[item.provider] || item.name || item.provider;
          const isStale = Boolean(item.stale);
          const hasPct = typeof item.remaining_percent === "number";
          const valText = hasPct
            ? formatPct(item.remaining_percent)
            : item.status_tag || "--";
          const valCls = isStale
            ? "hp-other-val is-stale"
            : hasPct
              ? `hp-other-val ${levelClass(item.remaining_percent)}`
              : "hp-other-val is-tag";
          const staleBadge = isStale
            ? `<span class="hp-other-stale-tag">${escapeHtml(dict.staleShort)}</span>`
            : "";
          return `
            <div class="hp-other-pill${isStale ? " is-stale" : ""}">
              <span class="hp-other-left">
                <img class="hp-other-icon" src="${icon}" width="13" height="13" alt="" />
                <span class="hp-other-name">${escapeHtml(shortName)}</span>
              </span>
              <span class="hp-other-right">
                ${staleBadge}
                <span class="${valCls}">${escapeHtml(valText)}</span>
              </span>
            </div>
          `;
        })
        .join("");
    } else {
      othersEl.classList.add("hidden");
      othersEl.innerHTML = "";
    }

    // Obsidian footer
    $("hp-footer-stat").textContent = dict.footerSubtitle;
    $("hp-footer-cta-text").textContent = dict.openFull;

    activeSeq = typeof payload.seq === "number" ? payload.seq : null;
    $("hover-shell").classList.add("ready");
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

  async function presentPreview(payload) {
    if (!renderPreview(payload)) return;
    const seq = activeSeq;
    await waitForPaintOrTimeout(50);
    if (activeSeq !== seq) return;
    try {
      await invoke("show_tray_hover_window", { seq });
    } catch (_) {}
  }

  async function init() {
    const shell = $("hover-shell");
    document.documentElement.addEventListener("mouseenter", () => {
      invoke("set_tray_hover_card_hovered", { hovered: true }).catch(() => {});
    });
    document.documentElement.addEventListener("mouseleave", () => {
      invoke("set_tray_hover_card_hovered", { hovered: false }).catch(() => {});
    });

    const openMain = () => {
      invoke("open_main_from_hover_preview").catch(() => {});
    };
    shell.addEventListener("click", openMain);
    shell.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        openMain();
      }
    });

    await listen("tray-hover-preview-update", async (event) => {
      if (event && event.payload) {
        await presentPreview(event.payload);
      }
    });

    await listen("quota-state-updated", (event) => {
      const snap = event?.payload;
      if (snap && (snap.settings?.theme || snap.resolved_theme)) {
        applyHoverTheme(snap.settings?.theme, snap.resolved_theme);
      }
    });

    const pending = await invoke("get_tray_hover_preview");
    if (pending) {
      await presentPreview(pending);
    }
  }

  init().catch(() => {});
})();
