import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

type Mode = "toggle" | "hold";

/** What the TALIA Band last reported (talia-band/0.1 semantics). */
interface BandView {
  link: string;
  contract: string;
  model: string;
  device_id: string;
  state: string;
  session_id: string | null;
  fault: string | null;
  capture_active: boolean;
  rec_indicator: boolean;
  local_stop_confirmed: boolean;
  remote_finalized: boolean;
  battery_pct: number | null;
  charging: boolean;
  codec: number;
  firmware: string | null;
  hardware: string | null;
}

type BandTransport = "off" | "tcp" | "ble";

interface Status {
  recording: boolean;
  id: string | null;
  elapsed_s: number;
  level: number;
  hotkey: string;
  mode: Mode;
  error: string | null;
  recordings_dir: string;
  transcription_enabled: boolean;
  mic: string;
  band: BandView | null;
  band_note: string | null;
  band_flags: number;
  band_unresolved: boolean;
  band_transport: BandTransport;
  band_ble: boolean;
  /** The paired Band's device_id. Any other Band is shown but TALIA ignores it. */
  band_paired: string | null;
}

/** Settings as the window gets them: no tokens, only a masked hint of each saved one. */
interface Config {
  hotkey: string;
  mode: Mode;
  endpoint: string;
  auto_transcribe: boolean;
  num_speakers: number | null;
  recordings_dir: string | null;
  input_device: string | null;
  sounds: boolean;
  band_transport: BandTransport;
  band_address: string;
  api_token_hint: string | null;
  token_store: "keychain" | "file";
}

/** Token changes for save_config/test_connection: null keeps the saved token, "" removes it. */
interface TokenEdits {
  api_token: string | null;
}

type RecStatus = "recorded" | "uploading" | "processing" | "ready" | "failed";

interface Recording {
  id: string;
  started_at: string;
  duration_s: number;
  status: RecStatus;
  error: string | null;
  speakers: string[];
  preview: string | null;
  missing_s: number | null;
}

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const isMac = document.documentElement.dataset.os === "macos";
const BARS = 7;

let status: Status | null = null;
let config: Config | null = null;
let newest: Recording | null = null;
const levels: number[] = Array(BARS).fill(0);

/** Shows accelerators the way the OS writes them (⌥⇧R on a Mac). */
function prettyKey(accel: string): string {
  if (!isMac) return accel.replace("Super", "Win");
  const symbols: Record<string, string> = { Control: "⌃", Alt: "⌥", Shift: "⇧", Super: "⌘" };
  return accel
    .split("+")
    .map((part) => symbols[part] ?? part)
    .join("");
}

function clock(seconds: number): string {
  const s = Math.floor(seconds);
  const mm = String(Math.floor(s / 60) % 60).padStart(2, "0");
  const ss = String(s % 60).padStart(2, "0");
  return s >= 3600 ? `${Math.floor(s / 3600)}:${mm}:${ss}` : `${mm}:${ss}`;
}

function showError(message: string | null) {
  $("error").hidden = !message;
  $("error").textContent = message ?? "";
}

interface Screen {
  title: string;
  sub: string;
  tone?: "busy" | "fault" | "warn";
  bars?: boolean;
}

const flagsText = (n: number) => (n === 0 ? "No flags" : n === 1 ? "1 flag" : `${n} flags`);

/** The connected Band if it is the paired one; an unpaired Band records nothing. */
const pairedBand = (s: Status) => (s.band && s.band.device_id === s.band_paired ? s.band : null);

/** Device-confirmed REC on the Band: the only thing shown as recording. */
const bandRec = (b: BandView) => b.state === "recording" && b.capture_active && b.rec_indicator;

