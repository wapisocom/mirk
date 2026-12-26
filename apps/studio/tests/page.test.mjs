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
  const listeners = new Map();
  return {
    attributes: [],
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
    prepend() {},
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
    addEventListener(type, listener) {
      listeners.set(type, [...(listeners.get(type) || []), listener]);
    },
    /** Runs the listeners as the browser does for an event on `target`, and waits for them. */
    async fire(type, target = this) {
      const event = { type, target, currentTarget: this, preventDefault() {}, stopPropagation() {} };
      for (const listener of listeners.get(type) || []) await listener(event);
    },
    dispatchEvent() {},
    scrollTo() {},
    focus() {},
    remove() {},
  };
}

/** Whether the element fits one of the selectors, which may name tags, classes and attributes. */
function fits(el, selectors) {
  const one = (at, part) => {
    const [tag, ...classes] = part.replace(/\[[^\]]*\]/g, "").split(".");
    return (
      (!tag || tag === at.tag) &&
      classes.every((name) => at.classList.contains(name)) &&
      [...part.matchAll(/\[([\w-]+)(?:="([^"]*)")?\]/g)].every(([, name, value]) => {
        const has = at.getAttribute(name);
        return has !== null && (value === undefined || value === has);
      })
    );
  };
  return selectors.split(",").some((selector) => {
    const parts = selector.trim().split(/\s+/);
    if (!one(el, parts.pop())) return false;
    for (let up = el.parent; up && parts.length; up = up.parent) if (one(up, parts.at(-1))) parts.pop();
    return parts.length === 0;
  });
}

const dataName = (name) => name.startsWith("data-") && name.slice(5).replace(/-(\w)/g, (_, c) => c.toUpperCase());

/** Gives a stand-in real contents: what is written to its `innerHTML` can be found, clicked and
    focused, and is gone with the next write. */
