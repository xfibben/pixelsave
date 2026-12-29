const LOCALES = ["es", "en", "pt"];
const ACTIVE_POLL_MS = 1500;

const $ = (id) => document.getElementById(id);
const messages = await (await fetch("/messages.json")).json();
const clientId = getClientId();

let locale = detectLocale();
let submitting = false;
// Unica descarga que se sigue. No hay historial: al recargar la pagina se olvida.
let current = null;
let autoDownload = false;

const t = (path) => path.split(".").reduce((node, key) => node?.[key], messages[locale]);

function getClientId() {
  const key = "pixelsave-client-id";
  let id = localStorage.getItem(key);
  if (!id) {
    // crypto.randomUUID solo existe en HTTPS o localhost; esto funciona tambien por IP.
    id = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
    localStorage.setItem(key, id);
  }
  return id;
}

function detectLocale() {
  const preferred = [localStorage.getItem("pixelsave-locale"), ...navigator.languages];
  return preferred.map((value) => value?.toLowerCase().split("-")[0]).find((value) => LOCALES.includes(value)) ?? "es";
}

function el(tag, className, ...children) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  node.append(...children);
  return node;
}

function toggle(label, active, onClick) {
  const button = el("button", active ? "pill active" : "pill", label);
  button.type = "button";
  button.setAttribute("aria-pressed", active);
  button.addEventListener("click", onClick);
  return button;
}

function formatSize(bytes) {
  const units = ["B", "KB", "MB", "GB"];
  let unit = 0;
  while (bytes >= 1024 && unit < units.length - 1) {
    bytes /= 1024;
    unit += 1;
  }
  const maximumFractionDigits = bytes >= 10 || unit === 0 ? 0 : 1;
  return `${new Intl.NumberFormat(locale, { maximumFractionDigits }).format(bytes)} ${units[unit]}`;
}

function showError(message) {
  $("error").textContent = message ?? "";
  $("error").hidden = !message;
}

async function api(path, options = {}) {
  return fetch(path, { cache: "no-store", ...options, headers: { "X-Client-Id": clientId, ...options.headers } });
}

const isActive = (job) => job.status === "queued" || job.status === "processing";
// Un archivo listo se sigue consultando para saber cuando se ha descargado y borrado.
const isWatched = (job) => job && (isActive(job) || job.status === "completed");

async function refresh() {
  if (!isWatched(current)) return;
  const response = await api(`/api/v1/jobs/${current.id}`).catch(() => null);
  if (response?.status === 404) {
    // El servidor borra el trabajo en cuanto el archivo se ha descargado entero.
    if (current.status === "completed") show({ ...current, status: "downloaded", download_url: null });
    else {
      current = null;
      renderCurrent();
    }
    return;
  }
  if (!response?.ok) return;
  const job = await response.json();
  if (JSON.stringify(job) !== JSON.stringify(current)) show(job);
}

function show(job) {
  const appearing = !current;
  current = job;
  renderCurrent();
  if (appearing) $("current").scrollIntoView({ block: "nearest", behavior: "smooth" });
  if (autoDownload && job.download_url) {
    autoDownload = false;
    $("current").querySelector(".download").click();
  }
}

async function poll() {
  await refresh();
  setTimeout(poll, ACTIVE_POLL_MS);
}

function jobCard(job) {
  const source = el("a", "", job.source_url);
  source.href = job.source_url;
  source.target = "_blank";
  source.rel = "noopener noreferrer";

  const facts = [job.platform];
  // Mientras se elige, el tamano es el del original y no el de lo que se va a descargar.
  if (job.file_size_bytes && job.status !== "choosing") facts.push(formatSize(job.file_size_bytes));

  const body = el(
    "div",
    "job-body",
    el("span", `status ${job.status}`, t(`statusLabels.${job.status}`) ?? job.status),
    el("h3", "", job.filename ?? job.title ?? new URL(job.source_url).hostname),
    el("p", "", facts.join(" · ")),
    el("p", "", source),
  );
  if (job.error_message) body.append(el("p", "job-error", job.error_message));

  const card = el("article", "job", body);
  if (job.status === "choosing" && job.qualities?.length) card.append(qualityPicker(job));
  if (job.download_url) {
    const link = el("a", "download", t("download"));
    link.href = `${job.download_url}?client_id=${encodeURIComponent(clientId)}`;
    card.append(link);
  }
  return card;
}