/** The OLED strip for a TALIA Band: exactly what the Band reports. */
function bandScreen(s: Status, b: BandView): Screen {
  switch (b.state) {
    case "armed":
      return { title: "ARMED", sub: "TALIA BAND · ASKING TO RECORD", tone: "busy" };
    case "consented":
    case "connecting":
      return { title: "CONNECTING", sub: "WAITING FOR THE BAND", tone: "busy" };
    case "recording":
      return bandRec(b)
        ? { title: `REC ${clock(s.elapsed_s)}`, sub: `TALIA BAND · ${flagsText(s.band_flags).toUpperCase()}`, bars: true }
        : { title: "NO REC LIGHT", sub: "CAPTURE NOT CONFIRMED", tone: "fault" };
    case "asking":
      return { title: "ASKING", sub: "SESSION AUDIO PAUSED", tone: "busy" };
    case "stopping":
      return s.band_unresolved
        ? { title: "UNRESOLVED", sub: "NOT UPLOADED · AUDIO KEPT", tone: "warn" }
        : { title: "STOPPING", sub: "SENDING TO TRANSCRIPTION SERVICE", tone: "busy" };
    case "fault":
      return { title: "FAULT", sub: (b.fault ?? "unknown").replace(/_/g, " ").toUpperCase(), tone: "fault" };
    case "off":
      return { title: "BAND OFF", sub: "PRESS THE BAND TO WAKE IT", tone: "warn" };
    case "stopped":
      if (!b.remote_finalized) return { title: "UNRESOLVED", sub: "SESSION NOT FINALIZED", tone: "warn" };
      return { title: "SENT", sub: "TALIA BAND · PRESS TO RECORD" };
  }
  return { title: "READY", sub: "TALIA BAND · PRESS TO RECORD" };
}

function screen(s: Status): Screen {
  const key = prettyKey(s.hotkey).toUpperCase();
  const band = pairedBand(s);
  if (band && !(s.recording && !s.mic.includes("TALIA Band"))) return bandScreen(s, band);
  if (s.recording) return { title: `REC ${clock(s.elapsed_s)}`, sub: s.mic.toUpperCase(), bars: true };
  if (newest?.status === "uploading") return { title: "SENDING", sub: "TO TRANSCRIPTION SERVICE", tone: "busy" };
  if (newest?.status === "processing") return { title: "NOTES", sub: "BEING WRITTEN", tone: "busy" };
  return { title: "READY", sub: `${key} TO RECORD` };
}

function renderStatus(next: Status) {
  status = next;
  const b = pairedBand(next);
  const rec = b && next.mic.includes("TALIA Band") ? bandRec(b) : next.recording;
  document.body.classList.toggle("recording", rec);
  $("record").setAttribute("aria-label", rec ? "Stop recording" : "Start recording");

  const sc = screen(next);
  $("oled-title").textContent = sc.title;
  $("oled-sub").textContent = sc.sub;
  const oled = document.querySelector(".oled") as HTMLElement;
  oled.classList.toggle("busy", sc.tone === "busy");
  oled.classList.toggle("fault", sc.tone === "fault");
  oled.classList.toggle("warn", sc.tone === "warn");

  levels.shift();
  levels.push(sc.bars ? Math.min(1, Math.sqrt(next.level) * 1.4) : 0);
  const bars = $("bars");
  if (bars.childElementCount !== BARS) bars.replaceChildren(...levels.map(() => document.createElement("i")));
  bars.hidden = !sc.bars;
  [...bars.children].forEach((bar, i) => ((bar as HTMLElement).style.height = `${2 + levels[i] * 16}px`));

  const chip = $("source-chip");
  chip.classList.toggle("device", !!b);
  $("source-text").textContent = next.mic;
  $("hint").textContent = b
    ? "Press the Band or " + prettyKey(next.hotkey)
    : next.mode === "hold"
      ? `Hold ${prettyKey(next.hotkey)} to record`
      : `${prettyKey(next.hotkey)} anywhere`;

  $("band-note").hidden = !next.band_note;
  $("band-note-text").textContent = next.band_note ?? "";
  $("band-note-stop").hidden = !(b && !["idle", "stopped", "armed"].includes(b.state));
  $("band-note-stop").textContent = b?.state === "stopping" ? "Finish session" : "Stop session";

  $("connect").hidden = next.transcription_enabled;
  $("empty-key").textContent = prettyKey(next.hotkey);
  showError(next.error);
  renderBand(next);
}

const BAND_STATES: Record<string, string> = {
  idle: "Ready",
  armed: "Armed",
  consented: "Connecting",
  connecting: "Connecting",
  recording: "Recording",
  asking: "Asking",
  stopping: "Finishing",
  stopped: "Sent",
  fault: "Fault",
  off: "Off",
};