function withContents(box, document) {
  let html = "";
  let all = [];
  const isInside = (el) => all.includes(el);
  const parse = () => {
    all = [];
    const open = [];
    for (const [, end, tag, attributes, closed] of html.matchAll(/<(\/?)([a-z]\w*)((?:[^>"]|"[^"]*")*?)(\/?)>/g)) {
      if (end) {
        while (open.length && open.pop().tag !== tag);
        continue;
      }
      const el = Object.assign(fakeElement(), { tag, parent: open.at(-1) || null });
      for (const [, name, value = ""] of attributes.matchAll(/([\w-]+)(?:="([^"]*)")?/g)) {
        el.attributes.push({ name, value });
        if (name === "class") value.split(/\s+/).forEach((one) => one && el.classList.add(one));
        if (dataName(name)) el.dataset[dataName(name)] = value;
      }
      const find = (name) => el.attributes.find((a) => a.name === name);
      const within = (other) => {
        for (let up = other.parent; up; up = up.parent) if (up === el) return true;
        return false;
      };
      Object.assign(el, {
        getAttribute: (name) => (dataName(name) ? el.dataset[dataName(name)] : find(name)?.value) ?? null,
        setAttribute: (name, value) => (find(name) ? (find(name).value = value) : el.attributes.push({ name, value })),
        removeAttribute: (name) => (el.attributes = el.attributes.filter((a) => a.name !== name)),
        closest: (selectors) => {
          for (let up = el; up; up = up.parent) if (fits(up, selectors)) return up;
          return null;
        },
        querySelectorAll: (selectors) => all.filter((other) => within(other) && fits(other, selectors)),
        querySelector: (selectors) => el.querySelectorAll(selectors)[0] || null,
        focus: () => (document.activeElement = el),
      });
      all.push(el);
      if (!closed && !["input", "br", "img"].includes(tag)) open.push(el);
    }
  };
  Object.defineProperties(box, {
    innerHTML: {
      get: () => html,
      set(value) {
        if (isInside(document.activeElement)) document.activeElement = document.body;
        html = value;
        parse();
      },
    },
    childElementCount: { get: () => all.filter((el) => !el.parent).length },
  });
  box.contains = isInside;
  box.querySelectorAll = (selectors) => all.filter((el) => fits(el, selectors));
  box.querySelector = (selectors) => box.querySelectorAll(selectors)[0] || null;
  return box;
}

/**
 * The page with two chats, "a" is open. `answer(method, path, body)` plays the daemon: it returns the
 * body of the answer, or [status, body]. With `desktop` it runs in the window of Mirk, which can show
 * the page of a session; `sent` is what that window was told about it.
 */
function openPage(answer, { desktop = false } = {}) {
  const elements = new Map();
  const element = (id) => {
    if (!elements.has(id)) elements.set(id, fakeElement());
    return elements.get(id);
  };
  const document = Object.assign(fakeElement(), {
    title: "Mirk",
    hidden: false,
    hasFocus: () => window.focused,
    body: fakeElement(),
    documentElement: fakeElement(),
    activeElement: null,
    // Nothing is open over the page.
    querySelector: (selector) => (selector.includes(".is-open") ? null : element(selector)),
    getElementById: element,
    createElement: fakeElement,
  });
  const requests = [];
  const fetch = async (path, options = {}) => {
    const body = options.body ? JSON.parse(options.body) : undefined;
    requests.push({ path, body });
    const list = path.startsWith("/api/v1/threads?") || path === "/api/v1/threads";
    const reply = (await answer?.(options.method || "GET", path, body)) || (list ? { threads: THREADS } : {});
    const [status, data] = Array.isArray(reply) ? reply : [200, reply];
    return new Response(JSON.stringify(data), { status });
  };
  const stored = new Map();
  const sent = [];
  const listeners = new Map();
  const window = {
    document,
    fetch,
    console,
    performance,
    Response,
    AbortController,
    URL,
    URLSearchParams,
    queueMicrotask,
    location: { protocol: "http:", host: "localhost" },
    localStorage: {
      getItem: (key) => stored.get(key) ?? null,
      setItem: (key, value) => stored.set(key, value),
      removeItem: (key) => stored.delete(key),
    },
    innerWidth: 1200,
    innerHeight: 800,
    narrow: false,
    focused: true,
    matchMedia: () => ({
      get matches() {
        return window.narrow;
      },
      addEventListener() {},
    }),
    addEventListener: (type, listener) => listeners.set(type, [...(listeners.get(type) || []), listener]),
    fire: (type) => (listeners.get(type) || []).forEach((listener) => listener({ type })),
    ...(desktop && {
      __MIRK_REMOTE_PAGES__: true,
      ipc: { postMessage: (message) => sent.push(JSON.parse(message.replace("remote:", ""))) },
    }),
    MutationObserver: class {
      observe() {}
    },
    ResizeObserver: class {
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

test("an old list of a tool never beats what the page saw itself", async () => {
  let checked = "2020-01-01T00:00:00Z";
  const page = openPage((_, path) => {
    if (path !== "/api/v1/agent-sessions") return undefined;
    // Another tool was asked just now.
    const row = { kind: "claude", id: "s", title: "Shop", thread_id: "a", state: "working", checked_at: checked };
    return { sessions: [row], errors: [], checked_at: "2999-01-01T00:00:00Z" };
  });
  const seen = async () => {
    await page.run("loadToolSessions()");
    return page.run("toolSessions.byThread.get('a').state");
  };
  page.run('noteToolState("a", "idle")');
  assert.equal(await seen(), "idle");
  checked = "2999-01-01T00:00:00Z";
  assert.equal(await seen(), "working");
});

test("news about sessions during a request leads to one more request", async () => {
  const page = openPage();
  const first = page.run("loadToolSessions()");
  page.run("loadToolSessions(); loadToolSessions()");
  await first;
  assert.equal(page.requests.filter((r) => r.path === "/api/v1/agent-sessions").length, 2);
});

/** What the Remote tab lists: a chat of a session opened as remote, a cloud chat and a local one. */
const REMOTE_THREADS = [
  { thread_id: "r", title: "From the phone", folder: "demo", source_agent: "claude_code", origin: "local", remote: true, updated_at: "2026-12-20T10:00:00Z" },
  { thread_id: "c", title: "In the cloud", folder: "demo", source_agent: "codex_cloud", origin: "cloud", remote: false, updated_at: "2026-12-21T10:00:00Z" },
  { thread_id: "l", title: "Only here", folder: "demo", source_agent: "claude_code", origin: "local", remote: false, updated_at: "2026-12-22T10:00:00Z" },
];
const remoteSession = (id, more) => ({
  kind: "claude", id, title: `Session ${id}`, cwd: "C:\\work\\other", updated_at_ms: Date.parse("2026-12-22T09:00:00Z"),
  state: "working", open_elsewhere: false, remote: true, deleted: false, thread_id: null, ...more,
});
const provider = (id, name, more) => ({
  provider_id: id, company_name: name, sdk_label: name, auth_detail: "", installed: true, authenticated: true,
  enabled: true, ready: true, models: [], ...more,
});

const LIST = "/api/v1/remote/sessions";
/** A session as Claude's list names it. */
const cloudSession = (id, more) => ({
  id, title: `Listed ${id}`, place: "cloud", state: "idle", online: true, repository: "owner/garden", branch: "main", detail: null,
  last_event_at: "2026-12-22T11:00:00Z", url: `https://claude.ai/code/session_${id}`, thread_id: null, readable: true, ...more,
});
/** The answer of the daemon with these sessions of Claude. */
const listed = (sessions, more) => ({
  tools: [
    { kind: "claude", state: "ok", message: null, checked_at: "2026-12-22T12:00:00Z", sessions, ...more },
    { kind: "codex", state: "ok", message: "No Codex cloud chats are known here.", checked_at: null, sessions: [] },
    { kind: "antigravity", state: "ok", message: "Only in its own app.", checked_at: null, sessions: [] },
  ],
});

/** The page with the chats above; `tree(tab)` is the HTML of the list in that tab. */
function openRemotePage(answer, options) {
  const page = openPage(answer, options);
  page.run(`state.threads = ${JSON.stringify(REMOTE_THREADS)}; state.folders = [{ folder_name: "demo", working_dir: "C:\\\\work\\\\demo" }];
    state.threadsTotal = 3; state.cloudTotal = 1; state.remoteTotal = 2`);
  page.tree = (tab) => {
    page.run(`state.historyTab = "${tab}"; renderFolderTree()`);
    return page.element("folder-tree-container").innerHTML;
  };
  page.sessions = (list) => page.run(`toolSessions.list = ${JSON.stringify(list)}; matchToolSessions()`);
  return page;
}

/** The same with a list that can be clicked. */
function openLivePage(answer, options) {
  const page = openRemotePage(answer, options);
  const list = withContents(page.element("folder-tree-container"), page.document);
  const { querySelectorAll } = page.document;
  page.document.querySelectorAll = (selector) =>
    selector.startsWith("#folder-tree-container ")
      ? list.querySelectorAll(selector.slice("#folder-tree-container ".length))
      : querySelectorAll(selector);
  page.run("bindEvents()");
  page.list = list;
  page.click = (selector) => list.fire("click", list.querySelector(selector));
  return page;
}
const rowOf = (html, id) => html.split(/(?=<div class="thread-row)/).find((part) => part.includes(`data-thread-id="${id}"`));

test("a chat opened as remote is in both tabs, a cloud chat only in Remote", () => {
  const page = openRemotePage();
  const local = page.tree("local");
  const remote = page.tree("remote");
  assert.ok(rowOf(local, "r"));
  assert.doesNotMatch(rowOf(local, "r"), /thread-sub/);
  assert.match(rowOf(remote, "r"), /class="thread-sub">This computer · demo</);
  assert.match(rowOf(remote, "c"), /class="thread-sub">Cloud · demo</);
  assert.equal(rowOf(local, "c"), undefined);
  assert.equal(rowOf(remote, "l"), undefined);
  assert.ok(remote.indexOf('data-thread-id="c"') < remote.indexOf('data-thread-id="r"'), "the newest first");
  assert.match(local, /data-folder-group="demo"/);
  assert.doesNotMatch(remote, /data-folder-group/);
  assert.deepEqual({ ...page.run("historyTabCounts()") }, { local: 2, remote: 2 });
});

test("a remote session without a chat is a row that opens the session", () => {
  const page = openRemotePage();
  page.sessions([
    remoteSession("s1"),
    remoteSession("gone", { deleted: true }),
    remoteSession("plain", { remote: false }),
    remoteSession("s2", { cwd: "C:/work/demo/" }),
    remoteSession("s3", { thread_id: "l" }),
  ]);
  const remote = page.tree("remote");
  assert.match(remote, /data-run-id="s1" data-run-kind="claude"[^]*?thread-sub">This computer · other</);
  assert.doesNotMatch(remote, /gone|plain/);
  assert.match(remote, /data-run-id="s2"[^]*?thread-sub">This computer · demo</, "the project with its folder");
  assert.ok(rowOf(remote, "l"), "a chat whose session is remote right now");
  assert.doesNotMatch(remote, /data-del-thread="undefined"/);
  assert.equal(page.run("historyTabCounts().remote"), 5);
  assert.doesNotMatch(page.tree("local"), /data-run-id|data-folder-group="other"/);
});

test("opening such a session makes its chat and shows it", async () => {
  const page = openRemotePage((_, path) => {
    if (path === "/api/v1/agent-sessions/open") return { thread_id: "r" };
    if (path === "/api/v1/threads/r") return chat("r", "IDLE");
  });
  page.sessions([remoteSession("s1")]);
  const row = Object.assign(fakeElement(), { dataset: { runKind: "claude", runId: "s1" } });
  await page.run("openToolSession").call(null, row);
  const opened = page.requests.find(({ path }) => path === "/api/v1/agent-sessions/open");
  assert.deepEqual(opened.body, { kind: "claude", id: "s1" });
  assert.equal(page.run("state.activeThreadId"), "r");
});

test("in Local the state is no part of the list, so it never draws the rows again", () => {
  const page = openRemotePage();
  page.sessions([remoteSession("s1", { thread_id: "l" })]);
  const before = page.tree("local");
  page.sessions([remoteSession("s1", { thread_id: "l", state: "needs_approval" })]);
  assert.equal(page.tree("local"), before);
  assert.equal(page.run("sessionState(toolSessions.list[0])"), "needs");
});

test("search works in Remote and asks the daemon only for remote chats", async () => {
  const page = openRemotePage((_, path) => path.includes("q=phone") && { threads: [] });
  let search;
  page.window.setTimeout = (callback) => ((search = callback), 1);
  page.run('state.historyTab = "remote"; state.threadsTotal = 900; state.searchQuery = "phone"; searchThreadsOnServer()');
  await search();
  assert.ok(page.requests.some(({ path }) => path === "/api/v1/threads?limit=200&q=phone&origin=remote"));
  const found = page.tree("remote");
  assert.ok(rowOf(found, "r"));
  assert.equal(rowOf(found, "c"), undefined);
  assert.equal(page.element("remote-panel").hidden, true);
});

test("the list asks for remote chats on their own and goes on after the first page", async () => {
  const next = { updated_at: "2026-12-01T00:00:00Z", thread_id: "r" };
  const page = openRemotePage((_, path) => {
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.includes("before=")) return { threads: [{ ...REMOTE_THREADS[0], thread_id: "old" }] };
    if (path.includes("origin=remote")) return { threads: [REMOTE_THREADS[0]], has_more: true, next_cursor: next };
    if (path.startsWith("/api/v1/threads?")) return { threads: [REMOTE_THREADS[2]], total: 300, cloud_total: 4, remote_total: 201 };
  });
  page.run('state.historyTab = "remote"');
  await page.run("loadFoldersAndThreads(false)");
  assert.deepEqual({ ...page.run("historyTabCounts()") }, { local: 296, remote: 201 });
  assert.match(page.tree("remote"), /Show older chats · 1 of 201/);
  page.requests.length = 0;
  await page.run("loadMoreThreads()");
  assert.match(page.requests[0].path, /before_id=r&origin=remote$/);
  assert.ok(rowOf(page.tree("remote"), "old"));
  assert.equal(page.run("nextPageCursor()"), null);
});

test("a session that became remote without a new message brings the list up to date", async () => {
  let total = 2;
  const page = openRemotePage((method, path) => {
    if (method === "POST" && path.endsWith("/scan")) return { remote_total: total, scan: { sources: [] } };
    if (path.startsWith("/api/v1/threads?")) return { threads: REMOTE_THREADS, total: 3, cloud_total: 1, remote_total: total };
  });
  const loads = async () => {
    page.requests.length = 0;
    await page.run("performExternalHistorySync({ quiet: true })");
    return page.requests.filter(({ path }) => path.startsWith("/api/v1/threads?")).length;
  };
  assert.equal(await loads(), 0);
  total = 3;
  assert.equal(await loads(), 2);
  assert.equal(await loads(), 0);
});

test("an empty list says what is still going on", async () => {
  const page = openRemotePage((method, path) => {
    if (method === "POST" && path.endsWith("/scan")) return { remote_total: 0, scan: { sources: [] } };
    if (path.startsWith("/api/v1/threads?")) return { threads: [], total: 0, cloud_total: 0, remote_total: 0 };
    if (path === LIST) return listed([]);
  });
  page.run("state.threads = []; state.folders = []; toolSessions.list = []");
  assert.equal(page.tree("remote").match(/remote-skeleton-row/g).length, 4);
  assert.equal(page.tree("remote").match(/Loading remote sessions/g).length, 1);
  assert.match(page.tree("local"), /Looking for your chats/);
  await page.run("performExternalHistorySync({ quiet: true })");
  assert.match(page.element("folder-tree-container").innerHTML, /No chats yet/);
  await page.run("loadRemoteSessions()");
  assert.equal(page.tree("remote"), "");
  assert.match(page.element("remote-setup").innerHTML, /Claude has no remote sessions\./);
});

test("the tools are asked about their sessions in both tabs", async () => {
  const page = openRemotePage((_, path) => path === "/api/v1/agent-sessions" && { sessions: [remoteSession("s1")] });
  page.run('state.historyTab = "remote"');
  await page.run("loadToolSessions()");
  assert.match(page.element("folder-tree-container").innerHTML, /data-run-id="s1"/);
  assert.equal(page.element("running-now").innerHTML, "", "never twice");
});

test("Remote holds no sign-in, only a way to the tools that need one", () => {
  const page = openRemotePage();
  const setup = () => {
    page.run("renderRemotePanel()");
    return page.element("remote-setup").innerHTML.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim();
  };
  assert.equal(setup(), "", "nothing is claimed before the tools are known");
  page.run(`state.providers = ${JSON.stringify([
    provider("claude_code", "Claude"),
    provider("open_ai_codex", "OpenAI", { enabled: false, ready: false }),
    provider("antigravity", "Antigravity", { installed: false, authenticated: false, ready: false }),
    provider("google_gemini", "Gemini", { authenticated: false, ready: false }),
  ])}`);
  page.requests.length = 0;
  assert.equal(setup(), "Codex is switched off Set up in Providers Antigravity is not connected Set up in Providers");
  assert.equal(page.requests.length, 0);
  const html = page.tree("remote") + page.element("remote-setup").innerHTML;
  assert.doesNotMatch(html, /remote-card|data-sdk-connect|<a |link or ID/i);
  assert.equal(page.element("remote-new").hidden, true);
  page.run("codexCloud = { available: true }; renderRemotePanel()");
  assert.equal(page.element("remote-new").hidden, false);
});

test("a tool in Remote leads to its card in Providers", async () => {
  const page = openRemotePage();
  const setup = withContents(page.element("remote-setup"), page.document);
  page.run(`state.providers = ${JSON.stringify([provider("open_ai_codex", "OpenAI", { authenticated: false, ready: false })])}`);
  const card = page.document.querySelector('#companies-toggle-list [data-pid="open_ai_codex"]');
  const seen = [];
  card.scrollIntoView = () => seen.push("scroll");
  card.focus = () => seen.push("focus");
  page.element('[data-mtab="companies"]').classList.add("is-active");
  page.document.querySelector = ((find) => (selector) =>
    selector.includes("#brain-modal") ? null : find(selector))(page.document.querySelector);
  page.run("initRemotePanel()");
  await setup.fire("click", setup.querySelector(".remote-setup-go"));
  assert.deepEqual(seen, ["scroll", "focus"]);
  assert.ok(page.element("brain-modal-backdrop").classList.contains("is-open"));
  assert.match(page.element("companies-toggle-list").innerHTML, /data-pid="open_ai_codex" role="group" aria-label="OpenAI \(Codex\)" tabindex="-1"/);
  assert.match(page.element("companies-toggle-list").innerHTML, /<strong[^>]*>OpenAI \(Codex\)<\/strong>/);
});

test("the cards in Providers say what Remote lists", () => {
  const page = openRemotePage();
  page.sessions([remoteSession("s1")]);
  const info = (p) => page.run(`remoteInfoHtml(${JSON.stringify(p)})`);
  const claude = info(provider("claude_code", "Claude"));
  assert.match(claude, /Remote sessions<\/strong> <span class="history-tab-count">2</);
  assert.match(claude, /in the cloud, and opened with Remote Control on any of your computers\./);
  const codex = provider("open_ai_codex", "OpenAI");
  assert.match(info(codex), /count">1<[^]*Add cloud chat by link or ID/);
  assert.doesNotMatch(info({ ...codex, ready: false }), /Add cloud chat/);
  page.run('codexCloud = { available: false, reason: "Not with an <API key>." }');
  assert.match(info(codex), /Not with an &lt;API key&gt;\./);
  assert.doesNotMatch(info(codex), /Add cloud chat/);
  assert.match(info(provider("antigravity", "Antigravity")), /count">0<[^]*Chats used through Remote Control/);
  assert.equal(info(provider("ollama_local", "Ollama")), "");
});

test("a Codex cloud chat is added on the card and then shown in Remote", async () => {
  let refuse = true;
  const page = openRemotePage((method, path, body) => {
    if (path !== "/api/v1/remote/codex/threads") return path === "/api/v1/threads/c" && chat("c", "IDLE");
    assert.deepEqual(body, { session_id: "chatgpt.com/codex/x" });
    return refuse ? [400, { error: "No such chat" }] : { thread_id: "c" };
  });
  page.run('state.historyTab = "local"; cloudAdd.open = true');
  await page.run('submitCloudAdd("chatgpt.com/codex/x")');
  assert.match(page.run("cloudAddHtml()"), /role="alert">No such chat</);
  assert.equal(page.run("state.historyTab"), "local");
  refuse = false;
  await page.run('submitCloudAdd("chatgpt.com/codex/x")');
  assert.equal(page.run("state.historyTab"), "remote");
  assert.equal(page.run("state.activeThreadId"), "c");
  assert.doesNotMatch(page.run("cloudAddHtml()"), /<form/);
});

test("a click on a session in Remote opens it, and the focus goes along to its chat", async () => {
  const opened = { ...REMOTE_THREADS[0], thread_id: "new", external_session_id: "s1" };
  let made = false;
  const page = openLivePage((_, path) => {
    if (path === "/api/v1/agent-sessions/open") return (made = true) && { thread_id: "new" };
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads: made ? [opened, ...REMOTE_THREADS] : REMOTE_THREADS };
  });
  page.sessions([remoteSession("s1")]);
  page.tree("remote");
  page.list.querySelector('[data-run-id="s1"]').focus();
  await page.click('[data-run-id="s1"] .thread-title-text');
  assert.deepEqual(page.requests.find(({ path }) => path.endsWith("/open")).body, { kind: "claude", id: "s1" });
  assert.equal(page.run("state.activeThreadId"), "new");
  assert.equal(page.document.activeElement.dataset.openThread, "new");
});

test("a refresh of the list keeps the focus on the same row", () => {
  const page = openLivePage();
  page.sessions([remoteSession("s1")]);
  page.tree("remote");
  const before = page.list.querySelector('[data-run-id="s1"]');
  before.focus();
  page.sessions([remoteSession("s1"), remoteSession("s2")]);
  page.tree("remote");
  assert.notEqual(page.document.activeElement, before);
  assert.equal(page.document.activeElement.dataset.runId, "s1");
});

test("sessions and chats stand in the group of what their session does", () => {
  const page = openLivePage();
  const groupOf = (selector) => page.list.querySelector(selector).closest("[data-remote-group]").dataset.remoteGroup;
  page.sessions([remoteSession("s1"), remoteSession("s2", { thread_id: "r", state: "idle", open_elsewhere: true })]);
  page.tree("remote");
  assert.equal(groupOf('[data-run-id="s1"]'), "working");
  assert.equal(groupOf('[data-open-thread="r"]'), "idle");
  page.list.querySelector('[data-run-id="s1"]').focus();
  page.sessions([remoteSession("s1", { state: "needs_approval" })]);
  // Only the marks are painted, as after an event: the row moves nevertheless, and the focus with it.
  page.run("paintAttention()");
  assert.equal(groupOf('[data-run-id="s1"]'), "needs_you");
  assert.equal(page.document.activeElement.dataset.runId, "s1");
  page.run(`addApproval("r", ${JSON.stringify(question("q1", "r"))})`);
  assert.equal(groupOf('[data-open-thread="r"]'), "needs_you");
  assert.equal(page.list.querySelector('[data-thread-id="r"]').dataset.state, "needs");
});

test("a deleted chat does not come back as a session", async () => {
  let threads = REMOTE_THREADS;
  const page = openLivePage((method, path) => {
    if (method === "DELETE") threads = threads.filter((t) => t.thread_id !== "r");
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads };
  });
  page.sessions([remoteSession("s1", { thread_id: "r" })]);
  page.tree("remote");
  await page.click('[data-del-thread="r"]');
  assert.ok(page.list.querySelector('[data-thread-id="r"]'), "the first click only asks");
  await page.click('[data-del-thread="r"]');
  assert.ok(page.list.querySelector('[data-thread-id="c"]'));
  assert.doesNotMatch(page.list.innerHTML, /"r"|data-run-id/);
});

test("folding a project chooses it for the next new chat", async () => {
  const page = openLivePage();
  page.run('state.folders.push({ folder_name: "third" }); state.threads.push({ thread_id: "t", title: "T", folder: "third" })');
  page.tree("local");
  await page.click('[data-fold="third"]');
  assert.equal(page.run("state.activeFolder"), "third");
  assert.ok(page.list.querySelector('[data-folder-group="third"]').classList.contains("is-collapsed"));
});

test("a session that a scan imported is listed once", async () => {
  const imported = { ...REMOTE_THREADS[0], thread_id: "imp", external_session_id: "s1" };
  let threads = REMOTE_THREADS;
  const page = openLivePage((method, path) => {
    if (method === "POST" && path.endsWith("/scan")) {
      threads = [imported, ...REMOTE_THREADS];
      return { imported_count: 1, remote_total: 3, scan: { sources: [] } };
    }
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads, total: threads.length, cloud_total: 1, remote_total: threads.length - 1 };
    // Asked before the scan, so it does not know the chat.
    if (path === "/api/v1/agent-sessions") return { sessions: [remoteSession("s1")] };
  });
  page.sessions([remoteSession("s1")]);
  page.tree("remote");
  const listed = () => [
    page.list.querySelectorAll('[data-run-id="s1"]').length,
    page.list.querySelectorAll('[data-open-thread="imp"]').length,
    page.run("historyTabCounts().remote"),
  ];
  assert.deepEqual(listed(), [1, 0, 3]);
  await page.run("performExternalHistorySync({ quiet: true })");
  assert.deepEqual(listed(), [0, 1, 3]);
  await page.run("loadToolSessions()");
  assert.deepEqual(listed(), [0, 1, 3], "also after an older answer about the sessions");
  assert.equal(page.list.querySelector('[data-thread-id="imp"]').dataset.state, "working");
});

test("a chat stays in Remote when its session ends", async () => {
  let sessions = [remoteSession("s1", { thread_id: "l" })];
  const page = openLivePage((_, path) => path === "/api/v1/agent-sessions" && { sessions });
  page.tree("remote");
  assert.equal(page.list.querySelector('[data-thread-id="l"]'), null);
  await page.run("loadToolSessions()");
  assert.ok(page.list.querySelector('[data-thread-id="l"]'));
  sessions = [];
  await page.run("loadToolSessions()");
  assert.ok(page.list.querySelector('[data-thread-id="l"]'));
});

test("both tabs show the newest chat first, whatever was loaded first", () => {
  const page = openLivePage();
  const local = (id, month) => ({ ...REMOTE_THREADS[0], thread_id: id, updated_at: `2026-${month}-01T00:00:00Z` });
  page.run(`state.threads = ${JSON.stringify([local("dec", "12"), local("jan", "01")])};
    mergeThreads(${JSON.stringify([local("nov", "11")])})`);
  for (const tab of ["local", "remote"]) {
    page.tree(tab);
    const order = [...page.list.querySelectorAll("[data-open-thread]")].map((row) => row.dataset.openThread);
    assert.deepEqual(order, ["dec", "nov", "jan"], tab);
  }
});

test("a remote chat that began in Mirk belongs to the tool it runs in", () => {
  const page = openRemotePage();
  const mirk = (id, more) => ({ ...REMOTE_THREADS[0], thread_id: id, source_agent: "mirk", ...more });
  page.run(`state.threads = ${JSON.stringify([
    mirk("byCommand", { resume_cmd: "claude --resume x" }),
    mirk("codex", { resume_cmd: "codex resume y" }),
    mirk("bySession"),
    mirk("unknown"),
    mirk("gemini", { source_agent: "gemini_cli", resume_cmd: "gemini --resume z" }),
  ])}`);
  page.sessions([remoteSession("s1", { kind: "antigravity", thread_id: "bySession" })]);
  const remote = page.tree("remote");
  const logo = (html, id) => /class="thread-icon" aria-label="([^"]*)"/.exec(rowOf(html, id))[1];
  const logos = ["byCommand", "codex", "bySession", "unknown", "gemini"].map((id) => logo(remote, id));
  assert.deepEqual(logos, ["Claude Code", "Codex", "Antigravity", "Mirk", "Gemini CLI"]);
  assert.equal(logo(page.tree("local"), "byCommand"), "Mirk");
  const count = (id) => /count">(\d+)</.exec(page.run(`remoteInfoHtml({ provider_id: "${id}" })`))[1];
  assert.deepEqual(["claude_code", "open_ai_codex", "antigravity"].map(count), ["1", "1", "1"]);
});

/** The page with the Remote tab open and Claude's list loaded; `sessions` can be changed later. */
async function openListedPage(sessions, answer, options) {
  const list = { sessions, more: {} };
  const page = openLivePage((method, path, body) => {
    const own = answer?.(method, path, body);
    if (own) return own;
    if (path.startsWith(LIST)) return listed(list.sessions, list.more);
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads: REMOTE_THREADS, total: 3, cloud_total: 1, remote_total: 2 };
  }, options);
  page.run('state.historyTab = "remote"');
  page.load = (next = list.sessions, more = {}) => {
    Object.assign(list, { sessions: next, more });
    return page.run("loadRemoteSessions()");
  };
  page.groups = () =>
    Object.fromEntries(
      page.list.querySelectorAll("[data-remote-group]").map((group) => [
        group.dataset.remoteGroup,
        group.querySelectorAll(".thread-select-btn").map((b) => b.dataset.remoteId || b.dataset.openThread || b.dataset.runId),
      ])
    );
  await page.load();
  return page;
}

test("Claude's sessions stand in groups together with the other remote chats, each only once", async () => {
  const page = await openListedPage([
    cloudSession("w", { state: "working", detail: "Running <b>tests</b>" }),
    cloudSession("n", { state: "needs_you", place: "computer", online: false }),
    cloudSession("i"),
    cloudSession("mine", { place: "this_computer", thread_id: "r", repository: null }),
    cloudSession("old", { state: "archived", online: false, place: "computer" }),
  ]);
  assert.deepEqual(page.groups(), { needs_you: ["n"], working: ["w"], idle: ["i", "mine", "c"], archived: [] });
  const sub = (id) => new RegExp(`data-remote-id="${id}"[^]*?thread-sub">([^<]*)<`).exec(page.list.innerHTML)[1];
  assert.equal(sub("w"), "Cloud · garden · Running &lt;b&gt;tests&lt;/b&gt;");
  assert.equal(sub("n"), "Other computer, offline · garden");
  assert.equal(sub("mine"), "This computer");
  assert.equal(page.run("historyTabCounts().remote"), 5, "without the archived one");
  assert.match(page.element("remote-setup").innerHTML, /Only in its own app\./);
  assert.doesNotMatch(page.element("remote-setup").innerHTML, /No Codex cloud chats/, "Codex has one");
  page.sessions([remoteSession("s1")]);
  assert.doesNotMatch(page.tree("remote"), /data-run-id/, "the complete list names this session already");
});

test("the archive is closed, and grows by 50 rows", async () => {
  const old = Array.from({ length: 120 }, (_, i) => cloudSession(`z${i}`, { state: "archived" }));
  const page = await openListedPage([cloudSession("i"), ...old]);
  const archived = () => page.groups().archived.length;
  assert.equal(archived(), 0);
  assert.match(page.list.innerHTML, /aria-expanded="false">Archived <span class="folder-count">120</);
  await page.click("[data-remote-fold]");
  assert.equal(archived(), 50);
  await page.click("[data-remote-more]");
  assert.equal(archived(), 100);
  assert.equal(page.document.activeElement.dataset.remoteId, "z50", "the first new row");
  assert.match(page.list.innerHTML, /Show 20 more/);
  await page.click("[data-remote-more]");
  assert.equal(archived(), 120);
  assert.equal(page.list.querySelector("[data-remote-more]"), null);
  await page.click("[data-remote-fold]");
  assert.equal(archived(), 0);
});

test("a search looks at every session, also in the archive", async () => {
  const page = await openListedPage([
    cloudSession("a1", { state: "archived", title: "Water the roses" }),
    cloudSession("b1", { repository: "owner/roses" }),
    cloudSession("c1"),
  ]);
  page.run('state.searchQuery = " ROSES "; renderFolderTree()');
  assert.deepEqual(page.groups(), { idle: ["b1"], archived: ["a1"] });
  page.run('state.searchQuery = "<none>"; renderFolderTree()');
  assert.match(page.list.innerHTML, /No session matches “&lt;none&gt;”/);
});

test("the focus follows a session into another group, also into the closed archive", async () => {
  const page = await openListedPage([cloudSession("x")]);
  page.list.querySelector('[data-remote-id="x"]').focus();
  await page.load([cloudSession("x", { state: "working" })]);
  assert.deepEqual(page.groups().working, ["x"]);
  assert.equal(page.document.activeElement.dataset.remoteId, "x");
  await page.load([cloudSession("x", { state: "archived" })]);
  assert.equal(page.document.activeElement.dataset.remoteFold, "archived");
});

test("a session without a chat gets one on the click, only once, and only an older list is corrected", async () => {
  let during;
  let olderList = null;
  const page = await openListedPage([cloudSession("x")], (method, path, body) => {
    if (path === LIST) return olderList?.promise;
    if (path === "/api/v1/remote/claude/open") {
      assert.deepEqual(body, { id: "x" });
      const row = page.list.querySelector('[data-remote-id="x"]');
      during = [row.getAttribute("aria-busy"), /thread-sub">Opening…</.test(page.list.innerHTML)];
      page.run('openRemoteSession("x")');
      return { thread_id: "new" };
    }
    if (path === "/api/v1/threads/new") return { ...chat("new", "IDLE"), thread: { ...chat("new").thread, source_agent: "claude_remote" } };
  });
  const opened = () => page.requests.filter(({ path }) => path.endsWith("/open")).length;
  olderList = Promise.withResolvers();
  const asked = page.load();
  await page.click('[data-remote-id="x"] .thread-title-text');
  assert.deepEqual(during, ["true", true]);
  assert.equal(opened(), 1);
  assert.equal(page.run("state.activeThreadId"), "new");
  assert.equal(page.list.querySelector('[data-remote-id="x"]').getAttribute("aria-busy"), null);
  olderList.resolve(listed([cloudSession("x")]));
  await asked;
  await page.click('[data-remote-id="x"]');
  assert.equal(opened(), 1);
  assert.equal(page.requests.some(({ path }) => path.endsWith("/new/refresh")), false, "its messages have just come");
  // The copy was removed in another window: the newer list is right.
  olderList = null;
  await page.load();
  await page.click('[data-remote-id="x"]');
  assert.equal(opened(), 2);
});

test("whoever opens another chat meanwhile stays there", async () => {
  const page = await openListedPage([cloudSession("x")], (_, path) => {
    if (path === "/api/v1/threads/b") return chat("b", "IDLE");
    if (path !== "/api/v1/remote/claude/open") return;
    return page.run('openThread("b")').then(() => ({ thread_id: "new" }));
  });
  await page.click('[data-remote-id="x"]');
  assert.equal(page.run("state.activeThreadId"), "b");
  assert.equal(page.run("allRemoteSessions()[0].thread_id"), "new");
});

test("only the copy of a session can be removed, and the session stays", async () => {
  const copy = { ...REMOTE_THREADS[0], thread_id: "copy", source_agent: "claude_remote", origin: "cloud" };
  let threads = [copy, ...REMOTE_THREADS];
  const page = await openListedPage(
    [cloudSession("x", { thread_id: "copy" }), cloudSession("mine", { place: "this_computer", thread_id: "r" })],
    (method, path) => {
      if (method === "DELETE") return (threads = threads.slice(1)) && {};
      if (path.startsWith("/api/v1/threads?")) return { threads };
    }
  );
  await page.run("loadFoldersAndThreads(false)");
  assert.equal(page.list.querySelector('[data-del-thread="r"]'), null);
  assert.equal(page.list.querySelector('[data-del-thread="copy"]').dataset.verb, "Remove");
  await page.click('[data-del-thread="copy"]');
  await page.click('[data-del-thread="copy"]');
  assert.ok(page.list.querySelector('[data-remote-id="x"]'));
  assert.equal(page.run('allRemoteSessions().find((s) => s.id === "x").thread_id'), null);
  assert.equal(page.list.querySelector('[data-del-thread="copy"]'), null);
});

test("an error keeps the rows, says why and can be tried again", async () => {
  const page = await openListedPage([cloudSession("x")]);
  await page.load(undefined, { state: "error", message: "Claude did not <answer>." });
  assert.match(page.list.innerHTML, /Claude did not &lt;answer&gt;\.[^]*>Try again</);
  assert.ok(page.groups().idle.includes("x"));
  page.list.querySelector("[data-remote-retry]").focus();
  await page.click("[data-remote-retry]");
  assert.equal(page.requests.at(-1).path, `${LIST}?refresh=1`);
  assert.equal(page.list.querySelector("[data-remote-retry]").getAttribute("aria-disabled"), "true");
  assert.ok("remoteRetry" in page.document.activeElement.dataset);
  await new Promise((done) => setTimeout(done, 20));
  await page.load();
  assert.equal(page.document.activeElement.dataset.remoteId, "x", "the button is gone: the first row has the focus");
  const tab = page.element("history-tab-remote");
  tab.focus = () => (page.document.activeElement = tab);
  page.run("state.threads = []");
  await page.load([]);
  assert.equal(page.document.activeElement, tab, "nothing is left in the list");
});

test("no answer of the service is an error too, not an endless wait", async () => {
  const page = openLivePage((_, path) => path.startsWith(LIST) && [404, { error: "x" }]);
  page.run('state.historyTab = "remote"; renderFolderTree()');
  assert.match(page.list.innerHTML, /remote-skeleton/);
  await page.run("loadRemoteSessions()");
  assert.match(page.list.innerHTML, /Could not load the remote sessions\.[^]*Try again/);
  assert.doesNotMatch(page.list.innerHTML, /remote-skeleton/);
  assert.ok(page.list.querySelector('[data-open-thread="c"]'), "the chats Mirk knows are there");
});

test("a tool that is not set up leads to Providers, with the reason of its list", async () => {
  const page = await openListedPage([], undefined);
  page.run(`state.providers = ${JSON.stringify([provider("claude_code", "Claude")])}`);
  await page.load([], { state: "setup", message: "Sign in to <Claude> first." });
  assert.match(page.element("remote-setup").innerHTML, /data-setup-provider="claude_code"[^]*Sign in to &lt;Claude&gt; first\.[^]*Set up in Providers/);
});

test("the sessions of a tool leave with its sign-in, in both tabs, and come back with it", async () => {
  const page = await openListedPage([cloudSession("x")]);
  const tools = (ready) =>
    page.run(`applyProvidersPayload(${JSON.stringify({
      providers: [
        provider("claude_code", "Claude", { ready, authenticated: ready }),
        provider("open_ai_codex", "OpenAI"),
        provider("antigravity", "Antigravity"),
      ],
    })})`);
  const settled = () => new Promise((done) => setTimeout(done, 20));
  const asked = () => page.requests.filter(({ path }) => path.startsWith(LIST)).length;
  tools(true);
  await settled();
  const before = asked();
  tools(true);
  await settled();
  assert.equal(asked(), before, "no news, no question");
  page.run('state.historyTab = "local"');
  // The daemon knows of the sign-out, the page still has the list from before.
  await page.load([], { state: "setup", message: "Sign in to Claude first." });
  page.run(`remoteList.tools = ${JSON.stringify(listed([cloudSession("x")]).tools)}`);
  tools(false);
  await settled();
  assert.equal(asked(), before + 2);
  assert.equal(page.run("allRemoteSessions().length"), 0);
  tools(true);
  await settled();
  assert.equal(asked(), before + 3);
});

test("one drawing makes the rows of Remote only once", async () => {
  const page = await openListedPage([cloudSession("x"), cloudSession("y", { thread_id: "r" })]);
  page.run(`state.providers = ${JSON.stringify([provider("claude_code", "Claude"), provider("open_ai_codex", "OpenAI")])};
    isBrainTabOpen = (tab) => tab === "companies";
    made = 0; makeRows = remoteRows; remoteRows = () => (made++, makeRows())`);
  page.list.querySelector('[data-remote-id="x"]').focus();
  page.run("remoteList.tools[0].sessions[0].detail = 'New'; showRemoteSessions()");
  assert.match(page.list.innerHTML, /New/);
  assert.equal(page.document.activeElement.dataset.remoteId, "x");
  assert.equal(page.run("made"), 1);
});

test("news about the list during a request leads to one more request", async () => {
  const page = await openListedPage([]);
  page.requests.length = 0;
  const first = page.run("loadRemoteSessions(1)");
  page.run("loadRemoteSessions(); loadRemoteSessions(); loadRemoteSessions(60000)");
  await first;
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(page.requests.filter(({ path }) => path === LIST).length, 2);
  page.document.hidden = true;
  await page.run("loadRemoteSessions()");
  assert.equal(page.requests.filter(({ path }) => path === LIST).length, 2, "nobody looks");
});

/** The open chat is the copy of a session. */
const showCopy = (page, messages = [], id = "copy") =>
  page.run(`applyThreadPayload(${JSON.stringify({
    ...chat(id, "IDLE"),
    messages,
    thread: { ...chat(id).thread, title: "Weekly <report>", source_agent: "claude_remote" },
  })})`);

test("a session on another computer shows a card instead of an empty chat", async () => {
  const session = (more) => cloudSession("x", { place: "computer", state: "working", detail: "Reads <files>", thread_id: "copy", ...more });
  const page = await openListedPage([session()]);
  const column = withContents(page.element("chat-messages-column"), page.document);
  showCopy(page);
  assert.match(column.innerHTML, /Weekly &lt;report&gt;[^]*Working[^]*Reads &lt;files&gt;[^]*runs on another computer[^]*>Connect this computer</);
  assert.match(column.innerHTML, /href="https:\/\/claude\.ai\/code\/session_x" target="_blank" rel="noopener noreferrer">Open on claude\.ai</);
  const input = page.element("composer-input");
  assert.equal(input.placeholder, "Message Claude on the other computer…");
  assert.equal(page.document.querySelector(".composer-box").hidden, false);
  await page.load([session({ url: "javascript:alert(1)" })]);
  assert.doesNotMatch(page.run("remoteCardHtml()"), /<a /, "no link to anywhere else");
  await page.load([session({ state: "archived" })]);
  assert.equal(page.document.querySelector(".composer-box").hidden, true);
  assert.match(page.element("readonly-banner").innerHTML, /This session is archived/);
  assert.equal(page.document.body.classList.has("is-session-page"), false, "a browser has only the card");
});

const elsewhere = (id, more) => cloudSession(id, { place: "computer", thread_id: `copy-${id}`, ...more });

/** The window of Mirk with these sessions. `open` shows the chat of one, `tell` is news of its page. */
async function openDesktopPage(sessions, answer) {
  const page = await openListedPage(sessions, answer, { desktop: true });
  // The timer that avoids flashing is called at once.
  page.window.setTimeout = (callback, ms) => (ms === 90 ? void callback() : 0);
  page.run("initSessionPage()");
  assert.deepEqual(page.sent.splice(0), [{ action: "hide" }], "a page from before Mirk's own page was loaded again");
  page.choose = (id) => showCopy(page, [], `copy-${id}`);
  /** Opens the chat and asks for Claude's page in it. */
  page.open = (id) => {
    page.choose(id);
    page.run("showClaudePage()");
  };
  page.tell = (session, more) =>
    page.window.__mirkRemote({
      session, open: true, visible: true, loading: false, host: "claude.ai", onSession: true, signIn: false, error: null, ...more,
    });
  /** What the window was told since the last call. */
  page.news = () => page.sent.splice(0);
  page.actions = () => page.news().map((m) => m.action);
  page.text = (part) => page.element(`session-page-${part}`).textContent;
  page.note = () => page.element("session-page-note").innerHTML;
  page.press = (act, place = "session-page") =>
    page.element(place).fire("click", { closest: () => ({ dataset: { sessionAct: act } }) });
  page.isShown = () => page.element("session-page").hidden === false;
  return page;
}

test("everything the page of a session needs is in index.html", () => {
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const ids = new Set(fs.readFileSync(SCRIPT, "utf8").match(/(?<=")session-page[\w-]*(?=")/g));
  assert.ok(ids.size >= 8);
  ids.forEach((id) => assert.ok(html.includes(`id="${id}"`), id));
  assert.match(html, /<section id="session-page"[^>]* hidden>/);
  assert.match(html, /<div id="session-page-bar"[^>]* hidden>/);
  const tools = html.match(/<span id="session-page-tools"[^>]* hidden>[^]*?<\/span>/)[0];
  assert.match(tools, /data-session-act="reload" title="Reload" aria-label="Reload"/);
  assert.match(tools, /data-session-act="browser" title="Open in your browser" aria-label="Open in your browser"/);
});

test("Claude's page of a session on another computer takes the place of the chat only when asked for", async () => {
  const page = await openDesktopPage([cloudSession("A1", { place: "computer", state: "working" })], (_, path) => {
    if (path === "/api/v1/remote/claude/open") return { thread_id: "copy" };
    if (path === "/api/v1/threads/copy")
      return { ...chat("copy", "IDLE"), thread: { ...chat("copy").thread, title: "Listed A1", source_agent: "claude_remote" } };
  });
  const column = withContents(page.element("chat-messages-column"), page.document);
  page.run("initConnect()");
  await page.click('[data-remote-id="A1"]');
  assert.deepEqual(page.news(), [], "never by itself");
  assert.notEqual(page.isShown(), true);
  assert.notEqual(page.document.querySelector(".composer-zone").inert, true);
  assert.match(column.innerHTML, /data-take-over="A1">Connect this computer</);
  await column.fire("click", column.querySelector("[data-claude-page]"));
  const [message, ...more] = page.news();
  assert.deepEqual(more, []);
  assert.deepEqual(Object.keys(message).sort(), ["action", "area", "dark", "keyboard", "session"]);
  assert.deepEqual([message.action, message.session, message.dark, message.keyboard], ["open", "A1", true, true]);
  assert.deepEqual(
    Object.keys(message.area).sort(),
    ["height", "scale", "viewportHeight", "viewportWidth", "width", "x", "y"]
  );
  assert.ok(page.isShown());
  assert.equal(page.element("chat-scroller").inert, true);
  assert.equal(page.document.querySelector(".composer-zone").inert, true);
  assert.equal(page.element("crumb-thread-text").textContent, "Listed A1");
  assert.match(page.note(), /Opening the session…/);
  assert.equal(page.text("state"), "Working");
  page.tell("A1");
  assert.doesNotMatch(page.note(), /Opening/);
  assert.deepEqual([page.text("hint"), page.text("host")], ["", ""]);
  assert.deepEqual(page.actions(), []);
});

test("the bar says what the session does, as the list knows it", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  const word = async (more) => {
    await page.load([elsewhere("A", more)]);
    return [page.text("state"), page.element("session-page-state").dataset.state];
  };
  assert.deepEqual(await word({ state: "needs_you" }), ["Needs you", "needs"]);
  assert.deepEqual(await word({ state: "working" }), ["Working", "working"]);
  assert.deepEqual(await word({ state: "idle" }), ["Idle", ""]);
  assert.deepEqual(await word({ state: "idle", online: false }), ["Offline", "offline"]);
  assert.deepEqual(await word({ state: "archived", online: false }), ["Archived", ""]);
  const bar = page.element("session-page-bar");
  const tools = page.element("session-page-tools");
  assert.deepEqual([bar.hidden, tools.hidden], [true, false], "as in a chat on this computer");
  await word({ state: "idle", online: false });
  assert.equal(bar.hidden, false, "nobody answers now");
  await word({ state: "idle" });
  page.tell("A", { signIn: true, onSession: false });
  assert.equal(bar.hidden, false);
  page.tell("A", { host: "accounts.example.com", signIn: true, onSession: false });
  assert.equal(page.text("host"), "accounts.example.com");
  page.tell("A");
  assert.equal(bar.hidden, true);
  assert.ok(page.isShown());
  assert.deepEqual(page.actions(), ["open"], "news of the list is no news for the window");
});

test("only a session on another computer is shown as a page", async () => {
  const page = await openDesktopPage([elsewhere("A", { place: "cloud" }), elsewhere("B", { place: "this_computer" })]);
  page.open("A");
  page.open("B");
  page.open("unknown");
  page.show("a");
  assert.deepEqual(page.actions(), []);
  assert.notEqual(page.isShown(), true);
  assert.notEqual(page.element("chat-scroller").inert, true);
});

test("the next session takes the place at once, and late news of the one before changes nothing", async () => {
  const page = await openDesktopPage([elsewhere("A"), elsewhere("B")]);
  page.open("A");
  page.tell("A");
  page.news();
  page.open("B");
  assert.deepEqual(page.news().map((m) => [m.action, m.session]), [["hide", undefined], ["open", "B"]]);
  assert.match(page.note(), /Opening the session…/);
  page.tell("A", { error: "network" });
  assert.match(page.note(), /Opening the session…/);
  assert.deepEqual(page.actions(), []);
});

test("leaving the chat uncovers it and keeps the page, coming back asks for the same one", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.tell("A");
  page.news();
  page.show("a");
  assert.deepEqual(page.actions(), ["hide"]);
  assert.equal(page.isShown(), false);
  assert.equal(page.element("chat-scroller").inert, false);
  assert.equal(page.document.querySelector(".composer-zone").inert, false);
  page.tell("A", { visible: false });
  page.window.fire("focus");
  assert.deepEqual(page.actions(), [], "it stays away");
  page.open("A");
  assert.deepEqual(page.news().map((m) => [m.action, m.session]), [["open", "A"]]);
  assert.doesNotMatch(page.note(), /Opening/, "it is still there");
  page.run('applyThreadPayload._fp = ""; state.activeThreadId = null; state.activeThread = null; updateSessionPage()');
  assert.deepEqual(page.actions(), ["hide"], "the copy was deleted");
});

test("menus, dialogs, the stage and the narrow sidebar cover the page", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.tell("A");
  page.news();
  const covers = (on, off) => {
    on();
    page.run("syncSessionPage()");
    const covered = page.actions();
    off();
    page.run("syncSessionPage()");
    return [...covered, ...page.actions()];
  };
  const box = (left, top) => ({ x: left, y: top, left, top, width: 100, height: 100, right: left + 100, bottom: top + 100 });
  const root = page.element("ide-root").classList;
  assert.deepEqual(covers(() => page.run("state.stageTakeover = true"), () => page.run("state.stageTakeover = false")), ["hide", "show"]);
  assert.deepEqual(covers(() => root.add("nav-open"), () => root.remove("nav-open")), ["hide", "show"]);
  const { querySelector } = page.document;
  const dialog = (selector) => (selector === ".modal-backdrop.is-open" ? fakeElement() : querySelector(selector));
  assert.deepEqual(
    covers(() => (page.document.querySelector = dialog), () => (page.document.querySelector = querySelector)),
    ["hide", "show"]
  );
  page.element("session-page-area").getBoundingClientRect = () => box(300, 100);
  page.run("syncSessionPage()");
  assert.deepEqual(page.news().map((m) => [m.action, m.area.x, m.area.y]), [["bounds", 300, 100]]);
  const { querySelectorAll } = page.document;
  const lies = (left) => () => {
    page.document.querySelectorAll = (selector) =>
      selector === ".popover-menu.is-open"
        ? [Object.assign(fakeElement(), { getBoundingClientRect: () => box(left, 150) })]
        : querySelectorAll(selector);
  };
  const away = () => (page.document.querySelectorAll = querySelectorAll);
  assert.deepEqual(covers(lies(350), away), ["hide", "show"], "over the page");
  assert.deepEqual(covers(lies(0), away), [], "beside the page");
  assert.deepEqual(covers(() => page.run('showToast("Synced")'), () => {}), [], "a message has its place above the page");
});

test("two lines of a message end above the page, which starts right under the title bar", () => {
  const css = fs.readFileSync(new URL("../public/styles.css", import.meta.url), "utf8");
  const rule = css.match(/body\.is-session-page \.mirk-toast \{([^}]*)\}/)[1];
  const px = (name) => Number(rule.match(new RegExp(`\\b${name}: (\\d+)px`))[1]);
  const titleBar = Number(css.match(/--titlebar-h(?:eight)?: (\d+)px/)?.[1] ?? 38);
  assert.ok(px("top") + 2 + 2 * px("padding") + 2 * px("line-height") <= titleBar);
});

test("a session that is opened under a dialog waits until the dialog is gone", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.run("state.stageTakeover = true");
  page.open("A");
  assert.deepEqual(page.actions(), []);
  page.run("state.stageTakeover = false; syncSessionPage()");
  assert.deepEqual(page.actions(), ["open"]);
});

