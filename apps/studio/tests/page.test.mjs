// Behaviour of app.js that a syntax check cannot see. Runs with `node --test`, without packages: the
// real script on a stand-in for the browser that has only what these paths touch.
import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";

const SCRIPT = new URL("../public/app.js", import.meta.url);
const THREADS = ["a", "b"].map((id) => ({ thread_id: id, title: `Chat ${id}`, folder: "demo" }));
const START = "await bootstrapStudioBeforeReveal();";

class ClassList extends Set {
  contains(name) {
    return this.has(name);
  }
  remove(...names) {
    names.forEach((name) => this.delete(name));
  }
  toggle(name, on = !this.has(name)) {
    if (on) this.add(name);
    else this.delete(name);
    return on;
  }
}

function fakeElement() {
  const inside = new Map();
  return {
    dataset: {},
    style: { setProperty() {} },
    classList: new ClassList(),
    children: [],
    value: "",
    textContent: "",
    innerHTML: "",
    append(...items) {
      items.forEach((item) => (item.remove = () => this.children.splice(this.children.indexOf(item), 1)));
      this.children.push(...items);
    },
    appendChild(item) {
      this.append(item);
      return item;
    },
    replaceChildren(...items) {
      this.children = [];
      this.append(...items);
    },
    contains: () => false,
    closest: () => null,
    querySelector(selector) {
      if (!inside.has(selector)) inside.set(selector, fakeElement());
      return inside.get(selector);
    },
    querySelectorAll: () => [],
    getBoundingClientRect: () => ({ x: 0, y: 0, left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }),
    setAttribute() {},
    getAttribute: () => null,
    removeAttribute() {},
    addEventListener() {},
    dispatchEvent() {},
    scrollTo() {},
    focus() {},
    remove() {},
  };
}

/**
 * The page with two chats, "a" is open. `answer(method, path, body)` plays the daemon: it returns the
 * body of the answer, or [status, body].
 */
function openPage(answer) {
  const elements = new Map();
  const element = (id) => {
    if (!elements.has(id)) elements.set(id, fakeElement());
    return elements.get(id);
  };
  const document = Object.assign(fakeElement(), {
    title: "Mirk",
    hidden: false,
    body: fakeElement(),
    documentElement: fakeElement(),
    activeElement: null,
    // Nothing is open over the page.
    querySelector: (selector) => (selector.includes(".is-open") ? null : element(selector)),
    getElementById: element,
    createElement: fakeElement,
  });
  const requests = [];
  const sent = [];
  const listeners = new Map();
  const fetch = async (path, options = {}) => {
    const body = options.body ? JSON.parse(options.body) : undefined;
    requests.push({ path, body });
    const list = path.startsWith("/api/v1/threads?") || path === "/api/v1/threads";
    const reply = (await answer?.(options.method || "GET", path, body)) || (list ? { threads: THREADS } : {});
    const [status, data] = Array.isArray(reply) ? reply : [200, reply];
    return new Response(JSON.stringify(data), { status });
  };
  const stored = new Map();
  const window = {
    document,
    fetch,
    console,
    performance,
    Response,
    AbortController,
    URL,
    location: { protocol: "http:", host: "localhost" },
    localStorage: {
      getItem: (key) => stored.get(key) ?? null,
      setItem: (key, value) => stored.set(key, value),
      removeItem: (key) => stored.delete(key),
    },
    narrow: false,
    matchMedia: () => ({
      get matches() {
        return window.narrow;
      },
      addEventListener() {},
    }),
    addEventListener: (type, listener) => listeners.set(type, [...(listeners.get(type) || []), listener]),
    fire: (type) => (listeners.get(type) || []).forEach((listener) => listener({ type })),
    // The desktop window.
    __MIRK_REMOTE_PAGES__: true,
    ipc: { postMessage: (message) => sent.push(JSON.parse(message.replace("remote:", ""))) },
    ResizeObserver: class {
      observe() {}
    },
    MutationObserver: class {
      observe() {}
    },
    CSS: { escape: String },
    Event: class {},
    WebSocket: { OPEN: 1 },
    // Waiting, polling and painting belong to the browser; a test calls what it needs.
    setTimeout: () => 0,
    clearTimeout() {},
    setInterval: () => 0,
    clearInterval() {},
    requestAnimationFrame: () => 0,
    cancelAnimationFrame() {},
  };
  window.window = window;
  vm.createContext(window);
  const source = fs.readFileSync(SCRIPT, "utf8");
  assert.ok(source.trimEnd().endsWith(START), "app.js starts itself in its last line");
  vm.runInContext(source.trimEnd().slice(0, -START.length), window, { filename: "app.js" });
  const run = (code) => vm.runInContext(code, window);
  run(`state.isBooting = false; state.threads = ${JSON.stringify(THREADS)}`);
  const show = (id) => run(`applyThreadPayload(${JSON.stringify(chat(id, "IDLE"))})`);
  show("a");
  return { window, document, element, run, show, requests, sent };
}

