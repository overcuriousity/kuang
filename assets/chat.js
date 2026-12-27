// Everything the page shows comes from the server as HTML; this file only puts it in its place.

const NOT_REACHED = "Kuang cannot be reached. Check the connection, then try again.";
const NOT_DONE = "That did not work. Load the page again, then try again.";
const NEAR = 32;

export function sends(event) {
  return event.key === "Enter" && !event.shiftKey && !event.ctrlKey && !event.altKey && !event.metaKey && !event.isComposing;
}

export function atBottom({ scrollTop, scrollHeight, clientHeight }) {
  return scrollHeight - scrollTop - clientHeight <= NEAR;
}

// Runs `change` and stays at the end of the conversation if that is where the reader was.
export function follow(scroller, change) {
  const follows = atBottom(scroller);
  change();
  if (follows) scroller.scrollTop = scroller.scrollHeight;
}

// Puts each element of `html` where the one with its id is, or a new turn at the end. An answer to a request may be
// older than what the stream has brought since, so with `onlyNew` it changes no turn that is there.
function place(html, onlyNew) {
  const parsed = document.createElement("template");
  parsed.innerHTML = html;
  for (const element of [...parsed.content.children]) {
    const old = document.getElementById(element.id);
    if (old?.isEqualNode(element) || (old && onlyNew && element.matches(".kg-turn"))) continue;
    const focused = old?.contains(document.activeElement) ? document.activeElement.id : "";
    if (old) old.replaceWith(element);
    else document.getElementById(element.id === "kg-note" ? "kg-notes" : "kg-turns").append(element);
    globalThis.htmx.process(element);
    if (focused) document.getElementById(focused)?.focus();
  }
}

function start() {
  const scroller = document.getElementById("kg-scroll");
  const text = document.getElementById("kg-text");
  const send = document.getElementById("kg-send");
  const error = document.getElementById("kg-error");

  const fail = (sentence) => {
    error.querySelector("span").textContent = sentence;
    error.hidden = false;
  };

  scroller.scrollTop = scroller.scrollHeight;

  document.addEventListener("htmx:sseBeforeMessage", (event) => {
    event.preventDefault();
    const { type, data } = event.detail;
    if (type === "say") document.getElementById("oc-live").textContent = data;
    else if (type === "delta") {
      follow(scroller, () => document.getElementById("kg-draft")?.insertAdjacentHTML("beforeend", data));
    } else follow(scroller, () => place(data, false));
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
  document.addEventListener("htmx:sendError", () => fail(NOT_REACHED));
  document.addEventListener("htmx:beforeSwap", (event) => {
    const { xhr, requestConfig } = event.detail;
    event.detail.shouldSwap = false;
    if (xhr.status >= 400) {
      const worded = xhr.getResponseHeader("content-type")?.startsWith("text/plain");
      fail((worded && xhr.responseText) || NOT_DONE);
      return;
    }
    place(xhr.responseText, true);
    if (requestConfig.elt !== send) return;
    text.value = "";
    scroller.scrollTop = scroller.scrollHeight;
  });
}

if (typeof document !== "undefined") start();