function batteryText(b: BandView): string {
  if (b.battery_pct == null) return "Battery unknown";
  return `${b.battery_pct}%${b.charging ? " · charging" : ""}`;
}

/** The Band card on the home screen and its Settings group. */
function renderBand(s: Status) {
  const b = s.band;
  const paired = !!b && b.device_id === s.band_paired;
  const card = $("band-card");
  card.hidden = !b;
  $("band-pair-card").hidden = !b || paired;
  if (b) {
    const label = b.state === "recording" && !bandRec(b) ? "Not confirmed" : (BAND_STATES[b.state] ?? b.state);
    const pill = $("band-state");
    pill.textContent = !paired ? "Unpaired" : s.band_unresolved && b.state === "stopping" ? "Unresolved" : label;
    pill.dataset.tone = !paired
      ? "warn"
      : b.state === "fault" || (b.state === "recording" && !bandRec(b))
        ? "fault"
        : bandRec(b)
          ? "rec"
          : s.band_unresolved || (b.state === "stopped" && !b.remote_finalized)
            ? "warn"
            : ["armed", "consented", "connecting", "stopping", "asking"].includes(b.state)
              ? "busy"
              : "idle";
    $("band-battery").textContent = batteryText(b);
    const pct = b.battery_pct ?? 0;
    const fill = $("band-battery-fill");
    fill.style.width = `${Math.max(4, pct)}%`;
    $("band-battery-icon").classList.toggle("low", b.battery_pct != null && pct <= 15);
    $("band-battery-icon").hidden = b.battery_pct == null;
    $("band-flags").textContent = flagsText(s.band_flags);
  }

  $("band-dot").classList.toggle("on", paired);
  $("band-title").textContent = b ? (paired ? "Connected" : "Connected, not paired") : s.band_transport === "off" ? "Off" : "Not connected";
  $("band-detail").textContent = b
    ? `${BAND_STATES[b.state] ?? b.state} · ${b.link}`
    : s.band_transport === "ble"
      ? "Looking for a TALIA Band nearby"
      : s.band_transport === "tcp"
        ? "Waiting for the emulator"
        : "TALIA won't look for a Band";
  $("band-rows").hidden = !b;
  $("band-actions").hidden = !b;
  if (b) {
    $("band-battery-detail").textContent = batteryText(b);
    $("band-flags-detail").textContent = String(s.band_flags);
    $("band-fw").textContent = b.firmware ?? "unknown";
    $("band-hw").textContent = b.hardware ?? "unknown";
    $<HTMLButtonElement>("band-stop").disabled = !paired || ["idle", "stopped", "armed"].includes(b.state);
    $("band-stop").textContent = b.state === "stopping" ? "Finish session" : "Stop session";
  }
  $("band-paired").textContent = s.band_paired ?? "None";
  $("band-paired").classList.toggle("mono", !!s.band_paired);
  $("band-pair").hidden = !b || paired;
  $("band-pair").textContent = `Pair ${b?.device_id ?? ""}`.trim();
  $("band-forget").hidden = !s.band_paired;
  $("band-ble-note").hidden = s.band_ble;
  const ble = form.querySelector<HTMLInputElement>('input[name="band_transport"][value="ble"]');
  if (ble) ble.disabled = !s.band_ble;
  $("band-ble-option").title = s.band_ble ? "" : "This build has no Bluetooth support";
}

// --- Recent recordings -----------------------------------------------------

function when(iso: string, fallback: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return fallback;
  const time = date.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  if (new Date().toDateString() === date.toDateString()) return `Today, ${time}`;
  const day = date.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" });
  return `${day}, ${time}`;
}

