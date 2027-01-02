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
    scrollIntoView() {},
    getBoundingClientRect: () => ({ x: 0, y: 0, left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }),
    setAttribute() {},
    getAttribute: () => null,
    removeAttribute() {},
    addEventListener(type, listener) {
      listeners.set(type, [...(listeners.get(type) || []), listener]);
    },
    /** Runs the listeners as the browser does for an event on `target`, and waits for them. */
    async fire(type, target = this, more) {
      const event = { type, target, currentTarget: this, preventDefault() {}, stopPropagation() {}, ...more };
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
        click: () => box.fire("click", el),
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

const nextTick = () => new Promise((done) => setImmediate(done));
/** Lets everything end that needs no time. */
async function idle() {
  for (let i = 0; i < 12; i++) await nextTick();
}

/** Time that only `pass(ms)` moves on: what is due by then runs, one after the other. */
function fakeClock() {
  let now = 0;
  let last = 0;
  const timers = new Map();
  const add = (callback, ms = 0, every = 0) => (timers.set(++last, { callback, at: now + ms, every }), last);
  const drop = (id) => timers.delete(id);
  const pass = async (ms) => {
    const end = now + ms;
    await idle();
    for (;;) {
      const due = [...timers].filter(([, { at }]) => at <= end).sort(([, a], [, b]) => a.at - b.at);
      if (!due.length) break;
      const [id, timer] = due[0];
      now = timer.at;
      if (timer.every) timer.at += timer.every;
      else drop(id);
      timer.callback();
      await idle();
    }
    now = end;
  };
  const setInterval = (callback, ms) => add(callback, ms, ms);
  return { pass, functions: { setTimeout: add, setInterval, clearTimeout: drop, clearInterval: drop } };
}

/** What an `answer` calls for a connection that breaks. */
const broken = () => {
  throw new TypeError("Failed to fetch");
};
/** What it returns for one that hangs. */
const hangs = () => new Promise(() => {});

/**
 * The page with two chats, "a" is open. `answer(method, path, body)` plays the daemon: it returns the
 * body of the answer, or [status, body]. With `desktop` it runs in the window of Mirk, which can show
 * the page of a session; `sent` is what that window was told about it. `stored` is what the browser
 * keeps from one start to the next. With `clock`, time goes on with `pass(ms)`.
 */
function openPage(answer, { desktop = false, web = false, stored = new Map(), clock = false } = {}) {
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
  const fetch = async (address, options = {}) => {
    // Only a picture is sent as it is.
    const body = typeof options.body === "string" ? JSON.parse(options.body) : options.body;
    const path = address.replace("?wait=false", "");
    const request = { path, body, ...(path !== address && { isFollowed: true }) };
    // No part of what is compared.
    requests.push(Object.defineProperties(request, { id: { value: options.headers?.["X-Mirk-Request"] }, signal: { value: options.signal } }));
    const list = path.startsWith("/api/v1/threads?") || path === "/api/v1/threads";
    const method = options.method || "GET";
    let reply = await answer?.(method, path, body);
    const [, chatPath, last] = path.match(/^(.*)\?last=(\d+)$/) || [];
    if (!reply && last) {
      // The end of the same chat, as the daemon cuts it.
      const whole = await answer?.(method, chatPath, body);
      const messages = whole?.messages;
      reply = messages ? { ...whole, messages: messages.slice(-last), message_count: messages.length } : whole;
    }
    reply ||= list ? { threads: THREADS } : {};
    const [status, data] = Array.isArray(reply) ? reply : [200, reply];
    return new Response(JSON.stringify(data), { status });
  };
  const sent = [];
  const told = [];
  const time = fakeClock();
  const listeners = new Map();
  const window = {
    MIRK_WEB: web,
    document,
    fetch,
    console,
    /** Milliseconds that went by although the test did not wait for them. */
    passed: 0,
    performance: { now: () => performance.now() + window.passed },
    Response,
    AbortController,
    crypto: globalThis.crypto,
    URL: Object.assign(class extends URL {}, { createObjectURL: ({ name = "picture" }) => `blob:${name}`, revokeObjectURL() {} }),
    Blob,
    atob,
    createImageBitmap: async (file) => {
      if (file.isBroken) throw new Error("The source image could not be decoded.");
      return { width: 100, height: 50, close() {} };
    },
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
    fire: (type, more) => (listeners.get(type) || []).forEach((listener) => listener({ type, ...more })),
    ...(desktop && {
      __MIRK_REMOTE_PAGES__: true,
      ipc: {
        postMessage(message) {
          told.push(message);
          if (message.startsWith("remote:")) sent.push(JSON.parse(message.slice(7)));
        },
      },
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
    ...(clock && time.functions),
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
  const asked = (path) => requests.filter((request) => request.path === path);
  return { window, document, element, run, show, requests, asked, sent, told, pass: time.pass };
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

test("Enter gives a message to the working tool at once, Alt+Enter after its answer", async () => {
  const page = openComposer((_, path) => isAbout(path, "messages") && [202, chat("a", "EXECUTING", "queued")], { clock: true });
  page.run(`applyThreadPayload(${JSON.stringify(chat("a", "EXECUTING"))})`);
  for (const [text, altKey] of [["In English, please", false], ["Then the docs", true]]) {
    await page.write(text);
    page.box.fire("keydown", page.box, { key: "Enter", altKey, preventDefault() {} });
    await page.pass(100);
  }
  const bodies = page.requests.filter(({ path }) => /\/messages/.test(path)).map(({ body }) => [body.prompt, body.now]);
  assert.deepEqual(bodies, [["In English, please", true], ["Then the docs", false]]);
});

test("a message that the tool has already cannot be taken back", async () => {
  const waiting = [
    { queue_id: "q1", task_id: "t1", prompt: "One", handed: true },
    { queue_id: "q2", task_id: "t2", prompt: "Two", chat: { request: { now: true } } },
    { queue_id: "q3", task_id: "t3", prompt: "Three", chat: { request: { now: false } } },
  ];
  const page = openPage((_, path) => path.endsWith("/queue/q3/now") && { session: { pending_queue: waiting.slice(0, 1) } });
  page.run(`state.sessionState = "EXECUTING"; state.liveStageSource = "claude_code"; state.pendingQueue = ${JSON.stringify(waiting)}`);
  const cards = () => page.run("pendingQueueHtml()").split('<div class="msg-queued-card').slice(1);
  const [one, two, three] = cards();
  assert.match(one, /With Claude/);
  assert.doesNotMatch(one, /<button/);
  assert.match(two, /Queued #1/);
  assert.doesNotMatch(two, /Stop and run/, "Stop would run the one that Claude has first");
  assert.doesNotMatch(two, /Send now/);
  assert.match(three, /Queued #2/);
  assert.match(three, /Send now/);
  // One that cannot join this answer holds up those behind it, until the person says otherwise.
  page.run(`state.pendingQueue = ${JSON.stringify([waiting[1], { ...waiting[1], queue_id: "q4" }])}`);
  assert.deepEqual(cards().map((card) => /Send now/.test(card)), [false, true]);
  assert.deepEqual(cards().map((card) => /Stop and run/.test(card)), [true, false]);
  page.run(`state.pendingQueue = ${JSON.stringify(waiting)}`);
  // Gemini reads nothing while it works.
  page.run('state.liveStageSource = "gemini_cli"');
  assert.doesNotMatch(cards()[2], /Send now/);
  await page.run('sendWaitingNow("q3")');
  assert.equal(page.run("state.pendingQueue.length"), 1);
});

test("the answer to a message does not take back what the tool has got meanwhile", async () => {
  const page = openListening((_, path) => {
    if (!/\/(messages|now)$/.test(path)) return;
    const task_id = path.endsWith("now") ? "t1" : `t-${page.requests.at(-1).id}`;
    const waiting = { queue_id: "q1", task_id, prompt: "One" };
    // The event is faster than the answer.
    const pending_queue = [{ ...waiting, handed: true }];
    page.hear({ event: "session_snapshot", session_id: "s-a", state: "EXECUTING", pending_queue });
    const answer = chat("a", "EXECUTING", "queued");
    return [202, { ...answer, session: { ...answer.session, pending_queue: [waiting] } }];
  });
  page.run(`applyThreadPayload(${JSON.stringify(chat("a", "EXECUTING"))})`);
  const handed = () => page.run("state.pendingQueue.map((q) => !!q.handed).join()");
  await page.run('sendPrompt({ prompt: "One" })');
  assert.equal(handed(), "true");
  await page.run('sendWaitingNow("q1")');
  assert.equal(handed(), "true");
});

test("an answer that comes late does not bring back a message that was read since", async () => {
  let id;
  const read = () => {
    const now = chat("a", "EXECUTING");
    return { ...now, messages: [...(now.messages || []), { message_id: `user-t-${id}`, role: "user", content: "One" }] };
  };
  const page = openListening((_, path) => {
    if (path.startsWith("/api/v1/threads/a?") || path === "/api/v1/threads/a") return id ? read() : chat("a", "EXECUTING");
    if (!path.includes("/messages")) return;
    id = page.requests.at(-1).id;
    const waiting = { queue_id: "q1", task_id: `t-${id}`, prompt: "One" };
    const tell = (pending_queue) => page.hear({ event: "session_snapshot", session_id: "s-a", state: "EXECUTING", pending_queue });
    tell([{ ...waiting, handed: true }]);
    tell([]);
    page.run(`applyThreadPayload(${JSON.stringify(read())})`);
    const answer = chat("a", "EXECUTING", "queued");
    return [202, { ...answer, session: { ...answer.session, pending_queue: [waiting] } }];
  });
  page.run(`applyThreadPayload(${JSON.stringify(chat("a", "EXECUTING"))})`);
  await page.run('sendPrompt({ prompt: "One" })');
  await settled();
  assert.equal(page.run("state.pendingQueue.length"), 0, "it does not wait any more");
  assert.equal(page.run('state.messages.filter((m) => m.content === "One").length'), 1);
});

test("a message that was read during an answer says so", () => {
  const page = openPage();
  const html = (reason) => page.run(`messageHtml({ role: "user", content: "One", selection_reason: ${JSON.stringify(reason)} }, 0)`);
  assert.match(html("Read during the answer"), /msg-user-note/);
  assert.doesNotMatch(html(null), /msg-user-note/);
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
  assert.equal(await loads(), 3);
  assert.equal(await loads(), 0);
});

test("an empty list says what is still going on", async () => {
  const page = openRemotePage((method, path) => {
    if (method === "POST" && path.endsWith("/scan")) return { remote_total: 0, scan: { sources: [] } };
    if (path.startsWith("/api/v1/threads?")) return { threads: [], total: 0, cloud_total: 0, remote_total: 0 };
    if (path === LIST) return listed([]);
  });
  page.run("state.threads = []; state.folders = []; toolSessions.list = []; state.activeThread = null; state.activeThreadId = null");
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

test("a running session whose chat is in the closed archive is shown above the list", async () => {
  const page = openRemotePage();
  const running = () => {
    page.run("renderRunningNow()");
    return page.element("running-now").innerHTML.includes('data-run-id="s1"');
  };
  page.run(`state.historyTab = "local"; toolSessions.list = ${JSON.stringify([remoteSession("s1", { thread_id: "part" })])}`);
  page.run('state.threads = [{ thread_id: "part", part: "earlier", main_id: "main" }, { thread_id: "main" }]');
  assert.equal(running(), false, "it is in the list");
  page.run("state.threads[1].archived = true");
  assert.equal(running(), true);
  page.run("archive.open = true");
  assert.equal(running(), false);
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
  page.window.passed += 1000;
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

/** Chats of this computer: a main chat with a branch and an earlier part, and one on its own. */
const local = (id, day, more) => ({
  thread_id: id, session_id: `s-${id}`, title: `Chat ${id}`, folder: "demo", working_dir: "C:\\work\\demo", source_agent: "claude_code",
  origin: "local", remote: false, archived: false, main_id: null, part: null, updated_at: `2026-12-${day}T10:00:00Z`, ...more,
});
const FAMILY = [
  local("main", "10"),
  local("fork", "20", { main_id: "main", part: "branch" }),
  local("before", "05", { main_id: "main", part: "earlier" }),
  local("alone", "15"),
];
const openedRows = (page) => page.list.querySelectorAll("[data-open-thread]").map((row) => row.dataset.openThread);

test("branches and earlier parts stand under their chat and open on a click", async () => {
  const page = openLivePage();
  page.run(`state.activeThread = null; state.activeThreadId = null; state.threads = ${JSON.stringify(FAMILY)}`);
  const html = page.tree("local");
  assert.deepEqual(openedRows(page), ["main", "alone"], "a chat stands where its newest part would");
  assert.match(html, /data-parts-of="main" aria-expanded="false"[^]*?1 branch · 1 earlier part</);
  await page.click('[data-parts-of="main"]');
  assert.deepEqual(openedRows(page), ["main", "fork", "before", "alone"]);
  await page.click('[data-parts-of="main"]');
  assert.deepEqual(openedRows(page), ["main", "alone"]);
  page.run('state.activeThreadId = "fork"; partsOpen.clear()');
  page.tree("local");
  assert.ok(openedRows(page).includes("fork"), "the open chat is never hidden");
  assert.equal(page.run("localChatCount()"), 2);
});

test("a hidden branch that waits for an answer says so", () => {
  const page = openLivePage();
  page.run(`state.activeThread = null; state.activeThreadId = null; state.threads = ${JSON.stringify(FAMILY)}`);
  page.tree("local");
  page.run(`addApproval("fork", ${JSON.stringify(question("q1", "fork"))})`);
  assert.equal(page.list.querySelector('[data-parts-of="main"]').dataset.state, "needs");
  assert.ok(page.list.querySelector('[data-folder-group="demo"]').classList.contains("has-waiting"));
});

test("a copy opens as the chat that it is a copy of", async () => {
  const detail = (id, more) => ({ ...chat(id, "IDLE"), thread: local(id, "10", more) });
  const page = openRemotePage((_, path) => {
    if (path === "/api/v1/threads/copy") return detail("copy", { main_id: "main", part: "same" });
    if (path === "/api/v1/threads/fork") return detail("fork", { main_id: "main", part: "branch" });
    if (path === "/api/v1/threads/main") return detail("main");
  });
  assert.equal(await page.run('openThread("copy")'), "main");
  assert.equal(page.run("state.activeThreadId"), "main");
  await page.run('openThread("fork")');
  assert.equal(page.run("state.activeThreadId"), "fork", "a branch is a chat of its own");
});

test("chats that are put away stand in a group that is loaded when it is opened", async () => {
  const away = local("away", "01", { archived: true });
  let list = [...FAMILY];
  const page = openLivePage((method, path, body) => {
    if (method === "PATCH") {
      assert.deepEqual(body, { archived: true });
      list = list.filter((t) => t.thread_id !== "alone");
      return {};
    }
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo", chat_count: 2 }] };
    if (path.includes("archived=true")) return { threads: [away] };
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: list, total: 2, archived_total: 1 };
  });
  page.run('state.activeThread = null; state.activeThreadId = "main"; state.historyTab = "local"');
  await page.run("loadFoldersAndThreads(false)");
  assert.match(page.list.innerHTML, /data-archive-fold="1" aria-expanded="false">Archived <span class="folder-count">1</);
  assert.ok(!openedRows(page).includes("away"));
  assert.ok(!page.requests.some(({ path }) => path.includes("archived=true")), "only when somebody wants them");
  await page.click("[data-archive-fold]");
  assert.ok(openedRows(page).includes("away"));
  assert.equal(page.list.querySelector('[data-archive-thread="away"]').dataset.archived, "1");
  assert.equal(page.run("localChatCount()"), 2);
  await page.click('[data-archive-thread="alone"]');
  assert.ok(!openedRows(page).includes("alone"));
  assert.ok(openedRows(page).includes("away"), "the open archive stays");
});

test("a project shows how many older chats it has and loads them", async () => {
  const older = local("older", "01");
  const page = openLivePage((_, path) => {
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo", chat_count: 3 }, { folder_name: "old", chat_count: 1 }, { folder_name: "none", chat_count: 0 }, { folder_name: "away", chat_count: 0, is_put_away: true }] };
    if (path.includes("folder=demo")) return { threads: [...FAMILY, older] };
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: FAMILY, total: 4 };
  });
  page.run('state.activeThread = null; state.activeThreadId = "main"; state.historyTab = "local"');
  await page.run("loadFoldersAndThreads(false)");
  assert.match(page.list.innerHTML, /data-folder-more="demo">1 older chat</);
  assert.match(page.list.innerHTML, /data-folder-more="old">Show 1 chat</);
  assert.equal(page.list.querySelector('[data-remove-folder="old"]'), null, "it is not empty");
  assert.ok(page.list.querySelector('[data-remove-folder="none"]'));
  assert.doesNotMatch(page.list.innerHTML, /data-fold="away"/, "its chats are in the archive");
  assert.ok(!page.run("railProjects()").some(({ name }) => name === "away"));
  await page.click('[data-folder-more="demo"]');
  assert.ok(openedRows(page).includes("older"));
  assert.equal(page.list.querySelector('[data-folder-more="demo"]'), null);
  await page.run("loadFoldersAndThreads(false)");
  assert.ok(openedRows(page).includes("older"), "news leave what was loaded");
});

test("news ask for as many chats as are loaded", async () => {
  const many = Array.from({ length: 200 }, (_, i) => local(`t${i}`, "10"));
  const next = { updated_at: "2026-12-10T10:00:00Z", thread_id: "t199" };
  const page = openRemotePage((_, path) => {
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.includes("before=")) return { threads: [local("last", "01")] };
    if (path.startsWith("/api/v1/threads?")) return { threads: many, total: 201, has_more: true, next_cursor: next };
  });
  await page.run("loadFoldersAndThreads(false)");
  await page.run("loadMoreThreads()");
  page.requests.length = 0;
  await page.run("loadFoldersAndThreads(false)");
  assert.ok(page.requests.some(({ path }) => path === "/api/v1/threads?limit=400&archived=false"));
});

test("an older answer does not bring a deleted chat back", async () => {
  let release;
  const waits = new Promise((done) => (release = done));
  let calls = 0;
  const page = openRemotePage(async (_, path) => {
    if (path.includes("origin=remote")) return { threads: [] };
    if (!path.startsWith("/api/v1/threads?")) return;
    if (++calls > 1) return { threads: [local("alone", "15")] };
    await waits;
    return { threads: FAMILY };
  });
  const first = page.run("loadFoldersAndThreads(false)");
  await page.run("loadFoldersAndThreads(false)");
  release();
  await first;
  assert.ok(!page.run('state.threads.some((t) => t.thread_id === "main")'));
});

test("a search finds names without their accents, and what only the daemon knows", async () => {
  const chats = [local("t", "10", { title: "İSTANBUL Işıkları" }), local("u", "11", { title: "Something else" }), local("v", "12")];
  const page = openLivePage((_, path) => path.includes("q=") && { threads: [chats[1]] });
  let search;
  page.window.setTimeout = (callback) => ((search = callback), 1);
  page.run(`state.activeThread = null; state.activeThreadId = null; state.threads = ${JSON.stringify(chats)}; state.historyTab = "local"`);
  const type = (text) => page.run(`state.searchQuery = ${JSON.stringify(text)}; searchThreadsOnServer(); renderFolderTree()`);
  type(" istanbul isik ");
  assert.deepEqual(openedRows(page), ["t"]);
  await search();
  assert.deepEqual(openedRows(page), ["u", "t"]);
  assert.ok(page.requests.some(({ path }) => path === "/api/v1/threads?limit=200&q=istanbul+isik"));
  type("nothing");
  assert.match(page.list.innerHTML, /Searching…/);
  page.run("clearSearch(); renderFolderTree()");
  assert.deepEqual(openedRows(page), ["v", "u", "t"]);
});

test("a new chat is made once, beside the open one, and an unused one is taken again", async () => {
  const sent = [];
  let refused = false;
  const page = openRemotePage((method, path, body) => {
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo", working_dir: "C:\\work\\demo" }] };
    if (path === "/api/v1/threads" && method === "POST") {
      sent.push(body);
      return refused && body.working_dir === "C:\\work\\tree" ? [400, { error: "gone" }] : [201, { thread_id: "new" }];
    }
    if (path === "/api/v1/threads/new") return { ...chat("new", "IDLE"), thread: local("new", "27") };
  });
  page.run(`state.folders = [{ folder_name: "demo", working_dir: "C:\\\\work\\\\demo" }]; state.activeThread = ${JSON.stringify(local("main", "10", { working_dir: "C:\\work\\tree" }))}`);
  const both = await Promise.all([page.run('createNewThread("demo")'), page.run('createNewThread("demo")')]);
  assert.deepEqual(both, ["new", "new"]);
  assert.deepEqual(sent, [{ folder: "demo", working_dir: "C:\\work\\tree", title: "New chat", reuse_empty: true }]);
  refused = true;
  page.run('state.activeThread.working_dir = "C:\\\\work\\\\tree"');
  await page.run('createNewThread("demo")');
  assert.equal(sent.at(-1).working_dir, "C:\\work\\demo", "the folder of the open chat is gone: the project's own");
});

test("when chats change elsewhere the open one follows", async () => {
  let state = { ...chat("copy", "IDLE"), thread: local("copy", "10", { main_id: "main", part: "same" }) };
  const page = openRemotePage((_, path) => {
    if (path.startsWith("/api/v1/threads/copy")) return state;
    if (path === "/api/v1/threads/main") return { ...chat("main", "IDLE"), thread: local("main", "10") };
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: [local("main", "10", { title: "New name" })] };
  });
  const open = () => page.run(`state.activeThread = ${JSON.stringify(local("copy", "10"))}; state.activeThreadId = "copy"`);
  open();
  await page.run("onChatsChanged()");
  assert.equal(page.run("state.activeThreadId"), "main");
  await page.run("onChatsChanged()");
  assert.equal(page.run("state.activeThread.title"), "New name");
  state = [404, { error: "Thread not found" }];
  open();
  await page.run("onChatsChanged()");
  assert.equal(page.run("state.activeThreadId"), "main", "the deleted chat is left");
});

test("a chat that is deleted elsewhere while it works is left", async () => {
  let isGone = false;
  let working = ["s-main"];
  const page = openRemotePage((_, path) => {
    if (path.startsWith("/api/v1/threads/main")) return isGone ? [404, { error: "Thread not found" }] : chat("main", "EXECUTING");
    if (path === "/api/v1/threads/b") return chat("b", "IDLE");
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: [local("b", "10")], working_sessions: working };
  });
  page.run(`applyThreadPayload(${JSON.stringify(chat("main", "EXECUTING"))})`);
  await page.run("onChatsChanged()");
  assert.equal(page.run("state.activeThreadId"), "main");
  isGone = true;
  working = [];
  await page.run("onChatsChanged()");
  await settled();
  assert.equal(page.run("state.activeThreadId"), "b");
  assert.equal(page.run("isSessionWorking()"), false);
  page.run(`applyThreadPayload(${JSON.stringify(chat("main", "EXECUTING"))})`);
  await page.run('refreshActiveChat("s-main")');
  assert.equal(page.run("state.activeThreadId"), "b", "a look at the chat itself says it too");
});

test("older chats of a project come with one click, also behind pages that are known", async () => {
  const cursor = (id) => ({ updated_at: "2026-12-10T10:00:00Z", thread_id: id });
  const pages = [
    { threads: FAMILY.slice(0, 2), has_more: true, next_cursor: cursor("p1") },
    { threads: [local("hidden", "04", { main_id: "main", part: "same" }), FAMILY[3]], has_more: true, next_cursor: cursor("p2") },
    { threads: [local("older", "01")], has_more: true, next_cursor: cursor("p3") },
    { threads: [local("oldest", "01")] },
  ];
  const asked = [];
  const page = openRemotePage((_, path) => {
    if (path.includes("folder=demo")) {
      const at = Number(/before_id=p(\d)/.exec(path)?.[1] || 0);
      asked.push(at);
      return pages[at];
    }
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: FAMILY };
  });
  await page.run("loadFoldersAndThreads(false)");
  const has = (id) => page.run(`state.threads.some((t) => t.thread_id === "${id}")`);
  await page.run('loadOlderOfFolder("demo")');
  assert.deepEqual(asked, [0, 1, 2]);
  assert.ok(has("older") && !has("oldest"));
  await page.run('loadOlderOfFolder("demo")');
  assert.ok(has("oldest"));
});

test("a chat gets a new name in the list", async () => {
  let title = "Chat alone";
  const page = openLivePage((method, path, body) => {
    if (method === "PATCH") return (title = body.title) && {};
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: [local("alone", "15", { title })] };
  });
  page.run(`state.activeThread = null; state.activeThreadId = null; state.threads = ${JSON.stringify(FAMILY)}`);
  page.tree("local");
  let field;
  let press;
  let kept = false;
  page.document.createElement = () => {
    const addEventListener = (type, listener) => type === "keydown" && (press = (key) => listener({ key, stopPropagation() {}, preventDefault: () => (kept = true) }));
    return (field = Object.assign(fakeElement(), { addEventListener, select() {} }));
  };
  const start = () => page.run("startRename").call(null, page.list.querySelector('[data-thread-id="alone"]'));
  start();
  assert.equal(field.value, "Chat alone");
  const before = page.list.innerHTML;
  page.run('state.threads.push({ thread_id: "z", title: "Z", folder: "demo", source_agent: "mirk" }); renderFolderTree()');
  assert.equal(page.list.innerHTML, before, "the field stays while somebody writes");
  field.value = "  A   better name ";
  press("Enter");
  assert.ok(kept, "the row that takes the focus must not get the key too");
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(title, "A better name");
  assert.match(page.list.innerHTML, /A better name/);
  start();
  field.value = "Not this";
  press("Escape");
  assert.equal(title, "A better name");
});

test("the open chat leaves its project when it is put away", async () => {
  let archived = false;
  const own = () => local("alone", "15", { archived });
  const page = openLivePage((method, path, body) => {
    if (method === "PATCH") return ({ archived } = body) && {};
    if (path === "/api/v1/threads/alone?last=1") return { ...chat("alone", "IDLE"), thread: own() };
    if (path.includes("origin=remote") || path.includes("pinned=true")) return { threads: [] };
    if (path.startsWith("/api/v1/threads?")) return { threads: archived ? [local("b", "14")] : [own(), local("b", "14")], archived_total: Number(archived) };
  });
  page.run(`state.historyTab = "local"; state.activeThread = ${JSON.stringify(own())}; state.activeThreadId = "alone"`);
  await page.run("loadFoldersAndThreads(false)");
  assert.deepEqual(openedRows(page), ["alone", "b"]);
  await page.click('[data-archive-thread="alone"]');
  assert.deepEqual(openedRows(page), ["b"]);
  assert.equal(page.run("state.activeThreadId"), "alone", "it stays open");
  // Taken back in another window.
  archived = false;
  page.run('chatLists.get("local").query = { archived: "false", folder: "none" }');
  const { fetch } = page.window;
  page.window.fetch = (path, options) => (path.includes("folder=none") ? new Response('{"threads":[]}') : fetch(path, options));
  await page.run("onChatsChanged()");
  assert.equal(page.run("state.activeThread.archived"), false);
});

test("a page of older chats stays when an older look at the list ends after it", async () => {
  let release;
  const waits = new Promise((done) => (release = done));
  let isHeld = false;
  const next = { updated_at: "2026-12-10T10:00:00Z", thread_id: "main" };
  const page = openRemotePage(async (_, path) => {
    if (path.includes("origin=remote")) return { threads: [] };
    if (path.includes("before=")) return { threads: [local("older", "01")] };
    if (!path.startsWith("/api/v1/threads?")) return;
    if (isHeld) await waits;
    return { threads: FAMILY, total: 5, has_more: true, next_cursor: next };
  });
  await page.run("loadFoldersAndThreads(false)");
  isHeld = true;
  const look = page.run("loadFoldersAndThreads(false)");
  await page.run("loadMoreThreads()");
  release();
  await look;
  assert.ok(page.run('state.threads.some((t) => t.thread_id === "older")'));
  assert.equal(page.run("nextPageCursor()"), null, "there are no more");
});

test("the chat that the person opens during the start stays open", async () => {
  let release;
  const waits = new Promise((done) => (release = done));
  const page = openRemotePage(async (_, path) => {
    if (path.startsWith("/api/v1/threads?")) return { threads: [local("first", "20"), local("b", "10")] };
    const id = path.split("/").pop();
    if (id === "last") await waits;
    if (["first", "last", "b"].includes(id)) return { ...chat(id, "IDLE"), thread: local(id, "10") };
  }, { stored: new Map([["mirk-last-thread-id", "last"]]) });
  page.run("state.activeThread = null; state.activeThreadId = null");
  const start = page.run("loadFoldersAndThreads(true)");
  await settled();
  const click = page.run('showThread("b")');
  release();
  await Promise.all([start, click]);
  assert.equal(page.run("state.activeThreadId"), "b");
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
  page.window.passed += 1000;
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
  await page.element("chat-scroller").fire("click", column.querySelector("[data-claude-page]"));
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
      selector === ".popover-menu.is-open, .app-menu.is-open"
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

test("what a tool has left running is shown and can be stopped", async () => {
  const since_ms = Date.now() - 65 * 60000;
  const server = { id: "t1", title: "Start the <shop>", command: "npm run dev", since_ms };
  const words = "Exit code 1";
  const tests = { id: "t2", title: "npm test", command: "npm test", since_ms, ended: { how: "failed", words } };
  let answer = { found: true, tasks: [server, tests] };
  const page = openComposer((_, path) => {
    if (path.endsWith("/stop")) return answer;
    if (isAbout(path, "messages")) return [202, chat("a", "EXECUTING")];
  });
  page.run(`applyThreadPayload(${JSON.stringify({ ...chat("a", "IDLE"), background_work: [server] })})`);
  const box = page.element("background-work");
  assert.equal(box.hidden, false);
  assert.match(box.innerHTML, /title="npm run dev">Start the &lt;shop&gt;</);
  assert.match(box.innerHTML, /data-background-stop="t1"\s+aria-label="Stop Start the &lt;shop&gt;">Stop</);
  assert.equal(page.run(`runningFor(${since_ms}, ${since_ms + 65 * 60000})`), "1 h 5 min");
  assert.equal(page.run("runningFor(5, 59000)"), "just started");
  assert.equal(page.run("runningFor(0, 119999)"), "1 min");

  const press = async (data) => {
    const btn = { dataset: data, disabled: false };
    await box.fire("click", { closest: () => btn });
    assert.equal(btn.disabled, false);
    await settled();
  };
  await press({ backgroundStop: "t1" });
  assert.equal(page.requests.at(-1).path, "/api/v1/threads/a/background/t1/stop");
  assert.match(box.innerHTML, /data-background-stop="t1" disabled\s+[^>]*>Stopping…</, "Claude has not answered yet");
  assert.match(box.innerHTML, /is-failed" title="Exit code 1"/);

  // The event says that it is over.
  page.run(`showBackgroundWork(${JSON.stringify([tests])})`);
  assert.doesNotMatch(box.innerHTML, /t1/);
  assert.equal(page.run("endingInBackground.size"), 0);

  // The message tells the agent what it needs, also one that did not start the command.
  page.requests.length = 0;
  await press({ backgroundTell: "t2" });
  const sent = page.requests.find(({ path }) => /\/messages/.test(path));
  assert.match(JSON.stringify(sent.body), /This background command has failed: npm test\\+nThe tool said: Exit code 1/);

  answer = { found: true, tasks: [] };
  await press({ backgroundStop: "t2" });
  assert.equal(box.hidden, true);

  // An event belongs to its chat, and another chat starts without the list.
  page.run(`showBackgroundWork(${JSON.stringify([server])})`);
  page.run(`applyThreadPayload(${JSON.stringify(chat("b", "IDLE"))})`);
  assert.equal(box.hidden, true);
});

test("a command that does not stop gets its button back", async () => {
  const server = { id: "t1", title: "Shop", command: "npm run dev", since_ms: 1 };
  let answer = { found: true, tasks: [server] };
  const page = openPage((_, path) => path.endsWith("/stop") && answer, { clock: true });
  page.run(`applyThreadPayload(${JSON.stringify({ ...chat("a", "IDLE"), background_work: [server] })})`);
  const box = page.element("background-work");
  await page.run('stopInBackground("t1")');
  assert.match(box.innerHTML, /Stopping…/);
  await page.pass(11000);
  assert.match(box.innerHTML, />Stop</);
  assert.match(page.element("mirk-toast").textContent, /"Shop" did not stop/);
  // It has ended, but this chat was not open then.
  await page.run('stopInBackground("t1")');
  page.element("mirk-toast").textContent = "";
  page.run("state.backgroundWork = []");
  await page.pass(11000);
  assert.equal(page.element("mirk-toast").textContent, "");
  page.run(`showBackgroundWork(${JSON.stringify([server])})`);
  answer = [404, { error: "Thread not found" }];
  await page.run('stopInBackground("t1")');
  assert.match(box.innerHTML, />Stop</);
  assert.equal(page.element("mirk-toast").textContent, "Thread not found");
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
    send() {}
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
    if (path === "/api/v1/threads/a") return chats.length ? chat("a", "IDLE") : [404, { error: "Thread not found" }];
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
  const again = { command: "npm test -- cart", status: "passed" };
  const corrected = card({ ...own, verdict: "unverified", tests: { status: "passed", runs: [{ ...run, is_old: true }, again] } });
  assert.match(corrected, /title="npm test: failed, before the last change of a file\nnpm test -- cart: passed"/);
});

test("an answer says why no Judge looked at it, and what a correction brought", () => {
  const page = openPage();
  const card = (arbiter) => page.run(`renderArbiterVerdictCard(${JSON.stringify(arbiter)}, 0)`);
  const own = { judge_model_slug: "mirk-internal-arbiter", issues: [], score: 100, verdict: "unverified" };
  const passed = { status: "passed", runs: [{ command: "npm test", status: "passed" }] };
  const failed = { status: "failed", runs: [{ command: "npm <test>", status: "failed" }] };
  const decided = card({ ...own, course: "tests_decided", tests: passed, summary: "The change is <small>." });
  assert.match(decided, /Tests passed.*title="The change is &lt;small&gt;.">No Judge needed</s);
  assert.doesNotMatch(decided, /arbiter-verdict-card/, "one line is enough");
  const silent = card({ ...own, course: "no_answer", summary: 'The Judge did not answer: "limit"' });
  assert.match(silent, /title="The Judge did not answer: &quot;limit&quot;">The Judge did not answer</);

  const judged = {
    judge_model_slug: "gpt", judge_model_name: "GPT", verdict: "advisory", score: 100, judge_unscored: true, initial_score: 85,
    issues: ["No test for an empty list"], findings: [{ severity: "medium", text: "No test for an empty list" }],
    criteria: [{ name: "correctness", score: 85 }], refinement_applied: true,
  };
  const settled = card({ ...judged, course: "settled_by_tests", tests: passed });
  assert.match(settled, /Judge 85 before/);
  assert.match(settled, /It has not looked at the corrected answer again/);
  assert.match(settled, />Corrected</);
  assert.match(settled, /Worked in.*No test for an empty list/s);
  for (const wrong of [/No score/, /Ask to fix/, /Correctness/, /Advisory/]) assert.doesNotMatch(settled, wrong);
  // What Mirk itself found in the corrected answer is still open.
  const leaked = { ...judged, course: "settled_by_tests", tests: passed, issues: [...judged.issues, "A <secret> was in it"] };
  assert.match(card(leaked), /Advisory.*A &lt;secret&gt; was in it.*Worked in.*No test for an empty list.*Ask to fix this</s);
  assert.doesNotMatch(card(leaked), />Corrected</);
  assert.match(page.run(`judgeFixPrompt(${JSON.stringify(leaked)})`), /in your last reply:\n- A <secret> was in it$/);

  const back = { ...judged, verdict: "needs_changes", course: "sent_back", tests: failed };
  for (const arb of [back, { ...own, verdict: "needs_changes", course: "sent_back", tests: failed, issues: ["Failed: npm <test>"], summary: "The tests fail: npm <test>." }]) {
    const html = card(arb);
    assert.match(html, /The tests fail after one correction\./);
    assert.match(html, /Ask to fix the failed test</);
    assert.doesNotMatch(html, /No score|npm <test>/);
    assert.match(page.run(`judgeFixPrompt(${JSON.stringify(arb)})`), /The tests fail after your correction\..*\n- npm <test>$/s);
  }

  const old = card({ ...judged, judge_unscored: false, score: 96 });
  assert.match(old, /85 → 96 · refined/);
  assert.match(old, /Ask to fix this</);
  assert.match(card({ ...judged, initial_score: null }), /No score/);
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

const limit = (label, used_percent, more) => ({ key: label, label, used_percent, resets_at: null, scope: null, ...more });

test("the limits of a tool stand in one line, and all of them with their time in its title", () => {
  const page = openPage();
  const told = Math.floor(new Date().setHours(9, 5, 0, 0) / 1000);
  const end = Math.floor(new Date().setHours(23, 30, 0, 0) / 1000);
  const usage = (provider_id, windows, more) => ({ provider_id, windows, source: "", unlimited: false, note: null, fetched_at: told, ...more });
  const all = [
    usage("open_ai_codex", [limit("5h", 20, { resets_at: end }), limit("Weekly", 40)]),
    usage("claude_code", [limit("5h", 10), limit("Weekly · Opus", 90, { scope: "opus" })]),
    // Every group has two limits.
    usage("grouped", [
      limit("Gemini · 5h", 40, { scope: "gemini" }),
      limit("Gemini · Weekly", 30, { scope: "gemini" }),
      limit("<b>Claude</b> · 5h", 5, { scope: "claude" }),
      limit("<b>Claude</b> · Weekly", 10, { scope: "claude" }),
    ]),
    usage("antigravity", [], { note: 'Nothing is told "yet"' }),
  ];
  page.run(`state.usage = ${JSON.stringify(all)}`);
  const line = (id) => page.run(`providerLimitLine("${id}")`);
  assert.equal(line("open_ai_codex"), "5h 80% · Weekly 60%");
  assert.equal(line("claude_code"), "5h 90%");
  assert.equal(line("grouped"), "Gemini · 5h 60% · &lt;b&gt;Claude&lt;/b&gt; · Weekly 90%");
  assert.equal(line("antigravity"), "", "no number that nobody told");
  assert.equal(
    page.run('providerLimitTitle("open_ai_codex")'),
    "5h 80% left, resets 11:30 PM\nWeekly 60% left\nAs of 09:05 AM"
  );

  const models = [{ slug: "m", name: "M", api_model_id: "m", provider_id: "grouped" }];
  const providers = [
    provider("grouped", "Grouped", { models }),
    provider("antigravity", "Antigravity", { models: [{ ...models[0], slug: "agy-m", provider_id: "antigravity" }] }),
  ];
  page.run(`state.providers = ${JSON.stringify(providers)}; renderModelPopover()`);
  const list = page.element("model-list").innerHTML;
  assert.match(list, /title="Gemini · 5h 60% left\n[^"]*&lt;b&gt;Claude&lt;\/b&gt; · 5h 95% left/);
  assert.match(list, /title="Nothing is told &quot;yet&quot;"/);
});

test("a look at the models or the providers asks for new limits, also right after the start", async () => {
  const page = openComposer();
  const usage = () => page.requests.map(({ path }) => path).filter((path) => path.startsWith("/api/v1/providers/usage"));
  await page.run("loadUsage()");
  await page.run("loadUsage()");
  assert.deepEqual(usage(), ["/api/v1/providers/usage"]);
  await page.element("model-pill-btn").fire("click");
  assert.deepEqual(usage().slice(1), ["/api/v1/providers/usage?look=1"]);
  await page.element("model-pill-btn").fire("click");
  assert.equal(usage().length, 2, "closing it is no look");
  page.run('openBrainModal("bench")');
  assert.equal(usage().length, 2);
  page.run('openBrainModal("companies")');
  assert.deepEqual(usage().slice(2), ["/api/v1/providers/usage?look=1"]);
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
  assert.match(page.element("toggle-terminal-top-btn").title, /works on this computer only/);
  page.run("toggleTerminalDock()");
  assert.equal(page.element("workspace-terminal-dock").hidden, true);
  assert.equal(page.element("open-in-claude-btn").style.display, "none");
  assert.match(skills.innerHTML, /data-skill-name="owner\/repo"/, "it can still go with the message");
  assert.doesNotMatch(skills.innerHTML, /data-install-skill/);
  assert.ok(!page.requests.some(({ path }) => /\/terminal|\/skills\/installed/.test(path)));
  page.show("a");
  assert.equal(page.element("workspace-terminal-dock").hidden, false);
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
  await page.element("chat-scroller").fire("click", page.column.querySelector("[data-take-over]"));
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
    page.window.passed += 1000;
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
  assert.doesNotMatch(html, /token-work/, "an answer of an older Mirk has no times");
});

test("the token report says how long answers take and what Auto and the Judge did", async () => {
  const sums = { calls: 2, fresh: 1000, cached: 9000, output: 500 };
  const report = { total: sums, by_purpose: [], by_model: [] };
  let work = {
    models: [
      { name: "<b>Opus</b>", answers: 42, first_ms: 4000, done_ms: 80_000 },
      { name: "Haiku", answers: 5, first_ms: null, done_ms: 640 },
      { name: "Sonnet", answers: 6, first_ms: null, done_ms: null },
    ],
    chosen: 58,
    changed: 3,
    judge: { answers: 12, corrected: 5, check_ms: 40_400, tokens: 340_000, at_least: true },
  };
  const page = openConnectPage((_, path) => (path.startsWith("/api/v1/tokens") ? { report, work } : undefined));
  const box = page.element("token-report");
  const lines = async () => {
    await page.run("loadTokenReport()");
    assert.equal(box.hidden, false);
    const [, ours = ""] = box.innerHTML.split('<div class="token-work">');
    return [...ours.matchAll(/<(li|p)>(.*?)<\/\1>/g)].map((found) => found[2].replace(/<\/?b>/g, ""));
  };
  assert.deepEqual(await lines(), [
    "&lt;b&gt;Opus&lt;/b&gt; · first sign after 4 s · done after 1 min 20 s · 42 answers",
    "Haiku · done after 0.6 s · 5 answers",
    "Sonnet · 6 answers",
    "Half of the answers were faster than these times.",
    "Auto changed the model in 3 of 58 answers.",
    "The Judge read 12 answers. With the corrections this took about 40 s per answer and used at least 340K tokens. 5 answers were corrected.",
  ]);

  // Not one model with enough answers yet, and a Judge that tells no numbers.
  work = { models: [], chosen: 7, changed: 0, judge: { answers: 1, corrected: 0, check_ms: null, tokens: 0, at_least: true } };
  assert.deepEqual(await lines(), [
    "Auto never changed the model in 7 answers.",
    "The Judge read 1 answer. No answer was corrected.",
  ]);
  work = { models: [], chosen: 0, changed: 0, judge: { answers: 0, corrected: 0, check_ms: null, tokens: 0, at_least: false } };
  assert.deepEqual(await lines(), []);
});

/* ---------- The message box and the cards above it ---------- */

/** The page with a message box that can be written in. `answer` and `stored` are those of `openPage`. */
function openComposer(answer, options) {
  const page = openPage(answer, options);
  const box = page.element("composer-input");
  box.dispatchEvent = () => box.fire("input");
  box.setRangeText = (text, start, end) => (box.value = box.value.slice(0, start) + text + box.value.slice(end));
  // The draft is written down a moment after the last key.
  if (!options?.clock) page.window.setTimeout = (callback, ms) => (ms === 400 ? void callback() : 0);
  page.queue = withContents(page.element("chat-queue"), page.document);
  page.run("bindEvents()");
  page.box = box;
  page.write = (text) => ((box.value = text), box.fire("input"));
  page.skills = () => page.run("[...state.attachedSkills].join()");
  page.toast = () => page.element("mirk-toast").textContent;
  return page;
}
const withMessages = (id, ...contents) => ({
  ...chat(id, "IDLE"),
  messages: contents.map((content, i) => ({ message_id: `${id}${i}`, role: i % 2 ? "assistant" : "user", content })),
});

test("every chat keeps the text that is not sent, also over a restart", async () => {
  const stored = new Map();
  const page = openComposer(null, { stored });
  await page.write("drop the old tables");
  page.run('state.attachedSkills.add("owner/sql")');
  page.show("b");
  assert.equal(page.box.value, "");
  assert.equal(page.skills(), "");
  await page.write("only a question");
  page.show("a");
  assert.equal(page.box.value, "drop the old tables");
  assert.equal(page.skills(), "owner/sql");

  const next = openComposer(null, { stored });
  assert.equal(next.box.value, "drop the old tables");
  assert.equal(next.skills(), "owner/sql");
  next.show("b");
  assert.equal(next.box.value, "only a question");
});

test("a sent text is no draft any more, and what is written in another chat stays", async () => {
  const stored = new Map();
  const page = openComposer(
    async (_, path) => {
      if (!isAbout(path, "messages")) return;
      page.show("b");
      await page.write("for b");
      return chat("a", "COMPLETED", "completed");
    },
    { stored }
  );
  await page.write("fix it");
  assert.match(stored.get("mirk-drafts"), /fix it/);
  await page.run("sendPrompt()");
  assert.doesNotMatch(stored.get("mirk-drafts"), /fix it/);
  assert.equal(page.box.value, "for b");
  page.show("a");
  assert.equal(page.box.value, "");
});

test("a text from before there is any chat goes along to the new one only", async () => {
  const stored = new Map();
  const page = openComposer(
    (method, path) => {
      if (method === "POST" && path === "/api/v1/threads") return { thread_id: "new" };
      if (path === "/api/v1/threads/new") return chat("new", "IDLE");
      if (path === "/api/v1/threads/new/messages") return withMessages("new", "hello", "Hi");
    },
    { stored }
  );
  page.run("state.activeThread = state.activeThreadId = null");
  await page.write("hello");
  page.run(`applyThreadPayload(${JSON.stringify(withMessages("b", "Before", "Done"))})`);
  assert.equal(page.box.value, "", "that chat is about something else");
  page.run('state.activeThread = state.activeThreadId = null; fillComposer(drafts.get(""))');
  await page.run("sendPrompt()");
  assert.equal(page.requests.find(({ path }) => path === "/api/v1/threads/new/messages").body.prompt, "hello");
  assert.equal(page.box.value, "");
  assert.equal(stored.get("mirk-drafts"), "[]");
  page.run("state.activeThread = state.activeThreadId = null");
  await page.write("one more");
  page.show("a");
  assert.equal(page.box.value, "one more", "a chat without messages is a new one");
  // The box was empty in the chat that opened first, but the text is not lost.
  page.run("state.activeThread = state.activeThreadId = null; dropDraft('a')");
  await page.write("for later");
  page.run(`applyThreadPayload(${JSON.stringify(withMessages("b", "Before", "Done"))})`);
  assert.equal(page.box.value, "");
  page.show("a");
  assert.equal(page.box.value, "for later");
});

/** An answer that comes when the test lets it. */
function held() {
  let release;
  const waits = new Promise((done) => (release = done));
  return { waits, release };
}

test("what is written while another chat opens belongs to that one", async () => {
  const { waits, release } = held();
  const page = openComposer(async (method, path) => {
    if (method === "POST" && path === "/api/v1/threads") return { thread_id: "new" };
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/threads/b") return waits.then(() => withMessages("b", "Before", "Done"));
  });
  await page.write("for a");
  let opens = page.run('showThread("b")');
  await page.write("for a, for b");
  release();
  await opens;
  assert.equal(page.box.value, ", for b");
  page.show("a");
  assert.equal(page.box.value, "for a");
  opens = page.run('createNewThread("demo")');
  await page.write("for anew plan");
  await opens;
  assert.equal(page.box.value, "new plan");
  page.show("a");
  assert.equal(page.box.value, "for a");
  // A second click because it takes so long, and a message that comes back into the first chat.
  page.run("dropDraft('b')");
  const slow = held();
  const { fetch } = page.window;
  page.window.fetch = (path, options) => (path === "/api/v1/threads/b" ? slow.waits.then(() => fetch(path, options)) : fetch(path, options));
  const clicks = [page.run('showThread("b")')];
  await page.write("for a one");
  clicks.push(page.run('showThread("b")'));
  await page.write("for a one two");
  slow.release();
  await Promise.all(clicks);
  assert.equal(page.box.value, " one two");
  page.run("dropDraft('b')");
  page.show("a");
  assert.equal(page.box.value, "for a");
  opens = page.run('showThread("b")');
  page.run('giveBack("a", { prompt: "came back" }, { isBelow: true })');
  assert.equal(page.box.value, "for a\n\ncame back");
  await opens;
  assert.equal(page.box.value, "");
  page.show("a");
  assert.equal(page.box.value, "for a\n\ncame back");
  await page.write("for a");
  await page.run('showThread("b")');
  await page.write(", for b");
  page.show("a");
  // The chat did not open, and what is written after that belongs to the one that stayed.
  page.window.fetch = async () => new Response("{}", { status: 500 });
  await page.run('showThread("b")');
  await page.write("for a and more");
  page.show("b");
  assert.equal(page.box.value, ", for b");
  page.show("a");
  assert.equal(page.box.value, "for a and more");
});

test("a message that is sent while another chat opens goes to that one", async () => {
  let isBroken = false;
  const page = openComposer(async (method, path) => {
    if (isBroken) return [500, {}];
    if (method === "POST" && path === "/api/v1/threads") return { thread_id: "new" };
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/threads/new/messages") return withMessages("new", "new plan", "Fine");
  });
  await page.write("for a");
  const opens = page.run('createNewThread("demo")');
  await page.write("for anew plan");
  await Promise.all([page.run("sendPrompt()"), page.run("sendPrompt()"), opens]);
  const sent = page.requests.filter(({ path }) => path.endsWith("/messages"));
  assert.deepEqual(sent.map(({ path, body }) => [path, body.prompt]), [["/api/v1/threads/new/messages", "new plan"]]);
  page.show("a");
  assert.equal(page.box.value, "for a");
  isBroken = true;
  const fails = page.run('showThread("b")');
  await page.write("for a and b");
  await page.run("sendPrompt()");
  await fails;
  assert.equal(page.box.value, "for a and b", "nobody knows where it should go");
  assert.equal(page.requests.filter(({ path }) => path.endsWith("/messages")).length, 1);
});

test("what is written while the first message makes its chat stays", async () => {
  const { waits, release } = held();
  const page = openComposer(async (method, path) => {
    if (method === "POST" && path === "/api/v1/threads") return waits.then(() => ({ thread_id: "new" }));
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/threads/new/messages") return withMessages("new", "hello", "Hi");
  });
  page.run("state.activeThread = state.activeThreadId = null");
  await page.write("hello");
  const sends = page.run("sendPrompt()");
  await page.write("hello and then");
  release();
  await sends;
  assert.equal(page.requests.find(({ path }) => path === "/api/v1/threads/new/messages").body.prompt, "hello");
  assert.equal(page.box.value, "and then");
  page.run("dropDraft('new'); state.activeThread = state.activeThreadId = null");
  await page.write("helo");
  const again = page.run("sendPrompt()");
  await page.write("hello there");
  await again;
  assert.equal(page.box.value, "hello there", "it was corrected too late");
});

test("the text of a chat that is gone is there after a restart", async () => {
  const stored = new Map();
  const page = openComposer(null, { stored });
  await page.write("half a plan");
  page.run("closeOpenChat()");
  assert.equal(page.box.value, "half a plan");
  page.show("b");
  page.window.fire("pagehide");
  assert.deepEqual(JSON.parse(stored.get("mirk-drafts")).map(([id, { prompt }]) => [id, prompt]), [["b", "half a plan"]]);
});

test("the text of a chat that became a copy while another one was open is not lost", async () => {
  const page = openComposer((_, path) => {
    if (path === "/api/v1/threads/a?last=1") return { thread: local("a", "10", { main_id: "b", part: "same" }) };
    if (path === "/api/v1/threads/old?last=1") return { thread: local("old", "01") };
    if (path.startsWith("/api/v1/threads?")) return { threads: [local("b", "10")] };
  });
  await page.write("half a plan");
  page.run('drafts.set("old", { prompt: "older", skills: [], skillMeta: [] })');
  page.show("b");
  await page.write("more");
  await page.run("loadFoldersAndThreads(false)");
  await settled();
  assert.equal(page.box.value, "half a plan\n\nmore");
  assert.equal(page.run('drafts.get("old").prompt'), "older");
  page.requests.length = 0;
  await page.run("loadFoldersAndThreads(false)");
  await settled();
  assert.ok(!page.requests.some(({ path }) => path.includes("last=1")), "asked once");
});

test("a chat that turns out to be a copy hands its text to the chat of the list", async () => {
  const copy = { ...chat("copy", "IDLE"), thread: local("copy", "10", { main_id: "main", part: "same" }) };
  const stored = new Map();
  const page = openComposer(
    (_, path) => {
      if (path === "/api/v1/threads/copy") return copy;
      if (path === "/api/v1/threads/main") return withMessages("main", "One", "Two");
    },
    { stored }
  );
  const openCopy = (text) => {
    page.run(`applyThreadPayload(${JSON.stringify({ ...copy, thread: { ...copy.thread, part: null } })})`);
    return page.write(text);
  };
  await openCopy("half a text");
  await page.run('openThread("copy")');
  assert.equal(page.run("state.activeThreadId"), "main");
  assert.equal(page.box.value, "half a text");
  await openCopy("more of it");
  await page.run('openThread("copy")');
  assert.equal(page.box.value, "more of it\n\nhalf a text");
  // The chat of the list is open, and the copy still holds something.
  page.run('drafts.set("copy", { prompt: "old", skills: ["owner/sql"], skillMeta: [] })');
  await page.run('openThread("copy")');
  assert.equal(page.box.value, "old\n\nmore of it\n\nhalf a text");
  assert.equal(page.skills(), "owner/sql");
  assert.deepEqual(JSON.parse(stored.get("mirk-drafts")).map(([id]) => id), ["main"]);
});

test("two windows do not bring back what the other one sent or changed", async () => {
  const stored = new Map();
  const pages = [openComposer(null, { stored }), openComposer(null, { stored })];
  const [one, two] = pages;
  /** The browser tells the other window what was written. */
  const tell = (page, before) => page.window.fire("storage", { key: "mirk-drafts", oldValue: before, newValue: stored.get("mirk-drafts") });
  const write = async (page, other, text) => {
    const before = stored.get("mirk-drafts") ?? null;
    await page.write(text);
    tell(other, before);
  };
  await write(one, two, "from one");
  assert.equal(two.box.value, "from one", "nobody writes there");
  await write(one, two, "");
  assert.equal(two.box.value, "");
  two.show("b");
  two.show("a");
  two.window.fire("pagehide");
  assert.equal(stored.get("mirk-drafts"), "[]", "the sent text stays away");
  // Both write: the box of each window is left alone.
  two.box.value = "typed just now";
  await write(one, two, "from one");
  assert.equal(two.box.value, "typed just now");
  two.show("b");
  await write(one, two, "one more");
  two.show("a");
  assert.equal(two.box.value, "one more");
  // The other window had no room for it any more.
  const before = JSON.stringify([["a", { prompt: "x".repeat(200000), skills: [], skillMeta: [] }]]);
  two.run(`drafts.set("a", ${before}[0][1]); fillComposer(drafts.get("a"))`);
  const after = JSON.stringify([["z", { prompt: "y".repeat(400000), skills: [], skillMeta: [] }]]);
  two.window.fire("storage", { key: "mirk-drafts", oldValue: before, newValue: after });
  assert.equal(two.box.value.length, 200000);
});

test("a message that was refused goes before what was written since", async () => {
  let refuse;
  const refused = () => new Promise((done) => (refuse = () => done([409, { error: "No room" }])));
  const stored = new Map();
  const page = openComposer(
    (_, path) => {
      if (isAbout(path, "messages")) return refused();
      if (path === "/api/v1/threads/a") return chat("a", "IDLE");
    },
    { stored }
  );
  const send = async (text, meanwhile) => {
    await page.write(text);
    const sends = page.run("sendPrompt()");
    await settled();
    await meanwhile();
    refuse();
    await sends;
  };
  await send("first", () => page.write("second"));
  assert.equal(page.box.value, "first\n\nsecond");
  // One from a button leaves the box alone.
  for (let i = 0; i < 2; i++) {
    const sends = page.run('sendPrompt({ prompt: "Fix it" })');
    await settled();
    refuse();
    await sends;
  }
  assert.equal(page.box.value, "first\n\nsecond");
  // Another chat is open when it is refused, and Mirk is closed after that.
  await page.write("");
  await send("third", async () => {
    await page.write("fourth");
    page.show("b");
  });
  assert.equal(page.box.value, "");
  const next = openComposer(null, { stored });
  assert.equal(next.box.value, "third\n\nfourth");
});

test("a summary that ends after another chat was opened does not bring its chat back", async () => {
  const { waits, release } = held();
  const page = openComposer((_, path) => isAbout(path, "compact") && waits.then(() => ({ ...chat("a", "IDLE"), status: "compacted", saved_pct: 40 })));
  const summary = page.run("compactActiveThread()");
  page.show("b");
  release();
  await summary;
  assert.equal(page.run("state.activeThreadId"), "b");
  assert.match(page.toast(), /40% shorter/);
});

test("an answer that ends while its chat opens is shown", async () => {
  const working = { ...chat("a", "EXECUTING"), session: { state: "EXECUTING", transition_seq: 4, pending_queue: [] } };
  const over = { ...withMessages("a", "One", "Two"), session: { state: "COMPLETED", transition_seq: 6, pending_queue: [] } };
  const page = openPage((_, path) => path === "/api/v1/threads/a" && over);
  let socket;
  page.window.WebSocket = class {
    constructor() {
      socket = this;
      this.on = {};
    }
    addEventListener(type, listener) {
      this.on[type] = listener;
    }
    send() {}
  };
  page.run(`connectWebSocket(); applyThreadPayload(${JSON.stringify(working)})`);
  const snapshot = { event: "session_snapshot", session_id: "s-a", ...over.session };
  socket.on.message({ data: JSON.stringify(snapshot) });
  await settled();
  assert.equal(page.run("state.messages.length"), 2);
  page.requests.length = 0;
  socket.on.message({ data: JSON.stringify(snapshot) });
  await settled();
  assert.equal(page.requests.filter(({ path }) => path === "/api/v1/threads/a").length, 0, "nothing new");
});

test("a look at the chat from before the message changes nothing about it", async () => {
  const before = { ...withMessages("a", "One", "Reply one"), session: { state: "COMPLETED", pending_queue: [] } };
  let release;
  const waits = new Promise((done) => (release = done));
  let isHeld = false;
  let now = before;
  const page = openComposer(async (_, path) => {
    if (path === "/api/v1/threads/a") {
      const answer = now;
      if (isHeld) await waits;
      return answer;
    }
    if (isAbout(path, "messages")) return [202, { status: "started" }];
  });
  page.run(`applyThreadPayload(${JSON.stringify({ ...before, messages: before.messages.slice(0, 1) })})`);
  isHeld = true;
  const look = page.run('refreshActiveChat("s-a")');
  await page.write("One");
  await page.run("sendPrompt()");
  release();
  await look;
  const shown = () => page.run("state.messages").map((m) => m.content).join("|");
  assert.equal(shown(), "One|Reply one|One", "the reply came, and the new message stays");
  assert.equal(page.run("isSessionWorking()"), true);
  isHeld = false;
  now = { ...withMessages("a", "One", "Reply one", "One"), session: { state: "EXECUTING", pending_queue: [], active_task: { task_id: "t2" } } };
  await page.run('refreshActiveChat("s-a")');
  assert.equal(shown(), "One|Reply one|One", "only once");

  // The end of this turn and the beginning of the next one were not heard.
  page.run('state.liveStreamDraft = "Reply two"');
  now = { ...now, session: { ...now.session, active_task: { task_id: "t3" } } };
  await page.run('refreshActiveChat("s-a")');
  assert.equal(page.run("state.liveStreamDraft"), null);
  page.run('state.liveStreamDraft = "Reply three"');
  now = { ...now, session: { state: "COMPLETED", pending_queue: [] } };
  await page.run('refreshActiveChat("s-a")');
  assert.equal(page.run("state.liveStreamDraft"), null);
  assert.ok(page.run("!stageLive.turn || stageLive.turn.endedAt"));
});

test("the start shows what was written before there was any chat", async () => {
  const page = openPage((_, path) => (path.startsWith("/api/v1/threads?") ? { threads: [] } : undefined));
  page.window.setTimeout = (callback, ms = 0) => (ms < 500 && setTimeout(callback, 0), 0);
  page.window.WebSocket = class {
    addEventListener() {}
  };
  page.run(`Object.assign(state, { isBooting: true, threads: [], activeThread: null, activeThreadId: null });
    drafts.set("", { prompt: "hello", skills: [], skillMeta: [] })`);
  await page.run("bootstrapStudioBeforeReveal()");
  assert.equal(page.element("composer-input").value, "hello");
});

test("the browser keeps the newest texts only, and none that is too long for it", () => {
  const stored = new Map();
  const page = openComposer(null, { stored });
  const write = (id, code) => page.run(`state.activeThreadId = "${id}"; document.getElementById("composer-input").value = ${code}; keepDraft()`);
  for (let i = 0; i < 60; i++) write(`t${i}`, `"text ${i}"`);
  write("long", '"x".repeat(600000)');
  const kept = JSON.parse(stored.get("mirk-drafts")).map(([id]) => id);
  assert.deepEqual([kept.length, kept[0], kept.at(-1)], [49, "t11", "t59"]);
  page.show("a");
  page.show("long");
  assert.equal(page.box.value.length, 600000, "until Mirk is closed");
});

test("a double-click on the X only asks", async () => {
  const deleted = [];
  const stored = new Map([["mirk-drafts", JSON.stringify([["r", { prompt: "half", skills: [], skillMeta: [] }]])]]);
  const page = openLivePage(
    (method, path) => {
      if (method === "DELETE") return deleted.push(path) && {};
      if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
      if (path.startsWith("/api/v1/threads?")) return { threads: REMOTE_THREADS.slice(deleted.length) };
    },
    { stored }
  );
  page.show("r");
  assert.equal(page.element("composer-input").value, "half");
  page.tree("local");
  const cross = page.list.querySelector('[data-del-thread="r"]');
  await page.click('[data-del-thread="r"]');
  await page.click('[data-del-thread="r"]');
  assert.deepEqual(deleted, [], "nobody could read the question yet");
  let held = false;
  page.window.fire("keydown", { key: "Enter", repeat: true, target: cross, preventDefault: () => (held = true) });
  assert.ok(held, "Enter that is still down is no second click");
  page.window.passed += 1000;
  cross.focus();
  await page.click('[data-del-thread="r"]');
  assert.deepEqual(deleted, ["/api/v1/threads/r"]);
  assert.equal(page.element("mirk-toast").textContent, "Deleted “From the phone”");
  assert.equal(page.document.activeElement.dataset.openThread, "l", "the next row has the keyboard");
  assert.equal(page.element("composer-input").value, "");
  assert.equal(stored.get("mirk-drafts"), "[]");
});

test("whoever opens another chat while a session or a cloud chat is made stays there", async () => {
  const goAway = () => page.run('openThread("b")').then(() => ({ thread_id: "new" }));
  const page = openLivePage((method, path) => {
    if (path === "/api/v1/threads/b") return chat("b", "IDLE");
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/agent-sessions/open" || path === "/api/v1/remote/codex/threads") return goAway();
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads: REMOTE_THREADS };
  });
  page.sessions([remoteSession("s1")]);
  page.tree("remote");
  await page.click('[data-run-id="s1"]');
  assert.equal(page.run("state.activeThreadId"), "b");
  page.tree("local");
  await page.run('submitCloudAdd("chatgpt.com/codex/x")');
  assert.equal(page.run("state.activeThreadId"), "b");
  assert.equal(page.run("state.historyTab"), "local");
});

test("a chat that waits for approval before it starts says so while another one is open", async () => {
  let gates = [];
  const page = openPage((_, path) => {
    if (path === "/api/v1/approvals") return { approvals: [], gates };
    if (!isAbout(path, "messages")) return;
    page.show("b");
    return chat("a", "WAITING_APPROVAL", "waiting_approval");
  });
  await page.run('sendPrompt({ prompt: "git push" })');
  assert.equal(page.document.title, "Needs you: Chat a – Mirk");
  page.show("a");
  assert.equal(page.document.title, "Mirk", "the open chat knows better");
  page.run(`applyThreadPayload(${JSON.stringify(chat("a", "WAITING_APPROVAL"))})`);
  page.show("b");
  assert.equal(page.document.title, "Needs you: Chat a – Mirk");
  await page.run("loadOpenApprovals()");
  assert.equal(page.document.title, "Mirk", "answered in another window");

  // A message of the queue comes to the gate while nobody looks.
  let socket;
  page.window.WebSocket = class {
    constructor() {
      this.on = {};
      socket = this;
    }
    addEventListener(type, listener) {
      this.on[type] = listener;
    }
  };
  page.run("connectWebSocket()");
  gates = ["a"];
  socket.on.message({ data: JSON.stringify({ event: "state_transitioned", session_id: "s-a", state: "WAITING_APPROVAL" }) });
  await settled();
  assert.equal(page.document.title, "Needs you: Chat a – Mirk");
  page.requests.length = 0;
  page.run("checkOpenApprovals()");
  assert.equal(page.requests.length, 1, "it is asked for as long as a chat waits");
});

test("a half-written answer waits on its card while another chat is open", () => {
  const page = openPage();
  const box = page.element("chat-approvals");
  page.run(`addApproval("a", ${JSON.stringify(question("q1"))}); addApproval("a", ${JSON.stringify(question("q2"))})`);
  const [first, second] = box.children;
  page.show("b");
  assert.equal(box.children.length, 0);
  page.show("a");
  assert.ok(box.children[0] === first && box.children[1] === second, "the same cards");
  page.show("b");
  page.run('dropApproval("a", "q1")');
  page.show("a");
  assert.ok(box.children.length === 1 && box.children[0] === second);
  page.show("b");
  page.run('dropApproval("a", "q2")');
  assert.equal(page.run("cardsPutAway.size"), 0, "an answer can be a secret");
});

test("Enter that accepts a word of a Chinese, Japanese or Korean keyboard sends nothing", async () => {
  const page = openComposer();
  const sent = () => page.requests.filter(({ path }) => isAbout(path, "messages")).length;
  await page.write("にほん");
  await page.box.fire("keydown", page.box, { key: "Enter", isComposing: true });
  await page.box.fire("keydown", page.box, { key: "Enter", keyCode: 229 });
  assert.equal(sent(), 0);
  await page.box.fire("keydown", page.box, { key: "Enter", keyCode: 13 });
  assert.equal(sent(), 1);
});

test("on a phone Enter begins a new line, and only a finger opens the keyboard", async () => {
  const page = openComposer();
  const sent = () => page.requests.filter(({ path }) => isAbout(path, "messages")).length;
  const enter = (more) => {
    let isTaken = false;
    page.box.fire("keydown", page.box, { key: "Enter", ...more, preventDefault: () => (isTaken = true) });
    return isTaken;
  };
  page.window.narrow = true;
  await page.write("one");
  assert.equal(enter(), false);
  assert.equal(sent(), 0);
  // With a keyboard of its own it has this.
  assert.equal(enter({ ctrlKey: true }), true);
  await settle();
  assert.equal(sent(), 1);

  let times = 0;
  const box = { focus: () => (times += 1) };
  page.run("focusOnlyByFinger")(box);
  box.focus();
  page.window.narrow = false;
  box.focus({ preventScroll: true });
  assert.equal(times, 1);
});

test("the keyboard of an iPhone does not hide the message box", () => {
  const page = openPage();
  const root = page.document.documentElement;
  const seen = { height: 800, offsetTop: 0, scale: 1, addEventListener: (type, listener) => (seen[type] = listener) };
  page.window.visualViewport = seen;
  const set = new Map();
  root.style.setProperty = (name, value) => set.set(name, value);
  page.run("keepAboveKeyboard()");
  const isOpen = (more) => {
    Object.assign(seen, more);
    seen.resize();
    return root.classList.contains("has-keyboard");
  };
  assert.equal(isOpen({ height: 460 }), false, "no phone");
  page.window.narrow = true;
  assert.equal(isOpen({ offsetTop: 120 }), true);
  assert.deepEqual([set.get("--seen-height"), set.get("--seen-top")], ["460px", "120px"]);
  assert.equal(isOpen({ height: 740, offsetTop: 0 }), false, "only the bar of the browser");
  assert.equal(isOpen({ height: 400, scale: 2 }), false, "two fingers made the page larger");
});

test("a pasted picture or a dropped file is never lost without a word", async () => {
  const page = openComposer();
  const picture = { name: "image.png", type: "image/png" };
  const given = (files, data = {}) => ({ types: files.length ? ["Files"] : ["text/plain"], files, getData: (type) => data[type] || "" });
  let taken = false;
  const more = (data) => ((taken = false), { clipboardData: data, dataTransfer: data, preventDefault: () => (taken = true) });
  const paste = (data) => page.box.fire("paste", page.box, more(data)).then(() => taken);
  const drop = (data) => (page.window.fire("dragover", more(data)), taken && page.window.fire("drop", more(data)), taken);

  const inBox = () => page.run("(boxPictures.get(state.activeThreadId) || []).length");
  assert.ok(await paste(given([picture])));
  await page.run("picturesComing");
  assert.equal(inBox(), 1);
  assert.equal(await paste(given([picture], { "text/plain": "1\t2" })), false, "cells of a table come with a picture");
  assert.equal(await paste(given([])), false);
  assert.ok(await paste(given([{ ...picture, isBroken: true }])));
  await page.run("picturesComing");
  assert.match(page.toast(), /^This picture cannot be read/);
  assert.equal(inBox(), 1);

  assert.ok(drop(given([{ name: "error.log", type: "" }])));
  assert.match(page.toast(), /^Only pictures can be sent\. Write the path/);
  assert.equal(drop(given([], { "text/plain": "a word" })), false);

  page.box.value = "See";
  page.box.selectionStart = page.box.selectionEnd = 3;
  const list = "file:///C:/my%20logs/error.log\r\nfile:///home/me/a.txt\r\nfile://server/share/b.txt";
  assert.ok(drop(given([picture], { "text/uri-list": list })));
  assert.equal(page.box.value, 'See "C:\\my logs\\error.log" /home/me/a.txt \\\\server\\share\\b.txt ');

  page.run(`applyThreadPayload(${JSON.stringify(farChat("far"))})`);
  assert.ok(drop(given([picture], { "text/uri-list": list })));
  assert.equal(page.box.value, "");
  assert.match(page.toast(), /^This chat works on me@dev:box%1, so it cannot open files of this computer\./);
});

test("pictures go with their message, and come back with it", async () => {
  let refuses = null;
  let names = 0;
  const page = openComposer((method, path, body) => {
    if (isAbout(path, "pictures")) return refuses === "picture" ? [415, { error: "This is no picture." }] : [201, { name: `${++names}.png` }];
    if (isAbout(path, "messages") && refuses === "message") return [500, { error: "No room on the disk." }];
    if (isAbout(path, "messages")) return [202, { status: "started" }];
    if (path === "/api/v1/threads/a") return chat("a", "IDLE");
  });
  const add = (...files) => page.run("addPictures")(files.map((name) => ({ name, type: "image/png", size: 10 })));
  const inBox = () => page.run("(boxPictures.get(state.activeThreadId || '') || []).map(({ key }) => pictureUrls.get(key)).join()");
  const messages = () => page.requests.filter(({ path }) => isAbout(path, "messages")).map(({ body }) => body);

  await add("one", "two");
  assert.equal(inBox(), "blob:one,blob:two");
  // Another chat has its own.
  page.show("b");
  assert.equal(inBox(), "");
  page.show("a");

  // The service has them as soon as they are in the box.
  assert.deepEqual([names, page.run('boxPictures.get("a").map(({ key }) => key).join()')], [2, "1.png,2.png"]);
  refuses = "picture";
  await page.run('takeBoxPictures("a")');
  await add("one", "two");
  await page.write("What is wrong here?");
  await page.run("sendPrompt()");
  assert.equal(messages().length, 0, "a message without its picture would be another one");
  assert.match(page.toast(), /no picture/);
  assert.deepEqual([page.box.value, inBox()], ["What is wrong here?", "blob:one,blob:two"]);

  refuses = "message";
  await page.run("sendPrompt()");
  assert.deepEqual([page.box.value, inBox()], ["What is wrong here?", "blob:one,blob:two"]);

  refuses = null;
  await page.run("sendPrompt()");
  const [first, second] = messages();
  assert.deepEqual([first.pictures, second.pictures], [["3.png", "4.png"], ["3.png", "4.png"]], "each is sent once");
  assert.deepEqual([page.box.value, inBox()], ["", ""]);

  // Without a text, the picture is the message. The next message has none.
  await add("three");
  await page.run("sendPrompt()");
  assert.deepEqual([messages().at(-1).prompt, messages().at(-1).pictures], ["Look at the picture.", ["5.png"]]);
  await page.write("Thanks");
  await page.run("sendPrompt()");
  assert.equal("pictures" in messages().at(-1), false);
});

test("a picture that is still read goes with the message that is sent meanwhile", async () => {
  const page = openComposer((_, path) => (isAbout(path, "pictures") ? [201, { name: "1.png" }] : [202, { status: "started" }]));
  let ready;
  page.window.createImageBitmap = () => new Promise((done) => (ready = () => done({ width: 9, height: 9, close() {} })));
  const added = page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  await page.write("See");
  const sent = page.run("sendPrompt()");
  ready();
  await Promise.all([added, sent]);
  assert.deepEqual(page.requests.filter(({ path }) => isAbout(path, "messages")).map(({ body }) => body.pictures), [["1.png"]]);
});

test("a message that waited for its picture does not go to another chat", async () => {
  const page = openComposer((_, path) => (isAbout(path, "pictures") ? [201, { name: "1.png" }] : [202, { status: "started" }]));
  let ready;
  page.window.createImageBitmap = () => new Promise((done) => (ready = () => done({ width: 9, height: 9, close() {} })));
  const added = page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  await page.write("See");
  const sent = page.run("sendPrompt()");
  page.show("b");
  await page.write("Not this one");
  ready();
  await Promise.all([added, sent]);
  assert.equal(page.requests.some(({ path }) => /messages$/.test(path)), false);
  assert.match(page.toast(), /^Another chat opened first, so nothing was sent/);
  assert.equal(page.box.value, "Not this one");
  page.show("a");
  assert.deepEqual([page.box.value, page.run("boxPictures.get('a').length")], ["See", 1]);
});

test("a picture that is added while a chat opens belongs to that chat", async () => {
  let opens;
  const page = openComposer((_, path) => path === "/api/v1/threads/b" && new Promise((done) => (opens = () => done(chat("b", "IDLE")))));
  const opening = page.run('showThread("b")');
  await settled();
  const added = page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  opens();
  await Promise.all([opening, added]);
  assert.deepEqual([page.run("boxPictures.has('a')"), page.run("boxPictures.get('b').length")], [false, 1]);
});

test("a picture follows the text into the chat that opens in the end", async () => {
  const opens = {};
  const page = openComposer((_, path) => {
    const id = /^\/api\/v1\/threads\/([bc])$/.exec(path)?.[1];
    return id && new Promise((done) => (opens[id] = () => done(chat(id, "IDLE"))));
  });
  const first = page.run('showThread("b")');
  await settled();
  const added = page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  page.box.value = "What is this?";
  const second = page.run('showThread("c")');
  await settled();
  opens.b();
  await settled();
  opens.c();
  await Promise.all([first, second, added]);
  assert.equal(page.run("[...boxPictures.keys()].join()"), "c");
  assert.equal(page.box.value, "What is this?");
});

test("a picture that the service does not take is told at once", async () => {
  const page = openComposer((_, path) => isAbout(path, "pictures") && [409, { error: "This chat works on **another** computer." }]);
  await page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  assert.match(page.toast(), /another.* computer/);
  assert.equal(page.run("boxPictures.get('a').length"), 1, "the person decides what becomes of it");
});

test("two windows do not send the same picture twice", async () => {
  const stored = new Map();
  let names = 0;
  const answer = (_, path) => {
    if (isAbout(path, "pictures")) return [201, { name: `${++names}.png` }];
    if (isAbout(path, "messages")) return [202, { status: "started" }];
  };
  const [one, two] = [openComposer(answer, { stored }), openComposer(answer, { stored })];
  const key = "mirk-box-pictures";
  const inTwo = (id) => two.run(`(boxPictures.get("${id}") || []).map((one) => one.name || one.key).join()`);
  /** The browser tells the other window what was written. */
  const told = async (change) => {
    const oldValue = stored.get(key) ?? null;
    await change();
    two.window.fire("storage", { key, oldValue, newValue: stored.get(key) });
  };
  const add = (page) => page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  await told(() => add(one));
  assert.equal(inTwo("a"), "1.png");
  two.run('boxPictures.set("a", [...boxPictures.get("a"), { key: "new-1", blob: {} }])');
  await one.write("See");
  await told(() => one.run("sendPrompt()"));
  assert.equal(inTwo("a"), "new-1", "only what was sent is gone");
  // The other window had no room for it any more.
  const full = JSON.stringify(Array.from({ length: 100 }, (_, i) => [`c${i}`, [{ name: "9.png" }]]));
  two.run('boxPictures.set("b", [{ key: "3.png", name: "3.png", in: "b" }])');
  two.window.fire("storage", { key, oldValue: '[["b",[{"name":"3.png"}]]]', newValue: full });
  assert.equal(inTwo("b"), "3.png");
});

test("a picture that moves to another chat is given to the service there", async () => {
  const stored = new Map();
  let names = 0;
  const answer = (method, path) => {
    if (method === "POST" && isAbout(path, "pictures")) return [201, { name: `${++names}.png` }];
    if (path.startsWith("/api/v1/threads/b/pictures/")) return [404, { error: "This picture is gone." }];
    if (path === "/api/v1/threads/a") return chat("a", "IDLE");
    if (path === "/api/v1/threads/copy?last=1") return { thread: { thread_id: "copy", part: "same", main_id: "a" } };
  };
  const page = openComposer(answer, { stored });
  const kept = () => JSON.parse(stored.get("mirk-box-pictures"));
  // The box of a copy has no text, only a picture.
  page.run('setBoxPictures("copy", [{ key: "1.png", name: "1.png", in: "copy", blob: {} }])');
  names = 1;
  const moving = page.run("moveDraftsOfCopies()");
  await moving;
  await settled();
  assert.deepEqual(kept(), [["a", [{ name: "2.png" }]]]);
  assert.match(page.run('document.getElementById("composer-pictures").innerHTML'), /2\.png/);

  // Its old chat is gone, and the picture with it.
  page.run('setBoxPictures("a", []); setBoxPictures("b", [{ key: "7.png", name: "7.png", in: "b" }]); moveDraft("b", "a")');
  assert.deepEqual(kept(), [["a", [{ name: "7.png", in: "b" }]]], "a restart still finds it");
  await settled();
  await page.write("See");
  await page.run("sendPrompt()");
  assert.match(page.toast(), /picture of this message is gone/);
  assert.equal(page.box.value, "See");
});

test("more pictures than a message can have are kept, but not sent", async () => {
  const page = openComposer((_, path) => (isAbout(path, "pictures") ? [201, { name: "1.png" }] : [202, { status: "started" }]));
  const some = (from, n) => Array.from({ length: n }, (_, i) => ({ key: `${from + i}.png`, name: `${from + i}.png`, in: "a" }));
  page.window.some = some;
  page.run('setBoxPictures("a", some(1, 4)); giveBack("a", { prompt: "See", pictures: some(20, 8) })');
  assert.equal(page.run('boxPictures.get("a").length'), 12);
  await page.run("sendPrompt()");
  assert.match(page.toast(), /up to 10 pictures\. Remove 2 first/);
  assert.equal(page.asked("/api/v1/threads/a/messages").length, 0);
  assert.equal(page.box.value, "See");
});

test("the command that shortens the chat leaves the pictures in the box", async () => {
  const page = openComposer((_, path) => {
    if (isAbout(path, "pictures")) return [201, { name: "1.png" }];
    if (isAbout(path, "messages")) return { status: "compacted", ...chat("a", "IDLE") };
  });
  await page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);
  await page.write("/Compact");
  await page.run("sendPrompt()");
  const { body } = page.requests.find(({ path }) => isAbout(path, "messages"));
  assert.equal("pictures" in body, false);
  assert.equal(page.run('boxPictures.get("a").length'), 1);
});

test("the pictures in the box are there again after a restart", async () => {
  const stored = new Map();
  const answer = (method, path) => {
    if (isAbout(path, "pictures")) return [201, { name: "1.png" }];
    if (isAbout(path, "messages")) return [202, { status: "started" }];
  };
  const page = openComposer(answer, { stored });
  await page.run("addPictures")([{ name: "one", type: "image/png", size: 10 }]);

  const next = openComposer(answer, { stored });
  assert.equal(next.run("JSON.stringify(boxPictures.get('a'))"), '[{"key":"1.png","name":"1.png","in":"a"}]');
  await next.write("See");
  await next.run("sendPrompt()");
  assert.deepEqual(next.requests.find(({ path }) => isAbout(path, "messages")).body.pictures, ["1.png"]);
  assert.equal(next.asked("/api/v1/threads/a/pictures").length, 0, "the service has it already");
  assert.equal(openComposer(answer, { stored }).run("boxPictures.has('a')"), false);
});

test("only a model that can see gets pictures, and only so many", async () => {
  const page = openComposer((_, path) => isAbout(path, "pictures") && [201, { name: "1.png" }]);
  const add = (n) => page.run("addPictures")(Array.from({ length: n }, (_, i) => ({ name: `p${i}`, type: "image/png", size: 10 })));
  await add(12);
  assert.equal(page.run("boxPictures.get('a').length"), 10);
  assert.match(page.toast(), /up to 10 pictures/);
  page.run('state.activeModels = [{ slug: "m", name: "Local", provider_id: "ollama_local" }, { slug: "c", name: "Opus", provider_id: "claude_code" }]; pinModel("", "m")');
  await page.write("See");
  await page.run("sendPrompt()");
  assert.match(page.toast(), /^Local cannot look at pictures here/);
  assert.deepEqual([page.box.value, page.run("boxPictures.get('a').length")], ["See", 10]);
  page.run('pinModel("", "c")');
  await page.run("sendPrompt()");
  assert.equal(page.box.value, "");
});

test("a waiting message is edited together with its pictures", async () => {
  const page = openComposer((_, path) => path === "/api/v1/threads/a" && chat("a", "EXECUTING"));
  const waiting = { queue_id: "q1", task_id: "t1", prompt: "One", chat: { request: { pictures: ["1.png"] } } };
  page.run(`state.sessionState = "EXECUTING"; state.pendingQueue = [${JSON.stringify(waiting)}]`);
  assert.match(page.run("pendingQueueHtml()"), /data-picture="1\.png"/);
  await page.run('editQueued("q1")');
  assert.equal(page.box.value, "One");
  assert.equal(page.run("JSON.stringify(boxPictures.get('a'))"), '[{"key":"1.png","name":"1.png","in":"a"}]');
});

test("the message box grows with its text, and the end of the chat stays in view", async () => {
  const css = fs.readFileSync(new URL("../public/styles.css", import.meta.url), "utf8");
  assert.match(css.match(/\.composer-textarea \{([^}]*)\}/)[1], /field-sizing: content;/);

  const page = openPage();
  let resized;
  page.window.ResizeObserver = class {
    constructor(callback) {
      this.callback = callback;
    }
    observe(el) {
      if (el === scroller) resized = this.callback;
    }
  };
  const scroller = Object.assign(page.element("chat-scroller"), { clientHeight: 500, scrollHeight: 2000, scrollTop: 1500 });
  page.run("bindEvents()");
  const box = page.element("composer-input");
  box.scrollHeight = 132;
  await box.fire("input");
  assert.equal(box.style.height, "132px", "a browser that cannot do it alone");
  scroller.clientHeight = 420;
  resized();
  assert.equal(scroller.scrollTop, 2000, "the browser makes that the end");
  Object.assign(scroller, { scrollTop: 300, clientHeight: 340 });
  resized();
  assert.equal(scroller.scrollTop, 300, "someone reads further up");

  page.window.CSS.supports = (name) => name === "field-sizing";
  box.scrollHeight = 88;
  await box.fire("input");
  assert.equal(box.style.height, "132px");
});

test("/compact in a short chat says why nothing happened", async () => {
  const short = withMessages("a", "Hi", "Hello");
  const page = openPage((_, path) => isAbout(path, "messages") && { ...short, status: "already_compact" });
  page.run(`applyThreadPayload(${JSON.stringify(short)})`);
  await page.run('sendPrompt({ prompt: "/compact" })');
  assert.equal(page.run("state.messages.map((m) => m.content).join()"), "Hi,Hello");
  assert.equal(page.element("mirk-toast").textContent, "Conversation context is already compact.");
});

test("a waiting message can be taken back into the message box, and Remove asks first", async () => {
  const waiting = (queue_id, prompt) => ({ queue_id, prompt, chat: { request: { attached_skills: ["owner/sql"] } } });
  const running = (...queue) => ({ ...chat("a", "EXECUTING"), session: { state: "EXECUTING", pending_queue: queue } });
  let queue = [waiting("q1", "Fix <b>"), waiting("q2", "Docs")];
  const page = openComposer((_, path, body) => {
    if (!isAbout(path, "cancel")) return;
    const removed = body.queue_id !== "gone";
    queue = queue.filter((q) => q.queue_id !== body.queue_id);
    return { ...running(...queue), removed };
  });
  const asked = () => page.requests.filter(({ path }) => isAbout(path, "cancel")).map(({ body }) => body.queue_id);
  const press = (name) => page.queue.fire("click", page.queue.querySelector(`[data-queue-${name}]`));
  page.run(`applyThreadPayload(${JSON.stringify(running(...queue))})`);
  await page.write("Also this");
  await press("edit");
  assert.equal(page.box.value, "Also this\n\nFix <b>");
  assert.equal(page.skills(), "owner/sql");
  assert.deepEqual(asked(), ["q1"]);

  await press("remove");
  assert.deepEqual(asked(), ["q1"], "the first click only asks");
  page.window.passed += 1000;
  await press("remove");
  assert.deepEqual(asked(), ["q1", "q2"]);

  // It began while the person moved to the button.
  page.run(`applyThreadPayload(${JSON.stringify(running(waiting("gone", "Late")))})`);
  await press("edit");
  assert.equal(page.box.value, "Also this\n\nFix <b>");
  assert.equal(page.toast(), "This message is no longer waiting.");
});

test("the queue in the drawer asks before it throws a text away", async () => {
  const page = openPage();
  const items = withContents(page.element("queue-items-box"), page.document);
  const asked = () => page.requests.filter(({ path }) => isAbout(path, "cancel")).map(({ body }) => body.queue_only || body.queue_id);
  page.run('state.pendingQueue = [{ queue_id: "q1", prompt: "Docs" }]; renderTasksDrawer()');
  const [one, all] = ["rm", "clear"].map((name) => items.querySelector(`[data-drawer-queue-${name}]`));
  await one.fire("click");
  await all.fire("click");
  assert.deepEqual(asked(), []);
  page.window.passed += 1000;
  await one.fire("click");
  await all.fire("click");
  assert.deepEqual(asked(), ["q1", true]);
});

/* ---------- Turns that are followed by their events ---------- */

/** The page with its connection for events: `page.hear(event)` plays the daemon. */
function openListening(answer, options) {
  const page = openPage(answer, options);
  const listeners = new Map();
  page.window.WebSocket = class {
    static OPEN = 1;
    readyState = 1;
    addEventListener = (type, listener) => listeners.set(type, listener);
    send() {}
  };
  page.run("connectWebSocket()");
  page.hear = (event) => listeners.get("message")({ data: JSON.stringify(event) });
  return page;
}

test("a message does not wait for its reply: the events bring it", async () => {
  let saved = chat("a", "IDLE");
  const page = openListening((_, path) => {
    if (isAbout(path, "messages")) return [202, { status: "started", thread_id: "a", session_id: "s-a" }];
    if (path === "/api/v1/threads/a") return saved;
  });
  await page.run('sendPrompt({ prompt: "Paint it" })');
  assert.equal(page.requests.find(({ path }) => isAbout(path, "messages")).isFollowed, true);
  assert.equal(page.run("isSessionWorking()"), true, "the reply is not here yet");
  assert.equal(page.run("state.inFlight.size"), 0);
  assert.equal(page.run("state.messages.map((m) => m.content).join()"), "Paint it");

  saved = { ...withMessages("a", "Paint it", "Painted"), session: { state: "COMPLETED", pending_queue: [] } };
  page.hear({ event: "state_transitioned", session_id: "s-a", state: "COMPLETED" });
  await settled();
  assert.equal(page.run("isSessionWorking()"), false);
  assert.equal(page.run("state.messages.map((m) => m.content).join()"), "Paint it,Painted");
});

test("a reply that is faster than the answer to its message stays", async () => {
  const over = { ...withMessages("a", "Hi", "Hello"), session: { state: "COMPLETED", pending_queue: [] } };
  const page = openListening(async (_, path) => {
    if (path === "/api/v1/threads/a") return over;
    if (!isAbout(path, "messages")) return;
    page.hear({ event: "state_transitioned", session_id: "s-a", state: "COMPLETED" });
    await settled();
    return [202, { status: "started", thread_id: "a", session_id: "s-a" }];
  });
  await page.run('sendPrompt({ prompt: "Hi" })');
  assert.equal(page.run("isSessionWorking()"), false);
  assert.equal(page.run("state.messages.map((m) => m.content).join()"), "Hi,Hello");
});

test("the list shows which chats work, also those that are not open", async () => {
  const threads = THREADS.map((t) => ({ ...t, session_id: `s-${t.thread_id}` }));
  let works = ["s-b"];
  const page = openListening((_, path) => {
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    if (path.startsWith("/api/v1/threads?")) return { threads, working_sessions: works };
    if (path === "/api/v1/threads/a") return { ...withMessages("a", "Hi", "Hello"), session: { state: "COMPLETED" } };
  });
  await page.run("loadFoldersAndThreads(false)");
  assert.equal(page.run('chatState("b")'), "working");
  page.hear({ event: "chats_working", session_ids: ["s-a"] });
  assert.notEqual(page.run('chatState("b")'), "working");

  // The event that ends the turn of the open chat got lost; the one of the list did not.
  page.run('updateSessionPill("EXECUTING")');
  works = [];
  page.hear({ event: "chats_working", session_ids: [] });
  await settled();
  assert.equal(page.run("isSessionWorking()"), false);
  assert.equal(page.run("state.messages.length"), 2);
});

test("a half-written answer is there again after a look at another chat", async () => {
  const draft = { text: "The first half.", model_name: "Claude Opus 5.6" };
  const works = { ...withMessages("a", "Paint it"), session: { state: "EXECUTING", pending_queue: [] }, draft };
  let slow = null;
  const page = openListening((_, path) => {
    if (path === "/api/v1/threads/a") return slow ? slow.waits.then(() => works) : works;
    if (path === "/api/v1/threads/b") return chat("b", "IDLE");
  });
  await page.run('openThread("a")');
  assert.match(page.run("pendingReplyHtml()"), /The first half\./);
  assert.match(page.run("pendingReplyHtml()"), /Claude Opus 5\.6/);
  await page.run('openThread("b")');
  assert.equal(page.run("state.liveStreamDraft"), null);
  await page.run('openThread("a")');
  assert.equal(page.run("state.liveStreamDraft"), draft.text);

  // What the events bring is newer than what a slow answer says.
  const line = "The first half. And more.";
  const hear = () => page.hear({ event: "agent_stream_chunk", session_id: "s-a", stream: "assistant_draft", line });
  for (const look of ['openThread("a")', 'refreshActiveChat("s-a")']) {
    slow = held();
    const shown = page.run(look);
    hear();
    slow.release();
    await shown;
    assert.equal(page.run("state.liveStreamDraft"), line, look);
  }
  // But not newer than what was asked for later: the events between were lost.
  slow = null;
  draft.text = `${line} And the end.`;
  await page.run('refreshActiveChat("s-a")');
  assert.equal(page.run("state.liveStreamDraft"), draft.text);
});

/* ---------- Preview ---------- */

const PREVIEWS = {
  ticket: "p-1",
  folder: "C:/work/demo",
  servers: ["http://localhost:5173/"],
  items: [
    { path: "site/index.html", kind: "page", modified_at_ms: 1000, in_chat: true },
    { path: "logo <b>.svg", kind: "picture", modified_at_ms: 1000, in_chat: true },
    { path: "old.html", kind: "page", modified_at_ms: 1000, in_chat: false },
  ],
};

/** The page with the tab open. `page.shown()` is the element that shows a file or a server. */
async function openPreviews(answer) {
  const page = openPage((method, path) => answer?.(method, path) || (isAbout(path, "preview") && PREVIEWS));
  page.document.createElement = (tag) => {
    const el = Object.assign(fakeElement(), { tag });
    el.setAttribute = (name, value) => el.attributes.push([name, value]);
    el.get = (name) => el.attributes.find(([known]) => known === name)?.[1];
    return el;
  };
  page.run("initPreview()");
  page.run('showDrawerTab("preview")');
  await settled();
  page.list = page.element("preview-list");
  page.shown = () => page.element("preview-view").children[0];
  return page;
}

test("the preview lists what the chat made, its servers and other pages", async () => {
  const page = await openPreviews();
  const html = page.list.innerHTML;
  assert.match(html, /Running now[^]*localhost:5173[^]*From this chat[^]*index\.html[^]*Other pages in the folder[^]*old\.html/);
  assert.match(html, /logo &lt;b&gt;\.svg/);
  assert.equal(page.element("drawer-tab-preview").textContent, "Preview 3");
});

test("a file is shown without the rights of Mirk's page, a dev server with its own address", async () => {
  const page = await openPreviews();
  page.run('openPreviewFile("site/index.html")');
  assert.equal(page.shown().get("src"), "/preview/p-1/site/index.html");
  assert.doesNotMatch(page.shown().get("sandbox"), /same-origin|top-navigation/);
  assert.ok(page.element("ide-root").classList.contains("is-previewing"), "a page needs room");
  page.run('openPreviewFile("logo <b>.svg")');
  assert.equal(page.shown().tag, "img");
  assert.equal(page.shown().get("src"), "/preview/p-1/logo%20%3Cb%3E.svg");
  page.run('openPreview({ kind: "server", name: "x", url: "http://localhost:5173/" })');
  assert.match(page.shown().get("sandbox"), /allow-same-origin/);
  assert.doesNotMatch(page.shown().get("sandbox"), /top-navigation/);
  page.run('showDrawerTab("tasks")');
  assert.equal(page.shown(), undefined, "what nobody sees does not go on running");
  assert.equal(page.element("ide-root").classList.contains("is-previewing"), false);
  page.run('showDrawerTab("preview")');
  assert.equal(page.shown().get("src"), "http://localhost:5173/");
});

test("a changed file is loaded again when it is written to its end", async () => {
  let at = 5;
  const page = await openPreviews((_, path) => path === "/api/v1/previews/p-1" && { changed_at_ms: at });
  page.run('openPreviewFile("old.html")');
  const first = page.shown();
  await page.run("followPreview()");
  await page.run("followPreview()");
  assert.equal(page.shown(), first);
  at = 6;
  await page.run("followPreview()");
  assert.equal(page.shown(), first, "it may be half written");
  await page.run("followPreview()");
  assert.notEqual(page.shown(), first);
});

test("a name in an answer opens that file and not one with the same name", async () => {
  const items = ["index.html", "admin/index.html", "docs/guide.html"].map((path) => ({ path, kind: "page", modified_at_ms: 1, in_chat: true }));
  const page = await openPreviews((_, path) => isAbout(path, "preview") && { ...PREVIEWS, folder: "\\\\?\\C:\\work\\demo", items });
  const named = (text) => page.run(`previewNamed(${JSON.stringify(text)})`)?.path;
  assert.equal(named("index.html"), "index.html");
  assert.equal(named("./admin/index.html:12"), "admin/index.html");
  assert.equal(named("node_modules/x/index.html"), undefined);
  assert.equal(named("C:\\Work\\demo\\admin\\index.html"), "admin/index.html");
  assert.equal(named("C:\\other\\index.html"), undefined);
  assert.equal(named("guide.html"), "docs/guide.html");
});

test("another chat has its own previews, and a late answer of the old one is dropped", async () => {
  let release;
  const held = new Promise((resolve) => (release = resolve));
  const page = await openPreviews((_, path) => {
    if (path === "/api/v1/threads/b/preview") return { ticket: "p-2", servers: [], items: [] };
  });
  page.run('openPreviewFile("old.html")');
  page.window.fetch = async (path) => {
    if (isAbout(path, "preview")) await held;
    return new Response(JSON.stringify(path.includes("/a/") ? PREVIEWS : { ticket: "p-2", servers: [], items: [] }));
  };
  const late = page.run("loadPreviews()");
  page.show("b");
  await page.run("loadPreviews()");
  assert.equal(page.shown(), undefined);
  assert.match(page.list.innerHTML, /Nothing to show yet/);
  release();
  await late;
  assert.equal(page.run("preview.ticket"), "p-2");
  assert.match(page.list.innerHTML, /Nothing to show yet/);
});

test("a chat on another computer says why there is no preview", async () => {
  const page = await openPreviews();
  page.run('state.activeThread = { ...state.activeThread, computer: "root@server" }');
  await page.run("loadPreviews()");
  assert.match(page.list.innerHTML, /works on root@server/);
});

test("only addresses of this computer can be typed, and not Mirk itself", async () => {
  const page = openPage();
  page.window.location.port = "7420";
  const address = (typed) => page.run(`localAddress(${JSON.stringify(typed)})`);
  assert.equal(address("3000"), "http://localhost:3000/");
  assert.equal(address(":5173/app"), "http://localhost:5173/app");
  assert.equal(address("http://127.0.0.1:8080/a?b=1"), "http://localhost:8080/a?b=1");
  for (const bad of ["", "example.com:3000", "localhost:7420", "javascript:alert(1)", "file:///C:/x.html"]) {
    assert.equal(address(bad), "", bad);
  }
});

test("a file that a message names is found, however it is written", async () => {
  const page = await openPreviews();
  const named = (text) => page.run(`previewNamed(${JSON.stringify(text)})?.path`);
  assert.equal(named("site/index.html"), "site/index.html");
  assert.equal(named(".\\site\\index.html:12"), "site/index.html");
  assert.equal(named("C:\\work\\demo\\site\\index.html"), "site/index.html");
  assert.equal(named("index.html"), "site/index.html");
  assert.equal(named("npm run dev"), undefined);
  assert.equal(named("other.html"), undefined);
});

/* ---------- Answers in the chat ---------- */

const FENCE = "```";
/** An answer as the chat shows it, without the drawings in it. */
const drawn = (page, text) => page.run(`formatMarkdownLite(${JSON.stringify(text)})`).replace(/<svg.*?<\/svg>/gs, "");
/** The lines of each code card, as its Copy button takes them. */
const codeOf = (html) =>
  [...html.matchAll(/<pre class="code-pre"><code>(.*?)<\/code>/gs)].map(([, code]) =>
    [...code.matchAll(/<span class="code-ln[^"]*">(.*?)<\/span>/g)].map(([, line]) => line.replace("<br>", ""))
  );

test("an answer shows tables, nested lists, quotes, rules and links as such", () => {
  const page = openPage();
  const show = (text) => drawn(page, text);
  const table = show("Files:\n| File | State |\n|:--|--:|\n| `a|b` | x \\| **y** |\n| one | two<br>three | four |\nAfter");
  assert.match(table, /<p class="md-p">Files:<\/p><div class="md-table" tabindex="0"[^>]*><table><thead><tr><th>File<\/th><th class="is-right">State/);
  assert.match(table, /<td><code class="inline-code">a\|b<\/code><\/td><td class="is-right">x \| <strong>y<\/strong><\/td>/);
  assert.match(table, /<td class="is-right">two<br>three \| four<\/td><\/tr><\/tbody><\/table><\/div><p class="md-p">After</);

  const list = (tag, ...items) => `<${tag} class="md-list"${tag === "ol" ? ' start="1"' : ""}>${items.map((i) => `<li>${i}</li>`).join("")}</${tag}>`;
  const p = (text) => `<p class="md-p">${text}</p>`;
  const nested = list("ul", p("A") + list("ol", p("x") + list("ul", p("deep")), p("y")), p("B"));
  assert.equal(show("- A\n  1. x\n     - deep\n  2. y\n- B"), nested);
  assert.equal(show("- A\n    1. x\n        - deep\n    2. y\n- B"), nested, "four spaces");
  assert.equal(show("1. A\n  - x\n2. B"), list("ol", p("A") + list("ul", p("x")), p("B")), "two are enough under a number");
  assert.match(show("1. A\n\ntext\n\n2. B"), /<ol class="md-list" start="2"><li><p class="md-p">B/);
  assert.match(show("- [x] done\n- [ ] open"), /aria-label="Done">✓<\/span><p class="md-p">done.*aria-label="Open"><\/span><p class="md-p">open/);

  assert.equal(show("> Stopped.\n> - x\n\n---\n##### Small ##\none\ntwo"),
    `<blockquote class="md-quote">${p("Stopped.")}${list("ul", p("x"))}</blockquote><hr class="md-rule"><h4 class="md-h">Small</h4>${p("one<br>two")}`);
  assert.equal(show("***a*** ~~b~~ _c_ **d *e***; 2 * 3 * 4, *.js, snake_case_x, __init__"),
    p("<strong><em>a</em></strong> <del>b</del> <em>c</em> <strong>d <em>e</em></strong>; 2 * 3 * 4, *.js, snake_case_x, __init__"));

  const link = (url, text = url) => `<a href="${url}" target="_blank" rel="noopener noreferrer">${text}</a>`;
  assert.equal(show("See https://a.b/c_(d)_e?x=1&y=2. **https://c.d** (https://e.f), [**g** `h`](https://i.j)"),
    p(`See ${link("https://a.b/c_(d)_e?x=1&amp;y=2")}. <strong>${link("https://c.d")}</strong> (${link("https://e.f")}), ${link("https://i.j", '<strong>g</strong> <code class="inline-code">h</code>')}`));
  const files = show("[app.js:42](src/app.js:42), [the start](src/lib.rs), [x.rs](/home/me/x.rs#L4)");
  assert.equal(files.replace(/<[^>]*>/g, ""), "src/app.js:42, the start src/lib.rs, x.rs");
  assert.doesNotMatch(show("[a](javascript:alert(1)) [b](data:text/html,x) <img src=x onerror=y>"), /<a |<img/);
});

test("what stands in code is never read as anything else", () => {
  const page = openPage();
  const show = (text) => drawn(page, text);
  const readme = ["# T", `${FENCE}bash`, "npm i", FENCE, "more"];
  for (const outer of [["`````markdown", "`````"], [`${FENCE}markdown`, FENCE], ["~~~", "~~~"]]) {
    const html = show([outer[0], ...readme, outer[1], "**After**"].join("\n"));
    assert.deepEqual(codeOf(html), [readme], outer[0]);
    assert.match(html, /<p class="md-p"><strong>After<\/strong><\/p>$/);
  }
  assert.equal(show(`Wrap it in ${FENCE} so that it shows.\n\n*Next*`).replace(/<[^>]*>/g, ""), `Wrap it in ${FENCE} so that it shows.Next`);
  assert.match(show("`` a`b `` and `**x** <think> https://a.b`"), /<code class="inline-code">a`b<\/code> and <code class="inline-code">\*\*x\*\* &lt;think&gt; https:\/\/a\.b<\/code>/);

  const about = `The tag \`<think>\` is <think> here:\n${FENCE}js\nconst open = '<think>';\n<think>\n${FENCE}\nThe rest.`;
  assert.doesNotMatch(show(about), /ai-thought-box/);
  assert.deepEqual(codeOf(show(about)), [["const open = &#39;&lt;think&gt;&#39;;", "&lt;think&gt;"]]);
  const parts = (text) => ({ ...page.run(`splitStreamDraftParts(${JSON.stringify(text)})`) });
  assert.deepEqual(parts(about), { joinedThoughts: "", proseBody: about });
  assert.deepEqual(parts("<think>\none\n</think>\n\n<think>two</think>Yes"), { joinedThoughts: "one\n\ntwo", proseBody: "Yes" });
  assert.deepEqual(parts("Yes\n<think>still"), { joinedThoughts: "still", proseBody: "Yes" });
});

test("Copy message takes all but the thoughts", async () => {
  const page = openPage();
  const copied = [];
  page.window.navigator = { clipboard: { writeText: async (text) => copied.push(text) } };
  const [asked, answer] = ["Why <think> here?\n<think>?", "Use `<think>` to think.\n\nBye"];
  page.run(`state.messages = ${JSON.stringify([{ role: "user", content: asked }, { role: "assistant", content: `<think>\nhm\n</think>\n\n${answer}` }])}; bindChatCopyControls()`);
  for (const i of [0, 1]) {
    const btn = Object.assign(fakeElement(), { getAttribute: () => String(i) });
    btn.closest = (selector) => (selector === "[data-msg-copy]" ? btn : null);
    await page.element("chat-scroller").fire("click", btn);
  }
  assert.deepEqual(copied, [asked, answer]);
});

test("code in a list is copied without the indent of the list, and with its blank lines", () => {
  const page = openPage();
  const code = ["def f():", "    return 1", "", "", "f()"];
  const inList = (indent) => ["1. Do this:", ...[`${FENCE}python`, ...code, FENCE].map((ln) => ln && indent + ln), "2. Then that"].join("\n");
  for (const indent of ["   ", "    "]) {
    const html = drawn(page, inList(indent));
    assert.deepEqual(codeOf(html), [code]);
    assert.match(html, /^<ol [^>]*><li>.*<\/li><li><p class="md-p">Then that<\/p><\/li><\/ol>$/s, "one list");
  }
  assert.deepEqual(codeOf(drawn(page, `1. Go:\n\t${FENCE}go\n\tif x {\n\t\ty()\n\t}\n\t${FENCE}`)), [["if x {", "\ty()", "}"]]);
  // An empty line of its own is left out of a selection.
  assert.match(drawn(page, inList("")), /<span class="code-ln"><br><\/span><span class="code-ln"><br><\/span>/);
});

test("whatever an answer holds, only the tags of the page come out, and each is closed", () => {
  const page = openPage();
  const bits = ["*", "**", "_", "__", "~~", "`", FENCE, "[", "](", "](https://a.b", ")", "https://x.y", "<b>", "<think>", "</think>", "|", "|--|", "\n", "\n\n", "  ", "- ", "1. ", "> ", "# ", "\\", '"', "'", "&", "a", " b ", "\u00000\u0000", "\t"];
  const known = /^(?:p|h[34]|ul|ol|li|div|span|table|thead|tbody|tr|t[dh]|blockquote|strong|em|del|a|code|pre|button|details|summary)$/;
  let seed = 7;
  const next = (n) => (seed = (seed * 48271) % 2147483647) % n;
  for (let round = 0; round < 3000; round++) {
    const text = Array.from({ length: 4 + next(28) }, () => bits[next(bits.length)]).join("");
    const html = drawn(page, text);
    const open = [];
    for (const [tag, end, name] of html.replace(/<(?:br|hr class="md-rule")>/g, "").matchAll(/<(\/?)([a-z\d]*)(?:"[^"]*"|[^">])*>?/g)) {
      assert.match(name, known, `${JSON.stringify(text)} -> ${html}`);
      if (end) assert.equal(open.pop(), name, `${JSON.stringify(text)} -> ${html}`);
      else open.push(name);
      assert.ok(tag.endsWith(">") && !/ on\w+=/.test(tag), tag);
    }
    assert.deepEqual(open, [], JSON.stringify(text));
    assert.doesNotMatch(html.replace(/<(details|pre).*?<\/\1>/gs, ""), /\u0000|undefined/, JSON.stringify(text));
  }
});

/** A small tree of nodes, for what changes a part of the page node by node. */
class TreeNode {
  constructor(name, data = "") {
    Object.assign(this, { nodeName: name, nodeType: name === "#text" ? 3 : 1, data, parent: null, childNodes: [], attributes: [], style: {} });
  }
  static of(html) {
    const root = new TreeNode("root");
    const open = [root];
    for (const [, end, tag, attributes, closed, text] of html.matchAll(/<(\/?)([a-z]\w*)((?:[^>"]|"[^"]*")*?)(\/?)>|([^<]+)/g)) {
      if (end) {
        open.pop();
        continue;
      }
      const node = text ? new TreeNode("#text", text) : new TreeNode(tag);
      for (const [, name, value = ""] of (attributes || "").matchAll(/([\w-]+)(?:="([^"]*)")?/g)) node.attributes.push({ name, value });
      open.at(-1).append(node);
      if (tag && !closed && !["br", "hr"].includes(tag)) open.push(node);
    }
    return root;
  }
  get children() {
    return this.childNodes.filter((node) => node.nodeType === 1);
  }
  get lastChild() {
    return this.childNodes.at(-1);
  }
  get textContent() {
    return this.data + this.childNodes.map((node) => node.textContent).join("");
  }
  get classList() {
    const names = (this.getAttribute("class") || "").split(" ");
    return this.nodeType === 1 ? Object.assign(names, { contains: (name) => names.includes(name) }) : undefined;
  }
  getAttribute(name) {
    return this.attributes.find((a) => a.name === name)?.value ?? null;
  }
  hasAttribute(name) {
    return this.getAttribute(name) !== null;
  }
  setAttribute(name, value) {
    this.removeAttribute(name);
    this.attributes.push({ name, value });
  }
  removeAttribute(name) {
    this.attributes = this.attributes.filter((a) => a.name !== name);
  }
  appendData(text) {
    this.data += text;
  }
  append(...nodes) {
    for (const node of nodes) {
      node.remove();
      node.parent = this;
      this.childNodes.push(node);
    }
  }
  remove() {
    this.parent?.childNodes.splice(this.parent.childNodes.indexOf(this), 1);
    this.parent = null;
  }
  replaceWith(node) {
    node.remove();
    node.parent = this.parent;
    this.parent.childNodes[this.parent.childNodes.indexOf(this)] = node;
    this.parent = null;
  }
  /** The first element inside with this class. */
  find(name) {
    for (const node of this.children) {
      const found = node.classList.contains(name) ? node : node.find(name);
      if (found) return found;
    }
    return null;
  }
}

/** Chat "a" while an answer is written: `write(text)` brings the answer up to there. */
function openLiveAnswer() {
  const page = openPage();
  const prose = new TreeNode("div");
  const { getElementById, createElement } = page.document;
  page.document.getElementById = (id) => (id === "live-pending-prose" ? prose : getElementById(id));
  page.document.createElement = (tag) =>
    tag !== "template" ? createElement(tag) : { set innerHTML(html) { this.content = TreeNode.of(html); } };
  page.run('state.sessionState = "EXECUTING"');
  const write = (text) => page.run(`state.liveStreamDraft = ${JSON.stringify(text)}; updateLivePendingDom()`);
  return { ...page, prose, write };
}

test("an answer that goes on leaves what is written where it is", () => {
  const { run, prose, write } = openLiveAnswer();
  const start = `Run:\n\n${FENCE}bash\nnpm i\n`;
  write(start);
  const card = prose.find("code-card");
  const [copy, line] = [card.find("code-act"), card.find("code-ln")];
  // The person turned on Wrap and pressed Copy.
  card.setAttribute("class", "code-card is-wrapped");
  copy.setAttribute("class", "code-act is-copied");
  write(`${start}npm test\n${FENCE}\n\nThen`);
  const text = prose.lastChild.lastChild;
  write(`${start}npm test\n${FENCE}\n\nThen **wait**\n\n| a | b |`);
  assert.equal(prose.find("code-card"), card);
  assert.equal(card.getAttribute("class"), "code-card is-wrapped");
  assert.equal(copy.getAttribute("class"), "code-act is-copied");
  assert.equal(card.find("code-ln"), line);
  assert.equal(card.find("code-meta").textContent, "2 lines");
  assert.equal(text.parent, prose.children[2], "the text in which something is selected");
  assert.equal(text.data, "Then ");
  // The next lines show that the last one is a table.
  write(`${start}npm test\n${FENCE}\n\nThen **wait**\n\n| a | b |\n|---|---|\n| 1 | 2 |`);
  assert.equal(prose.find("code-card"), card);
  assert.equal(prose.find("md-table").textContent, "ab12");
  const whole = run("markdownBlocks(state.liveStreamDraft)");
  assert.equal(prose.textContent, TreeNode.of(whole.join("")).textContent);
  // A model that starts again takes back what it wrote.
  write("New");
  assert.equal(prose.children.length, 1);
  assert.equal(prose.textContent, "New");
});

test("the chat follows an answer until the reader moves up, however little", async () => {
  const page = openPage();
  const box = page.element("chat-scroller");
  let top = 0;
  Object.assign(box, { scrollHeight: 2000, clientHeight: 500 });
  Object.defineProperty(box, "scrollTop", {
    get: () => top,
    set: (to) => (top = Math.max(0, Math.min(to, box.scrollHeight - box.clientHeight))),
  });
  page.run(`watchChatEnd(); patchMessageColumn = () => false; state.sessionState = "EXECUTING";
    state.messages = [{ role: "user", content: "Hi", message_id: "u" }]`);
  /** The chat gets longer by this much, and the page draws it. Returns how far away the end is. */
  const grow = (by, draw = "updateLivePendingDom()") => {
    box.scrollHeight += by;
    page.run(draw);
    return box.scrollHeight - box.clientHeight - top;
  };
  const scroll = async (by) => {
    box.scrollTop += by;
    await box.fire("scroll");
  };
  assert.equal(grow(300), 0);
  assert.equal(grow(900, "renderMessages()"), 0, "a long message that waits is no move of the reader");
  await scroll(-10);
  assert.equal(grow(100), 110);
  assert.equal(grow(10, "renderMessages()"), 120);
  assert.equal(grow(10, `addApproval("a", ${JSON.stringify(question("q1"))})`), 130);
  await scroll(70);
  assert.equal(grow(0), 60, "not yet back at the end");
  await scroll(60);
  assert.equal(grow(400), 0);
  // The chat became shorter: that moves the end, not the reader.
  box.scrollHeight -= 700;
  await scroll(0);
  assert.equal(grow(100), 0);
  // Nothing moves away under a pressed mouse.
  await box.fire("pointerdown", fakeElement(), { button: 0 });
  assert.equal(grow(100), 100);
  page.window.fire("pointerup");
  assert.equal(grow(0), 0);
  // Whoever opens the thoughts reads them.
  await box.fire("click", { closest: (selector) => selector === "summary" });
  assert.equal(grow(300), 300);
});

test("a message from the queue is asked for when its turn begins, and the answer before it stays", async () => {
  const [first, reply, second] = [
    { message_id: "u1", role: "user", content: "First" },
    { message_id: "m1", role: "assistant", content: "Done" },
    { message_id: "u2", role: "user", content: "Second" },
  ];
  let messages = [first];
  let queue = [{ queue_id: "q", prompt: "Second" }];
  let state = "EXECUTING";
  const now = () => ({ ...chat("a", state), messages, message_count: messages.length, session: { state, pending_queue: queue } });
  const page = openPage((_, path) => path.startsWith("/api/v1/threads/a") && now());
  const sockets = [];
  page.window.WebSocket = class {
    constructor() {
      this.on = {};
      sockets.push(this);
    }
    addEventListener(type, listener) {
      this.on[type] = listener;
    }
    send() {}
  };
  page.run(`connectWebSocket(); applyThreadPayload(${JSON.stringify(now())}); state.liveStreamDraft = "Done"; state.liveStageDetail = "Reply saved"`);
  const tell = (event, more) => sockets[0].on.message({ data: JSON.stringify({ event, session_id: "s-a", thread_id: "a", ...more }) });
  const users = () => page.run('state.messages.map((m) => m.content).join()');
  [messages, queue, state] = [[first, reply], [], "PLANNING"];
  tell("state_transitioned", { state: "COMPLETED" });
  tell("state_transitioned", { state: "PLANNING" });
  assert.equal(page.run("state.liveStageDetail"), null);
  const prose = page.element("live-pending-prose");
  prose.style.display = "";
  page.run("updateLivePendingDom()");
  assert.equal(prose.style.display, "", "what is written stays until the message is there");
  await settled();
  assert.equal(users(), "First,Done");
  messages = [first, reply, second];
  tell("chat_changed");
  await settled();
  assert.equal(users(), "First,Done,Second");
  assert.equal(page.run("state.pendingQueue.length"), 0);
});

test("text without a space breaks, and only code and tables scroll", () => {
  const css = fs.readFileSync(new URL("../public/styles.css", import.meta.url), "utf8");
  const rule = (selector) => css.split(`\n${selector} {`)[1].split("}")[0];
  assert.match(rule(".ai-prose"), /overflow-wrap: anywhere/);
  // Else the columns of a table would become as narrow as a letter.
  assert.match(rule(".ai-prose .md-table"), /overflow-x: auto;\s+overflow-wrap: break-word/);
});

test("each answer of a very long chat is formatted once", () => {
  const page = openPage();
  const formatted = (count) => {
    page.run(`state.messages = Array.from({ length: ${count} }, (_, i) => ({ role: "assistant", content: "Answer " + i }))`);
    return page.run(`(() => {
      const real = formatMarkdownLite;
      let calls = 0;
      formatMarkdownLite = (text) => { calls += 1; return real(text); };
      state.messages.forEach((m) => cachedMessageMarkdown(m.content));
      formatMarkdownLite = real;
      return calls;
    })()`);
  };
  assert.equal(formatted(900), 900);
  assert.equal(formatted(900), 0);
  assert.equal(formatted(901), 1);
  // The room for them is given back with the chat.
  page.run('state.messages = []; cachedMessageMarkdown("another chat")');
  assert.equal(page.run("markdownCache.size"), 600);
});

/* ---------- One row per session of Remote ---------- */

test("one session is one row; what else there is of it stands in a closed group", async () => {
  const other = (id) => ({ ...REMOTE_THREADS[0], thread_id: id, source_agent: "claude_remote", origin: "cloud" });
  const page = await openListedPage([
    cloudSession("now", { place: "computer", title: "Shop" }),
    cloudSession("before", { place: "computer", online: false, title: "Shop", earlier: true }),
    cloudSession("x", { place: "this_computer", thread_id: "r", others: ["copy", "busy"] }),
  ]);
  page.run(`state.threads.push(...${JSON.stringify([other("copy"), other("busy")])}); state.inFlight.set("busy", 1)`);
  page.run("renderFolderTree()");
  assert.deepEqual(page.groups(), { working: ["busy"], idle: ["now", "x", "c"], earlier: [] });
  assert.match(page.list.innerHTML, /aria-expanded="false">Earlier entries <span class="folder-count">2</);
  assert.doesNotMatch(page.list.innerHTML, /same title as one above/);
  assert.equal(page.run("historyTabCounts().remote"), 4, "without the earlier ones");
  await page.click('[data-remote-fold="earlier"]');
  assert.deepEqual(page.groups().earlier.sort(), ["before", "copy"]);
  assert.match(page.list.innerHTML, /same title as one above, and other chats/);
  await page.click('[data-remote-fold="earlier"]');
  assert.deepEqual(page.groups().earlier, []);
  page.run('state.searchQuery = "shop"; renderFolderTree()');
  assert.deepEqual(page.groups(), { idle: ["now"], earlier: ["before"] }, "a search finds all of them");
});

test("an empty copy gives way to the chat of its session, but never while somebody writes", async () => {
  const page = await openListedPage([elsewhere("A")], (_, path) => {
    if (path === "/api/v1/threads/real") return chat("real", "IDLE");
  });
  const own = [elsewhere("A", { thread_id: "real", others: ["copy-A"] })];
  const open = () => page.run("state.activeThreadId");
  const input = page.element("composer-input");
  showCopy(page, [{ message_id: "m1", role: "user", content: "Hello" }], "copy-A");
  await page.load(own);
  assert.equal(open(), "copy-A", "it has messages");
  assert.equal(page.run("openRemoteSessionOfChat()?.id"), "A", "the page still knows its session");
  showCopy(page, [], "copy-A");
  input.value = "Half a sent";
  await page.load(own);
  assert.equal(open(), "copy-A");
  input.value = "";
  await page.load(own);
  await settled();
  assert.equal(open(), "real");
});

test("a chat whose session is gone says so and offers to go on here", async () => {
  let there = false;
  const page = await openListedPage([], (_, path) => {
    if (path.endsWith("/copy/refresh"))
      return there ? { added: 0, state: "idle" } : [404, { status: "gone", error: "Gone.", code: "session_gone" }];
    if (path === "/api/v1/threads/copy") return chat("copy", "IDLE");
  });
  const box = page.document.querySelector(".composer-box");
  const banner = page.element("readonly-banner");
  showCopy(page, [{ message_id: "m1", role: "user", content: "Hello" }]);
  await settled();
  await page.run("remoteChat.at = 0; refreshRemoteChat()");
  assert.equal(box.hidden, true);
  assert.match(banner.innerHTML, /This session no longer exists[^]*Its messages stay here[^]*data-hand-over>Continue on this computer</);
  page.run("handOverChat()");
  assert.equal(box.hidden, false);
  assert.match(page.element("composer-input").placeholder, /The model gets a summary of this chat/);

  // The person has signed in with the account that has it.
  there = true;
  page.run("handedOver.clear()");
  await page.run("remoteChat.at = 0; refreshRemoteChat()");
  assert.equal(box.hidden, false);
  assert.equal(banner.hidden, true);
  // There is nothing to go on with.
  page.run('state.messages = []; noteSessionGone("copy")');
  assert.match(banner.innerHTML, /It was deleted, or it belongs to another account/);
  assert.doesNotMatch(banner.innerHTML, /data-hand-over/);
});

test("a message to a session that is gone leads to the same offer", async () => {
  const page = await openListedPage([], (method, path) => {
    if (path.endsWith("/copy/messages")) return [404, { status: "failed", error: "Not sent.", code: "session_gone" }];
    if (path === "/api/v1/threads/copy")
      return { ...chat("copy", "IDLE"), thread: { ...chat("copy").thread, source_agent: "claude_remote" } };
  });
  showCopy(page, [{ message_id: "m1", role: "user", content: "Hello" }]);
  assert.notEqual(page.document.querySelector(".composer-box").hidden, true);
  await page.run('sendPrompt({ prompt: "Go on" })');
  assert.equal(page.document.querySelector(".composer-box").hidden, true);
  assert.match(page.element("readonly-banner").innerHTML, /This session no longer exists/);
});

test("a chat can only be summarized between two answers", async () => {
  let done;
  const page = openPage((_, path) => isAbout(path, "compact") && new Promise((resolve) => (done = resolve)));
  const button = page.element("compact-context-btn");
  page.run("syncWorkingChrome()");
  assert.equal(button.disabled, false);
  // A message is sent while the summary is still on its way.
  const summary = page.run("compactActiveThread()");
  page.run('updateSessionPill("EXECUTING"); syncWorkingChrome()');
  assert.equal(button.disabled, true);
  assert.match(button.title, /Wait for the answer/);
  done([409, { error: "Mirk is still working in this chat." }]);
  await summary;
  assert.equal(button.disabled, true, "the answer is still being written");
  page.show("a");
  page.run("syncWorkingChrome()");
  assert.equal(button.disabled, false);
});

/* ---------- Connections that break or hang ---------- */

/** The page whose connections for events the test opens, breaks and speaks on. */
function openConnected(answer, options) {
  const page = openPage(answer, { clock: true, ...options });
  const sockets = [];
  page.window.WebSocket = class {
    static OPEN = 1;
    readyState = 0;
    sent = [];
    on = {};
    constructor() {
      sockets.push(this);
    }
    addEventListener(type, listener) {
      this.on[type] = listener;
    }
    send(text) {
      this.sent.push(JSON.parse(text).op);
    }
    // The browser tells the end of a broken connection much later.
    close() {
      this.readyState = 2;
    }
    open() {
      this.readyState = 1;
      this.on.open();
    }
    end() {
      this.readyState = 3;
      this.on.close();
    }
    hear(event) {
      this.on.message({ data: JSON.stringify(event) });
    }
  };
  page.run("connectWebSocket()");
  return Object.assign(page, { sockets, socket: () => sockets.at(-1) });
}
const contents = (page) => page.run("state.messages.map((m) => m.content).join()");
const NO_SERVICE = "Could not reach the Mirk service.";

test("the window hears first of all that the page runs", () => {
  assert.equal(openPage(null, { desktop: true }).told[0], "win:ready");
  assert.deepEqual(openPage().told, []);
});

test("nothing asks the service without a second try", () => {
  const lines = fs.readFileSync(SCRIPT, "utf8").split("\n").filter((line) => /(?<![\w.`])fetch\(/.test(line));
  // The helper itself, and the files of a preview.
  assert.deepEqual(lines.map((line) => line.trim().replace(/, \{.*/, "")), [
    "const res = await fetch(path",
    "const res = await fetch(address);",
  ]);
});

const X = "/api/v1/x";

test("a request whose connection breaks is sent again, a change with the same id", async () => {
  let left = 2;
  const page = openPage((_, path) => path === X && (left-- > 0 ? broken() : { ok: "yes" }), { clock: true });
  const { fetch } = page.window;
  const caches = [];
  page.window.fetch = (path, options) => (path === X && caches.push(options.cache), fetch(path, options));
  const send = async (method) => {
    page.requests.length = 0;
    left = 2;
    const answer = page.run(`api("/api/v1/x", { method: "${method}" }).then((res) => res.json())`);
    await page.pass(249);
    assert.equal(page.asked(X).length, 1);
    await page.pass(1001);
    assert.equal((await answer).ok, "yes");
    assert.equal(page.asked(X).length, 3);
    return [...new Set(page.asked(X).map(({ id }) => id))];
  };
  const [first, ...others] = await send("POST");
  assert.match(first, /^[0-9a-f]{32}$/);
  assert.deepEqual(others, []);
  assert.notEqual((await send("DELETE"))[0], first);
  assert.deepEqual(await send("GET"), [undefined]);
  assert.deepEqual([...new Set(caches)], ["no-store"]);

  // It gives up after the third time, and says that nobody was there.
  left = 3;
  const lost = page.run('api("/api/v1/x").catch((err) => err.isUnreached)');
  await page.pass(5000);
  assert.equal(await lost, true);
});

test("an answer that breaks off is no answer, and an error of the service is one", async () => {
  const page = openPage(null, { clock: true });
  let answers = [
    new Response(new ReadableStream({ start: (stream) => stream.error(new TypeError("network error")) })),
    new Response('{"a":1}', { status: 201 }),
  ];
  page.window.fetch = async () => answers.shift();
  const cut = page.run('api("/api/v1/x").then(async (res) => [res.status, (await res.json()).a])');
  await page.pass(250);
  assert.deepEqual([...(await cut)], [201, 1]);
  answers = [new Response('{"error":"No"}', { status: 500 }), new Response("{}")];
  assert.equal(await page.run('api("/api/v1/x").then((res) => responseErrorText(res, "Failed"))'), "No");
  assert.equal(answers.length, 1);
  answers = [new Response(null, { status: 204 })];
  assert.equal((await page.run('api("/api/v1/x", { method: "DELETE" })')).status, 204);
});

test("a request that hangs gets a second one beside it, if it is not slow for a reason", async () => {
  let calls = 0;
  const page = openPage((_, path) => path === X && (++calls === 1 ? hangs() : { call: calls }), { clock: true });
  const send = (how) => {
    calls = 0;
    page.requests.length = 0;
    return page.run(`api("/api/v1/x", { method: "POST" }, ${JSON.stringify(how)}).then((res) => res.json())`);
  };
  const answer = send({});
  await page.pass(2499);
  assert.equal(page.asked(X).length, 1);
  await page.pass(1);
  assert.equal((await answer).call, 2);
  assert.equal(page.asked(X)[0].id, page.asked(X)[1].id);
  // Then much later, so that nobody waits for ever.
  for (const how of [{ patient: true }, { onlyReads: true }]) {
    const late = send(how);
    await page.pass(89999);
    assert.equal(page.asked(X).length, 1);
    await page.pass(1);
    assert.equal(page.asked(X).length, 2);
    assert.equal((await late).call, 2);
    const ids = page.asked(X).map(({ id }) => id);
    assert.deepEqual([ids[0] === ids[1], Boolean(ids[0])], [true, !how.onlyReads]);
  }
  send({ endsWithPage: true });
  await page.pass(600000);
  assert.equal(page.asked(X).length, 1);
});

test("Connect, Compact and the wait for a sign-in go on although a request hangs", async () => {
  const calls = new Map();
  let hanging = ["POST connect", "POST compact"];
  const provider = { provider_id: "claude_code", company_name: "Claude", installed: true, models: [] };
  const page = openPage(
    (method, path) => {
      const call = `${method} ${path.split("/").at(-1)}`;
      calls.set(call, (calls.get(call) || 0) + 1);
      if (hanging.includes(call) && calls.get(call) === 1) return hangs();
      if (call === "GET job") return { job: { active: false, phase: "done", models: 2 } };
      if (call === "POST login") return { outcome: { ok: true }, providers: [provider] };
      if (call === "GET providers" || call === "POST probe") return { providers: [{ ...provider, authenticated: true, ready: true }] };
      if (call === "POST compact") return { ...chat("a", "IDLE"), status: "already_compact" };
    },
    { clock: true }
  );
  page.run(`state.providers = ${JSON.stringify([provider])}; compactActiveThread(); connectProvider("codex")`);
  await page.pass(2500);
  assert.equal(page.element("compact-context-btn").disabled, false);
  await page.pass(5000);
  assert.equal(page.run("connectFlows.codex.active"), false);
  calls.clear();
  hanging = ["GET job"];
  page.run('connectProvider("claude_code", { relogin: true })');
  await page.pass(15000);
  assert.deepEqual([calls.get("POST connect"), page.run("connectFlows.claude_code.phase")], [1, "Connected"]);
  assert.deepEqual(page.asked("/api/v1/providers/claude_code/connect").at(-1).body, { again: true });
});

test("Stop also stops a message that has no answer yet, and it is not sent again", async () => {
  /** What the service has of the message when it stops it. */
  const ends = {
    refused: [() => [], "Paint it", "Stopped. The message was not sent."],
    arrived: [(id) => [{ message_id: `user-t-${id}`, role: "user", content: "Paint it" }], "", "Turn stopped."],
  };
  for (const [name, [saved, text, toast]] of Object.entries(ends)) {
    for (const fault of [hangs, broken]) {
      const messages = () => page.asked("/api/v1/threads/a/messages");
      let isStopped = false;
      const page = openComposer(
        (_, path) => {
          if (isAbout(path, "messages")) return isStopped ? [202, { status: "started" }] : fault();
          if (isAbout(path, "cancel")) isStopped = true;
          if (isAbout(path, "cancel") || path === "/api/v1/threads/a") return { ...chat("a", "IDLE"), messages: isStopped ? saved(messages()[0].id) : [] };
        },
        { clock: true }
      );
      await page.write("Paint it");
      page.run("sendPrompt()");
      await page.pass(100);
      page.run("cancelActiveTurn({ clearQueue: false })");
      await page.pass(20000);
      assert.deepEqual([name, messages().length, page.box.value, page.toast()], [name, 1, text, toast]);
      assert.equal(page.asked("/api/v1/threads/a/cancel")[0].body.message_request, messages()[0].id);
      assert.deepEqual([page.run("isSessionWorking() || isStopping()"), page.run("state.inFlight.size + unanswered.size")], [false, 0]);
      assert.equal(contents(page), text ? "" : "Paint it");
      if (!text) continue;
      page.run("sendPrompt()");
      await page.pass(100);
      const [first, second] = messages().map(({ id }) => id);
      assert.notEqual(first, second, "the service takes the first id no more");
      page.run("cancelActiveTurn({ clearQueue: false })");
      await page.pass(0);
      assert.equal(page.asked("/api/v1/threads/a/cancel")[1].body.message_request, undefined, "this one was answered");
    }
  }
});

test("a message whose Stop reached nobody keeps its id, and goes out as a new one if it was stopped", async () => {
  let isBroken = true;
  const page = openComposer(
    (_, path) => {
      const isMessage = isAbout(path, "messages");
      if (isBroken && (isMessage || isAbout(path, "cancel"))) return isMessage ? hangs() : broken();
      if (path === "/api/v1/threads/a") return chat("a", "IDLE");
      if (isMessage) return page.asked(path).at(-1).id === page.asked(path)[0].id ? [409, { error: "Stopped", code: "message_stopped" }] : [202, { status: "started" }];
    },
    { clock: true }
  );
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(100);
  page.run("cancelActiveTurn({ clearQueue: false })");
  await page.pass(1300);
  assert.deepEqual([page.box.value, page.toast()], ["Paint it", NO_SERVICE]);
  isBroken = false;
  page.run("sendPrompt()");
  await page.pass(100);
  const ids = page.asked("/api/v1/threads/a/messages").map(({ id }) => id);
  assert.deepEqual([ids.length, new Set(ids).size, ids[0] === ids[1]], [3, 2, true]);
  assert.equal(page.box.value, "");
});

test("a second click on Stop is the same Stop, until the page shows again what runs", async () => {
  let isBroken = true;
  const page = openPage((_, path) => (isAbout(path, "cancel") || path === "/api/v1/threads/a") && (isBroken ? broken() : chat("a", "EXECUTING")), { clock: true });
  const stop = async () => {
    page.run("cancelActiveTurn({ clearQueue: false })");
    await page.pass(1300);
    return page.asked("/api/v1/threads/a/cancel").at(-1).id;
  };
  page.run('updateSessionPill("EXECUTING")');
  const first = await stop();
  assert.equal(await stop(), first);
  page.run('cancelActiveTurn({ queueId: "q1" })');
  await page.pass(1300);
  assert.notEqual(page.asked("/api/v1/threads/a/cancel").at(-1).id, first);
  // The look that follows a lost Stop comes through.
  isBroken = false;
  await page.pass(5000);
  assert.notEqual(await stop(), first);
});

test("a request that the page gives up ends at once and is not sent again", async () => {
  const page = openPage((_, path) => path === X && broken(), { clock: true });
  const ended = page.run('gives = new AbortController(); api("/api/v1/x", { signal: gives.signal }).catch((err) => err.name)');
  await page.pass(100);
  page.run("gives.abort()");
  assert.equal(await ended, "AbortError");
  await page.pass(60000);
  assert.equal(page.asked(X).length, 1);
  assert.equal(await page.run('api("/api/v1/x", { signal: gives.signal }).catch((err) => err.name)'), "AbortError");
  assert.equal(page.asked(X).length, 1);
});

test("what only reads has no id, so that the service can drop it", async () => {
  const page = openPage();
  await page.run("performExternalHistorySync({ quiet: true })");
  await page.run("probeAllSdksAndHistory()");
  await page.run('document.getElementById("composer-input").value = "Hi"; updateLivePreview()');
  await page.run("cancelActiveTurn({})");
  for (const path of [SCAN, "/api/v1/providers/probe", "/api/v1/route/preview"]) assert.deepEqual([path, page.asked(path)[0]?.id], [path, undefined]);
  assert.ok(page.asked("/api/v1/threads/a/cancel")[0].id);
});

const CLAUDE = { provider_id: "claude_code", company_name: "Claude", installed: true, models: [] };
const JOB = "/api/v1/providers/claude_code/job";

/** A page whose service signs in to Claude, and what its job says now. */
function openSignIn(job) {
  const page = openPage(
    (method, path) => {
      if (path === JOB) {
        if (page.isAway) throw new TypeError("Failed to fetch");
        if (method === "DELETE") page.job = { active: false, phase: "failed", cancelled: true };
        return { job: page.job };
      }
      if (path === `${JOB}/answer`) return page.answers?.() || [202, {}];
      if (path === "/api/v1/providers") return { providers: [CLAUDE], connecting: page.job.active ? ["claude_code"] : [] };
    },
    { clock: true }
  );
  page.job = { active: true, phase: "signing_in", message: "Open it", awaiting_user: true, ...job };
  page.card = () => page.run(`signInStepsHtml("claude_code", connectFlows.claude_code)`);
  page.run(`state.providers = ${JSON.stringify([CLAUDE])}`);
  return page;
}

test("Cancel ends a sign-in also in the service, and a sign-in is never begun twice", async () => {
  const page = openSignIn();
  const over = page.run('connectProvider("claude_code", { relogin: true })');
  page.run('connectProvider("claude_code")');
  await page.pass(10000);
  assert.equal(page.asked("/api/v1/providers/claude_code/connect").length, 1);
  page.run("connectFlows.claude_code.cancel()");
  await page.pass(3000);
  await over;
  assert.equal(page.run("connectFlows.claude_code.text"), "Cancelled.");
});

test("on a server the person opens an address and brings the code back", async () => {
  const page = openSignIn({ login_url: "https://claude.ai/oauth?a=1&b=2", asks_code: true });
  page.run('connectProvider("claude_code")');
  await page.pass(3000);
  assert.match(page.card(), /href="https:\/\/claude\.ai\/oauth\?a=1&amp;b=2" target="_blank" rel="noopener noreferrer">Open Claude</);
  assert.match(page.card(), /data-sign-in-answer="claude_code"/);
  page.run('form = { elements: { code: { value: " abc#def ", focus() {} } } }');
  await page.run('bringSignInCode("claude_code", form)');
  assert.deepEqual(page.asked(`${JOB}/answer`)[0].body, { text: "abc#def" });
  assert.equal(page.run("form.elements.code.value"), "");
  assert.equal(page.card(), "", "there is nothing to do while it is checked");
  page.job = { ...page.job, trouble: "That <code> was not accepted." };
  await page.pass(3000);
  assert.match(page.card(), /role="alert">That &lt;code&gt; was not accepted\./);
  // A code that the service does not take stays in the field.
  page.answers = () => [409, { error: "This does not look like the code." }];
  page.run('form.elements.code.value = "two words"');
  await page.run('bringSignInCode("claude_code", form)');
  assert.equal(page.run("form.elements.code.value"), "two words");
  assert.match(page.element("sdk-action-banner").textContent, /does not look like the code/);
  page.job = { active: false, phase: "done", models: 3 };
  await page.pass(3000);
  assert.deepEqual([page.card(), page.run("connectFlows.claude_code.phase")], ["", "Connected"]);
});

test("a code for the other page is shown to be copied, and only https is opened", async () => {
  const page = openSignIn({ login_url: "https://auth.openai.com/codex/device", user_code: "0EZX-BG50Y" });
  page.run('connectProvider("claude_code")');
  await page.pass(3000);
  assert.match(page.card(), /<output[^>]*>0EZX-BG50Y<\/output>/);
  assert.doesNotMatch(page.card(), /<form/);
  page.job = { ...page.job, login_url: "javascript:alert(1)" };
  await page.pass(3000);
  assert.equal(page.card(), "");
});

test("a sign-in goes on in a page that was loaded again meanwhile", async () => {
  const page = openSignIn({ login_url: "https://claude.ai/oauth", asks_code: true });
  page.run("state.providers = []");
  page.run(`applyProvidersPayload(${JSON.stringify({ providers: [CLAUDE], connecting: ["claude_code"] })})`);
  await page.pass(3000);
  assert.match(page.card(), /Open Claude/);
  assert.ok(page.element("brain-modal-backdrop").classList.contains("is-open"));
  assert.equal(page.asked("/api/v1/providers/claude_code/connect").length, 0);
});

test("the sign-in of ChatGPT is found under both of its names", async () => {
  const CHATGPT = { provider_id: "open_ai_codex", company_name: "OpenAI", installed: true, models: [] };
  const at = "/api/v1/providers/open_ai_codex/job";
  const job = { active: true, phase: "signing_in", awaiting_user: true, login_url: "https://auth.openai.com/codex/device", user_code: "0EZX-BG50Y" };
  const page = openPage((method, path) => (path === at ? { job } : undefined), { clock: true });
  const answer = JSON.stringify({ providers: [CHATGPT], connecting: ["openai_codex"] });
  page.run("state.providers = []");
  page.run(`applyProvidersPayload(${answer})`);
  await page.pass(3000);
  const card = page.run('signInStepsHtml("open_ai_codex", connectFlows.open_ai_codex)');
  assert.match(card, />Open ChatGPT</);
  assert.match(card, /0EZX-BG50Y/);
  assert.match(card, /turn on device code sign-in/);
  // The next answer begins no second one.
  page.run(`applyProvidersPayload(${answer})`);
  await page.pass(3000);
  assert.deepEqual(page.run("Object.keys(connectFlows).join()"), "open_ai_codex");
});

test("a phone that was put away for minutes finds its sign-in as it was", async () => {
  const page = openSignIn({ login_url: "https://claude.ai/oauth", asks_code: true });
  page.run('connectProvider("claude_code")');
  await page.pass(3000);
  page.isAway = true;
  await page.pass(5 * 60 * 1000);
  assert.match(page.card(), /Open Claude/);
  assert.equal(page.run("connectFlows.claude_code.active"), true);
  page.isAway = false;
  page.job = { active: false, phase: "done", models: 3 };
  await page.pass(5000);
  assert.equal(page.run("connectFlows.claude_code.phase"), "Connected");

  // Without anything to do for the person, a service that is gone is told about.
  const other = openSignIn({ awaiting_user: false, phase: "installing" });
  other.run('connectProvider("claude_code")');
  await other.pass(3000);
  other.isAway = true;
  await other.pass(60 * 1000);
  assert.match(other.run("connectFlows.claude_code.text"), /Could not reach/);
});

test("what the page begins with hidden is hidden", () => {
  const css = fs.readFileSync(new URL("../public/styles.css", import.meta.url), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const rules = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(([, names, what]) => [names.split(",").map((name) => name.trim()), what]);
  const all = (isIt) => new Set(rules.filter(([, what]) => isIt.test(what)).flatMap(([names]) => names));
  const shown = all(/(^|[;\s])display:\s*(?!none)/);
  const hidden = all(/(^|[;\s])display:\s*none/);
  const wrong = [];
  const around = [];
  for (const [tag, isEnd, kind] of html.matchAll(/<(\/?)([a-z][a-z0-9]*)\b[^>]*>/g)) {
    if (isEnd) {
      around.pop();
      continue;
    }
    const id = tag.match(/\sid="([^"]+)"/)?.[1];
    const classes = tag.match(/\sclass="([^"]+)"/)?.[1].split(/\s+/) || [];
    const names = [...classes.map((name) => `.${name}`), ...(id ? [`#${id}`] : [])];
    const isHidden = [...hidden].some((rule) => {
      const [within, last] = rule.endsWith(" [hidden]") ? [rule.slice(0, -9), ""] : [null, rule.match(/^(\S+)\[hidden\]$/)?.[1]];
      return within ? around.flat().includes(within) : last && last.split(/(?=[.#])/).every((name) => names.includes(name));
    });
    if (/\shidden(?=[\s>])/.test(tag) && names.some((name) => shown.has(name)) && !isHidden) wrong.push(tag.slice(0, 90));
    if (!/^(area|base|br|col|hr|img|input|link|meta|source|wbr)$/.test(kind) && !tag.endsWith("/>")) around.push(names);
  }
  assert.deepEqual(wrong, []);
});

test("no function of the page takes the place of another one with its name", () => {
  const names = [...fs.readFileSync(SCRIPT, "utf8").matchAll(/^(?:async )?function (\w+)/gm)].map(([, name]) => name);
  assert.ok(names.length > 500);
  assert.deepEqual(names.filter((name, i) => names.indexOf(name) !== i), []);
});

test("whoever came with the password sees who is in, and can sign out", async () => {
  const used = Date.now() / 1000;
  let isBroken = true;
  const devices = [{ name: "Safari on <iPhone>", from: "198.51.100.9", used: used - 60 }, { name: "Chrome on Windows", from: "198.51.100.7", used }];
  const answer = (_, path) => {
    if (path === "/api/v1/web") return { is_on: true, is_open: true, tell: true, until: used + 3 * 86400, devices };
    if (path.startsWith("/sign-out") && isBroken) return [500, {}];
  };
  const page = openPage(answer, { web: true });
  await page.run("loadWebPart()");
  assert.match(page.element("web-devices").innerHTML, /^<li><span>Chrome on Windows.*Safari on &lt;iPhone&gt;/);
  await page.run("warnAboutWeb()");
  assert.match(page.element("mirk-toast").textContent, /^In 3 days this page stops opening/);
  const places = [];
  page.run("location").replace = (place) => places.push(place);
  page.run("localStorage").setItem("mirk_web_key", "secret");
  await page.run("signOutOfWeb(false)");
  assert.deepEqual([places, page.run("localStorage").getItem("mirk_web_key")], [[], "secret"]);
  isBroken = false;
  await page.run("signOutOfWeb(true)");
  assert.deepEqual([places, page.run("localStorage").getItem("mirk_web_key")], [["/sign-in"], null]);
  assert.equal(page.asked("/sign-out?everywhere").length, 1);
  // The Claude app opens on the computer where Mirk runs, and nobody sits there.
  const chat = { thread: { thread_id: "a", folder: "demo" }, messages: [] };
  const near = openPage(answer);
  for (const [place, expected] of [[page, "none"], [near, "inline-flex"]]) {
    place.run('claudeSessionOf = () => "s"');
    place.run(`applyThreadPayload(${JSON.stringify(chat)})`);
    assert.equal(place.element("open-in-claude-btn").style.display, expected);
  }
  await near.run("loadWebPart()");
  assert.equal(near.asked("/api/v1/web").length, 0);
});

test("a page that came over the internet speaks of the server", async () => {
  const words = (page) => page.run("noTerminalNote('pi')");
  assert.match(words(openPage()), /on this computer only/);
  assert.match(words(openPage(undefined, { web: true })), /on your server only/);
});

test("the answer of a turn is shown although the first look for it finds nobody", async () => {
  const over = { ...withMessages("a", "Hi", "Hello"), session: { state: "COMPLETED", pending_queue: [] } };
  let isBroken = true;
  const page = openConnected((_, path) => path === "/api/v1/threads/a" && (isBroken ? broken() : over));
  page.socket().open();
  page.run('updateSessionPill("EXECUTING")');
  page.socket().hear({ event: "state_transitioned", session_id: "s-a", state: "COMPLETED" });
  await page.pass(1400);
  assert.equal(contents(page), "");
  isBroken = false;
  await page.pass(500);
  assert.equal(contents(page), "Hi,Hello");
  const looks = page.asked("/api/v1/threads/a").length;
  await page.pass(20000);
  assert.equal(page.asked("/api/v1/threads/a").length, looks, "once is enough");
});

test("the answer of a turn is shown although another chat was clicked meanwhile and did not open", async () => {
  const over = { ...withMessages("a", "Hi", "Hello"), session: { state: "COMPLETED", pending_queue: [] } };
  for (const other of [broken, () => [404, {}]]) {
    const { waits, release } = held();
    let looks = 0;
    const page = openConnected((_, path) => (path === "/api/v1/threads/a" ? (++looks === 1 ? waits.then(() => over) : over) : path === "/api/v1/threads/b" && other()));
    page.socket().open();
    page.run('updateSessionPill("EXECUTING")');
    page.socket().hear({ event: "state_transitioned", session_id: "s-a", state: "COMPLETED" });
    page.run('showThread("b")');
    release();
    await page.pass(1300);
    assert.equal(contents(page), "Hi,Hello");
  }
});

test("a look at the chat counts when a later one fails, but not when the chat went on since", async () => {
  const { waits, release } = held();
  let calls = 0;
  const over = withMessages("a", "Hi", "Hello");
  const page = openConnected((_, path) => path === "/api/v1/threads/a" && (++calls === 1 ? waits.then(() => over) : broken()));
  page.socket().open();
  page.run('refreshActiveChat("s-a"); refreshActiveChat("s-a")');
  release();
  await page.pass(0);
  assert.equal(contents(page), "Hi,Hello");

  // This one still says that nothing was said, and the turn ended after it was asked for.
  const old = held();
  calls = 0;
  page.window.fetch = async (path) => {
    if (path !== "/api/v1/threads/a") return new Response("{}");
    return ++calls === 1 ? old.waits.then(() => new Response(JSON.stringify(chat("a", "EXECUTING")))) : hangs();
  };
  page.run('refreshActiveChat("s-a")');
  page.socket().hear({ event: "state_transitioned", session_id: "s-a", state: "COMPLETED" });
  old.release();
  await page.pass(0);
  assert.equal(contents(page), "Hi,Hello");
  assert.equal(page.run("state.sessionState"), "COMPLETED");
});

test("a message that was taken stays sent when the list of chats does not come", async () => {
  const page = openComposer(
    (_, path) => {
      if (isAbout(path, "messages")) return [202, { status: "started" }];
      if (path === "/api/v1/folders" || path.startsWith("/api/v1/threads?")) broken();
    },
    { clock: true }
  );
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(1300);
  assert.equal(page.box.value, "");
  assert.equal(contents(page), "Paint it");
  assert.equal(page.run("state.inFlight.size"), 0);
  assert.notEqual(page.toast(), NO_SERVICE);
});

test("a message without an answer comes back, also when the same was said before", async () => {
  const stored = new Map();
  let now = withMessages("a", "go on", "Done");
  const answer = (_, path) => {
    if (isAbout(path, "messages")) broken();
    if (path === "/api/v1/threads/a") return now;
  };
  const page = openComposer(answer, { clock: true, stored });
  const ids = (of) => [...new Set(of.asked("/api/v1/threads/a/messages").map(({ id }) => id))];
  const send = async (of) => {
    of.run("sendPrompt()");
    await of.pass(2000);
  };
  page.run(`applyThreadPayload(${JSON.stringify(now)})`);
  await page.write("go on");
  await send(page);
  assert.equal(page.box.value, "go on");
  assert.equal(page.toast(), NO_SERVICE);
  assert.equal(page.asked("/api/v1/threads/a/messages").length, 3);
  // Nobody knows whether it arrived, so the same text goes out as the same message, also after a restart.
  await send(page);
  const next = openComposer(answer, { clock: true, stored });
  next.run(`applyThreadPayload(${JSON.stringify(now)})`);
  assert.equal(next.box.value, "go on");
  await send(next);
  const [id, ...others] = ids(page);
  assert.deepEqual([others, ids(next)], [[], [id]]);
  // Another text is another message.
  await page.write("go on, please");
  await send(page);
  assert.equal(ids(page).length, 2);
  await page.write("");
  await page.pass(400);

  // It had arrived all the same: what was written since stays.
  await next.write("go on\n\nAnd then the docs");
  now = { ...now, messages: [...now.messages, { message_id: `user-t-${id}`, role: "user", content: "go on" }] };
  next.run('refreshActiveChat("s-a")');
  await next.pass(0);
  assert.equal(next.box.value, "And then the docs");
});

test("a message that arrived without an answer does not come back", async () => {
  const arrivals = {
    said: (task) => ({ messages: [{ message_id: `user-${task}`, role: "user", content: "Paint it" }] }),
    "at work": (task) => ({ session: { state: "EXECUTING", pending_queue: [], active_task: { task_id: task } } }),
    waiting: (task) => ({ session: { state: "EXECUTING", pending_queue: [{ queue_id: "q", task_id: task, prompt: "Paint it" }] } }),
  };
  for (const [name, arrived] of Object.entries(arrivals)) {
    const page = openComposer(
      (_, path) => {
        if (isAbout(path, "messages")) broken();
        if (path === "/api/v1/threads/a") return { ...chat("a", "IDLE"), ...arrived(`t-${page.asked("/api/v1/threads/a/messages")[0].id}`) };
      },
      { clock: true }
    );
    await page.write("Paint it");
    page.run("sendPrompt()");
    await page.pass(2000);
    assert.deepEqual([name, page.box.value, page.toast()], [name, "", ""]);
  }
});

test("each of several messages without an answer is known again", async () => {
  let isBroken = true;
  let said = [];
  const page = openComposer(
    (_, path) => {
      if (isAbout(path, "messages")) return isBroken ? broken() : [202, { status: "started" }];
      if (path === "/api/v1/threads/a") return isBroken ? broken() : { ...chat("a", "IDLE"), messages: said };
    },
    { clock: true }
  );
  const ids = () => [...new Set(page.asked("/api/v1/threads/a/messages").map(({ id }) => id))];
  for (const text of ["Paint it", "Then the docs"]) {
    await page.write(text);
    page.run("sendPrompt()");
    await page.pass(100);
  }
  // Another one is refused, or comes out of the queue.
  page.run('giveBack("a", { prompt: "And the logo" }, { isBelow: true })');
  await page.pass(9000);
  assert.equal(ids().length, 2);
  assert.deepEqual(page.box.value.split("\n\n").sort(), ["And the logo", "Paint it", "Then the docs"]);
  isBroken = false;
  said = [{ message_id: `user-t-${ids()[0]}`, role: "user", content: "Paint it" }];
  page.run('refreshActiveChat("s-a")');
  await page.pass(0);
  assert.deepEqual(page.box.value.split("\n\n").sort(), ["And the logo", "Then the docs"]);
  // The other one is still the same message.
  await page.write("Then the docs");
  page.run("sendPrompt()");
  await page.pass(100);
  assert.equal(ids().length, 2);
});

test("a message goes to another address under another id", async () => {
  let isBroken = true;
  const page = openComposer(
    (_, path) => {
      if (/\/(messages|handoff)$/.test(path)) return isBroken ? broken() : [202, { status: "started" }];
      const id = path.match(/^\/api\/v1\/threads\/(\w+)$/)?.[1];
      return id && chat(id, "IDLE");
    },
    { clock: true }
  );
  const lose = async () => {
    isBroken = true;
    await page.write("Paint it");
    page.run("sendPrompt()");
    await page.pass(1300);
    assert.equal(page.box.value, "Paint it");
    isBroken = false;
  };
  const idsOf = (path) => page.asked(path).map(({ id }) => id);
  await lose();
  page.run('handedOver.add("a"); sendPrompt()');
  await page.pass(0);
  const [handOver] = idsOf("/api/v1/threads/a/handoff");
  assert.ok(handOver && !idsOf("/api/v1/threads/a/messages").includes(handOver));

  page.run('handedOver.clear(); updateSessionPill("IDLE")');
  await lose();
  const before = idsOf("/api/v1/threads/a/messages").at(-1);
  page.run('moveDraft("a", "b")');
  page.show("b");
  assert.equal(page.box.value, "Paint it");
  page.run("sendPrompt()");
  await page.pass(0);
  const [there] = idsOf("/api/v1/threads/b/messages");
  assert.ok(there && there !== before);
});

test("a message that was refused is a new one the next time", async () => {
  const page = openComposer((_, path) => isAbout(path, "messages") && [503, { error: "No model" }], { clock: true });
  for (let i = 0; i < 2; i++) {
    await page.write("Paint it");
    page.run("sendPrompt()");
    await page.pass(100);
    assert.equal(page.box.value, "Paint it");
  }
  const [one, two] = page.asked("/api/v1/threads/a/messages").map(({ id }) => id);
  assert.ok(one && two && one !== two);
});

test("a message that a cloud chat refuses goes on here under a new id", async () => {
  const copy = { ...chat("a", "IDLE"), thread: { ...chat("a").thread, handoff_from: "claude_remote" } };
  const page = openComposer(
    (_, path) => {
      if (isAbout(path, "messages")) return [409, { error: "Read only", code: "cloud_chat_read_only" }];
      if (isAbout(path, "handoff")) broken();
      if (path === "/api/v1/threads/a") return copy;
    },
    { clock: true }
  );
  page.run(`applyThreadPayload(${JSON.stringify(copy)})`);
  await page.write("Paint it");
  for (let i = 0; i < 2; i++) {
    page.run("sendPrompt()");
    await page.pass(2000);
  }
  assert.equal(page.asked("/api/v1/threads/a/messages").length, 1, "the second time it goes the right way at once");
  const ids = page.asked("/api/v1/threads/a/handoff").map(({ id }) => id);
  assert.deepEqual([ids.length, new Set(ids).size], [6, 1]);
  assert.notEqual(ids[0], page.asked("/api/v1/threads/a/messages")[0].id);
});

test("a new chat opens without the list, and keeps the text when it does not open", async () => {
  let isBroken = false;
  const page = openComposer(
    (method, path) => {
      if (method === "POST" && path === "/api/v1/threads") return { thread_id: "new" };
      if (path === "/api/v1/threads/new") return isBroken ? broken() : chat("new", "IDLE");
      if (path === "/api/v1/folders") return hangs();
    },
    { clock: true }
  );
  page.run('createNewThread("demo")');
  await page.pass(0);
  assert.equal(page.run("state.activeThreadId"), "new");

  isBroken = true;
  page.run("state.activeThreadId = null; state.activeThread = null");
  await page.write("Plan the week");
  page.run("sendPrompt()");
  await page.pass(1300);
  assert.equal(page.box.value, "Plan the week");
  assert.equal(page.toast(), NO_SERVICE);
  assert.equal(page.asked("/api/v1/threads/new/messages").length, 0);
});

/** The page at its start: nothing is loaded, and `last` was open the last time. */
function openAtStart(answer, last = "old") {
  const stored = new Map();
  const page = openPage(answer, { clock: true, stored });
  page.run("Object.assign(state, { threads: [], folders: [], activeThread: null, activeThreadId: null, activeSessionId: null })");
  stored.set("mirk-last-thread-id", last);
  page.open = () => page.run("state.activeThreadId");
  return Object.assign(page, { stored });
}

test("the chat of the last time comes back, also when it did not come at first", async () => {
  let old = broken;
  const page = openAtStart((_, path) => {
    if (path === "/api/v1/threads/old") return old();
    if (path === "/api/v1/threads/a") return chat("a", "IDLE");
  });
  page.run("loadFoldersAndThreads(true)");
  await page.pass(1300);
  assert.equal(page.open(), null, "no other one takes its place");
  assert.equal(page.run("state.threads.length"), 2, "what came is used");
  assert.equal(page.stored.get("mirk-last-thread-id"), "old");
  old = () => chat("old", "IDLE");
  await page.pass(1000);
  assert.equal(page.open(), "old");
  const looks = page.asked("/api/v1/folders").length;
  await page.pass(60000);
  assert.equal(page.asked("/api/v1/folders").length, looks);

  const gone = openAtStart((_, path) => (path === "/api/v1/threads/old" ? [404, {}] : path === "/api/v1/threads/a" && chat("a", "IDLE")));
  gone.run("loadFoldersAndThreads(true)");
  await gone.pass(0);
  assert.equal(gone.open(), "a");
});

test("no old chat opens over a text that is written without one", async () => {
  // The lists come late, or the chat itself does.
  for (const late of ["/api/v1/threads?", "/api/v1/threads/old"]) {
    let isBroken = true;
    const stored = new Map([["mirk-last-thread-id", "old"]]);
    const page = openComposer(
      (method, path) => {
        if (path.startsWith(late) && isBroken) broken();
        if (method === "POST" && path === "/api/v1/threads") broken();
        const id = path.match(/^\/api\/v1\/threads\/(\w+)$/)?.[1];
        return id && chat(id, "IDLE");
      },
      { clock: true, stored }
    );
    page.run("Object.assign(state, { threads: [], folders: [], activeThread: null, activeThreadId: null, activeSessionId: null })");
    stored.set("mirk-last-thread-id", "old");
    page.run("loadFoldersAndThreads(true)");
    await page.pass(300);
    await page.write("Plan the week");
    page.run("sendPrompt()");
    await page.pass(1300);
    isBroken = false;
    await page.pass(20000);
    assert.deepEqual([late, page.run("state.activeThreadId"), page.box.value], [late, null, "Plan the week"]);
    assert.equal(page.run("state.threads.length"), 2, "the list itself is there");
  }
});

test("the chat of the last time opens once, however many lists come meanwhile", async () => {
  const { waits, release } = held();
  const page = openAtStart((_, path) => path === "/api/v1/threads/old" && waits.then(() => chat("old", "IDLE")));
  page.run("loadFoldersAndThreads(true)");
  await page.pass(100);
  page.run("loadFoldersAndThreads(false)");
  await page.pass(100);
  assert.equal(page.asked("/api/v1/threads/old").length, 1);
  release();
  await page.pass(0);
  assert.equal(page.open(), "old");
});

test("a chat that was deleted elsewhere closes, also when the first looks reach nobody", async () => {
  // First the list breaks, then the look at the chat itself.
  let isBroken = ["/api/v1/threads?", "/api/v1/threads/c"];
  const page = openPage(
    (_, path) => {
      if (isBroken.some((start) => path.startsWith(start))) broken();
      if (path.startsWith("/api/v1/threads/c")) return [404, {}];
      return path === "/api/v1/threads/a" && chat("a", "IDLE");
    },
    { clock: true }
  );
  page.run("chatLists.get('local').threads = [...state.threads, { thread_id: 'c', title: 'Chat c', folder: 'demo' }]");
  page.show("c");
  page.run("chatsChangedSoon()");
  await page.pass(300 + 1300);
  isBroken = ["/api/v1/threads/c"];
  await page.pass(1000 + 1300);
  assert.equal(page.run("state.activeThreadId"), "c");
  isBroken = [];
  await page.pass(3000);
  assert.equal(page.run("state.activeThreadId"), "a");
  assert.equal(page.run("state.threads.some((t) => t.thread_id === 'c')"), false);
});

test("a list that does not come is asked for again, and a chat that was clicked meanwhile stays", async () => {
  let isBroken = true;
  const answer = (_, path) => {
    if (path.startsWith("/api/v1/threads?") && isBroken) broken();
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo" }] };
    const id = path.match(/^\/api\/v1\/threads\/(\w+)$/)?.[1];
    return id && chat(id, "IDLE");
  };
  const page = openAtStart(answer, "");
  await Promise.all([page.run("loadFoldersAndThreads(true)"), page.pass(1300)]);
  assert.equal(page.run("state.folders.length"), 1);
  isBroken = false;
  page.run('showThread("b")');
  await page.pass(1000);
  assert.equal(page.run("state.threads.length"), 2);
  assert.equal(page.open(), "b");

  isBroken = true;
  const none = openAtStart(answer, "");
  none.run("loadFoldersAndThreads(true)");
  await none.pass(1300);
  isBroken = false;
  await none.pass(1000);
  assert.equal(none.open(), "a", "there was none from the last time");

  // An event is told once, and it changed the list.
  isBroken = true;
  none.run("state.threads = []; chatLists.get('local').threads = []; refreshChatListSoon()");
  await none.pass(500 + 1300);
  assert.equal(none.run("state.threads.length"), 0);
  isBroken = false;
  await none.pass(1000);
  assert.equal(none.run("state.threads.length"), 2);
});

test("a chat that takes a while to open says so in its row", async () => {
  const { waits, release } = held();
  const page = openLivePage((_, path) => (path === "/api/v1/threads/r" ? waits.then(() => chat("r", "IDLE")) : path === "/api/v1/threads/l" && hangs()), { clock: true });
  page.tree("local");
  const row = (id) => page.list.querySelector(`[data-open-thread="${id}"]`);
  page.click('[data-open-thread="l"]');
  await page.pass(299);
  assert.equal(row("l").getAttribute("aria-busy"), null);
  await page.pass(1);
  assert.equal(row("l").getAttribute("aria-busy"), "true");
  const second = page.click('[data-open-thread="r"]');
  await page.pass(300);
  assert.deepEqual([row("l").getAttribute("aria-busy"), row("r").getAttribute("aria-busy")], [null, "true"]);
  const clicked = row("r");
  release();
  await second;
  assert.equal(clicked.getAttribute("aria-busy"), null);
});

test("a message for a chat that does not open says that it was not sent", async () => {
  const page = openComposer((_, path) => path === "/api/v1/threads/b" && broken(), { clock: true });
  page.run('showThread("b")');
  await page.write("for b");
  page.run("sendPrompt()");
  await page.pass(2000);
  assert.equal(page.box.value, "for b");
  assert.match(page.toast(), /did not open, so your message is still in the box/);
  assert.equal(page.requests.filter(({ path }) => path.endsWith("/messages")).length, 0);
});

test("Stop works although its first request hangs", async () => {
  let calls = 0;
  const page = openPage((_, path) => isAbout(path, "cancel") && (++calls === 1 ? hangs() : chat("a", "IDLE")), { clock: true });
  page.run('updateSessionPill("EXECUTING"); cancelActiveTurn({ clearQueue: false })');
  assert.equal(page.run("isStopping()"), true);
  await page.pass(2500);
  assert.equal(page.run("isStopping() || isSessionWorking()"), false);
  const [one, two] = page.asked("/api/v1/threads/a/cancel").map(({ id }) => id);
  assert.ok(one && one === two, "the service stops one turn, not two");
});

/** The chat with these messages, as the service has it. */
const chatWith = (texts, sessionState, { status, waiting = [] } = {}) => ({
  ...chat("a", sessionState, status),
  messages: texts.map((content, i) => ({ message_id: `m${i}`, role: i % 2 ? "assistant" : "user", content })),
  session: { state: sessionState, pending_queue: waiting.map((prompt) => ({ queue_id: prompt, task_id: prompt, prompt })) },
});

test("an answer to Stop that comes late does not take the next message out of the chat", async () => {
  let calls = 0;
  const now = chatWith(["One", "Stopped.", "Two"], "EXECUTING");
  const page = openPage(
    (_, path) => {
      // The second request gets the answer that the first one should have brought.
      if (isAbout(path, "cancel")) return ++calls === 1 ? hangs() : chatWith(["One", "Stopped."], "IDLE");
      if (isAbout(path, "messages")) return [202, { ...now, status: "started" }];
      return path === "/api/v1/threads/a" && now;
    },
    { clock: true }
  );
  page.run(`applyThreadPayload(${JSON.stringify(chatWith(["One"], "EXECUTING"))}); cancelActiveTurn({})`);
  await page.pass(100);
  // The event says that the turn is over.
  page.run(`applyThreadPayload(${JSON.stringify(chatWith(["One", "Stopped."], "IDLE"))}); sendPrompt({ prompt: "Two" })`);
  await page.pass(2500);
  assert.equal(calls, 2);
  assert.deepEqual([...page.run("state.messages.map((m) => m.content)")], ["One", "Stopped.", "Two"]);
  assert.equal(page.run("isSessionWorking()"), true);
});

test("a message that began while its answer was on the way is not shown as waiting", async () => {
  let calls = 0;
  const page = openConnected((_, path) => {
    if (isAbout(path, "messages")) return ++calls === 1 ? hangs() : [202, chatWith(["One"], "EXECUTING", { status: "queued", waiting: ["Two"] })];
    return path === "/api/v1/threads/a" && chatWith(["One", "Done.", "Two"], "EXECUTING");
  });
  page.socket().open();
  page.run(`applyThreadPayload(${JSON.stringify(chatWith(["One"], "EXECUTING"))}); sendPrompt({ prompt: "Two" })`);
  await page.pass(1000);
  for (const now of ["COMPLETED", "EXECUTING"]) page.socket().hear({ event: "state_transitioned", session_id: "s-a", state: now });
  await page.pass(2000);
  assert.equal(calls, 2);
  assert.deepEqual([...page.run("state.messages.map((m) => m.content)")], ["One", "Done.", "Two"]);
  assert.equal(page.run("state.pendingQueue.length"), 0);
});

test("the messages of a chat arrive in the order in which they were written", async () => {
  for (const isStopped of [false, true]) {
    let calls = 0;
    const page = openPage(
      (_, path) => {
        if (isAbout(path, "messages")) return ++calls === 1 ? hangs() : [202, chat("a", "EXECUTING", "started")];
        return (isAbout(path, "cancel") || path === "/api/v1/threads/a") && chat("a", "IDLE");
      },
      { clock: true }
    );
    const sent = () => page.requests.filter(({ path }) => /messages|cancel/.test(path)).map(({ body }) => body.prompt || "Stop");
    page.run('sendPrompt({ prompt: "One" })');
    await page.pass(500);
    page.run('sendPrompt({ prompt: "Two" })');
    await page.pass(500);
    assert.deepEqual(sent(), ["One"]);
    if (isStopped) page.run("cancelActiveTurn({})");
    await page.pass(3000);
    assert.deepEqual(sent(), isStopped ? ["One", "Stop", "Two"] : ["One", "One", "Two"]);
  }
  // One that gets no answer at all does not hold up the others for long.
  const page = openPage((_, path) => isAbout(path, "messages") && hangs(), { clock: true });
  page.run('sendPrompt({ prompt: "One" }); sendPrompt({ prompt: "Two" })');
  await page.pass(5000);
  assert.equal(page.asked("/api/v1/threads/a/messages").at(-1).body.prompt, "Two");
});

test("a message that waits for the one before it is not lost when the page closes", async () => {
  const stored = new Map();
  const page = openComposer((_, path) => isAbout(path, "messages") && hangs(), { clock: true, stored });
  for (const text of ["One", "Two", "Three"]) {
    page.write(text);
    page.run("sendPrompt()");
    await page.pass(100);
  }
  page.window.fire("pagehide");
  // The first one was sent, and nobody knows yet whether it arrived.
  const next = openComposer(null, { stored });
  assert.equal(next.box.value, "One\n\nTwo\n\nThree");
  assert.equal(next.run('unsentOf(drafts.get("a")).map((one) => one.prompt).join()'), "One");
  // The page can also come back.
  await page.pass(6000);
  assert.deepEqual(new Set(page.asked("/api/v1/threads/a/messages").map(({ body }) => body.prompt)), new Set(["One"]));
});

test("a request ends when one hangs and all others break", async () => {
  for (const answersFrom of [Infinity, 6]) {
    let calls = 0;
    const page = openPage((_, path) => path === "/api/v1/x" && (++calls === 1 ? hangs() : calls < answersFrom ? broken() : { ok: 1 }), { clock: true });
    page.run('api("/api/v1/x", { method: "POST" }).then(() => (window.ended = "answer"), (err) => (window.ended = err.isUnreached))');
    await page.pass(10000);
    assert.equal(page.window.ended, undefined, "it goes on for a while");
    await page.pass(20000);
    assert.equal(page.window.ended, answersFrom === 6 ? "answer" : true);
  }
  // Also when nothing breaks and nothing answers.
  const page = openPage((_, path) => path === "/api/v1/x" && hangs(), { clock: true });
  page.run('api("/api/v1/x").catch((err) => (window.ended = err.isUnreached))');
  await page.pass(61000);
  assert.equal(page.window.ended, true);
  assert.equal(page.asked("/api/v1/x").length, 3);
});

test("a message comes back when its request hangs and the others break", async () => {
  let calls = 0;
  const page = openComposer((_, path) => isAbout(path, "messages") && (++calls === 1 ? hangs() : broken()), { clock: true });
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(40000);
  assert.equal(page.box.value, "Paint it");
  assert.match(page.toast(), /Could not reach/);
});

test("a message is not lost when the page closes before its answer came", async () => {
  const stored = new Map();
  const page = openComposer((_, path) => isAbout(path, "messages") && broken(), { clock: true, stored });
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(600);
  assert.equal(page.box.value, "");
  page.window.fire("pagehide");
  assert.equal(openComposer(null, { stored }).box.value, "Paint it");
  // Here it comes back only once.
  await page.pass(5000);
  assert.equal(page.box.value, "Paint it");
});

test("a refused message is a new one when the page closes before its text is back", async () => {
  const stored = new Map();
  const page = openComposer((_, path) => (isAbout(path, "messages") ? [503, { error: "No model is ready" }] : path === "/api/v1/threads/a" && hangs()), { clock: true, stored });
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(100);
  assert.equal(page.box.value, "");
  page.window.fire("pagehide");
  const next = openComposer(null, { stored });
  assert.equal(next.box.value, "Paint it");
  assert.equal(next.run('unsentOf(drafts.get("a")).length'), 0);
});

test("a page that comes back while it was sending starts anew", async () => {
  const page = openComposer((_, path) => isAbout(path, "messages") && hangs(), { clock: true });
  let starts = 0;
  page.window.location = { reload: () => (starts += 1) };
  const comeBack = (persisted) => (page.window.fire("pagehide"), page.window.fire("pageshow", { persisted }));
  comeBack(true);
  assert.equal(starts, 0);
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(100);
  comeBack(false);
  assert.equal(starts, 0);
  comeBack(true);
  assert.equal(starts, 1);
});

test("messages that come back stand in the box in their order", async () => {
  const page = openComposer((_, path) => isAbout(path, "messages") && broken(), { clock: true });
  for (const text of ["First the logo", "Then the docs"]) {
    await page.write(text);
    page.run("sendPrompt()");
    await page.pass(400);
  }
  await page.write("One more thing");
  await page.pass(20000);
  assert.equal(page.box.value, "First the logo\n\nThen the docs\n\nOne more thing");
});

test("a message comes back also when the Stop gets no answer", async () => {
  let isAway = true;
  const page = openComposer(
    (_, path) => (isAbout(path, "messages") || (isAbout(path, "cancel") && isAway) ? hangs() : (isAbout(path, "cancel") || path === "/api/v1/threads/a") && chat("a", "IDLE")),
    { clock: true }
  );
  await page.write("Paint it");
  page.run("sendPrompt()");
  await page.pass(300);
  page.run("cancelActiveTurn({})");
  await page.pass(24000);
  assert.equal(page.box.value, "");
  // The page says no longer that it stops, so the text is there again, and this Stop comes no more.
  await page.pass(2000);
  const stops = page.asked("/api/v1/threads/a/cancel");
  assert.ok(stops.length > 1 && stops.every(({ signal }) => signal.aborted));
  assert.equal(page.box.value, "Paint it");
  assert.equal(page.run("state.inFlight.size + unanswered.size + underWay.size"), 0);
});

test("the first message goes out with the model of its own computer", async () => {
  const far = { ...withMessages("b", "Before", "Done"), thread: { ...chat("b", "IDLE").thread, computer: "build" } };
  const page = openWhereChatsAreMade(1000, (_, path) => path === "/api/v1/threads/b" && far);
  page.run('closeOpenChat(); pinModel(HERE, "claude-opus"); pinModel("build", "codex-far")');
  await page.write("Plan the week");
  page.run("sendPrompt()");
  await page.pass(300);
  page.run('showThread("b")');
  await page.pass(3000);
  assert.equal(page.isAt()[0], "b");
  const [{ body }] = page.requests.filter(({ path }) => /\/messages/.test(path));
  assert.equal(body.model_override, "claude-opus");
});

test("a waiting message comes into the box once, however often Edit is clicked", async () => {
  let calls = 0;
  const waiting = { queue_id: "q1", task_id: "t-1", prompt: "Docs" };
  const page = openComposer(
    (_, path) =>
      isAbout(path, "cancel")
        ? ++calls === 1
          ? hangs()
          : { ...chat("a", "EXECUTING"), removed: calls === 2 }
        : path === "/api/v1/threads/a" && chat("a", "EXECUTING"),
    { clock: true }
  );
  page.run(`state.pendingQueue = [${JSON.stringify(waiting)}]; editQueued("q1")`);
  await page.pass(500);
  page.run('editQueued("q1")');
  await page.pass(500);
  if (page.box.value) await page.write("Docs, in English");
  await page.pass(6000);
  assert.equal(page.box.value, "Docs");
});

test("a sync in the background opens no chat over a text that is written without one", async () => {
  const page = openComposer((_, path) => {
    if (path === SCAN) return { imported_count: 1, threads: THREADS };
    if (path === "/api/v1/threads/a") return withMessages("a", "Before", "Done");
  });
  const sync = async (text) => {
    page.run("closeOpenChat()");
    await page.write(text);
    await page.run("performExternalHistorySync({ quiet: true })");
    return [page.run("state.activeThreadId"), page.box.value];
  };
  assert.deepEqual(await sync("Plan the week and"), [null, "Plan the week and"]);
  assert.deepEqual(await sync(""), ["a", ""]);
});

test("a new chat that comes late does not take the place of one that was opened meanwhile", async () => {
  let calls = 0;
  const answer = (method, path) => {
    if (method === "POST" && path === "/api/v1/threads") return ++calls === 1 ? hangs() : { thread_id: "new" };
    if (path === "/api/v1/threads/new") return chat("new", "IDLE");
    if (path === "/api/v1/threads/b") return withMessages("b", "Before", "Done");
  };
  const page = openComposer(answer, { clock: true });
  page.run('createNewThread("demo")');
  await page.pass(500);
  page.run('showThread("b")');
  await page.pass(500);
  await page.write("Please look at the");
  await page.pass(3000);
  assert.deepEqual([calls, page.run("state.activeThreadId"), page.box.value], [2, "b", "Please look at the"]);
  // Asked for once more, it opens.
  page.run('createNewThread("demo")');
  await page.pass(500);
  assert.equal(page.run("state.activeThreadId"), "new");
});

/** A page with the chats a and b, on which new chats are made in `ms` each and are named by their folder. */
function openWhereChatsAreMade(ms, more = () => undefined) {
  const made = [];
  const slow = (answer) => new Promise((done) => page.window.setTimeout(() => done(answer), ms));
  const page = openComposer(
    (method, path, body) => {
      const own = more(method, path, body);
      if (own) return own;
      if (method === "POST" && path === "/api/v1/threads") return made.push(body.folder), slow({ thread_id: `new-${body.folder}` });
      if (path === "/api/v1/threads/b") return slow(withMessages("b", "Before", "Done"));
      const id = path.match(/^\/api\/v1\/threads\/([\w-]+)$/)?.[1];
      return path.includes("/messages?") || path.endsWith("/messages") ? [202, chat(path.split("/")[4], "IDLE")] : id && chat(id, "IDLE");
    },
    { clock: true }
  );
  page.made = made;
  page.sentTo = () => page.requests.filter(({ path }) => /\/messages/.test(path)).map(({ path, body }) => [path.split("/")[4], body.prompt]);
  page.isAt = () => [page.run("state.activeThreadId"), page.box.value];
  return page;
}

test("what is written while the first chat is made goes along into the chat that is opened instead", async () => {
  for (const [first, more, isAfterClick] of [["hello and then the docs", "and then the docs", false], ["for b", "for b", true], ["hello\nfor b", "for b", true]]) {
    // The new chat is there after a second, b half a second later.
    const page = openWhereChatsAreMade(1000);
    page.run("state.activeThreadId = null; state.activeSessionId = null");
    await page.write("hello");
    page.run("sendPrompt()");
    await page.pass(500);
    if (!isAfterClick) await page.write(first);
    page.run('showThread("b")');
    if (isAfterClick) await page.write(first);
    await page.pass(3000);
    assert.deepEqual(page.sentTo().map(([, text]) => text), ["hello"]);
    assert.deepEqual(page.isAt(), ["b", more]);
  }
});

test("a text that waited in the box of a chat is not sent unseen", async () => {
  const page = openWhereChatsAreMade(1000);
  page.run('drafts.set("b", { prompt: "old half" })');
  page.run('showThread("b")');
  await page.pass(300);
  await page.write("hello");
  page.run("sendPrompt()");
  await page.pass(3000);
  assert.deepEqual(page.sentTo(), []);
  assert.deepEqual(page.isAt(), ["b", "old half hello"]);
  page.run("sendPrompt()");
  await page.pass(100);
  assert.deepEqual(page.sentTo(), [["b", "old half hello"]]);

  // The text of the chat before was changed, not a new one written: it stays there.
  const other = openWhereChatsAreMade(1000);
  other.run('drafts.set("b", { prompt: "old half" })');
  await other.write("the plan");
  other.run('showThread("b")');
  await other.write("change the plan");
  other.run("sendPrompt()");
  await other.pass(3000);
  assert.deepEqual(other.sentTo(), []);
  assert.deepEqual([...other.isAt(), other.run('drafts.get("a").prompt')], ["b", "old half", "change the plan"]);
});

test("a first message that was stopped is not sent because another chat got one", async () => {
  const page = openWhereChatsAreMade(1000, (_, path) => path === "/api/v1/threads/b" && withMessages("b", "Before", "Done"));
  page.run("state.activeThreadId = null; state.activeSessionId = null");
  await page.write("hello");
  page.run("sendPrompt()");
  await page.pass(300);
  page.run("cancelActiveTurn()");
  page.run('showThread("b")');
  await page.pass(100);
  await page.write("other");
  page.run("sendPrompt()");
  await page.pass(3000);
  assert.deepEqual(page.sentTo(), [["b", "other"]]);
});

test("the plan is asked for once while the tools are checked for the first time", async () => {
  for (const [providers, times] of [["[]", 1], ['[{ id: "claude", models: [] }]', 3]]) {
    const page = openComposer((_, path) => path === "/api/v1/workflows/default" && hangs(), { clock: true });
    page.run(`state.providers = ${providers}; loadWorkflowDrawer().catch(() => {})`);
    await page.pass(20000);
    assert.equal(page.asked("/api/v1/workflows/default").length, times);
  }
});

test("a message for a new chat goes there, whatever was opened before the click on New chat", async () => {
  for (const back of [100, 700]) {
    // New chat, then b, then New chat again; b comes before or after the last click.
    const page = openWhereChatsAreMade(1000);
    page.run('createNewThread("demo")');
    await page.pass(300);
    page.run('showThread("b")');
    await page.pass(back);
    page.run('createNewThread("demo")');
    await page.pass(100);
    await page.write("Start a new plan");
    page.run("sendPrompt()");
    await page.pass(4000);
    assert.deepEqual(page.sentTo(), [["new-demo", "Start a new plan"]]);
    assert.deepEqual(page.isAt(), ["new-demo", ""]);
  }
});

test("a new chat of another project is not the one that is being made already", async () => {
  const page = openWhereChatsAreMade(1000);
  page.run('createNewThread("demo")');
  await page.pass(200);
  page.run('createNewThread("other"); createNewThread("other")');
  await page.pass(3000);
  assert.deepEqual(page.made, ["demo", "other"]);
  assert.equal(page.isAt()[0], "new-other");
});

test("a new chat opens also when the message before it is refused meanwhile", async () => {
  const { waits, release } = held();
  const page = openWhereChatsAreMade(1000, (_, path) => isAbout(path, "messages") && waits.then(() => [409, { error: "Not signed in" }]));
  await page.write("fix it");
  page.run("sendPrompt()");
  await page.pass(300);
  page.run('createNewThread("demo")');
  await page.write("Another plan");
  release();
  await page.pass(300);
  assert.deepEqual(page.isAt(), ["a", "fix it\n\nAnother plan"]);
  await page.pass(3000);
  assert.deepEqual(page.isAt(), ["new-demo", "Another plan"]);
  page.show("a");
  assert.equal(page.box.value.trim(), "fix it");
});

test("a second Enter does not add a step twice", async () => {
  const page = openWhereChatsAreMade(1000);
  const form = page.element("add-task-form");
  const field = page.element("new-task-input");
  page.run("closeOpenChat()");
  field.value = "Buy a domain";
  form.fire("submit", { preventDefault() {} });
  await page.pass(200);
  form.fire("submit", { preventDefault() {} });
  await page.pass(3000);
  assert.equal(page.asked("/api/v1/threads/new-workspace/tasks").length + page.asked("/api/v1/threads/new-demo/tasks").length, 1);
  // What is typed meanwhile stays, and a step that was not added comes back.
  field.value = "Sell";
  await page.pass(100);
  assert.equal(field.value, "Sell");
  page.window.fetch = async () => broken();
  form.fire("submit", { preventDefault() {} });
  assert.equal(field.value, "");
  await page.pass(5000);
  assert.equal(field.value, "Sell");
});

test("whoever opens another chat before the message could go to the new one is told", async () => {
  const page = openWhereChatsAreMade(1000);
  page.run('createNewThread("demo")');
  await page.write("Start a new plan");
  page.run("sendPrompt()");
  await page.pass(500);
  page.run('showThread("b")');
  await page.pass(3000);
  assert.deepEqual(page.sentTo(), []);
  assert.deepEqual(page.isAt(), ["b", ""]);
  assert.match(page.toast(), /waits in the new chat/);
  page.show("new-demo");
  assert.equal(page.box.value, "Start a new plan");
});

test("a chat stays up to date when no new one could be made", async () => {
  const page = openWhereChatsAreMade(1000, (method, path) => method === "POST" && path === "/api/v1/threads" && [500, { error: "No room" }]);
  page.run('createNewThread("demo")');
  await page.pass(1000);
  assert.equal(page.toast(), "No room");
  assert.equal(page.asked("/api/v1/threads/a").length, 1);
});

test("a chat opens on the first start, also when the answer to the first sync got lost", async () => {
  const page = openComposer((_, path) => {
    if (path === SCAN) return { imported_count: 0, threads: THREADS };
    if (path === "/api/v1/threads/a") return chat("a", "IDLE");
  });
  page.run("closeOpenChat(); state.threads = []");
  await page.run("performExternalHistorySync({ quiet: true })");
  assert.equal(page.run("state.activeThreadId"), "a");
  // Later nothing opens by itself.
  page.run("closeOpenChat()");
  await page.run("performExternalHistorySync({ quiet: true })");
  assert.equal(page.run("state.activeThreadId"), null);
});

test("a text without a chat comes along to a new chat that has one already", async () => {
  const page = openComposer((_, path) => path === "/api/v1/threads/b" && chat("b", "IDLE"));
  page.run('closeOpenChat(); drafts.set("b", { prompt: "old words", skills: [], skillMeta: [] })');
  await page.write("hello");
  page.show("b");
  // This order, because what is sent is taken off the beginning.
  assert.equal(page.box.value, "hello\n\nold words");
});

test("the first words of an answer stay when a look from before them comes late", async () => {
  let calls = 0;
  const turn = (task) => ({ ...chat("a", "EXECUTING"), session: { state: "EXECUTING", pending_queue: [], active_task: { task_id: task } } });
  const page = openConnected((_, path) => path.startsWith("/api/v1/threads/a") && !path.slice(17).startsWith("/") && (++calls === 1 ? hangs() : turn("t2")));
  page.run(`scheduleLivePendingDom = () => {}; applyThreadPayload(${JSON.stringify(turn("t1"))})`);
  page.socket().open();
  calls = 0;
  page.socket().hear({ event: "state_transitioned", session_id: "s-a", state: "PLANNING" });
  await page.pass(1000);
  page.socket().hear({ event: "agent_stream_chunk", session_id: "s-a", stream: "assistant_draft", line: "I look at the files first." });
  assert.equal(page.run("state.liveStreamDraft"), "I look at the files first.");
  await page.pass(3000);
  assert.ok(calls > 1);
  assert.equal(page.run("applyThreadPayload._task"), "t2");
  assert.equal(page.run("state.liveStreamDraft"), "I look at the files first.");
});

test("a change is not sent again long after it was made", async () => {
  let breaks;
  const page = openPage((_, path) => path === X && new Promise((_, reject) => (breaks = reject)), { clock: true });
  const ask = async (more, minutes) => {
    page.requests.length = 0;
    page.run(`then = Date.now; api("/api/v1/x", { method: "POST" }, ${more}).catch(() => {})`);
    await page.pass(100);
    page.run(`Date.now = () => then() + ${minutes * 60000}`);
    breaks(new TypeError("Failed to fetch"));
    await page.pass(300);
    page.run("Date.now = then");
    return page.asked(X).length;
  };
  assert.deepEqual([await ask("{}", 0.5), await ask("{}", 2)], [2, 1]);
  assert.deepEqual([await ask("{ patient: true }", 5), await ask("{ patient: true }", 11)], [2, 1]);
});

test("a waiting message is not lost with the answer that it was taken out", async () => {
  const waiting = { queue_id: "q1", task_id: "t1", prompt: "Docs" };
  const state = (more) => ({ ...chat("a", "EXECUTING"), session: { state: "EXECUTING", pending_queue: [], ...more } });
  const ends = {
    "taken out": [state(), "Docs"],
    "still there": [state({ pending_queue: [waiting] }), ""],
    "at work": [state({ active_task: { task_id: "t1" } }), ""],
    said: [{ ...state(), messages: [{ message_id: "user-t1", role: "user", content: "Docs" }] }, ""],
  };
  for (const [name, [now, text]] of Object.entries(ends)) {
    const page = openComposer((_, path) => (isAbout(path, "cancel") ? broken() : path === "/api/v1/threads/a" && now), { clock: true });
    page.run(`applyThreadPayload(${JSON.stringify(state({ pending_queue: [waiting] }))})`);
    page.run('editQueued("q1")');
    await page.pass(1300);
    assert.deepEqual([name, page.box.value], [name, text]);
  }
});

test("one quiet look that fails does not say that the service is gone", async () => {
  let isBroken = true;
  const page = openPage((_, path) => path === SCAN && (isBroken ? broken() : { scan: { sources: [] } }), { clock: true });
  const text = () => page.element("sync-status-text").textContent;
  const look = async (how) => {
    page.run(`performExternalHistorySync(${JSON.stringify(how)})`);
    await page.pass(1300);
  };
  page.run('saveSyncSnapshot({ at: new Date().toISOString(), sources: [{ found: true, sessions: 4 }] }); renderSyncStatus()');
  await look({ quiet: true });
  assert.match(text(), /^Synced just now · 4 chats/);
  // The next one comes soon.
  const waited = () => page.run("Date.now() - state.lastAutoSyncAt");
  assert.ok(Math.abs(waited() - (5 * 60000 - 30000)) < 1000, String(waited()));
  await look({ quiet: true });
  assert.match(text(), /^Synced/);
  await look({ quiet: true });
  assert.equal(text(), "Could not reach the Mirk service");
  isBroken = false;
  await look({ quiet: true });
  assert.doesNotMatch(text(), /Could not reach/);
  assert.ok(waited() < 1000);
  // Whoever asked for it hears it at once.
  isBroken = true;
  await look({});
  assert.equal(text(), "Could not reach the Mirk service");
  assert.equal(page.element("mirk-toast").textContent, NO_SERVICE);
});

test("the list of the remote sessions stays when a look in the background fails", async () => {
  let isBroken = false;
  const page = openPage((_, path) => path.startsWith("/api/v1/remote/sessions") && (isBroken ? broken() : { tools: [{ kind: "claude", state: "ready", sessions: [] }] }), { clock: true });
  page.run('state.historyTab = "remote"');
  const look = async (refresh = false) => {
    page.run(`loadRemoteSessions(0, { refresh: ${refresh} })`);
    await page.pass(1300);
    return page.run("remoteList.problem");
  };
  assert.equal(await look(), "");
  isBroken = true;
  assert.deepEqual([await look(), await look(), await look()], ["", "", NO_SERVICE]);
  isBroken = false;
  assert.equal(await look(), "");
  isBroken = true;
  assert.equal(await look(true), NO_SERVICE, "the person asked");
});

test("a lost connection for events comes back at once, then after longer waits", async () => {
  const page = openConnected();
  const count = () => page.sockets.length;
  page.socket().open();
  page.socket().hear({ event: "pong" });
  page.socket().end();
  await page.pass(0);
  assert.equal(count(), 2);
  page.requests.length = 0;
  page.socket().end();
  await page.pass(999);
  assert.equal(count(), 2);
  await page.pass(1);
  assert.equal(count(), 3);
  page.socket().end();
  await page.pass(2499);
  assert.equal(count(), 3);
  await page.pass(1);
  assert.equal(count(), 4);
  page.socket().open();
  page.socket().hear({ event: "pong" });
  page.socket().end();
  await page.pass(0);
  assert.equal(count(), 5, "it worked meanwhile");
});

test("a connection for events that does not open makes room, and what was missed is loaded", async () => {
  const page = openConnected();
  const [first] = page.sockets;
  await page.pass(4999);
  assert.equal(page.sockets.length, 1);
  await page.pass(1);
  assert.equal(page.sockets.length, 2);
  assert.equal(first.readyState, 2);
  page.requests.length = 0;
  page.socket().open();
  await page.pass(1000);
  assert.ok(page.asked("/api/v1/threads/a").length, "nobody heard an event until now");
  // The old one ends at last, and still says something.
  first.end();
  first.hear({ event: "state_transitioned", session_id: "s-a", state: "EXECUTING" });
  await page.pass(5000);
  assert.equal(page.sockets.length, 2);
  assert.notEqual(page.run("state.sessionState"), "EXECUTING");
});

test("a connection for events that says nothing any more is replaced", async () => {
  const page = openConnected();
  const [first] = page.sockets;
  first.open();
  await page.pass(15000);
  assert.deepEqual(first.sent.filter((op) => op === "ping"), ["ping"]);
  first.hear({ event: "pong" });
  await page.pass(8000);
  assert.equal(page.sockets.length, 1);
  await page.pass(7000);
  await page.pass(8000);
  assert.equal(page.sockets.length, 2, "the second one had no answer");
  // Nobody looks: then nothing is tried.
  const second = page.socket();
  second.open();
  page.document.hidden = true;
  await page.pass(60000);
  assert.deepEqual([second.sent.includes("ping"), page.sockets.length], [false, 2]);
  page.document.hidden = false;
  page.run("tellVisibility()");
  assert.equal(second.sent.at(-1), "ping", "the computer may have slept");
});

test("the text of an answer grows also without a connection for events", async () => {
  let text = "Once";
  const now = (more) => ({ ...withMessages("a", "Tell"), message_count: 1, session: { state: "EXECUTING", transition_seq: 1, pending_queue: [], active_task: { task_id: "t1" } }, ...more });
  const page = openConnected((_, path) => /^\/api\/v1\/threads\/a(\?last=60)?$/.test(path) && now({ draft: { text } }));
  page.run(`applyThreadPayload(${JSON.stringify(now())})`);
  await page.pass(3000);
  assert.equal(page.run("state.liveStreamDraft"), "Once");
  text = "Once upon a time";
  await page.pass(3000);
  assert.equal(page.run("state.liveStreamDraft"), "Once upon a time");
});

test("of a long answer only the new words come, and the page puts them together", async () => {
  const marked = (n, mark = `mark-000-${n}`) => ({ message_id: `m${n}`, role: n % 2 ? "assistant" : "user", content: `Message ${n}`, mark });
  const turn = (messages, more) => ({ ...chat("a", "EXECUTING"), messages, message_count: messages.length, session: { state: "EXECUTING", transition_seq: 1, pending_queue: [], active_task: { task_id: "t1" } }, ...more });
  let answer = null;
  const page = openConnected((_, path) => path.startsWith("/api/v1/threads/a") && !path.slice(17).startsWith("/") && answer);
  page.run(`scheduleLivePendingDom = () => {}; applyThreadPayload(${JSON.stringify(turn([marked(0), marked(1)]))})`);
  page.socket().open();
  const hear = (line, from, more) => page.socket().hear({ event: "agent_stream_chunk", session_id: "s-a", job_id: "t1", stream: "assistant_draft", line, from, ...more });
  const shown = () => page.run("state.liveStreamDraft");
  hear("I look 🙂 at");
  hear(" the files", 12);
  assert.equal(shown(), "I look 🙂 at the files");
  hear("into them", 10);
  assert.equal(shown(), "I look 🙂 into them");

  // A look at the chat says what is here. The answer leaves that out.
  const asked = () => page.requests.map(({ path }) => path).filter((path) => path.startsWith("/api/v1/threads/a") && !path.slice(17).startsWith("/"));
  page.requests.length = 0;
  answer = turn([{ message_id: "m0", is_known: true }, { ...marked(1, "mark-other"), content: "Changed" }, marked(2)], { draft: { is_heard: true, model_name: "Claude" } });
  await page.run('loadChatNews("s-a")');
  assert.deepEqual(asked(), ["/api/v1/threads/a?last=60&have=mark-000-0mark-000-1&hears=t1"]);
  assert.equal(contents(page), "Message 0,Changed,Message 2");
  assert.equal(shown(), "I look 🙂 into them");
  page.requests.length = 0;
  await page.run('refreshActiveChat("s-a")');
  assert.deepEqual(asked(), ["/api/v1/threads/a?have=mark-000-0mark-othermark-000-2&hears=t1"]);

  // The next answer, and one in another chat, do not go on with these words.
  hear("New", 0, { job_id: "t2" });
  assert.equal(shown(), "New");
  hear("Elsewhere", 0, { session_id: "s-b" });
  assert.equal(shown(), "New");

  // Events were lost: the whole text is loaded, and the service begins anew too.
  hear("One", 0);
  page.socket().hear({ event: "error", code: "EVENTS_LAGGED", message: "" });
  answer = turn([marked(0)], { draft: { text: "One, two, three" } });
  page.requests.length = 0;
  await page.pass(1000);
  assert.ok(asked().length && asked().every((path) => !path.includes("hears")), asked().join());
  assert.equal(shown(), "One, two, three");
  hear("One, two, three, four", 0);
  assert.equal(shown(), "One, two, three, four");

  // What cannot be put together is not shown. A new connection begins anew.
  const before = page.sockets.length;
  hear(" and five", 999);
  assert.equal(shown(), "One, two, three, four");
  await page.pass(100);
  assert.equal(page.sockets.length, before + 1);
});

test("after a look at another chat the running answer does not go back to what was heard before", async () => {
  const turn = (id, state, draft) => ({
    ...chat(id, state),
    messages: [],
    message_count: 0,
    session: { state, transition_seq: 1, pending_queue: [], active_task: state === "EXECUTING" ? { task_id: "t1" } : null },
    ...(draft && { draft }),
  });
  let text = "One";
  const isChat = (path, id) => path.startsWith(`/api/v1/threads/${id}`) && !path.slice(17).startsWith("/");
  const page = openConnected((_, path) => {
    if (isChat(path, "b")) return turn("b", "IDLE");
    if (!isChat(path, "a")) return null;
    return turn("a", "EXECUTING", path.includes("hears=t1") ? { is_heard: true } : { text });
  });
  page.run(`scheduleLivePendingDom = () => {}; applyThreadPayload(${JSON.stringify(turn("a", "EXECUTING"))})`);
  page.socket().open();
  const hear = (line, from) => page.socket().hear({ event: "agent_stream_chunk", session_id: "s-a", job_id: "t1", stream: "assistant_draft", line, from });
  const shown = () => page.run("state.liveStreamDraft");
  hear("One");
  await page.run('loadChatNews("s-a")');
  assert.ok(page.requests.at(-1).path.endsWith("hears=t1"), page.requests.at(-1).path);

  await page.run('openThread("b")');
  // It was on its way when the page went to the other chat.
  hear(" and two", 3);
  text = "One and two and three";
  await page.run('openThread("a")');
  assert.equal(shown(), text);
  for (const look of ["loadChatNews", "refreshActiveChat"]) {
    page.requests.length = 0;
    await page.run(`${look}("s-a")`);
    assert.ok(!page.requests.some(({ path }) => path.includes("hears")), "it says that it has heard all");
    assert.equal(shown(), text);
  }
  // The service goes on from what it has told this connection.
  const sockets = page.sockets.length;
  hear(" and three and four", 11);
  assert.equal(shown(), "One and two and three and four");
  page.requests.length = 0;
  await page.run('loadChatNews("s-a")');
  assert.ok(page.requests.at(-1).path.endsWith("hears=t1"));
  assert.equal(shown(), "One and two and three and four");
  assert.equal(page.sockets.length, sockets);
});

test("a message that waits and a Stop do not bring the whole chat again", async () => {
  const marked = (n) => ({ message_id: `m${n}`, role: n % 2 ? "assistant" : "user", content: `Message ${n}`, mark: `mark-000-${n}` });
  const turn = (state, more) => ({ ...chat("a", state), session: { state, transition_seq: 2, pending_queue: [], active_task: null }, ...more });
  const waiting = { queue_id: "q1", prompt: "And this", seq: 1 };
  const bodies = [];
  const page = openPage((_, path, body) => {
    if (!path.endsWith("/messages") && !path.endsWith("/cancel")) return null;
    bodies.push({ path, ...body });
    if (path.endsWith("/messages")) return turn("EXECUTING", { status: "queued", messages: null, session: { state: "EXECUTING", transition_seq: 2, pending_queue: [waiting] } });
    if (body.queue_id) return turn("EXECUTING", { status: "queue_updated", removed: true, messages: null });
    return turn("IDLE", { status: "cancelled", messages: [{ message_id: "m0", is_known: true }, { message_id: "m1", is_known: true }, { ...marked(2), content: "Stopped" }] });
  });
  page.run(`applyThreadPayload(${JSON.stringify(turn("EXECUTING", { messages: [marked(0), marked(1)] }))})`);
  await page.run('sendPrompt({ prompt: "And this" })');
  assert.equal(bodies.at(-1).knows_chat, true, JSON.stringify(bodies));
  assert.equal(contents(page), "Message 0,Message 1");
  assert.equal(page.run("state.pendingQueue.length"), 1);

  const removing = page.run('cancelActiveTurn({ queueId: "q1" })');
  // Something else arrives before the answer.
  page.run(`state.messages = [...state.messages, ${JSON.stringify(marked(5))}]`);
  await removing;
  assert.equal(bodies.at(-1).have, "mark-000-0mark-000-1");
  assert.equal(contents(page), "Message 0,Message 1,Message 5");
  assert.equal(page.run("state.pendingQueue.length"), 0);

  await page.run("cancelActiveTurn()");
  assert.equal(bodies.at(-1).have, "mark-000-0mark-000-1mark-000-5");
  assert.equal(contents(page), "Message 0,Message 1,Stopped");
});

test("the steps between the thoughts make one list, and no gaps", () => {
  const page = openPage();
  const said = "I read it first.\n\n\u2022 read_file(src/a.rs)\n\u2022 read_file(src/b.rs)\n\nNow I know.\n\n\u2022 edit_file(src/a.rs)";
  const html = page.run(`JSON.stringify(renderThoughtDetailsInner(${JSON.stringify(said)}))`).replaceAll("\\n", "\n");
  assert.equal(html.match(/thought-step-row/g).length, 3);
  assert.ok(html.includes("I read it first.\n\nNow I know."), html);
});

test("a command that is unknown here is looked up once", async () => {
  let entries = [];
  const page = openPage((_, path) => isAbout(path, "terminal") && { entries, running_cmd_id: null });
  const hear = (cmd_id, more) => page.run(`handleTerminalWsEvent(${JSON.stringify({ thread_id: "a", cmd_id, phase: "stdout", chunk: "two\n", ...more })})`);
  const shown = () => page.run("termState.entries.map((e) => `${e.command}: ${e.output}`).join()");
  await new Promise((done) => setTimeout(done, 20));
  page.requests.length = 0;
  entries = [{ cmd_id: "c1", command: "make", output: "one\n", running: true }];
  hear("c1");
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(shown(), "make: one\n");
  hear("c1");
  assert.equal(shown(), "make: one\ntwo\n");
  entries = [];
  for (let n = 0; n < 5; n++) hear("c2");
  await new Promise((done) => setTimeout(done, 20));
  for (let n = 0; n < 5; n++) hear("c2");
  await new Promise((done) => setTimeout(done, 20));
  assert.equal(page.asked("/api/v1/threads/a/terminal").length, 2);
  // After Clear the service has no list to look at, so it says what runs.
  hear("c2", { command: "serve" });
  assert.equal(shown(), "serve: two\n");
});

test("a command for the terminal is not lost, and not given back when it runs", async () => {
  let snapshot = { entries: [] };
  let started = () => {};
  const page = openPage(
    (_, path) => {
      if (isAbout(path, "terminal/exec")) return started(), broken();
      return isAbout(path, "terminal") && snapshot;
    },
    { clock: true }
  );
  const input = page.element("terminal-cmd-input");
  const enter = async () => {
    input.value = "npm test";
    page.element("mirk-toast").textContent = "";
    page.run("execUserTerminalCommand()");
    await page.pass(2000);
    return [input.value, page.element("mirk-toast").textContent];
  };
  assert.deepEqual(await enter(), ["npm test", NO_SERVICE]);
  assert.equal(new Set(page.asked("/api/v1/threads/a/terminal/exec").map(({ id }) => id)).size, 1);
  started = () => (snapshot = { entries: [], running_cmd_id: "c1" });
  assert.deepEqual(await enter(), ["", ""], "it runs");
  const [input2, said] = await enter();
  assert.equal(input2, "npm test");
  assert.match(said, /still runs/);
  assert.equal(new Set(page.asked("/api/v1/threads/a/terminal/exec").map(({ id }) => id)).size, 1, "one at a time");
  // Keys and passwords do not stand in the terminal, so the command can look different.
  const entry = (id, source) => ({ cmd_id: id, source, command: `npm test --token=[hidden ${id}]`, exit_code: 0 });
  snapshot = { entries: [entry("c1", "user")] };
  started = () => (snapshot = { entries: [entry("c1", "user"), entry("c2", "user")] });
  assert.deepEqual(await enter(), ["", ""], "it is over already");
  started = () => {};
  assert.deepEqual(await enter(), ["npm test", NO_SERVICE], "that was the one before");
  started = () => (snapshot = { entries: [...snapshot.entries, entry("c3", "ai")] });
  assert.deepEqual(await enter(), ["npm test", NO_SERVICE], "that was the agent");
});

test("the same command again is the same request while nobody knows whether it ran", async () => {
  let isBroken = true;
  const page = openPage(
    (_, path) => {
      if (path.includes("/terminal") && isBroken) broken();
      if (isAbout(path, "terminal/exec")) return { status: "started", cmd_id: "c1" };
      return isAbout(path, "terminal") && { entries: [{ cmd_id: "c1", source: "user", command: "npm test", exit_code: 0 }], running_cmd_id: null };
    },
    { clock: true }
  );
  const enter = async (command) => {
    page.element("terminal-cmd-input").value = command;
    page.run("execUserTerminalCommand()");
    await page.pass(3000);
    return page.asked("/api/v1/threads/a/terminal/exec").at(-1).id;
  };
  const first = await enter("npm test");
  isBroken = false;
  assert.equal(await enter("npm test"), first);
  assert.equal(page.run("termState.runningCmdId"), null, "it was over long ago");
  assert.notEqual(await enter("npm test"), first);
  isBroken = true;
  const other = await enter("npm run a");
  assert.notEqual(await enter("npm run b"), other);
});

test("a lost command that the terminal has shown since is a new one the next time", async () => {
  const page = openPage((_, path) => path.includes("/terminal") && broken(), { clock: true });
  const enter = async () => {
    page.element("terminal-cmd-input").value = "npm test";
    page.run("execUserTerminalCommand()");
    await page.pass(3000);
    return page.asked("/api/v1/threads/a/terminal/exec").at(-1).id;
  };
  const first = await enter();
  assert.equal(await enter(), first);
  page.run('handleTerminalWsEvent({ thread_id: "a", cmd_id: "c1", source: "user", phase: "started" })');
  page.run('handleTerminalWsEvent({ thread_id: "a", cmd_id: "c1", source: "user", phase: "exited", exit_code: 1 })');
  assert.notEqual(await enter(), first);
});

test("the terminal is free again after a short command, also when the answer to it comes last", async () => {
  let calls = 0;
  const page = openPage((_, path) => isAbout(path, "terminal/exec") && (++calls === 1 ? hangs() : { status: "started", cmd_id: "c1" }), { clock: true });
  page.element("terminal-cmd-input").value = "git status";
  page.run("execUserTerminalCommand()");
  await page.pass(100);
  const event = (phase) => page.run(`handleTerminalWsEvent({ thread_id: "a", cmd_id: "c1", source: "user", phase: "${phase}", exit_code: 0 })`);
  event("started");
  assert.equal(page.run("termState.runningCmdId"), "c1");
  event("exited");
  await page.pass(3000);
  assert.deepEqual([calls, page.run("termState.runningCmdId")], [2, null]);
});

test("a button that reaches nobody says so", async () => {
  const page = openLivePage((method, path) => {
    if (path === "/api/v1/folders" && method === "GET") return { folders: [{ folder_name: "none" }] };
    if (method === "DELETE" || method === "PATCH") broken();
  }, { clock: true });
  const toast = page.element("mirk-toast");
  page.run('state.historyTab = "local"; state.folders = [{ folder_name: "none" }]; state.threads = []; renderFolderTree()');
  page.click('[data-remove-folder="none"]');
  page.window.passed += 1000;
  page.click('[data-remove-folder="none"]');
  await page.pass(1300);
  assert.equal(toast.textContent, NO_SERVICE);
  assert.equal(page.run("state.folders.length"), 1);

  toast.textContent = "";
  const attached = page.run('attachRealProjectFolder("demo", "C:/work/demo", "a")');
  await page.pass(1300);
  assert.deepEqual([await attached, toast.textContent], [false, NO_SERVICE]);

  // One that nobody thought of.
  toast.textContent = "";
  page.window.fire("unhandledrejection", { reason: new TypeError("x is undefined"), preventDefault() {} });
  assert.equal(toast.textContent, "");
  const reason = page.run('api("/api/v1/x", { method: "DELETE" }).catch((err) => err)');
  await page.pass(1300);
  page.window.fire("unhandledrejection", { reason: await reason, preventDefault() {} });
  assert.equal(toast.textContent, NO_SERVICE);
});

test("a page whose files get lost on the way is loaded again", () => {
  const source = fs.readFileSync(new URL("../public/start.js", import.meta.url), "utf8");
  // What a browser keeps from one load of the tab to the next.
  const kept = new Map();
  const load = ({ isDesktop = false } = {}) => {
    const page = { reloads: 0, timers: [], fail: null, sheet: {}, performance: { now: () => page.now }, now: 0 };
    class HTMLScriptElement {}
    class HTMLLinkElement {
      rel = "stylesheet";
    }
    Object.assign(page, {
      HTMLScriptElement,
      HTMLLinkElement,
      __MIRK_DESKTOP__: isDesktop,
      sessionStorage: { getItem: (key) => kept.get(key) ?? null, setItem: (key, value) => kept.set(key, value), removeItem: (key) => kept.delete(key) },
      location: { reload: () => (page.reloads += 1) },
      document: { querySelector: () => ({ sheet: page.sheet }) },
      addEventListener: (_, listener) => (page.fail = (file) => listener({ target: new file() })),
      setTimeout: (run, after) => page.timers.push({ run, after }),
    });
    page.window = page;
    vm.runInNewContext(source, page);
    return page;
  };
  const patience = (page) => page.timers[0].after;

  // A hanging file: longer each time, and not for ever.
  const waits = [];
  for (let page = load(); waits.length < 10; page = load()) {
    page.timers[0].run();
    if (!page.reloads) break;
    waits.push(patience(page));
  }
  assert.deepEqual(waits, [8000, 16000, 32000, 64000, 128000]);
  kept.clear();

  // One that breaks is known at once.
  for (const file of ["HTMLScriptElement", "HTMLLinkElement"]) {
    const page = load();
    page.fail(page[file]);
    page.timers[1].run();
    assert.equal(page.reloads, 1);
  }

  // It runs: the next trouble begins at the first step again, and nothing takes typed text away.
  const page = load();
  page.__MIRK_RUNS_SINCE__ = 100;
  page.now = 9000;
  page.fail(page.HTMLScriptElement);
  page.timers[0].run();
  assert.deepEqual([page.timers.length, page.reloads, kept.size], [1, 0, 0]);

  assert.equal(load({ isDesktop: true }).timers.length, 0);
});
/* ---------- Opening a project ---------- */

const HOME = "C:\\Users\\me";
const FOUND = [
  { name: "shop-old", path: `${HOME}\\Documents\\shop-old`, used_at: "2026-12-30T10:00:00Z", folder_name: null },
  { name: "shop", path: `${HOME}\\Desktop\\shop`, used_at: "2026-12-29T10:00:00Z", folder_name: null },
  { name: "api", path: "D:\\work\\api", used_at: "2026-12-28T10:00:00Z", folder_name: "api", needs_choice: true },
  { name: "site", path: `${HOME}\\Desktop\\site`, used_at: null, folder_name: "site (Desktop)" },
];

async function openFolderPage(answer, { desktop = false, threadId = null, projects = FOUND } = {}) {
  const page = openPage(
    (method, path, body) => {
      const own = answer?.(method, path, body);
      if (own) return own;
      if (path === "/api/v1/fs/discover-projects") return { home: HOME, projects };
      if (path === "/api/v1/folders" && method === "POST") return [201, { folder_name: body.folder_name || "chosen" }];
    },
    { desktop }
  );
  page.body = withContents(page.element("folder-body"), page.document);
  page.element("folder-search").focus = () => (page.document.activeElement = page.element("folder-search"));
  page.run("initFolderDialog(); createNewThread = async (folder) => (state.openedIn = folder)");
  page.isOpen = () => page.element("folder-modal-backdrop").classList.has("is-open");
  page.rows = () => [...page.body.innerHTML.matchAll(/connect-item-title">([^<]*)</g)].map(([, title]) => title);
  page.type = async (text) => {
    page.element("folder-search").value = text;
    await page.element("folder-search").fire("input");
  };
  page.pick = async (selector) => {
    await page.body.fire("click", page.body.querySelector(selector));
    await settled();
  };
  page.enter = async () => {
    await page.element("folder-form").fire("submit");
    await settled();
  };
  page.taken = () => page.requests.filter(({ body }) => body && ("working_dir" in body)).map(({ path, body }) => ({ path, ...body }));
  await page.run(`openFolderModal(${JSON.stringify(threadId)})`);
  return page;
}

test("everything the project dialog needs is in index.html", () => {
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const ids = new Set(fs.readFileSync(SCRIPT, "utf8").match(/(?<=(?:getElementById|on)\(")(?:folder-|close-folder|new-folder|drop-hint)[\w-]*(?=")/g));
  assert.ok(ids.size >= 8);
  ids.forEach((id) => assert.ok(html.includes(`id="${id}"`), id));
});

test("a project is opened with one click, new ones stand first", async () => {
  const page = await openFolderPage();
  assert.equal(page.document.activeElement, page.element("folder-search"));
  assert.deepEqual(page.rows(), ["Choose a folder…", "On another computer…", "shop-old", "shop", "api", "site (Desktop)"]);
  assert.match(page.body.innerHTML, /On this computer[\s\S]*shop-old[\s\S]*~\\Documents[\s\S]*Already in Mirk[\s\S]*D:\\work/);
  await page.pick(`[data-folder-path="${FOUND[1].path}"]`);
  assert.deepEqual(page.taken(), [{ path: "/api/v1/folders", folder_name: "shop", working_dir: FOUND[1].path }]);
  assert.deepEqual([page.isOpen(), page.run("state.openedIn")], [false, "shop"]);

  // One that has another name in Mirk keeps it.
  await page.run("openFolderModal()");
  await page.pick(`[data-folder-path="${FOUND[3].path}"]`);
  assert.equal(page.taken()[1].folder_name, "site (Desktop)");
});

test("typing finds a project, and Enter takes the one that is marked", async () => {
  const page = await openFolderPage();
  await page.enter();
  assert.deepEqual(page.taken(), [], "nothing is typed yet");
  await page.type("SHOP");
  assert.deepEqual(page.rows().slice(0, 2), ["shop", "shop-old"], "the whole name comes first");
  assert.ok(!page.rows().some((title) => title.startsWith("Create")));
  assert.equal(page.body.innerHTML.match(/is-next/g).length, 1);
  await page.enter();
  assert.equal(page.taken()[0].working_dir, FOUND[1].path);

  await page.run("openFolderModal()");
  await page.type("bakery");
  assert.equal(page.rows()[0], "Create “bakery”");
  await page.enter();
  assert.deepEqual(page.taken()[1], { path: "/api/v1/folders", folder_name: "bakery", working_dir: null });

  // As "Copy as path" in Windows writes it.
  await page.run("openFolderModal()");
  await page.type(' "C:\\Users\\me\\My app" ');
  await page.enter();
  assert.deepEqual(page.taken()[2], { path: "/api/v1/folders", folder_name: null, working_dir: "C:\\Users\\me\\My app" });
});

test("the project with exactly the typed name comes first, also one that Mirk has already", async () => {
  const more = { name: "my api", path: `${HOME}\\Desktop\\my api`, used_at: null, folder_name: null };
  const page = await openFolderPage(null, { projects: [...FOUND, more] });
  await page.type("API");
  assert.deepEqual(page.rows(), ["api", "my api", "Choose a folder…", "On another computer…"]);
  // By the name that it has in the list of chats too, before one whose folder has that name.
  const twin = { name: "site (Desktop)", path: "D:\\site (Desktop)", used_at: null, folder_name: "other" };
  page.run(`foundProjects.list.unshift(${JSON.stringify(twin)})`);
  await page.type("site (desktop)");
  assert.deepEqual(page.rows(), ["site (Desktop)", "other", "Choose a folder…", "On another computer…"]);
  assert.match(page.body.innerHTML, /site \(Desktop\)<\/span>\s*<span class="connect-item-sub">~\\Desktop\\site</, "the folder has another name");
  await page.enter();
  assert.deepEqual(page.taken(), [{ path: "/api/v1/folders", folder_name: "site (Desktop)", working_dir: FOUND[3].path }]);
  await page.run("openFolderModal()");
  // The way to the home folder is not shown, so a word of it finds nothing.
  await page.type("users");
  assert.equal(page.rows()[0], "Create “users”");
});

test("nothing is made while the projects are still looked for", async () => {
  const page = await openFolderPage();
  page.run("foundProjects.list = null; foundProjects.problem = null; renderFolderDialog()");
  await page.type("bakery");
  assert.deepEqual(page.rows(), ["Choose a folder…", "On another computer…"]);
  await page.enter();
  assert.deepEqual([page.taken(), page.isOpen()], [[], true]);
  // A path needs no list.
  await page.type("D:\\work\\new");
  await page.enter();
  assert.equal(page.taken()[0].working_dir, "D:\\work\\new");
});

test("a project that cannot be opened leaves the dialog there", async () => {
  const page = await openFolderPage((method, path) => path === "/api/v1/folders" && method === "POST" && [400, { error: "It is gone" }]);
  await page.pick(`[data-folder-path="${FOUND[1].path}"]`);
  assert.equal(page.isOpen(), true);
  assert.match(page.element("mirk-toast").textContent, /It is gone/);
  assert.equal(page.run("folderChoice.busy"), "");
});

test("the Mirk window asks Windows for the folder", async () => {
  const page = await openFolderPage(null, { desktop: true });
  const asks = () => page.told.filter((message) => message === "win:choose_folder").length;
  await page.pick('[data-folder-act="choose"]');
  await page.pick('[data-folder-act="choose"]');
  assert.equal(asks(), 1, "one folder window at a time");
  page.window.__mirkFolderChosen({ path: null, problem: null });
  assert.deepEqual([page.taken(), page.run("folderChoice.busy"), page.isOpen()], [[], "", true]);

  await page.pick('[data-folder-act="choose"]');
  page.window.__mirkFolderChosen({ path: null, problem: "Choose a folder on the drive" });
  assert.match(page.body.innerHTML, /role="alert">Choose a folder on the drive/);

  // Outside the home folder: only a choice there allows it.
  await page.pick('[data-folder-path="D:\\work\\api"]');
  assert.deepEqual([asks(), page.taken()], [3, []]);
  page.window.__mirkFolderChosen({ path: "D:\\work\\api", problem: null });
  await settled();
  assert.deepEqual(page.taken(), [{ path: "/api/v1/folders", folder_name: null, working_dir: "D:\\work\\api" }]);
  assert.equal(page.isOpen(), false);
});

test("in a browser the folders are listed to step into", async () => {
  const inside = { [HOME]: ["Desktop", "Music"], [`${HOME}\\Desktop`]: ["shop"] };
  const page = await openFolderPage((_, path) => {
    if (!path.startsWith("/api/v1/fs/folder")) return null;
    const wanted = decodeURIComponent(path.split("?path=")[1] || HOME);
    if (!inside[wanted]) return [400, { error: "No such folder" }];
    return { path: wanted, parent: wanted === HOME ? null : HOME, folders: inside[wanted] };
  });
  await page.pick('[data-folder-act="choose"]');
  assert.deepEqual(page.rows(), ["Desktop", "Music"]);
  assert.equal(page.element("folder-back").hidden, false);
  await page.pick(`[data-connect-folder="${HOME}\\Desktop"]`);
  assert.deepEqual([page.rows(), page.element("folder-search").value], [["Up one folder", "shop"], `${HOME}\\Desktop`]);
  await page.type("C:\\nowhere");
  await page.enter();
  assert.match(page.body.innerHTML, /No such folder/);
  assert.deepEqual(page.rows(), ["Up one folder", "shop"], "the last list stays");
  await page.type("D:\\typed");
  await page.pick('[data-folder-act="take"]');
  assert.equal(page.taken()[0].working_dir, "D:\\typed", "what the field says, not the list");

  await page.run("openFolderModal()");
  await page.pick('[data-folder-act="choose"]');
  await page.element("folder-back").fire("click");
  assert.equal(page.rows()[0], "Choose a folder…");
});

test("a chat without its folder is offered the one with the same name first", async () => {
  const page = await openFolderPage((method, path) => method === "PATCH" && path === "/api/v1/threads/a" && chat("a", "IDLE"), { threadId: "a" });
  page.run('state.threads = [{ thread_id: "a", folder: "demo", working_dir: "E:\\\\old\\\\Shop" }]; renderFolderDialog()');
  assert.deepEqual(page.rows(), ["Choose a folder…", "shop", "shop-old", "api", "site (Desktop)"]);
  assert.equal(page.element("folder-modal-title").textContent, "Where is the folder of this chat?");
  await page.pick(`[data-folder-path="${FOUND[1].path}"]`);
  assert.deepEqual(page.taken(), [{ path: "/api/v1/threads/a", folder_name: "shop", working_dir: FOUND[1].path }]);
});

test("a folder dropped on the window opens, one on the message box is named there", async () => {
  const page = await openFolderPage(null, { desktop: true });
  page.run('closeModal(document.getElementById("folder-modal-backdrop")); var written = []; writeAtCursor = (text) => written.push(text)');
  page.window.devicePixelRatio = 2;
  let at;
  page.document.elementFromPoint = (...place) => ((at = place), { closest: () => null });
  const hint = page.element("drop-hint");
  page.window.__mirkDragged(true);
  assert.deepEqual([hint.hidden, hint.querySelector("strong").textContent], [false, "Drop to open it as a project"]);
  const folder = "D:\\work\\new app";
  const opened = () => page.told.filter((message) => message === "win:open_dropped").length;
  page.window.__mirkDropped({ folders: [folder], files: [], x: 400, y: 200 });
  assert.deepEqual([hint.hidden, at.join(), opened()], [true, "200,100", 1]);
  page.window.__mirkFolderChosen({ path: folder, problem: null });
  await settled();
  assert.equal(page.taken()[0].working_dir, folder);

  page.document.elementFromPoint = () => ({ closest: (selector) => selector === ".composer-zone" });
  page.window.__mirkDropped({ folders: [folder], files: ["C:\\a.txt"], x: 0, y: 0 });
  page.window.__mirkDropped({ folders: [folder], files: [], x: 0, y: 0 });
  assert.equal(page.run("JSON.stringify(written)"), JSON.stringify(['"D:\\work\\new app" C:\\a.txt', '"D:\\work\\new app"']));
  assert.deepEqual([page.taken().length, opened()], [1, 1], "a path in a message opens nothing");

  page.document.elementFromPoint = () => null;
  page.window.__mirkDropped({ folders: ["D:\\"], files: [], x: 0, y: 0 });
  page.window.__mirkFolderChosen({ path: null, problem: "Not a whole drive" });
  assert.match(page.element("mirk-toast").textContent, /Not a whole drive/);
  assert.equal(page.run("folderChoice.busy"), "");
  page.window.__mirkDragged(null);
  assert.equal(hint.hidden, true);

  // It promises only what happens.
  page.run('folderChoice.threadId = "a"');
  page.window.__mirkDragged(true);
  assert.equal(hint.querySelector("strong").textContent, "Drop to open it as a project");
  page.run('openFolderModal("a")');
  page.window.__mirkDragged(true);
  assert.equal(hint.querySelector("strong").textContent, "Drop to use this folder");
  page.window.__mirkDragged(false);
  assert.equal(hint.querySelector("strong").textContent, "Drop one folder");
  page.run('closeModal(document.getElementById("folder-modal-backdrop")); isDialogOpen = () => true');
  page.window.__mirkDragged(true);
  assert.equal(hint.hidden, true, "over another dialog nothing happens");
});

test("a project whose chat does not come leaves the dialog there", async () => {
  const page = await openFolderPage();
  page.run("createNewThread = async () => null");
  await page.pick(`[data-folder-path="${FOUND[1].path}"]`);
  assert.equal(page.isOpen(), true);
});

/* ---------- The panel on the right, the shortcuts and the stage ---------- */

/** Presses a key with Ctrl. Returns whether the page kept it. */
function pressCtrl(page, key) {
  let kept = false;
  page.window.fire("keydown", { key, ctrlKey: true, target: page.element("composer-input"), preventDefault: () => (kept = true) });
  return kept;
}

test("the tasks panel opens in every width, and lies over the chat in a small window", async () => {
  const page = openPage();
  page.run("bindEvents()");
  const root = page.element("ide-root").classList;
  const button = page.element("toggle-right-btn");
  await button.fire("click");
  assert.deepEqual([root.contains("right-collapsed"), page.run('localStorage.getItem("mirk-drawer")')], [true, "closed"]);
  pressCtrl(page, "j");
  assert.equal(root.contains("right-collapsed"), false);

  page.window.narrow = true;
  assert.equal(page.run("drawerIsOpen()"), false);
  await button.fire("click");
  assert.deepEqual([root.contains("drawer-over"), page.run("drawerIsOpen()")], [true, true]);
  assert.equal(page.run('localStorage.getItem("mirk-drawer")'), "open", "a wide window keeps what was chosen there");
  page.window.fire("keydown", { key: "Escape", target: button, preventDefault() {} });
  assert.equal(root.contains("drawer-over"), false);
  page.run('openPreview({ kind: "page", name: "a.html", path: "C:\\\\a.html" })');
  assert.equal(page.run("isPreviewSeen()"), true);
  page.window.narrow = false;
  page.run("moveDrawer()");
  assert.deepEqual([root.contains("drawer-over"), page.run("isPreviewSeen()")], [false, true]);
});

test("the shortcuts do nothing behind an open dialog", () => {
  const page = openPage();
  page.run("bindEvents(); var made = 0; createNewThread = async () => made++; var isOver = true; isDialogOpen = () => isOver");
  const root = page.element("ide-root").classList;
  const before = [...root];
  for (const key of ["n", "b", "j", "k", "`"]) assert.equal(pressCtrl(page, key), true, `${key} does nothing in the browser either`);
  assert.equal(pressCtrl(page, "c"), false, "copying works");
  assert.deepEqual([page.run("made"), [...root]], [0, before]);
  page.run("isOver = false; state.stageTakeover = true; toggleImmersiveStage = (on) => (state.stageTakeover = on)");
  pressCtrl(page, "n");
  assert.deepEqual([page.run("made"), page.run("state.stageTakeover")], [1, false], "the new chat can be seen");
});

test("the stage names a Judge only when one has looked", () => {
  const said = (verdict) => {
    const page = openPage();
    page.run("var said = []; stageRecord = (kind, text) => said.push(text); stageLive.turn = { endedAt: 0 }");
    page.run(`stageOnJudge(${JSON.stringify(verdict)})`);
    return page.run("said.join()");
  };
  const own = "mirk-internal-arbiter";
  assert.equal(said({ judge_model_slug: own, verdict: "unverified", score: 100 }), "");
  assert.equal(said({ judge_model_slug: own, verdict: "approved", score: 100 }), "");
  assert.equal(said({ judge_model_slug: own, verdict: "needs_changes", score: 40 }), "Run checks 40/100 · asked for changes");
  assert.equal(said({ judge_model_slug: "gpt", verdict: "approved", score: 91 }), "Judge 91/100 · passed");
  assert.equal(said({ judge_model_slug: "gpt", verdict: "unverified", judge_unscored: true }), "Judge gave no score · not reviewed");
  assert.equal(said({ judge_model_slug: own, verdict: "unverified", course: "tests_decided" }), "");
  assert.equal(said({ judge_model_slug: "gpt", verdict: "advisory", course: "settled_by_tests" }), "Corrected after the Judge, and the tests pass");
  assert.equal(said({ judge_model_slug: own, verdict: "needs_changes", course: "sent_back" }), "The tests fail after one correction");
});

test("a provider that is not ready says what it needs", () => {
  const page = openPage();
  const label = (id) => page.run(`notReadyLabel({ provider_id: "${id}" })`);
  assert.deepEqual(["ollama_local", "morse_api", "codex"].map(label), ["Not running", "API key missing", "Sign-in required"]);
});

test("the start page follows the providers", () => {
  const page = openPage();
  page.run("var drawn = 0; renderMessages = () => drawn++; state.messages = []");
  const answer = (ready) => page.run(`applyProvidersPayload(${JSON.stringify({ providers: [{ ...provider("claude_code", "Claude"), ready }] })}); drawn`);
  assert.deepEqual([answer(false), answer(true), answer(true), answer(false)], [0, 1, 1, 2]);
  page.run('state.messages = [{ role: "user", content: "Hi" }]');
  assert.equal(answer(true), 2, "a chat is not drawn again for that");
});

test("a command that failed is forgotten when a later one works", () => {
  const page = openPage();
  const failed = (...codes) => page.run(`termState.entries = ${JSON.stringify(codes.map((exit_code, i) => ({ cmd_id: `c${i}`, exit_code, running: exit_code === undefined })))}; latestFailedTerminalEntry()?.cmd_id`);
  assert.deepEqual([failed(0, 1), failed(1, 0), failed(1, undefined), failed(130), failed()], ["c1", undefined, "c0", undefined, undefined]);
});

test("a project that was folded stays so after the next start", () => {
  const stored = new Map();
  openPage(null, { stored }).run('foldProject("shop", true); foldProject("api", true); foldProject("api", false)');
  assert.equal(openPage(null, { stored }).run("[...state.collapsedFolders].join()"), "shop");
});

test("the open chat has its row, also when the list does not hold it", async () => {
  const page = openPage((_, path) => (path === "/api/v1/threads/old" ? { ...chat("old", "IDLE"), thread: local("old", "01") } : undefined));
  await page.run('openThread("old")');
  assert.equal(page.run('state.threads.filter((t) => t.thread_id === "old").length'), 1);
  page.run("gatherChats(); gatherChats()");
  assert.equal(page.run('state.threads.filter((t) => t.thread_id === "old").length'), 1);
});

/* ---------- The part of a long chat that is drawn ---------- */

/** A page in which chat "a" has `count` messages. `drawn()` says which of them the page shows. */
function openLongChat(count, text = (i) => `Message ${i}`) {
  const page = openPage();
  const { createElement } = page.document;
  page.document.createElement = (tag) =>
    tag !== "template" ? createElement(tag) : { set innerHTML(html) { this.content = TreeNode.of(html); } };
  const blocks = [];
  page.element("chat-earlier").after = (block) => {
    blocks.unshift(block);
    block.remove = () => blocks.splice(blocks.indexOf(block), 1);
    block.offsetHeight = 900;
    for (const el of block.children) el.replaceWith = (next) => block.children.splice(block.children.indexOf(el), 1, next);
  };
  let last = [];
  page.window.keepColumn = (html) => (last = html);
  page.run("patchMessageColumn = (col, key, html) => { keepColumn(html); return true; }; watchChatStart(); initFind()");
  const messages = Array.from({ length: count }, (_, i) => ({ message_id: `m${i}`, role: i % 2 ? "assistant" : "user", content: text(i) }));
  const show = (list = messages, chatId = "a") => {
    page.window.shown = JSON.parse(JSON.stringify(list));
    page.run(`state.activeThreadId = "${chatId}"; state.messages = shown; renderMessages()`);
  };
  const places = (html) => [...html.matchAll(/data-msg-copy="(\d+)"/g)].map(([, i]) => Number(i));
  const inBlock = (block) =>
    block.children.flatMap(function all(el) {
      const own = el.getAttribute("data-msg-copy");
      return [...(own ? [Number(own)] : []), ...el.children.flatMap(all)];
    });
  const drawn = () => {
    const all = [...blocks.flatMap(inBlock), ...places(last.join(""))];
    assert.deepEqual(all, all.map((_, i) => all[0] + i), "each message once and in order");
    return [all[0], all.length];
  };
  show();
  return { ...page, messages, blocks, show, drawn, button: page.element("chat-earlier") };
}

test("a long chat begins with its last messages, and the others are one click away", async () => {
  const { show, drawn, button, messages } = openLongChat(400);
  assert.deepEqual(drawn(), [250, 150]);
  assert.equal(button.hidden, false);
  assert.equal(button.textContent, "Show earlier messages (250)");
  await button.fire("click");
  assert.deepEqual(drawn(), [150, 250]);
  // What comes in leaves it as it is.
  show([...messages, { message_id: "new", role: "user", content: "And now?" }]);
  assert.deepEqual(drawn(), [150, 251]);
  await button.fire("click");
  await button.fire("click");
  assert.deepEqual(drawn(), [0, 401]);
  assert.equal(button.hidden, true);
  show(messages.slice(0, 300), "b");
  assert.deepEqual(drawn(), [150, 150], "another chat begins at its own end");
});

test("a short chat is drawn whole and has no button", () => {
  const { drawn, button } = openLongChat(150);
  assert.deepEqual(drawn(), [0, 150]);
  assert.equal(button.hidden, true);
});

test("earlier messages that change are drawn again, as many as before", async () => {
  const { show, drawn, blocks, button, messages } = openLongChat(400);
  await button.fire("click");
  await button.fire("click");
  const before = [...blocks];
  show();
  assert.deepEqual(blocks, before, "the same messages stay as they are");
  const elements = [...blocks[0].children];
  show(messages.map((m, i) => (i === 100 ? { ...m, content: "Rewritten" } : m)));
  assert.deepEqual(blocks, before);
  const isOther = blocks[0].children.flatMap((el, i) => (el === elements[i] ? [] : [i]));
  assert.deepEqual(isOther, [50, 51], "it, and the one behind it, whose name depends on it");
  assert.match(blocks[0].children[50].textContent, /Rewritten/);
  assert.deepEqual(drawn(), [50, 350]);
  // A chat that was compacted has fewer than the page began with.
  show(messages.slice(0, 40));
  assert.deepEqual(drawn(), [0, 40]);
  assert.equal(blocks.length, 0);
});

test("whoever reads further up stays there when messages before it come or go", () => {
  const { run, element, show, messages } = openLongChat(400);
  // Each message is 100 high, the 300th is at the top of the view.
  run("messageElement = (i) => ({ getBoundingClientRect: () => ({ top: (i - 300) * 100, bottom: (i - 299) * 100 }) }); chatEnd.isFollowed = false");
  run("patchMessageColumn = () => false");
  const box = element("chat-scroller");
  const at = (list) => {
    box.scrollTop = 5000;
    show(list);
    return box.scrollTop;
  };
  assert.equal(at([...messages, { message_id: "new", role: "assistant", content: "More" }]), 5000);
  const merged = ["x", "y"].map((id) => ({ message_id: id, role: "user", content: "From elsewhere" }));
  assert.equal(at([...messages.slice(0, 280), ...merged, ...messages.slice(280)]), 5200);
  assert.equal(at(messages), 4800);
  run("chatEnd.isFollowed = true");
  assert.equal(run("placeOfReader()"), null);
});

test("earlier messages come by themselves near the top, and far ones rest with their real size", async () => {
  const { element, window, blocks, drawn } = openLongChat(700);
  window.requestAnimationFrame = (draw) => setTimeout(draw);
  const box = element("chat-scroller");
  box.scrollTop = 5000;
  await box.fire("scroll");
  await settled();
  assert.equal(blocks.length, 0);
  box.scrollTop = 900;
  for (let i = 0; i < 4; i++) {
    await box.fire("scroll");
    await settled();
  }
  assert.deepEqual(drawn(), [150, 550]);
  assert.deepEqual(blocks.map((block) => block.classList.contains("is-resting")), [false, false, true, true]);
  assert.equal(blocks[2].style.containIntrinsicSize, "auto 900px");
});

test("Ctrl+F finds a text anywhere in the chat, the newest message first", async () => {
  const { run, element, drawn } = openLongChat(400, (i) => (i % 100 === 5 ? `A FIŞ and İstanbul ${i}` : `Message ${i}`));
  run("markFound = () => []; messageElement = ((find) => (i) => (find(i), document.createElement('div')))(messageElement)");
  const [input, count] = [element("chat-find-input"), element("chat-find-count")];
  input.select = () => {};
  element("chat-find").hidden = true;
  assert.equal(run("openFind()"), true);
  assert.equal(element("chat-find").hidden, false);
  const look = async (text) => {
    input.value = text;
    await input.fire("input");
    return count.textContent;
  };
  for (const text of ["fiş", "istanbul", "ISTANBUL", " İstanbul "]) assert.equal(await look(text), "4 of 4", text);
  assert.deepEqual(drawn(), [250, 150]);
  run("goToHit(chatFind.at - 1)");
  assert.equal(count.textContent, "3 of 4");
  assert.equal(drawn()[0] <= 205, true, "it was not drawn before");
  run("goToHit(chatFind.at + 1); goToHit(chatFind.at + 1)");
  assert.equal(count.textContent, "1 of 4", "and round again");
  assert.equal(drawn()[0], 0);
  assert.equal(await look("nowhere"), "Not found");
  assert.equal(await look(""), "");
  run("closeFind()");
  assert.equal(element("chat-find").hidden, true);
  run("state.messages = []");
  assert.equal(run("openFind()"), false, "there is nothing to search");
});

test("what is found is what can be read, not how it was written", () => {
  const { run } = openLongChat(1);
  const has = (message, text) => run(`searchedText(${JSON.stringify({ role: "assistant", ...message })}).includes(foldCase(${JSON.stringify(text)}))`);
  const content = "The **total price** is wrong in `app.js` and [there](https://x.example/y) & <here>\n\nNext\n\n```js\nlet a = 2 ** 3;\nrun(a);\n```";
  for (const text of ["total price is wrong", "app.js and there & <here>", "a = 2 ** 3"]) assert.equal(has({ content }, text), true, text);
  for (const text of ["**total", "x.example", "<strong", "Copy", "hereNext", "3;run"]) assert.equal(has({ content }, text), false, text);
  assert.equal(has({ role: "user", content: "a **b**" }, "**b**"), true, "a message of the person is shown as written");
  assert.equal(has({ content: "Tools run: Bash, mcp__x__read_page" }, "ran bash, read page"), true);
  const change = { file_path: "src/invoice.rs", additions: 1, deletions: 0, lines: ["+let sum_of_lines = 1;"] };
  assert.equal(has({ content: "Done", code_diff: change }, "invoice.rs"), true);
  assert.equal(has({ content: "Done", code_diff: change }, "sum_of_lines"), true);
});

test("the count of the search belongs to the messages that are there now", async () => {
  const { run, element, show, messages } = openLongChat(10, (i) => (i === 3 || i === 7 ? "zebra" : `Message ${i}`));
  run("markFound = () => []; messageElement = () => document.createElement('div')");
  const [input, count] = [element("chat-find-input"), element("chat-find-count")];
  const look = async (text) => ((input.value = text), await input.fire("input"));
  input.select = () => {};
  element("chat-find").hidden = true;
  run("openFind()");
  await look("zebra");
  run("stepToHit(-1)");
  assert.equal(count.textContent, "1 of 2");
  const more = [...messages, { message_id: "new", role: "assistant", content: "One more zebra and a lion" }];
  show(more);
  assert.equal(count.textContent, "1 of 3");
  await look("lion");
  show(messages);
  assert.equal(count.textContent, "Not found");
  show(more);
  assert.equal(count.textContent, "1 found", "nobody was taken there");
  run("stepToHit(-1)");
  assert.equal(count.textContent, "1 of 1");
  show(messages, "b");
  assert.equal(element("chat-find").hidden, true, "another chat");
});

test("a change too large for its card says how many lines are missing", () => {
  const { run } = openLongChat(1);
  const card = (additions, lines) => {
    const change = { file_path: "a.txt", additions, deletions: 1, lines };
    return run(`messageHtml(${JSON.stringify({ role: "assistant", content: "Done", code_diff: change })}, 0)`);
  };
  const lines = ["@@ -1 +1,2 @@", "-old", "+new", " same", "+more"];
  assert.doesNotMatch(card(2, lines), /diff-more/);
  assert.match(card(3, lines), />1 more changed line</);
  assert.match(card(9, lines), />7 more changed lines</);
});

test("the taskbar button lights up when a chat asks or has answered, unless Mirk is in front", async () => {
  const page = openPage(
    (_, path) => {
      if (isAbout(path, "approvals")) return { approvals: [] };
      if (isAbout(path, "messages")) return chat("a", "COMPLETED", "completed");
    },
    { desktop: true }
  );
  const lit = () => page.told.splice(0).filter((message) => message === "win:attention").length;
  await page.run('sendPrompt({ prompt: "go on" })');
  assert.equal(lit(), 0);
  page.window.focused = false;
  await page.run('sendPrompt({ prompt: "go on" })');
  assert.equal(lit(), 1);
  page.run(`addApproval("a", ${JSON.stringify(question("q1"))}); paintAttention()`);
  assert.equal(lit(), 1, "once for a question, however often it is painted");
  // Most turns end like this: the message is only taken, and the daemon says later that it is through.
  page.run('noteWorkingSessions(["s-a", "s-b"])');
  assert.equal(lit(), 0);
  page.run('noteWorkingSessions(["s-b"])');
  assert.equal(lit(), 1);
  // A second question lights it up again, an answered one does not.
  page.run(`addApproval("b", ${JSON.stringify(question("q2"))}); paintAttention()`);
  assert.equal(lit(), 1);
  page.run('approvalsOf("a").length = 0; paintAttention()');
  assert.equal(page.run("toldWaiting.size"), 1);
  assert.equal(lit(), 0);
});

test("Windows is told which chat is done or asks, unless Mirk is in front", async () => {
  const page = openPage(null, { desktop: true });
  const told = () =>
    page.told.splice(0).filter((message) => message.startsWith("win:news:")).map((message) => JSON.parse(message.slice(9)));
  page.run('state.threads.forEach((t) => (t.session_id = `s-${t.thread_id}`))');
  page.run('noteWorkingSessions(["s-a", "s-b"]); noteWorkingSessions([])');
  assert.deepEqual(told(), [], "the person sees it");
  page.window.focused = false;
  page.run('noteWorkingSessions(["s-a", "s-b"]); noteWorkingSessions(["s-b"])');
  assert.deepEqual(told(), [{ chat: "a", title: "Chat a", text: "Finished" }]);
  // It waits for an answer, or something went wrong.
  const ends = (state) =>
    page.run(`noteWorkingSessions(["s-a", "s-b"]); noteWorkingSessions(["s-b"], { session_id: "s-a", state: "${state}" })`);
  ends("WAITING_APPROVAL");
  assert.deepEqual(told(), []);
  ends("FAILED");
  assert.deepEqual(told(), [{ chat: "a", title: "Chat a", text: "Ended with an error" }]);
  ends("COMPLETED");
  assert.equal(told()[0].text, "Finished");
  page.run(`addApproval("b", ${JSON.stringify(question("q1", "b"))}); paintAttention(); paintAttention()`);
  assert.deepEqual(told(), [{ chat: "b", title: "Chat b", text: "Needs your answer" }]);

  // A command that went on beside the answers has ended by itself.
  const task = (id, how) => ({ id, title: `npm run ${id}`, since_ms: 1, ...(how && { ended: { how, words: "" } }) });
  const show = (...tasks) => page.run(`showBackgroundWork(${JSON.stringify(tasks)})`);
  show(task("dev"), task("test"));
  show(task("dev", "stopped"), task("test", "failed"));
  show(task("test", "failed"));
  assert.deepEqual(told().map(({ chat: id, text }) => [id, text]), [["a", "Failed: npm run test"]]);

  // A click on the news.
  page.requests.length = 0;
  page.window.__mirkOpenChat("b");
  await settled();
  assert.equal(page.asked("/api/v1/threads/b").length, 1);
});

test("a very long text asks for skills only with its beginning and its end", async () => {
  const page = openPage();
  // A cut through a character of two parts must not stop the request.
  const text = `Fill in the form ${"😀".repeat(5000)}!${"😀".repeat(5000)} by tonight`;
  page.element("composer-input").value = text;
  await page.run("updateLivePreview()");
  await settled();
  const asked = page.requests.filter(({ path }) => path.startsWith("/api/v1/devsly/skills")).at(-1).path;
  const words = new URLSearchParams(asked.split("?")[1]).get("q");
  assert.ok(words.startsWith("Fill in the form") && words.endsWith("by tonight"));
  assert.equal(words.length, 6001);
  assert.equal(page.requests.find(({ path }) => path === "/api/v1/route/preview").body.prompt, text, "the choice of the model sees all");
});

test("the finished answer goes on with what was drawn while it was written", () => {
  const page = openPage();
  const node = (html, is) => ({
    html, is,
    isEqualNode: (other) => html === other.html,
    replaceWith(other) {
      const all = page.window.finished.children;
      all[all.indexOf(this)] = other;
    },
  });
  const finish = (written, finished, { thoughts = false } = {}) => {
    page.window.written = { children: written.map((html) => node(html, "live")) };
    const children = [...(thoughts ? ["thoughts"] : []), ...finished].map((html) => node(html, "new"));
    page.window.finished = { children, firstElementChild: { matches: () => thoughts } };
    page.run("keepWrittenAnswer(window.written, window.finished)");
    return children.map((el) => el.is).join(" ");
  };
  assert.equal(finish(["One", "code", "Tw"], ["One", "code", "Two"], { thoughts: true }), "new live live new", "the last one was not whole yet");
  assert.equal(finish(["One", "code"], ["One", "code", "Two", "You stopped this answer"]), "live live new new");
  assert.equal(finish(["One", '<a href="old">docs</a>', "Two"], ["One", '<a href="new">docs</a>', "Two"]), "live new new");
  page.run("keepWrittenAnswer(window.written, undefined)");
});

test("Ctrl with + and - makes the desktop window larger and smaller, and it stays so", async () => {
  const stored = new Map();
  const open = () => {
    const page = openPage(undefined, { desktop: true, stored });
    page.run("initDesktopZoom()");
    page.zooms = () => page.told.splice(0).filter((message) => message.startsWith("win:zoom:"));
    return page;
  };
  const page = open();
  assert.deepEqual(page.zooms(), []);
  for (const key of ["+", "=", "-", "a"]) await page.document.fire("keydown", undefined, { key, ctrlKey: true });
  await page.document.fire("keydown", undefined, { key: "+" });
  assert.deepEqual(page.zooms(), ["win:zoom:110", "win:zoom:125", "win:zoom:110"]);
  const next = open();
  assert.deepEqual(next.zooms(), ["win:zoom:110"]);
  await next.document.fire("keydown", undefined, { key: "0", ctrlKey: true });
  assert.deepEqual(next.zooms(), ["win:zoom:100"]);
});

/* ---------- The words in the messages of all chats ---------- */
const foundChat = (id, more) => ({
  thread: { ...local(id, "10"), title: `Chat ${id}` },
  hits: 1,
  message_id: `m-${id}`,
  role: "assistant",
  created_at: "2026-12-10T10:00:00Z",
  excerpt: [["… the ", false], ["prompt cache", true], [" of <b>", false]],
  ...more,
});

/** Local with a search field. `search(text)` types there and waits; `answers` play the search of the messages. */
function openSearchPage(answers, more) {
  const page = openLivePage((method, path) => {
    if (path.startsWith("/api/v1/search?")) return answers(new URLSearchParams(path.split("?")[1]));
    return more?.(method, path) || (path.includes("q=") && { threads: [] });
  });
  page.run(`state.activeThread = null; state.activeThreadId = null; state.historyTab = "local";
    state.threads = ${JSON.stringify([local("t", "10", { title: "Kitchen lights" })])}; renderFolderTree()`);
  let timer = () => {};
  page.window.setTimeout = (callback, ms) => (ms === 200 && (timer = callback), 1);
  page.type = (text) => page.run(`state.searchQuery = ${JSON.stringify(text)}; searchThreadsOnServer(); renderFolderTree()`);
  page.search = async (text) => {
    page.type(text);
    timer();
    await idle();
  };
  return page;
}

test("a search shows the chats that have the words in a message under those with them in the name", async () => {
  const page = openSearchPage(() => ({ chats: [foundChat("x", { hits: 3 }), foundChat("y", { role: "user" })], total: 9, is_complete: false }));
  await page.search("lights");
  const html = page.list.innerHTML;
  assert.ok(page.asked("/api/v1/search?q=lights&origin=local").length);
  assert.ok(html.indexOf('data-open-thread="t"') < html.indexOf("In messages"));
  assert.match(html, /In messages <span class="folder-count">9</);
  assert.match(html, /… the <mark>prompt cache<\/mark> of &lt;b&gt;/);
  assert.match(html, /title="3 messages">3</);
  assert.match(html, /You:<\/span> … the/);
  assert.match(html, /The first 2 of 9 chats/);
  assert.match(html, /older chats were left out/);
  page.run("clearSearch(); renderFolderTree()");
  assert.doesNotMatch(page.list.innerHTML, /In messages|found-row/);
});

test("what was found for the last word stays until the next answer, and a late answer is dropped", async () => {
  const waiting = new Map();
  const page = openSearchPage((query) => new Promise((done) => waiting.set(query.get("q"), done)));
  await page.search("cache");
  assert.match(page.list.innerHTML, /Searching…/);
  waiting.get("cache")({ chats: [foundChat("x")], total: 1, is_complete: true });
  await idle();
  assert.match(page.list.innerHTML, /data-found-thread="x"/);
  await page.search("cache m");
  assert.match(page.list.innerHTML, /found-group"[^>]*aria-busy="true"/);
  await page.search("cache morse");
  waiting.get("cache m")({ chats: [foundChat("late")], total: 1, is_complete: true });
  await idle();
  assert.doesNotMatch(page.list.innerHTML, /data-found-thread="late"/);
  waiting.get("cache morse")({ chats: [], total: 0, is_complete: true });
  await idle();
  assert.match(page.list.innerHTML, /No chat matches “cache morse”/);
});

test("what was found is of the open tab only, has tidy names, and is looked for again when chats change", async () => {
  let titles = { x: '<pasted_content id="1">', y: "Old name" };
  const page = openSearchPage(
    (query) => {
      const ids = query.get("origin") === "remote" ? [] : Object.keys(titles);
      const chats = ids.map((id) => foundChat(id, { thread: { ...local(id, "10"), title: titles[id] } }));
      return { chats, total: chats.length, is_complete: true };
    },
    (_, path) => path.startsWith("/api/v1/threads") && { threads: [local("t", "10")], total: 1 }
  );
  await page.search("cache");
  assert.match(page.list.innerHTML, /Pasted content/);
  assert.match(page.list.innerHTML, /Old name/);
  titles = { y: "New name" };
  await page.run("loadFoldersAndThreads()");
  await idle();
  assert.doesNotMatch(page.list.innerHTML, /data-found-thread="x"|Old name/);
  assert.match(page.list.innerHTML, /New name/);
  page.run('remoteList.tools = []; setHistoryTab("remote")');
  assert.doesNotMatch(page.list.innerHTML, /data-found-thread/, "that was found in Local");
  assert.match(page.run("remoteListHtml([])"), /Searching…/);
});

test("the focus stays in the list when the chat it was on is not in the next answer", async () => {
  let ids = ["x", "y"];
  const page = openSearchPage(() => ({ chats: ids.map((id) => foundChat(id)), total: ids.length, is_complete: true }));
  await page.search("cache");
  page.list.querySelectorAll("[data-found-thread]")[1].focus();
  ids = ["z"];
  await page.search("cache morse");
  assert.equal(page.document.activeElement.dataset.foundThread, "z");
});

test("a search of the messages that fails says so and leaves the names", async () => {
  const page = openSearchPage(() => [500, { error: "no" }]);
  await page.search("kitchen");
  assert.deepEqual(openedRows(page), ["t"]);
  assert.match(page.list.innerHTML, /The messages could not be searched/);
});

test("all words have to be there, but not side by side", () => {
  const page = openSearchPage(() => ({ chats: [], total: 0, is_complete: true }));
  const shows = (text) => (page.type(text), openedRows(page).length === 1);
  assert.equal(shows("lights kit"), true);
  assert.equal(shows("lights demo claude"), true, "its project and its tool count too");
  assert.equal(shows("lights garden"), false);
});

test("a click opens the chat at the message, with the words in its own search", async () => {
  const messages = [
    { message_id: "m0", role: "user", content: "Where is the cache?" },
    { message_id: "m-x", role: "assistant", content: "The cache of the prompt" },
    { message_id: "m2", role: "assistant", content: "Nothing" },
  ];
  const page = openSearchPage(
    () => ({ chats: [foundChat("x")], total: 1, is_complete: true }),
    (_, path) => path === "/api/v1/threads/x" && { ...chat("x", "IDLE"), messages }
  );
  page.run("globalThis.gone = []; messageElement = (i) => (gone.push(i), document.createElement('div')); markFound = () => []");
  await page.search("prompt cache");
  await page.click("[data-found-thread]");
  assert.equal(page.run("state.activeThreadId"), "x");
  assert.deepEqual([...page.run("gone")], [1]);
  assert.equal(page.element("chat-find").hidden, false);
  assert.equal(page.element("chat-find-input").value, "prompt cache");
  assert.equal(page.element("chat-find-count").textContent, "1 of 1");
  // The words are not in there as the page reads it: the message is shown all the same.
  page.run('showInChat("m2", "prompt cache")');
  assert.equal(page.element("chat-find-count").textContent, "2 of 2");
  page.run('showInChat("gone", "x")');
  assert.equal(page.element("chat-find-input").value, "prompt cache");
});

test("the message from the search stays the one that is shown when others have the words side by side", () => {
  const texts = ["The cache of the prompt", "nothing", "The prompt cache"];
  const { run, element } = openLongChat(3, (i) => texts[i]);
  run("markFound = () => []; messageElement = () => document.createElement('div')");
  const count = () => element("chat-find-count").textContent;
  run('showInChat(state.messages[0].message_id, "prompt cache")');
  assert.deepEqual([...run("wantedParts")], ["prompt", "cache"], "so that they are marked in there");
  assert.equal(count(), "1 of 2");
  const add = (text) => run(`state.messages = [...state.messages, { message_id: "new", role: "assistant", content: ${JSON.stringify(text)} }]; lookAgain()`);
  add("A prompt cache again");
  assert.equal(count(), "1 of 3");
  run('showInChat(state.messages[1].message_id, "nowhere")');
  add("More");
  assert.equal(count(), "1 of 1", "its text has the word where the page does not show it");
});

test("find in the chat knows accents, and words that stand apart when no message has them together", async () => {
  const texts = ["the prompt cache", "a cache for each prompt", "GÖRÜNÜM değişti", "prompt only"];
  const { run, element } = openLongChat(4, (i) => texts[i]);
  run("markFound = () => []; messageElement = () => document.createElement('div')");
  const input = element("chat-find-input");
  const look = async (text) => {
    input.value = text;
    await input.fire("input");
    return element("chat-find-count").textContent;
  };
  assert.equal(await look("prompt cache"), "1 of 1", "together it is only there once");
  assert.equal(await look("cache prompt"), "2 of 2");
  assert.deepEqual([...run("wantedParts")], ["cache", "prompt"]);
  assert.equal(await look("gorunum degisti"), "1 of 1");
  assert.equal(await look("cache nowhere"), "Not found");
  assert.equal(run('foldCase("İıŞÉ ﬁ e\\u0301").length'), "İıŞÉ ﬁ e\u0301".length);
});

/* ---------- The start ---------- */
test("the chat of the last time is asked for together with the lists, and only once", async () => {
  const { waits, release } = held();
  const page = openAtStart(async (_, path) => {
    if (path === "/api/v1/folders") await waits;
    if (path === "/api/v1/threads/old") return chat("old", "IDLE");
  });
  page.run("askForLastChat(); loadFoldersAndThreads(true)");
  await page.pass(10);
  assert.equal(page.asked("/api/v1/threads/old").length, 1);
  assert.equal(page.open(), null);
  release();
  await page.pass(10);
  assert.equal(page.open(), "old");
  assert.equal(page.asked("/api/v1/threads/old").length, 1);
  await page.run('openThread("old")');
  assert.equal(page.asked("/api/v1/threads/old").length, 2, "later it is asked for anew");
});

test("an early answer is not used after something happened in a chat, for another chat, or when it is old", async () => {
  for (const what of ["chatEventsHeard += 1", "earlyChat.at -= 5000", "earlyChat.id = 'other'"]) {
    const page = openAtStart((_, path) => path === "/api/v1/threads/old" && chat("old", "IDLE"));
    page.run(`askForLastChat(); ${what}; loadFoldersAndThreads(true)`);
    await page.pass(10);
    assert.equal(page.open(), "old", what);
    assert.equal(page.asked("/api/v1/threads/old").length, 2, what);
  }
});

/* ---------- Files behind an @ ---------- */
const FILES = ["src/app.js", "src/", "docs/my notes.md"].map((path, i) => ({ path, ...(i || { is_changed: true }) }));

/** A message box with a caret. `type` writes at its end; `key` presses a key and says whether it was sent on. */
function openFilePage(answer = () => ({ files: FILES, total: 3 })) {
  const page = openComposer(
    (_, path) => path.startsWith("/api/v1/files?") && answer(new URLSearchParams(path.split("?")[1])),
    { clock: true }
  );
  const { box } = page;
  page.menu = withContents(page.element("file-menu"), page.document);
  Object.defineProperty(page.menu, "children", { get: () => page.menu.querySelectorAll("[data-file]") });
  page.menu.hidden = true;
  box.setSelectionRange = (start, end) => Object.assign(box, { selectionStart: start, selectionEnd: end });
  box.setRangeText = (text, start, end) => {
    box.value = box.value.slice(0, start) + text + box.value.slice(end);
    box.setSelectionRange(start + text.length, start + text.length);
  };
  page.run("globalThis.sent = 0; sendPrompt = () => (sent += 1)");
  page.type = async (text, caret = text.length, more = {}) => {
    page.document.activeElement = box;
    box.value = text;
    box.setSelectionRange(caret, caret);
    await box.fire("input", box, { isTrusted: true, inputType: "insertText", ...more });
    await page.pass(1);
  };
  /** Letter by letter, in front of what is there already. */
  page.write = async (text, behind = "", before = "") => {
    for (let i = 1; i <= text.length; i++) await page.type(before + text.slice(0, i) + behind, before.length + i);
  };
  page.key = async (key, more) => {
    await box.fire("keydown", box, { key, ...more });
    await page.pass(1);
  };
  page.active = () => page.menu.querySelector(".is-active")?.title ?? page.menu.querySelector(".is-active")?.getAttribute("title");
  page.sends = () => page.run("sent");
  return page;
}

test("an @ at the beginning of a word asks for files, one within a word does not", () => {
  const page = openFilePage();
  const at = (text, caret = text.length) => {
    page.box.value = text;
    page.box.setSelectionRange(caret, caret);
    const found = page.run('mentionAt(document.getElementById("composer-input"))');
    return found && [found.start, found.query];
  };
  assert.deepEqual(at("@"), [0, ""]);
  assert.deepEqual(at("look at @src/ap"), [8, "src/ap"]);
  assert.deepEqual(at("(@a"), [1, "a"]);
  assert.deepEqual(at('see @"my no'), [4, "my no"]);
  assert.deepEqual(at("@one @two", 4), [0, "one"]);
  for (const text of ["", "a", "me@example", "@a b", '@"a" ', "@a@b"]) assert.equal(at(text), null, text);
  page.box.setSelectionRange(0, 1);
  assert.equal(page.run('mentionAt(document.getElementById("composer-input"))'), null, "some text is selected");
});

test("the keys choose a file, and only then Enter sends", async () => {
  const page = openFilePage();
  await page.type("look at @ap");
  assert.ok(page.asked("/api/v1/files?thread=a&q=ap").length);
  assert.equal(page.menu.hidden, false);
  assert.match(page.menu.innerHTML, /file-name">app\.js<[^]*?<bdi>src\/<[^]*?Changed/);
  assert.equal(page.active(), "src/app.js");
  await page.key("ArrowUp");
  assert.equal(page.active(), "docs/my notes.md", "round to the last one");
  await page.key("ArrowDown");
  await page.key("Enter");
  assert.equal(page.box.value, "look at @src/app.js ");
  assert.equal(page.menu.hidden, true);
  assert.equal(page.sends(), 0);
  await page.key("Enter");
  assert.equal(page.sends(), 1);
});

test("a name with a space gets quotes, and what stands behind the caret belongs to the name", async () => {
  const page = openFilePage();
  await page.type("@my");
  await page.key("ArrowUp");
  await page.key("Enter");
  assert.equal(page.box.value, '@"docs/my notes.md" ');
  await page.type("open @apxx now", 8);
  await page.key("Enter");
  assert.equal(page.box.value, "open @src/app.js now");
  await page.type('see @"ap then', 8);
  await page.key("Enter");
  assert.equal(page.box.value, "see @src/app.js then", "only the quote that was opened goes");
});

test("a file that is taken in front of other text leaves that text alone, and the next Enter sends", async () => {
  const cases = [
    ["look at ", "@ap", ", and tell me", "look at @src/app.js, and tell me"],
    ["(see ", "@ap", ")", "(see @src/app.js)"],
    ["fix ", "@ap", "login bug", "fix @src/app.js login bug"],
    ["看 ", "@ap", "这个文件", "看 @src/app.js 这个文件"],
    ["look at ", "@ap", " and explain", "look at @src/app.js and explain"],
    ["", '@"ap', " now", "@src/app.js now"],
  ];
  for (const [before, name, behind, expected] of cases) {
    const page = openFilePage();
    await page.write(name, behind, before);
    await page.key("Enter");
    assert.equal(page.box.value, expected);
    assert.equal(page.menu.hidden, true, expected);
    await page.key("Enter");
    assert.equal(page.sends(), 1, expected);
  }
  // Somebody goes back into a name at the end of a sentence.
  const page = openFilePage();
  await page.type("open @apxx.", 8);
  await page.key("Enter");
  assert.equal(page.box.value, "open @src/app.js.");
});

test("the text behind the caret stays when the list closed and opens again", async () => {
  const leaves = {
    "another window": async (page) => page.box.fire("blur"),
    "some text selected": async (page) => {
      page.box.setSelectionRange(4, 7);
      await page.document.fire("selectionchange");
    },
    "a clause that is marked while it is typed": async (page) => {
      page.box.setSelectionRange(4, 7);
      await page.box.fire("input", page.box, { isTrusted: true, inputType: "insertCompositionText", isComposing: true });
    },
  };
  for (const [what, leave] of Object.entries(leaves)) {
    const page = openFilePage();
    await page.write("@ap", "login bug", "fix ");
    await leave(page);
    assert.equal(page.menu.hidden, true, what);
    await page.type("fix @applogin bug", 8);
    await page.key("Enter");
    assert.equal(page.box.value, "fix @src/app.js login bug", what);
  }
  // Text that was written after the name is not a part of it later.
  const page = openFilePage();
  await page.write("@ap", "", "fix ");
  await page.box.fire("blur");
  await page.type("fix @ap and more");
  await page.type("fix @app and more", 8);
  await page.key("Enter");
  assert.equal(page.box.value, "fix @src/app.js and more");
});

test("somebody who goes back into a name with quotes gets another in its place", async () => {
  const page = openFilePage();
  const cases = [
    ['see @"docs/m notes.md" please', 12, "see @src/app.js please"],
    ['see @"docs/m notes.md"', 12, "see @src/app.js "],
    ['see @"ap then "quoted" text', 8, 'see @src/app.js then "quoted" text'],
  ];
  for (const [text, caret, expected] of cases) {
    await page.type(text, caret);
    await page.key("Enter");
    assert.equal(page.box.value, expected);
  }
});

test("the list stays closed for a file that was taken, and for a name that was closed, also after a blank", async () => {
  const page = openFilePage();
  await page.type("see @ap");
  await page.key("Enter");
  await page.type("see @src/app.js");
  assert.equal(page.menu.hidden, true, "the blank was deleted");
  await page.key("Enter");
  assert.equal(page.sends(), 1);
  await page.type("see @src/ap");
  assert.equal(page.menu.hidden, false, "it is to be another file");

  await page.key("Escape");
  await page.type("see @src/ap ");
  await page.type("see @src/ap");
  assert.equal(page.menu.hidden, true);
  await page.type("see @");
  assert.equal(page.menu.hidden, false, "somebody begins anew");
});

test("what Mirk writes into the box, and what is pasted, opens no list", async () => {
  const waiting = [];
  const page = openFilePage(() => new Promise((done) => waiting.push(done)));
  // The message goes before the first answer is there.
  await page.type("thanks @ap");
  page.run("fillComposer()");
  waiting.shift()({ files: FILES, total: 3 });
  await page.pass(1);
  assert.equal(page.menu.hidden, true);
  await page.type("fix @README.md", undefined, { isTrusted: false });
  await page.type("mail from @ann", undefined, { inputType: "insertFromPaste" });
  assert.equal(waiting.length, 0);
  // Pasting a part of the name goes on with it.
  await page.type("see @");
  await page.type("see @app", undefined, { inputType: "insertFromPaste" });
  assert.equal(waiting.length, 2);
});

test("the list goes when the caret leaves the name, and nothing is written somewhere else", async () => {
  const waiting = [];
  const page = openFilePage(() => new Promise((done) => waiting.push(done)));
  const { box } = page;
  await page.type("line one\nsee @ap");
  box.setSelectionRange(3, 3);
  waiting.shift()({ files: FILES, total: 3 });
  await page.pass(1);
  assert.equal(page.menu.hidden, true, "it left before the answer came");

  await page.type("see @ap");
  waiting.shift()({ files: FILES, total: 3 });
  await page.pass(1);
  assert.equal(page.menu.hidden, false);
  box.setSelectionRange(0, 7);
  await page.document.fire("selectionchange");
  assert.equal(page.menu.hidden, true, "all is selected");
  await page.key("Enter");
  assert.deepEqual([box.value, page.sends()], ["see @ap", 1]);
});

test("after Escape and sending, an @ at the same place opens the list again", async () => {
  const page = openFilePage();
  await page.type("@ap");
  await page.key("Escape");
  page.run("fillComposer()");
  await page.type("@");
  assert.equal(page.menu.hidden, false);
});

test("an old list is there at once, and the new one takes its place", async () => {
  let release;
  const page = openFilePage((query) =>
    query.get("wait")
      ? new Promise((done) => (release = () => done({ files: [{ path: "src/apart.js", is_changed: true }, ...FILES], total: 4 })))
      : { files: FILES, total: 3, is_old: true }
  );
  await page.type("@ap");
  assert.equal(page.active(), "src/app.js");
  await page.key("ArrowDown");
  release();
  await page.pass(1);
  assert.match(page.menu.innerHTML, /apart\.js/);
  assert.equal(page.active(), "src/", "the one that was chosen stays so");
  // The answer for a name that is over changes nothing.
  await page.type("@app");
  await page.key("Escape");
  release();
  await page.pass(1);
  assert.equal(page.menu.hidden, true);
});

test("Tab goes into a folder, Enter takes it", async () => {
  const page = openFilePage((query) => ({ files: query.get("q") === "src/" ? [FILES[0]] : [FILES[1]], total: 1 }));
  await page.type("@sr");
  await page.key("Tab");
  assert.equal(page.box.value, "@src/");
  assert.equal(page.active(), "src/app.js");
  await page.type("@sr");
  await page.key("Enter");
  assert.equal(page.box.value, "@src/ ");
  assert.equal(page.menu.hidden, true);
});

test("Escape closes the list for this name, and the next @ opens it again", async () => {
  const page = openFilePage();
  await page.type("@a");
  await page.key("Escape");
  assert.equal(page.menu.hidden, true);
  await page.type("@ap");
  assert.equal(page.menu.hidden, true);
  await page.key("Enter");
  assert.equal(page.sends(), 1);
  await page.type("@ap and @a");
  assert.equal(page.menu.hidden, false);
  await page.box.fire("blur");
  assert.equal(page.menu.hidden, true);
});

test("Enter before the answer takes the file of the whole word, not of the word so far", async () => {
  const waiting = new Map();
  const page = openFilePage((query) => new Promise((done) => waiting.set(query.get("q"), done)));
  await page.type("@a");
  waiting.get("a")({ files: [{ path: "a-wrong.txt" }], total: 1 });
  await page.pass(1);
  await page.type("@app");
  await page.key("Enter");
  assert.equal(page.box.value, "@app");
  assert.equal(page.sends(), 0);
  waiting.get("app")({ files: FILES, total: 3 });
  await page.pass(1);
  assert.equal(page.box.value, "@src/app.js ");
});

test("Enter before the answer sends when it was no file, and is over when typing goes on", async () => {
  const waiting = new Map();
  const page = openFilePage((query) => new Promise((done) => waiting.set(query.get("q"), done)));
  const answer = async (q, files) => {
    waiting.get(q)({ files, total: files.length });
    await page.pass(1);
  };
  await page.type("thanks @joh");
  await answer("joh", FILES);
  await page.type("thanks @john");
  await page.key("Enter");
  assert.equal(page.sends(), 0);
  await answer("john", []);
  assert.deepEqual([page.box.value, page.sends()], ["thanks @john", 1]);

  await page.type("@a");
  await answer("a", FILES);
  await page.type("@ap");
  await page.key("Enter");
  await page.type("@app");
  await answer("app", FILES);
  assert.equal(page.box.value, "@app", "nothing is taken in the middle of a word");
});

test("a name that no file has is sent as it is, and a computer that does not answer is named", async () => {
  const page = openFilePage((query) => (query.get("q") === "far" ? [502, { error: "devbox did not answer in time." }] : { files: [], total: 0 }));
  await page.type("@types/node");
  assert.equal(page.menu.hidden, true);
  await page.key("Enter");
  assert.equal(page.sends(), 1);
  await page.type("@far");
  assert.match(page.menu.innerHTML, /devbox did not answer in time/);
  await page.key("Enter");
  assert.equal(page.sends(), 2, "a note cannot be chosen");
});

test("before there is a chat the files are those of the project, and a cloud chat has none", async () => {
  const page = openFilePage();
  page.run('state.activeThreadId = null; state.activeThread = null; state.activeFolder = "demo"');
  await page.type("@");
  assert.ok(page.asked("/api/v1/files?folder=demo&q=").length);
  const before = page.requests.length;
  page.run('state.activeThreadId = "c"; state.activeThread = { thread_id: "c", source_agent: "codex_cloud", origin: "cloud" }');
  await page.type("@a");
  assert.equal(page.requests.slice(before).filter(({ path }) => path.startsWith("/api/v1/files")).length, 0);
  assert.equal(page.menu.hidden, true);
});

/** A page whose lists of steps are not drawn: the stand-in has no layout. */
function openSteps(answer = () => undefined) {
  const page = openPage(answer);
  page.run(`drawWork = () => {}; placeOpenWork = () => {}; elementsFromHtml = () => [document.createElement("div")]; state.activeThreadId = "a"; state.activeSessionId = "s-a"`);
  return page;
}
const step = (seq, more) => ({ seq, parent: null, who: "Opus", kind: "read", title: `f${seq}`, path: null, state: "done", exit_code: null, ms: 5, ...more });
const lineOf = (page, work) => page.run(`workLineHtml(${JSON.stringify(work)})`);
const wordsOf = (html) => html.replace(/<[^>]*>/g, "|").replace(/\|+/g, "|");

test("an answer says what was done for it, and nothing that Mirk does not know", () => {
  const page = openSteps();
  const words = (work) => wordsOf(lineOf(page, { task: "t", ...work }));
  assert.equal(words({ steps: 1204, commands: 3, failed: 1 }), "|1,204 steps, 3 commands, |1 failed|");
  assert.equal(words({ steps: 1, commands: 1, failed: 0 }), "|1 step, 1 command|");
  assert.equal(words({ steps: 2, commands: 0, failed: 0, unseen: true, files: 1, sight: "partly" }), "|At least 2 steps|At least 1 file changed|");
  assert.equal(words({ steps: 0, unseen: true }), "|This tool does not report its steps.|");
  assert.equal(words({ steps: 0, files: 4, sight: "unsure" }), "|Changed files|");
  assert.equal(words({ steps: 0, files: 0, sight: "none" }), "");
  assert.equal(page.run("workLineHtml(undefined) + workLineHtml(null)"), "");
  assert.ok(!lineOf(page, { task: '"><img src=x>', steps: 1 }).includes("<img"));
});

test("the steps of a helper stand below its name, and whose step it was is said only for more than one", () => {
  const page = openSteps();
  const rows = (steps, more = {}) => {
    page.run(`list = ${JSON.stringify({ task: "t", total: steps.length, isLive: false, ...more, steps })};
      list.steps = new Map(list.steps.map((one) => [one.seq, one])); list.opened = new Map()`);
    return page.run("workRows(list)").map(([key, html]) => `${key}:${/--depth:(\d)/.exec(html)?.[1] ?? ""}`).join(" ");
  };
  const two = [step(1, { kind: "helper" }), step(2, { kind: "helper" }), step(3, { parent: 2 }), step(4, { parent: 1 }), step(5, { parent: 3 }), step(6, { parent: 77 })];
  assert.equal(rows(two), "1:0 4:1 2:0 3:1 5:2 6:0");
  assert.equal(rows([step(1), step(2, { who: "Correction · Opus" })]), "who-1: 1:0 who-2: 2:0");
  // A tool that tells nothing is named once, however often it was started.
  assert.equal(rows([step(1), step(2, { kind: "unseen" }), step(3, { kind: "unseen" })]), "1:0 2:");
  const many = Array.from({ length: 2000 }, (_, i) => step(i + 1));
  assert.match(rows(many, { total: 3204 }), / 2000:0 left:$/);
  assert.match(page.run("workRows(list).at(-1)[1]"), /1,204 more steps are not listed\./);
  // News that are still on their way are none that are left out.
  assert.equal(rows([step(1)], { total: 9 }), "1:0");
});

test("a row says how its step ended, and an opened one why there is no output", () => {
  // A picture, or a helper of Codex, leaves no text. That is not the same as nothing.
  const page = openSteps();
  const row = (more, detail) => wordsOf(page.run(`stepHtml(${JSON.stringify(step(1, more))}, 0, ${JSON.stringify(detail)}, "t")`));
  assert.equal(row({ kind: "command", title: "ls <b>", state: "failed", exit_code: 1, ms: 3200 }), "|Run|ls &lt;b&gt;|failed · exit 1 · 3.2 s|");
  assert.match(row({ kind: "command" }), /exit code not known/);
  assert.match(row({ kind: "command", exit_code: 0 }, { title: "x", output: null }), /It printed nothing\./);
  assert.match(row({}, { title: "x", output: null }), /Mirk does not keep what was read\./);
  for (const kind of ["tool", "helper"]) assert.match(row({ kind }, { title: "x", output: null }), /Mirk has no text of what it returned\./);
  assert.match(row({ kind: "command", state: "refused" }, { title: "x", output: null }), /It was not allowed, so it did not run\./);
  assert.match(page.run(`stepHtml(${JSON.stringify(step(1, { kind: "edit", path: "a&b.rs" }))}, 0, { title: "x" }, "t")`), /data-changes-path="a&amp;b\.rs">Show the changes/);
  assert.ok(!row({ kind: "edit", path: "a.rs" }, { title: "x" }).includes("undefined"));
});

test("a running list of steps stands still under a pressed mouse, and goes on following after it", () => {
  const page = openPage();
  /** Every drawing makes the list 100 pixels higher. */
  const draw = (isHeld) => {
    page.run(`chatEnd.isHeld = ${isHeld}; drawWork(list)`);
    return page.run("list.el.scrollTop");
  };
  page.run(`list = { task: "t", isLive: true, say: "", steps: new Map(), total: 0, opened: new Map(), rows: new Map(),
    el: { scrollHeight: 500, scrollTop: 400, clientHeight: 100, get firstElementChild() { this.scrollHeight += 100; return null; } } };
    openWork.set("t", list)`);
  assert.equal(draw(false), 600);
  page.run("list.el.scrollTop = 500");
  assert.deepEqual([draw(true), draw(true), draw(false)], [500, 500, 900]);
  draw(true);
  page.run("list.el.scrollTop = 300");
  assert.deepEqual([draw(true), draw(false)], [300, 300], "the scroll bar was moved with that mouse");
  page.run("list.el.scrollTop = 100");
  assert.equal(draw(false), 100, "whoever scrolled up stays there");
});

test("news that come before the list are newer than the list, and older numbers do not come back", async () => {
  let give;
  const page = openSteps((_, path) => (path.includes("/steps?task=t") ? new Promise((done) => (give = done)) : undefined));
  const work = (steps, failed = 0) => ({ task: "t", steps, commands: 0, failed });
  const told = JSON.stringify({ task_id: "t", steps: [step(1), step(2, { state: "running" })], work: work(2) });
  page.run(`noteSteps(${told}); toggleWork("t"); noteSteps(${told})`);
  await settled();
  give({ count: 1, steps: [step(1, { state: "running" })] });
  await settled();
  assert.equal(page.run(`[...openWork.get("t").steps.values()].map((one) => one.state).join()`), "done,running");
  assert.equal(page.run(`openWork.get("t").isLive`), true);
  assert.equal(page.run(`noteLiveWork(${JSON.stringify(work(1))}); state.liveWork.steps`), 2);
  assert.equal(page.run(`noteLiveWork(${JSON.stringify({ ...work(1), task: "next" })}); state.liveWork.task`), "next");
  page.run(`toggleWork("t")`);
  assert.equal(page.run("openWork.size"), 0);
});


/* ---------- Changes and comments ---------- */
const changed = (more = {}) => ({ task: "t2", steps: 3, commands: 1, failed: 0, files: 2, sight: "all", ...more });
const answered = (...works) => ({
  ...chat("a", "IDLE"),
  messages: works.map((work, i) => ({ message_id: `m-${i}`, role: "assistant", content: "Done.", created_at: "2026-12-31T10:00:00Z", ...(work && { work }) })),
});
const CODE = [
  { kind: "gap", skipped: 9 },
  { kind: "same", old: 10, new: 10, text: "fn sum() {" },
  { kind: "del", old: 11, text: "  `old`" },
  { kind: "add", new: 11, text: "  `new`" },
  { kind: "add", new: 12, text: "  two" },
  { kind: "cut", skipped: 1 },
  { kind: "add", new: 40, text: "far" },
];
/** A page with a chat whose last answer changed two files. `more` answers other requests. */
async function openChangesPage(more = () => null, options = {}) {
  const page = openPage((method, path, body) => {
    const other = more(method, path, body);
    if (other) return other;
    if (path.includes("/changes/file")) return { notes: [], parts: [{ at: "2026-12-31T10:00:00Z", notes: [], lines: CODE }] };
    if (path.includes("/changes")) return { count: 2, sight: "all", notes: [], files: [{ path: "a.rs", kind: "changed", additions: 3, deletions: 1 }, { path: "b.png", kind: "new", additions: null, deletions: null }] };
  }, options);
  // The fake page has no layout and finds no rows; what is drawn is looked at in the HTML.
  if (!options.keepsLines) page.run("drawChange = () => {}");
  page.run("placeComments = () => {}; pointAt = () => {};");
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed({ task: "t1", files: 1 }), changed()))}); showDrawerTab("changes")`);
  await settle();
  return page;
}
const settle = () => new Promise((done) => setImmediate(() => setImmediate(done)));
const comment = (page, from, to, text) =>
  page.run(`(() => {
    changes.open = { path: "a.rs", rows: changeRows([{ lines: ${JSON.stringify(CODE)} }]), sides: {} };
    changes.at = { from: ${from}, to: ${to} };
    const items = [...commentsOf("a").items, { key: "k" + commentsOf("a").items.length, path: "a.rs", ...linesAt(changes.at), text: ${JSON.stringify(text)} }];
    keepComments("a", { items });
  })()`);

test("the tab Changes names how many files the last answer changed, and asks nothing before it is seen", async () => {
  const page = openPage();
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed(), null))})`);
  assert.equal(page.element("drawer-tab-changes").textContent, "Changes 2");
  assert.equal(page.requests.filter(({ path }) => path.includes("/changes")).length, 0);
  const label = (sight) => {
    page.run(`applyThreadPayload(${JSON.stringify(answered(changed({ sight })))})`);
    return page.element("drawer-tab-changes").textContent;
  };
  assert.deepEqual([label("partly"), label("unsure")], ["Changes 2+", "Changes"], "never a number that may be wrong");
});

test("a click in the chat opens the named file, or the only one, or else the list", async () => {
  const page = await openChangesPage((_, path) => path.endsWith("/changes?task=t1") && { count: 1, notes: [], files: [{ path: "a.rs", kind: "changed", additions: 1, deletions: 1 }] });
  const opened = async (...where) => {
    page.run(`openChanges(${where.map((one) => JSON.stringify(one)).join(", ")})`);
    await settle();
    return page.run("changes.open?.path");
  };
  assert.equal(await opened("t2", "b.png"), "b.png");
  assert.equal(await opened("t2"), undefined);
  assert.equal(await opened("t1"), "a.rs");
  assert.equal(await opened("t1", ".env"), undefined, "never another file than the one of the click");
  assert.match(page.element("chg-list").innerHTML, /\.env is not in this list\./);
});

test("a click at an answer without changes asks for that answer and not for another one", async () => {
  const says = "Mirk could not see what this answer changed.";
  const page = await openChangesPage((_, path) => path.endsWith("/changes?task=t3") && { count: 0, sight: "none", notes: [says], files: [] });
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed(), changed({ task: "t3", files: 0, sight: "none" })))})`);
  page.run('openChanges("t3", "a.rs")');
  await settle();
  assert.equal(page.run("changes.open"), null);
  assert.ok(page.element("chg-list").innerHTML.includes(says));
  assert.equal(page.element("chg-when").innerHTML, "");
  assert.equal(page.element("drawer-tab-changes").textContent, "Changes");
});

test("the list goes on with the next answer, also after a click at the last one, and stays at an earlier one", async () => {
  const page = await openChangesPage();
  const after = async (task) => {
    page.run(`applyThreadPayload(${JSON.stringify(answered(changed({ task: "t1" }), changed()))})`);
    page.run(`openChanges("${task}")`);
    await settle();
    page.run(`applyThreadPayload(${JSON.stringify(answered(changed({ task: "t1" }), changed(), changed({ task: "t3" })))})`);
    await settle();
    return page.run("changes.of");
  };
  assert.equal(await after("t2"), "t3");
  assert.equal(await after("t1"), "t1");
});

test("the list of changes shows files, numbers only where they are known, and what the service says", async () => {
  const page = await openChangesPage((_, path) => path.endsWith("/changes?task=t2") && {
    count: 2, notes: ["There may be more <b>."], files: [{ path: "src/a.rs", kind: "changed", additions: 1200, deletions: 0 }, { path: "b.png", from: "c.png", kind: "moved", additions: null, deletions: null }],
  });
  const html = page.element("chg-list").innerHTML;
  assert.match(html, /2 files[^]*There may be more &lt;b&gt;\.[^]*a\.rs[^]*\+1,200[^]*b\.png[^]*moved[^]*from c\.png/);
  assert.doesNotMatch(html, /−0|\+0|null|NaN/);
  assert.doesNotMatch(html.slice(0, html.indexOf("data-change")), /\+1,200/, "a sum without one of its numbers would be wrong");
});

test("a failed request for the changes says so and offers to try again", async () => {
  const page = await openChangesPage((_, path) => path.includes("/changes") && [500, { error: "The disk is full" }]);
  assert.match(page.element("chg-list").innerHTML, /The disk is full[^]*data-changes-again/);
});

test("the file of the click opens when the second try works", async () => {
  let isBroken = true;
  const page = await openChangesPage((_, path) => isBroken && path.includes("/changes?") && [500, { error: "The disk is full" }]);
  page.run('openChanges("t2", "a.rs")');
  await settle();
  isBroken = false;
  page.run("loadChanges()");
  await settle();
  assert.equal(page.run("changes.open.path"), "a.rs");
});

test("only a chat whose answers Mirk watches says that changes come at the end", async () => {
  const page = await openChangesPage();
  const says = () => /when the running answer ends/.test(page.element("chg-list").innerHTML);
  page.run("isSessionWorking = () => true; paintChanges()");
  assert.equal(says(), true);
  page.run("isRemoteChat = () => true; paintChanges()");
  assert.equal(says(), false);
});

test("the open file of the whole chat is loaded again, and until then the old lines stay", async () => {
  let lines = CODE;
  let answer = null;
  let files = [{ path: "a.rs", kind: "changed", additions: 3, deletions: 1 }];
  const page = await openChangesPage((_, path) => {
    if (path.includes("/changes/file")) {
      const news = { notes: [], parts: [{ at: "2026-12-31T10:00:00Z", notes: [], lines }] };
      return answer === null ? news : new Promise((done) => (answer = () => done(news)));
    }
    return path.endsWith("/changes?") && { count: files.length, sight: "all", notes: [], files };
  });
  let works = 2;
  const next = async () => {
    works += 1;
    page.run(`applyThreadPayload(${JSON.stringify(answered(...Array.from({ length: works }, (_, i) => changed({ task: `t${i}` }))))})`);
    await settle();
  };
  page.run('drawn = 0; drawChange = () => void drawn++; Object.assign(changes, { isWhole: true }); loadChanges()');
  await settle();
  await page.run('openChange("a.rs")');
  const before = page.run("drawn");
  await next();
  assert.equal(page.run("drawn"), before, "the same lines are not drawn again");
  [lines, answer] = [CODE.slice(0, 3), false];
  await next();
  assert.equal(page.run("changes.open.rows.length"), CODE.length);
  answer();
  await settle();
  assert.equal(page.run("changes.open.rows.length"), 3);
  [files, answer] = [[], null];
  await next();
  assert.equal(page.run("changes.open.rows.length"), 0);
  assert.equal(page.element("chg-say").textContent, "This file has no changes here.");
});

test("a comment at a line that two answers show stands where it was written", async () => {
  const page = await openChangesPage();
  const lines = JSON.stringify([{ kind: "same", old: 10, new: 10, text: "fn sum() {" }]);
  const placed = (at) => page.run(`changes.open = { path: "a.rs", rows: changeRows([{ lines: ${lines} }, { lines: ${lines} }]), sides: {} };
    placeOf(linesAt({ from: ${at}, to: ${at} })).from`);
  assert.deepEqual([placed(1), placed(3)], [1, 3]);
  // One that was written down by an older version has no row.
  assert.equal(page.run('placeOf({ side: "new", from: 10, to: 10, quote: ["fn sum() {"] }).from'), 1);
});

test("another file begins without marked lines, and a leftover field writes nothing", async () => {
  const page = await openChangesPage(() => null, { keepsLines: true });
  page.run("changes.at = { from: 5, to: 8 }; changes.open = { path: 'b.png', rows: [] }; drawChange()");
  assert.equal(page.run("changes.at.from - changes.at.to"), 0);
  page.run('keepComments("a", { note: "General" })');
  const leftover = page.element("leftover");
  Object.assign(leftover, { value: "typed", matches: () => true, closest: (what) => (what === ".chg-field" ? leftover : null) });
  await page.element("drawer-pane-changes").fire("input", leftover);
  assert.equal(page.run('commentsOf("a").note'), "General");
});

test("comments that went while the tab was hidden are gone when it is shown again", async () => {
  const page = await openChangesPage();
  await page.run('openChange("a.rs")');
  page.run('placed = 0; placeComments = () => void placed++; showDrawerTab("tasks"); placed = 0; changes.isOld = true; showDrawerTab("changes")');
  assert.ok(page.run("placed") > 0);
});

test("the answer to a request for another chat is dropped", async () => {
  let answer;
  const page = await openChangesPage((_, path) => path.includes("/a/changes") && new Promise((done) => (answer = done)));
  page.run(`applyThreadPayload(${JSON.stringify(chat("b", "IDLE"))})`);
  answer({ count: 1, notes: [], files: [{ path: "of-a.rs", kind: "new", additions: 1, deletions: 0 }] });
  await settle();
  assert.doesNotMatch(page.element("chg-list").innerHTML, /of-a/);
});

test("whoever reads a file stays with its answer when a newer one comes", async () => {
  const page = await openChangesPage();
  await page.run('openChange("a.rs")');
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed(), changed({ task: "t3" })))})`);
  await settle();
  assert.equal(page.run("changes.open.path"), "a.rs");
  assert.equal(page.run("changes.of"), "t2");
  assert.match(page.element("chg-when").innerHTML, /This is an earlier answer[^]*data-changes-latest/);
});

test("an answer without changes after it is named, and so is one that Mirk knows nothing of", async () => {
  const page = await openChangesPage();
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed(), changed({ task: "t3", files: 0 })))})`);
  assert.match(page.element("chg-when").innerHTML, /Git shows no changes of the newest answer\./);
  page.run(`applyThreadPayload(${JSON.stringify(answered(changed(), changed({ task: "t4", files: 0, sight: "none" })))})`);
  assert.match(page.element("chg-when").innerHTML, /Mirk does not know what the newest answer changed\./);
  const asked = answered(changed(), null);
  asked.messages[1].message_id = "gate-t5";
  page.run(`applyThreadPayload(${JSON.stringify(asked)})`);
  assert.equal(page.element("chg-when").innerHTML, "", "a question for an approval is no answer");
});

test("an open file makes the drawer wide, and a hidden one does not", async () => {
  const page = await openChangesPage();
  const isWide = () => page.element("ide-root").classList.contains("is-previewing");
  assert.equal(isWide(), false);
  await page.run('openChange("a.rs")');
  assert.equal(isWide(), true);
  page.run('showDrawerTab("tasks")');
  assert.equal(isWide(), false);
});

test("the lines of a file become rows with both numbers, and parts of two answers stay apart", () => {
  const page = openPage();
  const rows = page.run(`changeRows([{ lines: ${JSON.stringify(CODE)} }])`);
  assert.deepEqual(JSON.parse(JSON.stringify(rows.map(({ kind, text, old, new: now }) => [kind, old ?? 0, now ?? 0, text]))), [
    ["head", 0, 0, "9 unchanged lines"], ["same", 10, 10, "fn sum() {"], ["del", 11, 0, "  `old`"], ["add", 0, 11, "  `new`"],
    ["add", 0, 12, "  two"], ["head", 0, 0, "1 line left out"], ["add", 0, 40, "far"],
  ]);
  const two = page.run(`changeRows([{ at: null, lines: [] }, { at: null, notes: ["n"], lines: ${JSON.stringify(CODE)} }]).map(({ text }) => text)`);
  assert.deepEqual([...two].slice(0, 3).map((text) => text.replace(/, .*/, "")), ["Answer 1 of 2", "Answer 2 of 2", "n"]);
});

test("a row shows code as text, with its numbers beside it", () => {
  const page = openPage();
  assert.equal(page.run('rowHtml({ kind: "add", text: "<b>", new: 7 }, 3, 2)'), '<div class="chg-row is-add" data-row="3" data-no="    7 +">&lt;b&gt;</div>');
  assert.match(page.run('rowHtml({ kind: "del", text: "x" }, 3, 2)'), /data-no="      -"/, "the sign is there without a number too");
  assert.equal(page.run('widthOf("a\\tb")'), 5);
  assert.equal(page.run('widthOf("日本")'), 4);
});

test("the keys find the last line before a piece that was left out, and a range stays in one piece", async () => {
  const page = await openChangesPage();
  const at = (code, call) => page.run(`changes.open = { rows: changeRows([{ lines: ${JSON.stringify(code)} }]) }; ${call}`);
  assert.equal(at(CODE.slice(0, 6), "lineFrom(1, Infinity)"), 4);
  assert.equal(at(CODE, "lineFrom(4, 1)"), 6);
  assert.equal(at(CODE, "lineFrom(1, -Infinity)"), 1);
  assert.equal(at(CODE, "endOfRange(1, 6)"), 4);
  assert.equal(at(CODE, "endOfRange(6, 1)"), 6);
  const long = Array.from({ length: 1000 }, (_, i) => ({ kind: "add", new: i + 1, text: "" }));
  assert.equal(at(long, "endOfRange(10, 999)"), 209, "not more lines than one comment can be about");
});

test("all comments make one message in the order of the lines, and only quoted lines begin with >", async () => {
  const page = await openChangesPage();
  comment(page, 3, 4, "Use the helper.\n> not a quote");
  comment(page, 2, 2, "Why?");
  assert.equal(page.run('commentsMessage({ ...commentsOf("a"), note: " Thanks. " })'), [
    "Comments on the changes (if a line has moved, go by the quoted code):", "", "Thanks.", "",
    "1. a.rs, lines 11-12", ">   `new`", ">   two", "Use the helper.", " > not a quote", "",
    "2. a.rs, line 11 before the change (deleted)", ">   `old`", "Why?",
  ].join("\n"));
});

test("a piece with deleted and added lines is about the new ones, and a long one is quoted in part", async () => {
  const page = await openChangesPage();
  comment(page, 2, 4, "x");
  assert.deepEqual(JSON.parse(page.run('JSON.stringify(commentsOf("a").items[0])')), { key: "k0", path: "a.rs", side: "new", from: 11, to: 12, quote: ["  `new`", "  two"], row: 3, text: "x" });
  const long = page.run(`(() => {
    changes.open = { rows: Array.from({ length: 30 }, (_, i) => ({ kind: "add", new: i + 1, text: "y".repeat(300), piece: 0 })) };
    return commentsMessage({ items: [{ path: "a.rs", ...linesAt({ from: 0, to: 29 }), text: "z" }], note: "" });
  })()`);
  assert.equal(long.split("\n").filter((line) => line.startsWith("> yyy")).length, 12);
  assert.match(long, /^> \[18 more lines\]$/m);
  assert.ok(long.length < 3000);
});

test("a comment is found again at its line, near its line, and never at a wrong one", async () => {
  const page = await openChangesPage();
  comment(page, 3, 3, "x");
  const place = (rows) => JSON.parse(page.run(`changes.open = { path: "a.rs", rows: ${JSON.stringify(rows)}, sides: {} }; JSON.stringify(placeOf(commentsOf("a").items[0]))`));
  const row = (number, text) => ({ kind: "add", new: number, text });
  assert.deepEqual(place([row(1, "  `new`"), row(11, "  `new`")]), { from: 1, to: 1 });
  assert.deepEqual(place([row(1, "  `new`"), row(20, "  `new`"), row(90, "  `new`")]), { from: 1, to: 1 });
  assert.equal(place([row(11, "something else")]), null);
  page.run(`changes.at = { from: 0, to: 0 }; keepComments("a", { items: [] })`);
  const brace = (rows, text = "}") => page.run(`changes.open = { path: "a.rs", rows: ${JSON.stringify(rows)}, sides: {} }; placeOf({ side: "new", from: 11, to: 11, row: 0, quote: [${JSON.stringify(text)}] })?.from`);
  assert.equal(brace([row(9, "}"), row(11, "}")]), 1);
  assert.equal(brace([row(9, "}"), row(11, "x")]), undefined, "such a line stands everywhere");
  assert.equal(brace([row(9, "  end")], "  end"), undefined);
  assert.equal(brace([row(9, "  end_of(x)")], "  end_of(x)"), 0);
});

test("without a chat nothing asks for changes, and the button at the message box loads what is old", async () => {
  const page = openPage();
  page.run('state.activeThread = null; state.activeThreadId = ""; state.messages = [{ role: "assistant" }]; showDrawerTab("changes")');
  await settle();
  assert.equal(page.requests.filter(({ path }) => path.includes("/changes")).length, 0);
  const other = await openChangesPage();
  const asked = () => other.requests.filter(({ path }) => path.includes("/changes")).length;
  other.run("initChanges(); setDrawerOpen(false); changes.isOld = true");
  const before = asked();
  await other.element("comments-note-btn").fire("click", other.element("comments-note-btn"));
  await settle();
  assert.equal(asked(), before + 1);
});

test("sent comments are gone when the service has them, and the message box stays as it is", async () => {
  const page = await openChangesPage((method, path) => method === "POST" && path.endsWith("/messages") && { ...chat("a", "IDLE"), status: "completed" });
  comment(page, 3, 3, "Use the helper.");
  page.element("composer-input").value = "my own text";
  await page.run("sendComments()");
  const [message] = page.asked("/api/v1/threads/a/messages");
  assert.match(message.body.prompt, /^Comments on the changes[^]*Use the helper\.$/);
  assert.equal(message.body.now, true, "the same rule as Enter");
  assert.equal(page.run('commentsOf("a").items.length'), 0);
  assert.equal(page.element("composer-input").value, "my own text");
});

test("comments that were refused are all still there, and do not go into the message box", async () => {
  const page = await openChangesPage((method, path) => method === "POST" && path.endsWith("/messages") && [503, { error: "The queue is full" }]);
  comment(page, 3, 3, "Use the helper.");
  await page.run("sendComments()");
  assert.equal(page.run('commentsOf("a").items[0].text'), "Use the helper.");
  assert.equal(page.run('commentsOf("a").sent'), null);
  assert.equal(page.element("composer-input").value || "", "");
});

test("comments without an answer keep the id of their message, and are gone once it is in the chat", async () => {
  const stored = new Map();
  const page = await openChangesPage((method, path) => {
    if (method === "POST" && path.endsWith("/messages")) throw new TypeError("no connection");
  }, { stored });
  comment(page, 3, 3, "Use the helper.");
  const sending = page.run("sendComments()");
  await settle();
  const { id } = JSON.parse(stored.get("mirk-comments"))[0][1].sent;
  assert.match(id, /^\w{32}$/, "written down before the answer is there, for a page that ends now");
  void sending;
  const next = openPage(undefined, { stored });
  assert.equal(next.run('writtenComments("a").length'), 1, "over a restart");
  const mine = { message_id: `user-t-${id}`, role: "user", content: "x" };
  next.run(`applyThreadPayload(${JSON.stringify({ ...chat("a", "IDLE"), messages: [mine] })})`);
  assert.equal(next.run('writtenComments("a").length'), 0);
});

test("what was changed since the comments were sent stays", async () => {
  const page = await openChangesPage();
  comment(page, 3, 3, "one");
  comment(page, 4, 4, "two");
  page.run('commentsOf("a").items[1].text = "two, and more"; dropSentComments("a", [["k0", "one"], ["k1", "two"], ["", ""]])');
  assert.deepEqual([...page.run('commentsOf("a").items.map(({ text }) => text)')], ["two, and more"]);
});

test("two windows on one chat keep the comments of both, also while somebody writes in one", async () => {
  const page = await openChangesPage();
  comment(page, 3, 3, "here");
  comment(page, 4, 4, "");
  const theirs = JSON.parse(page.run("localStorage").getItem("mirk-comments"));
  theirs[0][1].items.push({ ...theirs[0][1].items[0], key: "other", text: "there" });
  page.run(`followComments(${JSON.stringify(JSON.stringify(theirs))}); keepComments("a")`);
  assert.deepEqual([...page.run('commentsOf("a").items.map(({ text }) => text)')], ["here", "there", ""]);
  assert.match(page.run("localStorage").getItem("mirk-comments"), /there/);
  page.run('followComments("[]")');
  assert.equal(page.run('writtenComments("a").length'), 0, "they were sent or deleted there");
});

test("a deleted chat takes its comments along, a copy hands them on", async () => {
  const page = await openChangesPage();
  comment(page, 3, 3, "one");
  page.run('moveComments("a", "b")');
  assert.equal(page.run('writtenComments("b").length'), 1);
  page.run('dropComments("b")');
  assert.equal(page.run("localStorage").getItem("mirk-comments"), "[]");
});

test("too many characters are not sent, and nothing is lost", async () => {
  const page = await openChangesPage();
  comment(page, 3, 3, "x".repeat(200000));
  await page.run("sendComments()");
  assert.equal(page.asked("/api/v1/threads/a/messages").length, 0);
  assert.equal(page.run('writtenComments("a").length'), 1);
});

test("a message of comments looks like its text, with places and quotes set apart", () => {
  const page = openPage();
  const text = `${page.run("COMMENTS_HEAD")}\n\n1. a.rs, line 3\n> <b>\nWhy?`;
  const html = page.run(`userTextHtml(${JSON.stringify(text)})`);
  assert.match(html, /<span class="is-place">1\. a\.rs, line 3<\/span>\n<span class="is-quote">&gt; &lt;b&gt;<\/span>\nWhy\?$/);
  assert.equal(page.run('userTextHtml("1. a, line 3\\n> x")'), "1. a, line 3\n&gt; x", "any other message stays plain");
});

test("the card of an answer leads to all its changes, one from an older version does not", () => {
  const page = openPage();
  const card = (more) => page.run(`messageHtml(${JSON.stringify({ role: "assistant", content: "x", code_diff: { file_path: "a", additions: 1000, deletions: 16, lines: ["+x"] }, ...more })}, 0)`);
  assert.match(card({ work: changed() }), /<button type="button" class="diff-more" data-changes-task="t2">1,015 more changed lines · Open in Changes<\/button>/);
  assert.match(card({}), /<div class="diff-more">1,015 more changed lines<\/div>/);
});

test("Escape in a comment closes the comment and not the drawer", async () => {
  const page = await openChangesPage();
  page.run("endComment = () => {}");
  let stopped = 0;
  const field = { id: "", closest: () => field };
  page.window.ev = { key: "Escape", target: field, preventDefault() {}, stopPropagation: () => stopped++ };
  page.run("changesKey(ev)");
  assert.equal(stopped, 1);
  page.run('ended = 0; endComment = () => ended++; ev.isComposing = true; changesKey(ev)');
  assert.deepEqual([stopped, page.run("ended")], [2, 0], "a key for the window with the signs does neither");
});

test("the markup of the tab Changes has everything that the page looks for", () => {
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const ids = new Set(fs.readFileSync(SCRIPT, "utf8").match(/(?<=(?:getElementById|\bel)\(")(?:chg-|comments-note|drawer-tab-changes)[\w-]*(?=")/g));
  assert.ok(ids.size > 15);
  ids.forEach((id) => assert.match(html, new RegExp(`id="${id}"`), id));
});

/* ---------- Restore files ---------- */
const filesNote = (more = {}) => ({ aim: "message", done: 7, deleted: 1, planned: 7, message_id: "user-t1", title: "Make <it> blue", ...more });
const RESTORE = {
  stamp: "s1", title: "Make <it> blue", notes: [], blocked_by: [], running: [],
  files: [{ path: "src/a.rs", what: "back" }, { path: "b.css", what: "delete" }, { path: "notes.md", what: "back", doubt: "Changed after the answer" }],
  left: [{ path: "logo.png", words: "Not a text file, or larger than 1 MB" }],
};
/** A chat with two messages whose answers changed files, and a service that answers `restore`. */
async function openRestorePage(restore = () => null) {
  const page = openPage((method, path, body) => {
    if (path.includes("/restore")) return restore(method, path, body) || RESTORE;
  });
  const said = [["user", "user-t1"], ["assistant", "t1", changed({ task: "t1" })], ["user", "user-t2"], ["assistant", "t2", changed({ files: 0 })]];
  const messages = said.map(([role, id, work]) => ({ message_id: id, role, content: id, created_at: new Date().toISOString(), ...(work && { work }) }));
  page.run(`applyThreadPayload(${JSON.stringify({ ...chat("a", "IDLE"), messages })})`);
  page.run('toasts = []; showToast = (text) => toasts.push(text); openModal = (el) => el.classList.add("is-open"); closeModal = (el) => el.classList.delete("is-open");');
  await settle();
  return page;
}
const restoreBody = (page) => page.element("restore-body").innerHTML;

test("files can go back where a later answer changed some, and elsewhere the page says why not", async () => {
  const page = await openRestorePage();
  const why = (at) => page.run(`whyNotRestored(${at})`);
  assert.equal(why(0), "");
  assert.equal(why(2), "Git shows no changed files after this message.");
  page.run('state.messages[3].work.sight = "none"');
  assert.match(why(2), /^Mirk could not see what was changed after this message\. It needs Git/);
  page.run("delete state.messages[3].work");
  assert.equal(why(2), "Mirk does not know what was changed after this message.");
  page.run('state.messages[3].message_id = "restore-1"');
  assert.match(why(2), /^Git shows no changed files/, "a note of Mirk is no answer");
  page.run('isWorking = isSessionWorking; isSessionWorking = () => true');
  assert.match(why(2), /^The agent is still working/);
  assert.equal(why(0), "", "an earlier message opens the dialog, which waits");
  page.run("isSessionWorking = isWorking");
  page.run("state.messages[0].selection_reason = READ_DURING_ANSWER");
  assert.match(why(0), /^The agent read this while it was answering/);
  page.run('state.activeThread.computer = "box"');
  assert.equal(why(0), "Restore files works only in projects on this computer.");
});

test("the dialog shows what goes back, what needs a word and what stays, and writes only what was agreed to", async () => {
  const asked = [];
  const page = await openRestorePage((method, path, body) => {
    asked.push([method, path.replace(/.*\/restore/, ""), body]);
    return method === "POST" && { task: "restore-1", done: 3, deleted: 1, not_done: [] };
  });
  page.run('openRestore({ message: "user-t1" })');
  assert.match(restoreBody(page), /Looking at the files/);
  assert.equal(page.element("restore-go").hidden, true);
  await settle();
  page.run("initRestore()");
  const html = restoreBody(page);
  assert.match(html, /As before your message <b>Make &lt;it&gt; blue<\/b>[^]*<span>src\/<\/span>a\.rs[^]*b\.css[^]*deleted[^]*1 file may hold other changes[^]*notes\.md[^]*Changed after the answer[^]*1 file is left as it is[^]*logo\.png[^]*Not a text file/);
  assert.doesNotMatch(html, / checked/);
  assert.equal(page.element("restore-go").textContent, "Restore 2 files");
  await page.element("restore-body").fire("change", { dataset: { restoreAlso: "notes.md" }, checked: true });
  assert.equal(page.element("restore-go").textContent, "Restore 3 files");
  await page.run("goRestore()");
  assert.deepEqual(asked.map(([method, query]) => `${method} ${query}`), ["GET ?message=user-t1", "POST ?"]);
  assert.deepEqual(asked[1][2], { message: "user-t1", stamp: "s1", also: ["notes.md"] });
  assert.equal(page.run("isRestoreOpen()"), false);
  assert.equal(page.run("toasts.join()"), "3 files restored. You can undo it at the end of the chat.");
});

test("an empty list promises nothing that Mirk does not know", async () => {
  let notes = [];
  const page = await openRestorePage(() => ({ ...RESTORE, files: [], left: [], notes }));
  const look = async () => {
    page.run('openRestore({ message: "user-t1" })');
    await settle();
    return restoreBody(page);
  };
  assert.match(await look(), /The files are already as they were before this message\./);
  notes = ["There may be more changed files."];
  const html = await look();
  assert.match(html, /Mirk knows of no file that it can restore\.[^]*There may be more changed files\./);
  assert.doesNotMatch(html, /already/);
});

test("a list that is not true any more comes back as the new one, and nothing else closes the dialog", async () => {
  let said = [409, { error: "Files changed in the meantime. This is the new list.", code: "plan_changed", plan: { ...RESTORE, stamp: "s2", files: RESTORE.files.slice(0, 1) } }];
  const page = await openRestorePage((method) => method === "POST" && said);
  page.run('openRestore({ message: "user-t1" })');
  await settle();
  page.run('restoring.also.add("notes.md")');
  await page.run("goRestore()");
  assert.match(restoreBody(page), /restore-notice[^>]*>Files changed in the meantime/);
  assert.equal(page.element("restore-go").textContent, "Restore 1 file");
  assert.equal(page.run("restoring.also.size"), 0, "what is not in the list is not agreed to");
  said = [507, { error: "Is the disk full?", code: "not_saved" }];
  await page.run("goRestore()");
  assert.equal(page.element("restore-problem").textContent, "Is the disk full?");
  assert.equal(page.run("isRestoreOpen()"), true);
  assert.equal(page.element("restore-go").disabled, false);
});

test("who works in the folder is named, and nothing can be written until then", async () => {
  const one = (more) => ({ thread_id: "b", title: "Fix <x>", is_here: false, kind: "answer", ...more });
  let plan = { ...RESTORE, blocked_by: [one(), one({ is_here: true }), one({ kind: "agent", id: "g1" })], running: [one({ kind: "command", title: "npm run dev", id: "c1" })] };
  const page = await openRestorePage(() => plan);
  page.run('announce = () => {}; setTimeout = (what) => (again = what); openRestore({ message: "user-t1" })');
  await settle();
  const html = restoreBody(page);
  assert.match(html, /<b>Fix &lt;x&gt;<\/b> is working in this folder\.[^]*data-restore-act="open"[^]*This chat is still working\.[^]*data-restore-act="stop"[^]*in the background: [^]*data-restore-act="end"[^]*data-task="g1"[^]*npm run dev<\/b> is running in this folder/);
  assert.equal(page.element("restore-go").disabled, true);
  plan = { ...RESTORE, running: plan.running };
  await page.run("again()");
  assert.equal(page.element("restore-go").disabled, false, "a command holds nothing up");
});

test("the line in the chat says what was done, and offers what can still be done", async () => {
  const page = await openRestorePage();
  const line = (more, at = new Date().toISOString()) =>
    page.run(`messageHtml(${JSON.stringify({ role: "assistant", message_id: "restore-1", content: "For the agent", created_at: at, work: { ...changed({ task: "restore-1" }), by_mirk: filesNote(more) } })}, 0)`);
  assert.match(line(), /7 files are as before &quot;Make &lt;it&gt; blue&quot;<\/span>[^]*data-changes-task="restore-1">See what changed[^]*data-restore-undo="restore-1">Undo/);
  assert.match(line({ done: 1, planned: 3, left: [["a.txt", "in_use"], ["b.txt", "in_use"]] }), /1 of 3 files are as before [^]*\. Not a\.txt and 1 more file</);
  assert.match(line({ done: 1, planned: 1 }), /1 file is as before/);
  assert.match(line({ done: 2, is_broken: true }), /Mirk was closed while it restored files\. 2 of 7 are as before[^]*data-restore-rest="user-t1"[^]*data-restore-undo/);
  assert.match(line({ is_undone: true }), /<span>Undone<\/span>/);
  for (const html of [line({ is_undone: true }), line({}, "2026-11-01T10:00:00Z")]) assert.doesNotMatch(html, /data-restore-undo/);
  // What an undo wrote over can come back too.
  assert.match(line({ aim: "undo" }), /Undone: 7 files are back as they were<\/span>[^]*data-restore-undo="restore-1">Undo/);
  assert.match(line({ aim: "undo", done: 1, planned: 1 }), /Undone: 1 file is back as it was</);
  assert.doesNotMatch(line({ aim: "undo", is_broken: true }), /data-restore-rest/);
});

test("undo takes one click, and asks only when files were changed since", async () => {
  let said = { task: "restore-2", done: 7, deleted: 0, not_done: [] };
  const asked = [];
  const page = await openRestorePage((method, _, body) => (asked.push(body), method === "POST" && said));
  page.window.btn = { textContent: "Undo" };
  await page.run('undoRestore("restore-1", btn)');
  assert.deepEqual(asked, [{ undo: "restore-1", only_if_clean: true }]);
  assert.equal(page.run("toasts.join()"), "7 files are back as they were.");
  said = [409, { error: "Some files were changed since.", code: "not_clean", plan: RESTORE }];
  await page.run('undoRestore("restore-1", btn)');
  assert.equal(page.run("isRestoreOpen()"), true);
  assert.match(restoreBody(page), /Some files were changed since\.[^]*As they were before Mirk wrote them/);
  assert.equal(page.element("restore-title").textContent, "Undo");
  assert.equal(page.element("restore-go").textContent, "Undo for 2 files");
  assert.equal(page.window.btn.textContent, "Undo");
});

test("a line that is far up says too that it was undone, but only when nothing of it is left", async () => {
  let undone;
  const page = await openRestorePage((method) => method === "POST" && { task: "restore-2", done: 1, deleted: 0, not_done: [], undone });
  page.run(`state.messages.push({ message_id: "restore-1", role: "assistant", content: "", work: { task: "restore-1", by_mirk: ${JSON.stringify(filesNote())} } })`);
  page.window.btn = { textContent: "Undo" };
  const isUndone = () => page.run("state.messages.at(-1).work.by_mirk.is_undone") === true;
  await page.run('undoRestore("restore-1", btn)');
  assert.equal(isUndone(), false);
  undone = "restore-1";
  await page.run('undoRestore("restore-1", btn)');
  assert.equal(isUndone(), true);
});

test("the dialog belongs to its chat: it closes when another one opens", async () => {
  const page = await openRestorePage();
  page.run('openRestore({ message: "user-t1" })');
  await settle();
  page.run(`applyThreadPayload(${JSON.stringify(chat("a", "IDLE"))})`);
  assert.equal(page.run("isRestoreOpen()"), true);
  page.run(`applyThreadPayload(${JSON.stringify(chat("b", "EXECUTING"))})`);
  assert.equal(page.run("isRestoreOpen()"), false);
});

test("nobody agrees to files that the dialog does not show", async () => {
  const files = Array.from({ length: 130 }, (_, nr) => ({ path: `f${nr}.txt`, what: "delete", doubt: "It may be yours." }));
  const page = await openRestorePage(() => ({ ...RESTORE, files }));
  page.run('openRestore({ message: "user-t1" }); initRestore()');
  await settle();
  assert.doesNotMatch(restoreBody(page), /f129\.txt/);
  assert.match(restoreBody(page), /data-restore-more>Show 30 more files</);
  await page.element("restore-body").fire("click", { closest: (what) => what === "[data-restore-more]" && {} });
  assert.match(restoreBody(page), /f129\.txt/);
  await page.run("loadRestore()");
  assert.match(restoreBody(page), /f129\.txt/, "a new look at the files does not hide them again");
  page.run('openRestore({ message: "user-t1" })');
  await settle();
  assert.doesNotMatch(restoreBody(page), /f129\.txt/);
});

test("a command that was stopped in the dialog is asked for until it is gone", async () => {
  const one = { thread_id: "b", title: "npm run dev", is_here: false, kind: "command", id: "c1" };
  let plan = { ...RESTORE, running: [one] };
  const page = await openRestorePage(() => plan);
  page.run('announce = () => {}; setTimeout = (what) => what === loadRestore && (again = what); again = null; openRestore({ message: "user-t1" })');
  await settle();
  assert.equal(page.run("again"), null, "a command alone is no reason to look again");
  await page.run('actOnRestoreBlocker({ restoreAct: "end", thread: "b", task: "c1" })');
  await settle();
  assert.match(restoreBody(page), /npm run dev[^]*Stopping…/);
  assert.doesNotMatch(restoreBody(page), /data-restore-act="end"/);
  page.run("restoring.ending.until = 0");
  await page.run("again()");
  assert.match(page.run("toasts.join()"), /"npm run dev" did not stop/);
  assert.match(restoreBody(page), /data-restore-act="end"/);
  plan = RESTORE;
  await page.run("loadRestore()");
  assert.doesNotMatch(restoreBody(page), /npm run dev/);
});

test("a refusal that nobody sees a list for says that nothing was done", async () => {
  const said = [409, { error: "Files changed in the meantime. This is the new list.", code: "plan_changed", plan: RESTORE }];
  const page = await openRestorePage((method) => method === "POST" && said);
  page.run('openRestore({ message: "user-t1" })');
  await settle();
  const going = page.run("goRestore()");
  page.run("closeRestore()");
  await going;
  assert.match(page.run("toasts.join()"), /^Nothing was restored: [^]*Open Restore files again\.$/);
});

test("a restore is no answer: the tab Changes stays at the answer and says what came after it", async () => {
  const page = await openRestorePage();
  page.run(`state.messages.push({ message_id: "restore-1", role: "assistant", content: "", work: { task: "restore-1", files: 2, sight: "none", by_mirk: ${JSON.stringify(filesNote())} } })`);
  assert.equal(page.run("latestChange()"), "t1");
  assert.match(page.run("changesWhenHtml()"), /Files were restored after this answer/);
  page.run('changes.picked = "restore-1"');
  assert.match(page.run("changesWhenHtml()"), /Mirk wrote these files[^]*Go to the latest/);
});

test("the markup of the dialog has everything that the page looks for", () => {
  const html = fs.readFileSync(new URL("../public/index.html", import.meta.url), "utf8");
  const ids = new Set(fs.readFileSync(SCRIPT, "utf8").match(/(?<=(?:getElementById|\bel)\(")restore-[\w-]*(?=")/g));
  assert.ok(ids.size > 7);
  ids.forEach((id) => assert.match(html, new RegExp(`id="${id}"`), id));
});

/** A chat with these messages: "? text" asks for a plan, "! text" is one, "> text" starts it, "a: text" is an answer. */
function planChat(said, { status = "COMPLETED", queue = [], states = {} } = {}) {
  const marks = { "?": { is: "asked" }, "!": { is: "proposed" }, ">": { is: "started", plan: "m-1" } };
  const messages = said.map((line, i) => {
    const [kind, content] = [line[0], line.slice(2).trim()];
    const role = kind === "!" || kind === "a" ? "assistant" : "user";
    const message_id = role === "user" ? `user-${i}` : `m-${i}`;
    const more = role === "assistant" && { model_name: "Fable 5", model_slug: "claude-fable", effort: "High" };
    return { message_id, role, content, ...more, ...(marks[kind] && { planning: marks[kind] }), ...(kind === "!" && { plan_state: states[message_id] || "waiting" }) };
  });
  return { ...chat("a", status), messages, session: { state: status, pending_queue: queue } };
}
const PLAN_MODELS = [
  { slug: "claude-fable", name: "Fable 5", provider_id: "claude_code" },
  { slug: "gpt", name: "GPT", provider_id: "openai_codex" },
  { slug: "llama", name: "Llama", provider_id: "ollama" },
];
function openPlans(said, options = {}, answer = () => undefined) {
  const page = openComposer((method, path, body) => {
    const other = answer(method, path, body);
    if (other) return other;
    if (path.endsWith("/route/preview")) return { active_models: PLAN_MODELS, can_plan: body.model_override !== "llama" };
    if (isAbout(path, "messages")) return [202, { ...chat("a", "EXECUTING", "started") }];
  });
  page.run(`toasts = []; showToast = (text) => toasts.push(text); state.activeModels = ${JSON.stringify(PLAN_MODELS)};`);
  page.open = (...of) => page.run(`applyThreadPayload(${JSON.stringify(planChat(...of))})`);
  page.pill = page.element("plan-first-pill-btn");
  const kept = new Map();
  page.pill.setAttribute = (name, value) => kept.set(name, value);
  page.pill.getAttribute = (name) => kept.get(name) ?? null;
  page.open(said, options);
  page.isOn = () => page.pill.getAttribute("aria-pressed") === "true";
  page.html = (at) => page.run(`messageHtml(state.messages[${at}], ${at})`);
  page.sent = () => page.requests.filter(({ path }) => isAbout(path, "messages")).map(({ body }) => body);
  return page;
}

test("Plan first is for the next message, and stays on as long as the plan is talked about", async () => {
  const page = openPlans(["u: Hello", "a: Hi"]);
  assert.equal(page.isOn(), false);
  assert.match(page.box.placeholder, /^Ask Mirk/);
  await page.pill.fire("click");
  await settle();
  assert.equal(page.isOn(), true);
  assert.equal(page.box.placeholder, "What should be planned?");
  const previews = page.requests.filter(({ path }) => path.endsWith("/route/preview"));
  assert.equal(previews.at(-1).body.plan_first, true);
  await page.write("Add a login");
  page.run("sendPrompt()");
  await settle();
  assert.equal(page.sent()[0].plan_first, true);
  assert.equal(page.run("state.messages.at(-1).planning.is"), "asked");
  assert.match(page.html(2), /msg-user-note">Plan first</);
  assert.equal(page.isOn(), true);

  const asks = openPlans(["? Add a login", "a: Postgres or SQLite?"]);
  assert.equal(asks.isOn(), true, "a question of the model is answered with it");
  assert.equal(asks.box.placeholder, "Answer here. It goes on with the plan.");
  asks.open(["? Add a login", "! 1. A"]);
  assert.equal(asks.box.placeholder, "What should change in the plan? Or press Start.");
  asks.open(["? Add a login", "! 1. A", "> Start with the plan.", "a: Done"], { states: { "m-1": "started" } });
  assert.equal(asks.isOn(), false);
  assert.match(asks.box.placeholder, /^Ask Mirk/);
});

test("the choice belongs to the message in the box, in each chat", async () => {
  const page = openPlans(["u: Hello", "a: Hi"]);
  await page.pill.fire("click");
  await page.write("Later");
  page.show("b");
  assert.equal(page.isOn(), false);
  page.open(["u: Hello", "a: Hi"]);
  assert.equal(page.isOn(), true);
  assert.equal(page.box.value, "Later");
  // What is turned off stays off, although a plan is talked about.
  page.open(["? Add a login", "! 1. A"]);
  await page.pill.fire("click");
  page.show("b");
  page.open(["? Add a login", "! 1. A"]);
  assert.equal(page.isOn(), false);
  await page.write("Something else");
  page.run("sendPrompt()");
  await settle();
  assert.equal(page.sent()[0].plan_first, undefined);
});

test("a waiting message that only asks for a plan comes back as such", async () => {
  const waiting = { queue_id: "q1", task_id: "t-1", prompt: "Docs", chat: { request: { plan_first: true } } };
  const page = openPlans(["u: Hello", "a: Hi"], { status: "EXECUTING", queue: [waiting] }, (_, path) =>
    isAbout(path, "cancel") ? { ...planChat(["u: Hello", "a: Hi"], { status: "EXECUTING" }), removed: true } : undefined
  );
  assert.match(page.run("pendingQueueHtml()"), /Queued #1<\/strong> · Plan first · Runs after this answer/);
  await page.run('editQueued("q1")');
  assert.equal(page.box.value, "Docs");
  assert.equal(page.isOn(), true);
});

test("the switch goes along into the chat that opens", async () => {
  const page = openPlans(["u: Hello", "a: Hi"]);
  page.run("gone = new Promise((done) => (opens = done)); whileLeaving(gone)");
  await page.pill.fire("click");
  assert.equal(page.isOn(), true);
  await page.write("Add a login");
  page.show("b");
  assert.deepEqual([page.isOn(), page.box.value], [true, "Add a login"]);
  page.open(["u: Hello", "a: Hi"]);
  assert.deepEqual([page.isOn(), page.box.value], [false, ""]);
  page.show("b");
  assert.equal(page.isOn(), true);
});

test("a wish for a plan is not lost when a message comes back", async () => {
  const joined = (page, one, two) => page.run(`joinedDraft(${JSON.stringify(one)}, ${JSON.stringify(two)}).planFirst`);
  const page = openPlans(["u: Hello", "a: Hi"]);
  assert.equal(joined(page, { prompt: "Work", planFirst: false }, { prompt: "Login", planFirst: true }), true);
  assert.equal(joined(page, { prompt: "Login", planFirst: true }, { prompt: "Work", planFirst: false }), true);
  assert.equal(joined(page, { prompt: "Work", planFirst: false }, { prompt: "", planFirst: true }), false, "nothing is written there");
  assert.equal(joined(page, { prompt: "Work" }, undefined), undefined);
  // On without a click: the last message asked for a plan.
  const asks = openPlans(["? Add a login", "a: Postgres or SQLite?"]);
  await asks.write("Postgres");
  asks.run('giveBack("a", { prompt: "Docs", planFirst: false })');
  assert.deepEqual([asks.isOn(), asks.box.value], [true, "Docs\n\nPostgres"]);
});

test("/compact and Start leave the switch as the person meant it", async () => {
  const page = openPlans(["u: Hello", "a: Hi"]);
  await page.pill.fire("click");
  await page.write("/compact");
  await page.run("sendPrompt()");
  assert.equal(page.isOn(), true);
  assert.equal(page.sent()[0].plan_first, undefined);

  const plan = openPlans(["? Add a login", "! 1. A"]);
  plan.run("state.planFirst = true; keepDraft(); said = []; announce = (text) => said.push(text)");
  plan.run('document.activeElement = { closest: (what) => what === "[data-plan]" && {} }; boxFocused = 0; document.getElementById("composer-input").focus = () => ++boxFocused; startPlan("m-1")');
  await settle();
  assert.equal(plan.sent()[0].starts_plan, "m-1");
  assert.equal(plan.isOn(), false, "the next message is not about a plan");
  assert.deepEqual([plan.run("said.join()"), plan.run("boxFocused")], ["The plan is started.", 1]);
});

test("what became of an earlier plan is told with the last messages", () => {
  const page = openPlans(["? Add a login", "! 1. A", "u: Hi", "a: Hello"], { states: { "m-1": "left" } });
  const now = (states) => page.run(`withLastMessages(state.messages, state.messages.slice(-1), 4, ${JSON.stringify(states)})`);
  assert.equal(now({ "m-1": "started" })[1].plan_state, "started");
  assert.equal(now({ "m-1": "left" })[1], page.run("state.messages[1]"), "it is not drawn again");
  assert.equal(now(undefined)[1].plan_state, "left");
});

test("what the agent wrote beside its plan stands above the card", () => {
  const page = openPlans(["? Why not SQLite?", "! 1. A"]);
  assert.doesNotMatch(page.html(1), /ai-prose"[^]*class="proposal"/);
  page.run('state.messages[1].planning.said = "**Two** writers."');
  assert.match(page.html(1), /<div class="ai-prose">[^]*<strong>Two<\/strong> writers[^]*<section class="proposal"/);
});

test("a model that cannot plan is not asked for a plan", async () => {
  const page = openPlans(["u: Hello", "a: Hi"]);
  page.run('pinModel(openComputer(), "llama"); updateLivePreview()');
  await settled();
  assert.equal(page.pill.getAttribute("aria-disabled"), "true");
  await page.pill.fire("click");
  assert.equal(page.isOn(), false);
  assert.match(page.run("toasts.at(-1)"), /^Llama cannot plan first\. Choose Auto or/);
  // It was on when the model was chosen: nothing goes out as work.
  page.run('state.planFirst = true; renderComposerPills()');
  assert.equal(page.pill.getAttribute("aria-disabled"), "false");
  await page.write("Add a login");
  await page.run("sendPrompt()");
  assert.equal(page.sent().length, 0);
  assert.match(page.run("toasts.at(-1)"), /or turn Plan first off\.$/);
  assert.equal(page.box.value, "Add a login");
  await page.pill.fire("click");
  assert.equal(page.isOn(), false);
  // Nobody knows yet about another one.
  page.run('pinModel(openComputer(), "gpt")');
  assert.equal(page.run("whyNoPlan()"), "");
  // With a plan an "ok" starts the work, and that it can do.
  page.open(["? Add a login", "! 1. A"]);
  page.run('pinModel(openComputer(), "llama"); state.canPlan = false');
  await page.write("ok");
  await page.run("sendPrompt()");
  assert.equal(page.sent().at(-1).prompt, "ok");
});

test("the card of a plan has one button as long as the plan can be started", () => {
  const page = openPlans(["? Add a login", "! 1. **A**"]);
  const card = (state) => {
    page.run(`state.messages[1].plan_state = "${state}"`);
    return page.html(1);
  };
  assert.match(card("waiting"), /class="proposal"[^]*<strong>Plan<\/strong><\/div>[^]*<strong>A<\/strong>[^]*data-plan="m-1" hidden>[^]*data-plan-start>Start</);
  assert.match(card("left"), /data-plan-start>Start</);
  assert.match(card("unfinished"), /Not finished[^]*data-plan-start>Start again</);
  assert.match(card("started"), /proposal is-over[^]*<span>Started</);
  assert.match(card("changed"), /There is a newer plan below/);
  for (const state of ["started", "changed"]) assert.doesNotMatch(card(state), /data-plan-start/);
  assert.doesNotMatch(card("waiting"), /Files changed/);
  page.run("state.messages[1].work = { files: 1, sight: 'all', steps: 1 }");
  assert.match(card("waiting"), /Files changed while this plan was made/);
  assert.doesNotMatch(card("started"), /Files changed while/);
});

test("the card says who starts with which access, and waits while something is at work", () => {
  const page = openPlans(["? Add a login", "! 1. A"]);
  const line = { textContent: "" };
  const row = { dataset: { plan: "m-1" }, querySelector: () => line };
  page.window.row = row;
  page.run('document.querySelectorAll = (what) => (what === "[data-plan]" ? [row] : []); showPlans()');
  assert.equal(row.hidden, false);
  assert.equal(line.textContent, "Starts with Fable 5 · Auto-Edit. Or write below what should change.");
  page.run('pinModel(openComputer(), "gpt"); state.permissionMode = "full_auto"; showPlans()');
  assert.equal(line.textContent, "Starts with GPT · Full Auto. It gets this plan. Or write below what should change.");
  page.run('state.messages[1].plan_state = "unfinished"; pinModel(openComputer(), "auto"); showPlans()');
  assert.equal(line.textContent, "Starts with Fable 5 · Full Auto.");
  for (const busy of ["EXECUTING", "WAITING_APPROVAL"]) {
    page.run(`state.sessionState = "${busy}"; showPlans()`);
    assert.equal(row.hidden, true, busy);
  }
});

test("Start sends the plan and leaves the message box alone", async () => {
  const page = openPlans(["? Add a login", "! 1. A"]);
  await page.write("not ready yet");
  page.run('startPlan("m-1")');
  await settle();
  const [body] = page.sent();
  assert.equal(body.prompt, "Start with the plan.");
  assert.equal(body.starts_plan, "m-1");
  assert.equal(body.plan_first, undefined);
  assert.equal(page.box.value, "not ready yet");
  assert.match(page.html(2), /You started the plan\./);
  assert.doesNotMatch(page.html(2), /msg-user-bubble/);
  // Whoever wrote "ok" sees their own word.
  page.open(["? Add a login", "! 1. A", "> ok"], { states: { "m-1": "started" } });
  assert.match(page.html(2), /msg-user-bubble">ok<[^]*Started the plan</);
});

test("a start that was refused leaves nothing in the box", async () => {
  const page = openPlans(["? Add a login", "! 1. A"], {}, (_, path) => {
    if (isAbout(path, "messages")) return [409, { code: "plan_started", error: "This plan was started already." }];
    if (path === "/api/v1/threads/a") return planChat(["? Add a login", "! 1. A"]);
  });
  await page.run('startPlan("m-1")');
  await settle();
  assert.match(page.run("toasts.join()"), /This plan was started already/);
  assert.equal(page.box.value, "");
  assert.equal(page.run("state.messages.length"), 2);
});

test("work that waits for the plan says so, and is run only when the person wants it", async () => {
  const held = [{ queue_id: "q1", task_id: "t-1", prompt: "Docs", held: true }, { queue_id: "q2", task_id: "t-2", prompt: "Tests", held: true }];
  const free = held.map((q) => ({ ...q, held: false }));
  let answer;
  const page = openPlans(["? Add a login", "! 1. A"], { queue: held }, (_, path) => (isAbout(path, "cancel") ? answer : undefined));
  const queue = () => page.run("pendingQueueHtml()");
  assert.match(queue(), /Queued #1<\/strong> · Waits for your answer to the plan[^]*data-queue-release="q1"[^>]*>Run now<[^]*Queued #2<\/strong> · Waits for your answer to the plan/);
  assert.equal(queue().match(/data-queue-release/g).length, 1);
  assert.doesNotMatch(queue(), /Stop and run|Send now/);
  page.run("intervals = 0; setInterval = () => ++intervals; ensureSessionWatchdog()");
  assert.equal(page.run("intervals"), 0, "nothing has to be asked for meanwhile");
  // The second click is not a Stop for what the first one began.
  const running = planChat(["? Add a login", "! 1. A"], { status: "EXECUTING", queue: free.slice(1), states: { "m-1": "left" } });
  answer = new Promise((done) => (page.window.gives = () => done(running)));
  page.run("said = []; announce = (text) => said.push(text); first = runHeld(); second = runHeld()");
  page.window.gives();
  await page.run("Promise.all([first, second])");
  const asked = page.requests.filter(({ path }) => isAbout(path, "cancel")).map(({ body }) => body);
  assert.deepEqual(asked, [{ run_held: true }]);
  assert.equal(page.run("said.join()"), "", "nothing was stopped");
  assert.match(queue(), /Queued #1<\/strong> · Runs after this answer[^]*data-queue-run-now="q2"[^>]*>Stop and run</);

  page.open(["? Add a login", "a: Postgres or SQLite?"], { queue: held });
  assert.match(queue(), /Queued #1<\/strong> · Waits for you<[^]*>Run now</);
  // An ordinary question runs first. What is held is neither stopped for nor run by that.
  page.open(["? Add a login", "! 1. A", "u: What is this?"], { status: "EXECUTING", queue: [held[0], free[1]], states: { "m-1": "left" } });
  assert.match(queue(), /Queued #1<\/strong> · Waits for you<[^]*Queued #2<\/strong> · Runs after this answer/);
  assert.doesNotMatch(queue(), /data-queue-release/);
  assert.equal(queue().match(/data-queue-run-now="(q\d)"/)[1], "q2");
  page.open(["u: Work", "a: Done"], { queue: free });
  assert.match(queue(), /Runs after this answer/);
});

test("an answer that is at work only gets a waiting message of its kind", () => {
  const message = (queue_id, request, held = false) => ({ queue_id, prompt: queue_id, held, chat: { request: { now: true, ...request } } });
  const page = openPlans(["? Add a login"], { status: "EXECUTING", queue: [message("docs", {}, true), message("also", { plan_first: true })] });
  page.run('toolThatListens = () => "Claude"');
  const offers = () => page.run("pendingQueueHtml()").match(/data-queue-send-now="\w+"/g);
  assert.deepEqual([...offers()], ['data-queue-send-now="also"']);
  assert.match(page.run("pendingQueueHtml()"), /Waits for your answer to the plan/);
  page.open(["u: Work"], { status: "EXECUTING", queue: [message("docs", {}, true), message("plan", { plan_first: true })] });
  assert.deepEqual([...offers()], ['data-queue-send-now="docs"']);
  page.open(["u: Work", "a: Done"], { queue: [message("docs", {}, true)] });
  assert.equal(offers(), null, "nothing works that could read it");
});

test("a plan that Claude made by itself is read as a plan and has the same words", () => {
  const page = openPage();
  const card = (approval) => page.run(`approvalCard(${JSON.stringify({ provider_id: "claude_code", thread_id: "a", approval: { id: "q", ...approval } })})`).innerHTML;
  const plan = card({ title: "Plan", detail: "1. **A**\n2. B" });
  assert.match(plan, /approval-plan[^]*<strong>A<\/strong>[^]*data-decide="allow">Start<[^]*data-decide="deny">Not yet</);
  const command = card({ title: "Run a command", detail: "git push" });
  assert.match(command, /<pre class="approval-detail"[^]*>Allow<[^]*>Deny</);
});

/** The chat of openRestorePage with a place for its messages, and a service that answers `correct`. */
async function openEditPage(correct = () => null, state = "IDLE") {
  const looked = { prompt: "user-t1", pictures: [], plan_first: false, replaces: 3, is_working: false, ends: [], plan: null, no_plan: "Nothing was changed after this message." };
  const page = openPage((method, path, body) => {
    if (path.includes("/correct") || path.includes("/versions/")) {
      const said = correct(method, path, body);
      if (said instanceof Error) throw said;
      if (said) return said;
      return method === "GET" ? looked : { status: "started", task_id: "t9", thread_id: "a", session_id: "s-a" };
    }
    if (path.includes("/restore")) return correct(method, path, body) || RESTORE;
  });
  const { document } = page;
  document.createElement = () => withContents(fakeElement(), document);
  page.messages = [["user", "user-t1"], ["assistant", "t1"], ["user", "user-t2"], ["assistant", "t2"]].map(([role, id]) => ({ message_id: id, role, content: id }));
  page.show = (more, state = "IDLE") => page.run(`applyThreadPayload(${JSON.stringify({ ...chat("a", state), messages: page.messages, versions: [], ...more })})`);
  page.places = new Map();
  page.window.placeOf = (id) => {
    if (!page.places.has(id)) page.places.set(id, Object.assign(fakeElement(), { prepend(el) { el.parentElement = this; } }));
    return page.places.get(id);
  };
  page.run("messagePlace = placeOf; toasts = []; showToast = (text) => toasts.push(text); announced = []; announce = (text) => announced.push(text)");
  page.show({}, state);
  await settle();
  page.requests.length = 0;
  page.in = (what) => page.run("editing.get('a')").el.querySelector(what);
  page.click = (el, what) => el.fire("click", { closest: (selector) => (selector === what ? { dataset: { versionStep: "-1" } } : null) });
  page.posts = () => page.requests.filter(({ body }) => body);
  return page;
}
const agreedPlan = (more) => ({ ...RESTORE, files: [{ path: "src/cart.js", does: "back" }], left: [], blocked_by: [], stamp: "s1", ...more });
const lookedWith = (more) => ({ prompt: "user-t1", pictures: [], plan_first: false, replaces: 3, is_working: false, ends: [], plan: null, no_plan: null, ...more });

test("an edited message is sent again from its place, with the files, and the rest becomes an earlier version", async () => {
  const look = lookedWith({ plan: agreedPlan(), ends: ["npm run dev"] });
  const page = await openEditPage((method) => method === "GET" && look);
  page.run('openEdit("user-t1")');
  assert.equal(page.in("[data-edit-text]").value, "user-t1");
  assert.match(page.in("[data-edit-notes]").innerHTML, /Looking at what comes after it/);
  await settle();
  const notes = page.in("[data-edit-notes]").innerHTML;
  assert.match(notes, /aria-checked="true" aria-label="Also restore the files"/);
  assert.match(notes, /<b title="src\/cart\.js">cart\.js<\/b>\./);
  assert.match(notes, /The 3 messages below are replaced\. They stay as an earlier version\./);
  assert.match(notes, /This also ends what was left running here: npm run dev\./);
  assert.equal(page.in("[data-go]").textContent, "Send");

  page.in("[data-edit-text]").value = " Paint it blue ";
  await page.click(page.run("editing.get('a')").el, "[data-go]");
  await settle();
  const [sent] = page.posts();
  assert.equal(sent.path, "/api/v1/threads/a/messages/user-t1/correct");
  const { prompt, stop, files, permission_mode: access, plan_first: plans } = sent.body;
  assert.deepEqual([prompt, stop, files, access, plans], ["Paint it blue", false, { stamp: "s1", also: [] }, "auto_edit", undefined]);
  assert.equal(page.run("editing.size"), 0);
  assert.equal(page.run("announced.at(-1)"), "Sent. What came after it stays as an earlier version.");
  const first = page.run("JSON.stringify(state.messages)");
  assert.deepEqual(JSON.parse(first)[0], { message_id: "user-t9", role: "user", content: "Paint it blue" });
});

test("the files stay when the person wants it, and when Mirk is not sure or cannot", async () => {
  let plan = agreedPlan();
  let why = null;
  const page = await openEditPage((method) => method === "GET" && lookedWith({ plan, no_plan: why, replaces: 1 }));
  const open = async () => {
    page.run('editing.get("a") && closeEdit(editing.get("a")); openEdit("user-t1")');
    await settle();
    return page.in("[data-edit-notes]").innerHTML;
  };
  await open();
  await page.click(page.run("editing.get('a')").el, "[data-files-too]");
  assert.match(page.in("[data-edit-notes]").innerHTML, /aria-checked="false".*The files stay as they are now\./s);
  await page.click(page.run("editing.get('a')").el, "[data-go]");
  await settle();
  assert.equal(page.posts()[0].body.files, null);

  page.show({});
  plan = agreedPlan({ files: [{ path: "a.js", does: "back" }, { path: "b.js", does: "back", doubt: "You changed it too." }] });
  let notes = await open();
  assert.match(notes, /aria-checked="false"/);
  assert.match(notes, /The files stay as they are now\. 1 file may hold other changes\./);
  assert.match(notes, /data-files-choose/);
  assert.match(notes, /The message below is replaced\. It stays as an earlier version\./);

  plan = agreedPlan({ blocked_by: [{ title: "Tests <b>", is_here: false }] });
  notes = await open();
  assert.match(notes, /<b>Tests &lt;b&gt;<\/b> is working in this folder, so the files cannot go back now\./);
  assert.doesNotMatch(notes, /role="switch"/);

  plan = agreedPlan({ files: [], notes: ["Mirk does not know all files of 2 answers."] });
  notes = await open();
  assert.match(notes, /<p>The files stay as they are now\. Mirk does not know all files of 2 answers\.<\/p>/);
  plan = agreedPlan({ files: [] });
  assert.doesNotMatch(await open(), /The files stay/, "nothing was changed");

  [plan, why] = [null, "This project has no Git."];
  notes = await open();
  assert.match(notes, /The files stay as they are now\. This project has no Git\./);
  assert.doesNotMatch(notes, /role="switch"/);
});

test("a stopped answer whose files nobody knows tells that none went back", async () => {
  let [unknown, back] = [true, false];
  const page = await openEditPage(
    (method) => (method === "GET" ? lookedWith({ is_working: true, plan: agreedPlan() }) : { status: "started", task_id: "t9", thread_id: "a", session_id: "s-a", files_unknown: unknown, files_back: back }),
    "EXECUTING"
  );
  const send = async () => {
    page.show({}, "EXECUTING");
    page.run('toasts.length = 0; openEdit("user-t1")');
    await settle();
    await page.click(page.run("editing.get('a')").el, "[data-go]");
    await settle();
    return page.run("toasts.join()");
  };
  assert.match(await send(), /^No files were restored: Mirk does not know all/);
  assert.deepEqual(page.posts()[0].body.files, {});
  back = true;
  assert.match(await send(), /^There may be more changed files: /);
  unknown = false;
  assert.equal(await send(), "");
});

test("files are chosen in the dialog, which then writes nothing itself", async () => {
  const plan = agreedPlan({ files: [{ path: "a.js", does: "back" }, { path: "b.js", does: "back", doubt: "You changed it too." }] });
  const page = await openEditPage((method, path) => (path.includes("/restore") ? plan : method === "GET" && lookedWith({ plan })));
  page.run('openModal = (el) => el.classList.add("is-open"); closeModal = (el) => el.classList.remove("is-open")');
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-files-choose]");
  assert.equal(page.run("restoring.pick === editing.get('a')"), true);
  page.run('restoring.also.add("b.js"); goRestore()');
  await settle();
  assert.equal(page.posts().length, 0);
  assert.match(page.in("[data-edit-notes]").innerHTML, /aria-checked="true".*a\.js<\/b> and <b title="b\.js">b\.js<\/b>\./s);
  await page.click(el, "[data-go]");
  await settle();
  assert.deepEqual(page.posts()[0].body.files, { stamp: "s1", also: ["b.js"] });
});

test("an answer that runs is stopped for the edited message, and only when its button says so", async () => {
  const page = await openEditPage((method) => method === "GET" && lookedWith({ is_working: true, plan: agreedPlan({ blocked_by: [{ title: "This", is_here: true }] }) }), "EXECUTING");
  page.run('openEdit("user-t1")');
  await settle();
  assert.equal(page.in("[data-go]").textContent, "Stop and send");
  const notes = page.in("[data-edit-notes]").innerHTML;
  assert.match(notes, /Mirk looks at them when the answer has stopped\./);
  assert.match(notes, /The running answer is stopped\. It and the 3 messages below stay as an earlier version\./);
  await page.click(page.run("editing.get('a')").el, "[data-go]");
  await settle();
  const { stop, files } = page.posts()[0].body;
  assert.deepEqual([stop, files], [true, {}]);
});

test("a refusal shows the newer list of files and keeps the text; the next click agrees to that list", async () => {
  let refuses = true;
  const newer = agreedPlan({ stamp: "s2", files: [{ path: "b.js", does: "back", doubt: "You changed it too." }, { path: "a.js", does: "back" }] });
  const page = await openEditPage((method) => {
    if (method === "GET") return lookedWith({ plan: agreedPlan() });
    return refuses && [409, { error: "The files have changed since.", code: "plan_changed", plan: newer }];
  });
  page.run('openEdit("user-t1")');
  await settle();
  page.in("[data-edit-text]").value = "Paint it blue";
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-go]");
  await settle();
  assert.equal(page.in("[data-edit-problem]").textContent, "The files have changed since.");
  assert.equal(page.in("[data-edit-text]").value, "Paint it blue");
  assert.match(page.in("[data-edit-notes]").innerHTML, /a\.js<\/b>\. 1 file may hold other changes and stays as it is\./);
  refuses = false;
  await page.click(el, "[data-go]");
  await settle();
  const [first, second] = page.posts();
  assert.deepEqual(second.body.files, { stamp: "s2", also: [] });
  assert.notEqual(first.id, second.id);
});

test("the same edit again after a lost connection is the same request", async () => {
  let isLost = true;
  const page = await openEditPage((method) => (method === "GET" ? lookedWith({ no_plan: "None." }) : isLost && new TypeError("Failed to fetch")));
  page.window.setTimeout = (callback, ms) => (ms < 5000 && queueMicrotask(callback), 0);
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-go]");
  await settle();
  assert.equal(page.in("[data-edit-problem]").textContent, "Could not reach the Mirk service. Try again.");
  isLost = false;
  await page.click(el, "[data-go]");
  await settle();
  const ids = new Set(page.posts().map(({ id }) => id));
  assert.equal(ids.size, 1);
  assert.equal(page.run("editing.size"), 0);
});

test("Escape closes the edited message but not its text, and a changed one is not lost to another", async () => {
  const page = await openEditPage();
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  const text = page.in("[data-edit-text]");
  text.value = "Paint it blue";
  page.run('openEdit("user-t2")');
  assert.equal(page.run("editing.get('a').id"), "user-t1");
  assert.equal(page.run("toasts.join()"), "Send or cancel this message first.");
  const stopped = [];
  await el.fire("keydown", text, { key: "Escape", stopPropagation: () => stopped.push("here") });
  assert.deepEqual([page.run("editing.size"), stopped], [0, ["here"]]);
  page.run('openEdit("user-t1")');
  assert.equal(page.in("[data-edit-text]").value, "Paint it blue");
  await page.click(page.run("editing.get('a')").el, "[data-edit-cancel]");
  page.run('openEdit("user-t1")');
  assert.equal(page.in("[data-edit-text]").value, "user-t1", "Cancel drops it");
  await settle();
  // Enter sends, but not in the middle of a word that is put together.
  await page.run("editing.get('a')").el.fire("keydown", page.in("[data-edit-text]"), { key: "Enter", isComposing: true });
  await page.run("editing.get('a')").el.fire("keydown", page.in("[data-edit-text]"), { key: "Enter", shiftKey: true });
  assert.equal(page.posts().length, 0);
  await page.run("editing.get('a')").el.fire("keydown", page.in("[data-edit-text]"), { key: "Enter" });
  await settle();
  assert.equal(page.posts().length, 1);
});

test("the text of an edited message that was replaced elsewhere goes to the message box", async () => {
  const page = await openEditPage();
  page.run('openEdit("user-t2")');
  await settle();
  page.in("[data-edit-text]").value = "Paint it blue";
  page.run("Object.assign(editing.get('a'), { isPlan: true, pictures: ['p1.png'] })");
  page.messages = page.messages.slice(0, 2);
  page.show({});
  assert.equal(page.run("editing.size"), 0);
  assert.equal(page.element("composer-input").value, "Paint it blue");
  assert.match(page.run("toasts[0]"), /^The message that you were editing was replaced\./);
  assert.equal(page.run("boxPictures.get('a').map(({ name }) => name).join()"), "p1.png");
  assert.equal(page.run("plansFirst()"), true);
});

test("an edited message waits for the look at the files, and says so when there was none", async () => {
  let look;
  const page = await openEditPage((method) => method === "GET" && new Promise((done) => (look = done)));
  page.run('openEdit("user-t1")');
  const { el } = page.run("editing.get('a')");
  assert.equal(page.in("[data-go]").disabled, true);
  await el.fire("keydown", page.in("[data-edit-text]"), { key: "Enter" });
  assert.equal(page.posts().length, 0, "nobody has seen yet what happens to the files");
  look(lookedWith({ plan: agreedPlan({ notes: ["There may be <more> files."] }) }));
  await settle();
  assert.equal(page.in("[data-go]").disabled, false);
  assert.match(page.in("[data-edit-notes]").innerHTML, /cart\.js<\/b>\. There may be &lt;more&gt; files\./);
  await el.fire("keydown", page.in("[data-edit-text]"), { key: "Enter" });
  await settle();
  assert.deepEqual(page.posts()[0].body.files, { stamp: "s1", also: [] });

  const lost = await openEditPage((method) => method === "GET" && [500, { error: "No." }]);
  lost.run('openEdit("user-t1")');
  await settle();
  assert.match(lost.in("[data-edit-notes]").innerHTML, /The files stay as they are now\./);
  assert.equal(lost.in("[data-go]").disabled, false);
});

test("the button of an edited message says that it stops an answer that began since", async () => {
  const page = await openEditPage((method) => method === "GET" && lookedWith({ plan: agreedPlan() }));
  page.run('openEdit("user-t1")');
  await settle();
  assert.equal(page.in("[data-go]").textContent, "Send");
  // The service does not know of the new message yet.
  page.run('updateSessionPill("EXECUTING"); paintEdit(editing.get("a"))');
  await settle();
  assert.equal(page.in("[data-go]").textContent, "Stop and send");
  assert.match(page.in("[data-edit-notes]").innerHTML, /The running answer is stopped\./);
  await page.click(page.run("editing.get('a')").el, "[data-go]");
  await settle();
  const { stop, files } = page.posts()[0].body;
  assert.deepEqual([stop, files], [true, {}]);
});

test("a refused edit is told also when another chat is open by then", async () => {
  let refuse;
  const page = await openEditPage((method) => (method === "GET" ? lookedWith({ plan: agreedPlan() }) : new Promise((done) => (refuse = done))));
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  const sent = page.click(el, "[data-go]");
  await settle();
  page.run('state.activeThreadId = "b"');
  refuse([409, { error: "The answer was stopped, but nothing was sent." }]);
  await sent;
  assert.equal(page.run("toasts.join()"), "The answer was stopped, but nothing was sent.");
});

test("the look at the files is repeated after a visit to another chat", async () => {
  const other = { title: "Tests", is_here: false };
  const page = await openEditPage((method) => method === "GET" && lookedWith({ plan: agreedPlan({ blocked_by: [other] }) }));
  const timers = [];
  page.window.setTimeout = (run, ms) => (ms === page.run("RESTORE_AGAIN_MS") ? timers.push(run) : 0);
  page.run('openEdit("user-t1")');
  await settle();
  assert.equal(timers.length, 1);
  page.run('state.activeThreadId = "b"');
  timers[0]();
  page.run('state.activeThreadId = "a"; placeEdit()');
  assert.equal(timers.length, 2, "it asks again here");
  const looks = () => page.requests.filter(({ path, body }) => !body && path.includes("/correct")).length;
  const before = looks();
  timers[1]();
  await settle();
  assert.equal(looks(), before + 1);
});

test("files that all stay do not hold up the message that says so", async () => {
  const plan = agreedPlan({ files: [{ path: "a.js", does: "back", doubt: "It may be yours." }] });
  const page = await openEditPage((method) => method === "GET" && lookedWith({ plan }));
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-files-too]");
  assert.match(page.in("[data-edit-notes]").innerHTML, /aria-checked="true"[^]*1 file may hold other changes and stays as it is\./);
  await page.click(el, "[data-go]");
  await settle();
  assert.equal(page.posts()[0].body.files, null);
});

test("an edited message only makes a plan when its own switch is on", async () => {
  const page = await openEditPage((method) => method === "GET" && lookedWith());
  page.run('openEdit("user-t1")');
  await settle();
  assert.doesNotMatch(page.in("[data-edit-notes]").innerHTML, /Plan first/);
  page.run('closeEdit(editing.get("a")); state.planFirst = true; openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  assert.match(page.in("[data-edit-notes]").innerHTML, /aria-checked="true" aria-label="Plan first"[^]*This only makes a plan\./);
  await page.click(el, "[data-edit-plan]");
  assert.match(page.in("[data-edit-notes]").innerHTML, /aria-checked="false" aria-label="Plan first"[^]*The work begins at once\./);
  await page.click(el, "[data-edit-plan]");
  page.run("state.canPlan = false");
  await page.click(el, "[data-go]");
  assert.match(page.in("[data-edit-problem]").textContent, /or turn Plan first off\.$/);
  assert.equal(page.posts().length, 0);
  page.run("state.canPlan = true");
  await page.click(el, "[data-go]");
  await settle();
  assert.equal(page.posts()[0].body.plan_first, true);
});

test("the focus stays on the same button when its surroundings are drawn anew", () => {
  const { document, run, window } = openPage();
  const button = (step, disabled = false) => Object.assign(fakeElement(), { dataset: { versionStep: step }, disabled, focus: () => focused.push(step) });
  const focused = [];
  const old = button("1");
  document.activeElement = old;
  let buttons = [button("-1"), button("1")];
  window.box = { contains: (el) => el === old, querySelectorAll: () => buttons };
  run('writeHtml(box, "<p>1</p>")');
  buttons = [button("-1"), button("1", true)];
  run('writeHtml(box, "<p>2</p>")');
  assert.equal(focused.join(), "1,-1", "the next best when it is off now");
});

test("files can be restored when only a replaced message changed them", () => {
  const { run } = openPage();
  const why = (versions, at = 0) => run(`whyNotRestored(${at}, ${JSON.stringify({ messages: [
    { role: "user", message_id: "user-1", created_at: "2027-01-01T10:00:00Z" },
    { role: "assistant", message_id: "1", work: { files: 0, sight: "all" } },
    { role: "user", message_id: "user-3", created_at: "2027-01-01T12:00:00Z" },
    { role: "assistant", message_id: "3", work: { files: 0, sight: "all" } },
  ], versions, activeThread: {} })})`);
  assert.equal(why([]), "Git shows no changed files after this message.");
  assert.equal(why([{ set_aside_at: "2027-01-01T11:00:00Z" }]), "");
  assert.equal(why([{ set_aside_at: "2027-01-01T11:00:00Z" }], 2), "Git shows no changed files after this message.");
});

test("only an own message of a chat on this page can be edited", async () => {
  const page = await openEditPage();
  const can = (more) => page.run(`canEditMessage(${JSON.stringify({ message_id: "m", ...more })})`);
  assert.equal(can({}), true);
  assert.equal(can({ message_id: undefined }), false);
  assert.equal(can({ planning: { is: "started" } }), false);
  assert.equal(can({ planning: { is: "asked" } }), true);
  page.run("state.activeThread.source_agent = 'claude_remote'");
  assert.equal(can({}), false);
});

test("earlier versions are a line at the message, can be read, and can be used again", async () => {
  const at = "user-t2";
  const versions = [
    { id: "v1", at, messages: 2, set_aside_at: "2027-01-01T10:00:00Z" },
    { id: "v2", at, messages: 6, set_aside_at: "2027-01-01T11:00:00Z" },
  ];
  const earlier = [{ message_id: "e1", role: "user", content: "Paint <it> red" }, { message_id: "e2", role: "assistant", content: "It is red.", model_name: "Opus" }];
  const page = await openEditPage((method, path) => {
    if (path.includes("/restore")) return { ...agreedPlan(), stamp: path };
    return method === "GET" ? { version: versions[0], messages: earlier, ends: [] } : { status: "used" };
  });
  page.show({ versions: [versions[0]] });
  const line = page.run(`versionLines.get("${at}")`);
  assert.equal(line.el.parentElement, page.places.get(at));
  assert.match(line.el.innerHTML, /aria-expanded="false">Earlier version · 2 messages</);
  page.show({ versions });
  assert.match(line.el.innerHTML, />2 earlier versions</);
  await page.click(line.el, "[data-version-show]");
  await settle();
  assert.match(line.el.innerHTML, /2 of 2/);
  assert.match(line.el.innerHTML, /Paint &lt;it&gt; red/);
  assert.match(line.el.innerHTML, /<span>Opus<\/span>/);
  const drawn = [];
  page.window.noteDrawn = (html) => drawn.push(html);
  page.run("drawVersion = writeHtml; writeHtml = (el, html) => (noteDrawn(html), drawVersion(el, html))");
  await page.click(line.el, "[data-version-step]");
  await settle();
  assert.ok(drawn.length && drawn.every((html) => html.includes('aria-expanded="true"')), "closed in between, the button would lose the focus");
  assert.match(line.el.innerHTML, /1 of 2/);
  await page.click(line.el, "[data-go]");
  await settle();
  const [used] = page.posts();
  assert.equal(used.path, "/api/v1/threads/a/versions/v1/use");
  assert.match(used.body.files.stamp, /restore\?version=v1$/);
  assert.ok(page.run('announced.includes("This version is the chat now.")'));
  page.show({ versions: [] });
  assert.equal(page.run("versionLines.size"), 0);
});

test("an earlier version waits until the answer has ended", async () => {
  const versions = [{ id: "v1", at: "user-t2", messages: 2, set_aside_at: "2027-01-01T10:00:00Z" }];
  const page = await openEditPage((method, path) => path.includes("/versions/") && { version: versions[0], messages: [], ends: [] }, "EXECUTING");
  page.show({ versions }, "EXECUTING");
  const line = page.run('versionLines.get("user-t2")');
  await page.click(line.el, "[data-version-show]");
  await settle();
  assert.match(line.el.innerHTML, /Wait for the answer, or stop it first\..*data-go disabled/s);
  await page.click(line.el, "[data-go]");
  assert.equal(page.posts().length, 0);
  // The answer can have changed the files, so they are looked at once more before that.
  page.requests.length = 0;
  page.show({ versions });
  assert.match(line.el.innerHTML, /Looking at the files….*data-go disabled/s);
  await settle();
  assert.match(line.el.innerHTML, /data-go>Use this version/);
  assert.equal(page.requests.filter(({ path }) => path.includes("/restore?version=v1")).length, 1);
  page.show({ versions });
  await settle();
  assert.equal(page.requests.filter(({ path }) => path.includes("/restore?version=v1")).length, 1, "only once");
});

test("an open version looks again after files were restored", async () => {
  const versions = [{ id: "v1", at: "user-t2", messages: 2, set_aside_at: "2027-01-01T10:00:00Z" }];
  const page = await openEditPage((method, path) => path.includes("/versions/") && { version: versions[0], messages: [], ends: [] });
  page.show({ versions });
  await page.click(page.run('versionLines.get("user-t2")').el, "[data-version-show]");
  await settle();
  const looked = () => page.requests.filter(({ path }) => path.includes("/restore?version=v1")).length;
  assert.equal(looked(), 1);
  page.messages.push({ message_id: "restore-1", role: "assistant", content: "", work: { files: 2, sight: "all" } });
  for (const _ of [1, 2]) {
    page.show({ versions });
    await settle();
  }
  assert.equal(looked(), 2);
});

test("a refusal goes when the other chat is through", async () => {
  const words = "Another chat is working in this folder.";
  const versions = [{ id: "v1", at: "user-t2", messages: 2, set_aside_at: "2027-01-01T10:00:00Z" }];
  const tests = { title: "Tests", is_here: false, kind: "answer" };
  // The message is also corrected while its own answer runs, which then is in the list too.
  for (const own of [[], [{ title: "This", is_here: true, kind: "answer" }]]) {
    const isWorking = own.length > 0;
    let plan = agreedPlan({ blocked_by: [...own, tests] });
    const page = await openEditPage(
      (method, path) => {
        if (method === "POST") return [409, { error: words, code: "busy", plan }];
        if (path.includes("/restore")) return plan;
        return path.includes("/versions/") ? { version: versions[0], messages: [], ends: [] } : lookedWith({ plan, is_working: isWorking });
      },
      isWorking ? "EXECUTING" : "IDLE"
    );
    const timers = [];
    page.window.setTimeout = (run, ms) => timers.push({ run, ms });
    page.run('openEdit("user-t1")');
    const all = [page.run('editing.get("a")')];
    if (!isWorking) {
      page.show({ versions });
      all.push(page.run('versionLines.get("user-t2")'));
      await page.click(all[1].el, "[data-version-show]");
    }
    await settle();
    for (const { el } of all) await page.click(el, "[data-go]");
    const look = async () => {
      await settle();
      timers.splice(0).forEach(({ run, ms }) => ms === 2500 && run());
      await settle();
      return all.map(({ problem }) => problem);
    };
    assert.deepEqual([...(await look())], all.map(() => words));
    plan = agreedPlan({ blocked_by: own });
    assert.deepEqual([...(await look())], all.map(() => ""));
  }
});

test("why nothing was sent stays after the answer was stopped for it", async () => {
  const why = "The files were not restored, so nothing was sent.";
  const own = { title: "This", is_here: true, kind: "answer" };
  let isWorking = true;
  const page = await openEditPage((method) => {
    if (method === "GET") return lookedWith({ is_working: isWorking, plan: agreedPlan({ blocked_by: isWorking ? [own] : [] }) });
    isWorking = false;
    return [409, { error: why, code: "failed" }];
  }, "EXECUTING");
  page.run('openEdit("user-t1")');
  await settle();
  const edit = page.run('editing.get("a")');
  await page.click(edit.el, "[data-go]");
  page.show({});
  await settle();
  assert.equal(edit.look.plan.blocked_by.length, 0, "it looked again");
  assert.equal(edit.problem, why);
});

test("an open version looks again while another chat works with its files", async () => {
  const versions = [{ id: "v1", at: "user-t2", messages: 2, set_aside_at: "2027-01-01T10:00:00Z" }];
  const earlier = [{ message_id: "e1", role: "user", content: "Paint it red" }];
  let blockers = [{ title: "Tests", is_here: false }];
  const page = await openEditPage((method, path) => (path.includes("/restore") ? agreedPlan({ blocked_by: blockers }) : path.includes("/versions/") && { version: versions[0], messages: earlier, ends: [] }));
  const timers = [];
  page.window.setTimeout = (run, ms) => timers.push({ run, ms });
  page.show({ versions });
  const line = page.run('versionLines.get("user-t2")');
  await page.click(line.el, "[data-version-show]");
  await settle();
  assert.match(line.el.innerHTML, /<b>Tests<\/b> is working in this folder/);
  assert.match(line.el.innerHTML, /data-go>Use this version/, "the messages can go back without the files");
  const { messages } = line.look;
  blockers = [];
  timers.filter(({ ms }) => ms === 2500).at(-1).run();
  await settle();
  assert.match(line.el.innerHTML, /role="switch"/);
  assert.equal(line.look.messages, messages, "what the person reads stays where it is");
  timers.length = 0;
  page.show({ versions });
  assert.ok(!timers.some(({ ms }) => ms === 2500));
});

/* ---------- Two chats in one folder, and copies of a project ---------- */
const BUSY = { error: "Another chat is working in this folder.", code: "folder_busy", chats: [{ thread_id: "b", title: "Fix the <cart>", waits_for_answer: false }], can_copy: true, why_not: null };
const copyOf = (more) => ({ id: "c1", state: "ready", is_missing: false, can_come_back: true, branch: "mirk/paint-c1", work_dir: "C:/u/mirk-copies/c1/shop", files: 0, is_brought: false, both_versions: [], kept_until: null, ...more });

/** A chat of this computer whose service answers with `said`, by what was asked for last. */
async function openCopyPage(answer, thread = {}) {
  const page = openComposer((method, path, body) => {
    const what = path.match(/\/threads\/a(\/copy[^?]*|\/messages|\/restore|(?=\?|$))/)?.[1];
    const said = answer(method, what, body);
    if (said) return said;
    if (what === "/messages") return { status: "started", task_id: "t9", thread_id: "a", session_id: "s-a" };
    if (what === "/copy" && method === "GET") return { copy: copyOf(), can_copy: false, why_not: null };
    if (what === "" && method === "GET") return page.now;
    // The list knows the same.
    if (path.startsWith("/api/v1/threads?") && page.now) return { threads: [page.now.thread], total: 1 };
  });
  for (const id of ["folder-busy", "copy-row"]) withContents(page.element(id), page.document);
  page.element("folder-busy").hidden = page.element("copy-row").hidden = true;
  page.load = (more, state = "IDLE") => {
    const at = chat("a", state);
    page.now = { ...at, thread: { ...at.thread, folder: "shop", ...more } };
    page.run(`applyThreadPayload(${JSON.stringify(page.now)})`);
  };
  page.load(thread);
  page.run("toasts = []; showToast = (text) => toasts.push(text); announced = []; announce = (text) => announced.push(text); openModal = (el) => el.classList.add('is-open'); closeModal = (el) => el.classList.delete('is-open')");
  await settle();
  page.posts = (what) => page.requests.filter(({ path, body }) => body && path.includes(what));
  page.press = (id, name, data) => page.element(id).fire("click", { closest: (selector) => (selector === `[data-${name}]` ? { dataset: data } : null) });
  page.words = (id) => page.element(id).innerHTML.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim();
  return page;
}

test("another chat in the folder is a question, and the message waits in the box", async () => {
  let isBusy = true;
  const page = await openCopyPage((method, what, body) => {
    if (what === "/messages" && body.beside === "ask" && isBusy) return [409, BUSY];
  });
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  assert.equal(page.box.value, "Paint it red");
  assert.equal(page.run("toasts.join()"), "", "a question is no error");
  assert.equal(page.element("folder-busy").hidden, false);
  assert.match(page.words("folder-busy"), /^&quot;Fix the &lt;cart&gt;&quot; is working in this folder\. Wait Use a copy Send anyway$/);
  assert.match(page.run("announced.at(-1)"), /Wait, use a copy, or send anyway\?$/);
  assert.equal(page.run("state.messages.length"), 0);

  // Enter is Wait, and takes what is in the box by then.
  await page.write("Paint it green");
  await page.run("sendPrompt()");
  await settle();
  const sent = page.posts("/messages").map(({ body }) => [body.prompt, body.beside].join());
  assert.equal(sent.join(" | "), "Paint it red,ask | Paint it green,wait");
  assert.equal(page.element("folder-busy").hidden, true);
  assert.equal(page.box.value, "");
});

test("a copy is made from the question, and the message begins there", async () => {
  const copied = { ...chat("a", "IDLE").thread, folder: "shop", working_dir: "C:/u/mirk-copies/c1/shop", copy: { id: "c1", files: 0, is_brought: false } };
  let made;
  let hasCopy = false;
  const page = await openCopyPage((method, what, body) => {
    if (what === "/messages" && !hasCopy) return [409, BUSY];
    if (what === "/copy" && method === "POST") return new Promise((done) => (made = () => ((hasCopy = true), (page.now = { ...page.now, thread: copied }), done(copied))));
  });
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  const making = page.press("folder-busy", "folder-act", { folderAct: "copy" });
  await settle();
  assert.equal(page.words("folder-busy"), "Making a copy of the project… Your message is sent when it is ready.");
  await page.run("sendPrompt()");
  assert.equal(page.posts("/messages").length, 1, "Enter waits for the copy");
  made();
  await making;
  await settle();
  assert.equal(page.posts("/copy")[0].body.words, "Paint it red");
  assert.equal(page.posts("/messages").length, 2);
  assert.equal(page.element("crumb-folder-text").textContent, "shop · copy");
  assert.equal(page.element("folder-busy").hidden, true);
});

/** The question is open, and its copy is being made until `made` is called. */
async function makingCopy({ ask = "sendPrompt()", busy = BUSY } = {}) {
  let hasCopy = false;
  const page = await openCopyPage((method, what) => {
    if (what === "/messages" && !hasCopy) return [409, busy];
    if (what === "/copy" && method === "POST") return new Promise((done) => (page.made = () => {
      hasCopy = true;
      const thread = { ...page.now.thread, thread_id: "a", session_id: "s-a", copy: { id: "c1", files: 0, is_brought: false } };
      done(thread);
    }));
  });
  await page.write("Paint it red");
  await page.run(ask);
  await settle();
  page.box.focus = () => (page.hasFocus = true);
  page.making = page.press("folder-busy", "folder-act", { folderAct: "copy" });
  await settle();
  page.ready = async () => (page.made(), await page.making, await settle());
  return page;
}

test("what the person writes while the copy is made is not sent before Enter", async () => {
  const page = await makingCopy();
  assert.equal(page.hasFocus, true, "the button is gone");
  await page.write("Paint it red, and then");
  await page.ready();
  assert.equal(page.posts("/messages").length, 1);
  assert.equal(page.run("toasts.at(-1)"), "The copy is ready. Press Enter to send your message.");
  assert.equal(page.element("folder-busy").hidden, true);
  assert.equal(page.box.value, "Paint it red, and then");

  const sure = await makingCopy();
  await sure.write("Paint it green");
  await sure.run("sendPrompt()");
  assert.equal(sure.posts("/messages").length, 1);
  await sure.ready();
  assert.equal(sure.posts("/messages").at(-1).body.prompt, "Paint it green", "Enter counts when the copy is there");
});

test("a copy that is ready while another chat is open names its chat", async () => {
  const page = await makingCopy();
  page.run('state.activeThreadId = "b"');
  await page.ready();
  assert.equal(page.posts("/messages").length, 1);
  assert.equal(page.run("toasts.at(-1)"), '"Chat a": The copy is ready. Your message waits in this chat.');
  assert.equal(page.run("folderQuestions.size"), 0);

  const pressed = await makingCopy({ ask: 'sendPrompt({ prompt: "Run the tests" })' });
  pressed.run('state.activeThreadId = "b"');
  await pressed.ready();
  assert.equal(pressed.run("toasts.at(-1)"), '"Chat a": The copy is ready. Press the button in this chat again.');
});

test("comments that somebody still writes are not sent when the copy is ready", async () => {
  const write = (text) => `keepComments("a", { items: [{ key: "k1", path: "a.js", side: "new", from: 3, to: 3, quote: ["x"], text: "${text}" }] })`;
  const page = await makingCopy({ ask: `${write("Use a name")}; sendComments()` });
  page.run(write("Use a name that"));
  await page.ready();
  assert.equal(page.posts("/messages").length, 1);
  assert.equal(page.run("toasts.at(-1)"), "The copy is ready. Send your comments again.");
  assert.equal(page.run('writtenComments("a").length'), 1);

  const sure = await makingCopy({ ask: `${write("Use a name")}; sendComments()` });
  sure.run(write("Use a name that says it"));
  await sure.run("sendComments()");
  assert.equal(sure.posts("/messages").length, 1);
  await sure.ready();
  assert.match(sure.posts("/messages").at(-1).body.prompt, /Use a name that says it$/);

  // What is no part of the question does not take its place.
  const other = await makingCopy();
  await other.run('sendPrompt({ prompt: "Run the tests" })');
  assert.equal(other.run("toasts.at(-1)"), "Mirk is making the copy. Send this when it is ready.");
  const box = await makingCopy({ ask: 'sendPrompt({ prompt: "Run the tests" })' });
  await box.run("sendPrompt()");
  assert.equal(box.run("toasts.at(-1)"), "Mirk is making the copy. Send this when it is ready.");
  assert.equal(box.box.value, "Paint it red");
  await box.ready();
  assert.equal(box.posts("/messages").at(-1).body.prompt, "Run the tests");
});

test("the keyboard stays in the message box after an answer to the question", async () => {
  const page = await openCopyPage((method, what, body) => what === "/messages" && body.beside === "ask" && [409, BUSY]);
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  let focused = 0;
  page.box.focus = () => (focused += 1);
  await page.press("folder-busy", "folder-act", { folderAct: "wait" });
  assert.equal(focused, 1);
});

test("a question for a chat that is not open any more names that chat", async () => {
  let answer;
  const page = await openCopyPage((method, what) => what === "/messages" && new Promise((done) => (answer = done)));
  await page.write("Paint it red");
  const sending = page.run("sendPrompt()");
  await settle();
  page.run('state.activeThreadId = "b"');
  answer([409, BUSY]);
  await sending;
  assert.equal(page.run("toasts.at(-1)"), '"Chat a": Your message was not sent, because another chat is working in its folder. Open this chat to go on.');
});

test("the question says that an older copy cannot come back then", async () => {
  const page = await openCopyPage((method, what) => what === "/messages" && [409, { ...BUSY, removed_files: 5 }]);
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  assert.match(page.words("folder-busy"), /The removed copy has 5 files that are not in the project, and it cannot be put back once there is a new one\./);
});

test("the question says what a copy would end", async () => {
  const page = await openCopyPage((method, what) => what === "/messages" && [409, { ...BUSY, ends: ["npm run <dev>"] }]);
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  assert.match(page.element("folder-busy").innerHTML, /With a copy, what this chat left running ends: npm run &lt;dev&gt;\./);
});

test("a copy that cannot be made says why, and the other ways stay", async () => {
  const page = await openCopyPage((method, what) => {
    if (what === "/messages") return [409, BUSY];
    if (what === "/copy" && method === "POST") return [409, { code: "no_copy_here", error: "The project has no commit yet." }];
  });
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  await page.press("folder-busy", "folder-act", { folderAct: "copy" });
  await settle();
  assert.match(page.words("folder-busy"), /The project has no commit yet\. Wait Send anyway$/);
  assert.equal(page.box.value, "Paint it red");
});

test("the question names a chat that waits for an answer, and goes when the folder is free", async () => {
  const waits = { ...BUSY, can_copy: false, why_not: "The project has no commit yet.", chats: [{ ...BUSY.chats[0], waits_for_answer: true }] };
  const page = await openCopyPage((method, what) => what === "/messages" && [409, waits]);
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  assert.match(page.words("folder-busy"), /works in this folder and waits for your answer\. The project has no commit yet\. Open that chat Wait Send anyway$/);
  page.run('followFolderQuestions(); workingThreads = new Set(["b"]); followFolderQuestions()');
  assert.equal(page.element("folder-busy").hidden, false);
  page.run("workingThreads = new Set(); followFolderQuestions()");
  assert.equal(page.element("folder-busy").hidden, true);
  assert.equal(page.box.value, "Paint it red", "nothing is sent by itself");
});

test("a button that has to wait is not written into the box", async () => {
  const page = await openCopyPage((method, what, body) => what === "/messages" && body.beside === "ask" && [409, BUSY]);
  await page.run('sendPrompt({ prompt: "Run the tests", forceAutoFinish: true })');
  await settle();
  assert.equal(page.box.value, "");
  await page.press("folder-busy", "folder-act", { folderAct: "together" });
  await settle();
  const { prompt, beside, auto_finish: goesOn } = page.posts("/messages").at(-1).body;
  assert.deepEqual([prompt, beside, goesOn], ["Run the tests", "together", true]);
});

test("the row of a copy shows only what there is to do", async () => {
  let seen = copyOf();
  const page = await openCopyPage((method, what) => what === "/copy" && { copy: seen }, { copy: { id: "c1", files: 0, is_brought: false } });
  const row = async (more) => {
    seen = copyOf(more);
    await page.run('lookAtCopy("a")');
    await settle();
    return page.element("copy-row").hidden ? "" : page.words("copy-row");
  };
  assert.equal(await row(), "");
  assert.equal(await row({ files: 3 }), "Copy of shop · 3 files not in the project Add to the project");
  assert.equal(await row({ is_brought: true }), "Everything that Git sees is in the project. This chat still works in its copy. Remove the copy");
  assert.equal(await row({ files: 1, both_versions: ["a.js"] }), "1 file still has both versions of some lines. Let the chat join them");
  assert.equal(await row({ is_missing: true }), "The folder of this copy is gone. Mirk has its files from the last answer. Make it again Work in the project");
  assert.equal(await row({ is_missing: true, can_come_back: false }), "The folder of this copy is gone. Work in the project");
  assert.equal(await row({ unknown: "The project is not <there>." }), "Mirk cannot compare this copy with its project now. The project is not &lt;there&gt;. Look again");
  assert.equal(await row({ respelled: ["Button.tsx"] }), "1 name got other capital letters in this copy. Mirk does not change that in the project. Show");
  await row({ files: 3 });
  page.load({ copy: { id: "c1", files: 3, is_brought: false } }, "EXECUTING");
  assert.match(page.element("copy-row").innerHTML, /data-copy-act="add" disabled title="Wait until this answer has ended"/);
});

test("the work comes into the project after a look at the list", async () => {
  const files = [{ path: "src/cart.js", kind: "changed", is_joined: true }, { path: "new.js", kind: "new", is_joined: false }];
  let plan = { stamp: "s1", files, conflicts: [], kept: ["notes.md"], both_versions: [], left_out: [] };
  const page = await openCopyPage(
    (method, what, body) => {
      if (what === "/copy/plan") return plan;
      if (what === "/copy/add" && body.stamp === "s1") return [409, { code: "plan_changed", error: "Files changed in the meantime. This is the new list.", plan: (plan = { ...plan, stamp: "s2" }) }];
      if (what === "/copy/add") return { task: "restore-1", done: 2, deleted: 0, not_done: [] };
    },
    { copy: { id: "c1", files: 2, is_brought: false } }
  );
  await page.press("copy-row", "copy-act", { copyAct: "add" });
  assert.match(page.words("copy-body"), /^Comparing with the project…$/);
  await settle();
  assert.match(page.words("copy-body"), /These files change in shop \. Your own changes there stay, and nothing is committed\. src\/ cart\.js Joined with your own changes in the project new\.js new Your own changes in notes\.md are not in the copy any more\. They stay in the project\.$/);
  const go = page.element("copy-go");
  assert.equal(go.textContent, "Add 2 files");
  await go.fire("click", go);
  await settle();
  assert.match(page.words("copy-body"), /^Files changed in the meantime\. This is the new list\./);
  await go.fire("click", go);
  await settle();
  assert.equal(page.element("copy-backdrop").classList.contains("is-open"), false);
  assert.equal(page.run("toasts.at(-1)"), "2 files are in the project now. You can undo it at the end of the chat.");
});

test("lines that both sides changed are joined by the chat", async () => {
  const plan = { stamp: "s1", files: [], conflicts: [{ path: "cart.js", is_whole: false }, { path: "logo.png", is_whole: true }], kept: [], both_versions: [], left_out: [] };
  const page = await openCopyPage(
    (method, what) => {
      if (what === "/copy/plan") return plan;
      if (what === "/copy/join") return { message: "Join cart.js." };
    },
    { copy: { id: "c1", files: 2, is_brought: false } }
  );
  await page.press("copy-row", "copy-act", { copyAct: "add" });
  await settle();
  assert.equal(page.element("copy-title").textContent, "Changed in both places");
  assert.match(page.words("copy-body"), /cart\.js logo\.png It cannot be joined line by line\./);
  const go = page.element("copy-go");
  await go.fire("click", go);
  await settle();
  assert.equal(page.posts("/copy/join")[0].body.stamp, "s1");
  assert.equal(page.posts("/messages")[0].body.prompt, "Join cart.js.");
});

test("the message about both versions is not lost when it cannot be sent at once", async () => {
  const plan = { stamp: "s1", files: [], conflicts: [{ path: "cart.js", is_whole: false }], kept: [], both_versions: [], left_out: [] };
  const page = await openCopyPage(
    (method, what) => {
      if (what === "/copy/plan") return plan;
      if (what === "/copy/join") return { message: "Join cart.js." };
      if (what === "/messages") return [409, BUSY];
    },
    { copy: { id: "c1", files: 2, is_brought: false } }
  );
  await page.press("copy-row", "copy-act", { copyAct: "add" });
  await settle();
  const go = page.element("copy-go");
  await go.fire("click", go);
  await settle();
  assert.equal(page.element("folder-busy").hidden, false);
  assert.equal(page.box.value, "Join cart.js.", "the button that did it does not come back");
});

test("a copy that cannot be compared says so before it goes", async () => {
  const losing = { files: [], only_here: [], ends: [], unknown: "fatal: not a <git> repository" };
  const page = await openCopyPage((method, what) => what === "/copy/remove" && [409, { code: "would_lose", error: "Mirk cannot compare this copy.", losing }], { copy: { id: "c1", files: 0, is_brought: true } });
  page.run("spoken = 0; sayCopySheet = () => ++spoken");
  await page.press("copy-row", "copy-act", { copyAct: "remove" });
  await settle();
  assert.equal(page.run("spoken"), 1, "the focus is on a button, so the words are read out");
  assert.match(page.element("copy-body").innerHTML, /does not know what is only in there\. The chat goes on in the project\..*fatal: not a &lt;git&gt; repository/s);
  assert.match(page.element("copy-safe").textContent, /for 30 days/);

  // Nothing is lost, but something ends.
  page.run('openCopySheet("remove", { losing: { files: [], only_here: [], ends: ["npm run dev"], unknown: null } })');
  assert.equal(page.words("copy-body"), "The chat goes on in the project. This ends: npm run dev.");
  assert.match(page.element("copy-safe").textContent, /for 2 days/);
});

test("the folder of a copy that is gone can be made again from the dialog", async () => {
  let more = { is_missing: true };
  const page = await openCopyPage((method, what) => what === "/copy" && method === "GET" && { copy: copyOf(more), can_copy: false, why_not: null }, { copy: { id: "c1", files: 3, is_brought: false } });
  const open = async () => {
    await page.element("crumb-folder-text").fire("click");
    await settle();
    return [page.words("copy-body"), ...["copy-go", "copy-other"].map((id) => !page.element(id).hidden && page.element(id).textContent)].join("|");
  };
  assert.equal(await open(), "In its own copy of shop , but the folder of this copy is gone. Mirk has its files from the last answer.|Make it again|Work in the project");
  more = { is_missing: true, can_come_back: false };
  assert.equal(await open(), "In its own copy of shop , but the folder of this copy is gone.|Work in the project|false");
  more = { files: 3, unknown: "The project is not where it was." };
  assert.match(await open(), /^In its own copy of shop \. Mirk cannot compare it with the project now\. The project is not where it was\. C:.*\|Remove the copy\|false$/);
  more = { respelled: ["Button.tsx"] };
  assert.match(await open(), /All files that Git sees are in the project\. Only capital letters .* with git mv: Button\.tsx\..*\|Remove the copy\|false$/);
  // The row knows what the dialog saw.
  page.run("closeCopySheet()");
  assert.match(page.words("copy-row"), /^1 name got other capital letters/);
  more = {};
  assert.match(await open(), /Git sees nothing in it that is not in the project\./);
  assert.equal(page.element("copy-row").hidden, true);
});

test("looking again at a copy tells that it is looked at", async () => {
  let looked = null;
  const more = { unknown: "The project is not there." };
  const page = await openCopyPage((method, what) => what === "/copy" && (looked ? new Promise((done) => looked.push(done)) : { copy: copyOf(more) }), { copy: { id: "c1", files: 3, is_brought: false } });
  await page.run('lookAtCopy("a")');
  assert.match(page.words("copy-row"), /^Mirk cannot compare/);
  looked = [];
  page.press("copy-row", "copy-act", { copyAct: "look" });
  await settle();
  assert.equal(page.words("copy-row"), "Comparing with the project…");
  assert.equal(page.run("announced.at(-1)"), "Comparing with the project…");
  looked.forEach((done) => done({ copy: copyOf({ files: 3 }) }));
  await settle();
  assert.equal(page.words("copy-row"), "Copy of shop · 3 files not in the project Add to the project");
});

test("a chat that works in another folder is not asked about the old one any more", async () => {
  const page = await openCopyPage((method, what) => what === "/messages" && [409, BUSY]);
  await page.write("Paint it red");
  await page.run("sendPrompt()");
  await settle();
  assert.equal(page.element("folder-busy").hidden, false);
  // A copy is made from the dialog, and not from the question.
  page.run(`dropped = 0; editing.set("a", { question: { drop: () => ++dropped } }); noteMoved({ ...state.activeThread, copy: { id: "c1", files: 0, is_brought: false } })`);
  assert.equal(page.element("folder-busy").hidden, true);
  assert.equal(page.run("folderQuestions.size + dropped"), 1);
  assert.equal(page.box.value, "Paint it red");
  page.run('editing.clear(); folderQuestions.set("b", { isMaking: true, drop: () => ++dropped }); noteMoved({ thread_id: "b" })');
  assert.equal(page.run("dropped"), 1, "the message is sent when the copy is ready");
});

test("a plan does not begin in the project while its copy is made", async () => {
  const page = await makingCopy();
  page.run('state.planFirst = true; startPlan("m-1")');
  await settle();
  assert.equal(page.posts("/messages").length, 1);
  assert.equal(page.run("state.planFirst"), true);
  assert.notEqual(page.run("announced.at(-1)"), "The plan is started.");
});

test("only chats that work in a folder of this computer have copies and files to restore", async () => {
  const page = await openCopyPage(() => null);
  const can = (more) => page.run(`canWorkInCopy({ thread_id: "a", ...${JSON.stringify(more)} })`);
  // A session that is also in the Remote tab runs here.
  assert.deepEqual([{}, { remote: true }, { computer: "box" }, { origin: "cloud" }, { source_agent: "claude_remote" }].map(can), [true, true, false, false, false]);
  const why = (more) => page.run(`whyNotRestored(0, { messages: [], activeThread: ${JSON.stringify(more)} })`);
  assert.match(why({ origin: "cloud" }), /only in projects on this computer/);
  assert.doesNotMatch(why({ remote: true }), /only in projects on this computer/);
});

test("a file that takes out lines of the person says so before it is added", async () => {
  const files = [{ path: "cart.js", kind: "changed", is_joined: false, takes_out: true }, { path: "new.js", kind: "new", is_joined: false, takes_out: false }];
  const plan = { stamp: "s1", files, conflicts: [], kept: [], both_versions: [], left_out: [] };
  const page = await openCopyPage((method, what) => what === "/copy/plan" && plan, { copy: { id: "c1", files: 2, is_brought: false } });
  await page.press("copy-row", "copy-act", { copyAct: "add" });
  await settle();
  assert.match(page.words("copy-body"), /Your other changes there stay, and nothing is committed\. cart\.js Takes back changes of yours that were not committed when they came into the copy new\.js new$/);
});

test("the question about a deleted chat takes the place of no other", async () => {
  const losing = { files: ["cart.js"], only_here: [], ends: [] };
  const page = await openCopyPage((method, what) => method === "DELETE" && what === "" && [409, { code: "would_lose", error: "Some files are only in this copy.", losing }], { copy: { id: "c1", files: 1, is_brought: false } });
  const del = () => {
    const button = withContents(fakeElement(), page.document);
    button.getAttribute = () => "a";
    page.window.gone = button;
    page.run("keepPlaceInList = () => () => {}; deleteChat(gone)");
    return settle();
  };
  page.run('state.threads[0].title = "Roses"');
  await del();
  assert.equal(page.element("copy-title").textContent, "Delete “Roses” and its copy");
  page.run('closeCopySheet(); openCopySheet("remove", { losing: { files: ["other.js"], only_here: [], ends: [] } })');
  await del();
  assert.equal(page.element("copy-title").textContent, "Remove the copy");
  assert.match(page.run("toasts.at(-1)"), /“Roses” was not deleted/);
});

test("a chat is not deleted with its copy before the person knows what goes", async () => {
  const page = await openCopyPage(() => null);
  const open = (losing) => {
    page.run(`openCopySheet("delete", { losing: ${JSON.stringify({ files: [], only_here: [], ends: [], ...losing })} })`);
    return [page.words("copy-body"), page.element("copy-safe").textContent].join("|");
  };
  assert.equal(open({ files: ["cart.js"] }), "Once the chat is deleted, Mirk cannot bring these files back. 1 file is not in the project cart.js|The folder of the copy stays in mirk-copies/.trash in your home folder for 30 days.");
  assert.equal(open({ gone: "The folder is gone, but Mirk still has its files." }), "The folder is gone, but Mirk still has its files. Once the chat is deleted, Mirk cannot bring them back.|");
  assert.match(open({ respelled: ["Button.tsx"] }), /Names with other capital letters Button\.tsx\|/);
});

test("while Mirk works on a copy, its dialog can be closed but not cancelled", async () => {
  let removed;
  const page = await openCopyPage((method, what) => what === "/copy/remove" && new Promise((done) => (removed = done)), { copy: { id: "c1", files: 3, is_brought: false } });
  page.run('openCopySheet("remove", { losing: { files: ["cart.js"], only_here: [], ends: [] } })');
  const going = page.element("copy-go").fire("click", page.element("copy-go"));
  await settle();
  assert.equal(page.element("copy-cancel").disabled, true);
  removed([409, { code: "in_use", error: "Another program still uses the folder." }]);
  await going;
  await settle();
  assert.equal(page.element("copy-cancel").disabled, false);
  assert.equal(page.element("copy-problem").textContent, "Another program still uses the folder.");

  // The question about another chat stays when the open one is loaded anew.
  page.run('openCopySheet("delete", { threadId: "b", losing: { files: ["x.js"], only_here: [], ends: [] } })');
  page.load({ copy: { id: "c1", files: 3, is_brought: false } });
  assert.equal(page.run("isCopySheetOpen()"), true);
});

test("a chat whose files Mirk only moved has no news", async () => {
  const page = await openCopyPage(() => null);
  page.run('told = []; tellNews = (thread, text) => told.push(text); askAttention = () => told.push("!"); state.threads = [{ thread_id: "b", session_id: "s-b" }]; noteWorkingSessions(["s-b"]); noteWorkingSessions([], { session_id: "s-b", state: "IDLE" })');
  assert.equal(page.run("told.length"), 0);
  page.run('noteWorkingSessions(["s-b"]); noteWorkingSessions([], { session_id: "s-b", state: "COMPLETED" })');
  assert.equal(page.run("told.join()"), "!,Finished");
});

test("a copy with work that is nowhere else goes only after a look at it", async () => {
  const losing = { files: ["cart.js"], only_here: [".env.local"], ends: ["npm run dev"] };
  const page = await openCopyPage(
    (method, what, body) => {
      if (what === "/copy/remove" && body.sure) return (page.now = { ...page.now, thread: { ...page.now.thread, copy: undefined } }).thread;
      if (what === "/copy/remove") return [409, { code: "would_lose", error: "Some files are only in this copy.", losing }];
    },
    { copy: { id: "c1", files: 0, is_brought: true } }
  );
  await page.press("copy-row", "copy-act", { copyAct: "remove" });
  await settle();
  assert.match(page.words("copy-body"), /1 file is not in the project cart\.js Only in this copy, and not seen by Git \.env\.local This ends: npm run dev\.$/);
  const go = page.element("copy-go");
  await go.fire("click", go);
  await settle();
  assert.equal(page.run("toasts.at(-1)"), "This chat works in the project again.");
  assert.equal(page.element("crumb-folder-text").textContent, "shop");
  assert.equal(page.element("copy-row").hidden, true);
});

test("the project name shows where the chat works, and a removed copy can come back from there", async () => {
  let where = { copy: null, can_copy: true, why_not: null };
  const page = await openCopyPage((method, what) => what === "/copy" && method === "GET" && where);
  const name = page.element("crumb-folder-text");
  assert.equal(name.disabled, false);
  const open = async () => {
    await name.fire("click");
    await settle();
    const buttons = ["copy-go", "copy-other"].map((id) => page.element(id)).filter((btn) => !btn.hidden);
    return [page.words("copy-body"), buttons.map((btn) => btn.textContent).join()];
  };
  const [words, buttons] = await open();
  assert.match(words, /^In shop itself\. In a copy, this chat and other chats do not change the same files\./);
  assert.equal(buttons, "Use a copy");
  page.run("closeCopySheet()");
  where = { copy: copyOf({ state: "removed", files: 2, kept_until: "2027-01-31T10:00:00Z" }), can_copy: true, why_not: null };
  const [later, both] = await open();
  assert.match(later, /It had a copy, which was removed with 2 files that are not in the project\. Mirk keeps it until January 31\. The removed copy has 2 files .* cannot be put back once there is a new one\./);
  assert.equal(both, "Put the copy back,Use a new copy");
  page.load({ computer: "box" });
  assert.equal(name.disabled, true, "a project of another computer has no copies here");
});

test("a corrected message asks in its own box, before anything is stopped", async () => {
  let asks = true;
  const page = await openEditPage((method, path, body) => {
    if (method === "POST" && path.includes("/correct") && asks && body.beside === "ask") return [409, BUSY];
    return method === "GET" && lookedWith({ plan: null });
  });
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-go]");
  await settle();
  assert.match(page.in("[data-edit-folder]").innerHTML, /is working in this folder\./);
  assert.equal(page.in("[data-edit-problem]").textContent, "");
  el.fire("click", { closest: (selector) => (selector === "[data-folder-act]" ? { dataset: { folderAct: "wait" } } : null) });
  await settle();
  assert.equal(page.posts().map(({ body }) => body.beside).join(), "ask,wait");
  assert.equal(page.run("editing.size"), 0);
});

test("a correction that is closed while its copy is made is not sent", async () => {
  let made;
  const page = await openEditPage((method, path) => {
    if (method === "POST" && path.includes("/correct")) return [409, BUSY];
    return method === "GET" && lookedWith({ plan: null });
  });
  page.run("askAboutCopy = (id, what, body) => (body ? new Promise((done) => (madeCopy = done)) : Promise.resolve({}))");
  page.run('openEdit("user-t1")');
  await settle();
  const { el } = page.run("editing.get('a')");
  await page.click(el, "[data-go]");
  await settle();
  const making = el.fire("click", { closest: (selector) => (selector === "[data-folder-act]" ? { dataset: { folderAct: "copy" } } : null) });
  await settle();
  assert.match(page.in("[data-edit-folder]").innerHTML, /Your message is sent when it is ready\./);
  page.run("closeEdit(editing.get('a'))");
  page.run('madeCopy({ done: { thread_id: "x" } })');
  await making;
  await settle();
  assert.equal(page.posts().length, 1);
  assert.equal(page.run("toasts.at(-1)"), "The copy is ready.");
});

test("the buttons of Restore files are connected, and Escape closes the dialogs", async () => {
  const page = openComposer((method, path, body) => path.includes("/restore") && (body ? { task: "restore-2", done: 1, not_done: [], undone: "restore-1" } : RESTORE));
  const heard = [];
  page.document.addEventListener = (type, does) => type === "click" && heard.push(does);
  const escape = () => page.window.fire("keydown", { key: "Escape", target: page.box, preventDefault() {} });
  page.run("toasts = []; showToast = (text) => toasts.push(text); openModal = (el) => el.classList.add('is-open'); closeModal = (el) => el.classList.delete('is-open'); initRestore()");
  const press = (what, dataset) => {
    const btn = { dataset, title: "Why not", getAttribute: () => null, disabled: false };
    heard.forEach((does) => does({ target: { closest: (selector) => (selector === `[${what}]` ? btn : null) } }));
    return btn;
  };
  press("data-restore", { restore: "user-t1" });
  await settle();
  assert.equal(page.run("isRestoreOpen()"), true);
  assert.equal(page.run("JSON.stringify(restoring.at)"), '{"message":"user-t1"}');
  escape();
  assert.equal(page.run("isRestoreOpen()"), false);
  press("data-restore-rest", { restoreRest: "user-t2" });
  await settle();
  assert.equal(page.run("JSON.stringify(restoring.at)"), '{"message":"user-t2"}');
  page.run("closeRestore()");

  const undo = press("data-restore-undo", { restoreUndo: "restore-1" });
  assert.equal(undo.disabled, true, "a second click does nothing");
  await settle();
  const { body } = page.requests.findLast(({ path, body }) => body && path.includes("/restore"));
  assert.deepEqual(body, { undo: "restore-1", only_if_clean: true });
  assert.equal(undo.disabled, false);

  // Another button of the dialog looks again.
  const before = page.requests.length;
  press("data-restore", { restore: "user-t1" });
  await settle();
  page.element("restore-body").fire("click", { closest: (selector) => (selector === "[data-restore-act]" ? { dataset: { restoreAct: "stop", thread: "a", task: "" } } : null) });
  await settle();
  assert.ok(page.requests.slice(before).filter(({ path }) => path.includes("/restore")).length >= 2);
  escape();

  page.run('openCopySheet("where")');
  assert.equal(page.run("isCopySheetOpen()"), true);
  escape();
  assert.equal(page.run("isCopySheetOpen()"), false);
});

/** The list with its pinned chats. `pins`: since when each one is pinned; the daemon keeps it. */
function openPins(chats, pins, sessions = []) {
  const all = () => chats.map((t) => ({ ...t, pinned_at: pins[t.thread_id] }));
  const page = openLivePage((method, path, body) => {
    if (path === "/api/v1/pins") {
      body.threads.forEach((id) => (body.pinned ? (pins[id] ||= `2026-12-31T1${Object.keys(pins).length}:00:00Z`) : delete pins[id]));
      return [204, undefined];
    }
    if (path === "/api/v1/folders") return { folders: [{ folder_name: "demo", working_dir: "C:\\work\\demo", chat_count: 3 }] };
    if (path === LIST) return listed(sessions);
    if (path.includes("pinned=true")) return { threads: all().filter((t) => t.pinned_at) };
    if (path.includes("origin=remote")) return { threads: all().filter((t) => t.remote) };
    if (path.includes("folder=")) return { threads: all(), total: chats.length };
    // These two are too old for the first page of everything.
    if (path.startsWith("/api/v1/threads?")) return { threads: chats.filter((t) => !t.thread_id.startsWith("old")), total: chats.length };
  });
  page.window.Response = class extends Response {
    constructor(text, { status = 200 } = {}) {
      super(status === 204 ? null : text, { status });
    }
  };
  page.run('state.activeThread = null; state.activeThreadId = "main"; state.historyTab = "local"');
  page.load = () => page.run("loadFoldersAndThreads(false)");
  page.top = () => {
    const group = page.list.querySelector('[data-remote-group="pinned"]');
    return group ? group.querySelectorAll(".thread-select-btn").map((row) => row.dataset.openThread || row.dataset.remoteId) : [];
  };
  page.pinned = () => page.asked("/api/v1/pins").map(({ body }) => body);
  return page;
}

test("a pinned chat stands at the top, whatever tool it is from and however old it is", async () => {
  const chats = [
    ...FAMILY,
    local("old-codex", "01", { source_agent: "codex_cli", folder: "garden" }),
    local("old-gemini", "02", { source_agent: "gemini_cli" }),
  ];
  const pins = { "old-codex": "2026-12-30T10:00:00Z", fork: "2026-12-29T10:00:00Z" };
  const page = openPins(chats, pins);
  await page.load();
  assert.deepEqual(page.top(), ["main", "old-codex"], "in the order in which they were pinned");
  const group = page.list.querySelector('[data-remote-group="pinned"]');
  assert.match(page.list.innerHTML, /Pinned <span class="folder-count">2</);
  assert.ok(page.list.innerHTML.indexOf("pinned-title") < page.list.innerHTML.indexOf("data-folder-group"));
  assert.match(rowOf(page.list.innerHTML, "old-codex"), /garden/, "its project is not above it any more");
  const inProject = () => page.list.querySelector('[data-folder-group="demo"]').querySelectorAll("[data-open-thread]").map((row) => row.dataset.openThread);
  assert.deepEqual(inProject(), ["alone"], "each chat only once");
  assert.ok(group.querySelector('[data-pin-row="main"]').classList.contains("is-pinned"));
  assert.match(page.list.innerHTML, /data-pin-row="alone" aria-label="Pin chat: Chat alone" title="Pin chat"/);

  await page.click('[data-pin-row="alone"]');
  assert.deepEqual(page.pinned().at(-1), { threads: ["alone"], pinned: true });
  assert.deepEqual(page.top(), ["main", "old-codex", "alone"], "a new one comes to the end, so the others keep their place");
  assert.match(page.element("mirk-toast").textContent, /Pinned “Chat alone”/);
  assert.deepEqual(inProject(), []);
  assert.match(page.list.querySelector('[data-folder-group="demo"]') && page.list.innerHTML, /Its chats are pinned|older chat|Show \d+ chat/);

  // The branch was pinned, and the chat stands there with everything under it.
  await page.click('[data-pin-row="main"]');
  assert.deepEqual(page.pinned().at(-1), { threads: ["main", "fork"], pinned: false });
  assert.deepEqual(page.top(), ["old-codex", "alone"]);
  assert.ok(inProject().includes("main"));
});

test("a project in the narrow rail opens its newest chat, also when an older one is pinned", async () => {
  const page = openPins([local("old-1", "01"), local("old-2", "02"), local("old-3", "03")], { "old-1": "2026-12-30T10:00:00Z" });
  await page.load();
  page.run("globalThis.shown = []; showThread = async (id) => shown.push(id)");
  const button = Object.assign(fakeElement(), { getAttribute: () => "demo" });
  button.closest = (selector) => (selector === "[data-rail-folder]" ? button : null);
  await page.element("rail-folders-stack").fire("click", button);
  assert.equal(page.run("shown.join()"), "old-3");
});

test("a chat that is in no list any more without its pin is named, and the keyboard keeps its place", async () => {
  const page = openPins([...FAMILY, local("old-gate", "01", { title: "Garden gate" })], {});
  await page.load();
  const pin = (isPinned) => page.run(`pinChat({ threadId: "old-gate" }, ${isPinned})`);
  await pin(true);
  assert.match(page.element("mirk-toast").textContent, /^Pinned “Garden gate”/);
  await pin(false);
  assert.match(page.element("mirk-toast").textContent, /^Unpinned “Garden gate”/);
  await pin(true);
  page.run("globalThis.gave = 0; keepPlaceInList = () => () => (gave += 1)");
  await page.click('[data-pin-row="old-gate"]');
  assert.deepEqual([page.top(), page.run("gave")], [[], 1]);
});

test("a search goes through the pinned chats too, and the archive has none", async () => {
  const chats = [...FAMILY, local("old-rose", "01", { title: "Roses" }), local("away", "03", { archived: true })];
  const page = openPins(chats, { "old-rose": "2026-12-30T10:00:00Z", alone: "2026-12-30T11:00:00Z" });
  await page.load();
  assert.deepEqual(page.top(), ["old-rose", "alone"]);
  page.run('state.searchQuery = "roses"; renderFolderTree()');
  assert.deepEqual(page.top(), ["old-rose"]);
  page.run('state.searchQuery = ""; archive.open = true; renderFolderTree()');
  assert.equal(page.list.querySelector('[data-pin-row="away"]'), null);
});

test("a remote session can be pinned before it is a chat of Mirk", async () => {
  const sessions = [cloudSession("new"), cloudSession("busy", { state: "working" }), cloudSession("gone", { state: "archived" })];
  const page = openPins([local("phone", "20", { remote: true })], { phone: "2026-12-30T10:00:00Z" }, sessions);
  await page.load();
  page.run('state.historyTab = "remote"');
  await page.run("loadRemoteSessions()");
  assert.deepEqual(page.top(), ["phone"]);
  await page.click('[data-pin-row="busy"]');
  assert.deepEqual(page.pinned(), [{ threads: [], pinned: true, session: "busy" }]);
  assert.deepEqual(page.top(), ["phone", "busy"]);
  const working = page.list.querySelector('[data-remote-group="working"]');
  assert.ok(!working?.querySelector('[data-remote-id="busy"]'), "only once");
  assert.equal(page.run('remoteRows().find((row) => row.remoteId === "gone").pinned'), undefined, "its tool has put it away");
  await page.click('[data-pin-row="busy"]');
  assert.deepEqual(page.pinned().at(-1), { threads: [], pinned: false, session: "busy" });
  assert.deepEqual(page.top(), ["phone"]);
});

test("in Remote a pin is shown where the chat is, also when it is put away here", async () => {
  const sessions = [
    cloudSession("s-old", { thread_id: "old" }),
    cloudSession("s-now", { thread_id: "now" }),
    cloudSession("s-part", { thread_id: "nowhere", same_as: "whole" }),
  ];
  const chats = [
    local("old", "19", { remote: true, main_id: "now", part: "earlier" }),
    local("now", "20", { remote: true }),
    local("away", "18", { remote: true, archived: true }),
    local("whole", "17"),
  ];
  const page = openPins(chats, { old: "2026-12-30T10:00:00Z", now: "2026-12-30T10:00:00Z", away: "2026-12-30T11:00:00Z" }, sessions);
  await page.load();
  page.run('state.historyTab = "remote"');
  await page.run("loadRemoteSessions()");
  assert.deepEqual(page.top(), ["s-now", "away"]);
  const pinned = (id) => page.run(`remoteRows().find((row) => row.threadId === "${id}").pinned`);
  assert.equal(pinned("old"), undefined, "it is the same chat, which stands there once");

  // No list has the chat of this one: a newer one holds everything of it, and has the pin.
  assert.equal(pinned("nowhere"), false);
  await page.click('[data-pin-row="nowhere"]');
  assert.deepEqual(page.pinned().at(-1), { threads: ["whole"], pinned: true });
  assert.equal(pinned("nowhere"), true);
  await page.click('[data-pin-row="nowhere"]');
  assert.deepEqual(page.pinned().at(-1), { threads: ["whole"], pinned: false });
  assert.equal(pinned("nowhere"), false);
});

test("in Remote a pinned chat stands there once, and the tab counts it wherever it came from", async () => {
  const sessions = [
    cloudSession("s-1", { thread_id: "c-1", same_as: "whole" }),
    cloudSession("s-2", { thread_id: "c-2", same_as: "whole" }),
    cloudSession("s-3", { thread_id: "now" }),
    cloudSession("s-4", { thread_id: "before", earlier: true }),
  ];
  const chats = [local("now", "20", { remote: true }), local("before", "10", { remote: true }), local("whole", "17")];
  const page = openPins(chats, { whole: "2026-12-30T10:00:00Z" }, sessions);
  await page.load();
  page.run('state.historyTab = "remote"');
  await page.run("loadRemoteSessions()");
  assert.deepEqual(page.top(), ["s-1"]);
  assert.match(page.list.innerHTML, /Pinned <span class="folder-count">1</);

  const counted = () => page.run("historyTabCounts().remote");
  const ofEarlier = page.run('remoteRows().filter((row) => row.group === "earlier").map((row) => row.threadId).join()');
  assert.equal(ofEarlier, "before");
  const before = counted();
  await page.run('pinChat({ threadId: "before" }, true)');
  assert.deepEqual([page.top().at(-1), counted()], ["s-4", before + 1]);
});

test("a search that only finds the project offers its chats", async () => {
  const page = openPins([local("old-one", "01", { folder: "garden" })], {});
  const { fetch } = page.window;
  const folders = { folders: [{ folder_name: "garden", working_dir: "C:\\work\\garden", chat_count: 4 }] };
  page.window.fetch = (path, options) => (path.endsWith("/folders") ? new Response(JSON.stringify(folders)) : fetch(path, options));
  await page.load();
  page.run('state.searchQuery = "garden"; renderFolderTree()');
  assert.match(page.list.innerHTML, /Show 4 chats/);
  assert.doesNotMatch(page.list.innerHTML, /Its chats are pinned/);
});

test("a chat that could not be pinned says so and stays where it is", async () => {
  const page = openPins(FAMILY, {});
  await page.load();
  const { fetch } = page.window;
  page.window.fetch = (path, options) => (path.endsWith("/pins") ? new Response('{"error":"Thread not found"}', { status: 404 }) : fetch(path, options));
  await page.click('[data-pin-row="alone"]');
  assert.match(page.element("mirk-toast").textContent, /Thread not found|Could not pin/);
  assert.deepEqual(page.top(), []);
});

/** The menu of the right button. `open(target)` returns what stands there. */
function withMenu(page) {
  const box = withContents(fakeElement(), page.document);
  let passedOn = 0;
  box.focus = () => (page.document.activeElement = box);
  page.document.createElement = () => box;
  const labels = () => [...box.querySelectorAll(".app-menu-item")].map((_, nr) => page.run(`appMenu.items[${nr}].label`));
  const items = () => (page.run("isMenuOpen()") ? labels() : null);
  const open = async (target, more) => {
    let isStopped = false;
    const preventDefault = () => (isStopped = true);
    await page.document.fire("contextmenu", target, { button: 2, pointerType: "mouse", clientX: 50, clientY: 60, ...more, preventDefault });
    return { isStopped, items: items() };
  };
  const take = async (label) => {
    let isStopped = false;
    await box.fire("click", box.querySelector(`[data-menu-item="${labels().indexOf(label)}"]`), { stopPropagation: () => (isStopped = true) });
    if (!isStopped) passedOn += 1;
    assert.equal(passedOn, 0, "the page does not take it for a click elsewhere");
  };
  const key = (name, more) => page.run("keyInMenu")({ key: name, preventDefault() {}, stopImmediatePropagation() {}, ...more });
  return { box, open, take, key, items };
}

test("the right button shows what Mirk can do with a chat, and nothing of the browser", async () => {
  const page = openPins(FAMILY, {});
  await page.load();
  const menu = withMenu(page);
  const row = () => page.list.querySelector('[data-open-thread="alone"]');
  assert.deepEqual(await menu.open(row()), { isStopped: true, items: ["Open", "Pin to the top", "Rename", "Archive", "Delete"] });
  assert.equal(menu.box.style.left, "50px");
  await menu.take("Pin to the top");
  assert.equal(menu.items(), null);
  await settle();
  assert.deepEqual(page.top(), ["alone"]);
  assert.equal((await menu.open(row())).items[1], "Unpin");

  // Deleting is asked about in the menu, and the second half of a double click is no answer.
  await menu.take("Delete");
  assert.match(menu.box.querySelector(".is-armed").innerHTML + menu.box.innerHTML, /Delete/);
  assert.equal(menu.box.querySelector(".is-armed").querySelector(".app-menu-label").textContent, "Click again to delete");
  await menu.take("Delete");
  assert.ok(!page.requests.some(({ path }) => path === "/api/v1/threads/alone"));
  page.window.passed += 600;
  await menu.take("Delete");
  await settle();
  assert.ok(page.requests.some(({ path }) => path === "/api/v1/threads/alone"));

  const project = page.list.querySelector('[data-toggle-folder="demo"]');
  assert.deepEqual((await menu.open(project)).items, ["New chat", "Hide chats", "Copy path"]);
  await menu.take("Hide chats");
  assert.ok(page.list.querySelector('[data-folder-group="demo"]').classList.contains("is-collapsed"));
});

test("a finger that stays on a chat opens its menu, and not the chat as well", async () => {
  const page = openPins(FAMILY, {});
  await page.load();
  const menu = withMenu(page);
  const row = page.list.querySelector('[data-open-thread="alone"]');
  const timers = [];
  page.window.setTimeout = (callback, ms) => (ms === 550 ? timers.push(callback) : 0);
  page.window.clearTimeout = (nr) => nr && (timers[nr - 1] = null);
  const isOver = () => timers.every((timer) => !timer);
  const touch = (type, more) => page.window.fire(type, { target: row, pointerType: "touch", isPrimary: true, clientX: 50, clientY: 60, ...more });
  let stopped = 0;
  const click = () => page.window.fire("click", { target: row, preventDefault() {}, stopPropagation: () => (stopped += 1) });

  touch("pointerdown");
  touch("pointerup");
  assert.ok(isOver(), "a short touch is a click");
  click();
  touch("pointerdown");
  touch("pointermove", { clientY: 90 });
  assert.ok(isOver(), "the list is moved");
  touch("pointerdown", { pointerType: "mouse" });
  assert.ok(isOver(), "a mouse has a right button");
  touch("pointerdown");
  touch("contextmenu");
  assert.ok(isOver(), "this phone tells about it itself");
  assert.deepEqual([stopped, menu.items()], [0, null]);

  touch("pointerdown");
  timers.at(-1)();
  assert.deepEqual(menu.items(), ["Open", "Pin to the top", "Rename", "Archive", "Delete"]);
  touch("pointerup");
  click();
  click();
  assert.equal(stopped, 1);
});

test("where nothing can be done the right button opens nothing", async () => {
  const page = openPage();
  page.run("initMenu()");
  const menu = withMenu(page);
  const nowhere = Object.assign(fakeElement(), { closest: () => null });
  assert.deepEqual(await menu.open(nowhere), { isStopped: true, items: null });
  // A finger selects text with the same gesture.
  assert.deepEqual(await menu.open(nowhere, { pointerType: "touch" }), { isStopped: false, items: null });
});

test("in a text field the right button cuts, copies and pastes", async () => {
  const page = openPage();
  page.run("initMenu()");
  const menu = withMenu(page);
  const did = [];
  page.document.execCommand = (...all) => did.push(all.filter((one) => one !== false).join(" "));
  page.window.navigator = { clipboard: { readText: async () => "from elsewhere", writeText: async (text) => did.push(`wrote ${text}`) } };
  const field = Object.assign(fakeElement(), { type: "text", value: "one two", selectionStart: 4, selectionEnd: 7, isConnected: true });
  field.closest = (selector) => (selector.startsWith("input") ? field : null);
  const off = () => page.run("appMenu.items.filter((item) => item.off).map((item) => item.label).join()");

  assert.deepEqual((await menu.open(field)).items, ["Cut", "Copy", "Paste", "Select all"]);
  assert.equal(off(), "");
  assert.notEqual(page.document.activeElement, menu.box, "the field keeps the focus");
  await menu.take("Cut");
  await menu.open(field);
  await menu.take("Copy");
  await settle();
  await menu.open(field);
  await menu.take("Paste");
  await settle();
  assert.deepEqual(did, ["cut", "wrote two", "insertText from elsewhere"]);

  field.selectionEnd = 4;
  await menu.open(field);
  assert.equal(off(), "Cut,Copy");
  await menu.take("Cut");
  assert.equal(did.length, 3, "what is off does nothing");
  Object.assign(field, { type: "password", selectionEnd: 7 });
  await menu.open(field);
  assert.equal(off(), "Cut,Copy", "a password is not copied");
  Object.assign(field, { type: "text", readOnly: true });
  await menu.open(field);
  assert.equal(off(), "Cut,Paste");

  field.readOnly = false;
  page.window.navigator.clipboard.readText = async () => {
    throw new Error("NotAllowedError");
  };
  await menu.open(field);
  await menu.take("Paste");
  await settle();
  assert.match(page.element("mirk-toast").textContent, /Press Ctrl\+V to paste/);
  const box = Object.assign(fakeElement(), { type: "checkbox" });
  box.closest = (selector) => (selector.startsWith("input") ? box : null);
  assert.equal((await menu.open(box)).items, null);
});

test("what the menu pastes into the message box opens no list of files", async () => {
  const page = openFilePage();
  page.run("initMenu()");
  const menu = withMenu(page);
  const { box } = page;
  Object.assign(box, { type: "textarea", isConnected: true });
  box.closest = (selector) => (selector.startsWith("input") ? box : null);
  let clipboard = "mail from @ann";
  page.window.navigator = { clipboard: { readText: async () => clipboard } };
  let arrives = null;
  page.document.execCommand = (what, _, text) => (arrives = page.type(box.value + text));
  const paste = async () => {
    await menu.open(box);
    await menu.take("Paste");
    await settle();
    await arrives;
  };
  await paste();
  assert.deepEqual([box.value, page.menu.hidden], ["mail from @ann", true]);
  await page.key("Enter");
  assert.equal(page.sends(), 1);
  // A part of a name that was begun goes on with it, as with the keys.
  await page.type("see @");
  clipboard = "app";
  await paste();
  assert.deepEqual([box.value, page.menu.hidden], ["see @app", false]);
});

test("a link of the menu opens, also when the place was drawn again", async () => {
  const page = openPage();
  page.run("initMenu()");
  const menu = withMenu(page);
  let opened = 0;
  const link = Object.assign(fakeElement(), { href: "https://example.com/a", attributes: [], isConnected: true, click: () => (opened += 1) });
  link.closest = (selector) => (selector === "a[href]" ? link : null);
  assert.deepEqual((await menu.open(link)).items, ["Open link", "Copy link"]);
  link.isConnected = false;
  await menu.take("Open link");
  assert.equal(opened, 1);
});

test("pasting finds the field that was drawn anew, and says when there is none", async () => {
  const page = openPage();
  page.run("initMenu()");
  const menu = withMenu(page);
  const did = [];
  page.document.execCommand = (...all) => did.push(all.at(-1));
  page.window.navigator = { clipboard: { readText: async () => "sk" } };
  const keyField = () => {
    const field = Object.assign(fakeElement(), { type: "text", value: "", isConnected: true, attributes: [{ name: "data-key", value: "morse" }] });
    field.closest = (selector) => (selector.startsWith("input") ? field : null);
    return field;
  };
  const [old, now] = [keyField(), keyField()];
  const { querySelector } = page.document;
  page.window.CSS = { escape: (text) => text };
  let found = now;
  page.document.querySelector = (selector) => (selector === '[data-key="morse"]' ? found : querySelector(selector));
  let focused = null;
  now.focus = () => (focused = now);
  const paste = async () => {
    old.isConnected = true;
    await menu.open(old);
    old.isConnected = false;
    await menu.take("Paste");
    await settle();
  };
  await paste();
  assert.deepEqual([did, focused === now], [["sk"], true]);
  found = null;
  await paste();
  assert.equal(did.length, 1);
  assert.match(page.element("mirk-toast").textContent, /Press Ctrl\+V to paste/);
});

test("what is selected is copied as it looks, and Claude's page makes room for the menu", async () => {
  const page = openPage();
  page.run("initMenu(); synced = 0; syncSessionPage = () => (synced += 1)");
  const menu = withMenu(page);
  const did = [];
  const wrote = [];
  let canCopy = true;
  page.document.execCommand = (what) => did.push(what) && canCopy;
  page.window.navigator = { clipboard: { writeText: async (text) => wrote.push(text) } };
  let picked = "bold words";
  page.window.getSelection = () => ({ toString: () => picked, containsNode: () => true });
  const text = Object.assign(fakeElement(), { closest: () => null });
  assert.deepEqual((await menu.open(text)).items, ["Copy"]);
  assert.equal(page.run("synced"), 1);
  await menu.take("Copy");
  await settle();
  assert.equal(page.run("synced"), 2);
  assert.deepEqual([did, wrote], [["copy"], []]);
  canCopy = false;
  await menu.open(text);
  await menu.take("Copy");
  await settle();
  await menu.open(text);
  picked = "";
  await menu.take("Copy");
  await settle();
  assert.deepEqual(wrote, ["bold words", "bold words"], "the focus went into a field meanwhile");
  assert.equal(did.length, 2);
});

test("the menu is used with the keys, which then belong to it alone", async () => {
  const page = openPins(FAMILY, {});
  await page.load();
  const menu = withMenu(page);
  const row = page.list.querySelector('[data-open-thread="alone"]');
  const at = () => page.run("appMenu.items[appMenu.at]?.label");
  row.focus();
  await menu.open(row, { button: 0, clientX: 0, clientY: 0 });
  assert.equal(at(), "Open", "whoever came with the keys goes on with them");
  assert.equal(page.document.activeElement, menu.box);
  menu.key("ArrowUp");
  assert.equal(at(), "Delete");
  menu.key("ArrowDown");
  menu.key("ArrowDown");
  assert.equal(at(), "Pin to the top");
  menu.key("a");
  assert.equal(at(), "Archive");
  menu.key("End");
  assert.equal(at(), "Delete");
  menu.key("Shift");
  menu.key("Escape");
  assert.equal(menu.items(), null);
  assert.equal(page.document.activeElement, row, "back where one was");
  await menu.open(row, { button: 0 });
  menu.key("p");
  menu.key("Enter", { repeat: true });
  assert.ok(menu.items(), "an Enter that is held down takes nothing");
  menu.key("Enter");
  await settle();
  assert.deepEqual(page.top(), ["alone"]);
  assert.equal(page.run("keyInMenu")({ key: "a" }), undefined, "closed, it takes no keys");

  // On Windows the menu key opens a menu when it is let go, and this one has just been closed with it.
  const ups = [];
  page.window.addEventListener = (name, run) => name === "keyup" && ups.push(run);
  const drawn = page.list.querySelector('[data-open-thread="alone"]');
  await menu.open(drawn, { button: 0 });
  assert.ok(menu.items());
  menu.key("ContextMenu");
  assert.equal(menu.items(), null);
  let isHeldBack = false;
  ups[0]({ key: "ContextMenu", preventDefault: () => (isHeldBack = true) });
  assert.ok(isHeldBack);
  // An input method writes on, so the Enter after it is not for the menu.
  await menu.open(drawn, { button: 0 });
  assert.ok(menu.items());
  const never = () => assert.fail("the input method has this key");
  menu.key("Process", { keyCode: 229, preventDefault: never });
  assert.equal(menu.items(), null);
});

test("a message and code are copied with the right button", async () => {
  const page = openPage();
  page.run("initMenu()");
  const menu = withMenu(page);
  const wrote = [];
  page.window.navigator = { clipboard: { writeText: async (text) => wrote.push(text) } };
  const chatBox = withContents(fakeElement(), page.document);
  page.run('state.threads = []');
  chatBox.innerHTML = page.run('messageHtml({ role: "user", content: "Hello", message_id: "user-1" }, 0)');
  const bubble = chatBox.querySelector(".msg-user-bubble");
  const { items } = await menu.open(bubble);
  assert.ok(items.includes("Copy message"), String(items));
  chatBox.innerHTML = '<div class="msg-ai-wrap"><div class="code-card"><pre><span class="code-ln"></span><span class="code-ln"></span></pre></div><a href="https://x.test/">x</a></div>';
  const [one, two] = chatBox.querySelectorAll(".code-ln");
  Object.assign(one, { textContent: "a = 1" });
  Object.assign(two, { textContent: "b = 2" });
  assert.deepEqual((await menu.open(one)).items, ["Copy code"]);
  await menu.take("Copy code");
  await settle();
  const link = chatBox.querySelector("a");
  link.href = "https://x.test/";
  assert.deepEqual((await menu.open(link)).items, ["Open link", "Copy link"]);
  await menu.take("Copy link");
  await settle();
  assert.deepEqual(wrote, ["a = 1\nb = 2", "https://x.test/"]);
});
