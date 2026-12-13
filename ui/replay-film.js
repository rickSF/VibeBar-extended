"use strict";
// A deterministic timeline in seconds. Preview, seek and export share every frame.
window.replayTiming = {
  wide: { duration: 36, rankStart: 20.44, rankDuration: 6 },
  portrait: { duration: 19, rankStart: 10.6, rankDuration: 4 },
};

// Use the same units for the film, its preview and the usage panel. Round only
// for display, promoting e.g. a rounded 10000 万 to 1 亿.
const replayEnglish = new Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 2 });
window.formatReplayTokens = function (value, zh) {
  const tokens = BigInt(value);
  if (!zh) return replayEnglish.format(tokens);
  if (tokens < 10000n) return String(tokens);
  for (const [scale, suffix] of [[10000n, "万"], [100000000n, "亿"], [1000000000000n, "万亿"]]) {
    const hundredths = (tokens * 100n + scale / 2n) / scale;
    if (hundredths >= 1000000n && suffix !== "万亿") continue;
    const whole = hundredths / 100n;
    const digits = suffix === "万" ? String(whole) : whole.toLocaleString("en-US");
    const decimal = String(hundredths % 100n).padStart(2, "0").replace(/0+$/, "");
    return digits + (decimal ? "." + decimal : "") + " " + suffix;
  }
};