const ICONS: Record<RecStatus, string> = {
  recorded:
    '<svg viewBox="0 0 16 16" width="14" height="14"><path fill="currentColor" d="M3 7h1.5v2H3zm2.5-3H7v8H5.5zM8 5.5h1.5v5H8zm2.5-1.5H12v8h-1.5z"/></svg>',
  uploading: '<span class="spinner"></span>',
  processing: '<span class="spinner"></span>',
  ready:
    '<svg viewBox="0 0 16 16" width="14" height="14"><path fill="currentColor" d="M4 1.5h5.5L13 5v9.5H4zM9 2.5V5.5h3M5.75 8h5.5v1.2h-5.5zm0 2.6h5.5v1.2h-5.5z"/></svg>',
  failed:
    '<svg viewBox="0 0 16 16" width="14" height="14"><path fill="currentColor" d="M7.25 3.5h1.5v6h-1.5zm0 7.5h1.5v1.5h-1.5z"/></svg>',
};

function subtitle(rec: Recording): string {
  const minutes = Math.max(1, Math.round(rec.duration_s / 60));
  const state: Record<RecStatus, string | null> = {
    recorded: rec.error ?? (status?.transcription_enabled ? "Not uploaded" : "Saved on this computer"),
    uploading: "Uploading…",
    processing: "Transcription in progress…",
    ready: "Transcript ready",
    failed: rec.error ? `Failed: ${rec.error}` : "Failed",
  };
  // Audio TALIA couldn't capture, e.g. while the computer slept: say so rather than hide it.
  const gap = rec.missing_s ? `${Math.round(rec.missing_s)} s missing (computer asleep?)` : null;
  return [`${minutes} min`, gap, state[rec.status]]
    .filter(Boolean)
    .join(" · ");
}

function iconButton(label: string, svg: string, onClick: () => void, extra = ""): HTMLButtonElement {
  const b = document.createElement("button");
  b.type = "button";
  b.className = `icon-button ${extra}`;
  b.title = label;
  b.setAttribute("aria-label", label);
  b.innerHTML = svg;
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    onClick();
  });
  return b;
}

async function refreshRecordings() {
  const recordings = await invoke<Recording[]>("list_recordings");
  newest = recordings[0] ?? null;
  const list = $("recordings");
  list.replaceChildren();
  $("empty").hidden = recordings.length > 0;

  for (const rec of recordings.slice(0, 50)) {
    const li = document.createElement("li");
    li.title = rec.preview ?? "";
    const glyph = document.createElement("span");
    glyph.className = `glyph ${rec.status}`;
    glyph.innerHTML = ICONS[rec.status];
    const text = document.createElement("div");
    text.className = "item-text";
    const title = document.createElement("div");
    title.className = "item-title";
    title.textContent = when(rec.started_at, rec.id);
    const sub = document.createElement("div");
    sub.className = rec.status === "failed" || rec.error ? "item-sub failed" : "item-sub";
    sub.textContent = subtitle(rec);
    text.append(title, sub);
    li.append(glyph, text);

    if ((rec.status === "recorded" || rec.status === "failed") && status?.transcription_enabled) {
      const upload = document.createElement("button");
      upload.type = "button";
      upload.textContent = rec.status === "failed" ? "Retry" : "Upload";
      upload.addEventListener("click", (e) => {
        e.stopPropagation();
        invoke("transcribe", { id: rec.id }).catch((err) => showError(String(err)));
      });
      li.append(upload);
    }
    li.append(
      iconButton(
        "Delete from this computer",
        '<svg viewBox="0 0 16 16" width="14" height="14"><path fill="currentColor" d="M6 1.5h4l.5 1H13V4H3V2.5h2.5zM4 5h8l-.6 9H4.6z"/></svg>',
        async () => {
          if (!window.confirm("Delete this recording from this computer?")) return;
          await invoke("delete_recording", { id: rec.id }).catch((err) => showError(String(err)));
        },
        "trash",
      ),
    );
    li.addEventListener("click", () => {
      invoke("open_recording", { id: rec.id }).catch((err) => showError(String(err)));
    });
    list.append(li);
  }
  if (status) renderStatus(status);
}

// --- Settings --------------------------------------------------------------

const form = $<HTMLFormElement>("settings-form");
const field = (name: string) => form.elements.namedItem(name) as HTMLInputElement;
const select = (name: string) => form.elements.namedItem(name) as HTMLSelectElement;
const checked = (name: string) => form.querySelector<HTMLInputElement>(`input[name="${name}"]:checked`)?.value;

