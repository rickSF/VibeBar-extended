"use strict";

(() => {
  const el = (id) => document.getElementById("replay-" + id);
  const set = (id, text) => {
    el(id).textContent = text;
  };
  const number = (value) => value.toLocaleString("en-US");
  const clock = (seconds) => "0:" + String(Math.floor(seconds)).padStart(2, "0");
  const money = (nanos) => {
    const n = BigInt(nanos);
    if (n > 0n && n < 10000000n) return "<$0.01";
    const cents = (n + 5000000n) / 10000000n;
    return "$" + number(cents / 100n) + "." + String(cents % 100n).padStart(2, "0");
  };
  function range(estimate) {
    const low = money(estimate.lowNanos),
      high = money(estimate.highNanos);
    return low === high ? low : low + "–" + high;
  }
  function coverage(report) {
    const priced = BigInt(report.estimate.pricedTokens),
      total = BigInt(report.exactTokens);
    if (!priced) return "0%";
    if (priced === total) return "100%";
    const tenths = (priced * 1000n) / total;
    return tenths === 0n ? "<0.1%" : Number(tenths) / 10 + "%";
  }

  function renderStats(report, names, tr, zh) {
    const { year, through, sources, totals, estimate, rateDate, first, last } = report;
    const summary = el("summary"),
      detail = el("breakdown");
    summary.replaceChildren();
    detail.replaceChildren();
    el("details").open = false;
    function add(parent, tag, text) {
      const node = document.createElement(tag);
      node.textContent = text;
      parent.append(node);
      return node;
    }
    const note = (text) => add(detail, "p", text);
    const compact = (value) => window.formatReplayTokens(value, zh);
    const precise = document.createElement("input");
    precise.type = "checkbox";
    const toggle = add(detail, "label", tr("显示精确 Token 数", "Show exact token counts"));
    toggle.className = "replay-toggle";
    toggle.prepend(precise);
    const counts = [];
    function usage(prefix, value, suffix = "", tag = "p") {
      const node = add(detail, tag, prefix + " · ");
      const span = add(node, "span", compact(value));
      span.title = number(BigInt(value));
      counts.push([span, value]);
      node.append(suffix);
    }
    precise.onchange = () => {
      for (const [span, value] of counts) span.textContent = precise.checked ? span.title : compact(value);
    };
    add(summary, "small", year + tr(" 年度总 Token", " total tokens"));
    add(summary, "strong", compact(report.exactTokens)).title = number(BigInt(report.exactTokens));
    add(
      summary,
      "small",
      tr("API 等价估算 · 覆盖 ", "API equivalent · ") + coverage(report) + tr("", " covered"),
    );
    add(
      summary,
      "strong",
      estimate.pricedTokens > 0 ? range(estimate) : tr("暂无可用单价", "No matching rates"),
    );
    add(summary, "small", tr("非实际账单 · 单价 ", "Not a bill · Rates ") + rateDate);
    add(summary, "small", year + "-01-01 — " + through + tr(" · 本机可读记录", " · Local records"));
    if (report.incomplete) add(summary, "small", tr("部分来源未完整读取", "Some sources were unavailable"));
    if (sources.some((s) => s.id === "qoder"))
      add(summary, "small", tr("含 Qoder 估算用量", "Includes Qoder estimates"));
    set(
      "ranking",
      report.models.length ? tr("▶  年度模型榜", "▶  Top models") : tr("▶  年度助手榜", "▶  Top agents"),
    );
    usage(tr("年度总 Token", "Total tokens"), report.exactTokens, "", "b");
    add(detail, "b", tr("年度模型榜 · 按 Token", "Top models by tokens"));
    let unmatchedModel = BigInt(report.exactTokens);
    for (const row of report.models) {
      usage("#" + row.rank + "  " + row.model, row.tokens);
      unmatchedModel -= BigInt(row.tokens);
    }
    if (unmatchedModel > 0n) usage(tr("模型未识别", "Unidentified model"), unmatchedModel);
    add(detail, "b", tr("找到记录的日期", "Recorded activity"));
    note(first + " — " + last + " · " + report.activeDays + tr(" 天", " days"));
    note(
      tr(
        "本机留存的日志和历史汇总可能未覆盖整年。",
        "Local logs and retained summaries may cover only part of the year.",
      ),
    );
    for (const s of sources) usage(names[s.id], s.tokens);
    add(detail, "b", tr("Token 构成", "Token breakdown"));
    const components = [
      ["input_tokens", tr("输入（含缓存写入）", "Input incl. writes")],
      ["cached_input_tokens", tr("缓存读取", "Cache reads")],
      ["output_tokens", tr("可见输出", "Output")],
      ["reasoning_tokens", tr("推理", "Reasoning")],
    ];
    for (const [key, name] of components) usage(name, totals[key]);
    usage(tr("已计价", "Priced"), estimate.pricedTokens, "", "b");
    const unpriced = BigInt(report.exactTokens) - BigInt(estimate.pricedTokens);
    const unsupported = sources
      .filter((s) => !["codex", "claude"].includes(s.id))
      .reduce((n, s) => n + BigInt(s.tokens), 0n);
    const unmatched = BigInt(estimate.unmatchedTokens);
    const missing = unpriced - unsupported - unmatched;
    usage(tr("未计价", "Unpriced"), unpriced, "", "b");
    if (unsupported > 0n) usage(tr("暂未支持的来源", "Unsupported sources"), unsupported);
    if (unmatched > 0n)
      usage(tr("型号或上下文档位未匹配", "Unknown model or context tier"), unmatched);
    if (missing > 0n)
      usage(tr("仅有汇总或计费明细不足", "Aggregate or incomplete usage"), missing);
    note(
      tr(
        "按 OpenAI 和 Anthropic 公开标准文本 API 单价折算。未知型号、缺少逐次明细等用量仅计入总量。不含订阅费、工具费、地区及服务档位差价。",
        "Uses standard OpenAI and Anthropic text rates. Unknown models and records without request details count only toward usage. Excludes subscriptions, tools, regional and service-tier adjustments.",
      ),
    );
    if (!(estimate.pricedTokens > 0)) return;
    note(
      tr(
        "以下各项按每百万 Token 的美元单价计算。推理按输出计价。写入时长未知时，按短、长两档给出区间。",
        "USD per million tokens. Output includes reasoning. Ranges use short and long cache write rates when duration is unknown.",
      ),
    );
    for (const [model, line] of Object.entries(estimate.lines)) {
      add(detail, "b", model + " · " + range(line));
      const fields = tr(
        ["输入", "缓存读", "输出", "短缓存写", "长缓存写", "时长未知"],
        ["Input", "Reads", "Output", "Short writes", "Long writes", "Unknown TTL"],
      );
      const rates = line.rates.map((rate) => "$" + rate / 1000);
      line.counts.forEach((count, i) => {
        if (!count) return;
        const rate = i === 5 ? (rates[3] === rates[4] ? rates[3] : rates[3] + "–" + rates[4]) : rates[i];
        usage(fields[i], count, " × " + rate + tr(" / 百万 Token", " / 1M"));
      });
    }
  }

  function recordingTypes() {
    if (!window.MediaRecorder?.isTypeSupported || !HTMLCanvasElement.prototype.captureStream) return [];
    return [
      "video/mp4;codecs=avc1.42E02A,mp4a.40.2",
      "video/mp4",
      "video/webm;codecs=vp9,opus",
      "video/webm;codecs=vp8,opus",
      "video/webm",
    ].filter((type) => MediaRecorder.isTypeSupported(type));
  }

  // Use only the canvas and the bundled score. No display, microphone or system capture.
  function recorderFor(canvas, audio, source, type) {
    const bus = audio.createMediaStreamDestination();
    source.connect(bus);
    const stream = canvas.captureStream(60);
    stream.addTrack(bus.stream.getAudioTracks()[0]);
    const release = () => stream.getTracks().forEach((track) => track.stop());
    try {
      const recorder = new MediaRecorder(stream, {
        mimeType: type,
        videoBitsPerSecond: 12000000,
        audioBitsPerSecond: 160000,
      });
      const chunks = [];
      const result = new Promise((resolve, reject) => {
        recorder.ondataavailable = (e) => {
          if (e.data.size) chunks.push(e.data);
        };
        recorder.onerror = (event) => reject(event.error || new Error("Encoding failed"));
        recorder.onstop = () => {
          release();
          if (!chunks.length) reject(new Error("Empty recording"));
          else resolve(new Blob(chunks, { type: recorder.mimeType }));
        };
      });
      recorder.start(1000);
      return {
        result,
        stop() {
          if (recorder.state !== "inactive") recorder.stop();
        },
      };
    } catch (error) {
      release();
      throw error;
    }
  }

  async function saveVideo(invoke, blob) {
    if (!blob.size) throw new Error("Empty recording");
    // One MiB of base64 per message, including on WebKit's JSON IPC fallback.
    const size = 768 * 1024;
    const uploadId = crypto.getRandomValues(new Uint32Array(4)).join("-");
    for (let offset = 0; offset < blob.size; offset += size) {
      const chunk = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result.split(",")[1]);
        reader.onerror = () => reject(reader.error);
        reader.readAsDataURL(blob.slice(offset, offset + size));
      });
      const path = await invoke("save_replay_video", { uploadId, offset, total: blob.size, chunk });
      if (path) return { path, uploadId };
    }
    throw new Error("Incomplete video transfer");
  }

  window.openReplay = function ({ invoke, zh, platform, providers, visible }) {
    const tr = (cn, en) => (zh ? cn : en);
    const dialog = el("dialog");
    if (dialog.open) return;
    const namesById = Object.fromEntries(providers.map((p) => [p.id, p.name]));
    namesById.gemini = "Gemini";
    const year = new Date().getFullYear();
    const types = recordingTypes(),
      mime = types[0];
    const kind = mime?.startsWith("video/mp4") ? "MP4" : "WebM";
    let report,
      film,
      audio,
      play,
      savedVideo,
      scanning = false,
      saving = false,
      revision = 0;
    const status = (message = "", cancel = false) => {
      const showSaved = !message && !!savedVideo;
      el("footer").hidden = !message && !showSaved;
      set("status", showSaved ? (savedVideo.error || tr("已保存到 ", "Saved to ")) + savedVideo.path : message);
      el("reveal").hidden = !showSaved;
      el("reveal").disabled = !!savedVideo?.opening;
      el("cancel").hidden = !cancel;
    };
    set(
      "reveal-label",
      platform === "mac"
        ? tr("在 Finder 中显示", "Show in Finder")
        : platform === "windows"
          ? tr("在文件资源管理器中显示", "Show in File Explorer")
          : tr("打开所在文件夹", "Open containing folder"),
    );
    el("reveal").onclick = async () => {
      const video = savedVideo;
      if (!video || video.opening) return;
      video.opening = true;
      video.error = "";
      status();
      try {
        await invoke("reveal_replay_video", { uploadId: video.uploadId });
      } catch (error) {
        video.error = String(error) === "Missing"
          ? tr("视频可能已移动或删除 · ", "Video may have been moved or deleted · ")
          : tr("无法打开所在文件夹 · ", "Could not open the folder · ");
      } finally {
        video.opening = false;
        if (!closed && savedVideo === video && !el("reveal").hidden) status();
      }
    };
    const sync = () => {
      const exporting = !!play?.exporting || saving;
      for (const input of el("options").elements) input.disabled = scanning;
      const selected = Array.from(el("sources").querySelectorAll("input:checked"), (node) => node.value);
      el("build").disabled = scanning || !selected.length;
      el("stories").disabled = scanning || !selected.some((id) => id === "codex" || id === "claude");
      el("back").disabled = exporting;
      el("format").disabled = el("cost").disabled = exporting;
      el("ranking").disabled = el("play").disabled = el("seek").disabled = exporting || !film;
      el("save").disabled = exporting || !film || !mime;
      set("play", play && !exporting ? tr("暂停", "Pause") : tr("播放", "Play"));
      return selected;
    };
    const position = (t) => {
      film.draw(t);
      el("seek").value = t;
      set("clock", clock(t) + " / " + clock(film.duration));
    };
    function stop() {
      if (!play) return;
      const current = play;
      play = null;
      cancelAnimationFrame(current.raf);
      if (current.started) {
        try {
          current.source.stop();
        } catch {
          // The audio may already have finished while the encoder was flushing.
        }
      }
      current.source?.disconnect();
      current.recording?.stop();
      sync();
    }
    function cancel() {
      revision++;
      stop();
      if (scanning) {
        invoke("cancel_replay").catch(() => {});
        status(tr("正在停止读取…", "Stopping scan…"));
      } else status();
    }
    function setup() {
      savedVideo = null;
      cancel();
      film = report = null;
      el("screen").replaceChildren();
      el("setup").hidden = false;
      el("result").hidden = el("back").hidden = true;
      sync();
    }
    function fail(error) {
      const message = saving ? tr("保存失败", "Save failed") : tr("视频生成失败", "Render failed");
      stop();
      status(message + " · " + String(error?.message || error).slice(0, 160));
    }
    async function prepare() {
      stop();
      const generation = ++revision;
      const portrait = el("portrait").checked;
      film = null;
      sync();
      try {
        const next = await window.createReplayFilm({
          report,
          namesById,
          zh,
          portrait,
          showCost: el("cost").checked,
          amount: range(report.estimate),
          coverage: coverage(report),
        });
        if (generation !== revision) return;
        film = next;
        el("screen").replaceChildren(film.canvas);
        el("seek").max = film.duration;
        position(0);
        el("setup").hidden = true;
        el("result").hidden = el("back").hidden = false;
        sync();
        status(
          mime
            ? ""
            : tr(
                "当前系统仅支持预览，请升级系统 WebView 后导出。",
                "Preview only. Update your system WebView to export.",
              ),
        );
      } catch (error) {
        if (generation === revision) fail(error);
      }
    }

    async function start(exporting) {
      if (play) {
        stop();
        if (!exporting) {
          status();
          return;
        }
      }
      if (!film || saving) return;
      if (exporting) savedVideo = null;
      const session = (play = { exporting });
      sync();
      status(tr("正在准备配乐…", "Preparing soundtrack…"), true);
      try {
        const offset = exporting || +el("seek").value >= film.duration ? 0 : +el("seek").value;
        const track = el("portrait").checked ? "portrait" : "wide";
        audio ??= new AudioContext();
        await audio.resume();
        const response = await fetch("./replay/" + track + ".mp3");
        if (!response.ok) throw new Error("Soundtrack unavailable");
        const buffer = await audio.decodeAudioData(await response.arrayBuffer());
        if (play !== session) return;
        const source = (session.source = audio.createBufferSource());
        source.buffer = buffer;
        position(offset);
        if (exporting) {
          // A codec can be advertised but unavailable at this resolution.
          for (const type of types) {
            try {
              session.recording = recorderFor(film.canvas, audio, source, type);
              break;
            } catch {
              source.disconnect();
            }
          }
          if (!session.recording) throw new Error("No encoder available");
          session.recording.result.catch((error) => {
            if (play === session) fail(error);
          });
          status(tr("正在本机导出，请保持窗口可见。", "Exporting locally. Keep the window visible."), true);
        } else {
          source.connect(audio.destination);
          status();
        }
        const startTime = audio.currentTime;
        source.start(0, offset);
        session.started = true;
        const tick = async () => {
          if (play !== session) return;
          try {
            const t = Math.min(film.duration, offset + audio.currentTime - startTime);
            position(t);
            if (t < film.duration) {
              session.raf = requestAnimationFrame(tick);
              return;
            }
            if (exporting) {
              session.recording.stop();
              const blob = await session.recording.result;
              if (play !== session) return;
              saving = true;
              stop();
              status(tr("正在保存…", "Saving…"));
              const video = await saveVideo(invoke, blob);
              if (dialog.open && !closed) {
                savedVideo = video;
                status();
              }
              saving = false;
              if (!closed) sync();
            } else stop();
          } catch (error) {
            if (!closed) fail(error);
            saving = false;
            if (!closed) sync();
          }
        };
        session.raf = requestAnimationFrame(tick);
      } catch (error) {
        if (play === session) fail(error);
      }
    }

    let closed = false;
    const onVisibility = () => {
      if (document.hidden && play) {
        const wasExporting = play.exporting;
        stop();
        status(
          wasExporting ? tr("窗口不可见，已取消导出。", "Export cancelled while window was hidden.") : "",
        );
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    dialog.onclose = () => {
      closed = true;
      savedVideo = null;
      document.removeEventListener("visibilitychange", onVisibility);
      cancel();
      audio?.close();
      film = report = null;
      for (const id of ["summary", "breakdown", "screen", "status"]) el(id).replaceChildren();
    };
    el("close").title = tr("关闭", "Close");
    el("close").setAttribute("aria-label", el("close").title);
    el("close").onclick = () => dialog.close();
    el("back").onclick = setup;
    el("cancel").onclick = cancel;
    set("cancel", tr("取消", "Cancel"));
    set("back", tr("重新选择", "Start over"));
    set("year-label", tr("报告年份", "Report year"));
    set(
      "sources-label",
      tr("统计来源 · Antigravity 包含 Gemini CLI", "Sources · Antigravity includes Gemini CLI"),
    );
    set(
      "stories-label",
      tr(
        "加入 Codex 和 Claude Code 的深夜时刻与最长对话（按用户消息数）",
        "Include late-night activity and longest chat by user message count for Codex and Claude Code",
      ),
    );
    set(
      "consent",
      tr(
        "仅在本机只读分析所选日志。报告不含对话原文或文件路径。已删除、过期或缺失的记录可能影响总量。",
        "Analyze selected logs locally, read-only. No chat text or paths in the report. Missing or expired logs can affect totals.",
      ),
    );
    set("build", tr("同意并生成年度报告", "Allow and generate replay"));
    set("cost-label", tr("在视频中显示 API 估算金额", "Show estimated API cost in video"));
    set("details-title", tr("查看用量与计价明细", "Usage and pricing details"));
    set("save", mime ? tr("保存 ", "Save ") + kind : tr("无法导出", "Export unavailable"));
    el("seek").setAttribute("aria-label", tr("播放进度", "Playback position"));
    el("format").setAttribute("aria-label", tr("画幅", "Aspect ratio"));
    el("wide").checked = true;
    set("wide-label", tr("横屏 ", "Wide ") + "16:9 · " + window.replayTiming.wide.duration + "s");
    set("portrait-label", tr("竖屏 ", "Tall ") + "9:16 · " + window.replayTiming.portrait.duration + "s");
    el("year").replaceChildren(
      ...Array.from({ length: year - 2021 }, (_, i) => new Option(year - i, year - i)),
    );
    set("cover-year", year);
    el("year").onchange = () => {
      set("cover-year", el("year").value);
      status();
    };
    el("stories").checked = false;
    el("cost").checked = true;
    el("sources").replaceChildren();
    el("orbit").replaceChildren();
    for (const p of providers) {
      const label = document.createElement("label");
      const input = Object.assign(document.createElement("input"), {
        type: "checkbox",
        value: p.id,
        checked: visible.includes(p.id),
      });
      const img = Object.assign(new Image(), { src: p.iconSrc, alt: "" });
      label.append(input, img, p.name);
      el("sources").append(label);
    }
    const updateSources = () => {
      const selected = sync();
      el("orbit").replaceChildren();
      selected.slice(0, 5).forEach((id, i) => {
        const angle = (i * Math.PI * 2) / Math.min(5, selected.length) - 0.6;
        const img = Object.assign(new Image(), {
          src: providers.find((p) => p.id === id).iconSrc,
          alt: "",
        });
        img.style.cssText =
          "left:" +
          (50 + 50 * Math.cos(angle)) +
          "%;top:" +
          (50 + 50 * Math.sin(angle)) +
          "%;transform:translate(-50%,-50%) rotate(" +
          (12 + (i % 2) * 20) +
          "deg)";
        el("orbit").append(img);
      });
    };
    el("sources").onchange = updateSources;
    el("options").onsubmit = async (event) => {
      event.preventDefault();
      if (scanning) return;
      const providers = sync();
      if (!providers.length) return;
      const generation = ++revision;
      const stories = !el("stories").disabled && el("stories").checked;
      scanning = true;
      sync();
      status(
        tr(
          "正在读取本地记录，首次统计可能需要一些时间…",
          "Reading local records. A full year may take a moment…",
        ),
        true,
      );
      try {
        const result = await invoke("build_replay", { year: Number(el("year").value), providers, stories });
        if (generation !== revision) return;
        if (!result.sources.length) {
          status(
            tr(
              "这一年没有找到可用记录，请更换年份或来源。",
              "No records found. Try another year or source.",
            ),
          );
          return;
        }
        report = result;
        renderStats(report, namesById, tr, zh);
        el("cost").parentElement.hidden = !(report.estimate.pricedTokens > 0);
        await prepare();
      } catch (error) {
        if (generation === revision)
          status(
            String(error) === "Busy"
              ? tr("上次读取尚未结束，请稍后重试。", "A scan is still finishing. Try again shortly.")
              : tr("读取失败，请检查本地日志后重试。", "Could not read local records. Please retry."),
          );
      } finally {
        scanning = false;
        if (!closed) {
          sync();
          if (!report && generation !== revision) status();
        }
      }
    };
    el("ranking").onclick = () => {
      stop();
      position(film.rankCue);
    };
    el("format").onchange = el("cost").onchange = prepare;
    el("seek").oninput = () => {
      stop();
      position(+el("seek").value);
    };
    el("play").onclick = () => start(false);
    el("save").onclick = () => start(true);
    setup();
    updateSources();
    dialog.showModal();
  };
})();
