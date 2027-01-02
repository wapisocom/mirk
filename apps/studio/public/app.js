// First of all: the window loads the page again when it does not hear that this script runs.
sendDesktopIpc("win:ready");
// In a browser start.js does the same.
window.__MIRK_RUNS_SINCE__ = performance.now();

/** What the person calls the computer with Mirk. Who came through its page on the internet sits elsewhere. */
const HERE_NAME = window.MIRK_WEB ? "your server" : "this computer";

// Clean up legacy sample folder cache from earlier versions
localStorage.removeItem("mirk-folders");

const state = {
  theme: localStorage.getItem("mirk-ide-theme") || "dark",
  leftCollapsed: localStorage.getItem("mirk-rail-collapsed") === "1",
  stageTakeover: false,
  folders: [],
  threads: [],
  activeThread: null,
  activeThreadId: null,
  activeFolder: null,
  collapsedFolders: new Set(JSON.parse(localStorage.getItem("mirk-collapsed-projects") || "[]")),
  messages: [],
  /** What stood in the chat before the person edited a message: { id, at, messages, set_aside_at }. `at` is the
      message that stands there now. */
  versions: [],
  tasks: [],
  /** The task list the agent keeps for itself: { steps, model_name }. */
  plan: null,
  pendingQueue: [],
  sessionState: "IDLE",
  activeSessionId: null,
  providers: [],
  activeModels: [],
  /** slug -> { enabled, available } from the store (discovered provider models) */
  modelState: {},
  modelSearch: "",
  moreModelsOpen: {},
  popoverKeyOpen: {},
  pendingApiKeyModelId: null,
  benchSearch: "",
  benchlmCatalog: [],
  /** What the chats of other computers can choose from: host -> { models, fresh, problem }. */
  modelsThere: new Map(),
  /** The model chosen for the open chat, "auto" for none. Each computer has a choice of its own. */
  get modelOverride() {
    return pinnedModel(openComputer());
  },
  /** The computers connected through ssh; `list` is null until the first answer. */
  computers: { list: null, suggestions: [], problem: "" },
  effortOverride: localStorage.getItem("mirk-effort-override") || "auto",
  arbiterMode: localStorage.getItem("mirk-arbiter-mode") || "auto",
  tokenSaver: localStorage.getItem("mirk-token-saver") || "on",
  /** What the open chat used: `{ thread_id, total, context, messages }`. */
  chatTokens: null,
  autoFinish: localStorage.getItem("mirk-auto-finish") !== "0",
  permissionMode: localStorage.getItem("mirk-permission-mode") || "auto_edit",
  livePreviewRouting: null,
  livePreviewDecomposition: null,
  livePreviewTaskProfile: null,
  livePreviewArbiterWillRun: false,
  liveStagePhase: null,
  liveStageDetail: null,
  liveStageModel: null,
  /** The provider that reported last, and when the shown turn began (0: before this chat was opened). */
  liveStageSource: null,
  turnBeganAt: 0,
  liveStreamDraft: null,
  recommendedSkills: [],
  attachedSkills: new Set(),
  attachedSkillMeta: new Map(),
  /** Whether the message in the box only asks for a plan, once the person has chosen it. */
  planFirst: undefined,
  /** False when no model that can answer now can make a plan. */
  canPlan: true,
  workflowData: null,
  ws: null,
  searchQuery: "",
  threadsTotal: 0,
  /** Chats that live in a cloud service; the rest are on this computer. */
  cloudTotal: 0,
  /** Chats of the Remote tab: cloud chats, and sessions that were opened as remote. */
  remoteTotal: 0,
  /** Chats that the person put away, here or in the app they are from. */
  archivedTotal: 0,
  /** "local" or "remote": the sidebar tab. */
  historyTab: (() => {
    try {
      return localStorage.getItem("mirk.historyTab") === "remote" ? "remote" : "local";
    } catch (_) {
      return "local";
    }
  })(),
  isBooting: true,
  lastAutoSyncAt: 0,
  /* Requests under way per chat ("" = a chat that is still being created) */
  inFlight: new Map(),
  /** Whether a message of the OPEN chat is on its way; other chats keep their own state. */
  get isSending() {
    return (this.inFlight.get(this.activeThreadId || "") || 0) > 0;
  },
  /** Sessions in which Mirk answers right now, as the daemon tells. */
  workingSessions: new Set(),
  pausedPin: null,
  usage: [],
  modelStatus: {},
  usageFetchedAt: 0,
};

/* ---------- Clean Vector Marks for Companies ---------- */
function providerBrand(key = "") {
  const s = String(key).toLowerCase();
  if (
    s.includes("morse") ||
    s.includes("deepseek") ||
    s.includes("kimi") ||
    s.includes("moonshot") ||
    s.includes("glm") ||
    s.includes("minimax") ||
    s.includes("abliterat")
  ) {
    return {
      company: "Morse",
      shortTag: "Morse",
      color: "#F59E0B",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none"><circle cx="5.5" cy="12" r="2.3" fill="#F59E0B"/><rect x="10.2" y="9.9" width="9.8" height="4.2" rx="2.1" fill="#F59E0B"/><path d="M5.5 6.2C9.4 4.3 14.6 4.3 18.5 6.2M5.5 17.8C9.4 19.7 14.6 19.7 18.5 17.8" stroke="#F59E0B" stroke-width="1.6" stroke-linecap="round" opacity="0.72"/></svg>`,
    };
  }
  if (s.includes("antigravity") || s.startsWith("agy")) {
    return {
      company: "Antigravity",
      shortTag: "AGY",
      color: "#60A5FA",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#60A5FA" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 21 12 12 22 3 12 12 2"/><circle cx="12" cy="12" r="2.5" fill="#60A5FA" stroke="none"/></svg>`,
    };
  }
  if (s.includes("claude") || s.includes("anthropic")) {
    return {
      company: "Claude",
      shortTag: "Claude",
      color: "#D97757",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none"><path d="M12 2.5L13.9 9.2L20.2 6.2L15.6 11.4L21.5 14.5L14.7 14.9L16.3 21.5L12 16.3L7.7 21.5L9.3 14.9L2.5 14.5L8.4 11.4L3.8 6.2L10.1 9.2L12 2.5Z" fill="#D97757"/></svg>`,
    };
  }
  if (s.includes("openai") || s.includes("codex") || s.includes("gpt") || s.includes("cursor")) {
    return {
      company: "OpenAI",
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
  if (s.includes("ollama") || s.includes("local") || s.includes("qwen") || s.includes("llama")) {
    return {
      company: "Ollama",
      shortTag: "Ollama",
      color: "#34D399",
      svg: `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#34D399" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="5" width="14" height="14" rx="3"/><rect x="9" y="9" width="6" height="6" rx="1"/><path d="M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3"/></svg>`,
    };
  }
  return {
    company: "Mirk",
    shortTag: "Mirk",
    color: "#F4F4F6",
    svg: `<svg width="15" height="15" viewBox="0 0 48 48" fill="none"><path d="M10 37V12L24 26L19 31L15.5 27.5V37H10Z" fill="var(--logo-primary)"/><path d="M24 26L38 12V37H32.5V25L24 33.5V26Z" fill="var(--logo-secondary)"/><path d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z" fill="var(--logo-primary)"/></svg>`,
  };
}

function sourceAgentMeta(source = "mirk") {
  switch (source) {
    case "claude_code":
      return { label: "Claude Code", badge: "Claude", brand: providerBrand("claude") };
    case "claude_app":
      return { label: "Claude Desktop", badge: "Claude", brand: providerBrand("claude") };
    case "antigravity":
      return { label: "Antigravity", badge: "AGY", brand: providerBrand("antigravity") };
    case "codex_cli":
      return { label: "Codex", badge: "Codex", brand: providerBrand("openai") };
    case "gemini_cli":
      return { label: "Gemini CLI", badge: "Gemini", brand: providerBrand("gemini") };
    case "cursor_ide":
      return { label: "Cursor", badge: "Cursor", brand: providerBrand("cursor") };
    case "ollama_app":
      return { label: "Ollama", badge: "Ollama", brand: providerBrand("ollama") };
    case "morse_api":
      return { label: "Morse", badge: "Morse", brand: providerBrand("morse") };
    case "codex_cloud":
      return { label: "Codex Cloud", badge: "Codex", brand: providerBrand("openai") };
    case "antigravity_cloud":
      return { label: "Antigravity Cloud", badge: "AGY", brand: providerBrand("antigravity") };
    case "claude_cloud":
      return { label: "Claude Cloud", badge: "Claude", brand: providerBrand("claude") };
    case "claude_remote":
      return { label: "Claude Remote", badge: "Claude", brand: providerBrand("claude") };
    case "jules_cloud":
      return { label: "Jules", badge: "Jules", brand: providerBrand("gemini") };
    default:
      return { label: "Mirk", badge: "Mirk", brand: providerBrand("mirk") };
  }
}

/* ---------- Requests to the service ---------- */
/** When a request is sent again after its connection broke, and when a second one goes beside it. */
const REPEAT_AFTER_MS = [250, 1000];
/** How it goes on when that did not help while another request hangs, which may never end. */
const BESIDE_ONE_THAT_HANGS_MS = [2500, 5000, 10000];
const SECOND_AFTER_MS = 2500;
const THIRD_AFTER_MS = 15000;
/** The same for what can take long: later than nearly all of these answers. */
const SECOND_AFTER_LONG_MS = 90000;
/** When nobody waits any longer, and a change is not sent again any more. */
const ENDS_AFTER_MS = 60000;
/** The same for what can take long. The service knows the id of a change somewhat longer. */
const STOPS_ASKING_AFTER_MS = 600000;

const newRequestId = () =>
  Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");

/**
 * `fetch` for the service; the whole answer is here when it returns. A connection can break or hang also
 * inside one computer, so what gets no answer is asked again. Any HTTP status is an answer. A change has an
 * `id`, and the service makes it only once however often it is asked for.
 * `patient`: this can take long for a good reason, so the second request comes much later. `onlyReads`: a POST
 * that changes nothing, and can take long too. It has no id, because the service finishes what has one, also
 * for nobody.
 * `endsWithPage`: a change that the service has to drop when the page gives it up. So it has no id either, and
 * is asked for only once.
 */
function api(path, options = {}, { patient = false, onlyReads = false, endsWithPage = false, id = newRequestId() } = {}) {
  const isChange = (options.method || "GET") !== "GET" && !onlyReads && !endsWithPage;
  const headers = { ...options.headers, ...(isChange && { "X-Mirk-Request": id }) };
  const { signal } = options;
  const waits = endsWithPage ? [] : [...REPEAT_AFTER_MS];
  const more = [...BESIDE_ONE_THAT_HANGS_MS];
  const isLate = () => isChange && Date.now() - began > (patient ? STOPS_ASKING_AFTER_MS : ENDS_AFTER_MS);
  const timers = [];
  const rest = new AbortController();
  const began = Date.now();
  // Attempts that run or wait for their repeat.
  let open = 0;
  return new Promise((resolve, reject) => {
    const end = (settle, value) => {
      timers.forEach((timer) => clearTimeout(timer));
      rest.abort();
      settle(value);
    };
    const giveUp = (err) => end(reject, Object.assign(err, { isUnreached: true }));
    const ask = async () => {
      // The computer can have slept meanwhile.
      if (open && isLate()) return;
      open += 1;
      for (;;) {
        try {
          // Without `no-store` a browser lets the second of two equal requests wait for the first one.
          const res = await fetch(path, { ...options, headers, cache: "no-store", signal: rest.signal });
          const body = await res.arrayBuffer();
          const { status, statusText } = res;
          end(resolve, new Response([204, 205, 304].includes(status) ? null : body, { status, statusText, headers: res.headers }));
          return;
        } catch (err) {
          if (rest.signal.aborted) return;
          const pause = waits.length || open === 1 ? waits.shift() : more.shift();
          if (pause === undefined || isLate()) return giveUp(err);
          await new Promise((done) => timers.push(setTimeout(done, pause)));
        }
      }
    };
    if (signal?.aborted) return end(reject, signal.reason);
    signal?.addEventListener("abort", () => end(reject, signal.reason), { signal: rest.signal });
    ask();
    // A request that hangs would otherwise keep whoever waits for it for ever.
    if (endsWithPage) return;
    timers.push(setTimeout(ask, patient || onlyReads ? SECOND_AFTER_LONG_MS : SECOND_AFTER_MS));
    if (patient || onlyReads) return;
    timers.push(setTimeout(ask, THIRD_AFTER_MS));
    timers.push(setTimeout(() => giveUp(new Error("No answer")), ENDS_AFTER_MS));
  });
}

/* ---------- Frameless Desktop Window Controls & Drag/Resize IPC ---------- */
function sendDesktopIpc(cmd) {
  try {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(cmd);
    }
  } catch (_) {}
}

/** An answer is there, or a chat asks something: the button in the taskbar lights up. */
function askAttention() {
  if (!isInFront()) sendDesktopIpc("win:attention");
}

/** Windows shows what happened in a chat while the person is in another window. A click opens it. */
function tellNews(thread, text) {
  if (!thread || isInFront()) return;
  const news = { chat: thread.thread_id, title: stageClip(thread.title || "Chat", 80), text };
  sendDesktopIpc(`win:news:${JSON.stringify(news)}`);
}
window.__mirkOpenChat = (threadId) => void openThread(threadId);

const ZOOM_STEPS = [50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200];

/** Ctrl with + and - as in a browser. The window of Mirk has no such keys of its own. */
function initDesktopZoom() {
  let zoom = Number(localStorage.getItem("mirk-zoom")) || 100;
  if (zoom !== 100) sendDesktopIpc(`win:zoom:${zoom}`);
  document.addEventListener("keydown", (ev) => {
    if (!(ev.ctrlKey || ev.metaKey) || ev.altKey) return;
    if (!["+", "=", "-", "_", "0"].includes(ev.key)) return;
    ev.preventDefault();
    const isLarger = ev.key === "+" || ev.key === "=";
    zoom = ev.key === "0" ? 100
      : isLarger ? ZOOM_STEPS.find((step) => step > zoom) || 200
      : ZOOM_STEPS.findLast((step) => step < zoom) || 50;
    localStorage.setItem("mirk-zoom", zoom);
    sendDesktopIpc(`win:zoom:${zoom}`);
    announce(`Zoom ${zoom} percent`);
  });
}

function initDesktopWindowChrome() {
  const isDesktop = Boolean(window.__MIRK_DESKTOP__ || window.ipc);
  if (!isDesktop) return;

  document.body.classList.add("is-desktop-app");
  const winCtrls = document.getElementById("desktop-win-controls");
  if (winCtrls) winCtrls.style.display = "inline-flex";
  initDesktopZoom();

  // The desktop shell injects its own chrome handler (drag, resize, — □ ✕).
  // Binding here too would send every command twice.
  if (window.__MIRK_NATIVE_CHROME__) return;

  document.getElementById("win-min-btn")?.addEventListener("click", () => sendDesktopIpc("win:minimize"));
  document.getElementById("win-max-btn")?.addEventListener("click", () => sendDesktopIpc("win:toggle_maximize"));
  document.getElementById("win-close-btn")?.addEventListener("click", () => sendDesktopIpc("win:close"));

  document.getElementById("app-titlebar")?.addEventListener("mousedown", (ev) => {
    if (ev.button !== 0) return;
    if (ev.target.closest("button, a, input")) return;
    sendDesktopIpc(ev.detail >= 2 ? "win:toggle_maximize" : "win:drag");
  });

  document.querySelectorAll("[data-win-resize]").forEach((grip) => {
    grip.addEventListener("mousedown", (ev) => {
      if (ev.button !== 0) return;
      const dir = grip.getAttribute("data-win-resize");
      if (dir) sendDesktopIpc(`win:resize:${dir}`);
    });
  });
}

/* ==========================================================================
   60FPS HIGH-DPI SPATIAL AGENT STAGE (Reflects Real Connected Company SDKs)
   ========================================================================== */
/* ---------- Accessibility helpers (WCAG 2.1 AA) ---------- */
const prefersReducedMotion = window.matchMedia
  ? window.matchMedia("(prefers-reduced-motion: reduce)")
  : { matches: false };

/* Politely announce a short status message to screen readers. */
let srAnnounceTimer = null;
function announce(text) {
  const el = document.getElementById("sr-live");
  if (!el) return;
  clearTimeout(srAnnounceTimer);
  el.textContent = "";
  srAnnounceTimer = setTimeout(() => {
    el.textContent = String(text || "").slice(0, 300);
  }, 60);
}

const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function visibleFocusables(root) {
  return Array.from(root.querySelectorAll(FOCUSABLE_SELECTOR)).filter(
    (el) => el.offsetParent !== null || el === document.activeElement
  );
}

/* Modal dialogs: move focus in, trap Tab, make the page behind inert, restore focus on close. */
const modalOpeners = new WeakMap();
function openModal(backdrop) {
  if (!backdrop || backdrop.classList.contains("is-open")) return;
  modalOpeners.set(backdrop, document.activeElement);
  backdrop.classList.add("is-open");
  document.getElementById("ide-root")?.setAttribute("inert", "");
  const sheet = backdrop.querySelector(".modal-sheet");
  const first = sheet ? visibleFocusables(sheet)[0] : null;
  (first || sheet)?.focus();
}

function closeModal(backdrop) {
  if (!backdrop || !backdrop.classList.contains("is-open")) return;
  backdrop.classList.remove("is-open");
  const anyOpen = document.querySelector(".modal-backdrop.is-open");
  if (!anyOpen) document.getElementById("ide-root")?.removeAttribute("inert");
  const opener = modalOpeners.get(backdrop);
  if (opener && typeof opener.focus === "function" && document.contains(opener)) {
    opener.focus();
  } else {
    document.getElementById("composer-input")?.focus();
  }
}

function trapModalTab(ev) {
  // Asked first: the search goes through the whole page, and this runs with every key.
  if (ev.key !== "Tab") return false;
  const open = document.querySelector(".modal-backdrop.is-open .modal-sheet");
  if (!open) return false;
  const items = visibleFocusables(open);
  if (items.length === 0) {
    ev.preventDefault();
    open.focus();
    return true;
  }
  const firstEl = items[0];
  const lastEl = items[items.length - 1];
  const active = document.activeElement;
  if (ev.shiftKey && (active === firstEl || active === open)) {
    ev.preventDefault();
    lastEl.focus();
  } else if (!ev.shiftKey && active === lastEl) {
    ev.preventDefault();
    firstEl.focus();
  } else if (!open.contains(active)) {
    ev.preventDefault();
    firstEl.focus();
  }
  return true;
}

/* Keep ARIA state attributes in sync with the CSS classes the UI toggles. */
function initAriaSync() {
  const sync = () => {
    document.querySelectorAll('[role="tab"]').forEach((tab) => {
      const on = tab.classList.contains("is-active");
      tab.setAttribute("aria-selected", on ? "true" : "false");
      tab.setAttribute("tabindex", on ? "0" : "-1");
    });
    [
      ["model-popover", "model-pill-btn"],
      ["effort-popover", "effort-pill-btn"],
      ["arbiter-popover", "arbiter-pill-btn"],
      ["permissions-popover", "permissions-pill-btn"],
      ["saver-popover", "saver-pill-btn"],
    ].forEach(([popId, btnId]) => {
      const open = document.getElementById(popId)?.classList.contains("is-open");
      document.getElementById(btnId)?.setAttribute("aria-expanded", open ? "true" : "false");
    });
    const root = document.getElementById("ide-root");
    if (root) {
      document
        .getElementById("toggle-left-btn")
        ?.setAttribute("aria-expanded", sidebarIsOpen() ? "true" : "false");
      document
        .getElementById("toggle-right-btn")
        ?.setAttribute("aria-expanded", drawerIsOpen() ? "true" : "false");
    }
  };
  const obs = new MutationObserver(sync);
  document
    .querySelectorAll('[role="tab"], #model-popover, #effort-popover, #arbiter-popover, #permissions-popover, #saver-popover, #ide-root')
    .forEach((el) => obs.observe(el, { attributes: true, attributeFilter: ["class"] }));
  sync();

  // Roving-tabindex arrow-key navigation for tab lists.
  document.addEventListener("keydown", (ev) => {
    const tab = ev.target.closest && ev.target.closest('[role="tab"]');
    if (!tab || !["ArrowLeft", "ArrowRight", "Home", "End"].includes(ev.key)) return;
    const tabs = Array.from(tab.closest('[role="tablist"]')?.querySelectorAll('[role="tab"]') || []);
    if (tabs.length === 0) return;
    let i = tabs.indexOf(tab);
    if (ev.key === "ArrowRight") i = (i + 1) % tabs.length;
    else if (ev.key === "ArrowLeft") i = (i - 1 + tabs.length) % tabs.length;
    else if (ev.key === "Home") i = 0;
    else i = tabs.length - 1;
    ev.preventDefault();
    tabs[i].focus();
    tabs[i].click();
  });

  // Elements marked data-kbd-click behave like buttons for Enter / Space.
  document.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter" && ev.key !== " ") return;
    const el = ev.target;
    if (!el || !el.matches || !el.matches("[data-kbd-click]")) return;
    ev.preventDefault();
    el.click();
  });
}

const stageEngine = {
  rafId: null,
  tickAngle: 0,
  packets: [],
  ripples: [],
  seqTimers: [],
  nodes: {
    "sdk-antigravity": { xPct: 0.18, yPct: 0.26, label: "Antigravity SDK", sub: "Checking", brandKey: "antigravity", providerId: "antigravity", kind: "station" },
    "sdk-claude": { xPct: 0.18, yPct: 0.48, label: "Claude Code SDK", sub: "Checking", brandKey: "claude", providerId: "claude_code", kind: "station" },
    "sdk-codex": { xPct: 0.18, yPct: 0.70, label: "OpenAI Codex SDK", sub: "Checking", brandKey: "openai", providerId: "openai_codex", kind: "station" },
    core: { xPct: 0.50, yPct: 0.48, label: "Mirk Orchestrator", sub: "Auto Model & Effort", kind: "core" },
    "sat-mcp": { xPct: 0.50, yPct: 0.18, label: "Tools · Terminal & MCP", kind: "satellite" },
    "sat-verify": { xPct: 0.50, yPct: 0.78, label: "Judge · Verification", kind: "satellite" },
    "sdk-gemini": { xPct: 0.82, yPct: 0.26, label: "Google Gemini SDK", sub: "Checking", brandKey: "gemini", providerId: "google_gemini", kind: "station" },
    "sdk-morse": { xPct: 0.82, yPct: 0.48, label: "Morse Private API", sub: "Checking", brandKey: "morse", providerId: "morse_api", kind: "station" },
    "sdk-ollama": { xPct: 0.82, yPct: 0.70, label: "Ollama Local", sub: "Checking", brandKey: "ollama", providerId: "ollama_local", kind: "station" },
  },
  links: [
    ["sdk-antigravity", "core"],
    ["sdk-claude", "core"],
    ["sdk-codex", "core"],
    ["core", "sat-mcp"],
    ["core", "sat-verify"],
    ["core", "sdk-gemini"],
    ["core", "sdk-morse"],
    ["core", "sdk-ollama"],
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
            <span>Mirk Orchestrator</span>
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
        <div id="snode-${id}" class="spatial-station" data-stage-station="${id}" role="button" tabindex="0" data-kbd-click aria-label="${escapeHtml(n.label)}: show its status and role in this turn" style="left:${left};top:${top};">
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
  syncStageStationStatuses();
  container.querySelectorAll("[data-stage-station]").forEach((card) => {
    card.addEventListener("click", () => {
      describeStageStation(card.getAttribute("data-stage-station"));
    });
  });
}

function syncStageStationStatuses() {
  const live = stageLive.turn;
  Object.entries(stageEngine.nodes).forEach(([id, n]) => {
    if (!n.providerId) return;
    const rep = providerById(n.providerId);
    const el = document.getElementById(`snode-${id}`);
    const sub = document.getElementById(`snode-sub-${id}`);
    if (!el || !sub) return;
    if (live && live.node === id && !live.endedAt) {
      // The station doing the work right now shows what it is doing, with which model.
      el.classList.remove("is-offline-node");
      sub.textContent = `${stagePhaseLabel(live.phase)} · ${live.model || "working"}`;
    } else if (rep?.ready) {
      el.classList.remove("is-offline-node");
      sub.textContent = `Connected · ${rep.models.length} models`;
    } else if (rep?.installed && rep.authenticated && !rep.enabled) {
      el.classList.add("is-offline-node");
      sub.textContent = "Turned off";
    } else if (rep?.installed) {
      el.classList.add("is-offline-node");
      sub.textContent = notReadyLabel(rep);
    } else {
      el.classList.add("is-offline-node");
      sub.textContent = setupLabel(rep?.provider_id) || "Not connected";
    }
  });
}

/** What an installed provider needs before it can answer. */
function notReadyLabel({ provider_id: id }) {
  if (id === "ollama_local") return "Not running";
  return id === "morse_api" ? "API key missing" : "Sign-in required";
}

/** HUD line while nothing has run yet; the provider list may still be loading on a cold start. */
function stageIdleCaption() {
  if (state.providers.length === 0) return "Checking providers…";
  const n = state.providers.filter((p) => p.ready).length;
  return n
    ? `${n} provider${n === 1 ? "" : "s"} connected · waiting for a task`
    : "No provider connected yet";
}

/** Provider list changed while the stage is open: redraw what is derived from it. */
function refreshStageIdleChrome() {
  if (!state.stageTakeover) return;
  const busy = stageLive.turn && !stageLive.turn.endedAt;
  if (busy) return;
  if (!stageLive.lastTurn) setHudStatus("IDLE", stageIdleCaption());
  renderStageLivePanel();
}

function setHudStatus(stepBadge, caption) {
  const b = document.getElementById("hud-step-badge");
  const c = document.getElementById("hud-live-caption");
  if (b) b.textContent = stepBadge;
  if (c) c.textContent = caption;
}

function clearStageSeq() {
  stageLive.replaying = false;
  stageEngine.seqTimers.forEach((t) => clearTimeout(t));
  stageEngine.seqTimers = [];
  document.querySelectorAll(".spatial-station").forEach((el) => {
    el.classList.remove("is-active-node", "is-verified-node", "is-failed-node");
  });
  document.querySelectorAll(".spatial-satellite").forEach((el) => {
    el.classList.remove("is-firing");
  });
  document.getElementById("snode-core")?.classList.remove("is-compressing");
  syncStageStationStatuses();
}

function spawnSignalPacket(fromId, toId, color, durationMs = 660, onArrive = null) {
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
    duration: 740,
  });
}

/* ---------- Live Stage: driven by the real session events ----------
 * Every value shown on the stage comes from the daemon's WebSocket events for the active chat
 * (agent_stage_activity, agent_stream_chunk, terminal_event, tasks_updated, arbiter_evaluated,
 * state_transitioned). Events are recorded even while the stage is closed, so opening it mid-turn
 * shows the current state, and the last turn can be replayed from its recorded events.
 */
const STAGE_NODE_BY_PROVIDER = {
  antigravity: "sdk-antigravity",
  claude_code: "sdk-claude",
  openai_codex: "sdk-codex",
  google_gemini: "sdk-gemini",
  morse_api: "sdk-morse",
  ollama_local: "sdk-ollama",
  codex_cloud: "sdk-codex",
};

const STAGE_PHASE_LABELS = {
  routing: "Routing",
  planning: "Planning",
  checking: "Live lookup",
  thinking: "Thinking",
  compacting: "Compacting",
  writing: "Writing",
  relaying: "Handoff",
  verifying: "Judge review",
  refining: "Refining",
  approval: "Needs approval",
  completed: "Done",
  failed: "Failed",
};

const STAGE_COLORS = {
  route: "#60A5FA",
  work: "#D97757",
  tool: "#A78BFA",
  verify: "#34D399",
  warn: "#FBBF24",
  fail: "#F87171",
};

const stageLive = {
  turn: null,
  lastTurn: null,
  lastDraftPacketAt: 0,
  ticker: null,
  replaying: false,
  renderQueued: false,
  byChat: new Map(),
};

function stagePhaseLabel(phase) {
  if (!phase) return "Idle";
  return STAGE_PHASE_LABELS[phase] || phase.charAt(0).toUpperCase() + phase.slice(1);
}

function stageClip(text, max) {
  const s = String(text || "").replace(/\s+/g, " ").trim();
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

function stageProviderName(providerId) {
  const p = providerById(providerId);
  return p?.company_name || stageEngine.nodes[STAGE_NODE_BY_PROVIDER[providerId]]?.label || providerId || "Agent";
}

function stageFormatDuration(ms) {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  return `${m}m ${String(s % 60).padStart(2, "0")}s`;
}

function stageStartTurn(prompt) {
  stageLive.turn = {
    startedAt: Date.now(),
    endedAt: null,
    outcome: null,
    prompt: prompt || "",
    providerId: null,
    node: null,
    model: null,
    phase: "routing",
    detail: "",
    draftChars: 0,
    tools: 0,
    toolsFailed: 0,
    handoffs: 0,
    checklist: null,
    score: null,
    passed: null,
    events: [],
  };
  if (state.stageTakeover) clearStageSeq();
  stageEnsureTicker();
  return stageLive.turn;
}

/** The stage shows the open chat: put its own turn on it when another chat is opened. */
function stageSwitchChat(prevThreadId, nextThreadId, sessionState) {
  if (prevThreadId) {
    stageLive.byChat.set(prevThreadId, { turn: stageLive.turn, lastTurn: stageLive.lastTurn });
    if (stageLive.byChat.size > 30) stageLive.byChat.delete(stageLive.byChat.keys().next().value);
  } else if (stageLive.turn && !stageLive.turn.endedAt) {
    return; // The first message of a chat that was only just created.
  }
  const saved = stageLive.byChat.get(nextThreadId) || { turn: null, lastTurn: null };
  stageLive.turn = saved.turn;
  stageLive.lastTurn = saved.lastTurn;
  if (state.stageTakeover) clearStageSeq();
  if (stageLive.turn && !stageLive.turn.endedAt) {
    if (sessionState === "FAILED" || sessionState === "ROLLED_BACK") {
      stageFinishTurn("failed", "Ended while another chat was open");
    } else if (sessionState === "NEEDS_CHANGES") {
      stageFinishTurn("needs_changes", "Needs changes");
    } else if (!["PLANNING", "EXECUTING", "VERIFYING", "WAITING_APPROVAL"].includes(sessionState)) {
      stageFinishTurn("completed", "Finished while another chat was open");
    } else {
      stageEnsureTicker();
    }
  } else if (state.stageTakeover) {
    setHudStatus("IDLE", stageIdleCaption());
  }
  updateStageReplayButton();
  stageScheduleRender();
}

function stageEnsureTurn() {
  return stageLive.turn && !stageLive.turn.endedAt ? stageLive.turn : stageStartTurn("");
}

/**
 * Closing events can arrive in either order (the session's COMPLETED transition, then the
 * provider's "completed" activity, then a late Arbiter score). Those belong to the turn that just
 * ended, so they are attached to it instead of opening an empty new turn.
 */
function stageRecentlyEndedTurn(withinMs = 20000) {
  const t = stageLive.turn;
  return t && t.endedAt && Date.now() - t.endedAt < withinMs ? t : null;
}

/** Records one real event on the current turn and plays its visual effect. */
function stageRecord(kind, text, fx = {}) {
  const turn = stageLive.turn;
  if (!turn) return;
  const ev = { at: Date.now() - turn.startedAt, kind, text, fx };
  turn.events.push(ev);
  if (turn.events.length > 400) turn.events.splice(0, turn.events.length - 400);
  if (!stageLive.replaying) {
    stageApplyFx(fx);
    setHudStatus(stagePhaseLabel(turn.phase).toUpperCase(), text);
  }
  stageScheduleRender();
}

/** Plays a recorded effect: packets along the links, ripples, node highlights. */
function stageApplyFx(fx) {
  if (!fx || !state.stageTakeover) return;
  (fx.packets || []).forEach(([from, to, color, dur]) => {
    if (stageEngine.nodes[from] && stageEngine.nodes[to]) spawnSignalPacket(from, to, color, dur || 620);
  });
  if (fx.ripple && stageEngine.nodes[fx.ripple[0]]) spawnRipple(fx.ripple[0], fx.ripple[1]);
  if (fx.active) {
    document.querySelectorAll(".spatial-station.is-active-node").forEach((el) => {
      if (el.id !== `snode-${fx.active}`) el.classList.remove("is-active-node");
    });
    const el = document.getElementById(`snode-${fx.active}`);
    el?.classList.remove("is-verified-node", "is-failed-node");
    el?.classList.add("is-active-node");
  }
  if (fx.verified) {
    const el = document.getElementById(`snode-${fx.verified}`);
    el?.classList.remove("is-active-node", "is-failed-node");
    el?.classList.add("is-verified-node");
  }
  if (fx.failed) {
    const el = document.getElementById(`snode-${fx.failed}`);
    el?.classList.remove("is-active-node", "is-verified-node");
    el?.classList.add("is-failed-node");
  }
  if (fx.firing) {
    const sat = document.getElementById(`snode-${fx.firing}`);
    sat?.classList.add("is-firing");
    const timer = setTimeout(() => sat?.classList.remove("is-firing"), 1600);
    stageEngine.seqTimers.push(timer);
  }
  const core = document.getElementById("snode-core");
  if (fx.coreBusy === true) core?.classList.add("is-compressing");
  if (fx.coreBusy === false) core?.classList.remove("is-compressing");
}

function stageOnPromptSent(prompt, queued) {
  if (queued && stageLive.turn && !stageLive.turn.endedAt) {
    stageRecord("prompt", `Queued: ${stageClip(prompt, 80)}`, { ripple: ["core", STAGE_COLORS.warn] });
    return;
  }
  stageStartTurn(prompt);
  stageRecord("prompt", `You: ${stageClip(prompt, 90)}`, {
    ripple: ["core", STAGE_COLORS.route],
    coreBusy: true,
  });
}

function stageOnActivity(msg) {
  const closing = ["completed", "needs_changes", "failed"].includes(msg.phase);
  if (closing && !(stageLive.turn && !stageLive.turn.endedAt)) {
    // The turn was already closed by the session transition: just note the provider's own word.
    const ended = stageRecentlyEndedTurn();
    if (ended && msg.detail && !ended.events.some((e) => e.text.startsWith(String(msg.detail)))) {
      ended.events.push({ at: Date.now() - ended.startedAt, kind: msg.phase === "failed" ? "fail" : "done", text: String(msg.detail), fx: {} });
      stageScheduleRender();
    }
    return;
  }
  const turn = stageEnsureTurn();
  if (msg.phase === "checking") {
    // A live DevSly lookup Mirk runs itself before the model starts: a tool call, not a provider.
    stageRecord("tool", String(msg.detail || "Live lookup"), {
      packets: [["core", "sat-mcp", STAGE_COLORS.tool, 520]],
      firing: "sat-mcp",
    });
    syncStageStationStatuses();
    return;
  }
  const node = STAGE_NODE_BY_PROVIDER[msg.agent_source] || null;
  const prevNode = turn.node;
  const phase = String(msg.phase || "writing");
  const detail = String(msg.detail || "");
  const samePhase = phase === turn.phase && detail === turn.detail && node === prevNode;

  turn.providerId = msg.agent_source || turn.providerId;
  turn.model = msg.model_name || turn.model;
  turn.phase = phase;
  turn.detail = detail;
  if (node) turn.node = node;
  if (samePhase) {
    stageScheduleRender();
    return;
  }

  const who = turn.model || stageProviderName(turn.providerId);
  const text = detail || `${who} · ${stagePhaseLabel(phase)}`;
  switch (phase) {
    case "relaying":
      turn.handoffs += 1;
      stageRecord("handoff", text, {
        packets: [
          [prevNode || "core", "core", STAGE_COLORS.work, 560],
          ["core", node || "core", STAGE_COLORS.route, 720],
        ],
        active: node,
      });
      break;
    case "verifying":
      stageRecord("verify", text, {
        packets: [["core", "sat-verify", STAGE_COLORS.verify, 640]],
        ripple: node ? [node, STAGE_COLORS.warn] : null,
        firing: "sat-verify",
      });
      break;
    case "refining":
      stageRecord("refine", text, {
        packets: [
          ["sat-verify", "core", STAGE_COLORS.warn, 560],
          ["core", node || "core", STAGE_COLORS.work, 640],
        ],
        active: node,
      });
      break;
    case "completed":
    case "needs_changes":
      stageFinishTurn(msg.phase, text);
      break;
    case "failed":
      stageFinishTurn("failed", text);
      break;
    case "compacting":
    case "thinking":
      stageRecord("think", text, { ripple: [node || "core", STAGE_COLORS.route], active: node });
      break;
    default:
      stageRecord(
        node && node !== prevNode ? "route" : "work",
        text,
        node && node !== prevNode
          ? { packets: [["core", node, STAGE_COLORS.route, 720]], active: node, coreBusy: false }
          : { active: node }
      );
  }
  syncStageStationStatuses();
}

function stageOnDraft(line) {
  const turn = stageLive.turn;
  if (!turn || turn.endedAt) return;
  turn.draftChars = String(line || "").length;
  const now = performance.now();
  // Streaming tokens flow back from the working station to the orchestrator (throttled).
  if (state.stageTakeover && !stageLive.replaying && turn.node && now - stageLive.lastDraftPacketAt > 650) {
    stageLive.lastDraftPacketAt = now;
    spawnSignalPacket(turn.node, "core", STAGE_COLORS.work, 560);
  }
  stageScheduleRender();
}

function stageOnTerminal(msg) {
  if (msg.source !== "ai") return;
  const turn = stageLive.turn;
  if (!turn || turn.endedAt) return;
  if (msg.phase === "started") {
    turn.tools += 1;
    stageRecord("tool", `$ ${stageClip(msg.command || "command", 72)}`, {
      packets: [["core", "sat-mcp", STAGE_COLORS.tool, 520]],
      firing: "sat-mcp",
    });
  } else if (msg.phase === "exited") {
    const ok = msg.exit_code === 0;
    if (!ok) turn.toolsFailed += 1;
    const dur = Number.isFinite(msg.duration_ms) ? ` · ${stageFormatDuration(msg.duration_ms)}` : "";
    stageRecord("tool", `${ok ? "Command finished" : `Command failed (exit ${msg.exit_code ?? "?"})`}${dur}`, {
      packets: [["sat-mcp", "core", ok ? STAGE_COLORS.verify : STAGE_COLORS.fail, 520]],
    });
  }
}

function stageOnTasks(tasks) {
  const turn = stageLive.turn;
  if (!turn || !Array.isArray(tasks) || tasks.length === 0) return;
  const done = tasks.filter((t) => t.status === "completed").length;
  const prev = turn.checklist?.done ?? -1;
  turn.checklist = { done, total: tasks.length };
  if (done > prev && prev >= 0) {
    stageRecord("task", `Checklist ${done}/${tasks.length} done`, { ripple: ["core", STAGE_COLORS.verify] });
  } else {
    stageScheduleRender();
  }
}

/**
 * The Judge's own verdict on the reply. (The daemon also checks its bookkeeping after each turn;
 * that result says nothing about the answer, so it is not shown as a score.)
 */
function stageOnJudge(verdict) {
  const isOwnCheck = verdict?.judge_model_slug === "mirk-internal-arbiter";
  if (!verdict || (isOwnCheck && verdict.verdict !== "needs_changes")) return;
  const turn = (stageLive.turn && !stageLive.turn.endedAt ? stageLive.turn : null) || stageRecentlyEndedTurn();
  if (!turn) return;
  if (turn.judged) return;
  turn.judged = true;
  const score = Number(verdict.score);
  turn.score = verdict.judge_unscored || !Number.isFinite(score) ? null : score;
  turn.passed = verdict.verdict !== "needs_changes";
  const settled = {
    settled_by_tests: "Corrected after the Judge, and the tests pass",
    sent_back: "The tests fail after one correction",
  }[verdict.course];
  stageRecord(
    "verify",
    settled || `${isOwnCheck ? "Run checks" : "Judge"} ${turn.score === null ? "gave no score" : `${turn.score.toFixed(0)}/100`} · ${
      { approved: "passed", advisory: "accepted, with remarks", unverified: "not reviewed" }[verdict.verdict] || "asked for changes"
    }`,
    {
      packets: [["sat-verify", "core", turn.passed ? STAGE_COLORS.verify : STAGE_COLORS.warn, 600]],
      firing: "sat-verify",
    }
  );
}

function stageOnSessionState(st) {
  const turn = stageLive.turn;
  if (!turn || turn.endedAt) return;
  if (st === "PLANNING" && turn.phase === "routing") {
    turn.phase = "planning";
    stageRecord("route", "Planning the task and choosing a model", { coreBusy: true });
  } else if (st === "WAITING_APPROVAL") {
    turn.phase = "approval";
    stageRecord("approval", "Waiting for your approval", { ripple: ["core", STAGE_COLORS.warn] });
  } else if (st === "COMPLETED") {
    stageFinishTurn("completed", "Turn completed");
  } else if (st === "NEEDS_CHANGES") {
    stageFinishTurn("needs_changes", "Answer saved, the work needs changes");
  } else if (st === "FAILED" || st === "ROLLED_BACK") {
    stageFinishTurn("failed", st === "FAILED" ? "Turn failed" : "Changes rolled back");
  }
}

function stageOnApproval(approval) {
  const turn = stageLive.turn;
  if (!turn || turn.endedAt) return;
  turn.phase = "approval";
  stageRecord("approval", `Needs your answer: ${stageClip(approval?.title, 80)}`, {
    ripple: ["core", STAGE_COLORS.warn],
  });
}

function stageFinishTurn(outcome, text) {
  const turn = stageLive.turn;
  if (!turn || turn.endedAt) return;
  turn.phase = outcome;
  // The answer has arrived in both cases; only a failed turn has none.
  const ok = outcome !== "failed";
  const elapsed = stageFormatDuration(Date.now() - turn.startedAt);
  stageRecord(ok ? "done" : "fail", `${text || (ok ? "Done" : "Failed")} · ${elapsed}`, {
    verified: outcome === "completed" ? turn.node : null,
    failed: ok ? null : turn.node,
    ripple: ["core", !ok ? STAGE_COLORS.fail : outcome === "completed" ? STAGE_COLORS.verify : STAGE_COLORS.warn],
    coreBusy: false,
  });
  turn.endedAt = Date.now();
  turn.outcome = outcome;
  stageLive.lastTurn = turn;
  syncStageStationStatuses();
  updateStageReplayButton();
}

/** Re-plays the last turn's recorded events, compressed to at most ~9 seconds. */
function stageReplayLastTurn() {
  const turn = stageLive.lastTurn;
  if (!turn || turn.events.length === 0 || stageLive.replaying) return;
  if (stageLive.turn && !stageLive.turn.endedAt) {
    showToast("A turn is running right now; the stage is already live.");
    return;
  }
  clearStageSeq();
  stageLive.replaying = true;
  const total = Math.max(1, turn.events[turn.events.length - 1].at);
  const scale = Math.min(1, 9000 / total);
  let last = -Infinity;
  turn.events.forEach((ev, i) => {
    // Keep the real order and rhythm, but never closer than 280 ms so each step is readable.
    const at = Math.max(ev.at * scale, last + 280);
    last = at;
    stageEngine.seqTimers.push(
      setTimeout(() => {
        stageApplyFx(ev.fx);
        setHudStatus(`REPLAY ${i + 1}/${turn.events.length}`, ev.text);
        stageHighlightTimelineRow(i);
      }, at)
    );
  });
  stageEngine.seqTimers.push(
    setTimeout(() => {
      stageLive.replaying = false;
      stageHighlightTimelineRow(-1);
      updateStageReplayButton();
      setHudStatus("REPLAYED", `${turn.events.length} recorded events · ${stageFormatDuration(total)} in real time`);
    }, last + 900)
  );
  updateStageReplayButton();
}

function updateStageReplayButton() {
  const btn = document.getElementById("stage-sim-workflow-btn");
  if (!btn) return;
  const has = Boolean(stageLive.lastTurn?.events?.length);
  btn.disabled = !has || stageLive.replaying;
  btn.title = has
    ? "Replay the last turn from its recorded events"
    : "Nothing to replay yet: send a message first";
}

function describeStageStation(nodeId) {
  const n = stageEngine.nodes[nodeId];
  if (!n) return;
  const rep = providerById(n.providerId);
  const name = rep?.company_name || n.label;
  let text;
  if (rep?.ready) {
    const count = (rep.models || []).length;
    text = `${name}: connected · ${count} model${count === 1 ? "" : "s"} available to Auto`;
  } else if (rep?.installed && rep.authenticated && !rep.enabled) {
    text = `${name}: turned off (open Provider connections)`;
  } else if (rep?.installed) {
    text = `${name}: ${notReadyLabel(rep)} (open Provider connections)`;
  } else {
    text = `${name}: ${setupLabel(rep?.provider_id) || "not connected (open Provider connections to set it up)"}`;
  }
  spawnRipple(nodeId, rep?.ready ? STAGE_COLORS.verify : STAGE_COLORS.warn);
  setHudStatus(rep?.ready ? "READY" : "OFFLINE", text);
}

function stageEnsureTicker() {
  if (stageLive.ticker || !state.stageTakeover) return;
  stageLive.ticker = setInterval(() => {
    if (!state.stageTakeover) {
      clearInterval(stageLive.ticker);
      stageLive.ticker = null;
      return;
    }
    if (stageLive.turn && !stageLive.turn.endedAt) renderStageLivePanel();
  }, 1000);
}

function stageScheduleRender() {
  if (!state.stageTakeover || stageLive.renderQueued) return;
  stageLive.renderQueued = true;
  requestAnimationFrame(() => {
    stageLive.renderQueued = false;
    renderStageLivePanel();
  });
}

function stageHighlightTimelineRow(index) {
  document.querySelectorAll("#stage-live-timeline .slp-ev").forEach((row) => {
    row.classList.toggle("is-replaying", Number(row.dataset.idx) === index);
  });
}

function renderStageLivePanel() {
  const host = document.getElementById("stage-live-panel");
  if (!host) return;
  const turn = stageLive.turn || stageLive.lastTurn;
  const connected = state.providers.filter((p) => p.ready);

  if (!turn) {
    const chips = connected
      .map((p) => `<span class="slp-chip">${providerBrand(STAGE_BRAND_BY_PROVIDER[p.provider_id] || p.provider_id).svg}<span>${escapeHtml(p.company_name || p.provider_id)}</span></span>`)
      .join("");
    host.innerHTML = `
      <div class="slp-empty">
        <div class="slp-empty-title">No task running</div>
        <p>Send a message in the chat. The provider that picks it up, every handoff, terminal command and the Judge review show up here as they happen.</p>
        <div class="slp-label">${
          state.providers.length === 0
            ? "Providers"
            : `${connected.length} connected provider${connected.length === 1 ? "" : "s"}`
        }</div>
        <div class="slp-chips">${
          chips ||
          (state.providers.length === 0
            ? '<span class="slp-muted">Checking providers…</span>'
            : '<span class="slp-muted">None yet: open Provider connections</span>')
        }</div>
      </div>`;
    return;
  }

  const live = !turn.endedAt;
  const elapsed = (turn.endedAt || Date.now()) - turn.startedAt;
  const [tone, ending] = live
    ? ["live", stagePhaseLabel(turn.phase)]
    : { completed: ["ok", "Last turn · done"], needs_changes: ["warn", "Last turn · needs changes"] }[turn.outcome] || [
        "err",
        "Last turn · failed",
      ];
  const brand = providerBrand(STAGE_BRAND_BY_PROVIDER[turn.providerId] || turn.providerId || "");
  const checklist = turn.checklist ? `${turn.checklist.done}/${turn.checklist.total}` : "—";
  const score = turn.score === null ? "—" : `${turn.score.toFixed(0)}`;
  const draft = turn.draftChars ? `${turn.draftChars.toLocaleString()}` : "—";
  // Only Morse reports each command it runs; for the others a zero would be a guess.
  const toolsKnown = turn.tools > 0 || turn.providerId === "morse_api";
  const tools = toolsKnown ? `${turn.tools}${turn.toolsFailed ? ` · ${turn.toolsFailed} failed` : ""}` : "—";
  const events = turn.events.slice(-60);
  const offset = turn.events.length - events.length;
  const rows = events
    .map((ev, i) => `
      <li class="slp-ev is-${ev.kind}" data-idx="${offset + i}">
        <span class="slp-ev-dot" aria-hidden="true"></span>
        <span class="slp-ev-text">${escapeHtml(ev.text)}</span>
        <span class="slp-ev-time">+${(ev.at / 1000).toFixed(1)}s</span>
      </li>`)
    .join("");

  host.innerHTML = `
    <div class="slp-head">
      <span class="slp-phase is-${tone}"><span class="slp-phase-dot"></span>${escapeHtml(ending)}</span>
      <span class="slp-elapsed">${stageFormatDuration(elapsed)}</span>
    </div>
    <div class="slp-agent">
      <span class="slp-agent-logo">${turn.providerId ? brand.svg : ""}</span>
      <span class="slp-agent-text">
        <strong>${escapeHtml(turn.model || "Choosing a model…")}</strong>
        <span>${escapeHtml(turn.providerId ? stageProviderName(turn.providerId) : "Mirk router")}</span>
      </span>
    </div>
    ${turn.prompt ? `<div class="slp-prompt" title="${escapeHtml(turn.prompt)}">${escapeHtml(stageClip(turn.prompt, 140))}</div>` : ""}
    ${live ? '<div class="slp-progress is-indeterminate" role="progressbar" aria-label="Working"><span></span></div>' : ""}
    <div class="slp-metrics">
      <div><span>Draft</span><strong>${draft}</strong><em>${turn.draftChars || live ? "chars" : "not streamed"}</em></div>
      <div><span>Tools</span><strong>${tools}</strong><em>${toolsKnown ? "runs" : "not reported"}</em></div>
      <div><span>Checklist</span><strong>${checklist}</strong><em>${turn.checklist ? "steps" : "no steps"}</em></div>
      <div><span>Judge</span><strong class="${turn.passed === false ? "is-warn" : ""}">${score}</strong><em>${turn.score === null ? (turn.judged ? "no score" : live ? "not yet" : "not reviewed") : "/100"}</em></div>
    </div>
    <div class="slp-label">Timeline · ${turn.events.length} event${turn.events.length === 1 ? "" : "s"}</div>
    <ol id="stage-live-timeline" class="slp-timeline">${rows}</ol>`;
  const list = host.querySelector(".slp-timeline");
  if (list && live) list.scrollTop = list.scrollHeight;
}

const STAGE_BRAND_BY_PROVIDER = {
  antigravity: "antigravity",
  claude_code: "claude",
  openai_codex: "openai",
  google_gemini: "gemini",
  morse_api: "morse",
  ollama_local: "ollama",
};

function bezierPoint(p0, p1, p2, p3, t) {
  const u = 1 - t;
  const tt = t * t;
  const uu = u * u;
  return {
    x: uu * u * p0.x + 3 * uu * t * p1.x + 3 * u * tt * p2.x + tt * t * p3.x,
    y: uu * u * p0.y + 3 * uu * t * p1.y + 3 * u * tt * p2.y + tt * t * p3.y,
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
  return [p0, { x: p0.x + dx * 0.46, y: p0.y }, { x: p0.x + dx * 0.54, y: p3.y }, p3];
}

function renderSpatialCanvasFrame(now) {
  if (!state.stageTakeover) {
    stageEngine.rafId = null;
    return;
  }

  const canvas = document.getElementById("spatial-stage-canvas");
  if (!canvas) return;
  // Only the slow dial moves while nothing happens: half the frames look the same.
  const quiet = !stageEngine.packets.length && !stageEngine.ripples.length;
  if (quiet && now - (stageEngine.drawnAt || 0) < 32 && !prefersReducedMotion.matches) {
    stageEngine.rafId = requestAnimationFrame(renderSpatialCanvasFrame);
    return;
  }
  const frames = Math.min(4, Math.max(1, (now - (stageEngine.drawnAt || now)) / 16.7));
  stageEngine.drawnAt = now;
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

  const cx = stageEngine.nodes.core.xPct * w;
  const cy = stageEngine.nodes.core.yPct * h;
  stageEngine.tickAngle += 0.0022 * frames;
  ctx.save();
  ctx.translate(cx, cy);
  ctx.rotate(stageEngine.tickAngle);
  ctx.strokeStyle = dialStroke;
  ctx.lineWidth = 1;
  for (let i = 0; i < 60; i++) {
    const ang = (i / 60) * Math.PI * 2;
    const rInner = i % 5 === 0 ? 58 : 61;
    ctx.beginPath();
    ctx.moveTo(Math.cos(ang) * rInner, Math.sin(ang) * rInner);
    ctx.lineTo(Math.cos(ang) * 65, Math.sin(ang) * 65);
    ctx.stroke();
  }
  ctx.restore();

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

  stageEngine.ripples = stageEngine.ripples.filter((rip) => {
    const t = (now - rip.start) / rip.duration;
    if (t >= 1) return false;
    const n = stageEngine.nodes[rip.nodeId];
    if (!n) return false;
    const ease = 1 - Math.pow(1 - t, 3);
    ctx.save();
    ctx.strokeStyle = rip.color;
    ctx.globalAlpha = (1 - t) * 0.55;
    ctx.lineWidth = 1.6;
    ctx.beginPath();
    ctx.arc(n.xPct * w, n.yPct * h, 24 + ease * 46, 0, Math.PI * 2);
    ctx.stroke();
    ctx.restore();
    return true;
  });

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
  // With reduced motion, draw a single static frame instead of running the 60fps loop.
  stageEngine.rafId = prefersReducedMotion.matches
    ? null
    : requestAnimationFrame(renderSpatialCanvasFrame);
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
  if (overlay) overlay.inert = !next;
  btn?.setAttribute("aria-pressed", next ? "true" : "false");
  if (lbl) lbl.textContent = next ? "Close Stage" : "Live Stage";
  if (folderTag) folderTag.textContent = state.activeFolder || "Workspace";

  if (next) {
    clearStageSeq();
    syncStageStationStatuses();
    if (!stageEngine.rafId) {
      stageEngine.rafId = requestAnimationFrame(renderSpatialCanvasFrame);
    }
    // Show the real current state: the working station, or the last turn's outcome.
    const turn = stageLive.turn && !stageLive.turn.endedAt ? stageLive.turn : null;
    if (turn) {
      stageApplyFx({ active: turn.node, coreBusy: !turn.node });
      if (turn.phase === "verifying") stageApplyFx({ firing: "sat-verify" });
      const last = turn.events[turn.events.length - 1];
      setHudStatus(stagePhaseLabel(turn.phase).toUpperCase(), last?.text || "Working…");
      stageEnsureTicker();
    } else if (stageLive.lastTurn) {
      const lt = stageLive.lastTurn;
      if (lt.outcome !== "needs_changes") {
        stageApplyFx(lt.outcome === "completed" ? { verified: lt.node } : { failed: lt.node });
      }
      setHudStatus(
        { completed: "IDLE", needs_changes: "NEEDS CHANGES" }[lt.outcome] || "LAST FAILED",
        `Last turn: ${lt.model || "agent"} · ${stageFormatDuration(lt.endedAt - lt.startedAt)} · ${lt.events.length} events. Replay it or send a new message.`
      );
    } else {
      setHudStatus("IDLE", stageIdleCaption());
    }
    renderStageLivePanel();
    updateStageReplayButton();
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
  if (sessionPage.session) sendSessionPage({ action: "theme", dark: theme === "dark" });
}

function applyLeftRailState(collapsed) {
  state.leftCollapsed = collapsed;
  localStorage.setItem("mirk-rail-collapsed", collapsed ? "1" : "0");
  document.getElementById("ide-root")?.classList.toggle("left-collapsed", collapsed);
  renderMiniRail();
  lookAtSessions();
}

/* A narrow window has no room for the sidebar: it comes over the chat and goes again. */
const narrowWindow = window.matchMedia("(max-width: 760px)");

/* A phone, held this way or that: its keyboard takes half of the page. */
const phone = window.matchMedia("(pointer: coarse) and (max-width: 760px), (pointer: coarse) and (max-height: 500px)");

/** A phone has no Shift+Enter: there this key begins a new line, and only the button sends. */
function isSendKey(ev) {
  return ev.key === "Enter" && !ev.shiftKey && (!phone.matches || ev.ctrlKey || ev.metaKey);
}

/** An iPhone lays its keyboard over the page, and then moves the page under it as it likes. */
function keepAboveKeyboard() {
  const seen = window.visualViewport;
  if (!seen) return;
  const root = document.documentElement;
  const fit = () => {
    // Two fingers that make the page larger also make the part smaller that can be seen.
    const isOpen = phone.matches && seen.scale < 1.05 && window.innerHeight - seen.height > 120;
    root.classList.toggle("has-keyboard", isOpen);
    root.style.setProperty("--seen-height", `${seen.height}px`);
    root.style.setProperty("--seen-top", `${seen.offsetTop}px`);
  };
  seen.addEventListener("resize", fit);
  seen.addEventListener("scroll", fit);
}

/** A finger on the message box opens the keyboard. Nothing else does, or every opened chat would be
    half hidden. */
function focusOnlyByFinger(box) {
  const focus = box.focus.bind(box);
  box.focus = (how) => phone.matches || focus(how);
}

function sidebarIsOpen() {
  const root = document.getElementById("ide-root");
  return narrowWindow.matches ? root.classList.contains("nav-open") : !root.classList.contains("left-collapsed");
}

function setNavOpen(open) {
  document.getElementById("ide-root").classList.toggle("nav-open", open && narrowWindow.matches);
  if (open) lookAtSessions();
}

function toggleSidebar() {
  if (narrowWindow.matches) setNavOpen(!sidebarIsOpen());
  else applyLeftRailState(!state.leftCollapsed);
}

/* The tasks panel has a column of its own only in a wide window. In others it lies over the chat, and
   is closed at first. */
const smallWindow = window.matchMedia("(max-width: 1080px)");

function drawerIsOpen() {
  const root = document.getElementById("ide-root");
  return smallWindow.matches ? root.classList.contains("drawer-over") : !root.classList.contains("right-collapsed");
}

function setDrawerOpen(open) {
  const root = document.getElementById("ide-root");
  if (smallWindow.matches) root.classList.toggle("drawer-over", open);
  else root.classList.toggle("right-collapsed", !open);
}

/** The button and its key. */
function toggleDrawer() {
  if (state.stageTakeover) toggleImmersiveStage(false);
  setDrawerOpen(!drawerIsOpen());
  if (!smallWindow.matches) localStorage.setItem("mirk-drawer", drawerIsOpen() ? "open" : "closed");
  paintPreview();
  seeChanges();
}

/** An open preview stays open when the window becomes wider or smaller. */
function moveDrawer() {
  const root = document.getElementById("ide-root");
  const isShown = root.classList.contains("is-previewing");
  root.classList.remove("drawer-over");
  if (isShown) setDrawerOpen(true);
  paintPreview();
  seeChanges();
}

function withBootTimeout(promise, ms = 4500) {
  return Promise.race([
    Promise.resolve(promise).catch(() => null),
    new Promise((resolve) => setTimeout(() => resolve(null), ms)),
  ]);
}

function setBootProgress(pct, label) {
  const fill = document.getElementById("boot-progress-fill");
  const status = document.getElementById("boot-status-label");
  if (fill) fill.style.width = `${Math.max(8, Math.min(100, Math.round(pct)))}%`;
  if (status && label) status.textContent = label;
}

async function finishBootCurtain() {
  setBootProgress(100, "Ready");
  // Two frames let the first paint land; a hidden or minimised window never paints, so do not
  // let that hold up the rest of start-up.
  await Promise.race([
    new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))),
    new Promise((r) => setTimeout(r, 150)),
  ]);
  if (!state.isBooting) return;
  state.isBooting = false;
  state.lastAutoSyncAt = Date.now();
  const curtain = document.getElementById("boot-curtain");
  if (curtain) {
    curtain.classList.add("is-done");
    curtain.setAttribute("aria-hidden", "true");
    curtain.setAttribute("inert", "");
  }
}

/* ---------- The computer of the open chat ---------- */

/** This computer, where another one would have its name. */
const HERE = "";

/** The other computer the open chat works on, or HERE. */
const openComputer = () => state.activeThread?.computer || HERE;

/** The pinned model of each computer: one from here may not exist there. */
const pins = new Map();
const pinStore = (computer) => (computer ? `mirk-model-override:${computer}` : "mirk-model-override");

function pinnedModel(computer) {
  if (!pins.has(computer)) pins.set(computer, localStorage.getItem(pinStore(computer)) || "auto");
  return pins.get(computer);
}

function pinModel(computer, slug) {
  pins.set(computer, slug);
  // Whether this one can plan is not known yet. The service refuses by itself.
  state.canPlan = true;
  try {
    localStorage.setItem(pinStore(computer), slug);
  } catch (_) {}
}

const canPin = (models, slug, computer) => models.some((m) => m.slug === slug && isModelSelectable(m, computer));

/** The models the open chat can use. */
function activeModels() {
  const computer = openComputer();
  return computer ? state.modelsThere.get(computer)?.models || [] : state.activeModels;
}

/** Why there are no models of another computer to choose from. */
function modelsThereNote(computer) {
  const known = state.modelsThere.get(computer);
  if (known?.problem) return known.problem;
  return known?.fresh ? `No tool on ${computer} is ready. Look under Providers.` : `Asking ${computer} for its models…`;
}

function noteModelsThere(computer, news) {
  const known = state.modelsThere.get(computer) || { models: [], fresh: false };
  state.modelsThere.set(computer, { ...known, problem: "", ...news });
  const pinned = pinnedModel(computer);
  if (news.models && pinned !== "auto" && !canPin(news.models, pinned, computer)) pinModel(computer, "auto");
  if (computer !== openComputer()) return;
  renderModelPopover();
  renderComposerPills();
}

/** The models in groups by tool, as the model picker shows the providers of this computer. */
function toolsWithModels(models) {
  const ids = [...new Set(models.map((m) => m.provider_id))];
  return ids.map((id) => ({
    provider_id: id,
    company_name: providerBrand(id).company,
    ready: true,
    models: models.filter((m) => m.provider_id === id),
  }));
}

/** Brings along what depends on the computer when another chat is opened. */
function syncComputer() {
  const computer = openComputer();
  if (computer === syncComputer.shown) return;
  syncComputer.shown = computer;
  // An answer that is still on its way chose among the models of the other computer.
  livePreviewSeq += 1;
  state.canPlan = true;
  state.livePreviewRouting = null;
  state.livePreviewDecomposition = null;
  state.livePreviewTaskProfile = null;
  state.livePreviewArbiterWillRun = false;
  renderModelPopover();
  renderComposerPills();
  syncTerminalChrome();
}
syncComputer.shown = HERE;

/** The daemon names such a project "api · devbox". The computer has a badge of its own here. */
function projectLabel(name, computer) {
  const mark = ` · ${computer}`;
  const at = computer ? String(name).lastIndexOf(mark) : -1;
  return at < 0 ? name : name.slice(0, at) + name.slice(at + mark.length);
}

const computerOfFolder = (name) => state.folders.find((f) => f.folder_name === name)?.computer || HERE;
const folderLabel = (name) => projectLabel(name, computerOfFolder(name));

const COMPUTER_ICON_PATHS =
  '<rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><line x1="7" y1="7.5" x2="7" y2="7.5"/><line x1="7" y1="16.5" x2="7" y2="16.5"/>';
const computerIcon = (size) =>
  `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${COMPUTER_ICON_PATHS}</svg>`;

function computerBadge(computer) {
  const host = escapeHtml(computer);
  return `<span class="computer-badge" title="On ${host}">${computerIcon(10)}<span>${host}</span></span>`;
}

/* ---------- Providers & models ---------- */
async function loadProviders({ knownOnly = false } = {}) {
  const res = await api(`/api/v1/providers${knownOnly ? "?known=1" : ""}`, {}, { patient: !knownOnly });
  if (!res.ok) return;
  const data = await res.json();
  applyProvidersPayload(data);
  // Very first start: `providers_updated` brings the list; this is for a lost event.
  if (data.checking) setTimeout(() => loadProviders().catch(() => {}), 5000);
}

function saveEffortChoice() {
  try {
    localStorage.setItem("mirk-effort-override", state.effortOverride);
  } catch (_) {}
}

/** Gives the focus back to the same control after `container` was drawn again. A control is known by
    its first data attribute, or by the ones `also` names when that is gone. */
function keepFocus(container, also = () => null) {
  const el = document.activeElement;
  if (!el || el === container || !container.contains(el)) return () => {};
  const mark = [...el.attributes].find((a) => a.name.startsWith("data-"));
  if (!mark) return () => {};
  const again = `[${mark.name}="${CSS.escape(mark.value)}"]`;
  return () => {
    const other = also(el);
    const next = container.querySelector(again) || (other && container.querySelector(other));
    next?.focus({ preventScroll: true });
  };
}

/** Keeps what is typed in the fields of a list that is about to be rendered again. */
function keepTypedFields(container) {
  const selector = "input[type=password], input[type=text], input:not([type])";
  const typed = [...(container?.querySelectorAll(selector) || [])].map((el, i) => ({
    i,
    value: el.value,
    label: el.getAttribute("aria-label") || el.placeholder,
    focused: el === document.activeElement,
    start: el.selectionStart,
    end: el.selectionEnd,
  }));
  return () => {
    const fields = [...(container?.querySelectorAll(selector) || [])];
    typed.forEach((t) => {
      if (!t.value && !t.focused) return;
      const el = fields.find((f) => (f.getAttribute("aria-label") || f.placeholder) === t.label);
      if (!el) return;
      if (t.value) el.value = t.value;
      if (t.focused) {
        el.focus({ preventScroll: true });
        el.setSelectionRange(t.start, t.end);
      }
    });
  };
}

function applyUsageSnapshot(usage, modelStatus) {
  if (Array.isArray(usage)) state.usage = usage;
  if (modelStatus && typeof modelStatus === "object") state.modelStatus = modelStatus;
  // Usage is only known for the accounts of this computer.
  const pinned = pinnedModel(HERE);
  if (pinned !== "auto" && state.modelStatus[pinned]?.exhausted) {
    // The saved choice stays: the model comes back by itself when its limit resets.
    state.pausedPin = pinned;
    pins.set(HERE, "auto");
    renderComposerPills();
    showToast(`${modelNameOf(state.pausedPin)} has reached its limit. Using Auto until it is available again.`);
  } else if (
    state.pausedPin &&
    pinned === "auto" &&
    !state.modelStatus[state.pausedPin]?.exhausted &&
    // Not while its provider is switched off or signed out.
    state.activeModels.some((m) => m.slug === state.pausedPin && isModelSelectable(m, HERE))
  ) {
    const back = state.pausedPin;
    pins.set(HERE, back);
    state.pausedPin = null;
    renderComposerPills();
    showToast(`${modelNameOf(back)} is available again and selected.`);
  }
}

/** The server spells ChatGPT's id "open_ai_codex"; the page uses "openai_codex". */
const providerKey = (id) => (id === "open_ai_codex" ? "openai_codex" : id);
function providerById(id) {
  return state.providers.find((p) => providerKey(p.provider_id) === providerKey(id));
}

const SETUP_PROGRAMS = {
  claude_code: "claude",
  openai_codex: "codex",
  antigravity: "agy",
  google_gemini: "gemini",
};

/** How the background setup of a provider's tool stands; null when there is nothing to tell. */
function toolSetupOf(pid) {
  const setup = state.toolSetup?.[SETUP_PROGRAMS[providerKey(pid)]];
  return setup && setup.state !== "ready" ? setup : null;
}

function setupLabel(pid) {
  switch (toolSetupOf(pid)?.state) {
    case "queued":
    case "installing":
      return "Setting up…";
    case "waiting_for_network":
      return "Waiting for internet…";
    case "retry_later":
      return "Setup will try again soon";
    default:
      return "";
  }
}

/** News from the background setup: quiet, only the card of that tool changes. */
function applyToolSetup(tools) {
  const before = state.toolSetup || {};
  state.toolSetup = tools || {};
  const nowReady = Object.keys(state.toolSetup).some(
    (program) => state.toolSetup[program].state === "ready" && before[program] && before[program].state !== "ready"
  );
  if (nowReady) loadProviders().catch(() => {});
  else {
    renderConnectionsModal();
    syncStageStationStatuses();
  }
}

/** Switches the person moved whose request is still running: provider id -> wanted state. */
const providerWants = {};
const providerTogglesRunning = new Set();

/** Shows moved switches as wanted, whatever an answer from before the click says. */
function overlayProviderWants() {
  state.providers.forEach((p) => {
    if (!(p.provider_id in providerWants)) return;
    p.enabled = providerWants[p.provider_id];
    p.ready = p.enabled && p.installed && p.authenticated;
  });
}

async function toggleProvider(pid) {
  const provider = providerById(pid);
  if (!provider) return;
  const before = provider.enabled;
  providerWants[pid] = !(providerWants[pid] ?? provider.enabled);
  overlayProviderWants();
  renderConnectionsModal();
  if (providerTogglesRunning.has(pid)) return; // the running request sends the new choice next
  providerTogglesRunning.add(pid);
  const name = provider.company_name;
  try {
    let sent;
    let data;
    do {
      sent = providerWants[pid];
      const res = await api(`/api/v1/providers/${encodeURIComponent(pid)}/toggle`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ enabled: sent }),
      });
      if (!res.ok) throw new Error(await responseErrorText(res, "The change was not saved"));
      data = await res.json();
    } while (providerWants[pid] !== sent);
    delete providerWants[pid];
    applyProvidersPayload(data);
    showSdkBanner(
      sent
        ? `${name} is on. Its chats are loaded in the background.`
        : `${name} is off. Your chats are kept; switch it on any time.`
    );
    loadWorkflowDrawer().catch(() => {});
    if (sent) syncHistoryAfterConnect().catch(() => {});
  } catch (err) {
    delete providerWants[pid];
    const now = providerById(pid);
    if (now) {
      now.enabled = before;
      now.ready = before && now.installed && now.authenticated;
    }
    showSdkBanner(`Could not change ${name}: ${err?.message || err}`, true);
    loadProviders().catch(() => {}); // show what is really saved
  } finally {
    providerTogglesRunning.delete(pid);
    renderConnectionsModal();
  }
}

/** Loads the chats of a provider that was just switched on, without moving the view. */
async function syncHistoryAfterConnect() {
  // A scan that is already running may have read the old switches.
  while (historySyncInFlight) await sleepMs(500);
  await performExternalHistorySync({ quiet: true, keepView: true });
}

function providerSwitchHtml(p) {
  const pid = escapeHtml(p.provider_id);
  const busy = p.provider_id in providerWants;
  return `<button type="button" role="switch" class="apple-switch ${p.enabled ? "is-on" : ""}" aria-checked="${
    p.enabled ? "true" : "false"
  }"${busy ? ' aria-busy="true"' : ""} data-toggle-provider="${pid}" aria-label="Use ${escapeHtml(
    p.company_name
  )} in Mirk"></button>`;
}

function modelNameOf(slug) {
  return state.activeModels.find((m) => m.slug === slug)?.name || slug;
}

function applyProvidersPayload(data) {
  if (data.tool_setup && typeof data.tool_setup === "object") state.toolSetup = data.tool_setup;
  // The very first check still runs: an empty list then does not mean that nothing is installed.
  if (data.checking) return;
  const isFirst = !state.providers.length;
  const before = routingInputs();
  const readyBefore = readyProviders();
  let toolsChanged = false;
  if (Array.isArray(data.providers)) {
    state.providers = data.providers;
    // Before the overlay: what the person wants is not what the daemon answers with yet.
    toolsChanged = noteRemoteTools();
    overlayProviderWants();
  }
  if (Array.isArray(data.active_models)) state.activeModels = data.active_models;
  if (Array.isArray(data.benchlm_catalog)) state.benchlmCatalog = data.benchlm_catalog;
  if (data.model_state && typeof data.model_state === "object") state.modelState = data.model_state;
  if (Array.isArray(data.usage) || (data.model_status && typeof data.model_status === "object")) {
    applyUsageSnapshot(data.usage, data.model_status);
  }

  // Reset the pinned model when it is gone (provider disconnected, removed from the provider's
  // list, marked unavailable) or cannot run a chat yet (API-only listing).
  const pinned = pinnedModel(HERE);
  if (pinned !== "auto" && state.providers.length > 0 && !canPin(state.activeModels, pinned, HERE)) {
    const owner = state.providers.find((p) => (p.models || []).some((m) => m.slug === pinned));
    if (owner && !owner.ready) {
      // Only switched off or signed out: the choice comes back together with the provider.
      state.pausedPin = pinned;
      pins.set(HERE, "auto");
    } else pinModel(HERE, "auto");
  }

  (data.connecting || []).forEach((id) => resumeConnecting(providerById(id)?.provider_id || id));
  // A phone drops the page while the person signs in elsewhere.
  if (isFirst && data.connecting?.length) openProviderCard(data.connecting[0]);

  renderConnectedDock();
  renderRemotePanel();
  // The sessions of a tool go with its sign-in, and come back with it.
  if (toolsChanged && (remoteList.tools || needsRemoteList())) loadRemoteSessions();
  renderMiniRail();
  renderModelPopover();
  renderConnectionsModal();
  renderComposerPills();
  syncStageStationStatuses();
  refreshStageIdleChrome();
  // The start page says which ones are connected.
  if (readyBefore !== readyProviders() && !state.messages.length) renderMessages();
  // The routing preview was computed against the previous model list (on a cold start that is
  // the cached subset): ask again so the composer names the model that would really run.
  if (!state.livePreviewRouting || routingInputs() !== before) scheduleLivePreview();
}

const readyProviders = () => state.providers.flatMap((p) => (p.ready ? [p.provider_id] : [])).join();

/** What of the providers and models decides who answers. */
function routingInputs() {
  const models = state.activeModels.map((m) => m.slug).sort();
  const providers = state.providers.map((p) => [p.provider_id, Boolean(p.ready), Boolean(p.installed)]);
  return JSON.stringify([models, providers, pinnedModel(HERE)]);
}

function showSdkBanner(text, isError = false) {
  const el = document.getElementById("sdk-action-banner");
  if (!el) return;
  el.style.display = "block";
  el.textContent = text;
  el.classList.toggle("is-error", !!isError);
}

/** Per-provider connect-flow status: { phase, text, error, cancel } keyed by provider id. */
const connectFlows = {};

/** What the person reads about a request that failed: the words of the service, if it has some. Without
    `res` no answer came. */
async function responseErrorText(res, fallback) {
  if (!res) return "Could not reach the Mirk service.";
  try {
    const j = await res.clone().json();
    const t = j.error || j.message || j.outcome?.message;
    if (t) return String(t);
  } catch (_) {
    /* not JSON */
  }
  return `${fallback} (HTTP ${res.status})`;
}

function setConnectFlow(pid, patch) {
  connectFlows[pid] = Object.assign(connectFlows[pid] || {}, patch);
  renderConnectionsModal();
}

const SIGN_IN_AT = { claude_code: "Claude", openai_codex: "ChatGPT", antigravity: "Google" };

/** What to do when the tool has no browser of its own: open an address, and carry a code. */
function signInStepsHtml(pid, flow) {
  if (!flow?.active || !flow.loginUrl || !(flow.asks || flow.code)) return "";
  const key = providerKey(pid);
  const at = SIGN_IN_AT[key] || "the page";
  const carry = flow.asks
    ? `<li><span>${at} then shows a code. Copy all of it and paste it here.</span>
        <form class="sdk-api-key-bar" data-sign-in-answer="${escapeHtml(pid)}">
          <input type="text" name="code" class="sdk-api-key-input" placeholder="Paste the code" aria-label="Code from ${at}"
            autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck="false" />
          <button type="submit" class="selector-pill is-solid">Finish</button>
        </form></li>`
    : `<li><span>Enter this code there:</span>
        <div class="sign-in-code"><output aria-label="Code for ${at}">${escapeHtml(flow.code)}</output>
          <button type="button" class="selector-pill" data-copy-code="${escapeHtml(flow.code)}">Copy</button></div>${
            key === "openai_codex"
              ? "<small>If ChatGPT does not take codes, turn on device code sign-in in its security settings.</small>"
              : ""
          }</li>`;
  return `<div class="sign-in-steps" role="group" aria-label="Sign in to ${at}">
      ${flow.trouble ? `<p class="is-error" role="alert">${escapeHtml(flow.trouble)}</p>` : ""}
      <ol>
        <li><span>Open ${at} and sign in.</span>
          <a class="selector-pill is-solid" href="${escapeHtml(flow.loginUrl)}" target="_blank" rel="noopener noreferrer">Open ${at}</a></li>
        ${carry}
      </ol>
    </div>`;
}

async function bringSignInCode(pid, form) {
  const field = form.elements.code;
  const text = field.value.trim();
  if (!text) return field.focus();
  const send = { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text }) };
  const res = await api(`/api/v1/providers/${encodeURIComponent(pid)}/job/answer`, send).catch(() => null);
  if (!res?.ok) return showSdkBanner(res ? await responseErrorText(res, "The code did not arrive") : "Could not reach the Mirk service.", true);
  field.value = "";
  setConnectFlow(pid, { text: "Checking the code…", ...NO_SIGN_IN });
}

const sleepMs = (ms) => new Promise((r) => setTimeout(r, ms));

/* Small, unobtrusive status toast for actions outside the Companies panel */
let toastTimer = null;
function showToast(text, isError = false) {
  let el = document.getElementById("mirk-toast");
  if (!el) {
    el = document.createElement("div");
    el.id = "mirk-toast";
    el.className = "mirk-toast";
    el.setAttribute("role", "status");
    el.setAttribute("aria-live", "polite");
    document.body.appendChild(el);
  }
  el.textContent = text;
  el.classList.toggle("is-error", !!isError);
  el.classList.add("is-visible");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove("is-visible"), 5200);
}

/* Destructive sidebar buttons take two clicks: the first turns the button into a red
   "Delete" pill, the second (within a few seconds) does it. Returns true on the second click. The
   second half of a double-click does not count: it comes before anybody can read the question. */
const DOUBLE_CLICK_MS = 500;
function armDestructive(btn, verb) {
  if (btn.classList.contains("is-confirming")) {
    if (performance.now() - btn._armedAt < DOUBLE_CLICK_MS) return false;
    clearTimeout(btn._disarmTimer);
    return true;
  }
  document.querySelectorAll(".is-confirming").forEach((b) => disarmDestructive(b));
  btn._armedAt = performance.now();
  btn.classList.add("is-confirming");
  btn.dataset.restoreTitle = btn.title;
  btn.dataset.restoreLabel = btn.getAttribute("aria-label") || "";
  btn.title = `Click again to ${verb.toLowerCase()}`;
  btn.setAttribute("aria-label", `${btn.dataset.restoreLabel} – click again to confirm`);
  if (btn.querySelector("svg")) {
    const label = document.createElement("span");
    label.className = "armed-label";
    label.textContent = verb;
    btn.prepend(label);
  } else {
    // A text button: say the confirming verb in place of its own label.
    btn.dataset.restoreText = btn.textContent;
    btn.textContent = `Confirm ${verb.toLowerCase()}`;
  }
  btn._disarmTimer = setTimeout(() => disarmDestructive(btn), 5000);
  return false;
}

function disarmDestructive(btn) {
  if (!btn || !btn.classList.contains("is-confirming")) return;
  clearTimeout(btn._disarmTimer);
  btn.classList.remove("is-confirming");
  btn.querySelector(".armed-label")?.remove();
  if (btn.dataset.restoreText !== undefined) {
    btn.textContent = btn.dataset.restoreText;
    delete btn.dataset.restoreText;
  }
  if (btn.dataset.restoreTitle !== undefined) btn.title = btn.dataset.restoreTitle;
  if (btn.dataset.restoreLabel) btn.setAttribute("aria-label", btn.dataset.restoreLabel);
}

function claudeSessionOf(thread) {
  const cmd = (thread && thread.resume_cmd) || "";
  return cmd.startsWith("claude --resume ") ? cmd.slice(16).trim() : "";
}

function renderConnectedDock() {
  const readyCompanies = state.providers.filter((p) => p.ready);
  const sub = document.getElementById("connected-count-sub");
  if (sub) {
    if (state.providers.length === 0) {
      sub.textContent = "Looking for your apps…";
    } else if (readyCompanies.length === 0) {
      sub.textContent = "Connect a provider";
    } else {
      // Real count: the models of the connected providers (not a fixed/seeded number).
      const modelCount = readyCompanies.reduce((n, p) => n + (p.models || []).length, 0);
      sub.textContent = `${readyCompanies.length} connected · ${modelCount} model${
        modelCount === 1 ? "" : "s"
      }`;
    }
  }

  const stack = document.getElementById("connected-provider-avatars");
  if (!stack) return;
  stack.innerHTML = readyCompanies
    .map((p) => {
      const b = providerBrand(p.provider_id);
      return `<span class="provider-mini-badge" title="${escapeHtml(p.company_name)} connected">${b.svg}</span>`;
    })
    .join("");
}

/* ---------- Collapsed sidebar: project monograms ---------- */

/** One floating label for the collapsed rail; it sits outside the rail so nothing clips it. */
function bindRailTooltips() {
  const rail = document.querySelector(".sidebar-mini-rail");
  if (!rail || rail.dataset.tipsBound) return;
  rail.dataset.tipsBound = "1";
  const tip = document.createElement("div");
  tip.className = "rail-tip";
  tip.setAttribute("role", "tooltip");
  tip.hidden = true;
  document.body.appendChild(tip);
  let current = null;
  const show = (el) => {
    current = el;
    const title = el.getAttribute("data-rail-tip") || "";
    const sub = el.getAttribute("data-rail-tip-sub") || "";
    // The page of a session lies over ours: only a tooltip of the system can be seen there.
    el.title = sessionPage.shown ? [title, sub].filter(Boolean).join(" · ") : "";
    if (el.title) return;
    tip.innerHTML = `<div class="rail-tip-title">${escapeHtml(title)}</div>${sub ? `<div class="rail-tip-sub">${escapeHtml(sub)}</div>` : ""}`;
    tip.hidden = false;
    const r = el.getBoundingClientRect();
    const top = Math.max(8, Math.min(window.innerHeight - tip.offsetHeight - 8, r.top + r.height / 2 - tip.offsetHeight / 2));
    tip.style.left = `${Math.round(r.right + 10)}px`;
    tip.style.top = `${Math.round(top)}px`;
  };
  const hide = () => {
    current = null;
    tip.hidden = true;
  };
  rail.addEventListener("mouseover", (ev) => {
    const el = ev.target.closest("[data-rail-tip]");
    if (el && el !== current) show(el);
    else if (!el) hide();
  });
  rail.addEventListener("mouseleave", hide);
  rail.addEventListener("focusin", (ev) => {
    const el = ev.target.closest("[data-rail-tip]");
    if (el) show(el);
  });
  rail.addEventListener("focusout", hide);
  rail.addEventListener("click", hide);
}
const RAIL_MAX_PROJECTS = 8;

/** "windows-compatibility-f2b10a" -> "WC", "mirk" -> "Mi". */
function projectMonogram(name) {
  const words = String(name || "?")
    .split(/[\s\-_.]+/)
    .filter((w) => /[\p{L}\p{N}]/u.test(w));
  if (words.length >= 2) return (words[0][0] + words[1][0]).toUpperCase();
  const w = words[0] || "?";
  return w.length > 1 ? w[0].toUpperCase() + w[1].toLowerCase() : w.toUpperCase();
}

/** A stable hue per project, so each one keeps its colour. */
function projectHue(name) {
  let h = 0;
  for (const ch of String(name)) h = (h * 31 + ch.codePointAt(0)) >>> 0;
  return h % 360;
}

/** The project has chats, but none that stands under it: archived ones, or parts of others. */
function isElsewhere(folder, cloudFolders) {
  return !folder.chat_count && (folder.is_put_away || cloudFolders.has(folder.folder_name));
}

const foldersOfCloudChats = () =>
  new Set(state.threads.filter((t) => threadOrigin(t) === "cloud").map((t) => t.folder));

/** Projects with their chat count and last activity, most recently used first. */
function railProjects() {
  const stats = new Map();
  const cloudFolders = foldersOfCloudChats();
  for (const t of state.threads) {
    if (!isMainChat(t)) continue;
    const s = stats.get(t.folder) || { count: 0, last: "" };
    s.count += 1;
    const when = t.updated_at || t.created_at || "";
    if (when > s.last) s.last = when;
    stats.set(t.folder, s);
  }
  return state.folders
    .filter((f) => stats.has(f.folder_name) || !isElsewhere(f, cloudFolders))
    .map((f, i) => {
      // The daemon knows all chats of a project, the page only the loaded ones.
      const { count, last } = stats.get(f.folder_name) || { count: 0, last: "" };
      const latest = f.updated_at > last ? f.updated_at : last;
      return { name: f.folder_name, computer: f.computer, index: i, count: Math.max(count, Number(f.chat_count) || 0), last: latest };
    })
    .sort((a, b) => (b.last > a.last ? 1 : b.last < a.last ? -1 : a.index - b.index));
}

function railWhen(iso) {
  const w = relTime(iso);
  return w === "now" ? "active now" : `${w} ago`;
}

function renderMiniRail() {
  const folderStack = document.getElementById("rail-folders-stack");
  if (folderStack) {
    const all = railProjects();
    let shown = all.slice(0, RAIL_MAX_PROJECTS);
    const active = all.find((f) => f.name === state.activeFolder);
    if (active && !shown.includes(active)) shown = [...shown.slice(0, RAIL_MAX_PROJECTS - 1), active];
    const hidden = all.length - shown.length;
    folderStack.innerHTML =
      shown
        .map((f) => {
          const isActive = f.name === state.activeFolder;
          const label = projectLabel(f.name, f.computer);
          const chats = f.count ? `${f.count} chat${f.count === 1 ? "" : "s"}${f.last ? ` · ${railWhen(f.last)}` : ""}` : "No chats yet";
          const sub = joined(f.computer, chats);
          return `
          <button type="button" class="rail-project-btn${isActive ? " is-active" : ""}" style="--h:${projectHue(f.name)}"
            data-rail-folder="${escapeHtml(f.name)}" data-rail-tip="${escapeHtml(label)}" data-rail-tip-sub="${escapeHtml(sub)}"
            aria-label="${escapeHtml(`${label}, ${sub}`)}"${isActive ? ' aria-current="true"' : ""}>${escapeHtml(projectMonogram(label))}</button>`;
        })
        .join("") +
      (hidden > 0
        ? `<button type="button" class="rail-more-btn" data-rail-more data-rail-tip="Show all projects" data-rail-tip-sub="${hidden} more" aria-label="Show all ${all.length} projects">+${hidden}</button>`
        : "");
  }

  const provStack = document.getElementById("rail-providers-stack");
  if (provStack) {
    const readyCompanies = state.providers.filter((p) => p.ready);
    provStack.innerHTML = readyCompanies
      .map((p) => {
        const b = providerBrand(p.provider_id);
        return `<button type="button" class="provider-mini-badge rail-provider-btn" data-rail-open-companies="1" data-rail-tip="${escapeHtml(
          p.company_name
        )}" data-rail-tip-sub="Connected" aria-label="${escapeHtml(p.company_name)} connected">${b.svg}</button>`;
      })
      .join("");
  }

  const activeIcon = document.getElementById("rail-active-agent-icon");
  if (activeIcon) {
    const modelName =
      state.livePreviewRouting?.selected_model_name ||
      state.messages[state.messages.length - 1]?.model_name ||
      "Mirk";
    activeIcon.innerHTML = providerBrand(modelName).svg;
  }
  // The buttons are new: they need their marks again.
  paintAttention();
}

function renderModelPopover() {
  const pop = document.getElementById("model-popover");
  if (!pop) return;

  const computer = openComputer();
  if (computer && activeModels().length === 0) {
    pop.innerHTML = `<div class="popover-notice" role="status">${escapeHtml(modelsThereNote(computer))}</div>`;
    return;
  }

  const readyProviders = state.providers.filter((p) => p.ready);
  const morseProv = state.providers.find((p) => p.provider_id === "morse_api");
  if (!computer && readyProviders.length === 0 && !morseProv) {
    pop.innerHTML = `
      <div style="padding:10px 12px;font-size:12.5px;color:var(--text-secondary);line-height:1.5;">
        No provider connected yet. Connect one and its models show up here.
      </div>
      <button type="button" class="solid-action-btn" data-open-sdk-setup="1" style="margin:4px;">
        Connect a provider
      </button>`;
    pop.querySelector("[data-open-sdk-setup]")?.addEventListener("click", () => {
      pop.classList.remove("is-open");
      openBrainModal("companies");
    });
    return;
  }

  // Scaffold once: a persistent search box (so typing is never interrupted by a re-render)
  // above a list that is re-rendered on every data change.
  if (!pop.querySelector("#model-search")) {
    pop.innerHTML = `
      <div class="model-search-wrap">
        <input id="model-search" class="model-search" type="search" autocomplete="off"
          spellcheck="false" placeholder="Search models…" aria-label="Search models"
          aria-controls="model-list" />
      </div>
      <div id="model-list" class="model-list"></div>`;
    const input = pop.querySelector("#model-search");
    input.value = state.modelSearch;
    // clicks inside the search box must not reach the window handler that closes the popover
    pop.querySelector(".model-search-wrap").addEventListener("click", (ev) => ev.stopPropagation());
    input.addEventListener("input", () => {
      state.modelSearch = input.value;
      renderModelList();
    });
    input.addEventListener("keydown", (ev) => {
      if (ev.key === "ArrowDown") {
        ev.preventDefault();
        pop.querySelector("#model-list .popover-item:not([aria-disabled='true'])")?.focus();
      }
    });
    if (!pop.dataset.kbdBound) {
      pop.dataset.kbdBound = "1";
      pop.addEventListener("keydown", (ev) => {
        if (ev.key !== "ArrowDown" && ev.key !== "ArrowUp") return;
        if (document.activeElement?.matches?.(".popover-apikey-input")) return;
        const items = Array.from(
          pop.querySelectorAll("#model-list .popover-item, #model-list .popover-more-toggle")
        );
        const i = items.indexOf(document.activeElement);
        if (i < 0) return;
        ev.preventDefault();
        if (ev.key === "ArrowDown") items[Math.min(items.length - 1, i + 1)]?.focus();
        else if (i === 0) pop.querySelector("#model-search")?.focus();
        else items[i - 1]?.focus();
      });
    }
  }
  renderModelList();
}

/* Model status helpers (source badges, availability, scores). */
const MODEL_SOURCE_BADGES = {
  live: ["Live", "is-live", "Fetched live from the provider"],
  cli_list: ["From CLI", "is-live", "The model list of your signed-in account, read from the provider's CLI"],
  cli_cache: ["From CLI", "is-cache", "Listed by the installed CLI itself (its own model menu or cache)"],
  alias: ["Alias", "is-alias", "CLI alias that resolves to the newest version"],
  fallback: ["Built-in list", "is-static", "Built-in list: not fetched live"],
  last_good: ["Last good", "is-stale", "Last successful live list (the latest refresh failed)"],
};

function formatScore(v) {
  // null / undefined / non-numeric means "no BenchLM score" -- never show it as 0.0
  if (v === null || v === undefined || v === "") return "—";
  const n = Number(v);
  return Number.isFinite(n) ? n.toFixed(1) : "—";
}

function modelAvailability(m, computer = openComputer()) {
  if (m.restricted) return "restricted";
  if (m.provider_id === "morse_api") {
    const morseProv = state.providers.find((p) => p.provider_id === "morse_api");
    if (morseProv?.ready) return "ok";
  }
  // The store knows what the accounts of this computer may use.
  if (!computer && state.modelState[m.slug]?.available === false) return "unavailable";
  if (m.runnable_via === "api") return "api_only";
  return "ok";
}

/** A model the user can pin: available, entitled, and runnable through a connected chat path. */
function isModelSelectable(m, computer = openComputer()) {
  return modelAvailability(m, computer) === "ok";
}

const TASK_CATEGORY_LABELS = {
  architecture: "Architecture",
  security_audit: "Security Scan & Fix",
  algorithms: "Algorithms",
  complex_code: "Software Engineering",
  debugging: "Debugging",
  graphics_visual: "Graphics & Drawing",
  frontend_ui: "Frontend UI",
  dev_ops: "DevOps",
  fast_edit: "Simple Coding",
  log_analysis: "Log Analysis",
  boilerplate: "Boilerplate",
};

function formatTaskCategory(cat) {
  return TASK_CATEGORY_LABELS[cat] || "";
}

function isDedicatedJudgeModel(m) {
  const key = `${m?.slug || ""} ${m?.api_model_id || ""} ${m?.name || ""}`.toLowerCase();
  return key.includes("fable");
}

function discoveryNotice(prov) {
  if (prov.provider_id === "morse_api" && !prov.ready) {
    return null;
  }
  // An older CLI that cannot list the account's models: the built-in list is shown instead.
  if (prov.model_hint && prov.discovery?.source !== "cli_list") {
    return { cls: "is-warn", text: `Update ${prov.company_name} CLI to list all models`, title: prov.model_hint };
  }
  const d = prov.discovery;
  if (!d) return null;
  switch (d.error_kind) {
    case "unauthorized":
      return { cls: "is-error", text: "API key rejected (401/403): showing the previous list" };
    case "rate_limited":
      return { cls: "is-warn", text: "Rate limited by the provider: showing the previous list" };
    case "network":
    case "http":
      return { cls: "is-warn", text: "Provider unreachable: showing the previous list" };
    case "parse":
      return { cls: "is-warn", text: "Unreadable provider response: showing the previous list" };
    default:
      break;
  }
  if (d.source === "fallback") return { cls: "is-warn", text: "Built-in list, not fetched live" };
  return null;
}

const LOCK_ICON_SVG = `<svg class="model-lock-svg" width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>`;
const CHECK_ICON_SVG = `<svg class="model-check-svg" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12"/></svg>`;

function renderSingleModelItem(m, brandSvg, prov = null) {
  const needsApiKey = !!(prov && prov.provider_id === "morse_api" && !prov.ready);
  if (needsApiKey) {
    const pendingSelected = state.pendingApiKeyModelId === m.api_model_id;
    const tip = [m.api_model_id, m.description, "Paste your Morse API key (sk_morse_...) above to unlock"]
      .filter(Boolean)
      .join(" · ");
    return `
      <button type="button" class="popover-item model-row ${pendingSelected ? "is-selected" : ""}"
        data-needs-apikey="morse_api"
        data-pending-api-id="${escapeHtml(m.api_model_id)}"
        data-pending-model-name="${escapeHtml(m.name)}"
        title="${escapeHtml(tip)}">
        <span class="model-row-main">
          <span class="model-row-icon">${brandSvg}</span>
          <span class="model-label">${escapeHtml(m.name)}</span>
        </span>
        <span class="model-right">
          <span class="model-unavail-pill">${pendingSelected ? "Enter key ↑" : "API key"}</span>
        </span>
      </button>`;
  }

  const st = (!openComputer() && state.modelStatus[m.slug]) || null;
  const exhausted = !!st?.exhausted;
  const avail = modelAvailability(m);
  const disabled = exhausted || avail !== "ok";
  const selected = state.modelOverride === m.slug;

  let inlineTag = "";
  if (!disabled) {
    if (isDedicatedJudgeModel(m)) {
      inlineTag = `<span class="model-micro-tag" title="Reserved as Judge in Auto mode; click to pin">Judge</span>`;
    } else if (m.deprecated) {
      inlineTag = `<span class="model-micro-tag">Legacy</span>`;
    } else if (m.source === "alias") {
      inlineTag = `<span class="model-micro-tag">Alias</span>`;
    }
  }

  let rightHtml = "";
  if (avail === "restricted" || avail === "unavailable" || avail === "api_only") {
    rightHtml = `<span class="model-unavail-pill">${LOCK_ICON_SVG}Unavailable</span>`;
  } else if (exhausted) {
    const label = st.resets_at ? `Resets ${formatResetTime(st.resets_at)}` : "Unavailable";
    rightHtml = `<span class="model-unavail-pill">${escapeHtml(label)}</span>`;
  } else {
    const hasScore = m.overall_score !== null && m.overall_score !== undefined && m.overall_score !== "";
    const pctTag =
      st && typeof st.remaining_pct === "number"
        ? `<span class="model-quota-pct">${Math.round(st.remaining_pct)}%</span>`
        : "";
    const scoreTag = hasScore
      ? `<span class="model-score" title="BenchLM overall score">${formatScore(m.overall_score)}</span>`
      : "";
    rightHtml = `${pctTag}${scoreTag}${selected ? CHECK_ICON_SVG : ""}`;
  }

  const tip = exhausted
    ? `${st.reason || "Usage limit reached"}${st.resets_at ? ` · resets ${formatResetTime(st.resets_at)}` : ""}`
    : [
        m.api_model_id,
        avail === "restricted"
          ? m.restriction_reason || "Unavailable on current account"
          : avail === "api_only"
            ? "Listed via API; CLI chat transport not available"
            : null,
        m.description,
      ]
        .filter(Boolean)
        .join(" · ");

  const unavailNotice = disabled
    ? `data-restricted-notice="${escapeHtml(
        `${m.name}: ${
          exhausted
            ? st.reason || "Usage limit reached"
            : m.restriction_reason || "Unavailable on current account"
        }`
      )}"`
    : "";

  return `
    <button type="button" class="popover-item model-row ${selected ? "is-selected" : ""} ${
      disabled ? "is-unavailable" : m.deprecated || m.snapshot ? "is-muted" : ""
    }" data-model-pick="${escapeHtml(m.slug)}" ${disabled ? 'aria-disabled="true"' : ""} ${
      selected ? 'aria-current="true"' : ""
    } ${unavailNotice} title="${escapeHtml(tip)}">
      <span class="model-row-main">
        <span class="model-row-icon">${brandSvg}</span>
        <span class="model-label">${escapeHtml(m.name)}</span>
        ${inlineTag}
      </span>
      <span class="model-right">${rightHtml}</span>
    </button>`;
}

function summarizeMoreModels(moreModels) {
  const names = moreModels
    .slice(0, 3)
    .map((m) => String(m.name || "").replace(/^Claude\s+/i, ""))
    .filter(Boolean);
  return names.length > 0 ? names.join(", ") + (moreModels.length > 3 ? "…" : "") : "";
}

function renderModelList() {
  const list = document.getElementById("model-list");
  if (!list) return;
  const q = state.modelSearch.trim().toLowerCase();
  const computer = openComputer();
  const readyProviders = state.providers.filter((p) => p.ready);
  const listedProviders = computer
    ? toolsWithModels(activeModels())
    : state.providers.filter((p) => p.ready || p.provider_id === "morse_api");

  const selectable = activeModels().filter((m) => isModelSelectable(m)).length;
  const autoSelected = state.modelOverride === "auto";
  let html = `
    ${computer ? `<div class="popover-notice">Models on ${escapeHtml(computer)}</div>` : ""}
    <button type="button" class="popover-item model-row model-row-auto ${
      autoSelected ? "is-selected" : ""
    }" data-model-pick="auto" ${autoSelected ? 'aria-current="true"' : ""} title="Automatically routes each prompt to the optimal connected model">
      <span class="model-row-main">
        <span class="model-auto-spark" aria-hidden="true">✦</span>
        <span class="model-label">Auto</span>
        <span class="model-micro-tag">Recommended</span>
      </span>
      <span class="model-right">
        <span class="model-score">${selectable}</span>
        ${autoSelected ? CHECK_ICON_SVG : ""}
      </span>
    </button>`;

  let shown = 0;
  listedProviders.forEach((prov) => {
    const b = providerBrand(prov.provider_id);
    const isMorse = prov.provider_id === "morse_api";
    const models = (prov.models || []).filter((m) => {
      if (!q) return true;
      return [m.name, m.api_model_id, m.slug, m.description, m.restriction_reason, prov.company_name]
        .some((s) => String(s || "").toLowerCase().includes(q));
    });
    if (models.length === 0 && !isMorse) return;

    const notice = discoveryNotice(prov);
    const limitLine = computer ? "" : providerLimitLine(prov.provider_id);
    const limitTitle = computer ? "" : providerLimitTitle(prov.provider_id);
    const flow = connectFlows[prov.provider_id];
    const showKeyBar = isMorse && (!prov.ready || !!state.popoverKeyOpen[prov.provider_id]);
    const keyToggleHtml = isMorse && prov.ready
      ? `<button type="button" class="popover-key-chip" data-popover-key-toggle="${escapeHtml(
          prov.provider_id
        )}" title="${escapeHtml(prov.api_key_prefix || "Manage Morse API key")}">${
          showKeyBar ? "Close" : "API key"
        }</button>`
      : "";

    html += `<div class="popover-group-label">
      <span>${escapeHtml(prov.company_name)}${
        prov.has_api_key || isMorse ? " · API" : ""
      }</span>
      <span class="model-group-count" style="display:inline-flex;align-items:center;gap:5px;" title="${escapeHtml(limitTitle)}">
        ${
          isMorse && !prov.ready
            ? "Paste API key"
            : limitLine || models.length
        }
        ${keyToggleHtml}
      </span>
    </div>`;

    if (showKeyBar) {
      const busy = !!(flow && flow.active);
      html += `
        <div class="popover-apikey-bar" data-stop-popover-close="1">
          <input type="password" class="popover-apikey-input"
            data-popover-apikey-input="${escapeHtml(prov.provider_id)}"
            placeholder="Paste Morse API key (sk_morse_...)"
            autocomplete="off" spellcheck="false" aria-label="Morse API key"
            ${busy ? "disabled" : ""} />
          <button type="button" class="popover-apikey-btn"
            data-popover-save-apikey="${escapeHtml(prov.provider_id)}"
            ${busy ? "disabled" : ""}>${busy ? "…" : prov.authenticated ? "Save" : "Connect"}</button>
        </div>`;
      if (flow && flow.error && flow.text) {
        html += `<div class="popover-notice is-error" role="status">${escapeHtml(flow.text)}</div>`;
      }
    }

    if (notice) {
      html += `<div class="popover-notice ${notice.cls}" role="status"${
        notice.title ? ` title="${escapeHtml(notice.title)}"` : ""
      }>${escapeHtml(notice.text)}</div>`;
    }

    const primaryModels = q ? models : models.filter((m) => !m.more_models);
    const moreModels = q ? [] : models.filter((m) => m.more_models);

    if (primaryModels.length === 0 && moreModels.length > 0) {
      moreModels.forEach((m) => {
        shown++;
        html += renderSingleModelItem(m, b.svg, prov);
      });
      return;
    }

    primaryModels.forEach((m) => {
      shown++;
      html += renderSingleModelItem(m, b.svg, prov);
    });

    if (moreModels.length > 0) {
      shown += moreModels.length;
      const selectedInMore = moreModels.some((m) => m.slug === state.modelOverride);
      const isOpen = !!state.moreModelsOpen[prov.provider_id] || selectedInMore;
      const preview = summarizeMoreModels(moreModels);
      html += `
        <button type="button" class="popover-more-toggle ${isOpen ? "is-open" : ""}"
          data-more-toggle="${escapeHtml(prov.provider_id)}"
          aria-expanded="${isOpen ? "true" : "false"}"
          title="${escapeHtml(preview ? `Includes ${preview}` : "Show additional models")}">
          <span class="popover-more-left">
            <span class="popover-more-chevron" aria-hidden="true">${isOpen ? "▾" : "▸"}</span>
            <span class="popover-more-title">More models</span>
          </span>
          <span class="model-group-count">${moreModels.length}</span>
        </button>`;
      if (isOpen) {
        html += `<div class="popover-more-list">`;
        moreModels.forEach((m) => {
          html += renderSingleModelItem(m, b.svg, prov);
        });
        html += `</div>`;
      }
    }
  });

  if (!computer && readyProviders.filter((p) => p.provider_id !== "morse_api").length === 0 && !q) {
    html += `
      <div style="padding:6px 6px 2px;border-top:1px solid var(--border-subtle);margin-top:4px;">
        <button type="button" class="popover-more-toggle" data-popover-open-providers="1">
          <span class="popover-more-left">
            <span class="popover-more-title">Connect Claude, Gemini, Codex, Antigravity…</span>
          </span>
          <span class="model-group-count">↗</span>
        </button>
      </div>`;
  }

  if (q && shown === 0) {
    html += `<div class="popover-notice" role="status">No model matches “${escapeHtml(
      state.modelSearch.trim()
    )}”.</div>`;
  }

  const restoreTyped = keepTypedFields(list);
  list.innerHTML = html;
  restoreTyped();

  list.querySelectorAll("[data-stop-popover-close]").forEach((bar) => {
    bar.addEventListener("click", (ev) => ev.stopPropagation());
  });
  list.querySelectorAll("[data-popover-key-toggle]").forEach((btn) => {
    btn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const pid = btn.getAttribute("data-popover-key-toggle");
      if (!pid) return;
      state.popoverKeyOpen[pid] = !state.popoverKeyOpen[pid];
      renderModelList();
      if (state.popoverKeyOpen[pid]) {
        list.querySelector(`[data-popover-apikey-input="${CSS.escape(pid)}"]`)?.focus();
      }
    });
  });
  list.querySelectorAll("[data-popover-save-apikey]").forEach((btn) => {
    btn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const pid = btn.getAttribute("data-popover-save-apikey");
      const inp = list.querySelector(`[data-popover-apikey-input="${CSS.escape(pid)}"]`);
      submitProviderApiKey(pid, inp?.value || "", { fromPopover: true });
    });
  });
  list.querySelectorAll("[data-popover-apikey-input]").forEach((inp) => {
    inp.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") {
        ev.preventDefault();
        ev.stopPropagation();
        const pid = inp.getAttribute("data-popover-apikey-input");
        submitProviderApiKey(pid, inp.value || "", { fromPopover: true });
      }
    });
  });
  list.querySelectorAll("[data-needs-apikey]").forEach((btn) => {
    btn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const pid = btn.getAttribute("data-needs-apikey");
      const apiId = btn.getAttribute("data-pending-api-id");
      const name = btn.getAttribute("data-pending-model-name") || "this model";
      state.pendingApiKeyModelId = apiId;
      state.popoverKeyOpen[pid] = true;
      renderModelList();
      list.querySelector(`[data-popover-apikey-input="${CSS.escape(pid)}"]`)?.focus();
      showToast(`Paste your Morse API key (sk_morse_...) above to use ${name}.`);
    });
  });
  list.querySelector("[data-popover-open-providers]")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    document.getElementById("model-popover")?.classList.remove("is-open");
    openBrainModal("companies");
  });
  list.querySelectorAll("[data-more-toggle]").forEach((btn) => {
    btn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const pid = btn.getAttribute("data-more-toggle");
      if (!pid) return;
      state.moreModelsOpen[pid] = !state.moreModelsOpen[pid];
      renderModelList();
    });
  });
  list.querySelectorAll("[data-model-pick]").forEach((btn) => {
    btn.addEventListener("click", (ev) => {
      if (btn.getAttribute("aria-disabled") === "true") {
        ev.stopPropagation();
        const notice = btn.getAttribute("data-restricted-notice");
        if (notice) showToast(notice);
        return;
      }
      pinModel(computer, btn.getAttribute("data-model-pick"));
      const model = activeModels().find((m) => m.slug === state.modelOverride);
      if (!computer) state.pausedPin = null;
      if (model?.supports_effort === false) {
        state.effortOverride = "auto";
        saveEffortChoice();
      }
      document.getElementById("model-popover")?.classList.remove("is-open");
      renderComposerPills();
      updateLivePreview();
      document.getElementById("composer-input")?.focus({ preventScroll: true });
    });
  });
}

/* ---------- What the chats used, and the token saver ---------- */
function shortCount(n) {
  const value = Math.max(0, Number(n) || 0);
  if (value < 1000) return String(Math.round(value));
  // 999,950 and more would read "1000K".
  const [size, unit] = value < 999_500 ? [value / 1000, "K"] : [value / 1e6, "M"];
  return `${size < 10 ? size.toFixed(1).replace(/\.0$/, "") : Math.round(size)}${unit}`;
}

function tokensLine(sums) {
  return `${shortCount(sums.fresh)} read · ${shortCount(sums.cached)} from cache · ${shortCount(sums.output)} written`;
}

let chatTokensSeq = 0;
async function loadChatTokens() {
  const threadId = state.activeThreadId;
  const seq = ++chatTokensSeq;
  if (state.chatTokens?.thread_id !== threadId) state.chatTokens = null;
  if (!threadId) return showChatTokens();
  try {
    const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/tokens`);
    const data = res.ok ? await res.json() : null;
    if (seq !== chatTokensSeq) return;
    if (data) state.chatTokens = { ...data, thread_id: threadId };
  } catch (_) {
    /* the numbers are an extra */
  }
  showChatTokens();
}

/** Fills in the numbers; the messages themselves are not drawn again for them. */
function showChatTokens() {
  const tokens = state.chatTokens?.thread_id === state.activeThreadId ? state.chatTokens : null;
  document.querySelectorAll("[data-tokens-of]").forEach((el) => {
    const sums = tokens?.messages?.[el.dataset.tokensOf];
    const text = sums ? `${shortCount(sums.fresh + sums.cached + sums.output)} tokens` : "";
    if (el.textContent === text) return;
    el.textContent = text;
    el.title = sums ? `${tokensLine(sums)}. What comes from the cache costs far less.` : "";
  });
  const box = document.getElementById("saver-chat");
  if (!box) return;
  box.hidden = !tokens?.total?.calls;
  if (box.hidden) return;
  const context = tokens.context ? `<div><span>Memory of this chat</span><strong>${shortCount(tokens.context)}</strong></div>` : "";
  box.innerHTML = `${context}<div><span>Used by this chat</span><strong>${shortCount(tokens.total.fresh + tokens.total.cached + tokens.total.output)}</strong></div>`;
}

const PURPOSES = { answer: "Answers", step: "Steps of several models", review: "Judge", rework: "Corrections" };

async function loadTokenReport() {
  const box = document.getElementById("token-report");
  if (!box) return;
  let report = null;
  let work;
  try {
    const res = await api("/api/v1/tokens?days=30", {}, { patient: true });
    if (res.ok) ({ report, work } = await res.json());
  } catch (_) {
    /* the numbers are an extra */
  }
  if (report) box.innerHTML = tokenReportHtml(report, work);
  box.hidden = !report?.total?.calls;
}

/** A length of time in words. */
function roughTime(ms) {
  if (ms < 9950) return `${(ms / 1000).toFixed(1).replace(/\.0$/, "")} s`;
  const seconds = Math.round(ms / 1000);
  const minutes = Math.floor(seconds / 60);
  if (!minutes) return `${seconds} s`;
  if (minutes < 60) return seconds % 60 ? `${minutes} min ${seconds % 60} s` : `${minutes} min`;
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

/** How long the answers took, what Auto did and what the Judge did. A number that is not known is left out. */
function workHtml(work) {
  const answers = (n) => `${n} ${n === 1 ? "answer" : "answers"}`;
  const known = (value, text) => (Number.isFinite(value) ? [text(roughTime(value))] : []);
  const models = (work?.models || []).slice(0, 5).map((m) => {
    const times = [
      ...known(m.first_ms, (t) => `first sign after ${t}`),
      ...known(m.done_ms, (t) => `done after ${t}`),
    ];
    return `<li><b>${escapeHtml(m.name)}</b> · ${[...times, answers(m.answers)].join(" · ")}</li>`;
  });
  const lines = [];
  if (work?.chosen) {
    const changed = work.changed ? `changed the model in ${work.changed} of` : "never changed the model in";
    lines.push(`Auto ${changed} ${answers(work.chosen)}.`);
  }
  const judge = work?.judge;
  if (judge?.answers) {
    const did = [
      ...known(judge.check_ms, (t) => `took about ${t} per answer`),
      ...(judge.tokens ? [`used ${judge.at_least ? "at least " : ""}${shortCount(judge.tokens)} tokens`] : []),
    ];
    const cost = did.length ? `. With the corrections this ${did.join(" and ")}` : "";
    const corrected = judge.corrected ? answers(judge.corrected) : "No answer";
    lines.push(`The Judge read ${answers(judge.answers)}${cost}. ${corrected} ${judge.corrected > 1 ? "were" : "was"} corrected.`);
  }
  if (!models.length && !lines.length) return "";
  const times = models.length
    ? `<ul aria-label="How long answers take">${models.join("")}</ul><p>Half of the answers were faster than these times.</p>`
    : "";
  return `<div class="token-work">${times}${lines.map((line) => `<p>${line}</p>`).join("")}</div>`;
}

function tokenReportHtml(report, work) {
  const { total } = report;
  const read = total.fresh + total.cached;
  const all = (sums) => sums.fresh + sums.cached + sums.output;
  const most = Math.max(1, all(total));
  const rows = (list, name) =>
    list
      .slice(0, 5)
      .map((row) => {
        const share = Math.round((all(row) * 100) / most);
        return `<li title="${escapeHtml(tokensLine(row))}"><span class="token-name">${escapeHtml(name(row.name))}</span><span class="token-bar" aria-hidden="true"><i style="width:${share}%"></i></span><span class="token-share">${shortCount(all(row))}</span></li>`;
      })
      .join("");
  const cachedPart = read ? Math.round((total.cached * 100) / read) : 0;
  return `<header><h3>Token use</h3><span>Last 30 days, chats in Mirk</span></header>
    <dl>
      <div><dt>Read at full price</dt><dd>${shortCount(total.fresh)}</dd></div>
      <div><dt>From cache</dt><dd>${shortCount(total.cached)} <small>${cachedPart}%</small></dd></div>
      <div><dt>Written</dt><dd>${shortCount(total.output)}</dd></div>
    </dl>
    <div class="token-lists">
      <ul aria-label="What for">${rows(report.by_purpose, (n) => PURPOSES[n] || n)}</ul>
      <ul aria-label="Models">${rows(report.by_model, (n) => n)}</ul>
    </div>
    <p>What comes from the cache costs far less. Tools that do not tell Mirk their numbers are missing here.</p>
    ${workHtml(work)}`;
}

/* ---------- Real usage limits (per company / per model) ---------- */
/** `look`: the person looks at the limits, so Mirk asks the tools again when what it knows is old. */
async function loadUsage(force = false, look = false) {
  if (!force && !look && Date.now() - state.usageFetchedAt < 45000) return;
  state.usageFetchedAt = Date.now();
  try {
    const query = force ? "?force=1" : look ? "?look=1" : "";
    const res = await api(`/api/v1/providers/usage${query}`, {}, { patient: true });
    if (!res.ok) return;
    const data = await res.json();
    applyUsageSnapshot(data.usage, data.model_status);
    renderModelPopover();
    renderConnectionsModal();
  } catch (_) {
    /* keep last known limits */
  }
}

function formatResetTime(unixSecs) {
  const d = new Date(unixSecs * 1000);
  const now = new Date();
  const hm = d.toLocaleTimeString("en-US", { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === now.toDateString()) return hm;
  const day = d.toLocaleDateString("en-US", { day: "numeric", month: "short" });
  return `${day} ${hm}`;
}

const percentLeft = (w) => Math.max(0, Math.round(100 - w.used_percent));

/** All limits of a provider with their ends, or why there are none: the title of its line. Not escaped. */
function providerLimitTitle(providerId) {
  const u = state.usage.find((x) => x.provider_id === providerId);
  if (!u?.windows?.length) return u?.note || "";
  const ends = (w) => (w.resets_at ? `, resets ${formatResetTime(w.resets_at)}` : "");
  const lines = u.windows.map((w) => `${w.label} ${percentLeft(w)}% left${ends(w)}`);
  return [...lines, `As of ${formatResetTime(u.fetched_at)}`].join("\n");
}

function providerLimitLine(providerId) {
  const u = state.usage.find((x) => x.provider_id === providerId);
  if (!u) return "";
  if (u.unlimited) return providerId === "morse_api" ? "Unlimited" : "";
  const parts = [];
  if (typeof u.balance_usd === "number" && Number.isFinite(u.balance_usd) && u.balance_usd > 0) {
    parts.push(`$${u.balance_usd.toFixed(2)}`);
  }
  const windows = u.windows || [];
  let shown = windows.filter((w) => !w.scope);
  if (!shown.length) {
    // Every group of models has its own limits: of each the one that ends first.
    const tightest = new Map();
    windows.forEach((w) => {
      const other = tightest.get(w.scope);
      if (!other || w.used_percent > other.used_percent) tightest.set(w.scope, w);
    });
    shown = [...tightest.values()];
  }
  shown.forEach((w) => parts.push(`${escapeHtml(w.label)} ${percentLeft(w)}%`));
  return parts.join(" · ");
}

const editingApiKeyProviders = {};

async function submitProviderApiKey(pid, rawKey, opts = {}) {
  const key = String(rawKey || "").trim();
  if (!key) {
    const msg = "Paste your Morse API key (sk_morse_...) first.";
    if (opts.fromPopover) showToast(msg, true);
    else showSdkBanner(msg, true);
    return;
  }
  setConnectFlow(pid, { active: true, error: false, phase: "Verifying…", text: "Validating API key and loading live models…" });
  renderModelPopover();
  try {
    const res = await api(`/api/v1/providers/${encodeURIComponent(pid)}/api-key`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ api_key: key }),
    }, { patient: true });
    if (!res.ok) {
      const errMsg = await responseErrorText(res, "API key verification failed");
      setConnectFlow(pid, { active: false, error: true, phase: "", text: errMsg });
      renderModelPopover();
      if (opts.fromPopover) showToast(errMsg, true);
      else showSdkBanner(errMsg, true);
      return;
    }
    const data = await res.json();
    editingApiKeyProviders[pid] = false;
    state.popoverKeyOpen[pid] = false;
    setConnectFlow(pid, { active: false, error: false, phase: "Connected", text: "" });
    applyProvidersPayload(data);

    // If connected from the Models dropdown (or a pending Morse model was clicked), select it immediately!
    const desiredApiId =
      state.pendingApiKeyModelId ||
      (opts.fromPopover && pinnedModel(HERE) === "auto"
        ? "deepseek/deepseek-v4.1-flash-1017-abliterated"
        : null);
    state.pendingApiKeyModelId = null;
    if (desiredApiId) {
      const target = state.activeModels.find(
        (m) => m.provider_id === pid && m.api_model_id === desiredApiId && isModelSelectable(m, HERE)
      );
      if (target) {
        pinModel(HERE, target.slug);
        renderModelPopover();
        renderComposerPills();
      }
    }

    if (opts.fromPopover) {
      showToast(data.message || "Morse API key connected.");
    } else {
      showSdkBanner(data.message || "API key connected.");
    }
    await loadWorkflowDrawer();
    await updateLivePreview();
  } catch (e) {
    const msg = `Could not connect API key: ${e?.message || e}`;
    setConnectFlow(pid, { active: false, error: true, phase: "", text: msg });
    renderModelPopover();
    if (opts.fromPopover) showToast(msg, true);
    else showSdkBanner(msg, true);
  }
}

async function removeProviderApiKey(pid) {
  try {
    const res = await api(`/api/v1/providers/${encodeURIComponent(pid)}/api-key`, {
      method: "DELETE",
    });
    if (!res.ok) {
      showSdkBanner(await responseErrorText(res, "Could not remove API key"), true);
      return;
    }
    const data = await res.json();
    editingApiKeyProviders[pid] = false;
    state.popoverKeyOpen[pid] = false;
    setConnectFlow(pid, { active: false, error: false, phase: "", text: "" });
    applyProvidersPayload(data);
    showSdkBanner("API key removed. Your Morse chat history is kept.");
    await updateLivePreview();
  } catch (_) {
    showSdkBanner("Could not reach the Mirk service.", true);
  }
}

/* The settings window holds thousands of elements: draw it when it is open, not on every update. */
function isBrainTabOpen(tab) {
  return (
    !!document.getElementById("brain-modal-backdrop")?.classList.contains("is-open") &&
    !!document.querySelector(`[data-mtab="${tab}"]`)?.classList.contains("is-active")
  );
}

let lastConnectionsHtml = "";
/** The provider whose card can take the focus, because something outside points to it. */
let pointedProvider = null;

/** Shown until the first check of this computer is done, so the list is never just empty. */
const PROVIDERS_LOADING_HTML = `
  <p class="sdk-loading-note" role="status">Looking for Claude Code, Codex, Antigravity, Gemini and Ollama on ${HERE_NAME}…</p>
  ${'<div class="sdk-loading-card" aria-hidden="true"><i></i><span></span></div>'.repeat(4)}`;

function renderConnectionsModal(remote) {
  if (isBrainTabOpen("bench")) renderBenchTable();
  if (!isBrainTabOpen("companies")) return;
  renderComputers();
  const list = document.getElementById("companies-toggle-list");

  if (list && state.providers.length === 0) {
    if (lastConnectionsHtml !== PROVIDERS_LOADING_HTML) list.innerHTML = lastConnectionsHtml = PROVIDERS_LOADING_HTML;
  } else if (list) {
    const rows = remote || remoteRows();
    const html = state.providers
      .map((p) => {
        const b = providerBrand(p.provider_id);
        // The rest of the app also speaks of Codex, so its card must be found under that name.
        const cardName = providerKey(p.provider_id) === "openai_codex" ? `${p.company_name} (Codex)` : p.company_name;
        const isApiKeyProvider = p.provider_id === "morse_api";
        const isOllama = p.provider_id === "ollama_local";
        const setup = setupLabel(p.provider_id);
        const badgeHtml = p.ready
          ? '<span class="sdk-status-badge is-ok"><i class="status-dot" aria-hidden="true"></i>Connected</span>'
          : setup
            ? `<span class="sdk-status-badge">${escapeHtml(setup)}</span>`
            : isOllama && !p.installed
              ? '<span class="sdk-status-badge">Optional</span>'
              : "";
        // The three things that make a provider usable, always in the same order. The sign-in comes
        // from the tri-state `auth_state` (the server never sends who is signed in).
        const facts = [];
        if (!isApiKeyProvider) facts.push(p.installed ? ["ok", "Installed"] : ["no", "Not installed"]);
        if (isApiKeyProvider) facts.push(p.authenticated ? ["ok", "API key saved"] : ["no", "No API key"]);
        else if (p.installed && !isOllama) {
          facts.push(
            p.auth_state === "unknown"
              ? ["warn", "Sign-in unknown"]
              : p.authenticated
                ? ["ok", "Signed in"]
                : ["warn", p.needs_setup ? "Needs one-time setup" : "Not signed in"]
          );
        }
        if (isApiKeyProvider ? p.authenticated : p.installed) facts.push(p.enabled ? ["ok", "On"] : ["no", "Off"]);
        const factsHtml = `<ul class="sdk-facts">${facts
          .map(
            ([tone, text]) =>
              `<li class="is-${tone}">${tone === "ok" ? CHECK_ICON_SVG : '<i aria-hidden="true"></i>'}${text}</li>`
          )
          .join("")}${
          p.desktop_app ? `<li class="is-aside" title="${escapeHtml(p.desktop_app)}">Desktop app found</li>` : ""
        }</ul>`;

        const flow = connectFlows[p.provider_id];
        const pidAttr = escapeHtml(p.provider_id);
        let controlsHtml = "";
        let apiKeyFormHtml = "";

        if (isApiKeyProvider) {
          const hasKey = p.authenticated || p.has_api_key;
          const showKeyInput = !p.authenticated || !!editingApiKeyProviders[p.provider_id];
          if (flow && flow.active) {
            controlsHtml = `<button type="button" class="selector-pill is-busy" disabled>${escapeHtml(flow.phase || "Verifying…")}</button>`;
          } else if (hasKey) {
            controlsHtml = `
              <div style="display:flex;align-items:center;gap:6px;">
                ${
                  p.authenticated
                    ? `<button type="button" class="mini-sync-pill" data-edit-apikey="${pidAttr}" title="Replace Morse API key">${showKeyInput ? "Cancel" : "Change key"}</button>`
                    : ""
                }
                <button type="button" class="mini-sync-pill" data-clear-apikey="${pidAttr}" title="Remove saved Morse API key">Remove</button>
                ${providerSwitchHtml(p)}
              </div>`;
          } else {
            controlsHtml = `
              <a class="mini-sync-pill" href="https://console.trymorse.ai" target="_blank" rel="noopener noreferrer" style="text-decoration:none;">Get API key ↗</a>`;
          }
          if (showKeyInput && !(flow && flow.active)) {
            apiKeyFormHtml = `
              <div class="sdk-api-key-bar">
                <input type="password" class="sdk-api-key-input" data-apikey-input="${pidAttr}" placeholder="Paste Morse API key (sk_morse_...)" autocomplete="off" spellcheck="false" aria-label="Morse API key" />
                <button type="button" class="selector-pill" style="background:var(--btn-solid-bg);color:var(--btn-solid-fg);border:none;height:30px;" data-save-apikey="${pidAttr}">Connect</button>
              </div>`;
          }
        } else if (flow && flow.active) {
          controlsHtml = `
            <div style="display:flex;align-items:center;gap:6px;">
              <button type="button" class="selector-pill is-busy" disabled>${escapeHtml(flow.phase)}</button>
              <button type="button" class="selector-pill" data-sdk-cancel="${pidAttr}">Cancel</button>
            </div>`;
        } else if (!p.installed || !p.authenticated || p.needs_setup) {
          const label = flow && flow.error ? "Try again" : "Connect";
          controlsHtml = `
            <div style="display:flex;align-items:center;gap:6px;">
              <button type="button" class="selector-pill" style="background:var(--btn-solid-bg);color:var(--btn-solid-fg);border:none;" data-sdk-connect="${pidAttr}">
                ${label}
              </button>
              ${p.installed ? '<button type="button" class="selector-pill" data-sdk-verify="1">Verify</button>' : ""}
              ${p.installed ? providerSwitchHtml(p) : ""}
            </div>`;
        } else {
          controlsHtml = `
            <div style="display:flex;align-items:center;gap:8px;">
              <button type="button" class="mini-sync-pill" data-sdk-connect="${pidAttr}" data-sdk-relogin="1" title="Refresh or switch account">Reconnect</button>
              ${providerSwitchHtml(p)}
            </div>`;
        }
        const signInSteps = signInStepsHtml(p.provider_id, flow);
        const flowLine = signInSteps || !flow?.text
          ? signInSteps
          : `<div class="sdk-flow-line ${flow.error ? "is-error" : ""}" role="status" style="font-size:11.5px;margin-top:6px;color:${
              flow.error ? "var(--danger, #e5484d)" : "var(--text-muted)"
            };">${escapeHtml(flow.text)}${
              flow.manual ? ` <code class="sdk-flow-cmd">${escapeHtml(flow.manual)}</code>` : ""
            }${
              flow.loginUrl
                ? ` <a href="${escapeHtml(flow.loginUrl)}" target="_blank" rel="noopener noreferrer">Open sign-in page</a>`
                : ""
            }</div>`;
        const historyHtml =
          p.ready && !isApiKeyProvider && !(flow && flow.active)
            ? `<button type="button" class="mini-sync-pill" data-sdk-history="${pidAttr}" title="Delete the chats Mirk imported from ${escapeHtml(
                p.company_name
              )} (original files are not touched)">Remove imported chats</button>`
            : "";

        // Only a connected provider's models are real choices; a not-installed provider's
        // static list is noise until it is connected.
        const models = p.ready && Array.isArray(p.models) ? p.models : [];
        const chip = (m) => {
          const st = state.modelStatus[m.slug];
          const exhausted = !!st?.exhausted;
          const avail = modelAvailability(m, HERE);
          const unavail = exhausted || avail !== "ok";
          const tip = [
            m.api_model_id,
            exhausted
              ? st.reason || "Usage limit reached"
              : avail !== "ok"
                ? m.restriction_reason || "Unavailable on current account"
                : null,
            m.description,
          ]
            .filter(Boolean)
            .join(" · ");
          const cls = unavail
            ? "sdk-model-chip is-unavailable"
            : m.deprecated
              ? "sdk-model-chip is-legacy"
              : "sdk-model-chip";
          return `<span class="${cls}" title="${escapeHtml(tip)}">${unavail ? LOCK_ICON_SVG : ""}${escapeHtml(
            m.name
          )}</span>`;
        };
        const primaryChips = models.filter((m) => !m.more_models);
        const moreChips = models.filter((m) => m.more_models);
        let modelsPreview = "";
        if (models.length > 0) {
          if (moreChips.length > 0 && primaryChips.length > 0) {
            modelsPreview = `<details class="company-sdk-models-more">
              <summary><div class="company-sdk-models">${primaryChips.map(chip).join("")}<span class="sdk-model-chip is-more">${
                moreChips.length
              } more</span></div></summary>
              <div class="company-sdk-models">${moreChips.map(chip).join("")}</div>
            </details>`;
          } else if (models.length <= 6) {
            modelsPreview = `<div class="company-sdk-models">${models.map(chip).join("")}</div>`;
          } else {
            modelsPreview = `<details class="company-sdk-models-more">
              <summary><div class="company-sdk-models">${models.slice(0, 6).map(chip).join("")}<span class="sdk-model-chip is-more">${
                models.length - 6
              } more</span></div></summary>
              <div class="company-sdk-models">${models.slice(6).map(chip).join("")}</div>
            </details>`;
          }
        }
        const unavailCount = models.filter(
          (m) => modelAvailability(m, HERE) !== "ok" || !!state.modelStatus[m.slug]?.exhausted
        ).length;
        const limitSummary = providerLimitLine(p.provider_id);
        const subTitle = [`${p.sdk_label} · ${p.auth_detail}`, providerLimitTitle(p.provider_id)].filter(Boolean).join("\n");
        const subLine = p.ready
          ? `${models.length} model${models.length === 1 ? "" : "s"}${
              limitSummary ? ` · ${limitSummary}` : ""
            }${unavailCount > 0 ? ` · ${unavailCount} unavailable` : ""}`
          : !p.installed
            ? toolSetupOf(p.provider_id)
              ? toolSetupOf(p.provider_id).state === "retry_later"
                ? p.auth_detail
                : "Mirk is setting this up for you."
              : p.auth_detail || "Press Connect and Mirk sets it up."
            : p.auth_detail || p.sdk_label;

        return `
          <div class="company-sdk-card ${p.ready ? "is-ready" : ""}" data-pid="${pidAttr}"${
          providerKey(p.provider_id) === pointedProvider ? ` role="group" aria-label="${escapeHtml(cardName)}" tabindex="-1"` : ""
        }>
            <div class="company-sdk-top">
              <div style="display:flex;align-items:center;gap:10px;min-width:0;">
                <span class="provider-mini-badge" style="width:30px;height:30px;">${b.svg}</span>
                <div>
                  <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
                    <strong style="font-size:13.5px;">${escapeHtml(cardName)}</strong>
                    ${badgeHtml}
                    ${
                      p.api_key_prefix
                        ? `<span class="sdk-key-prefix-chip" title="Configured API key prefix">${escapeHtml(
                            p.api_key_prefix
                          )}</span>`
                        : ""
                    }
                  </div>
                  ${factsHtml}
                  <div class="company-sdk-sub" title="${escapeHtml(subTitle)}">${escapeHtml(subLine)}</div>
                </div>
              </div>
              ${controlsHtml}
            </div>
            ${apiKeyFormHtml}
            ${flowLine}
            ${
              p.model_hint && p.installed
                ? `<div class="sdk-flow-line is-warn" role="status" title="${escapeHtml(p.model_hint)}">Update ${escapeHtml(
                    p.company_name
                  )} CLI to list all models</div>`
                : ""
            }
            ${modelsPreview}
            ${remoteInfoHtml(p, rows)}
            ${historyHtml ? `<div style="margin-top:6px;">${historyHtml}</div>` : ""}
          </div>`;
      })
      .join("");
    // Nothing new to show: keep the elements, so a click or typed text is not lost.
    if (html === lastConnectionsHtml && list.childElementCount) return;
    lastConnectionsHtml = html;
    const restoreFocus = keepFocus(list);
    const openCards = new Set(
      [...list.querySelectorAll(".company-sdk-card")]
        .filter((c) => c.querySelector("details")?.open)
        .map((c) => c.dataset.pid)
    );
    queueMicrotask(keepTypedFields(list));
    list.innerHTML = html;
    list.querySelectorAll(".company-sdk-card").forEach((c) => {
      if (openCards.has(c.dataset.pid)) c.querySelector("details")?.setAttribute("open", "");
    });
    restoreFocus();
    bindCloudAdd(list);

    list.querySelectorAll("[data-save-apikey]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const pid = btn.getAttribute("data-save-apikey");
        const input = list.querySelector(`[data-apikey-input="${CSS.escape(pid)}"]`);
        submitProviderApiKey(pid, input?.value || "");
      });
    });

    list.querySelectorAll("[data-apikey-input]").forEach((inp) => {
      inp.addEventListener("keydown", (ev) => {
        if (ev.key === "Enter") {
          ev.preventDefault();
          const pid = inp.getAttribute("data-apikey-input");
          submitProviderApiKey(pid, inp.value || "");
        }
      });
    });

    list.querySelectorAll("[data-edit-apikey]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const pid = btn.getAttribute("data-edit-apikey");
        editingApiKeyProviders[pid] = !editingApiKeyProviders[pid];
        renderConnectionsModal();
        if (editingApiKeyProviders[pid]) {
          list.querySelector(`[data-apikey-input="${CSS.escape(pid)}"]`)?.focus();
        }
      });
    });

    list.querySelectorAll("[data-clear-apikey]").forEach((btn) => {
      btn.addEventListener("click", () => {
        if (!armDestructive(btn, "Remove key")) return;
        disarmDestructive(btn);
        const pid = btn.getAttribute("data-clear-apikey");
        removeProviderApiKey(pid);
      });
    });

    list.querySelectorAll("[data-toggle-provider]").forEach((sw) => {
      sw.addEventListener("click", () => toggleProvider(sw.getAttribute("data-toggle-provider")));
    });

    list.querySelectorAll("[data-sdk-connect]").forEach((btn) => {
      btn.addEventListener("click", () =>
        connectProvider(btn.getAttribute("data-sdk-connect"), {
          relogin: btn.hasAttribute("data-sdk-relogin"),
        })
      );
    });

    list.querySelectorAll("[data-sign-in-answer]").forEach((form) => {
      form.addEventListener("submit", (ev) => {
        ev.preventDefault();
        bringSignInCode(form.dataset.signInAnswer, form);
      });
    });

    list.querySelectorAll("[data-copy-code]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        if (await copyTextToClipboard(btn.dataset.copyCode)) btn.textContent = "Copied";
      });
    });

    list.querySelectorAll("[data-sdk-cancel]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const pid = btn.getAttribute("data-sdk-cancel");
        connectFlows[pid]?.cancel?.();
      });
    });

    list.querySelectorAll("[data-sdk-history]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const pid = btn.getAttribute("data-sdk-history");
        const prov = state.providers.find((x) => x.provider_id === pid);
        if (
          !window.confirm(
            `Delete the chats Mirk imported from ${prov?.company_name || pid}?\n(Original files are not touched; reconnecting imports them again.)`
          )
        ) {
          return;
        }
        const res = await api(
          `/api/v1/providers/${encodeURIComponent(pid)}/history`,
          { method: "DELETE" },
          { patient: true }
        ).catch(() => null);
        if (res?.ok) {
          const data = await res.json();
          const kept = data.kept_threads || 0;
          showSdkBanner(`${data.removed_threads || 0} imported chats removed.${kept ? ` ${kept === 1 ? "1 stays because of its copy of the project. Delete it" : `${kept} stay because of their copies of the project. Delete one`} by itself to see why.` : ""}`);
          await loadFoldersAndThreads(false);
        } else {
          showSdkBanner(await responseErrorText(res, "Could not remove the chats"), true);
        }
      });
    });

    list.querySelectorAll("[data-sdk-verify]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        await probeAllSdksAndHistory();
      });
    });
  }
}

function renderBenchTable() {
  const tbody = document.getElementById("brain-bench-tbody");
  const countEl = document.getElementById("bench-count-badge");
  const morseProv = state.providers.find((p) => p.provider_id === "morse_api");
  const seenIds = new Set(
    state.benchlmCatalog.flatMap((m) => [m.slug, m.api_model_id].filter(Boolean))
  );
  const morseExtras = (morseProv?.models || [])
    .filter((m) => !seenIds.has(m.slug) && !seenIds.has(m.api_model_id))
    .map((m) => ({
      slug: m.slug,
      api_model_id: m.api_model_id,
      name: m.name,
      creator: "Morse",
      overall_score: m.overall_score,
      categories: { coding: m.coding_score, reasoning: m.reasoning_score },
      context_window_tokens: m.context_window_tokens || 128000,
    }));
  const combined = state.benchlmCatalog.concat(morseExtras);
  const total = combined.length;
  const q = (state.benchSearch || "").trim().toLowerCase();
  // Equal scores share a rank; a model without a score has none.
  const scores = combined.map((m) => m.overall_score).filter((s) => s > 0);
  const rankOf = (m) => (m.overall_score > 0 ? 1 + scores.filter((s) => s > m.overall_score).length : "—");
  const indexed = combined
    .map((m) => ({ m, rank: rankOf(m) }))
    .sort((a, b) => (b.m.overall_score || 0) - (a.m.overall_score || 0));
  const filtered = q
    ? indexed.filter(({ m }) =>
        [m.name, m.creator, m.slug, m.api_model_id]
          .some((s) => String(s || "").toLowerCase().includes(q))
      )
    : indexed;

  if (countEl) {
    countEl.textContent = q ? `${filtered.length} / ${total} models` : `${total} models`;
  }
  if (!tbody) return;
  // Which rows Auto can actually route to: the catalogue lists every model, connected or not.
  const norm = (s) => String(s || "").toLowerCase().replace(/[^a-z0-9]+/g, "");
  const mine = new Set(
    state.activeModels.flatMap((am) => [am.slug, am.api_model_id, am.name].filter(Boolean).map(norm))
  );
  tbody.innerHTML = filtered
    .map(({ m, rank }) => {
      const b = providerBrand(`${m.creator} ${m.name}`);
      const connected = [m.slug, m.api_model_id, m.name].some((s) => s && mine.has(norm(s)));
      const ctxStr =
        m.context_window_tokens >= 1000000
          ? `${(m.context_window_tokens / 1000000).toFixed(m.context_window_tokens % 1000000 === 0 ? 0 : 2).replace(/\.?0+$/, "")}M`
          : `${Math.round(m.context_window_tokens / 1000)}K`;
      return `
        <tr>
          <td class="bench-rank-cell">${rank}</td>
          <td>
            <div class="bench-model-cell">
              <span class="model-row-icon">${b.svg}</span>
              <span class="bench-model-title">${escapeHtml(m.name)}</span>
              <span class="bench-creator-sub">${escapeHtml(m.creator || "")}</span>
              ${
                connected
                  ? '<span class="bench-mine" title="Auto can use this model through your connected providers">Connected</span>'
                  : ""
              }
            </div>
          </td>
          <td class="bench-num-cell">${formatScore(m.overall_score)}</td>
          <td class="bench-num-cell">${formatScore(m.categories?.coding)}</td>
          <td class="bench-num-cell">${formatScore(m.categories?.reasoning)}</td>
          <td class="bench-num-cell">${ctxStr}</td>
        </tr>`;
    })
    .join("");
}

/**
 * One-click "Connect": the server runs install (if missing) -> sign in (if needed) -> verify as
 * one background job (`POST /connect`); this follows it with `GET /job` and shows each phase on
 * the card. No confirmation dialog; every message is the server's own. Cancel = `DELETE /job`.
 * "Reconnect" (`relogin`) signs in again, for another account.
 */
const JOB_PHASE_LABEL = {
  installing: "Setting up…",
  signing_in: "Waiting for sign-in…",
  verifying: "Verifying…",
};

const providerCompany = (pid) => state.providers.find((p) => p.provider_id === pid)?.company_name || pid;
const providerPath = (pid) => `/api/v1/providers/${encodeURIComponent(pid)}`;
/** As long as Mirk itself waits for the person. */
const SIGN_IN_WAITS_MS = 15 * 60 * 1000;
/** What only the running sign-in needs. */
const NO_SIGN_IN = { manual: null, loginUrl: null, code: null, asks: false, trouble: null };

function failConnecting(pid, text) {
  setConnectFlow(pid, { active: false, error: true, text, cancel: null, ...NO_SIGN_IN });
  showSdkBanner(text, true);
}

async function connectProvider(pid, { relogin = false } = {}) {
  if (connectFlows[pid]?.active) return;
  beginConnecting(pid);
  const how = relogin ? { headers: { "Content-Type": "application/json" }, body: JSON.stringify({ again: true }) } : {};
  try {
    const start = await api(`${providerPath(pid)}/connect`, { method: "POST", ...how });
    // 409: a flow for this provider already runs (another tab / earlier click): just follow it.
    if (!start.ok && start.status !== 409) {
      return failConnecting(pid, await responseErrorText(start, "Could not start connecting"));
    }
    setConnectFlow(pid, { active: true, error: false, phase: "Starting…", text: `Connecting ${providerCompany(pid)}…` });
    await followConnecting(pid);
  } catch (e) {
    failConnecting(pid, `Connecting ${providerCompany(pid)} failed: ${e?.message || e}`);
  }
}

function beginConnecting(pid) {
  const cancel = async () => {
    setConnectFlow(pid, { phase: "Cancelling…", text: `Cancelling ${providerCompany(pid)}…`, ...NO_SIGN_IN });
    try {
      await api(`${providerPath(pid)}/job`, { method: "DELETE" });
    } catch (_) {
      /* the poll goes on and reports what the server says */
    }
  };
  connectFlows[pid] = { active: true, error: false, phase: "Starting…", text: "", cancel };
}

/** One that another tab began, or this one before a phone dropped it. */
function resumeConnecting(pid) {
  if (connectFlows[pid]?.active) return;
  beginConnecting(pid);
  followConnecting(pid).catch((e) => failConnecting(pid, String(e?.message || e)));
}

async function followConnecting(pid) {
  const name = () => providerCompany(pid);
  const fail = (text) => failConnecting(pid, text);
  let job = null;
  let lastKey = "";
  let misses = 0;
  let heard = Date.now();
  for (;;) {
    // The person has to do something first.
    await sleepMs(job?.awaiting_user ? 1500 : 700);
    let r;
    try {
      r = await api(`${providerPath(pid)}/job`);
    } catch (_) {
      r = null;
    }
    if (!r || !r.ok) {
      // A phone that was put away. The sign-in waits, and so does the field for the code.
      if (!r && job?.awaiting_user && Date.now() - heard < SIGN_IN_WAITS_MS) continue;
      // a few hiccups are fine; a vanished job or a dead service is not
      if (++misses >= 5 || (r && r.status === 404)) {
        return fail(r ? await responseErrorText(r, "Lost track of the connection") : "Could not reach the Mirk service.");
      }
      continue;
    }
    misses = 0;
    heard = Date.now();
    job = (await r.json()).job;
    if (!job) return fail("Lost track of the connection.");
    if (!job.active) break;
    const key = `${job.phase}|${job.message}`;
    setConnectFlow(pid, {
      active: true,
      error: false,
      phase: JOB_PHASE_LABEL[job.phase] || "Working…",
      text: job.message || "",
      manual: job.manual_command || null,
      loginUrl: /^https:\/\//.test(job.login_url || "") ? job.login_url : null,
      code: job.user_code || null,
      asks: !!job.asks_code,
      trouble: job.trouble || null,
    });
    if (key !== lastKey) {
      lastKey = key;
      showSdkBanner(job.message || `Connecting ${name()}…`);
    }
  }

  // finished: pull the new provider / model state
  try {
    const g = await api("/api/v1/providers", {}, { patient: true });
    if (g.ok) applyProvidersPayload(await g.json());
    await loadFoldersAndThreads(false);
    await updateLivePreview();
  } catch (_) {
    /* the job result below is still shown */
  }
  if (job.phase === "done") {
    const n = Number(job.models) || 0;
    const msg = `Connected · ${n} model${n === 1 ? "" : "s"}`;
    setConnectFlow(pid, { active: false, error: false, phase: "Connected", text: `${name()} — ${msg}`, cancel: null, ...NO_SIGN_IN });
    showSdkBanner(`${name()}: ${msg}.`);
  } else if (job.cancelled) {
    setConnectFlow(pid, { active: false, error: false, phase: "Cancelled", text: "Cancelled.", cancel: null, ...NO_SIGN_IN });
    showSdkBanner(`${name()}: cancelled.`);
  } else {
    fail(job.message || `Connecting ${name()} failed.`);
  }
}

async function probeAllSdksAndHistory() {
  const probeBtn = document.getElementById("probe-sdks-btn");
  if (probeBtn) probeBtn.textContent = "Verifying...";
  showSdkBanner("Verifying providers…");
  try {
    const res = await api("/api/v1/providers/probe", { method: "POST" }, { onlyReads: true });
    if (!res.ok) {
      showSdkBanner(await responseErrorText(res, "Verification failed"), true);
      return;
    }
    const data = await res.json();
    applyProvidersPayload(data);
    await loadFoldersAndThreads(false);
    await loadWorkflowDrawer();
    await updateLivePreview();
    const total = state.providers.length;
    const ready = state.providers.filter((p) => p.ready);
    const notes = state.providers
      .filter((p) => !p.ready)
      .map(
        (p) =>
          `${p.company_name}: ${
            !p.installed
              ? (setupLabel(p.provider_id) || "not set up yet").toLowerCase()
              : p.authenticated && !p.enabled
                ? "turned off"
                : p.needs_setup
                  ? "needs one-time setup"
                  : "needs sign-in"
          }`
      );
    const rejected = (data.discovery || []).filter((d) => d.error_kind === "unauthorized");
    let msg = `${ready.length} of ${total} providers connected.${notes.length ? ` ${notes.join(". ")}.` : ""}`;
    if (rejected.length > 0) {
      const names = rejected
        .map((d) => state.providers.find((p) => p.provider_id === d.id)?.company_name || d.id)
        .join(", ");
      msg += ` API key rejected by ${names} (401/403): showing the previous model list.`;
    }
    if (data.imported_sessions > 0) msg += ` ${data.imported_sessions} new local chats imported.`;
    showSdkBanner(msg, ready.length === 0 || rejected.length > 0);
  } catch (_) {
    showSdkBanner("Could not reach the Mirk service.", true);
  } finally {
    if (probeBtn) probeBtn.textContent = "↻ Verify SDKs & History";
  }
}

/* ---------- Real Project Folders & Real Chat Histories ---------- */
const CHAT_PAGE = 200;
/** The most chats that the daemon gives in one answer. */
const CHAT_PAGE_MAX = 1000;
/** What the daemon was asked for, with the chats it gave and where the next page starts. All of it is
    asked again whenever something changes, as far as it is loaded, so nothing that somebody opened
    goes away or stays behind. Chats that one opens on their own (an archive, the older ones of a
    project, a search) come and go here. */
const chatLists = new Map([
  ["local", { query: { archived: "false" }, threads: [], next: null }],
  // Remote chats can be older than the first page of everything: load them on their own.
  ["remote", { query: { origin: "remote" }, threads: [], next: null }],
  // These are always there, however old they are. Only this list says what is pinned, also of the chats that
  // are put away here and still have their row in Remote.
  ["pinned", { query: { pinned: "true" }, threads: [], next: null }],
]);
const chatListTurn = { asked: 0, shown: 0 };
const folderListKey = (folder) => `folder:${folder}`;
const archive = { open: false };
/** Chats of which the daemon said that they fit the search, whatever this page finds in them. */
let searchHits = new Set();
let searchIsRunning = false;
/** What the messages of all chats have of the search. `words` is what was looked for. */
const NOTHING_FOUND = { words: "", chats: [], total: 0, is_complete: true };
let foundInMessages = NOTHING_FOUND;
let messageSearch = null;

/** One page of a list, or everything again that is loaded of it. Null when that did not work. */
async function askForChats(list, { more = false } = {}) {
  const { grown = 0 } = list;
  const isMain = (t) => list.query.origin === "remote" || !t.main_id;
  const loaded = list.threads.filter(isMain).length;
  const limit = more ? CHAT_PAGE : Math.min(CHAT_PAGE_MAX, Math.max(1, Math.ceil(loaded / CHAT_PAGE)) * CHAT_PAGE);
  const qs = new URLSearchParams({ limit: String(limit) });
  if (more) {
    qs.set("before", list.next.updated_at);
    qs.set("before_id", list.next.thread_id);
  }
  Object.entries(list.query).forEach(([name, value]) => qs.set(name, value));
  const res = await api(`/api/v1/threads?${qs}`);
  if (!res.ok) return null;
  const data = await res.json();
  const fresh = (data.threads || []).map(tidyThreadRecord);
  const next = data.has_more ? data.next_cursor : null;
  return { data, fresh, next, grown, isShort: !more && loaded > limit };
}

/** Puts an answer into its list. */
function keepChats(list, answer, { more = false } = {}) {
  const { fresh, next } = answer;
  if (more) list.grown = answer.grown + 1;
  // Older ones came while this answer was on its way, so it does not have them.
  const isShort = answer.isShort || (!more && answer.grown !== (list.grown || 0));
  const known = new Set(fresh.map((t) => t.thread_id));
  const others = list.threads.filter((t) => !known.has(t.thread_id));
  if (more) list.threads = [...others, ...fresh];
  // More is loaded than one answer can hold: what is behind it stays as it was.
  else if (isShort) list.threads = [...fresh, ...others];
  else list.threads = fresh;
  if (!isShort) list.next = next;
}

/** Hides or shows the chats of a project, also after the next start. */
function foldProject(name, isFolded) {
  if (isFolded) state.collapsedFolders.add(name);
  else state.collapsedFolders.delete(name);
  localStorage.setItem("mirk-collapsed-projects", JSON.stringify([...state.collapsedFolders]));
}

/** All loaded chats, each once and in its newest form. */
function gatherChats() {
  const all = new Map();
  for (const { threads } of chatLists.values()) {
    for (const t of threads) {
      const known = all.get(t.thread_id);
      if (!known || (t.updated_at || "") > (known.updated_at || "")) all.set(t.thread_id, t);
    }
  }
  state.threads = [...all.values()];
  listOpenChat();
  const pins = new Map(chatLists.get("pinned").threads.map((t) => [t.thread_id, t.pinned_at]));
  state.threads.forEach((t) => (t.pinned_at = pins.get(t.thread_id)));
  matchWorkingThreads();
}

/** The open chat has its row, also when it is older than what is loaded. */
function listOpenChat() {
  const open = state.activeThread;
  if (open?.folder && !state.threads.some((t) => t.thread_id === open.thread_id)) state.threads.push(open);
}

/** The chats of `state.workingSessions`. */
let workingThreads = new Set();
function matchWorkingThreads() {
  const works = (t) => state.workingSessions.has(t.session_id);
  workingThreads = new Set(state.workingSessions.size ? state.threads.filter(works).map((t) => t.thread_id) : []);
}

/** Counts what the daemon told about its work: an answer that was asked for before that is older. */
let workingTold = 0;

/** The daemon says in which sessions it works. One that is over has a reply, and a title perhaps.
    `last`: the one that ended just now, and how. */
function noteWorkingSessions(ids, last) {
  const before = state.workingSessions;
  state.workingSessions = new Set(ids);
  const ended = [...before].filter((id) => !state.workingSessions.has(id));
  if (!ended.length && before.size === state.workingSessions.size) return;
  matchWorkingThreads();
  paintAttention();
  followFolderQuestions();
  if (!ended.length) return;
  // Idle: Mirk only did something with its files.
  if (ended.some((id) => id !== last?.session_id || last.state !== "IDLE")) askAttention();
  const endOf = (t) => (t.session_id === last?.session_id ? last.state : "");
  // A chat that waits for an answer has told so, or does it as soon as its question is loaded.
  const isOver = (t) => ended.includes(t.session_id) && !["WAITING_APPROVAL", "IDLE"].includes(endOf(t)) && chatState(t.thread_id) !== "needs";
  state.threads.filter(isOver).forEach((t) => tellNews(t, endOf(t) === "FAILED" ? "Ended with an error" : "Finished"));
  refreshChatListSoon();
  // The limits may have changed.
  state.usageFetchedAt = 0;
  loadUsage(false);
  // The event that says so may have been lost.
  if (ended.includes(state.activeSessionId) && isSessionWorking()) refreshActiveChat(state.activeSessionId);
}

function addFoldersOfChats(threads) {
  const known = new Set(state.folders.map((f) => f.folder_name));
  threads.forEach((t) => {
    if (known.has(t.folder)) return;
    known.add(t.folder);
    state.folders.push({
      folder_name: t.folder,
      // A chat in a copy does not say where its project is.
      working_dir: (!t.copy && t.working_dir) || null,
      computer: t.computer || null,
    });
  });
}

/** When the list is asked for again after a part of it did not come. */
const LIST_AGAIN_MS = [1000, 3000, 10000];
/** No chat is open, and nobody wants it so: the next list that comes opens one. */
let wantsChat = false;
/** The `openThreadSeq` of the chat that opens by itself. */
let opensByItself = -1;

/** The person writes without a chat: none opens by itself any more, because it would bring its own text. */
function writesWithoutChat() {
  if (state.activeThreadId) return;
  wantsChat = false;
  if (opensByItself === openThreadSeq) openThreadSeq += 1;
}

/** Never rejects: what does not come is asked for again in the background, and `again` counts that. Returns
    whether everything came. */
async function loadFoldersAndThreads(selectFirst = false, again = 0) {
  wantsChat ||= selectFirst;
  const turn = ++chatListTurn.asked;
  // A chat that the person opens meanwhile stays open.
  let navigation = openThreadSeq;
  const told = workingTold;
  const lists = [...chatLists.entries()];
  const [folders, ...answers] = await Promise.all([
    api("/api/v1/folders").then((res) => (res.ok ? res.json() : null)).catch(() => null),
    ...lists.map(([, list]) => askForChats(list).catch(() => null)),
  ]);
  let isMissing = !folders || lists.some(([key, list], i) => !answers[i] && chatLists.get(key) === list);
  // An answer that was asked for later is here already: this one can be older than what happened since.
  if (turn > chatListTurn.shown) {
    chatListTurn.shown = turn;
    if (folders) state.folders = folders.folders || [];
    let anyList = false;
    lists.forEach(([key, list], i) => {
      const answer = answers[i];
      // Closed meanwhile, or another search.
      if (!answer || chatLists.get(key) !== list) return;
      anyList = true;
      keepChats(list, answer);
      if (key === "search") noteSearchHits(answer.fresh);
      if (key !== "local") return;
      const { data, fresh } = answer;
      state.threadsTotal = Number(data.total) || fresh.filter((t) => !t.main_id).length;
      state.cloudTotal = Number(data.cloud_total) || 0;
      state.remoteTotal = Number(data.remote_total) || 0;
      state.archivedTotal = Number(data.archived_total) || 0;
      if (data.working_sessions && told === workingTold) noteWorkingSessions(data.working_sessions);
    });
    if (anyList) gatherChats();
    matchToolSessions();
    addFoldersOfChats(state.threads);
    followNamesOfChats();
    moveDraftsOfCopies();
  }

  if (!state.activeFolder && state.folders.length > 0) {
    state.activeFolder = state.folders[0].folder_name;
  }

  renderFolderTree();
  renderMiniRail();
  renderConnectionsModal();
  searchMessagesAgain();

  if (wantsChat && !state.activeThreadId && !leaving && navigation === openThreadSeq) {
    const savedId = lastChatId();
    // Another list that comes meanwhile does not begin with it again.
    wantsChat = false;
    const open = (id) => {
      navigation += 1;
      opensByItself = navigation;
      return openThread(id, { quiet: true });
    };
    // The chat of the last time can be older than what is loaded.
    let opened = savedId ? await open(savedId) : false;
    const first = state.threads.find((t) => !t.archived && !t.main_id) || state.threads[0];
    // Another one takes its place only when it is gone, not when it did not come.
    if (opened === false && first && !state.activeThreadId && navigation === openThreadSeq) {
      opened = await open(first.thread_id);
    }
    isMissing ||= opened === null;
    if (navigation === openThreadSeq) wantsChat ||= isMissing;
    // It can be far down in the list.
    if (opened) document.querySelector("#folder-tree-container .thread-row.is-active")?.scrollIntoView({ block: "center" });
  }
  if (state.activeThreadId) wantsChat = false;
  const isOver = () => turn !== chatListTurn.asked && !wantsChat;
  if (isMissing && !isOver() && again < LIST_AGAIN_MS.length) {
    setTimeout(() => isOver() || loadFoldersAndThreads(false, again + 1), LIST_AGAIN_MS[again]);
  }
  if (!state.activeThreadId) {
    renderEmptyOrHeader();
    renderMessages();
    renderTasksDrawer();
  }
  return !isMissing;
}

/** The open chat can have got another name, here or in the tool it is from. */
function followNamesOfChats() {
  const open = state.activeThread;
  const listed = open && state.threads.find((t) => t.thread_id === open.thread_id);
  if (!listed) return;
  open.copy = listed.copy;
  followCopy();
  if (listed.title === open.title) return;
  open.title = listed.title;
  syncCrumb();
}

/** The open chat is not there any more: it was deleted in another window. */
async function leaveGoneChat() {
  closeOpenChat();
  await loadFoldersAndThreads(true);
}

/** Chats were deleted, renamed, put away or found to be the same, maybe in another window. This is told only
    once, so what does not come is asked for again, and `again` counts that. */
async function onChatsChanged(again = 0) {
  const repeat = () => {
    if (again < LIST_AGAIN_MS.length) setTimeout(() => onChatsChanged(again + 1).catch(() => {}), LIST_AGAIN_MS[again]);
  };
  // Only the whole of this is repeated, not the lists by themselves.
  if (!(await loadFoldersAndThreads(false, LIST_AGAIN_MS.length))) return repeat();
  const id = state.activeThreadId;
  // The list has just told what is at work. A chat that was deleted while it worked is not in there,
  // and no event says that it is over.
  if (!id || (isSessionWorking() && state.workingSessions.has(state.activeSessionId))) return;
  if ([...chatLists.values()].some((list) => list.threads.some((t) => t.thread_id === id))) return;
  const res = await api(`/api/v1/threads/${encodeURIComponent(id)}?last=1`).catch(() => null);
  if (id !== state.activeThreadId) return;
  if (!res) return repeat();
  if (res.status === 404) {
    await leaveGoneChat();
  } else if (res.ok && !isSessionWorking()) {
    const { thread } = await res.json();
    if (!thread) return;
    if (thread.part === "same" && thread.main_id) return void (await openThread(id, { isReload: true }));
    // It is in none of the loaded lists, so its row is made of what is known here.
    const { archived = false, main_id = null, part = null } = thread;
    Object.assign(state.activeThread, { archived, main_id, part });
    gatherChats();
    renderFolderTree();
  }
}

/** The list of the open tab that has pages. */
function pagedList() {
  if (state.searchQuery.trim()) return chatLists.get("search");
  return chatLists.get(state.historyTab === "remote" ? "remote" : "local");
}

/** Where the next page of the open tab starts, or null when everything is loaded. */
const nextPageCursor = () => pagedList()?.next || null;

/** Older chats of a list: the next page after its last one, or the first page of one that is new. */
async function loadOlderChats(list) {
  if (!list || list.isLoading) return;
  list.isLoading = true;
  renderFolderTree();
  try {
    const more = Boolean(list.next);
    const answer = await askForChats(list, { more });
    if (!answer) {
      showToast("Could not load older chats.", true);
      return;
    }
    keepChats(list, answer, { more });
    if (list === chatLists.get("search")) noteSearchHits(answer.fresh);
    mergeThreads(answer.fresh);
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
  } finally {
    list.isLoading = false;
    renderFolderTree();
  }
}

const loadMoreThreads = () => (nextPageCursor() ? loadOlderChats(pagedList()) : undefined);

/** For a button that goes away with its row or when all is loaded. Returns what gives the keyboard its
    place again: the next row, or with `isNew` the first one that came. */
function keepPlaceInList(button, { isNew = false } = {}) {
  const rows = () =>
    [...document.querySelectorAll("#folder-tree-container .thread-select-btn")].filter((row) => row.offsetParent !== null);
  const idOf = (row) => row.dataset.openThread;
  const before = rows();
  const known = new Set(before.map(idOf));
  const place = before.indexOf(button.closest(".thread-row")?.querySelector(".thread-select-btn"));
  return () => {
    if (document.activeElement && document.activeElement !== document.body) return;
    const left = rows();
    const next = isNew ? left.find((row) => !known.has(idOf(row))) : left[Math.min(place, left.length - 1)];
    (next || document.getElementById("thread-search-input"))?.focus({ preventScroll: true });
  };
}

/** The chats of one project that are older than what is loaded of all of them. */
async function loadOlderOfFolder(folder) {
  const key = folderListKey(folder);
  if (!chatLists.has(key)) {
    chatLists.set(key, { query: { archived: "false", origin: "local", folder }, threads: [], next: null });
  }
  const list = chatLists.get(key);
  const known = new Set(state.threads.map((t) => t.thread_id));
  let count;
  // The first pages can hold only what is in the list of all chats already.
  do {
    count = list.threads.length;
    await loadOlderChats(list);
  } while (list.next && list.threads.length > count && list.threads.every((t) => t.main_id || known.has(t.thread_id)));
}

function toggleArchive() {
  archive.open = !archive.open;
  if (!archive.open) {
    chatLists.delete("archived");
    renderFolderTree();
    return undefined;
  }
  chatLists.set("archived", { query: { archived: "true", origin: "local" }, threads: [], next: null });
  return loadOlderChats(chatLists.get("archived"));
}

/**
 * Titles stored by older imports can start with plumbing (`<session_context>`, a paste wrapper,
 * or Mirk's own replayed context). The importer now titles chats from the real request; this
 * tidies what is already in the database until the next sync rewrites it.
 */
function tidyThreadTitle(raw) {
  const title = String(raw || "").trim();
  if (/^Below are the previous conversation turns/i.test(title)) {
    const ask = title.split("[New request]:").pop();
    return ask !== title && ask.trim() ? ask.trim() : "Follow-up chat";
  }
  const stripped = title
    .replace(/^(?:<\/?[a-z][\w-]*(?:\s[^>]*)?>\s*)+/i, "")
    .replace(/^Background \(from the session that started this one\):\s*/i, "")
    .trim();
  if (stripped) return stripped;
  // Only a wrapper tag survived (`<pasted_content id="…">`): name what it was.
  const tag = /^<([a-z][\w-]*)/i.exec(title);
  if (tag) {
    const words = tag[1].replace(/[_-]+/g, " ").toLowerCase();
    return words.charAt(0).toUpperCase() + words.slice(1);
  }
  return title || "Untitled chat";
}

function tidyThreadRecord(t) {
  if (t && typeof t.title === "string") t.title = tidyThreadTitle(t.title);
  return t;
}

function mergeThreads(extra) {
  const places = new Map(state.threads.map((t, i) => [t.thread_id, i]));
  extra.forEach((t) => {
    tidyThreadRecord(t);
    const at = places.get(t.thread_id);
    if (at === undefined) {
      places.set(t.thread_id, state.threads.length);
      state.threads.push(t);
    } else if ((t.updated_at || "") > (state.threads[at].updated_at || "")) {
      state.threads[at] = t;
    }
  });
  addFoldersOfChats(extra);
  matchToolSessions();
}

/** A text as the daemon compares it in a search (`folded` in mirk-store): without upper case, accents
    and the dots of the Turkish i. */
const foldText = (text) =>
  String(text || "")
    .toLowerCase()
    .normalize("NFD")
    .replace(/[\u0300-\u036f]/g, "")
    .replace(/ı/g, "i")
    .replace(/ς/g, "σ");

const searchWords = () => foldText(state.searchQuery).split(/\s+/).filter(Boolean);
const hasWords = (text, words) => words.every((word) => text.includes(word));

function noteSearchHits(threads) {
  threads.forEach((t) => searchHits.add(t.thread_id));
}

/* The daemon searches ALL chats, also those that are put away; the sidebar only holds the loaded ones */
let threadSearchTimer = null;
function searchThreadsOnServer() {
  clearTimeout(threadSearchTimer);
  chatLists.delete("search");
  searchHits = new Set();
  messageSearch?.abort();
  messageSearch = null;
  const q = state.searchQuery.trim();
  searchIsRunning = Boolean(q);
  // What was found for the last word stays until there is something new, so that the list does not jump.
  if (!q) foundInMessages = NOTHING_FOUND;
  if (!q) return;
  messageSearch = new AbortController();
  const query = state.historyTab === "remote" ? { q, origin: "remote" } : { q };
  const list = { query, threads: [], next: null };
  threadSearchTimer = setTimeout(async () => {
    searchMessages(q, messageSearch);
    chatLists.set("search", list);
    const answer = await askForChats(list).catch(() => null);
    if (chatLists.get("search") !== list) return;
    searchIsRunning = false;
    if (answer) {
      keepChats(list, answer);
      noteSearchHits(answer.fresh);
      mergeThreads(answer.fresh);
    }
    renderFolderTree();
  }, 200);
}

/** Looks for the words in what was said. The names of the chats do not wait for it. */
async function searchMessages(q, own, isAgain = false) {
  const { signal } = own;
  const params = new URLSearchParams({ q, origin: state.historyTab });
  const res = await api(`/api/v1/search?${params}`, { signal }, { patient: true }).catch(() => null);
  const found = res?.ok ? await res.json().catch(() => null) : null;
  if (messageSearch !== own) return;
  messageSearch = null;
  if (isAgain && !found) return;
  foundInMessages = { ...NOTHING_FOUND, ...found, words: q, isBroken: !found };
  foundInMessages.chats.forEach(({ thread }) => tidyThreadRecord(thread));
  renderFolderTree();
  if (found?.total && !isAgain) announce(`${counted(found.total, "chat")} with this in the messages.`);
}

/** Chats were deleted, renamed or put away: what was found can be one of them. */
function searchMessagesAgain() {
  const q = state.searchQuery.trim();
  if (!q || messageSearch || foundInMessages.words !== q) return;
  messageSearch = new AbortController();
  searchMessages(q, messageSearch, true);
}

/** The chats with the words in their messages, under those that have them in their names. */
function foundInMessagesHtml() {
  const { chats, total, is_complete: isComplete, isBroken } = foundInMessages;
  if (!state.searchQuery.trim() || (!chats.length && isComplete && !isBroken)) return "";
  const notes = [
    isBroken && "The messages could not be searched.",
    total > chats.length && `The first ${chats.length} of ${total} chats. Another word makes it fewer.`,
    !isComplete && "This took too long, so older chats were left out.",
  ];
  return `
    <h2 id="found-title" class="found-title"><button type="button" class="remote-fold" data-found-jump="1">In messages${
      total ? ` <span class="folder-count">${total}</span>` : ""
    }</button></h2>
    <div class="remote-group found-group" role="group" aria-labelledby="found-title" data-remote-group="found"${
      foundInMessages.words === state.searchQuery.trim() ? "" : ' aria-busy="true"'
    }>
      ${chats.map(foundRowHtml).join("")}
      ${notes.filter(Boolean).map((note) => `<p class="remote-note">${escapeHtml(note)}</p>`).join("")}
    </div>`;
}

function foundRowHtml({ thread, hits, message_id: messageId, role, created_at: at, excerpt }) {
  const src = sourceAgentMeta(thread.source_agent);
  const place = projectLabel(thread.folder, thread.computer);
  const isOpen = thread.thread_id === state.activeThreadId;
  const text = excerpt.map(([part, isHit]) => (isHit ? `<mark>${escapeHtml(part)}</mark>` : escapeHtml(part))).join("");
  return `
    <div class="thread-row found-row${isOpen ? " is-active" : ""}">
      <button type="button" class="thread-select-btn" data-found-thread="${escapeHtml(thread.thread_id)}" data-found-message="${escapeHtml(
        messageId
      )}" title="${escapeHtml([thread.title, src.label, place, new Date(at).toLocaleString()].filter(Boolean).join(" · "))}">
        <span class="thread-icon" aria-label="${escapeHtml(src.label)}">${src.brand.svg}</span>
        <span class="thread-title-text">${escapeHtml(thread.title)}</span>
        ${hits > 1 ? `<span class="folder-count" title="${counted(hits, "message")}">${hits}</span>` : ""}
        ${timeHtml(at)}
        <span class="found-text">${role === "user" ? '<span class="found-who">You:</span> ' : ""}${text}</span>
      </button>
    </div>`;
}

/** Opens a chat at the message that was found, with the words in the search of the chat. */
async function openFound({ foundThread, foundMessage }) {
  const { words } = foundInMessages;
  const opened = await showThread(foundThread);
  if (opened && opened === state.activeThreadId) showInChat(foundMessage, words);
}

function clearSearch() {
  const field = document.getElementById("thread-search-input");
  if (!state.searchQuery && !field?.value) return;
  if (field) field.value = "";
  document.getElementById("sidebar-search-field")?.classList.remove("has-text");
  state.searchQuery = "";
  searchThreadsOnServer();
}

/** The title bar names the open chat. */
function syncCrumb() {
  const folder = document.getElementById("crumb-folder-text");
  const title = document.getElementById("crumb-thread-text");
  const origin = document.getElementById("crumb-origin-badge");
  const thread = state.activeThread;
  const computer = document.getElementById("crumb-computer");
  if (!folder || !title || !origin || !computer) return;
  const host = thread ? openComputer() : computerOfFolder(state.activeFolder);
  folder.textContent = `${projectLabel(thread?.folder || state.activeFolder, host) || "Workspace"}${thread?.copy ? " · copy" : ""}`;
  folder.disabled = !canWorkInCopy(thread);
  folder.title = folder.disabled ? "" : thread.copy ? "This chat works in its own copy of the project" : "Where this chat works";
  computer.hidden = !host;
  computer.innerHTML = host ? computerBadge(host) : "";
  // A chat of this computer can have another name here than in the list that it was opened from.
  const isListed = (s) => s.thread_id && s.thread_id === thread?.thread_id;
  const listed = state.historyTab === "remote" ? allRemoteSessions().find(isListed)?.title : "";
  title.textContent = listed || thread?.title || "New chat";
  const named = thread?.source_agent && thread.source_agent !== "mirk";
  origin.style.display = named ? "inline-block" : "none";
  if (named) origin.textContent = sourceAgentMeta(thread.source_agent).label;
}

function renderEmptyOrHeader() {
  const drawerLabel = document.getElementById("drawer-folder-label");
  syncCrumb();
  if (drawerLabel) {
    drawerLabel.textContent = state.activeFolder
      ? `${folderLabel(state.activeFolder)} tasks`
      : "Project tasks";
  }
}

/* Short relative time for the sidebar ("now", "5m", "3h", "2d", "Dec 3"). */
function relTime(iso) {
  const t = Date.parse(iso || "");
  if (!Number.isFinite(t)) return "";
  const sec = Math.max(0, (Date.now() - t) / 1000);
  if (sec < 60) return "now";
  if (sec < 3600) return `${Math.floor(sec / 60)}m`;
  if (sec < 86400) return `${Math.floor(sec / 3600)}h`;
  if (sec < 7 * 86400) return `${Math.floor(sec / 86400)}d`;
  const d = new Date(t);
  const sameYear = d.getFullYear() === new Date().getFullYear();
  return d.toLocaleDateString("en-US", sameYear ? { month: "short", day: "numeric" } : { month: "short", year: "numeric" });
}

/* ---------- Local / Remote history tabs ---------- */
function threadOrigin(t) {
  return t?.origin === "cloud" || t?.source_agent === "claude_remote" ? "cloud" : "local";
}

/** A chat of the Remote tab. A session that was opened as remote runs on this computer, so its chat
    stays in Local as well. */
function isRemoteChat(t) {
  return threadOrigin(t) === "cloud" || t.remote === true;
}

/** Remote sessions of the tools whose chat is not in the list, because Mirk has none yet or because
    it was not loaded. */
function remoteSessionsWithoutRow(threads) {
  return toolSessions.list.filter((s) => s.remote === true && !s.deleted && !threads.has(s.thread_id));
}

/** The branches and earlier parts of a chat belong to it, and what is put away has its own number. */
const isMainChat = (t) => !t.main_id && !t.archived;

function localChatCount() {
  const mains = state.threads.filter(isMainChat);
  const all = Math.max(Number(state.threadsTotal) || 0, mains.length);
  const cloud = Math.max(Number(state.cloudTotal) || 0, mains.filter((t) => threadOrigin(t) === "cloud").length);
  return Math.max(0, all - cloud);
}

function historyTabCounts(rows = remoteRows()) {
  const older = chatLists.get("remote").next
    ? Math.max(0, state.remoteTotal - state.threads.filter(isRemoteChat).length)
    : 0;
  return {
    local: localChatCount(),
    remote: rows.filter((row) => row.pinned || !remoteFolds[row.group]).length + older,
  };
}

function renderHistoryTabs(rows) {
  const counts = historyTabCounts(rows);
  document.querySelectorAll("[data-history-tab]").forEach((btn) => {
    const tab = btn.dataset.historyTab;
    const active = tab === state.historyTab;
    btn.classList.toggle("is-active", active);
    btn.setAttribute("aria-selected", active ? "true" : "false");
    btn.tabIndex = active ? 0 : -1;
    const n = counts[tab] || 0;
    const countEl = btn.querySelector(".history-tab-count");
    if (countEl) countEl.textContent = n ? String(n) : "";
    btn.setAttribute(
      "aria-label",
      `${tab === "remote" ? "Remote" : "Local"}, ${n} ${tab === "remote" ? "session" : "chat"}${n === 1 ? "" : "s"}`
    );
  });
  const isRemote = state.historyTab === "remote";
  document.getElementById("history-label").textContent = isRemote ? "Sessions" : "Projects";
  // A search is about the chats, so the rest of the tab makes way.
  // It counts the chats of this computer, which says nothing about the list of Remote.
  document.getElementById("sync-status-line").hidden = isRemote;
  document.getElementById("sync-reading-hint").hidden = isRemote || !stillReading.count;
  if (isRemote) toggleSourcesPanel(false);
  document.getElementById("remote-panel").hidden = !isRemote || Boolean(state.searchQuery.trim());
  document
    .getElementById("history-panel")
    .setAttribute("aria-labelledby", isRemote ? "history-tab-remote" : "history-tab-local");
}

function setHistoryTab(tab) {
  const next = tab === "remote" ? "remote" : "local";
  if (next === state.historyTab) return;
  state.historyTab = next;
  try {
    localStorage.setItem("mirk.historyTab", next);
  } catch (_) {}
  // The daemon looks in one tab at a time.
  foundInMessages = NOTHING_FOUND;
  if (state.searchQuery.trim()) searchThreadsOnServer();
  renderFolderTree();
  lookAtSessions();
  if (next === "remote") loadRemoteStatus();
}

/* ---------- Questions of the running tools, and which chats wait for the person ---------- */
/** thread id -> open requests in the order they came: {task_id, provider_id, approval}. */
const openApprovals = new Map();
/** Counts changes per chat, so that an older answer of the server never brings a card back. */
const approvalChanges = new Map();
/** Cards moved up or down: a click meant for the one before must not decide the next one. */
let approvalsMovedAt = 0;

const approvalsOf = (threadId) => openApprovals.get(threadId) || [];

/** Chats that wait at "Approval required" before their turn starts, as the daemon lists them. */
let gatedChats = new Set();

/** The open chat knows its own state better than a list that was asked for earlier. */
function noteGates(gates = gatedChats) {
  gatedChats = new Set(gates);
  if (state.sessionState === "WAITING_APPROVAL" && state.activeThreadId) gatedChats.add(state.activeThreadId);
  else gatedChats.delete(state.activeThreadId);
}

/** The cards of chats that are not shown: what is typed or chosen on them is nowhere else. */
const cardsPutAway = new Map();

/** An answer can be a secret, so a card goes with its question. */
function putCardsAway(threadId, cards) {
  const open = new Set(approvalsOf(threadId).map((e) => e.approval.id));
  const kept = cards.filter((card) => open.has(card.dataset.approval));
  if (kept.length) cardsPutAway.set(threadId, kept);
  else cardsPutAway.delete(threadId);
}

function setApprovals(threadId, list) {
  approvalChanges.set(threadId, (approvalChanges.get(threadId) || 0) + 1);
  if (list.length) openApprovals.set(threadId, list);
  else if (openApprovals.delete(threadId)) noteToolState(threadId, "working");
  if (threadId === state.activeThreadId) {
    renderApprovals();
    syncWorkingChrome();
    updateLivePendingDom();
  } else putCardsAway(threadId, cardsPutAway.get(threadId) || []);
  paintAttention();
}

function addApproval(threadId, entry) {
  if (!threadId || !entry?.approval?.id) return;
  // Whoever asks something has started.
  if (threadId === state.activeThreadId) state.turnBeganAt = 0;
  const list = approvalsOf(threadId).filter((e) => e.approval.id !== entry.approval.id);
  setApprovals(threadId, [...list, entry]);
}

function dropApproval(threadId, approvalId) {
  const list = approvalsOf(threadId);
  const left = list.filter((e) => e.approval.id !== approvalId);
  if (left.length !== list.length) setApprovals(threadId, left);
}

/** Asks the daemon what is still open: after a reload, a lost connection or a refused answer. */
async function loadApprovals(threadId) {
  if (!threadId) return;
  for (let attempt = 0; attempt < 3; attempt++) {
    const before = approvalChanges.get(threadId) || 0;
    try {
      const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/approvals`);
      if (!res.ok) return;
      const list = ((await res.json()).approvals || []).filter((e) => e?.approval?.id);
      if ((approvalChanges.get(threadId) || 0) !== before) continue;
      showOpenApprovals(threadId, list);
      return;
    } catch (_) {
      return;
    }
  }
}

/** The open questions of all chats, and which of them wait for approval before they start: an event
    of a chat that is not open here may have been missed. */
async function loadOpenApprovals() {
  const before = new Map(approvalChanges);
  try {
    const res = await api("/api/v1/approvals");
    if (!res.ok) return;
    const { approvals, gates } = await res.json();
    const known = String([...gatedChats]);
    noteGates(gates || []);
    if (String([...gatedChats]) !== known) paintAttention();
    const byThread = new Map([...openApprovals.keys()].map((id) => [id, []]));
    for (const e of approvals || []) {
      if (!e?.thread_id || !e.approval?.id) continue;
      byThread.set(e.thread_id, [...(byThread.get(e.thread_id) || []), e]);
    }
    byThread.forEach((list, threadId) => {
      // An event that came in between is newer than this answer.
      if (approvalChanges.get(threadId) === before.get(threadId)) showOpenApprovals(threadId, list);
    });
  } catch (_) {
    /* asked again with the next connection */
  }
}

/** Takes over what the daemon says is open, unless the page shows just that. */
function showOpenApprovals(threadId, list) {
  const ids = (l) => l.map((e) => e.approval.id).join("\n");
  if (ids(list) !== ids(approvalsOf(threadId))) setApprovals(threadId, list);
}

/** Characters that can make a command look like another one are written out. */
function visibleText(text) {
  return String(text ?? "").replace(
    /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060-\u2069\ufeff]/g,
    (c) => (c === "\r" ? "" : `⟨U+${c.codePointAt(0).toString(16).toUpperCase().padStart(4, "0")}⟩`)
  );
}

const CAREFUL_NOTE = "Check this one carefully before you allow it.";

function approvalCard({ provider_id: providerId, approval, thread_id: threadId }) {
  const card = document.createElement("section");
  card.className = "approval-card";
  card.dataset.approval = approval.id;
  const titleId = `approval-${++approvalCard.count}`;
  card.setAttribute("aria-labelledby", titleId);
  const brand = providerBrand(providerId);
  const host = [state.activeThread, ...state.threads].find((t) => t?.thread_id === threadId)?.computer;
  const questions = Array.isArray(approval.questions) ? approval.questions : [];
  const scope = approval.can_allow_session && !questions.length ? visibleText(approval.session_scope).trim() : "";
  let detail = visibleText(approval.detail).trim();
  const careful = detail.startsWith(CAREFUL_NOTE);
  if (careful) detail = detail.slice(CAREFUL_NOTE.length).trim();
  const lines = detail ? detail.split("\n") : [];
  // Claude made one by itself and asks whether it may begin.
  const isPlan = approval.title === "Plan" && detail;
  const isDiff = lines.some((l) => /^(@@ |diff --git |\+\+\+ |--- )/.test(l));
  const detailHtml = isDiff
    ? lines
        .map((l) => `<span class="${l.startsWith("+") ? "is-add" : l.startsWith("-") ? "is-del" : ""}">${escapeHtml(l)}\n</span>`)
        .join("")
    : escapeHtml(detail);
  card.innerHTML = `
    <div class="approval-head">
      <span class="approval-icon" aria-hidden="true">${brand.svg}</span>
      <strong id="${titleId}" class="approval-title">${escapeHtml(visibleText(approval.title) || "May this go on?")}</strong>
      <span class="approval-count" hidden></span>
    </div>
    ${careful ? `<p class="approval-careful">${CAREFUL_NOTE}</p>` : ""}
    ${
      isPlan
        ? `<div class="ai-prose approval-plan" tabindex="0" aria-label="The plan of ${escapeHtml(brand.company)}">${cachedMessageMarkdown(detail)}</div>`
        : detail
        ? `<pre class="approval-detail" tabindex="0" aria-label="Exactly what ${escapeHtml(brand.company)} asks for">${detailHtml}</pre>`
        : ""
    }
    ${lines.length > 12 && !isPlan ? `<p class="approval-where">${lines.length} lines. Scroll to see all of them.</p>` : ""}
    ${approval.cwd ? `<p class="approval-where">In <code>${escapeHtml(visibleText(approval.cwd))}</code>${host ? ` on ${escapeHtml(host)}` : ""}</p>` : ""}
    <form class="approval-form" autocomplete="off" novalidate>
      ${questions.map((q, i) => questionHtml(q, `${titleId}-${i}`)).join("")}
      <div class="approval-actions">
        ${
          questions.length
            ? `<button type="submit" class="quiet-btn is-solid" data-decide="answers" disabled>Send answer</button>
               <button type="button" class="quiet-btn" data-decide="deny">Do not answer</button>`
            : `<button type="button" class="quiet-btn${isPlan ? " is-solid" : ""}" data-decide="allow">${isPlan ? "Start" : "Allow"}</button>
               ${
                 approval.can_allow_session
                   ? `<button type="button" class="quiet-btn" data-decide="allow_for_session"${scope ? ` aria-describedby="${titleId}-scope"` : ""} title="Do not ask again for this while the tool keeps running">Allow for this chat</button>`
                   : ""
               }
               <button type="button" class="quiet-btn" data-decide="deny">${isPlan ? "Not yet" : "Deny"}</button>`
        }
        <span class="approval-status" role="status"></span>
      </div>
      ${scope ? `<p id="${titleId}-scope" class="approval-where approval-scope">Allow for this chat also covers:\n${escapeHtml(scope)}</p>` : ""}
    </form>`;
  const form = card.querySelector("form");
  form.addEventListener("input", (ev) => {
    // Typing an answer picks it.
    const other = ev.target.closest("[data-free]")?.closest(".approval-option")?.querySelector("[data-other]");
    if (other && ev.target.value) other.checked = true;
    const send = form.querySelector('[data-decide="answers"]');
    if (send) send.disabled = !readAnswers(card, questions);
  });
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const answers = readAnswers(card, questions);
    if (answers) decideApproval(card, { answers });
  });
  card.addEventListener("click", (ev) => {
    const choice = ev.target.closest("[data-decide]")?.dataset.decide;
    if (choice && choice !== "answers") decideApproval(card, choice);
  });
  // A key that is still held down from the message box must never decide anything.
  card.addEventListener("keydown", (ev) => {
    if (ev.repeat && (ev.key === "Enter" || ev.key === " ") && ev.target.closest("button")) ev.preventDefault();
  });
  return card;
}
approvalCard.count = 0;

function questionHtml(q, id) {
  const options = Array.isArray(q.options) ? q.options : [];
  const many = /\(You can choose more than one\.\)\s*$/.test(q.text || "");
  const type = many ? "checkbox" : "radio";
  const field = (label) =>
    `<input class="approval-input" data-free type="${q.secret ? "password" : "text"}" autocomplete="${
      q.secret ? "new-password" : "off"
    }" spellcheck="false" aria-label="${label}" placeholder="${label}" />`;
  return `
    <fieldset class="approval-question" data-question>
      <legend>${escapeHtml(visibleText(q.text))}</legend>
      ${options
        .map(
          (o, i) => `
        <label class="approval-option"><input type="${type}" name="${id}" data-option="${i}" /><span>${escapeHtml(visibleText(o))}</span></label>`
        )
        .join("")}
      ${
        options.length && q.free_text
          ? `<div class="approval-option"><input type="${type}" name="${id}" data-other aria-label="Another answer" />${field("Another answer")}</div>`
          : options.length
            ? ""
            : field("Your answer")
      }
    </fieldset>`;
}

/** {question id: [answers]}, or null while a question has none. */
function readAnswers(card, questions) {
  const answers = {};
  const blocks = card.querySelectorAll("[data-question]");
  for (const [i, q] of questions.entries()) {
    const block = blocks[i];
    const typed = block.querySelector("[data-free]")?.value || "";
    const other = block.querySelector("[data-other]");
    const picked = [...block.querySelectorAll("[data-option]:checked")].map((el) => q.options[Number(el.dataset.option)]);
    if (other ? other.checked : typed) {
      if (!typed.trim()) return null;
      picked.push(typed);
    }
    if (!picked.length) return null;
    answers[q.id] = picked;
  }
  return answers;
}

async function decideApproval(card, decision) {
  const threadId = state.activeThreadId;
  const id = card.dataset.approval;
  if (card.classList.contains("is-busy") || performance.now() - approvalsMovedAt < 350) return;
  const status = card.querySelector(".approval-status");
  // A card that is out of reach loses the focus: renderApprovals passes it on.
  card.dataset.hadFocus = card.contains(document.activeElement) ? "1" : "";
  const setBusy = (busy) => {
    card.classList.toggle("is-busy", busy);
    card.querySelector("form").inert = busy;
  };
  setBusy(true);
  status.classList.remove("is-error");
  status.textContent = decision === "deny" ? "Denying…" : decision.answers ? "Sending…" : "Allowing…";
  try {
    const res = await api(
      `/api/v1/threads/${encodeURIComponent(threadId)}/approvals/${encodeURIComponent(id)}`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ decision }),
      }
    );
    // Refused: either somebody else was faster, or the tool did not take this answer.
    const refused = res.ok ? "" : await responseErrorText(res, "The answer was not sent");
    if (res.status === 409) await loadApprovals(threadId);
    if (res.ok || !approvalsOf(threadId).some((e) => e.approval.id === id)) {
      if (refused) showToast(refused);
      // A secret answer does not stay in the page.
      card.querySelectorAll("[data-free]").forEach((el) => (el.value = ""));
      dropApproval(threadId, id);
      return;
    }
    status.textContent = refused;
  } catch (_) {
    status.textContent = "Could not reach the Mirk service. Try again.";
  }
  status.classList.add("is-error");
  setBusy(false);
}

/** Adds and removes single cards: what is typed or focused in the others stays. */
function renderApprovals() {
  const box = document.getElementById("chat-approvals");
  if (!box) return;
  const shown = String(state.activeThreadId || "");
  let back = [];
  if (box.dataset.thread !== shown) {
    putCardsAway(box.dataset.thread, [...box.children]);
    back = cardsPutAway.get(shown) || [];
    cardsPutAway.delete(shown);
    box.dataset.thread = shown;
    box.replaceChildren();
  }
  const list = approvalsOf(state.activeThreadId);
  box.append(...back);
  const cards = new Map([...box.children].map((c) => [c.dataset.approval, c]));
  const wanted = new Set(list.map((e) => e.approval.id));
  let moved = back.length > 0;
  let hadFocus = false;
  cards.forEach((card, id) => {
    if (wanted.has(id)) return;
    hadFocus = hadFocus || card.dataset.hadFocus === "1" || card.contains(document.activeElement);
    card.remove();
    moved = true;
  });
  const added = list.filter((e) => !cards.has(e.approval.id));
  added.forEach((e) => box.append(approvalCard(e)));
  if (moved || added.length) approvalsMovedAt = performance.now();
  [...box.children].forEach((card, i, all) => {
    const count = card.querySelector(".approval-count");
    count.hidden = all.length < 2;
    count.textContent = `${i + 1} of ${all.length}`;
  });
  if (hadFocus) {
    // Never onto a button of the next card.
    const next = box.firstElementChild;
    if (next) {
      next.tabIndex = -1;
      next.focus({ preventScroll: true });
    } else document.getElementById("composer-input")?.focus({ preventScroll: true });
  }
  if (added.length) {
    const first = added[0];
    announce(`${providerBrand(first.provider_id).company} needs your answer: ${first.approval.title || ""}`);
  }
  // Only for the first one: the card someone is reading must not move away.
  if (chatEnd.isFollowed && (back.length || (added.length && cards.size === 0))) {
    scrollChatToEnd(document.getElementById("chat-scroller"));
  }
}

/* Sessions of the tools on this computer, also those that run in a terminal or another app. */
const toolSessions = { list: [], errors: [], byThread: new Map(), askedAt: 0, asking: false, askAgain: false };
const SESSION_POLL_MS = 60000;
const SESSION_POLL_AWAY_MS = 120000;
/** What this page saw itself: chat id -> {state, at}. The list can be older than that. */
const seenToolStates = new Map();

function noteToolState(threadId, toolState) {
  seenToolStates.set(threadId, { state: toolState, at: Date.now() });
  const session = toolSessions.byThread.get(threadId);
  if (session) session.state = toolState;
}

/** Whether the person is at this window. It can also be seen while another one is in front. */
const isInFront = () => !document.hidden && document.hasFocus();

/** Questions that only look for news come less often while the person is somewhere else. */
const paced = (ms, awayMs) => (isInFront() ? ms : awayMs);

/** Endless animations stand still while the person is somewhere else: each of them keeps the
    graphics card busy. */
function initAwayMark() {
  const paint = () => document.documentElement.classList.toggle("is-away", !isInFront());
  window.addEventListener("focus", paint);
  window.addEventListener("blur", paint);
  document.addEventListener("visibilitychange", paint);
  paint();
}

/** Asking makes the daemon look at the tools, so it is done only while the list can be seen. */
function toolSessionsInView() {
  return !document.hidden && !state.isBooting && sidebarIsOpen();
}

/** The list has come into view: what is shown must not be old. */
function lookAtSessions() {
  loadToolSessions(20000);
  loadRemoteSessions(REMOTE_POLL_MS - 5000);
}

/** Brings the sessions and the loaded chats together, whichever of the two came last. The list of
    sessions can be older than a chat that a scan or a click has made since. */
function matchToolSessions() {
  const threads = new Map(state.threads.map((t) => [t.thread_id, t]));
  const imported = new Map(state.threads.map((t) => [t.external_session_id, t.thread_id]));
  toolSessions.byThread = new Map();
  toolSessions.list.forEach((s) => {
    s.thread_id ||= imported.get(s.id) || null;
    if (!s.thread_id) return;
    toolSessions.byThread.set(s.thread_id, s);
    const thread = threads.get(s.thread_id);
    if (s.remote !== true || !thread) return;
    // The daemon keeps this mark, so the chat stays in Remote when the session ends.
    thread.remote = true;
    thread.remoteKind = s.kind;
  });
}

/** Without an age this loads what the daemon has found meanwhile. That is no new look at the tools, so
    it does not put off the next one. */
async function loadToolSessions(maxAgeMs = 0) {
  if (toolSessions.asking) {
    // News: the answer that is on its way may be older.
    if (!maxAgeMs) toolSessions.askAgain = true;
    return;
  }
  if (!toolSessionsInView() || Date.now() - toolSessions.askedAt < maxAgeMs) return;
  toolSessions.asking = true;
  if (maxAgeMs) toolSessions.askedAt = Date.now();
  try {
    const res = await api("/api/v1/agent-sessions", {}, { patient: true });
    if (!res.ok) return;
    const data = await res.json();
    toolSessions.list = Array.isArray(data.sessions) ? data.sessions : [];
    toolSessions.errors = Array.isArray(data.errors) ? data.errors : [];
    matchToolSessions();
    toolSessions.list.forEach((s) => {
      const seen = seenToolStates.get(s.thread_id);
      if (seen && seen.at > (Date.parse(s.checked_at) || 0)) s.state = seen.state;
      else if (seen) seenToolStates.delete(s.thread_id);
    });
    if (state.historyTab === "remote") renderFolderTree();
    else {
      renderHistoryTabs();
      renderRunningNow();
      paintAttention();
    }
    renderConnectionsModal();
  } catch (_) {
    /* the next look tries again */
  } finally {
    toolSessions.asking = false;
    if (toolSessions.askAgain) {
      toolSessions.askAgain = false;
      loadToolSessions();
    }
  }
}

/** While something runs or waits, in case one of the events was lost. */
function checkOpenApprovals() {
  const works = (s) => s.state === "working" || waitsForPerson(s);
  const waits = openApprovals.size || gatedChats.size;
  if (state.inFlight.size || state.workingSessions.size || waits || isSessionWorking() || toolSessions.list.some(works)) {
    loadOpenApprovals();
  }
}

const waitsForPerson = (session) => /^needs_/.test(session?.state || "");

const sessionState = (session) =>
  waitsForPerson(session)
    ? "needs"
    : session?.state === "working"
      ? "working"
      : session?.open_elsewhere
        ? "elsewhere"
        : "";

/** "needs", "working", "elsewhere" or "" for a chat in the sidebar. */
function chatState(threadId) {
  const reported = sessionState(toolSessions.byThread.get(threadId));
  const open = threadId === state.activeThreadId;
  const atGate = open ? state.sessionState === "WAITING_APPROVAL" : gatedChats.has(threadId);
  if (approvalsOf(threadId).length || reported === "needs" || atGate) return "needs";
  const works = open ? isSessionWorking() : state.inFlight.has(threadId) || workingThreads.has(threadId);
  return works ? "working" : reported;
}

const CHAT_STATE_LABELS = { needs: "Needs you", working: "Working", elsewhere: "Open elsewhere" };
const CHAT_STATE_TIPS = {
  needs: "Waits for your answer",
  working: "Working",
  elsewhere: `Open in another program on ${HERE_NAME}`,
};

/** Puts the state on the rows that are there; the list itself is not drawn again. In Remote the state
    is the group a row stands in, so there the row moves. */
function paintAttention(remote) {
  if (state.historyTab === "remote") drawRemoteList(remote);
  const waiting = [];
  const folders = new Set();
  const states = new Map();
  state.threads.forEach((t) => {
    const s = chatState(t.thread_id);
    if (s) states.set(t.thread_id, s);
    if (s !== "needs") return;
    waiting.push(t);
    folders.add(t.folder);
  });
  const paint = (el, s) => {
    if ((el.dataset.state || "") === s) return;
    el.dataset.state = s;
    const mark = el.querySelector(".thread-state");
    mark.textContent = s ? CHAT_STATE_LABELS[s] : "";
    mark.title = s ? CHAT_STATE_TIPS[s] : "";
  };
  const ownRows = state.historyTab === "remote" ? [] : document.querySelectorAll("#folder-tree-container .thread-row");
  ownRows.forEach((row) => paint(row, states.get(row.dataset.threadId) || ""));
  // Branches that are not shown speak through the line that opens them.
  document.querySelectorAll("#folder-tree-container .thread-parts-btn").forEach((btn) => {
    const hidden = btn.getAttribute("aria-expanded") === "true" ? [] : state.threads.filter((t) => t.main_id === btn.dataset.partsOf);
    const found = new Set(hidden.map((t) => states.get(t.thread_id)));
    paint(btn, ["needs", "working", "elsewhere"].find((s) => found.has(s)) || "");
  });
  document.querySelectorAll("#folder-tree-container .folder-group").forEach((group) =>
    group.classList.toggle(
      "has-waiting",
      Boolean(group.querySelector('.thread-row[data-state="needs"], .thread-parts-btn[data-state="needs"]'))
    )
  );
  document.querySelectorAll("[data-rail-folder]").forEach((btn) =>
    btn.classList.toggle("has-waiting", folders.has(btn.dataset.railFolder))
  );
  const title =
    waiting.length === 0
      ? "Mirk"
      : waiting.length === 1
        ? `Needs you: ${stageClip(waiting[0].title, 60)} – Mirk`
        : `${waiting.length} chats need you – Mirk`;
  if (document.title !== title) document.title = title;
  const news = waiting.filter((t) => !toldWaiting.has(t.thread_id));
  if (news.length) askAttention();
  news.forEach((t) => tellNews(t, "Needs your answer"));
  toldWaiting = new Set(waiting.map((t) => t.thread_id));
}
/** The chats that asked something the last time. */
let toldWaiting = new Set();

/** What the Remote tab lists of a tool, and how its card in Providers explains that. */
const REMOTE_TOOLS = [
  {
    provider: "claude_code",
    kind: "claude",
    name: "Claude",
    source: "claude_code",
    sources: ["claude_code", "claude_app", "claude_cloud", "claude_remote"],
    about: "Sessions of your Claude account: in the cloud, and opened with Remote Control on any of your computers.",
  },
  {
    provider: "openai_codex",
    kind: "codex",
    name: "Codex",
    source: "codex_cli",
    sources: ["codex_cli", "codex_cloud"],
    about: `Chats started from the ChatGPT phone app on ${HERE_NAME}, and Codex cloud chats started or added in Mirk.`,
  },
  {
    provider: "antigravity",
    kind: "antigravity",
    name: "Antigravity",
    source: "antigravity",
    sources: ["antigravity", "antigravity_cloud"],
    about: `Chats used through Remote Control on ${HERE_NAME}.`,
  },
];

let lastRemoteTools = "";

/** Remembers which tools of the Remote tab are ready; whether that is news. */
function noteRemoteTools() {
  const ready = REMOTE_TOOLS.filter((tool) => providerById(tool.provider)?.ready)
    .map((tool) => tool.kind)
    .join();
  const isNews = ready !== lastRemoteTools;
  lastRemoteTools = ready;
  return isNews;
}

/** The tool of a remote chat. A chat that began in Mirk or in another tool has it from its session,
    or from the command that continues the session in a terminal. */
function remoteToolOf(t) {
  const kind = t.remoteKind || String(t.resume_cmd || "").split(" ")[0];
  return (
    REMOTE_TOOLS.find((tool) => tool.sources.includes(t.source_agent)) ||
    REMOTE_TOOLS.find((tool) => tool.kind === kind)
  );
}

/** What a row of the sidebar shows of a chat in Mirk. */
function rowOfThread(t) {
  return { threadId: t.thread_id, title: t.title, source: t.source_agent, updatedAt: t.updated_at || t.created_at };
}

const newestFirst = (x, y) => (Date.parse(y.updatedAt) || 0) - (Date.parse(x.updatedAt) || 0);

/** The chats of this computer, each with its branches and earlier parts. A chat stands where the
    newest of them all would. */
function chatFamilies(threads) {
  const parts = new Map();
  threads.forEach((t) => t.main_id && parts.set(t.main_id, [...(parts.get(t.main_id) || []), t]));
  return threads
    .filter((t) => !t.main_id)
    .map((main) => {
      const own = (parts.get(main.thread_id) || []).sort((x, y) => newestFirst(rowOfThread(x), rowOfThread(y)));
      const [updatedAt] = [main, ...own].map(rowOfThread).sort(newestFirst).map((row) => row.updatedAt);
      return { main, parts: own, updatedAt };
    })
    .sort(newestFirst);
}

/** Since when a chat or something that stands under it is pinned, "" if nothing is. */
const pinOf = ({ main, parts }) => [main, ...parts].map((t) => t.pinned_at).filter(Boolean).sort()[0] || "";

/** Whether the branches of a chat are shown: what the person chose, else when one of them is open. */
const partsOpen = new Map();
const arePartsOpen = ({ main, parts }) =>
  partsOpen.get(main.thread_id) ?? parts.some((t) => t.thread_id === state.activeThreadId);

const counted = (n, one, many = `${one}s`) => (n ? `${n} ${n === 1 ? one : many}` : "");

/** A chat in Local with what belongs to it. `more` goes to its row. */
function chatFamilyHtml(family, { open = arePartsOpen(family), ...more } = {}) {
  const { main, parts } = family;
  const pinned = main.archived ? undefined : Boolean(pinOf(family));
  const row = chatRowHtml({ ...rowOfThread(main), archived: Boolean(main.archived), pinned, ...more });
  if (!parts.length) return row;
  const earlier = parts.filter((t) => t.part === "earlier").length;
  const label = joined(counted(parts.length - earlier, "branch", "branches"), counted(earlier, "earlier part"));
  // The time of the chat is its own: a branch that is newer says so here.
  const newest = rowOfThread(parts[0]).updatedAt;
  const when = newestFirst({ updatedAt: newest }, rowOfThread(main)) > 0 ? timeHtml(newest) : "";
  const id = escapeHtml(main.thread_id);
  return `${row}
    <button type="button" class="thread-parts-btn" data-parts-of="${id}" aria-expanded="${open}" aria-label="${label} of ${escapeHtml(main.title)}">
      <svg class="folder-chevron" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg>
      <span>${label}</span><span class="thread-state"></span>${when}
    </button>${
      open
        ? parts
            .map((t) =>
              chatRowHtml({
                ...rowOfThread(t),
                part: t.part,
                facts: [t.part === "earlier" ? "Earlier part of the chat above" : "Branch of the chat above"],
              })
            )
            .join("")
        : ""
    }`;
}

/** The same for a session of a tool, which opens as a chat on a click. */
function rowOfSession(s) {
  const source = REMOTE_TOOLS.find((tool) => tool.kind === s.kind)?.source;
  return {
    session: s,
    title: tidyThreadTitle(s.title || `${sourceAgentMeta(source).label} session`),
    source,
    updatedAt: s.updated_at_ms ? new Date(s.updated_at_ms).toISOString() : "",
    cwd: s.cwd,
  };
}

const timeHtml = (at) => {
  const when = relTime(at);
  return when ? `<span class="thread-time" data-at="${escapeHtml(at)}">${escapeHtml(when)}</span>` : "";
};

/** The times in the lists go on, also when nothing else changes. */
function paintTimes() {
  document.querySelectorAll(".thread-time[data-at]").forEach((el) => {
    const when = relTime(el.dataset.at);
    if (when && el.textContent !== when) el.textContent = when;
  });
}

const PART_ICONS = {
  branch:
    '<circle cx="6" cy="5" r="2.2"/><circle cx="6" cy="19" r="2.2"/><circle cx="18" cy="8" r="2.2"/><path d="M6 7.2v9.6M18 10.2c0 3.6-5 4.3-9.4 5.4"/>',
  earlier: '<circle cx="12" cy="12" r="8.5"/><polyline points="12 7.5 12 12 15 14"/>',
};
const PIN_PATHS = '<path d="M9 3.5h6M10 3.5v6l-3 3.2V14h10v-1.3l-3-3.2v-6"/><path d="M12 14v6.5"/>';
const ARCHIVE_PATHS = '<rect x="3" y="4" width="18" height="5" rx="1.5"/><path d="M5 9v9a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V9"/>';

/** One chat in the sidebar. The state is painted later, so that it alone never draws the list again.
    Rows of the Remote tab have a second line, `sub`, and an id of the session, `remoteId`. A row with
    `archived` can be put away or taken back, one with `pinned` can be kept at the top. */
function chatRowHtml(row) {
  const { threadId, session, remoteId, title, source, updatedAt, where = "", sub = "", mark = "", busy = false } = row;
  const { part, archived, pinned } = row;
  const src = sourceAgentMeta(source);
  const when = relTime(updatedAt);
  const tip = [title, src.label, ...(row.facts || [row.cwd]), when && new Date(updatedAt).toLocaleString()];
  const target = remoteId
    ? `data-remote-id="${escapeHtml(remoteId)}"`
    : threadId
      ? `data-open-thread="${escapeHtml(threadId)}"`
      : `data-run-id="${escapeHtml(session.id)}" data-run-kind="${escapeHtml(session.kind)}"`;
  const name = `<span class="thread-title-text">${escapeHtml(title)}${
    where ? ` <span class="running-where">${escapeHtml(where)}</span>` : ""
  }</span>`;
  // A session of the list stays there; only the copy of its messages can go.
  const removes = remoteId ? "Remove from Mirk" : "Delete chat";
  const puts = archived ? "Take back from the archive" : "Archive chat";
  const pins = pinned ? "Unpin chat" : "Pin chat";
  return `
    <div class="thread-row${sub ? " has-sub" : ""}${part ? " is-part" : ""}${archived === undefined ? "" : " can-archive"}${pinned === undefined ? "" : " can-pin"}${threadId && threadId === state.activeThreadId ? " is-active" : ""}"${
      threadId ? ` data-thread-id="${escapeHtml(threadId)}"` : ""
    }${mark ? ` data-state="${mark}"` : ""}>
      <button type="button" class="thread-select-btn" ${target} title="${escapeHtml(tip.filter(Boolean).join(" · "))}"${
        busy ? ' aria-busy="true"' : ""
      }>
        <span class="thread-icon" aria-label="${escapeHtml(src.label)}">${
          part
            ? `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${PART_ICONS[part] || PART_ICONS.branch}</svg>`
            : src.brand.svg
        }</span>
        ${name}${sub ? `<span class="thread-sub">${escapeHtml(sub)}</span>` : ""}
        <span class="thread-state"${mark ? ` title="${CHAT_STATE_TIPS[mark]}"` : ""}>${mark ? CHAT_STATE_LABELS[mark] : ""}</span>
        ${timeHtml(updatedAt)}
      </button>
      ${
        pinned === undefined
          ? ""
          : `<button type="button" class="thread-del-btn thread-pin-btn${pinned ? " is-pinned" : ""}" data-pin-row="${escapeHtml(
              threadId || remoteId
            )}" aria-label="${pins}: ${escapeHtml(title)}" title="${pins}">
        <svg width="13" height="13" viewBox="0 0 24 24" fill="${pinned ? "currentColor" : "none"}" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${PIN_PATHS}</svg>
      </button>`
      }${
        archived === undefined
          ? ""
          : `<button type="button" class="thread-del-btn thread-archive-btn" data-archive-thread="${escapeHtml(threadId)}" data-archived="${
              archived ? 1 : 0
            }" aria-label="${puts}: ${escapeHtml(title)}" title="${puts}">
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ARCHIVE_PATHS}${
              archived ? '<path d="M12 17v-5M9.5 14.2 12 11.7l2.5 2.5"/>' : '<path d="M10 13h4"/>'
            }</svg>
      </button>`
      }${
        threadId && !row.keep
          ? `<button type="button" class="thread-del-btn" data-del-thread="${escapeHtml(threadId)}" data-verb="${
              remoteId ? "Remove" : "Delete"
            }" aria-label="${removes}: ${escapeHtml(title)}" title="${removes}${remoteId ? ". The session stays on claude.ai." : ""}">
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><line x1="6" y1="6" x2="18" y2="18"/><line x1="18" y1="6" x2="6" y2="18"/></svg>
      </button>`
          : ""
      }
    </div>`;
}

const RUNNING_NOW_MAX = 5;
let runningNowAll = false;
let lastRunningNowHtml = "";

/** Sessions that run now and are not in the list below. */
function renderRunningNow() {
  const box = document.getElementById("running-now");
  if (!box) return;
  const byId = new Map(state.threads.map((t) => [t.thread_id, t]));
  // The closed archive shows no rows.
  const isShown = (t) => archive.open || !(byId.get(t.main_id) || t).archived;
  const listed = new Set(state.threads.filter(isShown).map((t) => t.thread_id));
  const running =
    state.historyTab === "local" && !state.searchQuery.trim()
      ? toolSessions.list.filter((s) => (s.state !== "idle" || s.open_elsewhere) && !listed.has(s.thread_id))
      : [];
  const shown = runningNowAll ? running : running.slice(0, RUNNING_NOW_MAX);
  const rows = shown.map((s) =>
    chatRowHtml({
      ...rowOfSession(s),
      updatedAt: "",
      where: s.cwd ? splitPathParts(s.cwd).base : "",
      mark: sessionState(s) || "elsewhere",
    })
  );
  const html = running.length
    ? `<h2 id="running-now-title" class="running-now-title">Running now</h2>${rows.join("")}${
        running.length > shown.length
          ? `<button type="button" class="running-more" data-run-more>Show ${running.length - shown.length} more</button>`
          : ""
      }`
    : "";
  if (html === lastRunningNowHtml) return;
  lastRunningNowHtml = html;
  const restoreFocus = keepFocus(box);
  box.hidden = !html;
  box.innerHTML = html;
  restoreFocus();
}

async function openToolSession(btn) {
  if (btn.getAttribute("aria-busy") === "true") return;
  const { runKind: kind, runId: id } = btn.dataset;
  const known = toolSessions.list.find((s) => s.kind === kind && s.id === id)?.thread_id;
  const navigation = openThreadSeq;
  btn.setAttribute("aria-busy", "true");
  try {
    let threadId = known;
    if (!threadId) {
      const res = await api("/api/v1/agent-sessions/open", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ kind, id }),
      }, { patient: true });
      if (!res.ok) {
        showToast(await responseErrorText(res, "Could not open this session"), true);
        return;
      }
      threadId = (await res.json()).thread_id;
      const session = toolSessions.list.find((s) => s.kind === kind && s.id === id);
      if (session) session.thread_id = threadId;
      await loadFoldersAndThreads(false);
    }
    // Whoever opened another chat meanwhile stays there.
    if (navigation !== openThreadSeq) return;
    setNavOpen(false);
    await openThread(threadId);
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
  } finally {
    btn.removeAttribute("aria-busy");
  }
}

function initAttention() {
  document.getElementById("running-now")?.addEventListener("click", (ev) => {
    if (ev.target.closest("[data-run-more]")) {
      runningNowAll = true;
      renderRunningNow();
      return;
    }
    const btn = ev.target.closest("[data-run-id]");
    if (btn) openToolSession(btn);
  });
  // Looks often whether it is time: a question in between would otherwise cost a whole round.
  setInterval(() => loadToolSessions(paced(SESSION_POLL_MS, SESSION_POLL_AWAY_MS)), 5000);
  setInterval(() => {
    if (needsRemoteList()) loadRemoteSessions(REMOTE_POLL_MS - 1000);
  }, REMOTE_POLL_MS);
  // It knows itself when the next look is due.
  setInterval(refreshRemoteChat, 5000);
  // Also while the window is in the background: its title in the taskbar calls the person.
  setInterval(checkOpenApprovals, 5000);
  document.addEventListener("visibilitychange", () => {
    lookAtSessions();
    refreshRemoteChat();
  });
  window.addEventListener("focus", () => {
    loadToolSessions(SESSION_POLL_MS - 1000);
    refreshRemoteChat();
  });
}

/* ---------- Remote: sessions in the cloud, on other computers, or opened as remote here ---------- */
const CLOUD_CHATS = {
  codex_cloud: { name: "Codex", brand: "openai" },
  claude_remote: { name: "Claude", brand: "claude" },
  // Earlier versions of Mirk reached these with an API key. They can be read and handed over.
  claude_cloud: { name: "Claude", brand: "claude", readOnly: true },
  antigravity_cloud: { name: "Antigravity", brand: "antigravity", readOnly: true },
  jules_cloud: { name: "Jules", brand: "gemini", readOnly: true },
};

/** Read-only chats the person chose to continue on this computer. */
const handedOver = new Set();
/** Chats whose session Claude no longer has, as the daemon said last. */
const goneSessions = new Set();

/** The cloud agent of a chat, or null once a model of this computer has taken it over. */
function cloudAgentOf(thread) {
  const agent = CLOUD_CHATS[thread?.source_agent] || null;
  const takesNothing = agent?.readOnly || goneSessions.has(thread?.thread_id);
  if (takesNothing && (thread.handoff_from || handedOver.has(thread.thread_id))) return null;
  return agent;
}

/** `GET /api/v1/remote/status`: whether Codex cloud chats can be started from here. */
let codexCloud = null;
async function loadRemoteStatus() {
  try {
    const res = await api("/api/v1/remote/status", {}, { patient: true });
    if (!res.ok) return;
    codexCloud = (await res.json()).codex_cloud || null;
    renderRemotePanel();
    renderConnectionsModal();
  } catch (_) {
    /* asked again when the tab is opened */
  }
}

/** `GET /api/v1/remote/sessions`: what the tools list of the person's account. `tools` is null until
    the first answer. */
const remoteList = { tools: null, problem: "", lost: 0, askedAt: 0, asking: false, again: null, trying: false, timer: 0 };
const REMOTE_POLL_MS = 60000;
/** Session id -> chat made since the list was last asked for: only that answer does not know it yet. */
const openedRemote = new Map();
/** Sessions whose chat is being made. */
const openingRemote = new Set();

const ARCHIVE_PAGE = 50;
/** The groups that are closed at first, by their ids. Their rows count nowhere. */
const remoteFolds = {
  earlier: { open: false, shown: ARCHIVE_PAGE },
  archived: { open: false, shown: ARCHIVE_PAGE },
};

const REMOTE_GROUPS = [
  { id: "needs_you", name: "Needs you", mark: "needs" },
  { id: "working", name: "Working", mark: "working" },
  { id: "idle", name: "Recent", mark: "" },
  // One session is one row above. What else there is of it stands here, so nothing is lost.
  {
    id: "earlier",
    name: "Earlier entries",
    mark: "",
    hint: "Offline sessions with the same title as one above, and other chats of the sessions above.",
  },
  { id: "archived", name: "Archived", mark: "" },
];

const REMOTE_PLACES = { cloud: "Cloud", this_computer: "This computer", computer: "Other computer" };

/** A chat with the messages of a session that runs elsewhere. */
const isRemoteCopy = (thread) => thread?.source_agent === "claude_remote";

const allRemoteSessions = () => (remoteList.tools || []).flatMap((tool) => tool.sessions);

/** The session behind the open chat; undefined for other chats and while the list is not there. */
function openRemoteSessionOfChat() {
  if (!isRemoteCopy(state.activeThread)) return undefined;
  const id = state.activeThreadId;
  const sessions = allRemoteSessions();
  return sessions.find((s) => s.thread_id === id) || sessions.find((s) => s.others?.includes(id));
}

/** The page of a session, only if it leads where it should. */
const claudePageOf = (session) => (/^https:\/\/claude\.ai\//.test(session?.url || "") ? session.url : "");

function claudePageLink(url, look) {
  return `<a class="${look}" data-remote-page href="${escapeHtml(url)}" target="_blank" rel="noopener noreferrer">Open on claude.ai</a>`;
}

/** Whether what is open now lives from the list. Else it only gives the number on the tab. */
const needsRemoteList = () => state.historyTab === "remote" || isRemoteCopy(state.activeThread);

/** Whether somebody can see what the list is for. */
function remoteListInView() {
  return toolSessionsInView() || (!document.hidden && !state.isBooting && isRemoteCopy(state.activeThread));
}

/** Asks for the list if the last answer is older than `maxAgeMs`. `refresh` makes the daemon ask the
    tools again instead of answering from its memory. */
async function loadRemoteSessions(maxAgeMs = 0, { refresh = false } = {}) {
  if (remoteList.asking) {
    // News: the answer that is on its way may be older.
    if (!maxAgeMs || refresh) remoteList.again = { refresh: refresh || Boolean(remoteList.again?.refresh) };
    return;
  }
  if (!remoteListInView()) {
    if (!maxAgeMs) remoteList.askedAt = 0;
    return;
  }
  if (Date.now() - remoteList.askedAt < maxAgeMs) return;
  remoteList.asking = true;
  remoteList.askedAt = Date.now();
  openedRemote.clear();
  if (refresh) {
    remoteList.trying = true;
    showRemoteSessions();
  }
  const problems = () => [remoteList.problem, ...(remoteList.tools || []).map((t) => t.state === "error" && t.message)];
  const known = problems();
  try {
    const res = await api(`/api/v1/remote/sessions${refresh ? "?refresh=1" : ""}`, {}, { patient: true });
    const tools = res.ok ? (await res.json()).tools : null;
    remoteList.lost = 0;
    if (Array.isArray(tools)) {
      remoteList.problem = "";
      remoteList.tools = tools.map((tool) => ({
        ...tool,
        sessions: (Array.isArray(tool.sessions) ? tool.sessions : []).map((s) => ({
          ...s,
          thread_id: s.thread_id || openedRemote.get(s.id) || null,
        })),
      }));
    } else remoteList.problem = "Could not load the remote sessions.";
  } catch (_) {
    remoteList.lost += 1;
    // A list that is there stays without a word when a look in the background fails.
    if (refresh || !remoteList.tools || remoteList.lost >= LOST_LOOKS_TOLD) {
      remoteList.problem = "Could not reach the Mirk service.";
    }
  }
  remoteList.asking = false;
  const unfinished = remoteList.trying || remoteList.tools?.some((tool) => tool.state === "loading");
  if (remoteList.problem) remoteList.trying = false;
  showRemoteSessions();
  leaveEmptyCopy();
  const news = problems().find((text) => text && !known.includes(text));
  if (news && state.historyTab === "remote") announce(news);
  if (remoteList.again) {
    const next = remoteList.again;
    remoteList.again = null;
    loadRemoteSessions(0, next);
  } else if (unfinished) {
    // An event tells the end of it; this is for a lost one, and for a list that did not change.
    clearTimeout(remoteList.timer);
    remoteList.timer = setTimeout(() => {
      remoteList.trying = false;
      showRemoteSessions();
      loadRemoteSessions(3500);
    }, 4000);
  }
}

/** Brings everything that shows the list up to date. */
function showRemoteSessions() {
  const rows = remoteRows();
  if (state.historyTab === "remote") renderFolderTree(rows);
  else renderHistoryTabs(rows);
  showOpenRemoteSession();
  renderConnectionsModal(rows);
}

/** The session of the open chat has a chat of its own by now, so nobody has to stay in an empty copy. */
function leaveEmptyCopy() {
  const chat = openRemoteSessionOfChat()?.thread_id;
  if (!chat || chat === state.activeThreadId || sessionPage.shown || leaving) return;
  if (state.messages.length || state.pendingQueue.length || isSessionWorking()) return;
  if (document.getElementById("composer-input")?.value.trim()) return;
  openThread(chat);
}

/** Claude no longer has the session of this chat. */
function noteSessionGone(threadId) {
  goneSessions.add(threadId);
  if (threadId === state.activeThreadId) showOpenRemoteSession();
}

function showOpenRemoteSession() {
  if (!isRemoteCopy(state.activeThread)) return;
  syncCloudComposer();
  renderRemoteCard();
  updateSessionPage();
}

/** What a row says under its title. */
const joined = (...parts) => parts.filter(Boolean).join(" · ");

function rowOfListedSession(session, tool, threads) {
  const { thread_id: threadId, repository, branch, detail } = session;
  const place = session.computer || REMOTE_PLACES[session.place] || "Remote";
  // An archived session is never connected, so that says nothing there.
  const where = session.online === false && session.state !== "archived" ? `${place}, offline` : place;
  const busy = openingRemote.has(session.id);
  return {
    remoteId: session.id,
    threadId,
    kind: tool.kind,
    title: tidyThreadTitle(session.title),
    source: REMOTE_TOOLS.find((t) => t.kind === tool.kind)?.source,
    updatedAt: session.last_event_at,
    sub: busy ? "Opening…" : joined(where, String(repository || "").split("/").pop(), detail),
    facts: [where, repository, branch, detail],
    state: session.state,
    busy,
    // The list is Claude's: only a copy of the messages is Mirk's to remove.
    keep: !isRemoteCopy(threads.get(threadId)),
    earlier: session.earlier === true,
    sameAs: session.same_as,
    pinnedAt: session.pinned_at,
  };
}

/** A remote chat that no list names, with the logo of the tool it runs in. */
function rowOfRemoteThread(t) {
  const tool = remoteToolOf(t);
  const place = isRemoteCopy(t) ? "Saved copy" : threadOrigin(t) === "cloud" ? "Cloud" : t.computer || "This computer";
  const folder = projectLabel(t.folder, t.computer);
  return {
    ...rowOfThread(t),
    ...(tool && !tool.sources.includes(t.source_agent) ? { source: tool.source } : {}),
    kind: tool?.kind,
    sub: joined(place, folder),
    facts: [place, folder],
  };
}

/** Every row of the Remote tab with its group. There can be thousands: one drawing makes them once and
    hands them to all its parts. */
function remoteRows() {
  const tools = remoteList.tools || [];
  const threads = new Map(state.threads.map((t) => [t.thread_id, t]));
  const listed = tools.flatMap((tool) => tool.sessions.map((s) => rowOfListedSession(s, tool, threads)));
  const named = new Set(listed.map((row) => row.threadId).filter(Boolean));
  // Chats whose session has a row with another chat.
  const others = new Set(allRemoteSessions().flatMap((s) => s.others || []));
  // Claude's list is complete, but it cannot tell which of its sessions has no chat here yet.
  const complete = new Set(tools.filter((t) => t.kind === "claude" && t.state === "ok").map((t) => t.kind));
  const rows = [
    ...listed,
    ...state.threads.filter((t) => isRemoteChat(t) && !named.has(t.thread_id)).map(rowOfRemoteThread),
    ...remoteSessionsWithoutRow(threads)
      .filter((s) => (s.thread_id ? !named.has(s.thread_id) : !complete.has(s.kind)))
      .map((s) => {
        const folder = folderOfSession(s);
        return { ...rowOfSession(s), kind: s.kind, sub: joined("This computer", folder), facts: ["This computer", folder, s.cwd] };
      }),
  ];
  const placed = rows.map((row) => {
    // What happens on this computer is known here first.
    const here = row.threadId ? chatState(row.threadId) : sessionState(row.session);
    const known = row.earlier || (!row.remoteId && others.has(row.threadId)) ? "earlier" : row.state;
    const group =
      REMOTE_GROUPS.find((g) => g.mark && g.mark === here) || REMOTE_GROUPS.find((g) => g.id === known) || REMOTE_GROUPS[2];
    const pinnedAt = threads.get(row.sameAs || row.threadId)?.pinned_at || row.pinnedAt || "";
    // What its tool has put away stays there. A session that only runs has nothing yet that could be pinned.
    const canPin = group.id !== "archived" && Boolean(threads.has(row.threadId) || row.remoteId);
    return { ...row, group: group.id, mark: group.mark, pinnedAt, pinned: canPin ? Boolean(pinnedAt) : undefined };
  });
  // A chat that went on in a new session is pinned once, where it is now.
  const pinned = new Set(placed.filter((row) => row.pinned && row.threadId).map((row) => row.threadId));
  const mainOf = (row, t = threads.get(row.threadId)) => row.sameAs || (t?.part === "earlier" && t.main_id);
  return placed.map((row) => {
    if (pinned.has(mainOf(row))) return { ...row, pinned: undefined };
    // Nor twice when two sessions are parts of a chat that stands in no list. The newest comes first.
    if (row.pinned && row.sameAs) pinned.add(row.sameAs);
    return row;
  });
}

function remoteNoteHtml(message, tool) {
  return `
    <div class="remote-note is-problem">
      ${tool ? `<span class="thread-icon" aria-hidden="true">${providerBrand(tool.provider).svg}</span>` : ""}
      <span class="remote-note-text">${escapeHtml(message)}
        <button type="button" class="remote-retry" data-remote-retry${
          remoteList.trying ? ' aria-disabled="true">Trying…' : ">Try again"
        }</button></span>
    </div>`;
}

/** Rows without words while the first list is on its way, as high as the real ones. */
const remoteSkeletonHtml = (rows) => `
  <div class="remote-skeleton">
    <span class="sr-only">Loading remote sessions…</span>
    ${'<div class="remote-skeleton-row" aria-hidden="true"><i></i><span><b></b><b></b></span></div>'.repeat(rows)}
  </div>`;

function remoteGroupHtml({ id, name, hint }, rows, searching) {
  const fold = remoteFolds[id];
  if (!rows.length) return "";
  const open = !fold || searching || fold.open;
  const shown = !open ? [] : fold ? rows.slice(0, fold.shown) : rows;
  const label = `${name} <span class="folder-count">${rows.length}</span>`;
  const left = rows.length - shown.length;
  return `
    <div class="remote-group" role="group" aria-labelledby="remote-group-${id}" data-remote-group="${id}">
      <h2 id="remote-group-${id}" class="remote-group-title">${
        fold && !searching
          ? `<button type="button" class="remote-fold" data-remote-fold="${id}" aria-expanded="${open}">${label}
        <svg class="folder-chevron" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg></button>`
          : label
      }</h2>
      ${open && hint ? `<p class="remote-note">${escapeHtml(hint)}</p>` : ""}
      ${shown.map(chatRowHtml).join("")}
      ${
        open && left
          ? `<button type="button" class="running-more" data-remote-more="${id}">Show ${Math.min(left, ARCHIVE_PAGE)} more</button>`
          : ""
      }
    </div>`;
}

function remoteListHtml(all) {
  const words = searchWords();
  const q = words.length > 0;
  const rows = all
    .filter(
      (row) =>
        !q ||
        searchHits.has(row.threadId) ||
        hasWords(foldText([row.title, sourceAgentMeta(row.source).label, ...row.facts].join(" ")), words)
    )
    .sort((x, y) => (Date.parse(y.updatedAt) || 0) - (Date.parse(x.updatedAt) || 0));
  const tools = remoteList.tools || [];
  const loading = remoteList.tools
    ? tools.some((tool) => tool.state === "loading" && !tool.sessions.length)
    : !remoteList.problem;
  const notes = [
    remoteList.problem && remoteNoteHtml(remoteList.problem),
    ...tools
      .filter((tool) => tool.state === "error")
      .map((tool) => {
        const known = REMOTE_TOOLS.find((t) => t.kind === tool.kind);
        return remoteNoteHtml(tool.message || `Could not load the sessions of ${known?.name || "this tool"}.`, known);
      }),
  ];
  const pinned = rows.filter((row) => row.pinned).sort(firstPinnedFirst);
  const groups = [
    pinnedGroupHtml(pinned.map(chatRowHtml)),
    ...REMOTE_GROUPS.map((group) => remoteGroupHtml(group, rows.filter((row) => row.group === group.id && !row.pinned), q)),
  ];
  const skeleton = loading ? remoteSkeletonHtml(rows.length ? 2 : 4) : "";
  const foundHtml = foundInMessagesHtml();
  const isSearching = searchIsRunning || messageSearch;
  const nothing =
    q && !rows.length && !loading && !foundHtml
      ? `<p class="remote-note">${isSearching ? "Searching…" : `No session matches “${escapeHtml(state.searchQuery.trim())}”.`}</p>`
      : "";
  const older = moreChatsHtml(state.threads.filter(isRemoteChat).length, "remote");
  return notes.filter(Boolean).join("") + groups.join("") + nothing + skeleton + older + foundHtml;
}

/** Draws the list of the Remote tab when something in it changed. The focus follows its session, also
    into another group, and what is being read stays where it is. */
function drawRemoteList(rows = remoteRows()) {
  const container = document.getElementById("folder-tree-container");
  if (!container) return;
  const html = remoteListHtml(rows);
  if (html === lastFolderTreeHtml && container.childElementCount) return;
  lastFolderTreeHtml = html;
  const hadFocus = container.contains(document.activeElement);
  const restoreFocus = keepFocus(container, ({ dataset }) => {
    if ("remoteRetry" in dataset) return ".remote-group button";
    const thread =
      dataset.openThread ||
      allRemoteSessions().find((s) => s.id === dataset.remoteId)?.thread_id ||
      toolSessions.list.find((s) => s.id === dataset.runId)?.thread_id;
    const now = rows.find((row) => (thread && row.threadId === thread) || (dataset.remoteId && row.remoteId === dataset.remoteId));
    if (!now) return null;
    const row = now.remoteId
      ? `[data-remote-id="${CSS.escape(now.remoteId)}"]`
      : `[data-open-thread="${CSS.escape(now.threadId)}"]`;
    return container.querySelector(row) ? row : `[data-remote-fold="${now.group}"]`;
  });
  const restorePlace = keepPlace(container);
  container.innerHTML = html;
  restorePlace();
  restoreFocus();
  // What had the focus is gone: it stays near, not at the top of the page.
  if (hadFocus && !container.contains(document.activeElement)) {
    document.getElementById("history-tab-remote").focus({ preventScroll: true });
  }
}

/** Keeps the first row in view where it is when rows above it come or go. */
function keepPlace(container) {
  const scroller = container.closest(".folder-tree");
  if (!scroller?.scrollTop) return () => {};
  const top = scroller.getBoundingClientRect().top;
  const places = () =>
    [...container.querySelectorAll(".thread-row")].map((row) => {
      const { remoteId, openThread, runId, foundThread } = row.querySelector(".thread-select-btn").dataset;
      const group = row.closest(".remote-group, .folder-group")?.dataset || {};
      return {
        key: [group.remoteGroup || group.folderGroup, remoteId || openThread || runId || foundThread].join(),
        y: row.getBoundingClientRect().top,
      };
    });
  const before = places().filter((place) => place.y >= top);
  return () => {
    const after = new Map(places().map((place) => [place.key, place.y]));
    const anchor = before.find((place) => after.has(place.key));
    if (anchor) scroller.scrollTop += after.get(anchor.key) - anchor.y;
  };
}

function showMoreOfFold(id) {
  const rows = () =>
    document.getElementById("folder-tree-container").querySelectorAll(`[data-remote-group="${id}"] .thread-select-btn`);
  const before = rows().length;
  remoteFolds[id].shown += ARCHIVE_PAGE;
  drawRemoteList();
  rows()[before]?.focus({ preventScroll: true });
}

/** Opens a session of the list. The first time Mirk makes a chat for it and fetches the messages.
    `again` asks the daemon also when there is a chat: a copy becomes a real chat once its computer is
    connected. Returns the id of the chat, or null after telling what went wrong. */
async function openRemoteSession(id, { again = false } = {}) {
  const session = allRemoteSessions().find((s) => s.id === id);
  if (!session || openingRemote.has(id)) return null;
  // Where Mirk can reach the session itself, a copy may have a real chat in its place.
  const isNear = Boolean(session.computer) || session.place === "this_computer";
  const known = state.threads.find((t) => t.thread_id === session.thread_id);
  if (session.thread_id && !again && !(isNear && isRemoteCopy(known))) {
    await showThread(session.thread_id);
    return session.thread_id;
  }
  const navigation = openThreadSeq;
  sessionPage.picked = true;
  openingRemote.add(id);
  if (state.historyTab === "remote") drawRemoteList();
  announce("Opening the session.");
  try {
    const res = await api("/api/v1/remote/claude/open", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id }),
    }, { patient: true });
    if (!res.ok) {
      showToast(await responseErrorText(res, "Could not open this session"), true);
      loadRemoteSessions();
      return null;
    }
    const { thread_id: threadId } = await res.json();
    openedRemote.set(id, threadId);
    allRemoteSessions()
      .filter((s) => s.id === id)
      .forEach((s) => (s.thread_id = threadId));
    remoteChat.threadId = threadId;
    remoteChat.at = Date.now();
    await loadFoldersAndThreads(false);
    // Whoever opened another chat meanwhile stays there.
    if (navigation === openThreadSeq) {
      setNavOpen(false);
      await openThread(threadId);
    }
    return threadId;
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
    return null;
  } finally {
    openingRemote.delete(id);
    if (state.historyTab === "remote") drawRemoteList();
  }
}

/** The chat was deleted: its session, if a list still names it, has none now. */
function forgetRemoteCopy(threadId) {
  openedRemote.forEach((chat, id) => chat === threadId && openedRemote.delete(id));
  allRemoteSessions().forEach((s) => {
    if (s.thread_id === threadId) s.thread_id = null;
  });
  if (remoteList.asking) remoteList.again ||= { refresh: false };
}

const WORKING_REFRESH_MS = 15000;
const IDLE_REFRESH_MS = 30000;
const AWAY_REFRESH_MS = 60000;
/** The last look at the messages of the open session. */
const remoteChat = { threadId: null, at: 0, asking: false, failed: false };

/** Fetches new messages of the open session when it is time for that: sooner while it works. */
async function refreshRemoteChat() {
  const threadId = state.activeThreadId;
  // The page of the session brings its messages itself.
  if (sessionPage.shown) return;
  // While Mirk waits for an answer in this chat, the daemon looks itself.
  if (!isRemoteCopy(state.activeThread) || document.hidden || state.isBooting || remoteChat.asking || isSessionWorking()) return;
  if (remoteChat.threadId === threadId) {
    const now = openRemoteSessionOfChat()?.state;
    if (now === "archived") return;
    const soon = now === "working" && !remoteChat.failed ? WORKING_REFRESH_MS : IDLE_REFRESH_MS;
    // The person may sign in with the account that has the session.
    const pause = goneSessions.has(threadId) ? AWAY_REFRESH_MS : paced(soon, AWAY_REFRESH_MS);
    // A timer can come a little early.
    if (Date.now() - remoteChat.at < pause - 500) return;
  }
  Object.assign(remoteChat, { threadId, asking: true, failed: true });
  try {
    const res = await api(`/api/v1/remote/claude/threads/${encodeURIComponent(threadId)}/refresh`, { method: "POST" }, { patient: true });
    const news = await res.json().catch(() => null);
    if (news?.code === "session_gone") noteSessionGone(threadId);
    if (!res.ok || !news) return;
    if (goneSessions.delete(threadId)) showOpenRemoteSession();
    remoteChat.failed = false;
    if (threadId !== state.activeThreadId) return;
    const session = openRemoteSessionOfChat();
    if (session && news.state && news.state !== session.state) {
      session.state = news.state;
      showRemoteSessions();
    }
    if (news.added > 0) await refreshActiveChat(state.activeSessionId);
  } catch (_) {
    /* the next look tries again */
  } finally {
    remoteChat.asking = false;
    if (remoteChat.threadId === state.activeThreadId) remoteChat.at = Date.now();
    else refreshRemoteChat();
  }
}

/** Whether the list can still name the session of the open chat. */
function isLookingForSession() {
  if (!isRemoteCopy(state.activeThread) || openRemoteSessionOfChat() || remoteList.problem) return false;
  return !remoteList.tools || remoteList.tools.some((tool) => tool.kind === "claude" && tool.state === "loading");
}

/** What stands in the place of the messages when Mirk has none of a session. */
function remoteCardHtml() {
  const session = openRemoteSessionOfChat();
  const title = `<h2 class="welcome-title">${escapeHtml(tidyThreadTitle(state.activeThread.title))}</h2>`;
  const icon = `<span class="remote-card-icon" aria-hidden="true">${providerBrand("claude").svg}</span>`;
  if (!session) {
    return `${icon}${title}<p class="welcome-sub">${
      isLookingForSession() ? "Looking for this session…" : "Mirk has no messages of this session."
    }</p>`;
  }
  const group = REMOTE_GROUPS.find((g) => g.id === session.state) || REMOTE_GROUPS[2];
  const does = joined(group.id === "idle" ? "Idle" : group.name, session.online === false && "Offline");
  return `${icon}${title}
    <p class="remote-card-state" data-state="${group.mark}"><span class="thread-state" aria-hidden="true"></span>${escapeHtml(does)}</p>
    ${session.detail ? `<p class="remote-card-detail">${escapeHtml(session.detail)}</p>` : ""}
    ${session.place === "computer" ? takeOverHtml(session) : nothingYetHtml(session)}`;
}

function nothingYetHtml(session) {
  const page = claudePageOf(session);
  return `<p class="welcome-sub">There are no messages yet.</p>${page ? claudePageLink(page, "quiet-btn") : ""}`;
}

/** A Claude session on another computer: Mirk can go on with it once that computer is connected. */
function takeOverHtml(session) {
  const page = claudePageOf(session);
  const host = session.computer;
  const what = host
    ? `This Claude session is on ${escapeHtml(host)}, which is connected. Open it here and Mirk goes on with it as one of its own chats.`
    : "This Claude session runs on another computer. Connect that computer and Mirk goes on with it here: it picks the model, and the Judge checks the work.";
  const claude = !page
    ? ""
    : remotePagesInside
      ? '<button type="button" class="text-btn" data-claude-page>Show Claude’s own page instead</button>'
      : claudePageLink(page, "text-btn");
  return `<p class="welcome-sub">${what}</p>
    <button type="button" class="quiet-btn is-solid" data-take-over="${escapeHtml(session.id)}">${
      host ? "Continue in Mirk" : "Connect this computer"
    }</button>
    ${claude}`;
}

let lastRemoteCardHtml = "";
function renderRemoteCard() {
  if (!isRemoteCopy(state.activeThread) || state.messages.length || state.pendingQueue.length) return;
  const col = document.getElementById("chat-messages-column");
  const html = remoteCardHtml();
  const card = col.querySelector(".remote-card");
  if (card && html === lastRemoteCardHtml) return;
  lastRemoteCardHtml = html;
  if (!card) {
    col.innerHTML = `<div class="remote-card">${html}</div>`;
    return;
  }
  const restoreFocus = keepFocus(card);
  card.innerHTML = html;
  restoreFocus();
}

/* ---------- The page of a Claude session on another computer ---------- */

/** Claude gives other programs only a part of such a conversation, or nothing. Its own page shows all of
    it, so the desktop window can lay that page over the place of the messages and the message box. It does
    so only when the person asks for it on the card. A plain browser cannot do that and links to the page. */
const remotePagesInside = window.__MIRK_REMOTE_PAGES__ === true;

const sessionPage = {
  /** The session the page is for, as the list named it last. */
  session: null,
  /** The open chat, when the person asked for the page in it. Whoever leaves the chat finds the card again. */
  asked: null,
  /** Its chat is open; menus and dialogs may still cover the page for a moment. */
  shown: false,
  /** The window holds the page (also while it is hidden). */
  open: false,
  /** What the window was told last. */
  visible: false,
  area: "",
  /** What the window told last. */
  page: null,
  /** The person clicked or typed in Mirk since the page was covered. */
  mirkUsed: false,
  /** The person chose this chat and did nothing else in Mirk since: only then the page takes the keyboard. */
  picked: false,
  openedAt: 0,
  frame: 0,
  showTimer: null,
};

const sendSessionPage = (message) => sendDesktopIpc(`remote:${JSON.stringify(message)}`);

/** Shows the page the person asked for while its chat is open, and brings it up to date with the list. */
function updateSessionPage() {
  if (!remotePagesInside) return;
  if (sessionPage.asked !== state.activeThreadId) sessionPage.asked = null;
  const session = openRemoteSessionOfChat();
  const before = sessionPage.session;
  // Only a complete list can say that a session is gone. The page has a sign-in of its own.
  const isComplete = remoteList.tools?.some((tool) => tool.kind === "claude" && tool.state === "ok");
  const isSameChat = state.activeThreadId && before?.thread_id === state.activeThreadId;
  if (!session && !isComplete && sessionPage.shown && isSameChat) return;
  const shown = Boolean(sessionPage.asked) && session?.place === "computer" && !session.computer;
  const isOther = shown && session.id !== before?.id;
  const isNews = isOther || shown !== sessionPage.shown;
  if (shown) sessionPage.session = session;
  if (isNews) {
    sessionPage.shown = shown;
    // Asked for again also when it is still there: that gives it the keyboard.
    if (shown) sessionPage.open = false;
    if (isOther || sessionPage.page?.error) sessionPage.page = null;
    document.body.classList.toggle("is-session-page", shown);
    document.getElementById("session-page").hidden = !shown;
    document.getElementById("session-page-tools").hidden = !shown;
    document.getElementById("chat-scroller").inert = shown;
    const skip = document.getElementById("skip-link");
    skip.textContent = shown ? "Skip to the session" : "Skip to message input";
    skip.setAttribute("href", shown ? "#session-page" : "#composer-input");
  }
  // Nobody should begin a message in a box that the page is about to replace.
  document.querySelector(".composer-zone").inert = shown || (!state.messages.length && isLookingForSession());
  renderSessionPage();
  if (isNews) syncSessionPage();
}

function sessionPageArea() {
  const r = document.getElementById("session-page-area").getBoundingClientRect();
  return {
    x: r.x,
    y: r.y,
    width: r.width,
    height: r.height,
    viewportWidth: window.innerWidth,
    viewportHeight: window.innerHeight,
    scale: window.devicePixelRatio || 1,
  };
}

/** Something of Mirk lies where the page is: the page would hide it. */
function sessionPageIsCovered() {
  if (state.stageTakeover || document.getElementById("ide-root").classList.contains("nav-open")) return true;
  if (document.querySelector(".modal-backdrop.is-open")) return true;
  const area = document.getElementById("session-page-area").getBoundingClientRect();
  return [...document.querySelectorAll(".popover-menu.is-open, .app-menu.is-open")].some((el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.left < area.right && r.right > area.left && r.top < area.bottom && r.bottom > area.top;
  });
}

/** Tells the window where the page belongs, or to uncover the place. Hiding never waits. */
function syncSessionPage() {
  const isWanted = () => sessionPage.shown && !sessionPage.page?.error && !sessionPageIsCovered();
  if (!isWanted()) {
    clearTimeout(sessionPage.showTimer);
    sessionPage.showTimer = null;
    if (sessionPage.visible) {
      sessionPage.visible = false;
      sessionPage.mirkUsed = false;
      sendSessionPage({ action: "hide" });
    }
    return;
  }
  const area = sessionPageArea();
  const key = JSON.stringify(area);
  if (!sessionPage.open) {
    // A late "show" would take the keyboard back from the page that is opened now.
    clearTimeout(sessionPage.showTimer);
    sessionPage.showTimer = null;
    Object.assign(sessionPage, { open: true, visible: true, openedAt: Date.now(), area: key });
    if (sessionPage.page && !sessionPage.page.open) {
      sessionPage.page = null;
      renderSessionPage();
    }
    sendSessionPage({
      action: "open",
      session: sessionPage.session.id,
      dark: state.theme === "dark",
      keyboard: sessionPage.picked,
      area,
    });
    return;
  }
  if (key !== sessionPage.area) {
    sessionPage.area = key;
    sendSessionPage({ action: "bounds", area });
  }
  // A moment later: from one menu to the next the page must not flash in between.
  if (!sessionPage.visible && !sessionPage.showTimer) {
    sessionPage.showTimer = setTimeout(() => {
      sessionPage.showTimer = null;
      if (!isWanted()) return;
      sessionPage.visible = true;
      // Whoever types in Mirk by now keeps the keyboard.
      sendSessionPage({ action: "show", keyboard: !sessionPage.mirkUsed });
    }, 90);
  }
}

/** Follows sidebars, panels and the window edge, at most once per frame. */
function scheduleSessionPageBounds() {
  if (!sessionPage.shown || sessionPage.frame) return;
  sessionPage.frame = requestAnimationFrame(() => {
    sessionPage.frame = 0;
    syncSessionPage();
  });
}

/** News from the window about the page. */
function onSessionPageState(page) {
  if (!page || page.session !== sessionPage.session?.id) return;
  sessionPage.page = page;
  sessionPage.open = page.open;
  if (!page.open) sessionPage.visible = false;
  else if (page.visible) sessionPage.visible = true;
  renderSessionPage();
  // Not after a page has gone: that waits until the person comes back.
  if (page.open || page.error) syncSessionPage();
}

/** The person asks for the page: after an error, when it has ended, or to come back to the session
    and to its keyboard. */
function openSessionPageAgain() {
  sessionPage.picked = true;
  sessionPage.page = null;
  sessionPage.open = false;
  renderSessionPage();
  syncSessionPage();
}

function showClaudePage() {
  sessionPage.asked = state.activeThreadId;
  sessionPage.picked = true;
  updateSessionPage();
}

/** Back to Mirk's own card. */
function leaveClaudePage() {
  sessionPage.asked = null;
  updateSessionPage();
  document.getElementById("chat-messages-column").querySelector("[data-take-over]")?.focus();
}

/** The window ends a page nobody saw for a long time, also while it is in the tray. */
function reviveSessionPage() {
  // Not at once again, should a page end by itself.
  if (document.hidden || sessionPage.open || Date.now() - sessionPage.openedAt < 60000) return;
  syncSessionPage();
}

const SESSION_PAGE_PROBLEMS = {
  network: ["The session did not load", "Check your internet connection, then try again."],
  unavailable: ["This page cannot be shown here", "Mirk could not start the page view. You can use the session in your browser instead."],
  closed: ["The page was closed", "Mirk closes a page that was not used for a long time. You stay signed in."],
};

function renderSessionPage() {
  const { session, page, shown } = sessionPage;
  if (!shown) return;
  const text = (id, value) => {
    const el = document.getElementById(id);
    if (el.textContent !== value) el.textContent = value;
  };
  const group = REMOTE_GROUPS.find((g) => g.id === session.state) || REMOTE_GROUPS[2];
  const isOffline = session.online === false && group.id !== "archived";
  document.getElementById("session-page-state").dataset.state = isOffline ? "offline" : group.mark;
  text("session-page-state", isOffline ? "Offline" : group.id === "idle" ? "Idle" : group.name);
  // Signing in can lead to other sites. Whose page it is matters most when a password is typed.
  const host = (page?.open && !page.error && page.host) || "";
  const isElsewhere = Boolean(host) && host !== "claude.ai";
  const hasLeft = Boolean(host) && !page.onSession && !page.loading;
  const hint =
    page?.signIn && host
      ? "Sign in to Claude once. Mirk keeps the sign-in."
      : hasLeft
        ? "This is another page. Reload brings the session back."
        : "";
  text("session-page-host", isElsewhere ? host : "");
  const hintElement = document.getElementById("session-page-hint");
  if (hint && hintElement.textContent !== hint) announce(hint);
  hintElement.textContent = hint;
  // The page looks like a chat on this computer, which has no bar either, unless there is something to say.
  document.getElementById("session-page-bar").hidden = !(isElsewhere || hint || isOffline);

  const kind = page?.error || (!page || page.loading ? "loading" : page.open ? "ready" : "closed");
  document.getElementById("session-page-area").setAttribute("aria-busy", kind === "loading" ? "true" : "false");
  const note = document.getElementById("session-page-note");
  if (note.dataset.kind === kind) return;
  note.dataset.kind = kind;
  const mark = `<span class="session-note-icon" aria-hidden="true">${providerBrand("claude").svg}</span>`;
  const problem = SESSION_PAGE_PROBLEMS[kind];
  note.innerHTML = problem
    ? `${mark}<strong>${problem[0]}</strong><p>${problem[1]}</p>
      <div class="session-note-actions">
        <button type="button" class="quiet-btn is-solid" data-session-act="again">${kind === "closed" ? "Open again" : "Try again"}</button>
        <button type="button" class="quiet-btn" data-session-act="browser">Open in your browser</button>
      </div>`
    : `${mark}${kind === "loading" ? "<p>Opening the session…</p>" : ""}`;
}

function onSessionPageAction(act) {
  if (act === "back") leaveClaudePage();
  else if (act === "browser") sendSessionPage({ action: "browser" });
  else if (act === "reload" && sessionPage.open && !sessionPage.page?.error) sendSessionPage({ action: "reload" });
  else {
    // The button in the note goes with the note; the one in the title bar does the same.
    document.querySelector('[data-session-act="reload"]').focus();
    openSessionPageAgain();
  }
}

/** The person clicked or typed in Mirk. */
function onMirkUsed() {
  sessionPage.mirkUsed = true;
  sessionPage.picked = false;
  // The page is still on its way and must not take the keyboard when it comes.
  if (sessionPage.visible && !sessionPage.page?.visible) sendSessionPage({ action: "used" });
}

function initSessionPage() {
  if (!remotePagesInside) return;
  window.__mirkRemote = onSessionPageState;
  // After Mirk's own page was loaded again, a page of before can still lie over it.
  sendSessionPage({ action: "hide" });
  document.getElementById("skip-link").addEventListener("click", (ev) => {
    if (!sessionPage.shown) return;
    ev.preventDefault();
    openSessionPageAgain();
  });
  ["session-page", "session-page-tools"].forEach((id) =>
    document.getElementById(id).addEventListener("click", (ev) => {
      const act = ev.target.closest("[data-session-act]")?.dataset.sessionAct;
      if (act) onSessionPageAction(act);
    })
  );
  new ResizeObserver(scheduleSessionPageBounds).observe(document.getElementById("session-page-area"));
  window.addEventListener("resize", scheduleSessionPageBounds);
  window.addEventListener("focus", reviveSessionPage);
  document.addEventListener("visibilitychange", reviveSessionPage);
  ["pointerdown", "keydown"].forEach((type) => window.addEventListener(type, onMirkUsed, true));
  // Moving without a new size, as at the end of leaving the live stage.
  document.getElementById("ide-root").addEventListener("transitionend", scheduleSessionPageBounds);
  // Whatever can lie over the page opens and closes by a class.
  const covers = new MutationObserver(syncSessionPage);
  document
    .querySelectorAll("#ide-root, .modal-backdrop, .popover-menu")
    .forEach((el) => covers.observe(el, { attributes: true, attributeFilter: ["class"] }));
}

let lastRemoteSetupHtml = "";

/** What stands below the list of the Remote tab: tools that need something first, tools that list
    nothing, and the way to a new Codex cloud chat. */
function renderRemotePanel(rows = remoteRows()) {
  const kinds = new Set(rows.map((row) => row.kind));
  const html = REMOTE_TOOLS.map((tool) => {
    const p = providerById(tool.provider);
    const list = remoteList.tools?.find((t) => t.kind === tool.kind);
    const icon = `<span class="thread-icon" aria-hidden="true">${providerBrand(tool.provider).svg}</span>`;
    if ((p && !p.ready) || list?.state === "setup") {
      const off = p?.installed && p.authenticated && !p.enabled;
      const why = (p?.ready && list.message) || `${tool.name} ${off ? "is switched off" : "is not connected"}`;
      return `
      <button type="button" class="remote-setup-row" data-setup-provider="${tool.provider}">
        ${icon}
        <span class="remote-setup-text"><span>${escapeHtml(why)}</span>
        <span class="remote-setup-go">Set up in Providers</span></span>
      </button>`;
    }
    if (list?.state !== "ok" || kinds.has(tool.kind)) return "";
    return `
      <p class="remote-note">${icon}<span class="remote-note-text">${escapeHtml(
        list.message || `${tool.name} has no remote sessions.`
      )}</span></p>`;
  }).join("");
  const box = document.getElementById("remote-setup");
  if (html !== lastRemoteSetupHtml) {
    lastRemoteSetupHtml = html;
    const restoreFocus = keepFocus(box);
    box.innerHTML = html;
    restoreFocus();
  }
  document.getElementById("remote-new").hidden = !codexCloud?.available;
}

function initRemotePanel() {
  const form = document.getElementById("remote-form");
  const opener = document.getElementById("remote-new-btn");
  renderRemotePanel();
  document.getElementById("remote-setup").addEventListener("click", (ev) => {
    const row = ev.target.closest("[data-setup-provider]");
    if (row) openProviderCard(row.dataset.setupProvider);
  });
  opener.addEventListener("click", () => showNewCloudChat(form.hidden));
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    submitNewCloudChat(form);
  });
  form.addEventListener("keydown", (ev) => {
    if (ev.key !== "Escape") return;
    ev.stopPropagation();
    showNewCloudChat(false);
    opener.focus();
  });
}

function showNewCloudChat(open) {
  const form = document.getElementById("remote-form");
  document.getElementById("remote-new-btn").setAttribute("aria-expanded", open ? "true" : "false");
  form.hidden = !open;
  if (!open) {
    form.innerHTML = "";
    return;
  }
  const projects = state.folders.filter((f) => f.working_dir && !f.computer);
  form.innerHTML = `
    <label class="remote-label" for="remote-input">Project</label>
    <div class="remote-row">
      <select id="remote-input" class="remote-input">
        ${projects
          .map(
            (f) =>
              `<option value="${escapeHtml(f.folder_name)}"${f.folder_name === state.activeFolder ? " selected" : ""}>${escapeHtml(f.folder_name)}</option>`
          )
          .join("")}
        <option value="">No project</option>
      </select>
      <button type="submit" class="quiet-btn is-solid">Start</button>
    </div>
    <p class="remote-hint">Codex works on the project's GitHub repository, not on the files of ${HERE_NAME}.</p>
    <p class="remote-hint remote-error" role="alert"></p>`;
  document.getElementById("remote-input").focus();
}

/** Starts or adds a Codex cloud chat and opens it. `problem` is what went wrong, or "". Whoever opened
    another chat meanwhile stays there; then `opened` is false. */
async function openCodexCloudChat(body) {
  const navigation = openThreadSeq;
  try {
    const res = await api("/api/v1/remote/codex/threads", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }, { patient: true });
    if (!res.ok) return { problem: await responseErrorText(res, "That did not work") };
    const { thread_id: threadId } = await res.json();
    await loadFoldersAndThreads(false);
    const opened = navigation === openThreadSeq;
    if (opened) await openThread(threadId);
    return { problem: "", opened };
  } catch (_) {
    return { problem: "Could not reach the Mirk service." };
  }
}

async function submitNewCloudChat(form) {
  const btn = form.querySelector("button");
  // Not `disabled`, which would take the focus from the button.
  if (btn.getAttribute("aria-disabled") === "true") return;
  const project = document.getElementById("remote-input").value;
  btn.setAttribute("aria-disabled", "true");
  btn.textContent = "Starting…";
  const { problem, opened } = await openCodexCloudChat(project ? { folder_id: project } : {});
  btn.removeAttribute("aria-disabled");
  btn.textContent = "Start";
  if (problem) {
    form.querySelector(".remote-error").textContent = problem;
    return;
  }
  showNewCloudChat(false);
  if (opened) document.getElementById("composer-input")?.focus();
}

/** The form "Add cloud chat by link or ID" on the Codex card in Providers. */
const cloudAdd = { open: false, busy: false, problem: "" };

/** What the Remote tab lists of this provider; empty for the ones that have no remote sessions. */
function remoteInfoHtml(p, rows = remoteRows()) {
  const tool = REMOTE_TOOLS.find((t) => t.provider === providerKey(p.provider_id));
  if (!tool) return "";
  const listed = rows.filter((row) => row.kind === tool.kind && !remoteFolds[row.group]).length;
  return `
    <div class="sdk-remote">
      <p class="sdk-remote-line"><strong>Remote sessions</strong> <span class="history-tab-count">${listed}${
        chatLists.get("remote").next ? "+" : ""
      }</span></p>
      <p class="remote-hint">${tool.about}</p>
      ${tool.kind === "codex" && p.ready ? cloudAddHtml() : ""}
    </div>`;
}

function cloudAddHtml() {
  if (codexCloud?.available === false) {
    return `<p class="remote-hint">${escapeHtml(codexCloud.reason || `Codex cloud chats are not available on ${HERE_NAME}.`)}</p>`;
  }
  const button = `<button type="button" class="mini-sync-pill" data-cloud-add aria-expanded="${cloudAdd.open}">Add cloud chat by link or ID</button>`;
  if (!cloudAdd.open) return button;
  return `${button}
    <form class="remote-form" data-cloud-add-form autocomplete="off">
      <div class="remote-row">
        <input class="remote-input" data-cloud-add-input type="text" spellcheck="false" aria-label="Link or ID of the chat" placeholder="chatgpt.com/codex/…" required />
        <button type="submit" class="quiet-btn is-solid" data-cloud-add-send${cloudAdd.busy ? ' aria-disabled="true"' : ""}>${cloudAdd.busy ? "Adding…" : "Add"}</button>
      </div>
      <p class="remote-hint">You can continue the chat here. Its earlier messages stay on the Codex page.</p>
      ${cloudAdd.problem ? `<p class="remote-hint remote-error" role="alert">${escapeHtml(cloudAdd.problem)}</p>` : ""}
    </form>`;
}

function setCloudAdd(patch) {
  Object.assign(cloudAdd, patch);
  renderConnectionsModal();
}

function bindCloudAdd(list) {
  const opener = () => list.querySelector("[data-cloud-add]");
  opener()?.addEventListener("click", () => {
    setCloudAdd({ open: !cloudAdd.open, problem: "" });
    if (cloudAdd.open) list.querySelector("[data-cloud-add-input]")?.focus();
  });
  const form = list.querySelector("[data-cloud-add-form]");
  form?.addEventListener("submit", (ev) => {
    ev.preventDefault();
    submitCloudAdd(form.querySelector("[data-cloud-add-input]").value.trim());
  });
  form?.addEventListener("keydown", (ev) => {
    if (ev.key !== "Escape") return;
    // Only the form, not the whole dialog.
    ev.stopPropagation();
    setCloudAdd({ open: false, problem: "" });
    opener()?.focus();
  });
}

async function submitCloudAdd(link) {
  if (cloudAdd.busy || !link) return;
  setCloudAdd({ busy: true, problem: "" });
  const { problem, opened } = await openCodexCloudChat({ session_id: link });
  setCloudAdd({ busy: false, open: Boolean(problem), problem });
  if (!opened) return;
  // The new chat is in this tab.
  setHistoryTab("remote");
  closeModal(document.getElementById("brain-modal-backdrop"));
  document.getElementById("composer-input")?.focus();
}

/** The agent of the open cloud chat and where it works. */
function cloudLabel(agent) {
  if (!isRemoteCopy(state.activeThread)) return `${agent.name} · Cloud`;
  const session = openRemoteSessionOfChat();
  return joined(agent.name, session?.computer || REMOTE_PLACES[session?.place] || "Remote");
}

/** A chat that takes no message from here: why, and what to do instead. */
function readOnlyReason(agent) {
  const handOver = `<button type="button" class="quiet-btn is-solid" data-hand-over>Continue on ${HERE_NAME}</button>`;
  if (agent?.readOnly) {
    return {
      title: `This ${agent.name} cloud chat is read-only`,
      text: `Mirk no longer uses API keys for cloud chats. A model on ${HERE_NAME} can take over from here.`,
      action: handOver,
    };
  }
  if (agent && goneSessions.has(state.activeThreadId)) {
    const why = "Claude no longer has it. It was deleted, or it belongs to another account.";
    const has = state.messages.length > 0;
    return {
      title: "This session no longer exists",
      text: has ? `${why} Its messages stay here, and a model on ${HERE_NAME} can take over.` : why,
      action: has ? handOver : "",
    };
  }
  const session = agent && openRemoteSessionOfChat();
  if (session?.state !== "archived") return null;
  // Without messages the card in their place has the link.
  const page = state.messages.length ? claudePageOf(session) : "";
  return {
    title: "This session is archived",
    text: "Claude takes no more messages for it.",
    action: page ? claudePageLink(page, "quiet-btn") : "",
  };
}

let lastReadOnlyHtml = "";

/** A cloud agent chooses its own model, so the local controls make way for its name. A chat that takes
    no message from here says why instead of showing a message box. */
function syncCloudComposer() {
  const agent = cloudAgentOf(state.activeThread);
  const box = document.querySelector(".composer-box");
  const input = document.getElementById("composer-input");
  const banner = document.getElementById("readonly-banner");
  if (!box || !input || !banner) return;
  renderConnectPill();
  const readOnly = readOnlyReason(agent);
  box.classList.toggle("is-cloud", Boolean(agent));
  box.hidden = Boolean(readOnly);
  banner.hidden = !readOnly;
  const html = readOnly
    ? `
      <div class="readonly-text"><strong>${escapeHtml(readOnly.title)}</strong>
      <span>${escapeHtml(readOnly.text)}</span></div>
      ${readOnly.action}`
    : "";
  if (html && html !== lastReadOnlyHtml) {
    lastReadOnlyHtml = html;
    banner.innerHTML = html;
  }
  const session = openRemoteSessionOfChat();
  const takingOver = handedOver.has(state.activeThreadId) && !state.activeThread?.handoff_from;
  document.getElementById("plan-first-pill-btn").hidden = takingOver;
  if (isPlannedHere()) showPlanFirst();
  else {
    input.placeholder = takingOver
      ? "What should happen next? The model gets a summary of this chat."
      : isRemoteCopy(state.activeThread) && session?.place !== "cloud"
        ? `Message ${agent.name}${session ? " on the other computer" : ""}…`
        : `Message ${agent.name} in the cloud…`;
  }
  let tag = document.getElementById("cloud-chat-tag");
  if (!agent) {
    tag?.remove();
    return;
  }
  if (!tag) {
    tag = document.createElement("span");
    tag.id = "cloud-chat-tag";
    tag.className = "cloud-chat-tag";
    box.querySelector(".pill-row")?.prepend(tag);
  }
  const page = state.messages.length ? claudePageOf(session) : "";
  const tagHtml = `${providerBrand(agent.brand).svg}<span>${escapeHtml(cloudLabel(agent))}</span>${
    page ? claudePageLink(page, "cloud-chat-page") : ""
  }`;
  if (tag._shows === tagHtml) return;
  tag._shows = tagHtml;
  tag.innerHTML = tagHtml;
}

function handOverChat() {
  if (!state.activeThreadId) return;
  handedOver.add(state.activeThreadId);
  syncCloudComposer();
  scheduleLivePreview();
  document.getElementById("composer-input")?.focus();
}

/** The project a session of a tool belongs to: the one with its folder, else the folder's name. */
function folderOfSession(s) {
  const plain = (path) =>
    String(path || "").replace(/\\/g, "/").replace(/^\/\/\?\//, "").replace(/\/+$/, "").toLowerCase();
  const dir = plain(s.cwd);
  const project = dir && state.folders.find((f) => !f.computer && plain(f.working_dir) === dir);
  return project ? project.folder_name : splitPathParts(String(s.cwd || "").replace(/[\\/]+$/, "")).base;
}

let lastFolderTreeHtml = null;

/** What the list of Local shows of a search: a chat fits by itself, by its project, or by a part of it. */
function searchFamily(family, words) {
  if (!words.length) return { shown: true };
  const own = (t) => foldText(`${t.title} ${t.source_agent.replaceAll("_", " ")}`);
  const { main, parts } = family;
  const isPartFound = parts.some((t) => hasWords(own(t), words));
  const all = [main, ...parts].map(own).join(" ");
  const place = foldText(`${main.folder} ${sourceAgentMeta(main.source_agent).label}`);
  const isFound = isPartFound || searchHits.has(main.thread_id) || hasWords(`${all} ${place}`, words);
  return { shown: isFound, open: isPartFound || undefined };
}

/** `pinned`: so many chats of the project stand further up. */
function folderGroupHtml(fObj, families, words, pinned = 0) {
  const folder = fObj.folder_name;
  const q = words.length > 0;
  const found = families.map((family) => ({ family, ...searchFamily(family, words) })).filter((one) => one.shown);
  if (q && found.length === 0 && !hasWords(foldText(folder), words)) return "";
  const isCollapsed = state.collapsedFolders.has(folder) && !q;
  const label = projectLabel(folder, fObj.computer);
  const spoken = fObj.computer ? `${label} on ${fObj.computer}` : label;
  const all = Math.max(Number(fObj.chat_count) || 0, families.length + pinned);
  const listed = all - pinned;
  // A search that found the project by its name and has none of its chats here yet offers them too.
  const older = q && families.length ? 0 : listed - families.length;
  const isLoading = chatLists.get(folderListKey(folder))?.isLoading;
  const olderHtml = older
    ? `<button type="button" class="folder-more-btn" data-folder-more="${escapeHtml(folder)}"${isLoading ? ' aria-disabled="true"' : ""}>${
        isLoading ? "Loading…" : families.length ? `${counted(older, "older chat")}` : `Show ${counted(older, "chat")}`
      }</button>`
    : "";
  const threadsMarkup = found.map(({ family, open }) => chatFamilyHtml(family, open ? { open } : {})).join("");
  const hasActive = families.some(({ main, parts }) => [main, ...parts].some((t) => t.thread_id === state.activeThreadId));

  return `
        <div class="folder-group ${isCollapsed ? "is-collapsed" : ""} ${hasActive ? "has-active" : ""}" data-folder-group="${escapeHtml(
        folder
      )}">
          <div class="folder-header" data-toggle-folder="${escapeHtml(folder)}" title="${escapeHtml(
        joined(fObj.working_dir || folder, fObj.computer)
      )}">
            <div class="folder-left" role="button" tabindex="0" data-fold="${escapeHtml(folder)}" data-kbd-click aria-expanded="${isCollapsed ? "false" : "true"}">
              <svg class="folder-chevron" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg>
              <svg class="folder-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
              <span class="folder-name">${escapeHtml(label)}</span>
              ${fObj.computer ? computerBadge(fObj.computer) : ""}
              ${listed ? `<span class="folder-count">${listed}</span>` : ""}
            </div>
            <button type="button" class="folder-add-btn" data-new-in-folder="${escapeHtml(
              folder
            )}" title="New chat in this project" aria-label="New chat in ${escapeHtml(spoken)}">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>
            </button>
            ${
              all === 0
                ? `<button type="button" class="folder-add-btn folder-remove-btn" data-remove-folder="${escapeHtml(
                    folder
                  )}" title="Remove project from the list (files stay on disk)" aria-label="Remove project ${escapeHtml(spoken)}">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><line x1="6" y1="6" x2="18" y2="18"/><line x1="18" y1="6" x2="6" y2="18"/></svg>
            </button>`
                : ""
            }
          </div>
          <div class="folder-threads">
            ${threadsMarkup + olderHtml || `<div class="folder-empty">${all ? "Its chats are pinned" : "No chats yet"}</div>`}
          </div>
        </div>`;
}

/** What was pinned first stays first, so that every chat keeps its place. */
const firstPinnedFirst = (x, y) => (x.pinnedAt < y.pinnedAt ? -1 : x.pinnedAt > y.pinnedAt ? 1 : 0);

const pinnedGroupHtml = (rows) =>
  rows.length
    ? `
    <div class="remote-group pinned-group" role="group" aria-labelledby="pinned-title" data-remote-group="pinned">
      <h2 id="pinned-title" class="remote-group-title">Pinned <span class="folder-count">${rows.length}</span></h2>
      ${rows.join("")}
    </div>`
    : "";

/** The pinned chats of all projects, above them. */
function pinnedHtml(families, words) {
  const found = families
    .map((family) => ({ family, pinnedAt: pinOf(family), ...searchFamily(family, words) }))
    .filter((one) => one.shown)
    .sort(firstPinnedFirst);
  return pinnedGroupHtml(
    found.map(({ family, open }) =>
      chatFamilyHtml(family, { where: projectLabel(family.main.folder, family.main.computer), ...(open ? { open } : {}) })
    )
  );
}

/** The chats that are put away, in a group of their own under the projects. */
function archiveHtml(families, words) {
  const q = words.length > 0;
  const all = Math.max(state.archivedTotal, families.length);
  const found = families.map((family) => ({ family, ...searchFamily(family, words) })).filter((one) => one.shown);
  if (!(q ? found.length : all)) return "";
  const list = chatLists.get("archived");
  const isOpen = q || archive.open;
  const label = `Archived <span class="folder-count">${q ? found.length : all}</span>`;
  const rows = isOpen
    ? found.map(({ family, open }) =>
        chatFamilyHtml(family, { where: projectLabel(family.main.folder, family.main.computer), ...(open ? { open } : {}) })
      )
    : [];
  const moreHtml =
    !q && isOpen && (list?.isLoading || list?.next)
      ? `<button type="button" class="folder-more-btn" data-archive-more="1"${list.isLoading ? ' aria-disabled="true"' : ""}>${
          list.isLoading ? "Loading…" : counted(all - families.length, "older chat") || "Older chats"
        }</button>`
      : "";
  return `
    <div class="remote-group archive-group" role="group" aria-labelledby="archive-title" data-remote-group="put-away">
      <h2 id="archive-title" class="remote-group-title">${
        q
          ? label
          : `<button type="button" class="remote-fold" data-archive-fold="1" aria-expanded="${isOpen}">${label}
        <svg class="folder-chevron" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg></button>`
      }</h2>
      ${rows.join("")}${moreHtml}
    </div>`;
}

function renderFolderTree(remote = remoteRows()) {
  const container = document.getElementById("folder-tree-container");
  if (!container) return;
  renderHistoryTabs(remote);
  renderRemotePanel(remote);
  renderRunningNow();
  const countEl = document.getElementById("history-count");
  if (countEl) {
    const total = state.threadsTotal || state.threads.length;
    countEl.textContent = total ? String(total) : "";
    countEl.hidden = !total || state.historyTab === "remote";
  }

  if (state.historyTab === "remote") {
    paintAttention(remote);
    return;
  }

  if (state.folders.length === 0 && state.threads.length === 0 && !state.archivedTotal) {
    lastFolderTreeHtml = null;
    if (!firstScanOver) {
      container.innerHTML = `
      <div class="history-empty">
        <div class="history-empty-title">Looking for your chats…</div>
        <div class="history-empty-body">Mirk reads the Claude Code, Codex, Gemini, Antigravity and Cursor chats on ${HERE_NAME}. The first time can take a minute.</div>
      </div>`;
      return;
    }
    container.innerHTML = `
      <div class="history-empty">
        <div class="history-empty-title">No chats yet</div>
        <div class="history-empty-body">Sync brings in your Claude Code, Codex, Gemini, Antigravity and Cursor chats from ${HERE_NAME}. You can also import a chat file.</div>
        <button type="button" class="history-empty-btn" data-empty-sync>Sync chat history</button>
      </div>`;
    container
      .querySelector("[data-empty-sync]")
      ?.addEventListener("click", () => document.getElementById("sync-external-btn")?.click());
    return;
  }

  const words = searchWords();
  const families = chatFamilies(state.threads.filter((t) => threadOrigin(t) === "local"));
  const shown = families.filter(({ main }) => !main.archived);
  const byFolder = new Map();
  shown.forEach((family) => {
    const { folder } = family.main;
    if (!byFolder.has(folder)) byFolder.set(folder, { own: [], pinned: [] });
    byFolder.get(folder)[pinOf(family) ? "pinned" : "own"].push(family);
  });
  const cloudFolders = foldersOfCloudChats();
  let listHtml = state.folders
    .map((fObj) => {
      const { own, pinned } = byFolder.get(fObj.folder_name) || { own: [], pinned: [] };
      // The folder of cloud chats is no project, and one whose chats are all elsewhere would only
      // look empty. One without any chat is a project.
      if (!own.length && !pinned.length && isElsewhere(fObj, cloudFolders)) return "";
      return folderGroupHtml(fObj, own, words, pinned.length);
    })
    .join("");
  listHtml = pinnedHtml(shown.filter(pinOf), words) + listHtml;
  const awayHtml = archiveHtml(families.filter(({ main }) => main.archived), words);

  const foundHtml = foundInMessagesHtml();
  if (!listHtml && !awayHtml && !foundHtml && words.length) {
    listHtml = `<div class="folder-empty" style="padding:10px 8px;">${
      searchIsRunning || messageSearch ? "Searching…" : `No chat matches “${escapeHtml(state.searchQuery.trim())}”.`
    }</div>`;
  }
  const nextHtml = listHtml + moreChatsHtml(shown.length, "local") + awayHtml + foundHtml;
  // Most refreshes change nothing in the list: keep its rows (and the pointer's place) then.
  if (lastFolderTreeHtml === nextHtml && container.childElementCount) {
    paintAttention();
    return;
  }
  // The field with the new name must stay until it is done.
  if (renaming) return;
  lastFolderTreeHtml = nextHtml;
  const wasOnFound = container.contains(document.activeElement) && document.activeElement.dataset.foundThread;
  const restoreFocus = keepFocus(container);
  const restorePlace = keepPlace(container);
  container.innerHTML = nextHtml;
  restorePlace();
  restoreFocus();
  // The answer to the next word is without that chat.
  if (wasOnFound && !container.contains(document.activeElement)) {
    const first = container.querySelector(".thread-select-btn") || document.getElementById("thread-search-input");
    first.focus({ preventScroll: true });
  }
  paintAttention();
}

/** The button for the next page of the open tab, if there is one. */
function moreChatsHtml(loaded, tab) {
  if (!nextPageCursor()) return "";
  const total = tab === "remote" ? state.remoteTotal : localChatCount();
  const { isLoading } = pagedList();
  const label = isLoading
    ? "Loading…"
    : state.searchQuery.trim()
      ? "Show more results"
      : `Show older chats · ${loaded} of ${total}`;
  return `<button type="button" class="history-more-btn" data-load-more-threads ${
    isLoading ? "disabled" : ""
  }>${label}</button>`;
}

/* ---------- Names and archive ---------- */
/** The chat whose name is being changed. */
let renaming = null;

async function changeChat(threadId, change, problem) {
  const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}`, {
    method: "PATCH",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(change),
  }).catch(() => null);
  if (res?.ok) return true;
  showToast(await responseErrorText(res, problem), true);
  return false;
}

/** Puts a field in place of the row's title. Enter or leaving it keeps the name, Escape does not. */
function startRename(row) {
  const threadId = row?.dataset.threadId;
  const chat = state.threads.find((t) => t.thread_id === threadId);
  if (!chat || renaming || state.historyTab === "remote") return;
  const field = document.createElement("input");
  field.type = "text";
  field.className = "thread-rename-input";
  field.maxLength = 200;
  field.value = chat.title;
  field.setAttribute("aria-label", "Name of the chat");
  renaming = threadId;
  let isOver = false;
  const finish = async (keep) => {
    if (isOver) return;
    isOver = true;
    const title = field.value.replace(/\s+/g, " ").trim();
    const hadFocus = document.activeElement === field;
    row.classList.remove("is-renaming");
    field.remove();
    renaming = null;
    if (hadFocus) row.querySelector(".thread-select-btn")?.focus({ preventScroll: true });
    if (keep && title && title !== chat.title) {
      if (await changeChat(threadId, { title }, "Could not rename the chat")) {
        state.threads.filter((t) => t.thread_id === threadId).forEach((t) => (t.title = title));
        followNamesOfChats();
        // An answer that is on its way still has the old name.
        await loadFoldersAndThreads(false).catch(() => {});
      }
    }
    renderFolderTree();
  };
  field.addEventListener("keydown", (ev) => {
    ev.stopPropagation();
    if (ev.isComposing) return;
    if (ev.key === "Enter") {
      // The row takes the focus, and the same key would open the chat.
      ev.preventDefault();
      finish(true);
    } else if (ev.key === "Escape") finish(false);
  });
  field.addEventListener("click", (ev) => ev.stopPropagation());
  field.addEventListener("blur", () => finish(true));
  row.classList.add("is-renaming");
  row.appendChild(field);
  field.focus();
  field.select();
}

/** Chats that are on their way into the archive or out of it. */
const movingChats = new Set();

async function putAway(threadId, archived) {
  if (!(await changeChat(threadId, { archived }, archived ? "Could not archive the chat" : "Could not take the chat back"))) return;
  const chat = state.threads.find((t) => t.thread_id === threadId);
  if (state.activeThread?.thread_id === threadId) state.activeThread.archived = archived;
  await loadFoldersAndThreads(false).catch(() => {});
  if (chat) showToast(`${archived ? "Archived" : "Took back"} “${stageClip(chat.title, 60)}”`);
}

/** After the person has confirmed it, with the button of the row. */
async function removeProject(button) {
  const name = button.getAttribute("data-remove-folder");
  const givePlace = keepPlaceInList(button);
  const res = await api(`/api/v1/folders/${encodeURIComponent(name)}`, { method: "DELETE" }).catch(() => null);
  if (!res?.ok && res?.status !== 404) {
    showToast(await responseErrorText(res, "Could not remove the project"), true);
    disarmDestructive(button);
    return;
  }
  showToast(`Removed “${folderLabel(name)}” from projects`);
  state.folders = state.folders.filter((f) => f.folder_name !== name);
  if (state.activeFolder === name) state.activeFolder = state.folders[0]?.folder_name || null;
  await loadFoldersAndThreads(true);
  givePlace();
}

async function deleteChat(button) {
  const id = button.getAttribute("data-del-thread");
  const thread = state.threads.find((t) => t.thread_id === id);
  const title = thread?.title || "chat";
  // To compare it with the project can take long.
  const hasCopy = Boolean(thread?.copy);
  const givePlace = keepPlaceInList(button);
  const remove = (sure) => api(`/api/v1/threads/${encodeURIComponent(id)}${sure ? "?sure=true" : ""}`, { method: "DELETE" }, { patient: hasCopy }).catch(() => null);
  let res = await remove(false);
  const said = res?.status === 409 ? await res.clone().json().catch(() => null) : null;
  if (said?.code === "would_lose") {
    disarmDestructive(button);
    const name = stageClip(title, 60);
    // Another question stands there, and this one must not take its place under the pointer.
    if (isCopySheetOpen()) return showToast(`“${name}” was not deleted: some of its work is only in its copy. Delete it again to see it.`, true);
    // Work that is nowhere else: the person sees what it is.
    const isSure = await new Promise((done) => {
      openCopySheet("delete", { threadId: id, name, losing: said.losing, goOn: () => done(true), leave: () => done(false) });
    });
    if (!isSure) return;
    res = await remove(true);
  }
  if (!res || (!res.ok && res.status !== 404)) {
    showToast(res ? await responseErrorText(res, "Could not delete the chat") : "Could not delete the chat", true);
    disarmDestructive(button);
    return;
  }
  // Its copies and earlier parts went with it; its branches are chats of their own from now on.
  const { deleted } = await res.json().catch(() => ({}));
  (Array.isArray(deleted) ? deleted : [id]).forEach((gone) => {
    // First the text: a chat that only closes hands it on.
    dropDraft(gone);
    setBoxPictures(gone, []);
    dropComments(gone);
    if (state.activeThreadId === gone) closeOpenChat();
    stageLive.byChat.delete(gone);
    openApprovals.delete(gone);
    cardsPutAway.delete(gone);
    gatedChats.delete(gone);
    // Known here before the next look at the tools: its session must not come back as a row.
    const session = toolSessions.byThread.get(gone);
    if (session) session.deleted = true;
    forgetRemoteCopy(gone);
  });
  showToast(`${button.dataset.verb}d “${title}”`);
  await loadFoldersAndThreads(true);
  givePlace();
}

/** What a row of the list stands for. */
function chatOfRow(row) {
  const { openThread, foundThread, remoteId } = row.querySelector(".thread-select-btn").dataset;
  return { threadId: row.dataset.threadId || openThread || foundThread, session: remoteId };
}

/** Keeps a chat at the top of the list or lets it go. `session`: one that Claude lists, which has no chat here
    until it is opened. */
async function pinChat({ threadId: own, session }, pinned) {
  const listed = allRemoteSessions().find((s) => s.id === session);
  // No list has a chat that only holds the beginning of a newer one. They have one pin.
  const threadId = listed?.same_as || own;
  const key = threadId || session;
  if (!key || movingChats.has(key)) return;
  const thread = state.threads.find((t) => t.thread_id === threadId);
  // In Local a chat stands at the top with everything under it, whichever of them was pinned.
  const isUnder = (t) => t.main_id === threadId && t.pinned_at && state.historyTab === "local";
  const threads = threadId ? [threadId, ...(pinned ? [] : state.threads.filter(isUnder).map((t) => t.thread_id))] : [];
  const body = { threads, pinned, ...(listed && (!threadId || listed.pinned_at) ? { session } : {}) };
  movingChats.add(key);
  const problem = pinned ? "Could not pin the chat" : "Could not unpin the chat";
  const res = await api("/api/v1/pins", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  }).catch(() => null);
  movingChats.delete(key);
  if (!res?.ok) return showToast(await responseErrorText(res, problem), true);
  if (listed) listed.pinned_at = pinned && !threadId ? new Date().toISOString() : null;
  await loadFoldersAndThreads(false).catch(() => {});
  // One that was only found by its messages is in the list now.
  const title = (thread || listed || state.threads.find((t) => t.thread_id === threadId))?.title || "the chat";
  showToast(`${pinned ? "Pinned" : "Unpinned"} “${stageClip(title, 60)}”`);
}

/* ---------- History sync status + sources panel ---------- */
const SYNC_STORE_KEY = "mirk.historySync";

function loadSyncSnapshot() {
  try {
    return JSON.parse(localStorage.getItem(SYNC_STORE_KEY) || "null");
  } catch (_) {
    return null;
  }
}

function saveSyncSnapshot(snap) {
  try {
    localStorage.setItem(SYNC_STORE_KEY, JSON.stringify(snap));
  } catch (_) {}
}

function renderSyncStatus(mode) {
  const dot = document.getElementById("sync-status-dot");
  const text = document.getElementById("sync-status-text");
  if (!dot || !text) return;
  const snap = loadSyncSnapshot();
  dot.className = "sync-dot";
  if (mode === "busy") {
    dot.classList.add("is-busy");
    text.textContent = "Syncing chat history…";
    return;
  }
  if (mode === "offline") {
    dot.classList.add("is-err");
    text.textContent = "Could not reach the Mirk service";
    return;
  }
  // Older builds stored a passing connection failure as the sync result; it is not one.
  if (snap?.error === "Could not reach the Mirk service.") {
    delete snap.error;
    saveSyncSnapshot(snap);
  }
  if (mode === "error" || snap?.error) {
    dot.classList.add("is-err");
    text.textContent = snap?.error || "Sync failed";
    return;
  }
  if (!snap || !Array.isArray(snap.sources)) {
    dot.classList.add("is-idle");
    text.textContent = "Chat history not synced yet";
    return;
  }
  const found = (snap.sources || []).filter((x) => x.found).length;
  const chats = (snap.sources || []).reduce((n, x) => n + (Number(x.sessions) || 0), 0);
  dot.classList.add(found ? "is-ok" : "is-warn");
  const when = relTime(snap.at);
  text.textContent = found
    ? `Synced ${when === "now" ? "just now" : `${when} ago`} · ${chats} chat${chats === 1 ? "" : "s"} found`
    : "No chat history folders found";
}

/* "C:\\Users\\me\\.claude\\projects" -> "~\\.claude\\projects" (the home part adds nothing). */
function shortHomePath(p) {
  const path = String(p || "");
  const m = path.match(
    /^(.*?)([\\/])((?:\.(?:mirk|claude|codex|gemini|config|local|cache)|AppData|Library[\\/]Application Support)(?:[\\/].*)?)$/
  );
  return m ? `~${m[2]}${m[3]}` : path;
}

/** Long chats that the daemon reads after the answer of a sync. */
const stillReading = { count: 0, timer: 0 };

/** Nobody tells when they are through. So the line goes with the answer of the next sync, or after two
    minutes in which no chat changed. */
function showStillReading(count) {
  clearTimeout(stillReading.timer);
  stillReading.count = count;
  const hint = document.getElementById("sync-reading-hint");
  hint.hidden = !count || state.historyTab === "remote";
  hint.textContent = count === 1 ? "1 long chat is still being read" : `${count} long chats are still being read`;
  if (count) stillReading.timer = setTimeout(() => showStillReading(0), 120000);
}

function renderSourcesPanel() {
  const panel = document.getElementById("history-sources-panel");
  if (!panel) return;
  const snap = loadSyncSnapshot();
  const sources = snap?.sources || [];
  const found = sources.filter((x) => x.found);
  const missing = sources.filter((x) => !x.found);
  const rows = found
    .map((x) => {
      const meta = sourceAgentMeta(x.source);
      const n = Number(x.sessions) || 0;
      return `
        <div class="src-row" title="${escapeHtml(x.path || "")}">
          <span class="src-icon">${meta.brand.svg}</span>
          <span class="src-label">${escapeHtml(x.label || meta.label)}</span>
          <span class="src-path">${escapeHtml(shortHomePath(x.path))}</span>
          <span class="src-count">${n}</span>
        </div>`;
    })
    .join("");
  const missingLine = missing.length
    ? `<div class="src-missing" title="${escapeHtml(
        missing.map((x) => `${x.label}: ${x.path}`).join("\n")
      )}">Not on ${HERE_NAME}: ${escapeHtml(missing.map((x) => x.label).join(", "))}</div>`
    : "";
  const empty = sources.length ? "" : '<div class="src-missing">Not synced yet.</div>';
  // Which of the tools could not say what runs right now.
  const problems = toolSessions.errors
    .map((e) => `<div class="src-missing">${escapeHtml(`${providerBrand(e.kind).company}: ${e.message}`)}</div>`)
    .join("");
  panel.innerHTML = `
    ${rows}${missingLine}${empty}${problems}
    <div class="src-actions">
      <button type="button" class="src-link" data-src-sync>Sync now</button>
      <span aria-hidden="true">·</span>
      <span>Also syncs by itself</span>
    </div>`;
  panel.querySelector("[data-src-sync]")?.addEventListener("click", () =>
    document.getElementById("sync-external-btn")?.click()
  );
}

function toggleSourcesPanel(force) {
  const panel = document.getElementById("history-sources-panel");
  const line = document.getElementById("sync-status-line");
  if (!panel || !line) return;
  const open = typeof force === "boolean" ? force : panel.hidden;
  panel.hidden = !open;
  line.setAttribute("aria-expanded", open ? "true" : "false");
  line.classList.toggle("is-open", open);
  if (open) renderSourcesPanel();
}

/** The list shows the open chat as it was just loaded: its name and its time can be newer. */
function noteOpenedThread(thread) {
  const known = state.threads.find((t) => t.thread_id === thread.thread_id);
  if (!known || (known.updated_at || "") > (thread.updated_at || "")) return;
  ["title", "updated_at", "resume_cmd", "working_dir"].forEach((name) => {
    if (thread[name] !== undefined) known[name] = thread[name];
  });
  known.copy = thread.copy;
}

/** Counts up when a message is sent, when its answer is there and when an event tells how far the chat is.
    What was asked for before does not know that yet, so it says nothing about it. */
let toldOfTurn = 0;
/** Goes up with every event that brings the waiting messages of the open chat. */
let toldOfQueue = 0;

/** An answer that was asked for before the last event does not know yet that the tool has its message. */
function withoutOldQueue(data, told, taskId) {
  const isKnown = state.pendingQueue.some((q) => q.task_id === taskId);
  if (told === toldOfQueue || !data?.session || !isKnown) return data;
  return { ...data, session: { ...data.session, pending_queue: state.pendingQueue } };
}

function withoutOldState(data, told) {
  if (told === toldOfTurn || !data?.session) return data;
  return { ...data, live_work: null, session: { ...data.session, state: state.sessionState } };
}

/** Shows the open chat as the answer to a change tells it. One that took long, or came only when it was asked for
    again, is older than what happened since `told`: then the chat is loaded. Returns whether it was new. */
function showChangedChat(data, told) {
  const isNew = told === toldOfTurn;
  if (isNew) applyThreadPayload(data);
  else refreshActiveChat(state.activeSessionId);
  toldOfTurn += 1;
  return isNew;
}

/** Goes up with every event that brings the live text of the open chat. */
let toldOfDraft = 0;

/** The text of an answer that was asked for before the last event is older than what the page shows. */
function withoutOldDraft(data, told) {
  if (told === toldOfDraft || data?.thread?.thread_id !== state.activeThreadId) return data;
  return { ...data, draft: null, isDraftOld: true };
}

/** The message that the person has just sent, until the daemon has it too. */
function messageOnItsWay(messages, queue) {
  const own = state.messages[state.messages.length - 1];
  if (!own || own.role !== "user" || own.message_id || !isSessionWorking()) return null;
  const known = new Set(state.messages.map((m) => m.message_id));
  const text = (own.content || "").trim();
  const isThere =
    messages.some((m) => m.role === "user" && !known.has(m.message_id) && m.content?.trim() === text) ||
    queue.some((q) => String(q.prompt || "").trim() === text);
  return isThere ? null : own;
}

/** Those of a stopped answer come a moment later, while the next message runs already. */
const filesOf = (messages) => messages.map(({ work }) => (work ? `${work.files}${work.sight}` : "")).join();

function applyThreadPayload(data) {
  if (!data || !data.thread) return;
  const prevThreadId = state.activeThreadId;
  const prevMsgFp = applyThreadPayload._fp || "";
  const nextMsgs = data.messages || [];
  const nextQueue = data.session?.pending_queue || [];
  const lastM = nextMsgs[nextMsgs.length - 1];
  const nextFp = `${data.thread.thread_id}:${nextMsgs.length}:${lastM?.message_id || ""}:${lastM?.needs_approval ? 1 : 0}:${nextQueue.length}:${nextQueue[0]?.queue_id || ""}:${filesOf(nextMsgs)}:${(data.versions || []).map((v) => v.id)}`;
  applyThreadPayload._fp = nextFp;

  state.activeThread = tidyThreadRecord(data.thread);
  state.activeThreadId = data.thread.thread_id;
  noteOpenedThread(data.thread);
  syncComputer();
  noteArrival(data.thread.thread_id, data, prevThreadId === data.thread.thread_id);
  // The dialog speaks of "this chat", and its buttons act on the open one.
  if (isRestoreOpen() && restoring.threadId !== data.thread.thread_id) closeRestore();
  if (isCopySheetOpen() && copySheet.mode !== "delete" && copySheet.threadId !== data.thread.thread_id) closeCopySheet();
  if (prevThreadId !== data.thread.thread_id) {
    changeDraft(prevThreadId || "", data.thread.thread_id, !nextMsgs.length && !nextQueue.length);
    // What was streaming belongs to the other chat.
    state.liveStreamDraft = null;
    state.liveStagePhase = null;
    state.liveStageDetail = null;
    state.liveStageModel = null;
    state.liveStageSource = null;
    state.liveWork = null;
    openWork.clear();
    state.turnBeganAt = 0;
    stageSwitchChat(prevThreadId, data.thread.thread_id, data.session?.state || "IDLE");
  }
  const task = data.session?.active_task?.task_id || null;
  if (prevThreadId === data.thread.thread_id) {
    const isOver = ["COMPLETED", "NEEDS_CHANGES", "FAILED", "ROLLED_BACK", "IDLE"].includes(data.session?.state);
    // The event that says so can be lost.
    if (isOver) {
      state.liveStreamDraft = null;
      state.liveStagePhase = null;
      state.liveStageDetail = null;
      state.liveStageModel = null;
      state.liveStageSource = null;
      state.liveWork = null;
      stageOnSessionState(data.session.state);
    } else if (!data.isDraftOld && task && applyThreadPayload._task && task !== applyThreadPayload._task) {
      state.liveStreamDraft = null;
      state.liveWork = null;
    }
  }
  applyThreadPayload._task = task;
  // The page shows again what runs, so the next Stop is about that.
  if (lostStop?.threadId === data.thread.thread_id) lostStop = null;
  // What was written while nobody looked, before the page was loaded, or while events were lost.
  if (data.draft) {
    state.liveStreamDraft = data.draft.text || null;
    state.liveStageModel ||= data.draft.model_name || null;
  }
  if (data.live_work) noteLiveWork(data.live_work);
  state.activeFolder = data.thread.folder;
  state.activeSessionId = data.thread.session_id;
  try {
    localStorage.setItem("mirk-last-thread-id", data.thread.thread_id);
  } catch (_) {}
  const onItsWay = prevThreadId === data.thread.thread_id ? messageOnItsWay(nextMsgs, nextQueue) : null;
  state.messages = onItsWay ? [...nextMsgs, onItsWay] : nextMsgs;
  syncCloudComposer();
  updateSessionPage();
  if (isLookingForSession()) loadRemoteSessions(5000);
  state.tasks = data.tasks || [];
  state.sessionState = data.session?.state || "IDLE";
  // An answer without a plan says nothing about it.
  if ("plan" in data || prevThreadId !== data.thread.thread_id) {
    state.plan = data.plan || null;
    const isCurrent = Boolean(state.plan?.task_id) && data.session?.active_task?.task_id === state.plan.task_id;
    state.planIsLive = isCurrent && isSessionWorking();
  }
  if ("versions" in data || prevThreadId !== data.thread.thread_id) {
    state.versions = data.versions || [];
  }
  if ("outside_work" in data || prevThreadId !== data.thread.thread_id) {
    state.outsideWork = data.outside_work || null;
  }
  if ("background_work" in data || prevThreadId !== data.thread.thread_id) {
    state.backgroundWork = data.background_work || [];
  }
  state.pendingQueue = nextQueue;
  appliedSessionStamp = sessionStamp(data.session);

  const drawerLabel = document.getElementById("drawer-folder-label");
  const cliPill = document.getElementById("cli-resume-pill");
  const stageFolder = document.getElementById("immersive-folder-tag");

  syncCrumb();
  const project = projectLabel(data.thread.folder, openComputer());
  if (stageFolder) stageFolder.textContent = joined(project, openComputer());
  if (drawerLabel) drawerLabel.textContent = `${project} tasks`;

  const openClaudeBtn = document.getElementById("open-in-claude-btn");
  if (openClaudeBtn) {
    // The Claude app of this computer has no session of another one.
    const isHere = !openComputer() && !window.MIRK_WEB;
    openClaudeBtn.style.display = isHere && claudeSessionOf(data.thread) ? "inline-flex" : "none";
  }

  if (cliPill) {
    if (data.thread.resume_cmd) {
      cliPill.style.display = "";
      const where = openComputer() ? ` for ${openComputer()}` : "";
      cliPill.title = `Copy terminal command${where}: ${data.thread.resume_cmd}`;
      cliPill.setAttribute("data-copy-cmd", data.thread.resume_cmd);
    } else {
      cliPill.style.display = "none";
    }
  }

  subscribeWebSocketSession(state.activeSessionId);
  updateSessionPill(state.sessionState);
  listOpenChat();
  renderFolderTree();
  renderMiniRail();
  if (prevThreadId === data.thread.thread_id && prevMsgFp === nextFp && isSessionWorking()) {
    updateLivePendingDom();
  } else {
    renderMessages();
  }
  if (prevThreadId !== data.thread.thread_id) {
    renderApprovals();
    syncTerminalForActiveThread();
    renderBackgroundSkillSuggestions();
    scheduleLivePreview();
  }
  const reply = nextMsgs[nextMsgs.length - 1];
  const asked = [...nextMsgs].reverse().find((m) => m.role === "user");
  if (
    reply?.role === "assistant" &&
    reply.arbiter &&
    stageLive.turn?.prompt?.trim() === asked?.content?.trim()
  ) {
    stageOnJudge(reply.arbiter);
  }
  renderTasksDrawer();
  renderOutsideWork();
  renderBackgroundWork();
  paintFolderQuestion();
  followCopy();
  showPlanInWork();
  // Another chat, or something new was said or made in this one.
  if (prevThreadId !== data.thread.thread_id || prevMsgFp !== nextFp) previewsSoon();
  noteChanges();
  ensureSessionWatchdog();
  refreshRemoteChat();
  if (prevMsgFp !== nextFp) loadChatTokens();
}

/** The new chat that was asked for last: { folder, seq, opening }. It opens as long as `seq` is the
    `openThreadSeq`; whoever opened another chat since stays there. */
let chatBeingMade = null;
/** The last new chat: its id and its computer. It is in no list yet. */
let lastMade = null;

/** Starts a chat and opens it. Returns its id, or null after telling the user what went wrong. Asked
    again before it is there, it is the same chat. */
function createNewThread(asked) {
  const folder = asked || state.activeFolder || "workspace";
  if (chatBeingMade?.folder === folder && chatBeingMade.seq === openThreadSeq) return chatBeingMade.opening;
  writesWithoutChat();
  const made = { folder, seq: ++openThreadSeq };
  chatBeingMade = made;
  made.opening = whileLeaving(makeNewThread(made)).finally(() => {
    if (chatBeingMade === made) chatBeingMade = null;
  });
  return made.opening;
}

async function makeNewThread(made) {
  setNavOpen(false);
  let targetFolder = made.folder;
  // The chat that stays open: a look at it that was on its way does not count any more.
  const stay = () => made.seq === openThreadSeq && state.activeSessionId && refreshActiveChat(state.activeSessionId);
  // A cloud agent's folder has no directory on this computer.
  const cloudOnly = (name) => {
    const inIt = state.threads.filter((t) => t.folder === name);
    return (
      !state.folders.find((f) => f.folder_name === name)?.working_dir &&
      inIt.length > 0 &&
      inIt.every((t) => threadOrigin(t) === "cloud")
    );
  };
  if (cloudOnly(targetFolder)) {
    targetFolder = state.folders.find((f) => !cloudOnly(f.folder_name))?.folder_name || "workspace";
  }
  const folderRec = state.folders.find((f) => f.folder_name === targetFolder);
  const ask = (workingDir) =>
    api("/api/v1/threads", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      // A new chat that nobody used yet is as good as another one.
      body: JSON.stringify({ folder: targetFolder, working_dir: workingDir, title: "New chat", reuse_empty: true }),
    });
  const own = folderRec?.working_dir || null;
  // One project can hold chats of several folders: the new chat works where the open one does.
  const open = state.activeThread;
  const beside = open?.folder === targetFolder && threadOrigin(open) === "local" ? open.working_dir : null;
  let res;
  try {
    res = await ask(beside || own);
    if (res.status === 400 && beside && beside !== own) res = await ask(own);
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
    stay();
    return null;
  }
  if (!res.ok) {
    showToast(await responseErrorText(res, "Could not start a new chat"), true);
    stay();
    return null;
  }
  const created = await res.json();
  lastMade = { id: created.thread_id, computer: created.computer || HERE };
  if (made.seq !== openThreadSeq) {
    loadFoldersAndThreads(false);
    return created.thread_id;
  }
  foldProject(targetFolder, false);
  clearSearch();
  setHistoryTab("local");
  loadFoldersAndThreads(false);
  // What is written stays in the box when the chat does not come. Asked again, it is the same new chat.
  const opening = openThread(created.thread_id);
  made.seq = openThreadSeq;
  if ((await opening) === null) return null;
  document.getElementById("composer-input")?.focus();
  return created.thread_id;
}

function lastChatId() {
  try {
    return localStorage.getItem("mirk-last-thread-id");
  } catch (_) {
    return null;
  }
}

/** The chat that the page begins with, on its way before the lists say that it is there. */
let earlyChat = null;
/** It is asked for again when that took longer, because it can have changed. */
const EARLY_CHAT_MS = 2000;

function askForLastChat() {
  const id = lastChatId();
  if (!id) return;
  earlyChat = { id, at: Date.now(), heard: chatEventsHeard, answer: askForChat(id) };
  // Whoever takes it hears about it.
  earlyChat.answer.catch(() => {});
}

async function askForChat(id) {
  const res = await api(`/api/v1/threads/${encodeURIComponent(id)}`);
  return { isGone: res.status === 404, data: res.ok ? await res.json() : null };
}

/** The answer that is on its way for this chat, or a new one. */
function loadChat(id) {
  const early = earlyChat;
  earlyChat = null;
  const isGood = early?.id === id && early.heard === chatEventsHeard && Date.now() - early.at < EARLY_CHAT_MS;
  return isGood ? early.answer : askForChat(id);
}

let openThreadSeq = 0;
/** Opens a chat. Returns the id of the one that is open now, which is another one for a copy, false when it is
    gone or another one was opened, or null when it did not come. `quiet`: without a word about that.
    `isReload`: it is the open chat, so another one that the person has clicked meanwhile opens all the same. */
async function openThread(threadId, { quiet = false, isReload = false } = {}) {
  if (!threadId) return false;
  const mySeq = isReload ? openThreadSeq : ++openThreadSeq;
  const refresh = isReload ? ++sessionRefreshSeq : 0;
  const from = state.activeThreadId;
  const isLate = () => mySeq !== openThreadSeq || (isReload && from !== state.activeThreadId);
  const told = toldOfDraft;
  let isGone = false;
  // The chat that stays open: a look at it that was on its way does not count any more.
  const stay = () => state.activeSessionId && refreshActiveChat(state.activeSessionId);
  const load = async (id) => {
    const answer = await loadChat(id);
    isGone = answer.isGone;
    return answer.data;
  };
  try {
    let data = await load(threadId);
    // A copy that has nothing of its own: the chat is the one in the list.
    const main = data?.thread?.part === "same" && data.thread.main_id ? await load(data.thread.main_id) : null;
    if (main?.thread) data = main;
    // A later click won while this response was in flight: drop the stale one.
    if (isLate()) return false;
    if (!data?.thread) {
      if (!quiet) showToast("Could not open this chat.", true);
      stay();
      return isGone ? false : null;
    }
    if (main?.thread) moveDraft(threadId, data.thread.thread_id);
    if (isReload) sessionRefreshShown = Math.max(sessionRefreshShown, refresh);
    applyThreadPayload(withoutOldDraft(data, told));
    loadApprovals(data.thread.thread_id);
    return data.thread.thread_id;
  } catch (_) {
    if (isLate()) return false;
    if (!quiet) showToast("Could not reach the Mirk service.", true);
    stay();
    return null;
  }
}

/** The computer on which the tools of a chat work, also of one that is not open. */
function computerOfChat(threadId) {
  if (lastMade?.id === threadId) return lastMade.computer;
  return state.threads.find((t) => t.thread_id === threadId)?.computer || HERE;
}

/** Leaves the open chat, because it is not there any more. */
function closeOpenChat() {
  // What was written for a chat that is gone is not lost.
  moveDraft(state.activeThreadId || "", "");
  state.activeThreadId = null;
  state.activeThread = null;
  syncComputer();
  syncCloudComposer();
  updateSessionPage();
  state.activeSessionId = null;
  state.messages = [];
  state.tasks = [];
  state.plan = null;
  state.outsideWork = null;
  state.backgroundWork = [];
  renderBackgroundWork();
  paintFolderQuestion();
  followCopy();
  state.pendingQueue = [];
  state.liveStreamDraft = null;
  loadPreviews();
  noteChanges();
  fillComposer(drafts.get(""));
  stageLive.turn = null;
  stageLive.lastTurn = null;
  if (state.stageTakeover) clearStageSeq();
  updateStageReplayButton();
  stageScheduleRender();
  updateSessionPill("IDLE");
  const resumePill = document.getElementById("cli-resume-pill");
  if (resumePill) resumePill.style.display = "none";
  const openClaude = document.getElementById("open-in-claude-btn");
  if (openClaude) openClaude.style.display = "none";
}

let endSlowRow = () => {};
/** Shows in the row of a chat that it is on its way, if that takes a moment. Returns what ends it. */
function markSlowRow(row) {
  endSlowRow();
  const timer = setTimeout(() => row?.setAttribute("aria-busy", "true"), 300);
  const end = () => {
    clearTimeout(timer);
    row?.removeAttribute("aria-busy");
  };
  endSlowRow = end;
  return end;
}

/** A chat the person picked: it takes the place of the narrow sidebar. */
function showThread(threadId) {
  setNavOpen(false);
  sessionPage.picked = true;
  // Also when it is open: inside the page one can go on to other places.
  if (sessionPage.shown && threadId === state.activeThreadId) openSessionPageAgain();
  return whileLeaving(openThread(threadId));
}

/* ---------- Chat rendering ---------- */
function renderPipelineRelayBar(steps) {
  if (!Array.isArray(steps) || steps.length < 2) return "";
  const items = steps
    .map((st, i) => {
      const b = providerBrand(st.model_slug || st.model_name || "");
      const tipParts = [
        `Step ${st.step_index}: ${st.title || st.category || ""}`,
        st.effort ? `Effort: ${st.effort}` : "",
        st.relay_tokens ? `Relayed baton: ${st.relay_tokens} tok` : "",
        st.failover_from ? `Failover from ${st.failover_from}` : "",
      ].filter(Boolean);
      const chip = `<span class="pipeline-step-chip" title="${escapeHtml(tipParts.join(" · "))}">
        ${b.svg}
        <span>${escapeHtml(st.model_name || "Specialist")}</span>
        ${st.category ? `<span class="pipeline-step-role">· ${escapeHtml(st.category)}</span>` : ""}
      </span>`;
      return i === 0 ? chip : `<span class="pipeline-relay-arrow" aria-hidden="true">→</span>${chip}`;
    })
    .join("");
  return `<div class="pipeline-relay-bar" role="note" aria-label="Multi-agent specialist relay">${items}</div>`;
}

const JUDGE_CRITERION_LABELS = {
  correctness: "Correctness",
  completeness: "Completeness",
  safety: "Safety",
  clarity: "Clarity",
};

/** Score tone shared by the ring, bars and pills: meets the gate, close, or below. */
function judgeTone(score, gate) {
  if (score >= gate) return "is-pass";
  if (score >= 80) return "is-warn";
  return "is-fail";
}

/** Small circular gauge: the arc is the score, the tick marks the gate. */
function judgeScoreRing(score, gate) {
  const r = 15;
  const c = 2 * Math.PI * r;
  const dash = (Math.max(0, Math.min(100, score)) / 100) * c;
  const gateAngle = (gate / 100) * 2 * Math.PI - Math.PI / 2;
  const gx = 18 + Math.cos(gateAngle) * r;
  const gy = 18 + Math.sin(gateAngle) * r;
  return `<span class="judge-ring ${judgeTone(score, gate)}" role="img" aria-label="Score ${score} of 100, gate ${gate}">
    <svg width="36" height="36" viewBox="0 0 36 36" aria-hidden="true">
      <circle cx="18" cy="18" r="${r}" class="judge-ring-track"/>
      <circle cx="18" cy="18" r="${r}" class="judge-ring-arc" stroke-dasharray="${dash.toFixed(2)} ${c.toFixed(2)}" transform="rotate(-90 18 18)"/>
      <circle cx="${gx.toFixed(2)}" cy="${gy.toFixed(2)}" r="1.6" class="judge-ring-gate"/>
    </svg>
    <span class="judge-ring-num">${score}</span>
  </span>`;
}

/** The findings of a Judge card as a follow-up request the worker can act on. */
function judgeFixPrompt(arb) {
  if (arb.course === "sent_back") {
    const failed = failedTestsOf(arb).map((command) => `- ${command}`);
    return `The tests fail after your correction. Find the cause and correct it:\n${failed.join("\n")}`;
  }
  if (arb.course === "settled_by_tests") {
    return `Please correct this in your last reply:\n${openChecksOf(arb).map((f) => `- ${f.text}`).join("\n")}`;
  }
  const rank = { high: 0, medium: 1, low: 2 };
  const findings = judgeFindingsOf(arb).sort((a, b) => rank[a.severity] - rank[b.severity]);
  const lines = findings.map((f, i) => `${i + 1}. [${f.severity}] ${f.text}${f.fix ? ` (suggested fix: ${f.fix})` : ""}`);
  return `Please address the Judge's findings on your last reply${
    arb.judge_model_name ? ` (${arb.judge_model_name}${arb.judge_unscored ? "" : `, ${Math.round(Number(arb.score) || 0)}/100`})` : ""
  }:\n${lines.join("\n")}`;
}

/** What Mirk's own checks found in an answer whose remarks of the Judge were worked in. */
function openChecksOf(arb) {
  const workedIn = new Set((arb.findings || []).map((f) => String(f?.text)));
  const open = (arb.issues || []).filter((text) => text && !workedIn.has(String(text)));
  return open.map((text) => ({ severity: "high", text: String(text), fix: "" }));
}

/** Structured findings, falling back to plain `issues` from older records. */
function judgeFindingsOf(arb) {
  if (Array.isArray(arb.findings) && arb.findings.length) {
    return arb.findings
      .filter((f) => f && f.text)
      .map((f) => ({ severity: ["high", "medium", "low"].includes(f.severity) ? f.severity : "medium", text: String(f.text), fix: f.fix ? String(f.fix) : "" }));
  }
  const fallback = String(arb.verdict || "").toLowerCase() === "needs_changes" ? "medium" : "low";
  return (Array.isArray(arb.issues) ? arb.issues : [])
    .filter(Boolean)
    .map((t) => ({ severity: fallback, text: String(t), fix: "" }));
}

function failedTestsOf(arb) {
  const runs = Array.isArray(arb.tests?.runs) ? arb.tests.runs : [];
  return runs.filter((run) => run.status === "failed").map((run) => String(run.command));
}

const TEST_STATES = {
  passed: ["is-pass", "Tests passed"],
  failed: ["is-fail", "Tests failed"],
  unverified: ["", "Not verified"],
};

/** What Mirk itself saw of the tests, or "" when there was nothing to test. */
function testsPill(tests) {
  const [look, label] = TEST_STATES[tests?.status] || [];
  if (!label) return "";
  const runs = Array.isArray(tests.runs) ? tests.runs : [];
  const why = runs.length
    ? runs.map((run) => {
      const end = run.status === "unverified" ? "no clear result" : run.status;
      return `${run.command}: ${end}${run.is_old ? ", before the last change of a file" : ""}`;
    }).join("\n")
    : "The files changed, and no test was run.";
  const more = tests.changed_since ? "\nFiles changed after the last passing run." : "";
  return `<span class="arbiter-score-pill tests-pill ${look}" title="${escapeHtml(why + more)}">${label}</span>`;
}

function renderArbiterVerdictCard(arb, msgIdx = -1) {
  if (!arb || typeof arb !== "object") return "";
  const isInternalOnly = arb.judge_model_slug === "mirk-internal-arbiter";
  const rawVerdict = String(arb.verdict || "advisory").toLowerCase();
  const hasIssues = Array.isArray(arb.issues) && arb.issues.filter(Boolean).length > 0;
  // Don't clutter normal un-judged chat replies with a yellow "No judge model reviewed this reply" box
  // unless an actual issue/warning was flagged or an external Judge model reviewed the turn.
  const testsHtml = testsPill(arb.tests);
  if (isInternalOnly && !hasIssues && rawVerdict !== "needs_changes") {
    const [words, why] = {
      tests_decided: ["No Judge needed", arb.summary],
      no_answer: ["The Judge did not answer", arb.summary],
    }[arb.course] || [];
    const note = words ? `<span title="${escapeHtml(why || "")}">${words}</span>` : "";
    return testsHtml || note ? `<div class="tests-note">${testsHtml}${note}</div>` : "";
  }
  // The remarks of the Judge were worked in, and the tests tell how that ended.
  const isSettled = arb.course === "settled_by_tests";
  const isSentBack = arb.course === "sent_back";
  const openFindings = isSettled ? openChecksOf(arb) : judgeFindingsOf(arb);
  const judgeBrand = isInternalOnly
    ? providerBrand("mirk")
    : providerBrand(arb.judge_model_slug || arb.judge_model_name || "");
  let statusCls = "is-advisory";
  let statusLabel = "Advisory";
  const notReviewed = isInternalOnly && (rawVerdict === "approved" || rawVerdict === "unverified");
  if (notReviewed) {
    statusLabel = "Not reviewed";
  } else if (isSettled && !openFindings.length) {
    statusCls = "is-approved";
    statusLabel = "Corrected";
  } else if (rawVerdict === "approved") {
    statusCls = "is-approved";
    // The Judge read the answer. Whether the code works is what the tests beside it say.
    statusLabel = "Approved";
  } else if (rawVerdict === "needs_changes") {
    statusCls = "is-needs-changes";
    statusLabel = "Needs changes";
  }
  const minGate = Number.isFinite(Number(arb.min_required)) ? Math.round(Number(arb.min_required)) : 95;
  // The Judge may review without giving a number; Mirk then shows none instead of guessing.
  const scoreNum = !arb.judge_unscored && Number.isFinite(Number(arb.score))
    ? Math.max(0, Math.min(100, Math.round(Number(arb.score))))
    : null;

  // Run checks Mirk applies itself (no model involved): a compact secondary row.
  const subDims = [
    ["Execution", arb.execution_score],
    ["Routing", arb.routing_score],
    ["Data flow", arb.data_flow_score],
  ]
    .filter(([, val]) => Number.isFinite(Number(val)))
    .map(([label, val]) => {
      const v = Math.round(Number(val));
      return `<span class="arbiter-dim-pill ${v >= minGate ? "is-pass" : ""}">${escapeHtml(label)} ${v}</span>`;
    })
    .join("");

  // The Judge model's own rubric.
  // It is about the text that was corrected since.
  const isOldRubric = isSettled || isSentBack;
  const criteria = (Array.isArray(arb.criteria) && !isOldRubric ? arb.criteria : []).filter(
    (c) => c && Number.isFinite(Number(c.score))
  );
  const criteriaHtml = criteria.length
    ? `<div class="judge-criteria">${criteria
        .map((c) => {
          const v = Math.max(0, Math.min(100, Math.round(Number(c.score))));
          const label = JUDGE_CRITERION_LABELS[c.name] || String(c.name);
          return `<div class="judge-crit ${judgeTone(v, minGate)}">
            <span class="judge-crit-label">${escapeHtml(label)}</span>
            <span class="judge-crit-bar" aria-hidden="true"><span style="width:${v}%"></span><i style="left:${minGate}%"></i></span>
            <span class="judge-crit-num">${v}</span>
          </div>`;
        })
        .join("")}</div>`
    : "";

  const order = { high: 0, medium: 1, low: 2 };
  const listHtml = (findings) => findings.length
    ? `<ul class="judge-findings">${[...findings]
        .sort((a, b) => order[a.severity] - order[b.severity])
        .map(
          (f) => `<li class="judge-finding sev-${f.severity}">
            <span class="judge-sev">${f.severity === "high" ? "High" : f.severity === "medium" ? "Medium" : "Low"}</span>
            <span class="judge-finding-body">
              <span>${formatInlineMd(escapeHtml(f.text))}</span>
              ${f.fix ? `<span class="judge-fix">Fix: ${formatInlineMd(escapeHtml(f.fix))}</span>` : ""}
            </span>
          </li>`
        )
        .join("")}</ul>`
    : "";
  const workedInHtml = isSettled && arb.findings?.length ? listHtml(judgeFindingsOf(arb)) : "";
  const findingsHtml = `${listHtml(openFindings)}${workedInHtml && `<div class="judge-worked-in">Worked in</div>${workedInHtml}`}`;

  const initial = Number(arb.initial_score);
  const hasInitial = arb.initial_score != null && Number.isFinite(initial);
  const refinedHtml =
    isSettled || isSentBack
      ? hasInitial
        ? `<span class="arbiter-score-pill is-refined" title="The Judge's score before the correction. It has not looked at the corrected answer again.">Judge ${Math.round(initial)} before</span>`
        : ""
      : arb.refinement_applied && hasInitial && scoreNum !== null
      ? `<span class="arbiter-score-pill is-refined" title="Mirk sent the Judge's findings back to the worker once and re-reviewed the result">${Math.round(initial)} → ${scoreNum} · refined</span>`
      : arb.refinement_applied
      ? '<span class="arbiter-score-pill is-refined" title="Corrected once after it was checked">Corrected</span>'
      : "";

  const titleLabel = isInternalOnly
    ? "Mirk · Run checks"
    : `Judge · ${arb.judge_model_name || "Mirk"}`;
  const canAct = (isSentBack || !isInternalOnly) && openFindings.length > 0 && msgIdx >= 0;
  const failed = isSentBack ? failedTestsOf(arb).length : 0;
  const what = isSentBack
    ? `the ${failed > 1 ? `${failed} failed tests` : "failed test"}`
    : openFindings.length === 1 ? "this" : `these ${openFindings.length}`;
  const actionsHtml = canAct
    ? `<div class="judge-actions">
        <button type="button" class="judge-act is-primary" data-judge-fix="${msgIdx}" title="Put a follow-up request with these findings in the message box">Ask to fix ${what}</button>
        <button type="button" class="judge-act" data-judge-copy="${msgIdx}" title="Copy the findings">Copy findings</button>
      </div>`
    : "";

  return `
    <div class="arbiter-verdict-card ${statusCls}" role="note" aria-label="Judge review by ${escapeHtml(
      arb.judge_model_name || "Mirk"
    )}">
      <div class="arbiter-verdict-head">
        <span class="arbiter-judge-chip" title="${escapeHtml(arb.role_reason || "Read-only Judge review")}">
          ${judgeBrand.svg}
          <strong>${escapeHtml(titleLabel)}</strong>
        </span>
        <span class="arbiter-verdict-badges">
          ${refinedHtml}
          ${testsHtml}
          <span class="arbiter-status-pill ${statusCls}">${statusLabel}</span>
          ${
            scoreNum !== null && !notReviewed
              ? isInternalOnly
                ? `<span class="arbiter-score-pill" title="Mandatory quality gate ≥ ${minGate}/100">${scoreNum}/100 · ≥${minGate}</span>`
                : judgeScoreRing(scoreNum, minGate)
              : arb.judge_unscored && !isOldRubric
              ? '<span class="arbiter-score-pill" title="The Judge reviewed this reply but gave no score">No score</span>'
              : ""
          }
        </span>
      </div>
      ${isSentBack ? '<div class="arbiter-summary">The tests fail after one correction.</div>' : ""}
      ${arb.summary && !(isSentBack && isInternalOnly) ? `<div class="arbiter-summary">${formatInlineMd(escapeHtml(String(arb.summary)))}</div>` : ""}
      ${criteriaHtml}
      ${findingsHtml}
      ${actionsHtml}
      ${subDims ? `<div class="arbiter-subscores" title="Run checks Mirk applies to every turn"><span class="arbiter-subscores-label">Run checks</span>${subDims}</div>` : ""}
    </div>`;
}

/** "mcp__Claude_Browser__browser_batch" → "browser batch"; plain names ("Read") stay as they are. */
function prettyToolName(name) {
  const n = String(name || "");
  const mcp = n.match(/^mcp__.+?__(.+)$/);
  return (mcp ? mcp[1] : n).replace(/_/g, " ");
}

/** The tools of an imported step that only ran tools and has no words yet. */
function onlyToolsOf(m) {
  if (!/^Tools run: [^\n]+$/.test(m.content || "") || m.code_diff || m.arbiter) return null;
  const names = m.content.slice("Tools run: ".length).split(",");
  return [...new Set(names.map((name) => prettyToolName(name.trim())).filter(Boolean))].join(", ");
}

/** The mark of a message that the tool read while it worked on the one before it. */
const READ_DURING_ANSWER = "Read during the answer";

/** `idx` is the place of the message in the whole chat. */
function messageHtml(m, idx) {
  if (m.role === "user") {
    const id = escapeHtml(m.message_id || "");
    const restoreHtml = `<button type="button" class="msg-act" data-restore="${id}">Restore files</button>`;
    // Nobody wrote that.
    if (m.planning?.is === "started" && m.content === START_PLAN) {
      return `
      <div class="msg-user-wrap" data-message="${id}">
        <div class="msg-user-note">You started the plan.</div>
        <div class="msg-actions is-user">${restoreHtml}</div>
      </div>`;
    }
    const note = { asked: "Plan first", started: "Started the plan" }[m.planning?.is] || (m.selection_reason === READ_DURING_ANSWER ? READ_DURING_ANSWER : "");
    return `
      <div class="msg-user-wrap" data-message="${id}">
        ${picturesHtml(m.pictures)}
        <div class="msg-user-bubble">${userTextHtml(m.content)}</div>
        ${note ? `<div class="msg-user-note">${note}</div>` : ""}
        <div class="msg-actions is-user">
          ${canEditMessage(m) ? `<button type="button" class="msg-act" data-edit-message="${id}" title="Edit this message and send it again">Edit</button>` : ""}
          ${restoreHtml}
          <button type="button" class="msg-act" data-msg-copy="${idx}" title="Copy message" aria-label="Copy message">${ICON_COPY}</button>
        </div>
      </div>`;
  }

  if (m.work?.by_mirk) return filesLineHtml(m);

  // It reads as a quiet one-line note.
  const tools = onlyToolsOf(m);
  if (tools !== null) {
    return `
      <div class="msg-tools-line" title="${escapeHtml(m.content)}">
        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>
        <span>Ran ${escapeHtml(tools)}</span>
      </div>`;
  }

  // Consecutive replies from the same model read as one turn: name the model once.
  const prevMsg = state.messages[idx - 1];
  const continued =
    prevMsg &&
    prevMsg.role !== "user" &&
    (prevMsg.model_name || "") === (m.model_name || "") &&
    !m.effort;

  const brand = providerBrand(m.model_slug || m.model_name || (isRemoteCopy(state.activeThread) ? "claude" : ""));
  const formattedText = cachedMessageMarkdown(m.content);
  const needSdkBtn =
    m.model_name === "Mirk SDK Manager"
      ? `<div style="margin-top:6px;">
          <button type="button" class="selector-pill" data-msg-open-sdk="1" style="background:var(--btn-solid-bg);color:var(--btn-solid-fg);border:none;">
            Connect a provider
          </button>
         </div>`
      : "";

  // The card gets the first lines of a large change.
  const diffLines = m.code_diff?.lines || [];
  const unseen = (Number(m.code_diff?.additions) || 0) + (Number(m.code_diff?.deletions) || 0) - diffLines.filter((ln) => /^[+-]/.test(ln)).length;
  const more = unseen > 0 ? plural(unseen, "more changed line") : "";
  const moreHtml = m.work?.files
    ? `<button type="button" class="diff-more" data-changes-task="${escapeHtml(m.work.task)}">${joined(more, "Open in Changes")}</button>`
    : more && `<div class="diff-more">${more}</div>`;
  const diffHtml = m.code_diff
    ? `
      <div class="diff-card">
        <div class="diff-header">
          <span class="diff-path">${escapeHtml(m.code_diff.file_path)}</span>
          <span class="diff-head-right">
            <span><strong style="color:var(--diff-add-fg)">+${Number(m.code_diff.additions) || 0}</strong> <strong style="color:var(--diff-del-fg)">-${Number(m.code_diff.deletions) || 0}</strong></span>
            <button type="button" class="code-act" data-diff-copy="1" title="Copy diff">${ICON_COPY}<span>Copy</span></button>
          </span>
        </div>
        <div class="diff-body">
          ${diffLines
            .map((ln) => {
              const cls = ln.startsWith("+")
                ? "is-add"
                : ln.startsWith("-")
                ? "is-del"
                : "";
              return `<div class="diff-line ${cls}">${escapeHtml(ln)}</div>`;
            })
            .join("")}
        </div>${moreHtml}
      </div>`
    : "";

  const pipelineBarHtml = renderPipelineRelayBar(m.arbiter?.pipeline_steps);
  const arbiterHtml = renderArbiterVerdictCard(m.arbiter, idx);

  const asksFirst = state.permissionMode === "ask";
  const approvalHtml =
    m.needs_approval && idx >= chatPart.base && state.sessionState === "WAITING_APPROVAL"
      ? `
      <div class="inline-approval-card">
        <div style="font-size:13px;">
          <strong>Approval required</strong> · <span style="color:var(--text-secondary);">${
            asksFirst ? "Approve it once, or switch to Auto and be asked less often." : "Mirk asks before work like this, because it can hardly be undone."
          }</span>
        </div>
        <div style="display:flex;gap:8px;flex-wrap:wrap;">
          <button type="button" class="selector-pill" data-approve-inline="1" style="background:var(--btn-solid-bg);color:var(--btn-solid-fg);border:none;">Approve</button>
          ${
            asksFirst
              ? '<button type="button" class="selector-pill" data-approve-inline="auto" title="The tool then checks risky commands itself">Approve and use Auto</button>'
              : ""
          }
          <button type="button" class="selector-pill" data-reject-inline="1">Cancel</button>
        </div>
      </div>`
      : "";

  return `
    <div class="msg-ai-wrap${continued ? " is-continued" : ""}">
      ${
        continued
          ? ""
          : `<div class="ai-meta-row">
        <span class="ai-provider-chip" title="${escapeHtml(m.selection_reason || "")}">
          ${brand.svg}
          <span>${escapeHtml(m.model_name || brand.company)}</span>
        </span>
        ${
          m.effort
            ? `<span class="subtle-meta-pill">Effort: ${escapeHtml(m.effort)}</span>`
            : ""
        }
      </div>`
      }
      ${pipelineBarHtml}
      ${m.planning?.is === "proposed" ? besidePlanHtml(m.planning.said) + planHtml(m, formattedText) : `<div class="ai-prose">${formattedText}</div>`}
      ${workLineHtml(m.work)}
      ${needSdkBtn}
      ${m.model_name === "Mirk" && m.selection_reason === "Project directory unavailable"
        ? '<button type="button" class="selector-pill inline-action" data-reconnect-chat>Choose project directory</button>'
        : ""}
      ${diffHtml}
      ${arbiterHtml}
      ${approvalHtml}
      <div class="msg-actions">
        <button type="button" class="msg-act" data-msg-copy="${idx}" title="Copy message" aria-label="Copy message">${ICON_COPY}<span>Copy</span></button>
        ${m.effort ? `<span class="msg-tokens" data-tokens-of="${escapeHtml(m.message_id || "")}"></span>` : ""}
      </div>
    </div>`;
}

/* ---------- Plan first ---------- */
/** What the Start button sends. The service knows these words too. */
const START_PLAN = "Start with the plan.";

/** The plan that the person can still start, or that is waiting for them: always the newest one. */
const newestPlan = () => state.messages.findLast((m) => m.planning?.is === "proposed");
const planWaits = () => newestPlan()?.plan_state === "waiting";

/** Whether the last message of the person was about a plan. What was read during an answer belongs to it. */
const planGoesOn = () =>
  state.messages.findLast((m) => m.role === "user" && m.selection_reason !== READ_DURING_ANSWER)?.planning?.is === "asked";

/** A chat that runs elsewhere gets its messages as they are. */
const isPlannedHere = () =>
  !cloudAgentOf(state.activeThread) && !(handedOver.has(state.activeThreadId) && !state.activeThread?.handoff_from);

/** Whether the message in the box only asks for a plan: as the person chose, else as it was before. */
const plansFirst = () => isPlannedHere() && (state.planFirst ?? planGoesOn());

/** Why the models that can answer now cannot make a plan, "" if one can. */
function whyNoPlan() {
  if (state.canPlan !== false) return "";
  const model = state.modelOverride === "auto" ? null : activeModels().find((one) => one.slug === state.modelOverride)?.name || state.modelOverride;
  return model
    ? `${model} cannot plan first. Choose Auto or a model of Claude, Codex, Antigravity, Gemini or Morse`
    : "No connected model can plan first. Connect Claude, Codex, Antigravity, Gemini or Morse";
}

/** What the agent wrote beside its plan: that can be the answer to a question. */
const besidePlanHtml = (said) => (said ? `<div class="ai-prose">${cachedMessageMarkdown(said)}</div>` : "");

/** The plan as a card. Its button and the line beside it follow in `showPlans`. */
function planHtml(m, text) {
  const word = { started: "Started", unfinished: "Not finished", changed: "There is a newer plan below" }[m.plan_state] || "";
  const canStart = ["waiting", "left", "unfinished"].includes(m.plan_state) && m.message_id;
  return `
      <section class="proposal${canStart ? "" : " is-over"}" aria-label="Plan">
        <div class="proposal-head"><strong>Plan</strong>${word ? `<span>${word}</span>` : ""}</div>
        <div class="ai-prose">${text}</div>
        ${canStart && m.work?.files > 0 ? '<p class="proposal-note">Files changed while this plan was made. Look at them before you start.</p>' : ""}
        ${
          canStart
            ? `<div class="proposal-actions" data-plan="${escapeHtml(m.message_id)}" hidden>
          <button type="button" class="quiet-btn is-solid" data-plan-start>${m.plan_state === "unfinished" ? "Start again" : "Start"}</button>
          <span class="proposal-how"></span>
        </div>`
            : ""
        }
      </section>`;
}

/** Who would carry out the plan, and with which access. That is chosen in the message box, so the card
    itself is not drawn again for it. */
function showPlans() {
  const isFree = !isSessionWorking() && state.sessionState !== "WAITING_APPROVAL" && isPlannedHere();
  document.querySelectorAll("[data-plan]").forEach((row) => {
    // While something is at work, the plan may be on its way to a better one.
    row.hidden = !isFree;
    const plan = state.messages.find((m) => m.message_id === row.dataset.plan);
    if (!plan) return;
    const pinned = state.modelOverride === "auto" ? null : activeModels().find((one) => one.slug === state.modelOverride);
    const isOther = pinned && pinned.slug !== plan.model_slug;
    const [access] = accessOf(state.permissionMode);
    const how = `Starts with ${pinned?.name || plan.model_name || "the same model"} · ${access}`;
    const more = plan.plan_state === "waiting" ? " Or write below what should change." : "";
    const words = isOther ? `${how}. It gets this plan.${more}` : `${how}.${more}`;
    const line = row.querySelector(".proposal-how");
    if (line.textContent !== words) line.textContent = words;
  });
}

/** The switch in the message box, and what the box asks for. */
function showPlanFirst() {
  const btn = document.getElementById("plan-first-pill-btn");
  const input = document.getElementById("composer-input");
  if (!btn || !input) return;
  const isOn = plansFirst();
  const why = whyNoPlan();
  btn.classList.toggle("is-plan-on", isOn);
  btn.setAttribute("aria-pressed", String(isOn));
  // Whoever has it on must be able to turn it off.
  btn.setAttribute("aria-disabled", String(Boolean(why) && !isOn));
  btn.title = why
    ? `${why}${isOn ? ", or turn this off" : ""}.`
    : !isOn
      ? "Plan first: you get a plan and read it. The work begins when you start it."
      : planWaits()
        ? 'Plan first is on: what you write changes the plan. Start, or "ok", begins the work.'
        : "Plan first is on: this message only makes a plan. The work begins when you start it.";
  if (!isPlannedHere()) return;
  const last = state.messages.at(-1);
  const isAsked = planGoesOn() && last?.role === "assistant" && !isSessionWorking() && !/^(gate|error|restore|compact)-/.test(last.message_id || "");
  const words = !isOn
    ? "Ask Mirk to build, fix or explain something… @ names a file"
    : planWaits()
      ? "What should change in the plan? Or press Start."
      : isAsked
        ? "Answer here. It goes on with the plan."
        : "What should be planned?";
  if (input.placeholder !== words) input.placeholder = words;
}

function switchPlanFirst() {
  const isOn = plansFirst();
  const why = whyNoPlan();
  if (why && !isOn) return showToast(`${why}.`, true);
  state.planFirst = !isOn;
  keepDraft();
  showPlanFirst();
  updateLivePreview();
  document.getElementById("composer-input")?.focus({ preventScroll: true });
}

async function startPlan(id) {
  if (isSessionWorking()) return;
  // Nothing is sent while the copy is made. The message box says so.
  if (folderQuestions.get(state.activeThreadId || "")?.isMaking) return sendPrompt({ prompt: START_PLAN, startsPlan: id });
  const input = document.getElementById("composer-input");
  // The switch was about this plan. With a text in the box it belongs to that.
  if (!input?.value.trim() && !boxPictures.get(state.activeThreadId || "")?.length) {
    state.planFirst = undefined;
    keepDraft();
  }
  // The button goes away, and with it the place of somebody who uses the keyboard.
  const isHere = Boolean(document.activeElement?.closest?.("[data-plan]"));
  const sending = sendPrompt({ prompt: START_PLAN, startsPlan: id });
  if (isHere) input?.focus({ preventScroll: true });
  announce("The plan is started.");
  await sending;
}

/** The message that runs next by itself. One that is held begins only when the person says so: work that
    came while a plan was made. */
const nextToRun = () => state.pendingQueue?.find((q) => !q.handed && !q.held);
/** Nothing goes on before the person has decided. */
const isQueueHeld = () =>
  !isSessionWorking() && state.sessionState !== "WAITING_APPROVAL" && !nextToRun() && Boolean(state.pendingQueue?.some((q) => q.held));

/* ---------- The part of a long chat that is drawn ---------- */
/* With thousands of messages in the page every frame, key and piece of an answer was slow. So a chat opens
   with its last messages, in the column that is patched. Earlier ones stand in blocks above it, and are
   drawn when somebody goes there. */
const SHOWN_AT_FIRST = 150;
const OLDER_AT_ONCE = 100;
const NEAR_TOP_PX = 1500;

/** The column begins with message `base` of the chat. `from` is the first message that is drawn at all,
    `messages` what the chat had the last time. */
const chatPart = { chat: null, base: 0, from: 0, messages: [], blocks: [] };

const wordsOfMessage = (message) => JSON.stringify({ ...message, mark: undefined });
const isSameMessage = (a, b) => a === b || wordsOfMessage(a) === wordsOfMessage(b);

/** Keeps to what is drawn of the open chat. Returns whether it begins anew. */
function fitChatPart() {
  const { messages } = state;
  const chat = state.activeThreadId || "";
  // An import can bring a lot at once.
  const goesOn = chatPart.chat === chat && chatPart.base <= messages.length && messages.length - chatPart.messages.length <= SHOWN_AT_FIRST;
  if (goesOn) {
    chatPart.blocks.forEach(renewBlock);
  } else {
    chatPart.blocks.forEach(({ block }) => block.remove());
    const base = Math.max(0, messages.length - SHOWN_AT_FIRST);
    Object.assign(chatPart, { base, from: base, blocks: [] });
  }
  // An empty chat is one that waits for its messages.
  Object.assign(chatPart, { chat: messages.length ? chat : null, messages });
  showEarlierButton();
  return !goesOn;
}

/** Draws the messages of an earlier part again that are not the same any more. */
function renewBlock(part) {
  const { from, block } = part;
  const next = state.messages.slice(from, from + part.drawn.length);
  const isOther = next.map((m, i) => !isSameMessage(m, part.drawn[i]));
  // The name above an answer depends on the message before it.
  const isBehind = (i) => (i ? isOther[i - 1] : from > 0 && !isSameMessage(state.messages[from - 1], chatPart.messages[from - 1]));
  const old = [...block.children];
  next.forEach((m, i) => (isOther[i] || isBehind(i)) && old[i].replaceWith(...elementsFromHtml(messageHtml(m, from + i))));
  part.drawn = next;
}

/** The message at the top of what somebody reads further up, if messages before it come or go. Everything
    would move then, and the browser only holds a place whose element stays. */
function placeOfReader() {
  const { messages, from, chat } = chatPart;
  if (chatEnd.isFollowed || chat !== (state.activeThreadId || "")) return null;
  const isMoved = messages.some((m, i) => i >= from && m.message_id !== state.messages[i]?.message_id);
  const isRewritten = () => chatPart.blocks.some(({ from: first, drawn }) => drawn.some((m, i) => !isSameMessage(m, state.messages[first + i])));
  if (!isMoved && !isRewritten()) return null;
  const top = document.getElementById("chat-scroller").getBoundingClientRect().top;
  for (let i = from; i < messages.length; i++) {
    const box = messageElement(i)?.getBoundingClientRect();
    if (box && box.bottom > top) return { id: messages[i].message_id, top: box.top };
  }
  return null;
}

function goBackToPlace({ id, top }) {
  const index = id ? state.messages.findIndex((m) => m.message_id === id) : -1;
  const el = index < 0 ? null : messageElement(index);
  if (el) scrollInSteps(() => el.getBoundingClientRect().top - top);
}

/** Scrolls by what `way` says. Messages get their real size only when they come near, so it asks again in
    the next frames. */
function scrollInSteps(way, left = 4) {
  document.getElementById("chat-scroller").scrollTop += way();
  if (left > 1) requestAnimationFrame(() => scrollInSteps(way, left - 1));
}

function showEarlierButton() {
  const btn = document.getElementById("chat-earlier");
  btn.hidden = !chatPart.from;
  btn.textContent = `Show earlier messages (${chatPart.from.toLocaleString("en-US")})`;
}

/** Draws the messages from `upTo` on. Whoever reads stays where they are. */
function drawOlder(upTo = chatPart.from - OLDER_AT_ONCE) {
  const goal = Math.max(0, upTo);
  if (chatPart.from <= goal) return;
  const scroller = document.getElementById("chat-scroller");
  const below = chatPart.blocks[0]?.block || document.getElementById("chat-messages-column");
  const place = below.getBoundingClientRect().top;
  while (chatPart.from > goal) {
    const from = Math.max(goal, chatPart.from - OLDER_AT_ONCE);
    const drawn = state.messages.slice(from, chatPart.from);
    const block = document.createElement("div");
    block.className = "chat-column chat-block";
    block.append(...elementsFromHtml(drawn.map((m, i) => messageHtml(m, from + i)).join("")));
    document.getElementById("chat-earlier").after(block);
    chatPart.blocks.unshift({ from, drawn, block });
    chatPart.from = from;
  }
  // The browser holds the place by itself, but not for somebody at the very top.
  const moved = below.getBoundingClientRect().top - place;
  if (Math.abs(moved) >= 1) scroller.scrollTop += moved;
  restBlocks();
  placeOpenWork();
  showEarlierButton();
  showChatTokens();
  showRestorable();
  showPlans();
  markPreviewNames();
}

/** A block that is far from the new ones costs nothing until somebody comes back. Its size must be the
    real one: with a guess the chat would jump. */
function restBlocks() {
  const far = chatPart.blocks.slice(2).filter(({ block }) => !block.classList.contains("is-resting"));
  const heights = far.map(({ block }) => block.offsetHeight);
  far.forEach(({ block }, i) => {
    block.style.containIntrinsicSize = `auto ${heights[i]}px`;
    block.classList.add("is-resting");
  });
}

/** The element of a message, which is drawn for that if need be. */
function messageElement(index) {
  if (index < chatPart.from) drawOlder(index - 20);
  const block = chatPart.blocks.find(({ from, drawn }) => index >= from && index < from + drawn.length);
  if (block) return block.block.children[index - block.from];
  return document.getElementById("chat-messages-column").children[index - chatPart.base];
}

function watchChatStart() {
  const scroller = document.getElementById("chat-scroller");
  let frame = 0;
  scroller.addEventListener(
    "scroll",
    () => {
      if (!chatPart.from || frame || scroller.scrollTop > NEAR_TOP_PX) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        drawOlder();
      });
    },
    { passive: true }
  );
  document.getElementById("chat-earlier").addEventListener("click", () => {
    drawOlder();
    // It stays the way up for the keyboard, unless there is nothing more.
    if (!chatPart.from) scroller.focus();
  });
}

/* ---------- Find in the open chat ---------- */
/** `hits`: the messages with the text, `at`: the one that is shown, `messages`: where they were found. */
const chatFind = { hits: [], at: -1, messages: null };

const isFindOpen = () => !document.getElementById("chat-find").hidden;
/** Upper and lower case are the same, and so are letters with and without accents, as in the search of all
    chats. The text keeps its length. */
const foldCase = (text) =>
  String(text || "")
    .toLowerCase()
    .replaceAll("i\u0307", "i")
    .replace(/[\u00c0-\u052f\u1e00-\u1fff]/g, (sign) => ({ ı: "i", ς: "σ" })[sign] || sign.normalize("NFD")[0]);
/** What is marked: the text as it was typed, or where no message has that, each of its words. */
const wantedInChat = () => foldCase(document.getElementById("chat-find-input").value.trim());
let wantedParts = [];

function openFind() {
  if (!state.messages.length) return false;
  const input = document.getElementById("chat-find-input");
  const wasOpen = isFindOpen();
  document.getElementById("chat-find").hidden = false;
  input.focus();
  input.select();
  if (!wasOpen && wantedInChat()) findInChat();
  return true;
}

function closeFind() {
  const bar = document.getElementById("chat-find");
  if (bar.hidden) return;
  const isInside = bar.contains(document.activeElement);
  bar.hidden = true;
  Object.assign(chatFind, { hits: [], at: -1, messages: null });
  markFound(null);
  if (isInside) document.getElementById("composer-input").focus();
}

/** What is searched, by message: its text as it is drawn, without the marks for bold or code. */
const searchedTexts = new WeakMap();
/** The same parts in the page. */
const SEARCHED_PARTS = ".msg-user-bubble, .msg-tools-line, .files-line > span:first-child, .ai-prose, .diff-path, .diff-line";
const LINE_NAMES = "p li ul ol h1 h2 h3 h4 h5 h6 pre div table th td tr blockquote details summary".split(" ");
const LINE_PARTS = [...LINE_NAMES, ".code-ln"].join();
const LINE_TAGS = new RegExp(`</?(?:${LINE_NAMES.join("|")}|br)\\b[^>]*>|(?=<span class="code-ln)`, "g");
const WRITTEN_SIGNS = { "&amp;": "&", "&lt;": "<", "&gt;": ">", "&quot;": '"', "&#39;": "'" };

function searchedText(m) {
  let text = searchedTexts.get(m);
  if (text === undefined) {
    const { file_path: path, lines } = m.code_diff || {};
    text = foldCase([readableText(m), path, ...(lines || [])].join("\n"));
    searchedTexts.set(m, text);
  }
  return text;
}

function readableText(m) {
  if (m.role === "user") return m.content;
  if (m.work?.by_mirk) return filesLineText(m.work.by_mirk);
  const tools = onlyToolsOf(m);
  if (tools !== null) return `Ran ${tools}`;
  const html = markdownCache.get(m.content) ?? formatMarkdownLite(m.content);
  return html
    .replace(/<(button|svg)\b[^]*?<\/\1>/g, "")
    .replace(LINE_TAGS, "\n")
    .replace(/<[^>]*>/g, "")
    .replace(/&(?:amp|lt|gt|quot|#39);/g, (sign) => WRITTEN_SIGNS[sign]);
}

const messagesWith = (parts) => state.messages.flatMap((m, i) => (hasWords(searchedText(m), parts) ? [i] : []));

/** `shown`: a message that is one of them in any case. */
function hitsInChat(shown = -1) {
  const wanted = wantedInChat();
  chatFind.messages = state.messages;
  wantedParts = wanted ? [wanted] : [];
  chatFind.hits = wanted ? messagesWith(wantedParts) : [];
  const words = [...new Set(wanted.split(/\s+/))];
  // Or they stand together in other messages only.
  if ((!chatFind.hits.length || (shown >= 0 && !chatFind.hits.includes(shown))) && words.length > 1) {
    wantedParts = words;
    chatFind.hits = messagesWith(words);
  }
  // Text that the page does not show, such as a link, was searched too.
  if (shown >= 0 && !chatFind.hits.includes(shown)) chatFind.hits = [...chatFind.hits, shown].sort((a, b) => a - b);
}

/** Goes to a message that was found from outside, with the words for the others. */
function showInChat(messageId, words) {
  const at = state.messages.findIndex((m) => m.message_id === messageId);
  if (at < 0) return;
  document.getElementById("chat-find-input").value = words;
  document.getElementById("chat-find").hidden = false;
  hitsInChat(at);
  goToHit(chatFind.hits.indexOf(at));
}

/** The newest message with the text comes first: most often that is the one. */
function findInChat() {
  hitsInChat();
  goToHit(chatFind.hits.length - 1);
}

/** The chat has other messages now. Whoever reads stays where they are. */
function lookAgain() {
  const shown = chatFind.messages?.[chatFind.hits[chatFind.at]]?.message_id;
  const at = shown ? state.messages.findIndex((m) => m.message_id === shown) : -1;
  hitsInChat(at);
  chatFind.at = chatFind.hits.indexOf(at);
  showFindCount();
}

function showFindCount() {
  const { hits, at } = chatFind;
  const some = at < 0 ? `${hits.length} found` : `${at + 1} of ${hits.length}`;
  document.getElementById("chat-find-count").textContent = hits.length ? some : wantedInChat() ? "Not found" : "";
}

function stepToHit(step) {
  goToHit(chatFind.at < 0 ? chatFind.hits.length - 1 : chatFind.at + step);
}

function goToHit(at) {
  const { hits } = chatFind;
  chatFind.at = hits.length ? (at + hits.length) % hits.length : -1;
  showFindCount();
  const el = hits.length ? messageElement(hits[chatFind.at]) : null;
  const [first] = markFound(el, wantedParts);
  if (!el) return;
  // Thoughts are folded, and what is in there has no place until they open.
  first?.startContainer.parentElement.closest("details")?.setAttribute("open", "");
  chatEnd.isFollowed = false;
  scrollInSteps(() => {
    const box = (first || el).getBoundingClientRect();
    const view = document.getElementById("chat-scroller").getBoundingClientRect();
    return box.top - view.top - Math.max(60, (view.height - box.height) / 3);
  });
}

/** Marks the text in a message, and returns where it is. */
function markFound(el, wanted = []) {
  document.querySelectorAll(".is-found").forEach((old) => old.classList.remove("is-found"));
  window.CSS?.highlights?.delete("chat-find");
  if (!el) return [];
  el.classList.add("is-found");
  const parts = el.matches(SEARCHED_PARTS) ? [el] : [...el.querySelectorAll(SEARCHED_PARTS)];
  const places = parts.flatMap((part) => wanted.flatMap((words) => placesOf(words, part)));
  // Of several words the one that stands first.
  if (wanted.length > 1) places.sort((a, b) => a.compareBoundaryPoints(Range.START_TO_START, b));
  if (window.Highlight && places.length) CSS.highlights.set("chat-find", new Highlight(...places));
  return places;
}

/** Where the text is in a part of a message. It can begin in one element and end in another. */
function placesOf(wanted, part) {
  const nodes = [];
  let text = "";
  let line = null;
  const texts = document.createTreeWalker(part, NodeFilter.SHOW_TEXT);
  while (texts.nextNode()) {
    const node = texts.currentNode;
    if (node.parentElement.closest("button")) continue;
    const own = node.parentElement.closest(LINE_PARTS);
    if (nodes.length && (own !== line || node.previousSibling?.nodeName === "BR")) text += "\n";
    line = own;
    nodes.push({ node, start: text.length });
    text += node.data;
  }
  const folded = foldCase(text);
  // A few signs of other languages have another length in lower case.
  if (folded.length !== text.length) return [];
  const spot = (at) => {
    const { node, start } = nodes.findLast(({ start: first }) => first <= at);
    return [node, at - start];
  };
  const places = [];
  for (let at = folded.indexOf(wanted); at >= 0; at = folded.indexOf(wanted, at + wanted.length)) {
    const place = document.createRange();
    const [last, end] = spot(at + wanted.length - 1);
    place.setStart(...spot(at));
    place.setEnd(last, end + 1);
    places.push(place);
  }
  return places;
}

function initFind() {
  const input = document.getElementById("chat-find-input");
  input.addEventListener("input", findInChat);
  document.getElementById("chat-find").addEventListener("click", (ev) => {
    const step = ev.target.closest("[data-find-step]")?.dataset.findStep;
    if (step) stepToHit(Number(step));
    if (ev.target.closest("[data-find-close]")) closeFind();
  });
  document.getElementById("chat-find").addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      ev.stopPropagation();
      closeFind();
    } else if (ev.key === "Enter" && ev.target === input) {
      ev.preventDefault();
      stepToHit(ev.shiftKey ? 1 : -1);
    }
  });
}

function renderMessages() {
  const col = document.getElementById("chat-messages-column");
  if (!col) return;
  renderQueue();
  const place = placeOfReader();
  const held = heldInWork();
  const isAnew = fitChatPart();
  if (isFindOpen()) {
    if (isAnew) closeFind();
    else if (chatFind.messages !== state.messages) lookAgain();
  }

  if (state.messages.length === 0 && state.pendingQueue.length === 0) {
    renderMessages._prev = { key: `${state.activeThreadId || ""}`, count: 0 };
    renderMessages._dom = null;
    if (isRemoteCopy(state.activeThread)) {
      renderRemoteCard();
      return;
    }
    const ready = state.providers.filter((p) => p.ready);
    const snap = loadSyncSnapshot();
    const synced = !!snap?.at && !snap.error;
    const icon = {
      claude: '<path d="M15 3h4a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2h-4"/><polyline points="10 17 15 12 10 7"/><line x1="15" y1="12" x2="3" y2="12"/>',
      sdk: '<path d="M9 7H7a5 5 0 0 0 0 10h2"/><path d="M15 7h2a5 5 0 0 1 0 10h-2"/><line x1="8" y1="12" x2="16" y2="12"/>',
      sync: '<path d="M21 12a9 9 0 0 1-15.5 6.2L3 16"/><path d="M3 12a9 9 0 0 1 15.5-6.2L21 8"/><polyline points="21 3 21 8 16 8"/><polyline points="3 21 3 16 8 16"/>',
      folder: '<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>',
      computer: COMPUTER_ICON_PATHS,
    };
    const host = openComputer();
    const card = (act, title, sub, done) => `
      <button type="button" class="starter-card ${done ? "is-done" : ""}" data-empty-action="${act}">
        <span class="starter-icon" aria-hidden="true"><svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">${
          done ? '<polyline points="20 6 9 17 4 12"/>' : icon[act]
        }</svg></span>
        <span class="starter-text"><strong>${title}</strong><span>${escapeHtml(sub)}</span></span>
      </button>`;

    col.innerHTML = `
      <div class="empty-welcome">
        <svg class="welcome-mark" width="40" height="40" viewBox="0 0 48 48" fill="none" aria-hidden="true">
          <path d="M10 37V12L24 26L19 31L15.5 27.5V37H10Z" fill="var(--logo-primary)"/>
          <path d="M24 26L38 12V37H32.5V25L24 33.5V26Z" fill="var(--logo-secondary)"/>
          <path d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z" fill="var(--logo-primary)"/>
        </svg>
        <h2 class="welcome-title">${escapeHtml(folderLabel(state.activeFolder) || "What are we building?")}</h2>
        <p class="welcome-sub">${
          host
            ? `This chat works on ${escapeHtml(host)}. Mirk picks the model and effort for each message from the tools there.`
            : "Mirk picks the model and effort for each message from your connected providers."
        }</p>
        <div class="action-card-grid">
          ${
            ready.length
              ? card("sdk", "Providers connected", ready.map((p) => p.company_name).join(", "), true)
              : card("claude", "Sign in to Claude", "With your Claude plan. No API key", false) +
                card("sdk", "Use ChatGPT or another one", "Codex, Gemini, Antigravity or Ollama", false)
          }
          ${card("sync", synced ? "History synced" : "Sync chat history", `Chats from the agents on ${HERE_NAME}`, synced)}
          ${card("folder", "Open a project", `Work in a real folder on ${HERE_NAME}`, false)}
          ${card("computer", "Connect a computer", "Work on another computer through your ssh", false)}
        </div>
      </div>`;

    col.querySelectorAll("[data-empty-action]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const act = btn.getAttribute("data-empty-action");
        if (act === "sdk") {
          openBrainModal("companies");
        } else if (act === "claude") {
          openProviderCard("claude_code");
          connectProvider("claude_code");
        } else if (act === "sync") {
          document.getElementById("sync-external-btn")?.click();
        } else if (act === "folder") {
          await openFolderModal();
        } else if (act === "computer") {
          openConnectDialog();
        }
      });
    });
    return;
  }

  // Animate only the messages that are new since the last render of the same thread; a full
  // re-render must not replay the entrance animation on the whole conversation.
  const renderKey = `${state.activeThreadId || ""}`;
  const before = renderMessages._prev || { key: null, count: 0 };
  const freshFrom = before.key === renderKey && !isAnew ? before.count : state.messages.length;
  const scroller = document.getElementById("chat-scroller");

  const { base } = chatPart;
  const html = state.messages.slice(base).map((m, i) => messageHtml(m, base + i));
  const rebuilt = patchMessageColumn(col, renderKey, html, pendingReplyHtml(), freshFrom - base);
  showPictures(col);
  showChatTokens();
  showRestorable();
  showPlans();
  showPlanFirst();
  // Kept messages still have their listeners from the render that created them.
  const unbound = (selector) =>
    [...col.querySelectorAll(selector)].filter((el) => !el._bound && (el._bound = true));

  // Screen readers: announce a newly arrived reply in the thread that is already open.
  const announceKey = `${state.activeThreadId || ""}`;
  const prev = renderMessages._prev || { key: null, count: 0 };
  const lastMsg = state.messages[state.messages.length - 1];
  if (
    prev.key === announceKey &&
    state.messages.length > prev.count &&
    lastMsg &&
    lastMsg.role !== "user"
  ) {
    const note = lastMsg.work?.by_mirk;
    const did = lastMsg.planning?.is === "proposed" ? "made a plan" : "replied";
    announce(note ? filesLineText(note) : `${lastMsg.model_name || "Assistant"} ${did}: ${String(lastMsg.content || "").slice(0, 200)}`);
  }
  renderMessages._prev = { key: announceKey, count: state.messages.length };

  unbound("[data-approve-inline]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!state.activeSessionId) return;
      const modeAttr = btn.getAttribute("data-approve-inline");
      btn.disabled = true;
      btn.textContent = "Approving…";
      try {
        const sRes = await api(`/api/v1/sessions/${encodeURIComponent(state.activeSessionId)}`);
        const sJson = sRes.ok ? await sRes.json() : {};
        const evRes = await api(`/api/v1/sessions/${encodeURIComponent(state.activeSessionId)}/events`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            type: "approve_action",
            approver: "User",
            origin: "desktop_studio",
            nonce: sJson.approval_nonce || null,
          }),
        });
        if (!evRes.ok) {
          const errJson = await evRes.json().catch(() => ({}));
          showToast(errJson.error || "Could not approve action.", true);
        } else {
          if (modeAttr === "auto") chooseAccess("auto");
          updateSessionPill("EXECUTING");
        }
      } catch (_) {
        showToast("Could not reach the Mirk service.", true);
      }
      await openThread(state.activeThreadId, { isReload: true });
      ensureSessionWatchdog();
    });
  });

  unbound("[data-reject-inline]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!state.activeSessionId) return;
      btn.disabled = true;
      try {
        const rejected = await api(`/api/v1/sessions/${encodeURIComponent(state.activeSessionId)}/events`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            type: "reject_action",
            reason: "Cancelled by user",
            origin: "desktop_studio",
          }),
        });
        if (!rejected.ok) showToast(await responseErrorText(rejected, "Could not cancel the request"), true);
      } catch (_) {
        showToast("Could not reach the Mirk service.", true);
      }
      await openThread(state.activeThreadId, { isReload: true });
      ensureSessionWatchdog();
    });
  });

  placeOpenWork(held);
  // A refresh in the background must not pull someone away from what they are reading.
  // One that was written here has no id yet; one from a terminal has.
  const ownNewMessage = state.messages.length > freshFrom && lastMsg?.role === "user" && !lastMsg.message_id;
  if (scroller && (rebuilt || chatEnd.isFollowed || ownNewMessage)) scrollChatToEnd(scroller);
  else if (place) goBackToPlace(place);
  markPreviewNames();
}

/* The chat stays at its end while it grows, until the reader moves away from there. The distance to
   the end does not tell which of the two it was; a scroll event does, since growing causes none. */
const chatEnd = { isFollowed: true, isHeld: false, top: 0 };

function watchChatEnd() {
  const scroller = document.getElementById("chat-scroller");
  scroller.addEventListener(
    "scroll",
    () => {
      const left = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight;
      // A chat that became shorter moves the view up as well, but to its very end.
      if (scroller.scrollTop < chatEnd.top && left > 2) chatEnd.isFollowed = false;
      else if (left < 24) chatEnd.isFollowed = true;
      chatEnd.top = scroller.scrollTop;
    },
    { passive: true }
  );
  // Whoever opens the thoughts of an answer wants to read them.
  scroller.addEventListener("click", (ev) => {
    if (ev.target.closest("summary")) chatEnd.isFollowed = false;
  });
  // The text stands still under a pressed mouse: a click finds its button, a selection its words.
  scroller.addEventListener("pointerdown", (ev) => {
    chatEnd.isHeld = ev.button === 0 && !ev.ctrlKey && ev.target !== scroller;
  });
  for (const type of ["pointerup", "pointercancel"]) window.addEventListener(type, () => (chatEnd.isHeld = false));
}

function goToChatEnd(scroller) {
  scroller.scrollTop = scroller.scrollHeight;
  chatEnd.top = scroller.scrollTop;
}

/* Messages outside the view are laid out only when they come near it, so their height is a
   guess at first: go to the end again once the last ones have their real size. */
function scrollChatToEnd(scroller) {
  chatEnd.isFollowed = true;
  goToChatEnd(scroller);
  let left = 8;
  const again = () => {
    // Someone who scrolls up meanwhile stays there.
    if (!chatEnd.isFollowed) return;
    goToChatEnd(scroller);
    if (--left > 0) requestAnimationFrame(again);
  };
  requestAnimationFrame(again);
}

/* Formatting a long chat costs far more than comparing it: keep what was formatted. */
const markdownCache = new Map();
function cachedMessageMarkdown(content) {
  const key = String(content || "");
  let html = markdownCache.get(key);
  if (html === undefined) {
    html = formatMarkdownLite(key);
    // Room for all of the open chat: with less, each one is thrown out just before it is needed again.
    const room = Math.max(600, state.messages.length + 100);
    while (markdownCache.size >= room) markdownCache.delete(markdownCache.keys().next().value);
    markdownCache.set(key, html);
  }
  return html;
}

function elementsFromHtml(html) {
  const tpl = document.createElement("template");
  tpl.innerHTML = html;
  return [...tpl.content.children];
}

/** Makes `old` equal to `next` and touches only what differs: a selection, the button under the mouse
    and the place in a wide table stay. */
function patchNode(old, next) {
  const kind = (node) => `${node.nodeName}.${node.classList?.[0] || ""}`;
  if (kind(old) !== kind(next)) {
    old.replaceWith(next);
    return;
  }
  if (old.nodeType === 3) {
    // Text that is added to keeps a selection in it, text that is replaced does not.
    if (next.data.startsWith(old.data)) old.appendData(next.data.slice(old.data.length));
    else old.data = next.data;
    return;
  }
  // The buttons of a code card belong to the person: "Copied" and Wrap stay.
  if (old.classList.contains("code-actions")) return;
  if (!old.classList.contains("code-card")) {
    for (const { name } of [...old.attributes]) if (!next.hasAttribute(name)) old.removeAttribute(name);
    for (const { name, value } of [...next.attributes]) if (old.getAttribute(name) !== value) old.setAttribute(name, value);
  }
  patchChildren(old, [...next.childNodes]);
}

function patchChildren(box, nodes, from = 0) {
  nodes.forEach((node, i) => {
    const old = box.childNodes[from + i];
    if (old) patchNode(old, node);
    else box.append(node);
  });
  while (box.childNodes.length > from + nodes.length) box.lastChild.remove();
}

/** Draws an answer that is still written. All but its last blocks are the same as the last time. */
function patchProse(box, blocks) {
  const had = box._blocks || [];
  let same = 0;
  while (same < blocks.length && blocks[same] === had[same]) same++;
  if (same === blocks.length && same === had.length) return;
  box._blocks = blocks;
  patchChildren(box, elementsFromHtml(blocks.slice(same).join("")), same);
}

/* Changes only the messages that differ from the last render of the same chat. Rebuilding all
   of them for every event made long chats stutter. Returns true when everything was rebuilt. */
function patchMessageColumn(col, key, html, tailHtml, freshFrom) {
  const old = renderMessages._dom;
  const canPatch =
    old && old.key === key && old.html.length > 0 && col.children.length >= old.html.length &&
    !col.querySelector(".empty-welcome");
  renderMessages._dom = { key, html };
  if (!canPatch) {
    col.innerHTML = html.join("") + tailHtml;
    for (let i = Math.max(0, freshFrom); i < html.length; i++) col.children[i]?.classList.add("is-new");
    return true;
  }
  const keep = Math.min(old.html.length, html.length);
  const written = document.getElementById("live-pending-prose");
  const { anchorNode, anchorOffset, focusNode, focusOffset } = document.getSelection?.() || {};
  while (col.children.length > keep) col.lastElementChild.remove();
  for (let i = 0; i < keep; i++) {
    // An approval card's buttons change while they are used: always start it afresh.
    if (old.html[i] === html[i] && !html[i].includes("data-approve-inline")) continue;
    const node = elementsFromHtml(html[i])[0];
    if (node) col.children[i].replaceWith(node);
  }
  const added = elementsFromHtml(html.slice(keep).join(""));
  added.forEach((node, i) => {
    if (keep + i >= freshFrom) node.classList.add("is-new");
  });
  if (written) keepWrittenAnswer(written, added.findLast((node) => node.matches(".msg-ai-wrap"))?.querySelector(".ai-prose"));
  col.append(...added, ...elementsFromHtml(tailHtml));
  // What was selected in the answer while it was written stays so.
  if (anchorNode !== focusNode || anchorOffset !== focusOffset) {
    const isThere = [anchorNode, focusNode].every((node) => added.some((el) => el.contains(node)));
    if (isThere) document.getSelection().setBaseAndExtent(anchorNode, anchorOffset, focusNode, focusOffset);
  }
  return false;
}

/** The finished answer goes on with the elements it was written with, so that what the person did in them (a
    selection, wrapped lines) is not lost. */
function keepWrittenAnswer(written, finished) {
  if (!finished) return;
  // Before the text the finished one has its thoughts.
  const from = finished.firstElementChild?.matches(".ai-thought-box") ? 1 : 0;
  // What was drawn for each block, without what happened to it since.
  const drawn = written._blocks || [];
  for (const [i, el] of [...written.children].entries()) {
    const same = finished.children[from + i];
    const [asDrawn] = drawn[i] === undefined ? [] : elementsFromHtml(drawn[i]);
    // A link can go to another address under the same words.
    if (!same || !(asDrawn || el).isEqualNode(same)) return;
    same.replaceWith(el);
  }
}

/* ---------- Live route preview (model + effort + multi-agent DAG + judge) ---------- */
let previewTimer = null;
function scheduleLivePreview() {
  if (previewTimer) clearTimeout(previewTimer);
  previewTimer = setTimeout(updateLivePreview, 320);
}

let livePreviewSeq = 0;
let livePreviewRequest = null;
async function updateLivePreview() {
  // The cloud agent routes for itself.
  if (cloudAgentOf(state.activeThread)) return;
  const input = document.getElementById("composer-input");
  const rawVal = input?.value.trim() || "";
  const prompt = rawVal || "Code analysis";
  const computer = openComputer();

  const body = {
    prompt,
    thread_id: state.activeThreadId || null,
    model_override: state.modelOverride === "auto" ? null : state.modelOverride,
    effort_override: state.effortOverride === "auto" ? null : state.effortOverride,
    arbiter_mode: state.arbiterMode,
    token_saver: state.tokenSaver,
    permission_mode: state.permissionMode || "auto_edit",
    plan_first: plansFirst(),
    // The page has the list already; it only changes with the providers.
    include_models: computer ? !state.modelsThere.get(computer)?.fresh : state.activeModels.length === 0,
  };

  const seq = ++livePreviewSeq;
  // The answer for older text is of no use any more.
  livePreviewRequest?.abort();
  livePreviewRequest = new AbortController();
  const { signal } = livePreviewRequest;
  // Skill suggestions come from the local catalog in milliseconds; they must not wait for the
  // routing preview, which waits for provider discovery on a cold start.
  if (rawVal) {
    // An address cannot hold a pasted log. What is wanted stands before or after it.
    const wanted = rawVal.length > 6000 ? `${rawVal.slice(0, 4000)} ${rawVal.slice(-2000)}`.toWellFormed() : rawVal;
    api(`/api/v1/devsly/skills?limit=4&q=${encodeURIComponent(wanted)}`, { signal }, { patient: true })
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (!d || seq !== livePreviewSeq) return;
        state.recommendedSkills = (d.skills || []).slice(0, 4);
        renderBackgroundSkillSuggestions();
      })
      .catch(() => {});
  } else {
    state.recommendedSkills = [];
    renderBackgroundSkillSuggestions();
  }
  try {
    const res = await api("/api/v1/route/preview", {
      signal,
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }, { onlyReads: true });
    if (!res.ok) {
      if (computer) noteModelsThere(computer, { problem: await responseErrorText(res, `${computer} did not answer`) });
      return;
    }
    const data = await res.json();
    if (computer && Array.isArray(data.active_models)) noteModelsThere(computer, { models: data.active_models, fresh: true });
    // A slower answer for older text must not overwrite the answer for what is typed now.
    if (seq !== livePreviewSeq) return;
    state.livePreviewRouting = data.routing;
    state.livePreviewIsPlaceholder = !rawVal;
    state.livePreviewDecomposition = rawVal ? data.decomposition || null : null;
    state.livePreviewTaskProfile = data.task_profile || null;
    state.livePreviewArbiterWillRun = Boolean(data.arbiter_will_run);
    state.canPlan = data.can_plan !== false;
    if (!computer && Array.isArray(data.active_models)) {
      state.activeModels = data.active_models;
    }

    state.plannedLookups = rawVal ? data.devsly_lookups || [] : [];

    renderComposerPills();
    renderBackgroundSkillSuggestions();
    renderMiniRail();
  } catch (_) {}
}

function renderComposerPills() {
  const r = state.livePreviewRouting;
  const decomp = state.livePreviewDecomposition;
  const modelPillBtn = document.getElementById("model-pill-btn");
  const modelIconEl = document.getElementById("model-pill-icon");
  const modelLabelEl = document.getElementById("model-pill-label");
  const effortLabelEl = document.getElementById("effort-pill-label");
  const arbiterPillBtn = document.getElementById("arbiter-pill-btn");
  const arbiterLabelEl = document.getElementById("arbiter-pill-label");
  const permPillBtn = document.getElementById("permissions-pill-btn");
  const permLabelEl = document.getElementById("permissions-pill-label");

  const catLabel = formatTaskCategory(state.livePreviewTaskProfile?.category);
  const models = activeModels();
  const computer = openComputer();

  if (computer && models.length === 0) {
    if (modelIconEl) modelIconEl.innerHTML = providerBrand("mirk").svg;
    if (modelLabelEl) modelLabelEl.textContent = "Auto";
    if (modelPillBtn) modelPillBtn.title = modelsThereNote(computer);
  } else if (models.length === 0) {
    if (modelIconEl) modelIconEl.innerHTML = providerBrand("mirk").svg;
    if (modelLabelEl) modelLabelEl.textContent = "Connect a provider";
    if (modelPillBtn) modelPillBtn.title = "Connect an AI provider to route tasks";
  } else if (state.modelOverride !== "auto") {
    const picked = models.find((m) => m.slug === state.modelOverride);
    const b = providerBrand(picked?.provider_id || picked?.company || "");
    if (modelIconEl) modelIconEl.innerHTML = b.svg;
    if (modelLabelEl) modelLabelEl.textContent = picked?.name || state.modelOverride;
    if (modelPillBtn) modelPillBtn.title = `Pinned model: ${picked?.name || state.modelOverride}`;
  } else if (decomp?.is_multi_agent && Array.isArray(decomp.steps) && decomp.steps.length >= 2) {
    if (modelIconEl) modelIconEl.innerHTML = providerBrand("mirk").svg;
    const chainShort = decomp.steps.map((s) => s.routing?.selected_model_name || "Agent").join(" → ");
    if (modelLabelEl) modelLabelEl.textContent = `Auto · ${decomp.steps.length} Agents`;
    if (modelPillBtn) {
      modelPillBtn.title = `Multi-Agent Relay (${chainShort}) — ${decomp.rationale || ""}`;
    }
  } else if (!r || state.livePreviewIsPlaceholder) {
    // Nothing typed yet: the model is chosen per message, so do not name one in advance.
    if (modelIconEl) modelIconEl.innerHTML = providerBrand("mirk").svg;
    if (modelLabelEl) modelLabelEl.textContent = "Auto";
    if (modelPillBtn) {
      modelPillBtn.title = `Mirk chooses among ${models.length} ${computer ? `models on ${computer}` : "connected models"}. A chat keeps its model until the work gets harder or a try fails. Start typing to see which one.`;
    }
  } else {
    const matched = models.find((m) => m.slug === r.selected_model_slug);
    const b = providerBrand(matched?.provider_id || r.selected_model_name);
    if (modelIconEl) modelIconEl.innerHTML = b.svg;
    if (modelLabelEl) modelLabelEl.textContent = `Auto · ${r.selected_model_name}`;
    if (modelPillBtn) {
      modelPillBtn.title = [catLabel ? `Detected task: ${catLabel}` : "", r.selection_reason || ""]
        .filter(Boolean)
        .join(" — ");
    }
  }

  if (effortLabelEl) {
    const effortPillBtn = document.getElementById("effort-pill-btn");
    const automaticModel = state.modelOverride === "auto";
    const modelSlug = automaticModel ? r?.selected_model_slug : state.modelOverride;
    const model = models.find((m) => m.slug === modelSlug);
    const providerDefault = model?.supports_effort === false;
    const unavailable = automaticModel
      ? models.length > 0 && models.every((m) => m.supports_effort === false)
      : providerDefault;
    if (state.effortOverride === "auto") {
      const level =
        providerDefault || state.livePreviewIsPlaceholder ? null : r?.selected_effort;
      effortLabelEl.textContent = level
        ? `Effort: ${level.charAt(0).toUpperCase() + level.slice(1)}`
        : "Effort: Auto";
      if (effortPillBtn) {
        effortPillBtn.title = providerDefault
          ? "Effort: Auto (model uses provider default reasoning budget)"
          : level
          ? `Effort: Auto (routed to ${level})`
          : "Effort: Auto";
      }
    } else {
      const level = state.effortOverride;
      effortLabelEl.textContent = `Effort: ${level.charAt(0).toUpperCase() + level.slice(1)}`;
      if (effortPillBtn) {
        effortPillBtn.title = unavailable
          ? `Effort: ${level} (selected model uses provider default)`
          : `Pinned effort: ${level}`;
      }
    }
    document.querySelectorAll("#effort-popover [data-effort]").forEach((button) => {
      button.disabled = unavailable && button.dataset.effort !== "auto";
      button.classList.toggle("is-selected", button.dataset.effort === state.effortOverride);
    });
  }

  if (arbiterLabelEl && arbiterPillBtn) {
    const arb = r?.recommended_arbiter || null;
    if (state.arbiterMode === "off") {
      arbiterLabelEl.textContent = "Judge: Off";
      arbiterPillBtn.classList.remove("is-armed");
      arbiterPillBtn.title = "No second model looks at the answers";
    } else if (!arb) {
      arbiterLabelEl.textContent =
        state.arbiterMode === "always" ? "Judge: Always" : "Judge: Auto";
      arbiterPillBtn.classList.remove("is-armed");
      // The Judge is always a model of this computer.
      const checks =
        state.arbiterMode === "always"
          ? "every answer"
          : "security work and changes that tests do not prove";
      arbiterPillBtn.title =
        state.activeModels.length <= 1
          ? `Connect a second model. It then checks ${checks}.`
          : r && !state.livePreviewIsPlaceholder
          ? "No other model can check this answer now. It has to be strong enough and not at its limit, and models of Antigravity do not judge."
          : `A second model that only reads checks ${checks}`;
    } else if (state.arbiterMode === "always") {
      arbiterLabelEl.textContent = `Judge · ${arb.name}`;
      arbiterPillBtn.classList.add("is-armed");
      arbiterPillBtn.title = `${arb.role_reason}. Reads every answer and changes nothing.`;
    } else if (state.livePreviewArbiterWillRun) {
      arbiterLabelEl.textContent = `Judge · ${arb.name}`;
      arbiterPillBtn.classList.add("is-armed");
      arbiterPillBtn.title = `${arb.role_reason}. Reads this answer, unless tests prove a small change.`;
    } else {
      arbiterLabelEl.textContent = "Judge: Auto";
      arbiterPillBtn.classList.remove("is-armed");
      arbiterPillBtn.title = `Judge: Auto (${arb.name}) — ${arb.role_reason}`;
    }
    document.querySelectorAll("#arbiter-popover [data-arbiter]").forEach((button) => {
      button.classList.toggle("is-selected", button.dataset.arbiter === state.arbiterMode);
    });
  }

  const saverPillBtn = document.getElementById("saver-pill-btn");
  if (saverPillBtn) {
    const [name, title] = {
      strong: ["Strong", "Cheaper models, short answers, fewer reviews, and long chats are summed up in time"],
      off: ["Off", "The tools work as they would without Mirk"],
    }[state.tokenSaver] || ["On", "Long chats are summed up in time, and nothing is sent twice"];
    document.getElementById("saver-pill-label").textContent = `Saver: ${name}`;
    saverPillBtn.title = title;
    document.querySelectorAll("#saver-popover [data-saver]").forEach((button) => {
      button.classList.toggle("is-selected", button.dataset.saver === state.tokenSaver);
    });
  }

  if (permPillBtn && permLabelEl) {
    const pm = state.permissionMode || "auto_edit";
    const [name, what] = accessOf(pm);
    permPillBtn.classList.toggle("is-perm-auto", pm === "auto_edit" || pm === "auto");
    permPillBtn.classList.toggle("is-perm-full", pm === "full_auto");
    permLabelEl.textContent = pm === "auto" ? "Access: Auto" : name;
    permPillBtn.title = `${name}: ${what}`;
    document.querySelectorAll("#permissions-popover [data-perm]").forEach((button) => {
      button.classList.toggle("is-selected", button.dataset.perm === pm);
    });
  }
  showPlanFirst();
  showPlans();
}

/** What the tools may do without a question: the name of each level, and what it means. */
const ACCESS = {
  auto_edit: ["Auto-Edit", "file changes in the project run without a question. The tools may still ask before they run a command."],
  auto: ["Auto", "Claude and Codex check each command themselves and stop risky ones. Other tools work as with Auto-Edit."],
  full_auto: ["Full Auto", "nothing is checked and nobody is asked, not even for commands that delete files. Only for a computer that may break."],
  ask: ["Ask First", "Mirk asks before anything is changed."],
};
const accessOf = (mode) => ACCESS[mode] || ACCESS.auto_edit;

function chooseAccess(mode) {
  state.permissionMode = mode;
  try {
    localStorage.setItem("mirk-permission-mode", mode);
  } catch (_) {}
  renderComposerPills();
}

function renderBackgroundSkillSuggestions() {
  const bar = document.getElementById("skill-suggest-bar");
  const chips = document.getElementById("skill-suggest-chips");
  if (!bar || !chips) return;
  // The cloud agent takes only the text of the message.
  if (cloudAgentOf(state.activeThread)) {
    bar.classList.remove("is-visible");
    return;
  }

  const suggested = (state.recommendedSkills || []).filter((s) => s && s.name);
  // A skill the user attached stays on screen (and goes with the message) even when the
  // suggestions change as they keep typing.
  const pinned = Array.from(state.attachedSkills)
    .filter((name) => !suggested.some((s) => s.name === name))
    .map((name) => state.attachedSkillMeta.get(name) || { name });
  const skills = [...pinned, ...suggested];
  const lookups = state.plannedLookups || [];
  if (skills.length === 0 && lookups.length === 0) {
    bar.classList.remove("is-visible");
    return;
  }

  bar.classList.add("is-visible");
  const title = document.getElementById("skill-suggest-title");
  if (title) {
    const n = state.attachedSkills.size;
    title.textContent = n
      ? `${n} skill${n === 1 ? "" : "s"} will go with this message · DevSly:`
      : "Skills for this from DevSly:";
  }
  const lookupChips = lookups
    .map(
      (l) => `<span class="devsly-lookup-chip" title="Mirk fetches this live from DevSly before the model answers">
        <span class="devsly-live-dot" aria-hidden="true"></span>${escapeHtml(DEVSLY_LOOKUP_LABELS[l.kind] || l.kind)} · ${escapeHtml(l.target)}
      </span>`,
    )
    .join("");
  // Mirk installs skills into the folders of this computer.
  const canInstall = !openComputer();
  const installButton = (s) =>
    installedRepoSet().has(s.name.toLowerCase())
      ? `<button type="button" class="skill-install-btn is-installed" data-install-skill="${escapeHtml(s.name)}"
          title="Installed. Click to see or update it" aria-label="${escapeHtml(`${s.name} is installed: details`)}">
          <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5"/></svg>
        </button>`
      : `<button type="button" class="skill-install-btn" data-install-skill="${escapeHtml(s.name)}"
          title="Install for Claude Code" aria-label="${escapeHtml(`Install ${s.name}`)}">
          <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4v12"/><path d="m6 11 6 6 6-6"/><path d="M5 20h14"/></svg>
        </button>`;
  const skillChips = skills
    .map((s) => {
      const attached = state.attachedSkills.has(s.name);
      const desc = s.description ? `${s.description}\n\n` : "";
      const why = s.matched?.length ? `Matches: ${s.matched.join(", ")}\n` : "";
      const title = `${s.name}\n${desc}${why}${attached ? "Click to detach" : "Click to attach to this message"}`;
      // The repository name says what it is; the owner is secondary.
      const slash = s.name.indexOf("/");
      const owner = slash > 0 ? s.name.slice(0, slash) : "";
      const repo = slash > 0 ? s.name.slice(slash + 1) : s.name;
      const href = s.devsly_url || `https://devsly.io/git/${s.name}`;
      return `<span class="skill-chip ${attached ? "is-attached" : ""}">
          <button type="button" class="skill-attach-btn ${attached ? "is-attached" : ""}"
            data-skill-name="${escapeHtml(s.name)}" title="${escapeHtml(title)}" aria-pressed="${attached}"
            aria-label="${escapeHtml(`${attached ? "Detach" : "Attach"} ${s.name}`)}">
            <span class="skill-mark" aria-hidden="true">${attached ? "✓" : "+"}</span>
            <span class="skill-repo">${escapeHtml(repo)}</span>${
        owner ? `<span class="skill-owner">${escapeHtml(owner)}</span>` : ""
      }${s.stars ? `<span class="skill-stars">★ ${escapeHtml(formatCompactCount(s.stars))}</span>` : ""}
          </button>
          ${canInstall ? installButton(s) : ""}
          <a class="skill-open" href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer"
            title="Open on DevSly" aria-label="Open ${escapeHtml(s.name)} on DevSly">↗</a>
        </span>`;
    })
    .join("");
  const restoreFocus = keepFocus(chips);
  chips.innerHTML = lookupChips + skillChips;
  restoreFocus();

  chips.querySelectorAll("[data-skill-name]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const name = btn.getAttribute("data-skill-name");
      if (state.attachedSkills.has(name)) {
        state.attachedSkills.delete(name);
        state.attachedSkillMeta.delete(name);
      } else {
        state.attachedSkills.add(name);
        const hit = skills.find((s) => s.name === name);
        if (hit) state.attachedSkillMeta.set(name, hit);
      }
      keepDraftSoon();
      renderBackgroundSkillSuggestions();
    });
  });
  chips.querySelectorAll("[data-install-skill]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const name = btn.getAttribute("data-install-skill");
      openSkillInstall(name, skills.find((s) => s.name === name) || { name });
    });
  });
  refreshInstalledSkills();
}

/* ---------- Skill install: preview, choose where, copy the SKILL.md folders ---------- */
const skillInstall = { repo: null, hit: null, data: null, picked: null, scope: "project", busy: false, seq: 0 };
const installedSkills = { key: null, project: [], user: [], loading: false };

function installedRepoSet() {
  return new Set(
    [...installedSkills.project, ...installedSkills.user]
      .map((i) => (i.repo || "").toLowerCase())
      .filter(Boolean)
  );
}

/** Which skills are installed for this chat's project and for all projects (once per chat). */
async function refreshInstalledSkills(force = false) {
  if (openComputer()) return;
  const key = state.activeThreadId || "";
  if (!force && (installedSkills.key === key || installedSkills.loading)) return;
  installedSkills.loading = true;
  try {
    const q = key ? `?thread_id=${encodeURIComponent(key)}` : "";
    const res = await api(`/api/v1/skills/installed${q}`, {}, { patient: true });
    if (res.ok) {
      const data = await res.json();
      installedSkills.project = data.project || [];
      installedSkills.user = data.user || [];
      const changed = installedSkills.key !== key || force;
      installedSkills.key = key;
      if (changed) renderBackgroundSkillSuggestions();
    }
  } catch (_) {
  } finally {
    installedSkills.loading = false;
  }
}

function skillInstallEls() {
  return {
    backdrop: document.getElementById("skill-install-backdrop"),
    title: document.getElementById("skill-install-title"),
    sub: document.getElementById("skill-install-sub"),
    body: document.getElementById("skill-install-body"),
    dest: document.getElementById("skill-install-dest"),
    go: document.getElementById("skill-install-go"),
  };
}

async function openSkillInstall(repo, hit) {
  const el = skillInstallEls();
  if (!el.backdrop) return;
  const seq = ++skillInstall.seq;
  skillInstall.repo = repo;
  skillInstall.hit = hit;
  skillInstall.data = null;
  skillInstall.busy = false;
  const slash = repo.indexOf("/");
  el.title.textContent = slash > 0 ? repo.slice(slash + 1) : repo;
  el.sub.textContent = [slash > 0 ? `by ${repo.slice(0, slash)}` : "", hit?.stars ? `★ ${formatCompactCount(hit.stars)}` : ""]
    .filter(Boolean)
    .join(" · ");
  el.body.innerHTML = `<div class="skill-install-loading"><span class="skill-spin" aria-hidden="true"></span>Reading ${escapeHtml(repo)} from GitHub…</div>`;
  el.dest.textContent = "";
  el.go.disabled = true;
  el.go.textContent = "Install";
  openModal(el.backdrop);
  let res;
  let data;
  try {
    res = await api("/api/v1/skills/inspect", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ repo, thread_id: state.activeThreadId || null }),
    }, { onlyReads: true });
    data = await res.json().catch(() => ({}));
  } catch (_) {
    if (seq === skillInstall.seq) {
      el.body.innerHTML = `<div class="skill-install-error">Could not reach Mirk.</div>`;
    }
    return;
  }
  if (seq !== skillInstall.seq) return;
  if (!res.ok) {
    el.body.innerHTML = `<div class="skill-install-error">${escapeHtml(data.error || "Could not read the repository.")}</div>`;
    return;
  }
  skillInstall.data = data;
  skillInstall.scope = data.project?.available ? "project" : "user";
  skillInstall.picked = preselectSkills(data.skills || [], hit);
  renderSkillInstall();
}

/**
 * In a repository of many skills, start with the ones that fit what the user asked for (the
 * words the suggestion matched on); all of them when none or every one fits.
 */
function preselectSkills(skills, hit) {
  const all = new Set(skills.map((s) => s.folder));
  const words = (hit?.matched || [])
    .map((w) => String(w).toLowerCase().replace(/s$/, ""))
    .filter((w) => w.length >= 3);
  if (skills.length <= 1 || words.length === 0) return all;
  const fitting = (textOf) =>
    new Set(skills.filter((s) => words.some((w) => textOf(s).includes(w))).map((s) => s.folder));
  const useful = (set) => set.size > 0 && set.size < all.size;
  // A word in the skill's own name ("e2e-playwright") says more than one in a long description,
  // where "test" or "page" turn up in almost every skill.
  const byName = fitting((s) => `${s.name} ${s.folder}`.toLowerCase());
  if (useful(byName)) return byName;
  const byText = fitting((s) => `${s.name} ${s.folder} ${s.description}`.toLowerCase());
  return useful(byText) ? byText : all;
}

function skillInstallChosen() {
  return Array.from(document.querySelectorAll("#skill-install-body [data-skill-folder]:checked")).map(
    (c) => c.getAttribute("data-skill-folder")
  );
}

function renderSkillInstall() {
  const el = skillInstallEls();
  const d = skillInstall.data;
  if (!d) return;
  const skills = d.skills || [];
  if (skills.length === 0) {
    el.body.innerHTML = `<div class="skill-install-error">This repository has no SKILL.md, so there is nothing to install. <a href="${escapeHtml(
      d.github_url
    )}" target="_blank" rel="noopener noreferrer">Open it on GitHub</a> to see how it is meant to be used.</div>`;
    el.go.disabled = true;
    return;
  }
  const where = skillInstall.scope === "project" ? d.project : d.user;
  const already = new Set(where?.installed || []);
  const picked = skillInstall.picked || new Set(skills.map((s) => s.folder));
  const facts = [
    d.license
      ? `<span class="skill-fact">${escapeHtml(d.license)}</span>`
      : `<span class="skill-fact is-warn" title="No LICENSE file: check the README before you use it">No license</span>`,
    `<span class="skill-fact">${skills.length} skill${skills.length === 1 ? "" : "s"}</span>`,
    `<a class="skill-fact is-link" href="${escapeHtml(d.github_url)}" target="_blank" rel="noopener noreferrer">GitHub ↗</a>`,
    skills.length > 1
      ? `<button type="button" class="skill-fact is-link skill-pick-all" data-skill-pick-all>${
          picked.size === skills.length ? "Select none" : "Select all"
        }</button>`
      : "",
  ].join("");
  const multi = skills.length > 1;
  // What fits the request first, the rest after it.
  const ordered = [...skills].sort((a, b) => Number(picked.has(b.folder)) - Number(picked.has(a.folder)));
  const rows = ordered
    .map(
      (s) => `
      <label class="skill-row ${multi ? "" : "is-single"}">
        ${
          multi
            ? `<input type="checkbox" data-skill-folder="${escapeHtml(s.folder)}" ${picked.has(s.folder) ? "checked" : ""} />`
            : `<input type="checkbox" data-skill-folder="${escapeHtml(s.folder)}" checked hidden />`
        }
        <span class="skill-row-text">
          <span class="skill-row-name">${escapeHtml(s.name)}${
        already.has(s.folder) ? '<span class="skill-row-tag">Installed</span>' : ""
      }${s.has_scripts ? '<span class="skill-row-tag is-warn">Scripts</span>' : ""}</span>
          ${s.description ? `<span class="skill-row-desc">${escapeHtml(s.description)}</span>` : ""}
          <span class="skill-row-path">.claude/skills/${escapeHtml(s.folder)} · ${s.files} file${s.files === 1 ? "" : "s"}</span>
        </span>
      </label>`
    )
    .join("");
  el.body.innerHTML = `
    <div class="skill-facts">${facts}</div>
    ${
      d.has_scripts
        ? `<div class="skill-install-note">Some of these skills include scripts. Mirk only copies the files; nothing runs now. Claude may run them later when it uses the skill, so open the SKILL.md on GitHub if you are unsure.</div>`
        : ""
    }
    <div class="skill-rows">${rows}</div>`;
  el.body.querySelectorAll("[data-skill-folder]").forEach((c) =>
    c.addEventListener("change", () => {
      skillInstall.picked = new Set(skillInstallChosen());
      const all = el.body.querySelector("[data-skill-pick-all]");
      if (all) all.textContent = skillInstall.picked.size === skills.length ? "Select none" : "Select all";
      syncSkillInstallFoot();
    })
  );
  el.body.querySelector("[data-skill-pick-all]")?.addEventListener("click", () => {
    const every = (skillInstall.picked?.size || 0) === skills.length;
    skillInstall.picked = new Set(every ? [] : skills.map((s) => s.folder));
    const restoreFocus = keepFocus(el.body);
    renderSkillInstall();
    restoreFocus();
  });

  document.querySelectorAll("[data-skill-scope]").forEach((b) => {
    const scope = b.getAttribute("data-skill-scope");
    const on = scope === skillInstall.scope;
    b.setAttribute("aria-checked", String(on));
    b.classList.toggle("is-on", on);
    if (scope === "project") {
      b.disabled = !d.project?.available;
      b.textContent = d.project?.available ? `This project · ${d.project.name}` : "This project";
      b.title = d.project?.available ? "" : "This chat has no project folder";
    }
  });
  syncSkillInstallFoot();
}

function syncSkillInstallFoot() {
  const el = skillInstallEls();
  const d = skillInstall.data;
  if (!d) return;
  const where = skillInstall.scope === "project" ? d.project : d.user;
  // The left-to-right mark keeps the path in reading order while long paths trim from the left.
  el.dest.textContent = where?.dir ? `\u200E${where.dir}` : "";
  el.dest.title = where?.dir || "";
  const chosen = skillInstallChosen();
  const already = new Set(where?.installed || []);
  const fresh = chosen.filter((f) => !already.has(f)).length;
  const allThere = chosen.length > 0 && fresh === 0;
  el.go.disabled = skillInstall.busy || chosen.length === 0;
  el.go.textContent = skillInstall.busy
    ? "Installing…"
    : allThere
    ? chosen.length > 1
      ? `Update ${chosen.length} skills`
      : "Update"
    : fresh > 1
    ? `Install ${fresh} skills`
    : "Install";
}

async function runSkillInstall() {
  const el = skillInstallEls();
  const d = skillInstall.data;
  if (!d || skillInstall.busy) return;
  const chosen = skillInstallChosen();
  if (chosen.length === 0) return;
  const where = skillInstall.scope === "project" ? d.project : d.user;
  const already = new Set(where?.installed || []);
  skillInstall.busy = true;
  syncSkillInstallFoot();
  try {
    const res = await api("/api/v1/skills/install", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        repo: d.repo,
        thread_id: state.activeThreadId || null,
        scope: skillInstall.scope,
        skills: chosen.length === (d.skills || []).length ? null : chosen,
        replace: chosen.every((f) => already.has(f)),
      }),
    }, { patient: true });
    const out = await res.json().catch(() => ({}));
    if (!res.ok) {
      showToast(out.error || "Could not install the skill.", true);
      return;
    }
    const results = out.results || [];
    const done = results.filter((r) => r.status === "installed" || r.status === "updated");
    const taken = results.filter((r) => r.status === "name_taken");
    const names = done.map((r) => r.name);
    const what = names.length === 1 ? names[0] : `${names.length} skills`;
    if (done.length) {
      const verb = done.every((r) => r.status === "updated") ? "Updated" : "Installed";
      showToast(
        `${verb} ${what} for ${out.scope_label}. It is attached to your next message.${
          taken.length ? ` Skipped ${taken.length}: a skill with that name already exists.` : ""
        }`
      );
    } else if (taken.length) {
      showToast(`Not installed: ${taken.map((r) => r.folder).join(", ")} already exists and was not added by Mirk.`, true);
    } else {
      showToast("Already installed. Nothing changed.");
    }
    // Using it is why it was installed: attach it to the message being written.
    if (done.length && !state.attachedSkills.has(d.repo)) {
      state.attachedSkills.add(d.repo);
      state.attachedSkillMeta.set(d.repo, skillInstall.hit || { name: d.repo });
      keepDraftSoon();
    }
    closeModal(el.backdrop);
    await refreshInstalledSkills(true);
    renderBackgroundSkillSuggestions();
  } catch (_) {
    showToast("Could not reach Mirk to install the skill.", true);
  } finally {
    skillInstall.busy = false;
    syncSkillInstallFoot();
  }
}

function initSkillInstall() {
  const el = skillInstallEls();
  if (!el.backdrop) return;
  document.getElementById("skill-install-close")?.addEventListener("click", () => closeModal(el.backdrop));
  el.backdrop.addEventListener("click", (ev) => {
    if (ev.target === el.backdrop) closeModal(el.backdrop);
  });
  el.go.addEventListener("click", runSkillInstall);
  document.querySelectorAll("[data-skill-scope]").forEach((b) =>
    b.addEventListener("click", () => {
      if (b.disabled) return;
      skillInstall.scope = b.getAttribute("data-skill-scope");
      renderSkillInstall();
    })
  );
}

const DEVSLY_LOOKUP_LABELS = {
  dns: "DNS",
  whois: "WHOIS",
  ip_info: "IP info",
  http_headers: "Headers",
};

function formatCompactCount(n) {
  const v = Number(n) || 0;
  if (v >= 1e6) return `${(v / 1e6).toFixed(v >= 1e7 ? 0 : 1)}M`;
  if (v >= 1e3) return `${(v / 1e3).toFixed(v >= 1e4 ? 0 : 1)}k`;
  return String(v);
}

async function loadDevslyStatus() {
  try {
    const res = await api("/api/v1/devsly/status", {}, { patient: true });
    if (!res.ok) return;
    renderDevslyCard(await res.json());
  } catch (_) {}
}

function renderDevslyCard(s) {
  state.devsly = s || null;
  const badge = document.getElementById("devsly-badge");
  const status = document.getElementById("devsly-status");
  const remove = document.getElementById("devsly-key-remove");
  const input = document.getElementById("devsly-key-input");
  const save = document.getElementById("devsly-key-save");
  const catalog = document.getElementById("devsly-catalog");
  if (!badge || !s) return;
  const fromEnv = s.key_source === "environment";
  badge.textContent = s.key_configured ? (fromEnv ? "From environment" : "Connected") : "Not set";
  badge.classList.toggle("is-on", Boolean(s.key_configured));
  if (status) {
    status.textContent = s.key_configured
      ? `Key ${s.key_prefix || ""} · saved on ${HERE_NAME}. WHOIS, DNS and IP questions in chat use live DevSly data.`
      : "Add your API key to answer WHOIS, DNS and IP questions from live data.";
  }
  if (remove) remove.hidden = !s.key_configured || fromEnv;
  if (input) {
    input.disabled = fromEnv || !s.enabled;
    input.placeholder = fromEnv
      ? "Set by MIRK_DEVSLY_API_KEY / DEVSLY_API_KEY"
      : s.key_configured
      ? "Paste a new key to replace it"
      : "Paste your DevSly API key (sk_…)";
  }
  if (save) save.disabled = fromEnv || !s.enabled;
  if (catalog) {
    const c = s.skills_catalog;
    catalog.textContent = c
      ? `Skill suggestions: ${Number(c.repositories).toLocaleString()} repositories from the DevSly catalog, refreshed daily. No key needed.`
      : s.enabled
      ? "Skill suggestions: loading the DevSly catalog…"
      : "Skill suggestions are off in this Mirk.";
  }
}

function isSessionWorking() {
  return (
    state.isSending ||
    // A tool that asks something is in the middle of its turn.
    approvalsOf(state.activeThreadId).length > 0 ||
    state.sessionState === "PLANNING" ||
    state.sessionState === "EXECUTING" ||
    state.sessionState === "VERIFYING"
  );
}

function syncWorkingChrome() {
  const busy = isSessionWorking();
  const busyOrGate = busy || state.sessionState === "WAITING_APPROVAL";
  followCopy();
  if (!busyOrGate && isStopping()) endStopping(state.activeThreadId || "");
  // All chats share this box, so it follows the one that is shown.
  document.getElementById("chat-approvals").inert = isStopping();
  const hasDraft =
    Boolean(document.getElementById("composer-input")?.value.trim()) || boxPictures.get(state.activeThreadId || "")?.length > 0;
  document.getElementById("ide-root")?.classList.toggle("is-working", busy);
  document.getElementById("header-stage-dot")?.classList.toggle("is-busy", busy);
  document.getElementById("rail-agent-pulse")?.classList.toggle("is-busy", busy);
  const stopBtn = document.getElementById("stop-turn-btn");
  if (stopBtn) {
    const stopping = isStopping();
    if (!busyOrGate && document.activeElement === stopBtn) {
      document.getElementById("composer-input")?.focus({ preventScroll: true });
    }
    stopBtn.style.display = busyOrGate ? "inline-flex" : "none";
    stopBtn.classList.toggle("is-stopping", stopping);
    stopBtn.setAttribute("aria-disabled", stopping ? "true" : "false");
    stopBtn.title = stopping ? "Stopping…" : "Stop current turn";
    stopBtn.setAttribute("aria-label", stopping ? "Stopping" : "Stop active turn");
  }
  const tool = busyOrGate ? toolThatListens() : "";
  const sendBtn = document.getElementById("send-message-btn");
  if (sendBtn) {
    sendBtn.style.display = busyOrGate && !hasDraft ? "none" : "inline-flex";
    sendBtn.classList.toggle("is-empty", !hasDraft);
    sendBtn.title = tool ? `Send to ${tool} while it works (Enter)` : busyOrGate ? "Send after this answer (Enter)" : "Send (Enter)";
  }
  const laterBtn = document.getElementById("send-later-btn");
  if (laterBtn) laterBtn.hidden = !tool || !hasDraft;
  // A summary made now would stand before the answer, and the tool would go on without it.
  const compactBtn = document.getElementById("compact-context-btn");
  if (compactBtn) {
    compactBtn.disabled = busy;
    compactBtn.title = busy
      ? "Wait for the answer first"
      : "The next replies continue from a summary (/compact)";
  }
  // This runs with every key: the sidebar only needs to know when the state changes.
  const mark = `${state.activeThreadId}:${busy}:${state.sessionState === "WAITING_APPROVAL"}`;
  if (syncWorkingChrome._mark !== mark) {
    syncWorkingChrome._mark = mark;
    paintAttention();
    paintChanges();
    showPlans();
    showPlanFirst();
  }
}

/* A stopped tool can need some seconds to end: the page says so from the first moment. */
const stoppingChats = new Map();
const isStopping = () => stoppingChats.has(state.activeThreadId || "");
const STOPPING_MS = 25000;

function beginStopping(threadId) {
  clearTimeout(stoppingChats.get(threadId));
  // Should the end never be reported, the daemon knows how things stand.
  const timer = setTimeout(() => {
    endStopping(threadId);
    if (threadId === state.activeThreadId) refreshActiveChat(state.activeSessionId);
  }, STOPPING_MS);
  stoppingChats.set(threadId, timer);
  paintStopping(threadId);
}

function endStopping(threadId) {
  if (!stoppingChats.has(threadId)) return;
  clearTimeout(stoppingChats.get(threadId));
  stoppingChats.delete(threadId);
  paintStopping(threadId);
}

function paintStopping(threadId) {
  if (threadId !== (state.activeThreadId || "")) return;
  syncWorkingChrome();
  // What was written stays until the finished message is loaded.
  if (isSessionWorking()) updateLivePendingDom();
}

const TOOL_NAMES = {
  claude_code: "Claude",
  openai_codex: "Codex",
  codex_cloud: "Codex",
  claude_remote: "Claude",
  antigravity: "Antigravity",
};

/** Where the running turn is at work, as far as the page knows. */
function sourceOfTurn() {
  const slug = state.modelOverride !== "auto" ? state.modelOverride : state.livePreviewRouting?.selected_model_slug;
  return (
    state.liveStageSource ||
    (cloudAgentOf(state.activeThread) ? state.activeThread.source_agent : null) ||
    activeModels().find((m) => m.slug === slug)?.provider_id
  );
}

/** The name of the tool that works here and can read a message in the middle of it, or "". */
function toolThatListens() {
  if (cloudAgentOf(state.activeThread)) return "";
  const source = providerKey(sourceOfTurn());
  return ["claude_code", "openai_codex"].includes(source) ? TOOL_NAMES[source] : "";
}

/** The name of the tool that is starting for this turn, "" once it has reported anything. */
function startingTool() {
  const detail = state.liveStageDetail || "";
  if (state.liveStreamDraft || (detail && !/^working with /i.test(detail))) return "";
  // An older tool says nothing until it is done: after a while it is working, not starting.
  if (!state.turnBeganAt || Date.now() - state.turnBeganAt > 45000) return "";
  return TOOL_NAMES[providerKey(sourceOfTurn())] || "";
}

/** What the running turn does right now, for the line under its answer. */
function currentStep(fallbackVerb) {
  if (isStopping()) return { verb: "Stopping…", target: "", dir: "" };
  if (approvalsOf(state.activeThreadId).length) return { verb: "Waiting for your answer", target: "", dir: "", waits: true };
  const tool = startingTool();
  if (tool) return { verb: `Starting ${tool}…`, target: "", dir: "" };
  return formatLiveStepStatus(state.liveStageDetail, fallbackVerb);
}

function splitPathParts(rawPath) {
  const norm = String(rawPath || "").trim().replace(/\\/g, "/").replace(/^\.\//, "");
  if (!norm || norm === ".") return { base: "workspace", dir: "" };
  const slash = norm.lastIndexOf("/");
  if (slash === -1) return { base: norm, dir: "" };
  return { base: norm.slice(slash + 1) || norm, dir: norm.slice(0, slash) };
}

function parseWorkspaceActionBadge(rawText) {
  let s = String(rawText || "").trim().replace(/^[•\-*]\s*/, "");
  const dotIdx = s.indexOf(" · ");
  if (dotIdx !== -1 && /\w+\(.*\)$/.test(s.slice(dotIdx + 3))) {
    s = s.slice(dotIdx + 3).trim();
  }
  const m = s.match(/^([a-z_]+)\(([\s\S]*)\)$/i);
  if (!m) return null;
  const fn = m[1].toLowerCase();
  const arg = m[2].trim();
  if (fn === "read_file") {
    const p = splitPathParts(arg);
    return { pastVerb: "Read", activeVerb: "Reading", target: p.base, dir: p.dir };
  }
  if (fn === "edit_file" || fn === "write_file" || fn === "create_file" || fn === "replace_in_file" || fn === "patch_file") {
    const p = splitPathParts(arg);
    return { pastVerb: "Saved", activeVerb: "Saving", target: p.base, dir: p.dir, failed: false };
  }
  if (fn === "edit_failed") {
    const p = splitPathParts(arg);
    return { pastVerb: "Edit failed", activeVerb: "Retrying edit", target: p.base, dir: p.dir, failed: true };
  }
  if (fn === "list_dir") {
    const p = splitPathParts(arg);
    return { pastVerb: "Explored", activeVerb: "Exploring", target: p.base, dir: p.dir, failed: false };
  }
  if (fn === "search_files") {
    return { pastVerb: "Searched", activeVerb: "Searching", target: arg || "workspace", dir: "", failed: false };
  }
  if (fn === "run_command") {
    return { pastVerb: "Ran", activeVerb: "Running", target: arg || "command", dir: "", failed: false };
  }
  if (fn === "plan_tasks" || fn === "set_tasks") {
    return { pastVerb: "Planned tasks", activeVerb: "Planning tasks", target: arg || "checklist", dir: "", failed: false };
  }
  if (fn === "update_task" || fn === "complete_task") {
    return { pastVerb: "Task step", activeVerb: "Updating task", target: arg || "completed", dir: "", failed: false };
  }
  if (fn === "delete_file" || fn === "remove_file") {
    const p = splitPathParts(arg);
    return { pastVerb: "Deleted", activeVerb: "Deleting", target: p.base, dir: p.dir, failed: false };
  }
  return { pastVerb: fn, activeVerb: fn, target: arg, dir: "", failed: false };
}

function formatLiveStepStatus(detailText, fallbackVerb = "Working") {
  const raw = String(detailText || "").trim();
  if (!raw) return { verb: fallbackVerb, target: "", dir: "" };
  if (raw.startsWith("Auto-Finish Pass ")) {
    const splitIdx = raw.indexOf(" · ");
    if (splitIdx !== -1) {
      return {
        verb: raw.slice(0, splitIdx),
        target: raw.slice(splitIdx + 3).replace(/^Continuing:\s*/i, ""),
        dir: "",
      };
    }
    return { verb: raw, target: "", dir: "" };
  }
  const parsed = parseWorkspaceActionBadge(raw);
  if (parsed) {
    return { verb: parsed.activeVerb, target: parsed.target, dir: parsed.dir };
  }
  if (/auto-granting workspace/i.test(raw)) return { verb: "Auto-granting file permission…", target: "", dir: "" };
  if (/verifying workspace/i.test(raw)) return { verb: "Verifying save on disk…", target: "", dir: "" };
  if (/thinking/i.test(raw)) return { verb: "Thinking…", target: "", dir: "" };
  if (/writing/i.test(raw)) return { verb: "Writing response…", target: "", dir: "" };
  if (/compacting|auto-compacted/i.test(raw)) return { verb: "Compacting context…", target: "", dir: "" };
  if (/working with/i.test(raw)) return { verb: "Thinking…", target: "", dir: "" };
  return { verb: raw, target: "", dir: "" };
}

/** Splits an answer into its thoughts and the rest. A <think> in the middle of a line or in code is
    something the answer talks about. */
function splitStreamDraftParts(draftStr) {
  const src = String(draftStr || "").replace(/\r\n?/g, "\n");
  if (!/<think>/i.test(src)) return { joinedThoughts: "", proseBody: src.replace(/^\n+/, "") };
  const lines = src.split("\n");
  const thoughts = [];
  const prose = [];
  for (let i = 0; i < lines.length; i++) {
    const fence = codeFence(lines[i]);
    const open = lines[i].match(/^\s*<think>/i);
    if (fence) {
      const end = codeEnd(lines, i, fence);
      while (i < end) prose.push(lines[i++]);
      if (i < lines.length) prose.push(lines[i]);
    } else if (open) {
      const thought = [];
      let rest = lines[i].slice(open[0].length);
      let end;
      while ((end = rest.search(/<\/think>/i)) < 0 && i + 1 < lines.length) {
        thought.push(rest);
        rest = lines[++i];
      }
      thought.push(end < 0 ? rest : rest.slice(0, end));
      if (thought.join("").trim()) thoughts.push(thought.join("\n").trim());
      // What follows the end in the same line can be the answer, or the next thought.
      if (end >= 0) lines[i--] = rest.slice(end + "</think>".length);
    } else prose.push(lines[i]);
  }
  return {
    joinedThoughts: thoughts.join("\n\n"),
    proseBody: prose.join("\n").replace(/^\n+/, ""),
  };
}

function buildPendingHeaderMeta() {
  const cloud = cloudAgentOf(state.activeThread);
  if (cloud) {
    return {
      chipLabel: cloudLabel(cloud),
      svg: providerBrand(cloud.brand).svg,
      step: currentStep("Thinking…"),
    };
  }
  const r = state.livePreviewRouting;
  if (state.liveStagePhase === "verifying" || state.liveStagePhase === "relaying" || state.liveStagePhase === "refining") {
    const activeName =
      state.liveStageModel ||
      (state.liveStagePhase === "verifying" ? r?.recommended_arbiter?.name || "Judge" : "Specialist");
    const prefix =
      state.liveStagePhase === "verifying"
        ? "Judge · "
        : state.liveStagePhase === "refining"
        ? "Correcting · "
        : "Relay · ";
    const jb = providerBrand(activeName);
    return {
      chipLabel: `${prefix}${activeName}`,
      svg: jb.svg,
      step: currentStep(`${prefix}${activeName}`),
    };
  }
  const slug = state.modelOverride !== "auto" ? state.modelOverride : r?.selected_model_slug;
  const model = activeModels().find((m) => m.slug === slug);
  const name = state.liveStageModel || model?.name || r?.selected_model_name || "Mirk";
  const b = providerBrand(model?.provider_id || name);
  return {
    chipLabel: name,
    svg: b.svg,
    step: currentStep("Thinking…"),
  };
}

function renderLiveStepBarHtml(step) {
  return `
    <div id="live-step-bar" class="live-step-bar${step.waits ? " is-waiting" : ""}">
      <span class="live-step-spinner" aria-hidden="true"></span>
      <span id="live-step-verb" class="live-step-verb">${escapeHtml(step.verb || "Working…")}</span>
      <span id="live-step-target" class="live-step-target" style="${step.target ? "" : "display:none;"}">${escapeHtml(step.target || "")}</span>
      <span id="live-step-dir" class="live-step-dir" style="${step.dir ? "" : "display:none;"}">${escapeHtml(step.dir || "")}</span>
    </div>`;
}

/** Steady, zero-flicker live turn card (no .is-new entrance animation replay). */
function pendingReplyHtml() {
  const last = state.messages[state.messages.length - 1];
  if (!isSessionWorking()) return "";
  if (!last && !state.isSending) return "";
  if (last && last.role !== "user" && !["PLANNING", "EXECUTING", "VERIFYING"].includes(state.sessionState) &&
      !approvalsOf(state.activeThreadId).length) {
    return "";
  }
  const meta = buildPendingHeaderMeta();
  const parts = splitStreamDraftParts(state.liveStreamDraft || "");
  const thoughtData = parts.joinedThoughts ? renderThoughtDetailsInner(parts.joinedThoughts) : null;
  const thoughtHtml = thoughtData
    ? `<details id="live-thought-box" class="ai-thought-box">
        <summary class="ai-thought-summary">
          <span class="ai-thought-chevron" aria-hidden="true">▸</span>
          <span>Thought process</span>
          <span id="live-thought-meta" class="ai-thought-meta">${escapeHtml(thoughtData.meta)}</span>
        </summary>
        <div id="live-thought-body" class="ai-thought-body">${thoughtData.bodyHtml}</div>
      </details>`
    : `<div id="live-thought-slot"></div>`;
  const proseHtml = parts.proseBody
    ? markdownBlocks(parts.proseBody).join("")
    : "";

  return `
    <div id="live-pending-turn" class="msg-ai-wrap msg-pending" aria-live="polite">
      <div class="ai-meta-row"><span id="live-pending-chip" class="ai-provider-chip">${meta.svg}<span>${escapeHtml(meta.chipLabel)}</span></span></div>
      ${thoughtHtml}
      <div id="live-pending-prose" class="ai-prose" style="${proseHtml ? "" : "display:none;"}">${proseHtml}</div>
      ${liveWorkHtml(meta.step)}
    </div>`;
}

/* Each piece of a streaming answer carries the whole answer so far and formats all of it again.
   Draw it a few times a second instead of once per piece, and less often the longer it takes. The
   first piece after a pause is drawn at once. */
const livePaint = { timer: null, cost: 0, at: -Infinity };
function scheduleLivePendingDom() {
  if (livePaint.timer) return;
  const pause = Math.min(700, Math.max(70, livePaint.cost * 6));
  livePaint.timer = setTimeout(() => {
    livePaint.timer = null;
    // A turn that is over by now stays as it is until the finished message is loaded.
    if (document.hidden || !isSessionWorking()) return;
    const started = performance.now();
    updateLivePendingDom();
    livePaint.at = performance.now();
    livePaint.cost = livePaint.at - started;
  }, Math.max(0, livePaint.at + pause - performance.now()));
}

document.addEventListener("visibilitychange", () => {
  if (!document.hidden && isSessionWorking()) updateLivePendingDom();
});

/** Updates the live pending turn card in-place without touching innerHTML of #chat-messages-column! */
function updateLivePendingDom() {
  const col = document.getElementById("chat-messages-column");
  if (!col) return;
  let wrap = document.getElementById("live-pending-turn");
  if (!isSessionWorking()) {
    if (wrap) wrap.remove();
    return;
  }
  const scroller = document.getElementById("chat-scroller");

  if (!wrap) {
    const html = pendingReplyHtml();
    if (!html) return;
    if (col.querySelector(".empty-welcome")) {
      renderMessages();
      return;
    }
    const tmp = document.createElement("div");
    tmp.innerHTML = html.trim();
    const node = tmp.firstElementChild;
    if (!node) return;
    col.appendChild(node);
    placeOpenWork();
    if (chatEnd.isFollowed && scroller) goToChatEnd(scroller);
    return;
  }

  const meta = buildPendingHeaderMeta();
  const chipEl = document.getElementById("live-pending-chip");
  const nextChipHtml = `${meta.svg}<span>${escapeHtml(meta.chipLabel)}</span>`;
  if (chipEl && chipEl._lastHtml !== nextChipHtml) {
    chipEl.innerHTML = nextChipHtml;
    chipEl._lastHtml = nextChipHtml;
  }

  // No draft: the next turn has begun, and the finished answer of this one is not loaded yet.
  const parts = state.liveStreamDraft === null ? null : splitStreamDraftParts(state.liveStreamDraft);
  if (parts?.joinedThoughts) {
    const thoughtData = renderThoughtDetailsInner(parts.joinedThoughts);
    let detailsEl = document.getElementById("live-thought-box");
    if (!detailsEl) {
      const slot = document.getElementById("live-thought-slot");
      const holder = document.createElement("div");
      holder.innerHTML = `<details id="live-thought-box" class="ai-thought-box">
        <summary class="ai-thought-summary">
          <span class="ai-thought-chevron" aria-hidden="true">▸</span>
          <span>Thought process</span>
          <span id="live-thought-meta" class="ai-thought-meta">${escapeHtml(thoughtData.meta)}</span>
        </summary>
        <div id="live-thought-body" class="ai-thought-body">${thoughtData.bodyHtml}</div>
      </details>`;
      detailsEl = holder.firstElementChild;
      if (slot && detailsEl) slot.replaceWith(detailsEl);
      else if (detailsEl) wrap.insertBefore(detailsEl, document.getElementById("live-pending-prose"));
    } else {
      const metaEl = document.getElementById("live-thought-meta");
      if (metaEl && metaEl.textContent !== thoughtData.meta) {
        metaEl.textContent = thoughtData.meta;
      }
      const bodyEl = document.getElementById("live-thought-body");
      if (bodyEl) patchProse(bodyEl, [thoughtData.bodyHtml]);
    }
  }

  const proseEl = document.getElementById("live-pending-prose");
  if (proseEl && parts) {
    if (parts.proseBody) {
      patchProse(proseEl, markdownBlocks(parts.proseBody));
      proseEl.style.display = "";
    } else {
      proseEl.style.display = "none";
    }
  }

  document.getElementById("live-step-bar")?.classList.toggle("is-waiting", Boolean(meta.step.waits));
  const verbEl = document.getElementById("live-step-verb");
  const targetEl = document.getElementById("live-step-target");
  const dirEl = document.getElementById("live-step-dir");
  if (verbEl && verbEl.textContent !== (meta.step.verb || "Working…")) {
    verbEl.textContent = meta.step.verb || "Working…";
  }
  if (targetEl) {
    if (meta.step.target) {
      if (targetEl.textContent !== meta.step.target) targetEl.textContent = meta.step.target;
      targetEl.style.display = "";
    } else {
      targetEl.style.display = "none";
    }
  }
  if (dirEl) {
    if (meta.step.dir) {
      if (dirEl.textContent !== meta.step.dir) dirEl.textContent = meta.step.dir;
      dirEl.style.display = "";
    } else {
      dirEl.style.display = "none";
    }
  }
  paintLiveWork();

  if (chatEnd.isFollowed && !chatEnd.isHeld && scroller) goToChatEnd(scroller);
}

/* ---------- The steps of an answer ---------- */
/** So many steps of an answer have a row (LISTED_STEPS in mirk-core), and so many rows are drawn in a frame. */
const LISTED_STEPS = 2000;
const STEPS_AT_ONCE = 200;
const STEP_KINDS = { command: "Run", read: "Read", edit: "Edit", delete: "Delete", search: "Search", web: "Web", helper: "Helper", tool: "Tool" };
const STEP_ENDS = { failed: "failed", refused: "not allowed", background: "in the background", unfinished: "not finished" };
const UNSEEN_STEPS = "This tool does not report its steps.";

/** The open lists by the task of their answer. `rows` are the drawn ones by their key: { html, el }, `opened` the
    steps whose output is shown, `late` the news that came while the list was asked for. */
const openWork = new Map();

/** "14 steps, 3 commands, 1 failed" */
function workNumbersHtml({ steps, commands, failed, unseen }) {
  return [
    `${unseen ? "At least " : ""}${plural(steps, "step")}`,
    commands ? plural(commands, "command") : "",
    failed ? `<span class="work-failed">${failed.toLocaleString("en-US")} failed</span>` : "",
  ].filter(Boolean).join(", ");
}

/** The line at a finished answer. Nothing, where Mirk knows of no work. */
function workLineHtml(work) {
  const { task, steps = 0, unseen, files = 0, sight } = work || {};
  if (!task) return "";
  // Some may be older than the answer: then their number would say too much.
  const changed = sight === "unsure" ? "Changed files" : `${sight === "partly" ? "At least " : ""}${plural(files, "file")} changed`;
  const parts = [
    steps ? `<button type="button" class="work-toggle" aria-expanded="false" data-work-toggle>${workNumbersHtml(work)}</button>` : "",
    !steps && unseen ? `<span class="work-note">${UNSEEN_STEPS}</span>` : "",
    files ? `<button type="button" class="work-files" data-changes-task="${escapeHtml(task)}">${changed}</button>` : "",
  ].join("");
  return parts && `<div class="work-line" data-work="${escapeHtml(task)}">${parts}</div>`;
}

const workSay = (text) => `<p class="work-say">${text}</p>`;

/** What stands in place of an output that is not there. */
function noOutputText({ kind, state: how }) {
  if (how === "running") return "The output comes when this step ends.";
  if (how === "background") return "It went on in the background. Mirk does not keep what it printed there.";
  if (how === "unfinished") return "Mirk did not see its end, so there is no output.";
  if (how === "refused") return "It was not allowed, so it did not run.";
  if (["read", "search", "web"].includes(kind)) return "Mirk does not keep what was read.";
  if (kind === "command") return "It printed nothing.";
  return ["tool", "helper"].includes(kind) ? "Mirk has no text of what it returned." : "";
}

function stepMoreHtml(step, detail, task) {
  if (detail.isLoading) return workSay("Loading…");
  if (detail.isLost) return workSay("This step could not be loaded. Close it and open it again.");
  const { title, output } = detail;
  const act = (what, name) => `<button type="button" class="code-act" data-work-copy="${what}">${ICON_COPY}<span>${name}</span></button>`;
  const without = output ? "" : noOutputText(step);
  const acts = [
    step.kind === "command" ? act("title", "Copy command") : "",
    output ? act("output", "Copy output") : "",
    // While the answer runs, nobody knows its files yet.
    task && step.path ? `<button type="button" class="code-act" data-changes-task="${escapeHtml(task)}" data-changes-path="${escapeHtml(step.path)}">Show the changes</button>` : "",
  ].join("");
  return [
    `<pre class="work-text" dir="auto">${escapeHtml(title)}</pre>`,
    output ? `<pre class="work-output" tabindex="0" role="region" aria-label="Output">${escapeHtml(output)}</pre>` : "",
    without && workSay(without),
    acts && `<div class="work-acts">${acts}</div>`,
  ].join("");
}

/** One row. Without white space between the tags, because `patchNode` counts texts too. */
function stepHtml(step, depth, detail, task) {
  const { seq, kind, title, state: how, exit_code: code, ms } = step;
  const isUnknown = kind === "command" && how === "done" && code === null;
  const ends = [STEP_ENDS[how], code ? `exit ${code}` : "", isUnknown ? "exit code not known" : "", ms >= 1000 ? roughTime(ms) : ""];
  const end = how === "running"
    ? '<span class="live-step-spinner" aria-hidden="true"></span><span class="sr-only">running</span>'
    : ends.filter(Boolean).join(" · ");
  return [
    `<div class="work-step${how === "failed" ? " is-failed" : ""}" data-step="${seq}" style="--depth:${depth}">`,
    `<button type="button" class="work-row" aria-expanded="${Boolean(detail)}" data-work-step>`,
    `<span class="work-kind">${depth ? '<span class="sr-only">By the helper: </span>' : ""}${STEP_KINDS[kind] || "Tool"}</span>`,
    `<bdi class="work-title">${escapeHtml(title)}</bdi><span class="work-end">${end}</span></button>`,
    detail ? `<div class="work-more">${stepMoreHtml(step, detail, task)}</div>` : "",
    "</div>",
  ].join("");
}

/** The rows of a list as [key, html]. The steps of a helper stand below its name. */
function workRows({ task, steps, total, opened, isLive }) {
  const all = [...steps.values()].sort((a, b) => a.seq - b.seq);
  const below = new Map([[0, []], ...all.map(({ seq }) => [seq, []])]);
  for (const step of all) (below.get(step.parent) || below.get(0)).push(step);
  // Whose step it was is only said where there was more than one.
  const isShared = new Set(all.map(({ who }) => who)).size > 1;
  const rows = [];
  let last = {};
  const add = (step, depth) => {
    if (isShared && step.who !== last.who) rows.push([`who-${step.seq}`, `<div class="work-who">${escapeHtml(step.who)}</div>`]);
    if (step.kind !== "unseen") rows.push([step.seq, stepHtml(step, Math.min(depth, 4), opened.get(step.seq), isLive ? "" : task)]);
    else if (last.kind !== "unseen" || last.who !== step.who) rows.push([step.seq, workSay(UNSEEN_STEPS)]);
    last = step;
    for (const inner of below.get(step.seq)) add(inner, depth + 1);
  };
  for (const step of below.get(0)) add(step, 0);
  const left = total - all.filter(({ kind }) => kind !== "unseen").length;
  if (steps.has(LISTED_STEPS) && left > 0) rows.push(["left", workSay(`${plural(left, "more step")} ${left === 1 ? "is" : "are"} not listed.`)]);
  return rows;
}

/** Draws the rows that differ from the last time, not too many in one frame. A row keeps its element, so its focus,
    its place and what is selected in it stay. */
function drawWork(list) {
  if (openWork.get(list.task) !== list) return;
  const { el, rows } = list;
  const wanted = list.say ? [["say", list.say]] : workRows(list);
  // Whoever is at the end of a running list stays there, but not while an open step is being read. Under a pressed
  // mouse it stands still until later, unless the mouse moved it.
  const isAtEnd = list.isLive && !list.opened.size && (list.heldAt === el.scrollTop || el.scrollHeight - el.scrollTop - el.clientHeight < 24);
  list.heldAt = isAtEnd && chatEnd.isHeld ? el.scrollTop : null;
  let left = STEPS_AT_ONCE;
  let at = el.firstElementChild;
  for (const [key, html] of wanted) {
    let row = rows.get(key);
    if (row?.html !== html) {
      if (!left--) break;
      const [next] = elementsFromHtml(html);
      if (row) patchNode(row.el, next);
      else rows.set(key, (row = { el: next }));
      row.html = html;
    }
    if (row.el === at) at = at.nextElementSibling;
    else el.insertBefore(row.el, at);
  }
  if (left < 0) {
    // `frame`: the next part is on its way.
    list.frame ||= requestAnimationFrame(() => {
      list.frame = 0;
      drawWork(list);
    });
  } else {
    const keys = new Set(wanted.map(([key]) => key));
    for (const [key, { el: old }] of rows) {
      if (keys.has(key)) continue;
      old.remove();
      rows.delete(key);
    }
  }
  if (isAtEnd && !chatEnd.isHeld) el.scrollTop = el.scrollHeight;
  if (list.isLive && chatEnd.isFollowed && !chatEnd.isHeld) goToChatEnd(document.getElementById("chat-scroller"));
  if (list.isNew && !list.say) {
    list.isNew = false;
    el.scrollIntoView({ block: "nearest" });
  }
}

const stepsAddress = (rest) => `/api/v1/threads/${encodeURIComponent(state.activeThreadId)}/steps${rest}`;

async function askForSteps(rest) {
  try {
    const res = await api(stepsAddress(rest), {}, { patient: true });
    return res.ok ? await res.json() : null;
  } catch (_) {
    return null;
  }
}

/** Takes news of steps into a list. An open one gets its output when it ends. */
function takeSteps(list, steps) {
  for (const step of steps) {
    const before = list.steps.get(step.seq);
    list.steps.set(step.seq, step);
    if (before && before.state !== step.state && list.opened.has(step.seq)) loadStep(list, step.seq);
  }
}

async function loadWork(list) {
  // What comes meanwhile is newer than the answer.
  const late = (list.late = []);
  const news = await askForSteps(`?task=${encodeURIComponent(list.task)}`);
  if (list.late !== late) return;
  list.late = null;
  if (news) {
    takeSteps(list, [...news.steps, ...late]);
    list.total = Math.max(list.total, news.count);
  }
  if (list.steps.size) list.say = "";
  else if (news) list.say = workSay("Mirk knows no steps of this answer.");
  else list.say = workSay('The steps could not be loaded. <button type="button" class="quiet-btn" data-work-again>Try again</button>');
  drawWork(list);
}

async function loadStep(list, seq) {
  const detail = { isLoading: true };
  list.opened.set(seq, detail);
  drawWork(list);
  const news = await askForSteps(`/${encodeURIComponent(list.task)}/${seq}`);
  if (list.opened.get(seq) !== detail) return;
  list.opened.set(seq, news || { isLost: true });
  drawWork(list);
}

function toggleWork(task) {
  const had = openWork.get(task);
  if (had) {
    openWork.delete(task);
    had.el.remove();
    placeOpenWork();
    return;
  }
  const [el] = elementsFromHtml('<div class="work-list" role="group" aria-label="Steps of this answer" aria-live="off"></div>');
  const isLive = task === state.liveWork?.task;
  const list = { task, el, isLive, isNew: true, steps: new Map(), total: 0, opened: new Map(), rows: new Map(), say: workSay("Loading…") };
  // Whatever moves to another place in the page loses how far it was scrolled.
  el.addEventListener("scroll", ({ target }) => (target._top = target.scrollTop), { capture: true, passive: true });
  openWork.set(task, list);
  drawWork(list);
  placeOpenWork();
  // A finished answer is opened to be read. The running one grows above its list, so the end is the place for both.
  if (!isLive) chatEnd.isFollowed = false;
  loadWork(list);
}

/** Puts the open lists to their answers, which may have been drawn anew. `held`: what had the focus. */
function placeOpenWork(held) {
  for (const line of document.querySelectorAll("#chat-scroller .work-line")) {
    const list = openWork.get(line.dataset.work);
    line.querySelector("[data-work-toggle]")?.setAttribute("aria-expanded", String(Boolean(list)));
    if (!list) continue;
    if (line.nextElementSibling !== list.el) {
      line.after(list.el);
      for (const one of [list.el, ...list.el.querySelectorAll("pre")]) if (one._top) one.scrollTop = one._top;
    }
    if (list.isLive && line.id !== "live-work") {
      // The answer is done, and the last states are in the database.
      list.isLive = false;
      loadWork(list);
    }
  }
  placeVersions();
  placeEdit();
  if (held?.isConnected && document.activeElement !== held) held.focus({ preventScroll: true });
}

/** What has the focus inside of an open list, or of a message that is edited. */
const heldInWork = () => (document.activeElement?.closest?.(".work-list, .msg-edit, .versions") ? document.activeElement : null);

/** The numbers of a running answer only grow: smaller ones were asked for before the last event. */
function noteLiveWork(work) {
  const had = state.liveWork;
  const isOlder = had?.task === work.task && had.steps + had.failed > work.steps + work.failed;
  if (!isOlder) state.liveWork = work;
}

/** Steps of the running answer of the open chat have begun, gone on or ended. */
function noteSteps({ task_id: task, steps, work }) {
  noteLiveWork(work);
  const list = openWork.get(task);
  if (list) {
    list.total = Math.max(list.total, work.steps);
    list.late?.push(...steps);
    takeSteps(list, steps);
    drawWork(list);
  }
  scheduleLivePendingDom();
}

function liveWorkHtml(step) {
  const { task = "", steps } = state.liveWork || {};
  return `<div id="live-work" class="work-line is-live" data-work="${escapeHtml(task)}">${renderLiveStepBarHtml(step)}
      <button type="button" id="live-work-toggle" class="work-toggle" aria-expanded="false" aria-live="off" data-work-toggle${steps ? "" : " hidden"}>${steps ? workNumbersHtml(state.liveWork) : ""}</button>
    </div>`;
}

function paintLiveWork() {
  const line = document.getElementById("live-work");
  if (!line) return;
  const toggle = document.getElementById("live-work-toggle");
  const { task = "", steps } = state.liveWork || {};
  const html = steps ? workNumbersHtml(state.liveWork) : "";
  if (toggle._lastHtml === html && line.dataset.work === task) return;
  line.dataset.work = task;
  toggle.hidden = !steps;
  toggle.innerHTML = toggle._lastHtml = html;
}

/** Clicks in the lines and the lists of steps, also of the earlier messages. */
async function onWorkClick(target) {
  const line = target.closest("[data-work-toggle]")?.closest(".work-line");
  if (line) return toggleWork(line.dataset.work);
  const el = target.closest(".work-list");
  const list = el && [...openWork.values()].find((one) => one.el === el);
  if (!list) return;
  if (target.closest("[data-work-again]")) return loadWork(list);
  const seq = Number(target.closest(".work-step")?.dataset.step);
  const copy = target.closest("[data-work-copy]");
  if (copy) return flashCopied(copy, await copyTextToClipboard(list.opened.get(seq)?.[copy.dataset.workCopy] || ""));
  if (!target.closest("[data-work-step]")) return;
  // Whoever opens a step wants to read it.
  list.heldAt = null;
  if (list.opened.delete(seq)) return drawWork(list);
  await loadStep(list, seq);
  const row = list.rows.get(seq)?.el;
  const output = row?.querySelector(".work-output");
  // Why it failed stands at the end.
  if (output && list.steps.get(seq)?.state === "failed") output.scrollTop = output.scrollHeight;
  row?.scrollIntoView({ block: "nearest" });
}

/** The waiting messages, below the running answer and its questions. */
function renderQueue() {
  const box = document.getElementById("chat-queue");
  const html = pendingQueueHtml();
  if (!box || box._lastHtml === html) return;
  box._lastHtml = html;
  box.innerHTML = html;
  showPictures(box);
}

function pendingQueueHtml() {
  if (!Array.isArray(state.pendingQueue) || state.pendingQueue.length === 0) return "";
  const asks = state.sessionState === "WAITING_APPROVAL" || approvalsOf(state.activeThreadId).length > 0;
  const tool = toolThatListens();
  const handed = state.pendingQueue.filter((q) => q.handed).length;
  const next = nextToRun();
  const held = isQueueHeld() ? state.pendingQueue.find((q) => q.held) : null;
  const works = isSessionWorking();
  const forPlan = planWaits() || (works && planGoesOn());
  return state.pendingQueue
    .map((q, i) => {
      const id = escapeHtml(q.queue_id || "");
      const button = (what, text, title) =>
        `<button type="button" class="msg-queued-btn" data-queue-${what}="${id}" title="${title}">${text}</button>`;
      // The tool that plans cannot take work, and the other way round.
      const isSameKind = Boolean(q.chat?.request?.plan_first) === planGoesOn();
      // Enter gave it to the tool already, unless one before it has to run on its own.
      const canGoNow = tool && works && isSameKind && (!q.chat?.request?.now || i > handed || q.held);
      const when = asks
        ? "Waits for your answer above"
        : q.held
          ? forPlan
            ? "Waits for your answer to the plan"
            : "Waits for you"
          : q === next
            ? "Runs after this answer"
            : "Runs after the one above";
      const isPlan = q.chat?.request?.plan_first ? " · Plan first" : "";
      const head = q.handed
        ? `<span><strong>With ${escapeHtml(tool || "the agent")}</strong> · Read after its present step</span>`
        : `<span><strong>Queued #${i + 1 - handed}</strong>${isPlan} · ${when}</span>
          <span class="msg-queued-actions">
            ${canGoNow ? button("send-now", "Send now", `${tool} reads it while it works`) : ""}
            ${q === held ? button("release", "Run now", "Run this message now") : ""}
            ${q === next && !handed ? button("run-now", "Stop and run", "Stop the running answer and run this message") : ""}
            ${button("edit", "Edit", "Take it out of the queue and back into the message box")}
            ${button("remove", "Remove", "Remove from queue")}
          </span>`;
      return `
      <div class="msg-queued-card${q.handed ? " is-handed" : ""}" role="status" aria-live="polite">
        <div class="msg-queued-head">${head}</div>
        <div class="msg-queued-text">${escapeHtml(q.prompt || "")}</div>
        ${picturesHtml(q.chat?.request?.pictures)}
      </div>`;
    })
    .join("");
}

/** The working tool gets a waiting message at once. */
async function sendWaitingNow(queueId) {
  const threadId = state.activeThreadId;
  const [turn, queue] = [toldOfTurn, toldOfQueue];
  const path = `/api/v1/threads/${encodeURIComponent(threadId)}/queue/${encodeURIComponent(queueId)}/now`;
  const res = await api(path, { method: "POST" }).catch(() => null);
  if (!res?.ok) {
    showToast(res ? await responseErrorText(res, "The message was not sent") : "Could not reach the Mirk service.", true);
    if (threadId === state.activeThreadId) refreshActiveChat(state.activeSessionId);
    return;
  }
  const { session } = await res.json();
  // An event since then knows more than this answer.
  if (threadId !== state.activeThreadId || turn !== toldOfTurn || queue !== toldOfQueue) return;
  state.pendingQueue = session?.pending_queue || [];
  renderQueue();
  renderTasksDrawer();
}

/** The chats whose held messages are on their way to run. */
const releasing = new Set();

/** "Run now": what waited for the person goes on. Nothing is stopped for it. */
async function runHeld() {
  const threadId = state.activeThreadId;
  if (!threadId || releasing.has(threadId)) return;
  releasing.add(threadId);
  const told = toldOfTurn;
  const body = JSON.stringify({ run_held: true });
  const headers = { "Content-Type": "application/json" };
  const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/cancel`, { method: "POST", headers, body }).catch(() => null);
  releasing.delete(threadId);
  if (!res?.ok) {
    showToast(res ? await responseErrorText(res, "The message did not run") : "Could not reach the Mirk service.", true);
    if (threadId === state.activeThreadId) refreshActiveChat(state.activeSessionId);
    return;
  }
  const data = await res.json();
  if (threadId !== state.activeThreadId) return;
  showChangedChat(data, told);
  ensureSessionWatchdog();
}

/** Whether a message that waited is gone from its chat: neither in the queue, nor at work, nor said. The
    answer that says so can be lost, and with it the text. */
async function isTakenOut(threadId, { queue_id: queueId, task_id: taskId }) {
  const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}`).catch(() => null);
  if (!res?.ok || !taskId) return false;
  const { messages = [], session } = await res.json();
  const queue = session?.pending_queue || [];
  return !queue.some((q) => q.queue_id === queueId) && !hasTask(taskId, messages, queue, session?.active_task?.task_id);
}

/** The waiting messages that are on their way into the box. */
const inEdit = new Set();

/** Puts a waiting message back into the message box, below what is written there. */
async function editQueued(queueId) {
  const threadId = state.activeThreadId;
  const waiting = state.pendingQueue.find((q) => q.queue_id === queueId);
  // The queue is drawn again meanwhile, and its new button can be clicked too.
  if (!waiting || inEdit.has(queueId)) return;
  inEdit.add(queueId);
  const isOut = (await cancelActiveTurn({ queueId })) || (await isTakenOut(threadId, waiting));
  inEdit.delete(queueId);
  if (!isOut) return;
  const { prompt } = waiting;
  const { attached_skills, pictures, plan_first: planFirst } = waiting.chat?.request || {};
  const kept = (pictures || []).map((name) => ({ key: name, name, in: threadId }));
  giveBack(threadId, { prompt, skills: attached_skills || [], pictures: kept, planFirst }, { isBelow: true });
  if (state.activeThreadId === threadId) document.getElementById("composer-input")?.focus();
}

/** Chat id -> the message that began its turn here and has no answer yet: `id`, and `gives` ends its request.
    `stop` is there once the person stopped it, and tells in the end "arrived", "refused", or nothing. */
const unanswered = new Map();
/** Chat id -> ends when the last message to it has its answer. The next one waits for that, but not for long:
    it could arrive first, and then Stop would be about the wrong one. */
const lastSent = new Map();
const IN_ORDER_MS = 5000;
/** All that have no answer yet, in the order in which they were sent: { threadId, message, waits }. Those that
    wait for the one before them were not sent yet. */
const underWay = new Set();
let messagesSent = 0;

/** The page closes: a message without an answer is there again the next time, if it did not arrive. */
function keepUnsent() {
  for (const one of [...underWay]) {
    giveBack(one.threadId, one.message, { mayHaveArrived: Boolean(one.message.to) });
    if (one.waits) underWay.delete(one);
  }
  keepDraft();
}

/** The Stop that got no answer: { threadId, id }. The next click is the same Stop, because a new one could
    end the next message of the queue. */
let lostStop = null;

/** Stops the turn, or changes only the queue. With `queueId` it returns whether that message was still
    waiting. */
async function cancelActiveTurn(opts = {}) {
  const threadId = state.activeThreadId;
  const queueEdit = opts.queueId || opts.queueOnly;
  if (!queueEdit) {
    if (isStopping()) return;
    // The chat of a first message is still being made: the message then stays in the box.
    if (!threadId && !state.inFlight.get("")) return;
    beginStopping(threadId || "");
    announce("Stopping.");
  }
  if (!threadId) return;
  const queued = state.pendingQueue.length;
  const { messages: here } = state;
  const have = marksOf(here);
  const told = toldOfTurn;
  // The page sends this message no more, and the service takes it no more.
  const message = queueEdit ? null : unanswered.get(threadId);
  // A message that was sent since is another reason to stop.
  const isAgain = !queueEdit && !message && lostStop?.threadId === threadId;
  const id = isAgain ? lostStop.id : newRequestId();
  let tellMessage = () => {};
  if (message) {
    message.stop = new Promise((done) => (tellMessage = done));
    message.gives.abort();
  }
  // A Stop that arrives after the page has given it up would end what was begun since.
  const ends = new AbortController();
  const timer = queueEdit ? 0 : setTimeout(() => ends.abort(new Error("No answer")), STOPPING_MS);
  try {
    const res = await api(
      `/api/v1/threads/${encodeURIComponent(threadId)}/cancel`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          clear_queue: !!opts.clearQueue,
          queue_only: !!opts.queueOnly,
          queue_id: opts.queueId || null,
          ...(have && { have }),
          ...(message && { message_request: message.id }),
        }),
        signal: ends.signal,
      },
      { id }
    );
    if (!queueEdit) lostStop = null;
    if (res.ok) {
      const answer = await res.json();
      // A change of the queue brings no messages. Others may have come since the click.
      const data = withKnownMessages(answer, answer.messages ? here : state.messages);
      const { pending_queue: queue, active_task: task } = data.session || {};
      const wasRefused = Boolean(message) && !hasTask(`t-${message.id}`, data.messages || [], queue, task?.task_id);
      tellMessage(wasRefused ? "refused" : "arrived");
      const working = ["PLANNING", "EXECUTING", "VERIFYING"].includes(data.session?.state);
      const nextRuns = working && queued > (data.session?.pending_queue || []).length;
      if (!queueEdit && nextRuns) endStopping(threadId);
      if (state.activeThreadId !== threadId) return data.removed;
      if (told === toldOfTurn && !queueEdit && (!working || nextRuns)) state.liveStreamDraft = null;
      showChangedChat(data, told);
      ensureSessionWatchdog();
      if (opts.queueOnly) showToast("Queue cleared.");
      if (opts.queueId && !data.removed) showToast("This message is no longer waiting.");
      if (!queueEdit && nextRuns) showToast("Running next queued message…");
      else if (!queueEdit && !working && !wasRefused) {
        showToast(
          data.thread?.source_agent === "codex_cloud"
            ? "Stopped here. The task may still run in the cloud."
            : isRemoteCopy(data.thread)
              ? "Stopped waiting. The session itself goes on."
              : opts.clearQueue
                ? "Stopped turn and cleared queue."
                : "Turn stopped."
        );
      }
      return data.removed;
    } else {
      if (!queueEdit) endStopping(threadId);
      showToast(await responseErrorText(res, "Could not stop the turn"), true);
    }
  } catch (_) {
    if (!queueEdit) {
      endStopping(threadId);
      lostStop = { threadId, id };
      if (threadId === state.activeThreadId) refreshActiveChat(state.activeSessionId);
    }
    showToast("Could not reach the Mirk service.", true);
  } finally {
    clearTimeout(timer);
    tellMessage();
  }
}

/** Says what `/compact`, or its button, did. */
function tellCompacted({ status, saved_pct: percent }) {
  if (status === "already_compact") {
    showToast("Conversation context is already compact.");
    return;
  }
  const saved = Math.round(Number(percent) || 0);
  showToast(saved > 0 ? `Context compacted · about ${saved}% shorter` : "Context compacted.");
}

async function compactActiveThread() {
  const threadId = state.activeThreadId;
  if (!threadId) {
    showToast("Open a conversation with messages to compact.");
    return;
  }
  const btn = document.getElementById("compact-context-btn");
  if (btn) btn.disabled = true;
  const told = toldOfTurn;
  try {
    const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/compact`, { method: "POST" });
    if (res.ok) {
      const data = await res.json();
      // Another chat may be open by now.
      if (state.activeThreadId === threadId) showChangedChat(data, told);
      tellCompacted(data);
    } else {
      showToast(await responseErrorText(res, "Could not compact the conversation"), true);
    }
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
  } finally {
    // A message may have been sent in the meantime.
    syncWorkingChrome();
  }
}

/* ---------- The text of each chat that is not sent yet ---------- */
const DRAFTS_KEY = "mirk-drafts";
/** What is kept over a restart. The browser has little room for it, so the oldest ones go first. */
const DRAFTS_KEPT = { count: 50, chars: 500000 };

function readDrafts(text) {
  try {
    return new Map(JSON.parse(text) || []);
  } catch (_) {
    return new Map();
  }
}

function storedDrafts() {
  try {
    return readDrafts(localStorage.getItem(DRAFTS_KEY));
  } catch (_) {
    return new Map();
  }
}

/** Chat id, "" while there is no chat -> { prompt, skills, skillMeta }, and with `unsent` the messages in it
    that Mirk may have got although no answer came: [{ prompt, id, to, isHandOver }]. */
const drafts = storedDrafts();

/** Those of a draft. An older version kept something else there. */
const unsentOf = (draft) => (Array.isArray(draft?.unsent) ? draft.unsent : []);
const withUnsent = (unsent) => (unsent.length ? { unsent } : {});

/** What the message box held when it was last filled or kept. */
let boxAsKept = "";
const boxNow = () =>
  JSON.stringify([document.getElementById("composer-input")?.value || "", [...state.attachedSkills], state.planFirst]);

/** What was chosen for a message goes where its text goes. */
const withPlanFirst = (planFirst) => (typeof planFirst === "boolean" ? { planFirst } : {});

/** Another window changed the drafts. The box follows, unless something is being written in it here. */
function followDrafts(before, after) {
  const was = readDrafts(before);
  const is = readDrafts(after);
  const open = state.activeThreadId || "";
  const room = [...is.values()].reduce((left, { prompt }) => left - prompt.length, DRAFTS_KEPT.chars);
  new Set([...was.keys(), ...is.keys()]).forEach((id) => {
    if (JSON.stringify(was.get(id)) === JSON.stringify(is.get(id))) return;
    if (is.has(id)) drafts.set(id, is.get(id));
    // Old ones go when there is no room for them: that says nothing about the text.
    else if (is.size >= DRAFTS_KEPT.count || was.get(id).prompt.length > room) return;
    else drafts.delete(id);
    if (id !== open || boxNow() !== boxAsKept) return;
    fillComposer(drafts.get(id));
    syncWorkingChrome();
    renderBackgroundSkillSuggestions();
  });
}

/** Writes one of them down. Another window may have written others since. */
function storeDraft(threadId) {
  const all = storedDrafts();
  all.delete(threadId);
  if (drafts.has(threadId)) all.set(threadId, drafts.get(threadId));
  let room = DRAFTS_KEPT.chars;
  const kept = [...all].slice(-DRAFTS_KEPT.count).reverse().filter(([, { prompt }]) => {
    const fits = prompt.length <= room;
    if (fits) room -= prompt.length;
    return fits;
  });
  try {
    localStorage.setItem(DRAFTS_KEY, JSON.stringify(kept.reverse()));
  } catch (_) {}
}

/** Remembers what the message box holds as the draft of this chat. A box that nobody changed says
    nothing: another window may have sent the text or written more. */
function keepDraft(threadId = state.activeThreadId || "") {
  if (boxNow() === boxAsKept) return;
  boxAsKept = boxNow();
  const prompt = document.getElementById("composer-input")?.value || "";
  const unsent = unsentOf(drafts.get(threadId)).filter((one) => prompt.includes(one.prompt));
  drafts.delete(threadId);
  if (prompt.trim() || state.attachedSkills.size || typeof state.planFirst === "boolean") {
    drafts.set(threadId, {
      prompt,
      skills: [...state.attachedSkills],
      skillMeta: [...state.attachedSkillMeta],
      ...withPlanFirst(state.planFirst),
      ...withUnsent(unsent),
    });
  }
  storeDraft(threadId);
}

let draftTimer = null;
function keepDraftSoon() {
  clearTimeout(draftTimer);
  draftTimer = setTimeout(keepDraft, 400);
}

/** Puts a draft into the message box; without one the box is empty. */
function fillComposer(draft) {
  const input = document.getElementById("composer-input");
  if (input) input.value = draft?.prompt || "";
  closeFileMenu();
  Object.assign(fileMenu, { ...NO_NAME, done: -1, taken: null });
  state.attachedSkills = new Set(draft?.skills);
  state.attachedSkillMeta = new Map(draft?.skillMeta);
  state.planFirst = draft?.planFirst;
  boxAsKept = boxNow();
  showPlanFirst();
  drawBoxPictures();
  // This is no text that somebody writes for the chat that is about to open.
  if (leaving) Object.assign(leaving, { prompt: input?.value || "", planFirst: state.planFirst });
  growComposer();
}

/** One draft of two, in this order. */
function joinedDraft(first, second) {
  const [one = "", two = ""] = [first, second].map((draft) => draft?.prompt?.trim());
  return {
    // The same message can come back twice.
    prompt: `${two}\n\n`.startsWith(`${one}\n\n`) ? two : [one, two].filter(Boolean).join("\n\n"),
    skills: [...new Set([...(first?.skills || []), ...(second?.skills || [])])],
    skillMeta: [...new Map([...(first?.skillMeta || []), ...(second?.skillMeta || [])])],
    // Nobody finds work begun for what was to be planned.
    ...withPlanFirst([first, second].some((one) => one?.planFirst && one.prompt?.trim()) || (first?.planFirst ?? second?.planFirst)),
    ...withUnsent([...unsentOf(first), ...unsentOf(second)]),
  };
}

/** Chat id -> the messages that came back into its box last, in the order in which they were sent. */
const cameBack = new Map();

/** The text of the box with a message that came back: below those that were sent before it and came back too,
    and above what was written since. */
function textWithReturned(threadId, { at, prompt }, written = "") {
  const text = written.trim();
  const known = cameBack.get(threadId) || [];
  const top = known.map((one) => one.prompt).join("\n\n");
  const isThere = top && `${text}\n\n`.startsWith(`${top}\n\n`);
  const others = isThere ? known.filter((one) => one.at !== at) : [];
  const back = [...others, { at, prompt: prompt.trim() }].sort((a, b) => a.at - b.at);
  cameBack.set(threadId, back);
  const rest = isThere ? text.slice(top.length).trim() : text;
  return joinedDraft({ prompt: back.map((one) => one.prompt).join("\n\n") }, { prompt: rest }).prompt;
}

/** Puts a message that was not sent before what is written in its chat by now, or below it. One from a
    button comes only into an empty box. `mayHaveArrived`: the next look at the chat tells whether it is
    there. */
function giveBack(threadId, message, { mayHaveArrived = false, isBelow = false } = {}) {
  if (message.comments) return giveCommentsBack(threadId, message, mayHaveArrived);
  // Its button is still there.
  if (message.startsPlan) return;
  const isOpen = threadId === (state.activeThreadId || "");
  // What is written for the chat that is about to open does not become a part of this one.
  const next = isOpen && leaving?.from === threadId ? leaving : null;
  const ahead = next ? takeWrittenSince(threadId) : "";
  const goOn = () => {
    if (!next) return;
    leaving = next;
    const input = document.getElementById("composer-input");
    if (!input) return;
    next.prompt = ahead && input.value.trim() ? `${input.value.trimEnd()}\n\n` : input.value;
    input.value = next.prompt + ahead;
  };
  if (isOpen) keepDraft(threadId);
  const pictures = message.pictures || [];
  if (mayHaveArrived) pictures.forEach((one) => (one.of = message.id));
  putBoxPictures(threadId, pictures);
  let written = drafts.get(threadId);
  if (message.isFromButton && written?.prompt.trim()) return goOn();
  // So it was shown, without a click on the switch.
  if (isOpen && written?.prompt.trim() && plansFirst()) written = { ...written, planFirst: true };
  const { prompt, id, to, isHandOver } = message;
  const back = { ...message, unsent: mayHaveArrived ? [{ prompt, id, to, isHandOver }] : [] };
  const whole = isBelow ? joinedDraft(written, back) : joinedDraft(back, written);
  if (message.at) whole.prompt = textWithReturned(threadId, message, written?.prompt);
  drafts.set(threadId, whole);
  storeDraft(threadId);
  if (!isOpen) return;
  fillComposer(drafts.get(threadId));
  goOn();
  document.getElementById("composer-input")?.dispatchEvent(new Event("input", { bubbles: true }));
}

/** A text without one of the parts that `joinedDraft` made it of. */
function withoutPart(text, part) {
  const whole = `\n\n${text.trim()}\n\n`;
  return whole.includes(`\n\n${part}\n\n`) ? whole.replace(`\n\n${part}\n\n`, () => "\n\n").trim() : text;
}

/** The chat was loaded: a message that is in it need not be sent again. */
function noteArrival(threadId, { messages = [], session }, isOpen) {
  noteCommentsArrival(threadId, { messages, session });
  if (!drafts.get(threadId)?.unsent) return;
  if (isOpen) keepDraft(threadId);
  const { unsent, ...rest } = drafts.get(threadId) || {};
  const isThere = ({ id }) => messageArrived(id, messages, session?.pending_queue, session?.active_task?.task_id);
  const missing = unsentOf({ unsent }).filter((one) => !isThere(one));
  if (missing.length === unsentOf({ unsent }).length) return;
  // The same text can have been sent twice, and is in the box once.
  const arrived = unsent.filter((one) => isThere(one) && missing.every(({ prompt }) => prompt !== one.prompt));
  const prompt = arrived.reduce((text, one) => withoutPart(text, one.prompt), rest.prompt);
  const left = (boxPictures.get(threadId) || []).filter(({ of }) => arrived.every(({ id }) => id !== of));
  setBoxPictures(threadId, left);
  if (prompt) drafts.set(threadId, { ...rest, prompt, ...withUnsent(missing) });
  else drafts.delete(threadId);
  storeDraft(threadId);
  if (isOpen) fillComposer(drafts.get(threadId));
}

/** The chat `from` turned out to be `to`: what was written for it goes along. */
function moveDraft(from, to) {
  const open = state.activeThreadId || "";
  if (open === from || open === to) keepDraft(open);
  if (from === to) return;
  movePictures(from, to);
  moveComments(from, to);
  const moved = drafts.get(from);
  if (!moved) return;
  drafts.set(to, drafts.has(to) ? joinedDraft(moved, drafts.get(to)) : moved);
  storeDraft(to);
  dropDraft(from);
  if (open === to) fillComposer(drafts.get(to));
}

/** Chats with a draft that are in no list, and were asked about. */
const unlistedDrafts = new Set();

/** A chat that is not open can turn out to be a copy too. It has no row any more, so its text would be
    out of reach. */
async function moveDraftsOfCopies() {
  const listed = new Set(state.threads.map((t) => t.thread_id));
  for (const id of new Set([...drafts.keys(), ...boxPictures.keys(), ...comments.keys()])) {
    if (listed.has(id)) unlistedDrafts.delete(id);
    if (!id || listed.has(id) || unlistedDrafts.has(id) || id === state.activeThreadId) continue;
    unlistedDrafts.add(id);
    try {
      const res = await api(`/api/v1/threads/${encodeURIComponent(id)}?last=1`);
      const { thread } = await res.json();
      if (thread?.part === "same" && thread.main_id) moveDraft(id, thread.main_id);
    } catch (_) {
      unlistedDrafts.delete(id);
    }
  }
}

/** While another chat opens: the one that the person leaves, its text in the box and its switch for a plan,
    and the `opening`. */
let leaving = null;

/** What is written while another chat opens belongs to that one. */
function whileLeaving(opening) {
  const from = state.activeThreadId || "";
  // With a second click the person still leaves the same chat.
  const isAgain = leaving?.from === from;
  const prompt = isAgain ? leaving.prompt : document.getElementById("composer-input")?.value || "";
  const left = { from, prompt, planFirst: isAgain ? leaving.planFirst : state.planFirst };
  leaving = left;
  left.opening = opening.finally(() => {
    if (leaving === left) leaving = null;
  });
  return left.opening;
}

/** Takes out of the box what was written since the person left the chat. */
function takeWrittenSince(from) {
  const input = document.getElementById("composer-input");
  const { prompt } = leaving?.from === from ? leaving : {};
  leaving = null;
  if (!input || prompt === undefined || !input.value.startsWith(prompt)) return "";
  const written = input.value.slice(prompt.length);
  if (written) input.value = prompt;
  return written;
}

/** All chats share one message box, so another chat brings its own text. A new chat takes along what
    was written before there was any chat. */
function changeDraft(from, to, isNew) {
  const chosen = state.planFirst;
  const isSwitched = leaving?.from === from && leaving.planFirst !== chosen;
  if (isSwitched) state.planFirst = leaving.planFirst;
  const written = takeWrittenSince(from);
  keepDraft(from);
  // What was written without a chat goes to the next one that is new.
  if (isNew) movePictures("", to);
  if (isNew && drafts.has("")) {
    drafts.set(to, drafts.has(to) ? joinedDraft(drafts.get(""), drafts.get(to)) : drafts.get(""));
    storeDraft(to);
    dropDraft("");
  }
  fillComposer(drafts.get(to));
  if (isSwitched) {
    state.planFirst = chosen;
    keepDraft(to);
    showPlanFirst();
  }
  if (!written) return;
  const input = document.getElementById("composer-input");
  input.value += input.value && !/^\s|^$/.test(written) && !/\s$/.test(input.value) ? ` ${written}` : written;
  keepDraft(to);
  growComposer();
}

/** The text was sent, or its chat is gone. What another chat has in the box stays. */
function dropDraft(threadId) {
  drafts.delete(threadId);
  cameBack.delete(threadId);
  storeDraft(threadId);
  if (threadId === (state.activeThreadId || "")) fillComposer();
}

/* ---------- The pictures of messages ---------- */
/** The service takes a little more, and no tool sees more in a larger one. */
const PICTURES = { count: 10, side: 2000, bytes: 4 * 1024 * 1024 };
const PICTURE_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif"];

const PICTURES_KEY = "mirk-box-pictures";
/** Chat id, "" while there is no chat -> what is in its message box: { key, blob }, and once the service has
    it `name`, which is its key then, and `in`, the chat it is in. `of`: the message that Mirk may have got
    with it. */
const boxPictures = new Map(storedPictures().map(([id, all]) => [id, all.map((one) => knownPicture(id, one))]));
/** Key or name of a picture -> its address in this page, or the promise of one. */
const pictureUrls = new Map();

/** Those that the service has: [chat id, [{ name, of, in }]]. They are there again after a restart. */
function storedPictures() {
  try {
    return readPictures(localStorage.getItem(PICTURES_KEY));
  } catch (_) {
    return [];
  }
}

function readPictures(text) {
  try {
    return JSON.parse(text || "[]").filter(([id, list]) => typeof id === "string" && Array.isArray(list));
  } catch (_) {
    return [];
  }
}

function knownPicture(threadId, { name, of, in: chat }) {
  return { key: name, name, in: chat || threadId, ...(of && { of }) };
}

/** Another window has put pictures into a message box, or has sent them. */
function followPictures(before, after) {
  const [was, is] = [before, after].map((text) => new Map(readPictures(text)));
  new Set([...was.keys(), ...is.keys()]).forEach((id) => {
    // Old ones go when there is no room for them: that says nothing about the message.
    if (!is.has(id) && is.size >= DRAFTS_KEPT.count) return;
    const [old, now] = [was, is].map((all) => all.get(id) || []);
    const isIn = (all, { name }) => all.some((one) => one.name === name);
    const mine = boxPictures.get(id) || [];
    const left = mine.filter((one) => !isIn(old, one) || isIn(now, one));
    const added = now.filter((one) => !isIn(old, one) && !isIn(mine, one)).map((one) => knownPicture(id, one));
    if (left.length + added.length) boxPictures.set(id, [...left, ...added]);
    else boxPictures.delete(id);
  });
  drawBoxPictures();
  syncWorkingChrome();
}

function setBoxPictures(threadId, pictures) {
  if (pictures.length) boxPictures.set(threadId, pictures);
  else boxPictures.delete(threadId);
  if (!threadId) return;
  const known = pictures.filter(({ name }) => name);
  const kept = known.map(({ name, of, in: chat }) => ({ name, of, in: chat === threadId ? undefined : chat }));
  // Another window may have written others since.
  const others = storedPictures().filter(([id]) => id !== threadId);
  const all = kept.length ? [...others, [threadId, kept]] : others;
  try {
    localStorage.setItem(PICTURES_KEY, JSON.stringify(all.slice(-DRAFTS_KEPT.count)));
  } catch (_) {}
}
/** Ends when all pictures that were added are in the box. */
let picturesComing = null;

/** Why this chat takes no pictures, or "". */
function noPicturesHere() {
  const where = openComputer() || (cloudAgentOf(state.activeThread) ? "another computer" : "");
  return where ? `This chat works on ${where}, and pictures cannot be sent there yet.` : "";
}

/** The picture as it is sent, or null when the browser cannot read it. */
async function readyPicture(file) {
  const image = await createImageBitmap(file).catch(() => null);
  if (!image) return null;
  const scale = Math.min(1, PICTURES.side / Math.max(image.width, image.height));
  let blob = file;
  if (scale < 1 || file.size > PICTURES.bytes || !PICTURE_TYPES.includes(file.type)) {
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.width * scale));
    canvas.height = Math.max(1, Math.round(image.height * scale));
    canvas.getContext("2d").drawImage(image, 0, 0, canvas.width, canvas.height);
    const as = (type, quality) => new Promise((done) => canvas.toBlob(done, type, quality));
    blob = await as("image/png");
    // A photo is far smaller so.
    if (!blob || blob.size > PICTURES.bytes) blob = await as("image/jpeg", 0.9);
  }
  image.close();
  if (!blob) return null;
  const key = `new-${newRequestId()}`;
  pictureUrls.set(key, URL.createObjectURL(blob));
  return { key, blob };
}

async function addPictures(files) {
  const why = noPicturesHere();
  if (why) return showToast(why, true);
  const from = state.activeThreadId || "";
  const goal = chatThatOpens(from);
  const before = picturesComing;
  let threadId = from;
  const coming = Promise.all(files.map(readyPicture)).then(async (all) => {
    await before;
    threadId = await goal;
    const had = boxPictures.get(threadId) || [];
    const ready = all.filter(Boolean);
    const taken = ready.slice(0, Math.max(0, PICTURES.count - had.length));
    ready.slice(taken.length).forEach(({ key }) => forgetPicture(key));
    if (taken.length) setBoxPictures(threadId, [...had, ...taken]);
    if (ready.length < all.length) showToast("This picture cannot be read. Use PNG, JPEG, WebP or GIF.", true);
    else if (taken.length < ready.length) showToast(`A message can have up to ${PICTURES.count} pictures.`, true);
    drawBoxPictures();
    syncWorkingChrome();
  });
  picturesComing = coming;
  await coming;
  if (picturesComing === coming) picturesComing = null;
  document.getElementById("composer-input")?.focus();
  if (threadId) await handBoxPictures(threadId);
}

/** Where a picture goes that is added now: like the text, into the chat that is about to open, if one does. */
async function chatThatOpens(from) {
  let [opening, threadId] = [null, from];
  // Meanwhile the person can click yet another one.
  while (leaving?.from === from && leaving.opening !== opening) {
    opening = leaving.opening;
    threadId = (await opening.catch(() => null)) || from;
  }
  return threadId;
}

/** Gives the service what is in the box of a chat. Then the message need not wait for it later. What fails
    here is tried again with the message. */
async function handBoxPictures(threadId) {
  for (const picture of boxPictures.get(threadId) || []) {
    const refusal = await handPicture(threadId, picture).catch(() => null);
    // The service would say the same with the message.
    const isFinal = [409, 415].includes(refusal?.status) && boxPictures.get(threadId)?.includes(picture);
    if (isFinal) return showToast(await responseErrorText(refusal, "This picture cannot be sent"), true);
  }
}

function forgetPicture(key) {
  const url = pictureUrls.get(key);
  if (typeof url === "string") URL.revokeObjectURL(url);
  pictureUrls.delete(key);
}

/** The pictures of a chat go with the message that is sent now. */
function takeBoxPictures(...threadIds) {
  const taken = threadIds.flatMap((id) => boxPictures.get(id) || []);
  threadIds.forEach((id) => setBoxPictures(id, []));
  drawBoxPictures();
  return taken;
}

/** Those of a message that came back lie before the others again. All stay, also when they are too many for
    one message. */
function putBoxPictures(threadId, pictures) {
  if (!pictures.length) return;
  const others = (boxPictures.get(threadId) || []).filter(({ key }) => pictures.every((one) => one.key !== key));
  setBoxPictures(threadId, [...pictures, ...others]);
}

function movePictures(from, to) {
  const moved = from === to ? [] : boxPictures.get(from) || [];
  if (!moved.length) return;
  setBoxPictures(from, []);
  putBoxPictures(to, moved);
  drawBoxPictures();
  if (to) handBoxPictures(to);
}

const pictureAt = (threadId, name) =>
  `/api/v1/threads/${encodeURIComponent(threadId)}/pictures/${encodeURIComponent(name)}`;

/** Gives the service what it does not have yet. Returns its answer if it takes one of them not. */
async function sendPictures(threadId, pictures) {
  for (const picture of pictures) {
    const refusal = await handPicture(threadId, picture);
    if (refusal) return refusal;
  }
  return null;
}

/** Gives the service one picture for a chat, once. Returns its answer if it does not take it. */
async function handPicture(threadId, picture) {
  if (picture.in === threadId) return null;
  if (picture.goes?.to !== threadId) {
    const goes = { to: threadId, answer: sendPicture(threadId, picture) };
    picture.goes = goes;
    const isOver = () => picture.goes === goes && delete picture.goes;
    goes.answer.then(isOver, isOver);
  }
  return picture.goes.answer;
}

async function sendPicture(threadId, picture) {
  // One that came back after a restart is only in the chat that had it.
  const old = picture.blob ? null : await api(pictureAt(picture.in, picture.name));
  if (old && !old.ok) return Response.json({ error: "A picture of this message is gone. Add it again." }, { status: 410 });
  const body = picture.blob || (await old.blob());
  const send = { method: "POST", headers: { "Content-Type": "application/octet-stream" }, body };
  // From a phone this can take a while, and a second copy on the way makes it longer.
  const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/pictures`, send, { patient: Boolean(window.MIRK_WEB) });
  if (!res.ok) return res;
  const { name } = await res.json();
  // The message in the chat has it under this name from now on.
  keepPictureUrl(name, pictureUrls.get(picture.key));
  if (picture.key !== name) pictureUrls.delete(picture.key);
  Object.assign(picture, { key: name, name, in: threadId });
  const inBox = boxPictures.get(threadId);
  if (inBox?.includes(picture)) setBoxPictures(threadId, inBox);
  drawBoxPictures();
  return null;
}

/** Remembers the address of a picture in the chat. Old ones can be loaded again. */
function keepPictureUrl(name, url) {
  pictureUrls.delete(name);
  pictureUrls.set(name, url);
  const old = [...pictureUrls.keys()].filter((key) => !key.startsWith("new-")).slice(0, -100);
  if (!old.length) return;
  const onScreen = new Set([...document.querySelectorAll(".picture img, #picture-full")].map((img) => img.src));
  old.forEach((key) => {
    const address = pictureUrls.get(key);
    // One that is still loading stays for the next time.
    if (typeof address !== "string" || onScreen.has(address)) return;
    pictureUrls.delete(key);
    URL.revokeObjectURL(address);
  });
}

function loadPicture(name) {
  const loading = api(pictureAt(state.activeThreadId, name))
    .then(async (res) => (res.ok ? URL.createObjectURL(await res.blob()) : ""))
    .catch(() => "")
    .then((url) => {
      if (url) keepPictureUrl(name, url);
      else pictureUrls.delete(name);
      return url;
    });
  pictureUrls.set(name, loading);
  return loading;
}

const pictureHtml = (key, i, isInBox) => `
  <span class="picture">
    <button type="button" class="picture-open" data-picture="${escapeHtml(key)}" title="Show" aria-label="Show picture ${i + 1}"><img alt="" /></button>
    ${isInBox ? `<button type="button" class="picture-remove" data-picture-remove="${escapeHtml(key)}" title="Remove" aria-label="Remove picture ${i + 1}">✕</button>` : ""}
  </span>`;

const picturesHtml = (names) =>
  names?.length ? `<div class="pictures">${names.map((name, i) => pictureHtml(name, i, false)).join("")}</div>` : "";

/** Fills in the pictures. Their places have their size already, so nothing moves. */
function showPictures(root) {
  root?.querySelectorAll("[data-picture] img:not([src])").forEach(async (img) => {
    const place = img.parentElement;
    const known = pictureUrls.get(place.dataset.picture);
    // One that is here already is shown at once.
    const url = typeof known === "string" ? known : await (known || loadPicture(place.dataset.picture));
    if (url) img.src = url;
    place.classList.toggle("is-gone", !url);
    if (!url) place.title = "This picture is gone";
  });
}

function drawBoxPictures() {
  const row = document.getElementById("composer-pictures");
  if (!row) return;
  const pictures = boxPictures.get(state.activeThreadId || "") || [];
  const html = pictures.map(({ key }, i) => pictureHtml(key, i, true)).join("");
  row.hidden = !html;
  if (row._html === html) return;
  row._html = html;
  row.innerHTML = html;
  showPictures(row);
}

async function openPicture(key) {
  const known = pictureUrls.get(key);
  const url = await (known || loadPicture(key));
  if (!url) return;
  document.getElementById("picture-full").src = url;
  openModal(document.getElementById("picture-backdrop"));
}

function initPictures() {
  const input = document.getElementById("picture-input");
  document.getElementById("add-picture-btn")?.addEventListener("click", () => {
    const why = noPicturesHere();
    if (why) showToast(why, true);
    else input.click();
  });
  input?.addEventListener("change", () => {
    const files = [...input.files];
    // The same file can be chosen again.
    input.value = "";
    if (files.length) addPictures(files);
  });
  document.addEventListener("click", (ev) => {
    const at = ev.target.closest?.("[data-picture], [data-picture-remove], #picture-backdrop");
    if (!at) return;
    if (at.id) return closeModal(at);
    if (at.dataset.picture) return openPicture(at.dataset.picture);
    const id = state.activeThreadId || "";
    const key = at.dataset.pictureRemove;
    setBoxPictures(id, (boxPictures.get(id) || []).filter((one) => one.key !== key));
    if (key.startsWith("new-")) forgetPicture(key);
    drawBoxPictures();
    syncWorkingChrome();
    document.getElementById("composer-input")?.focus();
  });
}

/** For browsers that do not fit the box to its text by themselves. */
function growComposer(input = document.getElementById("composer-input")) {
  if (!input || CSS.supports?.("field-sizing", "content")) return;
  const scroller = document.getElementById("chat-scroller");
  const place = scroller.scrollTop;
  input.style.height = "auto";
  input.style.height = `${input.scrollHeight}px`;
  // While the box was measured the chat had more room and could have moved.
  scroller.scrollTop = place;
}

/* ---------- Files of the project, named with @ ---------- */
/** `mention`: the name that the menu is open for. `files`: what was found for `query`. */
const fileMenu = { mention: null, files: [], query: null, at: 0, note: "", isPasting: false };
/** These outlast the menu. `begun`: where the name begins that was typed last, and `behind` what stood behind the
    caret when that began, if somebody did not go back into a name. `done`: where a name begins whose menu the person
    closed, and `taken` the file that was taken last: it stays closed for both. */
const NO_NAME = { begun: -1, behind: null };
Object.assign(fileMenu, { ...NO_NAME, done: -1, taken: null });
/** The request for what is typed, the key that waits for its answer, and the request for a newer list. */
Object.assign(fileMenu, { asking: null, chosen: null, newer: null });
const FILE_MENU_WAIT_MS = 150;

/** The name of a file that the caret stands behind: { start, query, isQuoted }. */
function mentionAt(input) {
  const { selectionStart: caret, value } = input;
  if (caret !== input.selectionEnd) return null;
  // Not in an address: something stands before that @.
  const found = /(?:^|[\s([{<,;:'`])@(?:"([^"\n]{0,200})|([^\s"@]{0,200}))$/.exec(value.slice(Math.max(0, caret - 210), caret));
  if (!found) return null;
  const isQuoted = found[1] !== undefined;
  const query = isQuoted ? found[1] : found[2];
  return { start: caret - query.length - (isQuoted ? 2 : 1), query, isQuoted };
}

/** Whose files are asked for: those of the open chat, or before there is one of the project. */
function placeOfFiles() {
  if (cloudAgentOf(state.activeThread)) return null;
  if (state.activeThreadId) return { thread: state.activeThreadId };
  return state.activeFolder ? { folder: state.activeFolder } : null;
}

/** Somebody typed in the message box. What Mirk writes there, or what is pasted, opens no menu. */
function lookForMention(ev) {
  const input = document.getElementById("composer-input");
  const isPasted = fileMenu.isPasting || /^insertFrom(Paste|Drop)/.test(ev.inputType || "");
  if (!ev.isTrusted || document.activeElement !== input || (isPasted && !fileMenu.mention)) {
    Object.assign(fileMenu, NO_NAME);
    return closeFileMenu();
  }
  fileMenu.chosen = null;
  followMention();
}

function followMention() {
  const input = document.getElementById("composer-input");
  // Japanese and Chinese are marked for a moment while they are typed.
  if (input.selectionStart !== input.selectionEnd) return closeFileMenu();
  const mention = mentionAt(input);
  if (mention?.start !== fileMenu.begun) {
    const isNew = mention && !mention.query;
    const behind = isNew ? input.value.slice(input.selectionStart) : null;
    Object.assign(fileMenu, { begun: mention?.start ?? -1, behind });
  }
  // With an @ alone somebody begins anew.
  const isOther = mention ? mention.start !== fileMenu.done || !mention.query : input.value[fileMenu.done] !== "@";
  if (isOther) fileMenu.done = -1;
  const isClosed = !mention || fileMenu.done >= 0 || mention.query === fileMenu.taken;
  const place = isClosed ? null : placeOfFiles();
  if (!place) return closeFileMenu();
  fileMenu.mention = mention;
  if (fileMenu.query !== mention.query || fileMenu.asking) askForFiles(mention.query, place);
}

/** Whether the caret still stands in the name that the menu is for. */
function isInMention() {
  const input = document.getElementById("composer-input");
  return document.activeElement === input && mentionAt(input)?.start === fileMenu.mention?.start;
}

async function filesFor(params, signal) {
  const res = await api(`/api/v1/files?${new URLSearchParams(params)}`, { signal }, { patient: true }).catch(() => null);
  const found = res?.ok ? await res.json().catch(() => null) : null;
  // Another computer that does not answer is worth a word. A project without a folder just has no files.
  const note = res?.status === 502 ? await responseErrorText(res, "The files could not be listed") : "";
  return { files: found?.files || [], isOld: Boolean(found?.is_old), note };
}

async function askForFiles(query, place) {
  fileMenu.asking?.abort();
  fileMenu.newer?.abort();
  const own = new AbortController();
  Object.assign(fileMenu, { asking: own, newer: null });
  const wait = setTimeout(() => {
    if (fileMenu.asking === own && !fileMenu.files.length) showFiles({ files: [], note: "Looking for files…" });
  }, FILE_MENU_WAIT_MS);
  const found = await filesFor({ ...place, q: query }, own.signal);
  clearTimeout(wait);
  if (fileMenu.asking !== own) return;
  if (!isInMention()) return closeFileMenu();
  const { chosen } = fileMenu;
  Object.assign(fileMenu, { asking: null, query, chosen: null });
  showFiles(found);
  if (found.isOld) askForNewer(query, place);
  if (!chosen) return;
  if (found.files.length) takeFile(0, chosen);
  // It is no file, so this Enter was for the message.
  else if (chosen === "Enter") sendPrompt();
}

/** The list was an old one. The new one comes a moment later, and nobody has to wait for it. */
async function askForNewer(query, place) {
  const own = new AbortController();
  fileMenu.newer = own;
  const found = await filesFor({ ...place, q: query, wait: true }, own.signal);
  if (fileMenu.newer !== own) return;
  fileMenu.newer = null;
  if (!found.files.length || !isInMention()) return;
  const names = (files) => files.map(({ path, is_changed: isChanged }) => `${path}${isChanged ? "\n" : ""}`).join("\t");
  if (names(found.files) === names(fileMenu.files)) return;
  // Whoever went down the list stays at that file.
  const marked = fileMenu.at && fileMenu.files[fileMenu.at]?.path;
  showFiles(found);
  const at = marked ? found.files.findIndex(({ path }) => path === marked) : 0;
  if (at > 0) markFile(at);
}

function showFiles({ files, note = "" }) {
  Object.assign(fileMenu, { files, note, at: 0 });
  const menu = document.getElementById("file-menu");
  const input = document.getElementById("composer-input");
  menu.hidden = !files.length && !note;
  menu.innerHTML = note ? `<p class="file-menu-note">${escapeHtml(note)}</p>` : files.map(fileRowHtml).join("");
  menu.scrollTop = 0;
  // With the terminal open a small window has little room above the message box.
  const { top } = document.querySelector(".composer-box").getBoundingClientRect();
  menu.style.maxHeight = `${Math.round(Math.max(64, Math.min(264, top - 82)))}px`;
  document.getElementById("file-menu-keys").hidden = !files.length;
  if (files.length) input.setAttribute("aria-activedescendant", "file-0");
  else input.removeAttribute("aria-activedescendant");
}

function fileRowHtml({ path, is_changed: isChanged }, i) {
  const isFolder = path.endsWith("/");
  const bare = isFolder ? path.slice(0, -1) : path;
  const name = bare.slice(bare.lastIndexOf("/") + 1);
  const folder = bare.slice(0, -name.length);
  return `<div id="file-${i}" class="file-row${i ? "" : " is-active"}" role="option" aria-selected="${!i}" data-file="${i}" title="${escapeHtml(path)}">
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${
      isFolder
        ? '<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>'
        : '<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><polyline points="14 3 14 8 19 8"/>'
    }</svg>
    <span class="file-name">${escapeHtml(name)}${isFolder ? "/" : ""}</span>
    <span class="file-folder"><bdi>${escapeHtml(folder)}</bdi></span>
    ${isChanged ? '<span class="file-changed">Changed</span>' : ""}
  </div>`;
}

function closeFileMenu() {
  fileMenu.asking?.abort();
  fileMenu.newer?.abort();
  Object.assign(fileMenu, { mention: null, query: null, asking: null, chosen: null, newer: null });
  if (!document.getElementById("file-menu").hidden) showFiles({ files: [] });
}

function markFile(at) {
  const rows = document.getElementById("file-menu").children;
  rows[fileMenu.at]?.classList.remove("is-active");
  rows[fileMenu.at]?.setAttribute("aria-selected", "false");
  fileMenu.at = (at + rows.length) % rows.length;
  rows[fileMenu.at].classList.add("is-active");
  rows[fileMenu.at].setAttribute("aria-selected", "true");
  rows[fileMenu.at].scrollIntoView({ block: "nearest" });
  document.getElementById("composer-input").setAttribute("aria-activedescendant", `file-${fileMenu.at}`);
}

/** Keys that are meant for the open menu. Returns whether it was one. */
function keyInFileMenu(ev) {
  if (document.getElementById("file-menu").hidden || ev.ctrlKey || ev.metaKey || ev.altKey) return false;
  const { files, at } = fileMenu;
  if (ev.key === "Escape") {
    fileMenu.done = fileMenu.mention?.start ?? -1;
    closeFileMenu();
  } else if (!files.length || ev.shiftKey) {
    return false;
  } else if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
    markFile(at + (ev.key === "ArrowDown" ? 1 : -1));
  } else if (ev.key === "PageDown" || ev.key === "PageUp") {
    markFile(Math.max(0, Math.min(files.length - 1, at + (ev.key === "PageDown" ? 8 : -8))));
  } else if (ev.key === "Enter" || ev.key === "Tab") {
    // The list is still that of a shorter word: the file is taken when the right one is there.
    if (fileMenu.asking) fileMenu.chosen = ev.key;
    else takeFile(at, ev.key);
  } else {
    return false;
  }
  ev.preventDefault();
  ev.stopPropagation();
  return true;
}

/** Puts the name of a file in place of what was typed. With Tab one looks into a folder. */
function takeFile(at, key) {
  const input = document.getElementById("composer-input");
  const { path } = fileMenu.files[at];
  if (!isInMention()) return closeFileMenu();
  const { start, isQuoted } = mentionAt(input);
  const caret = input.selectionStart;
  const after = input.value.slice(caret);
  const end = caret + restOfName(after, isQuoted).length;
  const needsQuotes = /[\s@]/.test(path);
  const goesOn = key === "Tab" && path.endsWith("/");
  // No blank before a comma or a bracket that closes.
  const space = /^[\s,;:!?.)\]}>'`]/.test(input.value.slice(end)) ? "" : " ";
  const name = goesOn ? `@${needsQuotes ? '"' : ""}${path}` : `@${needsQuotes ? `"${path}"` : path}${space}`;
  const next = goesOn ? { begun: start, behind: input.value.slice(end) } : { ...NO_NAME, taken: path };
  if (!goesOn) closeFileMenu();
  Object.assign(fileMenu, next);
  input.focus();
  input.setSelectionRange(start, end);
  // This way Ctrl+Z takes it back.
  if (document.execCommand?.("insertText", false, name)) return;
  input.setRangeText(name, start, end, "end");
  input.dispatchEvent(new Event("input", { bubbles: true }));
  Object.assign(fileMenu, next);
  if (goesOn) followMention();
}

/** What stands behind the caret and still belongs to the name: something if the caret was moved within it. */
function restOfName(after, isQuoted) {
  const { behind } = fileMenu;
  if (behind !== null && after.endsWith(behind)) return after.slice(0, after.length - behind.length);
  // A quote with a blank before it opens another one.
  if (isQuoted) return /^(?:"|[^"\n]*[^\s"]"(?=$|[\s,;:!?.)\]}>]))?/.exec(after)[0];
  return /^[^\s"@,;:!?()[\]{}<>'`]*/.exec(after)[0].replace(/\.+$/, "");
}

function initFileMenu() {
  const menu = document.getElementById("file-menu");
  const input = document.getElementById("composer-input");
  // The message box keeps the focus.
  document.getElementById("file-menu-place").addEventListener("mousedown", (ev) => ev.preventDefault());
  menu.addEventListener("click", (ev) => {
    const row = ev.target.closest("[data-file]");
    if (row && !fileMenu.asking) takeFile(Number(row.dataset.file), "Enter");
  });
  // The caret went somewhere else.
  document.addEventListener("selectionchange", () => {
    if (!fileMenu.mention) return;
    if (!isInMention()) closeFileMenu();
    else if (mentionAt(input).query !== fileMenu.mention.query) followMention();
  });
  input.addEventListener("blur", closeFileMenu);
}

/** The message box takes its room from the chat: whoever was at the end of it stays there. */
function keepChatAtEnd() {
  const scroller = document.getElementById("chat-scroller");
  let height = scroller.clientHeight;
  new ResizeObserver(() => {
    const wasAtEnd = scroller.scrollHeight - scroller.scrollTop - height < 24;
    height = scroller.clientHeight;
    if (wasAtEnd) scroller.scrollTop = scroller.scrollHeight;
  }).observe(scroller);
}

/** Writes into the message box where the cursor is. */
function writeAtCursor(text) {
  const input = document.getElementById("composer-input");
  const { selectionStart: start, selectionEnd: end } = input;
  const gap = /\S$/.test(input.value.slice(0, start)) ? " " : "";
  input.setRangeText(`${gap}${text} `, start, end, "end");
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.focus();
}

const hasFiles = (data) => [...(data?.types || [])].includes("Files");

/** The paths of dropped or pasted files. Most browsers do not tell them. */
function pathsOf(data) {
  return data.getData("text/uri-list").split(/\r?\n/).flatMap((line) => {
    if (!/^file:/i.test(line)) return [];
    try {
      const { host, pathname } = new URL(line);
      const path = decodeURIComponent(pathname);
      if (host) return [`//${host}${path}`.replaceAll("/", "\\")];
      return [/^\/[a-z]:/i.test(path) ? path.slice(1).replaceAll("/", "\\") : path];
    } catch (_) {
      return [];
    }
  });
}

/** A message is text only, but the tools can open a file by its path. */
function takePaths(paths) {
  if (openComputer() || cloudAgentOf(state.activeThread)) {
    const where = openComputer() || "another computer";
    showToast(`This chat works on ${where}, so it cannot open files of ${HERE_NAME}.`, true);
    return;
  }
  writeAtCursor(paths.map((path) => (/\s/.test(path) ? `"${path}"` : path)).join(" "));
}

function takeFiles(data) {
  const paths = pathsOf(data);
  if (paths.length || openComputer() || cloudAgentOf(state.activeThread)) {
    takePaths(paths);
    return;
  }
  const files = [...data.files];
  const pictures = files.filter((file) => file.type.startsWith("image/"));
  if (pictures.length) addPictures(pictures);
  if (pictures.length < files.length || !files.length) {
    showToast("Only pictures can be sent. Write the path of other files in the message, then the tool can open them.", true);
  }
}

/** Whether the chosen model can look at pictures. If not, the person learns which can. */
function canSeePictures() {
  const model = activeModels().find((one) => one.slug === state.modelOverride);
  if (!model || ["claude_code", "openai_codex", "antigravity"].includes(providerKey(model.provider_id))) return true;
  showToast(`${model.name} cannot look at pictures here. Choose Auto or a model of Claude, Codex or Antigravity.`, true);
  return false;
}

/* ---------- Changes: what the answers did to the files, line by line ---------- */
const changes = {
  isOn: false,
  threadId: null,
  /** The whole chat instead of one answer. */
  isWhole: false,
  /** The task of an earlier answer that was picked in the chat, or that is being read. Null: the last one with changes. */
  picked: null,
  /** The answer that `files` belongs to, "" for the whole chat, null before anything was loaded. */
  of: null,
  files: [],
  /** How many files there are, also when not all are listed, and how much of them Mirk has seen. */
  count: 0,
  sight: "all",
  /** What the service says about the list, and what went wrong. */
  notes: [],
  failed: "",
  isLoading: false,
  /** Something happened since the list was loaded. `mark`: what the answers said of their changes then. */
  isOld: true,
  mark: "",
  /** A file to open as soon as the list is there. "": the only one, if there is only one. */
  wish: null,
  /** The open file: { path, file, rows, notes, failed, isLoading, answer, digits, sides, empty, comments }. */
  open: null,
  /** The rows that the next comment is about: the one where it began, and the one that was reached. */
  at: { from: 0, to: 0 },
  shown: 0,
  turn: 0,
};
/** Rows of a file that are drawn together, and files of a list that are drawn at first. */
const CHANGE_ROWS = 50;
const CHANGE_FILES = 300;
const CHANGE_KINDS = { new: "new", deleted: "deleted", moved: "moved" };

const plural = (n, word) => `${n.toLocaleString("en-US")} ${word}${n === 1 ? "" : "s"}`;
const isChangesSeen = () => changes.isOn && drawerIsOpen();
const answersWithChanges = () => state.messages.filter((m) => m.role === "assistant" && m.work?.files > 0 && !m.work.by_mirk);

const latestChange = () => answersWithChanges().at(-1)?.work.task || "";
/** The task that "This answer" is about, and its message, if it is there already. */
const meantTask = () => changes.picked || latestChange();
const meantAnswer = () => state.messages.find((m) => m.work && m.work.task === meantTask());

/** Files with their lines and pages need room, so the drawer grows as long as one is open. */
function widenDrawer() {
  const isWide = (isPreviewSeen() && preview.open) || (isChangesSeen() && changes.open);
  document.getElementById("ide-root").classList.toggle("is-previewing", Boolean(isWide));
}

/** The open chat was loaded. Whoever reads a file stays with its answer when a newer one comes. */
function noteChanges() {
  const isOther = changes.threadId !== state.activeThreadId;
  const mark = state.messages.flatMap(({ work }) => (work ? [`${work.task} ${work.files} ${work.sight}`] : [])).join("\n");
  if (!isOther && changes.mark === mark) return paintChanges();
  if (isOther) {
    Object.assign(changes, { threadId: state.activeThreadId, isWhole: false, picked: null, of: null, wish: null, open: null });
    emptyChanges();
  } else if ((changes.open || changes.wish !== null) && !changes.isWhole && changes.of !== latestChange()) {
    changes.picked = changes.of || null;
  }
  Object.assign(changes, { mark, isOld: true });
  seeChanges();
}

const emptyChanges = () =>
  Object.assign(changes, { files: [], count: 0, sight: "all", notes: [], failed: "", isLoading: false, shown: CHANGE_FILES });

/** The tab came into sight, or went out of it. */
function seeChanges() {
  if (isChangesSeen() && changes.isOld) loadChanges();
  else paintChanges();
  if (!isChangesSeen() || !changes.open) return;
  // Nothing has a height while it is not shown, and comments can have come or gone since.
  drawNear();
  placeComments();
}

const changesAddress = (what, task, more = {}) =>
  `/api/v1/threads/${encodeURIComponent(changes.threadId)}/${what}?${new URLSearchParams({ ...(task && { task }), ...more })}`;

/** The answer to a request as { ...json } or { failed }. */
async function askForChanges(address) {
  try {
    const res = await api(address, {}, { patient: true });
    if (res.ok) return await res.json();
    return { failed: await responseErrorText(res, "Could not load the changes") };
  } catch (_) {
    return { failed: "Could not reach the Mirk service." };
  }
}

async function loadChanges() {
  const turn = ++changes.turn;
  const task = changes.isWhole ? "" : meantTask();
  if (changes.of !== task) emptyChanges();
  // A new chat needs no request to say that there is nothing.
  const isAsked = Boolean(state.activeThread) && (state.messages.some((m) => m.role === "assistant") || isRemoteChat(state.activeThread));
  Object.assign(changes, { of: task, isLoading: isAsked, failed: "", isOld: false });
  paintChanges();
  if (!isAsked) return;
  const news = await askForChanges(changesAddress("changes", task));
  if (turn !== changes.turn) return;
  Object.assign(changes, { isLoading: false, failed: news.failed || "" });
  // What was wished for is still wished for when somebody tries again.
  if (news.failed) return paintChanges();
  const { files = [], count = 0, sight = "all", notes = [] } = news;
  const { wish, open } = changes;
  const find = (path) => files.find((file) => file.path === path);
  const wished = wish === "" ? files.length === 1 && files[0] : wish && (find(wish) || files.find((file) => file.from === wish));
  if (wish && !wished) notes.unshift(`${wish} is not in this list.`);
  Object.assign(changes, { files, count, sight, notes, wish: null });
  if (wished) return void openChange(wished.path);
  if (!open) return paintChanges();
  open.file = find(open.path);
  loadChange();
}

/** Shows the tab for one answer, wherever the click was. */
function openChanges(task, path = "") {
  if (state.stageTakeover) toggleImmersiveStage(false);
  setDrawerOpen(true);
  showDrawerTab.chosen = true;
  // The last one is not picked: the list goes on with the next answer.
  Object.assign(changes, { isWhole: false, picked: task === latestChange() ? null : task, open: null, wish: path, isOld: true });
  if (changes.isOn) loadChanges();
  else showDrawerTab("changes");
}

function openChange(path) {
  const file = changes.files.find((one) => one.path === path);
  changes.open = { path, file, rows: [], notes: [], failed: "", isLoading: true };
  // First it is shown: what is hidden takes no focus and has no height.
  paintChanges();
  document.getElementById("chg-view").focus({ preventScroll: true });
  drawChange();
  return loadChange();
}

/** Asks for the lines of the open file. What is on screen stays until they are there, and if they are the same. */
async function loadChange() {
  const { path, file } = changes.open;
  const open = (changes.open = { ...changes.open, isLoading: true });
  paintChanges();
  const news = file ? await askForChanges(changesAddress("changes/file", changes.of, { path, ...(file.from && { from: file.from }) })) : {};
  if (changes.open !== open) return;
  Object.assign(open, { isLoading: false, failed: news.failed || "" });
  const answer = JSON.stringify(news);
  if (!news.failed && open.answer !== answer) {
    const stays = placeInChange();
    const { notes = [], parts = [] } = news;
    open.answer = answer;
    open.rows = changeRows(parts);
    open.notes = [...notes, ...(parts.length === 1 ? parts[0].notes || [] : [])];
    drawChange(stays);
  }
  paintChanges();
}

function closeChange() {
  const { path } = changes.open;
  changes.open = null;
  paintChanges();
  [...document.querySelectorAll("[data-change]")].find((row) => row.dataset.change === path)?.focus();
}

/** The next or the previous file of the list. */
function stepFile(by) {
  const at = changes.files.findIndex(({ path }) => path === changes.open?.path);
  const next = changes.files[at + by];
  if (next) openChange(next.path);
}

/* ---------- The lines of a file ---------- */
/** The lines of a file as rows: { kind, text, old, new } as the service gives them ("head" is no line), and
    `piece`: lines of the same piece stand below each other in the file. */
function changeRows(parts) {
  let piece = 0;
  const head = (text) => ({ kind: "head", text, piece: ++piece });
  return parts.flatMap(({ at, notes = [], lines = [] }, i) => [
    ...(parts.length > 1 ? [head(`Answer ${i + 1} of ${parts.length}, ${relTime(at)}`), ...notes.map(head)] : []),
    ...lines.map((line) => {
      if (line.kind === "gap") return head(plural(line.skipped, "unchanged line"));
      if (line.kind === "cut") return head(`${plural(line.skipped, "line")} left out`);
      return { ...line, text: line.text || "", piece };
    }),
  ]);
}

/** A line that one can comment on. Behind lines that were left out the numbers are not known. */
const isLine = (row) => Boolean(row?.old || row?.new);
const SIGNS = { add: "+", del: "-" };

/** How many places of a fixed-width font a text takes. */
function widthOf(text) {
  if (!/[^\x20-\x7e]/.test(text)) return text.length;
  let width = 0;
  for (const sign of text) {
    if (sign === "\t") width += 4 - (width % 4);
    else width += /[\u1100-\u115f\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe30-\ufe6f\uff00-\uff60\uffe0-\uffe6]|\p{Extended_Pictographic}/u.test(sign) ? 2 : 1;
  }
  return width;
}

function rowHtml(row, at, digits) {
  const number = (n) => String(n ?? "").padStart(digits);
  const numbers = row.kind === "head" ? "" : ` data-no="${number(row.old)} ${number(row.new)} ${SIGNS[row.kind] || " "}"`;
  return `<div class="chg-row is-${row.kind}" data-row="${at}"${numbers}>${escapeHtml(row.text)}</div>`;
}

/** The one "+". It goes from row to row, so thousands of rows need no button of their own. */
let plusButton = null;
const PLUS_ICON =
  '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" aria-hidden="true"><path d="M12 5v14M5 12h14"/></svg>';

/** Where the reader is and what is being written: a redraw must not take it away. */
function placeInChange() {
  const view = document.getElementById("chg-view");
  return {
    top: view.scrollTop,
    lines: isLine(changes.open.rows[changes.at.to]) ? linesAt(changes.at) : null,
    hasFocus: [view, plusButton].includes(document.activeElement),
    writing: writingNow(),
  };
}

/** All rows have the same height, so a place that is not drawn yet is exactly as high as it will be. */
function drawChange({ top = 0, lines = null, hasFocus = false, writing = null } = {}) {
  const { rows } = changes.open;
  const box = document.getElementById("chg-lines");
  const digits = String(rows.reduce((most, row) => Math.max(most, row.old || 0, row.new || 0), 1)).length;
  const chars = rows.reduce((most, row) => Math.max(most, widthOf(row.text)), 0);
  Object.assign(changes.open, { digits, sides: {}, empty: new Set() });
  box.style.setProperty("--chg-chars", chars);
  // Tabs count from the start of the row, so the numbers and the gap behind them take a multiple of four.
  box.style.setProperty("--chg-no", 4 * Math.ceil((2 * digits + 5) / 4) - 1);
  let html = "";
  for (let at = 0; at < rows.length; at += CHANGE_ROWS) {
    changes.open.empty.add(at / CHANGE_ROWS);
    html += `<div class="chg-block" style="--rows:${Math.min(CHANGE_ROWS, rows.length - at)}"></div>`;
  }
  box.innerHTML = html;
  placeComments(null);
  document.getElementById("chg-view").scrollTop = top;
  drawNear();
  const at = (lines && placeOf(lines)?.to) ?? rows.findIndex((row) => isLine(row) && row.kind !== "same");
  if (at >= 0) pointAt(at, { isFocused: hasFocus, isSeen: hasFocus && !lines });
  else changes.at = { from: 0, to: 0 };
  goOnWriting(writing);
}

function drawBlock(block) {
  const { rows, digits, empty } = changes.open;
  const box = document.getElementById("chg-lines").children[block];
  if (!empty.delete(block)) return box;
  const from = block * CHANGE_ROWS;
  box.innerHTML = rows.slice(from, from + CHANGE_ROWS).map((row, i) => rowHtml(row, from + i, digits)).join("");
  box.classList.add("is-drawn");
  drawComments(block);
  return box;
}

/** Draws what is in view, and one view above and below it. */
function drawNear() {
  const { empty } = changes.open || {};
  if (!empty?.size) return;
  const view = document.getElementById("chg-view");
  const blocks = document.getElementById("chg-lines").children;
  const [top, bottom] = [view.scrollTop - view.clientHeight, view.scrollTop + 2 * view.clientHeight];
  // First all places are read, then it is written: so the page is laid out once.
  const near = [...empty].filter((at) => blocks[at].offsetTop < bottom && blocks[at].offsetTop + blocks[at].offsetHeight > top);
  near.forEach(drawBlock);
}

const rowElement = (at) => drawBlock(Math.floor(at / CHANGE_ROWS)).querySelector(`[data-row="${at}"]`);

/* ---------- Comments at lines, kept until they are sent ---------- */
const COMMENTS_KEY = "mirk-comments";
/** `count` in a message, `chars` of one text about up to `lines` lines, `quoted` of them with `quotedChars` each. The
    service takes 200,000 characters. `chats` and `stored` characters are kept over a restart. */
const COMMENTS = { count: 50, chars: 4000, lines: 200, quoted: 12, quotedChars: 200, message: 195000, chats: 50, stored: 1000000 };
/** crates/mirk-core/src/comments.rs knows a message of comments by this line. */
const COMMENTS_HEAD = "Comments on the changes (if a line has moved, go by the quoted code):";

function storedComments() {
  try {
    return readDrafts(localStorage.getItem(COMMENTS_KEY));
  } catch (_) {
    return new Map();
  }
}

/** Chat id -> { items, note, sent }. An item is { key, path, side, from, to, quote, row, text }: `side` is "old" for
    deleted lines, `from` and `to` are their numbers. `sent` is a message of them that may have arrived although no
    answer came: { prompt, id, to, isHandOver, comments }. */
const comments = storedComments();
/** Chats whose comments are on their way. */
const commentsGoing = new Set();

const commentsOf = (threadId = state.activeThreadId || "") => ({ items: [], note: "", sent: null, ...comments.get(threadId) });
const writtenComments = (threadId) => commentsOf(threadId).items.filter(({ text }) => text.trim());

/** Changes the comments of a chat and writes them down. Another window may have written others since. */
function keepComments(threadId, change = {}) {
  const now = { ...commentsOf(threadId), ...change };
  comments.delete(threadId);
  if (now.items.length || now.note.trim()) comments.set(threadId, now);
  const all = storedComments();
  all.delete(threadId);
  const items = now.items.filter(({ text }) => text.trim());
  if (items.length || now.note.trim()) all.set(threadId, { ...now, items });
  let room = COMMENTS.stored;
  const kept = [...all].slice(-COMMENTS.chats).reverse().filter(([, one]) => (room -= JSON.stringify(one).length) >= 0);
  try {
    localStorage.setItem(COMMENTS_KEY, JSON.stringify(kept.reverse()));
  } catch (_) {}
}

/** Another window changed them. Only a comment without a text yet is not known there. */
function followComments(text) {
  const open = state.activeThreadId || "";
  const begun = commentsOf(open).items.filter((one) => !one.text.trim());
  comments.clear();
  readDrafts(text).forEach((theirs, threadId) => comments.set(threadId, theirs));
  if (begun.length) comments.set(open, { ...commentsOf(open), items: [...commentsOf(open).items, ...begun] });
  paintComments();
}

/** The chat `from` turned out to be `to`. */
function moveComments(from, to) {
  if (!to || !comments.has(from)) return;
  const [one, two] = [commentsOf(from), commentsOf(to)];
  const note = [one.note, two.note].filter((text) => text.trim()).join("\n\n");
  keepComments(to, { items: [...one.items, ...two.items], note, sent: one.sent || two.sent });
  dropComments(from);
}

const dropComments = (threadId) => keepComments(threadId, { items: [], note: "", sent: null });

const quotedLine = (text) => (text.length > COMMENTS.quotedChars ? `${text.slice(0, COMMENTS.quotedChars)}…` : text);
const linesName = ({ from, to }) => (from === to ? `line ${from}` : `lines ${from}-${to}`);

/** The one message that all comments make. Only quoted lines begin with ">". */
function commentsMessage({ items, note }) {
  const own = (text) => text.trim().replace(/\r\n?/g, "\n").replace(/^>/gm, " >");
  const inOrder = [...items].sort((a, b) => (a.path === b.path ? a.from - b.from : a.path < b.path ? -1 : 1));
  const parts = inOrder.map((one, i) => {
    const place = `${i + 1}. ${one.path}, ${linesName(one)}${one.side === "old" ? " before the change (deleted)" : ""}`;
    const quote = one.quote.map((line) => `> ${line}`.trimEnd());
    const more = one.to - one.from + 1 - quote.length;
    if (more > 0) quote.push(`> [${plural(more, "more line")}]`);
    return [place, ...quote, own(one.text)].join("\n");
  });
  return [COMMENTS_HEAD, own(note), ...parts].filter(Boolean).join("\n\n");
}

/** A message of comments in the chat: the same text, with its places and quoted lines set apart. */
function userTextHtml(text) {
  if (!text?.startsWith(COMMENTS_HEAD)) return escapeHtml(text);
  const lines = text.split("\n");
  return lines
    .map((line, i) => {
      const isPlace = lines[i + 1]?.startsWith(">") && /^\d+\. .+, lines? \d/.test(line);
      const look = line.startsWith(">") ? "is-quote" : isPlace ? "is-place" : "";
      return look ? `<span class="${look}">${escapeHtml(line)}</span>` : escapeHtml(line);
    })
    .join("\n");
}

/** The numbers and the text of some rows. A piece with both is about the new lines. `row`: where it begins. */
function linesAt({ from, to }) {
  const first = Math.min(from, to);
  const rows = changes.open.rows.slice(first, Math.max(from, to) + 1);
  const side = rows.some((row) => row.new) ? "new" : "old";
  const own = rows.filter((row) => row[side]);
  const quote = own.slice(0, COMMENTS.quoted).map(({ text }) => quotedLine(text));
  return { side, from: own[0][side], to: own.at(-1)[side], quote, row: first + rows.indexOf(own[0]) };
}

/** The rows that a comment is about now, as { from, to }, or null: the lines are looked for near their old
    place, because the file may have changed since. The same line can stand there twice, once for each answer: then
    it is the one where the comment was written. */
function placeOf({ side, from, to, quote, row: old }) {
  const { rows } = changes.open;
  const { sides } = changes.open;
  sides[side] ||= rows.flatMap((row, at) => (row[side] ? [{ at, number: row[side], text: quotedLine(row.text) }] : []));
  const lines = sides[side];
  // Lines such as "}" or "end" stand everywhere. They say nothing at another number.
  const words = quote.join("\n").match(/[\p{L}\p{N}_]{2,}/gu) || [];
  const isTelling = words.some((word) => !/^(begin|break|continue|do|done|else|end|esac|fi|pass|return|then)$/.test(word));
  let best = -1;
  lines.forEach((line, i) => {
    if (!isTelling && line.number !== from) return;
    if (line.text !== quote[0] || !quote.every((text, k) => lines[i + k]?.text === text)) return;
    const nearer = best < 0 ? -1 : Math.abs(line.number - from) - Math.abs(lines[best].number - from);
    if (nearer < 0 || (nearer === 0 && Math.abs(line.at - old) < Math.abs(lines[best].at - old))) best = i;
  });
  if (best < 0) return null;
  return { from: lines[best].at, to: lines[Math.min(best + to - from, lines.length - 1)].at };
}

/** The end of a range from one row to another: lines of two different places are no piece of code. */
function endOfRange(from, to) {
  const { rows } = changes.open;
  const step = Math.sign(to - from);
  const goesOn = (row) => isLine(row) && row.piece === rows[from].piece;
  let end = from;
  while (end !== to && Math.abs(end + step - from) < COMMENTS.lines && goesOn(rows[end + step])) end += step;
  return end;
}

/** Puts "+" at a row. `isMore`: the lines from where it began up to this one. */
function pointAt(to, { isMore = false, isFocused = false, isSeen = isFocused } = {}) {
  const { rows } = changes.open;
  const from = isMore ? changes.at.from : to;
  const end = endOfRange(from, to);
  changes.at = { from, to: end };
  const row = rowElement(end);
  if (!plusButton) {
    plusButton = document.createElement("button");
    plusButton.type = "button";
    plusButton.className = "chg-plus";
    plusButton.innerHTML = PLUS_ICON;
    plusButton.title = "Comment (Enter)";
  }
  const lines = linesAt(changes.at);
  const kind = { add: "added", del: "deleted", same: "" }[rows[end].kind];
  const said = from === end ? [kind, rows[end].text.trim() || "empty"].filter(Boolean).join(": ") : "";
  plusButton.setAttribute("aria-label", [`Comment on ${linesName(lines)}`, said].filter(Boolean).join(", "));
  const hadFocus = document.activeElement === plusButton;
  row.prepend(plusButton);
  document.querySelectorAll(".chg-row.is-in").forEach((one) => one.classList.remove("is-in"));
  for (let at = Math.min(from, end); from !== end && at <= Math.max(from, end); at++) rowElement(at).classList.add("is-in");
  if (!isFocused && !hadFocus) return;
  plusButton.focus({ preventScroll: true });
  if (isSeen) row.scrollIntoView({ block: "nearest", inline: "nearest" });
}

/** The next row with a line, `by` rows further, or the last one there is. */
function lineFrom(at, by) {
  const { rows } = changes.open;
  const step = Math.sign(by);
  let to = Math.max(0, Math.min(rows.length - 1, at + by));
  while (rows[to] && !isLine(rows[to])) to += step;
  if (rows[to]) return to;
  do to -= step;
  while (!isLine(rows[to]));
  return to;
}

const commentName = (one) => `${linesName(one)}${one.side === "old" ? " (deleted)" : ""}`;

function commentHtml(one, isLost) {
  const name = commentName(one);
  const place = isLost
    ? `<p class="chg-note-place">${escapeHtml(name[0].toUpperCase() + name.slice(1))}, not in this version of the file</p>
       <pre class="chg-note-quote">${escapeHtml(one.quote.join("\n"))}</pre>`
    : "";
  const frozen = commentsGoing.has(state.activeThreadId || "") ? "readonly" : "";
  return `<div class="chg-note" data-comment="${escapeHtml(one.key)}">${place}
    <textarea class="chg-field" rows="1" maxlength="${COMMENTS.chars}" ${frozen} aria-label="Comment on ${escapeHtml(name)}" title="${escapeHtml(name)}" placeholder="Comment on ${escapeHtml(name)}…">${escapeHtml(one.text)}</textarea>
    <button type="button" class="tb-icon-btn" data-comment-delete title="Delete this comment" aria-label="Delete the comment on ${escapeHtml(name)}"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg></button>
  </div>`;
}

/** Browsers without `field-sizing` get the height of a field from here. All are read, then all are written. */
function growFields(fields) {
  if (CSS.supports?.("field-sizing", "content")) return;
  fields.forEach((field) => (field.style.height = "auto"));
  const heights = fields.map((field) => field.scrollHeight + 2);
  fields.forEach((field, i) => (field.style.height = `${heights[i]}px`));
}

/** The comment that somebody is writing, so that the field can come back after a redraw. */
function writingNow() {
  const field = document.activeElement;
  const key = field?.matches?.(".chg-field") && field.closest(".chg-note")?.dataset.comment;
  return key ? { key, caret: [field.selectionStart, field.selectionEnd] } : null;
}

function goOnWriting(writing) {
  const field = writing && commentField(writing.key);
  if (!field) return;
  field.focus({ preventScroll: !field.closest("#chg-lost") });
  field.setSelectionRange(...writing.caret);
}

/** Puts the comments of the open file below their lines, and those without a line to the top. */
function placeComments(writing = writingNow()) {
  const { open } = changes;
  if (!open) return;
  document.querySelectorAll(".chg-note").forEach((box) => box.remove());
  const lost = [];
  open.comments = new Map();
  // Before the lines are there nobody knows whether a comment has lost its line.
  for (const one of open.answer ? commentsOf().items.filter(({ path }) => path === open.path) : []) {
    const place = placeOf(one);
    const block = place && Math.floor(place.to / CHANGE_ROWS);
    if (!place) lost.push(one);
    else open.comments.set(block, [...(open.comments.get(block) || []), { at: place.to, one }]);
  }
  [...document.getElementById("chg-lines").children].forEach((box, block) => {
    box.style.setProperty("--notes", open.comments.get(block)?.length || 0);
    if (!open.empty.has(block)) drawComments(block);
  });
  const top = document.getElementById("chg-lost");
  top.innerHTML = lost.map((one) => commentHtml(one, true)).join("");
  growFields([...top.querySelectorAll(".chg-field")]);
  goOnWriting(writing);
}

/** Draws the comments of a block whose rows are there. */
function drawComments(block) {
  const box = document.getElementById("chg-lines").children[block];
  // From the last one on, so that two at the same line keep their order.
  for (const { at, one } of [...(changes.open.comments.get(block) || [])].reverse()) {
    box.querySelector(`[data-row="${at}"]`).insertAdjacentHTML("afterend", commentHtml(one));
  }
  growFields([...box.querySelectorAll(".chg-field")]);
}

const commentField = (key) =>
  [...document.querySelectorAll(".chg-note")].find((box) => box.dataset.comment === key)?.querySelector(".chg-field");
const commentOfField = (field) => commentsOf().items.find(({ key }) => key === field?.closest?.(".chg-note")?.dataset.comment);

/** Opens a field for the marked lines, or goes to the one that is there. */
function writeComment() {
  const threadId = state.activeThreadId || "";
  if (commentsGoing.has(threadId)) return;
  const lines = linesAt(changes.at);
  const items = commentsOf().items.filter(({ text }) => text.trim());
  const isSame = (one) =>
    one.path === changes.open.path && ["side", "from", "to"].every((name) => one[name] === lines[name]) && placeOf(one)?.from === lines.row;
  let one = items.find(isSame);
  if (!one && items.length >= COMMENTS.count) {
    return showToast(`One message can have up to ${COMMENTS.count} comments. Send these first.`, true);
  }
  if (!one) items.push((one = { key: newRequestId(), path: changes.open.path, ...lines, text: "" }));
  keepComments(threadId, { items });
  placeComments();
  const place = placeOf(one);
  if (place) rowElement(place.to);
  const field = commentField(one.key);
  field.focus({ preventScroll: true });
  field.closest(".chg-note").scrollIntoView({ block: "nearest", inline: "nearest" });
}

/** The comment that is being written is about all lines up to this row. */
function stretchComment(one, to) {
  changes.at = placeOf(one) || changes.at;
  pointAt(to, { isMore: true });
  Object.assign(one, linesAt(changes.at));
  keepComments(state.activeThreadId || "");
  placeComments();
}

/** Ends writing: an empty comment goes, a written one is kept already. */
function endComment(field, { isDeleted = false } = {}) {
  const one = commentOfField(field);
  if (!one || commentsGoing.has(state.activeThreadId || "")) return;
  const place = placeOf(one);
  const items = commentsOf().items.filter((other) => other.text.trim() && !(isDeleted && other === one));
  keepComments(state.activeThreadId || "", { items });
  field.blur();
  paintComments();
  if (place) pointAt(place.to, { isFocused: true });
  else document.getElementById("chg-view").focus({ preventScroll: true });
}

/** All places that show comments: at the lines, in the list, in the bar and above the message box. */
function paintComments() {
  if (isChangesSeen()) placeComments();
  paintChanges();
}

function paintCommentBar() {
  const threadId = state.activeThreadId || "";
  const count = writtenComments(threadId).length;
  const { note } = commentsOf(threadId);
  const isGoing = commentsGoing.has(threadId);
  const el = (id) => document.getElementById(id);
  el("chg-send").hidden = !count && !note.trim();
  el("chg-hint").hidden = Boolean(count || note.trim()) || !changes.open?.rows.length;
  if (el("chg-general").value !== note) {
    el("chg-general").value = note;
    growFields([el("chg-general")]);
  }
  el("chg-general").readOnly = isGoing;
  el("chg-count").textContent = count ? plural(count, "comment") : "No comments yet";
  const button = el("chg-send-btn");
  const isBusy = isSessionWorking() || state.sessionState === "WAITING_APPROVAL";
  const tool = isBusy ? toolThatListens() : "";
  button.disabled = !count || isGoing;
  button.textContent = isGoing ? "Sending…" : "Send";
  button.title = tool ? `Send to ${tool} while it works` : isBusy ? "Send after this answer" : "Send all comments as one message";
  el("comments-note").hidden = !count || isChangesSeen();
  el("comments-note-text").textContent = `${plural(count, "comment")} not sent`;
}

/** Sends all comments of the open chat as one message. They stay where they are until the service has them. */
async function sendComments({ isLater = false, beside } = {}) {
  const threadId = state.activeThreadId || "";
  const items = writtenComments(threadId);
  const { note } = commentsOf(threadId);
  if (!items.length || commentsGoing.has(threadId)) return;
  const question = folderQuestions.get(threadId);
  if (question?.isMaking && question.isComments) return sendWhenReady(question);
  const prompt = commentsMessage({ items, note });
  if (prompt.length > COMMENTS.message) {
    return showToast("These comments are too long for one message. Shorten or delete some.", true);
  }
  commentsGoing.add(threadId);
  paintComments();
  try {
    await sendPrompt({ prompt, isLater, beside, comments: [...items.map(({ key, text }) => [key, text]), ["", note]] });
  } finally {
    commentsGoing.delete(threadId);
    paintComments();
  }
  if (writtenComments(threadId).length) return;
  announce("Comments sent.");
  const hadFocus = document.activeElement === document.body || document.getElementById("chg-send").contains(document.activeElement);
  if (hadFocus && isChangesSeen() && changes.open) document.getElementById("chg-view").focus({ preventScroll: true });
}

/** The message leaves the page now. Should the page end before the answer comes, its id tells the next time whether
    it arrived. */
function noteCommentsLeave(threadId, { prompt, id, to, isHandOver, comments: parts }) {
  keepComments(threadId, { sent: { prompt, id, to, isHandOver, comments: parts } });
}

/** The service has them. What was changed or written since stays. */
function dropSentComments(threadId, parts) {
  const sent = new Map(parts);
  const { items, note } = commentsOf(threadId);
  keepComments(threadId, {
    items: items.filter(({ key, text }) => sent.get(key) !== text),
    note: sent.get("") === note ? "" : note,
    sent: null,
  });
  paintComments();
}

/** A message of comments did not go out. They never left their lines, so there is only its id to remember. */
function giveCommentsBack(threadId, message, mayHaveArrived) {
  if (mayHaveArrived) noteCommentsLeave(threadId, message);
  else keepComments(threadId, { sent: null });
  paintComments();
}

/** The chat was loaded: a message of comments that is in it need not be sent again. */
function noteCommentsArrival(threadId, { messages = [], session }) {
  const { sent } = commentsOf(threadId);
  if (!sent || !messageArrived(sent.id, messages, session?.pending_queue, session?.active_task?.task_id)) return;
  dropSentComments(threadId, sent.comments);
}

/* ---------- The tab ---------- */
function changeNumbersHtml({ additions, deletions }) {
  const number = (n, sign, name) => (Number(n) > 0 ? `<span class="${name}">${sign}${Number(n).toLocaleString("en-US")}</span>` : "");
  return [number(additions, "+", "is-add"), number(deletions, "−", "is-del")].filter(Boolean).join(" ");
}

function changeRowHtml(file) {
  // Another repository in the folder is named like a folder.
  const at = file.path.replace(/\/$/, "").lastIndexOf("/");
  const count = writtenComments().filter(({ path }) => path === file.path).length;
  const kind = CHANGE_KINDS[file.kind];
  const under = file.from ? `from ${file.from}` : at > 0 ? file.path.slice(0, at) : "";
  return `<button type="button" class="preview-row chg-file" data-change="${escapeHtml(file.path)}" title="${escapeHtml(file.path)}">
    <span class="chg-file-name">${escapeHtml(file.path.slice(at + 1))}</span>
    <span class="chg-numbers">${kind ? `<span class="chg-kind">${kind}</span> ` : ""}${changeNumbersHtml(file)}</span>
    <span class="chg-file-folder">${escapeHtml(under)}</span>
    <span class="chg-file-count">${count ? plural(count, "comment") : ""}</span>
  </button>`;
}

function changeListHtml() {
  const { files, count, notes, failed, isLoading } = changes;
  const say = (text, more = "") => `<p class="preview-empty">${escapeHtml(text)}</p>${more}`;
  if (!changes.threadId) return say("Open a chat to see what it changed.");
  if (failed) return say(failed, '<button type="button" class="quiet-btn chg-again" data-changes-again>Try again</button>');
  if (isLoading && !files.length) return say("Loading…");
  const known = new Set(files.map(({ path }) => path));
  const others = [...new Set(writtenComments().map(({ path }) => path))].filter((path) => !known.has(path));
  const isAwaited = isSessionWorking() && !isRemoteChat(state.activeThread);
  // One number that is not known makes the sum unknown too.
  const sum = (name) => (files.length < count || files.some((file) => file[name] == null) ? null : files.reduce((all, file) => all + file[name], 0));
  const hidden = files.length - changes.shown;
  return [
    isAwaited ? say("Mirk looks for changes when the running answer ends.") : "",
    files.length ? `<p class="chg-sum">${plural(count, "file")} <span class="chg-numbers">${changeNumbersHtml({ additions: sum("additions"), deletions: sum("deletions") })}</span></p>` : "",
    notes.map((note) => say(note)).join(""),
    files.length || notes.length || isAwaited ? "" : say("No changes yet. Files that an answer creates, edits or deletes appear here if the project folder uses Git."),
    files.slice(0, changes.shown).map(changeRowHtml).join(""),
    hidden > 0 ? `<button type="button" class="quiet-btn chg-again" data-changes-more>Show ${plural(hidden, "more file")}</button>` : "",
    others.length ? `<h3 class="preview-group">Comments on other files</h3>${others.map((path) => changeRowHtml({ path })).join("")}` : "",
  ].join("");
}

/** Says so when "This answer" is not the newest one. */
function changesWhenHtml() {
  const answer = changes.isWhole ? null : meantAnswer();
  const goOn = '<button type="button" class="quiet-btn" data-changes-latest>Go to the latest</button>';
  if (answer?.work.by_mirk) return `<span>Mirk wrote these files.</span>${latestChange() ? goOn : ""}`;
  // A question for an approval and the notes of Mirk are no answers.
  const newest = state.messages.findLast((m) => m.role === "assistant" && !/^(gate|compact|error|restore)-/.test(m.message_id));
  const isRestored = answer && state.messages.slice(state.messages.indexOf(answer)).some(({ work }) => work?.by_mirk && !work.by_mirk.is_undone && work.by_mirk.aim !== "undo");
  const since = isRestored ? "<span>Files were restored after this answer.</span>" : "";
  if (!answer || answer === newest) return since;
  if (answer.work.task !== latestChange()) return `<span>This is an earlier answer.</span>${goOn}`;
  if (since) return since;
  const why = newest?.work?.sight === "all" ? "Git shows no changes of the newest answer." : "Mirk does not know what the newest answer changed.";
  return `<span>${why} This is an earlier one.</span>`;
}

function paintChanges() {
  const el = (id) => document.getElementById(id);
  const { open, files } = changes;
  widenDrawer();
  const { files: count = 0, sight } = changes.isWhole ? { files: changes.count, sight: changes.sight } : meantAnswer()?.work || {};
  // Some of them may be older, or there may be more: then it is no number to rely on.
  const number = !count || sight === "unsure" ? "" : ` ${count}${sight === "partly" ? "+" : ""}`;
  el("drawer-tab-changes").textContent = `Changes${number}`;
  paintCommentBar();
  if (!isChangesSeen()) return;
  el("chg-all").hidden = Boolean(open);
  el("chg-stage").hidden = !open;
  el("chg-scope").hidden = !answersWithChanges().length;
  document.querySelectorAll("[data-changes-scope]").forEach((button) => {
    const isOn = (button.dataset.changesScope === "chat") === changes.isWhole;
    button.classList.toggle("is-active", isOn);
    button.setAttribute("aria-pressed", String(isOn));
  });
  const when = changesWhenHtml();
  el("chg-when").hidden = !when;
  if (paintChanges.when !== when) el("chg-when").innerHTML = paintChanges.when = when;
  if (!open) {
    const html = changeListHtml();
    if (paintChanges.list !== html) el("chg-list").innerHTML = paintChanges.list = html;
    return;
  }
  const at = files.findIndex(({ path }) => path === open.path);
  const file = open.file;
  el("chg-name").textContent = open.path;
  el("chg-name").title = file?.from ? `${file.from} → ${open.path}` : open.path;
  el("chg-numbers").innerHTML = file ? changeNumbersHtml(file) : "";
  el("chg-place").textContent = at >= 0 && files.length > 1 ? `${at + 1} of ${files.length}` : "";
  el("chg-prev-btn").disabled = at <= 0;
  el("chg-next-btn").disabled = at < 0 || at >= files.length - 1;
  el("chg-copy-btn").disabled = !open.rows.length;
  const say = open.failed
    || (open.isLoading && !open.rows.length ? "Loading…" : "")
    || (!file ? "This file has no changes here." : "")
    || open.notes.join(" ");
  el("chg-say").hidden = !say;
  el("chg-say").textContent = say;
}

/** The open file as text, also the lines that are not drawn. */
const changedText = () =>
  changes.open.rows.map((row) => (row.kind === "head" ? `… ${row.text}` : `${SIGNS[row.kind] || " "}${row.text}`)).join("\n");

function changesKey(ev) {
  const field = ev.target.closest?.(".chg-field");
  if (field) {
    const isGeneral = field.id === "chg-general";
    if (ev.key !== "Escape" && (ev.key !== "Enter" || ev.shiftKey)) return;
    // The page would close the drawer.
    ev.stopPropagation();
    // Then the key belongs to the window that offers signs. Safari says so only with the number.
    if (ev.isComposing || ev.keyCode === 229) return;
    ev.preventDefault();
    if (!isGeneral) endComment(field);
    else if (ev.key === "Enter") sendComments({ isLater: ev.altKey });
    else field.blur();
    return;
  }
  if (!changes.open || ev.ctrlKey || ev.metaKey || ev.altKey) return;
  const { at } = changes;
  const by = { ArrowDown: 1, ArrowUp: -1, PageDown: 20, PageUp: -20, Home: -Infinity, End: Infinity }[ev.key];
  if (ev.key === "Escape") {
    ev.stopPropagation();
    if (at.from !== at.to) pointAt(at.to, { isFocused: true });
    else closeChange();
  } else if (ev.key.toLowerCase() === "n") stepFile(1);
  else if (ev.key.toLowerCase() === "p") stepFile(-1);
  else if (by && ev.target === plusButton) {
    ev.preventDefault();
    pointAt(lineFrom(at.to, by), { isMore: ev.shiftKey, isFocused: true });
  }
}

function initChanges() {
  const el = (id) => document.getElementById(id);
  const pane = el("drawer-pane-changes");
  const view = el("chg-view");
  document.addEventListener("click", (ev) => {
    const more = ev.target.closest?.("[data-changes-task]");
    if (more) openChanges(more.dataset.changesTask, more.dataset.changesPath);
  });
  pane.addEventListener("click", async (ev) => {
    const on = (what) => ev.target.closest?.(what);
    const row = on("[data-change]");
    const scope = on("[data-changes-scope]");
    if (row) openChange(row.dataset.change);
    else if (scope || on("[data-changes-latest]")) {
      Object.assign(changes, { isWhole: scope?.dataset.changesScope === "chat", picked: null, open: null, wish: null });
      loadChanges();
    } else if (on("[data-changes-again]")) loadChanges();
    else if (on("[data-changes-more]")) {
      changes.shown = Infinity;
      paintChanges();
    }
  });
  el("chg-back-btn").addEventListener("click", closeChange);
  el("chg-prev-btn").addEventListener("click", () => stepFile(-1));
  el("chg-next-btn").addEventListener("click", () => stepFile(1));
  el("chg-copy-btn").addEventListener("click", async () => {
    flashCopied(el("chg-copy-btn"), await copyTextToClipboard(changedText()));
  });
  pane.addEventListener("keydown", changesKey);
  let frame = 0;
  view.addEventListener("scroll", () => {
    frame ||= requestAnimationFrame(() => {
      frame = 0;
      drawNear();
    });
  }, { passive: true });
  new ResizeObserver(() => drawNear()).observe(view);
  /** The line under the mouse or the finger, or null. */
  const lineOf = (ev) => {
    const at = Number(ev.target.closest?.(".chg-row")?.dataset.row);
    return isLine(changes.open?.rows[at]) ? at : null;
  };
  view.addEventListener("pointermove", (ev) => {
    const at = lineOf(ev);
    // Scrolling under a mouse that stands still is no pointing.
    if (at === null || ev.pointerType === "touch" || ev.buttons || !(ev.movementX || ev.movementY)) return;
    if (changes.at.from === changes.at.to && at !== changes.at.to) pointAt(at);
  });
  view.addEventListener("mousedown", (ev) => {
    // The comment that is being written keeps the focus, and no text is marked.
    if (ev.shiftKey && lineOf(ev) !== null && writingNow()) ev.preventDefault();
  });
  view.addEventListener("click", (ev) => {
    if (ev.target.closest?.("[data-comment-delete]")) {
      endComment(ev.target.closest(".chg-note").querySelector(".chg-field"), { isDeleted: true });
      return;
    }
    const at = lineOf(ev);
    if (at === null) return;
    const writing = commentOfField(document.activeElement);
    if (ev.shiftKey && writing) stretchComment(writing, at);
    else if (ev.target.closest(".chg-plus")) writeComment();
    // Marking text to copy it ends in a click too.
    else if (String(window.getSelection?.() || "") === "") pointAt(at);
  });
  pane.addEventListener("input", (ev) => {
    const field = ev.target.closest(".chg-field");
    if (!field) return;
    const threadId = state.activeThreadId || "";
    const one = commentOfField(field);
    // Another window may have sent the comment meanwhile.
    if (!one && field.id !== "chg-general") return;
    if (one) one.text = field.value;
    keepComments(threadId, one ? {} : { note: field.value });
    growFields([field]);
    paintCommentBar();
  });
  el("chg-send").addEventListener("submit", (ev) => {
    ev.preventDefault();
    sendComments();
  });
  el("comments-note-btn").addEventListener("click", () => {
    if (state.stageTakeover) toggleImmersiveStage(false);
    setDrawerOpen(true);
    showDrawerTab.chosen = true;
    showDrawerTab("changes");
    // It may have been the chosen tab of a closed drawer.
    seeChanges();
  });
  paintChanges();
}

/* ---------- Restore files ---------- */
/** The dialog: `at` is what the service is asked for, { message }, { version } or { undo }. `also` are the files
    that may hold other changes and go back all the same. `pick` gets the choice; then nothing is written here. */
const restoring = { at: null, threadId: null, plan: null, also: new Set(), pick: null, notice: "", failed: "", isLoading: false, isWriting: false, isLong: false, ending: null, turn: 0 };
const RESTORE_AGAIN_MS = 2500;
const UNDO_DAYS = 30;

const isRestoreOpen = () => document.getElementById("restore-backdrop").classList.contains("is-open");

/** Why the files cannot go back to before the message `at`, or "". */
function whyNotRestored(at, { messages, activeThread: thread, versions = [] } = state) {
  const later = messages.slice(at + 1).filter((m) => m.role === "assistant");
  const isAnswer = ({ message_id: id = "" }) => !/^(gate|compact|error|restore)-/.test(id);
  if (thread && (thread.computer || threadOrigin(thread) !== "local")) return `Restore files works only in projects on ${HERE_NAME}.`;
  if (messages[at]?.selection_reason === READ_DURING_ANSWER) return "The agent read this while it was answering. Restore files at the message before it.";
  if (later.some(({ work }) => work?.files > 0)) return "";
  if (isSessionWorking()) return "The agent is still working. Wait until it is done, or stop it.";
  if (later.some((m) => m.work && isAnswer(m) && m.work.sight !== "all"))
    return "Mirk could not see what was changed after this message. It needs Git in the project folder and has to see the end of the answer.";
  if (later.some((m) => !m.work && isAnswer(m))) return "Mirk does not know what was changed after this message.";
  // What was replaced since can have changed files too. Only the service knows that.
  if (versions.some(({ set_aside_at: when }) => Date.parse(when) > Date.parse(messages[at]?.created_at))) return "";
  return "Git shows no changed files after this message.";
}

/** Shows at each message of the person whether files can go back. That depends on what came after it, and
    blocks that are far up are not drawn again for that. */
function showRestorable() {
  const { messages } = state;
  const isOffered = state.versions?.length > 0 || messages.some(({ work }) => work && (work.files > 0 || work.sight === "none"));
  const places = new Map(messages.map((m, at) => [m.message_id, at]));
  document.querySelectorAll("[data-restore]").forEach((btn) => {
    const at = places.get(btn.dataset.restore);
    // A message that was just sent has no id yet.
    btn.hidden = !isOffered || !btn.dataset.restore || at === undefined;
    if (btn.hidden) return;
    const why = whyNotRestored(at);
    btn.setAttribute("aria-disabled", String(Boolean(why)));
    btn.title = why || "Bring the files back to how they were before this message";
  });
}

const filesAre = (n) => `${plural(n, "file")} ${n === 1 ? "is" : "are"}`;

/** What Mirk did with files, in words. */
function filesLineText({ aim, done, planned, is_broken: isBroken, title, message_id: messageId, left = [] }) {
  const isUndo = aim === "undo";
  if (aim === "bring" || aim === "join") {
    const where = aim === "bring" ? "project" : "copy";
    const many = done < planned ? `${done} of ${planned} files` : plural(done, "file");
    if (isBroken) return `Mirk was closed while it wrote files into the ${where}. ${many} are there.`;
    return `${many} ${aim === "bring" ? "added to the project" : "of the project taken into the copy"}${left.length ? `. Not ${left[0][0]}${left.length > 1 ? ` and ${plural(left.length - 1, "more file")}` : ""}` : ""}`;
  }
  // Once it was edited, the message is not in the chat any more.
  const isHere = messageId && state.messages.some((m) => m.message_id === messageId);
  const before = isHere ? `as before "${title}"` : "as they were before";
  const how = isUndo ? (done === 1 && planned === 1 ? "back as it was" : "back as they were") : aim === "version" ? "as in this version of the chat" : before;
  if (isBroken) return `Mirk was closed while it restored files. ${done} of ${planned} are ${how}.`;
  const many = done < planned ? `${done} of ${planned} files are` : filesAre(done);
  const [first] = left;
  const more = left.length > 1 ? ` and ${plural(left.length - 1, "more file")}` : "";
  return `${isUndo ? "Undone: " : ""}${many} ${how}${first ? `. Not ${first[0]}${more}` : ""}`;
}

function filesLineHtml({ work, created_at: at }) {
  const note = work.by_mirk;
  const isOld = Date.now() - Date.parse(at) > UNDO_DAYS * 86400000;
  const canUndo = !note.is_undone && !isOld;
  const isCutShort = canUndo && note.is_broken && note.aim === "message" && note.message_id;
  const act = (what, value, words) => `<button type="button" class="work-files" ${what}="${escapeHtml(value)}">${words}</button>`;
  return `
      <div class="files-line">
        <span>${escapeHtml(filesLineText(note))}</span>
        ${act("data-changes-task", work.task, "See what changed")}
        ${isCutShort ? act("data-restore-rest", note.message_id, "Restore the rest") : ""}
        ${canUndo ? act("data-restore-undo", work.task, "Undo") : ""}
        ${note.is_undone ? "<span>Undone</span>" : ""}
      </div>`;
}

const restoreAddress = (threadId, at = {}) => `/api/v1/threads/${encodeURIComponent(threadId)}/restore?${new URLSearchParams(at)}`;

/** Writes files. Returns { done }, or { failed, code, plan } with what the service says. */
async function writeRestore(threadId, body) {
  try {
    const res = await api(restoreAddress(threadId), { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }, { patient: true });
    const said = await res.clone().json().catch(() => ({}));
    if (res.ok) return { done: said };
    return { code: said.code || "failed", plan: said.plan, failed: await responseErrorText(res, "Could not restore the files") };
  } catch (_) {
    return { code: "lost", failed: "Mirk does not answer. Open the chat again to see whether the files were restored." };
  }
}

function openRestore(at, { plan = null, notice = "", pick = null } = {}) {
  Object.assign(restoring, { at, threadId: state.activeThreadId, plan: null, also: new Set(pick?.also), pick, notice, failed: "", isLoading: false, isWriting: false, isLong: false, ending: null });
  openModal(document.getElementById("restore-backdrop"));
  if (plan) showPlanOfRestore(plan);
  else loadRestore();
}

function closeRestore() {
  restoring.turn += 1;
  clearTimeout(restoring.timer);
  closeModal(document.getElementById("restore-backdrop"));
}

async function loadRestore() {
  const turn = ++restoring.turn;
  const { threadId, at } = restoring;
  restoring.isLoading = true;
  paintRestore();
  let said;
  try {
    const res = await api(restoreAddress(threadId, at), {}, { patient: true });
    said = res.ok ? { plan: await res.json() } : { failed: await responseErrorText(res, "Could not look at the files") };
  } catch (_) {
    said = { failed: "Could not reach the Mirk service." };
  }
  if (turn !== restoring.turn) return;
  restoring.failed = said.failed || "";
  const isFirst = !restoring.plan;
  showPlanOfRestore(said.plan);
  // The list itself is not read aloud when it comes.
  const go = document.getElementById("restore-go");
  if (isFirst && restoring.plan) announce(go.hidden || go.disabled ? document.getElementById("restore-body").textContent : go.textContent);
}

function showPlanOfRestore(plan) {
  clearTimeout(restoring.timer);
  Object.assign(restoring, { plan: plan || restoring.plan, isLoading: false });
  const known = new Set(restoring.plan?.files.filter(({ doubt }) => doubt).map(({ path }) => path));
  restoring.also = new Set([...restoring.also].filter((path) => known.has(path)));
  const { ending } = restoring;
  const isEnding = ending && restoring.plan?.running.some(({ id }) => id === ending.id);
  if (!isEnding) restoring.ending = null;
  else if (Date.now() > ending.until) {
    restoring.ending = null;
    showToast(`"${ending.title}" did not stop. Try again, or ask the agent to end it.`, true);
  }
  paintRestore();
  // It goes on by itself when the other one is through.
  if (restoring.plan?.blocked_by.length || restoring.ending) restoring.timer = setTimeout(loadRestore, RESTORE_AGAIN_MS);
}

const RESTORE_KINDS = { new: "comes back", delete: "deleted" };
const RESTORE_ROWS = 100;

/** Nobody is asked to agree to a file that cannot be seen: the button shows the rest. */
function restoreRowsHtml(files, rowHtml, { isLong } = restoring) {
  const hidden = isLong ? 0 : files.length - RESTORE_ROWS;
  const rows = hidden > 0 ? files.slice(0, RESTORE_ROWS) : files;
  return `<ul class="restore-files">${rows.map(rowHtml).join("")}</ul>${hidden > 0 ? `<button type="button" class="quiet-btn restore-more" data-restore-more>Show ${plural(hidden, "more file")}</button>` : ""}`;
}

function restoreNameHtml(path) {
  const at = path.lastIndexOf("/") + 1;
  return `<span class="restore-name" title="${escapeHtml(path)}">${at ? `<span>${escapeHtml(path.slice(0, at))}</span>` : ""}${escapeHtml(path.slice(at))}</span>`;
}

/** Who works in the folder, and what the person can do about it. */
function restoreBlockerHtml({ thread_id: threadId, title, is_here: isHere, kind, id = "" }, isHoldingUp) {
  const name = `<b>${escapeHtml(title)}</b>`;
  const act = (what, words) => `<button type="button" class="quiet-btn" data-restore-act="${what}" data-thread="${escapeHtml(threadId)}" data-task="${escapeHtml(id)}">${words}</button>`;
  const [words, button] = {
    answer: isHere ? ["This chat is still working.", act("stop", "Stop it")] : [`${name} is working in this folder.`, act("open", "Open that chat")],
    ending: [isHere ? "The stopped answer is still ending." : `${name} is still ending its work in this folder.`, ""],
    agent: [`An agent is still working in the background: ${name}`, act("end", "Stop it")],
    command: [`${name} is running in this folder. It may write files again.`, restoring.ending?.id === id ? "<span>Stopping…</span>" : act("end", "Stop it")],
    outside: ["An agent is working in this chat outside Mirk. It may write files again.", ""],
  }[kind] || [`${name} is working in this folder.`, ""];
  return `<div class="restore-busy${isHoldingUp ? " is-holding" : ""}"><span>${words}</span>${button}</div>`;
}

function restoreBodyHtml() {
  const { plan, also, notice, isLoading, failed } = restoring;
  if (!plan) return isLoading ? '<p class="preview-empty">Looking at the files…</p>' : `<p class="preview-empty">${failed ? "Nothing was changed." : ""}</p>`;
  const { title, files, left, notes, blocked_by: blockers, running } = plan;
  const sure = files.filter(({ doubt }) => !doubt);
  const unsure = files.filter(({ doubt }) => doubt);
  const say = (text) => `<p class="preview-empty">${escapeHtml(text)}</p>`;
  const kind = (what) => (RESTORE_KINDS[what] ? `<span class="restore-kind is-${what}">${RESTORE_KINDS[what]}</span>` : "");
  const isUndo = Boolean(restoring.at.undo);
  const allHtml =
    unsure.length === 1
      ? '<h3 class="preview-group">1 file may hold other changes. They would be undone as well.</h3>'
      : `<label class="restore-all"><input type="checkbox" data-restore-all${unsure.every(({ path }) => also.has(path)) ? " checked" : ""}>
      <span><b>Also restore ${unsure.length} files that may hold other changes</b><span>Those changes would be undone as well.</span></span></label>`;
  // What is said below the empty list then is that there may be something.
  const nothing = notes.length
    ? "Mirk knows of no file that it can restore."
    : `The files are already ${restoring.at.message ? "as they were before this message" : "like that"}.`;
  return [
    notice ? `<p class="restore-notice" role="status">${escapeHtml(notice)}</p>` : "",
    blockers.map((one) => restoreBlockerHtml(one, true)).join(""),
    `<p class="restore-when">${isUndo ? "As they were before Mirk wrote them" : restoring.at.version ? "As they were at the end of this version" : `As before your message <b>${escapeHtml(title)}</b>`}</p>`,
    files.length || left.length ? "" : say(nothing),
    sure.length ? restoreRowsHtml(sure, ({ path, what }) => `<li>${restoreNameHtml(path)}${kind(what)}</li>`) : "",
    unsure.length
      ? allHtml + restoreRowsHtml(unsure, ({ path, what, doubt }) => `<li><label><input type="checkbox" data-restore-also="${escapeHtml(path)}"${also.has(path) ? " checked" : ""}>${restoreNameHtml(path)}${kind(what)}<span class="restore-why">${escapeHtml(doubt)}</span></label></li>`)
      : "",
    left.length
      ? `<h3 class="preview-group">${filesAre(left.length)} left as ${left.length === 1 ? "it is" : "they are"}</h3>${restoreRowsHtml(left, ({ path, words }) => `<li>${restoreNameHtml(path)}<span class="restore-why">${escapeHtml(words)}</span></li>`)}`
      : "",
    running.map((one) => restoreBlockerHtml(one, false)).join(""),
    notes.map(say).join(""),
  ].join("");
}

const filesToRestore = () => (restoring.plan?.files || []).filter(({ path, doubt }) => !doubt || restoring.also.has(path)).length;

function paintRestore() {
  const el = (id) => document.getElementById(id);
  const { plan, at, isLoading, isWriting, failed } = restoring;
  const count = filesToRestore();
  const canWrite = Boolean(plan?.files.length);
  const isUndo = Boolean(at?.undo);
  el("restore-title").textContent = isUndo ? "Undo" : "Restore files";
  const body = el("restore-body");
  const html = restoreBodyHtml();
  // Every few seconds the same again: then nobody loses the place or the focus.
  if (body._html !== html) {
    const { scrollTop } = body;
    const focused = body.contains(document.activeElement) ? Object.entries(document.activeElement.dataset)[0] : null;
    body.innerHTML = body._html = html;
    const [name, value] = focused || [];
    if (name) [...body.querySelectorAll("input, button")].find((one) => one.dataset[name] === value)?.focus({ preventScroll: true });
    body.scrollTop = scrollTop;
  }
  body.setAttribute("aria-busy", String(isLoading || isWriting));
  body.querySelectorAll("input, button").forEach((one) => (one.disabled = isWriting));
  const all = body.querySelector("[data-restore-all]");
  const unsure = (plan?.files || []).filter(({ doubt }) => doubt).length;
  if (all) all.indeterminate = restoring.also.size > 0 && restoring.also.size < unsure;
  // The same words again would be read aloud again.
  const problem = el("restore-problem");
  if (problem.textContent !== failed) problem.textContent = failed;
  const isPick = Boolean(restoring.pick);
  el("restore-safe").hidden = !canWrite || isPick;
  const go = el("restore-go");
  go.hidden = !canWrite;
  go.disabled = isWriting || !count || Boolean(plan?.blocked_by.length);
  const words = isUndo ? "Undo for" : isPick ? "Choose" : "Restore";
  go.textContent = isWriting ? (isUndo ? "Undoing…" : "Restoring…") : count ? `${words} ${plural(count, "file")}` : isUndo ? "Undo" : "Restore files";
  el("restore-cancel").textContent = canWrite ? "Cancel" : "Close";
  el("restore-cancel").disabled = isWriting;
}

async function goRestore() {
  const { threadId, at, plan, also, pick } = restoring;
  if (restoring.isWriting || !plan) return;
  clearTimeout(restoring.timer);
  if (pick) {
    closeRestore();
    return takeChoice(pick, plan, also);
  }
  const turn = ++restoring.turn;
  Object.assign(restoring, { isWriting: true, failed: "", notice: "" });
  paintRestore();
  const said = await writeRestore(threadId, { ...at, stamp: plan.stamp, also: [...also] });
  const isSeen = turn === restoring.turn;
  if (said.done) {
    if (isSeen) closeRestore();
    return tellRestored(threadId, said.done, Boolean(at.undo));
  }
  if (!isSeen) return showToast(refusalWithoutList(said, Boolean(at.undo)), true);
  restoring.isWriting = false;
  const isNews = said.code === "plan_changed" || said.code === "busy";
  Object.assign(restoring, isNews ? { notice: said.code === "busy" ? "" : said.failed } : { failed: said.failed });
  showPlanOfRestore(said.plan);
  // The button was off while it wrote, and the focus fell out of the dialog.
  if (document.activeElement && document.activeElement !== document.body) return;
  const go = document.getElementById("restore-go");
  const isOff = go.hidden || go.disabled;
  (isOff ? document.getElementById("restore-backdrop").querySelector(".restore-sheet") : go)?.focus();
}

/** What the service says with a list makes no sense where nobody sees that list. */
function refusalWithoutList({ plan, failed }, isUndo) {
  if (!plan) return failed;
  const what = isUndo ? "undone" : "restored";
  return `Nothing was ${what}: files changed in the meantime, or an agent works there. Open ${isUndo ? "Undo" : "Restore files"} again.`;
}

function tellRestored(threadId, { task, done = 0, not_done: left = [], undone }, isUndo) {
  if (undone && threadId === state.activeThreadId) {
    // That line can be far up, where the news of the chat do not reach.
    state.messages = state.messages.map((m) => (m.message_id === undone && m.work?.by_mirk ? { ...m, mark: undefined, work: { ...m.work, by_mirk: { ...m.work.by_mirk, is_undone: true } } } : m));
    renderMessages();
  }
  if (!task) return showToast("The files were already like that.");
  const more = left.length ? ` ${plural(left.length, "file")} could not be written.` : isUndo ? "" : " You can undo it at the end of the chat.";
  showToast(`${plural(done, "file")} ${isUndo ? (done === 1 ? "is back as it was" : "are back as they were") : "restored"}.${more}`, left.length > 0);
}

/** One click, as long as nothing happened to the files since. */
async function undoRestore(task, btn) {
  const threadId = state.activeThreadId;
  if (btn.disabled) return;
  btn.disabled = true;
  btn.textContent = "Undoing…";
  const said = await writeRestore(threadId, { undo: task, only_if_clean: true });
  // The line in the chat changes only when it is undone.
  Object.assign(btn, { disabled: false, textContent: "Undo" });
  if (said.done) return tellRestored(threadId, said.done, true);
  if (!said.plan || threadId !== state.activeThreadId) return showToast(refusalWithoutList(said, true), true);
  openRestore({ undo: task }, { plan: said.plan, notice: said.code === "busy" ? "" : said.failed });
}

async function actOnRestoreBlocker({ restoreAct: act, thread, task }) {
  if (act === "open") {
    closeRestore();
    return openThread(thread);
  }
  if (act === "stop") await cancelActiveTurn();
  else {
    const path = `/api/v1/threads/${encodeURIComponent(thread)}/background/${encodeURIComponent(task)}/stop`;
    const title = restoring.plan?.running.find(({ id }) => id === task)?.title;
    const res = await api(path, { method: "POST" }).catch(() => null);
    if (!res?.ok) showToast(res ? await responseErrorText(res, "It could not be stopped") : "Could not reach the Mirk service.", true);
    // It ends a moment later.
    else if (title) restoring.ending = { id: task, title, until: Date.now() + BACKGROUND_STOP_MS };
  }
  if (isRestoreOpen() && !restoring.isWriting) loadRestore();
}

function initRestore() {
  const el = (id) => document.getElementById(id);
  document.addEventListener("click", (ev) => {
    const on = (what) => ev.target.closest?.(what);
    const at = on("[data-restore]");
    const rest = on("[data-restore-rest]");
    const undo = on("[data-restore-undo]");
    if (at?.getAttribute("aria-disabled") === "true") showToast(at.title);
    else if (at) openRestore({ message: at.dataset.restore });
    else if (rest) openRestore({ message: rest.dataset.restoreRest });
    else if (undo) undoRestore(undo.dataset.restoreUndo, undo);
  });
  el("restore-backdrop").addEventListener("click", (ev) => {
    if (ev.target === ev.currentTarget) closeRestore();
  });
  el("restore-close").addEventListener("click", closeRestore);
  el("restore-cancel").addEventListener("click", closeRestore);
  el("restore-go").addEventListener("click", goRestore);
  el("restore-body").addEventListener("click", (ev) => {
    if (ev.target.closest("[data-restore-more]")) {
      restoring.isLong = true;
      return paintRestore();
    }
    const btn = ev.target.closest("[data-restore-act]");
    if (!btn) return;
    btn.disabled = true;
    actOnRestoreBlocker(btn.dataset);
  });
  el("restore-body").addEventListener("change", ({ target }) => {
    const paths = target.dataset.restoreAlso ? [target.dataset.restoreAlso] : restoring.plan.files.filter(({ doubt }) => doubt).map(({ path }) => path);
    paths.forEach((path) => restoring.also[target.checked ? "add" : "delete"](path));
    paintRestore();
  });
}

/* ---------- Files that go back together with messages ---------- */
/* A message that is edited and an earlier version that is shown have this in common: `look` is what the service
   says about them, `files` whether the files go back too (undefined until the person says so), `also` the files
   that go back although they may hold other changes, and `problem` why nothing was done. */
const NAMES_SHOWN = 3;

/** "cart.js, login.js and 3 more files". */
function namesOf(paths) {
  const shown = paths.slice(0, paths.length > NAMES_SHOWN + 1 ? NAMES_SHOWN : paths.length);
  const names = shown.map((path) => `<b title="${escapeHtml(path)}">${escapeHtml(path.split("/").at(-1))}</b>`);
  const more = paths.length - shown.length;
  if (more) return `${names.join(", ")} and ${plural(more, "more file")}`;
  return names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)}` : names.join("");
}

/** Whether the files can go back, whether they do as it is now, and the words for it. */
function filesToo({ look, also, files, isLive }) {
  const stay = "The files stay as they are now.";
  const no = (words = "") => ({ can: false, isOn: false, words });
  const { plan, no_plan: why } = look || {};
  if (!look || (!plan && !why)) return no();
  if (!plan) return no(`${stay} ${escapeHtml(why)}`);
  const other = plan.blocked_by.find(({ is_here: isHere }) => !isHere);
  const unsure = plan.files.filter(({ doubt, path }) => doubt && !also.has(path));
  const back = plan.files.filter((file) => !unsure.includes(file)).map(({ path }) => path);
  const told = (plan.notes || []).map((note) => ` ${escapeHtml(note)}`).join("");
  if (!isLive && !plan.files.length) {
    const [first] = plan.left;
    if (first) return no(`${stay} ${namesOf([first.path])}: ${escapeHtml(first.words)}`);
    // Not without a word when Mirk does not know all of it.
    return no(told && `${stay}${told}`);
  }
  if (other) return no(`<b>${escapeHtml(other.title)}</b> is working in this folder, so the files cannot go back now.`);
  // While an answer runs, nobody knows all files yet. The service looks again, and writes only if all is clear.
  if (isLive) {
    const isOn = files ?? true;
    return { can: true, isOn, words: isOn ? "Mirk looks at them when the answer has stopped." : stay };
  }
  const isOn = files ?? (!unsure.length && !plan.left.length);
  const doubts = unsure.length ? ` ${plural(unsure.length, "file")} may hold other changes${isOn ? ` and ${unsure.length === 1 ? "stays as it is" : "stay as they are"}` : ""}.` : "";
  const left = plan.left.length ? ` ${plural(plan.left.length, "file")} cannot go back.` : "";
  const names = back.length ? `${namesOf(back)}.` : "";
  return { can: true, isOn, canChoose: Boolean(unsure.length || also.size), words: `${isOn ? names : stay}${doubts}${left}${isOn ? told : ""}` };
}

function filesTooHtml(one) {
  const { can, isOn, canChoose, words } = filesToo(one);
  if (!can) return words ? `<p>${words}</p>` : "";
  return `
      <div class="files-too">
        <button type="button" role="switch" class="apple-switch${isOn ? " is-on" : ""}" aria-checked="${isOn}" aria-label="Also restore the files" data-files-too></button>
        <div><strong>Also restore the files</strong><p>${words}</p></div>
        ${canChoose ? '<button type="button" class="quiet-btn" data-files-choose>Choose files…</button>' : ""}
      </div>`;
}

/** The others in the folder are through, so what was refused for them is not true any more. */
function noteFreed(one, plan) {
  // The chat's own answer is stopped for it, and holds up nothing.
  const isFree = plan && !plan.blocked_by.some(({ is_here: isHere, kind }) => !isHere || kind !== "answer");
  if (isFree && one.problem === one.heldOff) one.problem = "";
}

/** What the service is told about the files: `null` leaves them alone. */
function filesTooBody(one) {
  if (!filesToo(one).isOn) return null;
  if (one.isLive) return {};
  const { stamp, files } = one.look.plan;
  // All of them may stay as they are, and the words beside the switch say so.
  return files.some(({ doubt, path }) => !doubt || one.also.has(path)) ? { stamp, also: [...one.also] } : null;
}

const endsHtml = ({ ends = [] } = {}) => (ends.length ? `<p>This also ends what was left running here: ${ends.map(escapeHtml).join(", ")}.</p>` : "");

/** The choice that was made in the dialog. */
function takeChoice(one, plan, also) {
  one.look = { ...one.look, plan };
  Object.assign(one, { also: new Set(also), files: true });
  one.paint();
  one.el.querySelector("[data-go]")?.focus({ preventScroll: true });
}

/** Why the service did nothing. It can bring a newer list of the files, and then the person decides again. */
async function takeRefusal(one, res, fallback) {
  const said = (await res.clone().json().catch(() => null)) || {};
  one.problem = await responseErrorText(res, fallback);
  one.heldOff = said.code === "busy" ? one.problem : "";
  if (!said.plan) return false;
  one.look = { ...one.look, plan: said.plan, no_plan: null };
  Object.assign(one, { files: true, isLive: false });
  const known = new Set(said.plan.files.filter(({ doubt }) => doubt).map(({ path }) => path));
  one.also = new Set([...one.also].filter((path) => known.has(path)));
  return true;
}

/** Writes only what is different, so that nothing is read aloud twice and no focus is lost. */
function writeHtml(el, html) {
  if (!el || el._html === html) return;
  const [name, value] = (el.contains(document.activeElement) && Object.entries(document.activeElement.dataset)[0]) || [];
  el.innerHTML = el._html = html;
  if (!name) return;
  const alike = [...el.querySelectorAll("button")].filter((one) => name in one.dataset && !one.disabled);
  (alike.find((one) => one.dataset[name] === value) || alike[0])?.focus({ preventScroll: true });
}

function writeText(el, text) {
  if (el && el.textContent !== text) el.textContent = text;
}

/* ---------- Edit a message and send it again ---------- */
/** Chat id -> its message that is being edited. */
const editing = new Map();
/** Message id -> what was written in its box when Escape closed it. */
const closedEdits = new Map();

/** Chats that began elsewhere are not Mirk's to change. */
const canEditMessage = (m) =>
  Boolean(m.message_id) && !isRemoteChat(state.activeThread || {}) && !isRemoteCopy(state.activeThread) && m.planning?.is !== "started" && m.selection_reason !== READ_DURING_ANSWER;

const editText = (edit) => edit.el.querySelector("[data-edit-text]");
const isEdited = (edit) => editText(edit).value.trim() !== edit.was.trim() || edit.pictures.length !== edit.had;
const isChatBusy = () => isSessionWorking() || state.sessionState === "WAITING_APPROVAL";

function openEdit(id) {
  const threadId = state.activeThreadId;
  const message = state.messages.find((m) => m.message_id === id);
  if (!message) return;
  const open = editing.get(threadId);
  if (open && open.id !== id && (isEdited(open) || open.isSending)) {
    // It can stand in the part of a long chat that is not drawn.
    messageElement(state.messages.findIndex((m) => m.message_id === open.id));
    open.el.scrollIntoView({ block: "center" });
    editText(open).focus({ preventScroll: true });
    return showToast("Send or cancel this message first.", true);
  }
  if (open && open.id !== id) closeEdit(open);
  const edit = open?.id === id ? open : newEdit(threadId, message);
  const text = editText(edit);
  // An answer that is being written does not push it out of sight.
  chatEnd.isFollowed = false;
  placeEdit();
  text.focus({ preventScroll: true });
  text.setSelectionRange?.(text.value.length, text.value.length);
}

function newEdit(threadId, { message_id: id, content, pictures, planning }) {
  const el = document.createElement("div");
  const askedForPlan = planning?.is === "asked";
  const edit = { threadId, id, el, was: content || "", had: pictures?.length || 0, pictures: [...(pictures || [])], askedForPlan };
  // Like the model and the access, the switch in the message box counts for this message too.
  edit.isPlan = askedForPlan || (state.planFirst === true && isPlannedHere());
  Object.assign(edit, { look: null, files: undefined, also: new Set(), problem: "", isLive: false, isLoading: false, isSending: false, sent: null, turn: 0 });
  edit.paint = () => paintEdit(edit);
  el.className = "msg-edit";
  el.setAttribute("role", "group");
  el.setAttribute("aria-label", "Edit your message");
  el.innerHTML = `
      <div class="pictures" data-edit-pictures></div>
      <textarea class="composer-textarea" rows="1" aria-label="Your message" data-edit-text></textarea>
      <div class="msg-edit-notes" data-edit-notes></div>
      <div data-edit-folder></div>
      <p class="msg-edit-problem" role="alert" data-edit-problem></p>
      <div class="msg-edit-foot">
        <button type="button" class="quiet-btn" data-edit-cancel>Cancel</button>
        <button type="button" class="quiet-btn is-solid" data-go>Send</button>
      </div>`;
  const text = editText(edit);
  text.value = closedEdits.get(id) ?? edit.was;
  closedEdits.delete(id);
  text.addEventListener("input", () => {
    growComposer(text);
    paintEdit(edit);
  });
  el.addEventListener("keydown", (ev) => {
    if (ev.isComposing || ev.keyCode === 229) return;
    if (ev.key === "Escape") {
      ev.preventDefault();
      // Otherwise it would also close what is open elsewhere.
      ev.stopPropagation();
      if (edit.isSending) return;
      if (isEdited(edit)) closedEdits.set(id, text.value);
      closeEdit(edit, { isBack: true });
    } else if (isSendKey(ev) && ev.target === text) {
      ev.preventDefault();
      sendEdit(edit);
    }
  });
  el.addEventListener("click", (ev) => {
    const on = (what) => ev.target.closest?.(what);
    if (on("[data-edit-cancel]")) return closeEdit(edit, { isBack: true });
    if (on("[data-go]")) return sendEdit(edit);
    if (on("[data-folder-act]")) return answerFolderQuestion(edit.question, on("[data-folder-act]").dataset);
    if (actOnFilesToo(edit, on, { message: id })) return;
    if (on("[data-edit-plan]")) {
      Object.assign(edit, { isPlan: !edit.isPlan, problem: "" });
      return paintEdit(edit);
    }
    const picture = on("[data-picture-remove]");
    if (!picture) return;
    // It is none of the message box.
    ev.stopPropagation();
    edit.pictures = edit.pictures.filter((name) => name !== picture.dataset.pictureRemove);
    paintEdit(edit);
    text.focus({ preventScroll: true });
  });
  editing.set(threadId, edit);
  loadEdit(edit);
  return edit;
}

/** The switch and the button for the files. Returns whether it was one of them. */
function actOnFilesToo(one, on, at) {
  if (on("[data-files-choose]")) openRestore(at, { plan: one.look.plan, pick: one });
  else if (on("[data-files-too]")) {
    one.files = !filesToo(one).isOn;
    one.problem = "";
    one.paint();
  } else return false;
  return true;
}

function closeEdit(edit, { isBack = false } = {}) {
  clearTimeout(edit.timer);
  edit.turn += 1;
  if (editing.get(edit.threadId) === edit) editing.delete(edit.threadId);
  edit.el.remove();
  const place = messagePlace(edit.id);
  place?.classList.remove("is-edited");
  if (isBack) (place?.querySelector("[data-edit-message]") || document.getElementById("composer-input"))?.focus({ preventScroll: true });
}

const editAddress = ({ threadId, id }) => `/api/v1/threads/${encodeURIComponent(threadId)}/messages/${encodeURIComponent(id)}/correct`;

/** What would come with it: the messages below, the files, and programs that still run. */
async function loadEdit(edit) {
  clearTimeout(edit.timer);
  const turn = ++edit.turn;
  Object.assign(edit, { isLoading: true, wasBusy: isChatBusy(), timer: 0 });
  const res = await api(editAddress(edit), {}, { patient: true }).catch(() => null);
  const look = res?.ok ? await res.json().catch(() => null) : null;
  const why = look ? "" : await responseErrorText(res, "Mirk could not look at what comes after this message");
  if (turn !== edit.turn || editing.get(edit.threadId) !== edit) return;
  edit.isLoading = false;
  if (!look) edit.problem = why;
  else {
    noteFreed(edit, look.plan);
    Object.assign(edit, { look, isLive: look.is_working });
    const known = new Set(look.plan?.files.filter(({ doubt }) => doubt).map(({ path }) => path));
    edit.also = new Set([...edit.also].filter((path) => known.has(path)));
  }
  if (edit.threadId === state.activeThreadId) paintEdit(edit);
}

/** Whether it only asks for a plan. Without a plan anywhere near, nobody has to think about that. */
function editPlanHtml({ askedForPlan, isPlan }) {
  if (!askedForPlan && !isPlan && !plansFirst()) return "";
  return `
      <div class="files-too">
        <button type="button" role="switch" class="apple-switch${isPlan ? " is-on" : ""}" aria-checked="${isPlan}" aria-label="Plan first" data-edit-plan></button>
        <div><strong>Plan first</strong><p>${isPlan ? "This only makes a plan. The work begins when you start it." : "The work begins at once."}</p></div>
      </div>`;
}

/** What happens to the rest of the chat. */
function editNotesHtml(edit) {
  const { look, isLive } = edit;
  const plan = editPlanHtml(edit);
  if (!look) return `${plan}<p>${edit.isLoading ? "Looking at what comes after it…" : "The files stay as they are now."}</p>`;
  const n = look.replaces;
  const below = n === 1 ? "the message below" : `the ${n} messages below`;
  const rest = isLive
    ? `The running answer is stopped. ${n ? `It and ${below} stay` : "What is there of it stays"} as an earlier version.`
    : n
      ? `${below[0].toUpperCase()}${below.slice(1)} ${n === 1 ? "is replaced. It stays" : "are replaced. They stay"} as an earlier version.`
      : "";
  return `${plan}${filesTooHtml(edit)}${rest && `<p>${rest}</p>`}${endsHtml(look)}`;
}

function paintEdit(edit) {
  const { el, look, isSending } = edit;
  const on = (what) => el.querySelector(what);
  const text = editText(edit);
  const isBusy = isChatBusy();
  // Nothing is stopped without the button saying so.
  if (isBusy && !isSending) edit.isLive = true;
  // The answer has ended or begun since.
  if (look && !edit.isLoading && !isSending && isBusy !== edit.wasBusy) loadEdit(edit);
  const pictures = on("[data-edit-pictures]");
  pictures.hidden = !edit.pictures.length;
  writeHtml(pictures, edit.pictures.map((name, i) => pictureHtml(name, i, true)).join(""));
  showPictures(pictures);
  writeHtml(on("[data-edit-notes]"), editNotesHtml(edit));
  writeText(on("[data-edit-problem]"), edit.problem);
  writeHtml(on("[data-edit-folder]"), edit.question ? folderQuestionHtml(edit.question) : "");
  const go = on("[data-go]");
  writeText(go, isSending ? (edit.isLive ? "Stopping…" : "Sending…") : edit.isLive ? "Stop and send" : "Send");
  go.disabled = !canSendEdit(edit);
  text.readOnly = isSending;
  el.setAttribute("aria-busy", String(isSending));
  el.querySelectorAll("[data-edit-cancel], [data-edit-plan], [data-files-too], [data-files-choose], [data-picture-remove]").forEach((btn) => (btn.disabled = isSending));
  // It goes on by itself when another chat is through, or when the stopped answer has ended.
  const blockers = look?.plan?.blocked_by || [];
  const isHeldUp = blockers.some(({ is_here: isHere }) => !isHere) || (!isBusy && (look?.is_working || blockers.length > 0));
  if (isHeldUp && !edit.isLoading && !isSending)
    edit.timer ||= setTimeout(() => {
      edit.timer = 0;
      if (edit.threadId === state.activeThreadId) loadEdit(edit);
    }, RESTORE_AGAIN_MS);
}

/** Not before the person could see what happens to the files. */
const canSendEdit = (edit) => !edit.isSending && !edit.question?.isMaking && !(edit.isLoading && !edit.look) && Boolean(editText(edit).value.trim() || edit.pictures.length);

/** Where a message of the person is drawn. */
function messagePlace(id) {
  return [...document.querySelectorAll("#chat-scroller .msg-user-wrap")].find((place) => place.dataset.message === id);
}

/** Puts the open message to its place, which may have been drawn anew. */
function placeEdit() {
  const edit = editing.get(state.activeThreadId);
  if (!edit) return;
  if (!edit.isSending && !state.messages.some((m) => m.message_id === edit.id)) return takeEditBack(edit);
  const place = messagePlace(edit.id);
  if (place && edit.el.parentElement !== place) {
    place.classList.add("is-edited");
    place.prepend(edit.el);
    growComposer(editText(edit));
  }
  paintEdit(edit);
}

/** The message is not in the chat any more, so its box has no place. */
function takeEditBack(edit) {
  const isOwn = edit.sent && messageArrived(edit.sent.id);
  const prompt = editText(edit).value.trim();
  const isLost = !isOwn && isEdited(edit) && prompt;
  closeEdit(edit);
  if (!isLost) return;
  const pictures = edit.pictures.map((name) => ({ key: name, name, in: edit.threadId }));
  giveBack(edit.threadId, { prompt, pictures, ...(edit.isPlan && { planFirst: true }) });
  showToast("The message that you were editing was replaced. Your text is in the message box.", true);
}

/** `beside`: what the person wants while another chat works in the folder. */
async function sendEdit(edit, beside = edit.question ? "wait" : "ask") {
  const { threadId, id } = edit;
  if (edit.question?.isMaking) return sendWhenReady(edit.question);
  const text = editText(edit).value.trim();
  if (!canSendEdit(edit)) return;
  // An "ok" below a plan starts that one, which every model can do. The service knows the words.
  const earlier = state.messages.slice(0, Math.max(0, state.messages.findIndex((m) => m.message_id === id)));
  if (edit.isPlan && whyNoPlan() && !earlier.some((m) => m.plan_state)) {
    edit.problem = `${whyNoPlan()}, or turn Plan first off.`;
    return paintEdit(edit);
  }
  const prompt = text || (edit.pictures.length > 1 ? "Look at the pictures." : "Look at the picture.");
  const body = {
    prompt,
    model_override: modelFor(threadId),
    ...messageSettings(),
    ...(edit.pictures.length && { pictures: edit.pictures }),
    ...(edit.isPlan && { plan_first: true }),
    stop: isChatBusy() || edit.isLive,
    files: filesTooBody(edit),
    beside,
  };
  // The same again is the same message: it can have arrived although no answer came.
  const key = JSON.stringify(body);
  if (edit.sent?.key !== key) edit.sent = { key, id: newRequestId() };
  Object.assign(edit, { isSending: true, problem: "", question: null, turn: edit.turn + 1, isLoading: false });
  paintEdit(edit);
  const headers = { "Content-Type": "application/json" };
  const res = await api(editAddress(edit), { method: "POST", headers, body: key }, { id: edit.sent.id, patient: true }).catch(() => null);
  const data = res?.ok ? await res.json().catch(() => null) : null;
  let isNewer = false;
  if (res && !res.ok) {
    edit.sent = null;
    isNewer = await takeRefusal(edit, res, "The message was not sent");
    const said = await res.clone().json().catch(() => null);
    if (said?.code === "folder_busy") {
      edit.question = folderQuestion(threadId, said, {
        again: (how) => sendEdit(edit, how),
        words: () => prompt,
        isThere: () => editing.get(threadId) === edit,
        inBox: () => [editText(edit).value.trim(), ...edit.pictures].join("\n"),
        drop: () => ((edit.question = null), paintEdit(edit)),
        focus: () => editText(edit).focus({ preventScroll: true }),
        paint: () => threadId === state.activeThreadId && paintEdit(edit),
      });
      if (threadId === state.activeThreadId) edit.problem = "";
    }
  } else if (!data) edit.problem = "Could not reach the Mirk service. Try again.";
  edit.isSending = false;
  const isOpen = threadId === state.activeThreadId;
  if (!data) {
    if (!isOpen) return edit.question ? tellOfChat(threadId, NOT_SENT, true) : showToast(edit.problem, true);
    // The answer can be stopped all the same.
    edit.wasBusy = isNewer ? isChatBusy() : undefined;
    paintEdit(edit);
    editText(edit).focus({ preventScroll: true });
    return refreshActiveChat(state.activeSessionId);
  }
  closeEdit(edit);
  loadFoldersAndThreads(false);
  // An answer was stopped for it, so nobody could say this before.
  const unknown = data.files_back
    ? "There may be more changed files: Mirk could not follow one of the answers completely."
    : "No files were restored: Mirk does not know all that was changed after this message.";
  if (data.files_unknown) tellOfChat(threadId, unknown, true);
  if (!isOpen) return;
  const at = state.messages.findIndex((m) => m.message_id === id);
  const shown = { message_id: `user-${data.task_id}`, role: "user", content: prompt, ...(edit.pictures.length && { pictures: edit.pictures }), ...(edit.isPlan && { planning: { is: "asked" } }) };
  state.messages = [...(at < 0 ? state.messages : state.messages.slice(0, at)), shown];
  toldOfTurn += 1;
  stageOnPromptSent(prompt, false);
  noteTurnBegins();
  updateSessionPill("EXECUTING");
  chatEnd.isFollowed = true;
  renderMessages();
  document.getElementById("composer-input")?.focus({ preventScroll: true });
  announce("Sent. What came after it stays as an earlier version.");
  refreshActiveChat(state.activeSessionId);
}

/* ---------- Earlier versions of a chat ---------- */
/** Message id -> the line above it that tells of what stood there before. */
const versionLines = new Map();

function placeVersions() {
  const all = new Map();
  for (const version of state.versions) all.set(version.at, [...(all.get(version.at) || []), version]);
  for (const [at, line] of versionLines) {
    if (all.has(at)) continue;
    line.el.remove();
    versionLines.delete(at);
  }
  for (const [at, versions] of all) {
    const line = versionLines.get(at) || newVersionLine(at);
    const shown = line.versions?.[line.nr]?.id;
    const nr = versions.findIndex(({ id }) => id === shown);
    // The newest one is what the person had a moment ago.
    line.nr = nr < 0 || !line.isOpen ? newestOf(versions) : nr;
    line.versions = versions;
    if (nr < 0 && line.isOpen) closeVersions(line);
    const place = messagePlace(at);
    if (place && line.el.parentElement !== place) place.prepend(line.el);
    paintVersions(line);
  }
}

const newestOf = (versions) => versions.reduce((best, { set_aside_at: when }, i) => (when > versions[best].set_aside_at ? i : best), 0);

function newVersionLine(at) {
  const el = document.createElement("div");
  const line = { at, el, threadId: state.activeThreadId, versions: [], nr: 0, isOpen: false, look: null, files: undefined, also: new Set(), problem: "", isLive: false, isBusy: false, isStale: false, wasStale: false, isLooking: false, timer: 0, turn: 0 };
  line.paint = () => paintVersions(line);
  el.className = "versions";
  el.addEventListener("click", ({ target }) => {
    const on = (what) => target.closest?.(what);
    const step = on("[data-version-step]");
    if (on("[data-version-show]")) {
      if (line.isOpen) closeVersions(line);
      else loadVersion(line);
    } else if (step) {
      line.nr += Number(step.dataset.versionStep);
      loadVersion(line);
    } else if (on("[data-version-again]")) loadVersion(line);
    else if (on("[data-go]")) useVersion(line);
    else actOnFilesToo(line, on, { version: line.versions[line.nr].id });
  });
  versionLines.set(at, line);
  return line;
}

function resetVersions(line) {
  clearTimeout(line.timer);
  Object.assign(line, { isOpen: false, look: null, files: undefined, also: new Set(), problem: "", isStale: false, isLooking: false, timer: 0, turn: line.turn + 1 });
}

function closeVersions(line) {
  resetVersions(line);
  paintVersions(line);
}

const versionAddress = ({ threadId, versions, nr }) => `/api/v1/threads/${encodeURIComponent(threadId)}/versions/${encodeURIComponent(versions[nr].id)}`;

async function loadVersion(line) {
  // It is drawn once, so that the focus stays on the button for the next one.
  resetVersions(line);
  line.isOpen = true;
  chatEnd.isFollowed = false;
  await lookAtVersion(line);
}

/** What is in the version, and what would happen to the files. Again when an answer has ended, which can have
    changed them. What the person reads and has chosen stays. */
async function lookAtVersion(line) {
  clearTimeout(line.timer);
  const turn = ++line.turn;
  Object.assign(line, { isLooking: true, wasStale: line.isStale, isStale: false, filesThen: filesOf(state.messages), timer: 0 });
  paintVersions(line);
  const { id } = line.versions[line.nr];
  const get = (path) => api(path, {}, { patient: true }).catch(() => null);
  const [res, files] = await Promise.all([get(versionAddress(line)), get(restoreAddress(line.threadId, { version: id }))]);
  const version = res?.ok ? await res.json().catch(() => null) : null;
  const plan = files?.ok ? await files.json().catch(() => null) : null;
  const why = plan ? null : await responseErrorText(files, "Mirk could not look at the files");
  if (turn !== line.turn) return;
  noteFreed(line, plan);
  const { messages = version?.messages, ends } = line.look || {};
  line.look = { messages, ends: version?.ends || ends, plan, no_plan: why };
  const known = new Set(plan?.files.filter(({ doubt }) => doubt).map(({ path }) => path));
  line.also = new Set([...line.also].filter((path) => known.has(path)));
  line.isLooking = false;
  paintVersions(line);
}

/** An open version looks again after an answer, and until another chat is through with the files. */
function followVersion(line) {
  const isShown = () => line.isOpen && line.threadId === state.activeThreadId && versionLines.get(line.at) === line;
  const canLook = () => isShown() && line.look?.messages && !line.isBusy && !line.isLooking && !isChatBusy();
  if (!canLook()) return;
  if (line.isStale) lookAtVersion(line);
  else if (line.look.plan?.blocked_by.length)
    line.timer ||= setTimeout(() => {
      line.timer = 0;
      if (canLook()) lookAtVersion(line);
    }, RESTORE_AGAIN_MS);
}

const versionMessageHtml = (m) =>
  m.role === "user"
    ? `<div class="earlier-user">${userTextHtml(m.content || "")}</div>`
    : `<div class="earlier-answer"><span>${escapeHtml(m.model_name || "Mirk")}</span>${m.work?.by_mirk ? escapeHtml(filesLineText(m.work.by_mirk)) : cachedMessageMarkdown(m.content || "")}</div>`;

function versionsHtml(line) {
  const { versions, nr, isOpen, look, problem, isBusy } = line;
  const many = versions.length;
  const { messages: count, set_aside_at: when } = versions[nr];
  const words = many > 1 ? `${many} earlier versions` : `Earlier version · ${plural(count, "message")}`;
  const toggle = `<button type="button" class="work-toggle" data-version-show aria-expanded="${isOpen}">${words}</button>`;
  if (!isOpen) return toggle;
  const step = (by, name, sign) => `<button type="button" class="msg-act" data-version-step="${by}" aria-label="${name}"${versions[nr + by] && !isBusy ? "" : " disabled"}>${sign}</button>`;
  const steps = many > 1 ? `${step(-1, "The version before", "‹")}<span>${nr + 1} of ${many}</span>${step(1, "The next version", "›")}` : "";
  const shown = !look
    ? '<p class="preview-empty">Loading…</p>'
    : look.messages
      ? `<div class="earlier-messages" tabindex="0" role="group" aria-label="Messages of this version">${look.messages.map(versionMessageHtml).join("")}</div>`
      : '<p class="preview-empty">This version could not be loaded. <button type="button" class="quiet-btn" data-version-again>Try again</button></p>';
  const canUse = Boolean(look?.messages) && !isBusy;
  const isOld = canUse && (line.isStale || (line.isLooking && line.wasStale));
  const why = isChatBusy() ? "Wait for the answer, or stop it first." : isOld ? "Looking at the files…" : "";
  return `${toggle}
      <div class="earlier-version">
        <div class="earlier-head">${steps}<span class="earlier-when">${escapeHtml(joined(formatResetTime(Date.parse(when) / 1000), plural(count, "message")))}</span></div>
        ${shown}
        ${look?.messages ? `<div class="msg-edit-notes">${filesTooHtml(line)}<p>The messages that are here now stay as an earlier version.</p>${endsHtml(look)}</div>` : ""}
        <p class="msg-edit-problem" role="alert">${escapeHtml(problem)}</p>
        <div class="msg-edit-foot">${why ? `<span>${why}</span>` : ""}<button type="button" class="quiet-btn is-solid" data-go${canUse && !why ? "" : " disabled"}>${isBusy ? "One moment…" : "Use this version"}</button></div>
      </div>`;
}

function paintVersions(line) {
  // The list of the files does not know what this answer does, nor what was restored since.
  if (line.isOpen && (isChatBusy() || (line.look && line.filesThen !== filesOf(state.messages)))) line.isStale = true;
  const list = () => line.el.querySelector(".earlier-messages");
  const top = line.look?.messages && line.look.messages === line.drawn ? list()?.scrollTop : 0;
  writeHtml(line.el, versionsHtml(line));
  line.drawn = line.look?.messages;
  if (top) list().scrollTop = top;
  followVersion(line);
}

/** The chat goes on from that version. What is there now takes its place among the earlier ones. */
async function useVersion(line) {
  if (line.isBusy || isChatBusy()) return;
  // Its button cannot keep the focus while it is off.
  const hasFocus = line.el.contains(document.activeElement);
  Object.assign(line, { isBusy: true, problem: "" });
  paintVersions(line);
  const headers = { "Content-Type": "application/json" };
  const body = JSON.stringify({ files: filesTooBody(line) });
  const res = await api(`${versionAddress(line)}/use`, { method: "POST", headers, body }, { patient: true }).catch(() => null);
  line.isBusy = false;
  if (res?.ok) {
    closeVersions(line);
    loadFoldersAndThreads(false);
    if (line.threadId !== state.activeThreadId) return;
    announce("This version is the chat now.");
    if (hasFocus) document.getElementById("composer-input")?.focus({ preventScroll: true });
  } else if (res) await takeRefusal(line, res, "This version cannot be used");
  // It can have worked, and then the chat shows it.
  else line.problem = "Could not reach the Mirk service.";
  paintVersions(line);
  if (line.threadId !== state.activeThreadId) return void (line.problem && showToast(line.problem, true));
  if (hasFocus && line.problem) line.el.querySelector("[data-go]")?.focus({ preventScroll: true });
  refreshActiveChat(state.activeSessionId);
}

function initEdit() {
  document.addEventListener("click", (ev) => {
    const btn = ev.target.closest?.("[data-edit-message]");
    if (btn) openEdit(btn.dataset.editMessage);
  });
}

/* ---------- Send Message ---------- */
/** Whether the daemon has the message that was sent with this id: said, at work or in the queue. */
function messageArrived(id, messages = state.messages, queue = state.pendingQueue, working = applyThreadPayload._task) {
  return hasTask(`t-${id}`, messages, queue, working);
}

const hasTask = (taskId, messages, queue, working) =>
  working === taskId ||
  Boolean(queue?.some((q) => q.task_id === taskId)) ||
  messages.some((m) => m.message_id === `user-${taskId}`);

/** Mirk sends nothing to a session whose page is shown: the answer, or the message if Claude refuses
    it, would end up out of sight. */
/** The chosen model. Another chat, on another computer, can be open by now. */
function modelFor(threadId) {
  const pinned = threadId === state.activeThreadId ? state.modelOverride : pinnedModel(computerOfChat(threadId));
  return pinned === "auto" ? null : pinned;
}

/** What is chosen below the message box. */
const messageSettings = () => ({
  effort_override: state.effortOverride === "auto" ? null : state.effortOverride,
  arbiter_mode: state.arbiterMode,
  token_saver: state.tokenSaver,
  auto_finish: Boolean(state.autoFinish),
  permission_mode: state.permissionMode || "auto_edit",
});

/** Nothing is known of the new turn yet. */
function noteTurnBegins() {
  state.turnBeganAt = Date.now();
  setTimeout(scheduleLivePendingDom, 45500);
  Object.assign(state, { liveStageSource: null, liveStagePhase: null, liveStageDetail: null, liveStageModel: null, liveStreamDraft: null });
}

function isWrittenOnItsPage() {
  if (sessionPage.shown) showToast("Write to this session on Claude's page.");
  return sessionPage.shown;
}

/**
 * Sends the message box, or `opts.prompt` from a button: that one leaves what is typed in the
 * box, and the skills picked for it, alone.
 */
async function sendPrompt(opts = {}) {
  const input = document.getElementById("composer-input");
  const fromBox = !opts.prompt;
  const question = folderQuestions.get(state.activeThreadId || "");
  if (question?.isMaking) {
    if (fromBox && question.isFromBox) return sendWhenReady(question);
    return showToast("Mirk is making the copy. Send this when it is ready.", true);
  }
  const beside = opts.beside || (fromBox && question?.isFromBox ? "wait" : "ask");
  if (fromBox && picturesComing) {
    // A picture that was added a moment ago belongs to this message.
    const here = state.activeThreadId || "";
    await picturesComing;
    if (here !== (state.activeThreadId || "")) {
      return showToast("Another chat opened first, so nothing was sent. Your message waits in the box of its chat.", true);
    }
  }
  const text = (opts.prompt || input?.value || "").trim();
  // That one is for Mirk, so the pictures wait for the next message.
  const takesPictures = fromBox && text.toLowerCase() !== "/compact";
  const inBox = takesPictures ? boxPictures.get(state.activeThreadId || "") || [] : [];
  const prompt = text || (inBox.length > 1 ? "Look at the pictures." : inBox.length ? "Look at the picture." : "");
  if (!prompt) return;
  if (inBox.length > PICTURES.count) {
    return showToast(`A message can have up to ${PICTURES.count} pictures. Remove ${inBox.length - PICTURES.count} first.`, true);
  }
  if (isWrittenOnItsPage()) return;
  if (inBox.length && !canSeePictures()) return;
  // Only the box has that switch. Others send work.
  const chosen = state.planFirst;
  const planFirst = takesPictures && plansFirst();
  // An "ok" to the plan starts the work. The service knows the words, and refuses what would change the plan.
  if (planFirst && whyNoPlan() && !planWaits()) return showToast(`${whyNoPlan()}, or turn Plan first off.`, true);
  writesWithoutChat();

  const alreadyBusy = isSessionWorking();
  let key = state.activeThreadId || "";
  // A second Enter while the first message is still creating the chat would create another one.
  if (!key && state.inFlight.get("")) return;
  // It was written for the chat that is about to open. If that fails, it stays in the box.
  if (fromBox && leaving?.from === key && input.value !== leaving.prompt) {
    const { prompt: before, opening, planFirst: switchBefore } = leaving;
    const written = input.value.startsWith(before) ? input.value.slice(before.length).trim() : "";
    const opened = await opening;
    if (opened && opened === state.activeThreadId) {
      // A text that waited in the box of that chat is not sent before anybody has seen it.
      if (written && input.value.trimStart().startsWith(written)) await sendPrompt(opts);
      else if (written) showToast("This chat already had a text in its box, so nothing was sent. Check it, then press Enter.", true);
      else showToast("Another chat opened first, so your message was not sent. It waits in the chat where you wrote it.", true);
    } else if (opened && written && input.value.trimEnd().endsWith(written)) {
      // Another chat was opened since, and the text went along into its box.
      input.value = input.value.trimEnd().slice(0, -written.length).trimEnd();
      if (leaving) leaving.prompt = input.value;
      keepDraft();
      growComposer();
      giveBack(opened, { prompt: written, ...(chosen !== switchBefore && withPlanFirst(chosen)) });
      showToast("You opened another chat, so your message was not sent. It waits in the new chat.", true);
    } else if (!leaving) showToast("The chat did not open, so your message is still in the box.", true);
    return;
  }
  const track = (id, by) => {
    const n = (state.inFlight.get(id) || 0) + by;
    if (n > 0) state.inFlight.set(id, n);
    else state.inFlight.delete(id);
  };
  track(key, 1);
  if (folderQuestions.delete(key)) paintFolderQuestion();

  stageOnPromptSent(prompt, alreadyBusy);
  if (!alreadyBusy) noteTurnBegins();
  syncWorkingChrome();
  renderTasksDrawer();
  if (previewTimer) {
    clearTimeout(previewTimer);
    previewTimer = null;
  }

  // A message that came back, because nobody could tell whether it arrived, keeps its id: so it cannot run
  // twice.
  const mayBeThere = opts.comments ? [commentsOf(key).sent].filter(Boolean) : fromBox ? unsentOf(drafts.get(key)) : [];
  const before = mayBeThere.find((one) => one.prompt === prompt);
  const unsent = {
    ...(before || { isHandOver: false }),
    prompt,
    skills: fromBox ? Array.from(state.attachedSkills) : [],
    skillMeta: fromBox ? Array.from(state.attachedSkillMeta) : [],
    pictures: [],
    isFromButton: !fromBox && !opts.hasNoButton,
    comments: opts.comments,
    startsPlan: opts.startsPlan,
    ...(takesPictures && withPlanFirst(planFirst)),
    at: ++messagesSent,
  };
  const shownNow = () => ({
    role: "user",
    content: prompt,
    ...(unsent.pictures.length && { pictures: unsent.pictures.map(({ name, key }) => name || key) }),
    ...(planFirst && { planning: { is: "asked" } }),
    ...(opts.startsPlan && { planning: { is: "started", plan: opts.startsPlan } }),
  });
  let requestOk = false;
  /** The daemon said that nothing runs or waits in this chat any more. */
  let turnOver = false;
  let targetThreadId = state.activeThreadId;
  const isFirst = !targetThreadId;
  const way = { message: unsent, waits: false, get threadId() { return targetThreadId; } };
  const answered = () => {
    if (unanswered.get(targetThreadId) === unsent) unanswered.delete(targetThreadId);
    unsent.isAnswered?.();
  };
  try {
    if (!targetThreadId) {
      targetThreadId = await createNewThread(state.activeFolder || "workspace");
      if (!targetThreadId || stoppingChats.has("")) return; // The text is still in the box.
      if (fromBox) {
        // Another chat is about to open instead: what was written since goes along with it.
        const text = state.activeThreadId ? "" : input.value.trimStart();
        dropDraft("");
        const rest = (text.startsWith(prompt) ? text.slice(prompt.length) : text).trimStart();
        if (rest) {
          input.value = rest;
          keepDraft("");
          growComposer();
        }
      }
      track(targetThreadId, 1);
      track(key, -1);
      key = targetThreadId;
    }

    underWay.add(way);
    if (fromBox) {
      if (takesPictures) unsent.pictures = takeBoxPictures(...new Set([isFirst ? "" : targetThreadId, targetThreadId]));
      // Somebody went on writing while the chat was made.
      if (state.activeThreadId === targetThreadId) keepDraft();
      const text = drafts.get(targetThreadId)?.prompt.trim() || "";
      const more = text.startsWith(prompt) ? text.slice(prompt.length).trim() : text;
      // The switch of this message goes with it. One that was set since is about the next.
      const since = drafts.get(targetThreadId)?.planFirst;
      const kept = withPlanFirst(takesPictures && since === chosen ? undefined : since);
      dropDraft(targetThreadId);
      if (more || "planFirst" in kept) giveBack(targetThreadId, { prompt: more, ...kept });
      state.recommendedSkills = [];
      state.plannedLookups = [];
      renderBackgroundSkillSuggestions();
    }
    syncWorkingChrome();
    if (
      state.activeThreadId === targetThreadId &&
      !alreadyBusy &&
      state.sessionState !== "WAITING_APPROVAL"
    ) {
      updateSessionPill("EXECUTING");
      state.messages = [...state.messages, shownNow()];
      toldOfTurn += 1;
      renderMessages();
      // Stop is about this message from now on. One that only waits behind another is not meant by it.
      unsent.gives = new AbortController();
      unanswered.set(targetThreadId, unsent);
    }

    const thread = state.activeThreadId === targetThreadId ? state.activeThread : null;
    const post = (path, body) => {
      // An id is good for one address.
      const to = `${targetThreadId}/${path}`;
      if (unsent.to !== to) Object.assign(unsent, { id: newRequestId(), to });
      if (unsent.comments) noteCommentsLeave(targetThreadId, unsent);
      // The events tell how it goes on. A request that waits for the reply would keep one of the few
      // connections that a browser has, and a few chats at work would block the whole page.
      return api(
        `/api/v1/threads/${encodeURIComponent(targetThreadId)}/${path}?wait=false`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
          signal: unsent.gives?.signal,
        },
        { id: unsent.id }
      );
    };
    const model = modelFor(targetThreadId);
    const settings = {
      ...messageSettings(),
      ...(opts.forceAutoFinish && { auto_finish: true }),
      attached_skills: unsent.skills.length > 0 ? unsent.skills : null,
    };
    // A model of this computer takes over a chat of an old cloud connection.
    const withPictures = (body) =>
      unsent.pictures.length ? { ...body, pictures: unsent.pictures.map(({ name }) => name) } : body;
    const handOver = () =>
      post("handoff", withPictures({ continuation_prompt: prompt, target_model_slug: model, ...settings }));
    const send = () =>
      post(
        "messages",
        withPictures({
          prompt,
          model_override: model,
          now: !opts.isLater,
          beside,
          ...(targetThreadId === state.activeThreadId && marksOf(state.messages) && { knows_chat: true }),
          ...settings,
          ...(planFirst && { plan_first: true }),
          ...(opts.startsPlan && { starts_plan: opts.startsPlan }),
        })
      );
    unsent.isHandOver ||= handedOver.has(targetThreadId) && !thread?.handoff_from;
    const ahead = lastSent.get(targetThreadId);
    lastSent.set(targetThreadId, new Promise((done) => (unsent.isAnswered = done)));
    if (ahead) {
      way.waits = true;
      await Promise.race([ahead, sleepMs(IN_ORDER_MS)]);
      if (!underWay.has(way)) return; // It is in the box again.
      way.waits = false;
    }
    const [told, toldQueue] = [toldOfTurn, toldOfQueue];
    let res = (await sendPictures(targetThreadId, unsent.pictures)) || (await (unsent.isHandOver ? handOver() : send()));
    const refused = res.status === 409 ? await res.clone().json().catch(() => null) : null;
    if (refused?.code === "cloud_chat_read_only" && thread?.handoff_from && !unsent.isHandOver) {
      unsent.isHandOver = true;
      res = await handOver();
    } else if (refused?.code === "message_stopped") {
      // It was stopped the last time, and now the person has sent it again.
      unsent.to = null;
      res = await (unsent.isHandOver ? handOver() : send());
    }
    answered();

    const isNew = told === toldOfTurn;
    toldOfTurn += 1;
    if (res.ok) {
      requestOk = true;
      underWay.delete(way);
      const data = await res.json();
      const isStarted = data.status === "started";
      turnOver =
        !isStarted &&
        data.status !== "queued" &&
        !["PLANNING", "EXECUTING", "VERIFYING", "WAITING_APPROVAL"].includes(data.session?.state) &&
        !data.session?.pending_queue?.length;
      if (isStarted) {
        // The page took the chat for busy, so it has not shown the message yet.
        if (alreadyBusy && state.activeThreadId === targetThreadId) {
          if (!messageArrived(unsent.id)) state.messages = [...state.messages, shownNow()];
          refreshActiveChat(state.activeSessionId);
        }
      } else if (state.activeThreadId === targetThreadId) {
        const isCompacted = ["compacted", "already_compact"].includes(data.status);
        // The command is no message: its bubble goes.
        if (isCompacted) state.messages = data.messages || [];
        if (isNew && data.status !== "queued") state.liveStreamDraft = null;
        // An answer that came late: the tool has read the message since, so it does not wait any more.
        const isRead = toldQueue !== toldOfQueue && messageArrived(unsent.id, state.messages, []);
        if (isNew && !isRead) applyThreadPayload(withKnownMessages(withoutOldQueue(data, toldQueue, `t-${unsent.id}`), state.messages));
        else loadChatNews(state.activeSessionId);
        if (isCompacted) tellCompacted(data);
        if (data.status === "queued") {
          ensureSessionWatchdog();
        }
      } else if (data.session?.state === "WAITING_APPROVAL") {
        gatedChats.add(targetThreadId);
      }
    } else {
      const reason = await responseErrorText(res, "The message was not sent");
      // A turn that ran and failed is in the chat already; only a message that never got there
      // goes back into the box.
      const answer = await res.json().catch(() => null);
      turnOver = answer?.status === "failed";
      if (turnOver) underWay.delete(way);
      // The service would say the same to its old id.
      unsent.to = null;
      const isGone = answer?.code === "session_gone" || answer?.code === "cloud_chat_read_only";
      if (isGone && isRemoteCopy(thread)) noteSessionGone(targetThreadId);
      const isQuestion = answer?.code === "folder_busy";
      await messageRefused(targetThreadId, unsent, reason, { recorded: turnOver, isQuestion });
      if (isQuestion) askAboutFolder(targetThreadId, answer, { ...opts, isFromBox: fromBox || Boolean(opts.hasNoButton), prompt });
      if (answer?.code === "copy_missing" && targetThreadId === state.activeThreadId) lookAtCopy(targetThreadId);
    }
    loadFoldersAndThreads(false);
    // limits may have changed after a real SDK turn
    state.usageFetchedAt = 0;
    loadUsage(false);
  } catch (_) {
    const stop = await unsent.stop;
    // Once it was taken, only what came after that went wrong.
    if (requestOk) refreshActiveChat(state.activeSessionId);
    else if (stop === "arrived") requestOk = true;
    else if (stop === "refused") await messageRefused(targetThreadId, unsent, "Stopped. The message was not sent.", { isStopped: true });
    else if (targetThreadId) {
      requestOk = await messageRefused(targetThreadId, unsent, "Could not reach the Mirk service.", { mayHaveArrived: true });
    }
  } finally {
    answered();
    underWay.delete(way);
    if (unsent.comments && (requestOk || turnOver)) dropSentComments(targetThreadId, unsent.comments);
    track(key, -1);
    // The first message of another chat may still wait for its chat, stopped.
    if (isFirst) endStopping("");
    if (key && !state.inFlight.has(key)) {
      // The answer can be "queued", or the next message has begun: only the daemon knows what is open.
      await loadApprovals(key);
      if (turnOver && !approvalsOf(key).length && !state.inFlight.has(key)) {
        noteToolState(key, "idle");
        askAttention();
      }
      paintAttention();
    }
    // Another chat may be open by now; its turn is none of this request's business.
    if (!targetThreadId || state.activeThreadId === targetThreadId) {
      if (!isSessionWorking()) {
        // The reply is in. If the closing WebSocket event was missed, settle the stage here.
        if (stageLive.turn && !stageLive.turn.endedAt) {
          const isHeld = folderQuestions.has(targetThreadId);
          stageFinishTurn(requestOk ? "completed" : "failed", requestOk ? "Reply received" : isHeld ? "Not sent yet" : "Request failed");
        }
        state.liveStagePhase = null;
        state.liveStageDetail = null;
        state.liveStageModel = null;
        state.liveStageSource = null;
        state.liveStreamDraft = null;
      }
      renderMessages();
      renderTasksDrawer();
      ensureSessionWatchdog();
    }
    syncWorkingChrome();
    updateLivePreview();
  }
}

/** Shows why a message failed and gives the text back, or returns true when the daemon has it after all.
    `recorded`: the turn failed, and the chat shows that. `mayHaveArrived`: no answer came. `isStopped`: the
    person wanted it so. `isQuestion`: it is sent when the person has said how. */
async function messageRefused(threadId, unsent, reason, { recorded = false, mayHaveArrived = false, isStopped = false, isQuestion = false } = {}) {
  const tell = () => showToast(reason.replace(/[*`]+/g, ""), !isStopped);
  const isOpen = state.activeThreadId === threadId;
  // The button of such a message is still there, and the question keeps it.
  const goesBack = !isQuestion || !unsent.isFromButton || unsent.comments;
  if (!isQuestion && (!mayHaveArrived || !isOpen)) tell();
  if (!isOpen) {
    if (!recorded && goesBack) giveBack(threadId, unsent, { mayHaveArrived });
    return false;
  }
  state.liveStreamDraft = null;
  // The optimistic bubble goes; what the daemon has is loaded again.
  const last = state.messages[state.messages.length - 1];
  if (last?.role === "user" && !last.message_id) state.messages = state.messages.slice(0, -1);
  updateSessionPill("IDLE");
  const opened = await openThread(threadId, { isReload: true });
  if (recorded) return false;
  // Another chat can have been opened meanwhile.
  if (opened && opened === state.activeThreadId && messageArrived(unsent.id)) return true;
  if (mayHaveArrived) tell();
  if (goesBack) giveBack(opened || threadId, unsent, { mayHaveArrived });
  return false;
}

/* ---------- Two chats in one folder ---------- */
/** Chat id -> what keeps its message back: other chats work in the same folder, and the person says what to do. */
const folderQuestions = new Map();

/** `again` sends the message as the person chose, `words` is its text, `paint` draws the question anew and `drop`
    takes it away. `isThere`: the message still waits, and `inBox` is how it is in its box right now, if it has one.
    `focus` goes to that box. */
function folderQuestion(threadId, { chats = [], can_copy: canCopy, why_not: whyNot, ends = [], removed_files: removed = 0 }, more) {
  const one = { threadId, chats, canCopy, whyNot: whyNot || "", ends, removed, isMaking: false, problem: "", sent: "", ...more };
  one.isSeen = areAtWork(one);
  announce(`${folderQuestionWords(one)} ${canCopy ? "Wait, use a copy, or send anyway?" : "Wait, or send anyway?"}`);
  return one;
}

const areAtWork = ({ chats }) => chats.some(({ thread_id: id }) => workingThreads.has(id));

function folderQuestionWords({ chats }) {
  const waiting = chats.find((chat) => chat.waits_for_answer);
  const name = (chat) => `"${tidyThreadTitle(chat?.title || "Another chat")}"`;
  if (waiting) return `${name(waiting)} works in this folder and waits for your answer.`;
  return chats.length > 1 ? `${chats.length} other chats are working in this folder.` : `${name(chats[0])} is working in this folder.`;
}

function folderQuestionHtml(one) {
  const { chats, canCopy, whyNot, ends, removed, isMaking, problem } = one;
  if (isMaking) return '<div class="background-row is-asking"><span class="background-words">Making a copy of the project… Your message is sent when it is ready.</span></div>';
  const waiting = chats.find((chat) => chat.waits_for_answer);
  const act = (what, words, title, more = "") => `<button type="button" class="quiet-btn${what === "wait" ? " is-solid" : ""}" data-folder-act="${what}" title="${title}"${more}>${words}</button>`;
  const said = (words) => `<span>${escapeHtml(words)}</span>`;
  const note = problem
    ? `<span class="is-problem" role="alert">${escapeHtml(problem)}</span>`
    : !canCopy
      ? whyNot && said(whyNot)
      : [
          ends.length ? said(`With a copy, what this chat left running ends: ${ends.join(", ")}.`) : "",
          removed ? said(`${oldCopyWords(removed)} To have it back instead, click the project name above the chat.`) : "",
        ].join("");
  return `<div class="background-row is-asking">
      <span class="background-words">${escapeHtml(folderQuestionWords(one))}${note}</span>
      ${waiting ? act("open", "Open that chat", "Your message stays here", ` data-thread="${escapeHtml(waiting.thread_id)}"`) : ""}
      ${act("wait", "Wait", "Your message begins when the other chat has finished")}
      ${canCopy ? act("copy", "Use a copy", "This chat works in its own copy of the project. You add its work to the project when you want.") : ""}
      ${act("together", "Send anyway", "Both chats can change the same files")}</div>`;
}

const oldCopyWords = (files) => `The removed copy has ${plural(files, "file")} that ${files === 1 ? "is" : "are"} not in the project, and it cannot be put back once there is a new one.`;
const NOT_SENT = "Your message was not sent, because another chat is working in its folder. Open this chat to go on.";

/** Shows the question above the message box. */
function paintFolderQuestion() {
  const box = document.getElementById("folder-busy");
  if (!box) return;
  const one = folderQuestions.get(state.activeThreadId || "");
  const wasHidden = box.hidden;
  box.hidden = !one;
  writeHtml(box, one ? folderQuestionHtml(one) : "");
  if (one && wasHidden && chatEnd.isFollowed) scrollChatToEnd(document.getElementById("chat-scroller"));
}

function askAboutFolder(threadId, said, { isFromBox, prompt, comments, ...opts }) {
  const box = () => document.getElementById("composer-input");
  const drop = () => folderQuestions.delete(threadId) && paintFolderQuestion();
  const inBox = () => {
    const items = comments ? writtenComments(threadId) : [];
    if (comments) return items.length ? commentsMessage({ items, note: commentsOf(threadId).note }) : "";
    return isFromBox ? [box()?.value.trim(), ...(boxPictures.get(threadId) || []).map(({ key }) => key)].join("\n") : "";
  };
  const again = async (beside) => {
    drop();
    if (threadId !== state.activeThreadId) return;
    if (comments) return sendComments({ isLater: opts.isLater, beside });
    // What is in the box goes, also when it was changed since.
    await sendPrompt(isFromBox ? { ...opts, beside } : { ...opts, prompt, beside });
  };
  const more = { again, drop, inBox, isFromBox, isComments: Boolean(comments), words: () => prompt, isThere: () => folderQuestions.has(threadId), focus: () => box()?.focus({ preventScroll: true }), paint: paintFolderQuestion };
  folderQuestions.set(threadId, folderQuestion(threadId, said, more));
  if (threadId === state.activeThreadId) return paintFolderQuestion();
  tellOfChat(threadId, NOT_SENT, true);
}

/** Nothing is sent by itself, but when the folder is free there is nothing to ask. */
function followFolderQuestions() {
  const isOver = (one) => {
    if (!one || one.isMaking) return false;
    if (areAtWork(one)) one.isSeen = true;
    return one.isSeen && !areAtWork(one);
  };
  for (const [threadId, one] of folderQuestions) {
    if (!isOver(one)) continue;
    folderQuestions.delete(threadId);
    if (threadId === state.activeThreadId) announce("The folder is free now. Your message is not sent yet.");
  }
  paintFolderQuestion();
  for (const edit of editing.values()) {
    if (!isOver(edit.question)) continue;
    edit.question = null;
    edit.paint();
  }
}

/** Enter while the copy is made: what is in the box now is what the person wants to send. */
function sendWhenReady(one) {
  one.sent = one.inBox();
  announce("Your message is sent when the copy is ready.");
}

async function answerFolderQuestion(one, { folderAct: act, thread }) {
  if (!one || one.isMaking) return;
  if (act === "open") return openThread(thread);
  if (act !== "copy") {
    const sending = one.again(act);
    // The buttons are gone, and with them the focus.
    one.focus();
    return sending;
  }
  Object.assign(one, { isMaking: true, problem: "", sent: one.inBox() });
  one.paint();
  // The button is gone, and with it the focus.
  one.focus();
  const said = await changeCopy(one.threadId, "", { words: one.words() }, "Making a copy of the project…");
  one.isMaking = false;
  const isOpen = one.threadId === state.activeThreadId;
  if (!said.done) {
    one.problem = said.failed;
    if (said.code === "no_copy_here") one.canCopy = false;
    if (one.isThere()) one.paint();
    if (!isOpen || !one.isThere()) tellOfChat(one.threadId, said.failed, true);
    return;
  }
  if (!one.isThere()) return tellOfChat(one.threadId, "The copy is ready.");
  // Nobody sends what the person did not see, or is still writing.
  if (isOpen && one.inBox() === one.sent) return one.again("ask");
  one.drop();
  if (isOpen) return showToast(one.isComments ? "The copy is ready. Send your comments again." : "The copy is ready. Press Enter to send your message.");
  tellOfChat(one.threadId, one.isFromBox === false ? "The copy is ready. Press the button in this chat again." : "The copy is ready. Your message waits in this chat.");
}

/* ---------- A copy of the project for one chat ---------- */
/** What was seen last of the copy of the open chat. */
const copySeen = { threadId: null, key: "", copy: null };
/** Chat id -> what Mirk does with its copy right now, in words. */
const copyAtWork = new Map();

/** Tells what happened in a chat. One that is not open is named. */
function tellOfChat(threadId, words, isProblem = false) {
  const thread = threadId === state.activeThreadId ? null : state.threads.find((t) => t.thread_id === threadId);
  showToast(thread ? `"${stageClip(tidyThreadTitle(thread.title || "Another chat"), 60)}": ${words}` : words, isProblem);
}

/** Chats of other computers and of the cloud work where they are. */
const canWorkInCopy = (thread) => Boolean(thread && !thread.computer && threadOrigin(thread) === "local");

/** Returns { done }, or { failed, code, … } with what the service says. Without `body` it only looks. */
async function askAboutCopy(threadId, what = "", body = null) {
  const address = `/api/v1/threads/${encodeURIComponent(threadId)}/copy${what}`;
  const post = body && { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
  try {
    const res = await api(address, post || {}, { patient: true });
    const said = (await res.clone().json().catch(() => null)) || {};
    if (res.ok) return { done: said };
    return { ...said, code: said.code || "failed", failed: await responseErrorText(res, "That did not work") };
  } catch (_) {
    return { code: "lost", failed: "Could not reach the Mirk service." };
  }
}

/** The button that was pressed is about to go, and with it the focus. */
function focusBoxFromRow() {
  if (document.getElementById("copy-row")?.contains(document.activeElement)) document.getElementById("composer-input")?.focus({ preventScroll: true });
}

/** Does something with the copy of a chat and shows that meanwhile. */
async function changeCopy(threadId, what, body, doing) {
  copyAtWork.set(threadId, doing);
  focusBoxFromRow();
  paintCopyRow();
  announce(doing);
  const said = await askAboutCopy(threadId, what, body);
  copyAtWork.delete(threadId);
  const { done } = said;
  // It works in another folder now.
  if (done?.thread_id === threadId) noteMoved(done);
  else if (threadId === state.activeThreadId) lookAtCopy(threadId);
  paintCopyRow();
  return said;
}

function noteMoved(thread) {
  const { thread_id: id, copy, working_dir: dir, resume_cmd: resume } = thread;
  const isOpen = id === state.activeThreadId;
  [...state.threads.filter((t) => t.thread_id === id), ...(isOpen ? [state.activeThread] : [])].forEach((t) => Object.assign(t, { copy, working_dir: dir, resume_cmd: resume }));
  loadFoldersAndThreads(false);
  // The question was about the folder that it has left. What is made right now answers it by itself.
  [folderQuestions.get(id), editing.get(id)?.question].forEach((one) => one && !one.isMaking && one.drop());
  if (!isOpen) return;
  copySeen.copy = null;
  followCopy();
  syncCrumb();
  syncTerminalForActiveThread();
  previewsSoon();
  noteChanges();
  refreshActiveChat(state.activeSessionId);
}

const copyKey = ({ thread_id: id, copy }) => [id, copy.id, copy.files, copy.is_brought, isChatBusy()].join();

/** Looks again when the list or the chat tells something new of it. */
function followCopy() {
  const thread = state.activeThread;
  const key = thread?.copy ? copyKey(thread) : "";
  if (key !== copySeen.key) {
    if (copySeen.threadId !== thread?.thread_id) copySeen.copy = null;
    Object.assign(copySeen, { threadId: thread?.thread_id || null, key });
    if (key && !isChatBusy()) lookAtCopy(thread.thread_id);
    syncCrumb();
  }
  paintCopyRow();
}

async function lookAtCopy(threadId) {
  noteCopySeen(threadId, (await askAboutCopy(threadId)).done);
}

function noteCopySeen(threadId, done) {
  const thread = state.activeThread;
  if (!done?.copy || threadId !== state.activeThreadId || !thread?.copy || thread.copy.id !== done.copy.id) return;
  copySeen.copy = done.copy;
  thread.copy = { ...thread.copy, files: done.copy.files, is_brought: done.copy.is_brought };
  copySeen.key = copyKey(thread);
  paintCopyRow();
}

/** The last time that files of this chat came into the project, if they are still there. */
function lastAdded() {
  const note = [...state.messages].reverse().find(({ work }) => work?.by_mirk?.aim === "bring");
  return note && !note.work.by_mirk.is_undone ? note.work.task : "";
}

/** Only when there is something to do. That the chat works in a copy is in the title bar. */
function copyRowHtml() {
  const thread = state.activeThread;
  const { copy } = thread || {};
  if (!copy) return "";
  const row = (words, ...buttons) => `<div class="background-row is-asking"><span class="background-words">${words}</span>${buttons.join("")}</div>`;
  const doing = copyAtWork.get(thread.thread_id);
  if (doing) return folderQuestions.get(thread.thread_id)?.isMaking ? "" : row(doing);
  const seen = copySeen.copy?.id === copy.id ? copySeen.copy : null;
  const isBusy = isChatBusy();
  const act = (what, words) => `<button type="button" class="quiet-btn" data-copy-act="${what}"${isBusy ? ' disabled title="Wait until this answer has ended"' : ""}>${words}</button>`;
  if (seen?.is_missing)
    return seen.can_come_back
      ? row("The folder of this copy is gone. Mirk has its files from the last answer.", act("back", "Make it again"), act("remove", "Work in the project"))
      : row("The folder of this copy is gone.", act("remove", "Work in the project"));
  if (seen?.unknown) return row(`Mirk cannot compare this copy with its project now. ${escapeHtml(seen.unknown)}`, act("look", "Look again"));
  const both = seen?.both_versions.length || 0;
  if (both) return row(`${plural(both, "file")} still ${both === 1 ? "has" : "have"} both versions of some lines.`, act("join-rest", "Let the chat join them"));
  if (copy.files > 0) return row(`Copy of ${escapeHtml(projectLabel(thread.folder))} · ${plural(copy.files, "file")} not in the project`, act("add", "Add to the project"));
  const names = seen?.respelled?.length || 0;
  if (names) return row(`${plural(names, "name")} got other capital letters in this copy. Mirk does not change that in the project.`, act("where", "Show"));
  if (!copy.is_brought) return "";
  return row("Everything that Git sees is in the project. This chat still works in its copy.", act("remove", "Remove the copy"), lastAdded() ? act("undo", "Undo") : "");
}

function paintCopyRow() {
  const box = document.getElementById("copy-row");
  if (!box) return;
  const html = copyRowHtml();
  const wasHidden = box.hidden;
  box.hidden = !html;
  writeHtml(box, html);
  if (html && wasHidden && chatEnd.isFollowed) scrollChatToEnd(document.getElementById("chat-scroller"));
}

const joinRestWords = (files) => `These files still have both versions of some lines: ${files.join(", ")}. Join them so that both changes work, and remove the marks.`;

async function actOnCopy(act, btn) {
  const threadId = state.activeThreadId;
  if (copyAtWork.has(threadId)) return;
  if (act === "add") return openCopySheet("add");
  if (act === "undo") return undoRestore(lastAdded(), btn);
  if (act === "where") return openCopySheet("where");
  if (act === "look") {
    copyAtWork.set(threadId, "Comparing with the project…");
    focusBoxFromRow();
    paintCopyRow();
    announce("Comparing with the project…");
    await lookAtCopy(threadId);
    copyAtWork.delete(threadId);
    return paintCopyRow();
  }
  if (act === "join-rest") {
    focusBoxFromRow();
    return sendPrompt({ prompt: joinRestWords(copySeen.copy.both_versions) });
  }
  const said = await (act === "back" ? changeCopy(threadId, "/back", {}, "Making the copy again…") : changeCopy(threadId, "/remove", {}, "Removing the copy…"));
  if (said.done) return tellOfChat(threadId, COPY_DONE[act]);
  if (said.code === "would_lose" && threadId === state.activeThreadId && !isCopySheetOpen()) return openCopySheet("remove", { losing: said.losing });
  tellOfChat(threadId, said.failed, true);
}

/** The dialog. `mode`: "where" the chat works, "add" its work to the project, "remove" its copy, or "delete" the chat
    `name` with its copy; then `goOn` does that. */
const copySheet = { mode: "", threadId: null, name: "", plan: null, losing: null, where: null, goOn: null, leave: null, doing: "", failed: "", notice: "", isLong: false, turn: 0 };
const COPY_DONE = {
  make: "This chat works in its own copy of the project now.",
  back: "The copy is back, and this chat works in it.",
  remove: "This chat works in the project again.",
};

const isCopySheetOpen = () => document.getElementById("copy-backdrop").classList.contains("is-open");

function openCopySheet(mode, more = {}) {
  Object.assign(copySheet, { mode, threadId: state.activeThreadId, name: "", plan: null, losing: null, where: null, goOn: null, leave: null, doing: "", failed: "", notice: "", isLong: false, turn: copySheet.turn + 1 }, more);
  paintCopySheet();
  openModal(document.getElementById("copy-backdrop"));
  if (mode === "add" || mode === "where") loadCopySheet();
  else sayCopySheet();
}

/** The focus is on a button: what the dialog says is not read by itself. */
function sayCopySheet() {
  announce(document.getElementById("copy-body").textContent);
}

function closeCopySheet() {
  copySheet.turn += 1;
  copySheet.leave?.();
  copySheet.leave = null;
  closeModal(document.getElementById("copy-backdrop"));
}

async function loadCopySheet() {
  const { mode, threadId } = copySheet;
  const turn = ++copySheet.turn;
  const { done, code, failed = "" } = await askAboutCopy(threadId, mode === "add" ? "/plan" : "");
  // The row tells what can be done about it.
  if (code === "copy_missing") lookAtCopy(threadId);
  if (mode === "where") noteCopySeen(threadId, done);
  if (turn !== copySheet.turn) return;
  Object.assign(copySheet, { failed, [mode === "add" ? "plan" : "where"]: done || null });
  paintCopySheet();
  const go = document.getElementById("copy-go");
  if (done) go.hidden ? sayCopySheet() : announce(go.textContent);
}

const COPY_KINDS = { new: "new", deleted: "deleted" };
const KEPT_IN_TRASH = "The folder of the copy stays in mirk-copies/.trash in your home folder for 30 days.";

/** What the dialog shows: { title, html, go, other, safe }. Both buttons are [what they do, words]. */
function copySheetView() {
  const { mode, name, plan, losing, where, failed } = copySheet;
  const project = `<b>${escapeHtml(projectLabel(state.activeThread?.folder) || "the project")}</b>`;
  const say = (html) => `<p class="restore-when">${html}</p>`;
  const rows = (files, more = () => "") =>
    restoreRowsHtml(files, (file) => `<li>${restoreNameHtml(file.path ?? file)}${more(file)}</li>`, copySheet);
  const why = (words) => `<span class="restore-why">${words}</span>`;
  const group = (words) => `<h3 class="preview-group">${words}</h3>`;
  const names = (files) => escapeHtml(files.length > 5 ? `${files.slice(0, 5).join(", ")} and ${files.length - 5} more` : files.join(", "));
  const empty = (words) => `<p class="preview-empty">${words}</p>`;
  const respelled = (all) => `Only capital letters changed in these names, which makes no other file here. Rename them in the project with git mv: ${names(all)}.`;

  if (mode === "add") {
    const title = "Add to the project";
    if (!plan) return { title, html: empty(failed ? "Nothing was changed." : "Comparing with the project…") };
    if (plan.both_versions.length)
      return { title, html: say("These files still have both versions of some lines. The chat has to join them first.") + rows(plan.both_versions), go: ["join-rest", "Let the chat join them"] };
    if (plan.conflicts.length)
      return {
        title: "Changed in both places",
        html: say(`The same lines were changed in ${project} and in the copy. Nothing was written. Let the chat join them in its copy, then add the result.`) + rows(plan.conflicts, ({ is_whole: isWhole }) => (isWhole ? why("It cannot be joined line by line. The chat looks at the one in the project and makes its change again.") : "")),
        go: ["join", "Let the chat join them"],
      };
    const notes = [
      plan.kept.length ? `Your own changes in ${names(plan.kept)} are not in the copy any more. They stay in the project.` : "",
      plan.left_out.length ? `Repositories inside the project and files with unreadable names are not added: ${names(plan.left_out)}.` : "",
      plan.respelled?.length ? respelled(plan.respelled) : "",
    ];
    const html = (words) => words + notes.filter(Boolean).map(empty).join("");
    if (!plan.files.length) return { title, html: html(empty("Everything that Git sees in the copy is in the project already.")) };
    const kind = ({ kind: what, is_joined: isJoined, takes_out: takesOut }) =>
      (COPY_KINDS[what] ? `<span class="restore-kind is-${what === "deleted" ? "delete" : what}">${COPY_KINDS[what]}</span>` : "") +
      (isJoined ? why("Joined with your own changes in the project") : "") +
      (takesOut ? why("Takes back changes of yours that were not committed when they came into the copy") : "");
    return {
      title,
      html: html(say(`These files change in ${project}. ${plan.files.some((file) => file.takes_out) ? "Your other changes" : "Your own changes"} there stay, and nothing is committed.`) + rows(plan.files, kind)),
      go: ["add", `Add ${plural(plan.files.length, "file")}`],
      safe: "You can undo this for 30 days.",
    };
  }
  if (mode === "remove" || mode === "delete") {
    const isChat = mode === "delete";
    const { files, only_here: onlyHere, respelled: spelled = [], ends, unknown, gone } = losing;
    const isLoss = files.length + onlyHere.length + spelled.length > 0;
    const intro = gone
      ? `${escapeHtml(gone)} Once the chat is deleted, Mirk cannot bring them back.`
      : unknown
        ? `Mirk cannot compare this copy with its project, so it does not know what is only in there. ${isChat ? "Once the chat is deleted, Mirk cannot bring the copy back." : "The chat goes on in the project."}`
        : isChat
          ? "Once the chat is deleted, Mirk cannot bring these files back."
          : `The chat goes on in the project${isLoss ? ", without these files" : ""}.`;
    const html = [
      files.length ? group(`${filesAre(files.length)} not in the project`) + rows(files) : "",
      onlyHere.length ? group("Only in this copy, and not seen by Git") + rows(onlyHere) : "",
      spelled.length ? group("Names with other capital letters") + rows(spelled) : "",
      unknown ? empty(escapeHtml(unknown)) : "",
      ends.length ? empty(`This ends: ${names(ends)}.`) : "",
    ].join("");
    return {
      title: isChat ? `Delete “${name}” and its copy` : "Remove the copy",
      html: say(intro) + html,
      go: isChat ? ["delete", "Delete the chat"] : ["remove", "Remove the copy"],
      safe: gone ? "" : isChat ? KEPT_IN_TRASH : `Mirk keeps the copy for ${isLoss || unknown ? "30 days" : "2 days"}. To have it back, click the project name above the chat.`,
    };
  }
  const title = "Where this chat works";
  if (!where) return { title, html: failed ? "" : empty("Looking at the project…") };
  const { copy, can_copy: canCopy, why_not: whyNot, ends = [] } = where;
  const isBusy = isChatBusy();
  const later = isBusy ? "Wait until this answer has ended." : "";
  if (copy?.is_missing) {
    const back = copy.can_come_back ? ["back", "Make it again"] : null;
    const leave = ["remove", "Work in the project"];
    return {
      title,
      html: say(`In its own copy of ${project}, but the folder of this copy is gone.`) + (back ? empty("Mirk has its files from the last answer.") : ""),
      go: isBusy ? null : back || leave,
      other: isBusy || !back ? null : leave,
      safe: later,
    };
  }
  if (copy?.state === "ready") {
    const left = copy.files > 0 && !copy.unknown;
    const spelled = copy.respelled || [];
    const how = copy.unknown
      ? `Mirk cannot compare it with the project now. ${escapeHtml(copy.unknown)}`
      : left
        ? `${filesAre(copy.files)} not in the project.`
        : spelled.length
          ? "All files that Git sees are in the project."
          : "Git sees nothing in it that is not in the project.";
    return {
      title,
      html: say(`In its own copy of ${project}. ${how}`) + (spelled.length ? empty(respelled(spelled)) : "") + `<p class="restore-name">${escapeHtml(copy.work_dir)}</p>` + empty(`Branch ${escapeHtml(copy.branch)}`),
      go: isBusy ? null : left ? ["show-add", "Add to the project"] : ["remove", "Remove the copy"],
      other: left && !isBusy ? ["remove", "Remove the copy"] : null,
      safe: later,
    };
  }
  const canComeBack = copy?.state === "removed" && copy.can_come_back;
  const until = canComeBack && copy.kept_until ? new Date(copy.kept_until).toLocaleDateString("en", { day: "numeric", month: "long" }) : "";
  const back = until ? say(`It had a copy, which was removed${copy.files ? ` with ${plural(copy.files, "file")} that ${copy.files === 1 ? "is" : "are"} not in the project` : ""}. Mirk keeps it until ${until}.`) : "";
  const offer = "In a copy, this chat and other chats do not change the same files. You add its work to the project when you want. Files that Git ignores, such as node_modules, are not in the copy, except .env files and what .worktreeinclude names.";
  const make = canCopy && !isBusy ? ["make", until ? "Use a new copy" : "Use a copy"] : null;
  const old = make && until && copy.files ? empty(oldCopyWords(copy.files)) : "";
  const bring = until && !isBusy ? ["back", "Put the copy back"] : null;
  const ending = ends.length && (make || bring) ? empty(`When it moves, this ends: ${names(ends)}.`) : "";
  return { title, html: say(`In ${project} itself.`) + back + old + empty(escapeHtml(canCopy ? offer : whyNot || "")) + ending, go: bring || make, other: bring && make, safe: canCopy ? later : "" };
}

function paintCopySheet() {
  const el = (id) => document.getElementById(id);
  const { doing, failed, notice } = copySheet;
  const { title, html, go = null, other = null, safe = "" } = copySheetView();
  writeText(el("copy-title"), title);
  const body = el("copy-body");
  writeHtml(body, `${notice ? `<p class="restore-notice" role="status">${escapeHtml(notice)}</p>` : ""}${html}`);
  body.setAttribute("aria-busy", String(Boolean(doing)));
  writeText(el("copy-problem"), failed);
  el("copy-safe").hidden = !safe;
  writeText(el("copy-safe"), safe);
  [["copy-go", go], ["copy-other", other]].forEach(([id, button]) => {
    const btn = el(id);
    btn.hidden = !button;
    btn.disabled = Boolean(doing);
    btn.dataset.act = button?.[0] || "";
    writeText(btn, (id === "copy-go" && doing) || button?.[1] || "");
  });
  writeText(el("copy-cancel"), go && copySheet.mode !== "where" ? "Cancel" : "Close");
  // It does not take back what has begun.
  el("copy-cancel").disabled = Boolean(doing);
}

async function goInCopySheet(act) {
  const { threadId, plan, mode, goOn, doing: isDoing } = copySheet;
  if (!act || isDoing) return;
  if (act === "show-add") return openCopySheetAgain("add");
  if (act === "delete" || act === "join-rest") {
    if (act === "delete") goOn();
    closeCopySheet();
    return act === "join-rest" && sendPrompt({ prompt: joinRestWords(plan.both_versions) });
  }
  const [what, body, doing] = {
    add: ["/add", { stamp: plan?.stamp }, "Adding…"],
    join: ["/join", { stamp: plan?.stamp }, "Getting both versions…"],
    remove: ["/remove", { sure: mode === "remove" }, "Removing…"],
    make: ["", { words: "" }, "Making a copy…"],
    back: ["/back", {}, "Putting it back…"],
  }[act];
  const turn = ++copySheet.turn;
  Object.assign(copySheet, { doing, failed: "", notice: "" });
  paintCopySheet();
  const said = await changeCopy(threadId, what, body, doing);
  const isSeen = turn === copySheet.turn;
  if (said.done) {
    if (isSeen) closeCopySheet();
    return tellCopyDone(threadId, act, said.done);
  }
  if (!isSeen) return tellOfChat(threadId, said.failed, true);
  copySheet.doing = "";
  if (said.code === "would_lose") Object.assign(copySheet, { mode: "remove", losing: said.losing });
  else if (said.plan) Object.assign(copySheet, { plan: said.plan, notice: said.failed });
  else copySheet.failed = said.failed;
  paintCopySheet();
  if (said.code === "would_lose") sayCopySheet();
  // The button was off meanwhile, and the focus fell out of the dialog.
  if (document.activeElement && document.activeElement !== document.body) return;
  const go = document.getElementById("copy-go");
  (go.hidden ? document.getElementById("copy-cancel") : go).focus();
}

function openCopySheetAgain(mode) {
  Object.assign(copySheet, { mode, plan: null, failed: "", notice: "" });
  paintCopySheet();
  loadCopySheet();
}

function tellCopyDone(threadId, act, { done = 0, not_done: left = [], message }) {
  if (act === "join") {
    // The copy has both versions now, so the button that did this does not come back.
    if (threadId === state.activeThreadId) return sendPrompt({ prompt: message, hasNoButton: true });
    giveBack(threadId, { prompt: message });
    return tellOfChat(threadId, "Both versions are in the copy. The message about it waits in the box of this chat.");
  }
  if (act !== "add") return tellOfChat(threadId, COPY_DONE[act]);
  const more = left.length ? `${plural(left.length, "file")} could not be written.` : "You can undo it at the end of the chat.";
  tellOfChat(threadId, `${filesAre(done)} in the project now. ${more}`, left.length > 0);
}

function initCopies() {
  const el = (id) => document.getElementById(id);
  el("folder-busy").addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-folder-act]");
    if (btn) answerFolderQuestion(folderQuestions.get(state.activeThreadId), btn.dataset);
  });
  el("copy-row").addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-copy-act]");
    if (btn) actOnCopy(btn.dataset.copyAct, btn);
  });
  el("crumb-folder-text").addEventListener("click", () => canWorkInCopy(state.activeThread) && openCopySheet("where"));
  el("copy-backdrop").addEventListener("click", (ev) => {
    if (ev.target === ev.currentTarget) closeCopySheet();
  });
  el("copy-body").addEventListener("click", (ev) => {
    if (!ev.target.closest("[data-restore-more]")) return;
    copySheet.isLong = true;
    paintCopySheet();
  });
  ["copy-close", "copy-cancel"].forEach((id) => el(id).addEventListener("click", closeCopySheet));
  ["copy-go", "copy-other"].forEach((id) => el(id).addEventListener("click", (ev) => goInCopySheet(ev.currentTarget.dataset.act)));
}

/* ---------- Right drawer: tasks ---------- */
/** A change to the step list. Returns the answer, or null after telling the user why it failed. */
async function taskRequest(path, method, body) {
  try {
    const res = await api(path, {
      method,
      headers: { "Content-Type": "application/json" },
      body: body ? JSON.stringify(body) : undefined,
    });
    if (res.ok) return res;
    showToast(await responseErrorText(res, "Could not change the step"), true);
  } catch (_) {
    showToast("Could not reach the Mirk service.", true);
  }
  return null;
}

const PLAN_STEP_LOOKS = {
  completed: ["is-done", "Done", '<svg viewBox="0 0 16 16"><path d="M4.4 8.3l2.4 2.4 4.8-5.2"/></svg>'],
  in_progress: ["is-now", "Now", ""],
  pending: ["", "Next", ""],
};

/** The agent's own task list in the Workflow tab; without one, an example of a plan is there. */
function renderPlan() {
  const card = document.getElementById("plan-card");
  if (!card) return;
  const steps = state.plan?.steps || [];
  const has = steps.length > 0;
  const done = steps.filter((step) => step.status === "completed").length;
  // The list may be from an earlier message.
  const working = isSessionWorking() ? state.planIsLive : Boolean(state.outsideWork?.is_working);
  card.hidden = !has;
  document.getElementById("workflow-example").hidden = has;
  document.getElementById("drawer-tab-workflow").textContent = has ? `Workflow ${done}/${steps.length}` : "Workflow";
  if (!has) return;
  const now = steps.find((step) => step.status === "in_progress");
  const over = done === steps.length;
  document.getElementById("plan-title").textContent = over ? "All steps done" : working ? "Working on it" : planWaits() ? "Waits for Start" : "Paused";
  document.getElementById("plan-count").textContent = `${done} of ${steps.length}`;
  document.getElementById("plan-fill").style.width = `${(done / steps.length) * 100}%`;
  document.getElementById("plan-who").textContent = state.plan.model_name ? `Task list of ${state.plan.model_name}` : "";
  const list = document.getElementById("plan-steps");
  const html = steps
    .map((step) => {
      const [look, word, icon] = PLAN_STEP_LOOKS[step.status] || PLAN_STEP_LOOKS.pending;
      const spins = step === now && working ? "is-live" : "";
      return `<li class="plan-step ${look} ${spins}"${step === now ? ' aria-current="step"' : ""}>
        <span class="plan-mark" role="img" aria-label="${word}">${icon}</span>
        <span>${escapeHtml(step.title)}</span>
      </li>`;
    })
    .join("");
  // The spinner starts again with new HTML, so only real news may replace it.
  if (renderPlan._html === html) return;
  renderPlan._html = html;
  list.innerHTML = html;
  if (working) list.querySelector(".is-now")?.scrollIntoView?.({ block: "nearest" });
}

/** The task list of an agent at work is shown by itself, as long as the person has not chosen a tab and
    does nothing in the other one. */
function showPlanInWork() {
  const works = isSessionWorking() ? state.planIsLive : state.outsideWork?.is_working;
  if (!works || !state.plan?.steps?.length || showDrawerTab.chosen) return;
  if (!document.getElementById("drawer-pane-tasks").contains(document.activeElement)) showDrawerTab("workflow");
}

function showDrawerTab(target) {
  document.querySelectorAll("[data-dtab]").forEach((tab) => {
    const isOn = tab.getAttribute("data-dtab") === target;
    tab.classList.toggle("is-active", isOn);
    tab.setAttribute("aria-selected", String(isOn));
    tab.tabIndex = isOn ? 0 : -1;
  });
  for (const name of ["tasks", "workflow", "changes", "preview"]) {
    document.getElementById(`drawer-pane-${name}`).style.display = name === target ? "flex" : "none";
  }
  if (changes.isOn !== (target === "changes")) {
    changes.isOn = target === "changes";
    seeChanges();
  }
  if (preview.isOn === (target === "preview")) return;
  preview.isOn = target === "preview";
  paintPreview();
  if (preview.isOn) loadPreviews();
}

/* ---------- Preview: what a chat made, and the dev servers of this computer ---------- */
const preview = {
  isOn: false,
  threadId: null,
  /** The place of the chat's folder in the addresses of its files. */
  ticket: "",
  items: [],
  servers: [],
  /** Why there is nothing, if there is a reason. */
  why: "",
  isLoading: false,
  /** What is on screen: { kind, name, path or url }. */
  open: null,
  isPhone: false,
  /** When the shown files were changed last, and a newer time that has to be seen twice. */
  changedAt: null,
  newerAt: null,
  turn: 0,
  timer: 0,
};
const PREVIEW_ICONS = {
  server: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c3 3.2 3 14.8 0 18M12 3c-3 3.2-3 14.8 0 18"/>',
  page: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M3 9h18M7 6.5h.01"/>',
  picture: '<rect x="3" y="4" width="18" height="16" rx="2"/><circle cx="8.5" cy="9.5" r="1.5"/><path d="M21 16l-5-5L6 20"/>',
  document: '<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5M9 13h6M9 17h4"/>',
};
PREVIEW_ICONS.text = PREVIEW_ICONS.document;

const previewAddress = (path) =>
  `/preview/${preview.ticket}/${path.split("/").map(encodeURIComponent).join("/")}`;

function previewsSoon(wait = 700) {
  clearTimeout(preview.timer);
  preview.timer = setTimeout(loadPreviews, wait);
}

/** Asks what the open chat has to show. The answer of a chat that is no longer open is dropped. */
async function loadPreviews() {
  clearTimeout(preview.timer);
  const threadId = state.activeThreadId;
  const turn = ++preview.turn;
  if (preview.threadId !== threadId) {
    Object.assign(preview, { threadId, ticket: "", folder: "", items: [], servers: [], why: "", open: null });
  }
  preview.why = !threadId
    ? "Open a chat to see what it made."
    : openComputer()
      ? `This chat works on ${openComputer()}. Mirk can show files of ${HERE_NAME}.`
      : threadOrigin(state.activeThread) === "cloud"
        ? `This chat works in the cloud. Mirk can show files of ${HERE_NAME}.`
        : "";
  preview.isLoading = !preview.why;
  paintPreview();
  if (preview.why) return;
  let news = {};
  try {
    const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}/preview`, {}, { patient: true });
    if (res.ok) news = await res.json();
    else news.why = await responseErrorText(res, "Could not look for previews");
  } catch (_) {
    news.why = "Could not reach the Mirk service.";
  }
  if (turn !== preview.turn) return;
  const { ticket = "", folder = "", items = [], servers = [], why = "" } = news;
  // They listen on the server only, where the browser of somebody far away does not get.
  const own = window.MIRK_WEB ? [] : servers;
  // A new ticket means new addresses, so what is open has to load again.
  const isMoved = Boolean(preview.ticket) && ticket !== preview.ticket;
  Object.assign(preview, { ticket, folder, items, servers: own, why, isLoading: false });
  if (isMoved) paintPreview.shown = "";
  paintPreview();
  markPreviewNames();
}

function previewRowHtml(kind, name, meta, attribute) {
  return `<button type="button" class="preview-row" ${attribute}>
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${PREVIEW_ICONS[kind]}</svg>
    <span class="preview-row-name">${escapeHtml(name)}</span>
    <span class="preview-row-meta">${meta}</span>
  </button>`;
}

function previewListHtml() {
  if (preview.why) return `<p class="preview-empty">${escapeHtml(preview.why)}</p>`;
  const group = (title, rows) =>
    rows.length ? `<h3 class="preview-group">${title}</h3>${rows.join("")}` : "";
  const itemRow = (item) => {
    const at = item.path.lastIndexOf("/");
    const when = item.modified_at_ms ? timeHtml(new Date(item.modified_at_ms).toISOString()) : "";
    const folder = at > 0 ? `<span class="preview-row-folder">${escapeHtml(item.path.slice(0, at))}</span>` : "";
    const attribute = `data-preview-path="${escapeHtml(item.path)}" title="${escapeHtml(item.path)}"`;
    return previewRowHtml(item.kind, item.path.slice(at + 1), folder + when, attribute);
  };
  const servers = preview.servers.map((url) =>
    previewRowHtml("server", url.replace(/^https?:\/\//, "").replace(/\/$/, ""), "running", `data-preview-url="${escapeHtml(url)}"`)
  );
  const html =
    group("Running now", servers) +
    group("From this chat", preview.items.filter((item) => item.in_chat).map(itemRow)) +
    group("Other pages in the folder", preview.items.filter((item) => !item.in_chat).map(itemRow));
  if (html) return html;
  return preview.isLoading
    ? '<p class="preview-empty">Looking…</p>'
    : `<p class="preview-empty">Nothing to show yet. Pages, pictures and documents that this chat makes appear here${
        window.MIRK_WEB ? "" : ", and so do dev servers that it starts"
      }.</p>`;
}

/** Whether somebody can see the tab. What nobody sees is not kept running. */
const isPreviewSeen = () => preview.isOn && drawerIsOpen();

function paintPreview() {
  const seen = isPreviewSeen();
  const open = seen ? preview.open : null;
  widenDrawer();
  const count = preview.servers.length + preview.items.filter((item) => item.in_chat).length;
  document.getElementById("drawer-tab-preview").textContent = count ? `Preview ${count}` : "Preview";
  document.getElementById("preview-all").hidden = Boolean(preview.open);
  document.getElementById("preview-stage").hidden = !preview.open;
  const list = document.getElementById("preview-list");
  if (seen && !open) {
    const html = previewListHtml();
    if (paintPreview.list !== html) list.innerHTML = paintPreview.list = html;
  }
  const view = document.getElementById("preview-view");
  view.classList.toggle("is-phone", preview.isPhone && ["page", "server"].includes(open?.kind));
  const shown = open ? `${open.kind}\n${open.url || previewAddress(open.path)}` : "";
  if (paintPreview.shown === shown) return;
  paintPreview.shown = shown;
  if (!open) {
    view.replaceChildren();
    return;
  }
  const isFramed = open.kind === "page" || open.kind === "server";
  document.getElementById("preview-name").textContent = open.name;
  document.getElementById("preview-name").title = open.url || open.path;
  document.getElementById("preview-phone-btn").hidden = !isFramed;
  document.getElementById("preview-browser-link").href = open.url || previewAddress(open.path);
  const note = document.getElementById("preview-note");
  note.hidden = open.kind !== "server";
  note.textContent = "Stays empty? The server is not running, or it does not let other windows show it. Open it in the browser then.";
  loadPreviewView();
}

/** Loads what is open from the start. */
function loadPreviewView() {
  const open = preview.open;
  const view = document.getElementById("preview-view");
  const address = open.url || previewAddress(open.path);
  preview.changedAt = preview.newerAt = null;
  if (open.kind === "text") {
    showPreviewText(address, view);
    return;
  }
  const what = document.createElement(open.kind === "picture" ? "img" : "iframe");
  what.setAttribute(open.kind === "picture" ? "alt" : "title", open.name);
  if (open.kind === "page" || open.kind === "server") {
    // A dev server has an address, and so an origin, of its own. A file has not and must not get ours.
    const own = open.kind === "server" ? " allow-same-origin" : "";
    what.setAttribute("sandbox", `allow-scripts allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox${own}`);
  }
  what.setAttribute("src", address);
  view.replaceChildren(what);
}

async function showPreviewText(address, view) {
  const shown = paintPreview.shown;
  let html = "";
  try {
    const res = await fetch(address);
    if (!res.ok) throw new Error("gone");
    html = `<div class="ai-prose preview-text">${formatMarkdownLite(await res.text())}</div>`;
  } catch (_) {
    html = '<p class="preview-empty">This file is not there any more.</p>';
  }
  if (shown === paintPreview.shown) view.innerHTML = html;
}

/** Shows a file or a server in the drawer, wherever the click was. */
function openPreview(what) {
  if (state.stageTakeover) toggleImmersiveStage(false);
  setDrawerOpen(true);
  preview.open = what;
  showDrawerTab.chosen = true;
  if (preview.isOn) paintPreview();
  else showDrawerTab("preview");
}

function openPreviewFile(path) {
  const item = preview.items.find((one) => one.path === path);
  if (item) openPreview({ kind: item.kind, name: path.slice(path.lastIndexOf("/") + 1), path });
}

function closePreview() {
  preview.open = null;
  paintPreview();
  loadPreviews();
}

/** `localhost:3000`, `:3000`, `3000` or a full address of this computer as an address, or "". */
function localAddress(typed) {
  const text = typed.trim().replace(/^:?(\d{2,5})(?=\/|$)/, "localhost:$1");
  let url;
  try {
    url = new URL(/^https?:\/\//i.test(text) ? text : `http://${text}`);
  } catch (_) {
    return "";
  }
  if (!["localhost", "127.0.0.1", "[::1]", "0.0.0.0"].includes(url.hostname)) return "";
  // Mirk does not show itself.
  if ((url.port || "80") === (location.port || "80")) return "";
  url.hostname = "localhost";
  return url.href;
}

/** Loads the open file again when it, or something that its page has loaded, was changed. A time has to be
    seen twice: until then the file may be half written. */
async function followPreview() {
  if (!preview.open?.path || !isPreviewSeen() || document.hidden || followPreview.isBusy) return;
  const shown = paintPreview.shown;
  followPreview.isBusy = true;
  try {
    const res = await api(`/api/v1/previews/${encodeURIComponent(preview.ticket)}`, {}, { patient: true });
    if (res.status === 404) return void loadPreviews();
    if (!res.ok) return;
    const at = (await res.json()).changed_at_ms;
    if (shown !== paintPreview.shown) return;
    if (preview.changedAt === null) preview.changedAt = at;
    else if (at !== preview.changedAt && at === preview.newerAt) loadPreviewView();
    else preview.newerAt = at;
  } catch (_) {
    // The next look says more.
  } finally {
    followPreview.isBusy = false;
  }
}

/** The file of this chat that a text in a message names, or undefined. */
function previewNamed(text) {
  const plain = (path) => path.trim().replace(/\\/g, "/").replace(/^\/\/\?\//, "").toLowerCase();
  let name = plain(text).replace(/^\.\//, "").replace(/:\d+(:\d+)?$/, "");
  if (!/\.[a-z]+$/.test(name)) return undefined;
  // The full address of a file: only what is in the folder of the chat, and exactly that one.
  const isFull = /^([a-z]:)?\//.test(name);
  if (isFull) {
    const folder = `${plain(preview.folder || "").replace(/\/+$/, "")}/`;
    if (folder === "/" || !name.startsWith(folder)) return undefined;
    name = name.slice(folder.length);
  }
  const known = preview.items.filter((item) => item.in_chat || item.kind === "page");
  const only = isFull ? [] : known.filter((item) => item.path.toLowerCase().endsWith(`/${name}`));
  return known.find((item) => item.path.toLowerCase() === name) || (only.length === 1 ? only[0] : undefined);
}

/** Names of files that can be shown are buttons in the messages. */
function markPreviewNames() {
  if (preview.threadId !== state.activeThreadId || !preview.items.length) return;
  document.querySelectorAll(".ai-prose .inline-code, .diff-path").forEach((el) => {
    if (el.dataset.previewPath) return;
    const item = previewNamed(el.textContent);
    if (!item) return;
    el.dataset.previewPath = item.path;
    el.classList.add("is-previewable");
    el.setAttribute("role", "button");
    el.setAttribute("tabindex", "0");
    el.setAttribute("title", "Show in Preview");
  });
}

function initPreview() {
  const el = (id) => document.getElementById(id);
  const openFrom = (target) => {
    const row = target.closest?.("[data-preview-path], [data-preview-url]");
    if (!row) return false;
    const { previewPath, previewUrl } = row.dataset;
    if (previewPath) openPreviewFile(previewPath);
    else openPreview({ kind: "server", name: previewUrl.replace(/^https?:\/\//, ""), url: previewUrl });
    return true;
  };
  document.addEventListener("click", (ev) => openFrom(ev.target));
  document.addEventListener("keydown", (ev) => {
    if ((ev.key === "Enter" || ev.key === " ") && ev.target.classList?.contains("is-previewable")) {
      ev.preventDefault();
      openFrom(ev.target);
    }
  });
  el("preview-back-btn").addEventListener("click", closePreview);
  el("preview-reload-btn").addEventListener("click", loadPreviewView);
  el("preview-phone-btn").addEventListener("click", () => {
    preview.isPhone = !preview.isPhone;
    el("preview-phone-btn").setAttribute("aria-pressed", String(preview.isPhone));
    paintPreview();
  });
  el("preview-address-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const url = localAddress(el("preview-address").value);
    if (!url) {
      showToast("Enter an address of this computer, such as localhost:3000.", true);
      return;
    }
    openPreview({ kind: "server", name: url.replace(/^https?:\/\//, ""), url });
  });
  if (window.MIRK_WEB) {
    el("preview-address-form").hidden = true;
    el("preview-browser-link").hidden = true;
  }
  setInterval(followPreview, 1200);
}

function renderTasksDrawer() {
  renderPlan();
  const listEl = document.getElementById("tasks-list-container");
  const progText = document.getElementById("tasks-progress-text");
  const progFill = document.getElementById("tasks-progress-fill");
  const actionsBar = document.getElementById("tasks-actions-bar");
  const runBtn = document.getElementById("run-pending-tasks-btn");
  const runLabel = document.getElementById("run-pending-tasks-label");
  const clearBtn = document.getElementById("clear-done-tasks-btn");
  if (!listEl) return;

  const total = state.tasks.length;
  const doneCount = state.tasks.filter((t) => t.status === "completed").length;
  const pendingCount = state.tasks.filter(
    (t) => t.status === "pending" || t.status === "in_progress"
  ).length;
  const clearableCount = state.tasks.filter(
    (t) => t.status === "completed" || t.status === "failed" || t.status === "cancelled"
  ).length;
  const busy = isSessionWorking();

  if (progText) progText.textContent = `${doneCount} / ${total}`;
  if (progFill) {
    progFill.style.width = total === 0 ? "0%" : `${(doneCount / total) * 100}%`;
  }
  if (actionsBar) {
    actionsBar.style.display = pendingCount > 0 || clearableCount > 0 ? "flex" : "none";
  }
  if (runBtn) {
    runBtn.style.display = pendingCount > 0 ? "inline-flex" : "none";
    runBtn.disabled = busy;
    if (runLabel) {
      runLabel.textContent = busy
        ? `Running (${pendingCount} left)…`
        : `Run Pending (${pendingCount})`;
    }
  }
  if (clearBtn) {
    clearBtn.style.display = clearableCount > 0 ? "inline-flex" : "none";
  }

  if (total === 0) {
    listEl.innerHTML =
      '<div style="font-size:12px;color:var(--text-muted);padding:8px 2px;">No task steps yet. Add steps below or keep <strong>Auto-Finish</strong> enabled so Mirk plans and executes multi-step goals automatically.</div>';
  } else {
    const seen = renderTasksDrawer._seen || new Set();
    listEl.innerHTML = state.tasks
      .map((t, idx) => {
        const isDone = t.status === "completed";
        const isRunning = t.status === "in_progress";
        const brand = providerBrand(t.model_name);
        const meta = [
          t.model_name ? escapeHtml(t.model_name) : "",
          t.effort && t.effort !== "Auto" ? `Effort: ${escapeHtml(t.effort)}` : "",
        ].filter(Boolean);
        const stepNum = t.step_index > 0 ? t.step_index : idx + 1;
        const ringCls = isRunning
          ? "task-ring"
          : isDone
          ? "task-ring"
          : "task-ring is-step-num";
        const ringInner = isDone ? "✓" : isRunning ? "" : String(stepNum);
        return `
          <div class="task-row ${isDone ? "is-done" : ""}${isRunning ? " is-running" : ""}${seen.has(t.task_id) ? "" : " is-new"}" role="checkbox" aria-checked="${isDone ? "true" : "false"}" tabindex="0" data-kbd-click data-task-toggle="${escapeHtml(
          t.task_id
        )}" data-cur-status="${escapeHtml(t.status)}">
            <span class="${ringCls}">${ringInner}</span>
            <div style="min-width:0;flex:1;">
              <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
                <div class="task-title" style="flex:1;min-width:0;">${escapeHtml(t.title)}</div>
                ${isRunning ? '<span class="task-status-badge is-running">Running</span>' : ""}
              </div>
              ${t.status === "needs_changes" ? '<span class="task-status-badge is-open">Needs changes</span>' : ""}
              ${t.status === "failed" ? '<span class="subtle-meta-pill">Failed</span>' : ""}
              ${t.status === "cancelled" ? '<span class="subtle-meta-pill">Not run</span>' : ""}
              ${
                meta.length
                  ? `<div class="task-submeta">${t.model_name ? brand.svg : ""}<span>${meta.join(" · ")}</span></div>`
                  : ""
              }
            </div>
            <button type="button" class="task-del-btn" data-task-delete="${escapeHtml(
              t.task_id
            )}" title="Remove task step" aria-label="Remove task step">×</button>
          </div>`;
      })
      .join("");
    renderTasksDrawer._seen = new Set(state.tasks.map((t) => t.task_id));

    listEl.querySelectorAll("[data-task-delete]").forEach((delBtn) => {
      delBtn.addEventListener("click", async (ev) => {
        ev.stopPropagation();
        const tid = delBtn.getAttribute("data-task-delete");
        if (!tid) return;
        const res = await taskRequest(`/api/v1/tasks/${encodeURIComponent(tid)}`, "DELETE");
        if (res) {
          const data = await res.json();
          state.tasks = data.tasks || state.tasks.filter((x) => x.task_id !== tid);
          renderTasksDrawer();
        }
      });
    });

    listEl.querySelectorAll("[data-task-toggle]").forEach((row) => {
      row.addEventListener("click", async (ev) => {
        if (ev.target.closest("[data-task-delete]")) return;
        const tid = row.getAttribute("data-task-toggle");
        const cur = row.getAttribute("data-cur-status");
        const next = cur === "completed" ? "pending" : "completed";
        const saved = await taskRequest(`/api/v1/tasks/${encodeURIComponent(tid)}`, "PATCH", { status: next });
        if (!saved) return;
        const found = state.tasks.find((x) => x.task_id === tid);
        if (found) found.status = next;
        renderTasksDrawer();
        document
          .querySelector(`[data-task-toggle="${CSS.escape(tid)}"]`)
          ?.focus();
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
      const headerActions = `
        <div style="display:flex;gap:6px;margin-bottom:6px;">
          <button type="button" class="msg-queued-btn" data-drawer-queue-run="1">Run next</button>
          <button type="button" class="msg-queued-btn" data-drawer-queue-clear="1">Clear all</button>
        </div>`;
      const handed = state.pendingQueue.filter((q) => q.handed).length;
      qBox.innerHTML =
        headerActions +
        state.pendingQueue
          .map(
            (q, i) =>
              `<div class="task-row" style="align-items:center;"><span class="subtle-meta-pill">${
                q.handed ? "Sent" : `#${i + 1 - handed}`
              }</span><span class="task-title" style="flex:1;">${escapeHtml(q.prompt)}</span>${
                q.handed
                  ? ""
                  : `<button type="button" class="msg-queued-btn" data-drawer-queue-rm="${escapeHtml(
                      q.queue_id || ""
                    )}" title="Remove" aria-label="Remove">✕</button>`
              }</div>`
          )
          .join("");
      qBox.querySelector("[data-drawer-queue-run]")?.addEventListener("click", () => {
        if (isQueueHeld()) runHeld();
        else cancelActiveTurn({ clearQueue: false });
      });
      qBox.querySelector("[data-drawer-queue-clear]")?.addEventListener("click", (ev) => {
        if (armDestructive(ev.currentTarget, "Clear all")) cancelActiveTurn({ queueOnly: true });
      });
      qBox.querySelectorAll("[data-drawer-queue-rm]").forEach((btn) => {
        btn.addEventListener("click", () => {
          const qid = btn.getAttribute("data-drawer-queue-rm");
          if (qid && armDestructive(btn, "Remove")) cancelActiveTurn({ queueId: qid });
        });
      });
    }
  }
}

async function loadWorkflowDrawer() {
  // Until the first check of the tools is over there is no answer, and each request holds a connection.
  const res = await api("/api/v1/workflows/default", {}, { patient: !state.providers.length });
  if (!res.ok) return;
  state.workflowData = await res.json();
  const container = document.getElementById("workflow-steps-container");
  const steps = state.workflowData?.compiled?.topological_steps || [];
  if (!container) return;

  if (steps.length === 0) {
    container.innerHTML = `
      <div style="padding:10px 4px;font-size:12px;color:var(--text-muted);line-height:1.5;">
        Connect at least one company SDK to build a multi-agent workflow plan.
      </div>`;
    return;
  }

  container.innerHTML = steps
    .map((st, idx) => {
      const b = providerBrand(st.routing.selected_model_name);
      const eff = st.routing.selected_effort
        ? st.routing.selected_effort.charAt(0).toUpperCase() +
          st.routing.selected_effort.slice(1)
        : "High";
      return `
        <div class="wf-step-card">
          <div style="display:flex;justify-content:space-between;align-items:center;">
            <strong style="font-size:12.5px;">0${Number(st.order_index) || 0} · ${escapeHtml(st.node.title)}</strong>
          </div>
          <div style="display:flex;align-items:center;gap:6px;font-size:11.5px;color:var(--text-secondary);">
            ${b.svg}
            <span>${escapeHtml(st.routing.selected_model_name)}</span>
            <span>·</span>
            <span>Effort: ${escapeHtml(eff)}</span>
          </div>
        </div>
        ${idx < steps.length - 1 ? '<div class="wf-connector"></div>' : ""}`;
    })
    .join("");
}

/* ---------- Modals: providers & project folder ---------- */
function openBrainModal(tab = "companies", provider = null) {
  const modal = document.getElementById("brain-modal-backdrop");
  if (!modal) return;
  pointedProvider = provider;
  // What it said the last time is old.
  if (!modal.classList.contains("is-open")) document.getElementById("sdk-action-banner").style.display = "none";
  openModal(modal);
  loadDevslyStatus();
  if (tab === "companies") {
    loadComputers();
    loadWebPart();
    loadTokenReport();
    loadUsage(false, true);
  }
  document.querySelectorAll("[data-mtab]").forEach((b) => {
    b.classList.toggle("is-active", b.getAttribute("data-mtab") === tab);
  });
  document.getElementById("modal-pane-companies").style.display =
    tab === "companies" ? "flex" : "none";
  document.getElementById("modal-pane-bench").style.display =
    tab === "bench" ? "flex" : "none";
  renderConnectionsModal();
}

/* ---------- The page at the address of a server, behind its password ---------- */
/** What the service knows about it, or null. */
async function askAboutWeb() {
  const res = await api("/api/v1/web").catch(() => null);
  return res?.ok ? res.json() : null;
}

async function loadWebPart() {
  if (!window.MIRK_WEB) return;
  const part = document.getElementById("web-part");
  part.hidden = false;
  const web = await askAboutWeb();
  if (!web) return;
  const devices = [...web.devices].sort((a, b) => b.used - a.used);
  document.getElementById("web-devices").innerHTML = devices
    .map(
      ({ name, from, used }) =>
        `<li><span>${escapeHtml(name)}</span><span>${escapeHtml(from)} · ${timeHtml(new Date(used * 1000).toISOString())}</span></li>`
    )
    .join("");
}

async function signOutOfWeb(everywhere) {
  const res = await api(everywhere ? "/sign-out?everywhere" : "/sign-out", { method: "POST" }).catch(() => null);
  if (!res?.ok) return showSdkBanner("Could not sign out. Try again in a moment.", true);
  localStorage.removeItem("mirk_web_key");
  location.replace("/sign-in");
}

/** Without a new certificate nobody gets to this page any more, so somebody has to know in time. */
async function warnAboutWeb() {
  const web = await askAboutWeb();
  if (!web?.tell) return;
  const days = Math.max(0, Math.round((web.until - Date.now() / 1000) / 86400));
  showToast(`In ${plural(days, "day")} this page stops opening. To see why, run on your server: mirk web on`, true);
}

function initWeb() {
  if (!window.MIRK_WEB) return;
  document.querySelectorAll("[data-here]").forEach((el) => (el.textContent = HERE_NAME));
  document.getElementById("web-sign-out").addEventListener("click", () => signOutOfWeb(false));
  document.getElementById("web-sign-out-all").addEventListener("click", (ev) => {
    if (armDestructive(ev.currentTarget, "Sign out everywhere")) signOutOfWeb(true);
  });
  setTimeout(warnAboutWeb, 4000);
}

/** Providers with one card in front, for the places that point there. */
function openProviderCard(id) {
  openBrainModal("companies", id);
  const pid = providerById(id)?.provider_id || id;
  const card = document.querySelector(`#companies-toggle-list [data-pid="${CSS.escape(pid)}"]`);
  card?.scrollIntoView({ block: "nearest" });
  card?.focus({ preventScroll: true });
}

/* ---------- Opening a project: search, the folder window of the system, a list for browsers ---------- */
const newFolderChoice = (threadId = null) => ({ threadId, problem: "", busy: "", here: null });

/** `threadId`: the chat that needs a folder. `here`: the folder that a browser looks into. */
let folderChoice = newFolderChoice();
/** What was found last. It is shown at once the next time, while Mirk looks again. */
let foundProjects = { list: null, home: "", problem: "" };

const isFolderDialogOpen = () => document.getElementById("folder-modal-backdrop").classList.contains("is-open");
const hasFolderWindow = () => typeof window.ipc?.postMessage === "function";
const looksLikePath = (text) => /[\\/]|^[a-z]:/i.test(text);
/** "Copy as path" in Windows puts quotes around it. */
const typedFolder = () => document.getElementById("folder-search").value.trim().replace(/^"(.*)"$/, "$1").trim();

const FOLDER_MARK = '<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>';
const UP_MARK = '<path d="M12 19V5"/><path d="m5 12 7-7 7 7"/>';
const NEW_FOLDER_MARK = `${FOLDER_MARK}<path d="M12 11v6"/><path d="M9 14h6"/>`;
const COMPUTER_MARK = '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8"/><path d="M12 16v4"/>';
const lineIcon = (mark) =>
  `<svg class="folder-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${mark}</svg>`;

/** A folder of this or of another computer: the way up, then the folders in it. */
function folderListHtml(folder) {
  const row = (target, name, mark, first) => `
    <button type="button" class="connect-item" data-connect-folder="${escapeHtml(target)}"${first ? " data-connect-first" : ""}>
      ${lineIcon(mark)}
      <span class="connect-item-title">${escapeHtml(name)}</span>
    </button>`;
  const edge = /^([a-z]:|\\\\)/i.test(folder.path) ? "\\" : "/";
  const inside = (name) => `${folder.path.replace(/[\\/]$/, "")}${edge}${name}`;
  return `
    <div class="connect-list" role="group" aria-label="Folders in ${escapeHtml(folder.path)}">
      ${folder.parent ? row(folder.parent, "Up one folder", UP_MARK, true) : ""}
      ${folder.folders.map((name, i) => row(inside(name), name, FOLDER_MARK, !folder.parent && i === 0)).join("")}
      ${folder.folders.length ? "" : '<p class="remote-hint">There are no folders in here.</p>'}
    </div>
    ${folder.folders.length >= FOLDERS_AT_MOST ? '<p class="remote-hint">Not all folders are listed. Type the path of another one.</p>' : ""}`;
}

/** The home folder is the same for all of them, so it is left out. */
function shortFolder(path) {
  const { home } = foundProjects;
  const rest = home && path.toLowerCase().startsWith(home.toLowerCase()) ? path.slice(home.length) : null;
  return rest !== null && /^([\\/]|$)/.test(rest) ? `~${rest}` : path;
}

const parentOf = (path) => path.replace(/[\\/]+$/, "").replace(/[\\/][^\\/]*$/, "");
const nameOfFolder = (path) => splitPathParts(String(path || "").replace(/[\\/]+$/, "")).base.toLowerCase();

/** A project is known by the name that it has in the list of chats, and by that of its folder. Two folders
    with the same name have different ones there: `shop` and `shop (old)`. */
const namesOfProject = ({ name, folder_name: known }) => [known || name, name];

/** Whether this is exactly the name of the project: 0 for the first of its names, -1 for none. */
const isNamed = (project, name) => namesOfProject(project).findIndex((one) => one.toLowerCase() === name);

/** The projects that fit what is typed, the folder that a chat looks for first. */
function fittingProjects(typed) {
  const words = typed.toLowerCase().split(/\s+/).filter(Boolean);
  const list = (foundProjects.list || []).filter((project) => {
    // Only what can be seen: the way to the home folder has letters too.
    const text = [...namesOfProject(project), shortFolder(project.path)].join(" ").toLowerCase();
    return words.every((word) => text.includes(word));
  });
  const { threadId } = folderChoice;
  const lost = threadId && nameOfFolder(state.threads.find((t) => t.thread_id === threadId)?.working_dir);
  const whole = typed.toLowerCase();
  const rank = (project) => {
    const place = isNamed(project, whole || lost);
    if (place >= 0) return place;
    return whole && namesOfProject(project).some((name) => name.toLowerCase().startsWith(whole)) ? 2 : 3;
  };
  return list.sort((a, b) => rank(a) - rank(b));
}

function folderRows() {
  const { threadId } = folderChoice;
  const typed = typedFolder();
  const isPath = looksLikePath(typed);
  const projects = fittingProjects(typed);
  const act = (name, mark, title, sub = "") => ({ act: name, mark, title, sub });
  const acts = [act("choose", FOLDER_MARK, "Choose a folder…", hasFolderWindow() ? "or drop it on this window" : "")];
  if (!threadId) acts.push(act("elsewhere", COMPUTER_MARK, "On another computer…"));
  const first = [];
  if (isPath) first.push(act("path", FOLDER_MARK, "Open this folder", typed));
  // It has exactly this name, so Enter means this one.
  const meant = projects.find((project) => isNamed(project, typed.toLowerCase()) >= 0);
  if (meant) first.push(meant);
  // Before all are found, nobody knows whether there is one.
  const isLooking = !foundProjects.list && !foundProjects.problem;
  const create = typed && !isPath && !threadId && !meant && !isLooking ? [act("create", NEW_FOLDER_MARK, `Create “${typed}”`, "a new, empty project")] : [];
  const others = projects.filter((p) => p !== meant);
  const fresh = others.filter((p) => threadId || !p.folder_name);
  const known = others.filter((p) => !threadId && p.folder_name);
  const groups = [
    { title: `On ${HERE_NAME}`, rows: fresh },
    { title: "Already in Mirk", rows: known },
  ];
  // Who types looks for one of them. Who does not wants to see the ways first.
  return typed ? [{ rows: first }, ...groups, { rows: [...create, ...acts] }] : [{ rows: acts }, ...groups];
}

function folderRowHtml(row, isNext) {
  const what = row.act ? `data-folder-act="${row.act}"` : `data-folder-path="${escapeHtml(row.path)}"`;
  const [title] = row.act ? [row.title] : namesOfProject(row);
  // Under another name, the folder itself tells which one it is.
  const sub = row.act ? row.sub : shortFolder(title === row.name ? parentOf(row.path) : row.path);
  return `
    <button type="button" class="connect-item is-line${isNext ? " is-next" : ""}" ${what}${row.path ? ` title="${escapeHtml(row.path)}"` : ""}>
      ${lineIcon(row.mark || FOLDER_MARK)}
      <span class="connect-item-title">${escapeHtml(title)}</span>
      <span class="connect-item-sub">${escapeHtml(sub)}</span>
      <span class="thread-time">${isNext ? '<kbd aria-hidden="true">↵</kbd>' : escapeHtml(relTime(row.used_at))}</span>
    </button>`;
}

function folderChoicesHtml() {
  // While Mirk still looks, the row that is meant may not be there yet.
  let isNext = Boolean(typedFolder()) && Boolean(foundProjects.list || foundProjects.problem || looksLikePath(typedFolder()));
  const groupHtml = ({ title, rows }) => {
    if (!rows.length) return "";
    const html = rows.map((row) => {
      const shown = folderRowHtml(row, isNext);
      isNext = false;
      return shown;
    });
    return `${title ? `<p class="remote-label">${title}</p>` : ""}<div role="group"${title ? ` aria-label="${title}"` : ""}>${html.join("")}</div>`;
  };
  const { list, problem } = foundProjects;
  const hint = problem || (list ? "" : "Looking for projects…");
  return `
    <div class="connect-list folder-list">${folderRows().map(groupHtml).join("")}</div>
    ${hint ? `<p class="remote-hint">${escapeHtml(hint)}</p>` : ""}`;
}

function renderFolderDialog() {
  const body = document.getElementById("folder-body");
  const { here, problem, busy, threadId } = folderChoice;
  document.getElementById("folder-modal-title").textContent = here
    ? "Choose a folder"
    : threadId
      ? "Where is the folder of this chat?"
      : "Open a project";
  document.getElementById("folder-back").hidden = !here;
  const take = `<div class="connect-foot"><button type="button" class="quiet-btn is-solid" data-folder-act="take">${
    threadId ? "Use this folder" : "Open this folder"
  }</button></div>`;
  const restoreFocus = keepFocus(body);
  body.setAttribute("aria-busy", busy ? "true" : "false");
  body.innerHTML = `${problemHtml(problem)}${here ? folderListHtml(here) + take : folderChoicesHtml()}${
    busy ? `<p class="remote-hint" role="status">${escapeHtml(busy)}</p>` : ""
  }`;
  restoreFocus();
}

function setFolderChoice(changes) {
  Object.assign(folderChoice, changes);
  if (isFolderDialogOpen()) renderFolderDialog();
}

async function openFolderModal(threadId = null) {
  if (threadId && openComputer()) {
    openConnectDialog({ host: openComputer(), step: "folder", threadId });
    return;
  }
  folderChoice = newFolderChoice(threadId);
  const search = document.getElementById("folder-search");
  search.value = "";
  openModal(document.getElementById("folder-modal-backdrop"));
  search.focus();
  renderFolderDialog();
  await findProjects();
}

async function findProjects() {
  try {
    const res = await api("/api/v1/fs/discover-projects", {}, { patient: true });
    if (!res.ok) throw new Error();
    const { projects, home } = await res.json();
    foundProjects = { list: projects || [], home: home || "", problem: "" };
  } catch (_) {
    foundProjects.problem = "Mirk could not look for projects.";
  }
  if (isFolderDialogOpen() && !folderChoice.here) renderFolderDialog();
}

/** Opens a project, or gives the chat its folder. The dialog stays when that fails. */
async function takeFolder(name, path) {
  if (folderChoice.busy) return;
  const choice = folderChoice;
  setFolderChoice({ busy: "Opening…", problem: "" });
  const isDone = await attachRealProjectFolder(name, path, choice.threadId);
  if (choice !== folderChoice) return;
  setFolderChoice({ busy: "" });
  if (!isDone) return;
  closeModal(document.getElementById("folder-modal-backdrop"));
  // The next thing to do there is to write.
  document.getElementById("composer-input").focus();
}

/** The folder window of Windows, or a list where Mirk runs in a browser. */
function chooseFolder() {
  if (folderChoice.busy) return;
  if (!hasFolderWindow()) {
    lookInto("");
    return;
  }
  setFolderChoice({ busy: "Choose a folder in the window that opened.", problem: "" });
  sendDesktopIpc("win:choose_folder");
}

/** What the person chose in the folder window or dropped. Nothing: the window was closed. */
function onFolderChosen({ path, problem }) {
  setFolderChoice({ busy: "", problem: problem || "" });
  if (path) takeFolder(null, path);
  else if (problem && !isFolderDialogOpen()) showToast(problem, true);
}

async function lookInto(path) {
  if (folderChoice.busy) return;
  const choice = folderChoice;
  setFolderChoice({ busy: "Opening the folder…", problem: "" });
  const answer = await askMirk(`/api/v1/fs/folder${path ? `?path=${encodeURIComponent(path)}` : ""}`);
  if (choice !== folderChoice) return;
  setFolderChoice({ busy: "", problem: answer.problem || "", here: answer.data || choice.here });
  if (!answer.data) return;
  const search = document.getElementById("folder-search");
  search.value = answer.data.path;
  // The end of a long path says more than its beginning.
  search.scrollLeft = search.scrollWidth;
  document.getElementById("folder-body").querySelector("[data-connect-first]")?.focus();
}

function leaveFolderList() {
  const search = document.getElementById("folder-search");
  search.value = "";
  setFolderChoice({ here: null, problem: "" });
  search.focus();
}

function onFolderAction(btn) {
  const { folderAct: act, folderPath: path, connectFolder } = btn.dataset;
  if (connectFolder) return lookInto(connectFolder);
  if (path) {
    const project = foundProjects.list.find((p) => p.path === path);
    // It is outside the home folder: only a choice in the folder window allows it.
    if (project.needs_choice && hasFolderWindow()) return chooseFolder();
    return takeFolder(project.folder_name || project.name, path);
  }
  // A path that was typed since counts, not the folder whose list is still there.
  if (act === "take") return takeFolder(null, typedFolder() || folderChoice.here.path);
  if (act === "path") return takeFolder(null, typedFolder());
  if (act === "create") return takeFolder(typedFolder(), null);
  if (act === "choose") return chooseFolder();
  openConnectDialog();
}

/** Arrow keys go through the rows. Typing always goes on in the field. */
function onFolderKey(ev) {
  const search = document.getElementById("folder-search");
  const step = { ArrowDown: 1, ArrowUp: -1 }[ev.key];
  if (step) {
    const stops = [search, ...document.getElementById("folder-body").querySelectorAll("button")];
    ev.preventDefault();
    stops[Math.min(Math.max(stops.indexOf(document.activeElement) + step, 0), stops.length - 1)].focus();
  } else if (ev.key.length === 1 && ev.key !== " " && !ev.ctrlKey && !ev.metaKey && !ev.altKey && document.activeElement !== search) {
    if (folderChoice.here) goToFolderWith(ev);
    else search.focus();
  }
}

/** In a list of folders a letter goes to the next folder that begins with it, as in Explorer. */
function goToFolderWith(ev) {
  const rows = [...document.getElementById("folder-body").querySelectorAll("[data-connect-folder]")];
  const at = rows.indexOf(document.activeElement);
  const begins = (row) => row.textContent.trim().toLowerCase().startsWith(ev.key.toLowerCase());
  ev.preventDefault();
  [...rows.slice(at + 1), ...rows.slice(0, at + 1)].find(begins)?.focus();
}

/** Shows what happens to what is dragged over the window. `null`: nothing is. */
function showDropHint(isFolder) {
  const hint = document.getElementById("drop-hint");
  const isInDialog = isFolderDialogOpen();
  hint.hidden = isFolder === null || (!isInDialog && isDialogOpen());
  if (hint.hidden) return;
  const opens = isInDialog && folderChoice.threadId ? "Drop to use this folder" : "Drop to open it as a project";
  const names = isInDialog ? "Drop one folder" : "Drop to add it to the message";
  hint.querySelector("strong").textContent = isFolder ? opens : names;
  hint.querySelector("span").textContent = isFolder && !isInDialog ? "Over the message box, its path goes into the message." : "";
}

function isDialogOpen() {
  return Boolean(document.querySelector(".modal-backdrop.is-open"));
}

/** The window tells where dropped files are; a page never learns that from the browser itself. */
function onDropped({ folders, files, pictures = [], x, y }) {
  showDropHint(null);
  const isInDialog = isFolderDialogOpen();
  if (!isInDialog && isDialogOpen()) return;
  const at = document.elementFromPoint(x / window.devicePixelRatio, y / window.devicePixelRatio);
  if (folders.length === 1 && !files.length && (isInDialog || !at?.closest(".composer-zone"))) {
    if (!isInDialog) folderChoice = newFolderChoice();
    if (folderChoice.busy) return;
    setFolderChoice({ busy: "Opening…", problem: "" });
    // The window has the folder. Only when it is opened may Mirk use it.
    sendDesktopIpc("win:open_dropped");
  } else if (isInDialog) {
    showToast("Drop one folder.", true);
  } else {
    if (pictures.length) {
      const bytes = ({ data }) => Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
      addPictures(pictures.map((one) => new Blob([bytes(one)], { type: one.kind })));
    }
    if (folders.length || files.length) takePaths([...folders, ...files]);
  }
}

function initFolderDialog() {
  const on = (id, event, does) => document.getElementById(id).addEventListener(event, does);
  const close = () => closeModal(document.getElementById("folder-modal-backdrop"));
  on("new-folder-btn", "click", () => openFolderModal());
  on("close-folder-modal-btn", "click", close);
  on("folder-back", "click", leaveFolderList);
  on("folder-modal-backdrop", "click", (ev) => ev.target === ev.currentTarget && close());
  on("folder-modal-backdrop", "keydown", onFolderKey);
  on("folder-search", "input", () => folderChoice.here || setFolderChoice({ problem: "" }));
  on("folder-form", "submit", (ev) => {
    ev.preventDefault();
    if (folderChoice.here) lookInto(typedFolder());
    else {
      const next = document.getElementById("folder-body").querySelector(".is-next");
      if (next) onFolderAction(next);
    }
  });
  on("folder-body", "click", (ev) => {
    const btn = ev.target.closest("button");
    if (btn) onFolderAction(btn);
  });
  window.__mirkFolderChosen = onFolderChosen;
  window.__mirkDragged = showDropHint;
  window.__mirkDropped = onDropped;
}

async function attachRealProjectFolder(folderName, workingDir, threadId) {
  if (threadId && !workingDir) {
    showToast("Enter the full path to the project directory.", true);
    return false;
  }
  const res = await api(threadId ? `/api/v1/threads/${encodeURIComponent(threadId)}` : "/api/v1/folders", {
    method: threadId ? "PATCH" : "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      folder_name: folderName || null,
      working_dir: workingDir || null,
    }),
  }).catch(() => null);
  if (!res?.ok) {
    showToast(await responseErrorText(res, "Could not attach this directory"), true);
    return false;
  }
  if (threadId) {
    await loadFoldersAndThreads(false);
    if (state.activeThreadId === threadId) await openThread(threadId, { isReload: true });
    showToast("Project directory updated. You can resend the request.");
    return true;
  }
  const rec = await res.json();
  state.activeFolder = rec.folder_name;
  await loadFoldersAndThreads(false);
  return Boolean(await createNewThread(rec.folder_name));
}

/* ---------- Other computers, connected through the person's own ssh ---------- */

const computerPath = (host) => `/api/v1/computers/${encodeURIComponent(host)}`;
const computerOf = (host) => state.computers.list?.find((c) => c.host === host);

/** What the daemon answers: { data }, or { problem } in words for the person, with all it said in
    `details`. */
async function askMirk(path, method = "GET", body) {
  try {
    // Another computer can take its time.
    const res = await api(
      path,
      { method, ...(body && { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }) },
      { patient: true }
    );
    if (!res.ok) {
      const problem = await responseErrorText(res, "That did not work");
      return { problem, details: await res.json().catch(() => ({})) };
    }
    return { data: res.status === 204 ? {} : await res.json() };
  } catch (_) {
    return { problem: "Could not reach the Mirk service." };
  }
}

async function loadComputers() {
  const { data, problem } = await askMirk("/api/v1/computers");
  state.computers = data
    ? { list: data.computers || [], suggestions: data.suggestions || [], problem: "" }
    : { ...state.computers, problem };
  drawComputers();
}

/** Takes over what the daemon just said about one computer. */
function keepComputer(computer) {
  const list = state.computers.list || [];
  const isKnown = list.some((c) => c.host === computer.host);
  state.computers.list = isKnown ? list.map((c) => (c.host === computer.host ? computer : c)) : [...list, computer];
}

function onComputersUpdated() {
  if (state.computers.list) loadComputers();
  state.modelsThere.forEach((known) => (known.fresh = false));
  if (openComputer()) scheduleLivePreview();
  // Its rows name the connected computers.
  if (remoteList.tools) loadRemoteSessions(5000);
}

/** What is being done with a computer right now, and what went wrong with it last. */
const computerWork = new Map();
const computerProblems = new Map();

function drawComputers() {
  renderComputers();
  renderConnect();
}

/** Runs one request about a computer; the next click waits for its answer. */
async function workOnComputer(host, doing, path, method) {
  if (computerWork.has(host)) return null;
  computerWork.set(host, doing);
  computerProblems.delete(host);
  drawComputers();
  const answer = await askMirk(path, method);
  computerWork.delete(host);
  if (answer.problem) {
    computerProblems.set(host, answer.problem);
    announce(answer.problem);
  }
  return answer;
}

async function checkComputer(host) {
  const answer = await workOnComputer(host, `Looking at ${host}. This can take a minute.`, `${computerPath(host)}/check`, "POST");
  if (!answer) return;
  if (answer.data) {
    keepComputer(answer.data);
    announce(answer.data.message || `${host} is ready.`);
  }
  drawComputers();
}

async function disconnectComputer(host) {
  const answer = await workOnComputer(host, `Disconnecting ${host}…`, computerPath(host), "DELETE");
  if (!answer) return;
  if (answer.data) {
    state.computers.list = (state.computers.list || []).filter((c) => c.host !== host);
    state.modelsThere.delete(host);
    announce(`${host} is disconnected. Its chats stay in Mirk.`);
    document.getElementById("computers-add").focus();
  }
  drawComputers();
}

/** What Mirk can do with one tool there: [tone, words, details]. */
function toolStateThere(tool) {
  if (!tool.installed) return ["no", "Not installed", "Install it there, then check again."];
  if (!tool.enabled) return ["no", "Switched off in Mirk", ""];
  if (!tool.signed_in) return ["warn", "Sign in there", tool.message];
  const models = `${tool.models} model${tool.models === 1 ? "" : "s"}`;
  return ["ok", "Ready", joined(tool.version, models)];
}

function toolsThereHtml(computer) {
  if (!computer.tools.length) return "";
  return `<ul class="tools-there">${computer.tools
    .map((tool) => {
      const [tone, words, details] = toolStateThere(tool);
      return `<li class="is-${tone}">
        <span class="thread-icon" aria-hidden="true">${providerBrand(tool.provider_id).svg}</span>
        <span class="tool-there-text"><strong>${escapeHtml(tool.name)}</strong>${
          details ? `<span class="tool-there-more">${escapeHtml(details)}</span>` : ""
        }</span>
        <span class="tool-there-state">${words}</span>
      </li>`;
    })
    .join("")}</ul>`;
}

const problemHtml = (text) => (text ? `<p class="remote-hint remote-error" role="alert">${escapeHtml(text)}</p>` : "");

function computerProblem(computer) {
  return computerProblems.get(computer.host) || (computer.state === "error" ? computer.message : "");
}

const COMPUTER_STATES = {
  ready: '<span class="sdk-status-badge is-ok"><i class="status-dot" aria-hidden="true"></i>Connected</span>',
  error: '<span class="sdk-status-badge is-warn">Not reachable</span>',
  signin: '<span class="sdk-status-badge is-warn">Sign-in needed</span>',
  unknown: '<span class="sdk-status-badge">Not checked yet</span>',
};

function computerCardHtml(computer) {
  const host = escapeHtml(computer.host);
  const work = computerWork.get(computer.host);
  const checked = relTime(computer.checked_at);
  const facts = joined(computer.os, checked && `checked ${checked === "now" ? "just now" : `${checked} ago`}`);
  const button = (act, text, title) =>
    `<button type="button" class="selector-pill" data-computer-key="${act} ${host}" data-computer-act="${act}" data-host="${host}" title="${title}" aria-label="${text}: ${host}"${
      work ? ' aria-disabled="true"' : ""
    }>${text}</button>`;
  return `
    <div class="company-sdk-card computer-card" role="group" aria-label="${host}">
      <div class="computer-head">
        <span class="provider-mini-badge" aria-hidden="true">${computerIcon(14)}</span>
        <div class="computer-name"><strong>${host}</strong>${
          facts ? `<span class="company-sdk-sub">${escapeHtml(facts)}</span>` : ""
        }</div>
        ${COMPUTER_STATES[computer.needs_sign_in ? "signin" : computer.state] || ""}
      </div>
      ${toolsThereHtml(computer)}
      ${problemHtml(computerProblem(computer))}
      ${work ? `<p class="connect-status"><span class="skill-spin" aria-hidden="true"></span>${escapeHtml(work)}</p>` : ""}
      <div class="computer-acts">
        ${computer.needs_sign_in ? button("signin", "Sign in", "Answer what the computer asks") : ""}
        ${button("folder", "New project", "Choose a folder there and start a chat in it")}
        ${button("sessions", "Sessions", "Go on with a session that was begun there")}
        ${button("check", "Check again", "Look for the tools there again")}
        ${button("disconnect", "Disconnect", "Its chats stay in Mirk and can be read")}
      </div>
    </div>`;
}

let lastComputersHtml = "";

/** The part "Computers" of the Providers dialog. */
function renderComputers() {
  if (!isBrainTabOpen("companies")) return;
  const box = document.getElementById("computers-list");
  const { list, problem } = state.computers;
  const html = problemHtml(problem) + (list || []).map(computerCardHtml).join("");
  if (html === lastComputersHtml) return;
  lastComputersHtml = html;
  const restoreFocus = keepFocus(box);
  box.innerHTML = html;
  restoreFocus();
}

function onComputerAction(btn) {
  const { computerAct: act, host } = btn.dataset;
  if (computerWork.has(host)) return;
  if (act === "check") checkComputer(host);
  else if (act === "disconnect") {
    if (!armDestructive(btn, "Disconnect")) return;
    disarmDestructive(btn);
    disconnectComputer(host);
  } else openConnectDialog({ host, step: act });
}

/** The Connect dialog. `step` is "host" (which computer), "signin" (what its ssh asks), "computer" (its
    tools), "folder" or "sessions". `turn` goes up with every step, so that a late answer is known as one. */
const connect = { step: "host", turn: 0 };
const SESSIONS_PAGE = 50;
const CONNECT_BACK = { signin: "host", computer: "host", folder: "computer", sessions: "computer" };

const isConnectOpen = () => document.getElementById("connect-modal-backdrop").classList.contains("is-open");

function setConnect(patch) {
  Object.assign(connect, patch);
  renderConnect();
}

/** Opens the dialog at `step` of a connected computer, or at the question which one it is. `session` is
    a Claude session to go on with afterwards, `threadId` a chat that needs a new folder there. */
async function openConnectDialog({ host = "", step = "computer", session = null, threadId = null } = {}) {
  ["brain-modal-backdrop", "folder-modal-backdrop"].forEach((id) => closeModal(document.getElementById(id)));
  Object.assign(connect, { host, session, threadId, path: "", folder: null, sessions: null, errors: [], shown: SESSIONS_PAGE });
  document.getElementById("connect-host").value = host;
  openModal(document.getElementById("connect-modal-backdrop"));
  const isKnown = Boolean(computerOf(host));
  goToConnectStep(isKnown ? step : "host");
  focusConnect();
  const { turn } = connect;
  await loadComputers();
  if (!isKnown && turn === connect.turn && computerOf(host)) goToConnectStep(step);
}

function closeConnectDialog() {
  connect.turn += 1;
  endSignIn();
  // What was typed goes as well.
  renderConnect();
  closeModal(document.getElementById("connect-modal-backdrop"));
}

function goToConnectStep(step) {
  connect.turn += 1;
  endSignIn();
  setConnect({ step, busy: "", problem: "" });
  if (step === "folder") openFolderThere(connect.path);
  if (step === "sessions") loadSessionsThere();
  if (step === "computer" && computerOf(connect.host)?.state === "unknown") checkComputer(connect.host);
  if (step === "signin") signInThere(connect.host);
}

/** Shows what is being done, asks, and returns the answer; null when the person has gone on meanwhile. */
async function askInDialog(busy, path, method, body) {
  const turn = ++connect.turn;
  setConnect({ busy, problem: "" });
  const answer = await askMirk(path, method, body);
  if (turn !== connect.turn) return null;
  setConnect({ busy: "", problem: answer.problem || "" });
  return answer;
}

async function connectComputer(typed) {
  const host = typed.trim();
  if (connect.busy) return;
  if (!host) {
    setConnect({ problem: "Type the name of the computer first." });
    document.getElementById("connect-host").focus();
    return;
  }
  const turn = ++connect.turn;
  setConnect({ busy: `Connecting to ${host} and looking for Claude Code, Codex and Antigravity. This can take a minute.`, problem: "" });
  const { data, problem, details } = await askMirk("/api/v1/computers", "POST", { host });
  if (data) keepComputer(data);
  drawComputers();
  if (turn !== connect.turn) {
    showToast(problem || `${data.host} is connected.`, Boolean(problem));
    return;
  }
  // Right after a sign-in the same question would only go round in circles.
  if (details?.needs_sign_in && connect.step !== "signin") {
    setConnect({ host: details.host });
    goToConnectStep("signin");
    return;
  }
  if (problem) {
    if (connect.step !== "host") goToConnectStep("host");
    setConnect({ busy: "", problem });
    document.getElementById("connect-host").focus();
    return;
  }
  announce(`${data.host} is connected.`);
  await useComputer(data.host);
}

/* What ssh asks while the person signs in. The daemon passes each question on, and the answer goes
   straight to ssh: it is not kept here either. */

const signInPath = (id) => `/api/v1/computer-sign-ins/${encodeURIComponent(id)}`;

/** Nobody waits for the open sign-in any more. */
function endSignIn() {
  const { signIn } = connect;
  connect.signIn = null;
  if (signIn && signIn.state !== "done" && signIn.state !== "failed") askMirk(signInPath(signIn.id), "DELETE");
}

/** `replaces`: a sign-in that failed because the computer has a new key, which the person trusts. */
async function signInThere(host, replaces) {
  const turn = ++connect.turn;
  setConnect({ busy: `Connecting to ${host}…`, problem: "", signIn: null });
  let answer = await askMirk("/api/v1/computer-sign-ins", "POST", { host, replaces });
  let missed = 0;
  while (turn === connect.turn) {
    const { data, problem } = answer;
    // One lost answer is not the end: the daemon keeps the question.
    if (problem && connect.signIn && !answer.details && ++missed < 4) {
      await sleepMs(1000);
    } else if (problem) {
      setConnect({ busy: "", signIn: { state: "failed", kind: "other", message: problem } });
      return;
    } else {
      missed = 0;
      showSignIn(data);
      if (data.state === "failed") return;
      if (data.state === "done") {
        await connectComputer(host);
        return;
      }
    }
    if (turn !== connect.turn) return;
    answer = await askMirk(`${signInPath(connect.signIn.id)}?after=${connect.signIn.version}`);
  }
  // Closed before the daemon had said which one it is.
  if (answer.data?.id && answer.data.version === 0) askMirk(signInPath(answer.data.id), "DELETE");
}

function showSignIn(view) {
  const before = connect.signIn;
  if (before && view.version <= before.version) return;
  const busy = view.state === "working" ? (view.version ? "Checking…" : connect.busy) : "";
  setConnect({ signIn: view, busy });
}

async function answerSignIn(text) {
  const { signIn } = connect;
  if (signIn?.state !== "asking") return;
  const { turn } = connect;
  // The question goes away at once, and with it what was typed.
  setConnect({ signIn: { ...signIn, state: "working" }, busy: "Checking…" });
  const { problem } = await askMirk(signInPath(signIn.id), "POST", { question: signIn.question, answer: text });
  if (problem && turn === connect.turn) setConnect({ signIn: { state: "failed", kind: "other", message: problem }, busy: "" });
}

/** On the way to a computer another one can ask, so the names are those of the question. */
function signInField() {
  const { text, kind, from } = connect.signIn;
  const plain = text.replace(/^\([^)]*\) /, "").replace(/:$/, "");
  if (kind === "password") {
    const at = (from || "").lastIndexOf("@");
    const label = at > 0 ? `Password of ${from.slice(0, at)} on ${from.slice(at + 1)}` : `Password for ${connect.host}`;
    return { label, type: "password", go: "Sign in" };
  }
  if (kind === "passphrase") return { label: plain.replace(/^Enter p/, "P"), type: "password", go: "Unlock" };
  const isCode = /code|otp|token|one-time/i.test(text) && !/password/i.test(text);
  return { label: plain || "Answer", type: isCode ? "text" : "password", go: "Continue" };
}

const SIGN_IN_HINTS = {
  password: "Used once, and not saved. Mirk leaves a key of its own there, so it does not ask again.",
  passphrase: "It opens a key on this computer. If you do not know it, skip it: the computer may take a password.",
};

function signInQuestionHtml() {
  const { kind, from, fingerprint, again, question } = connect.signIn;
  if (kind === "trust") {
    return `
      <div id="connect-trust" class="connect-trust" tabindex="-1" data-connect-first>
        <p class="connect-intro">Your ssh does not know <strong>${escapeHtml(from || connect.host)}</strong> yet. If you know its fingerprint, for example from your hosting provider, compare it.</p>
        ${fingerprint ? `<code class="connect-code">${escapeHtml(fingerprint)}</code>` : ""}
      </div>
      <div class="connect-foot">
        <button type="button" class="quiet-btn" data-connect-act="host">Cancel</button>
        <button type="button" class="quiet-btn is-solid" data-connect-act="trust" aria-describedby="connect-trust">Yes, connect</button>
      </div>`;
  }
  const { label, type, go } = signInField();
  return `
    <form class="connect-form" data-sign-in-form autocomplete="off" novalidate>
      <label class="remote-label" for="connect-secret">${escapeHtml(label)}</label>
      <div class="remote-row connect-row">
        <input id="connect-secret" class="remote-input" data-connect-first data-question="${question}" type="${type}" spellcheck="false" autocapitalize="off" autocomplete="${
          type === "password" ? "off" : "one-time-code"
        }" aria-invalid="${again}" aria-describedby="connect-again connect-secret-note" />
        <button type="submit" class="quiet-btn is-solid">${go}</button>
      </div>
      <p id="connect-again" class="remote-hint remote-error" role="alert">${again ? "That was not right. Try it once more." : ""}</p>
      <p id="connect-secret-note" class="remote-hint">${SIGN_IN_HINTS[kind] || `${escapeHtml(from || connect.host)} asks for this.`}</p>
      ${kind === "passphrase" ? '<div><button type="button" class="quiet-btn" data-connect-act="skip">Skip this key</button></div>' : ""}
    </form>`;
}

function signInStepHtml() {
  const { signIn } = connect;
  if (signIn?.state === "asking") return signInQuestionHtml();
  if (signIn?.state !== "failed") return "";
  const { kind, message, fingerprint, command, can_replace: canReplace } = signIn;
  const code = (text) => `<code class="connect-code">${escapeHtml(text)}</code>`;
  const again = (text, act, isFirst) =>
    `<button type="button" class="quiet-btn${isFirst ? " is-solid" : ""}" data-connect-act="${act}"${isFirst ? " data-connect-first" : ""}>${text}</button>`;
  const more =
    kind === "changed"
      ? `${fingerprint ? `<span class="remote-label">Its key now</span>${code(fingerprint)}` : ""}
         <p class="remote-hint">${
           canReplace
             ? "Go on only if you know why the key has changed."
             : "If you know why, remove the old entry of this computer from the file known_hosts in your .ssh folder, then try again."
         }</p>`
      : command
        ? `<span class="remote-label">Run this there once to add Mirk's key, for example in the console of your hosting provider</span>${code(command)}`
        : "";
  return `
    ${problemHtml(message)}
    ${more}
    <div class="connect-foot">
      ${command ? again("Copy the command", "copy-command", false) : ""}
      ${canReplace ? again("Trust the new key", "trust-new", false) : ""}
      ${again("Try again", "signin", !canReplace)}
    </div>`;
}

/** Goes on with a connected computer: to the session the dialog was opened for, else to its tools. */
async function useComputer(host) {
  setConnect({ host, path: "", folder: null, sessions: null, errors: [], shown: SESSIONS_PAGE });
  goToConnectStep(connect.threadId ? "folder" : "computer");
  if (connect.session) await takeOverSession();
}

/** Opens the session once more, now that its computer may be connected. */
async function takeOverSession() {
  const turn = ++connect.turn;
  setConnect({ busy: "Opening the session…", problem: "" });
  const threadId = await openRemoteSession(connect.session, { again: true });
  if (turn !== connect.turn) return;
  if (threadId && !isRemoteCopy(state.activeThread)) {
    leaveConnectForChat();
    return;
  }
  const problem = threadId
    ? `Mirk did not find this session on ${connect.host}. It may run on another computer.`
    : "The session could not be opened.";
  setConnect({ busy: "", session: null, problem });
}

function leaveConnectForChat() {
  closeConnectDialog();
  document.getElementById("composer-input").focus();
}

async function openFolderThere(path) {
  connect.path = path;
  const query = path ? `?path=${encodeURIComponent(path)}` : "";
  const answer = await askInDialog("Opening the folder…", `${computerPath(connect.host)}/folders${query}`);
  if (answer?.data) setConnect({ folder: answer.data, path: answer.data.path });
}

/** Makes a project of the folder and starts a chat in it, or gives the folder to the waiting chat. */
async function takeFolderThere(path) {
  const { host, threadId } = connect;
  connect.path = path;
  const answer = threadId
    ? await askInDialog("Changing the folder…", `/api/v1/threads/${encodeURIComponent(threadId)}`, "PATCH", { working_dir: path })
    : await askInDialog("Adding the project…", "/api/v1/folders", "POST", { computer: host, working_dir: path });
  // Whoever closed the dialog finds the project in the list.
  if (!answer) loadFoldersAndThreads(false);
  if (!answer?.data) return;
  if (threadId) {
    await loadFoldersAndThreads(false);
    if (state.activeThreadId === threadId) await openThread(threadId, { isReload: true });
    showToast("Project directory updated. You can resend the request.");
    leaveConnectForChat();
    return;
  }
  // Known at once: the new chat needs its folder also when the list cannot be read now.
  state.folders = [...state.folders.filter((f) => f.folder_name !== answer.data.folder_name), answer.data];
  if (await createNewThread(answer.data.folder_name)) leaveConnectForChat();
}

async function loadSessionsThere({ refresh = false } = {}) {
  const answer = await askInDialog(
    "Looking for sessions. This can take a moment.",
    `${computerPath(connect.host)}/sessions${refresh ? "?refresh=1" : ""}`
  );
  if (answer?.data) setConnect({ sessions: answer.data.sessions || [], errors: answer.data.errors || [] });
}

async function openSessionThere(kind, id) {
  const answer = await askInDialog("Opening the session…", `${computerPath(connect.host)}/sessions/open`, "POST", { kind, id });
  if (!answer) loadFoldersAndThreads(false);
  if (!answer?.data) return;
  setHistoryTab("local");
  await loadFoldersAndThreads(false);
  await showThread(answer.data.thread_id);
  leaveConnectForChat();
}

/** Computers that need no typing: the connected ones, then the names of the ssh settings. */
function knownHostsHtml() {
  const group = (title, names, does) =>
    names.length
      ? `<div class="connect-chips" role="group" aria-label="${title}"><span class="remote-label">${title}</span>${names
          .map((name) => `<button type="button" class="selector-pill" data-${does}="${escapeHtml(name)}">${escapeHtml(name)}</button>`)
          .join("")}</div>`
      : "";
  const connected = (state.computers.list || []).map((c) => c.host);
  return group("Connected", connected, "use-host") + group("From your ssh settings", state.computers.suggestions, "connect-host");
}

let lastKnownHostsHtml = "";

function renderHostStep() {
  const { busy, problem } = connect;
  const field = document.getElementById("connect-host");
  const go = document.getElementById("connect-go");
  document.getElementById("connect-intro").hidden = !connect.session;
  field.readOnly = Boolean(busy);
  field.setAttribute("aria-invalid", problem ? "true" : "false");
  go.setAttribute("aria-disabled", busy ? "true" : "false");
  go.textContent = busy ? "Connecting…" : "Connect";
  document.getElementById("connect-problem").textContent = problem || state.computers.problem;
  const html = busy ? "" : knownHostsHtml();
  if (html === lastKnownHostsHtml) return;
  lastKnownHostsHtml = html;
  const known = document.getElementById("connect-known");
  const restoreFocus = keepFocus(known);
  known.innerHTML = html;
  restoreFocus();
}

function computerStepHtml() {
  const computer = computerOf(connect.host);
  if (!computer) return problemHtml(`${connect.host} is not connected any more.`);
  const choice = (act, title, sub) => `
    <button type="button" class="starter-card" data-connect-act="${act}"${act === "folder" ? " data-connect-first" : ""}>
      <span class="starter-text"><strong>${title}</strong><span>${sub}</span></span>
    </button>`;
  if (computer.needs_sign_in) {
    return `
      ${problemHtml(connect.problem || computerProblem(computer))}
      <div><button type="button" class="quiet-btn is-solid" data-connect-act="signin" data-connect-first>Sign in</button></div>`;
  }
  return `
    ${toolsThereHtml(computer)}
    ${problemHtml(connect.problem || computerProblem(computer))}
    <div class="connect-choices">
      ${choice("folder", "Choose a folder", "Start a new chat in a project there")}
      ${choice("sessions", "Continue a session", "Go on here with a chat that was begun there")}
    </div>
    <div><button type="button" class="quiet-btn" data-connect-act="check">Check again</button></div>`;
}

const FOLDERS_AT_MOST = 500;

function folderStepHtml() {
  const { folder, path, problem, threadId } = connect;
  return `
    <form class="remote-row connect-row" data-connect-path-form autocomplete="off" novalidate>
      <input id="connect-path" class="remote-input is-path" data-connect-path type="text" spellcheck="false" aria-label="Folder on ${escapeHtml(connect.host)}" value="${escapeHtml(path)}" />
      <button type="submit" class="quiet-btn">Open</button>
    </form>
    ${problemHtml(problem)}
    ${folder ? folderListHtml(folder) : ""}
    <div class="connect-foot">
      <button type="button" class="quiet-btn is-solid" data-connect-act="take-folder"${folder ? "" : ' aria-disabled="true"'}>${
        threadId ? "Use this folder" : "Use this folder and start a chat"
      }</button>
    </div>`;
}

function sessionRowHtml(session) {
  const row = rowOfSession(session);
  const mark = sessionState(session);
  const tool = REMOTE_TOOLS.find((t) => t.kind === session.kind);
  const folder = splitPathParts(String(session.cwd || "").replace(/\/+$/, "")).base;
  const sub = joined(tool?.name, folder, CHAT_STATE_LABELS[mark], session.thread_id && "In Mirk already");
  return `
    <button type="button" class="connect-item has-more" data-connect-session="${escapeHtml(session.id)}" data-kind="${escapeHtml(session.kind)}" title="${escapeHtml(
      joined(row.title, session.cwd)
    )}">
      <span class="thread-icon" aria-hidden="true">${sourceAgentMeta(row.source).brand.svg}</span>
      <span class="connect-item-title">${escapeHtml(row.title)}</span>
      <span class="thread-time">${escapeHtml(relTime(row.updatedAt))}</span>
      <span class="connect-item-sub">${escapeHtml(sub)}</span>
    </button>`;
}

function sessionsStepHtml() {
  const { sessions, errors, shown, problem } = connect;
  const left = (sessions?.length || 0) - shown;
  const toolProblem = ({ kind, message }) => joined(REMOTE_TOOLS.find((t) => t.kind === kind)?.name, message);
  const list = !sessions
    ? ""
    : sessions.length
      ? `<div class="connect-list" role="group" aria-label="Sessions on ${escapeHtml(connect.host)}">${sessions
          .slice(0, shown)
          .map(sessionRowHtml)
          .join("")}</div>`
      : '<p class="remote-hint">Mirk found no sessions there.</p>';
  return `
    ${problemHtml(problem)}
    ${errors.map((error) => problemHtml(toolProblem(error))).join("")}
    ${list}
    <div class="connect-foot">
      ${left > 0 ? `<button type="button" class="quiet-btn" data-connect-act="more">Show ${Math.min(left, SESSIONS_PAGE)} more</button>` : ""}
      <button type="button" class="quiet-btn" data-connect-act="refresh">Refresh</button>
    </div>`;
}

const CONNECT_STEPS = {
  signin: { title: (host) => `Sign in to ${host}`, html: signInStepHtml },
  computer: { title: (host) => host, html: computerStepHtml },
  folder: { title: (host) => `Choose a folder on ${host}`, html: folderStepHtml },
  sessions: { title: (host) => `Sessions on ${host}`, html: sessionsStepHtml },
};

let lastConnectHtml = "";
let lastConnectStatus = "";

function renderConnect() {
  if (!isConnectOpen()) return;
  const { step, host } = connect;
  const isHostStep = step === "host";
  const busy = connect.busy || (!isHostStep && computerWork.get(host)) || "";
  document.getElementById("connect-title").textContent = isHostStep ? "Connect a computer" : CONNECT_STEPS[step].title(host);
  // A chat that needs a new folder has nothing to go back to.
  document.getElementById("connect-back").hidden = isHostStep || Boolean(connect.threadId);
  document.getElementById("connect-form").hidden = !isHostStep;
  renderHostStep();
  const body = document.getElementById("connect-body");
  body.hidden = isHostStep;
  body.setAttribute("aria-busy", busy ? "true" : "false");
  const html = isHostStep ? "" : CONNECT_STEPS[step].html();
  if (html !== lastConnectHtml) {
    lastConnectHtml = html;
    const restoreFocus = keepFocus(body);
    body.innerHTML = html;
    restoreFocus();
    focusConnect({ onlyIfLost: true });
  }
  if (busy !== lastConnectStatus) {
    lastConnectStatus = busy;
    document.getElementById("connect-status").innerHTML = busy
      ? `<span class="skill-spin" aria-hidden="true"></span><span>${escapeHtml(busy)}</span>`
      : "";
  }
}

/** Gives the focus to what the person most likely wants next in this step. */
function focusConnect({ onlyIfLost = false } = {}) {
  const sheet = document.getElementById("connect-modal-backdrop").querySelector(".modal-sheet");
  const now = document.activeElement;
  if (onlyIfLost && now !== sheet && sheet.contains(now) && !now.closest("[hidden]")) return;
  const first =
    connect.step === "host"
      ? document.getElementById("connect-host")
      : document.getElementById("connect-body").querySelector("[data-connect-first]");
  (first || sheet).focus();
}

function onConnectAction(btn) {
  const { connectAct: does } = btn.dataset;
  if (does === "trust") return void answerSignIn("yes");
  if (does === "skip") return void answerSignIn("");
  if (does === "trust-new") return void signInThere(connect.host, connect.signIn.id);
  if (does === "copy-command") {
    copyTextToClipboard(connect.signIn.command).then((ok) => showToast(ok ? "The command is copied." : "The command could not be copied.", !ok));
    return;
  }
  // The row stays as it is, so the focus does too; a second click waits for the first.
  if (connect.busy || btn.getAttribute("aria-disabled") === "true") return;
  const { connectAct: act, connectFolder: folder, connectSession: session, kind } = btn.dataset;
  if (folder) openFolderThere(folder);
  else if (session) openSessionThere(kind, session);
  else if (act === "check") checkComputer(connect.host);
  else if (act === "take-folder") takeFolderThere(document.getElementById("connect-path").value.trim() || connect.path);
  else if (act === "more") setConnect({ shown: connect.shown + SESSIONS_PAGE });
  else if (act === "refresh") loadSessionsThere({ refresh: true });
  else goToConnectStep(act);
}

/** The person wants to go on in Mirk with a Claude session of another computer. */
async function onTakeOver(id) {
  const session = allRemoteSessions().find((s) => s.id === id);
  if (!session?.computer) {
    openConnectDialog({ session: id });
    return;
  }
  const threadId = await openRemoteSession(id, { again: true });
  if (threadId && isRemoteCopy(state.activeThread)) showToast(`Mirk did not find this session on ${session.computer}.`, true);
}

/** The way to other computers next to the message box. In a chat of one it says where the chat works. */
function renderConnectPill() {
  const pill = document.getElementById("connect-pill-btn");
  const host = openComputer();
  const session = openRemoteSessionOfChat();
  // Without messages the card in their place has this button.
  const isOffer = session?.place === "computer" && state.messages.length > 0;
  pill.classList.toggle("is-there", Boolean(host));
  pill.classList.toggle("is-offer", isOffer);
  pill.dataset.takeOver = isOffer ? session.id : "";
  pill.title = host ? `This chat works on ${host}` : "Work on another computer through your ssh";
  document.getElementById("connect-pill-label").textContent =
    host || (!isOffer ? "Connect" : session.computer ? "Continue in Mirk" : "Connect this computer");
}

function initConnect() {
  const on = (id, type, does) => document.getElementById(id).addEventListener(type, does);
  const onButton = (id, selector, does) =>
    on(id, "click", (ev) => {
      const btn = ev.target.closest(selector);
      if (btn) does(btn);
    });
  on("connect-form", "submit", (ev) => {
    ev.preventDefault();
    connectComputer(document.getElementById("connect-host").value);
  });
  onButton("connect-known", "[data-use-host]", (btn) => useComputer(btn.dataset.useHost));
  onButton("connect-known", "[data-connect-host]", (btn) => {
    document.getElementById("connect-host").value = btn.dataset.connectHost;
    // The chips make way for the state of the connection.
    document.getElementById("connect-host").focus();
    connectComputer(btn.dataset.connectHost);
  });
  onButton("connect-body", "[data-connect-act], [data-connect-folder], [data-connect-session]", onConnectAction);
  on("connect-body", "submit", (ev) => {
    ev.preventDefault();
    if (connect.step === "signin") answerSignIn(document.getElementById("connect-secret").value);
    else if (!connect.busy) openFolderThere(document.getElementById("connect-path").value.trim());
  });
  on("connect-back", "click", () => {
    goToConnectStep(CONNECT_BACK[connect.step]);
    focusConnect();
  });
  on("connect-close", "click", closeConnectDialog);
  on("connect-modal-backdrop", "click", (ev) => {
    if (ev.target === ev.currentTarget) closeConnectDialog();
  });
  on("connect-pill-btn", "click", (ev) => {
    const { takeOver } = ev.currentTarget.dataset;
    if (takeOver) onTakeOver(takeOver);
    else openConnectDialog({ host: openComputer() });
  });
  on("computers-add", "click", () => openConnectDialog());
  onButton("computers-list", "[data-computer-act]", onComputerAction);
  onButton("chat-scroller", "[data-take-over]", (btn) => onTakeOver(btn.dataset.takeOver));
  onButton("chat-scroller", "[data-claude-page]", showClaudePage);
}

/* ---------- WebSocket Live Sync ---------- */
/** Looks at the open chat: the last one that was asked for, and the last one that is shown. */
let sessionRefreshSeq = 0;
let sessionRefreshShown = 0;
/** When a look that failed is repeated. An event tells the end of a turn only once. */
const CHAT_AGAIN_MS = [500, 2000, 5000];
/** How many messages a page asks for that has the others already. */
const NEWS_COUNT = 60;
/** Of how many messages the page says that it has them. Some servers between it and Mirk take an address of no
    more than 8 KB. */
const MOST_MARKS = 700;

/** Says which of these messages are here, so that they do not have to come again. Whoever changes a message takes
    its mark away. */
const marksOf = (messages, last = MOST_MARKS) => messages.slice(-last).map((m) => m.mark || "").join("");

/** An answer with all its messages: those that it only names are taken from `here`, and without any nothing has
    changed. */
function withKnownMessages(data, here) {
  if (data.messages && !data.messages.some((m) => m.is_known)) return data;
  const known = new Map(here.map((m) => [m.message_id, m]));
  const messages = data.messages?.map((m) => (m.is_known ? known.get(m.message_id) : m));
  return { ...data, messages: messages || here.filter((m) => m.message_id) };
}

/** The messages of the chat with the last ones as they are now. `null`: something else has changed as
    well, so all of them have to be loaded. `plans`: what became of each plan by now, also of an earlier one. */
function withLastMessages(messages, last, count, plans = {}) {
  if (!last.length) return count ? null : [];
  const at = messages.findIndex((m) => m.message_id === last[0].message_id);
  if (at < 0 || at + last.length !== count) return null;
  const isSame = (m) => !m.plan_state || !plans[m.message_id] || plans[m.message_id] === m.plan_state;
  const earlier = messages.slice(0, at).map((m) => (isSame(m) ? m : { ...m, mark: undefined, plan_state: plans[m.message_id] }));
  return [...earlier, ...last];
}

/** Goes up with every event about the task list, the work outside or the work in the background. */
let toldOfWork = 0;

/** An answer that was asked for before the last event may not take its news back. */
function withoutOldNews(data, told) {
  if (told === toldOfWork) return data;
  const { plan, outside_work, background_work, ...rest } = data;
  return rest;
}

/** The chat got messages from outside. A long one is not loaded again for each of them. */
async function loadChatNews(sessionId) {
  const look = lookAtChat(sessionId);
  if (!look) return;
  const data = await look.load(NEWS_COUNT);
  if (!data) return;
  const messages = withLastMessages(state.messages, data.messages || [], data.message_count, data.plan_states);
  if (messages) look.show({ ...data, messages });
  else await refreshActiveChat(sessionId);
}

/** One look at the open chat, or null when it is another one by now. `load` returns nothing when the answer
    is of no use; when none came, the whole chat is asked for again, and `again` counts that. */
function lookAtChat(sessionId, again = 0) {
  const threadId = state.activeThreadId;
  if (!threadId || sessionId !== state.activeSessionId) return null;
  const refresh = ++sessionRefreshSeq;
  const navigation = openThreadSeq;
  const [work, turn, draft] = [toldOfWork, toldOfTurn, toldOfDraft];
  const { messages: here } = state;
  const last = isConnected() ? state.ws._text : null;
  const heard = last?.session === sessionId && last.task && !last.isBehind ? last : null;
  const load = async (last = 0) => {
    const marks = marksOf(here, last || MOST_MARKS);
    const query = [last && `last=${last}`, marks && `have=${marks}`, heard && `hears=${encodeURIComponent(heard.task)}`];
    const asked = query.filter(Boolean).join("&");
    const res = await api(`/api/v1/threads/${encodeURIComponent(threadId)}${asked && `?${asked}`}`).catch(() => null);
    if (navigation !== openThreadSeq || threadId !== state.activeThreadId) return null;
    if (res?.status === 404) return void (await leaveGoneChat());
    let data = res?.ok ? await res.json().catch(() => null) : null;
    if (!data) {
      const isLast = () => refresh === sessionRefreshSeq;
      if (again < CHAT_AGAIN_MS.length) setTimeout(() => isLast() && refreshActiveChat(sessionId, again + 1), CHAT_AGAIN_MS[again]);
      return null;
    }
    // One that was asked for later can fail, so an older one counts too, unless the chat went on since.
    if (refresh < sessionRefreshShown || (refresh !== sessionRefreshSeq && turn !== toldOfTurn)) return null;
    if (data.messages) data = withKnownMessages(data, here);
    if (data.draft?.is_heard) data.draft.text = heard.text;
    return withoutOldState(withoutOldDraft(withoutOldNews(data, work), draft), turn);
  };
  const show = (data) => {
    sessionRefreshShown = refresh;
    try {
      applyThreadPayload(data);
    } catch (err) {
      // Whoever only wanted to look goes on.
      console.error(err);
    }
  };
  return { load, show };
}

/** An agent works in the session of this chat in another window, a terminal or on a phone. */
function renderOutsideWork() {
  const box = document.getElementById("chat-outside");
  if (!box) return;
  const work = state.outsideWork;
  const wasHidden = box.hidden;
  box.hidden = !work?.is_working || isSessionWorking();
  if (box.hidden) return;
  const steps = state.plan?.steps || [];
  const now = steps.findIndex((step) => step.status === "in_progress");
  const step = now >= 0 ? `Step ${now + 1} of ${steps.length}: ${steps[now].title}` : "";
  const text = joined(step, work.doing || "Thinking…");
  if (box._text !== text) {
    box._text = text;
    box.innerHTML = `<span class="outside-dot" aria-hidden="true"></span>
      <span class="outside-who">Working outside Mirk</span>
      <span class="outside-doing">${escapeHtml(text)}</span>`;
  }
  if (wasHidden && chatEnd.isFollowed) scrollChatToEnd(document.getElementById("chat-scroller"));
}

/** The commands that were asked to stop and have not ended yet. */
const endingInBackground = new Set();

/** How long something has been running, in words. */
function runningFor(sinceMs, now = Date.now()) {
  const minutes = Math.max(0, Math.floor((now - sinceMs) / 60000));
  if (minutes < 1) return "just started";
  return minutes < 60 ? `${minutes} min` : `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

const HOW_ENDED = { completed: "Finished", failed: "Failed", stopped: "Stopped" };

/** What a tool has left running in this chat beside its answers, such as a dev server. */
function renderBackgroundWork() {
  const box = document.getElementById("background-work");
  if (!box) return;
  const tasks = state.backgroundWork || [];
  const html = tasks
    .map(({ id, title, command, since_ms: since, ended }) => {
      const key = escapeHtml(id);
      const name = escapeHtml(title || command || "A command");
      const what = `<span class="background-title" title="${escapeHtml(command || title || "")}">${name}</span>`;
      if (!ended) {
        const isEnding = endingInBackground.has(id);
        return `<div class="background-row" title="It goes on for up to an hour after the last answer">
          <span class="outside-dot" aria-hidden="true"></span>${what}
          <span class="background-note" data-since="${Number(since) || 0}"></span>
          <button type="button" class="quiet-btn" data-background-stop="${key}"${isEnding ? " disabled" : ""}
            aria-label="Stop ${name}">${isEnding ? "Stopping…" : "Stop"}</button></div>`;
      }
      return `<div class="background-row is-${escapeHtml(ended.how)}" title="${escapeHtml(ended.words || "")}">
          <span class="background-mark" aria-hidden="true"></span>${what}
          <span class="background-note">${HOW_ENDED[ended.how] || "Ended"}</span>
          <button type="button" class="quiet-btn" data-background-tell="${key}"
            title="Asks the agent to look at the result and go on">Go on</button>
          <button type="button" class="tb-icon-btn" data-background-stop="${key}" title="Hide" aria-label="Hide ${name}"><span aria-hidden="true">✕</span></button></div>`;
    })
    .join("");
  box.hidden = !html;
  if (box._html !== html) {
    box._html = html;
    box.innerHTML = html;
  }
  paintRunningTimes();
}

function paintRunningTimes() {
  document.querySelectorAll("#background-work [data-since]").forEach((el) => {
    const time = runningFor(Number(el.dataset.since));
    if (el.textContent !== time) el.textContent = time;
  });
}

function showBackgroundWork(tasks) {
  const ran = new Set((state.backgroundWork || []).filter((task) => !task.ended).map((task) => task.id));
  const over = tasks.filter(({ id, ended }) => ran.has(id) && ended && ended.how !== "stopped");
  if (over.length) askAttention();
  over.forEach(({ title, ended }) => tellNews(state.activeThread, `${HOW_ENDED[ended.how]}: ${title}`));
  state.backgroundWork = tasks;
  for (const id of endingInBackground) {
    if (!tasks.some((task) => task.id === id && !task.ended)) endingInBackground.delete(id);
  }
  renderBackgroundWork();
}

/** A tool that does not know how to stop a command says nothing, so the button comes back. */
const BACKGROUND_STOP_MS = 10000;

/** Stops what runs, or hides the note about what has ended. */
async function stopInBackground(taskId) {
  const threadId = state.activeThreadId;
  const task = state.backgroundWork?.find((one) => one.id === taskId);
  if (!task || !threadId) return;
  if (!task.ended) {
    endingInBackground.add(taskId);
    renderBackgroundWork();
  }
  const path = `/api/v1/threads/${encodeURIComponent(threadId)}/background/${encodeURIComponent(taskId)}/stop`;
  const told = toldOfWork;
  const res = await api(path, { method: "POST" }).catch(() => null);
  if (!res?.ok) {
    endingInBackground.delete(taskId);
    showToast(res ? await responseErrorText(res, "It could not be stopped") : "Could not reach the Mirk service.", true);
    if (threadId === state.activeThreadId) renderBackgroundWork();
    return;
  }
  const { tasks } = await res.json();
  // An event since then knows more than this answer.
  if (threadId === state.activeThreadId && told === toldOfWork) showBackgroundWork(tasks);
  if (task.ended) return;
  setTimeout(() => {
    if (!endingInBackground.delete(taskId) || threadId !== state.activeThreadId) return;
    renderBackgroundWork();
    // The page did not hear of it while another chat was open.
    if (!state.backgroundWork?.some((one) => one.id === taskId && !one.ended)) return;
    showToast(`"${task.title}" did not stop. Try again, or ask the agent to end it.`, true);
  }, BACKGROUND_STOP_MS);
}

/** The agent looks at a command that has ended. It does not do so by itself: that uses the plan. */
async function goOnAfterBackground(taskId) {
  const task = state.backgroundWork?.find((one) => one.id === taskId);
  if (!task?.ended) return;
  const how = { completed: "has finished", failed: "has failed" }[task.ended.how] || "was stopped";
  const said = task.ended.words ? `\nThe tool said: ${task.ended.words}` : "";
  await sendPrompt({ prompt: `This background command ${how}: ${task.command || task.title}${said}\nLook at its result and go on.` });
}

const isConnected = () => state.ws?.readyState === WebSocket.OPEN;

/** The daemon follows the open chat only while somebody can see it. */
function tellVisibility() {
  if (!isConnected()) return;
  state.ws.send(JSON.stringify({ op: "watch", is_visible: !document.hidden }));
  // The computer may have slept.
  state.ws._ping?.();
}

async function refreshActiveChat(sessionId, again = 0) {
  const look = lookAtChat(sessionId, again);
  const data = await look?.load();
  if (data) look.show(data);
}

let chatListTimer = 0;

/** Several chats often change together: one new list is enough for all of them. */
function refreshChatListSoon(wait = 500) {
  if (chatListTimer) return;
  chatListTimer = setTimeout(() => {
    chatListTimer = 0;
    loadFoldersAndThreads(false).catch(() => {});
  }, wait);
}

let chatsChangedTimer = 0;
function chatsChangedSoon() {
  if (chatsChangedTimer) return;
  chatsChangedTimer = setTimeout(() => {
    chatsChangedTimer = 0;
    onChatsChanged().catch(() => {});
  }, 300);
}

let sessionWatchdogTimer = null;
/** What the shown chat's session looked like when it was last loaded. */
let appliedSessionStamp = "";
let lastFullSessionRefreshAt = 0;

function sessionStamp(session) {
  if (!session) return "";
  const queue = (session.pending_queue || []).map((q) => q.queue_id).join(",");
  return `${session.state}:${session.transition_seq}:${queue}`;
}

/** Asks only for the session's state; the last messages are loaded again when that moved on. */
async function pollActiveSession() {
  const sessionId = state.activeSessionId;
  if (pollActiveSession.running || !sessionId) return;
  pollActiveSession.running = true;
  try {
    // Then nobody tells what the answer says so far, so its text is asked for as well.
    if (!isConnected()) return void (await loadChatNews(sessionId));
    let changed = Date.now() - lastFullSessionRefreshAt > 30000;
    if (!changed) {
      const res = await api(`/api/v1/sessions/${encodeURIComponent(sessionId)}`);
      changed = !res.ok || sessionStamp(await res.json()) !== appliedSessionStamp;
    }
    if (changed && sessionId === state.activeSessionId) {
      lastFullSessionRefreshAt = Date.now();
      await loadChatNews(sessionId);
    }
  } catch (_) {
    /* the next poll tries again */
  } finally {
    pollActiveSession.running = false;
  }
}

let lastWsEventAt = 0;
let resyncTimer = null;

/** After the daemon reports lost events: reload the chat and terminal once things calm down. */
function resyncAfterLostEvents() {
  if (resyncTimer) return;
  resyncTimer = setTimeout(() => {
    resyncTimer = null;
    chatsChangedSoon();
    if (state.activeSessionId) refreshActiveChat(state.activeSessionId);
    openWork.forEach(loadWork);
    loadOpenApprovals();
    loadToolSessions();
    loadRemoteSessions();
    onComputersUpdated();
    if (termState.open) syncTerminalForActiveThread();
  }, 400);
}
function ensureSessionWatchdog() {
  const needsWatch = () =>
    ["PLANNING", "EXECUTING", "VERIFYING"].includes(state.sessionState) ||
    (Array.isArray(state.pendingQueue) && state.pendingQueue.length > 0 && !isQueueHeld());
  if (!needsWatch()) {
    if (sessionWatchdogTimer) {
      clearInterval(sessionWatchdogTimer);
      sessionWatchdogTimer = null;
    }
    return;
  }
  if (sessionWatchdogTimer) return;
  lastFullSessionRefreshAt = Date.now();
  sessionWatchdogTimer = setInterval(() => {
    if (!needsWatch() || !state.activeSessionId) {
      clearInterval(sessionWatchdogTimer);
      sessionWatchdogTimer = null;
      return;
    }
    if (
      state.ws &&
      state.ws.readyState === WebSocket.OPEN &&
      Date.now() - lastWsEventAt < 6000
    ) {
      return;
    }
    pollActiveSession();
  }, 3000);
}

let lastUsageNews = "";

/** The connection for events: how long it may take to open, how often it is tried while somebody looks, how
    long an answer to that may take, and how long to wait before each new connection. */
const SOCKET_OPEN_MS = 5000;
const SOCKET_PING_MS = 15000;
const SOCKET_PONG_MS = 8000;
const SOCKET_AGAIN_MS = [0, 1000, 2500];
/** Connections that were lost since something was heard, and whether one was lost at all. */
let socketsLost = 0;
let eventsMissed = false;

/** Counts what was said about any chat. */
let chatEventsHeard = 0;

/** The text of a running answer. An event only brings what is new: `line` comes after the first `from` characters
    of what this connection has said before. `null`: that is not here. `isBehind`: it speaks of another chat, so
    this text has gone on without the page. */
function wholeText(ws, { session_id: session, job_id: task, from = 0, line }) {
  const before = ws._text?.session === session && ws._text.task === task ? ws._text.text : "";
  if (from > before.length) return (ws._text = null);
  const text = before.slice(0, from) + line;
  ws._text = { session, task, text, isBehind: session !== ws._subscribedSessionId };
  return text;
}

function connectWebSocket() {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}/ws/client?parts=1`);
  ws._subscribedSessionId = null;
  state.ws = ws;
  let heard = 0;
  let pings = 0;
  // A broken connection does not always say so, and closing it can take long: a new one does not wait.
  const lose = () => {
    if (state.ws !== ws) return;
    state.ws = null;
    clearTimeout(opens);
    clearInterval(pings);
    ws.close();
    eventsMissed = true;
    setTimeout(connectWebSocket, SOCKET_AGAIN_MS[Math.min(socketsLost, SOCKET_AGAIN_MS.length - 1)]);
    socketsLost += 1;
  };
  const opens = setTimeout(lose, SOCKET_OPEN_MS);
  ws._ping = () => {
    if (document.hidden || state.ws !== ws || !isConnected()) return;
    const before = heard;
    ws.send(JSON.stringify({ op: "ping" }));
    setTimeout(() => heard === before && lose(), SOCKET_PONG_MS);
  };

  ws.addEventListener("open", () => {
    if (state.ws !== ws) return;
    clearTimeout(opens);
    pings = setInterval(ws._ping, SOCKET_PING_MS);
    if (document.hidden) tellVisibility();
    if (state.activeSessionId) {
      subscribeWebSocketSession(state.activeSessionId);
    }
    // Whatever happened while there was no connection is only in the daemon.
    if (eventsMissed) resyncAfterLostEvents();
    else loadOpenApprovals();
  });

  ws.addEventListener("message", (ev) => {
    if (state.ws !== ws) return;
    heard += 1;
    socketsLost = 0;
    try {
      const msg = JSON.parse(ev.data);
      if (msg.session_id || msg.thread_id) chatEventsHeard += 1;
      // Only the chat's own events prove the turn is still being reported. Terminal output can
      // stream for minutes; counting it kept the watchdog from ever fetching a finished reply.
      if (msg.session_id && msg.event !== "terminal_event" && msg.event !== "tasks_updated") {
        lastWsEventAt = Date.now();
      }
      if (msg.event === "error" && msg.code === "EVENTS_LAGGED") {
        // The daemon dropped events this page read too slowly, possibly the finished reply:
        // fetch the chat and terminal again instead of waiting for events that will not come.
        ws._text = null;
        resyncAfterLostEvents();
        return;
      }
      if (msg.event === "providers_updated") {
        loadProviders({ knownOnly: true }).catch(() => {});
        // A tool may have been installed, signed in or switched on.
        if (codexCloud || state.historyTab === "remote") loadRemoteStatus();
        if (remoteList.tools?.some((tool) => tool.state === "setup")) loadRemoteSessions(5000, { refresh: true });
        return;
      }
      if (msg.event === "computers_updated") {
        onComputersUpdated();
        return;
      }
      if (msg.event === "agent_approval") {
        addApproval(msg.thread_id, msg);
        if (msg.thread_id === state.activeThreadId) stageOnApproval(msg.approval);
        return;
      }
      if (msg.event === "agent_approval_closed") {
        dropApproval(msg.thread_id, msg.approval_id);
        return;
      }
      if (msg.event === "state_transitioned" && msg.state === "WAITING_APPROVAL" &&
          msg.session_id !== state.activeSessionId) {
        loadOpenApprovals();
        return;
      }
      if (msg.event === "chat_changed") {
        // Written in a terminal, or the part of an answer that was kept after Stop.
        const isOpen = msg.thread_id === state.activeThreadId;
        if (isOpen) loadChatNews(msg.session_id);
        // While somebody works in the open chat there is news every second.
        refreshChatListSoon(isOpen ? 5000 : 500);
        if (stillReading.count) showStillReading(stillReading.count);
        return;
      }
      if (msg.event === "chats_working") {
        workingTold += 1;
        noteWorkingSessions(msg.session_ids, msg.ended);
        return;
      }
      if (msg.event === "chats_changed") {
        chatsChangedSoon();
        return;
      }
      if (msg.event === "agent_sessions_updated") {
        loadToolSessions();
        return;
      }
      if (msg.event === "remote_sessions_changed") {
        remoteList.trying = false;
        loadRemoteSessions();
        return;
      }
      if (msg.event === "tool_setup_updated") {
        applyToolSetup(msg.tools);
        return;
      }
      if (msg.event === "usage_updated") {
        state.usageFetchedAt = Date.now();
        const news = JSON.stringify([msg.usage, msg.model_status]);
        if (news === lastUsageNews) return;
        lastUsageNews = news;
        applyUsageSnapshot(msg.usage, msg.model_status);
        renderModelPopover();
        renderConnectionsModal();
      }
      if (msg.session_id === state.activeSessionId && msg.event === "agent_stage_activity") {
        state.liveStagePhase = msg.phase || null;
        state.liveStageDetail = msg.detail || null;
        state.liveStageModel = msg.model_name || null;
        state.liveStageSource = msg.agent_source || null;
        if (isSessionWorking()) scheduleLivePendingDom();
        stageOnActivity(msg);
      }
      if (msg.event === "agent_stream_chunk" && msg.stream === "assistant_draft" && typeof msg.line === "string") {
        const text = wholeText(ws, msg);
        // A new connection begins anew.
        if (text === null) return lose();
        if (msg.session_id === state.activeSessionId) {
          toldOfDraft += 1;
          state.liveStreamDraft = text;
          if (isSessionWorking()) scheduleLivePendingDom();
          stageOnDraft(text);
        }
      }
      if (msg.event === "terminal_event" && msg.thread_id === state.activeThreadId) {
        handleTerminalWsEvent(msg);
        stageOnTerminal(msg);
      }
      if (
        msg.event === "tasks_updated" &&
        msg.thread_id === state.activeThreadId &&
        Array.isArray(msg.tasks)
      ) {
        state.tasks = msg.tasks;
        renderTasksDrawer();
        stageOnTasks(msg.tasks);
      }
      if (msg.event === "outside_work" && msg.thread_id === state.activeThreadId) {
        toldOfWork += 1;
        state.outsideWork = msg;
        renderOutsideWork();
        renderPlan();
        showPlanInWork();
      }
      if (msg.event === "background_work" && msg.thread_id === state.activeThreadId) {
        toldOfWork += 1;
        showBackgroundWork(msg.tasks || []);
      }
      if (msg.event === "steps_updated" && msg.thread_id === state.activeThreadId) noteSteps(msg);
      if (msg.event === "plan_updated" && msg.thread_id === state.activeThreadId) {
        toldOfWork += 1;
        state.plan = msg.plan;
        // The list can also be one of a session outside of Mirk.
        state.planIsLive = isSessionWorking();
        renderOutsideWork();
        renderPlan();
        showPlanInWork();
      }
      if (msg.session_id === state.activeSessionId && msg.event === "state_transitioned") {
        toldOfTurn += 1;
        stageOnSessionState(msg.state);
      }
      if (msg.session_id === state.activeSessionId &&
          (msg.event === "state_transitioned" || msg.event === "session_snapshot")) {
        let queueChanged = false;
        if (msg.event === "session_snapshot" && Array.isArray(msg.pending_queue)) {
          const prevQ = JSON.stringify(state.pendingQueue || []);
          const nextQ = JSON.stringify(msg.pending_queue);
          queueChanged = prevQ !== nextQ;
          state.pendingQueue = msg.pending_queue;
          toldOfQueue += 1;
        }
        const over = ["COMPLETED", "NEEDS_CHANGES", "FAILED", "ROLLED_BACK", "IDLE"].includes(msg.state);
        if (over && approvalsOf(state.activeThreadId).length) setApprovals(state.activeThreadId, []);
        if (over) noteToolState(state.activeThreadId, "idle");
        if (over) state.planIsLive = false;
        if (over || (msg.state === "WAITING_APPROVAL" && !approvalsOf(state.activeThreadId).length)) {
          state.liveStreamDraft = null;
        }
        // The next message of the queue begins: that one is not being stopped.
        if (msg.event === "state_transitioned" && msg.state === "PLANNING") {
          state.turnBeganAt = Date.now();
          // The last news of the turn before is none of this one.
          state.liveStagePhase = null;
          state.liveStageDetail = null;
          state.liveStageModel = null;
          state.liveStageSource = null;
          state.liveWork = null;
          endStopping(state.activeThreadId);
        }
        updateSessionPill(msg.state);
        if (msg.event === "session_snapshot") {
          if (isSessionWorking() && !queueChanged) {
            updateLivePendingDom();
          } else {
            renderMessages();
          }
          renderTasksDrawer();
          // A late cloud answer is announced only by a snapshot. And a turn can have ended after the
          // chat was loaded, but before the daemon knew that somebody looks at it.
          if (!isSessionWorking() && (cloudAgentOf(state.activeThread) || sessionStamp(msg) !== appliedSessionStamp)) {
            refreshActiveChat(msg.session_id);
          }
        }
        if (msg.event === "state_transitioned" &&
            ["PLANNING", "EXECUTING", "WAITING_APPROVAL", "COMPLETED", "NEEDS_CHANGES", "FAILED", "ROLLED_BACK"].includes(msg.state)) {
          if (msg.state === "PLANNING") {
            // Its message left the queue, and an answer before it may just be finished.
            loadChatNews(msg.session_id);
          } else if (msg.state === "EXECUTING" && isSessionWorking()) {
            updateLivePendingDom();
          } else {
            loadChatNews(msg.session_id);
          }
        }
        ensureSessionWatchdog();
      }
    } catch (_) {}
  });

  ws.addEventListener("close", lose);
}

function subscribeWebSocketSession(sessionId) {
  if (state.ws && state.ws.readyState === WebSocket.OPEN && sessionId) {
    if (state.ws._subscribedSessionId === sessionId) return;
    state.ws._subscribedSessionId = sessionId;
    // The service goes on from this text, so it stays.
    if (state.ws._text) state.ws._text = { ...state.ws._text, isBehind: true };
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
  noteGates();
  renderOutsideWork();
  syncWorkingChrome();
  const dot = document.getElementById("session-live-dot");
  if (!dot) return;
  const map = {
    IDLE: "var(--status-ok)",
    PLANNING: "var(--status-warn)",
    EXECUTING: "var(--status-warn)",
    VERIFYING: "var(--status-warn)",
    WAITING_APPROVAL: "var(--status-warn)",
    COMPLETED: "var(--status-ok)",
    NEEDS_CHANGES: "var(--status-warn)",
    FAILED: "var(--status-err)",
    ROLLED_BACK: "var(--text-muted)",
  };
  dot.style.backgroundColor = map[st] || "var(--status-ok)";
}

/* ---------- Utilities & Event Bindings ---------- */
const ICON_COPY =
  '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V6a2 2 0 0 1 2-2h9"/></svg>';
const ICON_CHECK =
  '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12"/></svg>';
const ICON_WRAP =
  '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 6h18M3 12h15a3 3 0 0 1 0 6h-4"/><polyline points="16 16 14 18 16 20"/><path d="M3 18h7"/></svg>';

const LANG_ALIASES = {
  js: "JavaScript", javascript: "JavaScript", jsx: "JSX", ts: "TypeScript", typescript: "TypeScript", tsx: "TSX",
  rs: "Rust", rust: "Rust", py: "Python", python: "Python", sh: "Shell", bash: "Bash", zsh: "Shell", shell: "Shell",
  ps1: "PowerShell", powershell: "PowerShell", pwsh: "PowerShell", cmd: "CMD", bat: "Batch", json: "JSON", jsonc: "JSON",
  yaml: "YAML", yml: "YAML", toml: "TOML", html: "HTML", xml: "XML", css: "CSS", scss: "SCSS", sql: "SQL", go: "Go",
  java: "Java", kt: "Kotlin", kotlin: "Kotlin", swift: "Swift", c: "C", h: "C", cpp: "C++", "c++": "C++", cs: "C#",
  csharp: "C#", rb: "Ruby", ruby: "Ruby", php: "PHP", md: "Markdown", markdown: "Markdown", diff: "Diff", patch: "Diff",
  dockerfile: "Dockerfile", docker: "Dockerfile", make: "Makefile", makefile: "Makefile", lua: "Lua", dart: "Dart",
  vue: "Vue", svelte: "Svelte", ini: "INI", env: "ENV", txt: "Text", text: "Text", plaintext: "Text", console: "Console",
};

function renderCodeCard(code, lang) {
  const key = String(lang || "").trim().toLowerCase();
  const label = LANG_ALIASES[key] || (key ? key : "Code");
  const lines = code.split("\n");
  const isDiff = key === "diff" || key === "patch";
  const body = lines
    .map((ln) => {
      let cls = "code-ln";
      if (isDiff) {
        if (ln.startsWith("+") && !ln.startsWith("+++")) cls += " is-add";
        else if (ln.startsWith("-") && !ln.startsWith("---")) cls += " is-del";
        else if (ln.startsWith("@@")) cls += " is-hunk";
      }
      // A selection leaves out lines that are really empty, and with them the blank lines of the code.
      return `<span class="${cls}">${escapeHtml(ln) || "<br>"}</span>`;
    })
    .join("");
  return `<div class="code-card">
    <div class="code-card-head">
      <span class="code-lang">${escapeHtml(label)}</span>
      <span class="code-meta">${lines.length} ${lines.length === 1 ? "line" : "lines"}</span>
      <span class="code-actions">
        <button type="button" class="code-act" data-code-wrap="1" title="Toggle line wrap" aria-pressed="false">${ICON_WRAP}<span>Wrap</span></button>
        <button type="button" class="code-act" data-code-copy="1" title="Copy code">${ICON_COPY}<span>Copy</span></button>
      </span>
    </div>
    <pre class="code-pre"><code>${body}</code></pre>
  </div>`;
}

/* ---------- Markdown ----------
   Only what models really write. Text is escaped before any rule sees it, and what stands in code is
   never looked at again. */

/** A link of an answer. Files cannot be opened from here, so the text says which one is meant. */
function mdLink(text, to) {
  if (/^(?:https?:\/\/|mailto:)/i.test(to)) return `<a href="${to}" target="_blank" rel="noopener noreferrer">${text}</a>`;
  if (to.startsWith("#")) return text;
  const name = text.replace(/<[^>]*>/g, "");
  if (!to.includes(name)) return `${text} <code class="inline-code">${to}</code>`;
  // A full path is long and mostly the same in each link of an answer.
  const isFullPath = /^(?:\/|[a-z]:|file:)/i.test(to);
  return `<code class="inline-code" title="${to}">${isFullPath ? name : to}</code>`;
}

/** Where a bare address ends: the punctuation behind it belongs to the sentence. */
function addressEnd(url) {
  let open = url.split("(").length - url.split(")").length;
  let end = url.length;
  for (; ; end--) {
    const last = url[end - 1];
    if (last === ")" && open < 0) open += 1;
    else if (!/[.,:;!?*_~|\]]/.test(last) || url.slice(end - 5, end) === "&amp;") return end;
  }
}

const MD_LINK = /(\\?)!?\[((?:[^[\]]|\[[^[\]]*\])*)\]\((?:&lt;((?:(?!&gt;)[^\n\u0000]){1,1000})&gt;|((?:[^\s()\u0000]|\([^\s()\u0000]*\))+))(?:[ \t]+(?:&quot;|&#39;)[^\n]{0,300}?(?:&quot;|&#39;))?[ \t]*\)/g;
const MD_ADDRESS = /(^|[^\w@/])(https?:\/\/(?=[\w\u00a1-\uffff])(?:(?!&(?:lt|gt|quot|#39);)[^\s\\\u0000\u3000-\u303f\uff00-\uffef])+)/gi;
// These stand around words, never inside of one: a * b, *.js and snake_case are no emphasis.
const MD_BEFORE = "(^|[\\s([;\\u0000—–])";
const MD_AFTER = "(?=$|[\\s\\]).,:;!?&\\u0000—–…-])";
const MD_ITALIC_STAR = new RegExp(`${MD_BEFORE}\\*(?=[^\\s*.,/)])([^*]{0,1000}?[^\\s*])\\*${MD_AFTER}`, "g");
const MD_ITALIC_UNDERSCORE = new RegExp(`${MD_BEFORE}_(?=[^\\s_])((?:[^_]|_(?=\\w)){0,1000}?[^\\s_])_${MD_AFTER}`, "g");
const MD_BOLD_UNDERSCORE = new RegExp(`${MD_BEFORE}__(?!\\w+__)(?=[^\\s_])([^]{0,1000}?[^\\s_])__${MD_AFTER}`, "g");

/** Inline Markdown in text that is escaped already. Each finished piece (code, a link, bold text) is
    put aside and leaves a mark, so that no later rule reaches into it. `isCell`: see `mdTable`. */
function formatInlineMd(escaped, isCell = false) {
  const aside = [];
  const keep = (html) => `\u0000${aside.push(html) - 1}\u0000`;
  const putBack = (text) => text.replace(/\u0000(\d+)\u0000/g, (_, i) => aside[Number(i)]);

  const src = escaped.replace(/\u0000/g, "");
  if (!/[`*_~[\\]|:\/\/|&lt;/.test(src)) return src;
  // Code ends at the next run of as many backticks as it began with.
  const runs = [...src.matchAll(/`+/g)];
  const neverClosed = new Set();
  let text = "";
  let at = 0;
  for (let i = 0; i < runs.length; i++) {
    const ticks = runs[i][0].length;
    const start = runs[i].index;
    if (neverClosed.has(ticks) || src[start - 1] === "\\") continue;
    let end = i + 1;
    while (end < runs.length && runs[end][0].length !== ticks) end++;
    if (end === runs.length) {
      neverClosed.add(ticks);
      continue;
    }
    const code = src.slice(start + ticks, runs[end].index).replace(/\n/g, " ").replace(/^ (.*[^ ].*) $/, "$1");
    text += src.slice(at, start) + keep(`<code class="inline-code">${code}</code>`);
    at = runs[end].index + ticks;
    i = end;
  }
  text += src.slice(at);

  const emphasis = (part) => {
    const piece = (tag) => (_, before, inner) => `${before}${keep(`<${tag}>${putBack(emphasis(inner))}</${tag}>`)}`;
    return part
      .replace(/\\([`*_~|[\]#]|&lt;)/g, (_, c) => keep(c))
      .replace(/()\*\*(?=\S)([^]{0,1000}?\S)\*\*(?!\*)/g, piece("strong"))
      .replace(MD_BOLD_UNDERSCORE, piece("strong"))
      .replace(/()~~(?=\S)([^]{0,1000}?\S)~~/g, piece("del"))
      .replace(MD_ITALIC_STAR, piece("em"))
      .replace(MD_ITALIC_UNDERSCORE, piece("em"));
  };
  if (isCell) text = text.replace(/&lt;br ?\/?&gt;/gi, () => keep("<br>"));
  text = text
    .replace(MD_LINK, (all, escape, label, inBrackets, plain) =>
      escape ? all : keep(mdLink(putBack(emphasis(label)), inBrackets || plain))
    )
    .replace(/&lt;((?:https?:\/\/|mailto:)[^\s\u0000]*?)&gt;/gi, (_, url) => keep(mdLink(url, url)))
    .replace(MD_ADDRESS, (_, before, url) => {
      const end = addressEnd(url);
      return before + keep(mdLink(url.slice(0, end), url.slice(0, end))) + url.slice(end);
    });
  return putBack(emphasis(text));
}

const MD_ITEM = /^[ \t]*([-*•]|\d{1,3}[.)])(?:[ \t]+(.*))?$/;
const MD_RULE = /^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
const MD_HEADING = /^ {0,3}(#{1,6})[ \t]+(.*)$/;
const MD_QUOTE = /^ {0,3}>[ \t]?(.*)$/;
const MD_COLUMNS = /^[ \t]*\|?[ \t]*:?-+:?[ \t]*(?:\|[ \t]*:?-+:?[ \t]*)*\|?[ \t]*$/;
/** Lists and quotes deeper than this stay as they were typed. */
const MD_DEPTH = 10;

/** How far a line stands in. A tab goes on to the next multiple of four. */
function indentOf(line) {
  let width = 0;
  for (const c of line) {
    if (c === " ") width += 1;
    else if (c === "\t") width += 4 - (width % 4);
    else break;
  }
  return width;
}

/** The line moved out by up to `width`. */
function unindent(line, width) {
  let at = 0;
  let gone = 0;
  while (gone < width && (line[at] === " " || line[at] === "\t")) {
    gone += line[at] === " " ? 1 : 4 - (gone % 4);
    at += 1;
  }
  return " ".repeat(Math.max(0, gone - width)) + line.slice(at);
}

/** What opens a block of code, when the line does. */
function codeFence(line) {
  const m = line.match(/^[ \t]*(`{3,}(?=[^`]*$)|~{3,})[ \t]*([\w+#.-]*)/);
  return m && { marks: m[1], lang: m[2], indent: indentOf(line) };
}

/** The line that closes the code of line `at`; the end of the text while it is still written. */
function codeEnd(lines, at, { marks, lang, indent }) {
  const mark = new RegExp(`^[ \\t]*${marks[0]}{${marks.length},}[ \\t]*([\\w+#.-]*)[ \\t]*$`);
  // An example in Markdown has code of its own, often with fences just as long as the one around it.
  const nests = /^(?:md|mdx|markdown)$/i.test(lang);
  let inside = 0;
  for (let i = at + 1; i < lines.length; i++) {
    const m = lines[i].match(mark);
    if (!m || indentOf(lines[i]) > indent + 3) continue;
    if (m[1]) inside += nests ? 1 : 0;
    else if (inside) inside -= 1;
    else return i;
  }
  return lines.length;
}

/** The cells of a table row. A | in code or after a backslash is part of the text. */
function tableCells(line) {
  const cells = line.trim().replace(/^\|/, "").matchAll(/((?:\\\||`+[^`]*`+|[^|])*)(?:\||$)/g);
  // The last match is the empty one at the end of the line.
  return [...cells].slice(0, -1).map(([, text]) => text.trim().replace(/\\\|/g, "|"));
}

const isTable = (lines, i) =>
  lines[i].includes("|") && Boolean(lines[i + 1]?.includes("|")) && MD_COLUMNS.test(lines[i + 1]);

/** The table of line `i`, and the line after it. */
function mdTable(lines, i) {
  const head = tableCells(lines[i]);
  const looks = tableCells(lines[i + 1]).map((c) => (/^:.*:$/.test(c) ? "is-center" : /:$/.test(c) ? "is-right" : ""));
  while (looks.length < head.length) looks.push("");
  const row = (cells, tag) =>
    `<tr>${looks
      .map((look, n) => {
        // Whatever a row has too much stays in its last cell.
        const text = n === looks.length - 1 ? cells.slice(n).join(" | ") : cells[n] || "";
        // In a cell, <br> is the only way to begin a new line.
        return `<${tag}${look && ` class="${look}"`}>${formatInlineMd(escapeHtml(text), true)}</${tag}>`;
      })
      .join("")}</tr>`;
  const rows = [];
  for (i += 2; i < lines.length && lines[i].includes("|"); i++) {
    if (!lines[i].trim().startsWith("|") && startsBlock(lines, i)) break;
    rows.push(row(tableCells(lines[i]), "td"));
  }
  const html = `<div class="md-table" tabindex="0" role="group" aria-label="Table"><table><thead>${row(head, "th")}</thead><tbody>${rows.join("")}</tbody></table></div>`;
  return [html, i];
}

/** The list that begins in line `i`, and the line after it. */
function mdList(lines, i, depth) {
  const isOrdered = (item) => /\d/.test(item[1]);
  const first = lines[i].match(MD_ITEM);
  const base = indentOf(lines[i]);
  const items = [];
  let isLoose = false;
  for (;;) {
    const item = lines[i].match(MD_ITEM);
    const own = [item[2] || ""];
    const textAt = indentOf(lines[i].replace(item[1], " ".repeat(item[1].length)));
    let fence = codeFence(own[0]);
    let width = fence ? textAt : 0;
    if (fence) fence.indent = textAt;
    let next;
    for (;;) {
      // Code belongs to the item up to its end, wherever its lines stand.
      if (fence) {
        const end = Math.min(codeEnd(lines, i, fence), lines.length - 1);
        while (i < end) own.push(unindent(lines[++i], width));
      }
      i += 1;
      next = i;
      while (next < lines.length && !lines[next].trim()) next++;
      if (next === lines.length || indentOf(lines[next]) < base + 2) break;
      width = width || Math.min(textAt, indentOf(lines[next]));
      isLoose = isLoose || next > i;
      while (i < next) own.push(lines[i++].trim());
      own.push(unindent(lines[i], width));
      fence = codeFence(lines[i]);
    }
    const task = own[0].match(/^\[([ xX])\](?:[ \t]+(.*))?$/);
    if (task) own[0] = task[2] || "";
    const isDone = task && task[1] !== " ";
    const box = task ? `<span class="md-check" role="img" aria-label="${isDone ? "Done" : "Open"}">${isDone ? "✓" : ""}</span>` : "";
    items.push(`<li${task ? ' class="md-task"' : ""}>${box}${mdBlocks(own, depth + 1).join("")}</li>`);
    const again = next < lines.length && lines[next].match(MD_ITEM);
    if (!again || isOrdered(again) !== isOrdered(first) || MD_RULE.test(lines[next])) break;
    isLoose = isLoose || next > i;
    i = next;
  }
  const look = `class="md-list${isLoose ? " is-loose" : ""}"`;
  const body = items.join("");
  return [isOrdered(first) ? `<ol ${look} start="${parseInt(first[1], 10)}">${body}</ol>` : `<ul ${look}>${body}</ul>`, i];
}

/** Whether line `i` ends the paragraph before it. */
const startsBlock = (lines, i) =>
  Boolean(lines[i].match(MD_ITEM)?.[2]) || MD_HEADING.test(lines[i]) || MD_RULE.test(lines[i]) ||
  MD_QUOTE.test(lines[i]) || Boolean(codeFence(lines[i])) || isTable(lines, i);

function mdBlocks(lines, depth = 0) {
  const blocks = [];
  let isGap = false;
  // Code, tables and rules bring their own space.
  let isSpaced = true;
  const add = (html, hasSpace = false) => {
    if (isGap && !isSpaced && !hasSpace) blocks.push('<div class="md-gap"></div>');
    blocks.push(html);
    isGap = false;
    isSpaced = hasSpace;
  };
  for (let i = 0; i < lines.length; ) {
    const line = lines[i];
    const fence = codeFence(line);
    const heading = line.match(MD_HEADING);
    if (!line.trim()) {
      isGap = true;
      i += 1;
    } else if (fence) {
      const end = codeEnd(lines, i, fence);
      const code = lines.slice(i + 1, end).map((ln) => unindent(ln, fence.indent));
      // The next line of code that is still written.
      if (end === lines.length && code[code.length - 1] === "") code.pop();
      add(renderCodeCard(code.join("\n"), fence.lang), true);
      i = end + 1;
    } else if (heading) {
      const tag = `h${Math.min(4, heading[1].length + 2)}`;
      const title = heading[2].trim().replace(/(?:^|[ \t])#+$/, "");
      add(`<${tag} class="md-h">${formatInlineMd(escapeHtml(title))}</${tag}>`);
      i += 1;
    } else if (MD_RULE.test(line)) {
      add('<hr class="md-rule">', true);
      i += 1;
    } else if (MD_QUOTE.test(line) && depth < MD_DEPTH) {
      const quoted = [];
      for (let m; i < lines.length && (m = lines[i].match(MD_QUOTE)); i++) quoted.push(m[1]);
      add(`<blockquote class="md-quote">${mdBlocks(quoted, depth + 1).join("")}</blockquote>`);
    } else if (isTable(lines, i)) {
      const [html, next] = mdTable(lines, i);
      add(html, true);
      i = next;
    } else if (MD_ITEM.test(line) && depth < MD_DEPTH) {
      const [html, next] = mdList(lines, i, depth);
      add(html);
      i = next;
    } else {
      const from = i;
      do i += 1;
      while (i < lines.length && lines[i].trim() && !startsBlock(lines, i));
      const text = escapeHtml(lines.slice(from, i).join("\n"));
      add(`<p class="md-p">${formatInlineMd(text).replace(/\n/g, "<br>")}</p>`);
    }
  }
  return blocks;
}

/** The blocks of a Markdown text, each one element of HTML. */
function markdownBlocks(text) {
  return mdBlocks(String(text || "").replace(/\r\n?/g, "\n").split("\n"));
}

function renderThoughtDetailsInner(joined) {
  const lines = String(joined || "").split("\n");
  const steps = [];
  const reasoningLines = [];
  let totalRawSteps = 0;
  let isAfterStep = false;

  for (const line of lines) {
    const trimmed = line.trim();
    // The steps stand between the thoughts. Where they are taken out, one empty line is enough.
    if (isAfterStep && !trimmed && !reasoningLines[reasoningLines.length - 1]?.trim()) continue;
    if (trimmed.startsWith("• ")) {
      const badge = parseWorkspaceActionBadge(trimmed);
      if (badge) {
        totalRawSteps += 1;
        const key = `${badge.pastVerb}|${badge.target}|${badge.dir}`;
        const prev = steps[steps.length - 1];
        if (prev && prev.key === key) {
          prev.count += 1;
        } else {
          steps.push({ ...badge, key, count: 1 });
        }
        isAfterStep = true;
        continue;
      }
    }
    isAfterStep = false;
    reasoningLines.push(line);
  }

  const reasoningText = reasoningLines.join("\n").trim();
  const partsHtml = [];

  if (steps.length > 0) {
    const rows = steps
      .map((st) => {
        const countTag =
          st.count > 1
            ? `<span class="thought-step-dir">×${st.count}</span>`
            : "";
        const fileTag = st.target
          ? `<span class="thought-step-file">${escapeHtml(st.target)}</span>`
          : "";
        const dirTag = st.dir
          ? `<span class="thought-step-dir">${escapeHtml(st.dir)}</span>`
          : "";
        const iconSpan = st.failed
          ? `<span class="thought-step-check" style="color:var(--status-warn, #f59e0b);" aria-hidden="true">✕</span>`
          : `<span class="thought-step-check" aria-hidden="true">✓</span>`;
        return `<div class="thought-step-row">${iconSpan}<span class="thought-step-verb">${escapeHtml(
          st.pastVerb
        )}</span>${fileTag}${dirTag}${countTag}</div>`;
      })
      .join("");
    partsHtml.push(`<div class="thought-steps-list">${rows}</div>`);
  }

  if (reasoningText) {
    partsHtml.push(
      `<div class="${steps.length > 0 ? "thought-reasoning-prose" : ""}">${escapeHtml(
        reasoningText
      )}</div>`
    );
  }

  const metaParts = [];
  if (totalRawSteps > 0) {
    metaParts.push(plural(totalRawSteps, "tool call"));
  }
  if (reasoningText) {
    metaParts.push("Reasoning");
  }
  return {
    meta: metaParts.join(" · ") || "Reasoning",
    bodyHtml: partsHtml.join(""),
  };
}

function formatMarkdownLite(str) {
  const parts = splitStreamDraftParts(str);
  const out = [];
  if (parts.joinedThoughts) {
    const td = renderThoughtDetailsInner(parts.joinedThoughts);
    out.push(`
      <details class="ai-thought-box">
        <summary class="ai-thought-summary">
          <span class="ai-thought-chevron" aria-hidden="true">▸</span>
          <span>Thought process</span>
          <span class="ai-thought-meta">${escapeHtml(td.meta)}</span>
        </summary>
        <div class="ai-thought-body">${td.bodyHtml}</div>
      </details>`);
  }
  if (parts.proseBody) {
    out.push(markdownBlocks(parts.proseBody).join(""));
  }
  return out.join("");
}

/* ---------- The menu of the right button ----------
   The browser's own menu offers to save, to print or to load the page again, which is nothing that one
   does in Mirk. This one has what can be done with the thing under the pointer, and where that is
   nothing, none opens. */
const NO_TEXT = ["button", "checkbox", "color", "file", "hidden", "image", "radio", "range", "reset", "submit"];
const MOD_KEY = /Mac/.test(window.navigator?.platform || "") ? "⌘" : "Ctrl+";
/** `items`: what stands there. `at`: the one that Enter takes. `armed`: the one that was asked about. */
const appMenu = { el: null, items: [], at: -1, armed: -1, armedAt: 0, back: null, inField: false };
const isMenuOpen = () => appMenu.items.length > 0;

/** The same element after its list was drawn again. */
function sameNow(el) {
  if (!el || el.isConnected !== false) return el;
  const mark = [...el.attributes].find((a) => a.name.startsWith("data-"));
  return mark ? document.querySelector(`[${mark.name}="${CSS.escape(mark.value)}"]`) : null;
}

/** An entry that does the same as a button of the page. */
const sameAs = (label, button, more) => button && { label, run: () => sameNow(button)?.click(), ...more };

async function copyFromMenu(text) {
  if (await copyTextToClipboard(text)) announce("Copied");
  else showToast("Could not copy", true);
}
/** As the keys do it, so that links and tables stay what they are. */
function copySelection(picked) {
  if (String(window.getSelection()) === picked && document.execCommand("copy")) announce("Copied");
  else copyFromMenu(picked);
}
const copies = (label, text, more) => text && { label, run: () => copyFromMenu(text), ...more };

/** What can be done with a chat in the list. */
function chatMenu(row) {
  const open = row.querySelector(".thread-select-btn");
  if (!open) return [];
  const pin = row.querySelector("[data-pin-row]");
  const archive = row.querySelector("[data-archive-thread]");
  const remove = row.querySelector("[data-del-thread]");
  const isFound = row.classList.contains("found-row");
  const { threadId } = chatOfRow(row);
  // A chat that was found by its messages has no buttons.
  const found = isFound && foundInMessages.chats.find(({ thread }) => thread.thread_id === threadId)?.thread;
  const isPinned = Boolean(state.threads.find((t) => t.thread_id === threadId)?.pinned_at);
  const pins = (isOn) => (isOn ? "Unpin" : "Pin to the top");
  const canName = !isFound && state.historyTab === "local" && state.threads.some((t) => t.thread_id === threadId);
  return [
    [
      sameAs("Open", open),
      sameAs(pins(pin?.classList.contains("is-pinned")), pin),
      found && !found.archived && { label: pins(isPinned), run: () => pinChat({ threadId }, !isPinned) },
      canName && { label: "Rename", keys: "F2", run: () => startRename(sameNow(open)?.closest(".thread-row")) },
      sameAs(archive?.dataset.archived === "1" ? "Take back from the archive" : "Archive", archive),
    ],
    [
      remove && {
        label: remove.dataset.verb === "Remove" ? "Remove from Mirk" : "Delete",
        sure: `Click again to ${String(remove.dataset.verb || "delete").toLowerCase()}`,
        run: () => deleteChat(sameNow(remove) || remove),
      },
    ],
  ];
}

/** `remove`: its button, when nothing of it is left in Mirk. `isRail`: the narrow list shows no chats. */
function projectMenu(name, { remove, isRail } = {}) {
  const project = state.folders.find((f) => f.folder_name === name);
  const isFolded = state.collapsedFolders.has(name);
  const fold = () => {
    foldProject(name, !isFolded);
    renderFolderTree();
  };
  return [
    [
      { label: "New chat", run: () => createNewThread(name) },
      isRail ? { label: "Show all projects", run: () => applyLeftRailState(false) } : { label: isFolded ? "Show chats" : "Hide chats", run: fold },
      copies("Copy path", project?.working_dir),
    ],
    [
      remove && {
        label: "Remove from the list",
        sure: "Click again to remove",
        run: () => removeProject(sameNow(remove) || remove),
      },
    ],
  ];
}

/** The buttons of a message, which are small and stand at its end. */
function messageMenu(message) {
  const buttons = [...message.querySelectorAll(".msg-act")].filter(
    (button) => !button.hidden && !button.disabled && button.getAttribute("aria-disabled") !== "true" && button.dataset.versionStep === undefined
  );
  const label = (button) => (button.dataset.msgCopy === undefined ? button.textContent.trim() : "Copy message");
  return [buttons.map((button) => sameAs(label(button), button))];
}

/** The text field under the pointer, or null. */
function textFieldOf(target) {
  const field = target.closest("input, textarea, [contenteditable]");
  return field && !NO_TEXT.includes(field.type) ? field : null;
}

function pickedIn(field) {
  // Some kinds of fields do not tell where the selection is.
  const { selectionStart: from, selectionEnd: to, value } = field;
  return typeof from === "number" ? value.slice(from, to) : String(window.getSelection?.() || "");
}

/** Pastes as with the keys: what was typed can be taken back, and a picture goes into the message box. */
async function pasteInto(field) {
  let text = "";
  let picture = null;
  try {
    if (field.id === "composer-input" && navigator.clipboard.read) {
      const items = await navigator.clipboard.read();
      const get = async (kind) => items.find((item) => item.types.includes(kind))?.getType(kind);
      text = (await (await get("text/plain"))?.text()) || "";
      const kind = text ? null : items.flatMap((item) => item.types).find((one) => one.startsWith("image/"));
      if (kind) picture = new File([await get(kind)], "picture.png", { type: kind });
    } else {
      text = await navigator.clipboard.readText();
    }
  } catch (_) {
    showToast(`Mirk may not read the clipboard here. Press ${MOD_KEY}V to paste.`, true);
    return;
  }
  // It can have been drawn anew.
  const now = sameNow(field);
  if (!now) return showToast(`Press ${MOD_KEY}V to paste.`, true);
  now.focus();
  if (picture) {
    const data = new DataTransfer();
    data.items.add(picture);
    takeFiles(data);
  } else if (text) {
    // For the field this is typed text.
    fileMenu.isPasting = true;
    try {
      document.execCommand("insertText", false, text);
    } finally {
      fileMenu.isPasting = false;
    }
  } else {
    showToast(`There is no text to paste. For a file, press ${MOD_KEY}V.`);
  }
}

function fieldMenu(field) {
  const picked = field.type === "password" ? "" : pickedIn(field);
  const isFixed = Boolean(field.readOnly || field.disabled);
  const cut = () => {
    field.focus();
    if (!document.execCommand("cut")) showToast(`Press ${MOD_KEY}X to cut.`, true);
  };
  const isEmpty = !(field.value ?? field.textContent);
  return [
    [
      { label: "Cut", keys: `${MOD_KEY}X`, off: isFixed || !picked, run: cut },
      { label: "Copy", keys: `${MOD_KEY}C`, off: !picked, run: () => copyFromMenu(picked) },
      { label: "Paste", keys: `${MOD_KEY}V`, off: isFixed, run: () => pasteInto(field) },
    ],
    [
      {
        label: "Select all",
        keys: `${MOD_KEY}A`,
        off: isEmpty,
        run: () => {
          field.focus();
          document.execCommand("selectAll");
        },
      },
    ],
  ];
}

/** Everything that can be done where `target` is, in groups. */
function menuFor(target) {
  const field = textFieldOf(target);
  if (field) return fieldMenu(field);
  const groups = [];
  const selection = window.getSelection?.();
  const picked = String(selection || "");
  if (picked.trim() && selection.containsNode?.(target, true)) groups.push([{ label: "Copy", keys: `${MOD_KEY}C`, run: () => copySelection(picked) }]);
  const link = target.closest("a[href]");
  // It still knows its address when the place was drawn again.
  if (link) groups.push([{ label: "Open link", run: () => link.click() }, copies("Copy link", link.href)]);
  const row = target.closest(".thread-row");
  if (row) return [...groups, ...chatMenu(row)];
  const project = target.closest("[data-toggle-folder]");
  if (project) return [...groups, ...projectMenu(project.dataset.toggleFolder, { remove: project.querySelector("[data-remove-folder]") })];
  const inRail = target.closest("[data-rail-folder]");
  if (inRail) return projectMenu(inRail.dataset.railFolder, { isRail: true });
  if (target.closest(".folder-tree, .rail-folders-stack")) {
    const isLocal = state.historyTab === "local";
    return [
      [
        sameAs("New chat", document.getElementById("new-chat-top-btn")),
        isLocal
          ? sameAs("Open a project", document.getElementById("new-folder-btn"))
          : { label: "Look for sessions again", run: () => loadRemoteSessions(0, { refresh: true }) },
      ],
    ];
  }
  const code = target.closest(".code-card");
  if (code) {
    const lines = [...code.querySelectorAll(".code-ln")].map((line) => line.textContent);
    groups.push([copies("Copy code", lines.join("\n"))]);
  }
  const change = target.closest("[data-change]");
  if (change) groups.push([copies("Copy path", change.dataset.change)]);
  const message = target.closest(".msg-user-wrap, .msg-ai-wrap");
  if (message) groups.push(...messageMenu(message));
  return groups;
}

function menuHtml(groups) {
  let nr = -1;
  const item = ({ label, keys, off, sure }) => {
    nr += 1;
    return `<div id="app-menu-${nr}" class="app-menu-item${sure ? " is-danger" : ""}" role="menuitem" data-menu-item="${nr}"${
      off ? ' aria-disabled="true"' : ""
    }><span class="app-menu-label">${escapeHtml(label)}</span>${keys ? `<kbd aria-hidden="true">${escapeHtml(keys)}</kbd>` : ""}</div>`;
  };
  return groups.map((items) => items.map(item).join("")).join('<div class="app-menu-line" role="separator"></div>');
}

const menuItem = (nr) => appMenu.el.querySelector(`[data-menu-item="${nr}"]`);

/** Which entry Enter takes. It looks the same whether the pointer or a key chose it. */
function pointInMenu(nr, { isSpoken = false } = {}) {
  if (nr === appMenu.at) return;
  menuItem(appMenu.at)?.classList.remove("is-at");
  appMenu.at = nr;
  const item = menuItem(nr);
  if (!item) return void appMenu.el.removeAttribute("aria-activedescendant");
  item.classList.add("is-at");
  item.scrollIntoView({ block: "nearest" });
  appMenu.el.setAttribute("aria-activedescendant", item.id);
  // The focus stays in the field, so nothing else would say it.
  if (isSpoken && appMenu.inField) announce(appMenu.items[nr].label);
}

/** `at`: where the pointer is. `byKeys`: then the first entry is chosen, as somebody goes on with keys. */
function openMenu(all, at, { byKeys = false, field = null } = {}) {
  closeMenu({ giveBack: false });
  const groups = all.map((items) => items.filter(Boolean)).filter((items) => items.length);
  if (!groups.length) return;
  if (!appMenu.el) {
    appMenu.el = document.createElement("div");
    appMenu.el.id = "app-menu";
    appMenu.el.className = "app-menu";
    appMenu.el.tabIndex = -1;
    appMenu.el.setAttribute("role", "menu");
    appMenu.el.setAttribute("aria-label", "What can be done here");
    bindMenu(appMenu.el);
    document.body.appendChild(appMenu.el);
  }
  const { el } = appMenu;
  Object.assign(appMenu, { items: groups.flat(), at: -1, armed: -1, inField: Boolean(field), back: field ? null : document.activeElement });
  el.innerHTML = menuHtml(groups);
  el.classList.add("is-open");
  const { width, height } = el.getBoundingClientRect();
  const left = Math.min(at.x, window.innerWidth - width - 8);
  // Above the pointer when there is no room under it.
  const top = at.y + height > window.innerHeight - 8 ? at.y - height : at.y;
  el.style.left = `${Math.max(8, left)}px`;
  el.style.top = `${Math.min(Math.max(8, top), Math.max(8, window.innerHeight - height - 8))}px`;
  if (!field) el.focus({ preventScroll: true });
  if (byKeys) pointInMenu(appMenu.items.findIndex((item) => !item.off), { isSpoken: true });
  syncSessionPage();
}

function closeMenu({ giveBack = true } = {}) {
  if (!isMenuOpen()) return;
  const { el, back } = appMenu;
  const hadFocus = document.activeElement === el;
  Object.assign(appMenu, { items: [], at: -1, armed: -1, back: null });
  el.classList.remove("is-open");
  el.innerHTML = "";
  if (giveBack && hadFocus && back && back !== document.body) sameNow(back)?.focus({ preventScroll: true });
  syncSessionPage();
}

function takeFromMenu(nr) {
  const item = appMenu.items[nr];
  if (!item || item.off) return;
  // What cannot be taken back is asked about first. The second half of a double click is no answer.
  if (item.sure && appMenu.armed !== nr) {
    Object.assign(appMenu, { armed: nr, armedAt: performance.now() });
    const el = menuItem(nr);
    el.classList.add("is-armed");
    el.querySelector(".app-menu-label").textContent = item.sure;
    announce(item.sure);
    return;
  }
  if (item.sure && performance.now() - appMenu.armedAt < DOUBLE_CLICK_MS) return;
  closeMenu();
  item.run();
}

/** While the menu is open, the keys belong to it. */
function keyInMenu(ev) {
  if (!isMenuOpen() || ["Shift", "Control", "Alt", "Meta"].includes(ev.key)) return;
  // Somebody goes on writing with an input method, which nothing here can hold back.
  if (ev.isComposing || ev.keyCode === 229) return void closeMenu();
  // A shortcut of the page.
  if (ev.ctrlKey || ev.metaKey || ev.altKey) return void closeMenu();
  ev.preventDefault();
  ev.stopImmediatePropagation();
  const { items, at } = appMenu;
  const can = items.map((item, nr) => (item.off ? -1 : nr)).filter((nr) => nr >= 0);
  const go = (nr) => nr !== undefined && pointInMenu(nr, { isSpoken: true });
  // On Windows this key opens a menu when it is let go.
  if (ev.key === "ContextMenu") window.addEventListener("keyup", (up) => up.key === "ContextMenu" && up.preventDefault(), { capture: true, once: true });
  if (ev.key === "Escape" || ev.key === "Tab" || ev.key === "ContextMenu") closeMenu();
  else if (ev.key === "ArrowDown") go(can.find((nr) => nr > at) ?? can[0]);
  else if (ev.key === "ArrowUp") go(can.findLast((nr) => nr < at) ?? can.at(-1));
  else if (ev.key === "Home") go(can[0]);
  else if (ev.key === "End") go(can.at(-1));
  else if (ev.key === "Enter" || ev.key === " ") {
    if (!ev.repeat) takeFromMenu(at);
  } else if (ev.key.length === 1) {
    const fits = can.filter((nr) => items[nr].label.toLowerCase().startsWith(ev.key.toLowerCase()));
    go(fits.find((nr) => nr > at) ?? fits[0]);
  }
}

function bindMenu(el) {
  const nrOf = (ev) => Number(ev.target.closest("[data-menu-item]")?.dataset.menuItem ?? -1);
  // The focus and what is selected stay where they are.
  el.addEventListener("mousedown", (ev) => ev.preventDefault());
  el.addEventListener("pointermove", (ev) => pointInMenu(appMenu.items[nrOf(ev)]?.off ? -1 : nrOf(ev)));
  el.addEventListener("pointerleave", () => pointInMenu(-1));
  el.addEventListener("click", (ev) => {
    // A click elsewhere closes the list in which the field can be.
    ev.stopPropagation();
    takeFromMenu(nrOf(ev));
  });
}

function onRightClick(ev) {
  const { target } = ev;
  if (ev.defaultPrevented || !target?.closest) return;
  // A finger that stays on a text selects it, and the phone shows its own menu for that.
  if (ev.pointerType === "touch" && !target.closest(".thread-row, [data-toggle-folder], [data-rail-folder]")) return;
  ev.preventDefault();
  if (target.closest(".app-menu")) return;
  const box = target.getBoundingClientRect();
  const hasPlace = ev.clientX > 0 || ev.clientY > 0;
  const at = hasPlace ? { x: ev.clientX, y: ev.clientY } : { x: box.left + 12, y: box.top + Math.min(box.height, 24) };
  openMenu(menuFor(target), at, { byKeys: ev.button !== 2, field: textFieldOf(target) });
}

const LONG_PRESS_MS = 550;

/** A finger that stays on a row opens its menu. Other phones tell about it themselves and a little
    earlier, an iPhone never does. */
function initLongPress() {
  let waiting = 0;
  let from = null;
  let isDone = false;
  const stop = () => clearTimeout(waiting);
  window.addEventListener("pointerdown", (ev) => {
    stop();
    isDone = false;
    const row = ev.pointerType === "touch" && ev.isPrimary && ev.target.closest?.(".thread-row, [data-toggle-folder]");
    if (!row) return;
    from = { x: ev.clientX, y: ev.clientY };
    waiting = setTimeout(() => {
      isDone = true;
      openMenu(menuFor(ev.target), from);
    }, LONG_PRESS_MS);
  });
  window.addEventListener("pointermove", (ev) => {
    if (from && Math.hypot(ev.clientX - from.x, ev.clientY - from.y) > 10) stop();
  });
  for (const type of ["pointerup", "pointercancel", "contextmenu"]) window.addEventListener(type, stop, true);
  // The same finger does not open the chat as well.
  window.addEventListener("click", (ev) => {
    if (!isDone) return;
    isDone = false;
    ev.preventDefault();
    ev.stopPropagation();
  }, true);
}

function initMenu() {
  initLongPress();
  document.addEventListener("contextmenu", onRightClick);
  const isOutside = (ev) => !appMenu.el?.contains(ev.target);
  window.addEventListener("pointerdown", (ev) => isOutside(ev) && closeMenu({ giveBack: false }), true);
  window.addEventListener("wheel", (ev) => isOutside(ev) && closeMenu(), { capture: true, passive: true });
  window.addEventListener("resize", () => closeMenu());
  window.addEventListener("blur", () => closeMenu());
  window.addEventListener("keydown", keyInMenu, true);
}

async function copyTextToClipboard(text) {
  try {
    if (navigator.clipboard && window.isSecureContext !== false) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch (_) {
    /* fall back below */
  }
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    ta.style.pointerEvents = "none";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    return ok;
  } catch (_) {
    return false;
  }
}

function flashCopied(btn, ok) {
  if (!btn) return;
  const label = btn.querySelector("span");
  const original = btn.dataset.originalHtml || btn.innerHTML;
  btn.dataset.originalHtml = original;
  btn.classList.toggle("is-copied", ok);
  btn.innerHTML = `${ok ? ICON_CHECK : ICON_COPY}${label ? `<span>${ok ? "Copied" : "Copy failed"}</span>` : ""}`;
  clearTimeout(btn._copyTimer);
  btn._copyTimer = setTimeout(() => {
    btn.innerHTML = original;
    btn.classList.remove("is-copied");
  }, 1600);
}

// One delegated handler for every copy / wrap control inside the chat column.
function bindChatCopyControls() {
  // Not the column: earlier messages stand in blocks above it.
  const scroller = document.getElementById("chat-scroller");
  if (!scroller || scroller.dataset.copyBound) return;
  scroller.dataset.copyBound = "1";
  scroller.addEventListener("click", async (ev) => {
    onWorkClick(ev.target);
    if (ev.target.closest("[data-msg-open-sdk]")) {
      openBrainModal("companies");
      return;
    }
    if (ev.target.closest("[data-reconnect-chat]")) {
      openFolderModal(state.activeThreadId);
      return;
    }
    const copyBtn = ev.target.closest("[data-code-copy]");
    if (copyBtn) {
      const lines = [...(copyBtn.closest(".code-card")?.querySelectorAll(".code-ln") || [])].map((el) => el.textContent);
      flashCopied(copyBtn, lines.length ? await copyTextToClipboard(lines.join("\n")) : false);
      return;
    }
    const wrapBtn = ev.target.closest("[data-code-wrap]");
    if (wrapBtn) {
      const card = wrapBtn.closest(".code-card");
      const on = !card?.classList.contains("is-wrapped");
      card?.classList.toggle("is-wrapped", on);
      wrapBtn.setAttribute("aria-pressed", on ? "true" : "false");
      wrapBtn.classList.toggle("is-on", on);
      return;
    }
    const diffBtn = ev.target.closest("[data-diff-copy]");
    if (diffBtn) {
      const lines = [...(diffBtn.closest(".diff-card")?.querySelectorAll(".diff-line") || [])].map((el) => el.textContent);
      flashCopied(diffBtn, lines.length ? await copyTextToClipboard(lines.join("\n")) : false);
      return;
    }
    const judgeFixBtn = ev.target.closest("[data-judge-fix]");
    if (judgeFixBtn) {
      const arb = state.messages[Number(judgeFixBtn.getAttribute("data-judge-fix"))]?.arbiter;
      const composerEl = document.getElementById("composer-input");
      if (arb && composerEl) {
        // The request goes into the message box for the user to review and send.
        composerEl.value = [composerEl.value.trim(), judgeFixPrompt(arb)].filter(Boolean).join("\n\n");
        composerEl.dispatchEvent(new Event("input", { bubbles: true }));
        composerEl.focus();
        composerEl.setSelectionRange(composerEl.value.length, composerEl.value.length);
        showToast("Judge findings added to the message box. Review and send.");
      }
      return;
    }
    const judgeCopyBtn = ev.target.closest("[data-judge-copy]");
    if (judgeCopyBtn) {
      const arb = state.messages[Number(judgeCopyBtn.getAttribute("data-judge-copy"))]?.arbiter;
      flashCopied(judgeCopyBtn, arb ? await copyTextToClipboard(judgeFixPrompt(arb)) : false);
      return;
    }
    const msgBtn = ev.target.closest("[data-msg-copy]");
    if (msgBtn) {
      const msg = state.messages[Number(msgBtn.getAttribute("data-msg-copy"))];
      const text = String(msg?.content || "");
      const cleanCopy = msg?.role === "user" ? text : splitStreamDraftParts(text).proseBody;
      flashCopied(msgBtn, msg ? await copyTextToClipboard(cleanCopy) : false);
    }
  });
}

function escapeHtml(str) {
  return String(str ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

let historySyncInFlight = false;
/** Quiet looks in a row that did not reach the service. */
let quietSyncsLost = 0;
/** The person asked for a sync while a quiet one was running. */
let manualSyncWaits = false;
// Until the first scan is through, an empty list does not mean that there is nothing.
let firstScanOver = false;
// Each scan walks through the folders of all tools. What Mirk does itself comes with events, so this
// is only for chats that began somewhere else.
const QUIET_SYNC_MS = 5 * 60000;
const QUIET_SYNC_AWAY_MS = 15 * 60000;
/** One that failed is repeated sooner, and the person hears of it only when it goes on. */
const LOST_SYNC_MS = 30000;
const LOST_LOOKS_TOLD = 3;

/** Looks for such chats, if the last look is long enough ago. */
function quietHistorySync() {
  if (state.isBooting || document.hidden || historySyncInFlight) return;
  if (state.inFlight.size || state.workingSessions.size) return;
  if (Date.now() - state.lastAutoSyncAt < paced(QUIET_SYNC_MS, QUIET_SYNC_AWAY_MS)) return;
  performExternalHistorySync({ quiet: true });
}

/** Whether a scan names chats that are not in the list like this. The daemon also looks by itself, and
    then the scan of the page finds nothing new. */
function listIsBehind(threads) {
  const known = new Map(state.threads.map((t) => [t.thread_id, t.updated_at]));
  // What is put away is not in the list at all.
  return threads.some((t) => !t.archived && known.get(t.thread_id) !== t.updated_at);
}

function setSyncButtonBusy(busy) {
  const btn = document.getElementById("sync-external-btn");
  if (!btn) return;
  btn.disabled = busy;
  btn.classList.toggle("is-busy", busy);
  if (busy) btn.setAttribute("aria-busy", "true");
  else btn.removeAttribute("aria-busy");
}

function openThreadUpdatedAt() {
  return state.threads.find((t) => t.thread_id === state.activeThreadId)?.updated_at || "";
}

/** `quiet` is a light look for what is new. Without it the person asked: the daemon reads every chat
    again, which is a lot of work, so nothing else may ask like that. */
async function performExternalHistorySync({ quiet = false, keepView = false } = {}) {
  if (!quiet) setSyncButtonBusy(true);
  // On the very first start the list is empty until this scan is through: say what is going on.
  if (!quiet || state.threads.length === 0) renderSyncStatus("busy");
  if (historySyncInFlight) {
    manualSyncWaits ||= !quiet;
    return;
  }
  historySyncInFlight = true;
  const hadNoChats = state.threads.length === 0;
  const done = () => {
    historySyncInFlight = false;
    state.lastAutoSyncAt = Date.now();
    if (!firstScanOver) {
      firstScanOver = true;
      renderFolderTree();
    }
    if (manualSyncWaits) {
      manualSyncWaits = false;
      performExternalHistorySync();
    } else setSyncButtonBusy(false);
  };
  try {
    const res = await api("/api/v1/external-sessions/scan", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(quiet ? {} : { cloud: true }),
    }, { onlyReads: true });
    quietSyncsLost = 0;
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      const msg = data.error || `Sync failed (HTTP ${res.status}).`;
      saveSyncSnapshot({ ...(loadSyncSnapshot() || {}), at: new Date().toISOString(), error: msg });
      renderSyncStatus("error");
      if (!quiet) showToast(msg, true);
      done();
      return;
    }
    const added = Number(data.imported_count) || 0;
    const updated = Number(data.updated_count) || 0;
    // A session can become remote without a new message.
    const remoteChanged = "remote_total" in data && Number(data.remote_total) !== state.remoteTotal;
    const skipped =
      (Number(data.skipped_deleted_count) || 0) + (Number(data.skipped_disconnected_count) || 0);

    showStillReading(Number(data.still_reading) || 0);

    // A quiet scan only touches the DOM when something actually changed.
    // The first chats can be in the list already, but then none of them was opened.
    const opensFirst = hadNoChats && !state.activeThreadId;
    if (!quiet || added > 0 || updated > 0 || remoteChanged || opensFirst || listIsBehind(data.threads || [])) {
      const seen = openThreadUpdatedAt();
      await loadFoldersAndThreads(false);
      const openChatChanged = openThreadUpdatedAt() !== seen;
      if (keepView) {
        // Asked for by a provider switch: the person stays where they are.
      } else if (data.threads?.length > 0 && !state.activeThreadId) {
        // Not over a text that is being written, or a chat that is on its way.
        const isFree = !document.getElementById("composer-input")?.value.trim() && !leaving && !state.inFlight.has("");
        if (isFree) {
          opensByItself = openThreadSeq + 1;
          await openThread(data.threads[0].thread_id);
        }
      } else if (openChatChanged && !isSessionWorking()) {
        // Another chat that grew leaves this one alone; its own news are added in place.
        await refreshActiveChat(state.activeSessionId);
      }
    }

    const scan = data.scan || {};
    const parts = [];
    if (added) parts.push(`${added} new chat${added === 1 ? "" : "s"}`);
    if (updated) parts.push(`${updated} updated`);
    const msgs = Number(data.messages_added) || 0;
    if (msgs) parts.push(`${msgs} message${msgs === 1 ? "" : "s"} added`);
    if (skipped) parts.push(`${skipped} skipped (deleted or disconnected)`);
    if (scan.truncated_by_limit) parts.push(`${scan.truncated_by_limit} oldest left out (scan limit)`);
    if (scan.bad_lines) parts.push(`${scan.bad_lines} unreadable lines ignored`);
    const summary = parts.length ? `Last sync: ${parts.join(" · ")}.` : "Last sync: everything was already up to date.";
    saveSyncSnapshot({ at: new Date().toISOString(), sources: scan.sources || [], summary });
    renderSyncStatus();
    const panel = document.getElementById("history-sources-panel");
    if (panel && !panel.hidden) renderSourcesPanel();
    const foundAny = (scan.sources || []).some((x) => x.found);
    if (!foundAny) {
      if (!quiet) {
        toggleSourcesPanel(true);
        showToast(`No chat history folders were found on ${HERE_NAME}. See History sources.`, true);
      }
    } else if (quiet && added) {
      // Background polls: a chat that grew is already updated in place, so only new chats
      // are worth a toast.
      showToast(`Synced: ${added} new chat${added === 1 ? "" : "s"}.`);
    } else if (!quiet && (added || updated)) {
      showToast(summary.replace("Last sync: ", "Synced: "));
    } else if (!quiet) {
      showToast("Chat history is up to date.");
    }
  } catch (_) {
    // The service being briefly unreachable (restarting, laptop waking up) says nothing about
    // the history itself: show it now, but keep the last real result for the next launch.
    quietSyncsLost = quiet ? quietSyncsLost + 1 : 0;
    renderSyncStatus(quiet && quietSyncsLost < LOST_LOOKS_TOLD ? undefined : "offline");
    if (!quiet) showToast("Could not reach the Mirk service.", true);
    done();
    if (quiet) state.lastAutoSyncAt -= paced(QUIET_SYNC_MS, QUIET_SYNC_AWAY_MS) - LOST_SYNC_MS;
    return;
  }
  done();
}

function positionComposerPopover(popEl, triggerBtn) {
  if (!popEl || !triggerBtn) return;
  const parent = triggerBtn.offsetParent || document.querySelector(".composer-pills-left");
  if (!parent) return;
  const parentWidth = parent.clientWidth || 520;
  const parentHeight = parent.offsetHeight || 28;
  const popWidth = popEl.offsetWidth || 240;
  const maxLeft = Math.max(0, parentWidth - popWidth);
  // On a phone the row of the buttons can be moved.
  const moved = triggerBtn.closest(".pill-row")?.scrollLeft || 0;
  const targetLeft = Math.max(0, Math.min(triggerBtn.offsetLeft - moved, maxLeft));
  const targetBottom = Math.max(33, parentHeight - triggerBtn.offsetTop + 7);
  popEl.style.left = `${targetLeft}px`;
  popEl.style.bottom = `${targetBottom}px`;
}

function bindEvents() {
  const ideRoot = document.getElementById("ide-root");
  const modal = document.getElementById("brain-modal-backdrop");
  const folderModal = document.getElementById("folder-modal-backdrop");

  // Full-Screen Immersive Stage Toggle
  document.getElementById("immersive-stage-btn")?.addEventListener("click", () => {
    toggleImmersiveStage();
  });
  document.getElementById("rail-live-stage-btn")?.addEventListener("click", () => {
    toggleImmersiveStage(true);
  });
  document.getElementById("stage-exit-btn")?.addEventListener("click", () => {
    toggleImmersiveStage(false);
  });
  document.getElementById("stage-sim-workflow-btn")?.addEventListener("click", () => {
    stageReplayLastTurn();
  });
  document.getElementById("stage-open-sdk-btn")?.addEventListener("click", () => {
    openBrainModal("companies");
  });

  // Left Sidebar <-> 56px Mini-Rail toggles
  document.getElementById("toggle-left-btn")?.addEventListener("click", () => {
    if (state.stageTakeover) {
      toggleImmersiveStage(false);
      return;
    }
    toggleSidebar();
  });
  document.getElementById("nav-scrim")?.addEventListener("click", () => setNavOpen(false));
  narrowWindow.addEventListener("change", () => setNavOpen(false));
  document.getElementById("rail-expand-btn")?.addEventListener("click", () => {
    applyLeftRailState(false);
  });
  document.getElementById("new-chat-top-btn")?.addEventListener("click", () => {
    createNewThread(state.activeFolder);
  });
  document.getElementById("rail-new-chat-btn")?.addEventListener("click", () => {
    createNewThread(state.activeFolder);
  });

  document.getElementById("rail-search-btn")?.addEventListener("click", () => {
    applyLeftRailState(false);
    requestAnimationFrame(() => document.getElementById("thread-search-input")?.focus());
  });
  bindRailTooltips();

  document.getElementById("rail-folders-stack")?.addEventListener("click", async (ev) => {
    if (ev.target.closest("[data-rail-more]")) {
      applyLeftRailState(false);
      return;
    }
    const btn = ev.target.closest("[data-rail-folder]");
    if (!btn) return;
    const folder = btn.getAttribute("data-rail-folder");
    state.activeFolder = folder;
    const newestIn = (threads) => chatFamilies(threads.filter((t) => t.folder === folder && isMainChat(t)))[0]?.main;
    const known = state.folders.find((f) => f.folder_name === folder);
    // A pinned chat is there however old it is, and says nothing about the newer ones.
    const fromTheTop = ["local", folderListKey(folder)].flatMap((key) => chatLists.get(key)?.threads || []);
    if (!newestIn(fromTheTop) && known?.chat_count) await loadOlderOfFolder(folder);
    const newest = newestIn(state.threads);
    // It has chats that could not be loaded: that was said, and an empty one is no answer to it.
    if (newest) await showThread(newest.thread_id);
    else if (!known?.chat_count) await createNewThread(folder);
  });

  document.getElementById("rail-providers-stack")?.addEventListener("click", (ev) => {
    if (ev.target.closest("[data-rail-open-companies]")) {
      openBrainModal("companies");
    }
  });

  const savedDrawer = localStorage.getItem("mirk-drawer");
  if (savedDrawer) ideRoot.classList.toggle("right-collapsed", savedDrawer === "closed");
  document.getElementById("toggle-right-btn")?.addEventListener("click", toggleDrawer);
  smallWindow.addEventListener("change", moveDrawer);
  initPreview();
  initWeb();
  initChanges();
  initRestore();
  initEdit();
  initCopies();
  initMenu();

  window.addEventListener("keydown", (ev) => {
    if (trapModalTab(ev)) return;
    // Enter that is still held down from the first click must not confirm it.
    if (ev.repeat && ev.key === "Enter" && ev.target.closest?.(".is-confirming")) {
      ev.preventDefault();
      return;
    }
    if (ev.key === "Escape") {
      const picture = document.getElementById("picture-backdrop");
      if (picture?.classList.contains("is-open")) {
        closeModal(picture);
        return;
      }
      if (modal?.classList.contains("is-open")) {
        closeModal(modal);
        return;
      }
      if (folderModal?.classList.contains("is-open")) {
        closeModal(folderModal);
        return;
      }
      if (document.getElementById("connect-modal-backdrop").classList.contains("is-open")) {
        closeConnectDialog();
        return;
      }
      if (isRestoreOpen()) {
        closeRestore();
        return;
      }
      if (isCopySheetOpen()) {
        closeCopySheet();
        return;
      }
      const skillModal = document.getElementById("skill-install-backdrop");
      if (skillModal?.classList.contains("is-open")) {
        closeModal(skillModal);
        return;
      }
      const openPop = document.querySelector(".popover-menu.is-open");
      if (openPop) {
        openPop.classList.remove("is-open");
        const pill = document.getElementById(
          openPop.id === "model-popover"
            ? "model-pill-btn"
            : openPop.id === "arbiter-popover"
            ? "arbiter-pill-btn"
            : openPop.id === "permissions-popover"
            ? "permissions-pill-btn"
            : openPop.id === "saver-popover"
            ? "saver-pill-btn"
            : "effort-pill-btn"
        );
        pill?.focus();
        return;
      }
      const question = folderQuestions.get(state.activeThreadId);
      if (question && !question.isMaking) {
        folderQuestions.delete(state.activeThreadId);
        paintFolderQuestion();
        document.getElementById("composer-input")?.focus({ preventScroll: true });
        return;
      }
      if (ideRoot.classList.contains("nav-open")) {
        setNavOpen(false);
        document.getElementById("toggle-left-btn")?.focus();
        return;
      }
      if (state.stageTakeover) {
        toggleImmersiveStage(false);
      } else if (smallWindow.matches && drawerIsOpen()) {
        toggleDrawer();
        document.getElementById("toggle-right-btn")?.focus();
      }
      return;
    }
    // Nothing happens unseen behind a dialog.
    if (isDialogOpen()) {
      if ((ev.metaKey || ev.ctrlKey) && ["b", "j", "k", "n", "`"].includes(ev.key.toLowerCase())) ev.preventDefault();
      return;
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "b") {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      toggleSidebar();
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "j") {
      ev.preventDefault();
      toggleDrawer();
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "n") {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      if (!ev.repeat) createNewThread(state.activeFolder);
    }
    if ((ev.metaKey || ev.ctrlKey) && !ev.shiftKey && ev.key.toLowerCase() === "k") {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      if (!sidebarIsOpen()) toggleSidebar();
      const search = document.getElementById("thread-search-input");
      search?.focus();
      search?.select();
    }
    if ((ev.metaKey || ev.ctrlKey) && !ev.shiftKey && !ev.altKey && ev.key.toLowerCase() === "f") {
      const isBusy = state.stageTakeover || document.getElementById("chat-scroller").inert;
      // Pressed there once more, it is the search of the browser.
      const isAgain = isFindOpen() && document.activeElement?.id === "chat-find-input";
      if (!isBusy && !isAgain && openFind()) ev.preventDefault();
    }
    if ((ev.metaKey || ev.ctrlKey) && (ev.key === "`" || ev.code === "Backquote")) {
      ev.preventDefault();
      if (state.stageTakeover) toggleImmersiveStage(false);
      toggleTerminalDock();
    }
  });

  document.getElementById("theme-switch-btn")?.addEventListener("click", () => {
    // Switch at once: fading every element started one transition per element and property
    // (57,000 in a long chat) and froze the window for seconds.
    const root = document.documentElement;
    root.classList.add("theme-switching");
    applyTheme(state.theme === "dark" ? "light" : "dark");
    requestAnimationFrame(() =>
      requestAnimationFrame(() => root.classList.remove("theme-switching"))
    );
  });

  initFolderDialog();

  // Sync: scheduleFirstSync does the first scan. The quiet ones after it run without spinning icons or
  // re-rendering unchanged trees.
  document.getElementById("sync-status-line")?.addEventListener("click", () => toggleSourcesPanel());
  renderSyncStatus();
  window.addEventListener("focus", quietHistorySync);
  document.addEventListener("visibilitychange", quietHistorySync);
  document.addEventListener("visibilitychange", tellVisibility);
  // A click must not end without a word because nobody thought of a lost connection.
  window.addEventListener("unhandledrejection", (ev) => {
    if (!ev.reason?.isUnreached) return;
    ev.preventDefault();
    showToast("Could not reach the Mirk service.", true);
  });
  setInterval(quietHistorySync, 60000);

  document.querySelectorAll("[data-history-tab]").forEach((btn) =>
    btn.addEventListener("click", () => setHistoryTab(btn.dataset.historyTab))
  );
  renderHistoryTabs();

  document.getElementById("sync-external-btn")?.addEventListener("click", async () => {
    // Only a click of the person comes here, also the ones on "Sync now" and "Sync chat history".
    if (document.getElementById("sync-external-btn").disabled) return;
    loadRemoteSessions(0, { refresh: true });
    await performExternalHistorySync();
  });

  document.getElementById("open-in-claude-btn")?.addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    const tid = state.activeThreadId;
    if (!tid || btn.disabled) return;
    btn.disabled = true;
    btn.classList.add("is-busy");
    try {
      const res = await api(`/api/v1/threads/${encodeURIComponent(tid)}/open-in-claude`, {
        method: "POST",
      });
      const data = await res.json().catch(() => ({}));
      if (res.ok) {
        showToast(data.outcome?.message || "Opened in Claude.", data.outcome && !data.outcome.ok);
      } else {
        showToast(data.error || "Could not open this chat in Claude.", true);
      }
    } catch (_) {
      showToast("Could not reach the Mirk service.", true);
    } finally {
      btn.disabled = false;
      btn.classList.remove("is-busy");
    }
  });

  document.getElementById("cli-resume-pill")?.addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    const cmd = btn.getAttribute("data-copy-cmd");
    if (!cmd) return;
    const ok = await copyTextToClipboard(cmd);
    flashCopied(btn, ok);
    showToast(ok ? "Resume command copied" : "Could not copy the command", !ok);
  });

  document.getElementById("folder-tree-container")?.addEventListener("click", async (ev) => {
    const removeFolderBtn = ev.target.closest("[data-remove-folder]");
    if (removeFolderBtn) {
      ev.stopPropagation();
      if (armDestructive(removeFolderBtn, "Remove")) await removeProject(removeFolderBtn);
      return;
    }

    const delBtn = ev.target.closest("[data-del-thread]");
    if (delBtn) {
      ev.stopPropagation();
      if (armDestructive(delBtn, delBtn.dataset.verb)) await deleteChat(delBtn);
      return;
    }

    const pinBtn = ev.target.closest("[data-pin-row]");
    if (pinBtn) {
      ev.stopPropagation();
      const givePlace = keepPlaceInList(pinBtn);
      await pinChat(chatOfRow(pinBtn.closest(".thread-row")), !pinBtn.classList.contains("is-pinned"));
      givePlace();
      return;
    }

    const archiveBtn = ev.target.closest("[data-archive-thread]");
    if (archiveBtn) {
      ev.stopPropagation();
      const id = archiveBtn.dataset.archiveThread;
      if (movingChats.has(id)) return;
      movingChats.add(id);
      const givePlace = keepPlaceInList(archiveBtn);
      await putAway(id, archiveBtn.dataset.archived !== "1");
      movingChats.delete(id);
      givePlace();
      return;
    }

    const partsBtn = ev.target.closest("[data-parts-of]");
    if (partsBtn) {
      partsOpen.set(partsBtn.dataset.partsOf, partsBtn.getAttribute("aria-expanded") !== "true");
      renderFolderTree();
      return;
    }

    const folderMore = ev.target.closest("[data-folder-more]");
    if (folderMore) {
      const givePlace = keepPlaceInList(folderMore, { isNew: true });
      await loadOlderOfFolder(folderMore.dataset.folderMore);
      givePlace();
      return;
    }

    if (ev.target.closest("[data-archive-fold]")) {
      await toggleArchive();
      return;
    }

    const archiveMore = ev.target.closest("[data-archive-more]");
    if (archiveMore) {
      const givePlace = keepPlaceInList(archiveMore, { isNew: true });
      await loadOlderChats(chatLists.get("archived"));
      givePlace();
      return;
    }

    const newInFolderBtn = ev.target.closest("[data-new-in-folder]");
    if (newInFolderBtn) {
      ev.stopPropagation();
      await createNewThread(newInFolderBtn.getAttribute("data-new-in-folder"));
      return;
    }

    const loadMore = ev.target.closest("[data-load-more-threads]");
    if (loadMore) {
      const givePlace = keepPlaceInList(loadMore, { isNew: true });
      await loadMoreThreads();
      givePlace();
      return;
    }

    if (ev.target.closest("[data-remote-retry]")) {
      loadRemoteSessions(0, { refresh: true });
      return;
    }

    const foldBtn = ev.target.closest("[data-remote-fold]");
    if (foldBtn) {
      const fold = remoteFolds[foldBtn.dataset.remoteFold];
      Object.assign(fold, { open: !fold.open, shown: ARCHIVE_PAGE });
      drawRemoteList();
      return;
    }

    const moreBtn = ev.target.closest("[data-remote-more]");
    if (moreBtn) {
      showMoreOfFold(moreBtn.dataset.remoteMore);
      return;
    }

    const remote = ev.target.closest("[data-remote-id]");
    if (remote) {
      await openRemoteSession(remote.dataset.remoteId);
      return;
    }

    const session = ev.target.closest("[data-run-id]");
    if (session) {
      await openToolSession(session);
      return;
    }

    if (ev.target.closest("[data-found-jump]")) {
      document.querySelector(".found-group")?.scrollIntoView({ block: "start" });
      return;
    }

    const found = ev.target.closest("[data-found-thread]");
    if (found) {
      const endSlow = markSlowRow(found);
      await openFound(found.dataset);
      endSlow();
      return;
    }

    const openTarget = ev.target.closest("[data-open-thread], [data-thread-id]");
    if (openTarget) {
      const tid =
        openTarget.getAttribute("data-open-thread") ||
        openTarget.getAttribute("data-thread-id");
      const endSlow = markSlowRow(openTarget.closest(".thread-row")?.querySelector(".thread-select-btn"));
      await showThread(tid);
      endSlow();
      return;
    }

    const folderHdr = ev.target.closest("[data-toggle-folder]");
    if (folderHdr) {
      const f = folderHdr.getAttribute("data-toggle-folder");
      state.activeFolder = f;
      foldProject(f, !state.collapsedFolders.has(f));
      renderFolderTree();
    }
  });

  const tree = document.getElementById("folder-tree-container");
  tree?.addEventListener("dblclick", (ev) => {
    if (ev.target.closest(".thread-select-btn")) startRename(ev.target.closest(".thread-row"));
  });
  tree?.addEventListener("keydown", (ev) => {
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      const rows = [...tree.querySelectorAll(".thread-select-btn")].filter((row) => row.offsetParent);
      const at = rows.indexOf(ev.target.closest(".thread-select-btn"));
      if (at < 0) return;
      ev.preventDefault();
      const next = rows[at + (ev.key === "ArrowDown" ? 1 : -1)];
      if (next) next.focus();
      // Up from the first one: back to where the search is typed.
      else if (at === 0) document.getElementById("thread-search-input")?.focus();
      return;
    }
    if (ev.key !== "F2") return;
    const row = ev.target.closest(".thread-row");
    if (!row) return;
    ev.preventDefault();
    startRename(row);
  });
  setInterval(() => {
    if (document.hidden) return;
    paintTimes();
    paintRunningTimes();
  }, 30000);

  const threadSearch = document.getElementById("thread-search-input");
  const syncSearchClear = () => {
    document.getElementById("sidebar-search-field")?.classList.toggle("has-text", Boolean(threadSearch?.value));
  };
  threadSearch?.addEventListener("input", (ev) => {
    state.searchQuery = ev.target.value;
    syncSearchClear();
    searchThreadsOnServer();
    // The best results of a new word are at the top.
    if (state.searchQuery.trim()) document.querySelector(".folder-tree").scrollTop = 0;
    renderFolderTree();
  });
  threadSearch?.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape" && threadSearch.value) {
      ev.stopPropagation();
      threadSearch.value = "";
      threadSearch.dispatchEvent(new Event("input"));
    } else if (ev.key === "ArrowDown") {
      // Straight from the search box into the results.
      const first = document.querySelector("#folder-tree-container .thread-select-btn");
      if (first) {
        ev.preventDefault();
        first.focus();
      }
    }
  });
  document.getElementById("sidebar-search-clear")?.addEventListener("click", () => {
    if (!threadSearch) return;
    threadSearch.value = "";
    threadSearch.dispatchEvent(new Event("input"));
    threadSearch.focus();
  });

  const composer = document.getElementById("composer-input");
  composer?.addEventListener("input", (ev) => {
    writesWithoutChat();
    growComposer();
    keepDraftSoon();
    syncWorkingChrome();
    scheduleLivePreview();
    lookForMention(ev);
  });
  initFileMenu();
  window.addEventListener("pagehide", keepUnsent);
  // The browser kept this page and shows it again. What it was sending is in the box too, so it starts anew and
  // looks what arrived.
  window.addEventListener("pageshow", (ev) => ev.persisted && underWay.size && window.location.reload());
  window.addEventListener("storage", (ev) => {
    if (ev.key === DRAFTS_KEY) followDrafts(ev.oldValue, ev.newValue);
    if (ev.key === PICTURES_KEY) followPictures(ev.oldValue, ev.newValue);
    if (ev.key === COMMENTS_KEY) followComments(ev.newValue);
  });
  keepChatAtEnd();
  initPictures();
  composer?.addEventListener("paste", (ev) => {
    // Copied text can come with a picture of itself: then the text is meant.
    if (!hasFiles(ev.clipboardData) || ev.clipboardData.getData("text/plain")) return;
    ev.preventDefault();
    takeFiles(ev.clipboardData);
  });
  // Without these two a browser opens the dropped file in place of Mirk.
  window.addEventListener("dragover", (ev) => {
    if (hasFiles(ev.dataTransfer)) ev.preventDefault();
  });
  window.addEventListener("drop", (ev) => {
    if (!hasFiles(ev.dataTransfer)) return;
    ev.preventDefault();
    takeFiles(ev.dataTransfer);
  });
  if (composer) focusOnlyByFinger(composer);
  keepAboveKeyboard();
  composer?.addEventListener("keydown", (ev) => {
    // This Enter accepts the word that a Japanese, Chinese or Korean keyboard suggests.
    if (ev.isComposing || ev.keyCode === 229) return;
    if (keyInFileMenu(ev)) return;
    if (isSendKey(ev)) {
      ev.preventDefault();
      sendPrompt({ isLater: ev.altKey });
    }
  });

  document.getElementById("send-message-btn")?.addEventListener("click", () => sendPrompt());
  document.getElementById("send-later-btn")?.addEventListener("click", () => sendPrompt({ isLater: true }));
  document.getElementById("stop-turn-btn")?.addEventListener("click", () => {
    cancelActiveTurn({ clearQueue: false });
  });
  document.getElementById("chat-queue")?.addEventListener("click", async (ev) => {
    const btn = ev.target.closest("[data-queue-send-now], [data-queue-run-now], [data-queue-release], [data-queue-edit], [data-queue-remove]");
    if (!btn || btn.disabled) return;
    const edited = btn.getAttribute("data-queue-edit");
    const queueId = btn.getAttribute("data-queue-remove");
    const sentNow = btn.getAttribute("data-queue-send-now");
    if (queueId && !armDestructive(btn, "Remove")) return;
    btn.disabled = true;
    if (edited) await editQueued(edited);
    else if (sentNow) await sendWaitingNow(sentNow);
    else if (btn.getAttribute("data-queue-release")) await runHeld();
    else await cancelActiveTurn(queueId ? { queueId } : { clearQueue: false });
    disarmDestructive(btn);
    btn.disabled = false;
  });
  document.getElementById("background-work")?.addEventListener("click", async (ev) => {
    const btn = ev.target.closest("[data-background-stop], [data-background-tell]");
    if (!btn || btn.disabled) return;
    btn.disabled = true;
    if (btn.dataset.backgroundTell) await goOnAfterBackground(btn.dataset.backgroundTell);
    else await stopInBackground(btn.dataset.backgroundStop);
    btn.disabled = false;
  });
  document.getElementById("readonly-banner")?.addEventListener("click", (ev) => {
    if (ev.target.closest("[data-hand-over]")) handOverChat();
  });
  document.getElementById("compact-context-btn")?.addEventListener("click", () => {
    document.getElementById("saver-popover")?.classList.remove("is-open");
    compactActiveThread();
  });

  const syncAutoFinishPill = () => {
    const afBtn = document.getElementById("autofinish-pill-btn");
    if (!afBtn) return;
    afBtn.classList.toggle("is-autofinish-on", Boolean(state.autoFinish));
    afBtn.setAttribute("aria-pressed", state.autoFinish ? "true" : "false");
  };
  syncAutoFinishPill();
  document.getElementById("autofinish-pill-btn")?.addEventListener("click", () => {
    state.autoFinish = !state.autoFinish;
    try {
      localStorage.setItem("mirk-auto-finish", state.autoFinish ? "1" : "0");
    } catch (_) {}
    syncAutoFinishPill();
    showToast(
      state.autoFinish
        ? "Auto-Finish enabled · Mirk will keep running API passes until all checklist tasks complete."
        : "Auto-Finish paused · Mirk will stop after a single turn."
    );
  });

  const modelPop = document.getElementById("model-popover");
  const effortPop = document.getElementById("effort-popover");
  const arbiterPop = document.getElementById("arbiter-popover");
  const permPop = document.getElementById("permissions-popover");
  const saverPop = document.getElementById("saver-popover");

  document.getElementById("saver-pill-btn")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const btn = ev.currentTarget;
    [modelPop, effortPop, arbiterPop, permPop].forEach((pop) => pop?.classList.remove("is-open"));
    saverPop?.classList.toggle("is-open");
    if (saverPop?.classList.contains("is-open")) {
      positionComposerPopover(saverPop, btn);
      loadChatTokens();
    }
  });

  saverPop?.querySelectorAll("[data-saver]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.tokenSaver = btn.getAttribute("data-saver") || "on";
      try {
        localStorage.setItem("mirk-token-saver", state.tokenSaver);
      } catch (_) {}
      saverPop.classList.remove("is-open");
      renderComposerPills();
      updateLivePreview();
      composer?.focus({ preventScroll: true });
    });
  });

  document.getElementById("model-pill-btn")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const btn = ev.currentTarget;
    saverPop?.classList.remove("is-open");
    effortPop?.classList.remove("is-open");
    arbiterPop?.classList.remove("is-open");
    permPop?.classList.remove("is-open");
    modelPop?.classList.toggle("is-open");
    if (modelPop?.classList.contains("is-open")) {
      positionComposerPopover(modelPop, btn);
      loadUsage(false, true);
      document.getElementById("model-search")?.focus({ preventScroll: true });
    }
  });

  document.getElementById("effort-pill-btn")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const btn = ev.currentTarget;
    saverPop?.classList.remove("is-open");
    modelPop?.classList.remove("is-open");
    arbiterPop?.classList.remove("is-open");
    permPop?.classList.remove("is-open");
    effortPop?.classList.toggle("is-open");
    if (effortPop?.classList.contains("is-open")) {
      positionComposerPopover(effortPop, btn);
    }
  });

  document.getElementById("arbiter-pill-btn")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const btn = ev.currentTarget;
    saverPop?.classList.remove("is-open");
    modelPop?.classList.remove("is-open");
    effortPop?.classList.remove("is-open");
    permPop?.classList.remove("is-open");
    arbiterPop?.classList.toggle("is-open");
    if (arbiterPop?.classList.contains("is-open")) {
      positionComposerPopover(arbiterPop, btn);
    }
  });

  document.getElementById("plan-first-pill-btn")?.addEventListener("click", switchPlanFirst);
  document.getElementById("chat-scroller")?.addEventListener("click", (ev) => {
    const row = ev.target.closest("[data-plan-start]")?.closest("[data-plan]");
    if (row) startPlan(row.dataset.plan);
  });

  document.getElementById("permissions-pill-btn")?.addEventListener("click", (ev) => {
    ev.stopPropagation();
    const btn = ev.currentTarget;
    saverPop?.classList.remove("is-open");
    modelPop?.classList.remove("is-open");
    effortPop?.classList.remove("is-open");
    arbiterPop?.classList.remove("is-open");
    permPop?.classList.toggle("is-open");
    if (permPop?.classList.contains("is-open")) {
      positionComposerPopover(permPop, btn);
    }
  });

  effortPop?.querySelectorAll("[data-effort]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.effortOverride = btn.getAttribute("data-effort");
      saveEffortChoice();
      effortPop.classList.remove("is-open");
      updateLivePreview();
      composer?.focus({ preventScroll: true });
    });
  });

  arbiterPop?.querySelectorAll("[data-arbiter]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const next = btn.getAttribute("data-arbiter") || "auto";
      state.arbiterMode = next;
      try {
        localStorage.setItem("mirk-arbiter-mode", next);
      } catch (_) {}
      arbiterPop.classList.remove("is-open");
      renderComposerPills();
      updateLivePreview();
      composer?.focus({ preventScroll: true });
    });
  });

  permPop?.querySelectorAll("[data-perm]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const next = btn.getAttribute("data-perm") || "auto_edit";
      chooseAccess(next);
      permPop.classList.remove("is-open");
      updateLivePreview();
      composer?.focus({ preventScroll: true });
      showToast(`${accessOf(next)[0]}: ${accessOf(next)[1]}`);
    });
  });

  window.addEventListener("click", () => {
    [modelPop, effortPop, arbiterPop, permPop, saverPop].forEach((pop) => pop?.classList.remove("is-open"));
  });

  document.querySelectorAll("[data-dtab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.getAttribute("data-dtab");
      showDrawerTab.chosen = true;
      showDrawerTab(target);
      // The plan routes each step over the connected models, which may have changed since boot.
      if (target === "workflow") loadWorkflowDrawer().catch(() => {});
    });
  });

  document.getElementById("add-task-form")?.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const inp = document.getElementById("new-task-input");
    const title = inp?.value.trim();
    if (!title) return;
    // Empty at once: a second Enter would add the same step again.
    inp.value = "";
    const threadId = state.activeThreadId || (await createNewThread(state.activeFolder || "workspace"));
    const step = {
      title,
      model_name: state.livePreviewRouting?.selected_model_name || "Auto",
      effort: state.livePreviewRouting?.selected_effort || "Auto",
    };
    const res = threadId && (await taskRequest(`/api/v1/threads/${encodeURIComponent(threadId)}/tasks`, "POST", step));
    if (!res) inp.value ||= title;
    else {
      const data = await res.json();
      if (threadId !== state.activeThreadId) return;
      state.tasks = data.tasks || [];
      renderTasksDrawer();
    }
  });

  document.getElementById("run-pending-tasks-btn")?.addEventListener("click", async () => {
    if (!openComputer() && state.activeModels.length === 0) {
      openBrainModal("companies");
      return;
    }
    const pendingItems = state.tasks.filter(
      (t) => t.status === "pending" || t.status === "in_progress"
    );
    if (pendingItems.length === 0) return;
    const summaryList = pendingItems.map((t, i) => `${i + 1}. ${t.title}`).join("\n");
    await sendPrompt({
      forceAutoFinish: true,
      prompt: `Execute and complete all pending tasks in the project checklist one by one, saving and verifying every change on disk:\n${summaryList}`,
    });
  });

  document.getElementById("clear-done-tasks-btn")?.addEventListener("click", async () => {
    if (!state.activeThreadId) return;
    const res = await taskRequest(
      `/api/v1/threads/${encodeURIComponent(state.activeThreadId)}/tasks/clear`,
      "POST",
      { all: false }
    );
    if (res) {
      const data = await res.json();
      state.tasks = data.tasks || [];
      renderTasksDrawer();
    }
  });

  document.getElementById("run-folder-workflow-btn")?.addEventListener("click", async () => {
    if (!openComputer() && state.activeModels.length === 0) {
      openBrainModal("companies");
      return;
    }
    if (isWrittenOnItsPage()) return;
    const target = folderLabel(state.activeFolder) || "the project";
    document.getElementById("drawer-tab-tasks")?.click();
    await sendPrompt({
      forceAutoFinish: true,
      prompt: `Analyze ${target}, plan the concrete task checklist, finish every step on disk, and verify the build/tests`,
    });
  });

  document.getElementById("open-connections-btn")?.addEventListener("click", () => openBrainModal("companies"));
  document.getElementById("brain-modal-btn")?.addEventListener("click", () => openBrainModal("bench"));
  document.getElementById("probe-sdks-btn")?.addEventListener("click", probeAllSdksAndHistory);
  document.getElementById("close-modal-btn")?.addEventListener("click", () => closeModal(modal));
  modal?.addEventListener("click", (ev) => {
    if (ev.target === modal) closeModal(modal);
  });

  document.querySelectorAll("[data-mtab]").forEach((btn) => {
    btn.addEventListener("click", () => openBrainModal(btn.getAttribute("data-mtab")));
  });

  document.getElementById("bench-search-input")?.addEventListener("input", (ev) => {
    state.benchSearch = ev.target.value || "";
    renderBenchTable();
  });

  document.getElementById("sync-bench-modal-btn")?.addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    if (btn.classList.contains("is-busy")) return;
    btn.classList.add("is-busy");
    btn.textContent = "Refreshing…";
    let ok = false;
    try {
      const res = await api("/api/v1/models/sync", { method: "POST" }, { patient: true });
      ok = res.ok;
      if (ok && (await res.json()).status === "offline") {
        ok = false;
        showToast("BenchLM could not be reached. The saved scores stay in use.", true);
      }
      await loadProviders();
      renderModelList();
    } catch (_) {}
    btn.classList.remove("is-busy");
    btn.textContent = ok ? "Updated" : "Refresh failed";
    setTimeout(() => {
      btn.textContent = "Refresh scores";
    }, 1800);
  });

  document.getElementById("devsly-key-form")?.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const input = document.getElementById("devsly-key-input");
    const btn = document.getElementById("devsly-key-save");
    const key = input?.value.trim() || "";
    if (!key) {
      input?.focus();
      return;
    }
    if (btn) {
      btn.disabled = true;
      btn.textContent = "Checking…";
    }
    try {
      const res = await api("/api/v1/devsly/key", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ api_key: key }),
      }, { patient: true });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        showToast(data.error || "DevSly did not accept the key.", true);
        return;
      }
      if (input) input.value = "";
      renderDevslyCard(data);
      showToast("DevSly key saved. Domain questions now use live data.");
    } catch (_) {
      showToast("Could not reach Mirk to save the key.", true);
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.textContent = "Save key";
      }
    }
  });

  document.getElementById("devsly-key-remove")?.addEventListener("click", async (ev) => {
    const btn = ev.currentTarget;
    if (!armDestructive(btn, "Remove key")) return;
    disarmDestructive(btn);
    const res = await api("/api/v1/devsly/key", { method: "DELETE" }).catch(() => null);
    if (!res?.ok) {
      showToast(await responseErrorText(res, "Could not remove the key"), true);
      return;
    }
    renderDevslyCard(await res.json().catch(() => ({})));
    showToast("DevSly key removed.");
  });

  document.getElementById("voice-mic-btn")?.addEventListener("click", () => {
    const SpeechRec = window.SpeechRecognition || window.webkitSpeechRecognition;
    if (!SpeechRec) {
      showToast("Voice input is not available in this window yet.");
      return;
    }
    const rec = new SpeechRec();
    rec.lang = navigator.language || "en-US";
    const micBtn = document.getElementById("voice-mic-btn");
    const done = () => micBtn?.classList.remove("is-busy");
    rec.onresult = (e) => {
      if (!composer) return;
      // Spoken text is added to what is already typed.
      composer.value = [composer.value.trim(), e.results[0][0].transcript].filter(Boolean).join(" ");
      composer.dispatchEvent(new Event("input", { bubbles: true }));
    };
    rec.onerror = (e) => {
      done();
      const why = {
        "not-allowed": "Microphone access is blocked. Allow it in the Windows privacy settings.",
        "service-not-allowed": "Voice input is not available in this window.",
        "audio-capture": "No microphone was found.",
        "no-speech": "No speech was heard. Try again.",
        network: "Voice input needs an internet connection.",
      }[e.error];
      if (e.error !== "aborted") showToast(why || "Voice input did not work.", true);
    };
    rec.onend = done;
    try {
      rec.start();
      micBtn?.classList.add("is-busy");
      showToast("Listening…");
    } catch (_) {
      showToast("Voice input could not start.", true);
    }
  });
}

/* ---------- Integrated AI-Synced Workspace Terminal Dock ---------- */
const termState = {
  open: false,
  height: Math.max(145, Math.min(540, Number(localStorage.getItem("mirk_term_h")) || 252)),
  threadId: null,
  cwd: "",
  workspaceRoot: "",
  shell: "powershell",
  availableShells: ["powershell", "cmd"],
  runningCmdId: null,
  entries: [],
  cmdHistory: [],
  histIdx: -1,
};

const ANSI_STRIP_CTRL_RE = new RegExp("\\u001b\\[[0-9;?]*[A-Za-ln-z]|\\u001b\\][^\\u0007]*\\u0007", "g");
const ANSI_SGR_RE = new RegExp("\\u001b\\[([0-9;]*)m", "g");

function renderAnsiHtml(rawText) {
  const cleaned = String(rawText || "").replace(ANSI_STRIP_CTRL_RE, "");
  let result = "";
  let lastIdx = 0;
  let openCls = [];
  ANSI_SGR_RE.lastIndex = 0;
  let m;
  while ((m = ANSI_SGR_RE.exec(cleaned)) !== null) {
    if (m.index > lastIdx) {
      const seg = escapeHtml(cleaned.slice(lastIdx, m.index));
      result += openCls.length > 0 ? `<span class="${openCls.join(" ")}">${seg}</span>` : seg;
    }
    const codes = (m[1] || "0").split(";").map((n) => Number(n) || 0);
    for (const c of codes) {
      if (c === 0) openCls = [];
      else if (c === 1 && !openCls.includes("ansi-bold")) openCls.push("ansi-bold");
      else if (c === 2 && !openCls.includes("ansi-dim")) openCls.push("ansi-dim");
      else if (c === 39) openCls = openCls.filter((k) => k === "ansi-bold" || k === "ansi-dim");
      else {
        const colorMap = {
          31: "ansi-red", 91: "ansi-red",
          32: "ansi-green", 92: "ansi-green",
          33: "ansi-yellow", 93: "ansi-yellow",
          34: "ansi-blue", 94: "ansi-blue",
          35: "ansi-magenta", 95: "ansi-magenta",
          36: "ansi-cyan", 96: "ansi-cyan",
        };
        if (colorMap[c]) {
          openCls = openCls.filter((k) => k === "ansi-bold" || k === "ansi-dim");
          openCls.push(colorMap[c]);
        }
      }
    }
    lastIdx = ANSI_SGR_RE.lastIndex;
  }
  if (lastIdx < cleaned.length) {
    const seg = escapeHtml(cleaned.slice(lastIdx));
    result += openCls.length > 0 ? `<span class="${openCls.join(" ")}">${seg}</span>` : seg;
  }
  return result;
}

function shellPromptSigil(shell) {
  const s = String(shell || "").toLowerCase();
  if (s === "powershell") return "PS>";
  if (s === "cmd") return ">";
  return "$";
}

/** The last command that is over, if it failed. One before it does not matter any more. */
function latestFailedTerminalEntry() {
  const last = termState.entries.findLast((e) => !e.running && typeof e.exit_code === "number");
  return last && last.exit_code !== 0 && last.exit_code !== 130 ? last : null;
}

const noTerminalNote = (host) => `The terminal works on ${HERE_NAME} only, and this chat works on ${host}.`;

function syncTerminalChrome() {
  const dock = document.getElementById("workspace-terminal-dock");
  const topBtn = document.getElementById("toggle-terminal-top-btn");
  const dot = document.getElementById("terminal-pill-dot");
  const cwdEl = document.getElementById("terminal-cwd-badge");
  const prefixEl = document.getElementById("terminal-prompt-prefix");
  const killBtn = document.getElementById("terminal-kill-btn");
  const runBtn = document.getElementById("terminal-run-btn");
  const fixBtn = document.getElementById("terminal-fix-ai-btn");
  const shellSel = document.getElementById("terminal-shell-select");

  // It runs on this computer, so a chat of another one has none.
  const computer = openComputer();
  const isOpen = termState.open && !computer;
  if (dock) {
    dock.hidden = !isOpen;
    dock.style.height = `${termState.height}px`;
  }
  if (topBtn) {
    topBtn.setAttribute("aria-expanded", isOpen ? "true" : "false");
    topBtn.setAttribute("aria-disabled", computer ? "true" : "false");
    topBtn.title = computer ? noTerminalNote(computer) : "Toggle workspace terminal (Ctrl+`)";
  }
  const anyRunning = Boolean(termState.runningCmdId) || termState.entries.some((e) => e.running);
  const failedEntry = latestFailedTerminalEntry();

  if (dot) {
    if (anyRunning) {
      dot.style.display = "";
      dot.className = "terminal-pill-dot is-running";
    } else if (failedEntry) {
      dot.style.display = "";
      dot.className = "terminal-pill-dot is-failed";
    } else if (termState.entries.length > 0) {
      dot.style.display = "";
      dot.className = "terminal-pill-dot";
    } else {
      dot.style.display = "none";
    }
  }

  if (cwdEl) {
    const disp = termState.cwd || state.activeThread?.working_dir || state.activeFolder || "workspace";
    cwdEl.textContent = disp;
    cwdEl.title = disp;
  }
  if (prefixEl) {
    prefixEl.textContent = shellPromptSigil(termState.shell);
  }
  if (shellSel) {
    const avail = Array.isArray(termState.availableShells) && termState.availableShells.length > 0
      ? termState.availableShells
      : ["powershell", "cmd"];
    const sig = avail.join(",");
    if (shellSel.dataset.availSig !== sig) {
      shellSel.dataset.availSig = sig;
      const labels = { powershell: "PowerShell", cmd: "CMD", bash: "Bash", sh: "Sh" };
      shellSel.innerHTML = avail
        .map((sh) => `<option value="${escapeHtml(sh)}">${escapeHtml(labels[sh] || sh)}</option>`)
        .join("");
    }
    if (avail.includes(termState.shell)) {
      shellSel.value = termState.shell;
    }
  }
  if (killBtn) {
    killBtn.style.display = termState.runningCmdId ? "inline-flex" : "none";
  }
  if (runBtn) {
    runBtn.disabled = Boolean(termState.runningCmdId);
  }
  if (fixBtn) {
    fixBtn.style.display = !anyRunning && failedEntry ? "inline-flex" : "none";
  }
}

function renderTerminalEntryCardHtml(entry) {
  const failed = !entry.running && typeof entry.exit_code === "number" && entry.exit_code !== 0 && entry.exit_code !== 130;
  const sigil = shellPromptSigil(entry.shell || termState.shell);
  const aiBadge = entry.source === "ai" ? `<span class="term-source-ai">AI</span>` : "";
  let statusPill = "";
  if (entry.running) {
    statusPill = `<span class="term-exit-pill is-running">Running…</span>`;
  } else if (typeof entry.exit_code === "number") {
    const dur = typeof entry.duration_ms === "number"
      ? entry.duration_ms >= 1000
        ? ` · ${(entry.duration_ms / 1000).toFixed(1)}s`
        : ` · ${entry.duration_ms}ms`
      : "";
    const cls = entry.exit_code === 0 ? "is-ok" : "is-err";
    statusPill = `<span class="term-exit-pill ${cls}">exit ${entry.exit_code}${escapeHtml(dur)}</span>`;
  }
  const inlineFix = failed
    ? `<button type="button" class="term-inline-fix-btn" data-term-fix-id="${escapeHtml(entry.cmd_id)}">✦ Fix with AI</button>`
    : "";

  return `
    <div class="term-entry-card ${failed ? "is-failed" : ""}" data-term-card="${escapeHtml(entry.cmd_id)}">
      <div class="term-entry-head">
        <div class="term-cmd-line">
          <span class="term-prompt-sigil">${escapeHtml(sigil)}</span>
          ${aiBadge}
          <span class="term-cmd-text" title="${escapeHtml(entry.command || "")}">${escapeHtml(entry.command || "")}</span>
        </div>
        <div class="term-entry-meta">
          ${inlineFix}
          ${statusPill}
        </div>
      </div>
      <pre class="term-entry-output" data-term-out="${escapeHtml(entry.cmd_id)}">${renderAnsiHtml(entry.output || "")}</pre>
    </div>`;
}

/* The daemon keeps 12 KB of each command's output; the page keeps about as much. Without a cap a
   program that never stops printing grew the page's copy without end, and every new piece
   re-coloured all of it. */
const TERM_MAX_OUTPUT_CHARS = 16000;

function capTerminalOutput(text) {
  if (text.length <= TERM_MAX_OUTPUT_CHARS) return text;
  return `…[earlier output trimmed]…\n${text.slice(text.length - (TERM_MAX_OUTPUT_CHARS - 64))}`;
}

/* Live output is painted at most once a frame, for all the commands that changed. */
const termPaint = { ids: new Set(), frame: 0 };

function scheduleTerminalPaint(cmdId) {
  termPaint.ids.add(cmdId);
  if (!termPaint.frame) termPaint.frame = requestAnimationFrame(paintTerminalOutputs);
}

function paintTerminalOutputs() {
  termPaint.frame = 0;
  const ids = [...termPaint.ids];
  termPaint.ids.clear();
  // a closed panel is painted in full from the daemon's copy when it opens
  if (!termState.open) return;
  const scroller = document.getElementById("terminal-output-scroller");
  if (!scroller) return;
  const nearBottom = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 90;
  for (const id of ids) {
    const entry = termState.entries.find((e) => e.cmd_id === id);
    if (!entry) continue;
    const pre = scroller.querySelector(`[data-term-out="${CSS.escape(id)}"]`);
    if (!pre) {
      renderTerminalEntries();
      return;
    }
    const preAtEnd = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 24;
    pre.innerHTML = renderAnsiHtml(entry.output);
    if (preAtEnd) pre.scrollTop = pre.scrollHeight;
  }
  if (nearBottom) scroller.scrollTop = scroller.scrollHeight;
  syncTerminalChrome();
}

function renderTerminalEntries() {
  syncTerminalChrome();
  const scroller = document.getElementById("terminal-output-scroller");
  if (!scroller) return;
  if (!Array.isArray(termState.entries) || termState.entries.length === 0) {
    const dirDisp = termState.cwd || state.activeThread?.working_dir || state.activeFolder || "workspace";
    scroller.innerHTML = `<div class="term-empty-hint">Ready in <code>${escapeHtml(dirDisp)}</code> — commands, outputs &amp; errors here are automatically shared with Mirk AI.</div>`;
    return;
  }
  scroller.innerHTML = termState.entries.map(renderTerminalEntryCardHtml).join("");
  // Long outputs scroll inside their card; open them at the end, where errors and results are.
  scroller.querySelectorAll(".term-entry-output").forEach((pre) => {
    pre.scrollTop = pre.scrollHeight;
  });
  scroller.scrollTop = scroller.scrollHeight;
}

async function syncTerminalForActiveThread() {
  const tid = state.activeThreadId;
  if (!tid) return;
  termState.threadId = tid;
  if (openComputer()) {
    Object.assign(termState, { entries: [], runningCmdId: null, cwd: "" });
    renderTerminalEntries();
    return;
  }
  try {
    const res = await api(`/api/v1/threads/${encodeURIComponent(tid)}/terminal`);
    if (!res.ok) {
      if (tid === state.activeThreadId) {
        termState.entries = [];
        termState.runningCmdId = null;
        termState.cwd = state.activeThread?.working_dir || "";
        renderTerminalEntries();
      }
      return;
    }
    const snap = await res.json();
    if (tid !== state.activeThreadId) return;
    termState.cwd = snap.cwd || "";
    termState.workspaceRoot = snap.workspace_root || "";
    termState.shell = snap.shell || termState.shell;
    if (Array.isArray(snap.available_shells) && snap.available_shells.length > 0) {
      termState.availableShells = snap.available_shells;
    }
    termState.runningCmdId = snap.running_cmd_id || null;
    termState.entries = Array.isArray(snap.entries) ? snap.entries : [];
    renderTerminalEntries();
  } catch (_) {}
}

function setTerminalDockOpen(nextOpen, focusInput = true) {
  termState.open = Boolean(nextOpen);
  syncTerminalChrome();
  if (termState.open) {
    syncTerminalForActiveThread();
    if (focusInput) {
      setTimeout(() => document.getElementById("terminal-cmd-input")?.focus(), 20);
    }
  }
}

function toggleTerminalDock() {
  if (openComputer()) {
    showToast(noTerminalNote(openComputer()));
    return;
  }
  setTerminalDockOpen(!termState.open, true);
}

function handleTerminalWsEvent(msg) {
  if (!msg || msg.thread_id !== state.activeThreadId) return;
  if (msg.cwd) termState.cwd = msg.cwd;
  if (msg.shell) termState.shell = msg.shell;

  if (msg.phase === "cleared") {
    termState.entries = [];
    termState.runningCmdId = null;
    renderTerminalEntries();
    return;
  }

  const scroller = document.getElementById("terminal-output-scroller");
  const nearBottom =
    !scroller || scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 90;

  let entry = termState.entries.find((e) => e.cmd_id === msg.cmd_id);
  if (msg.phase === "started") {
    if (msg.source === "ai" && !termState.open) {
      setTerminalDockOpen(true, false);
    }
    if (!entry) {
      entry = {
        cmd_id: msg.cmd_id,
        source: msg.source || "user",
        shell: msg.shell || termState.shell,
        cwd: msg.cwd || termState.cwd,
        command: msg.command || "",
        output: msg.chunk || "",
        exit_code: null,
        running: true,
        duration_ms: null,
      };
      termState.entries.push(entry);
      if (termState.entries.length > 24) termState.entries.shift();
    }
    if (msg.source === "user") {
      termState.runningCmdId = msg.cmd_id;
    }
    renderTerminalEntries();
    return;
  }

  // While the service lists a command, only its beginning and its end say what it is. Whoever came later looks it
  // up once, with all that it has written so far.
  if (!entry && msg.cmd_id && msg.command == null) {
    if (termState.lookedFor !== msg.cmd_id) {
      termState.lookedFor = msg.cmd_id;
      syncTerminalForActiveThread();
    }
    return;
  }
  if (!entry && msg.cmd_id) {
    entry = {
      cmd_id: msg.cmd_id,
      source: msg.source || "user",
      shell: msg.shell || termState.shell,
      cwd: msg.cwd || termState.cwd,
      command: msg.command || "",
      output: "",
      exit_code: null,
      running: msg.phase !== "exited",
      duration_ms: null,
    };
    termState.entries.push(entry);
    if (termState.entries.length > 24) termState.entries.shift();
    renderTerminalEntries();
  }

  if (!entry) return;

  if (msg.phase === "stdout" || msg.phase === "stderr") {
    if (msg.chunk) {
      entry.output = capTerminalOutput((entry.output || "") + msg.chunk);
      scheduleTerminalPaint(entry.cmd_id);
    }
    return;
  }

  if (msg.phase === "exited") {
    termPaint.ids.delete(entry.cmd_id);
    if (msg.chunk) entry.output = capTerminalOutput((entry.output || "") + msg.chunk);
    entry.running = false;
    entry.exit_code = typeof msg.exit_code === "number" ? msg.exit_code : -1;
    entry.duration_ms = typeof msg.duration_ms === "number" ? msg.duration_ms : null;
    if (termState.runningCmdId === entry.cmd_id) {
      termState.runningCmdId = null;
    }
    const card = scroller?.querySelector(`[data-term-card="${CSS.escape(entry.cmd_id)}"]`);
    if (card) {
      const tmp = document.createElement("div");
      tmp.innerHTML = renderTerminalEntryCardHtml(entry).trim();
      if (tmp.firstElementChild) card.replaceWith(tmp.firstElementChild);
      if (nearBottom && scroller) scroller.scrollTop = scroller.scrollHeight;
      syncTerminalChrome();
    } else {
      renderTerminalEntries();
    }
  }
}

/** The command that got no answer, and nobody could tell whether it ran: { tid, cmd, id, known }, with the entries
    that were there before it. */
let lostCommand = null;

async function execUserTerminalCommand() {
  const input = document.getElementById("terminal-cmd-input");
  const tid = state.activeThreadId;
  if (!input || !tid) return;
  const cmd = input.value.trim();
  if (!cmd) return;
  // Its end can have been missed while the connection was gone.
  if (termState.runningCmdId) await syncTerminalForActiveThread();
  if (tid !== state.activeThreadId) return;
  if (termState.runningCmdId) {
    showToast("The command before still runs. Wait for it, or stop it with Ctrl+C.");
    return;
  }
  if (termState.cmdHistory[termState.cmdHistory.length - 1] !== cmd) {
    termState.cmdHistory.push(cmd);
    if (termState.cmdHistory.length > 60) termState.cmdHistory.shift();
  }
  termState.histIdx = -1;
  input.value = "";

  // One of the person that began after those: only one runs at a time.
  const startedSince = (before) => termState.entries.some((e) => e.source === "user" && !before.has(e.cmd_id));
  // The same command again is the same request, so it cannot run twice. Unless the terminal has shown it since.
  const isAgain = lostCommand?.tid === tid && lostCommand.cmd === cmd && !startedSince(lostCommand.known);
  const known = isAgain
    ? lostCommand.known
    : new Set([termState.runningCmdId, ...termState.entries.map((e) => e.cmd_id)]);
  const id = isAgain ? lostCommand.id : newRequestId();
  const res = await api(
    `/api/v1/threads/${encodeURIComponent(tid)}/terminal/exec`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ command: cmd, shell: termState.shell }),
    },
    { id }
  ).catch(() => null);
  lostCommand = res ? null : { tid, cmd, id, known };
  if (!res) {
    // It can have started although no answer came. Then the terminal shows it, without the keys and passwords in
    // it.
    await syncTerminalForActiveThread();
    const runs = termState.runningCmdId;
    if (((runs && !known.has(runs)) || startedSince(known)) && tid === state.activeThreadId) {
      lostCommand = null;
      return;
    }
  }
  if (!res?.ok) {
    showToast(await responseErrorText(res, "Could not execute terminal command"), true);
    // Another chat has a terminal of its own.
    if (tid === state.activeThreadId) input.value ||= cmd;
    return;
  }
  if (tid !== state.activeThreadId) return;
  if (isAgain) return void (await syncTerminalForActiveThread());
  const data = await res.json().catch(() => ({}));
  if (data.cwd) termState.cwd = data.cwd;
  if (data.shell) termState.shell = data.shell;
  // A short one can be over before the answer is here, and no event would say so again.
  const isOver = termState.entries.some((e) => e.cmd_id === data.cmd_id && !e.running);
  if (data.status === "started" && data.cmd_id && !isOver) {
    termState.runningCmdId = data.cmd_id;
  }
  syncTerminalChrome();
}

async function killActiveTerminalCommand() {
  const tid = state.activeThreadId;
  if (!tid) return;
  await api(`/api/v1/threads/${encodeURIComponent(tid)}/terminal/kill`, { method: "POST" }).catch(() => {});
}

async function clearActiveTerminal() {
  const tid = state.activeThreadId;
  if (!tid) return;
  const res = await api(`/api/v1/threads/${encodeURIComponent(tid)}/terminal/clear`, { method: "POST" }).catch(() => null);
  // An event has emptied it already, and since then another command can have begun.
  if (res?.ok) await syncTerminalForActiveThread();
}

async function fixTerminalFailureWithAi(cmdId) {
  const entry = cmdId
    ? termState.entries.find((e) => e.cmd_id === cmdId)
    : latestFailedTerminalEntry();
  if (!entry) return;
  await sendPrompt({
    prompt: `Fix the error caused by \`${entry.command}\` (exit code ${entry.exit_code}) in the workspace files and save the fix to disk.`,
  });
}

function bindTerminalDockEvents() {
  document.getElementById("toggle-terminal-top-btn")?.addEventListener("click", toggleTerminalDock);
  document.getElementById("terminal-close-btn")?.addEventListener("click", () => setTerminalDockOpen(false, false));
  document.getElementById("terminal-kill-btn")?.addEventListener("click", killActiveTerminalCommand);
  document.getElementById("terminal-clear-btn")?.addEventListener("click", clearActiveTerminal);
  document.getElementById("terminal-fix-ai-btn")?.addEventListener("click", () => fixTerminalFailureWithAi(null));

  document.getElementById("terminal-output-scroller")?.addEventListener("click", (ev) => {
    const btn = ev.target.closest?.("[data-term-fix-id]");
    if (btn) {
      fixTerminalFailureWithAi(btn.getAttribute("data-term-fix-id"));
    }
  });

  document.getElementById("terminal-shell-select")?.addEventListener("change", async (ev) => {
    const nextShell = ev.target.value;
    termState.shell = nextShell;
    syncTerminalChrome();
    if (state.activeThreadId) {
      await api(`/api/v1/threads/${encodeURIComponent(state.activeThreadId)}/terminal/shell`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ shell: nextShell }),
      }).catch(() => {});
    }
  });

  document.getElementById("terminal-input-form")?.addEventListener("submit", (ev) => {
    ev.preventDefault();
    execUserTerminalCommand();
  });

  const cmdInput = document.getElementById("terminal-cmd-input");
  cmdInput?.addEventListener("keydown", (ev) => {
    if (ev.key === "ArrowUp") {
      if (termState.cmdHistory.length === 0) return;
      ev.preventDefault();
      if (termState.histIdx === -1) termState.histIdx = termState.cmdHistory.length - 1;
      else if (termState.histIdx > 0) termState.histIdx -= 1;
      cmdInput.value = termState.cmdHistory[termState.histIdx] || "";
    } else if (ev.key === "ArrowDown") {
      if (termState.histIdx === -1) return;
      ev.preventDefault();
      if (termState.histIdx < termState.cmdHistory.length - 1) {
        termState.histIdx += 1;
        cmdInput.value = termState.cmdHistory[termState.histIdx] || "";
      } else {
        termState.histIdx = -1;
        cmdInput.value = "";
      }
    } else if (ev.key === "Enter" && termState.runningCmdId) {
      ev.preventDefault();
      execUserTerminalCommand();
    } else if (ev.ctrlKey && ev.key.toLowerCase() === "c") {
      const hasSel = cmdInput.selectionStart !== cmdInput.selectionEnd;
      if (!hasSel && termState.runningCmdId) {
        ev.preventDefault();
        killActiveTerminalCommand();
      }
    } else if (ev.ctrlKey && ev.key.toLowerCase() === "l") {
      ev.preventDefault();
      clearActiveTerminal();
    }
  });

  const handle = document.getElementById("terminal-resize-handle");
  handle?.addEventListener("mousedown", (ev) => {
    ev.preventDefault();
    const startY = ev.clientY;
    const startH = termState.height;
    handle.classList.add("is-dragging");
    const onMove = (mev) => {
      const maxH = Math.floor(window.innerHeight * 0.62);
      termState.height = Math.max(145, Math.min(maxH, startH + (startY - mev.clientY)));
      const dock = document.getElementById("workspace-terminal-dock");
      if (dock) dock.style.height = `${termState.height}px`;
    };
    const onUp = () => {
      handle.classList.remove("is-dragging");
      localStorage.setItem("mirk_term_h", String(termState.height));
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  });
}

async function bootstrapStudioBeforeReveal() {
  // The curtain only waits for what is local and fast (the chat list). Provider probes, the
  // model catalogue, history scans and usage can take many seconds on a cold machine; they fill
  // in after the window is usable instead of holding it shut.
  const safetyTimer = setTimeout(() => {
    if (state.isBooting) finishBootCurtain();
  }, 3500);
  let chatsReady = Promise.resolve(null);

  try {
    initAwayMark();
    applyTheme(state.theme);
    initDesktopWindowChrome();
    initAriaSync();
    initSkillInstall();
    applyLeftRailState(state.leftCollapsed);
    mountSpatialStageNodes();
    bindEvents();
    bindTerminalDockEvents();
    bindChatCopyControls();
    watchChatEnd();
    watchChatStart();
    initFind();
    initRemotePanel();
    initSessionPage();
    initConnect();
    initAttention();
    fillComposer(drafts.get(""));
    syncWorkingChrome();
    connectWebSocket();

    setBootProgress(40, "Opening conversations…");
    askForLastChat();
    chatsReady = loadFoldersAndThreads(true).catch(() => null);
    // The list of the last time starts no tool, and with it the model picker is right on first paint.
    const modelsReady = withBootTimeout(loadProviders({ knownOnly: true }), 800);
    await withBootTimeout(chatsReady, 2500);
    await modelsReady;
    setBootProgress(90, "Ready");
    syncWorkingChrome();
  } finally {
    clearTimeout(safetyTimer);
    if (state.isBooting) {
      await finishBootCurtain();
    }
  }
  continueBootInBackground(chatsReady);
}

/** After the start, in ms: each of these is work for the whole computer, so they come one by one. */
const START_DELAYS = { history: 20000, models: 30000, remote: 40000 };

/** The first look for chats of other tools. Without any chat there is nothing better to do. */
function scheduleFirstSync() {
  const sync = () => {
    // The person can have asked for one meanwhile.
    if (!firstScanOver) performExternalHistorySync({ quiet: true });
  };
  if (state.threads.length === 0) sync();
  else setTimeout(sync, START_DELAYS.history);
}

/** Work that used to hold the boot curtain; it now runs after the window is usable. */
async function continueBootInBackground(chatsReady) {
  chatsReady.then(scheduleFirstSync);
  // Also starts the DevSly skills catalog download so suggestions are ready when typing.
  loadDevslyStatus();
  if (state.historyTab === "remote") loadRemoteStatus();
  if (needsRemoteList()) loadRemoteSessions();
  // For the number on the tab.
  else setTimeout(() => loadRemoteSessions(REMOTE_POLL_MS - 5000), START_DELAYS.remote);
  // Asked at the same time, these two share one check of the tools.
  await Promise.allSettled([loadProviders(), loadWorkflowDrawer()]);
  await loadToolSessions(SESSION_POLL_MS);
  loadUsage();
  // `providers_updated` tells when a slow check of the tools is over. Their model lists can come later
  // still (for example 47 models, then 166), and nobody tells that.
  setTimeout(() => loadProviders({ knownOnly: true }).catch(() => {}), START_DELAYS.models);
  if (state.benchlmCatalog.length < 100) {
    try {
      const r = await api("/api/v1/models/sync", { method: "POST" }, { patient: true });
      if (r.ok) await loadProviders();
    } catch (_) {
      /* the scores load on the next provider refresh */
    }
  }
}

await bootstrapStudioBeforeReveal();