function showSettings(open: boolean) {
  $("home").hidden = open;
  $("settings").hidden = !open;
  if (open) void loadSettings();
}

function syncBackendFields() {
  const transport = checked("band_transport") ?? "off";
  for (const el of form.querySelectorAll<HTMLElement>("[data-band]")) {
    el.hidden = el.dataset.band !== transport;
  }
}

async function loadSettings() {
  config = await invoke<Config>("get_config");
  const inputs = await invoke<string[]>("list_inputs").catch(() => [] as string[]);
  const mic = select("input_device");
  mic.replaceChildren(new Option("Automatic", ""));
  for (const name of new Set([...inputs, ...(config.input_device ? [config.input_device] : [])])) {
    mic.append(new Option(name, name));
  }
  mic.value = config.input_device ?? "";

  field("hotkey").dataset.accel = config.hotkey;
  field("hotkey").value = prettyKey(config.hotkey);
  const radios: Record<string, string> = { mode: config.mode, band_transport: config.band_transport };
  for (const r of form.querySelectorAll<HTMLInputElement>('input[type="radio"]')) {
    r.checked = r.value === radios[r.name];
  }
  field("band_address").value = config.band_address;
  field("endpoint").value = config.endpoint;
  showToken("api_token", config.api_token_hint, "");
  $("token-store-note").textContent = tokenStoreText(config.token_store);
  select("num_speakers").value = config.num_speakers?.toString() ?? "";
  field("auto_transcribe").checked = config.auto_transcribe;
  field("sounds").checked = config.sounds;
  field("recordings_dir").value = config.recordings_dir ?? "";
  field("recordings_dir").placeholder = status?.recordings_dir ?? "Default";
  $("test-result").textContent = "Not checked";
  syncBackendFields();
}

// --- Tokens: the window never holds a saved one ---------------------------------

const TOKENS = ["api_token"] as const;
type TokenName = (typeof TOKENS)[number];
/** Tokens the user asked to remove; removed when Settings are saved. */
const removing = new Set<TokenName>();

/** An empty field; a saved token appears only as its masked hint, and typing replaces it. */
function showToken(name: TokenName, hint: string | null, empty: string) {
  removing.delete(name);
  const input = field(name);
  input.value = "";
  input.placeholder = hint ?? empty;
  input.title = hint ? "Saved. Type a new token to replace it." : "";
  $(`${name}_remove`).hidden = !hint;
}

function tokenStoreText(store: Config["token_store"]): string {
  if (store === "file") {
    return "No system keychain is available, so tokens are kept in TALIA's settings file, readable only by you.";
  }
  const where = isMac ? "the macOS Keychain" : document.documentElement.dataset.os === "windows" ? "Windows Credential Manager" : "the system keyring";
  return `Tokens are kept in ${where}, not in TALIA's settings file.`;
}

for (const name of TOKENS) {
  $(`${name}_remove`).addEventListener("click", () => {
    removing.add(name);
    field(name).value = "";
    field(name).placeholder = "Removed when you save";
    $(`${name}_remove`).hidden = true;
  });
}

function tokenEdits(): TokenEdits {
  const edit = (name: TokenName) => field(name).value.trim() || (removing.has(name) ? "" : null);
  return { api_token: edit("api_token") };
}

function readSettings(): Config {
  const dir = field("recordings_dir").value.trim();
  return {
    ...(config as Config),
    hotkey: field("hotkey").dataset.accel ?? "F9",
    mode: (checked("mode") as Mode) ?? "toggle",
    endpoint: field("endpoint").value.trim(),
    auto_transcribe: field("auto_transcribe").checked,
    num_speakers: select("num_speakers").value ? Number(select("num_speakers").value) : null,
    recordings_dir: dir || null,
    input_device: select("input_device").value || null,
    sounds: field("sounds").checked,
    band_transport: (checked("band_transport") as BandTransport) ?? "off",
    band_address: field("band_address").value.trim() || "127.0.0.1:47800",
  };
}

