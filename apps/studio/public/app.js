const state = {
  theme: localStorage.getItem("mirk-ide-theme") || "dark",
  leftCollapsed: localStorage.getItem("mirk-rail-collapsed") === "1",
  stageTakeover: false,
  threads: [],
  activeThread: null,
  activeThreadId: null,
  activeFolder: "mirk-core",
  collapsedFolders: new Set(),
  customFolders: JSON.parse(
    localStorage.getItem("mirk-folders") ||
      '["mirk-core","devsly-platform","mobile-bridge"]'
  ),
  messages: [],
  tasks: [],
  pendingQueue: [],
  sessionState: "IDLE",
  activeSessionId: null,
  catalog: [],
  connections: {},
  modelOverride: "auto",
  effortOverride: "auto",
  livePreviewRouting: null,
  recommendedSkills: [],
  attachedSkills: new Set(),
  workflowData: null,
  ws: null,
  searchQuery: "",
  isSending: false,
};

/* ---------- Clean Vector Marks for Companies & External Coding Agents ---------- */
function providerBrand(creatorOrName = "") {
  const s = creatorOrName.toLowerCase();
  if (s.includes("antigravity")) {
    return {
      company: "Antigravity",
      shortTag: "AG",
      color: "#60A5FA",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#60A5FA" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 21 12 12 22 3 12 12 2"/><circle cx="12" cy="12" r="2.5" fill="#60A5FA" stroke="none"/></svg>`,
    };
  }
  if (s.includes("anthropic") || s.includes("claude")) {
    return {
      company: "Claude",
      shortTag: "Claude",
      color: "#D97757",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none"><path d="M12 2.5L13.9 9.2L20.2 6.2L15.6 11.4L21.5 14.5L14.7 14.9L16.3 21.5L12 16.3L7.7 21.5L9.3 14.9L2.5 14.5L8.4 11.4L3.8 6.2L10.1 9.2L12 2.5Z" fill="#D97757"/></svg>`,
    };
  }
  if (s.includes("openai") || s.includes("gpt") || s.includes("codex") || s.includes("cursor")) {
    return {
      company: "ChatGPT",
      shortTag: "Codex",
      color: "#10A37F",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#10A37F" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4"/><path d="M12 3a5 5 0 0 1 4.33 2.5l3 5.2a5 5 0 0 1 0 5l-3 5.2a5 5 0 0 1-8.66 0l-3-5.2a5 5 0 0 1 0-5l3-5.2A5 5 0 0 1 12 3Z"/></svg>`,
    };
  }
  if (s.includes("gemini") || s.includes("google")) {
    return {
      company: "Gemini",
      shortTag: "Gemini",
      color: "#4E86F5",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none"><path d="M12 2C12.4 7.3 16.7 11.6 22 12C16.7 12.4 12.4 16.7 12 22C11.6 16.7 7.3 12.4 2 12C7.3 11.6 11.6 7.3 12 2Z" fill="#4E86F5"/></svg>`,
    };
  }
  if (s.includes("deepseek")) {
    return {
      company: "DeepSeek",
      shortTag: "DS",
      color: "#38BDF8",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#38BDF8" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M3 15c4 0 6-6 11-6 3.5 0 6 2.5 7 6-2 3-5.5 4.5-9.5 4.5C6.5 19.5 3 15 3 15Z"/><circle cx="15.5" cy="12.5" r="1" fill="#38BDF8"/></svg>`,
    };
  }
  return {
    company: "Ollama",
    shortTag: "Local",
    color: "#34D399",
    svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="5" width="14" height="14" rx="3"/><rect x="9" y="9" width="6" height="6" rx="1"/><path d="M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3"/></svg>`,
  };
}

function sourceAgentMeta(source = "mirk") {
  switch (source) {
    case "claude_code":
      return { label: "Claude Code", badge: "Claude", brand: providerBrand("claude") };
    case "antigravity":
      return { label: "Antigravity", badge: "AG", brand: providerBrand("antigravity") };
    case "codex_cli":
      return { label: "Codex CLI", badge: "Codex", brand: providerBrand("codex") };
    case "gemini_cli":
      return { label: "Gemini CLI", badge: "Gemini", brand: providerBrand("gemini") };
    case "cursor_ide":
      return { label: "Cursor", badge: "Cursor", brand: providerBrand("cursor") };
    default:
      return {
        label: "Mirk",
        badge: "Mirk",
        brand: {
          company: "Mirk",
          color: "#F4F4F6",
          svg: `<svg width="15" height="15" viewBox="0 0 48 48" fill="none"><path d="M10 37V12L24 26L19 31L15.5 27.5V37H10Z" fill="var(--logo-primary)"/><path d="M24 26L38 12V37H32.5V25L24 33.5V26Z" fill="var(--logo-secondary)"/><path d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z" fill="var(--logo-primary)"/></svg>`,
        },
      };
  }
}

/* ==========================================================================
   60FPS HIGH-DPI SPATIAL AGENT STAGE ENGINE (Full-Screen On-Demand Takeover)
   ========================================================================== */
const stageEngine = {
  rafId: null,
  tickAngle: 0,
  packets: [],
  ripples: [],
  seqTimers: [],
  nodes: {
    "src-claude": { xPct: 0.17, yPct: 0.25, label: "Claude Code", sub: "~/.claude/projects", brandKey: "claude", kind: "station" },
    "src-ag": { xPct: 0.17, yPct: 0.47, label: "Antigravity", sub: "Yerel Oturum & Alt-Ajan", brandKey: "antigravity", kind: "station" },
    "src-codex": { xPct: 0.17, yPct: 0.69, label: "Codex & Cursor", sub: "CLI & state.vscdb", brandKey: "codex", kind: "station" },
    core: { xPct: 0.50, yPct: 0.47, label: "Mirk StateCapsule", sub: "%95 Sıkıştırma", kind: "core" },
    "sat-mcp": { xPct: 0.50, yPct: 0.17, label: "devsly::http_headers · audit_page_design", kind: "satellite" },
    "sat-verify": { xPct: 0.50, yPct: 0.77, label: "Alt-Ajan · Cargo Test & Hakem (>=95)", kind: "satellite" },
    "tgt-claude": { xPct: 0.83, yPct: 0.23, label: "Claude Fable 5.2", sub: "Hazır · High", brandKey: "claude", kind: "station" },
    "tgt-gemini": { xPct: 0.83, yPct: 0.40, label: "Gemini 4 Neon", sub: "Hazır · Max", brandKey: "gemini", kind: "station" },
    "tgt-chatgpt": { xPct: 0.83, yPct: 0.57, label: "GPT-6.2 Sol", sub: "Hazır · High", brandKey: "chatgpt", kind: "station" },
    "tgt-ollama": { xPct: 0.83, yPct: 0.74, label: "Qwen4 Local", sub: "Yerel $0 · Low", brandKey: "ollama", kind: "station" },
  },
  links: [
    ["src-claude", "core"],
    ["src-ag", "core"],
    ["src-codex", "core"],
    ["core", "sat-mcp"],
    ["core", "sat-verify"],
    ["core", "tgt-claude"],
    ["core", "tgt-gemini"],
    ["core", "tgt-chatgpt"],
    ["core", "tgt-ollama"],
  ],
};

function mountSpatialStageNodes() {
  const container = document.getElementById("spatial-nodes-container");
  if (!container) return;

  let html = "";
  Object.entries(stageEngine.nodes).forEach(([id, n]) => {
    const left = `${n.xPct * 100}%`;
    const top = `${n.yPct * 100}%`;
    if (n.kind === "core") {
      html += `
        <div id="snode-${id}" class="spatial-core-hub" style="left:${left};top:${top};">
          <div class="core-reactor-disc">
            <span class="core-outer-ring"></span>
            <svg width="32" height="32" viewBox="0 0 48 48" fill="none">
              <path d="M10 37V12L24 26L19 31L15.5 27.5V37H10Z" fill="var(--logo-primary)"/>
              <path d="M24 26L38 12V37H32.5V25L24 33.5V26Z" fill="var(--logo-secondary)"/>
              <path d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z" fill="var(--logo-primary)"/>
            </svg>
          </div>
          <div class="core-label-pill">
            <span>Mirk StateCapsule</span>
            <span style="color:var(--status-ok);font-family:var(--font-mono);" id="snode-core-pct">%95</span>
          </div>
        </div>`;
    } else if (n.kind === "satellite") {
      html += `
        <div id="snode-${id}" class="spatial-satellite" style="left:${left};top:${top};">
          <span class="stage-orb-dot"></span>
          <span id="snode-sub-${id}">${escapeHtml(n.label)}</span>
        </div>`;
    } else {
      const b = providerBrand(n.brandKey);
      html += `
        <div id="snode-${id}" class="spatial-station" data-stage-station="${id}" style="left:${left};top:${top};">
          <div class="station-orb">
            <span class="station-spin-ring"></span>
            ${b.svg}
          </div>
          <div class="station-info">
            <span class="station-name">${escapeHtml(n.label)}</span>
            <span class="station-state-tag" id="snode-sub-${id}">${escapeHtml(n.sub)}</span>
          </div>
        </div>`;
    }
  });

  container.innerHTML = html;
  container.querySelectorAll("[data-stage-station]").forEach((card) => {
    card.addEventListener("click", () => {
      const id = card.getAttribute("data-stage-station");
      if (id.startsWith("src-")) {
        playStageHandoffSequence(id, "tgt-gemini");
      } else if (id.startsWith("tgt-")) {
        playStageWorkflowSequence(id);
      }
    });
  });
}

