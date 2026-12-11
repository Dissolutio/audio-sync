const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;
const form = document.querySelector("#settings");
const role = document.querySelector("#role");
const key = document.querySelector("#key");
const toggle = document.querySelector("#toggle");
const error = document.querySelector("#error");
const autostart = document.querySelector("#autostart");
const settingsFeedback = document.querySelector("#settings-feedback");
let active = false;
let busy = false;
let statusError = "";
let commandError = "";

function showCommandError(message) {
  commandError = message;
  error.textContent = commandError || statusError;
}

function currentConfig() {
  return {
    role: role.value,
    key: key.value.trim(),
    host: role.value === "sender" ? document.querySelector("#host").value.trim() || null : null,
  };
}

// Live audio health, e.g. " · buffer 80 ms · 0.4% lost". Loss is over the last few
// seconds: concealed/skipped audio on the Host, capture drops on the Sender.
function audioQuality(state) {
  let text = "";
  if (Number.isFinite(state.audio_buffer_ms)) text += ` · buffer ${state.audio_buffer_ms} ms`;
  if (Number.isFinite(state.audio_loss_percent)) {
    text += ` · ${state.audio_loss_percent.toFixed(state.audio_loss_percent < 10 ? 1 : 0)}% lost`;
  }
  return text;
}

async function refresh() {
  try {
    const state = await invoke("status");
    active = state.active || state.recovery_required;
    toggle.textContent = active ? "Turn OFF / restore audio" : "Turn ON";
    toggle.disabled = busy;
    for (const id of ["role", "key", "generate", "reveal", "host"]) {
      document.getElementById(id).disabled = active || busy;
    }
    for (const id of ["save-settings", "forget-key"]) {
      document.getElementById(id).disabled = active || busy;
    }
    // OFF must work even when a disabled input is empty or invalid.
    form.noValidate = active;
    document.querySelector("#status").textContent = state.recovery_required
      ? "Recovery required — reconnect an output, then turn OFF"
      : state.active
        ? `ON — ${state.role}${state.network_state ? ` · ${state.network_state}` : ""} · ${state.peers} connected peer(s)${state.output_waiting ? " · Waiting for audio output…" : ""}${audioQuality(state)}`
        : "OFF — normal desktop audio";
    statusError = state.error || "";
    error.textContent = commandError || statusError;
  } catch (failure) {
    showCommandError(String(failure));
  }
}

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (busy) return;
  busy = true;
  toggle.disabled = true;
  showCommandError("");
  try {
    if (active) {
      await invoke("stop");
    } else {
      key.type = "password";
      document.querySelector("#reveal").textContent = "Show key";
      await invoke("save_config", { config: currentConfig(), rememberKey: true });
      await invoke("start", { config: currentConfig() });
    }
  } catch (failure) {
    showCommandError(String(failure));
  } finally {
    busy = false;
    await refresh();
  }
});

document.querySelector("#save-settings").addEventListener("click", async () => {
  if (busy) return;
  showCommandError("");
  settingsFeedback.textContent = "";
  if (!form.checkValidity()) {
    form.reportValidity();
    return;
  }
  try {
    await invoke("save_config", { config: currentConfig(), rememberKey: true });
    settingsFeedback.textContent = "Settings and pairing key saved on this device.";
  } catch (failure) {
    showCommandError(String(failure));
  }
});

document.querySelector("#forget-key").addEventListener("click", async () => {
  showCommandError("");
  settingsFeedback.textContent = "";
  try {
    await invoke("forget_key");
    key.value = "";
    settingsFeedback.textContent = "Saved pairing key forgotten.";
  } catch (failure) {
    showCommandError(String(failure));
  }
});

autostart.addEventListener("change", async () => {
  showCommandError("");
  settingsFeedback.textContent = "";
  try {
    await invoke("set_autostart", { enabled: autostart.checked });
    settingsFeedback.textContent = autostart.checked
      ? "Audio Sync will start at login and turn ON using saved settings."
      : "Audio Sync will not start at login.";
  } catch (failure) {
    autostart.checked = !autostart.checked;
    showCommandError(String(failure));
  }
});

document.querySelector("#generate").addEventListener("click", async () => {
  try {
    key.value = await invoke("pairing_key");
  } catch (failure) {
    showCommandError(String(failure));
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

async function initialize() {
  try {
    const saved = await invoke("load_config");
    if (saved.config) {
      role.value = saved.config.role ?? role.value;
      key.value = saved.config.key ?? "";
      document.querySelector("#host").value = saved.config.host ?? "";
    }
    autostart.checked = Boolean(saved.autostart);
  } catch (failure) {
    showCommandError(String(failure));
  }
  await refresh();
}

void initialize();