/** Turns a keydown into the accelerator syntax the global-shortcut plugin parses. */
function accelerator(e: KeyboardEvent): string | null {
  const code = e.code;
  let key: string | null = null;
  if (/^F\d{1,2}$/.test(code)) key = code;
  else if (code.startsWith("Key")) key = code.slice(3);
  else if (code.startsWith("Digit")) key = code.slice(5);
  else if (["Space", "Pause", "ScrollLock", "Insert", "Home", "End", "PageUp", "PageDown"].includes(code)) key = code;
  if (!key) return null;
  const parts: string[] = [];
  if (e.ctrlKey) parts.push("Control");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  if (e.metaKey) parts.push("Super");
  // Letters and digits alone would fire while typing anywhere, so require a modifier.
  if (parts.length === 0 && !/^F\d/.test(key) && !["Pause", "ScrollLock", "Insert"].includes(key)) return null;
  return [...parts, key].join("+");
}

const hotkey = field("hotkey");
hotkey.addEventListener("focus", () => {
  hotkey.classList.add("capturing");
  hotkey.value = "Type shortcut";
});
hotkey.addEventListener("blur", () => {
  hotkey.classList.remove("capturing");
  hotkey.value = prettyKey(hotkey.dataset.accel ?? "F9");
});
hotkey.addEventListener("keydown", (e) => {
  if (e.key === "Tab") return;
  e.preventDefault();
  if (e.key === "Escape") return hotkey.blur();
  const accel = accelerator(e);
  if (accel) {
    hotkey.dataset.accel = accel;
    hotkey.blur();
  }
});

for (const r of form.querySelectorAll<HTMLInputElement>('input[name="band_transport"]')) {
  r.addEventListener("change", syncBackendFields);
}

$("test").addEventListener("click", async () => {
  const out = $("test-result");
  out.textContent = "Checking…";
  try {
    out.textContent = await invoke<string>("test_connection", { config: readSettings(), tokens: tokenEdits() });
  } catch (e) {
    out.textContent = String(e);
  }
});

$("service-docs").addEventListener("click", () => {
  invoke("open_url", { url: "https://github.com/couplet-physical-ai/talia-desktop/tree/main/services/transcribe" }).catch((e) => showError(String(e)));
});

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    renderStatus(await invoke<Status>("save_config", { config: readSettings(), tokens: tokenEdits() }));
    showSettings(false);
    await refreshRecordings();
  } catch (err) {
    $("test-result").textContent = String(err);
  }
});

// --- Wiring ----------------------------------------------------------------

async function appAction(command: string) {
  try {
    renderStatus(await invoke<Status>(command));
  } catch (err) {
    showError(String(err));
  }
}

$("mac-fkey-note").hidden = !isMac;
$("settings-open").addEventListener("click", () => showSettings(true));
$("settings-back").addEventListener("click", () => showSettings(false));
$("connect-open").addEventListener("click", () => showSettings(true));
$("settings-cancel").addEventListener("click", () => showSettings(false));
$("record").addEventListener("click", () => appAction("toggle"));
$("band-buzz").addEventListener("click", () => appAction("band_buzz"));
$("band-buzz-settings").addEventListener("click", () => appAction("band_buzz"));
$("band-stop").addEventListener("click", () => appAction("band_stop_session"));
$("band-pair").addEventListener("click", () => appAction("band_pair"));
$("band-pair-card").addEventListener("click", () => appAction("band_pair"));
$("band-forget").addEventListener("click", () => {
  if (!window.confirm("Forget this TALIA Band? It can't record or upload until you pair it again.")) return;
  void appAction("band_forget");
});
$("band-note-stop").addEventListener("click", () => appAction("band_stop_session"));
$("open-folder").addEventListener("click", () => {
  invoke("open_recordings_dir").catch((e) => showError(String(e)));
});
document.addEventListener("keydown", (e) => {
  const mod = e.metaKey || e.ctrlKey;
  if (e.key === "Escape" && !$("settings").hidden) showSettings(false);
  if (mod && e.key === ",") showSettings(true);
});

async function init() {
  await listen<Status>("talia://status", (event) => renderStatus(event.payload));
  await listen("talia://recordings", () => void refreshRecordings());
  renderStatus(await invoke<Status>("get_status"));
  await refreshRecordings();
}

init().catch((e) => showError(String(e)));