function setHudStatus(stepBadge, caption) {
  const b = document.getElementById("hud-step-badge");
  const c = document.getElementById("hud-live-caption");
  if (b) b.textContent = stepBadge;
  if (c) c.textContent = caption;
}

function clearStageSeq() {
  stageEngine.seqTimers.forEach((t) => clearTimeout(t));
  stageEngine.seqTimers = [];
  document.querySelectorAll(".spatial-station").forEach((el) => {
    el.classList.remove("is-active-node", "is-verified-node");
  });
  document.querySelectorAll(".spatial-satellite").forEach((el) => {
    el.classList.remove("is-firing");
  });
  document.getElementById("snode-core")?.classList.remove("is-compressing");
}

function setStationSub(id, text, cls = null) {
  const el = document.getElementById(`snode-${id}`);
  const sub = document.getElementById(`snode-sub-${id}`);
  if (sub) sub.textContent = text;
  if (el) {
    el.classList.remove("is-active-node", "is-verified-node");
    if (cls) el.classList.add(cls);
  }
}

function spawnSignalPacket(fromId, toId, color, durationMs = 680, onArrive = null) {
  stageEngine.packets.push({
    fromId,
    toId,
    color,
    start: performance.now(),
    duration: durationMs,
    onArrive,
  });
}

function spawnRipple(nodeId, color) {
  stageEngine.ripples.push({
    nodeId,
    color,
    start: performance.now(),
    duration: 760,
  });
}

function playStageWorkflowSequence(preferredTargetId = "tgt-claude") {
  clearStageSeq();
  const srcId =
    state.activeThread?.source_agent === "antigravity"
      ? "src-ag"
      : state.activeThread?.source_agent === "codex_cli"
      ? "src-codex"
      : "src-claude";

  // Wave 1: Local zero-cost discovery + source transcript ingestion
  setStationSub(srcId, "JSONL & AST Okuyor", "is-active-node");
  setStationSub("tgt-ollama", "İndeks Tarama · Low", "is-active-node");
  setHudStatus("01 / 04", "Yerel AST indeksi ve bağlı ajan oturum geçmişi taranıyor...");
  spawnSignalPacket(srcId, "core", "#60A5FA", 640, () => {
    document.getElementById("snode-core")?.classList.add("is-compressing");
    spawnRipple("core", "#F4F4F6");
  });
  spawnSignalPacket("core", "tgt-ollama", "#34D399", 620, () => {
    setStationSub("tgt-ollama", "İndeks Hazır · $0", "is-verified-node");
    spawnRipple("tgt-ollama", "#34D399");
  });

  // Wave 2: Parallel Devsly MCP skill satellite + Primary connected company execution
  stageEngine.seqTimers.push(
    setTimeout(() => {
      setStationSub(srcId, "Bağlam Aktarıldı", "is-verified-node");
      document.getElementById("snode-sat-mcp")?.classList.add("is-firing");
      setHudStatus("02 / 04", "StateCapsule %95 sıkıştırıldı · Devsly MCP ve ana model paralel çalışıyor...");
      spawnSignalPacket("core", "sat-mcp", "#34D399", 560, () => {
        spawnRipple("sat-mcp", "#34D399");
      });
      spawnSignalPacket("core", preferredTargetId, "#D97757", 680, () => {
        setStationSub(preferredTargetId, "Kod Yazıyor · High", "is-active-node");
        spawnRipple(preferredTargetId, "#D97757");
      });
    }, 680)
  );

  // Wave 3: Sub-Agent test runner + Arbiter >=95 verification gate
  stageEngine.seqTimers.push(
    setTimeout(() => {
      document.getElementById("snode-sat-verify")?.classList.add("is-firing");
      setHudStatus("03 / 04", "Alt-Ajan testleri koşuyor ve 100 puanlık Hakem (>=95) kapısı denetliyor...");
      spawnSignalPacket(preferredTargetId, "core", "#F4F4F6", 540);
      spawnSignalPacket("core", "sat-verify", "#34D399", 560, () => {
        spawnRipple("sat-verify", "#34D399");
      });
    }, 1420)
  );

  // Wave 4: Verified Lock
  stageEngine.seqTimers.push(
    setTimeout(() => {
      document.getElementById("snode-core")?.classList.remove("is-compressing");
      setStationSub(preferredTargetId, "Doğrulandı · 98.5/100", "is-verified-node");
      spawnRipple("core", "#34D399");
      spawnRipple(preferredTargetId, "#34D399");
      setHudStatus("DOĞRULANDI", "Tüm ajan adımları 98.5 / 100 Hakem skoruyla tamamlandı ve senkronize edildi.");
    }, 2150)
  );
}

function playStageHandoffSequence(fromSrcId = "src-claude", toTgtId = "tgt-gemini") {
  clearStageSeq();
  const fromName = stageEngine.nodes[fromSrcId]?.label || "Claude Code";
  const toName = stageEngine.nodes[toTgtId]?.label || "Gemini 4 Neon";

  setStationSub(fromSrcId, "Kota Sınırı · Aktarılıyor", "is-active-node");
  setHudStatus("DEVİR 01/03", `${fromName} geçmişi okunuyor ve gizli anahtarlar maskeleniyor...`);
  spawnSignalPacket(fromSrcId, "core", "#D97757", 650, () => {
    setStationSub(fromSrcId, "StateCapsule'e Aktarıldı", "is-verified-node");
    document.getElementById("snode-core")?.classList.add("is-compressing");
    spawnRipple("core", "#F4F4F6");
  });

  stageEngine.seqTimers.push(
    setTimeout(() => {
      setHudStatus("DEVİR 02/03", `Mirk StateCapsule bağlamı %94 sıkıştırıp ${toName} istasyonuna devrediyor...`);
      spawnSignalPacket("core", toTgtId, "#4E86F5", 680, () => {
        setStationSub(toTgtId, "Devraldı · Yazıyor", "is-active-node");
        spawnRipple(toTgtId, "#4E86F5");
      });
    }, 700)
  );

  stageEngine.seqTimers.push(
    setTimeout(() => {
      document.getElementById("snode-core")?.classList.remove("is-compressing");
      setStationSub(toTgtId, "Devir Doğrulandı · 99.0", "is-verified-node");
      spawnRipple(toTgtId, "#34D399");
      setHudStatus("DEVİR TAMAM", `${fromName} → ${toName} kesintisiz devir tamamlandı (Hakem 99.0 / 100).`);
    }, 1550)
  );
}

function bezierPoint(p0, p1, p2, p3, t) {
  const u = 1 - t;
  const tt = t * t;
  const uu = u * u;
  const uuu = uu * u;
  const ttt = tt * t;
  return {
    x: uuu * p0.x + 3 * uu * t * p1.x + 3 * u * tt * p2.x + ttt * p3.x,
    y: uuu * p0.y + 3 * uu * t * p1.y + 3 * u * tt * p2.y + ttt * p3.y,
  };
}

function getSplineControlPoints(a, b, w, h) {
  const p0 = { x: a.xPct * w, y: a.yPct * h };
  const p3 = { x: b.xPct * w, y: b.yPct * h };
  const dx = p3.x - p0.x;
  const dy = p3.y - p0.y;
  if (Math.abs(dx) < 8) {
    return [p0, { x: p0.x, y: p0.y + dy * 0.4 }, { x: p3.x, y: p0.y + dy * 0.6 }, p3];
  }
  return [
    p0,
    { x: p0.x + dx * 0.46, y: p0.y },
    { x: p0.x + dx * 0.54, y: p3.y },
    p3,
  ];
}

