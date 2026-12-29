import test from "node:test";
import assert from "node:assert/strict";
import { addDelta, atBottom, follower, newest, place, refusal, sends, teller } from "./chat.js";

// As much of a page as chat.js touches.
class Element {
  constructor(id, text = "", children = [], keyed = false) {
    Object.assign(this, { id, text, keyed, children: [], dataset: {} });
    this.append(...children);
  }
  append(...elements) {
    for (const element of elements) {
      element.parent = this;
      this.children.push(element);
    }
  }
  #swap(...elements) {
    for (const element of elements) element.parent = this.parent;
    return elements;
  }
  before(element) {
    this.parent.children.splice(this.parent.children.indexOf(this), 0, ...this.#swap(element));
  }
  replaceWith(element) {
    this.parent.children.splice(this.parent.children.indexOf(this), 1, ...this.#swap(element));
  }
  insertAdjacentHTML(_, html) {
    this.text += html;
  }
  dispatchEvent() {}
  hasAttribute() {
    return this.keyed;
  }
  remove() {
    this.parent.children.splice(this.parent.children.indexOf(this), 1);
  }
  isEqualNode(other) {
    const same = this.id === other.id && this.text === other.text && this.children.length === other.children.length;
    return same && this.children.every((child, n) => child.isEqualNode(other.children[n]));
  }
  closest() {
    return this.id.startsWith("step-") ? this : (this.parent?.closest() ?? null);
  }
  focus() {
    globalThis.document.activeElement = this;
  }
  find(id) {
    return this.id === id ? this : this.children.map((child) => child.find(id)).find(Boolean);
  }
  contains(element) {
    return Boolean(element) && (element === this || this.contains(element.parent));
  }
}

const turn = (run, text = "") => new Element(`run-${run}`, text);

function page(...turns) {
  const body = new Element("body", "", [
    new Element("kg-turns", "", turns),
    new Element("kg-notes"),
    new Element("kg-stop"),
    new Element("kg-key", "first key"),
    new Element("kg-text"),
  ]);
  globalThis.document = { getElementById: (id) => body.find(id) ?? null, activeElement: null };
  globalThis.htmx = { process() {} };
  return body;
}

const shown = (body) => body.find("kg-turns").children.map(({ id, text }) => (text ? `${id} ${text}` : id));

test("turns stand in the order of their runs, whichever comes first", () => {
  const body = page(turn(1), turn(9));
  place([turn(11)], false);
  place([turn(10)], true);
  assert.deepEqual(shown(body), ["run-1", "run-9", "run-10", "run-11"]);
});

test("a turn that comes twice is there once, as it was last", () => {
  const body = page();
  place([turn(1, "queued")], true);
  place([turn(1, "answered")], false);
  assert.deepEqual(shown(body), ["run-1 answered"]);
});

test("a late response changes no turn that the stream has brought", () => {
  const body = page(turn(1, "answered"));
  place([turn(1, "queued"), new Element("kg-key", "second key")], true);
  assert.deepEqual(shown(body), ["run-1 answered"]);
  assert.equal(body.find("kg-key").text, "second key");
});

test("a late response does not bring the Stop button back", () => {
  const body = page(turn(1, "answered"));
  place([new Element("kg-stop", "Stop")], true);
  assert.equal(body.find("kg-stop").text, "");
  place([new Element("kg-stop", "Stop")], false);
  assert.equal(body.find("kg-stop").text, "Stop");
});

test("the answer to a command goes to the notes", () => {
  const body = page(turn(1));
  place([new Element("kg-note", "Noted.")], true);
  assert.deepEqual(shown(body), ["run-1"]);
  assert.equal(body.find("kg-notes").children[0].text, "Noted.");
});

const waitingStep = () => new Element("run-1", "", [new Element("step-7", "", [new Element("allow-7")])]);

test("focus stays on what it was on", () => {
  const body = page(waitingStep());
  body.find("allow-7").focus();
  const again = waitingStep();
  again.text = "changed";
  place([again], false);
  assert.equal(document.activeElement, again.find("allow-7"));
});

test("after a decision, focus moves to the step that was decided", () => {
  const body = page(waitingStep());
  body.find("allow-7").focus();
  place([new Element("run-1", "", [new Element("step-7", "done")])], false);
  assert.equal(document.activeElement, body.find("step-7"));
});

test("focus moves to the message box when its button goes away", () => {
  const body = page();
  body.find("kg-stop").append(new Element("kg-stop-run"));
  body.find("kg-stop-run").focus();
  place([new Element("kg-stop", "gone")], false);
  assert.equal(document.activeElement, body.find("kg-text"));
});

// The strip of workers, with these approvals and rows.
function strip(steps, rows) {
  const boxes = steps.map((step) => new Element(`step-${step}`, "", [new Element(`allow-${step}`)]));
  const list = Object.entries(rows).map(([n, text]) => new Element(`worker-${n}`, text, [new Element(`cancel-${n}`)]));
  const keyed = (id, children) => new Element(id, "", children, true);
  const count = new Element("kg-worker-summary", String(list.length));
  const details = keyed("kg-worker-list", [count, keyed("kg-worker-rows", list)]);
  return keyed("kg-workers", list.length ? [keyed("kg-approvals", boxes), details] : []);
}

test("a refresh of the workers leaves alone what has not changed", () => {
  const body = page();
  body.append(strip([7], { 1: "At work", 2: "At work" }));
  const [strip_, details, box, row] = ["kg-workers", "kg-worker-list", "step-7", "worker-2"].map((id) => body.find(id));
  details.open = false;
  body.find("allow-7").focus();
  const focused = document.activeElement;
  place([strip([7, 9], { 1: "Done", 2: "At work", 3: "At work" })], false);
  assert.equal(body.find("kg-workers"), strip_);
  assert.equal(body.find("kg-worker-list"), details);
  assert.equal(body.find("step-7"), box);
  assert.equal(body.find("worker-2"), row);
  assert.equal(document.activeElement, focused);
  assert.equal(body.find("worker-1").text, "Done");
  assert.deepEqual(body.find("kg-approvals").children.map(({ id }) => id), ["step-7", "step-9"]);
  assert.deepEqual(body.find("kg-worker-rows").children.map(({ id }) => id), ["worker-1", "worker-2", "worker-3"]);
  assert.equal(body.find("kg-worker-summary").text, "3");
});

test("workers come and go, and focus never stays on one that is gone", () => {
  const body = page();
  body.append(strip([], {}));
  place([strip([], { 1: "At work" })], false);
  body.find("cancel-1").focus();
  place([strip([], { 1: "At work, 1 min" })], false);
  assert.equal(document.activeElement, body.find("cancel-1"));
  place([strip([], {})], false);
  assert.equal(body.find("kg-workers").children.length, 0);
  assert.equal(document.activeElement, body.find("kg-text"));
});

test("the note about the settings comes with the answer to their form", () => {
  const body = page(turn(1));
  body.append(new Element("kg-settings-note"));
  place([new Element("kg-settings-note", "Saved.")], true);
  assert.equal(body.find("kg-settings-note").text, "Saved.");
});

test("a setting that has changed is shown, and what is typed in another field stays", () => {
  const field = (name, was, text) => Object.assign(new Element(`field-${name}`, text), { dataset: { was } });
  const fields = (...children) => new Element("kg-settings-fields", "", children, true);
  const body = page();
  // As menu.js or the user has changed it since.
  body.append(fields(field("lite", "default", "changed"), field("backend", "default", "changed")));
  const lite = body.find("field-lite");
  place([fields(field("lite", "default", "as sent"), field("backend", "large", "as sent"))], true);
  assert.equal(body.find("field-lite"), lite);
  assert.equal(body.find("field-lite").text, "changed");
  assert.equal(body.find("field-backend").text, "as sent");
});

const soon = () => new Promise((done) => setTimeout(done, 5));

test("messages that come while the server is being told are told too", async () => {
  let last = 1;
  const told = [];
  const answers = [];
  const tell = teller(() => last, (message) => (told.push(message), new Promise((done) => answers.push(done))), 0);
  tell();
  await soon();
  assert.deepEqual(told, [], "the page was loaded with it");
  last = 2;
  tell();
  await soon();
  for (last of [3, 4]) tell();
  await soon();
  assert.deepEqual(told, [2]);
  answers[0](true);
  await soon();
  assert.deepEqual(told, [2, 4]);
  answers[1](true);
  await soon();
  assert.deepEqual(told, [2, 4]);
});

test("a message that the server was not told of is told with the next one", async () => {
  let last = 1;
  const told = [];
  const tell = teller(() => last, async (message) => told.push(message) > 1, 0);
  last = 2;
  tell();
  await soon();
  assert.deepEqual(told, [2]);
  last = 3;
  tell();
  await soon();
  assert.deepEqual(told, [2, 3]);
});

test("the last message is known whatever the order of the turns", () => {
  const turns = [turn(1), turn(2), turn(3)];
  turns[0].dataset.last = "12";
  turns[1].dataset.last = "9";
  assert.equal(newest({ children: turns }), 12);
  assert.equal(newest({ children: [] }), 0);
});

test("text of the draft goes to the run that writes it", () => {
  const body = page(new Element("run-1", "", [new Element("kg-draft-1", "Two")]), turn(2));
  addDelta("1  things\nare");
  addDelta("2 lost");
  assert.equal(body.find("kg-draft-1").text, "Two things\nare");
});

test("a refusal is told in the words of the server, if it has any", () => {
  assert.deepEqual(refusal(422, "text/plain; charset=utf-8", "Write a message first."), {
    sentence: "Write a message first.",
    signIn: false,
  });
  assert.match(refusal(502, "text/html", "<h1>Bad gateway</h1>").sentence, /^That did not work\./);
});

test("after the session has ended, a refusal comes with a way to sign in", () => {
  const { sentence, signIn } = refusal(401, "text/plain", "Sign in first.");
  assert.equal(sentence, "Your session has ended. Sign in, then come back and try again.");
  assert.equal(signIn, true);
});

test("Enter sends the message", () => {
  assert.equal(sends({ key: "Enter" }), true);
  assert.equal(sends({ key: "a" }), false);
});

test("Shift and Enter start a new line", () => {
  assert.equal(sends({ key: "Enter", shiftKey: true }), false);
});

test("Enter that picks a word from an input method does not send", () => {
  assert.equal(sends({ key: "Enter", isComposing: true }), false);
});

// An element that scrolls. As in a browser, its position has limits, and news of it comes later.
class Scroller extends EventTarget {
  #top = 0;
  scrollHeight = 1000;
  clientHeight = 400;
  get scrollTop() {
    return this.#top;
  }
  set scrollTop(top) {
    this.#top = Math.max(0, Math.min(top, this.scrollHeight - this.clientHeight));
  }
  scrollTo(top) {
    this.scrollTop = top;
    this.dispatchEvent(new Event("scroll"));
  }
  grow(by, type) {
    this.scrollHeight += by;
    if (type) this.dispatchEvent(new Event(type));
  }
  get left() {
    return this.scrollHeight - this.clientHeight - this.scrollTop;
  }
}

test("the view follows the reply while it is at the bottom", () => {
  const scroller = new Scroller();
  const view = follower(scroller);
  assert.equal(scroller.left, 0);
  view.follow(() => scroller.grow(200));
  assert.equal(scroller.left, 0);
  scroller.scrollTo(scroller.scrollTop - 20);
  view.follow(() => scroller.grow(200));
  assert.equal(scroller.left, 0);
  assert.equal(atBottom({ scrollTop: 580, scrollHeight: 1000, clientHeight: 400 }), true);
});

test("a reader who has scrolled up stays where they are", () => {
  const scroller = new Scroller();
  const view = follower(scroller);
  scroller.scrollTo(100);
  view.follow(() => scroller.grow(200));
  scroller.grow(384, "load");
  assert.equal(scroller.scrollTop, 100);
  // Further down, but not at the end.
  scroller.scrollTo(300);
  view.follow(() => scroller.grow(200));
  assert.equal(scroller.scrollTop, 300);
  scroller.scrollTo(5000);
  view.follow(() => scroller.grow(200));
  assert.equal(scroller.left, 0);
});

test("the view follows an image that gets its height later, and what comes after it", () => {
  for (const type of ["load", "error"]) {
    const scroller = new Scroller();
    const view = follower(scroller);
    view.follow(() => scroller.grow(40));
    scroller.grow(384, type);
    assert.equal(scroller.left, 0, type);
    // News of the earlier position, after the next image has grown.
    scroller.grow(384);
    scroller.dispatchEvent(new Event("scroll"));
    view.follow(() => scroller.grow(20));
    assert.equal(scroller.left, 0, type);
  }
});

test("a reader who scrolls up while an image loads is not taken back, even before the browser tells of it", () => {
  const scroller = new Scroller();
  const view = follower(scroller);
  scroller.scrollTop = 300;
  scroller.grow(384, "load");
  assert.equal(scroller.scrollTop, 300);
  view.follow(() => scroller.grow(20));
  assert.equal(scroller.scrollTop, 300);
  view.toEnd();
  scroller.grow(384, "load");
  assert.equal(scroller.left, 0);
});

test("the view listens for images below it", () => {
  const listens = {};
  const scroller = { scrollTop: 0, scrollHeight: 0, clientHeight: 0 };
  scroller.addEventListener = (type, _, options) => (listens[type] = options?.capture ?? false);
  follower(scroller);
  assert.deepEqual([listens.load, listens.error], [true, true]);
});
