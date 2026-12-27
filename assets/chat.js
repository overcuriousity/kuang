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

// Runs `change` and stays at the end of the conversation if that is where the reader was.
export function follow(scroller, change) {
  const follows = atBottom(scroller);
  change();
  if (follows) scroller.scrollTop = scroller.scrollHeight;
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

// Puts each element where the one with its id is. An answer to a request may be older than what the stream has brought
// since, so with `onlyNew` it changes nothing that is there but the key, which only such an answer brings.
export function place(elements, onlyNew) {
  for (const element of elements) {
    const old = document.getElementById(element.id);
    if (old?.isEqualNode(element) || (old && onlyNew && element.id !== "kg-key")) continue;
    const focused = old?.contains(document.activeElement) && document.activeElement;
    if (old) old.replaceWith(element);
    else if (element.id === "kg-note") document.getElementById("kg-notes").append(element);
    else insert(element);
    globalThis.htmx.process(element);
    if (focused?.id) refocus(focused);
  }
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

  scroller.scrollTop = scroller.scrollHeight;

  document.addEventListener("htmx:sseBeforeMessage", (event) => {
    event.preventDefault();
    const { type, data } = event.detail;
    if (type === "say") document.getElementById("oc-live").textContent = data;
    else if (type === "delta") {
      follow(scroller, () => addDelta(data));
    } else follow(scroller, () => place(parsed(data), false));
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
    if (xhr.status >= 400) {
      refused(xhr);
      return;
    }
    place(parsed(xhr.responseText), true);
    if (requestConfig.elt !== send) return;
    text.value = "";
    scroller.scrollTop = scroller.scrollHeight;
  });
}

if (typeof document !== "undefined") start();