function renderSpatialCanvasFrame(now) {
  if (!state.stageTakeover) {
    stageEngine.rafId = null;
    return;
  }

  const canvas = document.getElementById("spatial-stage-canvas");
  if (!canvas) return;
  const rect = canvas.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  const targetW = Math.max(1, Math.floor(rect.width * dpr));
  const targetH = Math.max(1, Math.floor(rect.height * dpr));
  if (canvas.width !== targetW || canvas.height !== targetH) {
    canvas.width = targetW;
    canvas.height = targetH;
  }

  const ctx = canvas.getContext("2d");
  ctx.save();
  ctx.scale(dpr, dpr);
  const w = rect.width;
  const h = rect.height;
  ctx.clearRect(0, 0, w, h);

  const isLight = state.theme === "light";
  const trackStroke = isLight ? "rgba(22, 22, 26, 0.12)" : "rgba(244, 244, 246, 0.11)";
  const dialStroke = isLight ? "rgba(22, 22, 26, 0.16)" : "rgba(244, 244, 246, 0.16)";

  // 1. Precision calibrated 60-tick machined instrument ring around Mirk Core
  const cx = stageEngine.nodes.core.xPct * w;
  const cy = stageEngine.nodes.core.yPct * h;
  stageEngine.tickAngle += 0.0022;
  ctx.save();
  ctx.translate(cx, cy);
  ctx.rotate(stageEngine.tickAngle);
  ctx.strokeStyle = dialStroke;
  ctx.lineWidth = 1;
  for (let i = 0; i < 60; i++) {
    const ang = (i / 60) * Math.PI * 2;
    const rInner = i % 5 === 0 ? 58 : 61;
    const rOuter = 65;
    ctx.beginPath();
    ctx.moveTo(Math.cos(ang) * rInner, Math.sin(ang) * rInner);
    ctx.lineTo(Math.cos(ang) * rOuter, Math.sin(ang) * rOuter);
    ctx.stroke();
  }
  ctx.restore();

  // 2. Smooth Cubic Bezier Base Conduits
  ctx.strokeStyle = trackStroke;
  ctx.lineWidth = 1.35;
  ctx.setLineDash([3, 5]);
  stageEngine.links.forEach(([fromId, toId]) => {
    const a = stageEngine.nodes[fromId];
    const b = stageEngine.nodes[toId];
    if (!a || !b) return;
    const [p0, p1, p2, p3] = getSplineControlPoints(a, b, w, h);
    ctx.beginPath();
    ctx.moveTo(p0.x, p0.y);
    ctx.bezierCurveTo(p1.x, p1.y, p2.x, p2.y, p3.x, p3.y);
    ctx.stroke();
  });
  ctx.setLineDash([]);

  // 3. Harmonic Verification Ripples
  stageEngine.ripples = stageEngine.ripples.filter((rip) => {
    const t = (now - rip.start) / rip.duration;
    if (t >= 1) return false;
    const n = stageEngine.nodes[rip.nodeId];
    if (!n) return false;
    const ease = 1 - Math.pow(1 - t, 3);
    const radius = 24 + ease * 46;
    ctx.save();
    ctx.strokeStyle = rip.color;
    ctx.globalAlpha = (1 - t) * 0.55;
    ctx.lineWidth = 1.6;
    ctx.beginPath();
    ctx.arc(n.xPct * w, n.yPct * h, radius, 0, Math.PI * 2);
    ctx.stroke();
    ctx.restore();
    return true;
  });

  // 4. Tapered Bezier Signal Comets
  stageEngine.packets = stageEngine.packets.filter((pkt) => {
    const rawT = (now - pkt.start) / pkt.duration;
    if (rawT >= 1) {
      if (pkt.onArrive) pkt.onArrive();
      return false;
    }
    const easeT = rawT < 0.5 ? 2 * rawT * rawT : 1 - Math.pow(-2 * rawT + 2, 2) / 2;
    const a = stageEngine.nodes[pkt.fromId];
    const b = stageEngine.nodes[pkt.toId];
    if (!a || !b) return false;
    const [p0, p1, p2, p3] = getSplineControlPoints(a, b, w, h);

    // Draw tapered luminous tail
    const steps = 12;
    for (let i = 0; i < steps; i++) {
      const t0 = Math.max(0, easeT - (i + 1) * 0.014);
      const t1 = Math.max(0, easeT - i * 0.014);
      const pt0 = bezierPoint(p0, p1, p2, p3, t0);
      const pt1 = bezierPoint(p0, p1, p2, p3, t1);
      ctx.save();
      ctx.strokeStyle = pkt.color;
      ctx.globalAlpha = ((steps - i) / steps) * 0.85;
      ctx.lineWidth = 2.6 - (i / steps) * 1.8;
      ctx.lineCap = "round";
      ctx.beginPath();
      ctx.moveTo(pt0.x, pt0.y);
      ctx.lineTo(pt1.x, pt1.y);
      ctx.stroke();
      ctx.restore();
    }

    const head = bezierPoint(p0, p1, p2, p3, easeT);
    ctx.save();
    ctx.fillStyle = pkt.color;
    ctx.beginPath();
    ctx.arc(head.x, head.y, 3.6, 0, Math.PI * 2);
    ctx.fill();
    ctx.restore();
    return true;
  });

  ctx.restore();
  stageEngine.rafId = requestAnimationFrame(renderSpatialCanvasFrame);
}

function toggleImmersiveStage(forceState = null) {
  const next = forceState === null ? !state.stageTakeover : Boolean(forceState);
  state.stageTakeover = next;

  const root = document.getElementById("ide-root");
  const overlay = document.getElementById("immersive-stage-overlay");
  const btn = document.getElementById("immersive-stage-btn");
  const lbl = document.getElementById("immersive-stage-btn-label");
  const folderTag = document.getElementById("immersive-folder-tag");

  root?.classList.toggle("stage-takeover", next);
  overlay?.setAttribute("aria-hidden", next ? "false" : "true");
  btn?.setAttribute("aria-pressed", next ? "true" : "false");
  if (lbl) lbl.textContent = next ? "Sahneyi Kapat" : "Canlı Sahne";
  if (folderTag) folderTag.textContent = state.activeFolder;

  if (next) {
    if (!stageEngine.rafId) {
      stageEngine.rafId = requestAnimationFrame(renderSpatialCanvasFrame);
    }
    playStageWorkflowSequence("tgt-claude");
  } else {
    clearStageSeq();
    if (stageEngine.rafId) {
      cancelAnimationFrame(stageEngine.rafId);
      stageEngine.rafId = null;
    }
  }
}

/* ---------- Theme, Boot & Left Rail ---------- */
function applyTheme(theme) {
  state.theme = theme;
  document.documentElement.setAttribute("data-theme", theme);
  localStorage.setItem("mirk-ide-theme", theme);
}

function applyLeftRailState(collapsed) {
  state.leftCollapsed = collapsed;
  localStorage.setItem("mirk-rail-collapsed", collapsed ? "1" : "0");
  document.getElementById("ide-root")?.classList.toggle("left-collapsed", collapsed);
  renderMiniRail();
}

function runBootCurtain() {
  const curtain = document.getElementById("boot-curtain");
  if (!curtain) return;
  setTimeout(() => {
    curtain.classList.add("is-done");
  }, 820);
}

/* ---------- Connections, Handoff Menu & Hidden BenchLM Brain ---------- */
async function loadConnections() {
  const res = await fetch("/api/v1/connections");
  if (!res.ok) return;
  const data = await res.json();
  state.catalog = data.catalog || [];
  state.connections = {};
  (data.connections || []).forEach((c) => {
    state.connections[c.slug] = c.enabled;
  });
  renderConnectedDock();
  renderMiniRail();
  renderModelPopover();
  renderHandoffPopover();
  renderConnectionsModal();
}

function renderConnectedDock() {
  const enabledModels = state.catalog.filter((m) => state.connections[m.slug]);
  const sub = document.getElementById("connected-count-sub");
  if (sub) {
    sub.textContent = `${enabledModels.length} aktif model`;
  }

  const seenCompanies = new Set();
  const stack = document.getElementById("connected-provider-avatars");
  if (!stack) return;

  const icons = [];
  enabledModels.forEach((m) => {
    const b = providerBrand(`${m.creator} ${m.name}`);
    if (!seenCompanies.has(b.company)) {
      seenCompanies.add(b.company);
      icons.push(`<span class="provider-mini-badge" title="${b.company}">${b.svg}</span>`);
    }
  });
  stack.innerHTML = icons.join("");
}

function renderMiniRail() {
  const folderStack = document.getElementById("rail-folders-stack");
  if (folderStack) {
    folderStack.innerHTML = state.customFolders
      .map((f) => {
        const isActive = f === state.activeFolder;
        return `
          <button type="button" class="rail-folder-btn ${
            isActive ? "is-active" : ""
          }" data-rail-folder="${escapeHtml(f)}" title="${escapeHtml(f)}">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
          </button>`;
      })
      .join("");
  }

  const provStack = document.getElementById("rail-providers-stack");
  if (provStack) {
    const enabledModels = state.catalog.filter((m) => state.connections[m.slug]);
    const seen = new Set();
    const badges = [];
    enabledModels.forEach((m) => {
      const b = providerBrand(`${m.creator} ${m.name}`);
      if (!seen.has(b.company)) {
        seen.add(b.company);
        badges.push(
          `<button type="button" class="provider-mini-badge" data-rail-open-companies="1" title="${b.company} Bağlı" style="cursor:pointer;">${b.svg}</button>`
        );
      }
    });
    provStack.innerHTML = badges.slice(0, 4).join("");
  }

  const activeIcon = document.getElementById("rail-active-agent-icon");
  if (activeIcon) {
    const modelName =
      state.livePreviewRouting?.selected_model_name ||
      state.messages[state.messages.length - 1]?.model_name ||
      "Claude";
    activeIcon.innerHTML = providerBrand(modelName).svg;
  }
}