test("the page gets the keyboard back only while nobody uses Mirk", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  const cover = (on) => {
    page.run(`state.stageTakeover = ${on}; syncSessionPage()`);
    return page.sent.at(-1);
  };
  assert.deepEqual(cover(true), { action: "hide" });
  assert.deepEqual(cover(false), { action: "show", keyboard: true });
  cover(true);
  page.window.fire("keydown");
  assert.deepEqual(cover(false), { action: "show", keyboard: false });
});

test("a page that is still loading never takes the keyboard from someone who uses Mirk", async () => {
  const page = await openDesktopPage([elsewhere("A"), elsewhere("B")], (_, path) => {
    const id = path.match(/^\/api\/v1\/threads\/(copy-[AB])$/)?.[1];
    if (id) return { ...chat(id, "IDLE"), thread: { ...chat(id).thread, source_agent: "claude_remote" } };
  });
  const told = () => page.news().map((m) => (m.action === "open" ? [m.session, m.keyboard] : m.action));
  page.open("A");
  assert.deepEqual(told(), [["A", true]]);
  page.window.fire("keydown");
  assert.deepEqual(told(), ["used"]);
  await page.run('showThread("copy-B")');
  assert.deepEqual(told(), ["hide"]);
  page.run("showClaudePage()");
  assert.deepEqual(told(), [["B", true]]);
  page.tell("B", { visible: false, loading: true });
  page.window.fire("pointerdown");
  assert.deepEqual(told(), ["used"]);
  page.tell("B");
  page.window.fire("keydown");
  assert.deepEqual(told(), [], "a page in sight and Mirk settle that themselves");
  await page.run('showThread("copy-B")');
  assert.deepEqual(told(), [["B", true]], "a click on the open session leads back to it");
  page.tell("B");
});

