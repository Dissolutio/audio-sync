import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../src/main.js", import.meta.url), "utf8");

async function ui(initialStatus) {
  const elements = new Map();
  for (const id of ["settings", "role", "key", "host", "toggle", "error", "status", "generate", "reveal", "hide"]) {
    elements.set(id, {
      value: id === "role" ? "host" : "",
      type: "password",
      listeners: {},
      addEventListener(event, callback) { this.listeners[event] = callback; },
    });
  }
  const calls = [];
  let state = initialStatus;
  let poll;
  runInNewContext(source, {
    window: { __TAURI__: {
      core: { async invoke(command, args) {
        calls.push({ command, args });
        if (command === "status") return state;
        if (command === "stop") state = { active: false, peers: 0 };
        if (command === "start") state = { active: true, role: args.config.role, peers: 0 };
        if (command === "pairing_key") return "generated key";
      } },
      window: { getCurrentWindow: () => ({ hide() {} }) },
    } },
    document: {
      querySelector: (selector) => elements.get(selector.slice(1)),
      getElementById: (id) => elements.get(id),
      addEventListener() {},
    },
    setInterval(callback) { poll = callback; },
  });
  await new Promise(setImmediate);
  return { elements, calls, setStatus(value) { state = value; }, poll };
}

test("OFF is available even with an empty pairing key", async () => {
  const { elements, calls } = await ui({ active: true, role: "sender", peers: 2 });
  assert.equal(elements.get("settings").noValidate, true);
  assert.equal(elements.get("key").disabled, true);
  assert.match(elements.get("status").textContent, /sender.*2/);
  await elements.get("settings").listeners.submit({ preventDefault() {} });
  assert.equal(calls.filter((call) => call.command === "stop").length, 1);
  assert.equal(elements.get("key").disabled, false);
});

test("Host shows and clears non-fatal output recovery status", async () => {
  const { elements, setStatus, poll } = await ui({
    active: true, role: "host", peers: 1, output_waiting: true,
  });
  assert.match(elements.get("status").textContent, /Waiting for audio output/);
  setStatus({ active: true, role: "host", peers: 1, output_waiting: false });
  poll();
  await new Promise(setImmediate);
  assert.doesNotMatch(elements.get("status").textContent, /Waiting for audio output/);
});

test("failed cleanup offers OFF recovery rather than another ON", async () => {
  const { elements, calls } = await ui({
    active: false, recovery_required: true, error: "Reconnect output",
  });
  assert.match(elements.get("status").textContent, /Recovery required/);
  await elements.get("settings").listeners.submit({ preventDefault() {} });
  assert.equal(calls.some((call) => call.command === "stop"), true);
  assert.equal(calls.some((call) => call.command === "start"), false);
});

test("starting passes the selected role and hides the pairing key", async () => {
  const { elements, calls } = await ui({ active: false, peers: 0 });
  elements.get("role").value = "sender";
  elements.get("key").value = "  session key  ";
  elements.get("key").type = "text";
  await elements.get("settings").listeners.submit({ preventDefault() {} });
  const start = calls.find((call) => call.command === "start");
  assert.equal(start.args.config.role, "sender");
  assert.equal(start.args.config.key, "session key");
  assert.equal(elements.get("key").type, "password");
});