// La primera es la del original, la mejor; las demas se convierten en el servidor.
function qualityPicker(job) {
  const group = el("div", "qualities");
  group.setAttribute("role", "group");
  group.setAttribute("aria-label", t("quality.label"));
  job.qualities.forEach((height, index) => {
    const button = el("button", index === 0 ? "quality best" : "quality", el("strong", "", `${height}p`));
    button.append(el("small", "", t(index === 0 ? "quality.best" : height >= 720 ? "quality.hd" : "quality.light")));
    button.type = "button";
    button.addEventListener("click", () => chooseQuality(job, height, group));
    group.append(button);
  });
  return group;
}

async function chooseQuality(job, height, group) {
  group.querySelectorAll("button").forEach((button) => (button.disabled = true));
  showError(null);
  const response = await api(`/api/v1/jobs/${job.id}/quality`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ height }),
  }).catch(() => null);
  if (!response?.ok) {
    const payload = await response?.json().catch(() => null);
    showError(payload?.detail ?? t("errors.unexpected"));
    group.querySelectorAll("button").forEach((button) => (button.disabled = false));
    return;
  }
  autoDownload = true;
  show(await response.json());
}

function renderCurrent() {
  $("current").hidden = !current;
  $("current").replaceChildren(...(current ? [jobCard(current)] : []));
}

function renderSubmit() {
  $("submit").disabled = submitting;
  const label = t(submitting ? "composer.submitBusy" : "composer.submitIdle");
  $("submit").setAttribute("aria-label", label);
  $("submit").title = label;
}

function render() {
  document.documentElement.lang = locale;
  document.querySelectorAll("[data-t]").forEach((node) => (node.textContent = t(node.dataset.t)));
  document.querySelectorAll("[data-placeholder]").forEach((node) => {
    node.placeholder = t(node.dataset.placeholder);
    node.setAttribute("aria-label", node.placeholder);
  });
  $("languages").setAttribute("aria-label", t("language.label"));
  $("languages").replaceChildren(
    ...LOCALES.map((name) =>
      toggle(t(`language.${name}`), name === locale, () => {
        locale = name;
        localStorage.setItem("pixelsave-locale", name);
        render();
      }),
    ),
  );
  $("helpers").replaceChildren(...t("composer.helperItems").map((item) => el("li", "", item)));
  $("faq").replaceChildren(
    ...t("faq.items").map(({ q, a }) => el("details", "", el("summary", "", q), el("p", "", a))),
  );
  document.title = t("seo.title");
  document.querySelector('meta[name="description"]').content = t("seo.description");
  renderSubmit();
  renderCurrent();
}

// Pegar un enlace en el campo vacio basta para empezar, sin pulsar el boton.
$("url").addEventListener("paste", (event) => {
  const text = event.clipboardData.getData("text").trim();
  if ($("url").value.trim() || !/^https?:\/\/\S+$/i.test(text)) return;
  event.preventDefault();
  $("url").value = text;
  $("form").requestSubmit();
});

$("form").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (submitting) return;
  submitting = true;
  showError(null);
  renderSubmit();
  try {
    const response = await api("/api/v1/jobs", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url: $("url").value }),
    }).catch(() => null);
    if (!response?.ok) {
      const payload = await response?.json().catch(() => null);
      throw new Error(payload?.detail ?? t("errors.createJob"));
    }
    autoDownload = true;
    current = null;
    show(await response.json());
    $("url").value = "";
  } catch (error) {
    showError(error.message);
  } finally {
    submitting = false;
    renderSubmit();
  }
});

render();
poll();
