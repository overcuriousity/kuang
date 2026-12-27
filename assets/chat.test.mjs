import test from "node:test";
import assert from "node:assert/strict";
import { addDelta, atBottom, follow, place, refusal, sends } from "./chat.js";

// As much of a page as chat.js touches.
class Element {
  constructor(id, text = "", children = []) {
    Object.assign(this, { id, text, children: [] });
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

test("the view follows the reply while it is at the bottom", () => {
  const scroller = { scrollTop: 600, scrollHeight: 1000, clientHeight: 400 };
  follow(scroller, () => (scroller.scrollHeight = 1200));
  assert.equal(scroller.scrollTop, 1200);
  assert.equal(atBottom({ scrollTop: 580, scrollHeight: 1000, clientHeight: 400 }), true);
});

test("a reader who has scrolled up stays where they are", () => {
  const scroller = { scrollTop: 100, scrollHeight: 1000, clientHeight: 400 };
  follow(scroller, () => (scroller.scrollHeight = 1200));
  assert.equal(scroller.scrollTop, 100);
});