const chat = (id, sessionState, status) => ({
  status,
  thread: { thread_id: id, session_id: `s-${id}`, title: `Chat ${id}`, folder: "demo", source_agent: "mirk" },
  messages: [],
  tasks: [],
  session: { state: sessionState, pending_queue: [] },
});
const question = (id, thread) => ({
  thread_id: thread,
  task_id: "task",
  provider_id: "claude_code",
  approval: { id, title: "Run a command", detail: "git push" },
});
const isAbout = (path, end) => path === `/api/v1/threads/a/${end}`;

test("a queued message leaves the question of the running turn on screen", async () => {
  const page = openPage((_, path) => {
    if (isAbout(path, "approvals")) return { approvals: [question("q1")] };
    if (isAbout(path, "messages")) return [202, chat("a", "EXECUTING", "queued")];
  });
  page.run(`addApproval("a", ${JSON.stringify(question("q1"))})`);
  await page.run('sendPrompt({ prompt: "and then the docs" })');
  assert.equal(page.element("chat-approvals").children.length, 1);
  assert.match(page.document.title, /^Needs you/);
});

test("a finished turn takes its question along, also when the event was lost", async () => {
  const page = openPage((_, path) => {
    if (isAbout(path, "approvals")) return { approvals: [] };
    if (isAbout(path, "messages")) return chat("a", "COMPLETED", "completed");
  });
  page.run(`addApproval("a", ${JSON.stringify(question("q1"))})`);
  await page.run('sendPrompt({ prompt: "go on" })');
  assert.equal(page.element("chat-approvals").children.length, 0);
  assert.equal(page.document.title, "Mirk");
});

test("stopping one chat does not lock the questions of another one", () => {
  const page = openPage();
  const box = page.element("chat-approvals");
  page.run(`addApproval("a", ${JSON.stringify(question("q1"))}); beginStopping("a")`);
  assert.equal(box.inert, true);
  page.run(`addApproval("b", ${JSON.stringify(question("q2"))})`);
  page.show("b");
  assert.equal(box.inert, false);
  page.show("a");
  assert.equal(box.inert, true, "still being stopped");
  page.show("b");
  page.run('endStopping("a")');
  assert.equal(box.inert, false);
});

test("stopping a chat that is still being made does not lock the new chat", () => {
  const page = openPage();
  page.run('state.activeThreadId = null; state.inFlight.set("", 1); beginStopping("")');
  assert.equal(page.element("chat-approvals").inert, true);
  page.show("b");
  assert.equal(page.element("chat-approvals").inert, false);
});

test("questions of chats that are not open are found", async () => {
  let open = [question("q1", "b")];
  const page = openPage((_, path) => path === "/api/v1/approvals" && { approvals: open });
  await page.run("loadOpenApprovals()");
  assert.equal(page.document.title, "Needs you: Chat b – Mirk");
  open = [];
  await page.run("loadOpenApprovals()");
  assert.equal(page.document.title, "Mirk");
});

test("a card says what a permission for the whole chat covers", () => {
  const page = openPage();
  const card = (approval) => page.run(`approvalCard({ provider_id: "claude_code", approval: ${JSON.stringify(approval)} })`).innerHTML;
  const approval = { ...question("q1").approval, can_allow_session: true };
  assert.match(card({ ...approval, session_scope: "Run: npm <b>\nEdit: src" }), /also covers:\nRun: npm &lt;b&gt;\nEdit: src</);
  assert.doesNotMatch(card(approval), /also covers/);
});

