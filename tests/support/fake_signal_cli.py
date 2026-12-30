#!/usr/bin/env python3
"""Stands in for `signal-cli jsonRpc`. A test links it into a folder and drives it by the files there.

mode     read at the start: `exit <code> <line for stderr>`, `hang` (answers nothing and stays when stdin closes),
         `silent` (answers nothing), `version <version>`
numbers  JSON object, the ACI of each number that the directory knows
answers  one JSON object a line, each for one request: `method`, and `result`, `error`, `silent` or `exit`; `after`
         waits for so many seconds
say      each line is printed once, after `subscribeReceive`; `!half <text>` prints no line end and ends the process,
         `!exit` only ends it
printed  when each line of `say` was printed, in seconds since 1970, one a line
last     printed when stdin has closed
log      what it was started with and asked for, one JSON object a line
"""

import json
import os
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(sys.argv[0]))
lock = threading.Lock()


def path(name):
    return os.path.join(HERE, name)


def read(name):
    try:
        with open(path(name), encoding="utf-8") as file:
            return file.read()
    except FileNotFoundError:
        return ""


def log(entry):
    # In one piece, so that a kill leaves no half of a line for the next one to be written behind.
    with lock, open(path("log"), "ab", buffering=0) as file:
        file.write((json.dumps(entry) + "\n").encode())


def put(text):
    with lock:
        sys.stdout.write(text)
        sys.stdout.flush()


def whole_lines(name):
    text = read(name)
    return text[: text.rfind("\n") + 1].splitlines()


def say():
    while True:
        said = len(read("said"))
        for line in whole_lines("say")[said:]:
            with open(path("printed"), "a", encoding="utf-8") as file:
                file.write(f"{time.time()}\n")
            with open(path("said"), "a", encoding="utf-8") as file:
                file.write(".")
            if line == "!exit":
                os._exit(1)
            if line.startswith("!half "):
                put(line[6:])
                os._exit(1)
            put(line + "\n")
        time.sleep(0.01)


def prepared(method):
    with lock:
        used = read("used").split()
        for number, line in enumerate(whole_lines("answers")):
            answer = json.loads(line)
            if answer["method"] == method and str(number) not in used:
                with open(path("used"), "a", encoding="utf-8") as file:
                    file.write(f"{number}\n")
                return answer
    return None


def usual(method, params, version):
    if method == "version":
        return {"version": version}
    if method == "getUserStatus":
        numbers = json.loads(read("numbers") or "{}")
        found = [(number, numbers.get(number)) for number in params["recipient"]]
        return [{"recipient": n, "number": n, "uuid": aci, "isRegistered": aci is not None} for n, aci in found]
    if method == "subscribeReceive":
        return 0
    return {"timestamp": 1, "results": [{"recipientAddress": {}, "type": "SUCCESS"}]}


def answer(request, version):
    method = request["method"]
    given = prepared(method) or {"result": usual(method, request.get("params"), version)}
    time.sleep(given.get("after", 0))
    if "exit" in given:
        os._exit(given["exit"])
    if "silent" in given:
        return
    kind = "error" if "error" in given else "result"
    put(json.dumps({"jsonrpc": "2.0", kind: given[kind], "id": request["id"]}) + "\n")
    if method == "subscribeReceive":
        threading.Thread(target=say, daemon=True).start()


def main():
    mode, _, rest = read("mode").strip().partition(" ")
    log({"start": {"args": sys.argv[1:], "env": dict(os.environ), "pid": os.getpid()}})
    if mode == "exit":
        code, _, line = rest.partition(" ")
        print(line, file=sys.stderr)
        sys.exit(int(code))
    version = rest if mode == "version" else "0.14.11"
    for line in sys.stdin:
        request = json.loads(line)
        log({"request": request})
        if mode not in ("hang", "silent"):
            threading.Thread(target=answer, args=(request, version), daemon=True).start()
    while mode == "hang":
        time.sleep(1)
    put(read("last"))
    log({"end": True})


main()
