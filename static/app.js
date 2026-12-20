const LOCALES = ["es", "en", "pt"];
const FILTERS = ["all", "queued", "processing", "completed", "failed"];
const POLL_MS = 5000;
const ACTIVE_POLL_MS = 1500;

const $ = (id) => document.getElementById(id);
const messages = await (await fetch("/messages.json")).json();
const clientId = getClientId();

let locale = detectLocale();
let filter = "all";
let jobs = [];
let submitting = false;
// Descarga pedida en esta visita: se muestra bajo el campo y se baja sola al terminar.
let currentId = null;
let autoDownload = false;

const t = (path) => path.split(".").reduce((node, key) => node?.[key], messages[locale]);

function getClientId() {
  const key = "pixelsave-client-id";
  let id = localStorage.getItem(key);
  if (!id) {
    // crypto.randomUUID solo existe en HTTPS o localhost; esto funciona tambien por IP en la red local.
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

function formatDate(value) {
  return new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "short" }).format(new Date(value));
}

function showError(message) {
  $("error").textContent = message ?? "";
  $("error").hidden = !message;
}

async function api(path, options = {}) {
  return fetch(path, { cache: "no-store", ...options, headers: { "X-Client-Id": clientId, ...options.headers } });
}

async function loadJobs() {
  const response = await api("/api/v1/jobs").catch(() => null);
  if (!response?.ok) throw new Error(t("errors.loadJobs"));
  const { items } = await response.json();
  // Se redibuja solo si hay cambios, para no perder la seleccion ni el foco en cada sondeo.
  if (JSON.stringify(items) !== JSON.stringify(jobs)) {
    jobs = items;
    renderJobs();
    const current = jobs.find((job) => job.id === currentId);
    if (autoDownload && current?.download_url) {
      autoDownload = false;
      $("current").querySelector(".download").click();
    }
  }
}

const isActive = (job) => job.status === "queued" || job.status === "processing";

async function poll() {
  await loadJobs().catch(() => {});
  setTimeout(poll, jobs.some(isActive) ? ACTIVE_POLL_MS : POLL_MS);
}

function jobCard(job) {
  const source = el("a", "", job.source_url);
  source.href = job.source_url;
  source.target = "_blank";
  source.rel = "noopener noreferrer";

  const facts = [job.platform, formatDate(job.created_at)];
  if (job.file_size_bytes) facts.push(formatSize(job.file_size_bytes));

  const body = el(
    "div",
    "job-body",
    el("span", `status ${job.status}`, t(`statusLabels.${job.status}`) ?? job.status),
    el("h3", "", job.filename ?? new URL(job.source_url).hostname),
    el("p", "", facts.join(" · ")),
    el("p", "", source),
  );
  if (job.error_message) body.append(el("p", "job-error", job.error_message));

  const card = el("article", "job", body);
  if (job.download_url) {
    const link = el("a", "download", t("history.download"));
    link.href = `${job.download_url}?client_id=${encodeURIComponent(clientId)}`;
    card.append(link);
  }
  return card;
}

function renderJobs() {
  const current = jobs.find((job) => job.id === currentId);
  const appearing = current && $("current").hidden;
  $("current").hidden = !current;
  $("current").replaceChildren(...(current ? [jobCard(current)] : []));
  if (appearing) $("current").scrollIntoView({ block: "nearest", behavior: "smooth" });

  const query = $("search").value.trim().toLowerCase();
  const visible = jobs.filter(
    (job) =>
      (filter === "all" || job.status === filter) &&
      [job.source_url, job.filename, job.platform].join(" ").toLowerCase().includes(query),
  );
  $("jobs").replaceChildren(
    ...(visible.length ? visible.map(jobCard) : [el("p", "empty", t("history.empty"))]),
  );
}

function renderSubmit() {
  $("submit").disabled = submitting;
  const label = t(submitting ? "composer.submitBusy" : "composer.submitIdle");
  $("submit").setAttribute("aria-label", label);
  $("submit").title = label;
}

function renderFilters() {
  $("filters").replaceChildren(
    ...FILTERS.map((name) =>
      toggle(t(`history.filters.${name}`), name === filter, () => {
        filter = name;
        renderFilters();
        renderJobs();
      }),
    ),
  );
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
  renderSubmit();
  renderFilters();
  renderJobs();
}

$("search").addEventListener("input", renderJobs);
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
    currentId = (await response.json()).id;
    autoDownload = true;
    $("url").value = "";
    await loadJobs();
  } catch (error) {
    showError(error.message);
  } finally {
    submitting = false;
    renderSubmit();
  }
});

render();
loadJobs().catch((error) => showError(error.message));
setTimeout(poll, ACTIVE_POLL_MS);
