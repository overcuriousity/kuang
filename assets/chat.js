// Everything the page shows comes from the server as HTML; this file only puts it in its place.

const NOT_REACHED = "Kuang cannot be reached. Check the connection, then try again.";
const NOT_DONE = "That did not work. Load the page again, then try again.";
const ENDED = "Your session has ended. Sign in, then come back and try again.";
const NEAR = 32;

export function sends(event) {
  return event.key === "Enter" && !event.shiftKey && !event.ctrlKey && !event.altKey && !event.metaKey && !event.isComposing;
}

export function atBottom({ scrollTop, scrollHeight, clientHeight }) {
  return scrollHeight - scrollTop - clientHeight <= NEAR;
}

export function refusal(status, type, body) {
  const signIn = status === 401;
  return { sentence: signIn ? ENDED : (type?.startsWith("text/plain") && body) || NOT_DONE, signIn };
}

// Keeps the end of the conversation in view until the reader scrolls up, and again once they are back there. Being away
// from the end does not mean that they have scrolled: an image gets its height only when it has loaded.
export function follower(scroller) {
  let follows = true;
  let top = 0;
  const look = () => {
    if (atBottom(scroller)) follows = true;
    else if (scroller.scrollTop < top) follows = false;
    top = scroller.scrollTop;
  };
  const toEnd = () => {
    scroller.scrollTop = scroller.scrollHeight;
    follows = true;
    top = scroller.scrollTop;
  };
  const grown = () => {
    look();
    if (follows) toEnd();
  };
  scroller.addEventListener("scroll", look, { passive: true });
  // These do not bubble.
  for (const type of ["load", "error"]) scroller.addEventListener(type, grown, { capture: true });
  toEnd();
  const follow = (change) => {
    look();
    change();
    if (follows) toEnd();
  };
  return { follow, toEnd };
}

function parsed(html) {
  const template = document.createElement("template");
  template.innerHTML = html;
  return [...template.content.children];
}

const runOf = (element) => Number(element.id.slice("run-".length));

// Runs are numbered in the order they are carried out, but news of them comes in any order.
function insert(turn) {
  const turns = document.getElementById("kg-turns");
  const next = [...turns.children].find((other) => runOf(other) > runOf(turn));
  if (next) next.before(turn);
  else turns.append(turn);
}

// A button can be gone after it was pressed. Whoever works with the keyboard then goes on from the step that it was
// about, or else from the message box.
function refocus(gone) {
  const step = gone.closest("[id^='step-']")?.id;
  const next = [gone.id, step, "kg-text"].map((id) => id && document.getElementById(id)).find(Boolean);
  next?.focus({ preventScroll: true });
}

// Only answers to requests bring these.
const OF_ANSWERS = ["kg-key", "kg-settings-note", "kg-settings-fields"];

function replace(old, element) {
  const focused = old.contains(document.activeElement) && document.activeElement;
  old.replaceWith(element);
  globalThis.htmx.process(element);
  // For menu.js, which gives a list its own look after a swap by htmx.
  element.dispatchEvent(new CustomEvent("htmx:afterSwap", { bubbles: true }));
  if (focused?.id) refocus(focused);
}

// Changes only the children that are not as they were, and leaves the element itself. So whoever reads or presses one of
// them is not disturbed by the others, and what is open or scrolled stays as it is.
export function sync(old, element) {
  // A field of the settings. What the user has done with it since, and menu.js, does not make it another one.
  if (element.dataset.was !== undefined && element.dataset.was === old.dataset.was) return;
  if (!old.hasAttribute("data-keyed")) {
    if (!old.isEqualNode(element)) replace(old, element);
    return;
  }
  const news = [...element.children];
  for (const child of [...old.children]) {
    if (news.some((other) => other.id === child.id)) continue;
    const focused = child.contains(document.activeElement) && document.activeElement;
    child.remove();
    if (focused?.id) refocus(focused);
  }
  news.forEach((child, at) => {
    const there = [...old.children].find((other) => other.id === child.id);
    if (there) return sync(there, child);
    const next = old.children[at];
    if (next) next.before(child);
    else old.append(child);
    globalThis.htmx.process(child);
  });
}

