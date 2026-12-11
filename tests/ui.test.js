import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../src/main.js", import.meta.url), "utf8");

async function ui(initialStatus, savedSettings = {
  config: null, autostart: false,
}, failures = {}) {
  const elements = new Map();
  for (const id of [
    "settings", "role", "key", "host", "toggle", "error", "status", "generate", "reveal",
    "hide", "autostart", "settings-feedback", "save-settings", "forget-key",
  ]) {
    elements.set(id, {
      value: id === "role" ? "host" : "",
      type: "password",
      checked: false,
      listeners: {},
      checkValidity() { return true; },
      reportValidity() {},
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
        if (failures[command]) throw new Error(failures[command]);
        if (command === "status") return state;
        if (command === "load_config") {
          return savedSettings;
        }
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
  return {
    elements,
    calls,
    poll: () => poll(),
    setStatus(value) { state = value; },
    async refresh(nextState) {
      state = nextState;
      poll();
      await new Promise(setImmediate);
    },
  };
}

test("OFF is available even with an empty pairing key", async () => {
  const { elements, calls } = await ui({
    active: true, role: "sender", network_state: "searching", peers: 2,
  });
  assert.equal(elements.get("settings").noValidate, true);
  assert.equal(elements.get("key").disabled, true);
  assert.match(elements.get("status").textContent, /sender.*2/);
  assert.match(elements.get("status").textContent, /searching/);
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

test("ON status shows live audio buffer and loss, and omits them when unknown", async () => {
  const { elements, refresh } = await ui({
    active: true, role: "host", peers: 1, audio_buffer_ms: 80, audio_loss_percent: 0.42,
  });
  assert.match(elements.get("status").textContent, /buffer 80 ms · 0\.4% lost/);
  await refresh({ active: true, role: "host", peers: 0, audio_buffer_ms: null, audio_loss_percent: null });
  assert.doesNotMatch(elements.get("status").textContent, /buffer|lost/);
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
  assert.equal(calls.find((call) => call.command === "save_config").args.rememberKey, true);
  assert.ok(calls.findIndex((call) => call.command === "save_config")
    < calls.findIndex((call) => call.command === "start"));
});

test("settings can be saved before ON and persist the key by default", async () => {
  const { elements, calls } = await ui({ active: false, peers: 0 });
  elements.get("role").value = "sender";
  elements.get("key").value = "a".repeat(64);
  elements.get("host").value = "192.168.1.3";
  await elements.get("save-settings").listeners.click();

  const save = calls.find((call) => call.command === "save_config");
  assert.equal(save.args.config.role, "sender");
  assert.equal(save.args.config.key, "a".repeat(64));
  assert.equal(save.args.config.host, "192.168.1.3");
  assert.equal(save.args.rememberKey, true);
  assert.equal(calls.some((call) => call.command === "start"), false);
  assert.match(elements.get("settings-feedback").textContent, /saved on this device/);
});

test("forget key clears the persisted key and the field", async () => {
  const { elements, calls } = await ui({ active: false, peers: 0 });
  elements.get("key").value = "old saved key";
  await elements.get("forget-key").listeners.click();
  assert.equal(calls.some((call) => call.command === "forget_key"), true);
  assert.equal(elements.get("key").value, "");
});

test("autostart setting is applied independently of turning audio on", async () => {
  const { elements, calls } = await ui({ active: false, peers: 0 });
  elements.get("autostart").checked = true;
  await elements.get("autostart").listeners.change();
  assert.equal(calls.find((call) => call.command === "set_autostart").args.enabled, true);
  assert.equal(calls.some((call) => call.command === "start"), false);
});

test("saved settings and autostart preference load into the form", async () => {
  const { elements, calls } = await ui({ active: false, peers: 0 }, {
    config: { role: "sender", key: "saved-key", host: "192.168.1.4" },
    autostart: true,
  });
  assert.equal(calls.some((call) => call.command === "load_config"), true);
  assert.equal(elements.get("role").value, "sender");
  assert.equal(elements.get("key").value, "saved-key");
  assert.equal(elements.get("host").value, "192.168.1.4");
  assert.equal(elements.get("autostart").checked, true);
});

test("a recovered backend status clears its transient error", async () => {
  const { elements, refresh } = await ui({
    active: true, role: "sender", error: "Host unavailable",
  });
  assert.equal(elements.get("error").textContent, "Host unavailable");
  await refresh({ active: true, role: "sender", error: null });
  assert.equal(elements.get("error").textContent, "");
});

test("status recovery preserves actionable command failures", async () => {
  const { elements, refresh } = await ui({
    active: false, error: "Host unavailable",
  }, undefined, { save_config: "Cannot write settings" });
  await elements.get("save-settings").listeners.click();
  await refresh({ active: false, error: null });
  assert.match(elements.get("error").textContent, /Cannot write settings/);
});

test("status refresh preserves a configuration loading failure", async () => {
  const { elements, refresh } = await ui(
    { active: false },
    undefined,
    { load_config: "Cannot read settings" },
  );
  await refresh({ active: false, error: null });
  assert.match(elements.get("error").textContent, /Cannot read settings/);
});