function renderModelPopover() {
  const pop = document.getElementById("model-popover");
  if (!pop) return;
  const enabledModels = state.catalog.filter((m) => state.connections[m.slug]);

  let html = `
    <button type="button" class="popover-item ${
      state.modelOverride === "auto" ? "is-selected" : ""
    }" data-model-pick="auto">
      <span style="display:inline-flex;align-items:center;gap:7px;">
        <span>✦</span>
        <strong>Auto (Akıllı Seçim)</strong>
      </span>
      <span style="font-size:11px;color:var(--text-muted);">${enabledModels.length} bağlı</span>
    </button>`;

  enabledModels.forEach((m) => {
    const b = providerBrand(`${m.creator} ${m.name}`);
    html += `
      <button type="button" class="popover-item ${
        state.modelOverride === m.slug ? "is-selected" : ""
      }" data-model-pick="${escapeHtml(m.slug)}">
        <span style="display:inline-flex;align-items:center;gap:7px;">
          ${b.svg}
          <span>${escapeHtml(m.name)}</span>
        </span>
        <span style="font-size:11px;color:var(--text-muted);">$${m.input_price_per_m.toFixed(1)}</span>
      </button>`;
  });

  pop.innerHTML = html;
  pop.querySelectorAll("[data-model-pick]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.modelOverride = btn.getAttribute("data-model-pick");
      pop.classList.remove("is-open");
      updateLivePreview();
    });
  });
}

function renderHandoffPopover() {
  const pop = document.getElementById("handoff-popover");
  if (!pop) return;
  const enabledModels = state.catalog.filter((m) => state.connections[m.slug]);

  let html = `
    <div style="padding:5px 10px;font-size:11px;color:var(--text-muted);font-weight:600;">
      STATECAPSULE İLE BAŞKA AJANA DEVRET
    </div>
    <button type="button" class="popover-item" data-handoff-target="auto">
      <span style="display:inline-flex;align-items:center;gap:7px;">
        <span>✦</span>
        <strong>Auto (En Uygun Alternatif)</strong>
      </span>
      <span style="font-size:11px;color:var(--text-muted);">%~94 tasarruf</span>
    </button>`;

  enabledModels.forEach((m) => {
    const b = providerBrand(`${m.creator} ${m.name}`);
    html += `
      <button type="button" class="popover-item" data-handoff-target="${escapeHtml(m.slug)}">
        <span style="display:inline-flex;align-items:center;gap:7px;">
          ${b.svg}
          <span>${escapeHtml(b.company)} · ${escapeHtml(m.name.replace(" (Ollama Local)", ""))}</span>
        </span>
      </button>`;
  });

  pop.innerHTML = html;
  pop.querySelectorAll("[data-handoff-target]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const target = btn.getAttribute("data-handoff-target");
      pop.classList.remove("is-open");
      await executeHandoff(target);
    });
  });
}

function renderConnectionsModal() {
  const list = document.getElementById("companies-toggle-list");
  const tbody = document.getElementById("brain-bench-tbody");
  if (list) {
    list.innerHTML = state.catalog
      .map((m) => {
        const b = providerBrand(`${m.creator} ${m.name}`);
        const isOn = Boolean(state.connections[m.slug]);
        return `
          <div class="company-row">
            <div style="display:flex;align-items:center;gap:10px;">
              <span class="provider-mini-badge" style="width:28px;height:28px;">${b.svg}</span>
              <div>
                <div style="font-size:13px;font-weight:600;">${escapeHtml(b.company)} · ${escapeHtml(m.name)}</div>
                <div style="font-size:11.5px;color:var(--text-muted);">
                  Skor ${m.overall_score.toFixed(1)} · $${m.input_price_per_m.toFixed(2)}/$${m.output_price_per_m.toFixed(2)} · ${
          m.supports_local_bridge ? "CLI + SDK" : "Cloud SDK"
        }
                </div>
              </div>
            </div>
            <button type="button" class="apple-switch ${isOn ? "is-on" : ""}" data-toggle-slug="${escapeHtml(
          m.slug
        )}" aria-label="${escapeHtml(m.name)} bağlantısını değiştir"></button>
          </div>`;
      })
      .join("");

    list.querySelectorAll("[data-toggle-slug]").forEach((sw) => {
      sw.addEventListener("click", async () => {
        const slug = sw.getAttribute("data-toggle-slug");
        const nextVal = !state.connections[slug];
        state.connections[slug] = nextVal;
        await fetch("/api/v1/connections", {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ slug, enabled: nextVal }),
        });
        renderConnectedDock();
        renderMiniRail();
        renderModelPopover();
        renderHandoffPopover();
        renderConnectionsModal();
        updateLivePreview();
      });
    });
  }

  if (tbody) {
    tbody.innerHTML = state.catalog
      .map((m) => {
        const b = providerBrand(`${m.creator} ${m.name}`);
        const isOn = Boolean(state.connections[m.slug]);
        return `
          <tr>
            <td style="display:flex;align-items:center;gap:7px;">${b.svg} <strong>${escapeHtml(m.name)}</strong></td>
            <td>${m.overall_score.toFixed(1)}</td>
            <td>${m.categories.coding ?? "—"}</td>
            <td>${m.categories.reasoning ?? "—"}</td>
            <td>$${m.input_price_per_m.toFixed(2)} / $${m.output_price_per_m.toFixed(2)}</td>
            <td style="color:${isOn ? "var(--status-ok)" : "var(--text-muted)"};">${
          isOn ? "Bağlı" : "Kapalı"
        }</td>
          </tr>`;
      })
      .join("");
  }
}

/* ---------- Project Folders & Unified Agent Chat Threads ---------- */
async function loadThreads(selectFirst = false) {
  const res = await fetch("/api/v1/threads");
  if (!res.ok) return;
  const data = await res.json();
  state.threads = data.threads || [];

  state.threads.forEach((t) => {
    if (!state.customFolders.includes(t.folder)) {
      state.customFolders.push(t.folder);
    }
  });
  localStorage.setItem("mirk-folders", JSON.stringify(state.customFolders));

  renderFolderTree();
  renderMiniRail();
  if (selectFirst && !state.activeThreadId && state.threads.length > 0) {
    await openThread(state.threads[0].thread_id);
  }
}

function renderFolderTree() {
  const container = document.getElementById("folder-tree-container");
  if (!container) return;
  const q = state.searchQuery.toLowerCase();

  const html = state.customFolders
    .map((folder) => {
      const folderThreads = state.threads.filter((t) => {
        if (t.folder !== folder) return false;
        if (!q) return true;
        const srcName = sourceAgentMeta(t.source_agent).label.toLowerCase();
        return (
          t.title.toLowerCase().includes(q) ||
          folder.toLowerCase().includes(q) ||
          srcName.includes(q)
        );
      });
      if (q && folderThreads.length === 0 && !folder.toLowerCase().includes(q)) {
        return "";
      }
      const isCollapsed = state.collapsedFolders.has(folder);

      const threadsMarkup = folderThreads
        .map((t) => {
          const src = sourceAgentMeta(t.source_agent);
          const tagHtml =
            t.source_agent && t.source_agent !== "mirk"
              ? `<span class="thread-source-tag" title="${escapeHtml(src.label)} oturumu">${escapeHtml(
                  src.badge
                )}</span>`
              : "";
          return `
          <div class="thread-row ${
            t.thread_id === state.activeThreadId ? "is-active" : ""
          }" data-thread-id="${escapeHtml(t.thread_id)}">
            <button type="button" class="thread-select-btn" data-open-thread="${escapeHtml(
              t.thread_id
            )}">
              ${tagHtml}
              <span class="thread-title-text">${escapeHtml(t.title)}</span>
            </button>
            <button type="button" class="thread-del-btn" data-del-thread="${escapeHtml(
              t.thread_id
            )}" aria-label="Sohbeti Sil" title="Sohbeti Sil">✕</button>
          </div>`;
        })
        .join("");

      return `
        <div class="folder-group ${isCollapsed ? "is-collapsed" : ""}" data-folder-group="${escapeHtml(folder)}">
          <div class="folder-header" data-toggle-folder="${escapeHtml(folder)}">
            <div class="folder-left">
              <svg class="folder-chevron" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="6 9 12 15 18 9"/></svg>
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
              <span>${escapeHtml(folder)}</span>
            </div>
            <button type="button" class="ghost-icon-btn" style="width:22px;height:22px;" data-new-in-folder="${escapeHtml(
              folder
            )}" title="Bu klasörde yeni sohbet">+</button>
          </div>
          <div class="folder-threads">
            ${
              threadsMarkup ||
              '<div style="font-size:11.5px;color:var(--text-muted);padding:4px 8px;">Henüz sohbet yok</div>'
            }
          </div>
        </div>`;
    })
    .join("");

  container.innerHTML = html;
}