// Puts each element where the one with its id is. An answer to a request may be older than what the stream has brought
// since, so with `onlyNew` it changes nothing that is there but what only such an answer brings.
export function place(elements, onlyNew) {
  for (const element of elements) {
    const old = document.getElementById(element.id);
    if (old && onlyNew && !OF_ANSWERS.includes(element.id)) continue;
    if (old) {
      sync(old, element);
      continue;
    }
    if (element.id === "kg-note") document.getElementById("kg-notes").append(element);
    else insert(element);
    globalThis.htmx.process(element);
  }
}

// The last message that the page has.
export function newest(turns) {
  return Math.max(0, ...[...turns.children].map((turn) => Number(turn.dataset.last ?? 0)));
}

// Gives a function to call whenever the page may have got something new. `report` tells the server the last message, and
// gives whether that went well. If not, it is told with the next change.
export function teller(last, report, wait) {
  // What the page was loaded with is known to be seen.
  let told = last();
  let telling = false;
  const tell = () => {
    if (telling || last() <= told) return;
    telling = true;
    setTimeout(async () => {
      const message = last();
      const done = await report(message);
      telling = false;
      if (!done) return;
      told = message;
      // More can have come in the meantime.
      tell();
    }, wait);
  };
  return tell;
}

// The number of the run stands before the text.
export function addDelta(data) {
  const at = data.indexOf(" ");
  document.getElementById(`kg-draft-${data.slice(0, at)}`)?.insertAdjacentHTML("beforeend", data.slice(at + 1));
}

function start() {
  const scroller = document.getElementById("kg-scroll");
  const text = document.getElementById("kg-text");
  const send = document.getElementById("kg-send");
  const error = document.getElementById("kg-error");

  const signInLink = document.getElementById("kg-sign-in");

  const fail = ({ sentence, signIn }) => {
    error.querySelector("span").textContent = sentence;
    signInLink.hidden = !signIn;
    error.hidden = false;
  };

  const view = follower(scroller);

  const report = async (message) => {
    try {
      return (await fetch(scroller.dataset.seen, { method: "POST", body: new URLSearchParams({ message }) })).ok;
    } catch {
      // The stream is about to end too, and tells when the server is back.
      return false;
    }
  };
  const tell = teller(() => newest(document.getElementById("kg-turns")), report, 500);

  document.addEventListener("htmx:sseBeforeMessage", (event) => {
    event.preventDefault();
    const { type, data } = event.detail;
    if (type === "say") document.getElementById("oc-live").textContent = data;
    else if (type === "delta") {
      view.follow(() => addDelta(data));
    } else {
      view.follow(() => place(parsed(data), false));
      tell();
    }
  });

  text.addEventListener("keydown", (event) => {
    if (!sends(event)) return;
    event.preventDefault();
    if (text.value.trim()) send.click();
  });

  document.addEventListener("htmx:beforeRequest", (event) => {
    error.hidden = true;
    if (event.detail.elt !== send) return;
    document.getElementById("kg-note")?.remove();
    text.readOnly = true;
  });
  document.addEventListener("htmx:afterRequest", (event) => {
    if (event.detail.elt === send) text.readOnly = false;
  });
  document.addEventListener("htmx:sendError", () => fail({ sentence: NOT_REACHED, signIn: false }));
  const refused = (xhr) => fail(refusal(xhr.status, xhr.getResponseHeader("content-type"), xhr.responseText));
  // htmx would leave the page for the sign-in, and what is in the message box would be gone.
  document.addEventListener("htmx:beforeOnLoad", (event) => {
    const { xhr } = event.detail;
    if (xhr.status !== 401) return;
    event.preventDefault();
    refused(xhr);
  });
  document.addEventListener("htmx:beforeSwap", (event) => {
    const { xhr, requestConfig } = event.detail;
    event.detail.shouldSwap = false;
    // One in HTML has a place of its own.
    const placed = xhr.status === 422 && xhr.getResponseHeader("content-type")?.startsWith("text/html");
    if (xhr.status >= 400 && !placed) {
      refused(xhr);
      return;
    }
    place(parsed(xhr.responseText), true);
    if (requestConfig.elt.id === "kg-save-settings") {
      document.getElementById("oc-live").textContent = document.getElementById("kg-settings-note").textContent;
    }
    if (requestConfig.elt !== send) return;
    text.value = "";
    view.toEnd();
  });
}

if (typeof document !== "undefined") start();
