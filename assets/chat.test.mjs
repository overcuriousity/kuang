import test from "node:test";
import assert from "node:assert/strict";
import { atBottom, follow, sends } from "./chat.js";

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