function applyThreadPayload(data) {
  if (!data || !data.thread) return;
  state.activeThread = data.thread;
  state.activeThreadId = data.thread.thread_id;
  state.activeFolder = data.thread.folder;
  state.activeSessionId = data.thread.session_id;
  state.messages = data.messages || [];
  state.tasks = data.tasks || [];
  state.sessionState = data.session?.state || "IDLE";
  state.pendingQueue = data.session?.pending_queue || [];

  const srcMeta = sourceAgentMeta(data.thread.source_agent);
  const crumbFolder = document.getElementById("crumb-folder-text");
  const crumbThread = document.getElementById("crumb-thread-text");
  const crumbOrigin = document.getElementById("crumb-origin-badge");
  const drawerLabel = document.getElementById("drawer-folder-label");
  const cliPill = document.getElementById("cli-resume-pill");
  const stageFolder = document.getElementById("immersive-folder-tag");

  if (crumbFolder) crumbFolder.textContent = data.thread.folder;
  if (crumbThread) crumbThread.textContent = data.thread.title;
  if (stageFolder) stageFolder.textContent = data.thread.folder;
  if (crumbOrigin) {
    crumbOrigin.textContent = data.thread.handoff_from
      ? `${data.thread.handoff_from} → Devralındı`
      : srcMeta.label;
  }
  if (drawerLabel) drawerLabel.textContent = `${data.thread.folder} Görevleri`;

  if (cliPill) {
    if (data.thread.resume_cmd) {
      cliPill.style.display = "inline-block";
      cliPill.textContent = data.thread.resume_cmd;
      cliPill.setAttribute("data-copy-cmd", data.thread.resume_cmd);
    } else {
      cliPill.style.display = "none";
    }
  }

  subscribeWebSocketSession(state.activeSessionId);
  updateSessionPill(state.sessionState);
  renderFolderTree();
  renderMiniRail();
  renderMessages();
  renderTasksDrawer();
}

async function createNewThread(folder) {
  const targetFolder = folder || state.activeFolder || "mirk-core";
  const res = await fetch("/api/v1/threads", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ folder: targetFolder, title: "Yeni Sohbet" }),
  });
  if (!res.ok) return;
  const created = await res.json();
  state.collapsedFolders.delete(targetFolder);
  await loadThreads(false);
  await openThread(created.thread_id);
  document.getElementById("composer-input")?.focus();
}

async function openThread(threadId) {
  if (!threadId) return;
  try {
    const res = await fetch(`/api/v1/threads/${encodeURIComponent(threadId)}`);
    if (!res.ok) return;
    const data = await res.json();
    applyThreadPayload(data);
  } catch (_) {}
}

async function executeHandoff(targetModelSlug = "auto") {
  if (!state.activeThreadId || state.isSending) return;
  state.isSending = true;
  updateSessionPill("EXECUTING");
  document.getElementById("header-stage-dot")?.classList.add("is-busy");

  if (state.stageTakeover) {
    playStageHandoffSequence("src-claude", "tgt-gemini");
  }

  try {
    const composerVal = document.getElementById("composer-input")?.value.trim() || null;
    const res = await fetch(
      `/api/v1/threads/${encodeURIComponent(state.activeThreadId)}/handoff`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          target_model_slug: targetModelSlug,
          continuation_prompt: composerVal,
        }),
      }
    );
    if (res.ok) {
      const data = await res.json();
      if (composerVal) document.getElementById("composer-input").value = "";
      applyThreadPayload(data);
      await loadThreads(false);
    } else {
      await openThread(state.activeThreadId);
    }
  } catch (_) {
    updateSessionPill("IDLE");
  } finally {
    document.getElementById("header-stage-dot")?.classList.remove("is-busy");
    state.isSending = false;
  }
}

/* ---------- Center Chat Rendering ---------- */
function renderMessages() {
  const col = document.getElementById("chat-messages-column");
  if (!col) return;

  if (state.messages.length === 0) {
    const srcMeta = sourceAgentMeta(state.activeThread?.source_agent || "mirk");
    col.innerHTML = `
      <div class="empty-welcome">
        <svg width="40" height="40" viewBox="0 0 48 48" fill="none" aria-hidden="true">
          <path d="M10 37V12L24 26L19 31L15.5 27.5V37H10Z" fill="var(--logo-primary)"/>
          <path d="M24 26L38 12V37H32.5V25L24 33.5V26Z" fill="var(--logo-secondary)"/>
          <path d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z" fill="var(--logo-primary)"/>
        </svg>
        <h2 class="welcome-title">${escapeHtml(state.activeFolder)} · ${escapeHtml(srcMeta.label)} Oturumu</h2>
        <p class="welcome-sub">
          Bağlı şirketleriniz arasından en uygun model ve efor otomatik seçilir; Claude Code ve Antigravity oturumları tek tıkla devredilebilir.
        </p>
        <div class="starter-grid">
          <button type="button" class="starter-card" data-starter="Oturum durum makinesini ve FIFO kilit yapısını refactor et, testleri doğrula">
            <strong style="display:block;font-size:13px;margin-bottom:3px;">Mimari &amp; Kod Refactor</strong>
            <span style="font-size:12px;color:var(--text-secondary);">Yüksek efor · Otomatik test doğrulaması</span>
          </button>
          <button type="button" class="starter-card" data-starter="devsly.io için sayfa tasarımını ve HTTP güvenlik başlıklarını denetle">
            <strong style="display:block;font-size:13px;margin-bottom:3px;">Devsly Tasarım &amp; Güvenlik</strong>
            <span style="font-size:12px;color:var(--text-secondary);">Arka planda otomatik MCP skill önerisi</span>
          </button>
          <button type="button" class="starter-card" data-starter="Config struct için hızlı docstring ve getter metodlarını oluştur">
            <strong style="display:block;font-size:13px;margin-bottom:3px;">Hızlı Yardımcı Kod (Low Effort)</strong>
            <span style="font-size:12px;color:var(--text-secondary);">Yerel veya ekonomik modelle sıfır israf</span>
          </button>
          <button type="button" class="starter-card" data-starter="Cargo test çalıştır ve değişiklikleri git push origin main ile gönder">
            <strong style="display:block;font-size:13px;margin-bottom:3px;">Test &amp; Git Push Onay Kapısı</strong>
            <span style="font-size:12px;color:var(--text-secondary);">Kritik adımda satır içi onay ister</span>
          </button>
        </div>
      </div>`;

    col.querySelectorAll("[data-starter]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const input = document.getElementById("composer-input");
        input.value = btn.getAttribute("data-starter");
        updateLivePreview();
        sendPrompt();
      });
    });
    return;
  }

  col.innerHTML = state.messages
    .map((m) => {
      if (m.role === "user") {
        return `
          <div class="msg-user-wrap">
            <div class="msg-user-bubble">${escapeHtml(m.content)}</div>
          </div>`;
      }

      const brand = providerBrand(m.model_name || m.model_slug || "");
      const formattedText = formatMarkdownLite(m.content);

      const handoffHtml = m.handoff
        ? `
          <div class="handoff-capsule-card">
            <div class="handoff-route-row">
              <span style="display:inline-flex;align-items:center;gap:6px;font-weight:600;">
                <span>⇄ Cross-Agent StateCapsule Devri:</span>
                <span class="subtle-meta-pill">${escapeHtml(m.handoff.from_source)}</span>
                <span>→</span>
                <span class="subtle-meta-pill">${escapeHtml(m.handoff.to_model_name)} (${escapeHtml(
                  m.handoff.to_effort
                )})</span>
              </span>
              <span class="subtle-meta-pill" style="color:var(--status-ok);">
                ${m.handoff.raw_tokens} → ${m.handoff.capsule_tokens} token (%${m.handoff.saved_tokens_pct.toFixed(
                  0
                )} tasarruf)
              </span>
            </div>
            ${
              m.handoff.touched_files?.length
                ? `<div style="font-size:11.5px;color:var(--text-muted);font-family:var(--font-mono);">Aktarılan dosyalar: ${escapeHtml(
                    m.handoff.touched_files.join(", ")
                  )}</div>`
                : ""
            }
          </div>`
        : "";

      const diffHtml = m.code_diff
        ? `
          <div class="diff-card">
            <div class="diff-header">
              <span>${escapeHtml(m.code_diff.file_path)}</span>
              <span><strong style="color:var(--diff-add-fg)">+${m.code_diff.additions}</strong> <strong style="color:var(--diff-del-fg)">-${m.code_diff.deletions}</strong></span>
            </div>
            <div class="diff-body">
              ${m.code_diff.lines
                .map((ln) => {
                  const cls = ln.startsWith("+")
                    ? "is-add"
                    : ln.startsWith("-")
                    ? "is-del"
                    : "";
                  return `<div class="diff-line ${cls}">${escapeHtml(ln)}</div>`;
                })
                .join("")}
            </div>
          </div>`
        : "";

      const approvalHtml =
        m.needs_approval && state.sessionState === "WAITING_APPROVAL"
          ? `
          <div class="inline-approval-card">
            <div style="font-size:13px;">
              <strong>Onay Bekleniyor</strong> · <span style="color:var(--text-secondary);">Doğrulama geçti, <code>git push</code> adımı için onay verin.</span>
            </div>
            <div style="display:flex;gap:8px;">
              <button type="button" class="selector-pill" data-approve-inline="1" style="background:var(--btn-solid-bg);color:var(--btn-solid-fg);border:none;">Onayla</button>
              <button type="button" class="selector-pill" data-reject-inline="1">Geri Al</button>
            </div>
          </div>`
          : "";

      return `
        <div class="msg-ai-wrap">
          <div class="ai-meta-row">
            <span class="ai-provider-chip" title="${escapeHtml(m.selection_reason || "")}">
              ${brand.svg}
              <span>${escapeHtml(brand.company)} · ${escapeHtml(m.model_name || "")}</span>
            </span>
            ${
              m.effort
                ? `<span class="subtle-meta-pill">Effort: ${escapeHtml(m.effort)}</span>`
                : ""
            }
            ${
              m.saved_tokens_pct
                ? `<span class="subtle-meta-pill">%${m.saved_tokens_pct.toFixed(0)} token tasarrufu</span>`
                : ""
            }
          </div>
          ${handoffHtml}
          <div class="ai-prose">${formattedText}</div>
          ${diffHtml}
          ${approvalHtml}
        </div>`;
    })
    .join("");

  col.querySelectorAll("[data-approve-inline]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!state.activeSessionId) return;
      await fetch(`/api/v1/sessions/${state.activeSessionId}/events`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          type: "approve_action",
          approver: "M. Y.",
          origin: "desktop_studio",
        }),
      });
      await openThread(state.activeThreadId);
    });
  });

  col.querySelectorAll("[data-reject-inline]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!state.activeSessionId) return;
      await fetch(`/api/v1/sessions/${state.activeSessionId}/events`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          type: "reject_action",
          reason: "İptal edildi",
          origin: "desktop_studio",
        }),
      });
      await openThread(state.activeThreadId);
    });
  });

  const scroller = document.getElementById("chat-scroller");
  if (scroller) scroller.scrollTop = scroller.scrollHeight;
}

