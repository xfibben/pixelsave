const LOCALES = ["es", "en", "pt"];
const FILTERS = ["all", "queued", "processing", "completed", "failed"];
const TONES = { completed: "is-success", failed: "is-danger", processing: "is-warning" };
const POLL_MS = 5000;

const $ = (id) => document.getElementById(id);
const messages = await (await fetch("/messages.json")).json();
const clientId = getClientId();

let locale = detectLocale();
let filter = "all";
let jobs = [];
let submitting = false;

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

function toggle(label, className, active, onClick) {
  const button = el("button", active ? `${className} active` : className, label);
  button.type = "button";
  button.setAttribute("aria-pressed", active);
  button.addEventListener("click", onClick);
  return button;
}

function formatSize(bytes) {
  if (!bytes) return "-";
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
  }
}

function jobCard(job) {
  const status = t(`statusLabels.${job.status}`) ?? job.status;
  const details = el("dl", "job-metadata");
  for (const [label, value] of [
    ["source", job.source_url],
    ["size", formatSize(job.file_size_bytes)],
    ["created", formatDate(job.created_at)],
    ["status", status],
  ]) {
    details.append(el("div", "", el("dt", "", t(`history.${label}`)), el("dd", "", value)));
  }

  const card = el(
    "article",
    "job-card",
    el(
      "div",
      "job-topline",
      el("div", "platform-chip", job.platform),
      el("div", `status-chip ${TONES[job.status] ?? "is-neutral"}`, status),
    ),
    el("div", "job-title", job.filename ?? job.source_url),
    details,
  );
  if (job.error_message) card.append(el("p", "job-error", job.error_message));
  if (job.download_url) {
    const link = el("a", "download-link", t("history.download"));
    link.href = `${job.download_url}?client_id=${encodeURIComponent(clientId)}`;
    card.append(link);
  }
  return card;
}

function renderJobs() {
  const query = $("search").value.trim().toLowerCase();
  const visible = jobs.filter(
    (job) =>
      (filter === "all" || job.status === filter) &&
      [job.source_url, job.filename, job.platform].join(" ").toLowerCase().includes(query),
  );
  $("jobs").replaceChildren(
    ...(visible.length ? visible.map(jobCard) : [el("p", "empty-state", t("history.empty"))]),
  );
}

function renderSubmit() {
  $("submit").disabled = submitting;
  $("submit").textContent = t(submitting ? "composer.submitBusy" : "composer.submitIdle");
}

function renderFilters() {
  $("filters").replaceChildren(
    ...FILTERS.map((name) =>
      toggle(t(`history.filters.${name}`), "filter-chip", name === filter, () => {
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
      toggle(t(`language.${name}`), "locale-button", name === locale, () => {
        locale = name;
        localStorage.setItem("pixelsave-locale", name);
        render();
      }),
    ),
  );
  $("helpers").replaceChildren(...t("composer.helperItems").map((item) => el("span", "helper-pill", item)));
  renderSubmit();
  renderFilters();
  renderJobs();
}

$("search").addEventListener("input", renderJobs);
$("form").addEventListener("submit", async (event) => {
  event.preventDefault();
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
setInterval(() => loadJobs().catch(() => {}), POLL_MS);