test("a session chosen right after a menu closed keeps the keyboard", async () => {
  const page = await openDesktopPage([elsewhere("A"), elsewhere("B")], (_, path) => {
    if (path === "/api/v1/threads/copy-B") return { ...chat("copy-B", "IDLE"), thread: { ...chat("copy-B").thread, source_agent: "claude_remote" } };
  });
  page.open("A");
  page.tell("A");
  const waiting = new Map();
  page.window.setTimeout = (callback, ms) => (ms === 90 ? (waiting.set(waiting.size + 1, callback), waiting.size) : 0);
  page.window.clearTimeout = (id) => waiting.delete(id);
  page.run("state.stageTakeover = true; syncSessionPage(); state.stageTakeover = false; syncSessionPage()");
  assert.equal(waiting.size, 1);
  page.news();
  page.window.fire("pointerdown");
  await page.run('showThread("copy-B")');
  page.run("showClaudePage()");
  waiting.forEach((callback) => callback());
  assert.deepEqual(page.news().map((m) => [m.action, m.keyboard]), [["open", true]]);
});

test("a chat of another computer has no message box while its session is looked for", async () => {
  const page = await openDesktopPage([], undefined);
  const box = page.document.querySelector(".composer-zone");
  await page.load([], { state: "loading" });
  page.open("A");
  assert.equal(box.inert, true);
  await page.load([elsewhere("A")]);
  assert.ok(page.isShown());
  await page.load([]);
  assert.equal(box.inert, false);
});