test("an older list of questions never beats an event", async () => {
  const page = openPage((_, path) => {
    if (path !== "/api/v1/approvals") return;
    page.run('dropApproval("b", "q1")');
    return { approvals: [question("q1", "b")] };
  });
  page.run(`addApproval("b", ${JSON.stringify(question("q1"))})`);
  await page.run("loadOpenApprovals()");
  assert.equal(page.run('approvalsOf("b").length'), 0);
});

test("the first message of a chat that is taken over keeps every setting", async () => {
  const page = openPage((_, path) => isAbout(path, "handoff") && chat("a", "COMPLETED", "completed"));
  page.run(`handedOver.add("a"); state.permissionMode = "full_auto"; state.effortOverride = "high";
    state.attachedSkills.add("docs"); document.getElementById("composer-input").value = "go on"`);
  await page.run("sendPrompt()");
  const { body } = page.requests.find((r) => isAbout(r.path, "handoff"));
  assert.equal(body.permission_mode, "full_auto");
  assert.equal(body.effort_override, "high");
  assert.deepEqual(body.attached_skills, ["docs"]);
});

test("the tools are asked about their sessions only while the list can be seen", async () => {
  const page = openPage();
  const asked = async () => {
    page.requests.length = 0;
    await page.run("loadToolSessions()");
    return page.requests.length > 0;
  };
  page.run("state.leftCollapsed = true");
  page.window.narrow = true;
  assert.equal(await asked(), false, "narrow window, sidebar closed");
  page.element("ide-root").classList.add("nav-open");
  assert.equal(await asked(), true, "narrow window, sidebar open");
  page.window.narrow = false;
  page.element("ide-root").classList.add("left-collapsed");
  assert.equal(await asked(), false, "wide window, sidebar closed");
});

test("news about sessions during a request leads to one more request", async () => {
  const page = openPage();
  const first = page.run("loadToolSessions()");
  page.run("loadToolSessions(); loadToolSessions()");
  await first;
  assert.equal(page.requests.filter((r) => r.path === "/api/v1/agent-sessions").length, 2);
});

test("a vendor page gets the keyboard back only while nobody uses Mirk", () => {
  const page = openPage();
  page.run('initRemoteView(); openRemotePage("claude")');
  // The timer that avoids flashing is called at once.
  page.window.setTimeout = (callback) => void callback();
  const cover = (on) => {
    page.run(`state.stageTakeover = ${on}; syncRemotePage()`);
    return page.sent.at(-1);
  };
  assert.equal(cover(true).action, "hide");
  assert.deepEqual(cover(false), { action: "show", keyboard: true });
  cover(true);
  page.window.fire("keydown");
  assert.deepEqual(cover(false), { action: "show", keyboard: false });
});

test("a vendor page that was closed in the background comes back with the window", () => {
  const page = openPage();
  page.run('initRemoteView(); openRemotePage("claude")');
  const closed = { vendor: "claude", open: false, visible: false, loading: false, title: "", host: "", error: null };
  page.window.__mirkRemote(closed);
  assert.match(page.element("remote-note").innerHTML, /Load again/);
  page.sent.length = 0;
  page.window.fire("focus");
  assert.equal(page.sent.length, 0, "never at once, should a page end by itself");
  page.run("remoteView.openedAt -= 30 * 60000");
  page.window.fire("focus");
  assert.deepEqual(page.sent.map((m) => m.action), ["open"]);
  assert.match(page.element("remote-note").innerHTML, /Opening Claude/);
});

test("what is written in a terminal shows in the open chat", async () => {
  const page = openPage((_, path) => {
    if (path !== "/api/v1/threads/a") return;
    const news = { message_id: "m1", role: "user", content: "From the terminal" };
    return { ...chat("a", "IDLE"), messages: [news] };
  });
  const sockets = [];
  page.window.WebSocket = class {
    constructor() {
      this.on = {};
      sockets.push(this);
    }
    addEventListener(type, listener) {
      this.on[type] = listener;
    }
  };
  page.run("connectWebSocket()");
  const tell = (id) =>
    sockets[0].on.message({ data: JSON.stringify({ event: "chat_changed", session_id: `s-${id}`, thread_id: id }) });
  const loaded = () => page.requests.filter(({ path }) => path === "/api/v1/threads/a").length;
  page.requests.length = 0;
  tell("b");
  assert.equal(loaded(), 0, "another chat");
  tell("a");
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(loaded(), 1);
  assert.match(page.run("applyThreadPayload._fp"), /^a:1:m1/);
});
