const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;
const form = document.querySelector("#settings");
const role = document.querySelector("#role");
const key = document.querySelector("#key");
const toggle = document.querySelector("#toggle");
const error = document.querySelector("#error");
let active = false;
let busy = false;

async function refresh() {
  try {
    const state = await invoke("status");
    active = state.active || state.recovery_required;
    toggle.textContent = active ? "Turn OFF / restore audio" : "Turn ON";
    toggle.disabled = busy;
    for (const id of ["role", "key", "generate", "reveal", "host"]) {
      document.getElementById(id).disabled = active || busy;
    }
    // OFF must work even when a disabled input is empty or invalid.
    form.noValidate = active;
    document.querySelector("#status").textContent = state.recovery_required
      ? "Recovery required — reconnect an output, then turn OFF"
      : state.active
        ? `ON — ${state.role} · ${state.peers} connected peer(s)${state.output_waiting ? " · Waiting for audio output…" : ""}`
        : "OFF — normal desktop audio";
    if (state.error) error.textContent = state.error;
  } catch (failure) {
    error.textContent = String(failure);
  }
}

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (busy) return;
  busy = true;
  toggle.disabled = true;
  error.textContent = "";
  try {
    if (active) {
      await invoke("stop");
    } else {
      key.type = "password";
      document.querySelector("#reveal").textContent = "Show key";
      await invoke("start", { config: {
        role: role.value,
        key: key.value.trim(),
        host: role.value === "sender" ? document.querySelector("#host").value.trim() || null : null,
      } });
    }
  } catch (failure) {
    error.textContent = String(failure);
  } finally {
    busy = false;
    await refresh();
  }
});

document.querySelector("#generate").addEventListener("click", async () => {
  try {
    key.value = await invoke("pairing_key");
  } catch (failure) {
    error.textContent = String(failure);
  }
});

document.querySelector("#reveal").addEventListener("click", (event) => {
  key.type = key.type === "password" ? "text" : "password";
  event.target.textContent = key.type === "password" ? "Show key" : "Hide key";
});

document.querySelector("#hide").addEventListener("click", () => getCurrentWindow().hide());
// A hidden tray window does not poll the backend.
setInterval(() => {
  if (!document.hidden && !busy) void refresh();
}, 1000);
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) void refresh();
});
void refresh();