test("a remote chat asks for the list when nobody did before", async () => {
  const page = await openDesktopPage([]);
  page.run("remoteList.tools = null; remoteList.askedAt = 0");
  page.requests.length = 0;
  page.open("A");
  assert.ok(page.requests.some(({ path }) => path.startsWith("/api/v1/remote/sessions")));
});

test("nothing is sent from Mirk while the page is shown", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.requests.length = 0;
  await page.run('sendPrompt({ prompt: "Run everything" })');
  assert.deepEqual(page.requests, []);
});

test("the link past the lists leads to the page while it is shown", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  const link = page.element("skip-link");
  page.open("A");
  assert.equal(link.textContent, "Skip to the session");
  page.news();
  await link.fire("click");
  assert.deepEqual(page.news().map((m) => [m.action, m.keyboard]), [["open", true]]);
  page.show("a");
  assert.equal(link.textContent, "Skip to message input");
});

test("at a sign-in the bar says so, and names a site that is not Claude's", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  const bar = (more) => {
    page.tell("A", more);
    return [/^Sign in to Claude once\. Mirk keeps the sign-in\.$/.test(page.text("hint")), page.text("host")];
  };
  assert.deepEqual(bar({ onSession: false, loading: true }), [false, ""], "not known yet");
  assert.deepEqual(bar({ onSession: false, signIn: true }), [true, ""]);
  assert.deepEqual(bar({ onSession: false, signIn: true, loading: true, host: "accounts.google.com" }), [true, "accounts.google.com"]);
  assert.deepEqual(bar({ onSession: false }), [false, ""]);
  assert.match(page.text("hint"), /^This is another page\./);
  assert.deepEqual(bar({}), [false, ""]);
});

test("an error says what is wrong, and Try again opens the session again", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.news();
  page.tell("A", { visible: false, error: "network" });
  assert.match(page.note(), /The session did not load[^]*data-session-act="again">Try again<[^]*data-session-act="browser">Open in your browser</);
  assert.deepEqual(page.actions(), ["hide"]);
  await page.load();
  assert.match(page.note(), /The session did not load/, "news of the list does not take it away");
  await page.press("browser");
  await page.press("again");
  assert.deepEqual(page.news().map((m) => [m.action, m.session]), [["browser", undefined], ["open", "A"]]);
  assert.match(page.note(), /Opening the session…/);
  page.tell("A", { open: false, visible: false, error: "unavailable" });
  assert.match(page.note(), /This page cannot be shown here/);
  page.news();
  await page.press("reload", "session-page-tools");
  assert.deepEqual(page.actions(), ["open"], "there is nothing to load again");
  page.tell("A");
  await page.press("reload", "session-page-tools");
  await page.press("browser", "session-page-tools");
  assert.deepEqual(page.news(), [{ action: "reload" }, { action: "browser" }]);
});

test("a page that was closed in the background comes back with the window", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.tell("A", { open: false, visible: false, host: "", onSession: false });
  assert.match(page.note(), /The page was closed[^]*Open again/);
  page.news();
  await page.load();
  page.window.fire("focus");
  assert.deepEqual(page.actions(), [], "never at once, should a page end by itself");
  page.run("sessionPage.openedAt -= 30 * 60000");
  page.window.fire("focus");
  assert.deepEqual(page.actions(), ["open"]);
  assert.match(page.note(), /Opening the session…/);
});

test("the page follows light and dark, also while it is out of sight", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.run('applyTheme("light")');
  assert.deepEqual(page.news(), [], "there is no page yet");
  page.open("A");
  assert.equal(page.news()[0].dark, false);
  page.run('applyTheme("dark")');
  assert.deepEqual(page.news(), [{ action: "theme", dark: true }]);
  page.show("a");
  page.news();
  page.run('applyTheme("light")');
  assert.deepEqual(page.news(), [{ action: "theme", dark: false }]);
});

test("Mirk does not ask for messages that the page shows itself", async () => {
  const page = await openDesktopPage([elsewhere("A", { state: "working" }), elsewhere("C", { place: "cloud" })]);
  const asked = async (id) => {
    page.open(id);
    await settled();
    page.requests.length = 0;
    page.run("remoteChat.at -= 600000");
    await page.run("refreshRemoteChat()");
    return page.requests.filter(({ path }) => path.endsWith("/refresh")).length;
  };
  assert.equal(await asked("A"), 0);
  assert.ok((await asked("C")) > 0, "a cloud session is still looked at");
});

test("a service that reads the list anew does not take the page away", async () => {
  const page = await openDesktopPage([elsewhere("A")]);
  page.open("A");
  page.news();
  await page.load([], { state: "loading" });
  assert.ok(page.isShown());
  await page.load([elsewhere("A")]);
  assert.deepEqual(page.actions(), []);
  await page.load([], { state: "setup" });
  await page.load([], { state: "error" });
  assert.ok(page.isShown(), "the page has a sign-in of its own");
  assert.deepEqual(page.actions(), []);
  await page.load([]);
  assert.deepEqual(page.actions(), ["hide"], "the list is complete and has no such session");
  assert.equal(page.isShown(), false);
});

test("the title bar names an opened session as the list does, and only there", async () => {
  const page = await openListedPage([cloudSession("x", { title: "SHOP", place: "this_computer", thread_id: "own" })]);
  page.run(`state.activeThread = { thread_id: "own", title: "Can you run this", source_agent: "claude_code" }; syncCrumb()`);
  const title = page.element("crumb-thread-text");
  assert.equal(title.textContent, "SHOP");
  assert.equal(page.element("sync-status-line").hidden, true, "it counts the chats of this computer");
  page.run(`setHistoryTab("local"); syncCrumb()`);
  assert.equal(title.textContent, "Can you run this");
  assert.equal(page.element("sync-status-line").hidden, false);
});

test("the open session is looked at often while it works, and never when nobody sees it", async () => {
  let news = { added: 0, state: "working" };
  const page = await openListedPage([cloudSession("x", { state: "working", thread_id: "copy" })], (_, path) => {
    if (path.endsWith("/copy/refresh")) return news;
    if (path === "/api/v1/threads/copy") return chat("copy", "IDLE");
  });
  const looks = async (secondsLater) => {
    page.requests.length = 0;
    page.run(`remoteChat.at -= ${secondsLater * 1000}`);
    await page.run("refreshRemoteChat()");
    return page.requests.map(({ path }) => path.split("/").slice(-2).join("/"));
  };
  showCopy(page);
  await new Promise((done) => setTimeout(done, 20));
  assert.deepEqual(await looks(10), []);
  page.document.hidden = true;
  assert.deepEqual(await looks(60), []);
  page.document.hidden = false;
  assert.deepEqual(await looks(0), ["copy/refresh"]);
  page.window.focused = false;
  assert.deepEqual(await looks(40), [], "another window is in front");
  assert.deepEqual(await looks(20), ["copy/refresh"], "then once a minute");
  page.window.focused = true;
  news = { added: 0, state: "idle" };
  assert.deepEqual(await looks(15), ["copy/refresh"]);
  assert.deepEqual(page.groups().working, undefined);
  assert.ok(page.groups().idle.includes("x"), "the row moves at once");
  assert.deepEqual(await looks(10), []);
  news = { added: 2, state: "idle" };
  assert.deepEqual(await looks(25), ["copy/refresh", "threads/copy"], "new messages are shown");
});

test("the focus stays on Add while a cloud chat is added, also when that fails", async () => {
  let during;
  const page = openRemotePage((_, path) => {
    if (path !== "/api/v1/remote/codex/threads") return;
    during = page.document.activeElement;
    return [400, { error: "No such chat" }];
  });
  const cards = withContents(page.element("companies-toggle-list"), page.document);
  page.element('[data-mtab="companies"]').classList.add("is-active");
  page.document.querySelector = ((find) => (selector) =>
    selector.includes("#brain-modal") ? null : find(selector))(page.document.querySelector);
  page.run(`state.providers = ${JSON.stringify([provider("open_ai_codex", "OpenAI")])}; openBrainModal()`);
  await cards.querySelector("[data-cloud-add]").fire("click");
  assert.ok("cloudAddInput" in page.document.activeElement.dataset);
  cards.querySelector("[data-cloud-add-input]").value = "chatgpt.com/codex/x";
  cards.querySelector("[data-cloud-add-send]").focus();
  await cards.querySelector("[data-cloud-add-form]").fire("submit");
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(during.getAttribute("aria-disabled"), "true");
  assert.ok("cloudAddSend" in page.document.activeElement.dataset);
  assert.equal(page.document.activeElement.getAttribute("aria-disabled"), null);
  assert.match(cards.innerHTML, /role="alert">No such chat</);
});