/* ---------- Live Background Route + Effort + Devsly Skill Auto-Discovery ---------- */
let previewTimer = null;
function scheduleLivePreview() {
  if (previewTimer) clearTimeout(previewTimer);
  previewTimer = setTimeout(updateLivePreview, 140);
}

async function updateLivePreview() {
  const input = document.getElementById("composer-input");
  const prompt = input?.value.trim() || "Standart kodlama görevi";

  const body = {
    prompt,
    model_override: state.modelOverride === "auto" ? null : state.modelOverride,
    effort_override: state.effortOverride === "auto" ? null : state.effortOverride,
  };

  try {
    const res = await fetch("/api/v1/route/preview", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!res.ok) return;
    const data = await res.json();
    state.livePreviewRouting = data.routing;
    state.recommendedSkills = input?.value.trim()
      ? data.skills?.recommended || []
      : [];

    renderComposerPills();
    renderBackgroundSkillSuggestions();
    renderMiniRail();
  } catch (_) {}
}

function renderComposerPills() {
  const r = state.livePreviewRouting;
  const modelIconEl = document.getElementById("model-pill-icon");
  const modelLabelEl = document.getElementById("model-pill-label");
  const effortLabelEl = document.getElementById("effort-pill-label");

  if (r && modelIconEl && modelLabelEl) {
    const b = providerBrand(r.selected_model_name);
    modelIconEl.innerHTML = b.svg;
    modelLabelEl.textContent =
      state.modelOverride === "auto"
        ? `Auto · ${b.company}`
        : r.selected_model_name;
  }

  if (effortLabelEl) {
    const eff = r?.selected_effort
      ? r.selected_effort.charAt(0).toUpperCase() + r.selected_effort.slice(1)
      : "Medium";
    effortLabelEl.textContent =
      state.effortOverride === "auto" ? `Effort: Auto · ${eff}` : `Effort: ${eff}`;
  }
}

function renderBackgroundSkillSuggestions() {
  const bar = document.getElementById("skill-suggest-bar");
  const chips = document.getElementById("skill-suggest-chips");
  if (!bar || !chips) return;

  if (!state.recommendedSkills || state.recommendedSkills.length === 0) {
    bar.classList.remove("is-visible");
    return;
  }

  bar.classList.add("is-visible");
  chips.innerHTML = state.recommendedSkills
    .map((s) => {
      const attached = state.attachedSkills.has(s.mcp_tool_name);
      return `
        <button type="button" class="skill-attach-btn ${
          attached ? "is-attached" : ""
        }" data-skill-name="${escapeHtml(s.mcp_tool_name)}">
          ${attached ? "✓ " : "+ "}devsly::${escapeHtml(s.mcp_tool_name)}
        </button>`;
    })
    .join("");

  chips.querySelectorAll("[data-skill-name]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const name = btn.getAttribute("data-skill-name");
      if (state.attachedSkills.has(name)) state.attachedSkills.delete(name);
      else state.attachedSkills.add(name);
      renderBackgroundSkillSuggestions();
    });
  });
}

/* ---------- Send Message ---------- */
async function sendPrompt() {
  if (state.isSending) return;
  const input = document.getElementById("composer-input");
  const prompt = input?.value.trim();
  if (!prompt) return;

  state.isSending = true;
  document.getElementById("header-stage-dot")?.classList.add("is-busy");
  document.getElementById("rail-agent-pulse")?.classList.add("is-busy");
  if (previewTimer) {
    clearTimeout(previewTimer);
    previewTimer = null;
  }

  try {
    if (!state.activeThreadId) {
      await createNewThread(state.activeFolder);
    }

    const pickedSkills =
      state.attachedSkills.size > 0 ? Array.from(state.attachedSkills) : null;

    input.value = "";
    updateSessionPill("EXECUTING");

    state.messages = [...state.messages, { role: "user", content: prompt }];
    renderMessages();

    const payload = {
      prompt,
      model_override: state.modelOverride === "auto" ? null : state.modelOverride,
      effort_override: state.effortOverride === "auto" ? null : state.effortOverride,
      attached_skills: pickedSkills,
    };
    state.attachedSkills.clear();
    state.recommendedSkills = [];
    renderBackgroundSkillSuggestions();

    const res = await fetch(
      `/api/v1/threads/${encodeURIComponent(state.activeThreadId)}/messages`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      }
    );

    if (res.ok) {
      const data = await res.json();
      applyThreadPayload(data);
      await loadThreads(false);
    } else {
      await openThread(state.activeThreadId);
    }
  } catch (_) {
    updateSessionPill("IDLE");
  } finally {
    document.getElementById("header-stage-dot")?.classList.remove("is-busy");
    document.getElementById("rail-agent-pulse")?.classList.remove("is-busy");
    state.isSending = false;
    updateLivePreview();
  }
}

