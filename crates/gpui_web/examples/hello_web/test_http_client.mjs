// This standalone example has an ignored lockfile. Before building, match
// event-listener to the repository Cargo.lock (currently 5.4.1) so the test
// exercises the production synchronization backend:
// cargo update -p event-listener --precise 5.4.1
// cargo tree --target wasm32-unknown-unknown -i event-listener -e features
// The Wasm feature tree must not enable event-listener/std (a blocking mutex).
// Then, with the hello_web gallery served by Trunk:
// node test_http_client.mjs http://127.0.0.1:8080
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const origin = new URL(process.argv[2] ?? "http://127.0.0.1:8080").origin;
const chrome = process.env.CHROME ??
    (process.platform === "darwin"
        ? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        : "chromium");
const output = path.join(path.dirname(fileURLToPath(import.meta.url)), "target", "http-client-test", String(Date.now()));
fs.mkdirSync(output, { recursive: true });
const log = fs.openSync(path.join(output, "chrome.log"), "w");
const browser = spawn(chrome, [
    "--headless=new", "--no-first-run", "--no-default-browser-check",
    "--remote-debugging-port=0", `--user-data-dir=${path.join(output, "profile")}`,
    "about:blank",
], { stdio: ["ignore", log, log] });
const delay = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds));
let launchError;
browser.on("error", error => { launchError = error; });
let socket;
try {
    let port;
    for (let attempt = 0; attempt < 100; attempt++) {
        if (launchError) throw launchError;
        if (browser.exitCode !== null) throw new Error(`Chrome exited; see ${output}/chrome.log`);
        const portFile = path.join(output, "profile", "DevToolsActivePort");
        if (fs.existsSync(portFile)) {
            port = fs.readFileSync(portFile, "utf8").split("\n")[0];
            break;
        }
        await delay(100);
    }
    assert.ok(port, "Chrome did not start");
    const pages = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    socket = new WebSocket(pages.find(page => page.type === "page").webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
        socket.addEventListener("open", resolve, { once: true });
        socket.addEventListener("error", reject, { once: true });
    });
    let nextId = 0;
    const pending = new Map();
    const errors = [];
    socket.addEventListener("message", ({ data }) => {
        const message = JSON.parse(data);
        if (message.id) {
            const request = pending.get(message.id);
            if (!request) return;
            pending.delete(message.id);
            clearTimeout(request.timer);
            if (message.error) request.reject(new Error(JSON.stringify(message.error)));
            else request.resolve(message.result);
        } else if (message.method === "Runtime.exceptionThrown") {
            errors.push(message.params);
            for (const request of pending.values()) {
                clearTimeout(request.timer);
                request.reject(new Error(JSON.stringify(message.params.exceptionDetails)));
            }
            pending.clear();
        }
    });
    const call = (method, params = {}) => new Promise((resolve, reject) => {
        const id = ++nextId;
        // This deadline is outside the page so a main-thread trap or hang cannot hide.
        const timer = setTimeout(() => {
            pending.delete(id);
            reject(new Error(`Timed out: ${method}; see ${output}/chrome.log`));
        }, 120_000);
        timer.unref();
        pending.set(id, { resolve, reject, timer });
        socket.send(JSON.stringify({ id, method, params }));
    });
    await call("Runtime.enable");
    await call("Page.enable");
    const loaded = new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("Page did not load")), 10_000);
        socket.addEventListener("message", function onLoad({ data }) {
            if (JSON.parse(data).method === "Page.loadEventFired") {
                clearTimeout(timer);
                socket.removeEventListener("message", onLoad);
                resolve();
            }
        });
    });
    await call("Page.navigate", { url: origin });
    await loaded;
    const result = await call("Runtime.evaluate", {
        awaitPromise: true, returnByValue: true,
        expression: `(async () => {
            const check = (condition, message) => { if (!condition) throw new Error(message); };
            check(crossOriginIsolated, "Shared-memory isolation headers are required");
            const fixture = await import("/http-client-test.js");
            const bindings = await fixture.default();
            check(bindings.memory.buffer instanceof SharedArrayBuffer, "Wasm memory must be shared");
            let waitForbidden = false;
            try { Atomics.wait(new Int32Array(bindings.memory.buffer), 0, 0, 0); }
            catch (error) { waitForbidden = error instanceof TypeError; }
            check(waitForbidden, "Blocking waits must be forbidden on the browser main thread");
            const originalFetch = globalThis.fetch;
            let responses = 0;
            globalThis.fetch = async () => {
                responses++;
                let pulled = 0;
                return new Response(new ReadableStream({
                    pull(controller) {
                        if (pulled === 32768) {
                            controller.close();
                            return;
                        }
                        const index = pulled++;
                        controller.enqueue(new Uint8Array([index % 251, index % 239, index % 227]));
                    },
                }, { highWaterMark: 0 }));
            };
            try {
                await fixture.test_worker_fetch(location.origin + "/stream");
                check(responses === 8, "All worker requests must use the production Fetch pump");
            } finally {
                globalThis.fetch = originalFetch;
            }
            // Like the browser, this stub only settles a stalled request once its
            // signal aborts, so the fixture hangs unless the client aborts it.
            const signals = new Map();
            globalThis.fetch = request => {
                const { pathname } = new URL(request.url);
                const { signal } = request;
                signals.set(pathname, signal);
                if (pathname === "/stalled-body") {
                    return Promise.resolve(new Response(new ReadableStream({
                        start(controller) {
                            controller.enqueue(new Uint8Array([1]));
                            // WebKit fails the body with a generic AbortError, not the signal's reason.
                            signal.addEventListener("abort", () => controller.error(new DOMException("Fetch is aborted", "AbortError")));
                        },
                    })));
                }
                return new Promise((_, reject) => {
                    signal.addEventListener("abort", () => reject(signal.reason));
                });
            };
            try {
                await fixture.test_fetch_abort(location.origin);
                const expectedReasons = {
                    "/stalled-headers": "TimeoutError",
                    "/stalled-body": "TimeoutError",
                    "/dropped": "AbortError",
                };
                for (const [pathname, reason] of Object.entries(expectedReasons)) {
                    check(signals.get(pathname)?.reason?.name === reason, pathname + " must be aborted with " + reason);
                }
                check(!signals.has("/dropped-before-fetch"), "A request dropped before it starts must not reach Fetch");
            } finally {
                globalThis.fetch = originalFetch;
            }
            return { chunksPerResponse: 32768, workerResponses: responses, abortedRequests: signals.size };
        })()`,
    });
    assert.equal(result.exceptionDetails, undefined, JSON.stringify(result.exceptionDetails));
    assert.deepEqual(errors, [], JSON.stringify(errors));
    assert.equal(result.result.value.workerResponses, 8);
    assert.equal(result.result.value.abortedRequests, 3);
    console.log("PASS: Fetch response-body contention between browser main thread and workers", result.result.value);
    console.log("PASS: Fetch timeouts and dropped requests abort the browser request");
} finally {
    socket?.close();
    browser.kill();
    fs.closeSync(log);
}