test("what is written in a terminal shows in the open chat", async () => {
  const old = { message_id: "m0", role: "user", content: "Before" };
  const news = { message_id: "m1", role: "user", content: "From the terminal" };
  const all = [old, news];
  let [last, work] = [[news], { is_working: true, doing: "Running: npm test" }];
  const page = openPage((_, path) => {
    if (path === "/api/v1/threads/a") return { ...chat("a", "IDLE"), messages: all };
    if (path !== "/api/v1/threads/a?last=60") return;
    return { ...chat("a", "IDLE"), messages: last, message_count: all.length, outside_work: work };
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
  const loaded = (end = "") => page.requests.filter(({ path }) => path === `/api/v1/threads/a${end}`).length;
  page.requests.length = 0;
  tell("b");
  assert.equal(loaded() + loaded("?last=60"), 0, "another chat");
  tell("a");
  await settled();
  assert.deepEqual([loaded("?last=60"), loaded()], [1, 1], "the page has none of them yet");
  assert.match(page.run("applyThreadPayload._fp"), /^a:2:m1/);

  // The page has all but the last ones: a long chat is not loaded again.
  all.push({ message_id: "m2", role: "assistant", content: "Tools run: Bash" });
  last = all.slice(1);
  tell("a");
  await settled();
  assert.deepEqual([loaded("?last=60"), loaded()], [2, 1]);
  assert.equal(page.run("state.messages.map((m) => m.message_id).join()"), "m0,m1,m2");
  assert.equal(page.element("chat-outside").hidden, false);
  assert.match(page.element("chat-outside").innerHTML, /Running: npm test/);

  // The answer takes the place of the tools, and the work is over.
  all.splice(2, 1, { message_id: "m3", role: "assistant", content: "Done" });
  last = all.slice(1);
  work = { is_working: false, doing: null };
  tell("a");
  await settled();
  assert.equal(page.run("state.messages.map((m) => m.message_id).join()"), "m0,m1,m3");
  assert.equal(page.element("chat-outside").hidden, true);

  const works = { event: "outside_work", session_id: "s-a", thread_id: "a", is_working: true, doing: null };
  const steps = [{ title: "Read", status: "completed" }, { title: "Fix <it>", status: "in_progress" }];
  const plan = { event: "plan_updated", session_id: "s-a", thread_id: "a", plan: { steps } };
  page.run('showDrawerTab("tasks")');
  sockets[0].on.message({ data: JSON.stringify(plan) });
  assert.equal(page.element("drawer-pane-workflow").style.display, "none", "nobody works on it");
  sockets[0].on.message({ data: JSON.stringify(works) });
  assert.equal(page.element("chat-outside").hidden, false);
  assert.match(page.element("chat-outside").innerHTML, /Step 2 of 2: Fix &lt;it&gt; · Thinking…/);
  assert.equal(page.element("drawer-pane-workflow").style.display, "flex");

  // An answer that was asked for before an event does not take its news back.
  const [over, done] = [{ ...works, is_working: false }, [{ title: "Read", status: "completed" }]];
  work = { is_working: true, doing: "Running: old" };
  tell("a");
  sockets[0].on.message({ data: JSON.stringify({ ...plan, plan: { steps: done } }) });
  sockets[0].on.message({ data: JSON.stringify(over) });
  await settled();
  assert.equal(page.element("chat-outside").hidden, true);
  assert.equal(page.run("state.plan.steps.length"), 1);

  // The list from outside is not the one of a turn that begins in Mirk later.
  sockets[0].on.message({ data: JSON.stringify(plan) });
  assert.equal(page.run("state.planIsLive"), false);
  page.run('state.sessionState = "EXECUTING"');
  sockets[0].on.message({ data: JSON.stringify(plan) });
  assert.equal(page.run("state.planIsLive"), true);
});

const SCAN = "/api/v1/external-sessions/scan";
const scansOf = (page) => page.requests.filter(({ path }) => path === SCAN).map(({ body }) => body);
const settled = () => new Promise((done) => setTimeout(done, 20));

test("only a click makes the daemon read every chat again, and it is not lost during a quiet look", async () => {
  let answerScan = [];
  const page = openPage((_, path) => path === SCAN && new Promise((done) => answerScan.push(() => done({ scan: { sources: [] } }))));
  page.run("bindEvents()");
  const button = page.element("sync-external-btn");
  const answer = async () => {
    answerScan.shift()();
    await settled();
  };
  page.run("performExternalHistorySync({ quiet: true })");
  await settled();
  assert.deepEqual(scansOf(page), [{}]);
  assert.ok(!button.disabled);
  button.fire("click");
  await settled();
  assert.equal(button.disabled, true, "the click is noticed at once");
  assert.equal(scansOf(page).length, 1, "one after the other");
  await answer();
  assert.deepEqual(scansOf(page), [{}, { cloud: true }]);
  assert.equal(button.disabled, true);
  await answer();
  assert.equal(button.disabled, false);
  assert.equal(scansOf(page).length, 2);
  page.run("syncHistoryAfterConnect()");
  await settled();
  assert.deepEqual(scansOf(page).at(-1), {}, "a switch in Providers is no wish to read everything");
});

test("a hint says how many long chats are still being read, and goes away", async () => {
  let left = 3;
  const page = openPage((_, path) => path === SCAN && { scan: { sources: [] }, still_reading: left });
  const timers = [];
  page.window.setTimeout = (callback, ms) => timers.push({ callback, ms });
  const hint = page.element("sync-reading-hint");
  const sync = () => page.run("performExternalHistorySync({ quiet: true })");
  await sync();
  assert.deepEqual([hint.hidden, hint.textContent], [false, "3 long chats are still being read"]);
  page.run('state.historyTab = "remote"; renderHistoryTabs()');
  assert.equal(hint.hidden, true, "it belongs to the chats of this computer");
  page.run('state.historyTab = "local"; renderHistoryTabs()');
  assert.equal(hint.hidden, false);
  left = 1;
  await sync();
  assert.equal(hint.textContent, "1 long chat is still being read");
  timers.filter(({ ms }) => ms === 120000).at(-1).callback();
  assert.equal(hint.hidden, true, "nothing was heard for a while");
  await sync();
  assert.equal(hint.hidden, false);
  left = 0;
  await sync();
  assert.equal(hint.hidden, true);
});

test("a scan shows what the daemon found before by itself", async () => {
  const chats = [{ ...THREADS[0], updated_at: "2026-12-24T10:00:00Z" }, THREADS[1]];
  const page = openPage((_, path) => path === SCAN && { scan: { sources: [] }, threads: chats });
  page.run(`state.threads = ${JSON.stringify(chats)}`);
  const loads = async () => {
    page.requests.length = 0;
    await page.run("performExternalHistorySync({ quiet: true })");
    return page.requests.some(({ path }) => path.startsWith("/api/v1/threads?"));
  };
  assert.equal(await loads(), false);
  chats[1] = { ...chats[1], updated_at: "2026-12-24T11:00:00Z" };
  assert.equal(await loads(), true);
});

/** The page with its timers and listeners; `later(ms, seconds)` runs the timer of that length as if the
    last questions were so long ago. */
function openIdlePage(answer) {
  const page = openPage(answer);
  const timers = [];
  page.window.setInterval = (callback, ms) => timers.push({ callback, ms });
  page.run("bindEvents(); initAttention()");
  const ago = (seconds) =>
    page.run(`toolSessions.askedAt = state.lastAutoSyncAt = Date.now() - ${seconds * 1000}; remoteList.askedAt = Date.now()`);
  page.asked = async (seconds, act) => {
    page.requests.length = 0;
    ago(seconds);
    act();
    await settled();
    return page.requests.map(({ path }) => path.split("/").at(-1)).sort();
  };
  page.tick = () => timers.filter(({ ms }) => ms === 60000 || ms === 5000).forEach(({ callback }) => callback());
  return page;
}

test("an open window asks seldom, and less while another one is in front", async () => {
  const page = openIdlePage();
  assert.deepEqual(await page.asked(30, page.tick), []);
  assert.deepEqual(await page.asked(60, page.tick), ["agent-sessions"]);
  assert.deepEqual(await page.asked(300, page.tick), ["agent-sessions", "scan"]);
  page.window.focused = false;
  assert.deepEqual(await page.asked(60, page.tick), []);
  assert.deepEqual(await page.asked(300, page.tick), ["agent-sessions"]);
  page.document.hidden = true;
  assert.deepEqual(await page.asked(9000, page.tick), []);
});

test("news about the sessions does not put off the next look at them", async () => {
  const page = openIdlePage();
  const news = () => void page.run("loadToolSessions()");
  assert.deepEqual(await page.asked(57, news), ["agent-sessions"]);
  assert.ok(page.run("Date.now() - toolSessions.askedAt") >= 57000);
});

test("coming back to the window asks only for what is old", async () => {
  const page = openIdlePage();
  const comeBack = () => page.window.fire("focus");
  assert.deepEqual(await page.asked(30, comeBack), []);
  assert.deepEqual(await page.asked(120, comeBack), ["agent-sessions"]);
  assert.deepEqual(await page.asked(300, comeBack), ["agent-sessions", "scan"]);
  assert.deepEqual(await page.asked(120, comeBack), ["agent-sessions"], "the last scan keeps its pace");
});

/** Starts the page as the browser does. Timers of half a second and more only wait in `timers`. */
async function startPage({ chats = THREADS, tab = "local", scan = { scan: { sources: [] } } } = {}) {
  const page = openPage((_, path) => {
    if (path === "/api/v1/folders") return { folders: chats.length ? [{ folder_name: "demo" }] : [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: chats, total: chats.length };
    if (path === "/api/v1/threads/a") return chat("a", "IDLE");
    if (path.startsWith("/api/v1/providers")) {
      return { providers: [provider("claude_code", "Claude")], active_models: [], benchlm_catalog: Array(100).fill({}) };
    }
    if (path === LIST) return listed([]);
    if (path === SCAN) return scan;
  });
  const timers = new Map();
  page.window.setTimeout = (callback, ms = 0) => {
    if (ms < 500) setTimeout(callback, 0);
    else timers.set(ms, callback);
    return 0;
  };
  page.window.WebSocket = class {
    addEventListener() {}
  };
  page.requests.length = 0;
  page.run(`Object.assign(state, { isBooting: true, threads: [], activeThread: null, activeThreadId: null, historyTab: "${tab}" })`);
  await page.run("bootstrapStudioBeforeReveal()");
  await settled();
  page.paths = () => page.requests.map(({ path }) => path);
  page.after = async (ms) => {
    page.requests.length = 0;
    timers.get(ms)();
    await settled();
    return page.paths().filter((path) => path !== "/api/v1/route/preview");
  };
  return page;
}

test("the start brings the chats first and the heavy work one by one", async () => {
  const page = await startPage();
  const paths = page.paths();
  const at = (path) => {
    assert.ok(paths.includes(path), path);
    return paths.indexOf(path);
  };
  const order = ["/api/v1/threads/a", "/api/v1/providers?known=1", "/api/v1/providers", "/api/v1/agent-sessions", "/api/v1/providers/usage"];
  assert.deepEqual(order.map(at), order.map(at).sort((x, y) => x - y), paths.join("\n"));
  assert.equal(paths.filter((path) => path === "/api/v1/providers").length, 1);
  assert.ok(!paths.includes(SCAN) && !paths.includes(LIST));
  assert.deepEqual(await page.after(20000), [SCAN]);
  assert.deepEqual(await page.after(30000), ["/api/v1/providers?known=1"]);
  assert.deepEqual(await page.after(40000), [LIST]);
});

test("a sync of the person makes the one after the start needless", async () => {
  const page = await startPage();
  await page.element("sync-external-btn").fire("click");
  assert.deepEqual(await page.after(20000), []);
});

test("without chats the start looks for them at once, and says so until the answer", async () => {
  let answer;
  const page = await startPage({ chats: [], scan: new Promise((done) => (answer = done)) });
  assert.deepEqual(scansOf(page), [{}]);
  assert.match(page.element("folder-tree-container").innerHTML, /Looking for your chats/);
  answer({ scan: { sources: [] } });
  await settled();
  assert.match(page.element("folder-tree-container").innerHTML, /No chats yet/);
});

test("the start asks for the remote sessions at once when their tab is open", async () => {
  const page = await startPage({ tab: "remote" });
  assert.equal(page.paths().filter((path) => path === LIST).length, 1);
});

test("every endless animation stands still while the person is in another window", () => {
  const css = fs.readFileSync(new URL("../public/styles.css", import.meta.url), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
  const rules = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(([, selector, body]) => [selector.trim(), body]);
  const paused = rules.find(([, body]) => body.includes("animation-play-state: paused"))[0].replace(/\s+/g, " ");
  const endless = rules.filter(([, body]) => /animation:[^;]*infinite/.test(body)).flatMap(([selector]) => selector.split(","));
  assert.ok(endless.length > 15);
  for (const selector of endless) {
    const part = selector.trim().split(/\s+(?!>|span$)/).at(-1);
    assert.ok(paused.includes(part), `${selector.trim()} goes on`);
  }

  const page = openPage();
  const root = page.document.documentElement;
  page.run("initAwayMark()");
  assert.ok(!root.classList.contains("is-away"));
  page.window.focused = false;
  page.window.fire("blur");
  assert.ok(root.classList.contains("is-away"));
  page.window.focused = true;
  page.window.fire("focus");
  assert.ok(!root.classList.contains("is-away"));
});

const PLAN = {
  model_name: "Opus",
  steps: [
    { title: "Read <the> code", status: "completed" },
    { title: "Fix the bug", status: "in_progress" },
    { title: "Run the tests", status: "pending" },
  ],
};

test("the Workflow tab shows the agent's own task list while it works", () => {
  const page = openPage();
  const news = (plan) => page.run(`state.plan = ${JSON.stringify(plan)}; state.sessionState = "EXECUTING"; state.planIsLive = true; renderPlan()`);
  news(PLAN);
  const list = page.element("plan-steps").innerHTML;
  assert.equal(page.element("plan-card").hidden, false);
  assert.equal(page.element("workflow-example").hidden, true);
  assert.equal(page.element("drawer-tab-workflow").textContent, "Workflow 1/3");
  assert.match(list, /Read &lt;the&gt; code/);
  assert.equal(list.match(/is-live/g).length, 1, "only the step that runs turns");
  // A new message is worked on, but this list belongs to an earlier one.
  page.run("state.planIsLive = false; renderPlan()");
  assert.doesNotMatch(page.element("plan-steps").innerHTML, /is-live/);
  assert.equal(page.element("plan-title").textContent, "Paused");
  page.run("state.planIsLive = true; renderPlan()");
  // Nothing turns when nobody works any more.
  page.run('state.sessionState = "COMPLETED"; renderPlan()');
  assert.doesNotMatch(page.element("plan-steps").innerHTML, /is-live/);
  assert.equal(page.element("plan-title").textContent, "Paused");
  news(null);
  assert.equal(page.element("plan-card").hidden, true);
  assert.equal(page.element("drawer-tab-workflow").textContent, "Workflow");
});

test("an answer says what the tests showed", () => {
  const page = openPage();
  const card = (arbiter) => page.run(`renderArbiterVerdictCard(${JSON.stringify(arbiter)})`);
  const own = { judge_model_slug: "mirk-internal-arbiter", issues: [], score: 100 };
  const run = { command: "npm test", exit_code: 1, status: "failed" };
  const failed = card({ ...own, verdict: "needs_changes", issues: ["Failed: npm test"], tests: { status: "failed", runs: [run] } });
  assert.match(failed, /Tests failed/);
  assert.match(failed, /Needs changes/);
  assert.match(card({ ...own, verdict: "unverified", tests: { status: "unverified", runs: [] } }), /Not verified/);
  assert.match(card({ ...own, verdict: "unverified", tests: { status: "passed", runs: [{ ...run, status: "passed" }] } }), /Tests passed/);
  assert.equal(card({ ...own, verdict: "unverified" }), "", "nothing was changed and nothing was tested");
});

/* ---------- Other computers ---------- */

const DEVBOX = {
  host: "me@dev:box%1", state: "ready", message: null, os: "Linux", checked_at: null,
  tools: [
    { provider_id: "claude_code", name: "Claude Code", installed: true, signed_in: true, enabled: true, version: "2.1.400", models: 3, message: "" },
    { provider_id: "openai_codex", name: "Codex", installed: true, signed_in: false, enabled: true, version: "0.9", models: 0, message: "Run codex <login> there." },
    { provider_id: "antigravity", name: "Antigravity", installed: false, signed_in: false, enabled: true, version: null, models: 0, message: "" },
  ],
};
const HOST_PATH = `/api/v1/computers/${encodeURIComponent(DEVBOX.host)}`;
const FAR_FOLDER = { folder_name: `api · ${DEVBOX.host}`, working_dir: "/home/me/api", created_at: "2026-12-25T10:00:00Z", computer: DEVBOX.host };
const farChat = (id, more) => ({
  ...chat(id, "IDLE"),
  thread: { ...chat(id).thread, folder: FAR_FOLDER.folder_name, working_dir: "/home/me/api", computer: DEVBOX.host, ...more },
});

/** A page whose Connect dialog can be used; `computers` is what the daemon has connected. */
function withConnect(page) {
  page.body = withContents(page.element("connect-body"), page.document);
  page.known = withContents(page.element("connect-known"), page.document);
  page.run("initConnect()");
  page.isOpen = () => page.element("connect-modal-backdrop").classList.has("is-open");
  page.pick = (selector, box = page.body) => box.fire("click", box.querySelector(selector));
  page.type = (host) => {
    page.element("connect-host").value = host;
    return page.element("connect-form").fire("submit");
  };
  return page;
}

function openConnectPage(answer, { computers = [], suggestions = [] } = {}) {
  const connected = [...computers];
  return withConnect(
    openPage((method, path, body) => {
      const own = answer?.(method, path, body);
      if (own) return own;
      if (path === "/api/v1/computers" && method === "GET") return { computers: connected, suggestions };
      if (path === "/api/v1/computers") {
        connected.push(DEVBOX);
        return [201, DEVBOX];
      }
    })
  );
}

test("everything the Connect dialog needs is in index.html", () => {
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const ids = new Set(fs.readFileSync(SCRIPT, "utf8").match(/(?<=(?:getElementById|on|onButton)\(")(?:connect|computers|crumb-computer|folder-elsewhere)[\w-]*(?=")/g));
  assert.ok(ids.size >= 15);
  // The path field is part of a step that is drawn.
  ids.delete("connect-path");
  ids.delete("connect-secret");
  ids.forEach((id) => assert.ok(html.includes(`id="${id}"`), id));
  assert.match(html, /<label [^>]*for="connect-host">Computer, as you type it after ssh</);
  assert.match(html, /you type it here once; Mirk does not save it\./);
  assert.match(html, /<p id="connect-problem"[^>]* role="alert">/);
  assert.match(html, /<p id="connect-status"[^>]* role="status">/);
});

test("connecting a computer shows its tools, and that it can take a while", async () => {
  let connected;
  const page = openConnectPage((method, path) => method === "POST" && path === "/api/v1/computers" && new Promise((done) => (connected = done)));
  await page.element("connect-pill-btn").fire("click");
  assert.ok(page.isOpen());
  const done = page.type(` ${DEVBOX.host} `);
  await settled();
  assert.deepEqual(page.requests.at(-1), { path: "/api/v1/computers", body: { host: DEVBOX.host } });
  assert.equal(page.element("connect-go").textContent, "Connecting…");
  assert.match(page.element("connect-status").innerHTML, /can take a minute/);
  const asked = page.requests.length;
  await page.type("other");
  assert.equal(page.requests.length, asked, "a second Enter waits");
  connected([201, DEVBOX]);
  await done;
  await settled();
  assert.equal(page.element("connect-status").innerHTML, "");
  assert.equal(page.element("connect-title").textContent, DEVBOX.host);
  assert.equal(page.element("connect-form").hidden, true);
  assert.match(page.body.innerHTML, /Claude Code[^]*2\.1\.400 · 3 models[^]*Ready[^]*Codex[^]*Run codex &lt;login&gt; there\.[^]*Sign in there[^]*Antigravity[^]*Not installed/);
});

test("a computer that cannot be connected says why at the field", async () => {
  const page = openConnectPage((method, path) => method === "POST" && path === "/api/v1/computers" && [502, { error: "ssh cannot sign in to <b>." }], {
    suggestions: ["build<1>"],
  });
  await page.run("openConnectDialog()");
  assert.match(page.known.innerHTML, /data-connect-host="build&lt;1&gt;">build&lt;1&gt;</);
  await page.type("");
  assert.equal(page.element("connect-problem").textContent, "Type the name of the computer first.");
  await page.pick("[data-connect-host]", page.known);
  await settled();
  assert.equal(page.element("connect-problem").textContent, "ssh cannot sign in to <b>.");
  assert.equal(page.element("connect-form").hidden, false);
  assert.equal(page.element("connect-go").textContent, "Connect");
  assert.ok(page.isOpen());
});

/** A computer that asks. `views` are what the daemon says one after the other; "wait" stands still. */
function openSignInPage(views, computers) {
  const NEEDS = [502, { error: "It asks for a password.", needs_sign_in: true, host: DEVBOX.host }];
  const said = views.map((view, i) => ({ id: "s1", host: DEVBOX.host, version: i, ...view }));
  let isIn = false;
  const page = openConnectPage((method, path, body) => {
    if (method === "POST" && path === "/api/v1/computers" && !isIn) return NEEDS;
    if (path === "/api/v1/computer-sign-ins") return [201, said.shift()];
    if (!path.startsWith("/api/v1/computer-sign-ins/")) return null;
    if (method === "DELETE") return [204, {}];
    if (method === "POST") {
      page.answers.push(body);
      page.goOn?.();
      return [204, {}];
    }
    const next = () => {
      const view = said.shift();
      isIn = view?.state === "done";
      return view || new Promise(() => {});
    };
    // After a question the daemon waits for the answer.
    return page.isAsking() ? new Promise((go) => (page.goOn = () => go(next()))) : next();
  }, { computers });
  page.answers = [];
  page.isAsking = () => page.run("connect.signIn?.state") === "asking";
  page.enter = async (text) => {
    page.element("connect-secret").value = text;
    await page.body.fire("submit");
    await settled();
  };
  return page;
}

const ASKS = { state: "asking", again: false, fingerprint: null };

test("a computer that asks for a password is signed in to in the dialog", async () => {
  const page = openSignInPage([
    { state: "working" },
    { ...ASKS, question: 1, kind: "trust", text: "Are you sure?", fingerprint: "SHA256:abc<" },
    { ...ASKS, question: 2, kind: "password", text: "me@10.0.0.5's password:", from: "me@10.0.0.5" },
    { ...ASKS, question: 3, kind: "password", text: "me@dev's password:", again: true },
    { state: "done" },
  ]);
  await page.run("openConnectDialog()");
  await page.type(DEVBOX.host);
  await settled();
  assert.equal(page.element("connect-title").textContent, `Sign in to ${DEVBOX.host}`);
  assert.equal(page.element("connect-form").hidden, true);
  assert.match(page.body.innerHTML, /does not know[^]*SHA256:abc&lt;/);
  await page.pick('[data-connect-act="trust"]');
  await settled();
  assert.match(page.body.innerHTML, /Password of me on 10\.0\.0\.5[^]*type="password"[^]*not saved/);
  assert.doesNotMatch(page.body.innerHTML, /not right/);
  await page.enter("first <try>");
  assert.match(page.body.innerHTML, /aria-invalid="true"[^]*not right/);
  await page.enter("");
  await settled();
  assert.deepEqual(page.answers, [
    { question: 1, answer: "yes" },
    { question: 2, answer: "first <try>" },
    { question: 3, answer: "" },
  ]);
  assert.doesNotMatch(page.run("JSON.stringify(connect)"), /try/, "the password is not kept");
  assert.equal(page.element("connect-title").textContent, DEVBOX.host);
  assert.match(page.body.innerHTML, /Choose a folder/);
});

test("a sign-in that nobody wants any more is ended", async () => {
  const page = openSignInPage([{ state: "working" }, { ...ASKS, question: 1, kind: "password", text: "x" }]);
  await page.run("openConnectDialog()");
  await page.type(DEVBOX.host);
  await settled();
  assert.match(page.body.innerHTML, /connect-secret/);
  await page.element("connect-close").fire("click");
  await settled();
  assert.doesNotMatch(page.body.innerHTML, /connect-secret/, "nor what was typed");
  assert.equal(page.requests.at(-1).path, "/api/v1/computer-sign-ins/s1");
  assert.equal(page.run("connect.signIn"), null);
});

test("a failed sign-in says what can be done", async () => {
  const failed = { state: "failed", fingerprint: null, command: null, can_replace: false };
  const page = openSignInPage(
    [{ ...failed, version: 1, kind: "refused", message: "It takes only keys.", command: "echo 'key' >> x" }],
    [{ ...DEVBOX, state: "error", needs_sign_in: true, message: "It asks." }]
  );
  await page.run("loadComputers()");
  await page.run(`openConnectDialog({ host: ${JSON.stringify(DEVBOX.host)} })`);
  await page.pick('[data-connect-act="signin"]');
  await settled();
  assert.match(page.body.innerHTML, /only keys[^]*echo &#39;key&#39; &gt;&gt; x[^]*Copy the command[^]*Try again/);
  page.run(`connect.signIn = { state: "failed", kind: "changed", message: "New key.", fingerprint: "SHA256:n", can_replace: true, id: "old" }; renderConnect()`);
  await page.pick('[data-connect-act="trust-new"]');
  await settled();
  const begun = page.requests.filter((r) => r.path === "/api/v1/computer-sign-ins");
  assert.equal(begun.at(-1).body.replaces, "old");
});

test("whoever closes the dialog while a computer is connected hears of it later", async () => {
  let connected;
  const page = openConnectPage((method, path) => method === "POST" && path === "/api/v1/computers" && new Promise((done) => (connected = done)));
  await page.run("openConnectDialog()");
  const done = page.type(DEVBOX.host);
  await settled();
  await page.element("connect-close").fire("click");
  connected([201, DEVBOX]);
  await done;
  await settled();
  assert.equal(page.isOpen(), false);
  assert.equal(page.element("mirk-toast").textContent, `${DEVBOX.host} is connected.`);
});

test("a folder there becomes a project with a chat in it", async () => {
  const page = openConnectPage(
    (method, path, body) => {
      if (path === `${HOST_PATH}/folders`) return { path: "/home/me", parent: "/home", folders: ["api", "a & b"] };
      if (path === `${HOST_PATH}/folders?path=${encodeURIComponent("/home/me/a & b")}`) return [400, { error: "Not allowed there." }];
      if (path === `${HOST_PATH}/folders?path=${encodeURIComponent("/home/me/api")}`) return { path: "/home/me/api", parent: "/home/me", folders: [] };
      if (path === "/api/v1/folders") return method === "POST" ? [201, FAR_FOLDER] : { folders: [{ folder_name: "demo" }, FAR_FOLDER] };
      if (path === "/api/v1/threads" && method === "POST") return [201, { thread_id: "far" }];
      if (path === "/api/v1/threads/far") return farChat("far");
    },
    { computers: [DEVBOX] }
  );
  await page.run(`openConnectDialog({ host: "${DEVBOX.host}" })`);
  await page.pick('[data-connect-act="folder"]');
  await settled();
  assert.match(page.body.innerHTML, /value="\/home\/me"[^]*Up one folder[^]*>a &amp; b</);
  // The stand-in keeps attributes as they are written.
  await page.run('openFolderThere("/home/me/a & b")');
  assert.match(page.body.innerHTML, /role="alert">Not allowed there\.</);
  await page.pick('[data-connect-folder="/home/me/api"]');
  await settled();
  assert.match(page.body.innerHTML, /There are no folders in here/);
  page.requests.length = 0;
  page.element("connect-path").value = "/home/me/api";
  await page.pick('[data-connect-act="take-folder"]');
  await settled();
  const sent = page.requests.filter(({ body }) => body);
  assert.deepEqual(sent[0], { path: "/api/v1/folders", body: { computer: DEVBOX.host, working_dir: "/home/me/api" } });
  assert.deepEqual([sent[1].path, sent[1].body.folder], ["/api/v1/threads", FAR_FOLDER.folder_name]);
  assert.equal(page.run("state.activeThreadId"), "far");
  assert.equal(page.isOpen(), false);
});

test("a chat whose folder is gone gets another one on its own computer", async () => {
  const page = openConnectPage(
    (method, path) => {
      if (path === `${HOST_PATH}/folders`) return { path: "/home/me", parent: "/home", folders: [] };
      if (path === "/api/v1/threads/far") return method === "PATCH" ? {} : farChat("far");
    },
    { computers: [DEVBOX] }
  );
  page.run(`applyThreadPayload(${JSON.stringify(farChat("far"))})`);
  await page.run('openFolderModal("far")');
  await settled();
  assert.ok(page.isOpen() && !page.element("folder-modal-backdrop").classList.has("is-open"));
  page.element("connect-path").value = "/srv/app";
  await page.pick('[data-connect-act="take-folder"]');
  await settled();
  assert.ok(page.requests.some(({ path, body }) => path === "/api/v1/threads/far" && body?.working_dir === "/srv/app"));
});

test("a session there opens as a chat, and a tool that has none says why", async () => {
  const session = {
    kind: "codex", id: "s1", title: "Fix <it>", cwd: "/home/me/api", updated_at_ms: 1, state: "working",
    open_elsewhere: false, remote: false, thread_id: null,
  };
  const page = openConnectPage(
    (method, path) => {
      if (path === `${HOST_PATH}/sessions`) return { sessions: [session], errors: [{ kind: "claude", message: "Too <old>." }] };
      if (path === `${HOST_PATH}/sessions/open`) return { thread_id: "far" };
      if (path === "/api/v1/threads/far") return farChat("far");
    },
    { computers: [DEVBOX] }
  );
  await page.run(`openConnectDialog({ host: "${DEVBOX.host}", step: "sessions" })`);
  await settled();
  assert.match(page.body.innerHTML, /Claude · Too &lt;old&gt;\.[^]*Fix &lt;it&gt;[^]*Codex · api · Working/);
  await page.pick("[data-connect-session]");
  await settled();
  assert.ok(page.requests.some(({ path, body }) => path.endsWith("/sessions/open") && body.kind === "codex" && body.id === "s1"));
  assert.equal(page.run("state.activeThreadId"), "far");
  assert.equal(page.isOpen(), false);
});

test("each computer has its own models and its own pinned model", async () => {
  const model = (slug) => ({ slug, name: `Name ${slug}`, provider_id: "claude_code" });
  const page = openPage((_, path, body) => {
    if (path === "/api/v1/route/preview") return { routing: null, active_models: body.include_models ? [model("there")] : undefined };
  });
  page.run(`state.providers = [{ provider_id: "claude_code", company_name: "Claude", ready: true, models: [] }]`);
  page.run(`state.activeModels = ${JSON.stringify([model("here")])}; pinModel(HERE, "here"); renderComposerPills()`);
  const label = page.element("model-pill-label");
  assert.equal(label.textContent, "Name here");

  page.run(`applyThreadPayload(${JSON.stringify(farChat("far"))})`);
  assert.equal(label.textContent, "Auto", "the model from here may not exist there");
  assert.match(page.element("model-pill-btn").title, /Asking me@dev:box%1/);
  await page.run("updateLivePreview()");
  assert.deepEqual(page.requests.at(-1).body.model_override, null);
  assert.equal(page.run("state.activeModels.map((m) => m.slug).join()"), "here");
  assert.equal(page.run("activeModels().map((m) => m.slug).join()"), "there");
  const list = page.element("model-list").innerHTML;
  assert.match(list, /Models on me@dev:box%1[^]*Name there/);
  assert.doesNotMatch(list, /Name here/);
  await page.run("updateLivePreview()");
  assert.equal(page.requests.at(-1).body.include_models, false, "the list is known now");

  page.run(`pinModel("${DEVBOX.host}", "there"); renderComposerPills()`);
  assert.equal(label.textContent, "Name there");
  // A limit of this computer's account says nothing about the account there.
  page.run('applyUsageSnapshot([], { there: { exhausted: true } })');
  assert.equal(label.textContent, "Name there");
  page.show("a");
  assert.equal(label.textContent, "Name here");
  assert.match(page.element("model-list").innerHTML, /data-model-pick="auto"/);
  assert.doesNotMatch(page.element("model-list").innerHTML, /Name there/);
});

test("a computer that does not answer says so at the model", async () => {
  const page = openPage((_, path) => path === "/api/v1/route/preview" && [409, { error: "box cannot be reached." }]);
  page.run(`applyThreadPayload(${JSON.stringify(farChat("far"))})`);
  await page.run("updateLivePreview()");
  assert.equal(page.element("model-pill-btn").title, "box cannot be reached.");
});

test("a project there stands in Local with its folder and a badge for the computer", () => {
  const page = openPage();
  const second = { ...FAR_FOLDER, folder_name: `${FAR_FOLDER.folder_name} (2)`, working_dir: "/srv/api" };
  page.run(`state.folders = ${JSON.stringify([FAR_FOLDER, second])}; state.threads = ${JSON.stringify([farChat("far").thread])}; renderFolderTree()`);
  const html = page.element("folder-tree-container").innerHTML;
  assert.match(html, /<span class="folder-name">api<\/span>\s*<span class="computer-badge" title="On me@dev:box%1">/);
  assert.match(html, /<span class="folder-name">api \(2\)<\/span>/);
  assert.match(html, /aria-label="New chat in api on me@dev:box%1"/);
  assert.match(html, /data-thread-id="far"/);
  page.run(`applyThreadPayload(${JSON.stringify(farChat("far"))})`);
  assert.equal(page.element("crumb-folder-text").textContent, "api");
  assert.match(page.element("crumb-computer").innerHTML, /me@dev:box%1/);
  assert.equal(page.element("connect-pill-label").textContent, DEVBOX.host);
  page.show("a");
  assert.equal(page.element("crumb-computer").hidden, true);
  assert.equal(page.element("connect-pill-label").textContent, "Connect");
});

test("a chat of another computer offers nothing that needs the files of this one", async () => {
  const page = openPage();
  const skills = page.element("skill-suggest-chips");
  const suggest = () => page.run('state.recommendedSkills = [{ name: "owner/repo" }]; renderBackgroundSkillSuggestions()');
  page.run("termState.open = true; syncTerminalChrome()");
  suggest();
  assert.equal(page.element("workspace-terminal-dock").hidden, false);
  assert.match(skills.innerHTML, /data-install-skill/);
  page.requests.length = 0;
  page.run(`applyThreadPayload(${JSON.stringify(farChat("far", { resume_cmd: "claude --resume x" }))})`);
  suggest();
  await settled();
  assert.equal(page.element("workspace-terminal-dock").hidden, true);
  assert.equal(page.element("toggle-terminal-pill-btn").hidden, true);
  assert.match(page.element("toggle-terminal-top-btn").title, /works on this computer only/);
  page.run("toggleTerminalDock()");
  assert.equal(page.element("workspace-terminal-dock").hidden, true);
  assert.equal(page.element("open-in-claude-btn").style.display, "none");
  assert.match(skills.innerHTML, /data-skill-name="owner\/repo"/, "it can still go with the message");
  assert.doesNotMatch(skills.innerHTML, /data-install-skill/);
  assert.ok(!page.requests.some(({ path }) => /\/terminal|\/skills\/installed/.test(path)));
  page.show("a");
  assert.equal(page.element("workspace-terminal-dock").hidden, false);
  assert.equal(page.element("toggle-terminal-pill-btn").hidden, false);
});

/** The window of Mirk with the copy of session "A" open; the daemon says `opened` is its chat. */
async function openUnconnectedPage(opened) {
  const page = await openDesktopPage([elsewhere("A")], (method, path) => {
    if (path === "/api/v1/computers") return method === "POST" ? [201, DEVBOX] : { computers: [], suggestions: [] };
    if (path === "/api/v1/remote/claude/open") return { thread_id: opened };
    if (path === "/api/v1/threads/far") return farChat("far");
    if (path === "/api/v1/threads/copy-A")
      return { ...chat("copy-A", "IDLE"), thread: { ...chat("copy-A").thread, source_agent: "claude_remote" } };
  });
  page.column = withContents(page.element("chat-messages-column"), page.document);
  withConnect(page);
  page.choose("A");
  await page.pick("[data-take-over]", page.column);
  assert.ok(page.isOpen());
  assert.equal(page.element("connect-intro").hidden, false);
  await page.type(DEVBOX.host);
  await settled();
  return page;
}

test("connecting the computer of a session makes it a chat of Mirk", async () => {
  const page = await openUnconnectedPage("far");
  assert.deepEqual(page.requests.find(({ path }) => path === "/api/v1/remote/claude/open").body, { id: "A" });
  assert.equal(page.run("state.activeThreadId"), "far");
  assert.equal(page.isOpen(), false);
  assert.deepEqual(page.actions(), [], "Claude's page was never opened");
});

test("a session that is not on the connected computer keeps its card, and the dialog says so", async () => {
  const page = await openUnconnectedPage("copy-A");
  assert.ok(page.isOpen());
  assert.match(page.body.innerHTML, /role="alert">Mirk did not find this session on me@dev:box%1\./);
  assert.match(page.column.innerHTML, /Connect this computer/);
  assert.deepEqual(page.actions(), []);
});

test("the way back from Claude's page leads to Mirk's card", async () => {
  const page = await openDesktopPage([elsewhere("A"), elsewhere("B")]);
  page.open("A");
  assert.deepEqual(page.actions(), ["open"]);
  await page.press("back", "session-page-tools");
  assert.deepEqual(page.actions(), ["hide"]);
  assert.equal(page.isShown(), false);
  page.open("A");
  page.news();
  page.choose("B");
  page.choose("A");
  assert.deepEqual(page.actions(), ["hide"], "coming back shows the card");
});

test("a row in Remote names the connected computer, and its old copy becomes a real chat", async () => {
  const page = await openListedPage([elsewhere("A", { computer: DEVBOX.host })], (_, path) => {
    if (path === "/api/v1/remote/claude/open") return { thread_id: "far" };
    if (path === "/api/v1/threads/far") return farChat("far");
  });
  assert.match(page.list.innerHTML, /class="thread-sub">me@dev:box%1 · garden</);
  page.run(`state.threads.push(${JSON.stringify({ thread_id: "copy-A", title: "x", folder: "demo", source_agent: "claude_remote", origin: "cloud" })})`);
  await page.click('[data-remote-id="A"]');
  assert.equal(page.run("state.activeThreadId"), "far");
});

test("Providers lists the computers; Disconnect asks once more and says why it cannot", async () => {
  let working = true;
  const page = openConnectPage(
    (method, path) => {
      if (method === "DELETE") return working ? [409, { error: "A chat still works there." }] : {};
      if (path === `${HOST_PATH}/check`) return { ...DEVBOX, state: "error", message: "It cannot be <reached>." };
    },
    { computers: [DEVBOX] }
  );
  page.element("brain-modal-backdrop").classList.add("is-open");
  page.document.querySelector('[data-mtab="companies"]').classList.add("is-active");
  const box = withContents(page.element("computers-list"), page.document);
  await page.run("loadComputers()");
  assert.match(box.innerHTML, /me@dev:box%1[^]*Connected[^]*Claude Code/);
  await page.pick('[data-computer-act="check"]', box);
  await settled();
  assert.match(box.innerHTML, /Not reachable[^]*It cannot be &lt;reached&gt;\./);
  const disconnect = async () => {
    const btn = box.querySelector('[data-computer-act="disconnect"]');
    await box.fire("click", btn);
    const asked = page.requests.length;
    await box.fire("click", btn);
    await settled();
    return page.requests.length - asked;
  };
  assert.equal(await disconnect(), 1, "only the second click");
  assert.match(box.innerHTML, /A chat still works there\./);
  working = false;
  await disconnect();
  assert.equal(box.innerHTML, "");
});

test("news about the computers asks for the list and the models again", async () => {
  const page = openConnectPage(null, { computers: [DEVBOX] });
  page.run("onComputersUpdated()");
  assert.ok(!page.requests.some(({ path }) => path === "/api/v1/computers"), "nobody looked at them yet");
  await page.run("loadComputers()");
  page.run(`noteModelsThere("${DEVBOX.host}", { models: [], fresh: true }); onComputersUpdated()`);
  assert.equal(page.requests.filter(({ path }) => path === "/api/v1/computers").length, 2);
  assert.equal(page.run(`state.modelsThere.get("${DEVBOX.host}").fresh`), false);
});

test("token counts are short and never read 1000K", () => {
  const page = openConnectPage(null);
  const short = (n) => page.run(`shortCount(${n})`);
  assert.deepEqual([0, 999, 1000, 1540, 84_300, 999_499, 999_500, 1_260_000].map(short), [
    "0", "999", "1K", "1.5K", "84K", "999K", "1M", "1.3M",
  ]);
  assert.equal(page.run("shortCount(undefined)"), "0");
});

test("the token report says what the tokens were for and hides what it cannot trust", () => {
  const page = openConnectPage(null);
  const sums = { calls: 2, fresh: 1000, cached: 9000, output: 500 };
  const report = { total: sums, by_purpose: [{ name: "review", ...sums }], by_model: [{ name: "<b>Opus</b>", ...sums }] };
  const html = page.run(`tokenReportHtml(${JSON.stringify(report)})`);
  assert.match(html, /From cache<\/dt><dd>9K <small>90%/);
  assert.match(html, /Judge/);
  assert.match(html, /&lt;b&gt;Opus/);
});