/* ---------- Right Drawer: Tasks & Workflow ---------- */
function renderTasksDrawer() {
  const listEl = document.getElementById("tasks-list-container");
  const progText = document.getElementById("tasks-progress-text");
  const progFill = document.getElementById("tasks-progress-fill");
  if (!listEl) return;

  const total = state.tasks.length;
  const doneCount = state.tasks.filter((t) => t.status === "completed").length;
  if (progText) progText.textContent = `${doneCount} / ${total}`;
  if (progFill) {
    progFill.style.width = total === 0 ? "0%" : `${(doneCount / total) * 100}%`;
  }

  if (total === 0) {
    listEl.innerHTML =
      '<div style="font-size:12.5px;color:var(--text-muted);padding:8px 2px;">Bu sohbette henüz görev adımı yok. Bir görev gönderin veya aşağıdan ekleyin.</div>';
  } else {
    listEl.innerHTML = state.tasks
      .map((t) => {
        const isDone = t.status === "completed";
        const brand = providerBrand(t.model_name);
        return `
          <div class="task-row ${isDone ? "is-done" : ""}" data-task-toggle="${escapeHtml(
          t.task_id
        )}" data-cur-status="${escapeHtml(t.status)}">
            <span class="task-ring">${isDone ? "✓" : ""}</span>
            <div style="min-width:0;flex:1;">
              <div class="task-title">${escapeHtml(t.title)}</div>
              <div class="task-submeta">
                ${brand.svg}
                <span>${escapeHtml(brand.company)}</span>
                <span>·</span>
                <span>Effort: ${escapeHtml(t.effort)}</span>
              </div>
            </div>
          </div>`;
      })
      .join("");

    listEl.querySelectorAll("[data-task-toggle]").forEach((row) => {
      row.addEventListener("click", async () => {
        const tid = row.getAttribute("data-task-toggle");
        const cur = row.getAttribute("data-cur-status");
        const next = cur === "completed" ? "pending" : "completed";
        await fetch(`/api/v1/tasks/${tid}`, {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ status: next }),
        });
        const found = state.tasks.find((x) => x.task_id === tid);
        if (found) found.status = next;
        renderTasksDrawer();
      });
    });
  }

  const qSec = document.getElementById("queue-section");
  const qBox = document.getElementById("queue-items-box");
  if (qSec && qBox) {
    if (state.pendingQueue.length === 0) {
      qSec.style.display = "none";
    } else {
      qSec.style.display = "block";
      qBox.innerHTML = state.pendingQueue
        .map(
          (q) =>
            `<div class="task-row"><span class="subtle-meta-pill">#${q.seq_no}</span><span class="task-title">${escapeHtml(
              q.prompt
            )}</span></div>`
        )
        .join("");
    }
  }
}

async function loadWorkflowDrawer() {
  const res = await fetch("/api/v1/workflows/default");
  if (!res.ok) return;
  state.workflowData = await res.json();
  const container = document.getElementById("workflow-steps-container");
  const steps = state.workflowData?.compiled?.topological_steps || [];
  if (!container) return;

  container.innerHTML = steps
    .map((st, idx) => {
      const b = providerBrand(st.routing.selected_model_name);
      const eff = st.routing.selected_effort
        ? st.routing.selected_effort.charAt(0).toUpperCase() +
          st.routing.selected_effort.slice(1)
        : "High";
      const cleanModelName = st.routing.selected_model_name.replace(
        " (Ollama Local)",
        " Local"
      );
      return `
        <div class="wf-step-card">
          <div style="display:flex;justify-content:space-between;align-items:center;">
            <strong style="font-size:12.5px;">0${st.order_index} · ${escapeHtml(st.node.title)}</strong>
          </div>
          <div style="display:flex;align-items:center;gap:6px;font-size:11.5px;color:var(--text-secondary);">
            ${b.svg}
            <span>${escapeHtml(cleanModelName)}</span>
            <span>·</span>
            <span>Effort: ${eff}</span>
          </div>
        </div>
        ${idx < steps.length - 1 ? '<div class="wf-connector"></div>' : ""}`;
    })
    .join("");
}

/* ---------- WebSocket Live Sync ---------- */
function connectWebSocket() {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}/ws/client`);
  state.ws = ws;

  ws.addEventListener("open", () => {
    if (state.activeSessionId) {
      subscribeWebSocketSession(state.activeSessionId);
    }
  });

  ws.addEventListener("message", (ev) => {
    try {
      const msg = JSON.parse(ev.data);
      if (msg.event === "state_transitioned" || msg.event === "session_snapshot") {
        updateSessionPill(msg.state);
      }
    } catch (_) {}
  });

  ws.addEventListener("close", () => {
    setTimeout(connectWebSocket, 2000);
  });
}

function subscribeWebSocketSession(sessionId) {
  if (state.ws && state.ws.readyState === WebSocket.OPEN) {
    state.ws.send(
      JSON.stringify({
        op: "subscribe",
        session_id: sessionId,
        origin: "desktop_studio",
      })
    );
  }
}

function updateSessionPill(st) {
  state.sessionState = st;
  const dot = document.getElementById("session-live-dot");
  const label = document.getElementById("session-live-label");
  if (!dot || !label) return;

  const map = {
    IDLE: ["var(--status-ok)", "Hazır"],
    PLANNING: ["var(--status-warn)", "Planlanıyor"],
    EXECUTING: ["var(--status-warn)", "Yürütülüyor"],
    VERIFYING: ["var(--status-warn)", "Doğrulanıyor"],
    WAITING_APPROVAL: ["var(--status-warn)", "Onay Bekliyor"],
    COMPLETED: ["var(--status-ok)", "Doğrulandı"],
    FAILED: ["var(--status-err)", "Durduruldu"],
    ROLLED_BACK: ["var(--text-muted)", "Geri Alındı"],
  };
  const [col, txt] = map[st] || ["var(--status-ok)", "Hazır"];
  dot.style.backgroundColor = col;
  label.textContent = txt;
}

/* ---------- Utilities & Event Bindings ---------- */
function formatMarkdownLite(str) {
  return escapeHtml(str)
    .replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>")
    .replace(
      /`([^`]+)`/g,
      '<code style="font-family:var(--font-mono);font-size:12.5px;padding:1px 5px;border-radius:5px;background:var(--bg-elevated);">$1</code>'
    )
    .replace(/\n\n/g, "<br/><br/>");
}