window.createReplayFilm = async function ({
  report,
  namesById,
  zh,
  portrait: P,
  showCost,
  amount,
  coverage,
}) {
  const copy = (cn, en) => (zh ? cn : en);
  const createCanvas = (width, height) =>
    Object.assign(document.createElement("canvas"), { width, height });
  async function loadImage(url) {
    const img = new Image();
    img.src = url;
    await img.decode();
    return img;
  }
  const ids = report.sources.map((s) => s.id),
    names = ids.map((id) => namesById[id]);
  const year = String(report.year),
    daysInYear = new Date(report.year, 1, 29).getMonth() === 1 ? 366 : 365;
  const activeDays = report.sources[0].activeDays;
  const countLabel = copy(activeDays + " 天", activeDays + (activeDays === 1 ? " DAY" : " DAYS"));
  const night = report.moments.night,
    thread = report.moments.longest;
  const talkId = thread?.source || ids[0];
  const title = copy("我的 AI 编程年报", "My year with AI");
  const total = Number(report.exactTokens);
  const compact = (value) => window.formatReplayTokens(value, zh);
  const average = compact(Math.round(total / report.activeDays));
  const counter = (tokens, progress) =>
    compact(progress >= 1 ? tokens : Math.round(Number(tokens) * progress));
  const heroCount = thread?.messages || report.months.filter(Boolean).length;
  const talkCopy = thread
    ? [
        copy("你发消息", "Most messages"),
        copy("最多的对话", "in one chat"),
        copy("条消息", "MESSAGES"),
        year + "   /   " + namesById[talkId].toUpperCase(),
      ]
    : [
        copy("这一年", "Months you"),
        copy("你活跃了", "were active"),
        copy("个月", "MONTHS"),
        year + "   /   REPLAY",
      ];
  const totalLabel = report.incomplete
    ? copy("已读取的年度 Token", "RECORDED TOKENS")
    : ids.includes("qoder")
      ? copy("年度总 Token · 含估算", "TOTAL TOKENS · INCL. ESTIMATES")
      : copy("年度总 Token", "TOTAL TOKENS");
  const price = showCost && report.estimate.pricedTokens > 0;
  const { duration, rankStart, rankDuration } = window.replayTiming[P ? "portrait" : "wide"];
  const hasModels = report.models.length > 0;
  const leaders = hasModels
    ? report.models
    : report.sources
        .slice()
        .sort((a, b) => b.tokens - a.tokens)
        .map((s, i) => ({ model: namesById[s.id], source: s.id, tokens: s.tokens, rank: i + 1 }));
  const ranking = leaders.slice(0, 3).map((row) => {
    const family = row.model.split("-")[0];
    const icon = {
      gpt: "codex",
      claude: "claude",
      gemini: "gemini",
      grok: "grok",
      kimi: "kimi",
      minimax: "minimax",
    }[family];
    const annual = BigInt(report.exactTokens);
    const tenths = (BigInt(row.tokens) * 1000n + annual / 2n) / annual;
    return {
      ...row,
      icon: typeof icon === "string" ? icon : row.source,
      name: row.model
        .replace(/^gpt-/, "GPT-")
        .replace(
          /^claude-(opus|sonnet|haiku)-(\d+)-(\d+)(?=-|$)/,
          (_, family, major, minor) =>
            "Claude " + family[0].toUpperCase() + family.slice(1) + " " + major + "." + minor,
        )
        .replace(/^claude-/, "Claude ")
        .replace(/^gemini-/, "Gemini ")
        .replace(/-sol$/, " Sol")
        .replace(/-astra$/, " Astra")
        .replace(/-pro$/, " Pro")
        .replace(/-codex$/, " Codex"),
      percent:
        tenths === 0n
          ? "<0.1%"
          : tenths === 1000n && BigInt(row.tokens) < annual
            ? ">99.9%"
            : Number(tenths) / 10 + "%",
    };
  });
  const featured = ids.slice(0, 5);
  const W = P ? 1080 : 1920,
    H = P ? 1920 : 1080,
    X = W / 2,
    Y = H / 2;
  const pi = Math.PI,
    ta = pi * 2,
    { sin: S, cos: C, abs: A, round: R, floor: F, exp: E } = Math;
  const clamp = (n) => Math.min(1, Math.max(n, 0)),
    lerp = (a, b, v) => a + (b - a) * v,
    un = (a, b, t) => clamp((t - a) / (b - a));
  function smooth(a, b, t) {
    let v = un(a, b, t);
    return v * v * (3 - 2 * v);
  }
  function ease(a, b, t) {
    let x = un(a, b, t);
    return x < 0.5 ? 8 * x ** 4 : 1 - (-2 * x + 2) ** 4 / 2;
  }
  const out = (a, b, t) => 1 - (1 - un(a, b, t)) ** 4;
  const pop = (a, b, t) => {
    let u = un(a, b, t);
    return 1 - (1 - u) ** 3 * C(5.3 * u);
  };
  const n = (i) => {
    let a = S(i * 368.31 + 41.32) * 43527.411;
    return a - F(a);
  };
  const film = createCanvas(W, H);
  let g = film.getContext("2d");
  const white = "#f7f7f1",
    black = "#0a0b0d",
    blue = "#2545ff",
    acid = "#cdff43",
    mint = "#49ffc1";
  const norm = "Helvetica Neue",
    bold = "Arial Black",
    cn = "Hiragino Sans GB",
    mono = "Menlo";
  let time = 0,
    logo = {},
    card = {},
    back = {},
    vb,
    noise;
  function wrap(fn) {
    g.save();
    fn();
    g.restore();
  }
  function tr(x, y, a = 0, s = 1, b = s) {
    g.translate(x, y);
    if (a) g.rotate(a);
    g.scale(s, b);
  }
  function alpha(a, fn) {
    if (a > 0.001)
      wrap(() => {
        g.globalAlpha *= clamp(a);
        fn();
      });
  }
  function fill(c) {
    g.fillStyle = c;
    g.fill();
  }
  function stroke(c, w = 1) {
    g.lineWidth = w;
    g.strokeStyle = c;
    g.stroke();
  }
  function rect(x, y, w, h, c) {
    g.fillStyle = c;
    g.fillRect(x, y, w, h);
  }
  function round(x, y, w, h, r, c, b, d) {
    g.beginPath();
    g.roundRect(x, y, w, h, r);
    if (c) fill(c);
    if (b) stroke(b, d);
  }
  function dot(x, y, r, c) {
    if (r <= 0) return;
    g.beginPath();
    g.arc(x, y, r, 0, ta);
    fill(c);
  }
  function arc(x, y, r, c, d = 1, a = 0, b = ta) {
    if (r <= 0) return;
    g.beginPath();
    g.arc(x, y, r, a, b);
    stroke(c, d);
  }
  function line(x, y, b, h, c, w = 1) {
    g.beginPath();
    g.moveTo(x, y);
    g.lineTo(b, h);
    stroke(c, w);
  }
  function glow(x, y, r, c) {
    const f = g.createRadialGradient(x, y, 0, x, y, r);
    f.addColorStop(0, c);
    f.addColorStop(1, c.slice(0, 7) + "00");
    rect(x - r, y - r, 2 * r, 2 * r, f);
  }
  function gradient(a, b, x, y, ...colors) {
    const gr = g.createLinearGradient(a, b, x, y);
    colors.forEach((col, i) => gr.addColorStop(i / (colors.length - 1), col));
    return gr;
  }
  function txt(s, x, y, sz, c, font = cn, wt = 700, align = "center", mw = 3000, track = 0, outline = 0) {
    if (!s || sz <= 1) return;
    g.font =
      wt + " " + sz.toFixed(2) + 'px "' + font + '", "' + cn + '", "Microsoft YaHei", Arial, sans-serif';
    g.textAlign = align;
    g.textBaseline = "alphabetic";
    g.letterSpacing = track + "px";
    if (outline) {
      g.strokeStyle = c;
      g.lineWidth = outline;
      g.strokeText(s, x, y, mw);
    } else {
      g.fillStyle = c;
      g.fillText(s, x, y, mw);
    }
  }
  function label(s, x, y, col = white, sz = 25, align = "center", track = 3) {
    txt(s, x, y, sz, col, mono, 500, align, 1700, track);
  }
  function clip(x, y, w, h, fn) {
    wrap(() => {
      g.beginPath();
      g.rect(x, y, w, h);
      g.clip();
      fn();
    });
  }
  function rise(s, x, y, sz, col, t, wd = 1710, f = cn, wt = 700) {
    if (t <= 0) return;
    clip(x - wd / 2 - 8, y - sz * 1.1, wd + 16, sz * 1.36, () =>
      txt(s, x, y + sz * 1.38 * (1 - out(0, 0.55, t)), sz, col, f, wt, "center", wd),
    );
  }
  function glyphs(s, x, y, sz, color, t, font = bold, wLimit = W * 0.87, gap = -0.046, delay = 0.06) {
    if (t < 0) return;
    g.font = "900 " + sz + 'px "' + font + '", Arial, sans-serif';
    g.letterSpacing = "0px";
    const ws = [...s].map((c) => g.measureText(c).width),
      w = ws.reduce((a, b) => a + b) + gap * sz * (ws.length - 1);
    wrap(() => {
      tr(x, y, 0, Math.min(1, wLimit / w), 1);
      let dx = -w / 2;
      clip(dx - 30, -sz * 1.15, w + 60, sz * 1.31, () =>
        [...s].forEach((c, i) => {
          let p = out(0.0, 0.63, t - i * delay),
            dy = (1 - p) * sz * 1.3;
          txt(c, dx, dy, sz, color, font, 900, "left");
          dx += ws[i] + gap * sz;
        }),
      );
    });
  }
  function tile(id, x, y, size, angle = 0, tilt = 0) {
    if (size < 1) return;
    wrap(() => {
      tr(x, y, angle, size / 512);
      g.transform(1, tilt * 0.16, tilt * 0.055, 1 - 0.22 * A(tilt), 0, 0);
      g.drawImage(card[id], -320, -320, 640, 662);
    });
  }
  function mark(id, x, y, size, angle = 0) {
    if (size > 1)
      wrap(() => {
        tr(x, y, angle);
        g.drawImage(logo[id], -size / 2, -size / 2, size, size);
      });
  }
  function surface(w, h, fn) {
    let old = g;
    const canvas = createCanvas(w, h);
    g = canvas.getContext("2d");
    fn();
    g = old;
    return canvas;
  }
  async function setup() {
    vb = await loadImage("./replay/vibebar.png");
    for (const id of new Set(
      [...ids, ...ranking.map((r) => r.icon), talkId, night?.source].filter(Boolean),
    )) {
      logo[id] = await loadImage("./icons/" + id + "-color.svg");
      const dark = ["grok", "kimi"].includes(id);
      card[id] = surface(640, 662, () => {
        g.shadowColor = "#00000060";
        g.shadowBlur = 28;
        g.shadowOffsetY = 27;
        round(64, 64, 512, 520, 102, dark ? "#050609" : "#797b84");
        g.shadowBlur = 0;
        g.shadowOffsetY = 0;
        round(
          64,
          65,
          512,
          516,
          102,
          gradient(64, 64, 576, 576, "#797b80", "#f6f9ff", "#797b80", "#e6ebf8"),
        );
        round(
          64,
          64,
          512,
          512,
          102,
          gradient(64, 64, 488, 610, dark ? "#383839" : "#fff", dark ? "#101011" : "#eaedf5"),
        );
        mark(id, 320, 320, id === "codex" || dark ? 509 : 363);
        round(65, 65, 510, 510, 102, null, "#ffffff58", 3);
      });
    }
    noise = surface(448, 448, () => {
      const b = g.createImageData(448, 448);
      for (let i = 0; i < b.data.length; i += 4) {
        let v = n(i) * 255;
        b.data[i] = v;
        b.data[i + 1] = v;
        b.data[i + 2] = v;
        b.data[i + 3] = 15;
      }
      g.putImageData(b, 0, 0);
    });
    for (let [id, base, light] of [
      ["dark", "#07080a", "#26282e"],
      ["cobalt", "#0e1dcd", "#426bff"],
      ["paper", "#e1e0d9", "#fffef6"],
      ["night", "#050914", "#112469"],
      ["mint", "#05110f", "#0b483d"],
      ["lime", "#b2ec23", "#e2ff74"],
    ]) {
      back[id] = surface(W, H, () => {
        rect(0, 0, W, H, base);
        glow(X, Y, Math.max(X, Y) * 1.22, light);
        g.globalAlpha = id === "paper" || id === "lime" ? 0.47 : 0.72;
        for (let x = 0; x < W; x += 448) for (let y = 0; y < H; y += 448) g.drawImage(noise, x, y);
      });
    }
  }
  function bg(id) {
    g.drawImage(back[id], 0, 0);
  }
  function grid(col, dim = 90, move = 0) {
    g.beginPath();
    for (let x = (X % dim) - dim + (move % dim); x < W; x += dim) {
      g.moveTo(x, 0);
      g.lineTo(x, H);
    }
    for (let y = (Y % dim) - dim; y < H; y += dim) {
      g.moveTo(0, y);
      g.lineTo(W, y);
    }
    stroke(col, 1);
  }
  function ticks(x, y, r, count, c, w, len, p = 1, offset = -pi / 2, span = ta) {
    g.beginPath();
    for (let j = 0; j < count * p; j++) {
      let a = offset + (span * j) / count,
        b = r - len * (j % 10 === 0 ? 1.65 : 1);
      g.moveTo(x + C(a) * b, y + S(a) * b);
      g.lineTo(x + C(a) * r, y + S(a) * r);
    }
    stroke(c, w);
  }
  function frame(id, color = white, dark = false) {
    const pad = P ? 50 : 72,
      top = P ? 107 : 70,
      bot = H - (P ? 125 : 62);
    wrap(() => {
      g.drawImage(vb, pad - 6, top - 36, 50, 50);
      txt("VibeBar", pad + 55, top + 1, 32, color, norm, 700, "left", 195, -1);
      label(year + "   /   " + id, W - pad, top, color, P ? 23 : 22, "right", 2);
      txt(report.through.slice(5).replace("-", " / "), W - pad, bot, 24, color, cn, 500, "right", 185, 2);
      let end = W - pad - (P ? 165 : 170);
      for (let i = 0; i < 60; i++) {
        let x = pad + (i * (end - pad)) / 59;
        let k = clamp((time * 2 - i) * 2);
        let h = i % 4 === 0 ? 13 : 6;
        rect(x, bot - 9 - h / 2, 2, h, dark ? "#07080b42" : "#ffffff51");
        if (k > 0) rect(x, bot - 9 - h / 2, 2, h, color);
      }
      const x = lerp(pad, end, clamp(time / 30));
      dot(x, bot - 9, 6, color);
    });
  }
  function rings(x, y, r, col) {
    for (let j = 0; j < 5; j++) arc(x, y, r + j * 20, col, j === 0 ? 2 : 1);
  }
  function aperture(x, y, rad, fn) {
    if (rad <= 0) return;
    wrap(() => {
      g.beginPath();
      g.arc(x, y, rad, 0, ta);
      g.clip();
      fn();
    });
  }

  function opening(t) {
    bg("dark");
    grid("#ffffff09", 90, t * 11);
    glow(X, Y, 830, "#383aff42");
    const k = out(-1, 1.05, t),
      zoom = 1.075 + 0.035 * t + 0.5 * ease(2.28, 3, t);
    wrap(() => {
      tr(X, Y, -0.28 + 0.05 * S(1.5 * t), zoom);
      const a = P ? 430 : 704,
        b = P ? 445 : 260;
      for (let i = 0; i < 7; i++) {
        g.beginPath();
        g.ellipse(0, 0, a + 13 * i, b + 13 * i, 0, 0, ta);
        stroke(i === 0 ? "#cbd4ff99" : "#b5b7ff25", 1.2);
      }
      for (let j = 0; j < 125; j++) {
        let ang = ta * n(j) - t * (0.27 + n(j * 4) * 0.45),
          r = n(j * 83) * 115;
        dot(C(ang) * (a + r), S(ang) * (b + r), j % 10 ? 1.4 : 4, j % 10 ? "#e7edffae" : acid);
      }
    });
    const projected = ids
      .map((id, i) => {
        let th = ta * (i / ids.length) - 0.796 - 1.12 * t + 0.063 * S(4 * t) - 1.4 * ease(2.1, 3, t),
          d = S(th),
          s = 1 + 0.34 * d;
        let a = C(th) * (P ? 410 : 700),
          b = d * (P ? 426 : 255),
          angle = -0.28 + 0.05 * S(t * 1.5);
        return {
          id,
          x: X + (a * C(angle) - b * S(angle)) * zoom,
          y: Y + (b * C(angle) + a * S(angle)) * zoom,
          d,
          w: (P ? 164 : 188) * s * (0.42 + 0.6 * k),
          angle: -C(th) * 0.23 + 0.12 * S(t * 4 + i) + 0.18 * (1 - k),
        };
      })
      .sort((a, b) => a.d - b.d);
    function logos(front) {
      projected
        .filter((o) => o.d >= 0 === front)
        .forEach(({ id, x, y, w, angle, d }) => tile(id, x, y, w, angle, C(angle * 6) * 0.8));
    }
    logos(false);
    let amp = 0.96 + 0.03 * t + 0.7 * ease(2.36, 3.05, t);
    wrap(() => {
      tr(X, Y, 0, amp);
      const s = P ? 345 : 448;
      glyphs(year, 0, s * 0.34, s, white, t + 0.7, bold, W * 0.77, -0.072, 0.068);
      const open = out(0.32, 0.99, t);
      alpha(open, () => {
        if (P) label("AI CODING    /    REPLAY", 0, -s * 0.455, acid, 24);
        if (P) rise(title, 0, s * 0.34 + 92, 43, white, t + 0.53, 680);
      });
    });
    logos(true);
    if (!P) rise(title, X, 107, 45, white, t + 0.56, 680);
    frame("REPLAY");
  }
  function lineup(t) {
    bg("paper");
    const selected = out(2.64, 5.21, t);
    const L = P ? 260 : 348,
      sz = P ? 285 : 364;
    let phase = lerp(10.33, 0, 1 - (1 - un(2.56, 5.2, t)) ** 2.35);
    let tension = pop(4.77, 5.38, t),
      pick = ease(5.45, 6.12, t),
      bump = out(2.66, 3.53, t);
    const cy = Y + (P ? 35 : 20);
    for (let j = -30; j < 31; j++) {
      const xx = X + ((j - phase) * L) / 5;
      if (xx < 0 || xx > W) continue;
      line(xx, cy - 289, xx, cy - 289 + (j % 5 === 0 ? 34 : 12), "#15161b50", 2);
      line(xx, cy + 272, xx, cy + 272 + (j % 5 === 0 ? 34 : 12), "#15161b50", 2);
    }
    alpha(1 - pick, () => {
      let by = P ? Y - 405 : Y - 355;
      rise(
        copy("谁陪你写代码的日子最多？", "Which agent spent the most days with you?"),
        X,
        by,
        P ? 55 : 68,
        black,
        t - 2.78,
        W * 0.88,
      );
      for (let d of [-1, 1]) {
        let y = cy + d * 248;
        g.beginPath();
        g.moveTo(X - 17, y + d * 20);
        g.lineTo(X + 17, y + d * 20);
        g.lineTo(X, y);
        g.closePath();
        fill(blue);
      }
      let winner = R(phase) % ids.length;
      txt(names[winner], X, cy + (P ? 456 : 393), P ? 94 : 90, black, bold, 900, "center", W * 0.83, -3.5);
    });
    let items = [];
    for (let i = F(phase) - 4; i <= F(phase) + 4; i++) {
      let a = i - phase;
      let x = X + L * a * (1 + pick * 2.55);
      let diff = Math.min(1, A(a));
      let y = cy + 56 * diff * diff - 96 * pick * (i === 0 ? 1 : 0) - 120 * (1 - bump);
      let s = sz * (1 - 0.37 * diff) * (1 + (i === 0 ? 0.12 * tension : 0)) * (0.72 + 0.28 * bump);
      if (i === 0 && t > 5.46) s *= 1 + 6 * pick;
      if (A(x - X) > W * 0.5 + s) continue;
      items.push({ i, x, y, s, diff, a });
    }
    items
      .sort((a, b) => b.diff - a.diff)
      .forEach(({ i, x, y, s, diff, a }) => {
        let id = ids[(i + ids.length * 8) % ids.length];
        tile(id, x, y, s, 0.105 * a * (1 - pick), 0.38 * Math.sign(a) * diff);
      });
    if (pick < 0.29) frame("AGENTS", black, true);
  }
  function hero(t) {
    bg("cobalt");
    const s = out(5.67, 6.32, t),
      r = out(5.88, 6.55, t),
      spin = t - 5.85;
    const z = ease(7.66, 8.46, t),
      ccx = X - (P ? 0 : 453) * s * (1 - z),
      ccy = Y - (P ? 213 : 15) * s * (1 - z);
    const sz = lerp(778, P ? 522 : 510, s) + 70 * z;
    wrap(() => {
      tr(ccx, ccy, 0, 1 + z * 1.8);
      glow(0, 0, 633, "#8baaffb8");
      for (let j = 0; j < 16; j++) arc(0, 0, 304 + j * 27, "#edfbff29", 1.5);
      ticks(0, 0, 396, 120, "#f6fbff93", 2, 10, 1, spin * 0.16);
      for (let i = 0; i < 16; i++) {
        let a = (i * ta) / 16 + 0.17 * spin;
        dot(396 * C(a), 396 * S(a), i % 4 ? 2 : 7, white);
      }
    });
    alpha(1 - z, () => {
      if (!P) {
        let dx = 1064;
        clip(873, 260, 1006, 583, () => {
          tr((1 - r) * -721, 0);
          label("MOST ACTIVE AGENT", dx - 150, 373, white, 26, "left");
          txt(names[0], dx - 167, 601, 243, white, bold, 900, "left", 851, -16);
          rect(dx - 150, 659, 829, 2, "#ffffff80");
          txt(copy("年度搭档", "Together"), dx - 150, 742, 54, white, cn, 700, "left");
          txt(countLabel, dx + 679, 743, 65, white, norm, 700, "right");
        });
      } else {
        glyphs(names[0], X, 1300, 235, white, t - 5.8, bold, 930, -0.056);
        rise(copy("年度搭档", "Together") + "  /  " + countLabel, X, 1447, 58, white, t - 6.05);
      }
    });
    tile(ids[0], ccx, ccy, sz, -0.23 * (1 - s) + 0.035 * S(time * 2), 0.12 * S(time * 2));
    frame("01   /   " + ids[0].toUpperCase());
  }
  function midnight(t) {
    bg("night");
    grid("#789bff12", 66);
    const y = Y - (P ? 66 : 25),
      m = out(7.96, 8.86, t),
      exit = ease(11.23, 12.05, t);
    const radius = (P ? 455 : 417) * (1 + 0.65 * (1 - m) + 0.32 * exit);
    wrap(() => {
      tr(X, y, 0.25 * (1 - m) - 0.36 * exit);
      for (let k = 0; k < 5; k++) arc(0, 0, radius + k * 17, "#98aaf539", 1.5);
      const minute = night ? Number(night.time.slice(0, 2)) * 60 + Number(night.time.slice(3)) : 0;
      const angle = (minute / 1440) * ta - pi / 2 + 12.58 * (1 - m);
      ticks(0, 0, radius, 144, "#93aaffad", 2, 15, 1, angle * 0.4);
      ticks(0, 0, radius, 24, white, 4, 18, 1, angle * 0.4);
      arc(0, 0, radius + 10, "#97b7ff", 3, angle - 1.9, angle);
      dot(C(angle) * (radius + 10), S(angle) * (radius + 10), 10, white);
      glow(C(angle) * (radius + 10), S(angle) * (radius + 10), 90, "#679cffba");
      for (let i = 0; i < 24; i += 3) {
        let a = (i / 24) * ta - pi / 2;
        label(String(i).padStart(2, "0"), C(a) * (radius + 40), S(a) * (radius + 40) + 7, "#cad7fc", 21);
      }
    });
    const u = out(8.04, 8.86, t);
    const logoY = lerp(Y, y - 232, u);
    tile(night?.source || ids[0], X, logoY, lerp(547, 91, u), 0);
    alpha(smooth(8.34, 8.59, t) * (1 - exit), () => {
      label(
        night ? night.date + copy("   /   凌晨", "   /   AM") : copy("用量最高的一天", "BUSIEST DAY"),
        X,
        y - 124,
        "#bfceff",
        26,
      );
      const display = night?.time || report.peak[0].slice(5).replace("-", " / ");
      txt(display, X, y + 77, P ? 235 : 225, white, bold, 900, "center", P ? 722 : 689, -12);
      const action = night
        ? copy("你还在给 " + namesById[night.source] + " 发消息", "You messaged " + namesById[night.source])
        : compact(report.peak[1]) + copy(" Token", " tokens");
      rise(action, X, y + 167, P ? 38 : 39, white, t - 8.52, 649);
    });
    const row = y + (P ? 648 : 288),
      ty = lerp(row, Y, exit);
    const spread = P ? 75 : 102,
      highest = Math.max(...report.months);
    report.months.forEach((tokens, i) => {
      let p = pop(8.92 + i * 0.092, 9.19 + i * 0.092, t);
      if (!p) return;
      const x = lerp(X + (i - 5.5) * spread, X, exit);
      const c = tokens === highest ? mint : tokens ? "#9eb6ff" : "#354578";
      const h = (6 + 85 * (tokens / highest)) * p;
      round(x - 20, ty + 30 - h, 40, h, Math.min(18, h / 2), c);
      alpha(1 - exit, () => label(String(i + 1).padStart(2, "0"), x, ty + 69, c, 22));
    });
    rise(copy("每月 Token 用量", "Monthly tokens"), X, row + 133, 38, mint, t - 10.01 - exit * 2.6);
    frame(night ? "02   /   AFTER HOURS" : "02   /   PEAK");
  }

  function talk(t) {
    bg("paper");
    const a = out(11.85, 13.2, t),
      b = ease(12.88, 13.92, t),
      e = ease(15.43, 16.52, t);
    let radius = P ? 380 : 397;
    let x = lerp(X, P ? X : 1317, b),
      y = lerp(Y, P ? Y + 220 : Y, b);
    const shift = out(11.84, 12.59, t);
    wrap(() => {
      tr(x, y, 0.21 * (1 - b) - 0.45 * e, 1 + e * 1.2);
      alpha(b, () => {
        arc(0, 0, radius - 71, "#de6c4788", 1.75);
        arc(0, 0, radius + 45, "#de6c474a", 1.75);
        ticks(0, 0, radius + 71, 172, "#9a543f88", 1.7, 13, 1, -t * 0.1);
      });
      for (let i = 0; i < 86; i++) {
        let d = (ta * i) / 86,
          phase = lerp(pi / 2, 0, b) + 0.14 * t;
        let row = F(i / 11) - 4,
          col = (i % 11) - 5;
        let q = ease(12.69 + 0.009 * A(i - 43), 13.83 + 0.005 * A(i - 43), t);
        const f = d + phase;
        const flip = out(11.73 + 0.036 * (A(row) + A(col)), 12.6 + 0.026 * (A(row) + A(col)), t);
        let px = lerp(col * (P ? 168 : 219), C(f) * radius, q),
          py = lerp(row * (P ? 245 : 191), S(f) * radius, q);
        let size = lerp(P ? 139 : 167, 24, q);
        let sc = flip * (0.92 + 0.07 * C(t * 6 + i * 0.6));
        mark(talkId, px, py, sc * size, (1 - flip) * -1.8 + S((col + row) * 0.7 + t * 3) * 0.28 + q * f);
      }
      const sz = lerp(1003, 212, shift) + lerp(0, 1210, e);
      if (b < 0.99) dot(0, 0, 0.62 * sz * (1 - b), white);
      if (t < 13.7 || e > 0) mark(talkId, 0, 0, sz * (1 - b + e), t * 0.51 + 2 * (1 - a) + e);
    });
    alpha(smooth(13.59, 13.89, t) * (1 - smooth(15.6, 15.95, t)), () => {
      const ct = R(heroCount * out(13.6, 14.69, t)),
        v = out(13.43, 14.22, t);
      wrap(() => {
        tr(x, y, 0, 0.83 + 0.17 * v);
        txt(String(ct).padStart(2, "0"), 0, 105, 346, black, bold, 900, "center", 545, -25);
        txt(talkCopy[2], 0, 202, 60, black, cn, 700, "center", 300, 4);
      });
      const l = P ? X : 156,
        align = P ? "center" : "left";
      if (!P) {
        mark(talkId, l + 65, 289, 135, 0.08 * S(t * 3));
        txt(namesById[talkId], l + 172, 315, 77, black, norm, 700, "left", 565, -3.5);
        rect(l, 405, 602, 2, "#28252057");
        txt(talkCopy[0], l, 576, 120, black, cn, 700, align, 684);
        txt(talkCopy[1], l, 717, 120, black, cn, 700, align, 684);
        label(talkCopy[3], l, 833, "#824737", 31, "left", 4);
      } else {
        mark(talkId, X, 370, 167, 0.15 * S(t * 2));
        txt(namesById[talkId], X, 587, 113, black, norm, 700, align, 937, -5);
        txt(talkCopy[0] + (zh ? "" : " ") + talkCopy[1], X, 703, 61, black, cn, 700, "center", 940);
        label(talkCopy[3], X, 1724, "#824737", 35);
      }
    });
    if (t > 13.62) frame(thread ? "03   /   THREAD" : "03   /   MONTHS", black, true);
  }
  function wave(t) {
    bg("dark");
    const shift = out(16, 17.7, t),
      exit = ease(19.7, 20.83, t);
    let bloom = out(16.98, 18, t),
      dt = t - 16;
    const px = X,
      py = Y - (P ? 55 : 5);
    glow(px, py, 890, "#183bfc6e");
    const d = P ? 1.53 : 1;
    wrap(() => {
      tr(px, py, 0.34 - 0.083 * dt + exit * 0.92);
      const a = -1.6 + 2.88 * shift + 1.33 * exit + 0.21 * S(dt * 1.7);
      for (let j = 0; j < 67; j++) {
        let h = (j / 67) * ta;
        g.beginPath();
        for (let q = 0; q <= 160; q++) {
          let u = (q * ta) / 160;
          let r = (P ? 497 : 713) + (P ? 128 : 208) * C(h + 0.76 * dt + 3 * u) + 49 * S(5 * u + h * 2 + dt);
          let x = r * C(u),
            y = r * S(u) * (0.95 - 0.31 * bloom);
          let z = (P ? 108 : 167) * S(h + 0.9 * dt + 3 * u) + 125 * S(u * 2 + dt * 1.9);
          let ry = y * C(a) - z * S(a),
            rz = y * S(a) + z * C(a);
          let p = (1700 / (2015 - rz)) * (1 + 0.29 * bloom + exit * 2.4);
          let sx = x * p,
            sy = ry * p * d;
          if (q === 0) g.moveTo(sx, sy);
          else g.lineTo(sx, sy);
        }
        g.closePath();
        stroke(
          j % 15 === 0 ? "#bfe4ffbb" : j % 7 === 0 ? "#b2b9ffab" : "#8190ff66",
          j % 15 === 0 ? 2.4 : 1.15,
        );
      }
      for (let i = 0; i < 420; i++) {
        const a = ta * n(i),
          z = (n(i * 47) + dt * 0.31) % 1;
        let r = (150 + z * 931) * (1 + exit * 2);
        let x = C(a) * r,
          y = S(a) * r * 0.85;
        dot(x, y, 0.25 + 2 * z * z, i % 5 === 0 ? "#93e0ff" : "#b8caff97");
      }
    });
    glow(px, py, 650, "#01030dfb");
    glow(px, py, 575, "#00010ba6");
    const pulse = out(16.98, 17.78, t);
    const f = lerp(134, 83, pulse);
    for (let i = 0; i < featured.length; i++) {
      let a = (ta * i) / featured.length - 0.33 * dt;
      const h = lerp(X + C(a) * 304, X + (i - (featured.length - 1) / 2) * 116, pulse),
        y = lerp(py + S(a) * 228, py - 253, pulse);
      tile(ids[i], h, y, (f + 4 * S(t * 6 + i)) * (1 - exit), 0.07 * S(i + t * 3));
    }
    alpha(pulse * (1 - exit), () => {
      const value = counter(report.exactTokens, out(17.11, 18.4, t));
      textMetal(value, px, py + 97, P ? 236 : 310, P ? 941 : 1380);
      label(totalLabel, X, py + 206, "#a9bdff", 43);
      const caption = price
        ? copy("每个活跃日平均 " + average + " Token", average + " tokens per active day")
        : copy("全年活跃 " + report.activeDays + " 天", report.activeDays + " active days");
      rise(caption, X, py + 338, P ? 72 : 81, white, t - 17.45, W * 0.89, norm);
    });
    frame("04   /   TOKENS");
  }
  function textMetal(text, x, y, s, width) {
    let c = gradient(0, y - s * 0.83, 0, y + s * 0.05, "#b4c3ec", "#fff", "#c4caff", "#8297e7", "#f5ffff");
    txt(text, x, y + 5, s, "#4551c5", bold, 900, "center", width, -s * 0.057);
    txt(text, x, y, s, c, bold, 900, "center", width, -s * 0.057);
  }
  // One reveal per beat, then hold the full table while the winner comes forward.
  function leaderboard(t) {
    bg("cobalt");
    const lead = ranking[0];
    const reveal = out(1.63, 2.55, t);
    const focus = ease(1.6, 2.22, t);
    const stageX = P ? X : 465;
    const stageY = P ? 478 : 397;
    const radius = P ? 231 : 218;
    const podium = t < 0.95 ? 2 : t < 1.48 ? 1 : 0;
    const index = Math.min(podium, ranking.length - 1);
    const current = ranking[index];
    const beat = out(0, 0.43, t - [1.48, 0.95, 0.42][index]);
    const tint = gradient(0, 0, P ? 0 : W, H, "#070c3790", "#152ace10", "#07155890");
    rect(0, 0, W, H, tint);
    grid("#a8caff16", 84, t * 18);
    glow(stageX, stageY, 710, "#829eff7a");
    // Rotating metallic ribbon with moving specular highlights.
    wrap(() => {
      tr(stageX, stageY, -0.17 + 0.05 * S(t * 2), 0.82 + 0.18 * focus + 0.14 * (1 - beat));
      for (let i = 0; i < 94; i++) {
        const a = (ta * i) / 94 + 0.45 * t;
        const z = S(a * 3 + t * 1.64);
        const r = radius + 31 * z;
        const intensity = F(50 + 200 * (0.5 + 0.5 * C(2 * a - 2.7 * t)) ** 2);
        const w = 18 + 15 * S(a * 3 + 2 * t + 1.4);
        const l = r + 54 + 22 * C(a * 3 + 2 * t);
        line(
          C(a) * r,
          S(a) * r,
          C(a + 0.085) * l,
          S(a + 0.085) * l,
          "rgba(" + intensity + "," + (intensity + 24) + ",255," + (0.56 + 0.31 * z) + ")",
          w * 0.37,
        );
      }
      arc(0, 0, radius + 104, "#f0f6ff4f", 1.5);
      ticks(0, 0, radius + 90, 100, "#ffffff7f", 2, 11, 1, -t * 0.34);
      for (let j = 0; j < 3; j++) {
        const a = (j * ta) / 3 + t * 0.9;
        dot(C(a) * (radius + 104), S(a) * (radius + 104), 7, acid);
      }
      glow(0, 0, 360, "#1122c8c0");
      tile(
        current.icon,
        0,
        0,
        268 + 53 * focus + 24 * (1 - beat),
        -0.16 + 0.08 * S(t * 2) + (1 - beat) * 0.35,
        0.3 * C(t * 1.7),
      );
      const medal = 106;
      dot(medal, medal, 55, focus > 0.45 ? acid : white);
      txt("#" + current.rank, medal, medal + 16, 49, black, bold, 900, "center", 93, -3);
    });
    const captionY = P ? 982 : 886;
    alpha(reveal, () => {
      const value = counter(lead.tokens, out(1.69, 3.04, t));
      textMetal(value, stageX, captionY, P ? 179 : 162, P ? 928 : 760);
      const percent = lead.percent;
      rise(
        copy("占全年 Token 的 " + percent, percent + " OF ALL TOKENS"),
        stageX,
        captionY + (P ? 80 : 76),
        P ? 45 : 40,
        acid,
        t - 1.82,
        P ? 940 : 730,
        cn,
        700,
      );
    });
    const left = P ? 62 : 903,
      width = W - left - (P ? 62 : 100);
    const titleY = P ? 1172 : 222;
    const titleText = hasModels ? copy("年度模型榜", "Top models") : copy("年度助手榜", "Top agents");
    alpha(out(0, 0.38, t), () => {
      txt(titleText, left, titleY, P ? 75 : 83, white, cn, 800, "left", width * 0.65, -2);
      label("BY TOKENS", left + width, titleY - 7, acid, P ? 27 : 26, "right", 3);
      line(left, titleY + 36, left + width, titleY + 36, "#d6e3ffaa", 2);
    });
    const spacing = P ? 161 : 200,
      rowY = titleY + (P ? 126 : 155);
    ranking.forEach((item, i) => {
      const delay = [1.48, 0.95, 0.42][i];
      const u = out(delay, delay + 0.55, t);
      if (!u) return;
      const y = rowY + i * spacing,
        top = item.rank === 1;
      const ink = top ? black : white;
      const accent = top ? blue : acid;
      alpha(u, () => {
        tr(left + width * (1 - u), y);
        if (top) round(-16, -spacing * 0.44, width + 32, spacing * 0.88, 24, acid);
        else line(0, spacing * 0.48, width, spacing * 0.48, "#ffffff54", 1.5);
        txt(String(item.rank).padStart(2, "0"), 12, 14, 47, ink, mono, 700, "left", 68, -2);
        tile(item.icon, 142, 0, P ? 86 : 94, -0.08);
        const nameX = 220;
        const value = counter(item.tokens, out(delay, delay + 0.83, t));
        txt(item.name, nameX, 4, P ? 52 : 56, ink, norm, 800, "left", width - nameX - 236, -1.5);
        txt(value, width - 12, 4, P ? 48 : 51, ink, bold, 900, "right", 211, -2);
        const track = width - nameX - 12;
        const length = ((track * Number(item.tokens)) / Number(lead.tokens)) * out(delay, delay + 0.88, t);
        round(nameX, 29, track, 9, 5, top ? "#121b3b37" : "#00043f52");
        if (length > 0) round(nameX, 29, length, 9, 5, accent);
      });
    });
    frame("05   /   " + (hasModels ? "MODELS" : "AGENTS"));
  }
  function dollar(t) {
    bg("lime");
    const k = out(20.38, 21.6, t);
    for (let z = 0; z < 2; z++) {
      wrap(() => {
        tr(z ? W : 0, z ? H : 0, t * 0.12 * (z ? 1 : -1) + z, 1.2);
        for (let i = 0; i < 42; i++) {
          g.beginPath();
          for (let j = 0; j <= 256; j++) {
            const a = (ta * j) / 256,
              u = 310 + 128 * S(6 * a + t * 0.9 + 0.07 * i) + i * 6;
            g.lineTo(u * C(a), u * S(a));
          }
          g.closePath();
          stroke("#15352436", 1.35);
        }
      });
    }
    const s = ease(23.52, 24.3, t);
    const digits = price ? amount : average.replace(" ", "");
    const width = P ? 895 : 1470;
    const unit = (c) => (/[.,]/.test(c) ? 0.38 : c === "–" ? 0.72 : 1);
    const pitch = Math.min(P ? 211 : 281, width / [...digits].reduce((sum, c) => sum + unit(c), 0));
    const sz = Math.min(P ? 284 : 381, pitch * 1.52);
    wrap(() => {
      tr(X, Y, -s * 0.25, 1 + 0.89 * s);
      rise(
        price
          ? copy("按 API 公开单价折算", "Estimated API equivalent")
          : copy("每个活跃日，平均消耗", "Average per active day"),
        0,
        -268,
        P ? 60 : 65,
        black,
        t - 20.59,
        W * 0.88,
      );
      for (const yy of [-191, 188]) line(-width * 0.53 * k, yy, width * 0.53 * k, yy, "#19280e98", 2);
      clip(-width * 0.55, -174, width * 1.1, 348, () => {
        let offset = -[...digits].reduce((sum, c) => sum + unit(c) * pitch, 0) / 2;
        const b = sz * 0.355;
        [...digits].forEach((c, i) => {
          const at = offset + (pitch * unit(c)) / 2;
          offset += pitch * unit(c);
          if (!/\d/.test(c)) {
            txt(c, at, b, sz * 0.9, black, bold, 900, "center", pitch * unit(c));
            return;
          }
          const a = out(20.48 + 0.018 * i, 21.34 + 0.047 * i, t);
          const d = Number(c) + (1 - a) * (14 + i * 2);
          for (let j = -1; j <= 1; j++) {
            const num = (F(d) + j + 80) % 10;
            alpha(j === 0 ? 1 : 1 - a, () =>
              txt(
                String(num),
                at,
                b + (F(d) + j - d) * sz * 1.25,
                sz,
                black,
                bold,
                900,
                "center",
                pitch * 0.95,
              ),
            );
          }
        });
      });
      rise(
        price ? copy("覆盖 " + coverage + " 的 Token", "Covers " + coverage + " of tokens") : "TOKENS",
        0,
        298,
        49,
        black,
        t - 20.91,
        W * 0.88,
      );
      rise(
        price
          ? copy("非实际账单", "Not a bill") + "    /    " + report.rateDate
          : report.first + "   —   " + report.last,
        0,
        376,
        40,
        black,
        t - 20.99,
        W * 0.88,
      );
    });
    frame(price ? "06   /   USD" : "06   /   DAILY", black, true);
  }

  function dial(t) {
    bg("dark");
    const progress = out(24.16, 26.44, t),
      pivot = ease(26.88, 27.93, t),
      reveal = ease(27.48, 28.57, t);
    const x = X - (!P ? 463 : 0) * reveal,
      y = Y - (P ? 214 : 0) * reveal;
    glow(x, y, 800, "#0076534d");
    glow(x, y, 452, "#10ac7860");
    const width = lerp(1670, P ? 566 : 476, pivot);
    const a = (pi * 2) / 3,
      span = (5 * pi) / 3;
    if (pivot > 0.07)
      alpha(smooth(0.05, 0.78, pivot), () => g.drawImage(vb, x - width / 2, y - width / 2, width, width));
    const active = R(report.activeDays * progress),
      pct = active / daysInYear;
    alpha(1 - smooth(0.58, 0.87, pivot), () => {
      wrap(() => {
        tr(x, y, 0.4 * (1 - progress), width / 1670);
        const r = 431;
        for (let j = 0; j < 4; j++) arc(0, 0, 472 + j * 11, "#869c943c", 1.25);
        ticks(0, 0, r + 22, daysInYear, "#7893896f", 3.6, 46, 1, a, span);
        ticks(
          0,
          0,
          r + 22,
          daysInYear,
          gradient(-450, 0, 450, 0, "#0fb28c", "#98ffdb", "#19e69b"),
          3.65,
          46,
          pct,
          a,
          span,
        );
        arc(0, 0, r - 42, "#d7ffe43a", 2, a, a + span);
        arc(0, 0, r - 43, mint, 3, a, a + span * pct);
        const end = a + span * pct;
        glow(C(end) * r, S(end) * r, 140, "#36ffb482");
        dot(C(end) * r, S(end) * r, 9, white);
        ticks(0, 0, 343, 100, "#bcd6cd78", 2, 15, 1, a, span);
        for (let i = 0; i <= 12; i++) {
          const u = a + (span * i) / 12;
          line(317 * C(u), 317 * S(u), 341 * C(u), 341 * S(u), white, 3);
        }
        alpha(1 - pivot, () => {
          label(year, 0, -159, mint, 38, "center", 6);
          txt(String(active), 0, 85, 268, white, bold, 900, "center", 540, -19);
          txt(copy("个活跃日", "ACTIVE DAYS"), 0, 191, 59, white, cn, 700, "center", 450, 2);
          const w = 81;
          for (let i = 0; i < featured.length; i++)
            tile(ids[i], (i - (featured.length - 1) / 2) * 85, 373, w, -0.04);
        });
      });
    });
    const anchor = P ? X : 740;
    if (reveal > 0.02) {
      let titleY = P ? 1194 : 592;
      clip(P ? 40 : 712, titleY - 254, P ? 1010 : 1100, 459, () => {
        wrap(() => {
          if (!P) tr((reveal - 1) * 1135, 0);
          else tr(0, (1 - reveal) * 433);
          txt(
            "VibeBar",
            anchor,
            titleY,
            P ? 192 : 241,
            white,
            bold,
            900,
            P ? "center" : "left",
            P ? 950 : 990,
            -13,
          );
          txt(
            year + copy("   AI 编程年报", "   AI REPLAY"),
            P ? X : anchor + 15,
            titleY + 108,
            56,
            mint,
            cn,
            700,
            P ? "center" : "left",
            1024,
            6,
          );
        });
      });
    }
    if (t > 27.6)
      alpha(out(27.75, 28.91, t), () =>
        label("github.com/NanmiCoder/VibeBar", X, H - (P ? 341 : 144), "#c5cec8", P ? 32 : 27, "center", 1),
      );
    frame(pivot > 0.5 ? "REPLAY" : "07   /   ACTIVE");
  }
  function draw(seconds) {
    // Keep the original edit and music cues either side of the new chapter.
    time = (seconds * 30) / duration;
    const elapsed = seconds - rankStart;
    const t = filmTime(elapsed < 0 ? seconds : seconds - rankDuration);
    g.resetTransform();
    g.globalAlpha = 1;
    if (elapsed >= 0 && elapsed < rankDuration) {
      const chapter = (6 * elapsed) / rankDuration;
      if (chapter < 0.36) {
        wave(20.44 + chapter);
        aperture(X, Y, 1420 * ease(0, 0.36, chapter), () => leaderboard(chapter));
      } else leaderboard(chapter);
      return;
    }
    if (t < 2.98) opening(t);
    if (t >= 2.52 && t < 5.99) {
      if (t < 2.98) aperture(X, Y, 1350 * ease(2.52, 2.98, t), () => lineup(t));
      else lineup(t);
    }
    if (t >= 5.76 && t < 8.32) {
      if (t < 5.99) aperture(X, Y, 1300 * ease(5.76, 5.99, t), () => hero(t));
      else hero(t);
    }
    if (t >= 8.02 && t < 12) {
      if (t < 8.32) aperture(X, Y, 1300 * ease(8.02, 8.32, t), () => midnight(t));
      else midnight(t);
    }
    if (t >= 11.78 && t < 16.4) {
      if (t < 12) aperture(X, Y, 1250 * ease(11.78, 12, t), () => talk(t));
      else talk(t);
    }
    if (elapsed >= rankDuration && t < 20.79) leaderboard(6 + t - 20.44);
    else if (t >= 16.06 && t < 20.79) {
      if (t < 16.4) aperture(P ? X : 1317, P ? Y + 220 : Y, 1650 * ease(16.06, 16.4, t), () => wave(t));
      else wave(t);
    }
    if (t >= 20.44 && t < 24.24) {
      if (t < 20.79)
        wrap(() => {
          let w = lerp(1, 2600, ease(20.44, 20.79, t));
          g.beginPath();
          g.moveTo(X - w - 200, 0);
          g.lineTo(X + w - 200, 0);
          g.lineTo(X + w + 200, H);
          g.lineTo(X - w + 200, H);
          g.closePath();
          g.clip();
          dollar(t);
        });
      else dollar(t);
    }
    if (t >= 23.92) {
      if (t < 24.24) aperture(X, Y, 1300 * ease(23.92, 24.24, t), () => dial(t));
      else dial(t);
    }
  }

  function filmTime(s) {
    if (!P) return s;
    return s < 1.5
      ? s * 1.82
      : s < 4.5
        ? 2.73 + (s - 1.5) * 1.82
        : s < 6.6
          ? 8.19 + (s - 4.5) * 1.82
          : s < 8.7
            ? 12.012 + (s - 6.6) * 2.137
            : s < 10.8
              ? 16.5 + (s - 8.7) * 2.07
              : s < 12.6
                ? 20.847 + (s - 10.8) * 1.985
                : 24.42 + (s - 12.6) * 2.325;
  }

  await setup();
  draw(0);
  return { canvas: film, duration, draw, rankCue: rankStart + rankDuration * 0.64 };
};
