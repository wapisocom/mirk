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
    URLSearchParams,
    queueMicrotask,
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
    addEventListener() {},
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
  return { window, document, element, run, show, requests };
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
function openRemotePage(answer) {
  const page = openPage(answer);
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
function openLivePage(answer) {
  const page = openRemotePage(answer);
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
async function openListedPage(sessions, answer) {
  const list = { sessions, more: {} };
  const page = openLivePage((method, path, body) => {
    const own = answer?.(method, path, body);
    if (own) return own;
    if (path.startsWith(LIST)) return listed(list.sessions, list.more);
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads: REMOTE_THREADS, total: 3, cloud_total: 1, remote_total: 2 };
  });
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
const showCopy = (page, messages = []) =>
  page.run(`applyThreadPayload(${JSON.stringify({
    ...chat("copy", "IDLE"),
    messages,
    thread: { ...chat("copy").thread, title: "Weekly <report>", source_agent: "claude_remote" },
  })})`);

test("a session on another computer shows a card instead of an empty chat", async () => {
  const session = (more) => cloudSession("x", { place: "computer", state: "working", detail: "Reads <files>", thread_id: "copy", ...more });
  const page = await openListedPage([session()]);
  const column = withContents(page.element("chat-messages-column"), page.document);
  showCopy(page);
  assert.match(column.innerHTML, /Weekly &lt;report&gt;[^]*Working[^]*Reads &lt;files&gt;[^]*The messages stay on that computer\./);
  assert.match(column.innerHTML, /href="https:\/\/claude\.ai\/code\/session_x" target="_blank" rel="noopener noreferrer">Open on claude\.ai</);
  const input = page.element("composer-input");
  assert.equal(input.placeholder, "Message Claude on the other computer…");
  assert.equal(page.document.querySelector(".composer-box").hidden, false);
  await page.load([session({ url: "javascript:alert(1)" })]);
  assert.doesNotMatch(page.run("remoteCardHtml()"), /<a /, "no link to anywhere else");
  await page.load([session({ state: "archived" })]);
  assert.equal(page.document.querySelector(".composer-box").hidden, true);
  assert.match(page.element("readonly-banner").innerHTML, /This session is archived/);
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
  assert.deepEqual(await looks(3), []);
  page.document.hidden = true;
  assert.deepEqual(await looks(60), []);
  page.document.hidden = false;
  news = { added: 0, state: "idle" };
  assert.deepEqual(await looks(5), ["copy/refresh"]);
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