function escapeHtml(str) {
  return String(str || "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function bindEvents() {
  const ideRoot = document.getElementById("ide-root");
  const modal = document.getElementById("brain-modal-backdrop");

  const openModal = (tab) => {
    modal.classList.add("is-open");
    document.querySelectorAll("[data-mtab]").forEach((b) => {
      b.classList.toggle("is-active", b.getAttribute("data-mtab") === tab);
    });
    document.getElementById("modal-pane-companies").style.display =
      tab === "companies" ? "flex" : "none";
    document.getElementById("modal-pane-bench").style.display =
      tab === "bench" ? "flex" : "none";
  };

  // Top Icon & Mini-Rail: Full-Screen Immersive Stage Toggle
  document.getElementById("immersive-stage-btn").addEventListener("click", () => {
    toggleImmersiveStage();
  });
  document.getElementById("rail-live-stage-btn").addEventListener("click", () => {
    toggleImmersiveStage(true);
  });
  document.getElementById("stage-exit-btn").addEventListener("click", () => {
    toggleImmersiveStage(false);
  });
  document.getElementById("stage-sim-workflow-btn").addEventListener("click", () => {
    playStageWorkflowSequence("tgt-claude");
  });
  document.getElementById("stage-sim-handoff-btn").addEventListener("click", () => {
    playStageHandoffSequence("src-claude", "tgt-gemini");
  });

  // Left Sidebar <-> 56px Mini-Rail toggles
  document.getElementById("toggle-left-btn").addEventListener("click", () => {
    if (state.stageTakeover) {
      toggleImmersiveStage(false);
      return;
    }
    applyLeftRailState(!state.leftCollapsed);
  });
  document.getElementById("sidebar-collapse-btn").addEventListener("click", () => {
    applyLeftRailState(true);
  });
  document.getElementById("rail-expand-btn").addEventListener("click", () => {
    applyLeftRailState(false);
  });
  document.getElementById("rail-new-chat-btn").addEventListener("click", () => {
    createNewThread(state.activeFolder);
  });

  document.getElementById("rail-folders-stack").addEventListener("click", async (ev) => {
    const btn = ev.target.closest("[data-rail-folder]");
    if (!btn) return;
    const folder = btn.getAttribute("data-rail-folder");
    state.activeFolder = folder;
    const firstInFolder = state.threads.find((t) => t.folder === folder);
    if (firstInFolder) {
      await openThread(firstInFolder.thread_id);
    } else {
      await createNewThread(folder);
    }
  });

  document.getElementById("rail-providers-stack").addEventListener("click", (ev) => {
    if (ev.target.closest("[data-rail-open-companies]")) {
      openModal("companies");
    }
  });

  document.getElementById("toggle-right-btn").addEventListener("click", () => {
    if (state.stageTakeover) toggleImmersiveStage(false);
    ideRoot.classList.toggle("right-collapsed");
  });

  window.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape" && state.stageTakeover) {
      toggleImmersiveStage(false);
      return;
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "b") {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      applyLeftRailState(!state.leftCollapsed);
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "j") {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      ideRoot.classList.toggle("right-collapsed");
    }
  });

  document.getElementById("theme-switch-btn").addEventListener("click", () => {
    applyTheme(state.theme === "dark" ? "light" : "dark");
  });

  document.getElementById("new-chat-btn").addEventListener("click", () => {
    createNewThread(state.activeFolder);
  });

  document.getElementById("new-folder-btn").addEventListener("click", async () => {
    const name = window.prompt("Yeni proje klasörü adı:", "yeni-proje");
    if (!name || !name.trim()) return;
    const clean = name.trim();
    if (!state.customFolders.includes(clean)) {
      state.customFolders.unshift(clean);
      localStorage.setItem("mirk-folders", JSON.stringify(state.customFolders));
    }
    await createNewThread(clean);
  });

  // Auto-Scan Local OS Agent Histories (~/.claude/projects, ~/.codex/sessions, Cursor state.vscdb, etc.)
  document.getElementById("sync-external-btn").addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    btn.textContent = "Taranıyor...";
    const res = await fetch("/api/v1/external-sessions/scan", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({}),
    });
    if (res.ok) {
      const data = await res.json();
      await loadThreads(false);
      if (data.imported_count > 0 && data.threads?.length) {
        const synced =
          data.threads.find((t) => t.thread_id === "th-ag-sync-live") || data.threads[0];
        await openThread(synced.thread_id);
      }
      btn.textContent = `✓ ${data.imported_count} yeni`;
      setTimeout(() => {
        btn.textContent = "↻ Eşitle";
      }, 1800);
    } else {
      btn.textContent = "↻ Eşitle";
    }
  });

  // Upload .jsonl / .json Chat Transcript Export directly from disk
  const uploadInput = document.getElementById("upload-transcript-input");
  document.getElementById("upload-transcript-btn").addEventListener("click", () => {
    uploadInput?.click();
  });
  uploadInput?.addEventListener("change", async (ev) => {
    const file = ev.target.files?.[0];
    if (!file) return;
    const content = await file.text();
    const res = await fetch("/api/v1/external-sessions/import-raw", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        filename: file.name,
        content,
        folder: state.activeFolder,
      }),
    });
    uploadInput.value = "";
    if (res.ok) {
      const data = await res.json();
      await loadThreads(false);
      if (data.thread_id) await openThread(data.thread_id);
    }
  });

  document.getElementById("cli-resume-pill").addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    const cmd = btn.getAttribute("data-copy-cmd");
    if (!cmd) return;
    try {
      await navigator.clipboard.writeText(cmd);
    } catch (_) {}
    const orig = btn.textContent;
    btn.textContent = "Kopyalandı ✓";
    setTimeout(() => {
      btn.textContent = orig;
    }, 1500);
  });

  document.getElementById("folder-tree-container").addEventListener("click", async (ev) => {
    const delBtn = ev.target.closest("[data-del-thread]");
    if (delBtn) {
      ev.stopPropagation();
      const id = delBtn.getAttribute("data-del-thread");
      await fetch(`/api/v1/threads/${id}`, { method: "DELETE" });
      if (state.activeThreadId === id) state.activeThreadId = null;
      await loadThreads(true);
      return;
    }

    const newInFolderBtn = ev.target.closest("[data-new-in-folder]");
    if (newInFolderBtn) {
      ev.stopPropagation();
      await createNewThread(newInFolderBtn.getAttribute("data-new-in-folder"));
      return;
    }

    const openTarget = ev.target.closest("[data-open-thread], [data-thread-id]");
    if (openTarget) {
      const tid =
        openTarget.getAttribute("data-open-thread") ||
        openTarget.getAttribute("data-thread-id");
      await openThread(tid);
      return;
    }

    const folderHdr = ev.target.closest("[data-toggle-folder]");
    if (folderHdr) {
      const f = folderHdr.getAttribute("data-toggle-folder");
      state.activeFolder = f;
      if (state.collapsedFolders.has(f)) state.collapsedFolders.delete(f);
      else state.collapsedFolders.add(f);
      renderFolderTree();
    }
  });

  document.getElementById("thread-search-input").addEventListener("input", (ev) => {
    state.searchQuery = ev.target.value;
    renderFolderTree();
  });

  const composer = document.getElementById("composer-input");
  composer.addEventListener("input", scheduleLivePreview);
  composer.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && !ev.shiftKey) {
      ev.preventDefault();
      sendPrompt();
    }
  });

  document.getElementById("send-message-btn").addEventListener("click", sendPrompt);

  const modelPop = document.getElementById("model-popover");
  const effortPop = document.getElementById("effort-popover");
  const handoffPop = document.getElementById("handoff-popover");

  document.getElementById("model-pill-btn").addEventListener("click", (ev) => {
    ev.stopPropagation();
    effortPop.classList.remove("is-open");
    handoffPop.classList.remove("is-open");
    modelPop.classList.toggle("is-open");
  });

  document.getElementById("effort-pill-btn").addEventListener("click", (ev) => {
    ev.stopPropagation();
    modelPop.classList.remove("is-open");
    handoffPop.classList.remove("is-open");
    effortPop.classList.toggle("is-open");
  });

  document.getElementById("handoff-btn").addEventListener("click", (ev) => {
    ev.stopPropagation();
    modelPop.classList.remove("is-open");
    effortPop.classList.remove("is-open");
    handoffPop.classList.toggle("is-open");
  });

  effortPop.querySelectorAll("[data-effort]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.effortOverride = btn.getAttribute("data-effort");
      effortPop.classList.remove("is-open");
      updateLivePreview();
    });
  });

  window.addEventListener("click", () => {
    modelPop.classList.remove("is-open");
    effortPop.classList.remove("is-open");
    handoffPop.classList.remove("is-open");
  });

  document.querySelectorAll("[data-dtab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.getAttribute("data-dtab");
      document
        .querySelectorAll("[data-dtab]")
        .forEach((b) => b.classList.toggle("is-active", b === btn));
      document.getElementById("drawer-pane-tasks").style.display =
        target === "tasks" ? "flex" : "none";
      document.getElementById("drawer-pane-workflow").style.display =
        target === "workflow" ? "flex" : "none";
    });
  });

  document.getElementById("add-task-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const inp = document.getElementById("new-task-input");
    const title = inp.value.trim();
    if (!title || !state.activeThreadId) return;
    inp.value = "";
    const res = await fetch(`/api/v1/threads/${state.activeThreadId}/tasks`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        title,
        model_name: state.livePreviewRouting?.selected_model_name || "Claude Sonnet 5.5",
        effort: state.livePreviewRouting?.selected_effort || "Medium",
      }),
    });
    if (res.ok) {
      const data = await res.json();
      state.tasks = data.tasks || [];
      renderTasksDrawer();
    }
  });

  document.getElementById("run-folder-workflow-btn").addEventListener("click", async () => {
    document.getElementById("composer-input").value =
      `${state.activeFolder} projesinde uçtan uca indeks tarama, kod refactor, Devsly denetimi ve test doğrulama iş akışını çalıştır`;
    await sendPrompt();
    document.getElementById("drawer-tab-tasks").click();
  });

  document.getElementById("open-connections-btn").addEventListener("click", () => openModal("companies"));
  document.getElementById("brain-modal-btn").addEventListener("click", () => openModal("bench"));
  document.getElementById("close-modal-btn").addEventListener("click", () => modal.classList.remove("is-open"));
  modal.addEventListener("click", (ev) => {
    if (ev.target === modal) modal.classList.remove("is-open");
  });

  document.querySelectorAll("[data-mtab]").forEach((btn) => {
    btn.addEventListener("click", () => openModal(btn.getAttribute("data-mtab")));
  });

  document.getElementById("sync-bench-modal-btn").addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    btn.textContent = "Senkronize ediliyor...";
    await fetch("/api/v1/models/sync", { method: "POST" });
    await loadConnections();
    btn.textContent = "Güncellendi ✓";
    setTimeout(() => {
      btn.textContent = "Canlı Veriyi Güncelle";
    }, 1800);
  });

  document.getElementById("devsly-oauth-btn").addEventListener("click", async () => {
    const res = await fetch("/api/v1/devsly/oauth-pkce");
    if (!res.ok) return;
    const pkce = await res.json();
    window.open(pkce.authorization_url, "_blank", "noopener");
  });

  document.getElementById("voice-mic-btn").addEventListener("click", () => {
    const SpeechRec = window.SpeechRecognition || window.webkitSpeechRecognition;
    if (!SpeechRec) {
      composer.value = "devsly.io için sayfa tasarımını ve HTTP güvenlik başlıklarını denetle";
      updateLivePreview();
      return;
    }
    const rec = new SpeechRec();
    rec.lang = "tr-TR";
    rec.onresult = (e) => {
      composer.value = e.results[0][0].transcript;
      updateLivePreview();
    };
    rec.start();
  });
}

applyTheme(state.theme);
applyLeftRailState(state.leftCollapsed);
mountSpatialStageNodes();
runBootCurtain();
bindEvents();
connectWebSocket();
await loadConnections();
await loadThreads(true);
await loadWorkflowDrawer();
await updateLivePreview();
